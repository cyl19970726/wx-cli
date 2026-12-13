//! Operator-only, single-group transfer. No source scan, consumer advancement,
//! reply, queue repair, implicit grant, or cross-conversation reassignment.
use super::*;
use crate::cmd::{outgoing, shared_session_scope};
use serde::{Deserialize, Serialize};

#[derive(Debug, clap::Args)]
pub struct Handoff {
    #[arg(long)]
    conversation_id: String,
    #[arg(long)]
    expected_owner: String,
    #[arg(long)]
    expected_epoch: i64,
    #[arg(long)]
    expected_cursor: i64,
    #[arg(long)]
    authorization_file: PathBuf,
    /// Read-only preflight before an explicit single-conversation takeover.
    #[arg(long)]
    check: bool,
    /// Restore only the source recorded in this exact forward grant.
    #[arg(long)]
    rollback: bool,
    /// Cancel this frozen exchange without moving any work to a different owner.
    #[arg(long)]
    abort: bool,
}

#[derive(Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Scope {
    Dedicated,
    Shared,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Grant {
    version: u8,
    conversation_id: String,
    channel_id: String,
    session_id: String,
    source_owner: String,
    source_epoch: i64,
    source_session_ref: String,
    source_bound: bool,
    source_scope: Scope,
    target_owner: String,
    target_session_ref: String,
    target_thread_id: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Marker {
    version: u8,
    root: PathBuf,
}

fn read_private<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T, Box<dyn Error>> {
    private(path, false)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.nlink() != 1
        || meta.uid() != unsafe { libc::geteuid() }
        || meta.permissions().mode() & 0o777 != 0o600
        || meta.len() > 16384
    {
        return Err(invalid("invalid private handoff file"));
    }
    let mut bytes = Vec::new();
    file.take(16385).read_to_end(&mut bytes)?;
    if bytes.len() > 16384 {
        return Err(invalid("invalid private handoff file"));
    }
    serde_json::from_slice(&bytes).map_err(|_| invalid("invalid private handoff file"))
}

fn existing(path: &Path, write: bool) -> Result<Connection, Box<dyn Error>> {
    private(path, false)?;
    let flags = if write {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let db = Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NOFOLLOW)?;
    db.busy_timeout(Duration::from_secs(5))?;
    if db.pragma_query_value(None, "journal_mode", |r| r.get::<_, String>(0))? != "delete" {
        return Err(invalid("handoff requires existing rollback journals"));
    }
    Ok(db)
}

// A reserved lock excludes takeover/configure while the existing queue command
// verifies the grant, writes the intent and stamps its owner. No DB migrations.
pub(in crate::cmd) fn queue_guard(state: &Path) -> Result<Option<Connection>, Box<dyn Error>> {
    let Some(root) = outgoing::managed_root(state)? else {
        return Ok(None);
    };
    private(&root, true)?;
    let db = existing(&root.join(DB_NAME), true)?;
    db.execute_batch("BEGIN IMMEDIATE")?;
    Ok(Some(db))
}

fn has_pins(db: &Connection) -> rusqlite::Result<bool> {
    db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='handoff_session')",
        [],
        |r| r.get(0),
    )
}

pub(super) fn thread_pin(
    db: &Connection,
    id: &str,
    b: &Binding,
) -> Result<Option<String>, Box<dyn Error>> {
    let Some(session) = &b.session_ref else {
        return Ok(None);
    };
    if !has_pins(db)? {
        return Ok(None);
    }
    Ok(db
        .query_row(
            "SELECT thread_id FROM handoff_session WHERE conversation_id=?1 AND session_ref=?2",
            params![id, session],
            |r| r.get(0),
        )
        .optional()?)
}

