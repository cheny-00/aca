//! History transitions share the same lifecycle lock as start, stop and adoption.
use super::*;
use backend::Kind;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryMode {
    Manual,
    Auto { min_stopped_secs: u64 },
}

#[derive(Debug, PartialEq, Eq)]
pub enum ToHistoryOutcome {
    Moved { id: String, history_at: u64, token: String, was_running: bool },
    Skipped,
}

fn not_in_history(id: &str) -> String {
    tr!("{id} 不在历史中", "{id} is not in history")
}

fn exclusive(id: &str, panes: &[Pane]) -> Res<Option<Pane>> {
    let mut mine = panes.iter().filter(|p| p.id == id);
    let Some(p) = mine.next() else { return Ok(None) };
    if !p.agent
        || p.pane.is_empty()
        || p.sid.is_empty()
        || mine.next().is_some()
        || p.win_panes != 1
        || panes.iter().filter(|other| other.sid == p.sid || other.pane == p.pane).count() != 1
    {
        return Err(tr!("{id} 有其他窗格或无法确认独占,请先检查", "can't close {id} exclusively, check its other windows or panes"));
    }
    Ok(Some(p.clone()))
}

fn exclusive_tern(id: &str, mark: &runtime::BackendState, panes: &[Pane]) -> Res<Option<Pane>> {
    let mut mine = panes.iter().filter(|p| p.id == id);
    let Some(p) = mine.next() else { return Ok(None) };
    let adopted = mark.agent_pid.is_some();
    let bad_tab = if adopted {
        p.win_panes != 1 || panes.iter().filter(|other| other.sid == p.sid || other.pane == p.pane).count() != 1
    } else {
        // An aca-opened Tern tab belongs to this session as a whole (including split shells and viewer blocks);
        // only refuse if another aca session also lives in the same tab or the same block is double-claimed.
        panes.iter().any(|other| other.sid == p.sid && !other.id.is_empty() && other.id != id)
            || panes.iter().filter(|other| other.pane == p.pane).count() != 1
    };
    if !p.agent || p.pane.is_empty() || p.sid.is_empty() || mine.next().is_some() || bad_tab {
        return Err(tr!("{id} 有其他窗格或无法确认独占,请先检查", "can't close {id} exclusively, check its other windows or panes"));
    }
    Ok(Some(p.clone()))
}

/// History may have to retire a dead tmux placeholder as well as a native
/// block. Preserve its stricter exclusivity and adopted-shell rules.
fn panes(id: &str, run: &Run) -> Res<Vec<(Kind, Pane)>> {
    let view = location::View::default();
    let current = backend::current_kind();
    let slot = view.resolve(id, location::preferred(run, current), run)?;
    let mut resources = vec![];
    if let Some(p) = exclusive(id, view.tmux()?)? {
        resources.push((Kind::Tmux, p));
    }
    if let Some(m) = &run.backend {
        let kind = Kind::parse(&m.kind).ok_or_else(|| location_conflict(id))?;
        if kind == Kind::Tmux {
            if m.server.is_some() && m.server != backend::of(kind).server() {
                return Err(location_conflict(id));
            }
        } else if let (_, Some(p)) = slot.on(kind) {
            if kind == Kind::Tern {
                let (panes, block) = view.tern_resource(id, &p.pane)?;
                exclusive_tern(id, m, panes)?;
                if block.exited.is_none() && (p.dead || m.agent_pid.is_some() && backend::tern::block_pids(&p.pane)?.0 != Some(p.pid)) {
                    return Err(tr!(
                        "{id} 的 Tern 宿主仍在运行,请先关闭该格子",
                        "the Tern host for {id} is still running, close its block first"
                    ));
                }
            }
            resources.push((kind, p));
        }
        if [m.runner_pid, m.agent_pid].into_iter().flatten().any(|pid| {
            pid <= i32::MAX as u32
                && proc::alive(pid)
                && !resources.iter().any(|(k, p)| *k == kind && m.pane == p.pane && !p.dead && p.pid == pid)
        }) {
            return Err(location_conflict(id));
        }
    }
    Ok(resources)
}

