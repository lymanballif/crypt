//! Every file in some mail, for the attachment browser (Command::Files): the parts that are
//! files, newest first, for a search's messages or one conversation's, paged by a cursor any
//! server reads. A partial index of those parts (files_by_entry) keeps the listing off the parts'
//! bodies.
use crate::search::{match_expr, Parsed};
use crate::{Error, Result, Store};
use inbox_api::{FileHit, FilePage, Key, FILES_TOTAL_CAP};
use rusqlite::{params, params_from_iter, types::Value};

impl Store {
    /// The browser's index: the parts that are files only (a small partial index), so listing
    /// them never walks the parts' bodies.
    pub(crate) fn init_files(&self) -> Result<()> {
        self.db.execute_batch("CREATE INDEX IF NOT EXISTS files_by_entry ON parts(a,entry,id,mime,size,filename) WHERE filename IS NOT NULL")?;
        Ok(())
    }
    /// A page of files, newest first (Command::Files): of the messages `p` finds in `scope`, or
    /// with `conversation` (account, conversation id) that conversation's. `after` is a page's
    /// `next`; `count` asks for the total (the first page).
    pub fn files_page(&self, p: &Parsed, scope: &str, conversation: Option<(&str, &str)>, after: Option<&str>, limit: usize, count: bool) -> Result<inbox_api::FilePage> {
        // An old profile may have neither table yet: then nothing is cached, and no message is
        // left out for a problem it does not record.
        let problems = self.has_table("entry_problem")?;
        let cache = self.has_table("attachment_cache")?;
        let mut cond = vec![
            // The partial index's own condition, written as it is so SQLite walks the index.
            "p.filename IS NOT NULL".to_string(),
            "p.filename != ''".to_string(),
            // A small picture its message shows in place (by Content-ID) is not a file.
            "NOT (lower(p.mime) LIKE 'image/%' AND p.size<24576 AND EXISTS(SELECT 1 FROM mime_descriptor d WHERE (d.a,d.entry,d.part)=(p.a,p.entry,p.id) AND d.cid IS NOT NULL))".to_string(),
            // S/MIME and OpenPGP signatures belong to the message, not to the person's files.
            "lower(p.mime) NOT IN ('application/pkcs7-signature','application/x-pkcs7-signature','application/pgp-signature')".to_string(),
            "lower(p.filename) != 'smime.p7s'".to_string(),
        ];
        if problems {
            cond.push("NOT EXISTS(SELECT 1 FROM entry_problem x WHERE (x.a,x.entry)=(p.a,p.entry) AND x.reason='encrypted')".to_string());
        }
        // What follows is about the message, not the part (the unlisted messages share it).
        let parts_n = cond.len();
        // The accounts shown (the demo's only while there is no other), as a search shows them.
        cond.push("e.a IN(SELECT id FROM accounts WHERE kind!='synthetic' OR NOT EXISTS(SELECT 1 FROM accounts WHERE kind!='synthetic'))".to_string());
        let mut args: Vec<Value> = vec![];
        let (with, from) = match conversation {
            // One conversation's files: the text and the scope say nothing here.
            Some((a, c)) => {
                args.push(Value::Text(a.to_string()));
                cond.push(format!("e.a=?{}", args.len()));
                args.push(Value::Text(c.to_string()));
                cond.push(format!("e.conversation=?{}", args.len()));
                (String::new(), "FROM entries e CROSS JOIN parts p ON (p.a,p.entry)=(e.a,e.id)")
            }
            None => {
                // The browser lists files: a search for messages without them finds none.
                if p.filters.attachment == Some(false) {
                    return Ok(FilePage::default());
                }
                let f = &p.filters;
                if let Some(b) = f.before_ms {
                    args.push(Value::Integer(b));
                    cond.push(format!("e.date_ms<?{}", args.len()));
                }
                if let Some(b) = f.after_ms {
                    args.push(Value::Integer(b));
                    cond.push(format!("e.date_ms>=?{}", args.len()));
                }
                if let Some(u) = f.unread {
                    cond.push(if u { "e.unread" } else { "NOT e.unread" }.to_string());
                }
                if let Some(s) = f.starred {
                    cond.push(if s { "e.starred" } else { "NOT e.starred" }.to_string());
                }
                for v in &f.mailbox {
                    let known: bool = self.db.query_row("SELECT EXISTS(SELECT 1 FROM collections WHERE instr(lower(name)||'/',?1||'/')=1)", [v], |r| r.get(0))?;
                    let role = match v.as_str() {
                        "inbox" => Some("inbox"),
                        "sent" => Some("sent"),
                        "drafts" | "draft" => Some("drafts"),
                        "spam" | "junk" => Some("junk"),
                        "trash" | "bin" => Some("trash"),
                        "starred" => Some("flagged"),
                        "archive" => Some("archive"),
                        _ => None,
                    };
                    // An in: that names no mailbox and no role narrows nothing (as a search has it).
                    if !known && role.is_none() {
                        continue;
                    }
                    args.push(Value::Text(v.clone()));
                    let n = args.len();
                    cond.push(format!(
                        "EXISTS(SELECT 1 FROM memberships m2 JOIN collections b ON (b.a,b.id)=(m2.a,m2.box) WHERE (m2.a,m2.entry)=(e.a,e.id) AND (instr(lower(b.name)||'/',?{n}||'/')=1{}))",
                        role.map(|r| format!(" OR b.role='{r}'")).unwrap_or_default()
                    ));
                }
                // A list scope narrows to its conversations; "@everywhere" keeps spam and trash.
                if scope != "@everywhere" {
                    args.push(Value::Text(scope.to_string()));
                    cond.push(format!("EXISTS(SELECT 1 FROM scope_slot x WHERE (x.scope,x.a,x.id)=(?{},e.a,e.conversation))", args.len()));
                }
                match match_expr(p) {
                    // Text: drive from the matches and look the entries up by row.
                    Some(x) => {
                        args.push(Value::Text(x));
                        (format!("WITH m AS MATERIALIZED (SELECT rowid id FROM mail_fts WHERE mail_fts MATCH ?{}) ", args.len()), "FROM m CROSS JOIN entries e ON e.row_id=m.id CROSS JOIN parts p ON (p.a,p.entry)=(e.a,e.id)")
                    }
                    // No text: walk the files' own index, never the parts' bodies.
                    None => (String::new(), "FROM parts p INDEXED BY files_by_entry CROSS JOIN entries e ON (e.a,e.id)=(p.a,p.entry)"),
                }
            }
        };
        let mut total = 0;
        let mut capped = false;
        let mut unlisted = Vec::new();
        if count {
            let sql = format!("{with}SELECT count(*) FROM (SELECT 1 {from} WHERE {} LIMIT {})", cond.join(" AND "), FILES_TOTAL_CAP + 1);
            let counted: usize = self.db.query_row(&sql, params_from_iter(args.iter()), |r| r.get(0))?;
            capped = counted > FILES_TOTAL_CAP;
            total = counted.min(FILES_TOTAL_CAP);
            unlisted = self.unlisted(&with, conversation.is_none() && match_expr(p).is_some(), &cond[parts_n..], &args)?;
        }
        if let Some(c) = after {
            let (d, a, e, part) = serde_json::from_str::<(i64, String, String, String)>(c).map_err(|_| Error::Invalid("filesCursor"))?;
            args.push(Value::Integer(d));
            let n = args.len();
            args.push(Value::Text(a));
            args.push(Value::Text(e));
            args.push(Value::Text(part));
            cond.push(format!("(e.date_ms<?{n} OR (e.date_ms=?{n} AND (e.a,e.id,p.id)>(?{},?{},?{})))", n + 1, n + 2, n + 3));
        }
        // The keys only, in order: one more than the page says whether there is another.
        args.push(Value::Integer(limit.saturating_add(1) as i64));
        let sql = format!("{with}SELECT p.a,p.entry,p.id,e.date_ms {from} WHERE {} ORDER BY e.date_ms DESC,e.a,e.id,p.id LIMIT ?{}", cond.join(" AND "), args.len());
        let mut rows = self
            .db
            .prepare(&sql)?
            .query_map(params_from_iter(args.iter()), |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = rows.len() > limit;
        rows.truncate(limit);
        let next = if more { rows.last().map(|(a, e, id, d)| cursor(*d, a, e, id)).transpose()? } else { None };
        // The person's own addresses, to tell their files from other people's.
        let own = self.every_own_address()?;
        // A fetched file's facts are exact; before that the part's are all there is.
        let facts = if cache { "(SELECT detected FROM attachment_cache k WHERE (k.a,k.entry,k.part)=(p.a,p.entry,p.id)),EXISTS(SELECT 1 FROM attachment_cache k WHERE (k.a,k.entry,k.part)=(p.a,p.entry,p.id)),coalesce((SELECT bytes FROM attachment_cache k WHERE (k.a,k.entry,k.part)=(p.a,p.entry,p.id)),p.size),EXISTS(SELECT 1 FROM part_size_estimate s WHERE (s.a,s.entry,s.part)=(p.a,p.entry,p.id))" } else { "NULL,0,p.size,EXISTS(SELECT 1 FROM part_size_estimate s WHERE (s.a,s.entry,s.part)=(p.a,p.entry,p.id))" };
        let sql = format!("SELECT p.mime,p.filename,e.date_ms,e.author,e.endpoint,e.conversation,c.title,{facts} FROM parts p CROSS JOIN entries e ON (e.a,e.id)=(p.a,p.entry) CROSS JOIN conversations c ON (c.a,c.id)=(e.a,e.conversation) WHERE p.a=?1 AND p.entry=?2 AND p.id=?3");
        let mut files = Vec::with_capacity(rows.len());
        if !rows.is_empty() {
            let mut q = self.db.prepare_cached(&sql)?;
            for (a, entry, part, _) in rows {
                let (mime, filename, date_ms, author, address, convo, subject, detected, cached, bytes, estimated) = q.query_row(params![a, entry, part], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, bool>(8)?,
                        r.get::<_, i64>(9)?,
                        r.get::<_, bool>(10)?,
                    ))
                })?;
                let name = crate::attach::safe_name(Some(&filename), detected.as_deref().unwrap_or(&mime), 1);
                let original_name = Some(filename).filter(|f| *f != name && !f.is_empty() && f.len() <= 1024);
                let from_me = address.as_deref().is_some_and(|x| own.contains(&x.trim().to_lowercase()));
                files.push(FileHit {
                    key: Key { account: a, id: convo },
                    message: entry,
                    part,
                    name,
                    original_name,
                    mime,
                    detected,
                    size: bytes.max(0) as u64,
                    size_estimated: !cached && estimated,
                    cached,
                    date_ms,
                    from: author,
                    address,
                    from_me,
                    subject,
                });
            }
        }
        Ok(FilePage { files, next, total, capped, unlisted })
    }
    /// The messages the same words find that carry files nobody can list yet: Gmail's
    /// has:attachment (or a server's) says they have them, and no part of theirs with a file name
    /// is here (a metadata sync keeps the text's part alone).
    fn unlisted(&self, with: &str, text: bool, cond: &[String], args: &[Value]) -> Result<Vec<(Key, String)>> {
        let signals = self.has_table("mail_signals")?;
        let server = self.has_table("server_attachment")?;
        let mut flagged = Vec::new();
        if signals {
            flagged.push("SELECT a,entry FROM mail_signals WHERE bits&128");
        }
        if server {
            flagged.push("SELECT a,entry FROM server_attachment");
        }
        if flagged.is_empty() {
            return Ok(Vec::new());
        }
        let from = if text { "FROM m CROSS JOIN entries e ON e.row_id=m.id" } else { "FROM entries e" };
        let sql = format!(
            "{with}SELECT e.a,e.conversation,e.id {from} WHERE {} AND (e.a,e.id) IN ({}) AND NOT EXISTS(SELECT 1 FROM parts q WHERE (q.a,q.entry)=(e.a,e.id) AND q.filename IS NOT NULL) ORDER BY e.date_ms DESC LIMIT 50",
            cond.join(" AND "),
            flagged.join(" UNION ")
        );
        Ok(self
            .db
            .prepare(&sql)?
            .query_map(params_from_iter(args.iter()), |r| Ok((Key { account: r.get(0)?, id: r.get(1)? }, r.get::<_, String>(2)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }
    /// Whether a table a profile may predate exists (an old profile has neither the attachment
    /// cache nor entry_problem until a writer opens it).
    fn has_table(&self, name: &str) -> Result<bool> {
        Ok(self.db.prepare_cached("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name=?1)")?.query_row([name], |r| r.get(0))?)
    }
}

/// A page cursor: the date and key of the last row a page returned, as any server reads it.
fn cursor(date_ms: i64, a: &str, entry: &str, part: &str) -> Result<String> {
    serde_json::to_string(&(date_ms, a, entry, part)).map_err(|_| Error::Invalid("filesCursor"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::parse;

    const A: &str = "me@x.test";
    static PROFILES: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    /// A profile of its own, made fresh for a test (and removed by it at the end).
    fn setup() -> Result<(std::path::PathBuf, Store)> {
        let n = PROFILES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("inbox-files-{}-{n}", std::process::id()));
        // A test that died left its folder behind: this run's is the same name.
        let _gone = std::fs::remove_dir_all(&dir);
        let store = Store::create(&dir, None, true)?;
        store.init_search()?;
        store.init_attachments()?;
        Ok((dir, store))
    }
    fn account(db: &rusqlite::Connection, id: &str) -> Result<()> {
        db.execute("INSERT INTO accounts VALUES(?1,?1,'imap',?1,?1,0,'labels',0)", params![id])?;
        Ok(())
    }
    fn conversation(db: &rusqlite::Connection, id: &str, title: &str, last_ms: i64) -> Result<()> {
        db.execute("INSERT INTO conversations VALUES(?1,?2,?3,?4,'People',0)", params![A, id, title, last_ms])?;
        Ok(())
    }
    fn entry(db: &rusqlite::Connection, row_id: i64, conversation: &str, id: &str, author: &str, endpoint: &str, date_ms: i64) -> Result<()> {
        db.execute("INSERT INTO entries(row_id,a,id,conversation,author,endpoint,date_ms,preview,unread,starred) VALUES(?1,?2,?3,?4,?5,?6,?7,'',0,0)", params![row_id, A, id, conversation, author, endpoint, date_ms])?;
        Ok(())
    }
    fn part(db: &rusqlite::Connection, entry: &str, id: &str, mime: &str, filename: Option<&str>, size: i64) -> Result<()> {
        db.execute("INSERT INTO parts(a,entry,id,mime,filename,size,downloadable) VALUES(?1,?2,?3,?4,?5,?6,1)", params![A, entry, id, mime, filename, size])?;
        Ok(())
    }
    /// A picture the message refers to by Content-ID (shown in place).
    fn descriptor(db: &rusqlite::Connection, entry: &str, part: &str) -> Result<()> {
        db.execute("INSERT INTO mime_descriptor(a,entry,part,charset,cid) VALUES(?1,?2,?3,NULL,'inline@x')", params![A, entry, part])?;
        Ok(())
    }
    /// The search index's row for an entry, as index_dirty writes it (sender is name and address).
    fn indexed(db: &rusqlite::Connection, row_id: i64, sender: &str) -> Result<()> {
        db.execute("INSERT INTO mail_fts(rowid,sender,recipients,subject,body) VALUES(?1,?2,'','','')", params![row_id, sender])?;
        Ok(())
    }

    #[test]
    fn files_newest_first() -> Result<()> {
        let (dir, store) = setup()?;
        account(&store.db, A)?;
        conversation(&store.db, "c1", "Trip", 3000)?;
        entry(&store.db, 1, "c1", "m1", "Ana", "ana@x.test", 3000)?;
        part(&store.db, "m1", "1", "application/pdf", Some("later.pdf"), 100)?;
        entry(&store.db, 2, "c1", "m2", "Bo", "bo@x.test", 2000)?;
        part(&store.db, "m2", "1", "text/plain", Some("draft.txt"), 20)?;
        entry(&store.db, 3, "c1", "m3", "Me", "ME@x.test", 1000)?;
        part(&store.db, "m3", "1.10", "image/png", Some("../shot.png"), 4096)?;
        part(&store.db, "m3", "1.2", "text/csv", Some("rows.csv"), 10)?;
        // A fetched file is exact (its own bytes, and the type its bytes say); before that the
        // part's size may be an estimate.
        store.db.execute("INSERT INTO attachment_cache VALUES(?1,'m2','1','f',77,'text/plain',1)", [A])?;
        store.db.execute("INSERT INTO part_size_estimate VALUES(?1,'m1','1')", [A])?;
        let page = store.files_page(&Parsed::default(), "@everywhere", None, None, 10, true)?;
        let got: Vec<(&str, &str)> = page.files.iter().map(|f| (f.message.as_str(), f.part.as_str())).collect();
        assert_eq!(got, [("m1", "1"), ("m2", "1"), ("m3", "1.10"), ("m3", "1.2")]);
        assert_eq!(page.total, 4);
        assert!(!page.capped);
        assert!(page.next.is_none());
        let first = &page.files[0];
        assert_eq!(first.key.account, A);
        assert_eq!(first.key.id, "c1");
        assert_eq!(first.name, "later.pdf");
        assert_eq!(first.original_name, None);
        assert_eq!(first.mime, "application/pdf");
        assert_eq!(first.size, 100);
        assert!(first.size_estimated);
        assert!(!first.cached);
        assert_eq!(first.date_ms, 3000);
        assert_eq!(first.from, "Ana");
        assert_eq!(first.address.as_deref(), Some("ana@x.test"));
        assert!(!first.from_me);
        assert_eq!(first.subject, "Trip");
        let fetched = &page.files[1];
        assert!(fetched.cached);
        assert!(!fetched.size_estimated);
        assert_eq!(fetched.size, 77);
        assert_eq!(fetched.detected.as_deref(), Some("text/plain"));
        let odd = &page.files[2];
        assert_eq!(odd.name, "shot.png");
        assert_eq!(odd.original_name.as_deref(), Some("../shot.png"));
        assert!(odd.from_me);
        drop(store);
        let _gone = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn files_page_through_each_once() -> Result<()> {
        let (dir, store) = setup()?;
        account(&store.db, A)?;
        conversation(&store.db, "c1", "Trip", 7000)?;
        for i in 1..=7 {
            entry(&store.db, i, "c1", &format!("m{i}"), "Ana", "ana@x.test", i * 1000)?;
            part(&store.db, &format!("m{i}"), "1", "text/plain", Some(&format!("f{i}.txt")), i)?;
        }
        let mut seen = vec![];
        let mut lengths = vec![];
        let mut after: Option<String> = None;
        loop {
            let page = store.files_page(&Parsed::default(), "@everywhere", None, after.as_deref(), 2, false)?;
            lengths.push(page.files.len());
            seen.extend(page.files.iter().map(|f| f.message.clone()));
            match page.next {
                Some(n) => after = Some(n),
                None => break,
            }
        }
        assert_eq!(lengths, [2, 2, 2, 1]);
        assert_eq!(seen, ["m7", "m6", "m5", "m4", "m3", "m2", "m1"]);
        drop(store);
        let _gone = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn files_exclude_bodies_pictures_signatures_and_encrypted() -> Result<()> {
        let (dir, store) = setup()?;
        account(&store.db, A)?;
        conversation(&store.db, "c1", "Trip", 2000)?;
        entry(&store.db, 1, "c1", "m1", "Ana", "ana@x.test", 1000)?;
        part(&store.db, "m1", "1", "application/pdf", Some("kept.pdf"), 1000)?;
        // A body part: no file name (an empty one is no name either).
        part(&store.db, "m1", "2", "text/plain", None, 1000)?;
        part(&store.db, "m1", "3", "text/plain", Some(""), 1000)?;
        // A small picture the message shows in place is not a file; a big one is, and so is a
        // small one nothing refers to.
        part(&store.db, "m1", "4", "image/png", Some("logo.png"), 4096)?;
        descriptor(&store.db, "m1", "4")?;
        part(&store.db, "m1", "5", "image/png", Some("photo.png"), 24576)?;
        descriptor(&store.db, "m1", "5")?;
        part(&store.db, "m1", "6", "image/png", Some("loose.png"), 4096)?;
        // Signatures: by type and by name.
        part(&store.db, "m1", "7", "application/pgp-signature", Some("signature.asc"), 1)?;
        part(&store.db, "m1", "8", "application/octet-stream", Some("SMIME.P7S"), 1)?;
        // An encrypted message's parts, named files or not.
        entry(&store.db, 2, "c1", "m2", "Bo", "bo@x.test", 2000)?;
        part(&store.db, "m2", "1", "application/pdf", Some("secret.pdf"), 1)?;
        store.db.execute("INSERT INTO entry_problem(a,entry,reason) VALUES(?1,'m2','encrypted')", [A])?;
        let page = store.files_page(&Parsed::default(), "@everywhere", None, None, 10, true)?;
        let names: Vec<&str> = page.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["kept.pdf", "photo.png", "loose.png"]);
        assert_eq!(page.total, 3);
        assert!(!page.capped);
        drop(store);
        let _gone = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn files_of_one_conversation() -> Result<()> {
        let (dir, store) = setup()?;
        account(&store.db, A)?;
        conversation(&store.db, "c1", "Work", 2000)?;
        conversation(&store.db, "c2", "Home", 1000)?;
        entry(&store.db, 1, "c1", "m1", "Ana", "ana@x.test", 2000)?;
        part(&store.db, "m1", "1", "text/plain", Some("work.txt"), 1)?;
        entry(&store.db, 2, "c2", "m2", "Bo", "bo@x.test", 1000)?;
        part(&store.db, "m2", "1", "text/plain", Some("home.txt"), 1)?;
        part(&store.db, "m2", "2", "application/pdf", Some("home.pdf"), 1)?;
        // A search that finds nothing and a scope that holds nothing: a conversation's files
        // are its own.
        let page = store.files_page(&parse("from:nobody@x.test", 0, 0), "@live", Some((A, "c2")), None, 10, true)?;
        let names: Vec<&str> = page.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["home.txt", "home.pdf"]);
        assert_eq!(page.files[0].key.id, "c2");
        assert_eq!(page.files[0].subject, "Home");
        assert_eq!(page.total, 2);
        assert!(!page.capped);
        assert!(page.next.is_none());
        drop(store);
        let _gone = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn files_from_a_sender() -> Result<()> {
        let (dir, store) = setup()?;
        account(&store.db, A)?;
        conversation(&store.db, "c1", "Trip", 2000)?;
        entry(&store.db, 1, "c1", "m1", "Bo", "bo@x.test", 2000)?;
        part(&store.db, "m1", "1", "text/plain", Some("bo.txt"), 1)?;
        entry(&store.db, 2, "c1", "m2", "Ana", "ana@x.test", 1000)?;
        part(&store.db, "m2", "1", "application/pdf", Some("ana.pdf"), 1)?;
        indexed(&store.db, 1, "Bo bo@x.test")?;
        indexed(&store.db, 2, "Ana ana@x.test")?;
        let page = store.files_page(&parse("from:ana@x.test", 0, 0), "@everywhere", None, None, 10, true)?;
        let names: Vec<&str> = page.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["ana.pdf"]);
        assert_eq!(page.total, 1);
        assert!(!page.capped);
        assert!(page.next.is_none());
        drop(store);
        let _gone = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn mailbox_names_are_literal_in_mail_and_file_search() -> Result<()> {
        let (dir, store) = setup()?;
        account(&store.db, A)?;
        for (row, name) in [(1, "R_D"), (2, "R_D/2026"), (3, "R&D/2026"), (4, "50%/2026"), (5, "500/2026")] {
            // One message and one file per mailbox.
            store.db.execute("INSERT INTO collections VALUES(?1,?2,?2,'custom')", params![A, name])?;
            conversation(&store.db, name, name, row)?;
            entry(&store.db, row, name, name, "Ana", "ana@x.test", row)?;
            part(&store.db, name, "1", "text/plain", Some("report.txt"), 1)?;
            store.db.execute("INSERT INTO memberships VALUES(?1,?2,?2)", params![A, name])?;
        }
        for (query, expected) in [("in:r_d", vec!["R_D/2026", "R_D"]), ("label:50%", vec!["50%/2026"])] {
            let p = parse(query, 0, 0);
            let mail = store.search_all(&p, "@everywhere", 0)?;
            assert!(mail.rejected.is_empty());
            assert_eq!(mail.hits.iter().map(|h| h.conversation.as_str()).collect::<Vec<_>>(), expected, "{query}");
            let files = store.files_page(&p, "@everywhere", None, None, 10, true)?;
            assert_eq!(files.files.iter().map(|f| f.message.as_str()).collect::<Vec<_>>(), expected, "{query}");
        }
        let p = parse("in:r%d", 0, 0);
        let unknown = store.search_all(&p, "@everywhere", 0)?;
        assert_eq!(unknown.rejected, [("in:r%d".to_owned(), "noSuchMailbox")]);
        assert_eq!(store.files_page(&p, "@everywhere", None, None, 10, true)?.total, 5);
        drop(store);
        let _gone = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn files_filters_narrow() -> Result<()> {
        let (dir, store) = setup()?;
        account(&store.db, A)?;
        store.db.execute("INSERT INTO collections VALUES(?1,'b1','Receipts','custom')", [A])?;
        conversation(&store.db, "c1", "Trip", 2000)?;
        entry(&store.db, 1, "c1", "m1", "Ana", "ana@x.test", 2000)?;
        part(&store.db, "m1", "1", "application/pdf", Some("in.pdf"), 1)?;
        entry(&store.db, 2, "c1", "m2", "Bo", "bo@x.test", 1000)?;
        part(&store.db, "m2", "1", "application/pdf", Some("out.pdf"), 1)?;
        store.db.execute("INSERT INTO memberships VALUES(?1,'m1','b1')", [A])?;
        let page = store.files_page(&parse("in:Receipts is:read after:1970-01-01", 0, 0), "@everywhere", None, None, 10, true)?;
        let names: Vec<&str> = page.files.iter().map(|f| f.name.as_str()).collect();
        assert_eq!(names, ["in.pdf"]);
        // An in: that names no mailbox narrows nothing; a filter nothing meets finds none.
        let page = store.files_page(&parse("in:nosuchbox", 0, 0), "@everywhere", None, None, 10, true)?;
        assert_eq!(page.files.len(), 2);
        let page = store.files_page(&parse("is:unread", 0, 0), "@everywhere", None, None, 10, true)?;
        assert!(page.files.is_empty());
        assert_eq!(page.total, 0);
        // A search for messages without attachments: the browser lists files, so none.
        let mut p = Parsed::default();
        p.filters.attachment = Some(false);
        assert!(store.files_page(&p, "@everywhere", None, None, 10, true)?.files.is_empty());
        drop(store);
        let _gone = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn files_read_without_the_optional_tables() -> Result<()> {
        let (dir, store) = setup()?;
        account(&store.db, A)?;
        conversation(&store.db, "c1", "Trip", 1000)?;
        entry(&store.db, 1, "c1", "m1", "Ana", "ana@x.test", 1000)?;
        part(&store.db, "m1", "1", "application/pdf", Some("kept.pdf"), 100)?;
        store.db.execute("INSERT INTO part_size_estimate VALUES(?1,'m1','1')", [A])?;
        // A profile from before these: no cache and no problem to leave a file out for.
        store.db.execute_batch("DROP TABLE attachment_cache; DROP TABLE entry_problem")?;
        let page = store.files_page(&Parsed::default(), "@everywhere", None, None, 10, true)?;
        assert_eq!(page.files.len(), 1);
        let file = &page.files[0];
        assert_eq!(file.name, "kept.pdf");
        assert_eq!(file.size, 100);
        assert!(file.size_estimated);
        assert!(!file.cached);
        assert_eq!(file.detected, None);
        drop(store);
        let _gone = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn files_count_caps_at_five_thousand() -> Result<()> {
        let (dir, store) = setup()?;
        account(&store.db, A)?;
        conversation(&store.db, "c1", "Trip", 1)?;
        entry(&store.db, 1, "c1", "m1", "Ana", "ana@x.test", 1)?;
        let tx = store.db.unchecked_transaction()?;
        for i in 1..=FILES_TOTAL_CAP {
            part(&tx, "m1", &format!("{i:05}"), "application/pdf", Some(&format!("f{i}.pdf")), 1)?;
        }
        tx.commit()?;
        // Exactly the cap is a count, not "more".
        let page = store.files_page(&Parsed::default(), "@everywhere", None, None, 3, true)?;
        assert_eq!(page.files.len(), 3);
        assert_eq!(page.total, FILES_TOTAL_CAP);
        assert!(!page.capped);
        assert!(page.next.is_some());
        // One more is "more than 5,000", and the total stays at the cap.
        part(&store.db, "m1", "99999", "application/pdf", Some("one-more.pdf"), 1)?;
        let page = store.files_page(&Parsed::default(), "@everywhere", None, None, 3, true)?;
        assert_eq!(page.files.len(), 3);
        assert_eq!(page.total, FILES_TOTAL_CAP);
        assert!(page.capped);
        drop(store);
        let _gone = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn files_cursor_must_parse() -> Result<()> {
        let (dir, store) = setup()?;
        let bad = store.files_page(&Parsed::default(), "@everywhere", None, Some("not a cursor"), 2, false);
        assert!(matches!(bad, Err(Error::Invalid("filesCursor"))));
        drop(store);
        let _gone = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    /// Times the browser's queries on a real profile of many files: INBOX_FILES_PROFILE is its
    /// folder; without it this does nothing (run it with --ignored).
    #[test]
    #[ignore = "reads INBOX_FILES_PROFILE"]
    fn files_at_scale() -> Result<()> {
        let Ok(dir) = std::env::var("INBOX_FILES_PROFILE") else {
            return Ok(());
        };
        let store = Store::open(std::path::Path::new(&dir), false)?;
        let p = Parsed::default();
        let within = |what: &str, t: std::time::Duration| {
            println!("files: {what} {t:?}");
            assert!(t < std::time::Duration::from_millis(250), "{what} took {t:?}");
        };
        let t = std::time::Instant::now();
        let live = store.files_page(&p, "@live", None, None, 200, true)?;
        within("first page @live", t.elapsed());
        let t = std::time::Instant::now();
        let everywhere = store.files_page(&p, "@everywhere", None, None, 200, true)?;
        within("first page @everywhere", t.elapsed());
        let t = std::time::Instant::now();
        let second = store.files_page(&p, "@live", None, live.next.as_deref(), 200, false)?;
        within("second page @live", t.elapsed());
        let Some(newest) = live.files.first().or(everywhere.files.first()) else {
            return Err(Error::Invalid("no files in the profile"));
        };
        let sender = newest.address.clone().unwrap_or_else(|| newest.from.clone());
        let t = std::time::Instant::now();
        let from = store.files_page(&parse(&format!("from:\"{sender}\""), 0, 0), "@live", None, None, 200, true)?;
        within("a from: search", t.elapsed());
        let t = std::time::Instant::now();
        let conversation = store.files_page(&p, "@live", Some((newest.key.account.as_str(), newest.key.id.as_str())), None, 200, true)?;
        within("the newest file's conversation", t.elapsed());
        println!(
            "files: {} in @live ({} counted), {} in @everywhere, {} more; {} from {sender}; {} in {}",
            live.files.len(),
            live.total,
            everywhere.files.len(),
            second.files.len(),
            from.files.len(),
            conversation.files.len(),
            newest.key.id
        );
        Ok(())
    }
}
