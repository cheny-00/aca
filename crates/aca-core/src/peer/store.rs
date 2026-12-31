use std::fs;
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::cap::constant_time_eq;
use super::pointer::{validate_digest, verify_artifact};
use super::{Caller, PeerError, PeerResponse, Port};
use crate::paths;
use crate::store::PairBinding;

const SCHEMA_SQL: &str = "
create table if not exists peer_requests(
  id integer primary key autoincrement,
  backend_ns text not null,
  sender_sid text not null,
  origin_dir text not null,
  request_id text not null,
  recipient_sid text not null,
  pair_a text not null,
  pair_b text not null,
  round integer not null check(round >= 1),
  origin_kind text not null check(origin_kind = 'peer_agent'),
  state text not null check(state in ('SUBMITTED', 'ACKED', 'REPLIED')),
  artifact_ref text not null,
  digest text not null,
  content text not null,
  sender_role text not null,
  sender_port text not null check(sender_port in ('mcp', 'cli')),
  recipient_port text not null default '' check(recipient_port in ('', 'mcp', 'cli')),
  acked_by text not null default '',
  acked_gen integer not null default 0,
  reply_artifact_ref text not null default '',
  reply_digest text not null default '',
  reply_content text not null default '',
  created_at integer not null,
  updated_at integer not null,
  unique(backend_ns, sender_sid, origin_dir, request_id)
);
create table if not exists reply_intent(
  backend_ns text not null,
  sender_sid text not null,
  origin_dir text not null,
  request_id text not null,
  reply_id text not null,
  reply_port text not null check(reply_port in ('mcp', 'cli')),
  reply_artifact_ref text not null,
  reply_digest text not null,
  created_at integer not null,
  primary key(backend_ns, sender_sid, origin_dir, request_id)
);
create table if not exists pair_rounds(
  pair_a text not null,
  pair_b text not null,
  rounds integer not null default 0,
  primary key(pair_a, pair_b)
);
";

struct RequestRow {
    backend_ns: String,
    sender_sid: String,
    origin_dir: String,
    request_id: String,
    recipient_sid: String,
    round: u64,
    state: String,
    artifact_ref: String,
    digest: String,
    content: String,
    sender_role: String,
    sender_port: String,
    recipient_port: String,
    acked_by: String,
    acked_gen: u64,
    reply_artifact_ref: String,
    reply_digest: String,
    reply_content: String,
}

fn db_err(err: rusqlite::Error) -> PeerError {
    PeerError::new("INTERNAL_ERROR", format!("peer db error: {err}"))
}

fn open_db() -> Result<Connection, PeerError> {
    let dir = paths::peer_dir();
    if let Ok(meta) = fs::symlink_metadata(&dir) {
        if !meta.file_type().is_dir() {
            return Err(PeerError::new("INTERNAL_ERROR", "peer state directory is not a regular directory"));
        }
    } else {
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(&dir)
            .map_err(|e| PeerError::new("INTERNAL_ERROR", format!("cannot create peer dir: {e}")))?;
    }
    let path = paths::peer_db();
    let conn = Connection::open(&path).map_err(db_err)?;
    conn.busy_timeout(Duration::from_secs(3)).map_err(db_err)?;
    let _ = conn.execute_batch("pragma journal_mode = wal;");
    conn.execute_batch(SCHEMA_SQL).map_err(db_err)?;
    Ok(conn)
}

fn gen_request_id() -> Result<String, PeerError> {
    let mut b = [0u8; 16];
    fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut b))
        .map_err(|e| PeerError::new("INTERNAL_ERROR", format!("cannot generate request_id: {e}")))?;
    Ok(b.iter().map(|x| format!("{x:02x}")).collect())
}

fn other_sid(b: &PairBinding, sid: &str) -> String {
    if b.session_a == sid { b.session_b.clone() } else { b.session_a.clone() }
}