impl Grant {
    fn read(args: &Handoff) -> Result<Self, Box<dyn Error>> {
        let path = &args.authorization_file;
        private(
            path.parent()
                .ok_or_else(|| invalid("missing private directory"))?,
            true,
        )?;
        if !path.is_absolute() || path.canonicalize()? != *path {
            return Err(invalid("use canonical private grant path"));
        }
        let grant: Self = read_private(path)?;
        for value in [
            &grant.conversation_id,
            &grant.source_owner,
            &grant.source_session_ref,
            &grant.target_owner,
            &grant.target_session_ref,
            &grant.target_thread_id,
        ] {
            check_id(value)?;
        }
        if grant.version != 1
            || grant.conversation_id != args.conversation_id
            || grant.source_owner == grant.target_owner
            || grant.source_epoch <= 0
            || grant.source_epoch > i64::MAX - 4
            || args.expected_cursor < 0
            || grant.source_session_ref == grant.target_session_ref
            || (!grant.source_bound && grant.source_scope == Scope::Dedicated)
        {
            return Err(invalid("invalid handoff scope"));
        }
        Ok(grant)
    }

    // The coordinator epoch is one greater than the original active grant
    // while taken over. Never treat an old grant as live after the swap.
    fn check_source(&self, tx: &Connection) -> Result<(), Box<dyn Error>> {
        let args = params![
            self.conversation_id,
            self.source_owner,
            self.source_epoch,
            self.source_session_ref
        ];
        let (grants, matched): (i64, i64) = tx.query_row(
            "SELECT count(*),count(CASE WHEN session_ref=?4 THEN 1 END) FROM shared_session_scope
             WHERE conversation_id=?1 AND owner=?2 AND epoch=?3",
            args,
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let dedicated:bool=tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM session_scope WHERE session_ref=?1 AND conversation_id=?2)",
            params![self.source_session_ref,self.conversation_id], |r|r.get(0))?;
        let valid = match self.source_scope {
            Scope::Shared => grants == 1 && matched == 1,
            Scope::Dedicated => {
                grants == 0
                    && dedicated
                    && !shared_session_scope::has_history(tx, &self.source_session_ref)?
            }
        };
        if !valid {
            return Err(invalid("missing or ambiguous original Session authority"));
        }
        // The old shared group must also be able to rejoin the other bindings.
        let stale: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM binding b WHERE b.session_ref=?1 AND b.conversation_id<>?2
             AND (b.control<>'active' OR NOT EXISTS (SELECT 1 FROM shared_session_scope s
             WHERE s.session_ref=b.session_ref AND s.conversation_id=b.conversation_id
             AND s.owner=b.owner AND s.epoch=b.epoch)))",
            params![self.source_session_ref, self.conversation_id],
            |r| r.get(0),
        )?;
        if stale {
            return Err(invalid("original shared scope cannot be restored"));
        }
        Ok(())
    }

    fn check_target(&self, tx: &Connection) -> Result<(), Box<dyn Error>> {
        let conflict:bool=tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM binding WHERE conversation_id<>?1 AND session_ref=?2)
             OR EXISTS(SELECT 1 FROM session_scope WHERE conversation_id<>?1 AND session_ref=?2)
             OR EXISTS(SELECT 1 FROM delivery WHERE (session_ref=?2 AND (conversation_id<>?1 OR (thread_id IS NOT NULL AND thread_id<>?3)))
                    OR (thread_id=?3 AND (conversation_id<>?1 OR session_ref IS NOT ?2)))
             OR EXISTS(SELECT 1 FROM delivery_turn_history h JOIN delivery d ON d.id=h.delivery_id
                WHERE (h.session_ref=?2 AND (d.conversation_id<>?1 OR (h.thread_id IS NOT NULL AND h.thread_id<>?3)))
                   OR (h.thread_id=?3 AND (d.conversation_id<>?1 OR h.session_ref IS NOT ?2)))",
            params![self.conversation_id,self.target_session_ref,self.target_thread_id], |r|r.get(0))?;
        if conflict || shared_session_scope::has_history(tx,&self.target_session_ref)?
            || (has_pins(tx)? && tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM handoff_session WHERE (session_ref=?1 OR thread_id=?2)
                 AND (conversation_id<>?3 OR session_ref<>?1 OR thread_id<>?2))",
                params![self.target_session_ref,self.target_thread_id,self.conversation_id],|r|r.get::<_,bool>(0))?) {
            return Err(invalid("target Session or thread is not dedicated"));
        }
        Ok(())
    }
}

