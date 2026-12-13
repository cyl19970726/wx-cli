//! Two distinct authority paths, one bounded read of existing managed journals.
//! Caller identity is checked by the restricted gateway or by the trusted local
//! operator's OS permissions. Arguments select a grant; they do not authenticate it.
use std::error::Error;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};

use super::{binding, check_id, invalid, private, Binding, DB_NAME};
use crate::cmd::{outgoing, shared_session_scope};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(serde::Deserialize)]
struct Marker {
    version: u32,
    root: String,
}

#[derive(Debug, clap::Args)]
pub struct Query {
    #[arg(long)]
    pub(super) conversation_id: String,
    #[arg(long)]
    pub(super) channel_state_dir: PathBuf,
    #[arg(long)]
    pub(super) owner: String,
    #[arg(long)]
    pub(super) expected_epoch: i64,
    #[arg(long)]
    pub(super) request_id: String,
}

pub(super) enum Origin<'a> {
    Application {
        session: &'a str,
        publisher: &'a str,
    },
    LocalOwner {
        channel: &'a str,
        session: &'a str,
    },
}

fn require(condition: bool) -> Result<()> {
    condition.then_some(()).ok_or_else(unavailable)
}

fn unavailable() -> Box<dyn Error> {
    invalid("original receipt unavailable")
}

/// Dispatch results that end a send whose indeterminate attempt was proven
/// never submitted: owner review through abandon-unsent, the TEXT send-button
/// guard, or the IMAGE copy guard (never a text reply). Each is set only from
/// unknown/indeterminate, and a done dispatch is never queued again.
pub(super) const NOT_SUBMITTED: [&str; 3] = [
    "abandoned_pre_submit",
    "text_button_guard_rejected",
    "image_prepare_rejected",
];

/// A managed store's rollback journal exists: a write is in progress. This
/// refusal is temporary; a caller that can wait leaves its work queued.
#[derive(Debug)]
pub(super) struct JournalBusy;

impl std::fmt::Display for JournalBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("managed journal write in progress")
    }
}

impl Error for JournalBusy {}

// The managed stores use rollback journals. A read-only SQLite connection
// alone can still create WAL sidecars. Refuse WAL and incomplete files before
// the first SQLite call, and never use immutable=1 on a changing journal.
pub(super) fn reader(dir: &Path, name: &str) -> Result<Connection> {
    let path = dir.join(name);
    private(&path, false)?;
    let mut header = [0; 20];
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)?
        .read_exact(&mut header)?;
    require(&header[..16] == b"SQLite format 3\0" && header[18..] == [1, 1])?;
    for suffix in ["-journal", "-wal", "-shm"] {
        match fs::symlink_metadata(dir.join(format!("{name}{suffix}"))) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Ok(_) if suffix == "-journal" => return Err(Box::new(JournalBusy)),
            _ => return Err(unavailable()),
        }
    }
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
    Ok(db)
}

impl Query {
    pub(super) fn read(&self, root: &Path, origin: Origin<'_>) -> Result<Value> {
        // Do not pass filesystem, SQL or per-request failures to the caller.
        self.lookup(root, origin).map_err(|_| unavailable())
    }

