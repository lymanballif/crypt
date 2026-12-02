//! Mail search over sender, recipients, subject and body text, ranked people and subjects above
//! body text and recent above old, with the operators a person tries (from:, to:, subject:,
//! has:attachment, is:unread, is:starred, is:read, in:, before:, after:, older_than:,
//! newer_than:), phrases, prefix matching for the word being typed, a total, paging and match
//! ranges for highlighting. CJK text is indexed one character per token so any run matches;
//! diacritics fold; emoji and other symbols separate words.
use crate::{Result, Store};
use rusqlite::{OptionalExtension, params};

/// Index version: raise to rebuild every profile's search index once.
const SEARCH_INDEX: i64 = 3;
/// Messages indexed per writer transaction; the rest follow in later ones.
pub const INDEX_BATCH: usize = 2000;

fn cjk(c: char) -> bool {
    matches!(c as u32,
        0x3040..=0x30FF | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0x20000..=0x2FA1F | 0x1100..=0x11FF | 0x3130..=0x318F)
}
fn emoji(c: char) -> bool {
    matches!(c as u32, 0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0x2B00..=0x2BFF)
}
/// Text as the index sees it: CJK characters spaced apart, each emoji as a word of its code
/// point ("u1f389"), everything else unchanged (the tokenizer folds case and diacritics and
/// splits on symbols).
pub fn index_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    for c in s.chars() {
        if emoji(c) {
            out.push_str(&format!(" u{:x} ", c as u32));
        } else if cjk(c) {
            out.push(' ');
            out.push(c);
            out.push(' ');
        } else if c.is_control() {
            out.push(' ');
        } else {
            out.push(c);
        }
    }
    out
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Filters {
    pub from: Vec<String>,
    pub to: Vec<String>,
    pub subject: Vec<String>,
    pub attachment: Option<bool>,
    pub unread: Option<bool>,
    pub starred: Option<bool>,
    /// in:NAME: a mailbox name, path or role word (inbox, sent, drafts, spam, trash, starred).
    pub mailbox: Vec<String>,
    pub before_ms: Option<i64>,
    pub after_ms: Option<i64>,
    /// filename:VALUE: an attachment whose file name holds it ("pdf", "invoice"), lowercased.
    pub filename: Vec<String>,
    /// is:unanswered (someone's waiting on the person) or is:waiting (the person on someone).
    pub waiting: Option<crate::know::Waiting>,
}
/// A parsed query: FTS terms (each a word, a phrase, or the prefix being typed), and filters.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Parsed {
    /// (text, phrase, prefix)
    pub terms: Vec<(String, bool, bool)>,
    pub filters: Filters,
    /// Every word, for highlighting.
    pub words: Vec<String>,
    /// Operators that were not used, with why: (the token, "badDate" | "badAge" | "unknownIs" |
    /// "unknownHas" | "noSuchMailbox" | "orNeedsText").
    pub rejected: Vec<(String, &'static str)>,
    /// The text parts in the order typed, each with whether an OR joins it to the one before:
    /// (kind, index into terms or the filter's list). Words, phrases, from:, to: and subject:
    /// can be OR'ed; other filters always narrow.
    pub order: Vec<(Part, usize, bool)>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Part {
    Term,
    From,
    To,
    Subject,
}
/// Local midnight of a YYYY-MM-DD (or YYYY/MM/DD) date as UTC milliseconds.
fn day_ms(v: &str, offset_ms: i64) -> Option<i64> {
    let mut it = v.split(['-', '/']).map(|p| p.parse::<i64>().ok());
    let (y, m, d) = (it.next()??, it.next()??, it.next()??);
    if it.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&d) || !(1900..=9999).contains(&y) {
        return None;
    }
    // Days from 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400_000 - offset_ms)
}
fn age_ms(v: &str) -> Option<i64> {
    let (n, unit) = v.split_at(v.find(|c: char| !c.is_ascii_digit())?);
    let n: i64 = n.parse().ok()?;
    let day = 86_400_000i64;
    n.checked_mul(match unit { "d" => day, "w" => 7 * day, "m" => 30 * day, "y" => 365 * day, "h" => day / 24, _ => return None })
}
/// Split a query like Gmail's: quoted phrases, operator:value (value may be quoted), and words.
pub fn parse(q: &str, now_ms: i64, offset_ms: i64) -> Parsed {
    let mut p = Parsed::default();
    let mut in_quotes = false;
    let tokens: Vec<&str> = q
        .split(|c: char| {
            if c == '"' {
                in_quotes = !in_quotes;
            }
            !in_quotes && c.is_whitespace()
        })
        .filter(|t| !t.trim_matches('"').is_empty())
        .collect();
    let last = tokens.len().saturating_sub(1);
    let typing = !q.ends_with(char::is_whitespace) && !q.ends_with('"');
    // "a OR b" (upper case, as Gmail): the next text part joins the one before with OR.
    let mut or_next = false;
    for (n, raw) in tokens.into_iter().enumerate() {
        if raw == "OR" && n != last {
            if p.order.is_empty() {
                p.rejected.push((raw.to_owned(), "orNeedsText"));
            } else {
                or_next = true;
            }
            continue;
        }
        let joined = std::mem::take(&mut or_next);
        let before = (p.terms.len(), p.filters.from.len(), p.filters.to.len(), p.filters.subject.len());
        // Only an unquoted field name introduces an operator.
        let op = raw.split_once(':').filter(|(k, v)| !v.trim_matches('"').is_empty() && k.chars().all(|c| c.is_ascii_alphabetic() || c == '_'));
        let tok = raw.replace('"', "");
        if let Some((k, v)) = op {
            let v = v.replace('"', "");
            let f = &mut p.filters;
            match k.to_ascii_lowercase().as_str() {
                "from" => f.from.push(v.to_lowercase()),
                "to" | "cc" => f.to.push(v.to_lowercase()),
                "subject" => {
                    p.words.push(v.clone());
                    f.subject.push(v.to_lowercase())
                }
                "has" if v.eq_ignore_ascii_case("attachment") || v.eq_ignore_ascii_case("attachments") => f.attachment = Some(true),
                "has" => p.rejected.push((tok.clone(), "unknownHas")),
                "filename" => {
                    f.attachment = Some(true);
                    f.filename.push(v.to_lowercase())
                }
                "is" => match v.to_ascii_lowercase().as_str() {
                    "unread" => f.unread = Some(true),
                    "read" => f.unread = Some(false),
                    "starred" => f.starred = Some(true),
                    "unstarred" => f.starred = Some(false),
                    "unanswered" => f.waiting = Some(crate::know::Waiting::OnYou),
                    "waiting" => f.waiting = Some(crate::know::Waiting::OnThem),
                    _ => p.rejected.push((tok.clone(), "unknownIs")),
                },
                "in" | "label" => f.mailbox.push(v.to_lowercase()),
                "before" | "after" => match day_ms(&v, offset_ms) {
                    Some(d) if k.eq_ignore_ascii_case("before") => f.before_ms = Some(d),
                    Some(d) => f.after_ms = Some(d),
                    None => p.rejected.push((tok.clone(), "badDate")),
                },
                "older_than" | "newer_than" => match age_ms(&v) {
                    Some(a) if k.eq_ignore_ascii_case("older_than") => f.before_ms = Some(now_ms - a),
                    Some(a) => f.after_ms = Some(now_ms - a),
                    None => p.rejected.push((tok.clone(), "badAge")),
                },
                // An unknown operator is just words.
                _ => {
                    p.words.push(tok.clone());
                    p.terms.push((tok.clone(), false, false));
                }
            }
            let after = (p.terms.len(), p.filters.from.len(), p.filters.to.len(), p.filters.subject.len());
            let part = if after.0 > before.0 {
                Some((Part::Term, before.0))
            } else if after.1 > before.1 {
                Some((Part::From, before.1))
            } else if after.2 > before.2 {
                Some((Part::To, before.2))
            } else if after.3 > before.3 {
                Some((Part::Subject, before.3))
            } else {
                None
            };
            match part {
                Some((k, i)) => p.order.push((k, i, joined)),
                // OR next to a filter that can't be OR'ed (is:, has:, in:, dates): it narrows.
                None if joined => p.rejected.push((tok, "orNeedsText")),
                None => {}
            }
            continue;
        }
        p.words.push(tok.clone());
        let quoted = raw.contains('"');
        let prefix = n == last && typing && !quoted;
        p.order.push((Part::Term, p.terms.len(), joined));
        p.terms.push((tok, quoted, prefix));
    }
    p
}
/// FTS5 MATCH text for the parsed terms: each term's words (CJK spaced) as a quoted phrase, the
/// one being typed as a prefix. None when nothing is left to match (filters only).
pub fn match_expr(p: &Parsed) -> Option<String> {
    let words_of = |v: &str| -> Vec<String> { index_text(v).split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(|w| w.replace('"', "")).collect() };
    // from:, to: and subject: match their own column, diacritic-folded, as a prefix.
    let column = |col: &str, v: &str| -> Option<String> {
        let words = words_of(v);
        (!words.is_empty()).then(|| format!("{{{col}}} : \"{}\"*", words.join(" ")))
    };
    let term = |(t, _phrase, prefix): &(String, bool, bool)| -> Option<String> {
        let words = words_of(t);
        if words.is_empty() {
            return None;
        }
        let phrase = format!("\"{}\"", words.join(" "));
        // A prefix applies to the last word of the term being typed (not to a lone CJK char).
        Some(if *prefix && !words.last().is_some_and(|w| w.chars().all(cjk)) { format!("{phrase}*") } else { phrase })
    };
    // In the order typed, OR binding the parts it joins, AND between the groups.
    let mut groups: Vec<Vec<String>> = vec![];
    for (k, i, joined) in &p.order {
        let e = match k {
            Part::Term => p.terms.get(*i).and_then(term),
            Part::From => p.filters.from.get(*i).and_then(|v| column("sender", v)),
            Part::To => p.filters.to.get(*i).and_then(|v| column("recipients", v)),
            Part::Subject => p.filters.subject.get(*i).and_then(|v| column("subject", v)),
        };
        let Some(e) = e else { continue };
        match groups.last_mut() {
            Some(g) if *joined => g.push(e),
            _ => groups.push(vec![e]),
        }
    }
    let parts: Vec<String> = groups.into_iter().map(|g| if g.len() == 1 { g.into_iter().next().unwrap_or_default() } else { format!("({})", g.join(" OR ")) }).collect();
    (!parts.is_empty()).then(|| parts.join(" AND "))
}
/// One conversation hit: its key and the best rank of its messages.
#[derive(Clone, Debug)]
pub struct Hit {
    pub account: String,
    pub conversation: String,
}
pub struct HitPage {
    /// in: values that name no mailbox (dropped from the query), as (token, "noSuchMailbox").
    pub rejected: Vec<(String, &'static str)>,
    pub hits: Vec<Hit>,
    /// Matching conversations, counted up to TOTAL_CAP.
    pub total: usize,
    /// More than TOTAL_CAP match: show "more than 1,000".
    pub capped: bool,
}
/// Totals are exact up to this many conversations.
pub const TOTAL_CAP: usize = 1000;
impl Store {
    pub fn init_search(&self) -> Result<()> {
        // The first search index (entry_fts) is no longer read: its space and writes go.
        self.db.execute_batch("DROP TRIGGER IF EXISTS remove_search; DROP TABLE IF EXISTS entry_fts;")?;
        // Index 3 is contentless (it keeps no copy of the text: search needs only matches and
        // ranks; excerpts come from the messages): about a fifth of a profile at 200,000 messages.
        let built: Option<i64> = if self.db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='search_index')", [], |r| r.get::<_, bool>(0))? {
            self.db.query_row("SELECT v FROM search_index", [], |r| r.get(0)).optional()?
        } else {
            None
        };
        if built != Some(SEARCH_INDEX) {
            self.db.execute_batch("DROP TABLE IF EXISTS mail_fts;")?;
        }
        self.db.execute_batch(
            "CREATE VIRTUAL TABLE IF NOT EXISTS mail_fts USING fts5(sender,recipients,subject,body,content='',contentless_delete=1,tokenize='unicode61 remove_diacritics 2',prefix='1 2 3');
             CREATE TABLE IF NOT EXISTS search_index(v INTEGER NOT NULL);
             CREATE TABLE IF NOT EXISTS search_dirty(row INTEGER PRIMARY KEY);
             CREATE TRIGGER IF NOT EXISTS search_entry_i AFTER INSERT ON entries BEGIN INSERT OR IGNORE INTO search_dirty VALUES(new.row_id); END;
             CREATE TRIGGER IF NOT EXISTS search_entry_d AFTER DELETE ON entries BEGIN DELETE FROM mail_fts WHERE rowid=old.row_id; DELETE FROM search_dirty WHERE row=old.row_id; END;
             CREATE TRIGGER IF NOT EXISTS search_entry_u AFTER UPDATE OF conversation,preview ON entries BEGIN INSERT OR IGNORE INTO search_dirty VALUES(new.row_id); END;
             CREATE TRIGGER IF NOT EXISTS search_part_u AFTER UPDATE OF readable ON parts BEGIN INSERT OR IGNORE INTO search_dirty SELECT row_id FROM entries WHERE (a,id)=(new.a,new.entry); END;",
        )?;
        let v: Option<i64> = self.db.query_row("SELECT v FROM search_index", [], |r| r.get(0)).optional()?;
        if v != Some(SEARCH_INDEX) {
            let tx = self.db.unchecked_transaction()?;
            tx.execute("INSERT OR IGNORE INTO search_dirty SELECT row_id FROM entries", [])?;
            tx.execute("DELETE FROM search_index", [])?;
            tx.execute("INSERT INTO search_index VALUES(?1)", [SEARCH_INDEX])?;
            tx.commit()?;
        }
        Ok(())
    }
    /// Index up to INDEX_BATCH changed messages in the caller's transaction. Returns how many
    /// are still waiting.
    pub(crate) fn index_dirty(tx: &rusqlite::Transaction<'_>) -> Result<usize> {
        if !tx.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='search_dirty')", [], |r| r.get::<_, bool>(0))? {
            return Ok(0);
        }
        let rows = tx
            .prepare("SELECT row FROM search_dirty ORDER BY row DESC LIMIT ?1")?
            .query_map([INDEX_BATCH as i64], |r| r.get::<_, i64>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut read = tx.prepare(
            "SELECT e.author||' '||coalesce(e.endpoint,''),
               (SELECT group_concat(r.name||' '||coalesce(r.endpoint,''),' ') FROM recipients r WHERE (r.a,r.entry)=(e.a,e.id)),
               c.title,
               coalesce((SELECT substr(readable,1,65536) FROM parts p WHERE (p.a,p.entry)=(e.a,e.id) AND p.readable IS NOT NULL ORDER BY p.mime='text/plain' DESC LIMIT 1),e.preview)
             FROM entries e JOIN conversations c ON (c.a,c.id)=(e.a,e.conversation) WHERE e.row_id=?1",
        )?;
        for row in &rows {
            tx.execute("DELETE FROM mail_fts WHERE rowid=?1", [row])?;
            if let Some((s, r, t, b)) = read
                .query_row([row], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)))
                .optional()?
            {
                tx.execute(
                    "INSERT INTO mail_fts(rowid,sender,recipients,subject,body) VALUES(?1,?2,?3,?4,?5)",
                    params![row, index_text(&s), index_text(&r.unwrap_or_default()), index_text(&t), index_text(&b)],
                )?;
            }
            tx.execute("DELETE FROM search_dirty WHERE row=?1", [row])?;
        }
        Ok(tx.query_row("SELECT count(*) FROM search_dirty", [], |r| r.get(0))?)
    }
    /// Index one batch of waiting messages in its own transaction (idle drain).
    pub fn index_some(&mut self) -> Result<usize> {
        let tx = self.db.transaction()?;
        let left = Self::index_dirty(&tx)?;
        tx.commit()?;
        Ok(left)
    }
    pub fn search_backlog(&self) -> Result<usize> {
        if !self.db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='search_dirty')", [], |r| r.get::<_, bool>(0))? {
            return Ok(0);
        }
        Ok(self.db.query_row("SELECT count(*) FROM search_dirty", [], |r| r.get(0))?)
    }
    /// Conversations matching a parsed query in a scope ("@live" for everything not in spam or
    /// trash, "@everywhere" for all mail, or any list scope), best first, one page, with the total.
    pub fn search_page(&self, p: &Parsed, scope: &str, offset: usize, limit: usize, now_ms: i64) -> Result<HitPage> {
        self.search_query(p, scope, offset, limit, now_ms, true)
    }
    /// Whether the words asked for are only the person's own: their names and addresses, in any
    /// account, whole words of them (an address being typed: its last word's beginning).
    pub fn names_the_person(&self, p: &Parsed) -> Result<bool> {
        let f = &p.filters;
        if p.terms.is_empty() || !(f.from.is_empty() && f.to.is_empty() && f.subject.is_empty()) {
            return Ok(false);
        }
        let pieces = |v: &str| -> Vec<String> { v.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(|w| w.chars().map(ranges_fold).collect()).collect() };
        let mut own = std::collections::BTreeSet::new();
        for a in self.catalog_accounts()? {
            for v in self.own_addresses(&a)? {
                own.extend(pieces(&v));
            }
            // A name of one or two words is a person's; a longer one ("The Print Shop Team")
            // holds words anyone might look for.
            own.extend(self.identities(&a)?.into_iter().map(|i| pieces(&i.name)).filter(|w| w.len() <= 2).flatten());
        }
        Ok(p.terms.iter().all(|(t, _, prefix)| {
            let words = pieces(t);
            let n = words.len();
            n > 0 && words.iter().enumerate().all(|(i, w)| own.contains(w) || *prefix && n > 1 && i + 1 == n && own.range(w.clone()..).next().is_some_and(|o| o.starts_with(w.as_str())))
        }))
    }
    /// The accounts shown (the demo's only while there is no other).
    fn catalog_accounts(&self) -> Result<Vec<String>> {
        Ok(self.db.prepare("SELECT id FROM accounts WHERE kind!='synthetic' OR NOT EXISTS(SELECT 1 FROM accounts WHERE kind!='synthetic')")?.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
    }
    /// The person's own addresses in every account, lowercased.
    pub fn every_own_address(&self) -> Result<std::collections::BTreeSet<String>> {
        let mut v = std::collections::BTreeSet::new();
        for a in self.catalog_accounts()? {
            v.extend(self.own_addresses(&a)?.into_iter().map(|x| x.trim().to_lowercase()));
        }
        Ok(v)
    }
    /// Every matching conversation in order, up to TOTAL_CAP (capped says more match): the
    /// snapshot a search pages through, so its order cannot move between pages.
    pub fn search_all(&self, p: &Parsed, scope: &str, now_ms: i64) -> Result<HitPage> {
        let mut page = self.search_query(p, scope, 0, TOTAL_CAP + 1, now_ms, false)?;
        page.capped = page.hits.len() > TOTAL_CAP;
        page.hits.truncate(TOTAL_CAP);
        page.total = page.hits.len();
        Ok(page)
    }
    fn search_query(&self, p: &Parsed, scope: &str, offset: usize, limit: usize, now_ms: i64, count: bool) -> Result<HitPage> {
        use rusqlite::types::Value;
        let mut rejected = vec![];
        let visible = "SELECT id FROM accounts WHERE kind!='synthetic' OR NOT EXISTS(SELECT 1 FROM accounts WHERE kind!='synthetic')";
        let mut args: Vec<Value> = vec![];
        let mut cond = vec![format!("e.a IN({visible})")];
        let account = scope.strip_prefix("@account:");
        if let Some(id) = account {
            args.push(Value::Text(id.to_owned()));
            cond.push("e.a=?1".into());
        }
        let scope = if account.is_some() { "@everywhere" } else { scope };
        let expr = match_expr(p);
        let fts = expr.is_some();
        // Short or filter-only queries are newest first; others rank by bm25 with the sender
        // (40) and subject (30) far above recipients (8) and body (1), scaled down with age
        // (half weight at a year), so a name or subject match beats a passing mention.
        // So is one that is only the person's own name or address: it is on all their mail, and
        // says nothing of which comes first.
        let short = !fts || p.terms.iter().all(|(t, _, prefix)| *prefix && t.chars().count() < 3) || self.names_the_person(p)?;
        // Only text decides the match (no filter or mailbox narrows it later), so the best
        // 20,000 text matches hold the first 1,000 conversations.
        let f0 = &p.filters;
        let plain = account.is_none() && f0.before_ms.is_none() && f0.after_ms.is_none() && f0.unread.is_none() && f0.starred.is_none() && f0.attachment.is_none() && f0.mailbox.is_empty() && f0.filename.is_empty() && f0.waiting.is_none() && matches!(scope, "@live" | "@everywhere");
        let mut with = String::new();
        if let Some(x) = &expr {
            args.push(Value::Text(x.clone()));
            with = format!(
                // Ranked: only the 20,000 best text matches go on to be joined, dated and grouped
                // (a common word at 500,000 messages took 340 ms; a page needs the best 1,000).
                "WITH m AS MATERIALIZED (SELECT rowid id,{} r FROM mail_fts WHERE mail_fts MATCH ?{}{}) ",
                if short { "0.0" } else { "bm25(mail_fts,40.0,8.0,30.0,1.0)" },
                args.len(),
                if short || !plain { "" } else { " ORDER BY r LIMIT 20000" }
            );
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
            cond.push(if u { "e.unread".into() } else { "NOT e.unread".into() });
        }
        if let Some(s) = f.starred {
            cond.push(if s { "e.starred".into() } else { "NOT e.starred".into() });
        }
        if f.attachment == Some(true) {
            cond.push("(EXISTS(SELECT 1 FROM parts p WHERE (p.a,p.entry)=(e.a,e.id) AND p.filename IS NOT NULL) OR EXISTS(SELECT 1 FROM mail_signals s WHERE (s.a,s.entry)=(e.a,e.id) AND s.bits&128) OR EXISTS(SELECT 1 FROM server_attachment g WHERE (g.a,g.entry)=(e.a,e.id)))".into());
        }
        if let Some(kind) = f.waiting {
            // The conversations waiting, as account and conversation joined by U+001F, in a JSON list.
            let keys: Vec<String> = self.waiting(kind, now_ms)?.into_iter().map(|(a, c, _)| format!("{a}\u{1f}{c}")).collect();
            args.push(Value::Text(serde_json::to_string(&keys).unwrap_or_else(|_| "[]".into())));
            cond.push(format!("(e.a||char(31)||e.conversation) IN (SELECT value FROM json_each(?{}))", args.len()));
        }
        for v in &f.filename {
            // instr: the value as typed, no pattern characters.
            args.push(Value::Text(v.clone()));
            cond.push(format!("EXISTS(SELECT 1 FROM parts p WHERE (p.a,p.entry)=(e.a,e.id) AND p.filename IS NOT NULL AND instr(lower(p.filename),?{})>0)", args.len()));
        }
        for v in &f.mailbox {
            let known: bool = self.db.query_row(
                "SELECT EXISTS(SELECT 1 FROM collections WHERE instr(lower(name)||'/',?1||'/')=1)",
                [v],
                |r| r.get(0),
            )?;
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
            if !known && role.is_none() {
                rejected.push((format!("in:{v}"), "noSuchMailbox"));
                continue;
            }
            args.push(Value::Text(v.clone()));
            let n = args.len();
            cond.push(format!(
                "EXISTS(SELECT 1 FROM memberships m2 JOIN collections b ON (b.a,b.id)=(m2.a,m2.box) WHERE (m2.a,m2.entry)=(e.a,e.id) AND (instr(lower(b.name)||'/',?{n}||'/')=1{}))",
                role.map(|r| format!(" OR b.role='{r}'")).unwrap_or_default()
            ));
        }
        // Scope: a list scope narrows to its conversations; "@everywhere" keeps spam and trash.
        // Drive from the FTS matches and look entries up by row (never the other way round).
        let filt = cond.join(" AND ");
        // A short query that few messages match is cheaper to drive from its matches.
        let few = match &expr {
            Some(x) if short => self.db.query_row("SELECT count(*) FROM (SELECT 1 FROM mail_fts WHERE mail_fts MATCH ?1 LIMIT 5000)", [x], |r| r.get::<_, usize>(0))? < 5000,
            _ => false,
        };
        let (count_sql, page_sql) = if short && !few {
            // Newest first: walk conversations by date and stop at the page (or the cap).
            let matched = if fts { " AND e.row_id IN (SELECT id FROM m)" } else { "" };
            let walk = if scope == "@everywhere" {
                format!("SELECT c.a,c.id,c.last_ms d FROM conversations c INDEXED BY by_date WHERE EXISTS(SELECT 1 FROM entries e WHERE (e.a,e.conversation)=(c.a,c.id){matched} AND {filt}) ORDER BY c.last_ms DESC,c.a,c.id")
            } else {
                args.push(Value::Text(scope.to_string()));
                let n = args.len();
                format!("SELECT x.a,x.id,x.date d FROM scope_slot x INDEXED BY slot_date CROSS JOIN conversations c ON (c.a,c.id)=(x.a,x.id) WHERE x.scope=?{n} AND EXISTS(SELECT 1 FROM entries e WHERE (e.a,e.conversation)=(x.a,x.id){matched} AND {filt}) ORDER BY x.date DESC,x.a,x.id")
            };
            (format!("{with}SELECT count(*) FROM ({walk} LIMIT {})", TOTAL_CAP + 1), format!("{with}{walk} LIMIT ?L OFFSET ?O"))
        } else {
            let mut cond = cond.clone();
            if scope != "@everywhere" {
                args.push(Value::Text(scope.to_string()));
                cond.push(format!("EXISTS(SELECT 1 FROM scope_slot x WHERE (x.scope,x.a,x.id)=(?{},e.a,e.conversation))", args.len()));
            }
            let filt = cond.join(" AND ");
            args.push(Value::Integer(now_ms));
            let now = args.len();
            // Drive from the FTS matches and look entries up by row (never the other way round).
            let base = format!(
                "SELECT e.a,e.conversation,-min(m.r/(1.0+max(0,?{now}-e.date_ms)/31536000000.0)) s,max(e.date_ms) d FROM m CROSS JOIN entries e ON e.row_id=m.id CROSS JOIN conversations c ON (c.a,c.id)=(e.a,e.conversation) WHERE {filt} GROUP BY e.a,e.conversation"
            );
            (format!("{with}SELECT count(*) FROM ({base} LIMIT {})", TOTAL_CAP + 1), format!("{with}SELECT a,conversation FROM ({base}) ORDER BY s DESC,d DESC,a,conversation LIMIT ?L OFFSET ?O"))
        };
        let counted: usize = if count { self.db.query_row(&count_sql, rusqlite::params_from_iter(args.iter()), |r| r.get(0))? } else { 0 };
        args.push(Value::Integer(limit as i64));
        let page_sql = page_sql.replace("?L", &format!("?{}", args.len()));
        args.push(Value::Integer(offset as i64));
        let page_sql = page_sql.replace("?O", &format!("?{}", args.len()));
        let hits = self
            .db
            .prepare(&page_sql)?
            .query_map(rusqlite::params_from_iter(args.iter()), |r| Ok(Hit { account: r.get(0)?, conversation: r.get(1)? }))?
            .collect::<rusqlite::Result<_>>()?;
        Ok(HitPage { rejected, hits, total: counted.min(TOTAL_CAP), capped: counted > TOTAL_CAP })
    }
    /// Why a conversation matched beyond its row: the people whose address matches a word
    /// (name, address, ranges in the address), and a short excerpt of the first message body
    /// that matches, with its ranges.
    /// Find in one conversation: each message, oldest first, with where `words` fall in its
    /// sender and in its text (the reader's: the first 64 KB of its readable part), and
    /// whether its text is here at all (an unopened message is searched by its preview only).
    #[allow(clippy::type_complexity)]
    /// Find in one conversation as the search finds messages: every term (a word, or a phrase's
    /// words in a row), the parts typed with OR in one group; a term in the sender or the body,
    /// from: in the sender only (to: and subject: are left out: the subject is every message's,
    /// and would match them all). Ranges mark what matched.
    pub fn conversation_find(&self, a: &str, conversation: &str, p: &Parsed) -> Result<Vec<(String, Vec<(usize, usize)>, Vec<(usize, usize)>, bool)>> {
        // (term, may be in the body), grouped: OR within a group, AND between groups.
        let mut groups: Vec<Vec<(String, bool)>> = vec![];
        for (k, i, joined) in &p.order {
            let t = match k {
                Part::Term => p.terms.get(*i).map(|t| (t.0.clone(), true)),
                Part::From => p.filters.from.get(*i).map(|v| (v.clone(), false)),
                Part::To | Part::Subject => None,
            };
            let Some(t) = t else { continue };
            match groups.last_mut() {
                Some(g) if *joined => g.push(t),
                _ => groups.push(vec![t]),
            }
        }
        groups.retain(|g| g.iter().any(|(t, _)| t.chars().any(char::is_alphanumeric)));
        if groups.is_empty() {
            return Ok(vec![]);
        }
        let mut q = self.db.prepare(
            "SELECT e.id,e.author,coalesce(e.endpoint,''),(SELECT substr(readable,1,65536) FROM parts p WHERE (p.a,p.entry)=(e.a,e.id) AND p.filename IS NULL ORDER BY p.mime='text/plain' DESC,p.id LIMIT 1),e.preview FROM entries e WHERE e.a=?1 AND e.conversation=?2 ORDER BY e.date_ms,e.id LIMIT 20000",
        )?;
        let mut out = vec![];
        for row in q.query_map([a, conversation], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<String>>(3)?, r.get::<_, String>(4)?)))? {
            let (id, author, address, text, preview) = row?;
            let body_text = text.as_deref().unwrap_or(&preview);
            let (mut sender, mut body, mut all) = (vec![], vec![], true);
            for g in &groups {
                let mut hit = false;
                for (t, in_body) in g {
                    let s = term_ranges(&author, t);
                    let by_address = s.is_empty() && !term_ranges(&address, t).is_empty();
                    let b = if *in_body { term_ranges(body_text, t) } else { vec![] };
                    hit |= !s.is_empty() || by_address || !b.is_empty();
                    sender.extend(s);
                    if by_address {
                        // Matched by address only: mark the whole name.
                        sender.push((0, author.len()));
                    }
                    body.extend(b);
                }
                all &= hit;
            }
            if all {
                let merge = |mut v: Vec<(usize, usize)>| {
                    v.sort();
                    v.dedup();
                    v
                };
                let loaded = text.is_some();
                out.push((id, merge(sender), if loaded { merge(body) } else { vec![] }, loaded));
            }
        }
        Ok(out)
    }
    /// The people are (name, address, ranges, sender): who wrote in it first, then who it went
    /// to. Never the person (`own`, lowercased): their address is on all their mail, and a match
    /// on it says nothing of who a conversation is with.
    #[allow(clippy::type_complexity, reason = "rows as SQLite returns them, read once")]
    pub fn match_context(&self, a: &str, conversation: &str, words: &[String], body_words: &[String], own: &std::collections::BTreeSet<String>) -> Result<(Vec<(String, String, Vec<(usize, usize)>, bool)>, Option<(String, Vec<(usize, usize)>)>)> {
        let mut people: Vec<(String, String, Vec<(usize, usize)>, bool)> = vec![];
        if !words.is_empty() {
            let mut q = self.db.prepare(
                "SELECT author,endpoint,1 w FROM entries WHERE a=?1 AND conversation=?2 AND endpoint IS NOT NULL
                 UNION SELECT r.name,r.endpoint,0 w FROM entries e CROSS JOIN recipients r ON (r.a,r.entry)=(e.a,e.id) WHERE e.a=?1 AND e.conversation=?2 AND r.endpoint IS NOT NULL ORDER BY 3 DESC,2,1 LIMIT 200",
            )?;
            for row in q.query_map([a, conversation], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, bool>(2)?)))? {
                let (name, address, sender) = row?;
                if own.contains(&address.trim().to_lowercase()) {
                    continue;
                }
                // A word of several (an address typed whole) is all of them in a row: not every
                // address that ends as it does.
                let mut found: Vec<(usize, usize)> = words.iter().flat_map(|w| term_ranges(&address, w)).collect();
                found.sort_unstable();
                found.dedup();
                if !found.is_empty() && !people.iter().any(|(_, x, _, _)| x.eq_ignore_ascii_case(&address)) {
                    people.push((name, address, found, sender));
                    if people.len() >= 8 {
                        break;
                    }
                }
            }
        }
        let mut excerpt = None;
        if !body_words.is_empty() {
            // The previews first (short, already here), then the first 8 KB of the newest few
            // bodies: enough to say why a result matched without reading whole threads.
            let previews: Vec<String> = self
                .db
                .prepare("SELECT preview FROM entries WHERE a=?1 AND conversation=?2 ORDER BY date_ms DESC LIMIT 12")?
                .query_map([a, conversation], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            let bodies = || -> Result<Vec<String>> {
                Ok(self
                    .db
                    .prepare("SELECT (SELECT substr(readable,1,8192) FROM parts p WHERE (p.a,p.entry)=(e.a,e.id) AND p.readable IS NOT NULL ORDER BY p.mime='text/plain' DESC LIMIT 1) FROM entries e WHERE e.a=?1 AND e.conversation=?2 ORDER BY e.date_ms DESC LIMIT 4")?
                    .query_map([a, conversation], |r| r.get::<_, Option<String>>(0))?
                    .filter_map(|v| v.transpose())
                    .collect::<rusqlite::Result<_>>()?)
            };
            let mut found = None;
            for body in previews.into_iter() {
                let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
                if let Some(&m) = ranges(&body, body_words).first() {
                    found = Some((body, m));
                    break;
                }
            }
            if found.is_none() {
                for body in bodies()? {
                    let body = body.split_whitespace().collect::<Vec<_>>().join(" ");
                    if let Some(&m) = ranges(&body, body_words).first() {
                        found = Some((body, m));
                        break;
                    }
                }
            }
            if let Some((body, (s, e))) = found {
                // About 60 characters before the match and 120 after, cut at spaces.
                let mut start = body[..s].char_indices().rev().nth(60).map_or(0, |(i, _)| i);
                if start > 0 {
                    start = body[start..s].find(' ').map_or(start, |i| start + i + 1);
                }
                let mut end = body[e..].char_indices().nth(120).map_or(body.len(), |(i, _)| e + i);
                if end < body.len() {
                    end = body[e..end].rfind(' ').map_or(end, |i| e + i);
                }
                let text = format!("{}{}{}", if start > 0 { "…" } else { "" }, &body[start..end], if end < body.len() { "…" } else { "" });
                let r = ranges(&text, body_words);
                excerpt = Some((text, r));
            }
        }
        Ok((people, excerpt))
    }
}
/// Ranges (UTF-8 byte offsets) where any of the words occur in a text, case- and
/// diacritic-insensitively, merged and in order. For highlighting a row's subject, sender or
/// preview.
/// Where a term occurs in text: its words in a row (spaces or punctuation between; none needed
/// between CJK), each at a word start, each but the last a whole word; folded as ranges() is.
pub fn term_ranges(text: &str, term: &str) -> Vec<(usize, usize)> {
    let fold = |c: char| ranges_fold(c);
    let pieces: Vec<Vec<char>> = term.split(|c: char| !c.is_alphanumeric()).filter(|v| !v.is_empty()).map(|p| p.chars().map(fold).collect()).collect();
    if pieces.is_empty() {
        return vec![];
    }
    let hay: Vec<(usize, char)> = text.char_indices().map(|(i, c)| (i, fold(c))).collect();
    let at = |pos: usize, p: &[char]| pos + p.len() <= hay.len() && hay[pos..pos + p.len()].iter().map(|(_, c)| *c).eq(p.iter().copied());
    let mut out = vec![];
    for s in 0..hay.len() {
        if !(s == 0 || !hay[s - 1].1.is_alphanumeric() || cjk(pieces[0][0])) || !at(s, &pieces[0]) {
            continue;
        }
        let mut pos = s + pieces[0].len();
        let mut ok = true;
        for w in pieces.windows(2) {
            let (prev, next) = (&w[0], &w[1]);
            let both_cjk = cjk(*prev.last().unwrap_or(&' ')) && cjk(next[0]);
            if pos < hay.len() && hay[pos].1.is_alphanumeric() && !both_cjk {
                ok = false;
                break;
            }
            let mut q = pos;
            while q < hay.len() && !hay[q].1.is_alphanumeric() {
                q += 1;
            }
            if (q == pos && !both_cjk) || !at(q, next) {
                ok = false;
                break;
            }
            pos = q + next.len();
        }
        if ok {
            out.push((hay[s].0, hay.get(pos).map_or(text.len(), |(i, _)| *i)));
        }
    }
    out
}
fn ranges_fold(c: char) -> char {
    let l = c.to_lowercase().next().unwrap_or(c);
    match l {
        'à'..='å' => 'a',
        'ç' => 'c',
        'è'..='ë' => 'e',
        'ì'..='ï' => 'i',
        'ñ' => 'n',
        'ò'..='ö' | 'ø' => 'o',
        'ù'..='ü' => 'u',
        'ý' | 'ÿ' => 'y',
        _ => l,
    }
}
pub fn ranges(text: &str, words: &[String]) -> Vec<(usize, usize)> {
    fn fold(c: char) -> char {
        let l = c.to_lowercase().next().unwrap_or(c);
        match l {
            'à'..='å' => 'a',
            'ç' => 'c',
            'è'..='ë' => 'e',
            'ì'..='ï' => 'i',
            'ñ' => 'n',
            'ò'..='ö' | 'ø' => 'o',
            'ù'..='ü' => 'u',
            'ý' | 'ÿ' => 'y',
            _ => l,
        }
    }
    let hay: Vec<(usize, char)> = text.char_indices().map(|(i, c)| (i, fold(c))).collect();
    let mut out: Vec<(usize, usize)> = vec![];
    for w in words {
        for piece in w.split(|c: char| !c.is_alphanumeric()).filter(|v| !v.is_empty()) {
            let needle: Vec<char> = piece.chars().map(fold).collect();
            if needle.is_empty() || needle.len() > hay.len() {
                continue;
            }
            for s in 0..=hay.len() - needle.len() {
                if hay[s..s + needle.len()].iter().map(|(_, c)| *c).eq(needle.iter().copied()) {
                    // Words match at a word start (any position for CJK).
                    let start_ok = s == 0 || !hay[s - 1].1.is_alphanumeric() || cjk(needle[0]);
                    if start_ok {
                        let a = hay[s].0;
                        let b = hay.get(s + needle.len()).map_or(text.len(), |(i, _)| *i);
                        out.push((a, b));
                    }
                }
            }
        }
    }
    out.sort();
    let mut merged: Vec<(usize, usize)> = vec![];
    for (a, b) in out {
        match merged.last_mut() {
            Some(l) if a <= l.1 => l.1 = l.1.max(b),
            _ => merged.push((a, b)),
        }
    }
    merged
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoted_operator_is_a_phrase() {
        let p = parse(r#""is:unread" from:"Ana Lee""#, 0, 0);
        assert_eq!(p.filters.unread, None);
        assert_eq!(p.terms, [("is:unread".to_owned(), true, false)]);
        assert_eq!(p.filters.from, ["ana lee"]);
    }
}