/// Recheck a legacy placeholder under the lifecycle lock before starting its clock.
pub fn observe_stopped(store: &Store, id: &str, now: u64) -> Res<u64> {
    let (_guard, s) = lock_registered(store, id)?;
    if s.id != id || s.archived != 0 || s.history != 0 {
        return Ok(0);
    }
    let run = runtime::try_load(id)?;
    if run.stopped_at != 0 || panes(id, &run)?.iter().any(|(_, p)| !p.dead) {
        return Ok(run.stopped_at);
    }
    Ok(runtime::ensure_stopped_at(id, now))
}

fn old_enough(s: &Session, r: &Run, now: u64, min_stopped_secs: u64) -> bool {
    let newest = s.created.max(r.ts).max(r.hook_at()).max(r.stopped_at).max(r.restored).max(r.started);
    r.stopped_at != 0
        && r.stopped_at >= r.started.max(r.restored)
        && r.stopped_at <= now
        && paths::clock_sane(now, newest)
        && now.saturating_sub(r.stopped_at) >= min_stopped_secs
}

fn protected(store: &Store, s: &Session, r: &Run) -> Res<bool> {
    if r.has_unread()
        || crate::marks::pinned_or_noted(&s.id)
        || !r.is_migrated() && crate::marks::read_legacy_mark(&s.id)? == Some(crate::marks::Mark::Unread)
        || crate::inbox::pending_deliverable(store, s)?.iter().any(|m| m.wake)
    {
        return Ok(true);
    }
    has_live_children(store, s)
}

