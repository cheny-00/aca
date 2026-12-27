//! Session title normalization, occupancy checks, and disambiguation across the whole registry.

use std::collections::HashSet;

use crate::paths::Res;
use crate::runtime::{self, Run};
use crate::store::{Session, Store};
use crate::{t, tr};

/// Maximum length of a normalized session title, in Unicode scalar values.
pub const TITLE_MAX: usize = 120;

/// How a caller wants a session title collision to be handled.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Naming {
    /// Reject when another session already holds the effective title.
    Refuse,
    /// Rename explicitly to the given title and lock it.
    As(String),
    /// Disambiguate automatically as `<title> (2)`, `<title> (3)`, ... within [`TITLE_MAX`] chars.
    Auto,
}

/// Which bucket holds an existing session occupying a title.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Place {
    Main,
    History,
    Archived,
}

impl Place {
    pub fn label(self) -> &'static str {
        match self {
            Self::Main => t!("主列表", "main list"),
            Self::History => t!("历史", "history"),
            Self::Archived => t!("归档", "archived"),
        }
    }
}

/// Details of a title collision. Hidden holders omit `holder_id` and `holder_place`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Clash {
    pub title: String,
    pub holder_id: Option<String>,
    pub holder_place: Option<Place>,
    pub suggested: String,
}

impl Clash {
    pub fn message(&self) -> String {
        match (&self.holder_id, self.holder_place) {
            (Some(id), Some(place)) => {
                tr!("标题 {} 已被会话 {}({})占用", "title {} is already used by session {} ({})", self.title, id, place.label())
            }
            _ => tr!("无法使用标题 {}", "cannot use title {}", self.title),
        }
    }

    pub fn message_with_hint(&self, hint: &str) -> String {
        tr!("{}；可用 {} 改名后继续", "{}; rename with {} to continue", self.message(), hint)
    }
}

/// Why a candidate title was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TitleError {
    Invalid(String),
    Clash(Clash),
}

impl TitleError {
    pub fn into_string(self) -> String {
        match self {
            Self::Invalid(msg) => msg,
            Self::Clash(c) => c.message(),
        }
    }
}

impl std::fmt::Display for TitleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(msg) => f.write_str(msg),
            Self::Clash(c) => f.write_str(&c.message()),
        }
    }
}

/// Normalize a raw title: drop non-whitespace control characters, collapse whitespace, trim, and cap at [`TITLE_MAX`] chars.
pub fn normalize_title(raw: &str) -> String {
    let cleaned: String = raw.chars().filter(|c| !c.is_control() || c.is_whitespace()).collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut out: String = collapsed.chars().take(TITLE_MAX).collect();
    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);
    out
}

