//! Pure access-control decisions for local group visibility.
//!
//! This module performs no IO and depends on neither UI nor backend code.
//! Only the Group scope is enabled today; future scopes (Account, Session) can
//! be combined by intersection without changing the group rules here.

use std::collections::BTreeMap;
use std::fmt;

/// Visibility of a group to sessions outside it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Visibility {
    /// Visible to every local session (default for existing and new groups).
    #[default]
    Share,
    /// Visible only to members of the group (and its subgroups) and the trusted owner.
    Private,
}

impl Visibility {
    /// Parses a stored or user-supplied visibility value strictly without silent fallback.
    pub fn parse(raw: &str) -> Result<Self, &'static str> {
        match raw {
            "share" => Ok(Self::Share),
            "private" => Ok(Self::Private),
            _ => Err("visibility must be share or private"),
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Share => "share",
            Self::Private => "private",
        }
    }
}

impl fmt::Display for Visibility {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Verified identity of a local caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Actor {
    /// Trusted local resource owner (outside any session, or interactive owner UI).
    Owner,
    /// Verified registered session identified by its exact canonical id and current group.
    Session { id: String, group: String },
}

impl Actor {
    pub fn session(id: impl Into<String>, group: impl Into<String>) -> Self {
        Self::Session { id: id.into(), group: group.into() }
    }

    pub const fn is_owner(&self) -> bool {
        matches!(self, Self::Owner)
    }

    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::Owner => None,
            Self::Session { id, .. } => Some(id.as_str()),
        }
    }

    pub fn session_group(&self) -> Option<&str> {
        match self {
            Self::Owner => None,
            Self::Session { group, .. } => Some(group.as_str()),
        }
    }
}

/// Failure when resolving caller identity; never falls back to [`Actor::Owner`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IdentityError {
    /// Caller environment variables contained invalid (e.g. non-UTF8) data.
    InvalidCaller,
    /// Caller claimed a non-empty unknown session id or inconsistent session/agent markers.
    UnknownCaller,
}

/// Pure caller signals extracted from process environment and exact registry lookup.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallerEnv<'a> {
    /// `None` when unset or empty; `Some(Err(()))` when non-UTF8; `Some(Ok(id))` when non-empty.
    pub session_id: Option<Result<&'a str, ()>>,
    /// `None` when unset or empty; `Some(Err(()))` when non-UTF8; `Some(Ok(source))` when non-empty.
    pub invoked_by: Option<Result<&'a str, ()>>,
    /// True when session-scoped markers (`ACA_RUN_GEN` or `ACA_ROUTER_SHIFT`) are non-empty.
    pub has_session_markers: bool,
    /// Exact canonical `(id, group)` found in the registry for `session_id`, if any.
    pub matched_session: Option<(&'a str, &'a str)>,
}

/// Resolves caller signals into a verified [`Actor`].
///
/// A non-empty unknown session id, invalid encoding, or agent/session markers without
/// a verified session id never fall back to [`Actor::Owner`].
pub fn resolve_actor(env: CallerEnv<'_>) -> Result<Actor, IdentityError> {
    let session_id = match env.session_id {
        Some(Err(())) => return Err(IdentityError::InvalidCaller),
        Some(Ok(id)) if !id.is_empty() => Some(id),
        _ => None,
    };
    let invoked_by = match env.invoked_by {
        Some(Err(())) => return Err(IdentityError::InvalidCaller),
        Some(Ok(src)) if !src.is_empty() => Some(src),
        _ => None,
    };
    if let Some(id) = session_id {
        return match env.matched_session {
            Some((matched_id, group)) if matched_id == id => Ok(Actor::session(matched_id, normalize_group(group))),
            _ => Err(IdentityError::UnknownCaller),
        };
    }
    if invoked_by == Some("agent") || env.has_session_markers {
        return Err(IdentityError::UnknownCaller);
    }
    Ok(Actor::Owner)
}

/// Normalizes a group path by dropping leading, trailing, and duplicate slashes.
pub fn normalize_group(path: &str) -> String {
    path.split('/').filter(|p| !p.is_empty()).collect::<Vec<_>>().join("/")
}

/// Returns true when `group` equals `ancestor` or is nested under `ancestor/` (case-sensitive).
pub fn within(group: &str, ancestor: &str) -> bool {
    let group = normalize_group(group);
    let ancestor = normalize_group(ancestor);
    !ancestor.is_empty() && (group == ancestor || group.strip_prefix(&ancestor).is_some_and(|rest| rest.starts_with('/')))
}

/// Returns true when `group` equals `ancestor` or is nested under `ancestor/` (ASCII case-insensitive).
pub fn within_ci(group: &str, ancestor: &str) -> bool {
    let group = normalize_group(group).to_ascii_lowercase();
    let ancestor = normalize_group(ancestor).to_ascii_lowercase();
    !ancestor.is_empty() && (group == ancestor || group.strip_prefix(&ancestor).is_some_and(|rest| rest.starts_with('/')))
}

