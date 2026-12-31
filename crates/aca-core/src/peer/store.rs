use std::fs;
use std::io::Read;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};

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
  binding_id text not null default '',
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

fn is_duplicate_col_err(err: &rusqlite::Error) -> bool {
    err.to_string().to_ascii_lowercase().contains("duplicate column name")
}

fn peer_requests_has_binding_id(conn: &Connection) -> Result<bool, PeerError> {
    let has: i64 = conn
        .query_row(
            "select exists(select 1 from pragma_table_info('peer_requests') where name = 'binding_id')",
            [],
            |r| r.get(0),
        )
        .map_err(db_err)?;
    Ok(has != 0)
}

fn ensure_peer_requests_binding_id(conn: &Connection) -> Result<(), PeerError> {
    if peer_requests_has_binding_id(conn)? {
        return Ok(());
    }
    match conn.execute("alter table peer_requests add column binding_id text not null default ''", []) {
        Ok(_) => Ok(()),
        Err(err) if is_duplicate_col_err(&err) => Ok(()),
        Err(err) => Err(db_err(err)),
    }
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
    ensure_peer_requests_binding_id(&conn)?;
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
    ensure_peer_requests_binding_id(&tx)?;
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
           binding_id, created_at, updated_at
         ) values(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'peer_agent', 'SUBMITTED', ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?15)",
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
            binding.binding_id,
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WakeTicket {
    pub request_id: String,
    pub sender_sid: String,
    pub recipient_sid: String,
    pub round: u64,
    pub state: String,
    pub binding_id: String,
}

/// Read a ticket by `request_id` in read-only mode without creating files or mutating schema.
pub fn load_wake_ticket(request_id: &str) -> Result<Option<WakeTicket>, PeerError> {
    let path = paths::peer_db();
    let meta = fs::symlink_metadata(&path)
        .map_err(|e| PeerError::new("NOT_FOUND", format!("peer db unavailable: {e}")))?;
    if !meta.file_type().is_file() {
        return Err(PeerError::new("INTERNAL_ERROR", "peer db is not a regular file"));
    }
    let conn = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX)
        .or_else(|_| Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX))
        .map_err(db_err)?;
    conn.busy_timeout(Duration::from_secs(3)).map_err(db_err)?;
    conn.execute_batch("PRAGMA query_only = ON;").map_err(db_err)?;
    if !conn.table_exists(None, "peer_requests").map_err(db_err)? {
        return Ok(None);
    }
    let sql = if peer_requests_has_binding_id(&conn)? {
        "select request_id, sender_sid, recipient_sid, round, state, coalesce(binding_id, '')
           from peer_requests where request_id = ?1 order by id desc limit 1"
    } else {
        "select request_id, sender_sid, recipient_sid, round, state, ''
           from peer_requests where request_id = ?1 order by id desc limit 1"
    };
    conn.query_row(sql, [request_id], |r| {
        Ok(WakeTicket {
            request_id: r.get(0)?,
            sender_sid: r.get(1)?,
            recipient_sid: r.get(2)?,
            round: r.get::<_, i64>(3)?.max(0) as u64,
            state: r.get(4)?,
            binding_id: r.get(5)?,
        })
    })
    .optional()
    .map_err(db_err)
}