/// True when `title` is 1..=8 lowercase hex digits (which would collide with session id prefixes).
pub fn is_hex_prefix_like(title: &str) -> bool {
    (1..=8).contains(&title.len()) && title.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Effective displayed title of `s` given its runtime snapshot `r`, normalized.
pub fn effective_title_with_run(s: &Session, r: &Run) -> String {
    if !s.title_locked && !r.auto_title.is_empty() {
        let auto = normalize_title(&r.auto_title);
        if !auto.is_empty() {
            return auto;
        }
    }
    normalize_title(&s.title)
}

fn format_disambiguated(base: &str, n: usize) -> String {
    let suffix = format!(" ({n})");
    let budget = TITLE_MAX.saturating_sub(suffix.chars().count());
    let mut prefix: String = base.chars().take(budget).collect();
    let trimmed_len = prefix.trim_end().len();
    prefix.truncate(trimmed_len);
    if prefix.is_empty() {
        prefix.push_str("aca");
    }
    format!("{prefix}{suffix}")
}

fn pick_suggested(base: &str, occupied: &HashSet<String>, all_ids: &HashSet<String>) -> String {
    let base = if base.is_empty() { "aca" } else { base };
    for n in 2usize.. {
        let cand = format_disambiguated(base, n);
        if !occupied.contains(&cand) && !all_ids.contains(&cand) && !is_hex_prefix_like(&cand) {
            return cand;
        }
    }
    unreachable!()
}

fn place_of(s: &Session) -> Place {
    if s.archived > 0 {
        Place::Archived
    } else if s.history > 0 {
        Place::History
    } else {
        Place::Main
    }
}

impl Store {
    /// Effective displayed title of `s`. In-memory stores ignore disk runtime files.
    pub fn effective_title(&self, s: &Session) -> String {
        if !self.disk || s.title_locked {
            return normalize_title(&s.title);
        }
        effective_title_with_run(s, &runtime::load(&s.id))
    }

    /// Collect normalized effective titles of every row in the registry (all buckets, unfiltered).
    pub(crate) fn all_effective_titles(&self) -> Res<HashSet<String>> {
        let mut out = HashSet::new();
        for s in self.raw_sessions(true)? {
            let t = self.effective_title(&s);
            if !t.is_empty() {
                out.insert(t);
            }
        }
        Ok(out)
    }

    /// Validate an explicit title's syntax and check that it does not equal an existing full session id.
    pub fn validate_explicit_title(&self, raw: &str) -> Result<String, TitleError> {
        let norm = normalize_title(raw);
        if norm.is_empty() {
            return Err(TitleError::Invalid(t!("名称不能为空", "the name can't be empty").into()));
        }
        if is_hex_prefix_like(&norm) {
            return Err(TitleError::Invalid(tr!(
                "标题 {} 不能为 1-8 位小写十六进制(会与会话 id 前缀冲突)",
                "title {} cannot be 1-8 lowercase hex digits (conflicts with session id prefixes)",
                norm
            )));
        }
        if let Some(holder) = self.raw_get_exact(&norm).map_err(TitleError::Invalid)? {
            let visible = self.is_owner()
                || self.visibility_policy().map_err(TitleError::Invalid)?.can_see_session(&self.viewer, &holder.group);
            return Err(TitleError::Invalid(if visible {
                tr!("标题 {} 不能与已有会话 id 相同", "title {} cannot match an existing session id", norm)
            } else {
                tr!("无法使用标题 {}", "cannot use title {}", norm)
            }));
        }
        Ok(norm)
    }

    /// Check whether `raw` may be used as a title (excluding `exclude_id`).
    /// When `explicit` is true, also reject empty, 1..=8 lowercase hex, and existing full session ids.
    pub fn check_title(&self, raw: &str, exclude_id: Option<&str>, explicit: bool) -> Result<String, TitleError> {
        let norm = if explicit { self.validate_explicit_title(raw)? } else { normalize_title(raw) };
        let rows = self.raw_sessions(true).map_err(TitleError::Invalid)?;
        let mut occupied = HashSet::with_capacity(rows.len());
        let mut all_ids = HashSet::with_capacity(rows.len());
        let mut holder: Option<Session> = None;
        for s in rows {
            all_ids.insert(s.id.clone());
            if exclude_id.is_some_and(|ex| ex == s.id) {
                continue;
            }
            let eff = self.effective_title(&s);
            if !norm.is_empty() && eff == norm && holder.is_none() {
                holder = Some(s);
            }
            if !eff.is_empty() {
                occupied.insert(eff);
            }
        }
        if let Some(holder) = holder {
            let visible = self.is_owner()
                || self.visibility_policy().map_err(TitleError::Invalid)?.can_see_session(&self.viewer, &holder.group);
            let suggested = pick_suggested(&norm, &occupied, &all_ids);
            return Err(TitleError::Clash(Clash {
                title: norm,
                holder_id: visible.then(|| holder.id.clone()),
                holder_place: visible.then(|| place_of(&holder)),
                suggested,
            }));
        }
        Ok(norm)
    }

    /// Name `s` as `naming` says and add it to the registry, in one transaction. `s.title` is the name it got afterwards.
    /// ([`Store::insert`] by itself checks nothing.)
    pub fn register(&self, s: &mut Session, naming: &Naming) -> Res<()> {
        self.edit(|| self.register_in(s, naming))
    }

    /// [`Store::register`] for a group's router: named after the last level of the group's path, then after the whole path
    /// when another group's router has that name, and only then numbered. The desk has one name to try
    pub fn register_router(&self, s: &mut Session) -> Res<()> {
        self.edit(|| {
            if s.title == crate::router::title(&s.group) {
                let full = format!("{} router", s.group);
                if self.free_title(&s.title, None)? != normalize_title(&s.title) && self.free_title(&full, None)? == normalize_title(&full) {
                    s.title = full;
                }
            }
            self.register_in(s, &Naming::Auto)
        })
    }

    fn register_in(&self, s: &mut Session, naming: &Naming) -> Res<()> {
        s.title = self.pick_title(&s.title, None, naming).map_err(TitleError::into_string)?;
        s.title_locked |= matches!(naming, Naming::As(_));
        self.insert(s)
    }

    /// The name to write for a session now going by `now`; call it in the transaction that writes it
    pub(crate) fn pick_title(&self, now: &str, id: Option<&str>, naming: &Naming) -> Result<String, TitleError> {
        match naming {
            Naming::Refuse => self.check_title(now, id, id.is_none()),
            Naming::As(title) => self.check_title(title, id, true),
            Naming::Auto => self.free_title(now, id).map_err(TitleError::Invalid),
        }
    }

    /// Return `raw` (normalized) if unoccupied by any other session, else `<base> (n)` from `n = 2` within [`TITLE_MAX`] chars.
    pub fn free_title(&self, raw: &str, exclude_id: Option<&str>) -> Res<String> {
        let base = normalize_title(raw);
        let base = if base.is_empty() { "aca".to_string() } else { base };
        let rows = self.raw_sessions(true)?;
        let mut occupied = HashSet::with_capacity(rows.len());
        for s in rows {
            if exclude_id.is_some_and(|ex| ex == s.id) {
                continue;
            }
            let eff = self.effective_title(&s);
            if !eff.is_empty() {
                occupied.insert(eff);
            }
        }
        if !occupied.contains(&base) {
            return Ok(base);
        }
        for n in 2usize.. {
            let cand = format_disambiguated(&base, n);
            if !occupied.contains(&cand) {
                return Ok(cand);
            }
        }
        unreachable!()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::acl::{Actor, Visibility};
    use crate::paths;
    use crate::session;

    fn mk(id: &str, title: &str, group: &str) -> Session {
        Session {
            id: id.into(),
            title: title.into(),
            group: group.into(),
            tool: "claude".into(),
            dir: "/work".into(),
            created: 1,
            ..Default::default()
        }
    }

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("aca-naming-{tag}-{}", paths::short_id()));
        let _ = std::fs::create_dir_all(&d);
        d
    }

    #[test]
    fn title_rule_normalize_and_explicit_constraints() {
        assert_eq!(normalize_title("  hello\t\n  world  "), "hello world");
        assert_eq!(normalize_title("a\x00\x07\x1bb"), "ab");
        assert_eq!(normalize_title("\x00\t\n  "), "");
        let long = "x".repeat(150);
        assert_eq!(normalize_title(&long).chars().count(), TITLE_MAX);
        // Trailing space at char 120 must be trimmed cleanly.
        let boundary = format!("{} y", "a".repeat(119));
        assert_eq!(normalize_title(&boundary), "a".repeat(119));

        let st = Store::memory();
        st.insert(&mk("foreign-session-99", "alpha", "g")).unwrap();

        // Empty and control-only rejected.
        assert!(matches!(st.check_title("  \x07\n ", None, true), Err(TitleError::Invalid(_))));
        // 1..=8 lowercase hex rejected.
        for bad in ["a", "0", "ab12", "deadbeef"] {
            assert!(matches!(st.check_title(bad, None, true), Err(TitleError::Invalid(_))), "should reject {bad}");
        }
        // 9 lowercase hex or uppercase hex allowed.
        assert_eq!(st.check_title("deadbeef0", None, true).unwrap(), "deadbeef0");
        assert_eq!(st.check_title("AB12", None, true).unwrap(), "AB12");
        // Existing full id rejected even if not hex or > 8 chars.
        assert!(matches!(st.check_title("foreign-session-99", None, true), Err(TitleError::Invalid(_))));
    }

    #[test]
    fn title_rule_clashes_across_main_history_and_archived() {
        let st = Store::memory();
        st.insert(&mk("11110001", "main-app", "g")).unwrap();
        st.insert(&Session { history: 100, ..mk("11110002", "hist-app", "g") }).unwrap();
        st.insert(&Session { archived: 200, ..mk("11110003", "arch-app", "g") }).unwrap();

        let err_main = st.check_title("main-app", None, true).unwrap_err();
        let TitleError::Clash(c_main) = err_main else { panic!("expected clash") };
        assert_eq!(c_main.holder_id.as_deref(), Some("11110001"));
        assert_eq!(c_main.holder_place, Some(Place::Main));
        assert_eq!(c_main.suggested, "main-app (2)");
        assert!(c_main.message().contains("11110001"));

        let err_hist = st.check_title("hist-app", None, true).unwrap_err();
        let TitleError::Clash(c_hist) = err_hist else { panic!("expected clash") };
        assert_eq!(c_hist.holder_id.as_deref(), Some("11110002"));
        assert_eq!(c_hist.holder_place, Some(Place::History));
        assert_eq!(c_hist.suggested, "hist-app (2)");
        assert!(c_hist.message().contains("11110002"));

        let err_arch = st.check_title("arch-app", None, true).unwrap_err();
        let TitleError::Clash(c_arch) = err_arch else { panic!("expected clash") };
        assert_eq!(c_arch.holder_id.as_deref(), Some("11110003"));
        assert_eq!(c_arch.holder_place, Some(Place::Archived));
        assert_eq!(c_arch.suggested, "arch-app (2)");
        assert!(c_arch.message().contains("11110003"));

        // Excluding self succeeds.
        assert_eq!(st.check_title("main-app", Some("11110001"), true).unwrap(), "main-app");
    }

    #[test]
    fn title_rule_effective_title_distinguishes_auto_title_from_stored_title() {
        let dir = temp_dir("effective");
        let st = Store::open_at(&dir.join("aca.db")).unwrap();
        let id = format!("ef{}", &paths::short_id()[..6]);
        let mut s = mk(&id, "workspace-dir", "g");
        s.title_locked = false;
        st.insert(&s).unwrap();
        runtime::update(&id, |r| {
            r.auto_title = "live-summary".into();
        });

        // Different displayed title than sessions.title => "workspace-dir" is free, "live-summary" is occupied.
        assert_eq!(st.check_title("workspace-dir", None, true).unwrap(), "workspace-dir");
        let Err(TitleError::Clash(c)) = st.check_title("live-summary", None, true) else {
            panic!("expected clash on displayed auto_title");
        };
        assert_eq!(c.holder_id.as_deref(), Some(id.as_str()));

        // Locked session uses sessions.title even if run.auto_title is set.
        st.set_title(&id, "locked-name", true).unwrap();
        assert_eq!(st.check_title("live-summary", None, true).unwrap(), "live-summary");
        assert!(matches!(st.check_title("locked-name", None, true), Err(TitleError::Clash(_))));

        // In-memory store ignores disk runtime files.
        let mem = Store::memory();
        mem.insert(&mk(&id, "mem-title", "g")).unwrap();
        assert_eq!(mem.check_title("live-summary", None, true).unwrap(), "live-summary");
        assert!(matches!(mem.check_title("mem-title", None, true), Err(TitleError::Clash(_))));

        runtime::remove(&id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn title_rule_non_owner_redacts_hidden_holder_info() {
        let st = Store::memory();
        st.group_create("pub", "").unwrap();
        st.group_create_in("secret-vault", "/private/vault/path").unwrap();
        st.group_set_visibility("secret-vault", Visibility::Private).unwrap();

        st.insert(&mk("aaaa1111", "pub-worker", "pub")).unwrap();
        st.insert(&mk("bbbb2222", "hidden-main", "secret-vault")).unwrap();
        st.insert(&Session { history: 50, ..mk("bbbb3333", "hidden-hist", "secret-vault") }).unwrap();
        st.insert(&Session { archived: 60, ..mk("bbbb4444", "hidden-arch", "secret-vault") }).unwrap();
        st.insert(&mk("secret-full-id-99", "other-hidden", "secret-vault")).unwrap();

        let scoped = st.with_actor(Actor::session("aaaa1111", "pub"));
        for (title, hidden_id) in [
            ("hidden-main", "bbbb2222"),
            ("hidden-hist", "bbbb3333"),
            ("hidden-arch", "bbbb4444"),
        ] {
            let Err(TitleError::Clash(c)) = scoped.check_title(title, Some("aaaa1111"), true) else {
                panic!("expected hidden clash for {title}");
            };
            assert_eq!(c.holder_id, None);
            assert_eq!(c.holder_place, None);
            let msg = c.message();
            assert!(!msg.contains(hidden_id), "leaked id: {msg}");
            assert!(!msg.contains("secret-vault"), "leaked group: {msg}");
            assert!(!msg.contains("/private/vault/path"), "leaked path: {msg}");
            crate::i18n::with(crate::i18n::Lang::En, || {
                assert_eq!(c.message(), format!("cannot use title {title}"));
            });
            crate::i18n::with(crate::i18n::Lang::Zh, || {
                assert_eq!(c.message(), format!("无法使用标题 {title}"));
            });
        }

        // Colliding with a hidden session's full id also degrades without leaking existence.
        let Err(TitleError::Invalid(msg)) = scoped.check_title("secret-full-id-99", Some("aaaa1111"), true) else {
            panic!("expected invalid error for hidden full id");
        };
        assert!(!msg.contains("secret-vault"));
        crate::i18n::with(crate::i18n::Lang::En, || {
            let Err(TitleError::Invalid(m)) = scoped.check_title("secret-full-id-99", Some("aaaa1111"), true) else {
                panic!("expected invalid");
            };
            assert_eq!(m, "cannot use title secret-full-id-99");
        });
    }

    #[test]
    fn title_rule_concurrent_connections_race_exactly_one_wins() {
        let dir = temp_dir("race");
        let db = dir.join("aca.db");
        let id_a = format!("ca{}", &paths::short_id()[..6]);
        let id_b = format!("cb{}", &paths::short_id()[..6]);
        {
            let st = Store::open_at(&db).unwrap();
            st.insert(&mk(&id_a, "worker-a", "g")).unwrap();
            st.insert(&mk(&id_b, "worker-b", "g")).unwrap();
        }
        let barrier = std::sync::Barrier::new(2);
        let (res_a, res_b) = std::thread::scope(|sc| {
            let db1 = &db;
            let db2 = &db;
            let bar = &barrier;
            let a = &id_a;
            let b = &id_b;
            let h1 = sc.spawn(move || {
                let st = Store::open_at(db1).unwrap();
                bar.wait();
                session::rename(&st, a, "contested-title")
            });
            let h2 = sc.spawn(move || {
                let st = Store::open_at(db2).unwrap();
                bar.wait();
                session::rename(&st, b, "contested-title")
            });
            (h1.join().unwrap(), h2.join().unwrap())
        });
        assert_eq!(res_a.is_ok() as u8 + res_b.is_ok() as u8, 1, "exactly one must win: a={res_a:?}, b={res_b:?}");
        let st = Store::open_at(&db).unwrap();
        let sa = st.get(&id_a).unwrap();
        let sb = st.get(&id_b).unwrap();
        assert_ne!(sa.title, sb.title);
        assert!(sa.title == "contested-title" || sb.title == "contested-title");
        runtime::remove(&id_a);
        runtime::remove(&id_b);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn title_rule_single_char_title_against_id_prefix_is_ambiguous() {
        let st = Store::memory();
        st.insert(&mk("ab123456", "alpha", "g")).unwrap();
        st.insert(&mk("cd789012", "a", "g")).unwrap();
        // "a" matches id prefix ab123456 AND title "a" on cd789012 -> ambiguous.
        let err = st.find("a").unwrap_err();
        assert!(err.contains("2"), "expected ambiguity for 'a', got: {err}");
        // Full id still matches directly without ambiguity.
        assert_eq!(st.find("ab123456").unwrap().unwrap().id, "ab123456");
    }

    #[test]
    fn title_rule_stopped_legacy_effective_name_and_prefix_ambiguity() {
        let dir = temp_dir("legacy-find");
        let st = Store::open_at(&dir.join("aca.db")).unwrap();
        let legacy_id = format!("99{}", &paths::short_id()[..6]);
        let mut old = mk(&legacy_id, "app", "g");
        old.title_locked = false;
        st.insert(&old).unwrap();
        runtime::update(&legacy_id, |r| {
            r.auto_title = "ab".into();
        });

        // "app" is free because legacy session displays "ab".
        assert_eq!(st.check_title("app", None, true).unwrap(), "app");
        let new_id = "ab123456";
        let mut fresh = mk(new_id, "app", "g");
        fresh.title_locked = false;
        st.insert(&fresh).unwrap();

        // Lookup by "app" hits only the new session (effective title "app").
        assert_eq!(st.find("app").unwrap().unwrap().id, new_id);
        // Lookup by "ab" hits both new_id (id prefix) and legacy_id (effective title "ab") -> ambiguous.
        let err = st.find("ab").unwrap_err();
        assert!(err.contains("2"), "expected ambiguity for 'ab', got: {err}");
        // Full id lookup still hits directly.
        assert_eq!(st.find(new_id).unwrap().unwrap().id, new_id);

        runtime::remove(&legacy_id);
        runtime::remove(new_id);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn title_rule_fresh_id_returns_when_all_16_hex_titles_taken() {
        let st = Store::memory();
        for (i, ch) in "0123456789abcdef".chars().enumerate() {
            let id = format!("ff0000{:02x}", i);
            st.insert(&mk(&id, &ch.to_string(), "g")).unwrap();
        }
        let id = session::fresh_id(&st);
        assert_eq!(id.len(), 8);
        assert!(!st.raw_session_exists(&id).unwrap());

        // When half of the hex prefixes ('0'..'7') are taken, fresh_id avoids them reliably.
        let st2 = Store::memory();
        for (i, ch) in "01234567".chars().enumerate() {
            let id = format!("ee0000{:02x}", i);
            st2.insert(&mk(&id, &ch.to_string(), "g")).unwrap();
        }
        for _ in 0..10 {
            let id = session::fresh_id(&st2);
            assert!(
                !"01234567".contains(id.chars().next().unwrap()),
                "fresh_id should avoid taken hex prefixes 0..=7, got {id}"
            );
        }
    }

    #[test]
    fn title_rule_free_title_disambiguates_and_caps_at_120_chars() {
        let st = Store::memory();
        st.insert(&mk("10000001", "proj", "g")).unwrap();
        st.insert(&mk("10000002", "proj (2)", "g")).unwrap();
        assert_eq!(st.free_title("proj", None).unwrap(), "proj (3)");
        // Excluding self keeps own name.
        assert_eq!(st.free_title("proj (2)", Some("10000002")).unwrap(), "proj (2)");
        // Exact 120-char collision truncates base so suffix fits within 120 chars.
        let max_base = "m".repeat(TITLE_MAX);
        st.insert(&mk("10000003", &max_base, "g")).unwrap();
        let dis = st.free_title(&max_base, None).unwrap();
        assert!(dis.ends_with(" (2)"));
        assert!(dis.chars().count() <= TITLE_MAX);
        assert_ne!(dis, max_base);
    }

    #[test]
    fn title_rule_rename_atomic_update_and_rollback_on_clash() {
        let dir = temp_dir("rename");
        let st = Store::open_at(&dir.join("aca.db")).unwrap();
        let id1 = format!("r1{}", &paths::short_id()[..6]);
        let id2 = format!("r2{}", &paths::short_id()[..6]);
        st.insert(&mk(&id1, "one", "g")).unwrap();
        st.insert(&mk(&id2, "two", "g")).unwrap();
        runtime::update(&id2, |r| {
            r.locked = false;
            r.agy = Some(runtime::AgyTitle::default());
        });

        // Clash leaves DB and runtime untouched.
        assert!(session::rename(&st, &id2, "one").is_err());
        let s2 = st.get(&id2).unwrap();
        assert_eq!((s2.title.as_str(), s2.title_locked), ("two", false));
        assert!(!runtime::load(&id2).locked);

        // Valid rename normalizes, locks DB + runtime, and updates agy named.
        session::rename(&st, &id2, "  three\t\n  four  ").unwrap();
        let s2 = st.get(&id2).unwrap();
        assert_eq!((s2.title.as_str(), s2.title_locked), ("three four", true));
        let r2 = runtime::load(&id2);
        assert!(r2.locked);
        assert_eq!(r2.named, "three four");

        // Renaming to own current normalized name succeeds.
        session::rename(&st, &id2, "three four").unwrap();

        runtime::remove(&id1);
        runtime::remove(&id2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn title_rule_find_filters_visibility_before_effective_name_and_schema_v8_unchanged() {
        let dir = temp_dir("vis-find");
        let st = Store::open_at(&dir.join("aca.db")).unwrap();
        let id_pub = format!("p1{}", &paths::short_id()[..6]);
        let id_priv = format!("p2{}", &paths::short_id()[..6]);
        st.group_create("pub", "").unwrap();
        st.group_create("priv", "").unwrap();
        st.group_set_visibility("priv", Visibility::Private).unwrap();
        st.insert(&mk(&id_pub, "pub-only", "pub")).unwrap();
        let mut hidden = mk(&id_priv, "raw-priv", "priv");
        hidden.title_locked = false;
        st.insert(&hidden).unwrap();
        runtime::update(&id_priv, |r| {
            r.auto_title = "secret-display".into();
        });

        let scoped = st.with_actor(Actor::session(&id_pub, "pub"));
        // Hidden effective title is invisible to non-owner.
        assert!(scoped.find("secret-display").unwrap().is_none());
        // Owner sees it.
        let owner = scoped.with_actor(Actor::Owner);
        assert_eq!(owner.find("secret-display").unwrap().unwrap().id, id_priv);
        // Schema version remains 8 with no new index on sessions.
        let version: i64 = owner.conn.query_row("pragma user_version", [], |r| r.get(0)).unwrap();
        assert_eq!(version, 8);
        let idx_count: i64 = owner
            .conn
            .query_row("select count(*) from sqlite_master where type='index' and tbl_name='sessions' and sql is not null", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(idx_count, 0);

        runtime::remove(&id_pub);
        runtime::remove(&id_priv);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn held(title: &str, group: &str) -> session::New {
        session::New {
            tool: "claude".into(),
            dir: std::env::temp_dir().to_string_lossy().into_owned(),
            title: title.into(),
            group: group.into(),
            parent: "-".into(),
            by_you: true,
            hold: true,
            ..Default::default()
        }
    }

    fn drop_all(st: &Store) {
        for s in st.raw_sessions(true).unwrap() {
            runtime::remove(&s.id);
            let _ = runtime::remove_mount_record(&s.id);
        }
    }

    #[test]
    fn title_new_in_the_same_directory_is_numbered_and_stays_unlocked() {
        let (st, cfg) = (Store::memory(), crate::config::Config::default());
        let dir = temp_dir("same-dir");
        let base = dir.file_name().unwrap().to_string_lossy().into_owned();
        let new = || session::New { dir: dir.to_string_lossy().into_owned(), ..held("", "") };
        let made: Vec<Session> = (0..3).map(|_| session::create(&st, &cfg, new()).unwrap()).collect();
        assert_eq!(made.iter().map(|s| s.title.clone()).collect::<Vec<_>>(), [base.clone(), format!("{base} (2)"), format!("{base} (3)")]);
        assert!(made.iter().all(|s| !s.title_locked && st.get(&s.id).unwrap().title == s.title));
        drop_all(&st);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn title_new_given_by_hand_is_refused_before_any_side_effect() {
        let (st, cfg) = (Store::memory(), crate::config::Config::default());
        st.insert(&Session { history: 5, ..mk("0a0a0001", "taken", "g") }).unwrap();
        // This directory is no git repository: making the worktree first would be the error reported
        let n = session::New { worktree: "topic".into(), ..held(" taken ", session::BY_DIR) };
        let why = session::create(&st, &cfg, n).unwrap_err();
        assert!(why.contains("0a0a0001"), "{why}");
        assert_eq!(st.raw_groups().unwrap().len(), 1, "a group was claimed");
        assert_eq!(st.raw_sessions(true).unwrap().len(), 1);
        for bad in ["ab12", "0a0a0001"] {
            assert!(session::create(&st, &cfg, held(bad, "")).is_err(), "{bad}");
        }
        let s = session::create(&st, &cfg, held("  my\tname ", "")).unwrap();
        assert_eq!((s.title.as_str(), s.title_locked), ("my name", true));
        drop_all(&st);
    }

    #[test]
    fn title_new_routers_of_groups_with_the_same_last_level_take_the_whole_path() {
        let (st, cfg) = (Store::memory(), crate::config::Config::default());
        let router = |group: &str| {
            let n = session::New { router: true, ..held(&crate::router::title(group), group) };
            let s = session::create(&st, &cfg, n).unwrap();
            assert!(s.title_locked);
            s.title
        };
        assert_eq!(router("app/api"), "api router");
        assert_eq!(router("web/api"), "web/api router");
        st.insert(&mk("0a0a0002", "ops/api router", "")).unwrap();
        assert_eq!(router("ops/api"), "api router (2)");
        // At the top the two names are the same one
        assert_eq!(router("api"), "api router (3)");
        drop_all(&st);
    }

    #[test]
    fn title_new_desk_is_numbered_at_once() {
        let (st, cfg) = (Store::memory(), crate::config::Config::default());
        let desk = crate::router::desk_title();
        st.insert(&Session { archived: 9, ..mk("0a0a0003", &desk, "") }).unwrap();
        let s = session::create(&st, &cfg, session::New { router: true, ..held(&desk, "scratch") }).unwrap();
        assert_eq!(s.title, format!("{desk} (2)"));
        drop_all(&st);
    }

    #[test]
    fn title_new_removed_again_frees_its_name() {
        let st = Store::memory();
        let mut s = mk("0a0a0004", "once", "g");
        st.register(&mut s, &Naming::Refuse).unwrap();
        assert!(st.register(&mut mk("0a0a0005", "once", "g"), &Naming::Refuse).is_err());
        assert!(!st.raw_session_exists("0a0a0005").unwrap());
        st.remove(&s.id).unwrap();
        st.register(&mut mk("0a0a0005", "once", "g"), &Naming::Refuse).unwrap();
    }

    #[test]
    fn title_new_registered_from_two_connections_at_once_goes_to_one() {
        let dir = temp_dir("register");
        let db = dir.join("aca.db");
        drop(Store::open_at(&db).unwrap());
        let race = |naming: Naming, title: &str| {
            let bar = std::sync::Barrier::new(2);
            std::thread::scope(|sc| {
                let run = || {
                    let st = Store::open_at(&db).unwrap();
                    let mut s = mk(&paths::short_id(), title, "");
                    bar.wait();
                    st.register(&mut s, &naming).map(|()| s.title)
                };
                let (a, b) = (sc.spawn(run), sc.spawn(run));
                [a.join().unwrap(), b.join().unwrap()]
            })
        };
        assert_eq!(race(Naming::Refuse, "one").iter().filter(|r| r.is_ok()).count(), 1);
        let mut both = race(Naming::Auto, "two").map(Result::unwrap);
        both.sort();
        assert_eq!(both, ["two", "two (2)"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn title_new_name_for_an_adopted_registration_is_written_with_the_rest() {
        let st = Store::memory();
        st.insert(&mk("0a0a0006", "agent title", "")).unwrap();
        let row = Session { history: 4, ..mk("0a0a0007", "stopped", "") };
        st.insert(&row).unwrap();
        let back = |title: &str| Session { title: title.into(), history: 0, conv: "c-9".into(), ..row.clone() };
        assert!(st.attach_import(&row, &mut back("agent title"), &Naming::Refuse).is_err());
        assert_eq!(st.raw_get_exact(&row.id).unwrap().unwrap(), row, "a refused adoption changed the row");
        let mut s = back("agent title");
        st.attach_import(&row, &mut s, &Naming::Auto).unwrap();
        assert_eq!(s.title, "agent title (2)");
        assert_eq!(st.raw_get_exact(&row.id).unwrap().unwrap(), s);
    }
}
