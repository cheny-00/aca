//! Local, version-pinned work. Only explicitly selected stdin is shared.
//! The task, snapshot and pending wake commit together. The mailbox is a hint.
use super::{Session, Store, Task, e};
use crate::{
    paths::{self, Res},
    runtime,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const TABLE: &str = "
create table if not exists task_refs(
 task_id integer not null, revision integer not null check(revision>0),
 ref_id text not null unique, manifest text not null, content text not null,
 assignee text not null, published_at integer not null,
 wake_message text, accepted_at integer,
 submitted_at integer, result text, result_sha256 text,
 reviewed_at integer, verdict text check(verdict in ('pass','redo')),
 primary key(task_id,revision)
);
create index if not exists task_refs_mine on task_refs(assignee,submitted_at);
";
const PROJECT_GUARD: &str = include_str!("ref_keep_project.sql");
const WORK: &str = include_str!("ref_work.sql");
const DENIED: &str = "reference unavailable for this session or project";
const INVALID: &str = "invalid or inconsistent task reference";
const STALE: &str = "wrong revision or digest";

pub(crate) struct Applied {
    pub info: Value,
    pub changed: Option<&'static str>,
    pub wake: Option<(Session, String)>,
}

pub enum Action<'a> {
    Mine,
    Publish { worker: &'a str, reviewer: &'a str, content: &'a str },
    Get,
    Accept(&'a str),
    Submit(&'a str, &'a str),
    Revoke(&'a str),
    Review(&'a str, &'a str, &'a str),
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    task_id: i64,
    revision: i64,
    project: String,
    root: String,
    source: String,
    source_tool: String,
    source_conv: String,
    source_created: u64,
    assignee: String,
    assignee_created: u64,
    reviewer: String,
    reviewer_created: u64,
    sha256: String,
}

struct Snapshot {
    spec: Manifest,
    content: String,
    result: Option<String>,
    info: Value,
}

impl Snapshot {
    // A new write must match the work currently visible to this actor.
    // Replays return the stored outcome without issuing a new transition.
    fn require_next(&self, actor: &str, action: &str) -> Res<()> {
        if self.info["owner"] != actor || self.info["next_action"] != action {
            return Err(STALE.into());
        }
        Ok(())
    }
}

fn hash(body: &str) -> String {
    format!("{:x}", Sha256::digest(body.as_bytes()))
}

fn root(path: &str) -> Res<String> {
    let dir = std::path::Path::new(path);
    if !dir.is_absolute() || !dir.is_dir() {
        return Err(DENIED.into());
    }
    Ok(dir.canonicalize().map_err(|_| DENIED)?.to_str().ok_or(DENIED)?.to_owned())
}

impl Store {
    fn has_view(&self, name: &str) -> Res<bool> {
        self.conn.query_row("select exists(select 1 from sqlite_schema where type='view' and name=?1)", [name], |r| r.get(0)).map_err(e)
    }

    fn add_revocation_columns(&self) -> Res<()> {
        self.conn
            .execute_batch(
                "alter table task_refs add column revoked_at integer;
                 alter table task_refs add column revoked_by text;",
            )
            .map_err(e)
    }

    // Registry v7 changes only the projection. Never replay the prototype ticket repair.
    pub(super) fn upgrade_history_references(&self) -> Res<()> {
        let installed: bool = self
            .conn
            .query_row(
                "select exists(select 1 from sqlite_master where name in
                 ('task_refs','ref_work','ref_required','ref_keep_session','ref_keep_scope'))",
                [],
                |r| r.get(0),
            )
            .map_err(e)?;
        if !installed {
            return Ok(());
        }
        if !self.conn.table_exists(None, "task_refs").map_err(e)? {
            self.conn.execute_batch(TABLE).map_err(e)?;
        }
        if !self.conn.column_exists(None, "task_refs", "revoked_at").map_err(e)? {
            self.add_revocation_columns()?;
        }
        self.conn
            .execute_batch(
                "drop trigger if exists ref_keep_scope;
                 drop trigger if exists ref_keep_session;
                 drop view if exists ref_required;
                 drop view if exists ref_work;",
            )
            .map_err(e)?;
        self.conn.execute_batch(WORK).map_err(e)
    }

    // Called under the same immediate transaction as initial publication, or
    // at registry open for databases written by the preceding prototype.
    pub(super) fn install_lifecycle(&self) -> Res<()> {
        if !self.has_view("ref_work")? {
            self.add_revocation_columns()?;
            self.conn.execute_batch(WORK).map_err(e)?;
            // Only the original prototype finished the task on submission.
            self.conn
                .execute_batch(
                    "update tasks set done_at=0, result='', session=(select owner from ref_work where task_id=n)
                     where n in (select task_id from ref_work where phase in ('submitted','redo','orphaned'));",
                )
                .map_err(e)?;
        }
        if !self.has_view("ref_projects")? {
            self.conn.execute_batch(include_str!("ref_history.sql")).map_err(e)?;
            self.conn.execute_batch(PROJECT_GUARD).map_err(e)?;
            let mut mismatch = self.conn.prepare(
                "select distinct g.path,g.default_path,json_extract(r.manifest,'$.root')
                 from groups g join tasks t on t.group_path=g.path join task_refs r on r.task_id=t.n
                 where json_extract(r.manifest,'$.project')=g.path",
            ).map_err(e)?;
            let mut rows = mismatch.query([]).map_err(e)?;
            while let Some(row) = rows.next().map_err(e)? {
                let path: String = row.get(0).map_err(e)?;
                let dir: String = row.get(1).map_err(e)?;
                if root(&dir).ok().as_deref() != row.get::<_, Option<String>>(2).map_err(e)?.as_deref() {
                    eprintln!("task reference directory mismatch for {path:?}; verify the original directory before using aca group dir");
                }
            }
        }
        Ok(())
    }

    pub(super) fn upgrade_references(&self) -> Res<()> {
        if self.conn.table_exists(None, "task_refs").map_err(e)? && !self.has_view("ref_projects")? {
            self.edit(|| self.install_lifecycle())?;
        }
        Ok(())
    }

    /// Preflight before archiving sessions in the TUI. The database triggers
    /// check again on mutation, including changes made through other clients.
    pub fn may_remove_group(&self, group: &str) -> Res<()> {
        if self.has_view("ref_projects")?
            && self.conn.query_row(
                "select exists(select 1 from ref_projects where path=?1 or substr(path,1,length(?2))=?2)",
                params![group, format!("{group}/")], |r| r.get::<_, bool>(0),
            ).map_err(e)?
        {
            return Err(format!("{group} contains task reference history"));
        }
        Ok(())
    }

    /// Check before touching the backend. SQLite triggers also enforce this at mutation time.
    pub(crate) fn may_detach(&self, id: &str) -> Res<()> {
        if self.has_view("ref_work")?
            && self.conn.query_row("select exists(select 1 from ref_required where id=?1)", [id], |r| r.get::<_, bool>(0)).map_err(e)?
        {
            return Err(format!("{id} required by active task reference; review or revoke before removal"));
        }
        Ok(())
    }

    pub(super) fn ordinary_task(&self, n: i64) -> Res<()> {
        if self.conn.table_exists(None, "task_refs").map_err(e)? && self.latest_ref(n)? != 0 {
            return Err("versioned task: use aca task ref".into());
        }
        Ok(())
    }

    fn latest_ref(&self, n: i64) -> Res<i64> {
        self.conn.query_row("select coalesce(max(revision),0) from task_refs where task_id=?1", [n], |r| r.get(0)).map_err(e)
    }

    fn participant(&self, id: &str, group: &str, dir: &str) -> Res<Session> {
        let s = self.get(id).map_err(|_| DENIED)?;
        if id != s.id || s.archived != 0 || s.history != 0 || s.group != group || root(&s.dir)? != dir {
            return Err(DENIED.into());
        }
        Ok(s)
    }

    /// Only an explicit operator request may repair a legacy directory. Never
    /// guess a root from a session, the working directory or the latest version.
    pub fn operator_group_dir(&self, group: &str, dir: &str) -> Res<()> {
        let policy = self.visibility_policy()?;
        if !policy.can_see_group(&self.viewer, group) {
            return Err(crate::tr!("没有分组 {group}", "no group {group}"));
        }
        self.edit(|| {
            if !self.has_view("ref_projects")? {
                return self.group_set_dir(group, dir);
            }
            let old: String = self
                .conn
                .query_row("select default_path from groups where path=?1", [group], |r| r.get(0))
                .optional()
                .map_err(e)?
                .ok_or_else(|| crate::tr!("没有分组 {group}", "no group {group}"))?;
            if dir == old {
                return self.group_set_dir(group, dir);
            }
            let mut query = self.conn.prepare(
                "select t.group_path,r.task_id,r.revision from task_refs r left join tasks t on t.n=r.task_id
                 where t.group_path=?1 or json_extract(r.manifest,'$.project')=?1 order by r.task_id,r.revision",
            ).map_err(e)?;
            let mut rows = query.query([group]).map_err(e)?;
            let mut previous = None;
            while let Some(row) = rows.next().map_err(e)? {
                let n: i64 = row.get(1).map_err(e)?;
                let rev: i64 = row.get(2).map_err(e)?;
                let expected = match previous {
                    Some((task, last)) if task == n => last + 1,
                    _ => 1,
                };
                if rev != expected || row.get::<_, String>(0).map_err(e)? != group {
                    return Err(INVALID.into());
                }
                if !self.is_owner() || std::env::var_os("ACA_SESSION_ID").is_some() {
                    return Err(DENIED.into());
                }
                self.verified_snapshot(n, rev, |m| {
                    if m.project != group || m.root != dir {
                        return Err("task reference history requires one matching original project directory".into());
                    }
                    Ok(())
                })?;
                previous = Some((n, rev));
            }
            drop(rows);
            drop(query);
            if previous.is_none() {
                return self.group_set_dir(group, dir);
            }
            if root(dir)? != dir || root(&old).is_ok_and(|p| p == dir) {
                return Err(DENIED.into());
            }
            self.dir_free(group, dir)?;
            // SQLite DDL is transactional. The immediate writer lock spans all
            // verification and the single compare-and-set. Other connections
            // never see an unguarded schema. Any error rolls back the DDL too.
            self.conn.execute_batch("drop trigger ref_keep_project").map_err(e)?;
            let changed = self.conn.execute(
                "update groups set default_path=?3 where path=?1 and default_path=?2",
                params![group, old, dir],
            ).map_err(e)?;
            self.conn.execute_batch(PROJECT_GUARD).map_err(e)?;
            let restored = self.conn.query_row(
                "select exists(select 1 from groups where path=?1 and default_path=?2)",
                params![group, dir], |r| r.get::<_, bool>(0),
            ).map_err(e)?;
            if changed != 1 || !restored || root(dir)? != dir {
                return Err(INVALID.into());
            }
            self.dir_free(group, dir)
        })
    }

    fn snapshot(&self, n: i64, rev: i64, actor: &Session, dir: &str) -> Res<Snapshot> {
        self.verified_snapshot(n, rev, |m| {
            if m.project != actor.group
                || m.root != dir
                || ![(&m.source, m.source_created), (&m.assignee, m.assignee_created), (&m.reviewer, m.reviewer_created)]
                    .contains(&(&actor.id, actor.created))
            {
                return Err(DENIED.into());
            }
            Ok(())
        })
    }

    fn verified_snapshot(&self, n: i64, rev: i64, check_scope: impl FnOnce(&Manifest) -> Res<()>) -> Res<Snapshot> {
        let row=self.conn.query_row("select ref_id,manifest,content,assignee,published_at,wake_message,accepted_at,submitted_at,result,result_sha256,reviewed_at,verdict,revoked_at,revoked_by
        from task_refs where task_id=?1 and revision=?2",params![n,rev],|r|{
            let text=|i|r.get::<_,String>(i);
            let optional=|i|r.get::<_,Option<String>>(i);
            let time=|i|r.get::<_,Option<i64>>(i);
            Ok((text(0)?,text(1)?,text(2)?,text(3)?,time(4)?,optional(5)?,time(6)?,time(7)?,optional(8)?,optional(9)?,time(10)?,optional(11)?,time(12)?,optional(13)?))
        }).optional().map_err(e)?.ok_or(DENIED)?;
        let (key, manifest, content, worker, published, wake, accepted, submitted, result, digest, reviewed, verdict, revoked, revoked_by) =
            row;
        let m: Manifest = serde_json::from_str(&manifest).map_err(|_| INVALID)?;
        check_scope(&m)?;
        if m.task_id != n
            || m.revision != rev
            || worker != m.assignee
            || key != hash(&manifest)
            || hash(&content) != m.sha256
            || result.as_deref().map(hash) != digest
            || submitted.is_some() != result.is_some()
            || submitted.is_some() && accepted.is_none()
            || revoked.is_some() != revoked_by.is_some()
            || revoked.is_some() && submitted.is_some()
            || reviewed.is_some() != verdict.is_some()
            || reviewed.is_some() && submitted.is_none()
        {
            return Err(INVALID.into());
        }
        let mut info = serde_json::to_value(&m).map_err(|_| INVALID)?;
        let (phase, owner, next, publisher) = self
            .conn
            .query_row("select phase,owner,next_action,publisher from ref_work where task_id=?1 and revision=?2", params![n, rev], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, Option<String>>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?))
            })
            .optional()
            .map_err(e)?
            .unwrap_or_else(|| ("superseded".into(), None, None, None));
        let fields = json!({"ref":key,"published_at":published,"wake":if wake.is_some(){"stored"}else{"pending"},
            "phase":phase,"owner":owner,"next_action":next,"publisher":publisher,"revoked_at":revoked,"revoked_by":revoked_by,
            "message_id":wake,"conversation_received":"unknown","processing_started":"unknown","accepted":accepted.is_some(),"accepted_at":accepted,"submitted_at":submitted,
            "result_sha256":digest,"review":verdict,"reviewed_at":reviewed});
        info.as_object_mut().unwrap().extend(fields.as_object().unwrap().clone());
        Ok(Snapshot { spec: m, content, result, info })
    }

    fn publish(&self, t: &Task, rev: i64, actor: &Session, dir: &str, worker: &str, reviewer: &str, content: &str) -> Res<bool> {
        if !self.routers()?.contains(&(actor.group.clone(), actor.id.clone())) || worker == reviewer || worker == actor.id {
            return Err(DENIED.into());
        }
        let w = self.participant(worker, &t.group, dir)?;
        let r = self.participant(reviewer, &t.group, dir)?;
        let run = runtime::load(&actor.id);
        let conv = if run.conv.is_empty() { actor.conv.clone() } else { run.conv };
        if conv.trim().is_empty() || content.trim().is_empty() {
            return Err("missing source conversation or selection".into());
        }
        let spec = Manifest {
            task_id: t.n,
            revision: rev,
            project: t.group.clone(),
            root: dir.into(),
            source: actor.id.clone(),
            source_tool: actor.tool.clone(),
            source_conv: conv,
            source_created: actor.created,
            assignee: w.id,
            assignee_created: w.created,
            reviewer: r.id,
            reviewer_created: r.created,
            sha256: hash(content),
        };
        let manifest = serde_json::to_string(&spec).map_err(|_| INVALID)?;
        let key = hash(&manifest);
        let latest = self.latest_ref(t.n)?;
        if latest != 0 {
            let old = self.snapshot(t.n, latest, actor, dir)?;
            if old.info["publisher"] != actor.id {
                return Err(DENIED.into());
            }
            if rev == latest && old.info["ref"] == key {
                return Ok(false);
            }
            // Preserve replacement before acceptance and a fresh revision after approval.
            if !matches!(old.info["phase"].as_str(), Some("assigned" | "approved")) {
                old.require_next(&actor.id, "publish")?;
            }
        } else if !t.session.is_empty() || t.done != 0 {
            return Err("publish the first revision on a todo task".into());
        }
        if rev != latest + 1 {
            return Err(STALE.into());
        }
        self.assign_ticket(t.n, worker, &actor.id, &format!("#{}@{rev}", t.n))?;
        self.conn
            .execute(
                "insert into task_refs(task_id,revision,ref_id,manifest,content,assignee,published_at)
           values(?1,?2,?3,?4,?5,?6,?7)",
                params![t.n, rev, key, manifest, content, worker, paths::now() as i64],
            )
            .map_err(e)?;
        Ok(true)
    }

    /// Every authorization check is inside the same transaction as the corresponding mutation.
    pub(crate) fn reference(&self, id: &str, n: i64, rev: i64, action: Action<'_>) -> Res<Applied> {
        let mut changed = None;
        let mut wake = None;
        let info = self.edit(|| {
            let actor = self.get(id).map_err(|_| DENIED)?;
            let group = self.groups()?.into_iter().find(|g| g.path == actor.group && !g.path.is_empty()).ok_or(DENIED)?;
            let dir = root(&group.default_path)?;
            let actor = self.participant(id, &group.path, &dir)?;
            if !self.has_view("ref_projects")? {
                self.conn.execute_batch(TABLE).map_err(e)?;
                self.install_lifecycle()?;
            }
            if matches!(action, Action::Mine) {
                let mut stmt = self
                    .conn
                    .prepare("select task_id,revision from ref_work where owner=?1 and group_path=?2 order by task_id")
                    .map_err(e)?;
                let keys = stmt.query_map(params![id, actor.group], |r| Ok((r.get(0)?, r.get(1)?))).map_err(e)?;
                let mut list = vec![];
                for key in keys {
                    let (n, v) = key.map_err(e)?;
                    list.push(self.snapshot(n, v, &actor, &dir)?.info);
                }
                return Ok(Value::Array(list));
            }
            let t = self.task(n)?;
            if t.group != actor.group || rev < 1 {
                return Err(DENIED.into());
            }
            if let Action::Publish { worker, reviewer, content } = action {
                if self.publish(&t, rev, &actor, &dir, worker, reviewer, content)? {
                    changed = Some("task.ref.published");
                    wake = Some((actor.clone(), worker.to_owned()));
                }
                return Ok(self.snapshot(n, rev, &actor, &dir)?.info);
            }
            let mut snap = self.snapshot(n, rev, &actor, &dir)?;
            let expected = match action {
                Action::Get => {
                    snap.info["content"] = json!(snap.content);
                    snap.info["result"] = json!(snap.result);
                    return Ok(snap.info);
                }
                Action::Accept(sha) | Action::Revoke(sha) | Action::Submit(sha, _) | Action::Review(sha, _, _) => sha,
                _ => unreachable!(),
            };
            if rev != self.latest_ref(n)? || snap.spec.sha256 != expected {
                return Err(STALE.into());
            }
            if matches!(action, Action::Accept(_) | Action::Submit(..)) && (snap.spec.assignee != id || !snap.info["revoked_at"].is_null())
            {
                return Err(DENIED.into());
            }
            match action {
                Action::Revoke(_) => {
                    if snap.info["publisher"] != id || group.router != id {
                        return Err(DENIED.into());
                    }
                    if snap.info["revoked_by"] == id {
                        return Ok(snap.info);
                    }
                    if !matches!(snap.info["phase"].as_str(), Some("accepted" | "assigned" | "orphaned")) {
                        return Err(STALE.into());
                    }
                    self.conn
                        .execute(
                            "update task_refs set revoked_at=?3, revoked_by=?4 where task_id=?1 and revision=?2",
                            params![n, rev, paths::now() as i64, id],
                        )
                        .map_err(e)?;
                    changed = Some("task.ref.revoked");
                }
                Action::Accept(_) => {
                    if snap.info["accepted"] != true {
                        snap.require_next(id, "accept")?;
                    }
                    let first = self
                        .conn
                        .execute(
                            "update task_refs set accepted_at=?3 where task_id=?1 and revision=?2 and accepted_at is null",
                            params![n, rev, paths::now() as i64],
                        )
                        .map_err(e)?
                        == 1;
                    if first {
                        changed = Some("task.ref.accepted");
                    }
                    let mut info = self.snapshot(n, rev, &actor, &dir)?.info;
                    info["first_accept"] = json!(first);
                    return Ok(info);
                }
                Action::Submit(_, body) => {
                    if snap.info["accepted"] != true || body.trim().is_empty() {
                        return Err("accept before submitting a nonempty result".into());
                    }
                    if let Some(existing) = &snap.result {
                        if existing != body {
                            return Err(STALE.into());
                        }
                        return Ok(snap.info);
                    }
                    snap.require_next(id, "submit")?;
                    self.conn
                        .execute(
                            "update task_refs set submitted_at=?3,result=?4,result_sha256=?5 where task_id=?1 and revision=?2",
                            params![n, rev, paths::now() as i64, body, hash(body)],
                        )
                        .map_err(e)?;
                    changed = Some("task.ref.submitted");
                }
                Action::Review(_, digest, verdict) => {
                    if snap.spec.reviewer != id || !matches!(verdict, "pass" | "redo") {
                        return Err(DENIED.into());
                    }
                    if snap.info["result_sha256"] != digest {
                        return Err(STALE.into());
                    }
                    if !snap.info["review"].is_null() {
                        if snap.info["review"] != verdict {
                            return Err(STALE.into());
                        }
                        return Ok(snap.info);
                    }
                    snap.require_next(id, "review")?;
                    self.conn
                        .execute(
                            "update task_refs set reviewed_at=?3,verdict=?4 where task_id=?1 and revision=?2",
                            params![n, rev, paths::now() as i64, verdict],
                        )
                        .map_err(e)?;
                    changed = Some("task.ref.reviewed");
                }
                _ => unreachable!(),
            }
            let info = self.snapshot(n, rev, &actor, &dir)?.info;
            // Project the single authoritative lifecycle into the legacy ticket.
            if info["phase"] == "approved" {
                self.finish_ticket(n, &format!("#{n}@{rev}"))?;
            } else {
                let owner = info["owner"].as_str().ok_or(INVALID)?;
                self.participant(owner, &group.path, &dir)?;
                self.conn.execute("update tasks set session=?2 where n=?1", params![n, owner]).map_err(e)?;
            }
            Ok(info)
        })?;
        Ok(Applied { info, changed, wake })
    }

    pub(crate) fn record_wake(&self, n: i64, rev: i64, message: &str) -> Res<bool> {
        self.conn
            .execute(
                "update task_refs set wake_message=?3 where task_id=?1 and revision=?2 and wake_message is null",
                params![n, rev, message],
            )
            .map(|rows| rows == 1)
            .map_err(e)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn legacy() -> Store {
        let db = Store::memory();
        db.conn.execute_batch(TABLE).unwrap();
        db.conn
            .execute_batch(
                "
          insert into groups(path,router) values('p','source');
          insert into sessions(id,title,group_path,tool,dir,created_at)
            values ('source','s','p','fake','/',1),('worker','w','p','fake','/',1),('reviewer','r','p','fake','/',1);
          insert into tasks(n,group_path,title,session,created_at) values(1,'p','fixture','worker',1);
        ",
            )
            .unwrap();
        db
    }

    fn revision(db: &Store, rev: i64, phase: &str) {
        let accepted = (phase != "assigned").then_some(2);
        let submitted = matches!(phase, "submitted" | "redo" | "approved").then_some(3);
        let verdict = match phase {
            "redo" => Some("redo"),
            "approved" => Some("pass"),
            _ => None,
        };
        let manifest = json!({"project":"p","source":"source","source_created":1,"reviewer":"reviewer","assignee_created":1});
        db.conn
            .execute(
                "insert into task_refs(task_id,revision,ref_id,manifest,content,assignee,published_at,
            accepted_at,submitted_at,reviewed_at,verdict) values(1,?1,?2,?3,'body','worker',1,?4,?5,?6,?7)",
                params![rev, rev.to_string(), manifest.to_string(), accepted, submitted, verdict.map(|_| 4), verdict],
            )
            .unwrap();
        if phase == "revoked" {
            db.conn.execute("update task_refs set revoked_by='source',revoked_at=3 where revision=?1", [rev]).unwrap();
        }
    }

    #[test]
    fn v6_rebuilds_installed_guards_without_replaying_ticket_repair() {
        use super::super::{ADD_WATCH, NOTES, SCHEMA_V6, TASKS};
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        let old_work = WORK
            .replace(" and s.history_at=0", "")
            .replace(" and w.history_at=0", "")
            .replace("history_at,", "")
            .replace(" or new.history_at<>0", "");
        assert!(!old_work.contains("history_at"));
        conn.execute_batch(&format!(
            "{SCHEMA_V6} {NOTES} {TASKS} {ADD_WATCH}; {TABLE}
             alter table task_refs add column revoked_at integer;
             alter table task_refs add column revoked_by text;
             {old_work} {} {PROJECT_GUARD}
             pragma user_version=6;
             insert into groups(path,router) values('p','source');
             insert into sessions(id,title,group_path,tool,dir,created_at)
             values ('source','s','p','fake','/',1),('worker','w','p','fake','/',1),('reviewer','r','p','fake','/',1);
             insert into tasks(n,group_path,title,session,created_at,done_at,result) values(1,'p','fixture','worker',1,88,'keep');",
            include_str!("ref_history.sql")
        ))
        .unwrap();
        let db = Store { conn, viewer: crate::acl::Actor::Owner, disk: false, readonly: false, _snapshot_dir: None };
        revision(&db, 1, "submitted");
        let db = Store::at(db.conn).unwrap();
        let t = db.task(1).unwrap();
        assert_eq!((t.done, t.result.as_str(), t.session.as_str()), (88, "keep", "worker"));
        assert!(db.set_history("reviewer", 9).is_err());
        assert!(db.remove("reviewer").is_err());
        db.set_history("source", 9).unwrap();
        db.set_history("worker", 9).unwrap();
        assert!(db.participant("worker", "p", "/").is_err());
        revision(&db, 2, "assigned");
        let work: (String, String) = db.conn.query_row("select phase,publisher from ref_work", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(work, ("orphaned".into(), "reviewer".into()));
        db.set_history("worker", 0).unwrap();
        assert!(db.set_history("worker", 10).is_err());
        assert!(db.set_archived("worker", 10).is_err());
        assert!(db.group_drop("p").is_err());
    }

    #[test]
    fn lifecycle_only_latest_revision_assigns_one_next_action_until_approval() {
        // Exhaust the Cartesian product so even a stale, open historical row cannot create a second owner.
        let states = [
            ("assigned", Some("worker"), Some("accept")),
            ("accepted", Some("worker"), Some("submit")),
            ("submitted", Some("reviewer"), Some("review")),
            ("redo", Some("source"), Some("publish")),
            ("revoked", Some("source"), Some("publish")),
            ("approved", None, None),
        ];
        let db = legacy();
        db.upgrade_references().unwrap();
        for (old, ..) in states {
            for (new, owner, action) in states {
                db.conn.execute("delete from task_refs", []).unwrap();
                revision(&db, 1, old);
                revision(&db, 2, new);
                let mut stmt = db.conn.prepare("select revision,phase,owner,next_action from ref_work").unwrap();
                let rows = stmt
                    .query_map([], |r| {
                        Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?))
                    })
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap();
                assert_eq!(rows, vec![(2, new.to_owned(), owner.map(str::to_owned), action.map(str::to_owned))], "{old} -> {new}");
            }
        }
    }

    #[test]
    fn lifecycle_directory_repair_refuses_conflicting_valid_roots_and_invalid_manifests() {
        let db = legacy();
        db.upgrade_references().unwrap();
        let first = root("/").unwrap();
        let other = root(std::env::temp_dir().to_str().unwrap()).unwrap();
        assert_ne!(first, other);
        for (rev, dir) in [(1, &first), (2, &other)] {
            let manifest = json!({
                "task_id":1, "revision":rev, "project":"p", "root":dir,
                "source":"source", "source_created":1, "source_tool":"fake", "source_conv":"original",
                "assignee":"worker", "assignee_created":1, "reviewer":"reviewer", "reviewer_created":1,
                "sha256":hash("body")
            }).to_string();
            db.conn.execute(
                "insert into task_refs(task_id,revision,ref_id,manifest,content,assignee,published_at,
                 accepted_at,submitted_at,result,result_sha256,reviewed_at,verdict)
                 values(1,?1,?2,?3,'body','worker',1,2,3,'ok',?4,4,'pass')",
                params![rev, hash(&manifest), manifest, hash("ok")],
            ).unwrap();
            assert!(db.snapshot(1, rev, &db.get("reviewer").unwrap(), dir).is_ok());
        }
        for dir in [&first, &other] {
            assert!(db.operator_group_dir("p", dir).unwrap_err().contains("matching original"));
        }
        // Make both apparent roots match without updating the second manifest digest.
        db.conn.execute("update task_refs set manifest=json_set(manifest,'$.root',?1) where revision=2", [&first]).unwrap();
        assert_eq!(db.operator_group_dir("p", &first).unwrap_err(), INVALID);
        assert_eq!(db.groups().unwrap()[0].default_path, "");
    }

    #[test]
    fn lifecycle_upgrades_active_only_guards_and_allows_restoring_the_pinned_path() {
        let db = legacy();
        revision(&db, 1, "approved");
        db.upgrade_references().unwrap();
        // Reproduce the old schema where already completed projects could move.
        db.conn.execute_batch(
            "drop trigger ref_keep_project; drop trigger ref_keep_group; drop view ref_projects;
             create trigger ref_keep_project before update on groups when 0 begin select 1; end;
             create trigger ref_keep_group before delete on groups when 0 begin select 1; end;",
        ).unwrap();
        db.group_rename("p", "moved").unwrap();
        let db = Store::at(db.conn).unwrap();
        db.group_create("p", "").unwrap();
        assert!(db.group_rename("moved", "p").is_err());
        db.group_remove("p").unwrap();
        db.group_rename("moved", "p").unwrap();
        assert!(db.group_rename("p", "again").is_err());
        assert!(db.group_drop("p").is_err());
        assert!(db.group_set_dir("p", "/elsewhere").is_err());
        assert!(db.group_create("p", "/elsewhere").is_err());
        assert_eq!(db.task(1).unwrap().group, "p");
    }

    #[test]
    fn lifecycle_upgrades_legacy_work_before_any_cli_mutation() {
        for (phase, owner) in [("submitted", "reviewer"), ("redo", "source"), ("approved", "worker"), ("accepted", "source")] {
            let db = legacy();
            revision(&db, 1, phase);
            if phase == "accepted" {
                db.remove("worker").unwrap();
            } else {
                db.conn.execute_batch("update tasks set done_at=3, result='#1@1'").unwrap();
            }
            let db = Store::at(db.conn).unwrap();
            db.upgrade_references().unwrap();
            let t = db.task(1).unwrap();
            assert_eq!(t.done != 0, phase == "approved");
            assert_eq!(t.session, owner);
            if phase == "approved" {
                db.remove("reviewer").unwrap();
                continue;
            }
            if phase == "accepted" {
                let action: String = db.conn.query_row("select next_action from ref_work", [], |r| r.get(0)).unwrap();
                assert_eq!(action, "revoke");
            }
            assert!(db.remove(owner).is_err());
            assert!(db.set_archived(owner, 1).is_err());
            assert!(db.set_group(owner, "other").is_err());
            assert!(db.group_remove("p").is_err());
            assert!(db.group_drop("p").is_err());
            assert!(db.group_create("p", "/other").is_err());
        }
    }
}
