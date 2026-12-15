//! Opt-in publisher replies. Each claim that issues a new lease token adds one
//! immutable claim generation; only the generation holding the recorded turn can
//! create, and a creation stays bound to that generation. One creation per
//! delivery, ever. The original intent, dispatch and creation proof commit
//! together using SQLite's attached rollback journals. No second queue or
//! desktop action.
use super::{
    binding, check_id, inbox_complete_mode, invalid, now, private, receipt, Binding, Decision,
    DecisionInput, TurnEnd, DB_NAME,
};
use crate::cmd::{outgoing, shared_session_scope};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::error::Error;
use std::io::Read;
use std::path::{Path, PathBuf};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn deny() -> Box<dyn Error> {
    invalid("original publisher reply unavailable")
}
fn check(ok: bool) -> Result<()> {
    ok.then_some(()).ok_or_else(deny)
}
fn hash(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}
fn read<T: serde::de::DeserializeOwned>() -> Result<T> {
    let mut bytes = Vec::new();
    std::io::stdin().take(131073).read_to_end(&mut bytes)?;
    check(bytes.len() <= 131072)?;
    serde_json::from_slice(&bytes).map_err(|_| deny())
}

fn columns(db: &Connection, table: &str) -> Result<Vec<String>> {
    Ok(db
        .prepare(&format!("PRAGMA table_info({table})"))?
        .query_map([], |r| r.get::<_, String>(1))?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

const SHAPE: [(&str, &str); 2] = [
    ("publisher_reply_claim", "id"),
    ("publisher_reply_creation", "claim_id"),
];

/// No release had these tables. An unreleased build may have left an earlier
/// one-claim-per-delivery shape; it is never reinterpreted or migrated.
fn earlier_shape(db: &Connection) -> Result<bool> {
    for (table, column) in SHAPE {
        let names = columns(db, table)?;
        if !names.is_empty() && !names.iter().any(|name| name == column) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Both tables exist in this build's shape.
fn current(db: &Connection) -> Result<bool> {
    for (table, column) in SHAPE {
        if !columns(db, table)?.iter().any(|name| name == column) {
            return Ok(false);
        }
    }
    Ok(true)
}

fn review() -> Box<dyn Error> {
    invalid("publisher reply tables from an unreleased build require review")
}

/// Every publisher reply operation refuses an earlier shape for review.
/// Nothing else on the host stops.
fn require_current(db: &Connection) -> Result<()> {
    if current(db)? {
        Ok(())
    } else {
        Err(review())
    }
}

/// For the shared legacy paths: true when the publisher checks do not apply
/// because the tables have an earlier shape that holds nothing for this
/// delivery. A delivery that shape recorded stops for review.
fn untouched(db: &Connection, id: i64) -> Result<bool> {
    if current(db)? {
        return Ok(false);
    }
    for (table, _) in SHAPE {
        if columns(db, table)?.is_empty() {
            continue;
        }
        let used: bool = db.query_row(
            &format!("SELECT EXISTS(SELECT 1 FROM {table} WHERE delivery_id=?1)"),
            [id],
            |r| r.get(0),
        )?;
        if used {
            return Err(review());
        }
    }
    Ok(true)
}

pub(super) fn ensure_schema(db: &Connection) -> Result<()> {
    // Leave an earlier shape as it is. Only publisher reply operations refuse
    // it, so other conversations keep working until an operator reviews it.
    if earlier_shape(db)? {
        return Ok(());
    }
    db.execute_batch(
        "
    CREATE TABLE IF NOT EXISTS publisher_reply_claim (
        id INTEGER PRIMARY KEY AUTOINCREMENT, delivery_id INTEGER NOT NULL,
        conversation_id TEXT NOT NULL, owner TEXT NOT NULL, epoch INTEGER NOT NULL,
        session_ref TEXT NOT NULL, thread_id TEXT NOT NULL, publisher TEXT NOT NULL,
        token_hash TEXT UNIQUE NOT NULL, cursor_start INTEGER NOT NULL, cursor_end INTEGER NOT NULL
    );
    CREATE INDEX IF NOT EXISTS publisher_reply_claim_delivery ON publisher_reply_claim(delivery_id);
    CREATE TABLE IF NOT EXISTS publisher_reply_creation (
        delivery_id INTEGER PRIMARY KEY, claim_id INTEGER UNIQUE NOT NULL,
        creation_id TEXT UNIQUE NOT NULL, request_id TEXT UNIQUE NOT NULL, turn_id TEXT NOT NULL,
        text_sha256 TEXT NOT NULL, dispatch_id INTEGER UNIQUE NOT NULL,
        channel_id TEXT NOT NULL, session_id TEXT NOT NULL
    );
    CREATE TRIGGER IF NOT EXISTS reply_claim_no_replace BEFORE INSERT ON publisher_reply_claim
      WHEN EXISTS(SELECT 1 FROM publisher_reply_claim WHERE token_hash=NEW.token_hash)
      BEGIN SELECT RAISE(ABORT,'retained publisher claim'); END;
    CREATE TRIGGER IF NOT EXISTS reply_creation_no_replace BEFORE INSERT ON publisher_reply_creation
      WHEN EXISTS(SELECT 1 FROM publisher_reply_creation WHERE delivery_id=NEW.delivery_id
        OR claim_id=NEW.claim_id OR creation_id=NEW.creation_id OR request_id=NEW.request_id
        OR dispatch_id=NEW.dispatch_id)
      BEGIN SELECT RAISE(ABORT,'retained publisher creation'); END;
    CREATE TRIGGER IF NOT EXISTS reply_claim_no_update BEFORE UPDATE ON publisher_reply_claim
      BEGIN SELECT RAISE(ABORT,'immutable publisher claim'); END;
    CREATE TRIGGER IF NOT EXISTS reply_claim_no_delete BEFORE DELETE ON publisher_reply_claim
      BEGIN SELECT RAISE(ABORT,'retained publisher claim'); END;
    CREATE TRIGGER IF NOT EXISTS reply_creation_no_update BEFORE UPDATE ON publisher_reply_creation
      BEGIN SELECT RAISE(ABORT,'immutable publisher creation'); END;
    CREATE TRIGGER IF NOT EXISTS reply_creation_no_delete BEFORE DELETE ON publisher_reply_creation
      BEGIN SELECT RAISE(ABORT,'retained publisher creation'); END;",
    )?;
    Ok(())
}

pub(super) fn has_claim(db: &Connection, id: i64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM publisher_reply_claim WHERE delivery_id=?1)",
        [id],
        |r| r.get(0),
    )?)
}
pub(super) fn has_creation(db: &Connection, id: i64) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS(SELECT 1 FROM publisher_reply_creation WHERE delivery_id=?1)",
        [id],
        |r| r.get(0),
    )?)
}

