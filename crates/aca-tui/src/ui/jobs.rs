//! Running what a key asked for in the background and taking it back: jobs and their results, rows that vanish until the job
//! lands, and ctrl-z.

use super::*;

/// A row confirmed with d and hidden ahead of time (removing a group: everything in it is hidden)
#[derive(Debug)]
pub(super) struct Vanish {
    pub(super) job: Job,
    /// Removal finished, hidden until this time; None = still removing
    pub(super) until: Option<Instant>,
}

impl Vanish {
    /// A session is hidden along with its windows; closing a single pane hides just that pane (by pane id: the session name is the whole
    /// session's). Not hidden when it's the session's first pane being closed: windows can't lose their head; after a refresh, the pane
    /// that becomes the head moves up onto the session's row
    fn hides(&self, s: &Session) -> bool {
        hides(&self.job, s)
    }
}

fn hides(job: &Job, s: &Session) -> bool {
    match job {
        Job::Remove { pane: Some(p), .. } => s.sub.is_some() && s.pane == *p,
        Job::ToHistory { t, .. } | Job::Remove { t, pane: None } => s.family() == t.name,
        Job::AutoHistory { ts, .. } => ts.iter().any(|t| s.family() == t.name),
        Job::Group(a) => a.covers(&s.profile, &s.group),
        Job::Many(jobs) => jobs.iter().any(|j| hides(j, s)),
        _ => false,
    }
}

/// What a job on this session needs (a registered session's key is its id)
pub(super) fn target_of(s: &Session) -> Target {
    Target { name: s.name.clone(), title: s.title.clone(), profile: s.profile.clone(), id: s.deck_id.clone() }
}

/// The step of a done job that can be undone (moving sessions to History is recorded separately, see `job_done`). locked: whether
/// the title lock was on before the rename
fn undo_of(job: &Job, locked: bool, out: &Outcome) -> Option<Undo> {
    if let Job::Parent { t, notify, from_parent, from_notify, .. } = job {
        return match out {
            Outcome::Done(_) => Some(Undo::Parent {
                t: t.clone(),
                from_parent: from_parent.clone(),
                from_notify: notify.is_some().then(|| from_notify.clone()),
            }),
            Outcome::Partly(_) => Some(Undo::Parent {
                t: t.clone(),
                from_parent: from_parent.clone(),
                from_notify: None,
            }),
            _ => None,
        };
    }
    let Outcome::Done(msg) = out else { return None };
    match job {
        // A closed pane / plain tmux session: can't be undone, but still recorded as a step (see undo.rs)
        Job::Remove { t, .. } => Some(Undo::Gone { title: t.title.clone() }),
        Job::Stop { t } => Some(Undo::Stop { t: t.clone() }),
        Job::Park { t, p } => Some(Undo::Park { t: t.clone(), p: p.clone() }),
        Job::Move { t, from, groups, .. } => Some(Undo::Move { t: t.clone(), from: from.clone(), groups: groups.clone() }),
        Job::Rename { t, .. } => Some(Undo::Rename { t: t.clone(), from: t.title.clone(), unlock: !locked }),
        Job::Mcp { t, dir, on, off } => Some(Undo::Mcp { t: t.clone(), dir: dir.clone(), on: off.clone(), off: on.clone() }),
        Job::GroupMounts { group, before, after } => {
            Some(Undo::GroupMounts { group: group.clone(), before: before.clone(), after: after.clone() })
        }
        // An idempotent switch returns no change message and must not undo somebody else's edit.
        Job::SessionMcpOff { session, server, off } if !msg.is_empty() => {
            Some(Undo::SessionMcpOff { session: session.clone(), server: server.clone(), was_off: !off })
        }
        Job::Group(a) => a.undo().map(Undo::Group),
        _ => None,
    }
}

/// Depth of `id` in `parents` (0 = standalone), bounded at 32 steps so pre-existing dirty cycles terminate.
fn restored_depth(id: &str, parents: &HashMap<String, String>) -> usize {
    let mut depth = 0usize;
    let mut cur = id;
    while depth < 32 {
        match parents.get(cur).map(String::as_str) {
            Some(p) if !p.is_empty() => {
                depth += 1;
                cur = p;
            }
            _ => break,
        }
    }
    depth
}

fn is_parent_undo(u: &Undo) -> bool {
    match u {
        Undo::Parent { .. } => true,
        Undo::Many(us) => !us.is_empty() && us.iter().all(|x| matches!(x, Undo::Parent { .. })),
        _ => false,
    }
}

/// Jobs that remove things: hide from the list first, without waiting for the background removal; several can be removed together (see
/// `Vanish`)
fn deleting(job: &Job) -> bool {
    match job {
        Job::ToHistory { .. } | Job::AutoHistory { .. } | Job::Remove { .. } | Job::Group(groups::Act::Delete { .. }) => true,
        Job::Many(jobs) => !jobs.is_empty() && jobs.iter().all(deleting),
        _ => false,
    }
}

impl App {
    /// Work the run loop should put in the background; also record "busy" and whether the highlight should follow the restart.
    /// Deletes don't record "busy" (`vanish` tracks them)
    pub fn take_job(&mut self) -> Option<Job> {
        if self.job.is_none()
            && self.doing().is_none()
            && !self.reorder_writing
            && let Some(job) = self.reorders.front().cloned()
        {
            self.reorder_writing = true;
            self.job = Some(job);
        }
        let job = self.job.take()?;
        // Earlier messages give way to the "…ing…" status; ⇧↑ ⇧↓ writes don't count
        // (each write while pressing repeatedly would wipe other messages)
        if !matches!(job, Job::Order { .. } | Job::GroupOrder { .. }) {
            self.msg = None;
        }
        if !deleting(&job) {
            self.busy = Some(job.doing());
            self.follow = job.target().is_some_and(|t| self.selected.as_deref() == Some(t.name.as_str()));
        }
        Some(job)
    }

    /// The "…ing…" status in the bottom bar, also what other operations wait for: other work, or deletes still running (can be several)
    pub(super) fn doing(&self) -> Option<String> {
        if let Some(b) = &self.busy {
            return Some(b.clone());
        }
        let live: Vec<&Job> = self.vanish.iter().filter(|v| v.until.is_none()).map(|v| &v.job).collect();
        // A batch deleted together counts by sessions
        let n: usize = live.iter().map(|j| if let Job::Many(v) = j { v.len() } else { 1 }).sum();
        match live[..] {
            [] => None,
            [j] => Some(j.doing()),
            _ if live.iter().all(|j| matches!(j, Job::Remove { pane: Some(_), .. })) => Some(tr!("正在关闭 {n} 个…", "closing {n}…")),
            _ => Some(tr!("正在删除 {n} 个…", "deleting {n}…")),
        }
    }

    /// Remove from all what d deleted (still deleting, just deleted); child sessions hanging under it are counted as after the
    /// delete (deleting a parent doesn't take the child sessions with it)
    pub(super) fn drop_vanished(&mut self) {
        let now = Instant::now();
        self.vanish.retain(|v| v.until.is_none_or(|u| now < u));
        if self.vanish.is_empty() {
            return;
        }
        let vanish = &self.vanish;
        self.all.retain(|s| !vanish.iter().any(|v| v.hides(s)));
        let heads: Vec<&str> = vanish
            .iter()
            .flat_map(|v| match &v.job {
                Job::Many(jobs) => jobs.iter().collect(),
                j => vec![j],
            })
            .filter_map(|j| match j {
                Job::ToHistory { t, .. } | Job::Remove { t, pane: None } => Some(t.name.as_str()),
                _ => None,
            })
            .collect();
        for s in &mut self.all {
            if s.up.parent().is_some_and(|p| heads.contains(&p)) {
                s.up = Up::Gone;
            }
        }
    }

