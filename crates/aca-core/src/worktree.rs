//! `aca new --worktree <branch>`: open a git worktree under the repository's own `.worktrees/<branch>` and start the session
//! there. With several agents changing one repository at once, each in its own worktree, a file changed on both sides is a visible
//! conflict when landing, instead of the later write quietly overwriting the earlier one.
//!
//! - Kept inside the repository: Claude sees it as a subdirectory of a folder it already trusts, and doesn't ask about trust
//!   again. `/.worktrees/` is written into `.git/info/exclude` (not a tracked file, so the repository's content doesn't change),
//!   so the main repository's `git status` doesn't show it
//! - The branch is named exactly what you gave, with no prefix: if it doesn't exist it starts from this directory's current
//!   HEAD, if it does it's used as is. A `/` in the branch becomes `-` in the directory name
//! - Created from a subdirectory of the repository, the session starts in the same subdirectory inside the worktree
//! - Removing a session keeps the worktree and its branch. Its path cannot establish who created it or whether
//!   it contains ignored files, nested repositories or another user's work.
//! - A repository mounted into a sandbox (see [`crate::sandbox`]): the worktree goes in the sandbox's workspace instead,
//!   `worktrees/<repository>/<branch>`, and git runs inside it
//!
//! A new worktree only has the tracked files: things like `node_modules`, `.venv` and `.env` you install or copy yourself.

use std::path::{Path, PathBuf};

use crate::paths::Res;
use crate::tr;

const DIR: &str = ".worktrees";