fn load_request_in_pair(
    conn: &Connection,
    pair_a: &str,
    pair_b: &str,
    request_id: &str,
) -> Result<Option<RequestRow>, PeerError> {
    conn.query_row(
        "select backend_ns, sender_sid, origin_dir, request_id, recipient_sid, round, state, artifact_ref, digest, content,
                sender_role, sender_port, recipient_port, acked_by, acked_gen, reply_artifact_ref, reply_digest, reply_content
           from peer_requests
          where pair_a = ?1 and pair_b = ?2 and request_id = ?3",
        params![pair_a, pair_b, request_id],
        |r| {
            Ok(RequestRow {
                backend_ns: r.get(0)?,
                sender_sid: r.get(1)?,
                origin_dir: r.get(2)?,
                request_id: r.get(3)?,
                recipient_sid: r.get(4)?,
                round: r.get::<_, i64>(5)?.max(0) as u64,
                state: r.get(6)?,
                artifact_ref: r.get(7)?,
                digest: r.get(8)?,
                content: r.get(9)?,
                sender_role: r.get(10)?,
                sender_port: r.get(11)?,
                recipient_port: r.get(12)?,
                acked_by: r.get(13)?,
                acked_gen: r.get::<_, i64>(14)?.max(0) as u64,
                reply_artifact_ref: r.get(15)?,
                reply_digest: r.get(16)?,
                reply_content: r.get(17)?,
            })
        },
    )
    .optional()
    .map_err(db_err)
}

fn check_port(locked: &str, port: Port) -> Result<(), PeerError> {
    if !locked.is_empty() && locked != port.as_str() {
        return Err(PeerError::new(
            "PORT_MISMATCH",
            format!("ticket is locked to port '{locked}', cannot use '{}'", port.as_str()),
        ));
    }
    Ok(())
}

pub(super) fn submit(caller: &Caller, binding: &PairBinding, port: Port, artifact_ref: &str, digest: &str) -> Result<PeerResponse, PeerError> {
    let art = verify_artifact(Path::new(&caller.dir), artifact_ref, digest)?;
    let recipient_sid = other_sid(binding, &caller.sid);
    let request_id = gen_request_id()?;
    let now = paths::now() as i64;
    let mut conn = open_db()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
    let in_flight: Option<String> = tx
        .query_row(
            "select request_id from peer_requests where pair_a = ?1 and pair_b = ?2 and state <> 'REPLIED' limit 1",
            params![binding.session_a, binding.session_b],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?;
    if let Some(existing) = in_flight {
        return Err(PeerError::new("IN_FLIGHT_EXISTS", format!("pair already has an in-flight ticket: {existing}")));
    }
    let current_rounds: i64 = tx
        .query_row(
            "select rounds from pair_rounds where pair_a = ?1 and pair_b = ?2",
            params![binding.session_a, binding.session_b],
            |r| r.get(0),
        )
        .optional()
        .map_err(db_err)?
        .unwrap_or(0);
    let next_round = current_rounds + 1;
    if next_round > i64::from(binding.max_rounds) {
        return Err(PeerError::new(
            "MAX_ROUNDS_EXCEEDED",
            format!("max rounds ({}) exceeded for this pair", binding.max_rounds),
        ));
    }
    tx.execute(
        "insert into pair_rounds(pair_a, pair_b, rounds) values(?1, ?2, ?3)
         on conflict(pair_a, pair_b) do update set rounds = excluded.rounds",
        params![binding.session_a, binding.session_b, next_round],
    )
    .map_err(db_err)?;
    tx.execute(
        "insert into peer_requests(
           backend_ns, sender_sid, origin_dir, request_id, recipient_sid,
           pair_a, pair_b, round, origin_kind, state,
           artifact_ref, digest, content, sender_role, sender_port,
           created_at, updated_at
         ) values(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'peer_agent', 'SUBMITTED', ?9, ?10, ?11, ?12, ?13, ?14, ?14)",
        params![
            caller.backend_ns,
            caller.sid,
            caller.origin_dir,
            request_id,
            recipient_sid,
            binding.session_a,
            binding.session_b,
            next_round,
            art.rel_path,
            art.digest,
            art.content,
            caller.sender_role,
            port.as_str(),
            now,
        ],
    )
    .map_err(db_err)?;
    tx.commit().map_err(db_err)?;
    Ok(PeerResponse::ok(
        request_id,
        caller.sid.clone(),
        caller.sender_role.clone(),
        "SUBMITTED",
        next_round as u64,
        art.digest,
        Some(port.as_str()),
        Some(art.rel_path),
        Some(art.content),
        None,
        None,
        None,
    ))
}