    fn lookup(&self, root: &Path, origin: Origin<'_>) -> Result<Value> {
        check_id(&self.owner)?;
        outgoing::check_request_id(&self.request_id)?;
        let state = &self.channel_state_dir;
        for dir in [root, state.as_path()] {
            private(dir, true)?;
            require(dir.is_absolute() && dir.canonicalize()?.as_os_str() == dir.as_os_str())?;
        }
        let marker = state.join("managed-coordinator.json");
        private(&marker, false)?;
        let saved: Marker = serde_json::from_slice(&fs::read(marker)?)?;
        require(saved.version == 1 && saved.root == root.to_str().ok_or_else(unavailable)?)?;

        // Hold the coordinator and channel read locks through the outbox
        // lookup. A concurrent handback cannot change an already checked grant.
        let mut coordinator = reader(root, DB_NAME)?;
        let grant = coordinator.transaction()?;
        let version: i64 = grant.pragma_query_value(None, "user_version", |r| r.get(0))?;
        require(version == 1)?;
        let b = binding(&grant, &self.conversation_id)?;
        require(
            b.state.as_os_str() == state.as_os_str()
                && b.owner == self.owner
                && self.expected_epoch > 0
                && b.epoch == self.expected_epoch
                && b.control == "active",
        )?;
        let publisher = match origin {
            Origin::Application { session, publisher } => {
                outgoing::check_publisher(publisher)?;
                let prefix = format!("{publisher}.");
                let key = self
                    .request_id
                    .strip_prefix(&prefix)
                    .ok_or_else(unavailable)?;
                outgoing::check_request_id(key)?;
                require(!key.starts_with(&prefix) && b.session_ref.as_deref() == Some(session))?;
                let scoped: bool = grant.query_row(
                    "SELECT EXISTS(SELECT 1 FROM session_scope WHERE session_ref=?1 AND conversation_id=?2)",
                    params![session, self.conversation_id], |r| r.get(0))?;
                if shared_session_scope::has_history(&grant, session)? {
                    require(shared_session_scope::allowed(
                        &grant,
                        session,
                        &self.conversation_id,
                        &b.owner,
                        b.epoch,
                    )?)?;
                } else {
                    require(scoped)?;
                }
                Some(publisher)
            }
            Origin::LocalOwner { channel, session } => {
                require(
                    !channel.is_empty()
                        && !session.is_empty()
                        && b.channel_id == channel
                        && b.session_id == session,
                )?;
                None
            }
        };
        let mut channel = reader(state, "channel.sqlite3")?;
        let route = channel.transaction()?;
        route.query_row(
            "SELECT 1 FROM channel_binding WHERE singleton=1 AND channel_id=?1 AND session_id=?2",
            params![b.channel_id, b.session_id],
            |_| Ok(()),
        )?;
        let mut outbox = reader(state, "outgoing.sqlite3")?;
        let journal = outbox.transaction()?;
        let (status, attempt) = self.result(&journal, &b, publisher)?;
        let status = self.check_dispatch(&grant, &b, &status)?;
        Ok(json!({"status":status, "attempt_number":attempt}))
    }

    // Cancellation can retire a dispatch while leaving the original managed
    // intent untouched. Read both under the grant snapshot, without reconciling.
    // Returns the status to report: an indeterminate attempt that the
    // dispatcher proved never submitted reads as failed.
    pub(super) fn check_dispatch(
        &self,
        grant: &Connection,
        b: &Binding,
        status: &str,
    ) -> Result<String> {
        let row: Option<(bool, String, Option<String>)> = grant.query_row(
            "SELECT operation='send' AND channel_id=?3 AND epoch=?4
                    AND EXISTS(SELECT 1 FROM surface WHERE singleton=1 AND active_dispatch IS NOT d.id),
                    status, result FROM dispatch d WHERE conversation_id=?1 AND request_id=?2",
            params![self.conversation_id, self.request_id, b.channel_id, b.epoch],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).optional()?;
        let Some((matched, state, result)) = row else {
            // An unattempted intent alone is no proof of dispatch.
            require(status == "managed_queued")?;
            return Ok(status.to_owned());
        };
        require(matched)?;
        if state == "done"
            && result
                .as_deref()
                .is_some_and(|r| NOT_SUBMITTED.contains(&r))
        {
            // The outbox keeps the original indeterminate attempt; a later
            // positive observation would contradict the proof and is refused.
            require(status == "indeterminate")?;
            return Ok("failed".to_owned());
        }
        require(matches!(
            (state.as_str(), result.as_deref(), status),
            (
                "queued",
                None | Some("not_attempted" | "restored_before_attempt"),
                "managed_queued"
            ) | ("unknown", Some("attempt_recorded"), "attempt_recorded")
                | ("unknown", Some("indeterminate"), "indeterminate")
                | (
                    "unknown",
                    Some("lease_expired_requires_review"),
                    "attempt_recorded" | "indeterminate"
                )
                | (
                    "done",
                    Some("ui_observed"),
                    "ui_observed" | "recipient_confirmed"
                )
                | ("done", Some("recipient_confirmed"), "recipient_confirmed")
                // A definitely failed first attempt. Completion blocks the
                // dispatch for owner review; it is never retried.
                | ("blocked", Some("failed_requires_review"), "failed")
        ))?;
        Ok(status.to_owned())
    }

