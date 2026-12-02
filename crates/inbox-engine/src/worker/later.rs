//! Snooze and send later (round 11; docs/engine.md "Round 11: snooze" and "send later"):
//! the commands, and the tick that returns snoozed conversations and releases scheduled
//! messages when their time comes (at once at start for anything overdue).
use super::*;
use inbox_store::later::SNOOZE_LABEL;

impl Worker {
    /// The label (Gmail) or folder (IMAP) of the app's own a snoozed conversation waits in.
    fn snooze_label(&self, a: &str) -> Result<Option<String>> {
        Ok(self.store.catalog()?.boxes.into_iter().find(|b| b.account == a && b.name == SNOOZE_LABEL).map(|b| b.id))
    }
    /// Snooze: out of the inbox (moved to the app's label, made first if missing) until `until_ms`.
    pub(super) fn snooze(&mut self, id: u64, key: Key, until_ms: i64) -> Result<()> {
        self.space_ok()?;
        self.require_mail_writes(&key.account)?;
        if until_ms <= submission::now() {
            return Err(Fault::Invalid);
        }
        let a = &key.account;
        let label = self.snooze_label(a)?;
        let imap_writes = self.store.policy_enabled(a)?;
        if let Some(label) = &label
            && (!imap_writes || self.store.write_rights(a)?.folders.contains(label))
        {
            let r = self.snooze_now(&key, until_ms, label);
            self.reply(id, r);
            return Ok(());
        }
        if !self.snooze_waiting.contains_key(a) {
            if imap_writes {
                self.prepare_imap_snooze(a, label.is_none())?;
            } else if self.google_config(a)?.is_some() {
                self.label_command(LABEL_FOR_SNOOZE, a.clone(), labels::LabelJob::Create { name: SNOOZE_LABEL.into() })?;
            } else {
                return Err(Fault::Provider(s::ProviderFailure::local(s::FailureKind::Permission, "snoozeFolderMissing")));
            }
        }
        self.snooze_waiting.entry(a.clone()).or_default().push((id, key, until_ms));
        Ok(())
    }
    fn prepare_imap_snooze(&mut self, a: &str, create: bool) -> Result<()> {
        let google::Remote::Imap(c, fixture) = self.remote(a)? else { return Err(Fault::Invalid) };
        let epoch = self.accounts.get(a).ok_or(Fault::Stale)?.epoch;
        let a = a.to_owned();
        let dir = self.dir.clone();
        self.jobs.spawn(async move {
            let result = async {
                let mut src = connect(c, dir, fixture, vec![], false).await?;
                let catalog = if create {
                    src.ensure_snooze_folder().await?;
                    Some(src.discover().await?)
                } else {
                    None
                };
                // SELECT learns the actual rights, including folders added after setup.
                Ok((catalog, src.writable_folders().await?))
            }.await;
            Done::ImapSnoozeFolder { a, epoch, result }
        });
        Ok(())
    }
    fn snooze_now(&mut self, key: &Key, until_ms: i64, label: &str) -> Result<Answer> {
        let ids = self.store.scoped_targets("@inboxes", &key.account, &key.id)?;
        if ids.is_empty() {
            return Err(Fault::Stale);
        }
        let now = submission::now();
        let op = self.store.queue_mail(&key.account, &key.id, &ids, &MailAction::Move { collection: label.to_owned() }, now)?;
        self.store.snooze_add(&key.account, &key.id, until_ms, label, now)?;
        self.schedule_mail(&key.account)?;
        self.changed(vec![key.account.clone()], vec![key.clone()], true, true, true, false)?;
        Ok(op.map_or(Answer::NoChange, Answer::Action))
    }
    /// The snooze label was made (or making it failed): the snoozes waiting on it.
    pub(super) fn snooze_label_made(&mut self, a: &str, result: &Result<Answer>) {
        let waiting = self.snooze_waiting.remove(a).unwrap_or_default();
        for (id, key, until) in waiting {
            let r = match (result, self.snooze_label(a)) {
                (Ok(_), Ok(Some(label))) => self.snooze_now(&key, until, &label),
                (Err(f), _) => Err(*f),
                _ => Err(Fault::Stale),
            };
            self.reply(id, r);
        }
    }
    pub(super) fn unsnooze(&mut self, key: &Key) -> Result<Answer> {
        let z = self.store.snooze_of(&key.account, &key.id)?.ok_or(Fault::Stale)?;
        self.return_snoozed(&z, false)?;
        Ok(Answer::Configured)
    }
    /// Undoing the move a `Snooze` made ends that conversation's waiting reminder (Gmail labels
    /// and IMAP moves alike). Undoing any other action on a snoozed conversation, or an undo that
    /// conflicted with a later change, leaves the reminder alone.
    pub(super) fn snooze_undone(&mut self, jobs: &[inbox_store::outbox::Job], inv: Option<i64>) {
        let Some(a) = jobs.first().map(|j| j.a.as_str()) else {
            return;
        };
        let inv_jobs = inv.and_then(|o| crate::log::ok_or_note("store: receipt failed", self.store.receipt(o)));
        let threads: BTreeSet<&str> = jobs.iter().map(|j| j.thread.as_str()).collect();
        for thread in threads {
            let Some(z) = crate::log::ok_or_note("store: snooze_of failed", self.store.snooze_of(a, thread)).flatten() else {
                continue;
            };
            let box_label = format!("box:{}", z.label);
            let reversed = jobs.iter().any(|j| {
                j.thread == thread
                    && !matches!(j.state.as_str(), "satisfied" | "canceled" | "gone" | "conflict" | "rejected")
                    && j.patches.iter().any(|(f, before, desired)| *f == box_label && !*before && *desired)
                    && j.patches.iter().any(|(f, before, desired)| f.starts_with("box:") && *f != box_label && *before && !*desired)
                    && (j.state == "queued"
                        || inv_jobs.as_ref().is_some_and(|list| {
                            list.iter().any(|k| k.inverse == Some(j.id) && !matches!(k.state.as_str(), "conflict" | "gone"))
                        }))
            });
            if reversed {
                crate::log::ok_or_note("store: snooze_cancel failed", self.store.snooze_cancel(a, thread));
            }
        }
    }
    /// Back to the inbox: the label off, Inbox on, unread (when its time came), at the top.
    fn return_snoozed(&mut self, z: &inbox_store::later::Snooze, unread: bool) -> Result<()> {
        let now = submission::now();
        let catalog = self.store.catalog()?;
        let imap = catalog.accounts.iter().any(|a| a.id == z.a && a.kind == "imap");
        let inbox = catalog.boxes.into_iter().find(|b| b.account == z.a && b.role == "inbox").map(|b| b.id);
        let ids = self.store.scoped_targets(&z.label, &z.a, &z.conversation)?;
        if let Some(inbox) = inbox.filter(|_| !ids.is_empty()) {
            if imap {
                self.store.queue_mail(&z.a, &z.conversation, &ids, &MailAction::Move { collection: inbox }, now)?;
            } else {
                self.store.queue_mail(&z.a, &z.conversation, &ids, &MailAction::Label { collection: inbox, apply: true }, now)?;
                self.store.queue_mail(&z.a, &z.conversation, &ids, &MailAction::Label { collection: z.label.clone(), apply: false }, now)?;
            }
            if unread {
                self.store.queue_mail(&z.a, &z.conversation, &ids, &MailAction::Read(false), now)?;
            }
            self.schedule_mail(&z.a)?;
        }
        if unread {
            self.store.snooze_returned(&z.a, &z.conversation, now)?;
        } else {
            self.store.snooze_cancel(&z.a, &z.conversation)?;
        }
        self.changed(vec![z.a.clone()], vec![Key::new(&z.a, &z.conversation)], true, true, true, false)?;
        Ok(())
    }
    /// Send later: hold a message in the outbox until `at_ms`.
    pub(super) fn send_later(&mut self, id: &str, revision: i64, at_ms: i64) -> Result<Answer> {
        if at_ms <= submission::now() + 10_000 {
            return Err(Fault::Invalid);
        }
        let d = self.store.draft(id)?;
        if d.revision != revision {
            return Err(Fault::Stale);
        }
        let (frozen, sender) = self.prepare_submission(&d, false)?;
        let op = self.store.schedule_draft(&d, frozen, &sender.name, &sender.address, at_ms)?;
        self.changed(vec![d.account.clone()], vec![], true, false, false, false)?;
        Ok(Answer::Submission(self.explained(self.store.outgoing(op)?)))
    }
    pub(super) fn reschedule(&mut self, op: i64, at_ms: i64) -> Result<Answer> {
        if at_ms <= submission::now() + 10_000 {
            return Err(Fault::Invalid);
        }
        self.store.schedule_submission(op, at_ms)?;
        let o = self.store.outgoing(op)?;
        self.changed(vec![o.account.clone()], vec![], true, false, false, false)?;
        Ok(Answer::Submission(self.explained(o)))
    }
    /// The next time something here is due (a snooze's return, a scheduled send).
    pub(super) fn next_later(&self) -> Option<i64> {
        let a = self.store.next_snooze().ok().flatten();
        let b = self.store.next_scheduled().ok().flatten();
        a.into_iter().chain(b).chain(self.next_followup()).chain(self.next_quiet()).min()
    }
    /// What is due now: scheduled messages into the ordinary send (sent at once: due now), snoozes
    /// back to the inbox, snoozes moved back elsewhere forgotten. Each at most once.
    pub(super) fn later_tick(&mut self) -> Result<usize> {
        // What was due before this start waits until the others were listened for.
        if self.mesh_starting() {
            return Ok(0);
        }
        let now = submission::now();
        let mut n = 0;
        let mut accounts = BTreeSet::new();
        for op in self.store.scheduled_due(now)? {
            if self.store.release_scheduled(op, now)? {
                n += 1;
                accounts.insert(self.store.outgoing(op)?.account);
            }
        }
        for a in accounts {
            self.schedule_mail(&a)?;
        }
        for (a, c) in self.store.snoozes_ended_elsewhere()? {
            crate::log::note("snooze ended elsewhere", format!("{a} {c}"));
        }
        for z in self.store.snoozes(None)?.into_iter().filter(|z| z.until_ms <= now) {
            if self.require_mail_writes(&z.a).is_ok() {
                self.return_snoozed(&z, true)?;
                n += 1;
            }
        }
        // Follow-ups whose time came with no reply (worker/followup.rs).
        n += self.followup_tick(now)?;
        // New mail a mute or a block takes (worker/quiet.rs).
        n += self.quiet_tick(now)?;
        if n > 0 {
            self.changed(vec![], vec![], true, true, true, false)?;
        }
        Ok(n)
    }
}
/// The label job a snooze started (its answer goes to the snoozes waiting, not to a request).
pub(super) const LABEL_FOR_SNOOZE: u64 = (1 << 62) + 11;