fn pin(tx: &Connection, g: &Grant) -> Result<(), Box<dyn Error>> {
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS handoff_session(
          session_ref TEXT PRIMARY KEY, thread_id TEXT NOT NULL UNIQUE, conversation_id TEXT NOT NULL);
         CREATE TRIGGER IF NOT EXISTS handoff_dedicated BEFORE INSERT ON shared_session_scope
           WHEN EXISTS(SELECT 1 FROM handoff_session WHERE session_ref=NEW.session_ref)
           BEGIN SELECT RAISE(ABORT,'dedicated handoff Session'); END;
         CREATE TRIGGER IF NOT EXISTS handoff_thread BEFORE UPDATE OF thread_id ON delivery
           WHEN NEW.thread_id IS NOT NULL AND EXISTS(SELECT 1 FROM handoff_session p
             WHERE (p.session_ref=NEW.session_ref OR p.thread_id=NEW.thread_id)
             AND (p.session_ref IS NOT NEW.session_ref OR p.thread_id<>NEW.thread_id OR p.conversation_id<>NEW.conversation_id))
           BEGIN SELECT RAISE(ABORT,'handoff thread mismatch'); END;")?;
    tx.execute(
        "INSERT INTO handoff_session(session_ref,thread_id,conversation_id) VALUES(?1,?2,?3)
        ON CONFLICT(session_ref) DO NOTHING",
        params![g.target_session_ref, g.target_thread_id, g.conversation_id],
    )?;
    Ok(())
}

// Reader locks in DELETE journal mode prevent an event/outbox commit between
// these checks and the coordinator commit. No source file or chat text is read.
fn hold_journal(path: &Path) -> Result<Connection, Box<dyn Error>> {
    let db = existing(path, false)?;
    db.execute_batch("BEGIN; SELECT count(*) FROM sqlite_master")?;
    Ok(db)
}

fn quiet(
    tx: &Connection,
    channel: &Connection,
    outbox: &Connection,
    b: &Binding,
    id: &str,
    args: &Handoff,
) -> Result<(), Box<dyn Error>> {
    let cursor = args.expected_cursor;
    let latest: i64 = channel.query_row(
        "SELECT COALESCE(MAX(cursor),0) FROM channel_events",
        [],
        |r| r.get(0),
    )?;
    let busy: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM delivery WHERE conversation_id=?1 AND
          ((status NOT IN ('skipped','replied') AND NOT (
              ?3 AND status='pending' AND owner=?4 AND epoch=?5 AND turn_state IS NULL
              AND transport_token IS NULL AND session_ref IS NULL AND thread_id IS NULL
              AND turn_id IS NULL AND draft_text IS NULL AND decision_request_id IS NULL))
            OR turn_state IS NOT NULL AND turn_state<>'completed'
            OR token IS NOT NULL OR lease_until IS NOT NULL OR cursor_end>?2))
         OR EXISTS(SELECT 1 FROM dispatch WHERE conversation_id=?1 AND
          (status<>'done' OR result IS NULL OR token IS NOT NULL OR lease_until IS NOT NULL))
         OR NOT EXISTS(SELECT 1 FROM surface WHERE singleton=1 AND active_dispatch IS NULL)",
        params![id, cursor, args.abort, b.owner, b.epoch],
        |r| r.get(0),
    )?;
    // Aborting a failed exchange never assigns work to another owner. A
    // newly arrived, unclaimed range must stay available to its old owner.
    if busy
        || latest < cursor
        || b.watermark != cursor
        || b.processed_cursor > cursor
        || (!args.abort && (latest != cursor || b.processed_cursor != cursor))
    {
        return Err(invalid("group is not quiet or cursor changed"));
    }
    let unsafe_journal: bool = outbox.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM managed_control WHERE singleton=1 AND gate=0)
         OR EXISTS(SELECT 1 FROM outgoing_attempt WHERE status='attempt_recorded')
         OR EXISTS(SELECT 1 FROM outgoing_intent i WHERE channel_id<>?1 OR session_id<>?2
            OR status NOT IN ('ui_observed','recipient_confirmed') OR attempt_number<1
            OR (SELECT count(*) FROM outgoing_attempt a WHERE a.request_id=i.request_id)<>i.attempt_number
            OR NOT EXISTS(SELECT 1 FROM outgoing_attempt a WHERE a.request_id=i.request_id
               AND a.attempt_number=i.attempt_number AND a.finished_at>=a.claimed_at
               AND ((a.status='ui_observed' AND a.result_evidence IS i.result_evidence)
                 OR (a.attempt_number=1 AND a.status='indeterminate' AND EXISTS(
                   SELECT 1 FROM outgoing_observation o WHERE o.request_id=i.request_id AND o.attempt_number=1
                     AND o.channel_id=i.channel_id AND o.session_id=i.session_id AND o.original_status='indeterminate'
                     AND o.original_path=a.result_evidence AND o.verified_path=i.result_evidence
                     AND o.original_path<>o.verified_path)))))",
        params![b.channel_id, b.session_id],
        |r| r.get(0),
    )?;
    if unsafe_journal {
        return Err(invalid("outbox requires original owner review"));
    }
    let mut replies=tx.prepare("SELECT decision_request_id,owner,epoch FROM delivery WHERE conversation_id=?1 AND status='replied'")?;
    let mut rows = replies.query([id])?;
    let mut lookup=outbox.prepare("SELECT EXISTS(SELECT 1 FROM outgoing_intent WHERE request_id=?1 AND managed_owner=?2 AND managed_epoch=?3)")?;
    while let Some(row) = rows.next()? {
        if !lookup.query_row(
            params![
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?
            ],
            |r| r.get::<_, bool>(0),
        )? {
            return Err(invalid("prior reply lacks its original receipt"));
        }
    }
    Ok(())
}