    pub(super) fn result(
        &self,
        db: &Connection,
        b: &Binding,
        publisher: Option<&str>,
    ) -> Result<(String, i64)> {
        // IS binds a NULL publisher only on the local-owner path. An orphan
        // cannot pass either path because both require the original epoch.
        let (status, attempt, receipt, evidence): (String, i64, Option<String>, Option<String>) = db.query_row(
            "SELECT status, attempt_number, receipt_evidence, result_evidence FROM outgoing_intent
              WHERE request_id=?1 AND channel_id=?2 AND session_id=?3
                AND managed_owner=?4 AND managed_epoch=?5 AND publisher_id IS ?6
                AND content_kind='text' AND length(text)>0
                AND media_path IS NULL AND media_sha256 IS NULL
                AND media_mime_type IS NULL AND media_size_bytes IS NULL
                AND EXISTS (SELECT 1 FROM managed_control WHERE singleton=1 AND gate=0)",
            params![
                self.request_id,
                b.channel_id,
                b.session_id,
                b.owner,
                b.epoch,
                publisher
            ],
            |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)),
        )?;
        require(valid_evidence(
            receipt.as_deref(),
            status == "recipient_confirmed",
        ))?;
        let finished = !matches!(status.as_str(), "managed_queued" | "attempt_recorded");
        require(valid_evidence(evidence.as_deref(), finished))?;
        let (count, latest): (i64, i64) = db.query_row(
            "SELECT count(*),coalesce(max(attempt_number),0) FROM outgoing_attempt WHERE request_id=?1",
            [&self.request_id], |r| Ok((r.get(0)?,r.get(1)?)))?;
        require(count == attempt && latest == attempt)?;
        if attempt == 0 {
            require(status == "managed_queued")?;
        } else {
            let observed = matches!(status.as_str(), "ui_observed" | "recipient_confirmed");
            require(
                observed
                    || matches!(
                        status.as_str(),
                        "attempt_recorded" | "failed" | "indeterminate"
                    ),
            )?;
            // Positive late observation deliberately retains the original
            // indeterminate attempt. Never infer a receipt from its status.
            let original: Option<String> = db.query_row(
                "SELECT result_evidence FROM outgoing_attempt a WHERE request_id=?1 AND attempt_number=?2
                  AND (CASE WHEN a.status='attempt_recorded' THEN finished_at IS NULL
                            ELSE finished_at>=claimed_at END)
                  AND ((a.status=?3 AND a.result_evidence IS ?6)
                    OR (?3='ui_observed' AND a.status='indeterminate' AND ?2=1
                    AND EXISTS (SELECT 1 FROM outgoing_observation o WHERE o.request_id=a.request_id
                      AND o.attempt_number=1 AND o.channel_id=?4 AND o.session_id=?5
                      AND o.original_status='indeterminate' AND o.original_path=a.result_evidence
                      AND o.verified_path=?6 AND o.original_path<>o.verified_path)))",
                params![
                    self.request_id,
                    attempt,
                    if observed { "ui_observed" } else { &status },
                    b.channel_id,
                    b.session_id,
                    evidence
                ],
                |row| row.get(0),
            )?;
            require(valid_evidence(original.as_deref(), finished))?;
        }
        Ok((status, attempt))
    }
}