/// The publisher claim generation this lease token belongs to. A legacy
/// claim adds no generation, so its lease has none.
fn lease_claim(db: &Connection, id: i64, token: &str) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            "SELECT id FROM publisher_reply_claim WHERE delivery_id=?1 AND token_hash=?2",
            params![id, hash(token)],
            |r| r.get(0),
        )
        .optional()?)
}

/// The generation holding the delivery's recorded turn, or else its lease.
fn turn_claim(db: &Connection, id: i64) -> Result<Option<i64>> {
    let lease: Option<String> = db
        .query_row(
            "SELECT coalesce(transport_token,token) FROM delivery WHERE id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    match lease {
        Some(lease) => lease_claim(db, id, &lease),
        None => Ok(None),
    }
}

fn creation_claim(db: &Connection, id: i64) -> Result<Option<i64>> {
    Ok(db
        .query_row(
            "SELECT claim_id FROM publisher_reply_creation WHERE delivery_id=?1",
            [id],
            |r| r.get(0),
        )
        .optional()?)
}

/// Can the creating turn end without a send? A blocked, unattempted dispatch
/// can return to the queue after owner review, but can only send while that
/// turn is live. The caller ends the turn or lease in this same transaction.
fn creation_stopped(db: &Connection, id: i64) -> Result<bool> {
    let row: Option<(String, Option<String>)> = db
        .query_row(
            "SELECT d.status,d.result FROM publisher_reply_creation p
             JOIN dispatch d ON d.id=p.dispatch_id WHERE p.delivery_id=?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((state, result)) = row else {
        return Ok(false);
    };
    match (state.as_str(), result.as_deref()) {
        ("blocked", _) => Ok(true),
        ("done", Some("cancelled_by_user")) => {
            // Cancellation closes scheduling even for an indeterminate send.
            // Only release the turn if the original outbox independently proves
            // zero attempts or a definitely failed first attempt. A receipt
            // lookup still refuses the cancelled dispatch.
            let scope = stored_scope(db, id)?;
            let root = Path::new(db.path().ok_or_else(deny)?)
                .parent()
                .ok_or_else(deny)?;
            scope.paths(root)?;
            let b = scope.held(&binding(db, &scope.conversation_id)?);
            super::verify_binding(&b)?;
            let out = receipt::reader(&b.state, "outgoing.sqlite3")?;
            out.execute_batch("BEGIN")?;
            let proof = scope.proof(db, &b, &out, true)?;
            Ok(matches!(
                (proof["status"].as_str(), proof["attempt_number"].as_i64()),
                (Some("managed_queued"), Some(0)) | (Some("failed"), Some(1))
            ))
        }
        ("done", Some(result)) => Ok(receipt::NOT_SUBMITTED.contains(&result)),
        _ => Ok(false),
    }
}

/// A new lease of either kind starts only when no created reply could still
/// reach the desktop. A delivery with a live creation never returns to the
/// claimable set; this is defence in depth.
fn settled(db: &Connection, id: i64) -> Result<bool> {
    Ok(!has_creation(db, id)? || creation_stopped(db, id)?)
}

pub(super) struct OpenTurn {
    pub(super) delivery: i64,
    pub(super) state: String,
    pub(super) publisher: String,
    pub(super) thread: String,
}

/// The earliest reserved or recorded turn in this conversation that a
/// publisher's claim generation holds. Configure refuses an owner change
/// while one exists: the turn keeps its delivery's owner, and its publisher
/// could no longer read, link or finish it under another owner.
pub(super) fn open_turn(db: &Connection, cid: &str) -> Result<Option<OpenTurn>> {
    if !current(db)? {
        return Ok(None);
    }
    let open = db
        .prepare(
            "SELECT id,turn_state FROM delivery WHERE conversation_id=?1
              AND turn_state IN ('reserved','recorded') ORDER BY id",
        )?
        .query_map([cid], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (delivery, state) in open {
        if let Some(claim) = turn_claim(db, delivery)? {
            let (publisher, thread) = db.query_row(
                "SELECT publisher,thread_id FROM publisher_reply_claim WHERE id=?1",
                [claim],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            return Ok(Some(OpenTurn {
                delivery,
                state,
                publisher,
                thread,
            }));
        }
    }
    Ok(None)
}

/// Owner review returns a created reply's unattempted dispatch to the queue
/// only while that reply could still be sent: its creating generation's
/// recorded turn is live under the current binding. Otherwise the restored
/// dispatch would only be blocked again at the next claim.
pub(super) fn check_restore(db: &Connection, b: &Binding, cid: &str, request: &str) -> Result<()> {
    let Some(id) = pinned_delivery(db, cid, request)? else {
        return Ok(());
    };
    require_current(db)?;
    let scope = stored_scope(db, id)?;
    let claim = creation_claim(db, id)?.ok_or_else(deny)?;
    check(scope.conversation_id == cid && scope.request_id == request)?;
    match scope.verify(db, b, claim, None, true) {
        Ok(_) => Ok(()),
        Err(e) if e.is::<receipt::JournalBusy>() => Err(e),
        Err(_) => Err(invalid(
            "created reply can no longer be sent: its creating turn ended or the binding changed; \
             set the delivery aside instead",
        )),
    }
}

/// A legacy caller may take a new lease once a publisher's generation ended,
/// but never re-read a publisher's live lease.
pub(super) fn legacy_claim(db: &Connection, id: i64, issued: bool, token: &str) -> Result<()> {
    if untouched(db, id)? {
        return Ok(());
    }
    let allowed = if issued {
        settled(db, id)?
    } else {
        lease_claim(db, id, token)?.is_none()
    };
    allowed
        .then_some(())
        .ok_or_else(|| invalid("original publisher required"))
}

/// Any decision other than linking a creation. A created reply is completed
/// only by linking it, and set aside only after its dispatch stopped for good;
/// the decision then ends its generation. Without a creation, a delivery that
/// any publisher generation ever held cannot record a legacy reply.
pub(super) fn check_decision(db: &Connection, id: i64, reply: bool) -> Result<()> {
    if untouched(db, id)? {
        return Ok(());
    }
    let allowed = if has_creation(db, id)? {
        !reply && creation_stopped(db, id)?
    } else {
        !(reply && has_claim(db, id)?)
    };
    allowed
        .then_some(())
        .ok_or_else(|| invalid("original creation proof required"))
}

#[derive(Debug, clap::Args)]
pub struct Transport {
    #[arg(long, requires = "reply_thread")]
    reply_publisher: Option<String>,
    #[arg(long, requires = "reply_publisher")]
    reply_thread: Option<String>,
}

impl Transport {
    pub(super) fn identity(&self) -> Option<(&str, &str)> {
        self.reply_publisher
            .as_deref()
            .zip(self.reply_thread.as_deref())
    }
}

// This is private host metadata. The gateway verifies and removes it before
// returning inbox_show. Only the generation holding the current turn or lease
// is shown; a pending or legacy-held delivery shows none. Pre-upgrade journals
// may not have these tables yet, and an earlier unreleased shape shows none;
// every publisher operation refuses it.
pub(super) fn show_pin(db: &Connection, id: i64, shown: &mut Value) -> Result<()> {
    if !current(db)? {
        return Ok(());
    }
    if let Some(claim) = turn_claim(db, id)? {
        shown["_reply_pin"] = db.query_row(
            "SELECT publisher,thread_id,epoch,owner,session_ref FROM publisher_reply_claim WHERE id=?1",
            [claim], |r| Ok(json!({"publisher":r.get::<_,String>(0)?, "thread_id":r.get::<_,String>(1)?,
                "epoch":r.get::<_,i64>(2)?, "owner":r.get::<_,String>(3)?, "session_ref":r.get::<_,String>(4)?})))?;
    }
    Ok(())
}

pub(super) fn check_transport(
    db: &Connection,
    id: i64,
    token: &str,
    identity: Option<(&str, &str)>,
) -> Result<()> {
    let Some((publisher, thread)) = identity else {
        // A legacy caller never drives a publisher's lease or turn.
        if untouched(db, id)? {
            return Ok(());
        }
        return check(lease_claim(db, id, token)?.is_none());
    };
    require_current(db)?;
    // Only this lease's own generation, original publisher and thread. As on
    // the legacy path, a turn may be recorded or finished after its claim epoch
    // changed; reserving, creating and dispatching still require the current
    // binding.
    db.query_row(
        "SELECT 1 FROM publisher_reply_claim c JOIN delivery d ON c.delivery_id=d.id
          WHERE d.id=?1 AND c.publisher=?2 AND c.thread_id=?3 AND c.token_hash=?4
           AND c.conversation_id=d.conversation_id AND c.owner=d.owner AND c.epoch=d.epoch
           AND c.cursor_start=d.cursor_start AND c.cursor_end=d.cursor_end
           AND c.session_ref=d.session_ref AND (d.thread_id IS NULL OR c.thread_id=d.thread_id)",
        params![id, publisher, thread, hash(token)],
        |_| Ok(()),
    )?;
    Ok(())
}

// Explicit, read-only refusals. Each is returned as `{"status": <code>}` with
// no write, so a caller can tell them apart from an unknown outcome.
const ALREADY_CREATED: &str = "already_created";
const CREATION_CONFLICT: &str = "creation_conflict";
const NOT_FOUND: &str = "not_found";

fn refusal(code: &str) -> Value {
    json!({ "status": code })
}

enum Prior {
    Absent,
    Same,
    Conflict,
}

/// The creation already recorded for this delivery, compared with the caller's
/// frozen identifiers (and, for a create, the exact text digest).
fn prior_creation(db: &Connection, s: &Scope, digest: Option<&str>) -> Result<Prior> {
    let row: Option<(String, String, String, String)> = db
        .query_row(
            "SELECT creation_id,request_id,turn_id,text_sha256 FROM publisher_reply_creation WHERE delivery_id=?1",
            [s.delivery_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    Ok(match row {
        None => Prior::Absent,
        Some((creation, request, turn, saved))
            if creation == s.creation_id
                && request == s.request_id
                && turn == s.turn_id
                && digest.is_none_or(|d| d == saved) =>
        {
            Prior::Same
        }
        Some(_) => Prior::Conflict,
    })
}

/// Whether this delivery's canonical key (from any publisher) is already used
/// by an intent, attempt or dispatch outside a creation proof.
fn key_used(coord: &Connection, out: &Connection, outbox: &str, s: &Scope) -> Result<bool> {
    let suffix = format!(".reply-{}-{}", s.conversation_id, s.delivery_id);
    let dispatch: bool = coord.query_row(
        "SELECT EXISTS(SELECT 1 FROM dispatch WHERE conversation_id=?1 AND (substr(request_id,-length(?2))=?2 OR request_id=?3))",
        params![s.conversation_id, suffix, &suffix[1..]],
        |r| r.get(0),
    )?;
    let journal: bool = out.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {outbox}outgoing_intent WHERE substr(request_id,-length(?1))=?1 OR request_id=?2)
             OR EXISTS(SELECT 1 FROM {outbox}outgoing_attempt WHERE request_id=?3)"
        ),
        params![suffix, &suffix[1..], s.request_id],
        |r| r.get(0),
    )?;
    Ok(dispatch || journal)
}

fn stored_scope(db: &Connection, id: i64) -> Result<Scope> {
    Ok(db.query_row(
        "SELECT c.conversation_id,b.channel_state_dir,c.owner,c.epoch,c.publisher,c.session_ref,c.thread_id,
             p.turn_id,p.request_id,p.creation_id FROM publisher_reply_creation p
             JOIN publisher_reply_claim c ON c.id=p.claim_id AND c.delivery_id=p.delivery_id
             JOIN delivery d ON d.id=p.delivery_id JOIN binding b ON b.conversation_id=c.conversation_id
             WHERE p.delivery_id=?1",
        [id], |r|Ok(Scope{conversation_id:r.get(0)?,channel_state_dir:PathBuf::from(r.get::<_,String>(1)?),
             delivery_id:id,owner:r.get(2)?,expected_epoch:r.get(3)?,publisher:r.get(4)?,session_ref:r.get(5)?,
             thread_id:r.get(6)?,turn_id:r.get(7)?,request_id:r.get(8)?,creation_id:r.get(9)?}))?)
}

// A canonical key on a pinned delivery is never eligible for the legacy
// enqueue/reconcile path, even when an old intent has zero attempts.
pub(super) fn pinned_delivery(db: &Connection, cid: &str, request: &str) -> Result<Option<i64>> {
    let local = request.rsplit('.').next().unwrap_or_default();
    let Some(digits) = local.strip_prefix(&format!("reply-{cid}-")) else {
        return Ok(None);
    };
    let Ok(id) = digits.parse::<i64>() else {
        return Ok(None);
    };
    if id <= 0 || digits != id.to_string() {
        return Ok(None);
    }
    let migrated:bool = db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='publisher_reply_claim')",[],|r|r.get(0))?;
    Ok((migrated && has_claim(db, id)?).then_some(id))
}

// Repeat this check when the worker claims a dispatch and under the existing
// authority snapshot immediately before it records a desktop attempt.
pub(super) fn check_dispatch(db: &Connection, b: &Binding, cid: &str, request: &str) -> Result<()> {
    let Some(id) = pinned_delivery(db, cid, request)? else {
        return Ok(());
    };
    require_current(db)?;
    let scope = stored_scope(db, id)?;
    let claim = creation_claim(db, id)?.ok_or_else(deny)?;
    check(scope.conversation_id == cid && scope.request_id == request)?;
    let root = Path::new(db.path().ok_or_else(deny)?)
        .parent()
        .ok_or_else(deny)?;
    scope.paths(root)?;
    let _channel = scope.verify(db, b, claim, None, true)?;
    let out = receipt::reader(&b.state, "outgoing.sqlite3")?;
    out.execute_batch("BEGIN")?;
    let result = scope.proof(db, b, &out, true)?;
    check(result["status"] == "managed_queued" && result["attempt_number"] == 0)
}

// A created intent is not a terminal decision. The creating turn completes
// only after the original publisher linked a matching positive first attempt;
// that link verified the outbox under the delivery's own owner and epoch, and
// only it can record this reply decision. Linking and finishing are
// bookkeeping and, as on the legacy path, may follow an epoch change. The
// creating turn may end failed or interrupted only once the dispatch stopped
// for good, which that end then makes final. A creation from an earlier claim
// generation can no longer be sent and does not bind this turn.
pub(super) fn finish_proof(db: &Connection, id: i64, token: &str, end: TurnEnd) -> Result<()> {
    if untouched(db, id)? {
        return Ok(());
    }
    let Some(claim) = creation_claim(db, id)? else {
        return Ok(());
    };
    if lease_claim(db, id, token)? != Some(claim) {
        return Ok(());
    }
    if !matches!(end, TurnEnd::Completed) {
        return check(creation_stopped(db, id)?);
    }
    db.query_row(
        "SELECT 1 FROM delivery d JOIN publisher_reply_creation p ON p.delivery_id=d.id
          WHERE d.id=?1 AND d.status='replied' AND d.decision_request_id=p.request_id
            AND EXISTS(SELECT 1 FROM delivery_decision_history h WHERE h.delivery_id=d.id
                AND h.decision='reply' AND h.request_id=p.request_id AND h.epoch=d.epoch AND h.owner=d.owner)",
        [id], |_| Ok(()))?;
    Ok(())
}

/// Record which publisher holds a newly issued lease. Each new token is one
/// immutable generation, so a delivery that returned to pending, or whose
/// lease expired, can be claimed again under the current owner, epoch and
/// Session. Earlier generations stay as history and can no longer create,
/// dispatch or link.
pub(super) fn pin_claim(
    db: &Connection,
    b: &Binding,
    id: i64,
    issued: bool,
    publisher: &str,
    thread: &str,
    token: &str,
) -> Result<()> {
    require_current(db)?;
    outgoing::check_publisher(publisher)?;
    check_id(thread)?;
    check(b.reply_policy == "authorized" && b.session_ref.is_some())?;
    if issued {
        check(settled(db, id)?)?;
        check(db.execute(
            "INSERT INTO publisher_reply_claim(delivery_id,conversation_id,owner,epoch,session_ref,
               thread_id,publisher,token_hash,cursor_start,cursor_end)
             SELECT id,conversation_id,owner,epoch,session_ref,?2,?3,?4,cursor_start,cursor_end FROM delivery
             WHERE id=?1 AND session_ref=?5 AND status='claimed' AND token=?6 AND turn_state IS NULL",
             params![id,thread,publisher,hash(token),b.session_ref,token])?==1)?;
    } else {
        // Re-reading an intact lease keeps its generation. A legacy or
        // another publisher's lease cannot silently gain a publisher pin.
        db.query_row(
            "SELECT 1 FROM publisher_reply_claim WHERE delivery_id=?1 AND thread_id=?2
             AND publisher=?3 AND token_hash=?4 AND session_ref=?5 AND owner=?6 AND epoch=?7",
            params![
                id,
                thread,
                publisher,
                hash(token),
                b.session_ref,
                b.owner,
                b.epoch
            ],
            |_| Ok(()),
        )?;
    }
    Ok(())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Scope {
    conversation_id: String,
    channel_state_dir: PathBuf,
    delivery_id: i64,
    owner: String,
    expected_epoch: i64,
    publisher: String,
    session_ref: String,
    thread_id: String,
    turn_id: String,
    request_id: String,
    creation_id: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Create {
    scope: Scope,
    token: String,
    text: String,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Link {
    scope: Scope,
    token: String,
    reason: String,
}

impl Scope {
    fn paths(&self, root: &Path) -> Result<()> {
        for dir in [root, self.channel_state_dir.as_path()] {
            private(dir, true)?;
            check(dir.is_absolute() && dir.canonicalize()?.as_os_str() == dir.as_os_str())?;
        }
        let marker = self.channel_state_dir.join("managed-coordinator.json");
        private(&marker, false)?;
        #[derive(Deserialize)]
        struct Marker {
            version: u32,
            root: PathBuf,
        }
        let saved: Marker = serde_json::from_slice(&std::fs::read(marker)?)?;
        check(saved.version == 1 && saved.root.as_os_str() == root.as_os_str())?;
        for id in [
            &self.owner,
            &self.session_ref,
            &self.thread_id,
            &self.turn_id,
        ] {
            check_id(id)?;
        }
        outgoing::check_publisher(&self.publisher)?;
        outgoing::check_request_id(&self.request_id)?;
        for id in [&self.conversation_id, &self.creation_id] {
            check(
                id.len() == 32
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)),
            )?;
        }
        check(
            self.delivery_id > 0
                && self.expected_epoch > 0
                && self.request_id
                    == format!(
                        "{}.reply-{}-{}",
                        self.publisher, self.conversation_id, self.delivery_id
                    ),
        )
    }

    /// The current binding's channel and Session with this scope's owner and
    /// epoch, for verify(live=false), which proves them against the delivery
    /// and its claim generation.
    pub(super) fn held(&self, b: &Binding) -> Binding {
        Binding {
            owner: self.owner.clone(),
            epoch: self.expected_epoch,
            ..b.clone()
        }
    }

    // Return the channel snapshot so the identity lock survives through commit.
    // `live` is for what can reach the desktop (creating, dispatching): the
    // current binding must still grant this scope. Reading the result and
    // linking are bookkeeping for a send made under the delivery's own owner
    // and epoch, which a takeover, handback or configure leaves on a recorded
    // turn; they need the same channel and the creating generation's own
    // delivery, and `b` then carries that owner and epoch (see held).
    fn verify(
        &self,
        db: &Connection,
        b: &Binding,
        claim: i64,
        token: Option<&str>,
        live: bool,
    ) -> Result<Connection> {
        let version: i64 = db.pragma_query_value(None, "user_version", |r| r.get(0))?;
        check(
            version == 1
                && b.state.as_os_str() == self.channel_state_dir.as_os_str()
                && b.owner == self.owner
                && b.epoch == self.expected_epoch,
        )?;
        if live {
            check(
                b.control == "active"
                    && b.reply_policy == "authorized"
                    && b.session_ref.as_ref() == Some(&self.session_ref),
            )?;
            if shared_session_scope::has_history(db, &self.session_ref)? {
                check(shared_session_scope::allowed(
                    db,
                    &self.session_ref,
                    &self.conversation_id,
                    &b.owner,
                    b.epoch,
                )?)?;
            } else {
                db.query_row(
                    "SELECT 1 FROM session_scope WHERE session_ref=?1 AND conversation_id=?2",
                    params![self.session_ref, self.conversation_id],
                    |_| Ok(()),
                )?;
            }
        }
        let (pinned, transport): (String, String) = db.query_row(
            "SELECT c.token_hash,d.transport_token FROM delivery d
             JOIN publisher_reply_claim c ON c.delivery_id=d.id AND c.id=?11
             WHERE d.id=?1 AND d.conversation_id=?2 AND d.owner=?3 AND d.epoch=?4
             AND d.session_ref=?5 AND d.thread_id=?6 AND d.turn_id=?7 AND c.publisher=?8
             AND c.conversation_id=d.conversation_id AND c.owner=d.owner AND c.epoch=d.epoch
             AND c.session_ref=d.session_ref AND c.thread_id=d.thread_id
             AND c.cursor_start=d.cursor_start AND c.cursor_end=d.cursor_end
             AND ((d.status='claimed' AND d.turn_state='recorded' AND d.decision_request_id IS NULL
                   AND d.token=d.transport_token AND (?9 IS NULL OR d.token=?9))
               OR (?9 IS NULL AND d.status='replied' AND d.decision_request_id=?10
                   AND d.turn_state IN ('recorded','completed') AND d.token IS NULL)
               OR (?12 AND ?9 IS NULL AND d.decision_request_id IS NULL
                   AND d.turn_state IN ('failed','interrupted')))",
            params![
                self.delivery_id,
                self.conversation_id,
                b.owner,
                b.epoch,
                self.session_ref,
                self.thread_id,
                self.turn_id,
                self.publisher,
                token,
                self.request_id,
                claim,
                !live
            ],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        check(!transport.is_empty() && hash(&transport) == pinned)?;
        let channel = receipt::reader(&b.state, "channel.sqlite3")?;
        channel.execute_batch("BEGIN")?;
        channel.query_row(
            "SELECT 1 FROM channel_binding WHERE singleton=1 AND channel_id=?1 AND session_id=?2",
            params![b.channel_id, b.session_id],
            |_| Ok(()),
        )?;
        Ok(channel)
    }

    fn view(&self, digest: &str, status: &str, attempt: i64) -> Value {
        json!({"application_id":self.publisher,"conversation_id":self.conversation_id,
            "request_id":self.request_id,"creation_id":self.creation_id,"text_sha256":digest,
            "status":status,"attempt_number":attempt})
    }

    fn proof(
        &self,
        db: &Connection,
        b: &Binding,
        out: &Connection,
        outbox_only: bool,
    ) -> Result<Value> {
        let digest:String=db.query_row(
            "SELECT c.text_sha256 FROM publisher_reply_creation c JOIN dispatch d ON d.id=c.dispatch_id
             WHERE c.delivery_id=?1 AND c.creation_id=?2 AND c.request_id=?3 AND c.turn_id=?4
                AND c.channel_id=?5 AND c.session_id=?6 AND d.conversation_id=?7 AND d.request_id=c.request_id
                AND d.operation='send' AND d.channel_id=c.channel_id AND d.epoch=?8",
            params![self.delivery_id,self.creation_id,self.request_id,self.turn_id,
                b.channel_id,b.session_id,self.conversation_id,b.epoch],|r|r.get(0))?;
        let original: String = out.query_row(
            "SELECT text FROM outgoing_intent WHERE request_id=?1",
            [&self.request_id],
            |r| r.get(0),
        )?;
        check(hash(&original) == digest)?;
        let query = receipt::Query {
            conversation_id: self.conversation_id.clone(),
            owner: b.owner.clone(),
            expected_epoch: b.epoch,
            request_id: self.request_id.clone(),
            channel_state_dir: b.state.clone(),
        };
        let (mut status, attempt) = query.result(out, b, Some(&self.publisher))?;
        check(attempt <= 1)?;
        if !outbox_only {
            status = query.check_dispatch(db, b, &status)?;
        }
        Ok(self.view(&digest, &status, attempt))
    }

    pub(super) fn verify_completion(
        &self,
        root: &Path,
        db: &Connection,
        b: &Binding,
        token: Option<&str>,
    ) -> Result<(Connection, Connection)> {
        self.paths(root)?;
        require_current(db)?;
        let claim = creation_claim(db, self.delivery_id)?.ok_or_else(deny)?;
        let channel = self.verify(db, b, claim, token, false)?;
        let out = receipt::reader(&b.state, "outgoing.sqlite3")?;
        out.execute_batch("BEGIN")?;
        let result = self.proof(db, b, &out, false)?;
        check(
            result["attempt_number"] == 1
                && matches!(
                    result["status"].as_str(),
                    Some("ui_observed" | "recipient_confirmed")
                ),
        )?;
        Ok((channel, out))
    }
}

pub(super) fn result(root: &Path) -> Result<Value> {
    let scope: Scope = read()?;
    scope.paths(root)?;
    let db = receipt::reader(root, DB_NAME)?;
    db.execute_batch("BEGIN")?;
    require_current(&db)?;
    // A read, also after the creating turn ended or the binding moved on.
    let b = scope.held(&binding(&db, &scope.conversation_id)?);
    // The creating generation, or else the one holding the recorded turn.
    let claim = match creation_claim(&db, scope.delivery_id)? {
        Some(claim) => claim,
        None => turn_claim(&db, scope.delivery_id)?.ok_or_else(deny)?,
    };
    let _channel = scope.verify(&db, &b, claim, None, false)?;
    let out = receipt::reader(&b.state, "outgoing.sqlite3")?;
    out.execute_batch("BEGIN")?;
    match prior_creation(&db, &scope, None)? {
        Prior::Same => scope.proof(&db, &b, &out, false),
        Prior::Conflict => Ok(refusal(CREATION_CONFLICT)),
        // Nothing was created for this delivery. A legacy or foreign use of
        // its canonical key is a conflict, never an invitation to create.
        Prior::Absent if key_used(&db, &out, "", &scope)? => Ok(refusal(CREATION_CONFLICT)),
        Prior::Absent => Ok(refusal(NOT_FOUND)),
    }
}

pub(super) fn create(root: &Path) -> Result<Value> {
    let Create {
        scope: s,
        token,
        text,
    } = read()?;
    s.paths(root)?;
    check(
        !text.trim().is_empty()
            && text.len() <= 16000
            && text.chars().count() <= 2000
            && !text.ends_with(['\n', '\r'])
            && !text
                .bytes()
                .any(|c| (c < 32 && !matches!(c, b'\t' | b'\r' | b'\n')) || c == 127),
    )?;
    let digest = hash(&text);
    let path = root.join(DB_NAME);
    let journal = s.channel_state_dir.join("outgoing.sqlite3");
    private(&path, false)?;
    private(&journal, false)?;
    let mut db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_WRITE
            | OpenFlags::SQLITE_OPEN_NOFOLLOW
            | OpenFlags::SQLITE_OPEN_URI,
    )?;
    db.busy_timeout(std::time::Duration::from_secs(5))?;
    let mut uri = url::Url::from_file_path(&journal).map_err(|_| deny())?;
    uri.set_query(Some("mode=rw"));
    db.execute("ATTACH DATABASE ?1 AS outbox", [uri.as_str()])?;
    db.execute_batch(
        "PRAGMA trusted_schema=OFF; PRAGMA main.synchronous=FULL; PRAGMA outbox.synchronous=FULL;",
    )?;
    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for sql in ["PRAGMA main.journal_mode", "PRAGMA outbox.journal_mode"] {
        let mode: String = tx.query_row(sql, [], |r| r.get(0))?;
        check(mode == "delete")?;
    }
    require_current(&tx)?;
    let b = binding(&tx, &s.conversation_id)?;
    let claim = lease_claim(&tx, s.delivery_id, &token)?.ok_or_else(deny)?;
    let _channel = s.verify(&tx, &b, claim, Some(&token), true)?;
    // One creation per delivery. Repeating the exact frozen creation is
    // refused as already_created; any other creation is a conflict. Neither
    // writes, and the caller reads reply_result with its original identifiers.
    match prior_creation(&tx, &s, Some(digest.as_str()))? {
        Prior::Same => return Ok(refusal(ALREADY_CREATED)),
        Prior::Conflict => return Ok(refusal(CREATION_CONFLICT)),
        Prior::Absent => {}
    }
    // Reject even an unattempted old row, including a different publisher's
    // canonical key for this delivery. A conflict must never create a dispatch.
    if key_used(&tx, &tx, "outbox.", &s)? {
        return Ok(refusal(CREATION_CONFLICT));
    }
    let available: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM outbox.managed_control WHERE singleton=1 AND gate=0)",
        [],
        |r| r.get(0),
    )?;
    check(available)?;
    let clock = now();
    tx.execute("INSERT INTO outbox.outgoing_intent
        (request_id,channel_id,session_id,text,status,created_at,updated_at,publisher_id,managed_owner,managed_epoch)
        VALUES(?1,?2,?3,?4,'managed_queued',?5,?5,?6,?7,?8)",
        params![s.request_id,b.channel_id,b.session_id,text,clock,s.publisher,b.owner,b.epoch])?;
    tx.execute("INSERT INTO dispatch(conversation_id,request_id,operation,channel_id,epoch,status,created_at,updated_at)
        VALUES(?1,?2,'send',?3,?4,'queued',?5,?5)",
        params![s.conversation_id,s.request_id,b.channel_id,b.epoch,clock])?;
    let dispatch = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO publisher_reply_creation
        (delivery_id,claim_id,creation_id,request_id,turn_id,text_sha256,dispatch_id,channel_id,session_id)
        VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        params![
            s.delivery_id,
            claim,
            s.creation_id,
            s.request_id,
            s.turn_id,
            digest,
            dispatch,
            b.channel_id,
            b.session_id
        ],
    )?;
    tx.commit()?;
    Ok(s.view(&digest, "managed_queued", 0))
}

