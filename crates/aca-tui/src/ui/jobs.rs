//! Running what a key asked for in the background and taking it back: jobs and their results, rows that vanish until the job
//! lands, and ctrl-z.

use super::*;
use super::confirm::Blocked;
use aca_core::store::naming::Clash;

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
    let Outcome::Done(msg) = out else { return None };
    match job.inner() {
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

/// The one session a job brings back (its own name is no obstacle to it)
fn job_session(job: &Job) -> Option<String> {
    match job {
        Job::Start { id, .. } | Job::StartMain { id, .. } | Job::PutBack { id, .. } => Some(id.clone()),
        Job::FromHistory { entries } => entries.first().map(|(t, ..)| t.id.clone()),
        job => job.target().map(|t| t.id.clone()),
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
        let undone = self.reverting.take_if(|(j, ..)| j == job).map(|(_, u, msg)| (u, msg));
        let out = match out {
            Outcome::TitleConflict(clash) => {
                self.set_sessions(fresh);
                let typed = if let Job::Named { to, .. } = job { Some(to.clone()) } else { None };
                return self.ask_another_name(Blocked::Job(Box::new(job.inner().clone())), undone, typed, &clash);
            }
            out => out,
        };
        // From here on only what was done counts, not the name it was done under
        let job = job.inner();
        if let Some((u, msg)) = undone {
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
            Outcome::Done(m) | Outcome::Failed(m) if !m.is_empty() => self.flash(&m),
            Outcome::Done(_) | Outcome::Failed(_) => {}
            Outcome::Historied { .. } | Outcome::GroupDeleted { .. } | Outcome::TitleConflict(_) => unreachable!(),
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

    /// ^Z undoing a step done together via v multi-select: pins and read marks restored on the spot; stops and group moves undone
    /// together in the background (ones gone or already back are skipped)
    fn undo_many(&mut self, us: &[Undo], u: Undo) {
        let keep = self.keep_marks();
        let (mut put, mut jobs, mut failed, mut err) = (0, vec![], vec![], None);
        // Put back in reverse: pin order as before
        for x in us.iter().rev().cloned() {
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
                _ => {}
            }
        }
        jobs.reverse();
        let n = jobs.len();
        let m = match us.first() {
            Some(Undo::Pin { rank: Some(_), .. }) => tr!("已撤销取消置顶 {put} 个", "undid unpinning {put}"),
            Some(Undo::Pin { .. }) => tr!("已撤销置顶 {put} 个", "undid pinning {put}"),
            Some(Undo::Read { what, .. }) => tr!("已撤销标为{what} {put} 个", "undid marking {put} {what}"),
            Some(Undo::Stop { .. }) => tr!("已撤销停止:{n} 个已重新启动", "undid the stop: {n} started again"),
            Some(Undo::Move { .. }) => tr!("已撤销移动分组:{n} 个回到原分组", "undid the move: {n} back in their groups"),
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

    /// Another session has the name: ask for another one, filled in with a free one (or with what was typed, when that is
    /// taken too), and go on from there. Nothing was done yet, so leaving the box leaves everything as it is
    pub(super) fn ask_another_name(
        &mut self,
        blocked: Blocked,
        undo: Option<(Undo, Option<String>)>,
        typed: Option<String>,
        clash: &Clash,
    ) {
        if self.prompt.is_some() {
            // Something is being typed in another box meanwhile: that isn't thrown away for this
            self.undo.extend(undo.map(|(u, _)| u));
            return self.flash(&clash.message());
        }
        let text = typed.unwrap_or_else(|| clash.suggested.clone());
        self.prompt = Some(Prompt { ask: Ask::ResolveConflict { blocked, undo }, text, hint: clash.message() });
    }

    /// Enter in that box
    pub(super) fn another_name_given(&mut self, blocked: Blocked, undo: Option<(Undo, Option<String>)>, text: String) {
        let id = match &blocked {
            Blocked::Open(t) => Some(t.id.clone()),
            Blocked::Job(job) => job_session(job),
        };
        if let Err(hint) = (self.title_check)(&text, id.as_deref()) {
            self.prompt = Some(Prompt { ask: Ask::ResolveConflict { blocked, undo }, text, hint });
            return;
        }
        let to = text.trim().to_string();
        match blocked {
            Blocked::Open(t) => (self.start, self.start_name) = (Some(t), Some(to)),
            Blocked::Job(job) => {
                let job = Job::Named { to, job };
                self.reverting = undo.map(|(u, msg)| (job.clone(), u, msg));
                self.job = Some(job);
            }
        }
    }

    /// Enter on a stopped session, started by the run loop: go in once it is up. Returns the id of the one that is
    pub fn started(&mut self, t: Target, typed: Option<String>, got: Result<(), aca_core::session::Refused>) -> Option<String> {
        use aca_core::session::Refused;
        match got {
            Ok(()) => {
                self.attach = Some(t.name);
                return Some(t.id);
            }
            Err(Refused::Title(clash)) => self.ask_another_name(Blocked::Open(t), None, typed, &clash),
            Err(Refused::Other(e)) => self.flash(&tr!("启动失败:{e}", "start failed: {e}")),
        }
        None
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
            // Undo failed: put this step back, ^Z can be pressed again
            Outcome::Failed(m) => {
                self.undo.push(u);
                m
            }
            // Undone together: put back only if none succeeded; a partial undo is reported as it is
            Outcome::Many(outs) => {
                let jobs = if let Job::Many(v) = job { v.as_slice() } else { &[] };
                let ok = outs.iter().filter(|o| matches!(o, Outcome::Done(_))).count();
                if ok == 0 {
                    self.undo.push(u);
                }
                match msg {
                    Some(m) if ok == outs.len() => m,
                    _ => ops::many_msg(jobs, &outs),
                }
            }
            Outcome::Made { msg, .. }
            | Outcome::Handed { msg, .. }
            | Outcome::GroupDeleted { msg, .. }
            | Outcome::Historied { msg, .. } => msg,
            Outcome::TitleConflict(c) => c.message(),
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

    use crate::ui::tests::{ctrl, fixture, keys, press, reader_rows, select, sessions, shows, target, typ};
    use aca_core::session::{HopSource, Refused};
    use aca_core::store::{Session as Row, Store};

    fn clash(title: &str) -> Clash {
        Clash {
            title: title.into(),
            holder_id: Some("holder00".into()),
            holder_place: Some(aca_core::store::naming::Place::History),
            suggested: format!("{title} (2)"),
        }
    }

    fn taken(app: &mut App, job: &Job, title: &str) {
        app.job = Some(job.clone());
        assert_eq!(app.take_job().as_ref(), Some(job));
        app.job_done(job, Outcome::TitleConflict(clash(title)), sessions());
    }

    fn typed(app: &App) -> Option<&str> {
        app.prompt.as_ref().filter(|p| matches!(p.ask, Ask::ResolveConflict { .. })).map(|p| p.text.as_str())
    }

    fn entry(title: &str) -> Job {
        Job::FromHistory { entries: vec![(target(title), false, "token".into())] }
    }

    /// Sessions of their own in the shared test registry, all by one name; gone again at the end
    struct Twins(Store, Vec<String>, String);

    impl Twins {
        fn new(history: &[u64]) -> Self {
            // The first App decides where the tests' registry is
            App::new(String::new(), vec![]);
            let st = Store::open().unwrap();
            let title = format!("twin {}", aca_core::paths::uuid4());
            let ids = history.iter().map(|at| {
                let id = aca_core::paths::uuid4();
                let row = Row { id: id.clone(), title: title.clone(), title_locked: true, tool: "claude".into(), history: *at, ..Default::default() };
                st.insert(&row).unwrap();
                id
            });
            let ids = ids.collect();
            Twins(st, ids, title)
        }
    }

    impl Drop for Twins {
        fn drop(&mut self) {
            for id in &self.1 {
                let _ = self.0.remove(id);
                aca_core::runtime::remove(id);
            }
        }
    }

    #[test]
    fn title_clash_opens_the_box_for_every_job_that_brings_one_back() {
        let (id, title) = ("id-闲".to_string(), "闲".to_string());
        let from = HopSource { kind: aca_core::backend::Kind::Tmux, live_pane: None };
        for job in [
            Job::Restart { t: target("闲"), force: false },
            Job::Rehome { t: target("闲"), to: "claude:b".into(), label: "b".into() },
            Job::Hop { t: target("闲"), from, to: aca_core::backend::Kind::Tern },
            Job::Start { id: id.clone(), title: title.clone() },
            Job::StartMain { id: id.clone(), title: title.clone() },
            Job::PutBack { id, title },
            Job::Revive { t: target("闲") },
            entry("闲"),
        ] {
            let mut app = fixture();
            taken(&mut app, &job, "闲");
            assert_eq!(typed(&app), Some("闲 (2)"), "{job:?}");
            assert!(app.prompt.as_ref().unwrap().hint.contains("holder00") && app.busy.is_none(), "{job:?}");
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.take_job(), Some(Job::Named { to: "闲 (2)".into(), job: Box::new(job.clone()) }));
            assert!(app.prompt.is_none() && app.undo.is_empty(), "{job:?}");
        }
    }

    #[test]
    fn title_clash_again_keeps_what_was_typed() {
        let mut app = fixture();
        let job = Job::Restart { t: target("闲"), force: false };
        taken(&mut app, &job, "闲");
        ctrl(&mut app, 'u');
        typ(&mut app, "跑");
        press(&mut app, KeyCode::Enter);
        let named = app.take_job().unwrap();
        app.job_done(&named, Outcome::TitleConflict(clash("跑")), sessions());
        assert_eq!(typed(&app), Some("跑"));
        // One that can't be a name at all doesn't leave the box either
        app.title_check = |title, id| if title == "跑" && id == Some("id-闲") { Err("no good".into()) } else { Ok(()) };
        press(&mut app, KeyCode::Enter);
        assert_eq!((typed(&app), app.prompt.as_ref().unwrap().hint.as_str(), app.job.is_none()), (Some("跑"), "no good", true));
        typ(&mut app, "2");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.take_job(), Some(Job::Named { to: "跑2".into(), job: Box::new(job) }));
    }

    #[test]
    fn title_clash_left_with_esc_changes_nothing() {
        let mut app = fixture();
        select(&mut app, "闲");
        let (at, all) = (app.selected.clone(), app.all.len());
        taken(&mut app, &Job::Restart { t: target("闲"), force: false }, "闲");
        press(&mut app, KeyCode::Esc);
        assert!(app.prompt.is_none() && app.job.is_none() && app.start.is_none() && app.reverting.is_none() && app.undo.is_empty());
        assert_eq!((app.selected.clone(), app.all.len()), (at, all));
    }

    #[test]
    fn title_clash_in_a_batch_is_listed_and_opens_no_box() {
        let twins = Twins::new(&[0, 5, 6]);
        let job = Job::Many(twins.1[1..].iter().map(|id| Job::PutBack { id: id.clone(), title: twins.2.clone() }).collect());
        let out = ops::run(&job);
        let Outcome::Many(outs) = &out else { panic!("{out:?}") };
        assert!(outs.iter().all(|o| matches!(o, Outcome::Failed(e) if e.contains(&twins.2))), "{outs:?}");
        let mut app = fixture();
        app.job_done(&job, out, sessions());
        assert!(app.prompt.is_none() && app.msg.is_some());
        let entries = twins.1[1..].iter().map(|id| (Target { id: id.clone(), ..target("x") }, false, String::new())).collect();
        assert!(matches!(ops::run(&Job::FromHistory { entries }), Outcome::Failed(_)));
        assert_eq!(twins.0.get(&twins.1[1]).unwrap().history, 5);
    }

    #[test]
    fn title_clash_comes_from_the_registry_and_the_new_name_goes_through() {
        let twins = Twins::new(&[0, 5]);
        let back = Job::PutBack { id: twins.1[1].clone(), title: twins.2.clone() };
        let Outcome::TitleConflict(c) = ops::run(&back) else { panic!() };
        assert_eq!((c.holder_id.as_deref(), c.suggested.clone()), (Some(twins.1[0].as_str()), format!("{} (2)", twins.2)));
        assert_eq!(twins.0.get(&twins.1[1]).unwrap().history, 5);
        let out = ops::run(&Job::Named { to: c.suggested.clone(), job: Box::new(back) });
        assert!(matches!(&out, Outcome::Done(m) if m.contains("(2)")), "{out:?}");
        let s = twins.0.get(&twins.1[1]).unwrap();
        assert_eq!((s.title, s.history), (c.suggested, 0));
    }

    #[test]
    fn title_clash_is_not_asked_about_when_it_cannot_be_done_anyway() {
        let twins = Twins::new(&[0, 0]);
        let t = Target { id: twins.1[1].clone(), ..target("x") };
        // On that account already; not in History any more
        for job in [
            Job::Rehome { t, to: "claude".into(), label: "claude".into() },
            Job::Start { id: twins.1[1].clone(), title: String::new() },
        ] {
            let out = ops::run(&job);
            assert!(matches!(out, Outcome::Failed(_)), "{out:?}");
            let mut app = fixture();
            app.job_done(&job, out, sessions());
            assert!(app.prompt.is_none() && app.msg.is_some());
        }
    }

    #[test]
    fn title_clash_resolved_selects_the_session_under_its_new_name() {
        for job in [Job::StartMain { id: "id-闲".into(), title: "闲".into() }, Job::Revive { t: target("闲") }] {
            let mut app = fixture();
            select(&mut app, "跑");
            taken(&mut app, &job, "闲");
            press(&mut app, KeyCode::Enter);
            let named = app.take_job().unwrap();
            assert_eq!((named.doing(), named.target()), (job.doing(), job.target()));
            let mut fresh = sessions();
            fresh.iter_mut().find(|s| s.title == "闲").unwrap().title = "闲 (2)".into();
            app.job_done(&named, Outcome::Done("up".into()), fresh);
            assert!(app.busy.is_none() && app.prompt.is_none());
            if matches!(job, Job::StartMain { .. }) {
                assert_eq!(app.current().unwrap().title, "闲 (2)");
            }
        }
        // A restarted one is followed when tmux knows it by another key
        let mut app = fixture();
        select(&mut app, "闲");
        taken(&mut app, &Job::Restart { t: target("闲"), force: false }, "闲");
        press(&mut app, KeyCode::Enter);
        let named = app.take_job().unwrap();
        let mut fresh = sessions();
        let s = fresh.iter_mut().find(|s| s.title == "闲").unwrap();
        (s.title, s.name) = ("闲 (2)".into(), "other key".into());
        app.job_done(&named, Outcome::Done(String::new()), fresh);
        assert_eq!(app.selected.as_deref(), Some("other key"));
    }

    #[test]
    fn title_clash_while_undoing_gives_the_step_back_on_esc() {
        let mut app = fixture();
        app.remember(Undo::ToHistory { entries: vec![(target("闲"), false, "token".into())] });
        app.undo_last();
        let job = app.take_job().unwrap();
        assert!(app.undo.is_empty());
        app.job_done(&job, Outcome::TitleConflict(clash("闲")), sessions());
        assert!(app.reverting.is_none() && app.undo.is_empty());
        assert_eq!(typed(&app), Some("闲 (2)"));
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.undo.len(), 1);
        app.undo_last();
        assert_eq!(app.take_job(), Some(job));
    }

    #[test]
    fn title_clash_while_undoing_finishes_the_undo_under_the_new_name() {
        let mut app = fixture();
        app.remember(Undo::ToHistory { entries: vec![(target("闲"), false, "token".into())] });
        app.undo_last();
        let job = app.take_job().unwrap();
        app.job_done(&job, Outcome::TitleConflict(clash("闲")), sessions());
        press(&mut app, KeyCode::Enter);
        let named = app.take_job().unwrap();
        assert!(app.reverting.as_ref().is_some_and(|(j, ..)| *j == named));
        app.job_done(&named, Outcome::Done("restored".into()), sessions());
        assert!(app.reverting.is_none() && app.undo.is_empty() && app.prompt.is_none());
        assert_eq!(app.selected.as_deref(), Some("闲"));
        // It fails for another reason: the step is there to try again
        app.remember(Undo::ToHistory { entries: vec![(target("闲"), false, "token".into())] });
        app.undo_last();
        let job = app.take_job().unwrap();
        app.job_done(&job, Outcome::TitleConflict(clash("闲")), sessions());
        press(&mut app, KeyCode::Enter);
        let named = app.take_job().unwrap();
        app.job_done(&named, Outcome::Failed("no".into()), sessions());
        assert_eq!(app.undo.len(), 1);
    }

    #[test]
    fn title_clash_on_enter_in_the_list_goes_into_the_session_once_renamed() {
        let mut app = fixture();
        assert_eq!(app.started(target("闲"), None, Err(Refused::Title(clash("闲")))), None);
        assert!(app.attach.is_none() && app.start.is_none());
        assert_eq!(typed(&app), Some("闲 (2)"));
        press(&mut app, KeyCode::Enter);
        assert!(app.job.is_none() && app.prompt.is_none());
        let (t, name) = (app.start.take().unwrap(), app.start_name.take());
        assert_eq!((&t, name.as_deref()), (&target("闲"), Some("闲 (2)")));
        assert_eq!(app.started(t, name, Ok(())).as_deref(), Some("id-闲"));
        assert_eq!(app.attach.as_deref(), Some("闲"));
        // Anything else is only said
        app.attach = None;
        assert_eq!(app.started(target("闲"), None, Err(Refused::Other("broken".into()))), None);
        assert!(app.prompt.is_none() && app.attach.is_none() && app.msg.is_some());
    }

    #[test]
    fn title_clash_is_told_in_the_rename_box_and_the_text_stays() {
        let mut app = fixture();
        app.title_check = |title, id| match (title, id) {
            ("跑", Some("id-闲")) => Err("taken".into()),
            _ => Ok(()),
        };
        select(&mut app, "闲");
        press(&mut app, KeyCode::Char('r'));
        ctrl(&mut app, 'u');
        typ(&mut app, "跑");
        press(&mut app, KeyCode::Enter);
        let p = app.prompt.as_ref().unwrap();
        assert_eq!((p.text.as_str(), p.hint.as_str(), app.job.is_none()), ("跑", "taken", true));
        typ(&mut app, "2");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.take_job(), Some(Job::Rename { t: target("闲"), to: "跑2".into(), unlock: false }));
    }

    #[test]
    fn title_clash_of_the_offered_fork_name_is_left_to_the_registry() {
        let mut app = fixture();
        // Everything is taken: only a name typed by hand is held up by it
        app.title_check = |_, _| Err("taken".into());
        for _ in 0..2 {
            select(&mut app, "闲");
            keys(&mut app, "f⏎");
            assert!(matches!(app.take_job(), Some(Job::Fork { title: None, .. })));
            app.busy = None;
        }
        select(&mut app, "闲");
        press(&mut app, KeyCode::Char('f'));
        typ(&mut app, "x");
        press(&mut app, KeyCode::Enter);
        assert!(app.job.is_none() && app.prompt.as_ref().is_some_and(|p| p.hint == "taken" && p.text.ends_with('x')));
    }

    #[test]
    fn title_clash_does_not_take_the_place_of_a_box_being_typed_in() {
        let mut app = fixture();
        app.remember(Undo::Stop { t: target("闲") });
        let u = app.undo.pop().unwrap();
        let job = Job::Revive { t: target("闲") };
        app.revert(job.clone(), u, None);
        app.take_job();
        app.prompt = Some(Prompt { ask: Ask::GroupDir, text: "half typed".into(), hint: String::new() });
        app.job_done(&job, Outcome::TitleConflict(clash("闲")), sessions());
        assert!(app.prompt.as_ref().is_some_and(|p| matches!(p.ask, Ask::GroupDir) && p.text == "half typed"));
        assert!(app.undo.len() == 1 && app.msg.is_some());
    }

    #[test]
    fn title_clash_box_shows_why_and_nothing_about_a_hidden_holder() {
        let mut app = fixture();
        let job = Job::Restart { t: target("闲"), force: false };
        app.job_done(&job, Outcome::TitleConflict(clash("闲")), sessions());
        shows(&reader_rows(&mut app, 100, 30), &["名称已被占用", "闲 (2)", "holder00", "改名并继续"]);
        app.prompt = None;
        let hidden = Clash { holder_id: None, holder_place: None, ..clash("闲") };
        app.job_done(&job, Outcome::TitleConflict(hidden), sessions());
        let rows = reader_rows(&mut app, 100, 30);
        shows(&rows, &["无法使用标题 闲"]);
        assert!(!rows.iter().any(|r| r.contains("holder00") || r.contains("历史)")), "{rows:#?}");
    }
}