/// Pure snapshot of group visibility rules. Groups absent from the snapshot default to [`Visibility::Share`].
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct GroupPolicy {
    /// Lowercased normalized group path -> canonical normalized path for every explicitly `private` group.
    private: BTreeMap<String, String>,
}

impl GroupPolicy {
    /// Builds a policy snapshot from stored `(path, visibility)` pairs.
    ///
    /// Returns an error if any visibility value is invalid, so corrupt or unrecognized policy
    /// data fails closed instead of silently degrading to `share`.
    pub fn from_entries<I, K, V>(entries: I) -> Result<Self, String>
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let mut private = BTreeMap::new();
        for (raw_path, raw_vis) in entries {
            let vis = Visibility::parse(raw_vis.as_ref())
                .map_err(|_| format!("invalid group visibility {:?} for {:?}", raw_vis.as_ref(), raw_path.as_ref()))?;
            let path = normalize_group(raw_path.as_ref());
            if path.is_empty() {
                return Err("empty group path in group visibility policy".into());
            }
            if vis == Visibility::Private {
                private.insert(path.to_ascii_lowercase(), path);
            }
        }
        Ok(Self { private })
    }

    /// True when at least one group is configured as `private`.
    pub fn has_private(&self) -> bool {
        !self.private.is_empty()
    }

    /// Configured visibility on `group` itself, ignoring ancestors.
    pub fn direct_visibility(&self, group: &str) -> Visibility {
        let key = normalize_group(group).to_ascii_lowercase();
        if !key.is_empty() && self.private.contains_key(&key) {
            Visibility::Private
        } else {
            Visibility::Share
        }
    }

    /// Returns the nearest strict ancestor of `group` that is configured as `private`, if any.
    pub fn private_ancestor(&self, group: &str) -> Option<&str> {
        let norm = normalize_group(group);
        if norm.is_empty() {
            return None;
        }
        let lower = norm.to_ascii_lowercase();
        let mut cut = lower.as_str();
        while let Some((parent, _)) = cut.rsplit_once('/') {
            if let Some(canonical) = self.private.get(parent) {
                return Some(canonical.as_str());
            }
            cut = parent;
        }
        None
    }

    /// Effective visibility of `group`: `Private` if `group` or any ancestor is `Private`, otherwise `Share`.
    pub fn effective_visibility(&self, group: &str) -> Visibility {
        if self.direct_visibility(group) == Visibility::Private || self.private_ancestor(group).is_some() {
            Visibility::Private
        } else {
            Visibility::Share
        }
    }

    /// Canonical private boundaries covering `group` (itself and any private ancestors).
    fn boundaries(&self, group: &str) -> Vec<&str> {
        let norm = normalize_group(group);
        if norm.is_empty() {
            return Vec::new();
        }
        let lower = norm.to_ascii_lowercase();
        let mut out = Vec::new();
        let mut cur = lower.as_str();
        loop {
            if let Some(canonical) = self.private.get(cur) {
                out.push(canonical.as_str());
            }
            match cur.rsplit_once('/') {
                Some((parent, _)) => cur = parent,
                None => break,
            }
        }
        out
    }

    /// Whether `actor` may see `target_group` (and resources belonging to it).
    ///
    /// - Trusted owner sees every group.
    /// - Ungrouped (`""`) and `Share` groups are visible to any session (one-way).
    /// - For a `Private` target group, the calling session must reside inside every private
    ///   boundary covering `target_group`.
    pub fn can_see_group(&self, actor: &Actor, target_group: &str) -> bool {
        let Actor::Session { group: actor_group, .. } = actor else {
            return true;
        };
        let bounds = self.boundaries(target_group);
        if bounds.is_empty() {
            return true;
        }
        let mine = normalize_group(actor_group);
        bounds.iter().all(|b| within(&mine, b))
    }

    /// Whether `actor` may see a session residing in `target_session_group`.
    pub fn can_see_session(&self, actor: &Actor, target_session_group: &str) -> bool {
        self.can_see_group(actor, target_session_group)
    }

    /// Whether `actor` may change group visibility settings (trusted owner only).
    pub const fn can_manage_visibility(&self, actor: &Actor) -> bool {
        actor.is_owner()
    }

    /// Whether moving a resource from `from_group` to `to_group` preserves every private
    /// boundary that originally protected `from_group` (prevents implicit re-exposure).
    pub fn preserves_privacy(&self, from_group: &str, to_group: &str) -> bool {
        let from_bounds = self.boundaries(from_group);
        from_bounds.iter().all(|b| within_ci(to_group, b))
    }

    /// Whether `actor` may create a new session or subgroup in `target_group`.
    pub fn can_create_in_group(&self, actor: &Actor, target_group: &str) -> bool {
        self.can_see_group(actor, target_group)
    }

    /// Whether `actor` may move a session from `from_group` to `to_group`.
    ///
    /// Non-owners may never cross any private boundary in either direction (neither escalating
    /// into a private group nor re-exposing a private session to a broader group).
    pub fn can_move_session(&self, actor: &Actor, from_group: &str, to_group: &str) -> bool {
        if actor.is_owner() {
            return true;
        }
        self.can_see_group(actor, from_group)
            && self.can_see_group(actor, to_group)
            && self.preserves_privacy(from_group, to_group)
            && self.preserves_privacy(to_group, from_group)
    }

    /// Whether removing a group whose sessions live in `session_groups` and migrating them
    /// up to `up_group` avoids implicitly re-exposing any private session.
    pub fn can_remove_group_to(&self, session_groups: &[&str], up_group: &str) -> bool {
        session_groups.iter().all(|g| self.preserves_privacy(g, up_group))
    }

    /// Whether a message from `sender_group` (`None` = owner) may be delivered to `target_group`.
    pub fn can_deliver_message(&self, sender_group: Option<&str>, target_group: &str) -> bool {
        match sender_group {
            None => true,
            Some(group) => self.can_see_group(&Actor::session("", group), target_group),
        }
    }

    /// Whether an automatic notice carrying output/status from `worker_group` may be delivered
    /// to a session in `recipient_group`.
    pub fn can_deliver_notice(&self, recipient_group: &str, worker_group: &str) -> bool {
        self.can_see_group(&Actor::session("", recipient_group), worker_group)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(pairs: &[(&str, &str)]) -> GroupPolicy {
        GroupPolicy::from_entries(pairs.iter().copied()).unwrap()
    }

    #[test]
    fn defaults_and_one_way_group_visibility() {
        let p = policy(&[("B", "private"), ("C", "private")]);
        let owner = Actor::Owner;
        let a = Actor::session("a1", "A");
        let b1 = Actor::session("b1", "B");
        let b2 = Actor::session("b2", "B");
        let c = Actor::session("c1", "C");
        let ungrouped = Actor::session("u1", "");

        // Unlisted existing/new groups default to share.
        assert_eq!(p.effective_visibility("A"), Visibility::Share);
        assert_eq!(p.effective_visibility("legacy"), Visibility::Share);
        assert_eq!(p.effective_visibility(""), Visibility::Share);
        assert_eq!(p.effective_visibility("B"), Visibility::Private);
        assert_eq!(p.effective_visibility("C"), Visibility::Private);

        // Owner sees everything and can manage visibility.
        for g in ["", "A", "B", "C"] {
            assert!(p.can_see_group(&owner, g));
        }
        assert!(p.can_manage_visibility(&owner));
        assert!(!p.can_manage_visibility(&b1));
        assert!(!p.can_manage_visibility(&a));

        // Intra-group sharing inside B; one-way B -> A; B/C isolated; A/ungrouped cannot see B or C.
        assert!(p.can_see_session(&b1, "B"));
        assert!(p.can_see_session(&b2, "B"));
        assert!(p.can_see_session(&b1, "A"));
        assert!(p.can_see_session(&b1, ""));
        assert!(!p.can_see_session(&b1, "C"));
        assert!(!p.can_see_session(&c, "B"));
        assert!(p.can_see_session(&c, "A"));
        assert!(!p.can_see_session(&a, "B"));
        assert!(!p.can_see_session(&a, "C"));
        assert!(!p.can_see_session(&ungrouped, "B"));
        assert!(p.can_see_session(&a, ""));
    }

    #[test]
    fn nested_groups_and_path_normalization_prevent_bypass() {
        let p = policy(&[("priv", "private"), ("parent/sec", "private"), ("priv/inner", "private")]);
        let outsider = Actor::session("a1", "A");
        let parent = Actor::session("p1", "parent");
        let sec = Actor::session("s1", "parent/sec");
        let priv_root = Actor::session("r1", "priv");
        let priv_sub = Actor::session("sub1", "priv/sub");
        let priv_inner = Actor::session("in1", "priv/inner");

        // Descendants inherit ancestor privacy; sibling prefix does not collide.
        assert_eq!(p.effective_visibility("priv/sub"), Visibility::Private);
        assert_eq!(p.private_ancestor("priv/sub"), Some("priv"));
        assert_eq!(p.effective_visibility("privateer"), Visibility::Share);

        // Slash / case variations cannot bypass private boundaries.
        assert!(!p.can_see_group(&outsider, "/priv/"));
        assert!(!p.can_see_group(&outsider, "PRIV"));
        assert!(!p.can_see_group(&outsider, "priv//sub"));
        assert!(!p.can_see_group(&outsider, "PRIV/sub"));

        // Shared parent cannot see private child; private child sees shared parent (one-way).
        assert!(!p.can_see_group(&parent, "parent/sec"));
        assert!(p.can_see_group(&sec, "parent"));

        // Inherited private subtree shares its boundary, while an explicit inner private group isolates itself.
        assert!(p.can_see_group(&priv_root, "priv/sub"));
        assert!(p.can_see_group(&priv_sub, "priv"));
        assert!(!p.can_see_group(&priv_root, "priv/inner"));
        assert!(!p.can_see_group(&priv_sub, "priv/inner"));
        assert!(p.can_see_group(&priv_inner, "priv"));
        assert!(p.can_see_group(&priv_inner, "priv/sub"));
    }

    #[test]
    fn move_remove_and_delivery_forbid_escalation_and_reexposure() {
        let p = policy(&[("B", "private"), ("C", "private"), ("priv", "private"), ("priv/inner", "private")]);
        let owner = Actor::Owner;
        let a = Actor::session("a1", "A");
        let b = Actor::session("b1", "B");

        // Owner can move anywhere; non-owner cannot cross private boundaries in either direction.
        assert!(p.can_move_session(&owner, "B", "A"));
        assert!(p.can_move_session(&owner, "A", "B"));
        assert!(!p.can_move_session(&a, "A", "B"));
        assert!(!p.can_move_session(&a, "A", "B/sub"));
        assert!(!p.can_move_session(&b, "B", "A"));
        assert!(!p.can_move_session(&b, "B", ""));
        assert!(!p.can_move_session(&b, "A", "B"));
        assert!(p.can_move_session(&a, "A", "A2"));
        assert!(p.can_move_session(&b, "B", "B/sub"));

        // Removing a group must not implicitly re-expose private sessions into a broader parent.
        assert!(!p.can_remove_group_to(&["B"], ""));
        assert!(!p.can_remove_group_to(&["priv/inner"], "priv"));
        assert!(p.can_remove_group_to(&["priv/sub"], "priv"));
        assert!(p.can_remove_group_to(&["A"], ""));

        // Delivery & automatic notices obey one-way visibility.
        assert!(p.can_deliver_message(None, "B"));
        assert!(p.can_deliver_message(Some("B"), "B"));
        assert!(p.can_deliver_message(Some("B"), "A"));
        assert!(!p.can_deliver_message(Some("A"), "B"));
        assert!(!p.can_deliver_message(Some("C"), "B"));
        assert!(!p.can_deliver_notice("A", "B"));
        assert!(p.can_deliver_notice("B", "A"));
        assert!(p.can_deliver_notice("B", "B"));
    }

    #[test]
    fn identity_and_policy_parsing_fail_closed() {
        // Corrupt or unknown policy values fail closed.
        assert!(GroupPolicy::from_entries([("B", "public")]).is_err());
        assert!(GroupPolicy::from_entries([("", "private")]).is_err());
        assert!(Visibility::parse("invalid").is_err());

        // Plain owner without session markers.
        assert_eq!(resolve_actor(CallerEnv::default()), Ok(Actor::Owner));
        assert_eq!(
            resolve_actor(CallerEnv { invoked_by: Some(Ok("cli")), ..Default::default() }),
            Ok(Actor::Owner)
        );

        // Verified exact session.
        assert_eq!(
            resolve_actor(CallerEnv {
                session_id: Some(Ok("ab12")),
                matched_session: Some(("ab12", "B")),
                ..Default::default()
            }),
            Ok(Actor::session("ab12", "B"))
        );

        // Non-empty unknown caller or prefix-only match NEVER falls back to Owner.
        assert_eq!(
            resolve_actor(CallerEnv { session_id: Some(Ok("ghost")), matched_session: None, ..Default::default() }),
            Err(IdentityError::UnknownCaller)
        );
        assert_eq!(
            resolve_actor(CallerEnv {
                session_id: Some(Ok("ab")),
                matched_session: Some(("ab12", "A")),
                ..Default::default()
            }),
            Err(IdentityError::UnknownCaller)
        );
        assert_eq!(
            resolve_actor(CallerEnv { session_id: Some(Err(())), ..Default::default() }),
            Err(IdentityError::InvalidCaller)
        );
        assert_eq!(
            resolve_actor(CallerEnv { invoked_by: Some(Ok("agent")), ..Default::default() }),
            Err(IdentityError::UnknownCaller)
        );
        assert_eq!(
            resolve_actor(CallerEnv { has_session_markers: true, ..Default::default() }),
            Err(IdentityError::UnknownCaller)
        );
    }
}
