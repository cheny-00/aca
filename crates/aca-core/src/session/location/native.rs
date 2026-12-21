//! Translate each native backend's block and process evidence into a single
//! verified pane for the routing policy. Only the query copy of a mark can change.
use super::*;

pub(super) struct Native<W> {
    world: W,
    marks: Vec<(String, BackendState)>,
    pub(super) panes: Vec<Pane>,
    server: Option<String>,
}

impl<W> Native<W> {
    fn claimed(&self, id: &str, m: &BackendState) -> Res<Option<Pane>> {
        let mut claims = self.marks.iter().filter(|(_, b)| b.pane == m.pane);
        if claims.next().is_none_or(|(owner, b)| owner != id || b != m) || claims.next().is_some() {
            return Err(location_conflict(id));
        }
        let mut matches = self.panes.iter().filter(|p| p.pane == m.pane);
        let pane = matches.next();
        if matches.next().is_some() || pane.is_some_and(|p| p.id != id || p.sid.is_empty() || !p.agent) {
            return Err(location_conflict(id));
        }
        Ok(pane.cloned())
    }
}

impl Native<tern::World> {
    pub(super) fn read() -> Res<Self> {
        let world = tern::try_world()?;
        let marks = tern::marks();
        let panes = tern::panes_in(&world, &marks, &tern::alive);
        Ok(Native { world, marks, panes, server: tern::server() })
    }

    pub(super) fn block(&self, id: &str, pane: &str) -> Res<&tern::TernBlock> {
        tern_blocks(&self.world).find(|b| b.id.to_string() == pane).ok_or_else(|| location_conflict(id))
    }

    pub(super) fn verify(&self, id: &str, m: &mut BackendState, current: Kind, has_live_tmux: bool, stopped: bool) -> Res<Option<Pane>> {
        if m.server != self.server {
            return Err(location_conflict(id));
        }
        let Some(mut p) = self.claimed(id, m)? else {
            if !has_live_tmux {
                let runner = m.runner_pid.map_or(PidCheck::Stale, |pid| check_tern_runner(id, pid));
                let agent = if m.runner_pid.is_none() {
                    m.agent_pid.map_or(PidCheck::Stale, |pid| check_adopted_agent(&proc::fg_kids(), pid))
                } else {
                    PidCheck::Stale
                };
                match (runner, agent) {
                    (PidCheck::Stale, PidCheck::Stale) => {
                        m.runner_pid = None;
                        m.agent_pid = None;
                    }
                    (PidCheck::Matches, _) | (_, PidCheck::Matches) if current != Kind::Tern => {
                        return Err(already_elsewhere(id, tern::KIND));
                    }
                    _ => {}
                }
            }
            return Ok(None);
        };
        let block = self.block(id, &p.pane)?;
        // Tern may restore a deliberately stopped tab as a fresh login shell.
        // It is no longer an ACA resource. Never send to, reuse or close that shell.
        if stopped && m.runner_pid.is_none() && m.agent_pid.is_none() && block.exited.is_none() {
            let (child, fg) = tern::block_pids(&p.pane)?;
            if child == fg
                && child.and_then(proc::image).is_some_and(|image| {
                    image.argv.first().is_some_and(|exe| {
                        matches!(
                            exe.rsplit('/').next().unwrap_or("").trim_start_matches('-'),
                            "zsh" | "sh" | "bash" | "fish" | "dash" | "ksh" | "nu"
                        )
                    })
                })
            {
                return Ok(None);
            }
        }
        let verified = verify_tern_block(id, block, m)?;
        p.pid = verified.unwrap_or(0);
        p.dead = verified.is_none();
        p.seen.attached = u32::from(tern::tab_in_front(&self.world, &p.sid, &p.pane));
        Ok(Some(p))
    }
}

impl Native<rex::World> {
    pub(super) fn read() -> Res<Self> {
        let world = rex::read_world(true)?;
        let marks = rex::marks();
        let panes = rex::panes_in(&world, &marks, &rex::alive);
        Ok(Native { world, marks, panes, server: rex::manage::endpoint()? })
    }

    pub(super) fn verify(&self, id: &str, m: &mut BackendState) -> Res<Option<Pane>> {
        // Compare against the persisted claim before normalizing equivalent socket paths.
        let ended = rex::manage::adoption_ended(m);
        let pane = if ended { None } else { self.claimed(id, m)? };
        if !rex::manage::normalize_mark(m, self.server.as_deref()) {
            return Err(location_conflict(id));
        }
        if ended {
            m.agent_pid = None;
            return Ok(None);
        }
        let Some(mut p) = pane else {
            // A vanished runner may have left a stale PID. A live PID
            // without a block cannot prove that the session stopped.
            if m.runner_pid.or(m.agent_pid).is_some_and(rex::alive) {
                return Err(location_conflict(id));
            }
            m.runner_pid = None;
            return Ok(None);
        };
        let procs = rex::manage::process(&self.world, &p.pane).ok_or_else(|| location_conflict(id))?;
        // A paused runner deliberately releases its mark while awaiting a
        // replacement command. It can be resumed but must never receive input.
        let runner = if p.dead { rex::again::waiting(id, &p.pane) } else { Some(p.pid) };
        if let Some(agent) = m.agent_pid {
            if p.dead || p.pid != agent || !rex::manage::adopted_in(procs, agent, proc::matches_agent) {
                return Err(location_conflict(id));
            }
        } else if let Some(pid) = runner {
            let ours = proc::image(pid).is_some_and(|im| im.argv.windows(2).any(|a| a[0] == "rex-run" && a[1] == id));
            let in_block = procs.child.as_ref().is_some_and(|root| root.pid == pid)
                || procs.foreground.as_ref().is_some_and(|fg| fg.pid == pid)
                || procs.child.as_ref().is_some_and(|root| pid_under(&proc::fg_kids(), root.pid, pid));
            if !ours || !in_block {
                return Err(location_conflict(id));
            }
        } else if !rex::manage::idle(procs) {
            return Err(tr!("{id} 的 Rex 窗格仍有其他程序运行", "another program is running in the Rex block for {id}"));
        }
        // Never let automatic history collection close an interactive login shell.
        p.seen.attached = u32::from(p.dead && procs.child.is_some() || self.world.clients.iter().any(|c| c.session_ids.contains(&p.space)));
        Ok(Some(p))
    }
}