fn valid_evidence(value: Option<&str>, expected: bool) -> bool {
    match value {
        Some(text) => expected && !text.trim().is_empty(),
        None => !expected,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cmd::coordinator::{self, enroll, InputMode, ReplyPolicy};
    use std::collections::BTreeMap;
    use std::os::unix::fs::symlink;

    const REQUEST: &str = "example.note";
    const SESSION: &str = "pinned-session";
    fn app() -> Origin<'static> {
        Origin::Application {
            session: SESSION,
            publisher: "example",
        }
    }

    fn setup() -> (tempfile::TempDir, PathBuf, Query, Binding) {
        let (temp, state, root) = coordinator::tests::fixture();
        enroll(
            &root,
            "conversation",
            &state,
            "operator",
            InputMode::Push,
            ReplyPolicy::Authorized,
        )
        .unwrap();
        let root = root.canonicalize().unwrap();
        let db = Connection::open(root.join(DB_NAME)).unwrap();
        db.execute("UPDATE binding SET session_ref=?1", [SESSION])
            .unwrap();
        let b = binding(&db, "conversation").unwrap();
        let out = Connection::open(state.join("outgoing.sqlite3")).unwrap();
        for (id, publisher) in [
            (REQUEST, Some("example")),
            ("example.local", None),
            ("example.unrelated", Some("elsewhere")),
        ] {
            out.execute("INSERT INTO outgoing_intent(request_id,channel_id,session_id,text,status,managed_owner,managed_epoch,publisher_id,created_at,updated_at)
                VALUES(?1,?2,?3,'test text','queued','operator',1,?4,1,1)",
                params![id,b.channel_id,b.session_id,publisher]).unwrap();
        }
        let query = Query {
            conversation_id: "conversation".into(),
            channel_state_dir: state.canonicalize().unwrap(),
            owner: "operator".into(),
            expected_epoch: 1,
            request_id: REQUEST.into(),
        };
        (temp, root, query, b)
    }

    fn files(root: &Path, query: &Query) -> BTreeMap<PathBuf, Vec<u8>> {
        [root, &query.channel_state_dir]
            .iter()
            .flat_map(|p| fs::read_dir(p).unwrap())
            .map(|entry| {
                let path = entry.unwrap().path();
                let content = fs::read(&path).unwrap();
                (path, content)
            })
            .collect()
    }

    #[test]
    fn publisher_and_local_receipts_cannot_cross_origins_or_epochs() {
        let (_temp, root, mut q, b) = setup();
        let local = || Origin::LocalOwner {
            channel: &b.channel_id,
            session: &b.session_id,
        };
        let pending = json!({"status":"managed_queued","attempt_number":0});
        let before = files(&root, &q);
        assert_eq!(q.read(&root, app()).unwrap(), pending);
        assert!(q.read(&root, local()).is_err());
        assert!(q
            .read(
                &root,
                Origin::Application {
                    session: "other",
                    publisher: "example"
                }
            )
            .is_err());
        q.request_id = "example.unrelated".into();
        assert!(q.read(&root, app()).is_err());
        q.request_id = "example.local".into();
        assert!(q.read(&root, app()).is_err());
        assert_eq!(q.read(&root, local()).unwrap(), pending);
        assert!(q
            .read(
                &root,
                Origin::LocalOwner {
                    channel: "wrong",
                    session: &b.session_id
                }
            )
            .is_err());
        assert!(q
            .read(
                &root,
                Origin::LocalOwner {
                    channel: &b.channel_id,
                    session: "wrong"
                }
            )
            .is_err());
        q.expected_epoch = 2;
        assert!(q.read(&root, local()).is_err());
        assert_eq!(before, files(&root, &q));
        coordinator::configure(
            &root,
            "conversation",
            1,
            "operator",
            InputMode::Push,
            ReplyPolicy::Authorized,
        )
        .unwrap();
        assert!(q.read(&root, local()).is_err());
        let out = Connection::open(b.state.join("outgoing.sqlite3")).unwrap();
        out.execute(
            "UPDATE outgoing_intent SET managed_epoch=2, managed_owner=NULL",
            [],
        )
        .unwrap();
        assert!(q.read(&root, local()).is_err());
    }

    #[test]
    fn cancelled_blocked_and_mismatched_dispatches_never_look_queued() {
        let (_temp, root, mut q, b) = setup();
        let db = Connection::open(root.join(DB_NAME)).unwrap();
        for id in [REQUEST, "example.local"] {
            coordinator::enqueue(&root, "conversation", id, 1, false).unwrap();
        }
        for (change, allowed) in [
            ("status='queued',result='not_attempted'", true),
            ("status='queued',result='restored_before_attempt'", true),
            ("status='done',result='cancelled_by_user'", false),
            (
                "status='blocked',result='expired_requires_owner_review'",
                false,
            ),
            // Only a definitely failed first attempt maps from this pair.
            ("status='blocked',result='failed_requires_review'", false),
            ("status='done',result='ui_observed'", false),
            ("status='claimed',result=NULL", false),
            ("status='unknown',result='indeterminate'", false),
            ("status='queued',result=NULL,epoch=2", false),
            ("epoch=1,operation='focus'", false),
            ("operation='send',channel_id='other'", false),
        ] {
            db.execute(&format!("UPDATE dispatch SET {change}"), [])
                .unwrap();
            let before = files(&root, &q);
            q.request_id = REQUEST.into();
            assert_eq!(q.read(&root, app()).is_ok(), allowed, "{change}");
            q.request_id = "example.local".into();
            let owner = Origin::LocalOwner {
                channel: &b.channel_id,
                session: &b.session_id,
            };
            assert_eq!(q.read(&root, owner).is_ok(), allowed, "{change}");
            assert_eq!(before, files(&root, &q));
        }
    }

    #[test]
    fn missing_and_inconsistent_attempts_refuse_but_late_observation_is_retained() {
        let (_temp, root, q, b) = setup();
        let db = Connection::open(b.state.join("outgoing.sqlite3")).unwrap();
        let dispatch = Connection::open(root.join(DB_NAME)).unwrap();
        coordinator::enqueue(&root, "conversation", REQUEST, 1, false).unwrap();
        dispatch
            .execute(
                "UPDATE dispatch SET status='unknown',result='attempt_recorded'",
                [],
            )
            .unwrap();
        db.execute("UPDATE outgoing_intent SET attempt_number=1,status='attempt_recorded' WHERE request_id=?1",[REQUEST]).unwrap();
        assert!(q.read(&root, app()).is_err());
        db.execute_batch("BEGIN; UPDATE managed_control SET gate=1;
            INSERT INTO outgoing_attempt(request_id,attempt_number,status,claimed_at) VALUES('example.note',1,'attempt_recorded',1);
            UPDATE managed_control SET gate=0; COMMIT;").unwrap();
        assert_eq!(q.read(&root, app()).unwrap()["status"], "attempt_recorded");
        outgoing::record_result(
            &b.state,
            REQUEST,
            1,
            outgoing::AttemptResult::Indeterminate,
            "test evidence",
        )
        .unwrap();
        assert!(q.read(&root, app()).is_err());
        dispatch
            .execute("UPDATE dispatch SET result='indeterminate'", [])
            .unwrap();
        let before = files(&root, &q);
        for _ in 0..2 {
            assert_eq!(
                q.read(&root, app()).unwrap(),
                json!({"status":"indeterminate","attempt_number":1})
            );
        }
        assert_eq!(before, files(&root, &q));
        db.execute(
            "UPDATE outgoing_intent SET status='ui_observed',result_evidence='new' WHERE request_id=?1",
            [REQUEST],
        )
        .unwrap();
        assert!(q.read(&root, app()).is_err());
        db.execute("INSERT INTO outgoing_observation VALUES(?1,1,?2,?3,1,1,'indeterminate','test evidence','digest','new','digest',2)",
            params![REQUEST,b.channel_id,b.session_id]).unwrap();
        assert!(q.read(&root, app()).is_err());
        dispatch
            .execute("UPDATE dispatch SET status='done',result='ui_observed'", [])
            .unwrap();
        assert_eq!(q.read(&root, app()).unwrap()["status"], "ui_observed");
        outgoing::confirm_recipient(&b.state, REQUEST, "independent fixture").unwrap();
        assert_eq!(
            q.read(&root, app()).unwrap()["status"],
            "recipient_confirmed"
        );
        dispatch
            .execute("UPDATE dispatch SET result='recipient_confirmed'", [])
            .unwrap();
        assert_eq!(
            q.read(&root, app()).unwrap()["status"],
            "recipient_confirmed"
        );
        dispatch.execute("DELETE FROM dispatch", []).unwrap();
        assert!(q.read(&root, app()).is_err());
        // Restore this synthetic test's dispatch for the next independent check.
        dispatch.execute("INSERT INTO dispatch(conversation_id,request_id,operation,channel_id,epoch,status,result,created_at,updated_at)
            VALUES('conversation',?1,'send',?2,1,'done','ui_observed',1,2)",params![REQUEST,b.channel_id]).unwrap();
        db.execute(
            "UPDATE outgoing_intent SET receipt_evidence=NULL WHERE request_id=?1",
            [REQUEST],
        )
        .unwrap();
        assert!(q.read(&root, app()).is_err());
    }

    #[test]
    fn a_marker_must_identify_exactly_one_original_coordinator() {
        let (_temp, root, q, b) = setup();
        let marker = b.state.join("managed-coordinator.json");
        let path = serde_json::to_string(&root).unwrap();
        for contents in [
            format!(r#"{{"version":1,"root":"unrelated","root":{path}}}"#),
            format!(r#"{{"version":2,"version":1,"root":{path}}}"#),
            format!(
                r#"{{"version":1,"root":{} }}"#,
                serde_json::to_string(&b.state).unwrap()
            ),
        ] {
            fs::write(&marker, &contents).unwrap();
            assert!(q.read(&root, app()).is_err());
            assert_eq!(fs::read_to_string(&marker).unwrap(), contents);
        }
    }

    #[test]
    fn a_definitely_failed_first_attempt_reads_as_failed_once_blocked() {
        let (_temp, root, q, b) = setup();
        let db = Connection::open(b.state.join("outgoing.sqlite3")).unwrap();
        let dispatch = Connection::open(root.join(DB_NAME)).unwrap();
        coordinator::enqueue(&root, "conversation", REQUEST, 1, false).unwrap();
        db.execute_batch("BEGIN; UPDATE managed_control SET gate=1;
            UPDATE outgoing_intent SET attempt_number=1,status='attempt_recorded' WHERE request_id='example.note';
            INSERT INTO outgoing_attempt(request_id,attempt_number,status,claimed_at) VALUES('example.note',1,'attempt_recorded',1);
            UPDATE managed_control SET gate=0; COMMIT;").unwrap();
        outgoing::record_result(
            &b.state,
            REQUEST,
            1,
            outgoing::AttemptResult::Failed,
            "test evidence",
        )
        .unwrap();
        for (change, allowed) in [
            ("status='unknown',result='attempt_recorded'", false),
            ("status='blocked',result='outbox_state_changed'", false),
            ("status='blocked',result='failed_requires_review'", true),
        ] {
            dispatch
                .execute(&format!("UPDATE dispatch SET {change}"), [])
                .unwrap();
            let read = q.read(&root, app());
            assert_eq!(read.is_ok(), allowed, "{change}");
            if allowed {
                assert_eq!(read.unwrap(), json!({"status":"failed","attempt_number":1}));
            }
        }
    }

    #[test]
    fn a_send_proven_never_submitted_reads_as_failed() {
        let (_temp, root, q, b) = setup();
        let db = Connection::open(b.state.join("outgoing.sqlite3")).unwrap();
        let dispatch = Connection::open(root.join(DB_NAME)).unwrap();
        coordinator::enqueue(&root, "conversation", REQUEST, 1, false).unwrap();
        db.execute_batch("BEGIN; UPDATE managed_control SET gate=1;
            UPDATE outgoing_intent SET attempt_number=1,status='indeterminate',result_evidence='test evidence' WHERE request_id='example.note';
            INSERT INTO outgoing_attempt(request_id,attempt_number,status,result_evidence,claimed_at,finished_at) VALUES('example.note',1,'indeterminate','test evidence',1,2);
            UPDATE managed_control SET gate=0; COMMIT;").unwrap();
        let mut cases = vec![
            (
                "status='unknown',result='indeterminate'".to_owned(),
                Some("indeterminate"),
            ),
            ("status='done',result='ui_observed'".to_owned(), None),
            (
                "status='blocked',result='failed_requires_review'".to_owned(),
                None,
            ),
        ];
        for result in NOT_SUBMITTED {
            cases.push((format!("status='done',result='{result}'"), Some("failed")));
        }
        for (change, expected) in cases {
            dispatch
                .execute(&format!("UPDATE dispatch SET {change}"), [])
                .unwrap();
            let read = q.read(&root, app());
            match expected {
                Some(status) => assert_eq!(
                    read.unwrap(),
                    json!({"status":status,"attempt_number":1}),
                    "{change}"
                ),
                None => assert!(read.is_err(), "{change}"),
            }
        }
        // A later positive observation contradicts the proof: no answer.
        db.execute_batch(
            "BEGIN; UPDATE managed_control SET gate=1;
            UPDATE outgoing_intent SET status='ui_observed' WHERE request_id='example.note';
            UPDATE outgoing_attempt SET status='ui_observed' WHERE request_id='example.note';
            UPDATE managed_control SET gate=0; COMMIT;",
        )
        .unwrap();
        assert!(q.read(&root, app()).is_err());
    }

    #[test]
    fn a_rollback_journal_is_a_temporary_refusal() {
        let (_temp, _root, _q, b) = setup();
        let name = "outgoing.sqlite3";
        let journal = b.state.join(format!("{name}-journal"));
        fs::write(&journal, b"").unwrap();
        assert!(reader(&b.state, name).unwrap_err().is::<JournalBusy>());
        fs::remove_file(&journal).unwrap();
        let wal = b.state.join(format!("{name}-wal"));
        fs::write(&wal, b"").unwrap();
        let refused = reader(&b.state, name).unwrap_err();
        assert!(!refused.is::<JournalBusy>());
        assert_eq!(refused.to_string(), "original receipt unavailable");
        fs::remove_file(&wal).unwrap();
        assert!(reader(&b.state, name).is_ok());
    }

    #[test]
    fn receipts_never_create_upgrade_or_follow_an_existing_journal_link() {
        let (_temp, root, q, b) = setup();
        let path = b.state.join("outgoing.sqlite3");
        let original = b.state.join("saved");
        fs::rename(&path, &original).unwrap();
        let denied = || {
            assert_eq!(
                q.read(&root, app()).unwrap_err().to_string(),
                "original receipt unavailable"
            )
        };
        denied();
        assert!(!path.exists());
        symlink(&original, &path).unwrap();
        denied();
        fs::remove_file(&path).unwrap();
        fs::hard_link(&original, &path).unwrap();
        denied();
        fs::remove_file(&path).unwrap();
        let old = Connection::open(&path).unwrap();
        old.execute(
            "CREATE TABLE outgoing_intent(request_id TEXT PRIMARY KEY)",
            [],
        )
        .unwrap();
        drop(old);
        let before = files(&root, &q);
        denied();
        assert_eq!(before, files(&root, &q));
        fs::remove_file(&path).unwrap();
        fs::rename(&original, &path).unwrap();
        let db = Connection::open(&path).unwrap();
        db.pragma_update(None, "journal_mode", "WAL").unwrap();
        drop(db);
        let before = files(&root, &q);
        denied();
        assert_eq!(before, files(&root, &q));
    }
}