pub(super) fn run(root: &Path, args: Handoff) -> Result<Value, Box<dyn Error>> {
    let g = Grant::read(&args)?;
    let id = &g.conversation_id;
    let hash = hex::encode(Sha256::digest(serde_json::to_vec(&g)?));
    private(root, true)?;
    let root = root.canonicalize()?;
    let mut db = existing(&root.join(DB_NAME), !args.check)?;
    let tx = db.transaction_with_behavior(if args.check {
        TransactionBehavior::Deferred
    } else {
        TransactionBehavior::Immediate
    })?;
    if tx.pragma_query_value(None, "user_version", |r| r.get::<_, i64>(0))? != 1 {
        return Err(invalid("unexpected coordinator schema"));
    }
    let b = binding(&tx, id)?;
    // A reverse attempt may have been aborted to drain new input. Only
    // attested aborts of this exact grant extend its rollback epoch. Generic
    // handback/configure events never do.
    let active = if args.rollback {
        tx.query_row(
            "SELECT max(epoch) FROM control_event WHERE conversation_id=?1
              AND reason=?2 AND action IN ('handoff','handoff_rollback_abort')",
            params![id, hash],
            |r| r.get::<_, Option<i64>>(0),
        )?
        .filter(|epoch| *epoch >= g.source_epoch + 2 && *epoch <= i64::MAX - 2)
        .ok_or_else(|| invalid("no matching transfer to roll back"))?
    } else {
        g.source_epoch
    };
    let before = args.check && b.control == "active" && !args.abort;
    let old_session = g.source_bound.then_some(&g.source_session_ref);
    let (owner, session) = if args.rollback {
        (&g.target_owner, Some(&g.target_session_ref))
    } else {
        (&g.source_owner, old_session)
    };
    if &b.owner != owner
        || b.owner != args.expected_owner
        || b.epoch != args.expected_epoch
        || b.epoch != active + i64::from(!before)
        || b.session_ref.as_ref() != session
        || b.channel_id != g.channel_id
        || b.session_id != g.session_id
        || (!before && b.control != "taken_over")
    {
        return Err(invalid(
            "owner, epoch, Session, channel or takeover changed",
        ));
    }
    if !before
        && !tx.query_row(
            "SELECT COALESCE((SELECT action='takeover' AND epoch=?2 FROM control_event
        WHERE conversation_id=?1 ORDER BY id DESC LIMIT 1),0)",
            params![id, b.epoch],
            |r| r.get::<_, bool>(0),
        )?
    {
        return Err(invalid("explicit operator takeover required"));
    }
    let new_epoch = active + 2;
    if args.rollback && (!tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM control_event WHERE conversation_id=?1 AND epoch=?2 AND action='handoff' AND reason=?3)",
        params![id,g.source_epoch+2,hash],|r|r.get::<_,bool>(0))? || thread_pin(&tx,id,&b)?.as_ref()!=Some(&g.target_thread_id)) {
        return Err(invalid("rollback must match original transfer"));
    }
    if tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM shared_session_scope WHERE conversation_id=?1 AND epoch>?2)",
        params![id, g.source_epoch],
        |r| r.get::<_, bool>(0),
    )? {
        return Err(invalid("unexpected additional shared authorization"));
    }
    g.check_source(&tx)?;
    if !args.abort {
        g.check_target(&tx)?;
    }
    private(&b.state, true)?;
    let marker: Marker = read_private(&b.state.join("managed-coordinator.json"))?;
    if b.state.canonicalize()? != b.state || marker.version != 1 || marker.root != root {
        return Err(invalid("channel coordinator identity changed"));
    }
    let channel = hold_journal(&b.state.join("channel.sqlite3"))?;
    let outbox = hold_journal(&b.state.join("outgoing.sqlite3"))?;
    let actual = load_binding(&b.state)?;
    let stable = hex::encode(Sha256::digest(
        format!("{}\0{}", actual.account, actual.talker).as_bytes(),
    ));
    if !actual.talker.ends_with("@chatroom")
        || stable.get(..32) != Some(id.as_str())
        || actual.channel_id != b.channel_id
        || actual.session_id != b.session_id
    {
        return Err(invalid("stable group binding changed"));
    }
    quiet(&tx, &channel, &outbox, &b, id, &args)?;
    if args.check {
        return Ok(
            json!({"checked":true,"epoch":b.epoch,"next_epoch":new_epoch,"control":b.control,"cursor":b.watermark}),
        );
    }
    let (target, pinned, action) = if args.abort && args.rollback {
        (owner, session, "handoff_rollback_abort")
    } else if args.abort || args.rollback {
        if g.source_scope == Scope::Shared {
            tx.execute("INSERT INTO shared_session_scope(session_ref,conversation_id,owner,epoch,recorded_at)
                VALUES(?1,?2,?3,?4,?5)",params![g.source_session_ref,id,g.source_owner,new_epoch,now()])?;
        }
        (
            &g.source_owner,
            old_session,
            if args.abort {
                "handoff_abort"
            } else {
                "handoff_rollback"
            },
        )
    } else {
        pin(&tx, &g)?;
        (&g.target_owner, Some(&g.target_session_ref), "handoff")
    };
    if tx.execute(
        "UPDATE binding SET owner=?1,epoch=?2,session_ref=?3,control='active'
         WHERE conversation_id=?4 AND owner=?5 AND epoch=?6 AND control='taken_over' AND session_ref IS ?7
          AND watermark=?8 AND processed_cursor=?9",
        params![target,new_epoch,pinned,id,owner,b.epoch,session,args.expected_cursor,b.processed_cursor])?!=1 {
        return Err(invalid("handoff binding changed"));
    }
    if args.abort {
        tx.execute("UPDATE delivery SET epoch=?4 WHERE conversation_id=?1 AND owner=?2 AND epoch=?3 AND status='pending'",
            params![id,b.owner,b.epoch,new_epoch])?;
    }
    tx.execute("INSERT INTO control_event(conversation_id,epoch,action,reason,recorded_at) VALUES(?1,?2,?3,?4,?5)",
        params![id,new_epoch,action,hash,now()])?;
    tx.commit()?;
    Ok(
        json!({"conversation_id":id,"owner":target,"epoch":new_epoch,"control":"active",
              "owner_session_ref":pinned,"watermark":b.watermark,"processed_cursor":b.processed_cursor}),
    )
}
