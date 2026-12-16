//! Pure Rust session ownership routing and per-client viewport receipts (no I/O, no [`super::get`]).

use std::sync::atomic::{AtomicU64, Ordering};

use super::{Kind, Pane};
use crate::runtime::BackendState;

const LOCAL_HOST: &str = "local";
static NEXT_VIEWPORT: AtomicU64 = AtomicU64::new(1);

/// Full host-scoped session identity: `id` (defaults to `local`) or `id@host`.
///
/// Represents a complete session identifier without altering legacy title or prefix resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SessionRef<'a> {
    pub host: &'a str,
    pub id: &'a str,
}

impl<'a> SessionRef<'a> {
    /// Parses `id` or `id@host`; missing host equals `"local"`. Rejects empty segments, whitespace, and duplicate `@`.
    pub fn parse(raw: &'a str) -> Option<Self> {
        let (id, host) = raw.split_once('@').unwrap_or((raw, LOCAL_HOST));
        (valid_segment(id) && valid_segment(host)).then_some(Self { host, id })
    }
}

/// Caller-verified snapshot of one backend server instance (`panes: None` = unreachable, `Some(&[])` = observed empty).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Probe<'a> {
    pub host: &'a str,
    pub kind: &'a str,
    pub server: Option<&'a str>,
    pub panes: Option<&'a [Pane]>,
}

/// Verified live location of a session in one backend server instance and pane.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Location<'a> {
    pub session: SessionRef<'a>,
    pub kind: Kind,
    pub server: Option<&'a str>,
    pub pane: &'a str,
}

/// Ownership result derived from persisted backend metadata and verified probes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Owner<'a> {
    Live(Location<'a>),
    Stopped,
    Unknown,
}

struct VerifiedProbe<'a> {
    kind: Kind,
    server: Option<&'a str>,
    panes: &'a [Pane],
}

fn valid_segment(s: &str) -> bool {
    !s.is_empty() && !s.contains('@') && !s.chars().any(char::is_whitespace)
}

fn valid_server(server: Option<&str>) -> bool {
    server.is_none_or(|s| !s.trim().is_empty())
}

fn parse_kind(raw: &str) -> Option<Kind> {
    match raw {
        "tmux" => Some(Kind::Tmux),
        "rex" => Some(Kind::Rex),
        "tern" => Some(Kind::Tern),
        _ => None,
    }
}

/// Resolves who owns `target` using only `target.host` probes and optional `recorded` state, with no I/O or [`super::get`].
///
/// - Accepts only a unique live agent pane (`pane.id == target.id && pane.agent && !pane.dead`) whose pane handle is
///   uncontested within its probe and consistent with `recorded` (kind, server, pane).
/// - Legacy tmux sessions leave `recorded: None`, so tmux marks are honored without persisted [`BackendState`].
/// - Returns [`Owner::Unknown`] for missing host evidence, unreachable probes, unknown kinds, ambiguous duplicate probes of
///   the same kind, orphan live non-agent panes in any instance, contested target handles, multi-live ids, or record/probe
///   mismatches (including server/block reuse and missing panes with a recorded runner/agent pid).
/// - Returns [`Owner::Stopped`] only when `target.host` evidence is complete (including a tmux probe) and rules out live
///   ownership. Borrows only from `target` and the inner data of `probes`, not the outer slice or `recorded`.
pub fn locate<'a>(target: SessionRef<'a>, recorded: Option<&BackendState>, probes: &[Probe<'a>]) -> Owner<'a> {
    if !valid_segment(target.host) || !valid_segment(target.id) {
        return Owner::Unknown;
    }

    let mut host_probes = Vec::new();
    for probe in probes {
        if probe.host != target.host {
            continue;
        }
        let (Some(kind), Some(panes)) = (parse_kind(probe.kind), probe.panes) else {
            return Owner::Unknown;
        };
        if !valid_server(probe.server) {
            return Owner::Unknown;
        }
        host_probes.push(VerifiedProbe { kind, server: probe.server, panes });
    }
    if host_probes.is_empty() {
        return Owner::Unknown;
    }

    // Multiple probes of the same kind on one host must carry distinct non-empty server identities.
    for (i, a) in host_probes.iter().enumerate() {
        if host_probes[i + 1..].iter().any(|b| a.kind == b.kind && (a.server.is_none() || b.server.is_none() || a.server == b.server)) {
            return Owner::Unknown;
        }
    }

    let rec = match recorded {
        Some(state) => {
            let Some(kind) = parse_kind(&state.kind) else {
                return Owner::Unknown;
            };
            if state.pane.trim().is_empty() || !valid_server(state.server.as_deref()) {
                return Owner::Unknown;
            }
            Some((kind, state))
        }
        None => None,
    };

    let mut live: Option<Location<'a>> = None;
    for probe in &host_probes {
        let mut has_agent = false;
        let mut has_live_non_agent = false;
        for pane in probe.panes {
            if pane.id != target.id {
                continue;
            }
            // Reject duplicate claims on a target pane handle within the same backend instance.
            if !pane.pane.trim().is_empty() && probe.panes.iter().filter(|p| p.pane == pane.pane).count() > 1 {
                return Owner::Unknown;
            }
            if pane.agent {
                has_agent = true;
                if !pane.dead {
                    if pane.pane.trim().is_empty() || live.is_some() {
                        return Owner::Unknown;
                    }
                    live = Some(Location { session: target, kind: probe.kind, server: probe.server, pane: pane.pane.as_str() });
                }
            } else if !pane.dead {
                has_live_non_agent = true;
            }
        }
        // An agent (live or dead) in one instance never vouches for an orphan live non-agent pane in another instance.
        if !has_agent && has_live_non_agent {
            return Owner::Unknown;
        }
    }

    if let Some(loc) = live {
        if let Some((rec_kind, state)) = rec
            && (loc.kind != rec_kind || loc.server != state.server.as_deref() || loc.pane != state.pane.as_str())
        {
            return Owner::Unknown;
        }
        return Owner::Live(loc);
    }

    let has_tmux_probe = host_probes.iter().any(|p| p.kind == Kind::Tmux);
    if let Some((rec_kind, state)) = rec {
        let Some(rec_probe) = host_probes.iter().find(|p| p.kind == rec_kind && p.server == state.server.as_deref()) else {
            return Owner::Unknown;
        };
        let mut matched = 0usize;
        for pane in rec_probe.panes.iter().filter(|p| p.pane == state.pane) {
            matched += 1;
            if matched > 1 || pane.id != target.id || !pane.agent {
                return Owner::Unknown;
            }
        }
        if matched == 0 && (state.runner_pid.is_some() || state.agent_pid.is_some()) {
            return Owner::Unknown;
        }
    }

    if has_tmux_probe { Owner::Stopped } else { Owner::Unknown }
}

/// Single-use receipt token issued by [`Viewport::request`] for one client transition.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ticket {
    viewport: u64,
    seq: u64,
}

