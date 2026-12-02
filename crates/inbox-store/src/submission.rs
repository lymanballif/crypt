use crate::{Error, Result, Store};
use inbox_mail::{Draft, Fields, Frozen, Origin};
use rusqlite::{OptionalExtension, params};
pub use inbox_api::mail::{DraftRow, Outgoing, OutgoingChange, Waiting};
enum SendTime {
    HeldUntil(i64),
    ScheduledFor(i64),
}

pub struct Payload {
    pub status: Outgoing,
    pub draft: Draft,
    pub raw: Vec<u8>,
    pub envelope: Vec<String>,
    pub from: String,
    pub name: String,
}
/// Stored in the existing integer append_copy column: old false means unobserved,
/// old true means this client files a copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SentFiling {
    Observe = 0,
    Append = 1,
    Provider = 2,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SmtpSettings {
    pub host: String,
    pub port: u16,
    pub starttls: bool,
    pub user: String,
    pub credential: Option<String>,
    pub sent: String,
    pub filing: SentFiling,
}
pub(crate) fn json<T: serde::Serialize>(v: &T) -> Result<String> {
    serde_json::to_string(v).map_err(|_| Error::Invalid("invalid compose data"))
}
fn parse<T: serde::de::DeserializeOwned>(v: String) -> Result<T> {
    serde_json::from_str(&v).map_err(|_| Error::Invalid("invalid compose data"))
}
impl Store {
    pub fn init_submissions(&self) -> Result<()> {
        self.db.execute_batch("CREATE TABLE IF NOT EXISTS compose_headers(a TEXT,entry TEXT,mid TEXT NOT NULL,refs TEXT NOT NULL,reply_to TEXT NOT NULL,subject TEXT NOT NULL,delivery_addresses TEXT NOT NULL DEFAULT '[]',PRIMARY KEY(a,entry),FOREIGN KEY(a,entry) REFERENCES entries(a,id) ON DELETE CASCADE ON UPDATE CASCADE);
  CREATE INDEX IF NOT EXISTS compose_mid ON compose_headers(a,mid);
  CREATE TABLE IF NOT EXISTS compose_draft(id TEXT PRIMARY KEY,a TEXT REFERENCES accounts(id) ON DELETE CASCADE,revision INTEGER NOT NULL,data TEXT NOT NULL);
  CREATE TABLE IF NOT EXISTS discarded_draft(id TEXT PRIMARY KEY,a TEXT REFERENCES accounts(id) ON DELETE CASCADE,until_ms INTEGER NOT NULL,data TEXT NOT NULL);
  CREATE TABLE IF NOT EXISTS draft_migration(name TEXT PRIMARY KEY);
  CREATE TABLE IF NOT EXISTS smtp_settings(a TEXT PRIMARY KEY REFERENCES imap_accounts(a) ON DELETE CASCADE,host TEXT NOT NULL,port INTEGER NOT NULL,starttls INTEGER NOT NULL,username TEXT NOT NULL,credential TEXT,sent TEXT NOT NULL,append_copy INTEGER NOT NULL);
  CREATE TABLE IF NOT EXISTS send_check_floor(a TEXT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,last_id INTEGER NOT NULL);
  CREATE TABLE IF NOT EXISTS send_verified(a TEXT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE);
  CREATE TABLE IF NOT EXISTS submission(id INTEGER PRIMARY KEY AUTOINCREMENT,a TEXT REFERENCES accounts(id) ON DELETE CASCADE,state TEXT NOT NULL,due INTEGER NOT NULL,mid TEXT NOT NULL UNIQUE,draft TEXT NOT NULL,raw BLOB NOT NULL,envelope TEXT NOT NULL,sender TEXT NOT NULL,name TEXT NOT NULL,filing TEXT NOT NULL DEFAULT 'none',check_to TEXT,reply INTEGER NOT NULL,confirmed INTEGER NOT NULL DEFAULT 0,local_entry TEXT,remote_entry TEXT,thread TEXT);
  CREATE INDEX IF NOT EXISTS submission_due ON submission(a,state,due);
  CREATE TABLE IF NOT EXISTS mail_signals(a TEXT,entry TEXT,bits INTEGER NOT NULL,PRIMARY KEY(a,entry),FOREIGN KEY(a,entry) REFERENCES entries(a,id) ON DELETE CASCADE ON UPDATE CASCADE) WITHOUT ROWID;
  CREATE TABLE IF NOT EXISTS draft_saved(id TEXT PRIMARY KEY,saved_ms INTEGER NOT NULL) WITHOUT ROWID;
  CREATE TABLE IF NOT EXISTS draft_continues(id TEXT PRIMARY KEY,a TEXT NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,entry TEXT NOT NULL);
  CREATE INDEX IF NOT EXISTS draft_continues_entry ON draft_continues(a,entry);
  CREATE TABLE IF NOT EXISTS draft_cleanup(a TEXT REFERENCES accounts(id) ON DELETE CASCADE,entry TEXT,due INTEGER NOT NULL,after_op INTEGER,PRIMARY KEY(a,entry)) WITHOUT ROWID;
  CREATE TRIGGER IF NOT EXISTS draft_saved_i AFTER INSERT ON compose_draft BEGIN INSERT OR REPLACE INTO draft_saved VALUES(new.id,CAST((julianday('now')-2440587.5)*86400000 AS INTEGER)); END;
  CREATE TRIGGER IF NOT EXISTS draft_saved_u AFTER UPDATE OF data ON compose_draft BEGIN INSERT OR REPLACE INTO draft_saved VALUES(new.id,CAST((julianday('now')-2440587.5)*86400000 AS INTEGER)); END;
  CREATE TRIGGER IF NOT EXISTS draft_saved_d AFTER DELETE ON compose_draft BEGIN DELETE FROM draft_saved WHERE id=old.id; END;
  INSERT OR IGNORE INTO draft_saved SELECT id,CAST((julianday('now')-2440587.5)*86400000 AS INTEGER) FROM compose_draft;
  UPDATE submission SET state='uncertain' WHERE state='submitting'; UPDATE submission SET filing='uncertain' WHERE filing='filing';")?;
        if !self.db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('compose_headers') WHERE name='unsub')", [], |r| r.get::<_, bool>(0))? {
            self.db.execute_batch("ALTER TABLE compose_headers ADD COLUMN unsub TEXT; ALTER TABLE compose_headers ADD COLUMN unsub_post INTEGER NOT NULL DEFAULT 0;")?;
        }
        // Messages and header evidence per account, kept by triggers: the directory reads them
        // on every call (full counts took 40 ms at 500,000 messages).
        if !self.db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='entry_tally')", [], |r| r.get::<_, bool>(0))? {
            self.db.execute_batch(
                "BEGIN;
                 CREATE TABLE entry_tally(a TEXT PRIMARY KEY,entries INTEGER NOT NULL DEFAULT 0,signals INTEGER NOT NULL DEFAULT 0) WITHOUT ROWID;
                 INSERT INTO entry_tally SELECT a,count(*),(SELECT count(*) FROM mail_signals s WHERE s.a=e.a) FROM entries e GROUP BY a;
                 CREATE TRIGGER tally_entry_i AFTER INSERT ON entries BEGIN INSERT INTO entry_tally(a,entries) VALUES(new.a,1) ON CONFLICT(a) DO UPDATE SET entries=entries+1; END;
                 CREATE TRIGGER tally_entry_d AFTER DELETE ON entries BEGIN UPDATE entry_tally SET entries=entries-1 WHERE a=old.a; END;
                 CREATE TRIGGER tally_signal_i AFTER INSERT ON mail_signals BEGIN INSERT INTO entry_tally(a,signals) VALUES(new.a,1) ON CONFLICT(a) DO UPDATE SET signals=signals+1; END;
                 CREATE TRIGGER tally_signal_d AFTER DELETE ON mail_signals BEGIN UPDATE entry_tally SET signals=signals-1 WHERE a=old.a; END;
                 COMMIT;",
            )?;
        }
        // Bcc kept for drafts (round 3). NULL: read before Bcc was kept; header repair reads it again.
        if !self.db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('compose_headers') WHERE name='bcc')", [], |r| r.get::<_, bool>(0))? {
            self.db.execute_batch("ALTER TABLE compose_headers ADD COLUMN bcc TEXT")?;
        }
        if !self.db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_table_info('compose_headers') WHERE name='delivery_addresses')",[],|r|r.get::<_,bool>(0))?{
            self.db.execute_batch("ALTER TABLE compose_headers ADD COLUMN delivery_addresses TEXT NOT NULL DEFAULT '[]'")?;
        }
        if !self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('submission') WHERE name='failure')",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            self.db
                .execute_batch("ALTER TABLE submission ADD COLUMN failure TEXT")?;
        }
        let tx = self.db.unchecked_transaction()?;
        if tx.execute(
            "INSERT OR IGNORE INTO draft_migration VALUES('structured-quote-v1')",
            [],
        )? != 0
        {
            for (table, col) in [("compose_draft", "data"), ("submission", "draft")] {
                let mut last = 0;
                loop {
                    let rows=tx.prepare(&format!("SELECT rowid,{col} FROM {table} WHERE rowid>?1 AND json_type({col},'$.quote') IS NULL ORDER BY rowid LIMIT 32"))?.query_map([last],|r|Ok((r.get::<_,i64>(0)?,r.get::<_,String>(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
                    if rows.is_empty() {
                        break;
                    }
                    for (id, v) in rows {
                        last = id;
                        let mut d: Draft = parse(v)?;
                        d.import_legacy_quote();
                        tx.execute(
                            &format!("UPDATE {table} SET {col}=?2 WHERE rowid=?1"),
                            params![id, json(&d)?],
                        )?;
                    }
                }
            }
        }
        tx.execute(
            "DELETE FROM discarded_draft WHERE until_ms<=unixepoch('subsec')*1000",
            [],
        )?;
        tx.commit()?;
        self.db.execute_batch("CREATE TEMP TABLE outgoing_delta(id INTEGER PRIMARY KEY,a TEXT,state TEXT,filing TEXT);
        CREATE TEMP TRIGGER outgoing_insert AFTER INSERT ON main.submission BEGIN INSERT OR REPLACE INTO outgoing_delta VALUES(new.id,new.a,new.state,new.filing); END;
        CREATE TEMP TRIGGER outgoing_update AFTER UPDATE OF state,filing,confirmed,thread ON main.submission WHEN old.state!=new.state OR old.filing!=new.filing OR old.confirmed!=new.confirmed OR old.thread IS NOT new.thread BEGIN INSERT OR REPLACE INTO outgoing_delta VALUES(new.id,new.a,new.state,new.filing); END;
        CREATE TEMP TRIGGER outgoing_delete AFTER DELETE ON main.submission BEGIN INSERT OR REPLACE INTO outgoing_delta VALUES(old.id,old.a,'removed',old.filing); END;")?;
        if !self.db.prepare("SELECT 1 FROM pragma_table_info('draft_continues') WHERE name='look'")?.exists([])? {
            self.db.execute_batch("ALTER TABLE draft_continues ADD COLUMN look TEXT")?;
        }
        if !self.db.prepare("SELECT 1 FROM pragma_table_info('submission') WHERE name='anyway'")?.exists([])? {
            self.db.execute_batch("ALTER TABLE submission ADD COLUMN anyway INTEGER NOT NULL DEFAULT 0")?;
        }
        // Round 11: how a message's copies on the account looked when it was frozen.
        if !self.db.prepare("SELECT 1 FROM pragma_table_info('submission') WHERE name='copies'")?.exists([])? {
            self.db.execute_batch("ALTER TABLE submission ADD COLUMN copies TEXT")?;
        }
        self.init_schedule()?;
        Ok(())
    }
    pub fn take_outgoing_changes(&self) -> Result<Vec<OutgoingChange>> {
        let changes = self
            .db
            .prepare("SELECT id,a,state,filing FROM outgoing_delta ORDER BY id")?
            .query_map([], |r| {
                Ok(OutgoingChange {
                    id: r.get(0)?,
                    account: r.get(1)?,
                    state: r.get(2)?,
                    filing: r.get(3)?,
                    progress: None,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if !changes.is_empty() {
            self.db.execute("DELETE FROM outgoing_delta", [])?;
        }
        Ok(changes)
    }
    /// Every address that is the person's on this account: its address, an IMAP sign-in that is
    /// an address, and every send-as identity.
    pub fn own_addresses(&self, a: &str) -> Result<Vec<String>> {
        let mut v: Vec<String> = self.identities(a)?.into_iter().map(|i| i.address).collect();
        if let Some(e) = self.db.prepare_cached("SELECT endpoint FROM accounts WHERE id=?1")?.query_row([a], |r| r.get::<_, Option<String>>(0)).optional()?.flatten() {
            v.push(e);
        }
        if let Some(u) = self.db.prepare_cached("SELECT username FROM imap_accounts WHERE a=?1")?.query_row([a], |r| r.get::<_, String>(0)).optional()?
            && u.contains('@')
        {
            v.push(u);
        }
        Ok(v)
    }
    pub fn save_new_draft(&self, d: &Draft) -> Result<()> {
        self.db.execute(
            "INSERT INTO compose_draft VALUES(?1,?2,1,?3)",
            params![d.id, d.account, json(d)?],
        )?;
        Ok(())
    }
    pub fn draft(&self, id: &str) -> Result<Draft> {
        parse(
            self.db
                .query_row("SELECT data FROM compose_draft WHERE id=?1", [id], |r| {
                    r.get(0)
                })?,
        )
    }
    pub fn drafts(&self, a: &str) -> Result<Vec<String>> {
        Ok(self
            .db
            .prepare("SELECT id FROM compose_draft WHERE a=?1 ORDER BY rowid")?
            .query_map([a], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
    pub fn save_draft(&self, id: &str, rev: i64, f: Fields, from: Option<&str>) -> Result<Draft> {
        self.save_draft_parts(id, rev, f, from, None)
    }
    pub fn save_draft_parts(
        &self,
        id: &str,
        rev: i64,
        f: Fields,
        from: Option<&str>,
        quote: Option<String>,
    ) -> Result<Draft> {
        if !inbox_mail::fields_fit(&f) {
            return Err(Error::Invalid("draft exceeds limits"));
        }
        // One recipient per address (a pasted bare address and the same person by name).
        let mut f = f;
        inbox_mail::normalize_recipients(&mut f);
        let mut d = self.draft(id)?;
        if from.is_some() {
            d.from = Some(self.select_from(&d.account, from, &[])?.address);
        }
        if let Some(q) = quote {
            d.set_parts(f, q);
        } else {
            d.fields = f;
            if !d.quote.is_empty() && d.authored_body() == d.fields.body {
                d.import_legacy_quote();
            }
        }
        if !inbox_mail::fields_fit(&d.fields) {
            return Err(Error::Invalid("draft exceeds limits"));
        }
        d.revision = rev.checked_add(1).ok_or(Error::Invalid("revision"))?;
        if self.db.execute(
            "UPDATE compose_draft SET data=?3,revision=?4 WHERE id=?1 AND revision=?2",
            params![id, rev, json(&d)?, d.revision],
        )? != 1
        {
            return Err(Error::Invalid("stale draft"));
        }
        Ok(d)
    }
    pub fn discard_draft(&self, id: &str, rev: i64) -> Result<()> {
        let now = self.db.query_row(
            "SELECT CAST(unixepoch('subsec')*1000 AS INTEGER)",
            [],
            |r| r.get(0),
        )?;
        self.discard_draft_at(id, rev, now)
    }
    pub fn discard_draft_at(&self, id: &str, rev: i64, now: i64) -> Result<()> {
        let tx = self.db.unchecked_transaction()?;
        tx.execute("DELETE FROM discarded_draft WHERE until_ms<=?1", [now])?;
        if tx.execute("INSERT OR REPLACE INTO discarded_draft SELECT id,a,?3,data FROM compose_draft WHERE id=?1 AND revision=?2",params![id,rev,now+10_000])?!=1{return Err(Error::Invalid("stale draft"))}
        tx.execute("DELETE FROM compose_draft WHERE id=?1", [id])?;
        // A continued provider draft loses its server copy once the undo window has passed.
        tx.execute("INSERT OR REPLACE INTO draft_cleanup SELECT a,entry,?2,NULL FROM draft_continues WHERE id=?1", params![id, now + 10_000])?;
        tx.commit()?;
        Ok(())
    }
    pub fn undo_discard(&mut self, id: &str, revision: i64, now: i64) -> Result<Draft> {
        let tx = self.db.transaction()?;
        let data: String = tx
            .query_row(
                "SELECT data FROM discarded_draft WHERE id=?1 AND until_ms>?2 AND json_extract(data,'$.revision')=?3",
                params![id, now,revision],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(Error::Invalid("discard undo expired"))?;
        let mut d: Draft = parse(data)?;
        d.revision += 1;
        tx.execute(
            "INSERT INTO compose_draft VALUES(?1,?2,?3,?4)",
            params![d.id, d.account, d.revision, json(&d)?],
        )?;
        tx.execute("DELETE FROM discarded_draft WHERE id=?1", [id])?;
        tx.execute("DELETE FROM draft_cleanup WHERE after_op IS NULL AND (a,entry) IN (SELECT a,entry FROM draft_continues WHERE id=?1)", [id])?;
        tx.commit()?;
        Ok(d)
    }
    pub fn identity(&self, a: &str) -> Result<(String, String)> {
        self.db
            .prepare_cached("SELECT identity_name,endpoint FROM accounts WHERE id=?1 AND endpoint IS NOT NULL")?
            .query_row([a], |r| Ok((r.get(0)?, r.get(1)?)))
            .optional()?
            .ok_or(Error::Invalid("account address required"))
    }
    pub fn has_compose_headers(&self, a: &str, e: &str) -> Result<bool> {
        Ok(self.db.query_row(
            "SELECT EXISTS(SELECT 1 FROM compose_headers WHERE a=?1 AND entry=?2 AND mid!='')",
            params![a, e],
            |r| r.get(0),
        )?)
    }
    pub fn origin(&self, a: &str, entry: &str) -> Result<Option<Origin>> {
        let row=self.db.query_row("SELECT e.conversation,h.mid,h.refs,h.reply_to,CASE WHEN e.endpoint IS NULL THEN '' WHEN e.author='' OR e.author=e.endpoint THEN e.endpoint ELSE replace(replace(replace(e.author,char(34),''),'<',''),'>','')||' <'||e.endpoint||'>' END,h.subject,(SELECT readable FROM parts p WHERE p.a=e.a AND p.entry=e.id AND readable IS NOT NULL ORDER BY mime='text/plain' DESC LIMIT 1),h.delivery_addresses,e.date_ms FROM entries e JOIN compose_headers h ON (h.a,h.entry)=(e.a,e.id) WHERE e.a=?1 AND e.id=?2",params![a,entry],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?,r.get(5)?,r.get::<_,Option<String>>(6)?,r.get(7)?,r.get::<_,i64>(8)?))).optional()?;
        let Some((thread, mid, refs, reply_to, from, subject, text, delivery, date_ms)) = row else {
            return Ok(None);
        };
        let addr = |role: &str| -> Result<Vec<String>> {
            // "Name <address>" where there is a name, so a reply's people read as people.
            Ok(self.db.prepare("SELECT CASE WHEN name='' OR name=endpoint THEN endpoint ELSE replace(replace(replace(name,char(34),''),'<',''),'>','')||' <'||endpoint||'>' END FROM recipients WHERE a=?1 AND entry=?2 AND role=?3 AND endpoint IS NOT NULL ORDER BY ordinal")?.query_map(params![a,entry,role],|r|r.get(0))?.collect::<rusqlite::Result<_>>()?)
        };
        Ok(Some(Origin {
            date_ms: Some(date_ms),
            delivery_addresses: parse(delivery)?,
            thread,
            mid,
            refs: parse(refs)?,
            reply_to: parse(reply_to)?,
            from,
            to: addr("to")?,
            cc: addr("cc")?,
            subject,
            text: text.ok_or(Error::Invalid("hydrate original first"))?,
        }))
    }
    pub fn remember_headers(&self, a: &str, e: &str, h: &inbox_source::MailHeaders) -> Result<()> {
        headers(&self.db, a, e, h)
    }
    /// `hold_ms`: how long it can still be taken back (10 s for the person's own; 0 for the
    /// explicit developer send check).
    #[allow(clippy::too_many_arguments, reason = "the frozen message's own parts")]
    pub fn hold(
        &mut self,
        d: &Draft,
        f: Frozen,
        name: &str,
        from: &str,
        now: i64,
        check: Option<(&str, bool)>,
        hold_ms: i64,
    ) -> Result<i64> {
        self.enqueue(d, f, name, from, check, SendTime::HeldUntil(now + hold_ms))
    }

    /// Freeze the schedule and remove its draft in the same commit.
    pub fn schedule_draft(&mut self, d: &Draft, f: Frozen, name: &str, from: &str, at_ms: i64) -> Result<i64> {
        self.enqueue(d, f, name, from, None, SendTime::ScheduledFor(at_ms))
    }

    fn enqueue(&mut self, d: &Draft, f: Frozen, name: &str, from: &str, check: Option<(&str, bool)>, when: SendTime) -> Result<i64> {
        let (state, due, scheduled_ms) = match when {
            SendTime::HeldUntil(due) => ("held", due, None),
            SendTime::ScheduledFor(at) => ("scheduled", at, Some(at)),
        };
        let tx = self.db.transaction()?;
        if check.is_none()
            && tx.execute(
                "DELETE FROM compose_draft WHERE id=?1 AND revision=?2",
                params![d.id, d.revision],
            )? != 1
        {
            return Err(Error::Invalid("stale draft"));
        }
        tx.execute(
            "INSERT INTO submission(a,state,due,scheduled_ms,mid,draft,raw,envelope,sender,name,check_to,reply)
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![d.account, state, due, scheduled_ms, f.mid, json(d)?, f.raw, json(&f.envelope)?, from, name, check.map(|v| v.0), check.is_some_and(|v| v.1)],
        )?;
        let id = tx.last_insert_rowid();
        // A continued provider draft loses its server copy once the provider accepts this one.
        if check.is_none() {
            tx.execute("INSERT OR REPLACE INTO draft_cleanup SELECT a,entry,0,?2 FROM draft_continues WHERE id=?1", params![d.id, id])?;
            // Round 11: how its copies on the account look now (subject, To, date, Message-ID),
            // kept with it: a sync before the send may already have removed a copy sent from
            // another device, and the send's check still needs to recognise it in Sent.
            let mut looks = copy_looks(&tx, id)?;
            // The provider draft it began as (its look recorded when it was continued).
            if let Some(v) = tx.query_row("SELECT look FROM draft_continues WHERE id=?1", [&d.id], |r| r.get::<_, Option<String>>(0)).optional()?.flatten()
                && let Ok(l) = serde_json::from_str::<CopyLook>(&v)
                && !looks.contains(&l)
            {
                looks.push(l);
            }
            if !looks.is_empty() {
                tx.execute("UPDATE submission SET copies=?2 WHERE id=?1", params![id, json(&looks)?])?;
            }
        }
        Self::publish(&tx, true)?;
        tx.commit()?;
        Ok(id)
    }
    pub fn outgoing(&self, id: i64) -> Result<Outgoing> {
        Ok(self.db.query_row(
            &format!("SELECT {OUT_COLUMNS} FROM submission WHERE id=?1"),
            [id],
            out_row,
        )?)
    }
    pub fn outgoing_list(&self, a: &str) -> Result<Vec<Outgoing>> {
        Ok(self.db.prepare(&format!("SELECT {OUT_COLUMNS} FROM submission WHERE a=?1 AND (state IN ('held','scheduled','submitting','uncertain','unconfirmed') OR id IN (SELECT id FROM submission WHERE a=?1 ORDER BY id DESC LIMIT 128)) ORDER BY id DESC"))?.query_map([a],out_row)?.collect::<rusqlite::Result<_>>()?)
    }
    pub fn undo_send(&mut self, id: i64, _now: i64) -> Result<Draft> {
        let tx = self.db.transaction()?;
        let d: Draft = parse(tx.query_row(
            "SELECT draft FROM submission WHERE id=?1",
            [id],
            |r| r.get(0),
        )?)?;
        if tx.execute(
            // Still held: in its hold, or past it but not handed over yet (offline, waiting
            // for an owner to send it), which the person can take back to edit.
            "UPDATE submission SET state='canceled' WHERE id=?1 AND state IN ('held','scheduled') AND NOT EXISTS(SELECT 1 FROM relay_origin r WHERE r.mid=submission.mid AND r.a=submission.a)",
            params![id],
        )? != 1
        {
            return Err(Error::Invalid("hold ended"));
        }
        tx.execute("DELETE FROM draft_cleanup WHERE after_op=?1", [id])?;
        tx.execute(
            "INSERT INTO compose_draft VALUES(?1,?2,?3,?4)",
            params![d.id, d.account, d.revision, json(&d)?],
        )?;
        Self::publish(&tx, true)?;
        tx.commit()?;
        Ok(d)
    }
    pub fn payload(&self, id: i64) -> Result<Payload> {
        let status = self.outgoing(id)?;
        let (d, raw, e, from, name) = self.db.query_row(
            "SELECT draft,raw,envelope,sender,name FROM submission WHERE id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )?;
        Ok(Payload {
            status,
            draft: parse(d)?,
            raw,
            envelope: parse(e)?,
            from,
            name,
        })
    }
    /// Keep the result of a real send, scoped to the current SMTP configuration.
    /// save_smtp cannot replace that configuration while a send or filing is pending.
    pub fn learned_filing(&self, op: i64, filing: SentFiling) -> Result<()> {
        self.db.execute("UPDATE smtp_settings SET append_copy=?2 WHERE a=(SELECT a FROM submission WHERE id=?1 AND check_to IS NULL AND json_extract(draft,'$.action') IS NOT 'DeliveryDiagnostic') AND append_copy=0", params![op, filing as i64])?;
        Ok(())
    }
    pub fn smtp(&self, a: &str) -> Result<Option<SmtpSettings>> {
        Ok(self.db.query_row("SELECT host,port,starttls,username,credential,sent,append_copy FROM smtp_settings WHERE a=?1",[a],|r|Ok(SmtpSettings{host:r.get(0)?,port:r.get(1)?,starttls:r.get(2)?,user:r.get(3)?,credential:r.get(4)?,sent:r.get(5)?,filing:match r.get::<_, i64>(6)? { 1 => SentFiling::Append, 2 => SentFiling::Provider, _ => SentFiling::Observe }})).optional()?)
    }
    pub fn transport_ready(&self, a: &str) -> Result<bool> {
        Ok(self.own_address(a)?.is_some()
            && if self.google_accounts()?.iter().any(|c| c.id == a) {
                self.google_writes_enabled(a)? && self.identities(a)?.iter().any(|i| i.verified)
            } else {
                self.smtp(a)?.is_some()
            })
    }
}
pub(super) fn headers(
    db: &rusqlite::Connection,
    a: &str,
    e: &str,
    h: &inbox_source::MailHeaders,
) -> Result<()> {
    db.execute("INSERT INTO compose_headers(a,entry,mid,refs,reply_to,subject,delivery_addresses,bcc,unsub,unsub_post) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10) ON CONFLICT(a,entry) DO UPDATE SET mid=excluded.mid,refs=excluded.refs,reply_to=excluded.reply_to,subject=excluded.subject,delivery_addresses=excluded.delivery_addresses,bcc=excluded.bcc,unsub=excluded.unsub,unsub_post=excluded.unsub_post",params![a,e,h.mid,json(&h.refs)?,json(&h.reply_to)?,h.subject,json(&h.delivery_addresses)?,json(&h.bcc)?,h.unsubscribe,h.unsubscribe_post])?;
    if let Some(d) = &h.authenticated {
        db.execute("INSERT INTO mail_auth VALUES(?1,?2,?3) ON CONFLICT(a,entry) DO UPDATE SET domain=excluded.domain", params![a, e, d])?;
    }
    if h.signals.known {
        // New evidence files the conversation again.
        let bits = h.signals.bits();
        if db.execute("INSERT INTO mail_signals VALUES(?1,?2,?3) ON CONFLICT(a,entry) DO UPDATE SET bits=excluded.bits WHERE bits!=excluded.bits", params![a, e, bits])? != 0
            && db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='projection_dirty')", [], |r| r.get::<_, bool>(0))?
        {
            db.execute("INSERT INTO projection_dirty SELECT a,conversation FROM entries WHERE a=?1 AND id=?2 ON CONFLICT DO NOTHING", params![a, e])?;
        }
    }
    Ok(())
}

impl Store {
    pub fn collection_role(&self, a: &str, role: &str) -> Result<String> {
        self.db
            .query_row(
                "SELECT min(id) FROM collections WHERE a=?1 AND role=?2 HAVING count(*)=1",
                params![a, role],
                |r| r.get(0),
            )
            .optional()?
            .ok_or(Error::Invalid("unique mailbox role required"))
    }
    /// A server need not advertise a Sent folder. The authenticated SMTP
    /// transport is still usable; resolve a later folder assignment at filing time.
    pub fn imap_sent_box(&self, a: &str) -> Result<String> {
        Ok(self.db.query_row("SELECT CASE WHEN count(*)=1 THEN min(id) ELSE '' END FROM collections WHERE a=?1 AND role='sent'", [a], |row| row.get(0))?)
    }
    pub fn sent_box(&self, a: &str) -> Result<String> {
        if let Some(c) = self.smtp(a)? {
            if c.sent.is_empty() { self.imap_sent_box(a) } else { Ok(c.sent) }
        } else {
            self.collection_role(a, "sent")
        }
    }
    /// A hold never lasts more than 10 s; one due further ahead means the clock was set back,
    /// so it is due now rather than after the jump.
    pub fn next_submission(&self, a: &str, now: i64) -> Result<Option<i64>> {
        Ok(self.db.query_row("SELECT id FROM submission WHERE a=?1 AND ((state='held' AND (due<=?2 OR due>?2+10000)) OR state='uncertain' OR filing IN ('deciding','pending','uncertain')) ORDER BY state!='held',id LIMIT 1",params![a,now],|r|r.get(0)).optional()?)
    }
    pub fn next_hold(&self, a: &str) -> Result<Option<i64>> {
        Ok(self.db.query_row(
            "SELECT min(due) FROM submission WHERE a=?1 AND state='held'",
            [a],
            |r| r.get(0),
        )?)
    }
    pub fn claim_submission(&self, id: i64, now: i64) -> Result<bool> {
        Ok(self.db.execute(
            "UPDATE submission SET state='submitting' WHERE id=?1 AND state='held' AND (due<=?2 OR due>?2+10000)",
            params![id, now],
        )? == 1)
    }
    pub fn send_state(&self, id: i64, state: &str) -> Result<()> {
        self.db.execute(
            "UPDATE submission SET state=?2 WHERE id=?1",
            params![id, state],
        )?;
        Ok(())
    }
    pub fn filing_state(&self, id: i64, state: &str) -> Result<()> {
        self.db.execute(
            "UPDATE submission SET filing=?2 WHERE id=?1",
            params![id, state],
        )?;
        Ok(())
    }
    pub fn interrupt_submission(&self, a: &str) -> Result<()> {
        self.db.execute(
            "UPDATE submission SET state='uncertain' WHERE a=?1 AND state='submitting'",
            [a],
        )?;
        self.db.execute(
            "UPDATE submission SET filing='uncertain' WHERE a=?1 AND filing='filing'",
            [a],
        )?;
        Ok(())
    }
    pub fn accepted(
        &mut self,
        id: i64,
        remote: Option<&str>,
        thread: &str,
        sent: &str,
        filing: &str,
        now: i64,
    ) -> Result<()> {
        let p = self.payload(id)?;
        let a = &p.status.account;
        let f = &p.draft.fields;
        let local = format!("{a}:out:{id}");
        let tx = self.db.transaction()?;
        if tx.execute("UPDATE submission SET state='accepted',filing=?2,local_entry=?3,remote_entry=?4,thread=?5 WHERE id=?1 AND state IN ('submitting','uncertain','unconfirmed')",params![id,filing,local,remote,thread])?!=1{return Err(Error::Invalid("stale submission"))}
        tx.execute("INSERT INTO conversations VALUES(?1,?2,?3,?4,'People',0) ON CONFLICT(a,id) DO UPDATE SET last_ms=max(last_ms,excluded.last_ms)",params![a,thread,f.subject,now])?;
        let addr = |v: &String| {
            inbox_mail::actor(v).map(|(name, email)| inbox_source::Actor {
                name,
                endpoint: Some(email),
            })
        };
        super::people::blind(&tx, a, &f.bcc, now)?;
        super::insert_entry(
            &tx,
            a,
            &inbox_source::Entry {
                key: local.clone(),
                conversation: thread.into(),
                date_ms: now,
                author: inbox_source::Actor {
                    name: p.name,
                    endpoint: Some(p.from),
                },
                preview: f.body.chars().take(200).collect(),
                size_estimate: u32::try_from(p.raw.len()).ok(),
                unread: false,
                starred: false,
                to: f.to.iter().filter_map(addr).collect(),
                cc: f.cc.iter().filter_map(addr).collect(),
                collections: if sent.is_empty() { vec![] } else { vec![sent.into()] },
                // Round 13: its files too, so the row says "with attachments" from the moment
                // the provider takes it, not only once the synced copy replaces this one (they
                // can't be fetched from here: the synced copy's can).
                parts: std::iter::once(inbox_source::Part {
                    charset: None,
                    cid: None,
                    key: "sent-text".into(),
                    media_type: "text/plain".into(),
                    bytes: f.body.len() as u64,
                    filename: None,
                    size_estimated: false,
                    downloadable: true,
                })
                .chain(p.draft.attachments.iter().enumerate().map(|(i, x)| inbox_source::Part {
                    charset: None,
                    cid: None,
                    key: format!("sent-file-{i}"),
                    media_type: x.mime.clone(),
                    bytes: x.size,
                    filename: Some(x.name.clone()),
                    size_estimated: false,
                    downloadable: false,
                }))
                .collect(),
                quoted: None,
                invite: None,
            },
        )?;
        tx.execute(
            "UPDATE parts SET original=?3,readable=?4 WHERE a=?1 AND entry=?2 AND id='sent-text'",
            params![a, local, f.body.as_bytes(), f.body],
        )?;
        headers(
            &tx,
            a,
            &local,
            &inbox_source::MailHeaders {
                unsubscribe: None,
                unsubscribe_post: false,
                bcc: p.draft.fields.bcc.clone(),
                delivery_addresses: p.draft.fields.bcc.clone(),
                mid: p.status.mid.clone(),
                refs: p.draft.refs,
                reply_to: vec![],
                subject: f.subject.clone(),
                signals: Default::default(),
                authenticated: None,
            },
        )?;
        let existing:Option<String>=tx.query_row("SELECT h.entry FROM compose_headers h JOIN memberships m ON(m.a,m.entry)=(h.a,h.entry) WHERE h.a=?1 AND (h.mid=?2 OR h.entry=?5) AND m.box=?3 AND h.entry!=?4 ORDER BY h.entry=?5 DESC LIMIT 1",params![a,p.status.mid,sent,local,remote],|r|r.get(0)).optional()?;
        if let Some(e) = existing {
            reconcile_copy(&tx, a, &e, &p.status.mid)?
        }
        Self::publish(&tx, true)?;
        tx.commit()?;
        Ok(())
    }
    pub fn local_match(
        &self,
        a: &str,
        mid: &str,
        folder: &str,
    ) -> Result<Option<(String, String)>> {
        let rows=self.db.prepare("SELECT e.id,e.conversation FROM compose_headers h JOIN entries e ON (e.a,e.id)=(h.a,h.entry) JOIN memberships m ON(m.a,m.entry)=(e.a,e.id) WHERE h.a=?1 AND h.mid=?2 AND m.box=?3 AND e.id NOT LIKE '%:out:%' LIMIT 2")?.query_map(params![a,mid,folder],|r|Ok((r.get(0)?,r.get(1)?)))?.collect::<rusqlite::Result<Vec<_>>>()?;
        if rows.len() > 1 {
            return Err(Error::Invalid("ambiguous sent copy"));
        }
        Ok(rows.into_iter().next())
    }
}
pub(super) fn reconcile_copy(
    tx: &rusqlite::Transaction<'_>,
    a: &str,
    entry: &str,
    mid: &str,
) -> Result<()> {
    if entry.contains(":out:") {
        return Ok(());
    }
    // Round 12: by the ID the provider answered the send with as well as by Message-ID: Gmail
    // may give a sent message a Message-ID of its own, and the local copy then stayed beside
    // Gmail's for good (two in Sent, the local one refusing every action as unbound).
    let row:Option<(i64,String,String)>=tx.query_row("SELECT s.id,s.local_entry,local.conversation FROM submission s JOIN entries local ON(local.a,local.id)=(s.a,s.local_entry) JOIN entries server ON server.a=s.a AND server.id=?2 WHERE s.a=?1 AND ((?3!='' AND s.mid=?3) OR s.remote_entry=?2) AND s.state='accepted' AND lower(server.endpoint)=lower(s.sender) AND (s.remote_entry IS NULL OR s.remote_entry=server.id) AND EXISTS(SELECT 1 FROM memberships l JOIN memberships m ON(l.a,l.box)=(m.a,m.box) WHERE l.a=s.a AND l.entry=local.id AND m.entry=server.id)",params![a,entry,mid],|r|Ok((r.get(0)?,r.get(1)?,r.get(2)?))).optional()?;
    if let Some((id, local, old)) = row {
        // Round 12: a message sent with files keeps the provider's own root part, so reading it
        // gives its real structure, files included (the local copy holds only its text: bound
        // to Gmail's one message in Sent and Inbox, it showed no files until a resync).
        let files: bool = tx.query_row("SELECT coalesce(json_array_length(draft,'$.attachments'),0)>0 FROM submission WHERE id=?1", [id], |r| r.get(0))?;
        if !files {
        tx.execute("DELETE FROM parts WHERE a=?1 AND entry=?2 AND id IN ('gmail-complex','gmail-root-plain','gmail-root-html','gmail-manifest')",params![a,entry])?;
        tx.execute("INSERT INTO parts SELECT a,?2,id,mime,filename,size,downloadable,original,readable FROM parts WHERE a=?1 AND entry=?3 AND NOT EXISTS(SELECT 1 FROM parts WHERE a=?1 AND entry=?2)",params![a,entry,local])?;
        }
        tx.execute("UPDATE parts SET original=(SELECT original FROM parts WHERE a=?1 AND entry=?3 AND id='sent-text'),readable=(SELECT readable FROM parts WHERE a=?1 AND entry=?3 AND id='sent-text') WHERE a=?1 AND entry=?2 AND mime='text/plain' AND original IS NULL",params![a,entry,local])?;
        tx.execute("UPDATE submission SET remote_entry=?2,local_entry=NULL,thread=(SELECT conversation FROM entries WHERE a=?3 AND id=?2) WHERE id=?1",params![id,entry,a])?;
        tx.execute(
            "DELETE FROM entries WHERE a=?1 AND id=?2",
            params![a, local],
        )?;
        super::imap::refresh_group(tx, a, &old)?;
    }
    Ok(())
}

impl Store {
    pub fn set_smtp(
        &mut self,
        a: &str,
        c: &SmtpSettings,
        old: Option<&SmtpSettings>,
    ) -> Result<()> {
        let fixture = self.fixture()?;
        let tx = self.db.transaction()?;
        tx.execute(
            "INSERT OR REPLACE INTO smtp_settings VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![
                a,
                c.host,
                c.port,
                c.starttls,
                c.user,
                c.credential,
                c.sent,
                c.filing as i64
            ],
        )?;
        if let Some(h) = &c.credential {
            tx.execute("DELETE FROM pending_credential WHERE handle=?1", [h])?;
        }
        if let Some(o) = old
            && let Some(h) = &o.credential
        {
            tx.execute(
                "INSERT OR IGNORE INTO pending_credential VALUES(?1,?2,?3)",
                params![h, o.host, fixture],
            )?;
        }
        Self::publish(&tx, true)?;
        tx.commit()?;
        Ok(())
    }
    /// Waiting again after a try that sent nothing: held, due now (the account's backoff
    /// decides when the next round runs).
    pub fn requeue_send(&self, id: i64, now: i64) -> Result<()> {
        self.db.execute("UPDATE submission SET state='held',due=?2 WHERE id=?1 AND state IN ('submitting','uncertain','unconfirmed')", params![id, now])?;
        Ok(())
    }
    pub fn rehold(&self, id: i64, now: i64) -> Result<()> {
        if self.db.execute(
            "UPDATE submission SET state='held',due=?2 WHERE id=?1 AND state='unconfirmed'",
            params![id, now + 10000],
        )? != 1
        {
            return Err(Error::Invalid("retry unavailable"));
        }
        Ok(())
    }
}

impl Store {
    pub fn sends_pending(&self, a: &str) -> Result<bool> {
        Ok(self.db.query_row("SELECT EXISTS(SELECT 1 FROM submission WHERE a=?1 AND (state IN ('held','submitting','uncertain') OR filing IN ('deciding','pending','filing','uncertain')))",[a],|r|r.get(0))?)
    }
    pub fn checked_root(&self, a: &str, b: &str) -> Result<Payload> {
        let id=self.db.query_row("SELECT id FROM submission WHERE a=?1 AND check_to=?2 AND confirmed AND NOT reply AND state='accepted' ORDER BY id DESC LIMIT 1",params![a,b],|r|r.get(0)).optional()?.ok_or(Error::Invalid("no confirmed check for these accounts"))?;
        self.payload(id)
    }
    pub fn confirm_check(&mut self, id: i64) -> Result<()> {
        let tx = self.db.transaction()?;
        if tx.execute("UPDATE submission SET confirmed=1 WHERE id=?1 AND state='accepted' AND check_to IS NOT NULL",[id])?!=1{return Err(Error::Invalid("invalid send check"))}
        Self::publish(&tx, true)?;
        tx.commit()?;
        Ok(())
    }
    pub fn stop_held(tx: &rusqlite::Transaction<'_>, a: &str) -> Result<()> {
        let drafts = tx
            .prepare("SELECT draft FROM submission WHERE a=?1 AND state='held'")?
            .query_map([a], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<String>>>()?;
        for data in drafts {
            let d: Draft = parse(data.clone())?;
            tx.execute(
                "INSERT OR IGNORE INTO compose_draft VALUES(?1,?2,?3,?4)",
                params![d.id, a, d.revision, data],
            )?;
        }
        tx.execute("UPDATE submission SET state=CASE state WHEN 'held' THEN 'canceled' ELSE 'uncertain' END WHERE a=?1 AND state IN ('held','submitting')",[a])?;
        Ok(())
    }
}

impl Store {
    pub fn reject_held(&mut self, id: i64) -> Result<()> {
        if self.outgoing(id)?.state != "held" {
            return Err(Error::Invalid("not held"));
        }
        self.reject_submission(id, &inbox_source::SendFailure::SenderNotAllowed)
    }
    /// A send cancelled while uploading: nothing was sent; the message is a draft again.
    pub fn cancel_submitting(&mut self, id: i64) -> Result<Draft> {
        let tx = self.db.transaction()?;
        let data: String = tx.query_row("SELECT draft FROM submission WHERE id=?1 AND state='submitting'", [id], |r| r.get(0))?;
        let d: Draft = parse(data.clone())?;
        tx.execute("INSERT OR IGNORE INTO compose_draft VALUES(?1,?2,?3,?4)", params![d.id, d.account, d.revision, data])?;
        tx.execute("UPDATE submission SET state='canceled' WHERE id=?1", [id])?;
        tx.execute("DELETE FROM draft_cleanup WHERE after_op=?1", [id])?;
        Self::publish(&tx, true)?;
        tx.commit()?;
        Ok(d)
    }
    /// Already sent from another device (round 11): the submission ends rejected with that
    /// reason (and the sent message's entry); the draft isn't put back (it was sent: its local
    /// copy goes, as a draft found sent elsewhere does); its copy on the account is marked sent.
    /// Round 12: a sent message resembles it (no Message-ID to prove it): refused for the
    /// person to decide, the copies' cleanup kept for a send anyway.
    pub fn refuse_maybe_sent(&mut self, id: i64, entry: Option<&str>) -> Result<()> {
        let reason = inbox_source::SendFailure::MaybeSentElsewhere { entry: entry.map(str::to_owned) };
        let tx = self.db.transaction()?;
        if tx.execute("UPDATE submission SET state='rejected',failure=?2 WHERE id=?1 AND state IN ('held','submitting','uncertain')", params![id, json(&reason)?])? != 1 {
            return Err(Error::Invalid("stale submission"));
        }
        Self::publish(&tx, true)?;
        tx.commit()?;
        Ok(())
    }
    /// Round 12: the person sends it anyway: held again, due now, its resemblance check off (its
    /// exact checks stay: a copy still a draft, a sent message with its Message-ID).
    pub fn send_anyway(&mut self, id: i64, now: i64) -> Result<()> {
        let tx = self.db.transaction()?;
        if tx.execute("UPDATE submission SET state='held',due=?2,failure=NULL,anyway=1 WHERE id=?1 AND state='rejected' AND instr(coalesce(failure,''),'MaybeSentElsewhere')>0", params![id, now])? != 1 {
            return Err(Error::Invalid("not waiting for send anyway"));
        }
        Self::publish(&tx, true)?;
        tx.commit()?;
        Ok(())
    }
    pub fn refuse_sent_elsewhere(&mut self, id: i64, entry: Option<&str>) -> Result<()> {
        let tx = self.db.transaction()?;
        let data: String = tx.query_row("SELECT draft FROM submission WHERE id=?1 AND state IN ('held','submitting','uncertain')", [id], |r| r.get(0))?;
        let d: Draft = parse(data)?;
        let reason = inbox_source::SendFailure::SentElsewhere { entry: entry.map(str::to_owned) };
        tx.execute("UPDATE submission SET state='rejected',failure=?2 WHERE id=?1", params![id, json(&reason)?])?;
        tx.execute("DELETE FROM draft_cleanup WHERE after_op=?1", [id])?;
        tx.execute("DELETE FROM compose_draft WHERE id=?1", [&d.id])?;
        tx.execute("DELETE FROM draft_continues WHERE id=?1", [&d.id])?;
        tx.execute("UPDATE draft_remote SET state='sent' WHERE id=?1", [&d.id])?;
        Self::publish(&tx, true)?;
        tx.commit()?;
        Ok(())
    }
    /// A submission's copies on the account as this app last knew them (the drafts it continues:
    /// its own saved copy, a provider draft begun elsewhere) and the Message-IDs they carried:
    /// what is checked before it is sent (round 11).
    pub fn submission_copies(&self, id: i64) -> Result<(Vec<String>, Vec<String>, Vec<inbox_source::SentLook>)> {
        let entries: Vec<String> = self.db.prepare("SELECT entry FROM draft_cleanup WHERE after_op=?1")?.query_map([id], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        let (draft, kept, anyway): (Option<String>, Option<String>, bool) = self.db.query_row("SELECT draft,copies,anyway FROM submission WHERE id=?1", [id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?.unwrap_or((None, None, false));
        let mut looks: Vec<CopyLook> = kept.and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
        if looks.is_empty() {
            looks = copy_looks(&self.db, id)?;
        }
        let mids_of_looks: Vec<String> = looks.iter().filter_map(|l| l.3.clone()).collect();
        // Round 12: resemblance only for copies with no Message-ID (every copy this engine saves
        // has one), and never after the person chose to send anyway.
        looks.retain(|l| l.3.as_deref().is_none_or(|m| m.trim().is_empty()) && !anyway);
        let mut mids: Vec<String> = mids_of_looks;
        if let Some(d) = draft.and_then(|v| parse::<Draft>(v).ok())
            && let Some(m) = self.db.query_row("SELECT mid FROM draft_remote WHERE id=?1", [&d.id], |r| r.get::<_, Option<String>>(0)).optional()?.flatten()
        {
            mids.push(m);
        }
        mids.retain(|m| !m.trim().is_empty());
        mids.sort();
        mids.dedup();
        Ok((entries, mids, looks.into_iter().map(|l| inbox_source::SentLook { subject: l.0, to: l.1, after_ms: l.2 }).collect()))
    }
    /// The thread a draft may name when saved or sent (round 11): its own only when the
    /// conversation holds a message that isn't a draft (a reply). A draft begun elsewhere as a
    /// new message has a thread of its own draft only, which Google refuses ("Invalid
    /// thread_id") once that draft is replaced or gone.
    pub fn usable_thread(&self, a: &str, thread: Option<&str>) -> Result<Option<String>> {
        let Some(t) = thread else { return Ok(None) };
        let real: bool = self.db.query_row("SELECT EXISTS(SELECT 1 FROM entries e WHERE e.a=?1 AND e.conversation=?2 AND NOT EXISTS(SELECT 1 FROM memberships m JOIN collections b ON (b.a,b.id)=(m.a,m.box) WHERE (m.a,m.entry)=(e.a,e.id) AND b.role='drafts') AND NOT EXISTS(SELECT 1 FROM draft_continues k WHERE k.a=e.a AND k.entry=e.id))", params![a, t], |r| r.get(0))?;
        Ok(real.then(|| t.to_owned()))
    }
    pub fn reject_submission(&mut self, id: i64, reason: &inbox_source::SendFailure) -> Result<()> {
        let tx = self.db.transaction()?;
        let data: String = tx.query_row(
            "SELECT draft FROM submission WHERE id=?1 AND state IN ('held','submitting')",
            [id],
            |r| r.get(0),
        )?;
        let d: Draft = parse(data.clone())?;
        // Another server's message, relayed here: its draft is that server's, where the reason goes
        // (relay_origin, by the feed). Never a draft here.
        let relayed = tx
            .prepare("SELECT 1 FROM relay_origin r JOIN submission s ON s.mid=r.mid AND s.a=r.a WHERE s.id=?1")?
            .exists([id])?;
        if !relayed {
            tx.execute(
                "INSERT OR IGNORE INTO compose_draft VALUES(?1,?2,?3,?4)",
                params![d.id, d.account, d.revision, data],
            )?;
        }
        tx.execute(
            "UPDATE submission SET state='rejected',failure=?2 WHERE id=?1",
            params![id, json(reason)?],
        )?;
        Self::publish(&tx, true)?;
        tx.commit()?;
        Ok(())
    }
}

const OUT_COLUMNS: &str =
    "id,a,state,due,mid,filing,check_to,reply,confirmed,thread,draft,sender,failure,scheduled_ms,released_ms,remote_entry";
fn out_row(r: &rusqlite::Row) -> rusqlite::Result<Outgoing> {
    let draft: Draft = serde_json::from_str(&r.get::<_, String>(10)?).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(10, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(Outgoing {
        failure: r
            .get::<_, Option<String>>(12)?
            .map(|s| serde_json::from_str(&s))
            .transpose()
            .map_err(|e| {
                rusqlite::Error::FromSqlConversionFailure(
                    12,
                    rusqlite::types::Type::Text,
                    Box::new(e),
                )
            })?,
        waiting: None,
        progress: None,
        scheduled_ms: r.get(13)?,
        released_ms: r.get(14)?,
        remote_entry: r.get(15)?,
        id: r.get(0)?,
        account: r.get(1)?,
        state: r.get(2)?,
        due_ms: r.get(3)?,
        mid: r.get(4)?,
        filing: r.get(5)?,
        check_to: r.get(6)?,
        reply: r.get(7)?,
        confirmed: r.get(8)?,
        conversation: r
            .get::<_, Option<String>>(9)?
            .or_else(|| draft.thread.clone()),
        draft,
        sender: r.get(11)?,
    })
}
/// "Name <a@b>" → "Name"; a bare address → the address; quotes and spaces trimmed.
pub fn mailbox_display(v: &str) -> String {
    let v = v.trim();
    if let Some(open) = v.rfind('<') {
        let name = v[..open].trim().trim_matches('"').trim();
        if !name.is_empty() {
            return name.to_string();
        }
        return v[open + 1..].trim_end_matches('>').trim().to_string();
    }
    v.trim_matches('"').to_string()
}
impl Store {
    /// Drafts kept here that no mailbox's own count has: one saved on its server is counted there.
    pub fn local_draft_counts(&self) -> Result<std::collections::HashMap<String, usize>> {
        if !self.db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='compose_draft')", [], |r| r.get::<_, bool>(0))? {
            return Ok(Default::default());
        }
        let continues = self.db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='draft_continues')", [], |r| r.get::<_, bool>(0))?;
        Ok(self
            .db
            .prepare(if continues { "SELECT d.a,count(*) FROM compose_draft d WHERE NOT EXISTS(SELECT 1 FROM draft_continues k JOIN memberships m ON (m.a,m.entry)=(k.a,k.entry) JOIN collections b ON (b.a,b.id)=(m.a,m.box) WHERE k.id=d.id AND b.role='drafts') GROUP BY d.a" } else { "SELECT a,count(*) FROM compose_draft GROUP BY a" })?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }
    /// Local drafts and provider drafts, newest first, for one account or every visible one.
    pub fn draft_rows(&self, account: Option<&str>, limit: usize) -> Result<Vec<DraftRow>> {
        let mut out = vec![];
        let visible = "SELECT id FROM accounts WHERE kind!='synthetic' OR NOT EXISTS(SELECT 1 FROM accounts WHERE kind!='synthetic')";
        if self.db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='compose_draft')", [], |r| r.get::<_, bool>(0))? {
            let saved = self.db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='draft_saved')", [], |r| r.get::<_, bool>(0))?;
            let sql = format!(
                "SELECT d.data,{} FROM compose_draft d WHERE (?1 IS NULL OR d.a=?1) AND d.a IN({visible})",
                if saved { "coalesce((SELECT saved_ms FROM draft_saved s WHERE s.id=d.id),0)" } else { "0" }
            );
            for row in self.db.prepare(&sql)?.query_map([account], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))? {
                let (data, date) = row?;
                let Ok(d) = serde_json::from_str::<Draft>(&data) else { continue };
                let names = d.fields.to.iter().chain(&d.fields.cc).map(|v| mailbox_display(v)).filter(|v| !v.is_empty()).collect();
                let on_server = self.db.query_row("SELECT EXISTS(SELECT 1 FROM draft_remote WHERE id=?1 AND state='saved' AND saved_rev=?2)", params![d.id, d.revision], |r| r.get::<_, bool>(0)).unwrap_or(false);
                out.push(DraftRow {
                    on_server,
                    account: d.account.clone(),
                    preview: crate::text::preview(d.authored_body(), 200),
                    id: d.id,
                    local: true,
                    revision: d.revision,
                    conversation: d.thread,
                    to: names,
                    subject: d.fields.subject,
                    date,
                });
            }
        }
        let sql = format!("SELECT e.a,e.id,e.conversation,c.title,e.preview,e.date_ms FROM entries e JOIN conversations c ON (c.a,c.id)=(e.a,e.conversation)
            WHERE (?1 IS NULL OR e.a=?1) AND e.a IN({visible}) AND EXISTS(SELECT 1 FROM memberships m JOIN collections b ON (b.a,b.id)=(m.a,m.box) WHERE (m.a,m.entry)=(e.a,e.id) AND b.role='drafts')
            AND NOT EXISTS(SELECT 1 FROM draft_continues k WHERE k.a=e.a AND k.entry=e.id)
            ORDER BY e.date_ms DESC LIMIT ?2");
        let rows = self
            .db
            .prepare(&sql)?
            .query_map(params![account, limit as i64], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, i64>(5)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (a, id, conversation, subject, preview, date) in rows {
            let to = self
                .db
                .prepare("SELECT name,endpoint FROM recipients WHERE a=?1 AND entry=?2 ORDER BY role DESC,ordinal LIMIT 32")?
                .query_map([&a, &id], |r| Ok(crate::text::best_name(&r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?.as_deref())))?
                .collect::<rusqlite::Result<_>>()?;
            out.push(DraftRow { on_server: false, account: a, id, local: false, revision: 0, conversation: Some(conversation), to, subject, preview: crate::text::preview(&preview, 200), date });
        }
        out.sort_by(|x, y| y.date.cmp(&x.date).then_with(|| x.id.cmp(&y.id)));
        out.truncate(limit);
        Ok(out)
    }
}

impl Store {
    /// Already-synced provider messages with no header evidence yet (synced before signals
    /// were read), newest first. Local copies of sent mail are left out.
    pub fn repair_targets(&self, a: &str, limit: usize) -> Result<Vec<String>> {
        Ok(self
            .db
            .prepare("SELECT e.id FROM entries e WHERE e.a=?1 AND (NOT EXISTS(SELECT 1 FROM mail_signals s WHERE (s.a,s.entry)=(e.a,e.id))
                  OR EXISTS(SELECT 1 FROM compose_headers h WHERE (h.a,h.entry)=(e.a,e.id) AND h.bcc IS NULL)
                     AND EXISTS(SELECT 1 FROM memberships m JOIN collections b ON (b.a,b.id)=(m.a,m.box) WHERE (m.a,m.entry)=(e.a,e.id) AND b.role='drafts'))
                AND NOT EXISTS(SELECT 1 FROM submission u WHERE u.a=e.a AND u.local_entry=e.id) ORDER BY e.date_ms DESC,e.id LIMIT ?2")?
            .query_map(params![a, limit as i64], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?)
    }
    /// Messages held locally, and the provider's own count when it reported one.
    pub fn inventory(&self, a: &str) -> Result<(usize, Option<usize>)> {
        let n: usize = self.db.query_row("SELECT coalesce((SELECT entries FROM entry_tally WHERE a=?1),0)", [a], |r| r.get::<_, i64>(0))?.max(0) as usize;
        let est = if self.db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name='inventory_estimate')", [], |r| r.get::<_, bool>(0))? {
            self.db.query_row("SELECT messages FROM inventory_estimate WHERE a=?1", [a], |r| r.get::<_, i64>(0)).optional()?.map(|v| v.max(0) as usize)
        } else {
            None
        };
        Ok((n, est))
    }
    /// Messages synced before header evidence was kept: all messages minus those with evidence,
    /// minus this app's own local copies of sent mail (from the triggered tally, not a scan).
    pub fn repair_pending(&self, a: &str) -> Result<usize> {
        let (n, k): (i64, i64) = self.db.query_row("SELECT coalesce((SELECT entries FROM entry_tally WHERE a=?1),0),coalesce((SELECT signals FROM entry_tally WHERE a=?1),0)", [a], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let local: i64 = self.db.query_row("SELECT count(*) FROM submission WHERE a=?1 AND local_entry IS NOT NULL", [a], |r| r.get(0))?;
        Ok((n - k - local).max(0) as usize)
    }
    /// The provider no longer has this message: record that its headers were looked for, so
    /// the repair does not ask again. Sync removes the message itself.
    pub fn signals_unavailable(&self, a: &str, entry: &str) -> Result<()> {
        self.db.execute(
            "INSERT INTO mail_signals SELECT a,id,1 FROM entries WHERE a=?1 AND id=?2 ON CONFLICT(a,entry) DO NOTHING",
            params![a, entry],
        )?;
        Ok(())
    }
}

/// A copy's subject, To (lowercased), date and Message-ID (round 11).
pub(crate) type CopyLook = (String, Vec<String>, i64, Option<String>);
/// One message's look, from what the store has of it.
pub(crate) fn entry_look(db: &rusqlite::Connection, a: &str, entry: &str) -> Result<Option<CopyLook>> {
    let row: Option<(String, i64, Option<String>)> = db.query_row("SELECT coalesce(h.subject,''),e.date_ms,h.mid FROM entries e LEFT JOIN compose_headers h ON (h.a,h.entry)=(e.a,e.id) WHERE e.a=?1 AND e.id=?2", params![a, entry], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
    let Some((subject, date, mid)) = row else { return Ok(None) };
    let to: Vec<String> = db.prepare("SELECT lower(endpoint) FROM recipients WHERE a=?1 AND entry=?2 AND role='to' AND endpoint IS NOT NULL ORDER BY ordinal")?.query_map(params![a, entry], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
    Ok(Some((subject, to, date, mid.filter(|m| !m.trim().is_empty()))))
}
/// How a submission's copies on the account look now, from what the store has of them.
fn copy_looks(db: &rusqlite::Connection, id: i64) -> Result<Vec<CopyLook>> {
    let rows: Vec<(String, String, String, i64, Option<String>)> = db.prepare("SELECT k.a,k.entry,coalesce(h.subject,''),e.date_ms,h.mid FROM draft_cleanup k JOIN entries e ON (e.a,e.id)=(k.a,k.entry) LEFT JOIN compose_headers h ON (h.a,h.entry)=(k.a,k.entry) WHERE k.after_op=?1")?
        .query_map([id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<rusqlite::Result<_>>()?;
    let mut out = vec![];
    for (a, entry, subject, date, mid) in rows {
        let to: Vec<String> = db.prepare("SELECT lower(endpoint) FROM recipients WHERE a=?1 AND entry=?2 AND role='to' AND endpoint IS NOT NULL ORDER BY ordinal")?.query_map(params![a, entry], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
        out.push((subject, to, date, mid.filter(|m| !m.trim().is_empty())));
    }
    Ok(out)
}
/// One accepted message of a delivery or identities check (round 12: its leftovers are found
/// by the check's token in the subject and the Message-ID kept here, nothing else).
#[derive(Clone, Debug)]
pub struct CheckSent {
    pub id: i64,
    pub a: String,
    pub mid: String,
    pub remote_entry: Option<String>,
    pub subject: String,
}
/// The bracketed token a check's subject carries ("[delivery check 18f4e62e]"), if any.
/// The send check's subject begins with it ("[Inbox test] Account-to-account delivery").
pub const SEND_CHECK_TAG: &str = "[Inbox test]";
pub fn check_token(subject: &str) -> Option<&str> {
    // Round 12: the send check's own messages (the test and its reply) carry one marker too, so
    // a cleanup covers every kind of test message a check sends.
    if let Some(i) = subject.find(SEND_CHECK_TAG) {
        return Some(&subject[i..i + SEND_CHECK_TAG.len()]);
    }
    for tag in ["[delivery check ", "[identity check "] {
        if let Some(i) = subject.find(tag) {
            let rest = &subject[i..];
            let end = rest.find(']')?;
            let token = &rest[tag.len()..end];
            if token.len() == 8 && token.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Some(&rest[..=end]);
            }
        }
    }
    None
}
impl Store {
    /// Every accepted message of a check sent from these accounts (all accounts when empty).
    /// Round 12: a check's message still held or scheduled (the app quit inside its hold)
    /// canceled: a check never sends later on its own. How many.
    pub fn cancel_held_checks(&self) -> Result<usize> {
        Ok(self.db.execute("UPDATE submission SET state='canceled' WHERE state IN ('held','scheduled') AND (check_to IS NOT NULL OR json_extract(draft,'$.action')='DeliveryDiagnostic')", [])?)
    }
    /// Round 12: every check's test messages stored here and not in Trash, by account: the
    /// sender's copy by the ID the provider answered; received copies by the Message-ID sent
    /// with or the one the provider stored for the sender's copy; each carrying the check's
    /// marker in its subject. Local copies not yet matched are left (they go when matched).
    pub fn check_copies(&self) -> Result<Vec<(String, Vec<String>)>> {
        let mut out: std::collections::BTreeMap<String, std::collections::BTreeSet<String>> = Default::default();
        for c in self.check_sent(&[])? {
            let Some(token) = check_token(&c.subject).map(str::to_owned) else { continue };
            let mut mids = vec![c.mid.trim_matches(['<', '>']).to_ascii_lowercase()];
            if let Some(e) = &c.remote_entry
                && let Some(m) = self.db.query_row("SELECT mid FROM compose_headers WHERE a=?1 AND entry=?2", params![c.a, e], |r| r.get::<_, String>(0)).optional()?
            {
                mids.push(m.trim_matches(['<', '>']).to_ascii_lowercase());
            }
            let mut q = self.db.prepare("SELECT e.a,e.id FROM entries e JOIN compose_headers h ON (h.a,h.entry)=(e.a,e.id) WHERE ((e.a=?1 AND e.id=?2) OR lower(trim(h.mid,'<>')) IN (?3,?4)) AND instr(h.subject,?5)>0 AND e.id NOT LIKE '%:out:%' AND NOT EXISTS(SELECT 1 FROM memberships m JOIN collections b ON (b.a,b.id)=(m.a,m.box) WHERE m.a=e.a AND m.entry=e.id AND b.role='trash')")?;
            let rows = q.query_map(params![c.a, c.remote_entry.clone().unwrap_or_default(), mids[0], mids.get(1).cloned().unwrap_or_else(|| mids[0].clone()), token], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
            for r in rows {
                let (a, e) = r?;
                out.entry(a).or_default().insert(e);
            }
        }
        Ok(out.into_iter().map(|(a, v)| (a, v.into_iter().collect())).collect())
    }
    pub fn check_sent(&self, accounts: &[String]) -> Result<Vec<CheckSent>> {
        let rows: Vec<(i64, String, String, Option<String>, String)> = self.db.prepare("SELECT id,a,mid,remote_entry,coalesce(json_extract(draft,'$.fields.subject'),'') FROM submission WHERE state='accepted' ORDER BY id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect::<rusqlite::Result<_>>()?;
        Ok(rows.into_iter()
            .filter(|r| accounts.is_empty() || accounts.contains(&r.1))
            .filter(|r| check_token(&r.4).is_some())
            .map(|(id, a, mid, remote_entry, subject)| CheckSent { id, a, mid, remote_entry, subject })
            .collect())
    }
}