fn git(dir: &Path, args: &[&str]) -> Res<String> {
    let o = crate::sandbox::git(dir, args, &[]).output().map_err(|e| tr!("无法启动 git:{e}", "can't start git: {e}"))?;
    if o.status.success() {
        Ok(String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        Err(String::from_utf8_lossy(&o.stderr).trim().to_string())
    }
}

/// Resolve this worktree, keeping linked checkouts separate even when they share a git directory.
pub fn worktree_root(dir: &Path) -> Res<PathBuf> {
    let inaccessible = |e| tr!("无法访问 {}:{e}", "can't access {}: {e}", dir.display());
    dir.read_dir().map_err(inaccessible)?;
    // Listing a directory alone does not check permission to traverse it.
    dir.join(".").metadata().map_err(inaccessible)?;
    let dir = dir.canonicalize().map_err(inaccessible)?;
    match git(&dir, &["rev-parse", "--show-toplevel"]) {
        Ok(root) => Path::new(&root).canonicalize().map_err(|e| tr!("无法访问 {root}:{e}", "can't access {root}: {e}")),
        Err(e) if crate::sandbox::holding(&crate::config::load(), &dir).is_some() || dir.ancestors().any(|p| p.join(".git").exists()) => {
            Err(tr!("无法确定 {} 的工作树根目录:{e}", "can't determine the worktree root of {}: {e}", dir.display()))
        }
        Err(_) => Ok(dir),
    }
}

/// The main repository's root (found from inside a worktree too), git's common directory, and this directory's position relative
/// to its working tree
fn repo(dir: &Path) -> Option<(PathBuf, PathBuf, PathBuf)> {
    let top = PathBuf::from(git(dir, &["rev-parse", "--show-toplevel"]).ok()?);
    let common = PathBuf::from(git(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"]).ok()?);
    let main = match common.file_name() {
        Some(n) if n == ".git" => common.parent()?.to_path_buf(),
        _ => top.clone(),
    };
    let rel = dir.strip_prefix(&top).map(Path::to_path_buf).unwrap_or_default();
    Some((main, common, rel))
}

/// Keep `.worktrees/` out of the main repository's `git status`: write it into `info/exclude`, left alone if it's already there
fn exclude(common: &Path) {
    let file = common.join("info").join("exclude");
    let text = std::fs::read_to_string(&file).unwrap_or_default();
    if text.lines().any(|l| matches!(l.trim(), "/.worktrees/" | ".worktrees/" | ".worktrees" | "/.worktrees")) {
        return;
    }
    let _ = std::fs::create_dir_all(common.join("info"));
    let sep = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
    let _ = std::fs::write(&file, format!("{text}{sep}/{DIR}/\n"));
}

/// Open (or find) the worktree for branch `branch`, and return where the session should start
pub fn make(dir: &Path, branch: &str) -> Res<PathBuf> {
    let (main, common, rel) = repo(dir).ok_or_else(|| {
        tr!("{} 不在 git 仓库中:--worktree 只能在仓库中使用", "{} isn't in a git repository: --worktree only works in one", dir.display())
    })?;
    git(dir, &["check-ref-format", "--branch", branch])
        .map_err(|_| tr!("{branch} 不是有效的分支名", "{branch} isn't a valid branch name"))?;
    let path = match crate::sandbox::holding(&crate::config::load(), &main) {
        Some((_, b)) => b.worktrees().join(main.file_name().unwrap_or_default()).join(branch.replace('/', "-")),
        None => {
            exclude(&common);
            main.join(DIR).join(branch.replace('/', "-"))
        }
    };
    if path.exists() {
        // Already opened: keep using it, but it has to be on this branch
        if git(&path, &["rev-parse", "--abbrev-ref", "HEAD"]).ok().as_deref() != Some(branch) {
            return Err(tr!(
                "{} 已存在,但不是分支 {branch} 的 worktree",
                "{} already exists but isn't the worktree of branch {branch}",
                path.display()
            ));
        }
    } else {
        let p = path.to_string_lossy();
        let has = git(dir, &["rev-parse", "--verify", "--quiet", &format!("refs/heads/{branch}")]).is_ok();
        let args: Vec<&str> = if has { vec!["worktree", "add", &p, branch] } else { vec!["worktree", "add", "-b", branch, &p, "HEAD"] };
        git(dir, &args).map_err(|e| tr!("无法创建 worktree:{e}", "can't create the worktree: {e}"))?;
    }
    // Created at the repository root, rel is empty (joining an empty path adds a trailing /)
    let d = path.join(&rel);
    Ok(if !rel.as_os_str().is_empty() && d.is_dir() { d } else { path })
}

/// Recognize the usual layout for display only.
fn display_root(dir: &Path) -> Option<PathBuf> {
    let (main, _, _) = repo(dir)?;
    let under = match crate::sandbox::holding(&crate::config::load(), &main) {
        Some((_, b)) => b.worktrees().join(main.file_name()?),
        None => main.join(DIR),
    };
    let under = std::fs::canonicalize(&under).unwrap_or(under);
    let first = dir.strip_prefix(&under).ok()?.components().next()?;
    Some(under.join(first))
}

/// A line for people: which worktree and which branch this directory is on
pub fn note(dir: &Path) -> Option<String> {
    let root = display_root(dir)?;
    let branch = git(&root, &["rev-parse", "--abbrev-ref", "HEAD"]).ok()?;
    Some(tr!("worktree {}(分支 {branch})", "worktree {} (branch {branch})", root.display()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::i18n::{self, Lang};

    #[test]
    fn worktree_root_keeps_linked_checkouts_separate_and_requires_a_local_directory() {
        let tmp = std::env::temp_dir().join(format!("aca-worktree-root-{}", crate::paths::short_id()));
        assert!(worktree_root(&tmp).is_err());
        std::fs::create_dir_all(&tmp).unwrap();
        let tmp = tmp.canonicalize().unwrap();
        assert_eq!(worktree_root(&tmp).unwrap(), tmp);
        let run = |args: &[&str]| {
            let status = std::process::Command::new("git")
                .current_dir(&tmp)
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .args(["-c", "user.name=test", "-c", "user.email=test@example.com"])
                .args(args)
                .status()
                .unwrap();
            assert!(status.success());
        };
        run(&["init", "-q"]);
        run(&["commit", "-qm", "base", "--allow-empty"]);
        run(&["worktree", "add", "-q", "--detach", "linked"]);
        let linked = tmp.join("linked");
        std::fs::create_dir(linked.join("sub")).unwrap();
        std::os::unix::fs::symlink(linked.join("sub"), tmp.join("alias")).unwrap();
        assert_eq!(worktree_root(&tmp.join("alias")).unwrap(), linked);
        assert_eq!(worktree_root(&tmp).unwrap(), tmp);
        assert!(worktree_root(&linked.join(".git")).is_err());
        std::fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn a_directory_outside_git_is_told_in_the_interface_language() {
        let dir = std::env::temp_dir().join(format!("aca-worktree-lang-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let zh = make(&dir, "x").unwrap_err();
        let en = i18n::with(Lang::En, || make(&dir, "x").unwrap_err());
        let _ = std::fs::remove_dir_all(&dir);
        assert!(zh.ends_with("不在 git 仓库中:--worktree 只能在仓库中使用"), "{zh}");
        assert!(en.ends_with("isn't in a git repository: --worktree only works in one"), "{en}");
    }
}