pub(super) fn read(caller: &Caller, binding: &PairBinding, port: Port, request_id: &str) -> Result<PeerResponse, PeerError> {
    let mut conn = open_db()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
    let Some(row) = load_request_in_pair(&tx, &binding.session_a, &binding.session_b, request_id)? else {
        return Err(PeerError::new("NOT_FOUND", format!("ticket {request_id} not found for this pair")));
    };
    if caller.sid == row.sender_sid {
        check_port(&row.sender_port, port)?;
    } else if caller.sid == row.recipient_sid {
        check_port(&row.recipient_port, port)?;
        if row.recipient_port.is_empty() {
            tx.execute(
                "update peer_requests set recipient_port = ?4, updated_at = ?5
                  where backend_ns = ?1 and sender_sid = ?2 and origin_dir = ?3 and request_id = ?6",
                params![row.backend_ns, row.sender_sid, row.origin_dir, port.as_str(), paths::now() as i64, row.request_id],
            )
            .map_err(db_err)?;
        }
    } else {
        return Err(PeerError::new("NOT_PAIRED", "caller does not belong to this ticket"));
    }
    tx.commit().map_err(db_err)?;
    let reply_art = (!row.reply_artifact_ref.is_empty()).then_some(row.reply_artifact_ref);
    let reply_dig = (!row.reply_digest.is_empty()).then_some(row.reply_digest);
    let reply_txt = (!row.reply_content.is_empty()).then_some(row.reply_content);
    Ok(PeerResponse::ok(
        row.request_id,
        row.sender_sid,
        row.sender_role,
        row.state,
        row.round,
        row.digest,
        Some(port.as_str()),
        Some(row.artifact_ref),
        Some(row.content),
        reply_art,
        reply_dig,
        reply_txt,
    ))
}

pub(super) fn ack(caller: &Caller, binding: &PairBinding, port: Port, request_id: &str, digest: &str) -> Result<PeerResponse, PeerError> {
    validate_digest(digest)?;
    let mut conn = open_db()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
    let Some(row) = load_request_in_pair(&tx, &binding.session_a, &binding.session_b, request_id)? else {
        return Err(PeerError::new("NOT_FOUND", format!("ticket {request_id} not found for this pair")));
    };
    if caller.sid != row.recipient_sid {
        return Err(PeerError::new("INVALID_STATE", "only the recipient may acknowledge this ticket"));
    }
    check_port(&row.recipient_port, port)?;
    if !constant_time_eq(row.digest.as_bytes(), digest.as_bytes()) {
        return Err(PeerError::new("DIGEST_MISMATCH", "ack digest does not match ticket digest"));
    }
    match row.state.as_str() {
        "SUBMITTED" => {
            tx.execute(
                "update peer_requests
                    set state = 'ACKED', recipient_port = ?4, acked_by = ?5, acked_gen = ?6, updated_at = ?7
                  where backend_ns = ?1 and sender_sid = ?2 and origin_dir = ?3 and request_id = ?8",
                params![
                    row.backend_ns,
                    row.sender_sid,
                    row.origin_dir,
                    port.as_str(),
                    caller.sid,
                    caller.run_gen as i64,
                    paths::now() as i64,
                    row.request_id,
                ],
            )
            .map_err(db_err)?;
        }
        "ACKED" if row.acked_by == caller.sid && row.acked_gen == caller.run_gen => {}
        "ACKED" => {
            return Err(PeerError::new("STALE_GEN", "ticket was acknowledged by a different session generation"));
        }
        _ => {
            return Err(PeerError::new("INVALID_STATE", format!("cannot ack ticket in state {}", row.state)));
        }
    }
    tx.commit().map_err(db_err)?;
    Ok(PeerResponse::ok(
        row.request_id,
        row.sender_sid,
        row.sender_role,
        "ACKED",
        row.round,
        row.digest,
        Some(port.as_str()),
        Some(row.artifact_ref),
        None,
        None,
        None,
        None,
    ))
}

