//! Send Later through the CLI, with an offline profile and a fresh engine for each command.
#![cfg(feature = "lab")]
use rusqlite::Connection;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

fn cli(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_inboxctl"))
        .arg("--profile").arg(dir).args(["--fixture", "--path", "offline"]).args(args)
        .output().expect("run inboxctl")
}

fn run(dir: &Path, args: &[&str]) -> String {
    let out = cli(dir, args);
    assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).expect("CLI output")
}

struct Profile(PathBuf);

impl Profile {
    fn with_draft() -> (Self, Connection, String, String) {
        static NEXT_PROFILE: AtomicUsize = AtomicUsize::new(0);
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        let sequence = NEXT_PROFILE.fetch_add(1, Ordering::Relaxed);
        let profile = Self(std::env::temp_dir().join(format!("crypt-send-later-{}-{}-{sequence}", std::process::id(), now.as_millis())));
        let dir = &profile.0;
        run(dir, &["directory"]);
        let db = Connection::open(dir.join("inbox.sqlite")).unwrap();
        db.execute_batch("
            INSERT INTO accounts VALUES('outbox-test','Work','imap','A','a@example.test',0,'labels',0);
            INSERT INTO imap_accounts(a,host,port,tls,username,credential,fixture_file,server_caps)
                VALUES('outbox-test','127.0.0.1',1,'tls','a@example.test','test',1,'');
            INSERT INTO smtp_settings(a,host,port,starttls,username,sent,append_copy)
                VALUES('outbox-test','127.0.0.1',1,0,'a@example.test','sent',0);
        ").unwrap();
        let reply = run(dir, &["mail", "compose", "outbox-test"]);
        let id = reply.split_whitespace().find_map(|v| v.strip_prefix("draft=")).unwrap().to_owned();
        run(dir, &["mail", "draft-save", &id, "1", "--to", "b@example.test", "--subject", "Send tomorrow"]);
        (profile, db, id, (now.as_millis() + 86_400_000).to_string())
    }
}

impl Drop for Profile {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[test]
fn failed_schedule_keeps_the_draft_and_queues_no_send() {
    let (profile, db, draft, at) = Profile::with_draft();
    db.execute_batch("
        CREATE TRIGGER fail_schedule_insert BEFORE INSERT ON submission WHEN new.state='scheduled'
        BEGIN SELECT raise(ABORT,'schedule write failed'); END;
        CREATE TRIGGER fail_schedule_update BEFORE UPDATE OF state ON submission WHEN new.state='scheduled'
        BEGIN SELECT raise(ABORT,'schedule write failed'); END;
    ").unwrap();
    let out = cli(&profile.0, &["mail", "send-later", &draft, "2", &at]);
    assert!(!out.status.success());
    let store = inbox_store::Store::open(&profile.0, false).unwrap();
    let before_deadline = at.parse::<i64>().unwrap() - 1;
    assert_eq!(store.next_submission("outbox-test", before_deadline).unwrap(), None,
        "the delivery worker could pick up a failed Send Later before the requested time");
    let queued: i64 = db.query_row("SELECT count(*) FROM submission", [], |r| r.get(0)).unwrap();
    assert_eq!(queued, 0, "failed Send Later left a message in the outbox");
    run(&profile.0, &["mail", "draft-show", &draft]);

    db.execute_batch("DROP TRIGGER fail_schedule_insert; DROP TRIGGER fail_schedule_update;").unwrap();
    let reply = run(&profile.0, &["mail", "send-later", &draft, "2", &at]);
    assert!(reply.contains("state=scheduled"), "{reply}");
    assert!(reply.contains(&format!("scheduled_ms=Some({at})")), "{reply}");
    let undo = run(&profile.0, &["mail", "undo-send", "1"]);
    assert!(undo.contains(&format!("draft={draft}")), "{undo}");
}

#[test]
fn scheduled_send_stays_visible_after_128_newer_submissions() {
    let (profile, db, draft, at) = Profile::with_draft();
    run(&profile.0, &["mail", "send-later", &draft, "2", &at]);
    db.execute_batch("
        WITH RECURSIVE seq(n) AS (VALUES(1) UNION ALL SELECT n+1 FROM seq WHERE n<128)
        INSERT INTO submission(a,state,due,mid,draft,raw,envelope,sender,name,reply)
        SELECT a,'accepted',due,'newer-'||n,draft,raw,envelope,sender,name,reply FROM submission,seq WHERE id=1;
    ").unwrap();
    let store = inbox_store::Store::open(&profile.0, false).unwrap();
    assert_eq!(store.next_scheduled().unwrap(), Some(at.parse().unwrap()));
    let list = run(&profile.0, &["mail", "outgoing-list", "outbox-test"]);
    assert!(list.lines().any(|line| line.starts_with("action_id=1 ") && line.contains("state=scheduled")));
}