/// Definite link refusals, read in the link's own write transaction before
/// any write: nothing was created for this delivery (`not_found`, or
/// `creation_conflict` when its key was used outside a creation), a different
/// creation exists, or the creation belongs to another claim generation of
/// this delivery than the lease. None of them can become linkable. A token
/// that is no lease of this delivery is left to the ordinary checks.
pub(super) fn link_refusal(db: &Connection, s: &Scope, token: &str) -> Result<Option<Value>> {
    require_current(db)?;
    let code = match prior_creation(db, s, None)? {
        Prior::Same => match lease_claim(db, s.delivery_id, token)? {
            None => return Ok(None),
            Some(lease) if creation_claim(db, s.delivery_id)? == Some(lease) => return Ok(None),
            Some(_) => CREATION_CONFLICT,
        },
        Prior::Conflict => CREATION_CONFLICT,
        Prior::Absent => {
            let b = binding(db, &s.conversation_id)?;
            check(b.state.as_os_str() == s.channel_state_dir.as_os_str())?;
            let out = receipt::reader(&b.state, "outgoing.sqlite3")?;
            out.execute_batch("BEGIN")?;
            if key_used(db, &out, "", s)? {
                CREATION_CONFLICT
            } else {
                NOT_FOUND
            }
        }
    };
    Ok(Some(refusal(code)))
}

pub(super) fn link(root: &Path) -> Result<Value> {
    let Link {
        scope,
        token,
        reason,
    } = read()?;
    check(!reason.trim().is_empty() && reason.len() <= 512 && !reason.contains('\0'))?;
    inbox_complete_mode(
        root,
        scope.delivery_id,
        &token,
        DecisionInput {
            decision: Decision::Reply,
            request: Some(&scope.request_id),
            draft: None,
            reason: Some(&reason),
            condition: None,
            due_at: None,
        },
        Some(&scope.publisher),
        Some(&scope),
    )
}