#[derive(Clone, Debug, PartialEq)]
struct OwnedLocation {
    host: String,
    id: String,
    kind: Kind,
    server: Option<String>,
    pane: String,
}

impl From<Location<'_>> for OwnedLocation {
    fn from(loc: Location<'_>) -> Self {
        Self {
            host: loc.session.host.to_owned(),
            id: loc.session.id.to_owned(),
            kind: loc.kind,
            server: loc.server.map(str::to_owned),
            pane: loc.pane.to_owned(),
        }
    }
}

impl OwnedLocation {
    fn as_location(&self) -> Location<'_> {
        Location {
            session: SessionRef { host: &self.host, id: &self.id },
            kind: self.kind,
            server: self.server.as_deref(),
            pane: &self.pane,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct Pending {
    seq: u64,
    location: OwnedLocation,
}

/// Per-client viewport transition state backed by request/confirm receipts.
///
/// Creating a request, [`super::Going::Foreground`], or viewing tmux never advances [`Viewport::current`] or marks a session
/// read. Only [`Viewport::confirm`] with this client's latest pending [`Ticket`] and an exact [`Location`] match advances
/// `current`, at most once per ticket.
#[derive(Debug)]
pub struct Viewport {
    id: u64,
    client: String,
    next_seq: u64,
    current: Option<OwnedLocation>,
    pending: Option<Pending>,
}

impl Viewport {
    /// Creates an independent viewport state for one client identifier.
    pub fn new(client: &str) -> Self {
        Self { id: NEXT_VIEWPORT.fetch_add(1, Ordering::Relaxed), client: client.to_owned(), next_seq: 0, current: None, pending: None }
    }

    /// Client identifier passed to [`Viewport::new`].
    pub fn client(&self) -> &str {
        &self.client
    }

    /// Records a pending transition without moving `current`; supersedes any older pending ticket (even for the same target).
    pub fn request(&mut self, location: Location<'_>) -> Ticket {
        self.next_seq += 1;
        let seq = self.next_seq;
        self.pending = Some(Pending { seq, location: OwnedLocation::from(location) });
        Ticket { viewport: self.id, seq }
    }

    /// Returns the last confirmed [`Location`] shown by this client, if any.
    pub fn current(&self) -> Option<Location<'_>> {
        self.current.as_ref().map(OwnedLocation::as_location)
    }

    /// Side-effect-free check of whether `ticket` is this client's latest pending request and `observed` matches exactly.
    pub(crate) fn accepts(&self, ticket: &Ticket, observed: Location<'_>) -> bool {
        ticket.viewport == self.id
            && self.pending.as_ref().is_some_and(|pending| pending.seq == ticket.seq && pending.location.as_location() == observed)
    }

    /// Advances `current` once if `ticket` is this client's latest pending request and `observed` matches exactly.
    ///
    /// Rejects duplicate, late, cross-client, superseded, or mismatched receipts without consuming a valid pending request.
    pub fn confirm(&mut self, ticket: &Ticket, observed: Location<'_>) -> bool {
        if !self.accepts(ticket, observed) {
            return false;
        }
        self.current = self.pending.take().map(|pending| pending.location);
        true
    }

    /// Cancels only a matching pending request, leaving `current` and any newer ticket untouched.
    pub fn cancel(&mut self, ticket: &Ticket) -> bool {
        if ticket.viewport == self.id && self.pending.as_ref().is_some_and(|pending| pending.seq == ticket.seq) {
            self.pending = None;
            true
        } else {
            false
        }
    }
}