    /// Background work done. fresh is the sessions reread afterwards: a restart
    /// changes the tmux session name, so pins, highlight and seen records follow
    pub fn job_done(&mut self, job: &Job, out: Outcome, fresh: Vec<Session>) {
        if deleting(job) {
            if let Some(i) = self.vanish.iter().position(|v| v.until.is_none() && v.job == *job) {
                let mut v = self.vanish.remove(i);
                v.until = Some(Instant::now() + GONE_LINGER);
                match &out {
                    // A partial batch must immediately reveal failed or skipped rows.
                    Outcome::Historied { moved, .. } if !moved.is_empty() => {
                        v.job = Job::Many(moved.iter().map(|(t, ..)| Batch::Remove.job(t.clone())).collect());
                        self.vanish.push(v);
                    }
                    Outcome::Done(_) | Outcome::GroupDeleted { .. } => self.vanish.push(v),
                    _ => {}
                }
            }
        } else {
            self.busy = None;
        }
        if let Job::Order { .. } | Job::GroupOrder { .. } = job {
            self.reorder_writing = false;
            self.reorders.pop_front();
            // Write failed, the queued ones after it don't count either, the list goes back to the registry's order
            if matches!(out, Outcome::Failed(_)) {
                self.reorders.clear();
            }
        }
        let follow = std::mem::take(&mut self.follow);
        if let (Job::Group(groups::Act::Edit { group, to, .. }), Outcome::Done(_)) = (job, &out)
            && group != to
        {
            self.group_renamed(group, to);
        }
        if let Some((_, u, msg)) = self.reverting.take_if(|(j, ..)| j == job) {
            return self.reverted(job, u, msg, out, fresh);
        }
        let locked = self
            .all
            .iter()
            .find(|s| s.sub.is_none() && job.target().is_some_and(|t| s.deck_id == t.id && s.profile == t.profile))
            .is_none_or(|s| s.locked);
        let mut out = match out {
            Outcome::Historied { msg, moved } => {
                if !moved.is_empty() {
                    self.remember(Undo::ToHistory { entries: moved });
                }
                Outcome::Done(msg)
            }
            Outcome::GroupDeleted { msg, mut snapshot } => {
                let profile = crate::data::REGISTERED;
                snapshot.spaces =
                    snapshot.groups.iter().map(|g| ((profile.into(), g.path.clone()), self.spaces.group_of(profile, &g.path))).collect();
                let _ = self.spaces.forget_groups(&|p, g| p == profile && snapshot.groups.iter().any(|x| x.path == g));
                self.remember(Undo::GroupDelete(snapshot));
                Outcome::Done(msg)
            }
            other => other,
        };
        if let Some(u) = undo_of(job, locked, &out) {
            self.remember(u);
        }
        // Successful operations in a batch are undone together.
        if let (Job::Many(jobs), Outcome::Many(outs)) = (job, &out) {
            let done = || jobs.iter().zip(outs).filter(|(_, o)| matches!(o, Outcome::Done(_))).map(|(j, _)| j);
            let us: Vec<Undo> = jobs.iter().zip(outs).filter_map(|(j, o)| undo_of(j, true, o)).collect();
            if matches!(jobs.first(), Some(Job::SessionMcpOff { .. })) {
                // Native file edits and session switches always have independent undo steps.
                for u in us {
                    self.remember(u);
                }
            } else if !us.is_empty() {
                self.remember(Undo::Many(us));
            }
            for j in done() {
                if let Job::Restart { t, .. } = j {
                    let follow = self.selected.as_deref() == Some(t.name.as_str());
                    self.restarted(t, &fresh, follow);
                }
            }
        }
        if let (Job::Restart { t, .. } | Job::Rehome { t, .. }, Outcome::Done(_)) = (job, &out) {
            self.restarted(t, &fresh, follow);
        }
        // Adopted: the row's key changed from the tmux session name to the registered id, pins follow
        if let (Job::Adopt { t, .. }, Outcome::Made { id, .. }) = (job, &out) {
            let _ = self.pins.rename(&t.name, id);
        }
        if let (Job::Answer { t, .. }, Outcome::Done(_)) = (job, &out) {
            self.visit(&t.id);
        }
        if let (Job::Send { key, .. }, Outcome::Done(_)) = (job, &out) {
            self.visit(key);
            self.note_filled(key);
        }
        if let Job::Handoff { from, .. } = job {
            from.finish(&mut self.notes, &mut out);
        }
        if matches!(out, Outcome::Done(_))
            && let Job::Start { id, .. } | Job::StartMain { id, .. } | Job::PutBack { id, .. } | Job::DropHistory { id, .. } = job
        {
            self.history.removed(id);
            self.vanish.retain(|v| !fresh.iter().any(|s| s.deck_id == *id && v.hides(s)));
            self.refresh = true;
        }
        if let (Job::Many(jobs), Outcome::Many(outs)) = (job, &out) {
            for (j, o) in jobs.iter().zip(outs) {
                if matches!(o, Outcome::Done(_))
                    && let Job::Start { id, .. } | Job::StartMain { id, .. } | Job::PutBack { id, .. } | Job::DropHistory { id, .. } = j
                {
                    self.history.removed(id);
                    self.vanish.retain(|v| !fresh.iter().any(|s| s.deck_id == *id && v.hides(s)));
                    self.refresh = true;
                }
            }
        }
        let stay = std::mem::take(&mut self.recall.stay);
        if let (Job::Rehome { t, .. }, Outcome::Done(_)) = (job, &out) {
            self.history.removed(&t.id);
            self.refresh = true;
        }
        self.set_sessions(fresh);
        if !stay
            && let (Job::Start { id, .. } | Job::StartMain { id, .. }, Outcome::Done(_)) = (job, &out)
            && self.select_session_by_id(id) == NavigateResult::Applied
            && let Some(i) = self.all.iter().position(|s| s.sub.is_none() && s.deck_id == *id && !starts(s))
        {
            self.go(i);
        }
        // A group made with ^N is still empty: the highlight goes to its heading
        // (even while the new session box is open, so Esc lands here)
        if let (Job::Group(groups::Act::Create { group }), Outcome::Done(_)) = (job, &out)
            && let Some(p) = self.head_pos(group).filter(|&p| self.all[self.view[p]].blank)
        {
            self.select_head(p);
        }
        self.reload_overlays();
        self.reload_settings();
        match out {
            Outcome::Done(m) | Outcome::Partly(m) | Outcome::Failed(m) if !m.is_empty() => self.flash(&m),
            Outcome::Done(_) | Outcome::Partly(_) | Outcome::Failed(_) => {}
            Outcome::Historied { .. } | Outcome::GroupDeleted { .. } => unreachable!(),
            Outcome::Many(outs) => {
                if let Job::Many(jobs) = job {
                    self.flash(&ops::many_msg(jobs, &outs));
                }
            }
            Outcome::Made { msg, id } | Outcome::Handed { msg, id, .. } => self.made(&id, &msg),
        }
    }

    /// After a restart / account switch the tmux session name changed: pins follow, and the highlight too with follow
    fn restarted(&mut self, t: &Target, fresh: &[Session], follow: bool) {
        let new = fresh.iter().find(|s| s.deck_id == t.id && s.profile == t.profile).map(|s| s.name.clone());
        if let Some(new) = new.filter(|n| *n != t.name) {
            let _ = self.pins.rename(&t.name, &new);
            if follow {
                self.selected = Some(new);
            }
        }
    }