pub(super) fn reply(
    caller: &Caller,
    binding: &PairBinding,
    port: Port,
    request_id: &str,
    artifact_ref: &str,
    digest: &str,
) -> Result<PeerResponse, PeerError> {
    let art = verify_artifact(Path::new(&caller.dir), artifact_ref, digest)?;
    let reply_id = gen_request_id()?;
    let now = paths::now() as i64;
    let mut conn = open_db()?;
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate).map_err(db_err)?;
    let Some(row) = load_request_in_pair(&tx, &binding.session_a, &binding.session_b, request_id)? else {
        return Err(PeerError::new("NOT_FOUND", format!("ticket {request_id} not found for this pair")));
    };
    if caller.sid != row.recipient_sid {
        return Err(PeerError::new("INVALID_STATE", "only the recipient may reply to this ticket"));
    }
    check_port(&row.recipient_port, port)?;
    match row.state.as_str() {
        "SUBMITTED" => {
            return Err(PeerError::new("ACK_REQUIRED", "ticket must be explicitly acknowledged before replying"));
        }
        "REPLIED" => {
            return Err(PeerError::new("INVALID_STATE", "ticket has already been replied to"));
        }
        "ACKED" => {}
        _ => {
            return Err(PeerError::new("INVALID_STATE", format!("unexpected ticket state {}", row.state)));
        }
    }
    if row.acked_by != caller.sid || row.acked_gen != caller.run_gen {
        return Err(PeerError::new("STALE_GEN", "reply must come from the same live generation that acknowledged the ticket"));
    }
    let inserted = tx
        .execute(
            "insert or ignore into reply_intent(
               backend_ns, sender_sid, origin_dir, request_id,
               reply_id, reply_port, reply_artifact_ref, reply_digest, created_at
             ) values(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                row.backend_ns,
                row.sender_sid,
                row.origin_dir,
                row.request_id,
                reply_id,
                port.as_str(),
                art.rel_path,
                art.digest,
                now,
            ],
        )
        .map_err(db_err)?;
    if inserted != 1 {
        return Err(PeerError::new("INVALID_STATE", "reply intent already recorded for this ticket"));
    }
    tx.execute(
        "update peer_requests
            set state = 'REPLIED', reply_artifact_ref = ?5, reply_digest = ?6, reply_content = ?7, updated_at = ?8
          where backend_ns = ?1 and sender_sid = ?2 and origin_dir = ?3 and request_id = ?4",
        params![
            row.backend_ns,
            row.sender_sid,
            row.origin_dir,
            row.request_id,
            art.rel_path,
            art.digest,
            art.content,
            now,
        ],
    )
    .map_err(db_err)?;
    tx.commit().map_err(db_err)?;
    Ok(PeerResponse::ok(
        row.request_id,
        row.sender_sid,
        row.sender_role,
        "REPLIED",
        row.round,
        row.digest,
        Some(port.as_str()),
        Some(row.artifact_ref),
        None,
        Some(art.rel_path),
        Some(art.digest),
        Some(art.content),
    ))
}

pub fn reset_pair_state(a: &str, b: &str) -> crate::paths::Res<()> {
    let db = paths::peer_db();
    if !db.exists() {
        return Ok(());
    }
    let (lo, hi) = if a < b { (a, b) } else { (b, a) };
    let conn = open_db().map_err(|e| e.message)?;
    conn.execute("delete from pair_rounds where pair_a = ?1 and pair_b = ?2", params![lo, hi])
        .map_err(|e| e.to_string())?;
    conn.execute(
        "delete from peer_requests where pair_a = ?1 and pair_b = ?2 and state <> 'REPLIED'",
        params![lo, hi],
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}