pub(super) fn has_live_children(store: &Store, s: &Session) -> Res<bool> {
    // A hidden worker must protect its parent without revealing its identity to the viewer.
    for child in store.raw_sessions(false)?.into_iter().filter(|child| child.parent == s.id) {
        if panes(&child.id, &runtime::try_load(&child.id)?)?.iter().any(|(_, p)| !p.dead) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn release(store: &Store, s: &Session, mode: HistoryMode, resources: Vec<(Kind, Pane)>) -> Res<(bool, Option<runtime::BackendState>)> {
    let manual = mode == HistoryMode::Manual;
    let mut stopped = false;
    for (kind, p) in resources {
        if !p.dead {
            if !manual {
                return Err(location_conflict(&s.id));
            }
            let fresh = panes(&s.id, &runtime::try_load(&s.id)?)?;
            if !fresh
                .iter()
                .any(|(k, current)| *k == kind && current.pane == p.pane && current.sid == p.sid && !current.dead && current.pid == p.pid)
            {
                return Err(location_conflict(&s.id));
            }
            store.may_detach(&s.id)?;
            halt_confirmed(kind, &p)?;
            stopped = true;
        }
        // Some backends remove the pane on exit. Never close a replacement or a still-running host.
        let fresh = panes(&s.id, &runtime::try_load(&s.id)?)?;
        let Some((_, dead)) = fresh.iter().find(|(k, _)| *k == kind) else {
            if backend::of(kind).owns_whole_tab() {
                backend::of(kind).release_session_pane(&s.id, &p.sid, &p.pane)?;
            }
            continue;
        };
        if !dead.dead || dead.pane != p.pane || dead.sid != p.sid || !manual && dead.seen.attached > 0 {
            return Err(location_conflict(&s.id));
        }
        match kind {
            Kind::Tmux => backend::tmux::close_dead(&p.pane)?,
            _ => backend::of(kind).release_session_pane(&s.id, &p.sid, &p.pane)?,
        }
    }
    let observed = runtime::try_load(&s.id)?;
    if !panes(&s.id, &observed)?.is_empty() {
        return Err(tr!("{} 的窗格未释放", "panes for {} have not been released", s.id));
    }
    if stopped {
        try_sync_conv(store, s)?;
    }
    Ok((stopped, observed.backend))
}

pub fn to_history(store: &Store, cfg: &Config, key: &str, mode: HistoryMode) -> Res<ToHistoryOutcome> {
    use ToHistoryOutcome::Skipped;
    let (_guard, s, _) = lock_session(store, cfg, key)?;
    let manual = mode == HistoryMode::Manual;
    if s.history != 0 || s.archived != 0 {
        return if manual { Err(tr!("{} 已在历史中或已归档", "{} is already in history or archived", s.id)) } else { Ok(Skipped) };
    }
    if let Err(e) = store.may_detach(&s.id) {
        return if manual { Err(e) } else { Ok(Skipped) };
    }
    let run = match runtime::try_load(&s.id) {
        Err(_) if !manual => return Ok(Skipped),
        run => run?,
    };
    if let HistoryMode::Auto { min_stopped_secs } = mode
        && (!old_enough(&s, &run, paths::now(), min_stopped_secs) || protected(store, &s, &run).unwrap_or(true))
    {
        return Ok(Skipped);
    }
    let resources = match panes(&s.id, &run) {
        Ok(panes) => panes,
        Err(_) if !manual => return Ok(Skipped),
        Err(e) => return Err(e),
    };
    if !manual && resources.iter().any(|(_, p)| !p.dead || p.seen.attached != 0) {
        return Ok(Skipped);
    }
    try_sync_conv(store, &s)?;
    let (stopped, observed) = match release(store, &s, mode, resources) {
        Ok(result) => result,
        Err(_) if !manual => return Ok(Skipped),
        Err(e) => return Err(e),
    };
    revoke_mount(&s.id)?;
    disconnect_legacy(&s.id);
    let now = paths::now();
    let token = format!("{}-{}", paths::now_ms(), paths::short_id());
    let committed = store.edit(|| {
        let (_, _, moved) = runtime::try_update_with(&s.id, |r| {
            // A native runner can claim a block before taking the lifecycle lock for relaunch.
            if r.backend != observed {
                return if manual { Err(location_conflict(&s.id)) } else { Ok(false) };
            }
            if let HistoryMode::Auto { min_stopped_secs } = mode
                && (run.run_gen != r.run_gen || !old_enough(&s, r, now, min_stopped_secs) || r.has_unread())
            {
                return Ok(false);
            }
            store.set_history(&s.id, now)?;
            if stopped || r.stopped_at == 0 {
                r.stopped_at = now;
            }
            if stopped {
                r.idle_stopped = 0;
            }
            r.status = "ended".into();
            r.backend = None;
            r.history_token.clone_from(&token);
            Ok(true)
        })?;
        Ok(moved)
    })?;
    if !committed {
        return Ok(Skipped);
    }
    event::emit("session.historied", &s.id, json!({ "history_at": now }));
    Ok(ToHistoryOutcome::Moved { id: s.id, history_at: now, token, was_running: stopped })
}

pub fn from_history(store: &Store, key: &str, expected_token: Option<&str>) -> Res<()> {
    from_history_as(store, key, expected_token, &Naming::Refuse).map_err(|e| e.said(&format!("aca history restore {key}")))
}

/// [`from_history`], under the name `naming` gives
pub fn from_history_as(store: &Store, key: &str, expected_token: Option<&str>, naming: &Naming) -> Result<(), Refused> {
    let (_guard, s) = lock_registered(store, key)?;
    if s.history == 0 || s.archived != 0 {
        return Err(not_in_history(&s.id).into());
    }
    let named = edit_named(store, || {
        let named = name_in(store, &s.id, naming)?;
        runtime::try_update_with(&s.id, |r| {
            if expected_token.is_some_and(|token| token != r.history_token) {
                return Err(t!("历史记录已改变,无法撤回", "history entry has changed, can't undo").into());
            }
            store.set_history(&s.id, 0)?;
            if let Some(n) = &named {
                n.apply(r);
            }
            let now = paths::now();
            r.stopped_at = now;
            r.restored = now;
            r.history_token.clear();
            Ok(())
        })?;
        Ok(named)
    })?;
    if let Some(n) = named {
        event::emit("session.renamed", &s.id, json!({ "title": n.title, "tmux": "" }));
    }
    event::emit("session.restored", &s.id, json!({}));
    Ok(())
}

pub fn drop_history(store: &Store, cfg: &Config, key: &str) -> Res<(String, Option<String>)> {
    let (_guard, s, _) = lock_session(store, cfg, key)?;
    if key != s.id || s.history == 0 || s.archived != 0 {
        return Err(not_in_history(key));
    }
    store.may_detach(key)?;
    let run = runtime::try_load(key)?;
    if !panes(key, &run)?.is_empty() || runtime::try_load(key)?.backend != run.backend {
        return Err(tr!("{key} 仍有运行实例或窗格", "{key} still has a running instance or pane"));
    }
    remove_resolved(store, s)
}

#[cfg(test)]
mod tests;