    /// A new session forked / handed off: lands in the current workspace and gets the highlight (if filtered out by the current
    /// scope / filter, the highlight stays put)
    fn made(&mut self, id: &str, msg: &str) {
        self.adopt(id);
        self.apply_pins();
        self.rebuild();
        let name = self.all.iter().find(|s| !id.is_empty() && s.deck_id == id && s.sub.is_none()).map(|s| s.name.clone());
        if let Some(p) = name.and_then(|n| self.view.iter().position(|&i| self.all[i].name == n)) {
            self.select(Some(p));
            // The highlight is on a session: a group showing its notes page turns to its sessions
            self.show_sessions();
        }
        self.flash(msg);
    }

    /// Record a step ^Z can undo
    pub(super) fn remember(&mut self, u: Undo) {
        undo::push(&mut self.undo, u);
    }

    /// The session undo looks for: the one still listed (its tmux name may have changed with a restart). If gone, say so, return None
    fn still_here(&mut self, t: &Target) -> Option<(Target, &Session)> {
        if self.here(t).is_none() {
            self.flash(&tr!("「{}」已不存在", "“{}” is gone", clip(&t.title, 16).trim_end()));
            return None;
        }
        self.here(t)
    }

    /// Like `still_here`, but says nothing if gone (one missing among several undone together is no big deal)
    fn here(&self, t: &Target) -> Option<(Target, &Session)> {
        let s = self.all.iter().find(|s| s.sub.is_none() && s.deck_id == t.id && s.profile == t.profile)?;
        Some((Target { name: s.name.clone(), title: s.title.clone(), ..t.clone() }, s))
    }

    /// Find a session's current tmux name by key (`notes::key`) (a restart changes it); if not found, use the recorded one
    fn name_now(&self, key: &str, name: String) -> String {
        self.all.iter().find(|s| s.sub.is_none() && notes::key(s) == key).map_or(name, |s| s.name.clone())
    }

    /// Restores one `Undo::Read` step, leaving UI state untouched on failure.
    fn undo_read(&mut self, item: &Undo, keep: &dyn Fn(&str) -> bool) -> Result<String, String> {
        let Undo::Read { key, name, deck_id, mark, state, core, .. } = item else {
            return Ok(String::new());
        };
        if let Some(prev) = *core {
            let after = aca_core::marks::restore_manual(deck_id, prev)?;
            self.reads.note_migrated(deck_id, &after);
            let next = if after.has_unread() { State::Unread } else { State::Idle };
            let fallback = self.name_now(key, name.clone());
            let idx = self
                .all
                .iter()
                .position(|s| s.sub.is_none() && s.deck_id == *deck_id)
                .or_else(|| self.all.iter().position(|s| s.sub.is_none() && s.name == fallback));
            if let Some(i) = idx {
                let s = &mut self.all[i];
                if matches!(s.state, State::Idle | State::Unread) {
                    s.state = next;
                }
                return Ok(s.name.clone());
            }
            return Ok(fallback);
        }
        let name = self.name_now(key, name.clone());
        self.reads.put(key, *mark, keep).map_err(|e| e.to_string())?;
        // The list's state has the read records laid over it, recomputing would lose the original: put it back directly,
        // the next refresh computes from the new records
        if let Some(s) = self.all.iter_mut().find(|s| s.name == name) {
            s.state = *state;
        }
        Ok(name)
    }

    /// ^Z: undo the last step (see undo.rs)
    pub(super) fn undo_last(&mut self) {
        if let Some(b) = self.doing() {
            return self.flash(&tr!("请稍候:{b}", "still busy: {b}"));
        }
        let Some(u) = self.undo.pop() else { return self.flash(t!("没有可撤销的操作", "nothing to undo")) };
        let keep = self.keep_marks();
        let short = |t: &str| clip(t, 16).trim_end().to_string();
        match u.clone() {
            Undo::Gone { title } => self.flash(&tr!("「{}」无法撤销", "“{}” can't be undone", short(&title))),
            Undo::Pin { key, name, title, rank } => {
                let name = self.name_now(&key, name);
                let m = match self.pins.put(&name, rank) {
                    Ok(()) => tr!(
                        "已撤销{}「{}」",
                        "undid {} “{}”",
                        if rank.is_some() { t!("取消置顶", "unpin") } else { t!("置顶", "pin") },
                        short(&title)
                    ),
                    Err(e) => tr!("保存失败:{e}", "not saved: {e}"),
                };
                self.selected = Some(name);
                self.flash(&m);
                self.apply_pins();
                self.rebuild();
            }
            Undo::Read { title, what, .. } => {
                let m = match self.undo_read(&u, &keep) {
                    Ok(name) => {
                        self.selected = Some(name);
                        tr!("已撤销标为{what}「{}」", "undid marking “{}” {what}", short(&title))
                    }
                    Err(e) => {
                        self.undo.push(u);
                        tr!("保存失败:{e}", "not saved: {e}")
                    }
                };
                self.flash(&m);
                self.rebuild();
            }
            Undo::Space { what, sessions, groups } => {
                let m = match self.spaces.assign(&sessions, &groups, &keep) {
                    Ok(()) => tr!("已撤销 {what}", "undid {what}"),
                    Err(e) => tr!("保存失败:{e}", "not saved: {e}"),
                };
                self.flash(&m);
                self.apply_pins();
                self.rebuild();
            }
            Undo::Note { key, title, text } => {
                let m = match (self.put_note(&key, &text), notes::note_of(&key)) {
                    // One in a notebook: rewritten, deleted or just written; the notes page's cursor goes to it
                    (Ok(()), Some(id)) => {
                        self.note_at = Some(id.to_string());
                        tr!("已撤销 · 笔记「{}」", "undid · note “{}”", short(&title))
                    }
                    (Ok(()), None) => tr!("已撤销修改便签「{}」", "undid the draft change on “{}”", short(&title)),
                    (Err(e), _) => tr!("保存失败:{e}", "not saved: {e}"),
                };
                self.flash(&m);
                self.apply_pins();
            }
            Undo::NoteDelete { id, name, group } => match self.book.unbin(&id) {
                Ok(()) => {
                    if self.group.as_deref() == Some(&group) {
                        self.note_at = Some(id);
                    }
                    self.apply_pins();
                    self.flash(&tr!("已恢复笔记「{}」", "restored note “{}”", short(&name)));
                }
                Err(e) => {
                    self.undo.push(u);
                    self.flash(&tr!("恢复失败:{e}", "restore failed: {e}"));
                }
            },
            Undo::ToHistory { entries } => self.revert(Job::FromHistory { entries }, u, None),
            Undo::GroupDelete(snapshot) => self.revert(Job::GroupRestore(snapshot), u, None),
            Undo::Park { t, p } => {
                if !self.all.iter().any(|s| s.pane == p.id && s.state == State::Dead) {
                    return self.flash(&tr!("「{}」已不是停止状态", "“{}” isn't stopped any more", short(&p.label)));
                }
                let m = tr!("已撤销停止:「{}」已在原位置重新启动", "undid the stop: “{}” started again in place", short(&p.label));
                self.revert(Job::Respawn { t, p }, u, Some(m));
            }
            Undo::Stop { t } => {
                let Some((t, s)) = self.still_here(&t) else { return };
                if !s.state.gone() && s.state != State::Dead {
                    return self.flash(&tr!("「{}」已在运行", "“{}” is already running", short(&t.title)));
                }
                self.revert(Job::Revive { t }, u, None);
            }
            Undo::Move { t, from, groups } => {
                let Some((t, s)) = self.still_here(&t) else { return };
                let now = s.group.clone();
                if now.eq_ignore_ascii_case(&from) {
                    return self.flash(&tr!("已在 {from} 中", "already in {from}"));
                }
                let m = tr!("已撤销移动分组:「{}」回到 {from}", "undid the move: “{}” is back in {from}", short(&t.title));
                self.stay_on_move(&t.name, &from);
                self.revert(Job::Move { t, from: now, to: from, groups, home: String::new() }, u, Some(m));
            }
            Undo::Parent { t, from_parent, from_notify } => {
                let Some((t, _)) = self.still_here(&t) else { return };
                let facts = (self.parent_facts)();
                let cur_parent = facts.parent_of(&t.id).to_string();
                let cur_notify = facts.notify_of(&t.id).to_string();
                let m = if cur_parent == from_parent {
                    tr!("已撤销修改通知:「{}」", "undid notify change on “{}”", short(&t.title))
                } else if from_parent.is_empty() {
                    tr!("已撤销改挂上层:「{}」已恢复独立", "undid reparent: “{}” is standalone again", short(&t.title))
                } else {
                    tr!("已撤销改挂上层:「{}」已恢复原上层", "undid reparent: restored “{}”", short(&t.title))
                };
                self.revert(
                    Job::Parent { t, to: from_parent, notify: from_notify, from_parent: cur_parent, from_notify: cur_notify },
                    u,
                    Some(m),
                );
            }
            Undo::Rename { t, from, unlock } => {
                let Some((t, _)) = self.still_here(&t) else { return };
                let m = tr!("已撤销重命名:恢复为「{}」", "undid the rename: back to “{}”", short(&from));
                self.revert(Job::Rename { t, to: from, unlock }, u, Some(m));
            }
            Undo::GroupMounts { group, before, after } => {
                self.revert(
                    Job::GroupMounts { group, before: after, after: before },
                    u,
                    Some(tr!("已撤销分组挂载修改", "undid group mount changes")),
                );
            }
            Undo::SessionMcpOff { session, server, was_off } => {
                self.revert(
                    Job::SessionMcpOff { session, server, off: was_off },
                    u,
                    Some(tr!("已撤销会话 MCP 修改", "undid session MCP change")),
                );
            }
            Undo::Mcp { t, dir, on, off } => {
                let Some((t, _)) = self.still_here(&t) else { return };
                let m = tr!(
                    "已撤销修改 MCP「{}」 · 重启后生效",
                    "undid the MCP change on “{}” · takes effect after a restart",
                    short(&t.title)
                );
                self.revert(Job::Mcp { t, dir, on, off }, u, Some(m));
            }
            Undo::Group(a) => {
                let m = match &a {
                    groups::Act::Edit { group, to, .. } if group != to => {
                        tr!("已撤销修改分组:{group} 改回 {to}", "undid the group change: {group} back to {to}")
                    }
                    _ => t!("已撤销修改分组默认目录", "undid the change to the group's default directory").to_string(),
                };
                self.revert(Job::Group(a), u, Some(m));
            }
            Undo::Many(us) => self.undo_many(&us, u),
        }
    }

