use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use super::PeerError;
use crate::paths::{self, Res};
use crate::runtime;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Cap {
    pub sid: String,
    pub run_gen: u64,
    pub token: String,
    pub aca_version: String,
    pub kind: String,
}

pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let len = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for i in 0..len {
        let x = *a.get(i).unwrap_or(&0);
        let y = *b.get(i).unwrap_or(&0);
        diff |= usize::from(x ^ y);
    }
    diff == 0
}

pub fn issue_cap(sid: &str, run_gen: u64, token: &str, kind: &str) -> Res<PathBuf> {
    runtime::check_id(sid)?;
    if run_gen == 0 || token.is_empty() {
        return Err("invalid capability identity".into());
    }
    let dir = paths::peer_caps_dir();
    if let Ok(meta) = fs::symlink_metadata(&dir) {
        if !meta.file_type().is_dir() {
            return Err("peer capability directory is not a regular directory".into());
        }
    } else {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).map_err(|e| e.to_string())?;
    }
    let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
    let path = paths::peer_cap_file(sid);
    if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err("refusing symlink capability file".into());
    }
    let cap = Cap {
        sid: sid.to_string(),
        run_gen,
        token: token.to_string(),
        aca_version: env!("CARGO_PKG_VERSION").to_string(),
        kind: kind.to_string(),
    };
    let text = serde_json::to_string(&cap).map_err(|e| e.to_string())?;
    paths::write_private(&path, &text).map_err(|e| e.to_string())?;
    Ok(path)
}

pub fn revoke_cap(sid: &str) -> Res<()> {
    runtime::check_id(sid)?;
    let path = paths::peer_cap_file(sid);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

pub fn read_and_verify_cap(sid: &str, run_gen: u64, env_token: Option<&str>) -> Result<Cap, PeerError> {
    if runtime::check_id(sid).is_err() || run_gen == 0 {
        return Err(PeerError::new("STALE_GEN", "invalid session identity or generation"));
    }
    let path = paths::peer_cap_file(sid);
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(&path)
        .map_err(|_| PeerError::new("STALE_GEN", "capability file missing or unreadable"))?;
    let meta = file.metadata().map_err(|_| PeerError::new("STALE_GEN", "cannot stat capability file"))?;
    if !meta.is_file() {
        return Err(PeerError::new("STALE_GEN", "capability file is not a regular file"));
    }
    let mut buf = String::new();
    file.take(16 * 1024)
        .read_to_string(&mut buf)
        .map_err(|_| PeerError::new("STALE_GEN", "cannot read capability file"))?;
    let cap: Cap = serde_json::from_str(&buf).map_err(|_| PeerError::new("STALE_GEN", "corrupt capability file"))?;
    if !constant_time_eq(cap.aca_version.as_bytes(), env!("CARGO_PKG_VERSION").as_bytes()) {
        return Err(PeerError::new(
            "VERSION_MISMATCH",
            format!("capability version {} does not match {}", cap.aca_version, env!("CARGO_PKG_VERSION")),
        ));
    }
    if cap.token.is_empty() || !constant_time_eq(cap.sid.as_bytes(), sid.as_bytes()) || cap.run_gen != run_gen {
        return Err(PeerError::new("STALE_GEN", "capability does not match active session generation"));
    }
    if let Some(tok) = env_token.filter(|t| !t.is_empty())
        && !constant_time_eq(cap.token.as_bytes(), tok.as_bytes())
    {
        return Err(PeerError::new("STALE_GEN", "launch instance token does not match capability"));
    }
    Ok(cap)
}