/// Read the stored `binding_id` for a ticket without mutating schema;
/// returns an empty string on legacy databases that lack the column (safe under `PRAGMA query_only = ON`).
pub fn request_binding_id_on(conn: &Connection, request_id: &str) -> Result<Option<String>, PeerError> {
    if !conn.table_exists(None, "peer_requests").map_err(db_err)? {
        return Ok(None);
    }
    let sql = if peer_requests_has_binding_id(conn)? {
        "select coalesce(binding_id, '') from peer_requests where request_id = ?1 limit 1"
    } else {
        "select '' from peer_requests where request_id = ?1 limit 1"
    };
    conn.query_row(sql, [request_id], |r| r.get(0)).optional().map_err(db_err)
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    const LEGACY_PEER_REQUESTS_SQL: &str = "
    create table peer_requests(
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
    );";

    #[test]
    fn peer_acl_legacy_peer_requests_reads_empty_on_readonly_and_adds_column_concurrently() {
        let root = std::env::temp_dir().join(format!("aca-peer-req-leg-{}", paths::short_id()));
        std::fs::create_dir_all(&root).unwrap();
        let db_path = root.join("peer.db");
        let req_id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute_batch(LEGACY_PEER_REQUESTS_SQL).unwrap();
            conn.execute(
                "insert into peer_requests(
                   backend_ns, sender_sid, origin_dir, request_id, recipient_sid,
                   pair_a, pair_b, round, origin_kind, state,
                   artifact_ref, digest, content, sender_role, sender_port,
                   created_at, updated_at
                 ) values('ns', 's1', '/w', ?1, 's2', 's1', 's2', 1, 'peer_agent', 'SUBMITTED', 'a.md', 'd', 'body', 'exec', 'cli', 1, 1)",
                [req_id],
            )
            .unwrap();
        }

        // Read-only connection (`PRAGMA query_only = ON`) must safely read empty string without ALTER TABLE.
        {
            let ro = Connection::open(&db_path).unwrap();
            ro.execute_batch("PRAGMA query_only = ON;").unwrap();
            assert_eq!(request_binding_id_on(&ro, req_id).unwrap(), Some(String::new()));
            let has_col: i64 = ro
                .query_row("select exists(select 1 from pragma_table_info('peer_requests') where name = 'binding_id')", [], |r| r.get(0))
                .unwrap();
            assert_eq!(has_col, 0, "read-only query must never alter schema");
        }

        // Concurrent schema migration across multiple connections must succeed without errors.
        let n = 4;
        let barrier = Arc::new(Barrier::new(n));
        let mut handles = Vec::new();
        for _ in 0..n {
            let p = db_path.clone();
            let bar = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                let conn = Connection::open(&p).unwrap();
                conn.busy_timeout(Duration::from_secs(3)).unwrap();
                bar.wait();
                ensure_peer_requests_binding_id(&conn)
            }));
        }
        for h in handles {
            h.join().unwrap().expect("concurrent peer_requests add column must succeed");
        }
        let check = Connection::open(&db_path).unwrap();
        assert_eq!(request_binding_id_on(&check, req_id).unwrap(), Some(String::new()));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn peer_acl_peer_requests_submit_records_binding_id_and_reply_preserves_it() {
        use sha2::{Digest, Sha256};

        let _g = super::super::TEST_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _home = super::super::test_home();
        let work = std::env::temp_dir().join(format!("aca-peer-req-sub-{}", paths::short_id()));
        std::fs::create_dir_all(&work).unwrap();
        let art_path = work.join("patch.txt");
        let rep_path = work.join("review.txt");
        std::fs::write(&art_path, "proposal body\n").unwrap();
        std::fs::write(&rep_path, "review body\n").unwrap();
        let art_dig = format!("{:x}", Sha256::digest(b"proposal body\n"));
        let rep_dig = format!("{:x}", Sha256::digest(b"review body\n"));

        let gen1 = "0123456789abcdef0123456789abcdef".to_string();
        let gen2 = "fedcba9876543210fedcba9876543210".to_string();
        let binding = PairBinding {
            session_a: "pr_sub_a".into(),
            session_b: "pr_sub_b".into(),
            max_rounds: 3,
            created_at: 100,
            updated_at: 100,
            binding_id: gen1.clone(),
        };
        let caller_a = Caller {
            sid: "pr_sub_a".into(),
            run_gen: 1,
            dir: work.to_string_lossy().into_owned(),
            origin_dir: work.to_string_lossy().into_owned(),
            backend_ns: "ns-test".into(),
            sender_role: "executor".into(),
        };
        let caller_b = Caller {
            sid: "pr_sub_b".into(),
            run_gen: 1,
            dir: work.to_string_lossy().into_owned(),
            origin_dir: work.to_string_lossy().into_owned(),
            backend_ns: "ns-test".into(),
            sender_role: "reviewer".into(),
        };
        let _ = reset_pair_state("pr_sub_a", "pr_sub_b");

        let submitted = submit(&caller_a, &binding, Port::Cli, "patch.txt", &art_dig).unwrap();
        let conn = open_db().unwrap();
        assert_eq!(request_binding_id_on(&conn, &submitted.request_id).unwrap(), Some(gen1.clone()));
        let col_type: String = conn
            .query_row("select typeof(binding_id) from peer_requests where request_id = ?1", [&submitted.request_id], |r| r.get(0))
            .unwrap();
        assert_eq!(col_type, "text");

        // Ack and reply even with a different binding_id passed in -> reply must NOT overwrite stored binding_id.
        let mut binding_changed = binding.clone();
        binding_changed.binding_id = gen2;
        ack(&caller_b, &binding_changed, Port::Cli, &submitted.request_id, &art_dig).unwrap();
        reply(&caller_b, &binding_changed, Port::Cli, &submitted.request_id, "review.txt", &rep_dig).unwrap();
        assert_eq!(request_binding_id_on(&conn, &submitted.request_id).unwrap(), Some(gen1.clone()));

        // Resetting pair state keeps REPLIED ticket with its original binding_id intact.
        reset_pair_state("pr_sub_a", "pr_sub_b").unwrap();
        assert_eq!(request_binding_id_on(&conn, &submitted.request_id).unwrap(), Some(gen1));

        let _ = std::fs::remove_dir_all(&work);
    }
}