    /// ^Z undoing a step done together via v multi-select: pins and read marks restored on the spot; stops, group moves and
    /// reparents undone together in the background (ones gone or already back are skipped)
    fn undo_many(&mut self, us: &[Undo], u: Undo) {
        let keep = self.keep_marks();
        let (mut put, mut jobs, mut failed, mut err) = (0, vec![], vec![], None);
        let mut parent_undos: Vec<(usize, Target, String, Option<String>)> = vec![];
        // Put back in reverse: pin order as before
        for (rev_idx, x) in us.iter().rev().cloned().enumerate() {
            match x {
                Undo::Pin { key, name, rank, .. } => {
                    let name = self.name_now(&key, name);
                    match self.pins.put(&name, rank) {
                        Ok(()) => put += 1,
                        Err(e) => err = Some(e.to_string()),
                    }
                }
                Undo::Read { .. } => match self.undo_read(&x, &keep) {
                    Ok(_) => put += 1,
                    Err(e) => {
                        err = Some(e);
                        failed.push(x);
                    }
                },
                Undo::Stop { t } => {
                    if let Some((t, s)) = self.here(&t)
                        && (s.state.gone() || s.state == State::Dead)
                    {
                        jobs.push(Job::Revive { t });
                    }
                }
                Undo::Move { t, from, groups } => {
                    if let Some((t, s)) = self.here(&t)
                        && !s.group.eq_ignore_ascii_case(&from)
                    {
                        let now = s.group.clone();
                        self.stay_on_move(&t.name, &from);
                        jobs.push(Job::Move { t, from: now, to: from, groups, home: String::new() });
                    }
                }
                Undo::Parent { t, from_parent, from_notify } => {
                    if let Some((t, _)) = self.here(&t) {
                        parent_undos.push((us.len() - 1 - rev_idx, t, from_parent, from_notify));
                    }
                }
                _ => {}
            }
        }
        jobs.reverse();
        if !parent_undos.is_empty() {
            let facts = (self.parent_facts)();
            let mut overlaid = facts.parents.clone();
            for (_, t, from_parent, _) in &parent_undos {
                overlaid.insert(t.id.clone(), from_parent.clone());
            }
            parent_undos.sort_by_key(|(idx, t, _, _)| (restored_depth(&t.id, &overlaid), *idx));
            for (_, t, from_parent, from_notify) in parent_undos {
                let cur_parent = facts.parent_of(&t.id).to_string();
                let cur_notify = facts.notify_of(&t.id).to_string();
                jobs.push(Job::Parent { t, to: from_parent, notify: from_notify, from_parent: cur_parent, from_notify: cur_notify });
            }
        }
        let n = jobs.len();
        let m = match us.first() {
            Some(Undo::Pin { rank: Some(_), .. }) => tr!("已撤销取消置顶 {put} 个", "undid unpinning {put}"),
            Some(Undo::Pin { .. }) => tr!("已撤销置顶 {put} 个", "undid pinning {put}"),
            Some(Undo::Read { what, .. }) => tr!("已撤销标为{what} {put} 个", "undid marking {put} {what}"),
            Some(Undo::Stop { .. }) => tr!("已撤销停止:{n} 个已重新启动", "undid the stop: {n} started again"),
            Some(Undo::Move { .. }) => tr!("已撤销移动分组:{n} 个回到原分组", "undid the move: {n} back in their groups"),
            Some(Undo::Parent { .. }) => tr!("已撤销改挂上层:{n} 个已恢复", "undid reparent: restored {n}"),
            _ => String::new(),
        };
        if !jobs.is_empty() {
            return self.revert(Job::Many(jobs), u, Some(m));
        }
        if !failed.is_empty() {
            failed.reverse();
            let rest = if failed.len() == 1 { failed.remove(0) } else { Undo::Many(failed) };
            self.undo.push(rest);
        }
        let m = match err {
            Some(e) => tr!("保存失败:{e}", "not saved: {e}"),
            None if put == 0 => t!("没有可撤销的操作", "nothing left to undo").to_string(),
            None => m,
        };
        self.flash(&m);
        self.apply_pins();
        self.rebuild();
    }

    /// Undo work done in the background: queue it, `reverted` finishes up when done
    fn revert(&mut self, job: Job, u: Undo, msg: Option<String>) {
        self.reverting = Some((job.clone(), u, msg));
        self.job = Some(job);
    }

    fn reverted(&mut self, job: &Job, u: Undo, msg: Option<String>, out: Outcome, fresh: Vec<Session>) {
        let m = match out {
            Outcome::Done(m) => {
                if let Job::GroupRestore(snapshot) = job {
                    self.vanish.retain(|v| !matches!(&v.job, Job::Group(groups::Act::Delete { group, .. }) if *group == snapshot.group));
                    let keep = self.keep_marks();
                    let _ = self.spaces.assign(&[], &snapshot.spaces, &keep);
                    self.set_sessions(fresh);
                    if let Some(p) = self.head_pos(&snapshot.group) {
                        self.select_head(p);
                    }
                    return self.flash(&m);
                }
                if let Job::FromHistory { entries } = job {
                    let restored = |id: &str| entries.iter().any(|(t, _, _)| t.id == id);
                    self.vanish
                        .retain(|v| !matches!(&v.job, Job::Many(jobs) if jobs.iter().filter_map(Job::target).any(|t| restored(&t.id))));
                    if let Some(s) = fresh.iter().find(|s| s.sub.is_none() && restored(&s.deck_id)) {
                        self.selected = Some(s.name.clone());
                    }
                }
                // The highlight goes to the one brought back
                if let Some(t) = u.target()
                    && let Some(s) = fresh.iter().find(|s| s.sub.is_none() && s.deck_id == t.id && s.profile == t.profile)
                {
                    self.selected = Some(s.name.clone());
                }
                msg.unwrap_or(m)
            }
            Outcome::Partly(m) => {
                if let Some(t) = u.target()
                    && let Some(s) = fresh.iter().find(|s| s.sub.is_none() && s.deck_id == t.id && s.profile == t.profile)
                {
                    self.selected = Some(s.name.clone());
                }
                m
            }
            // Undo failed: reparent undo drops the step so a deleted/invalid parent never blocks earlier steps;
            // all other Undo variants are put back on the stack as before.
            Outcome::Failed(m) => {
                if is_parent_undo(&u) {
                    tr!("{m} · 请改用 U 重新设置", "{m} · use U to set it again")
                } else {
                    self.undo.push(u);
                    m
                }
            }
            // Undone together: put back only if none succeeded (except all-Parent batches); partial undo reports as-is
            Outcome::Many(outs) => {
                let jobs = if let Job::Many(v) = job { v.as_slice() } else { &[] };
                let ok = outs.iter().filter(|o| matches!(o, Outcome::Done(_) | Outcome::Partly(_))).count();
                let any_partly = outs.iter().any(|o| matches!(o, Outcome::Partly(_)));
                if ok == 0 {
                    if is_parent_undo(&u) {
                        let m = ops::many_msg(jobs, &outs);
                        tr!("{m} · 请改用 U 重新设置", "{m} · use U to set it again")
                    } else {
                        self.undo.push(u);
                        ops::many_msg(jobs, &outs)
                    }
                } else {
                    match msg {
                        Some(m) if ok == outs.len() && !any_partly => m,
                        _ => ops::many_msg(jobs, &outs),
                    }
                }
            }
            Outcome::Made { msg, .. }
            | Outcome::Handed { msg, .. }
            | Outcome::GroupDeleted { msg, .. }
            | Outcome::Historied { msg, .. } => msg,
        };
        self.set_sessions(fresh);
        self.flash(&m);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn managed_undo_never_schedules_a_native_mcp_edit() {
        let mut app = App::new(String::new(), vec![]);
        let id = aca_core::paths::uuid4();
        let root = std::env::temp_dir().join(format!("aca-undo-{id}"));
        let exclude = root.join(".git/info/exclude");
        let native = root.join(".mcp.json");
        std::fs::create_dir_all(exclude.parent().unwrap()).unwrap();
        std::fs::write(&native, "{}").unwrap();
        std::fs::write(&exclude, "keep").unwrap();
        let store = aca_core::store::Store::open().unwrap();
        store.group_create(&id, root.to_str().unwrap()).unwrap();
        store
            .insert(&aca_core::store::Session {
                id: id.clone(),
                group: id.clone(),
                dir: root.to_string_lossy().into_owned(),
                ..Default::default()
            })
            .unwrap();
        let mut after = aca_core::store::GroupMounts::default();
        after.mcps.insert("x".into());
        for job in [
            Job::GroupMounts { group: id.clone(), before: Default::default(), after },
            Job::SessionMcpOff { session: id.clone(), server: "x".into(), off: true },
        ] {
            let done = ops::run(&job);
            assert!(matches!(done, Outcome::Done(_)));
            app.job_done(&job, done, vec![]);
            app.undo_last();
            let undo = app.take_job().unwrap();
            assert!(matches!(undo, Job::GroupMounts { .. } | Job::SessionMcpOff { .. }));
            let out = ops::run(&undo);
            assert!(matches!(out, Outcome::Done(_)));
            app.job_done(&undo, out, vec![]);
            assert!(store.group_mounts(&id).unwrap().mcps.is_empty());
            assert!(aca_core::gateway::session_off_list(&id).unwrap().is_empty());
            assert_eq!(std::fs::read_to_string(&native).unwrap(), "{}");
            assert_eq!(std::fs::read_to_string(&exclude).unwrap(), "keep");
        }
        store.remove(&id).unwrap();
        store.group_drop(&id).unwrap();
        for ext in ["json", "lock"] {
            let _ = std::fs::remove_file(aca_core::gateway::dir().join("off").join(format!("{id}.{ext}")));
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    thread_local! {
        static TEST_UNDO_STORE: std::cell::RefCell<Option<aca_core::store::Store>> = const { std::cell::RefCell::new(None) };
    }

    fn test_undo_facts() -> crate::data::ParentFacts {
        TEST_UNDO_STORE.with(|slot| {
            slot.borrow().as_ref().map(crate::data::parent_facts_from).unwrap_or_default()
        })
    }

    struct TempSessions {
        ids: Vec<String>,
        cfg: aca_core::config::Config,
    }

    impl TempSessions {
        fn new() -> Self {
            crate::test_home();
            TEST_UNDO_STORE.with(|slot| *slot.borrow_mut() = Some(aca_core::store::Store::memory()));
            Self { ids: vec![], cfg: aca_core::config::Config::default() }
        }

        fn with_store<R>(&self, f: impl FnOnce(&aca_core::store::Store) -> R) -> R {
            TEST_UNDO_STORE.with(|slot| f(slot.borrow().as_ref().expect("test store initialized")))
        }

        fn run(&self, job: &Job) -> Outcome {
            self.with_store(|store| crate::ops::run_parent_job_in(store, &self.cfg, job))
        }

        fn parent_of(&self, id: &str) -> String {
            self.with_store(|store| store.get(id).unwrap().parent)
        }

        fn add(&mut self, title: &str, group: &str, parent: &str) -> (String, Session, Target) {
            let id = aca_core::paths::uuid4();
            self.with_store(|store| {
                let _ = store.group_create(group, "/tmp");
                store
                    .insert(&aca_core::store::Session {
                        id: id.clone(),
                        title: title.into(),
                        tool: "shell".into(),
                        group: group.into(),
                        parent: parent.into(),
                        dir: "/tmp".into(),
                        ..Default::default()
                    })
                    .unwrap();
            });
            self.ids.push(id.clone());
            let mut s = crate::ui::tests::mk(title, group, State::Idle, 10);
            s.name = id.clone();
            s.deck_id = id.clone();
            let t = Target { name: id.clone(), title: title.into(), profile: "default".into(), id: id.clone() };
            (id, s, t)
        }
    }

    impl Drop for TempSessions {
        fn drop(&mut self) {
            TEST_UNDO_STORE.with(|slot| *slot.borrow_mut() = None);
            for id in &self.ids {
                let run = aca_core::paths::run_file(id);
                let _ = std::fs::remove_file(&run);
                let _ = std::fs::remove_file(run.with_extension("lock"));
            }
        }
    }

    #[test]
    fn parent_undo_reparent_detach_and_notify_only_roundtrip() {
        let mut tmp = TempSessions::new();
        let g = format!("u-{}", aca_core::paths::short_id());
        let (p1, sp1, _) = tmp.add("父一", &g, "");
        let (a, sa, ta) = tmp.add("甲", &g, "");
        let rows = vec![sp1, sa];
        let mut app = App::new(String::new(), rows.clone()).with_parent_facts(test_undo_facts);

        // 1) Reparent (no notify change) -> ^Z restores standalone without touching notify.
        let job = Job::Parent { t: ta.clone(), to: p1.clone(), notify: None, from_parent: String::new(), from_notify: String::new() };
        let out = tmp.run(&job);
        assert!(matches!(out, Outcome::Done(_)), "{out:?}");
        app.job_done(&job, out, rows.clone());
        tmp.with_store(|store| aca_core::session::set_notify(store, &a, "failed").unwrap());
        app.undo_last();
        let ujob = app.take_job().unwrap();
        let uout = tmp.run(&ujob);
        assert!(matches!(uout, Outcome::Done(_)), "{uout:?}");
        app.job_done(&ujob, uout, rows.clone());
        assert_eq!(tmp.parent_of(&a), "");
        assert_eq!(aca_core::runtime::load(&a).notify, "failed", "parent-only undo must not touch notify");

        // 2) Detach -> ^Z restores previous parent.
        tmp.with_store(|store| store.set_parent(std::slice::from_ref(&a), &p1, |_, _| Ok(())).unwrap());
        let job = Job::Parent { t: ta.clone(), to: String::new(), notify: None, from_parent: p1.clone(), from_notify: "failed".into() };
        let out = tmp.run(&job);
        assert!(matches!(out, Outcome::Done(_)), "{out:?}");
        app.job_done(&job, out, rows.clone());
        assert_eq!(tmp.parent_of(&a), "");
        app.undo_last();
        let ujob = app.take_job().unwrap();
        let uout = tmp.run(&ujob);
        assert!(matches!(uout, Outcome::Done(_)), "{uout:?}");
        app.job_done(&ujob, uout, rows.clone());
        assert_eq!(tmp.parent_of(&a), p1);

        // 3) Notify-only change -> ^Z restores previous notify without touching parent.
        let job = Job::Parent {
            t: ta,
            to: p1.clone(),
            notify: Some("done".into()),
            from_parent: p1.clone(),
            from_notify: "failed".into(),
        };
        let out = tmp.run(&job);
        assert!(matches!(out, Outcome::Done(_)), "{out:?}");
        app.job_done(&job, out, rows.clone());
        assert_eq!(aca_core::runtime::load(&a).notify, "done");
        app.undo_last();
        let ujob = app.take_job().unwrap();
        let uout = tmp.run(&ujob);
        assert!(matches!(uout, Outcome::Done(_)), "{uout:?}");
        app.job_done(&ujob, uout, rows);
        assert_eq!(tmp.parent_of(&a), p1);
        assert_eq!(aca_core::runtime::load(&a).notify, "failed");
    }

    #[test]
    fn parent_undo_distinguishes_empty_default_from_none_and_restores_legacy_value() {
        let mut tmp = TempSessions::new();
        let g = format!("u-{}", aca_core::paths::short_id());
        let (p1, sp1, _) = tmp.add("父一", &g, "");
        let (a, sa, ta) = tmp.add("甲", &g, &p1);
        let rows = vec![sp1, sa];
        let mut app = App::new(String::new(), rows.clone()).with_parent_facts(test_undo_facts);

        // "" (default) -> "none" -> ^Z restores "" (NOT "none").
        tmp.with_store(|store| aca_core::session::set_notify(store, &a, "").unwrap());
        let job = Job::Parent { t: ta.clone(), to: p1.clone(), notify: Some("none".into()), from_parent: p1.clone(), from_notify: String::new() };
        let out = tmp.run(&job);
        app.job_done(&job, out, rows.clone());
        assert_eq!(aca_core::runtime::load(&a).notify, "none");
        app.undo_last();
        let ujob = app.take_job().unwrap();
        let uout = tmp.run(&ujob);
        app.job_done(&ujob, uout, rows.clone());
        assert_eq!(aca_core::runtime::load(&a).notify, "");

        // "none" -> "" (default) -> ^Z restores "none" (NOT "").
        tmp.with_store(|store| aca_core::session::set_notify(store, &a, "none").unwrap());
        let job = Job::Parent { t: ta.clone(), to: p1.clone(), notify: Some(String::new()), from_parent: p1.clone(), from_notify: "none".into() };
        let out = tmp.run(&job);
        app.job_done(&job, out, rows.clone());
        assert_eq!(aca_core::runtime::load(&a).notify, "");
        app.undo_last();
        let ujob = app.take_job().unwrap();
        let uout = tmp.run(&ujob);
        app.job_done(&ujob, uout, rows.clone());
        assert_eq!(aca_core::runtime::load(&a).notify, "none");

        // Legacy unvalidated "done,none" -> "done" -> ^Z restores "done,none" verbatim.
        tmp.with_store(|store| aca_core::session::set_notify(store, &a, "done,none").unwrap());
        let job = Job::Parent { t: ta, to: p1.clone(), notify: Some("done".into()), from_parent: p1, from_notify: "done,none".into() };
        let out = tmp.run(&job);
        app.job_done(&job, out, rows.clone());
        assert_eq!(aca_core::runtime::load(&a).notify, "done");
        app.undo_last();
        let ujob = app.take_job().unwrap();
        let uout = tmp.run(&ujob);
        assert!(matches!(uout, Outcome::Done(_)), "{uout:?}");
        app.job_done(&ujob, uout, rows);
        assert_eq!(aca_core::runtime::load(&a).notify, "done,none");
    }

    #[test]
    fn parent_undo_deleted_or_historied_parent_fails_without_blocking_earlier_undo_steps() {
        let mut tmp = TempSessions::new();
        let g = format!("u-{}", aca_core::paths::short_id());
        let (p_del, _, _) = tmp.add("删父", &g, "");
        let (p_hist, _, _) = tmp.add("史父", &g, "");
        let (a, sa, ta) = tmp.add("甲", &g, &p_del);
        let rows = vec![sa];
        let mut app = App::new(String::new(), rows.clone()).with_parent_facts(test_undo_facts);

        // Push an earlier non-parent undo step onto the stack.
        app.remember(Undo::Rename { t: ta.clone(), from: "原名".into(), unlock: false });

        // Detach from p_del, then delete p_del -> ^Z fails, does NOT push back, hints U, next ^Z undoes Rename!
        let job = Job::Parent { t: ta.clone(), to: String::new(), notify: None, from_parent: p_del.clone(), from_notify: String::new() };
        let out = tmp.run(&job);
        app.job_done(&job, out, rows.clone());
        tmp.with_store(|store| store.remove(&p_del).unwrap());

        app.undo_last();
        let ujob = app.take_job().unwrap();
        let uout = tmp.run(&ujob);
        assert!(matches!(uout, Outcome::Failed(_)), "deleted original parent must fail: {uout:?}");
        app.job_done(&ujob, uout, rows.clone());
        assert!(app.msg.as_ref().unwrap().0.contains("请改用 U 重新设置"), "{:?}", app.msg);
        assert_eq!(tmp.parent_of(&a), "", "must never write back dangling deleted parent id");
        assert_eq!(app.undo.len(), 1, "failed Parent undo must not be pushed back");

        // Now repeat with a historied original parent -> also fails, drops step, leaves earlier Rename accessible.
        tmp.with_store(|store| store.set_parent(std::slice::from_ref(&a), &p_hist, |_, _| Ok(())).unwrap());
        let job = Job::Parent { t: ta.clone(), to: String::new(), notify: None, from_parent: p_hist.clone(), from_notify: String::new() };
        let out = tmp.run(&job);
        app.job_done(&job, out, rows.clone());
        tmp.with_store(|store| store.set_history(&p_hist, 123).unwrap());

        app.undo_last();
        let ujob = app.take_job().unwrap();
        let uout = tmp.run(&ujob);
        assert!(matches!(uout, Outcome::Failed(_)), "historied original parent must fail: {uout:?}");
        app.job_done(&ujob, uout, rows.clone());
        assert!(app.msg.as_ref().unwrap().0.contains("请改用 U 重新设置"), "{:?}", app.msg);
        assert_eq!(tmp.parent_of(&a), "");
        assert_eq!(app.undo.len(), 1);

        // Next ^Z reaches the earlier Undo::Rename step unblocked!
        app.undo_last();
        assert!(matches!(app.take_job(), Some(Job::Rename { to, .. }) if to == "原名"));
    }

    #[test]
    fn parent_batch_failure_keeps_every_parent_and_notify_unchanged() {
        let mut tmp = TempSessions::new();
        let (a, _, ta) = tmp.add("A", "g", "");
        let (b, _, tb) = tmp.add("B", "g", "");
        let (p, _, _) = tmp.add("P", "g", &b);
        let jobs = [ta, tb].map(|t| Job::Parent {
            t,
            to: p.clone(),
            notify: Some("done".into()),
            from_parent: String::new(),
            from_notify: String::new(),
        });
        let out = tmp.run(&Job::Many(jobs.into()));
        assert_eq!(tmp.parent_of(&a), "");
        assert_eq!(tmp.parent_of(&b), "");
        assert_eq!(aca_core::runtime::load(&a).notify, "");
        assert!(matches!(&out, Outcome::Many(v) if v.len() == 2 && v.iter().all(|o| matches!(o, Outcome::Failed(_)))), "{out:?}");
    }

    #[test]
    fn parent_stale_ids_never_resolve_to_another_session_by_title() {
        let mut tmp = TempSessions::new();
        let (a, _, ta) = tmp.add("A", "g", "");
        let (p, _, tp) = tmp.add("P", "g", "");
        tmp.with_store(|store| store.remove(&p).unwrap());
        let (other, _, _) = tmp.add(&p, "g", "");
        for (t, to) in [(ta, p), (tp, a.clone())] {
            let job = Job::Parent { t, to, notify: None, from_parent: String::new(), from_notify: String::new() };
            assert!(matches!(tmp.run(&job), Outcome::Failed(_)));
        }
        assert_eq!(tmp.parent_of(&a), "");
        assert_eq!(tmp.parent_of(&other), "");
    }

    #[test]
    fn parent_undo_multiselect_one_step_and_partial_failure_count() {
        let mut tmp = TempSessions::new();
        let g = format!("u-{}", aca_core::paths::short_id());
        let (p_ok, sp_ok, _) = tmp.add("活父", &g, "");
        let (p_del, _, _) = tmp.add("删父", &g, "");
        let (a, sa, ta) = tmp.add("甲", &g, &p_ok);
        let (b, sb, tb) = tmp.add("乙", &g, &p_del);
        let rows = vec![sp_ok, sa, sb];
        let mut app = App::new(String::new(), rows.clone()).with_parent_facts(test_undo_facts);

        // Detach [a, b] in one Job::Many -> single Undo::Many step.
        let batch = Job::Many(vec![
            Job::Parent { t: ta.clone(), to: String::new(), notify: None, from_parent: p_ok.clone(), from_notify: String::new() },
            Job::Parent { t: tb.clone(), to: String::new(), notify: None, from_parent: p_del.clone(), from_notify: String::new() },
        ]);
        let out = tmp.run(&batch);
        app.job_done(&batch, out, rows.clone());
        assert_eq!(app.undo.len(), 1);

        // Delete p_del so only `a` can restore while `b` fails.
        tmp.with_store(|store| store.remove(&p_del).unwrap());
        app.undo_last();
        let ujob = app.take_job().unwrap();
        let uout = tmp.run(&ujob);
        app.job_done(&ujob, uout, rows.clone());
        assert_eq!(tmp.parent_of(&a), p_ok);
        assert_eq!(tmp.parent_of(&b), "");
        let msg = &app.msg.as_ref().unwrap().0;
        assert!(msg.contains("已改挂 1 个的上层") && msg.contains("1 个失败"), "{msg}");
        assert!(app.undo.is_empty());

        // When all items in a Parent batch fail (ok == 0), it is NOT pushed back and hints U.
        app.remember(Undo::Rename { t: ta.clone(), from: "早先".into(), unlock: false });
        app.remember(Undo::Many(vec![
            Undo::Parent { t: ta, from_parent: p_del.clone(), from_notify: None },
            Undo::Parent { t: tb, from_parent: p_del, from_notify: None },
        ]));
        app.undo_last();
        let ujob = app.take_job().unwrap();
        let uout = tmp.run(&ujob);
        app.job_done(&ujob, uout, rows);
        let msg = &app.msg.as_ref().unwrap().0;
        assert!(msg.contains("2 个均失败") && msg.contains("请改用 U 重新设置"), "{msg}");
        assert_eq!(app.undo.len(), 1, "all-failed Parent batch must not be pushed back");
    }

    #[test]
    fn parent_undo_cross_group_parent_child_attached_to_depth_31_restores_shallow_to_deep() {
        let mut tmp = TempSessions::new();
        let g_chain = format!("uc-{}", aca_core::paths::short_id());
        let g_b = format!("ub-{}", aca_core::paths::short_id());
        let g_a = format!("ua-{}", aca_core::paths::short_id());

        // Build a 31-node chain c1 -> c2 -> ... -> c31 (c31 has 31 live ancestors including itself).
        let mut rows = vec![];
        let mut prev = String::new();
        for i in 1..=31 {
            let (id, s, _) = tmp.add(&format!("c{i}"), &g_chain, &prev);
            rows.push(s);
            prev = id;
        }
        let c31 = prev;

        // Cross-group parent & child: B in g_b (standalone), A in g_a (under B).
        let (b, sb, tb) = tmp.add("跨组父B", &g_b, "");
        let (a, sa, ta) = tmp.add("跨组子A", &g_a, &b);
        rows.push(sb);
        rows.push(sa);

        let mut app = App::new(String::new(), rows.clone()).with_parent_facts(test_undo_facts);

        // Multi-select [A, B] (child A first, parent B second!) and attach both under c31.
        let batch = Job::Many(vec![
            Job::Parent { t: ta.clone(), to: c31.clone(), notify: None, from_parent: b.clone(), from_notify: String::new() },
            Job::Parent { t: tb.clone(), to: c31.clone(), notify: None, from_parent: String::new(), from_notify: String::new() },
        ]);
        let out = tmp.run(&batch);
        assert!(matches!(&out, Outcome::Many(v) if v.iter().all(|o| matches!(o, Outcome::Done(_)))), "{out:?}");
        app.job_done(&batch, out, rows.clone());
        assert_eq!((tmp.parent_of(&a), tmp.parent_of(&b)), (c31.clone(), c31));

        // Press ^Z: undo_many must sort shallow-to-deep (B depth 0 BEFORE A depth 1) so A -> B is not falsely rejected!
        app.undo_last();
        let ujob = app.take_job().unwrap();
        let Job::Many(ref ujobs) = ujob else { panic!("expected Job::Many, got {ujob:?}") };
        assert_eq!(ujobs.len(), 2);
        assert_eq!(ujobs[0].target().map(|t| t.id.as_str()), Some(b.as_str()), "shallow ancestor B must restore before child A");
        assert_eq!(ujobs[1].target().map(|t| t.id.as_str()), Some(a.as_str()));

        let uout = tmp.run(&ujob);
        assert!(matches!(&uout, Outcome::Many(v) if v.iter().all(|o| matches!(o, Outcome::Done(_)))), "{uout:?}");
        app.job_done(&ujob, uout, rows);
        assert_eq!(tmp.parent_of(&b), "");
        assert_eq!(tmp.parent_of(&a), b);

        // Dirty-cycle guard: restored_depth terminates at 32 even when external registry contains a cycle.
        let cycle: HashMap<String, String> = [("x".into(), "y".into()), ("y".into(), "x".into())].into_iter().collect();
        assert_eq!(restored_depth("x", &cycle), 32);
    }

    #[test]
    fn parent_undo_skips_vanished_targets() {
        let mut tmp = TempSessions::new();
        let g = format!("u-{}", aca_core::paths::short_id());
        let (p1, sp1, _) = tmp.add("父一", &g, "");
        let (_gone_id, _, t_gone) = tmp.add("已删", &g, "");
        let (live_id, s_live, t_live) = tmp.add("仍在", &g, "");
        let rows = vec![sp1, s_live]; // `t_gone` is absent from `app.all`.
        let mut app = App::new(String::new(), rows.clone()).with_parent_facts(test_undo_facts);

        // Single vanished target flashes gone and queues nothing.
        app.remember(Undo::Parent { t: t_gone.clone(), from_parent: p1.clone(), from_notify: None });
        app.undo_last();
        assert!(app.take_job().is_none());
        assert!(app.msg.as_ref().unwrap().0.contains("已不存在"), "{:?}", app.msg);
        assert!(app.undo.is_empty());

        // Batch with one vanished target skips it and restores the remaining live target.
        app.remember(Undo::Many(vec![
            Undo::Parent { t: t_gone, from_parent: p1.clone(), from_notify: None },
            Undo::Parent { t: t_live, from_parent: p1.clone(), from_notify: None },
        ]));
        app.undo_last();
        let ujob = app.take_job().unwrap();
        let Job::Many(ref ujobs) = ujob else { panic!("expected Job::Many, got {ujob:?}") };
        assert_eq!(ujobs.len(), 1);
        assert_eq!(ujobs[0].target().map(|t| t.id.as_str()), Some(live_id.as_str()));
        let uout = tmp.run(&ujob);
        app.job_done(&ujob, uout, rows);
        assert_eq!(tmp.parent_of(&live_id), p1);
    }

    #[test]
    fn parent_undo_partly_records_parent_only_step_and_failed_records_none() {
        let mut tmp = TempSessions::new();
        let g = format!("u-{}", aca_core::paths::short_id());
        let (p1, sp1, _) = tmp.add("父一", &g, "");
        let (a, sa, ta) = tmp.add("甲", &g, "");
        let rows = vec![sp1, sa];
        let mut app = App::new(String::new(), rows.clone()).with_parent_facts(test_undo_facts);

        // Failed Job::Parent records NO undo step.
        let fail_job = Job::Parent { t: ta.clone(), to: "missing".into(), notify: Some("done".into()), from_parent: String::new(), from_notify: String::new() };
        app.job_done(&fail_job, Outcome::Failed("改挂上层失败:no".into()), rows.clone());
        assert!(app.undo.is_empty(), "Failed job must not record undo");

        // Outcome::Partly records a parent-only Undo::Parent (from_notify: None).
        let run_path = aca_core::paths::run_file(&a);
        std::fs::write(&run_path, b"corrupt").unwrap();
        let partly_job = Job::Parent { t: ta.clone(), to: p1.clone(), notify: Some("done".into()), from_parent: String::new(), from_notify: "none".into() };
        let out = tmp.run(&partly_job);
        assert!(matches!(out, Outcome::Partly(_)), "{out:?}");
        app.job_done(&partly_job, out, rows.clone());
        assert_eq!(
            app.undo.last(),
            Some(&Undo::Parent { t: ta.clone(), from_parent: String::new(), from_notify: None }),
            "Partly must record parent-only undo with from_notify: None"
        );

        // Repair run file with a distinct notify; ^Z undoes parent ONLY and leaves notify untouched.
        let _ = std::fs::remove_file(&run_path);
        tmp.with_store(|store| aca_core::session::set_notify(store, &a, "exited").unwrap());
        app.undo_last();
        let ujob = app.take_job().unwrap();
        let uout = tmp.run(&ujob);
        assert!(matches!(uout, Outcome::Done(_)), "{uout:?}");
        app.job_done(&ujob, uout, rows.clone());
        assert_eq!(tmp.parent_of(&a), "");
        assert_eq!(aca_core::runtime::load(&a).notify, "exited");

        // reverted() treats Outcome::Partly as undone (not pushed back) and flashes its message.
        app.remember(Undo::Parent { t: ta.clone(), from_parent: p1.clone(), from_notify: Some("done".into()) });
        app.undo_last();
        let ujob = app.take_job().unwrap();
        app.job_done(&ujob, Outcome::Partly("已将「甲」挂到「父一」下，但通知未改:io".into()), rows.clone());
        assert!(app.undo.is_empty(), "Partly in reverted must not push undo back");
        assert_eq!(app.msg.as_ref().unwrap().0, "已将「甲」挂到「父一」下，但通知未改:io");
        assert_eq!(app.selected.as_deref(), Some(a.as_str()));

        // Batch reverted() with [Done, Partly] counts both in ok and preserves the Partly reason.
        tmp.with_store(|store| store.set_parent(std::slice::from_ref(&a), &p1, |_, _| Ok(())).unwrap());
        app.remember(Undo::Many(vec![
            Undo::Parent { t: ta.clone(), from_parent: String::new(), from_notify: None },
            Undo::Parent { t: ta, from_parent: String::new(), from_notify: Some("done".into()) },
        ]));
        app.undo_last();
        let ujob = app.take_job().unwrap();
        app.job_done(
            &ujob,
            Outcome::Many(vec![Outcome::Done("ok".into()), Outcome::Partly("已解绑，但通知未改:io".into())]),
            rows,
        );
        assert!(app.undo.is_empty());
        let msg = &app.msg.as_ref().unwrap().0;
        assert!(msg.contains("已解绑 2 个的上层") && msg.contains("通知未改:io"), "{msg}");
    }

    #[test]
    fn parent_undo_other_undo_variants_still_push_back_on_failure() {
        let mut s = crate::ui::tests::mk("甲", "g1", State::Idle, 10);
        s.name = "id-a".into();
        s.deck_id = "id-a".into();
        let t = target_of(&s);
        let mut app = App::new(String::new(), vec![s.clone()]);

        // Single Undo::Move failure still pushes back onto stack without the U hint.
        app.remember(Undo::Move { t: t.clone(), from: "g0".into(), groups: vec!["g0".into(), "g1".into()] });
        app.undo_last();
        let job = app.take_job().unwrap();
        app.job_done(&job, Outcome::Failed("移动分组失败:io".into()), vec![s.clone()]);
        assert_eq!(app.undo.len(), 1, "non-Parent Undo failure must push back");
        assert_eq!(app.msg.as_ref().unwrap().0, "移动分组失败:io");

        // Batch Undo::Many([Undo::Move]) with ok == 0 still pushes back onto stack.
        app.undo.clear();
        app.remember(Undo::Many(vec![Undo::Move { t, from: "g0".into(), groups: vec!["g0".into(), "g1".into()] }]));
        app.undo_last();
        let job = app.take_job().unwrap();
        app.job_done(&job, Outcome::Many(vec![Outcome::Failed("移动分组失败:io".into())]), vec![s]);
        assert_eq!(app.undo.len(), 1, "non-Parent Undo::Many ok==0 must push back");
        assert_eq!(app.msg.as_ref().unwrap().0, "移动分组失败:io");
    }
}
