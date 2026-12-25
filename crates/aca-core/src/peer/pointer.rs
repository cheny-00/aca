use std::ffi::CString;
use std::fs::File;
use std::io::Read;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use sha2::{Digest, Sha256};

use super::PeerError;
use super::cap::constant_time_eq;

pub const MAX_POINTER_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedArtifact {
    pub rel_path: String,
    pub digest: String,
    pub content: String,
}

/// Parses a single-line `<rel_path> <64-hex>` artifact pointer (allowing at most one trailing LF).
pub fn parse_pointer_line(line: &str) -> Result<(&str, &str), PeerError> {
    let trimmed = line.strip_suffix('\n').unwrap_or(line);
    if trimmed.contains(['\n', '\r', '\0']) {
        return Err(PeerError::new("INVALID_POINTER", "pointer line must be a single line without control characters"));
    }
    let Some((rel, digest)) = trimmed.split_once(' ') else {
        return Err(PeerError::new("INVALID_POINTER", "pointer line must contain exactly one ASCII space"));
    };
    if digest.contains(' ') {
        return Err(PeerError::new("INVALID_POINTER", "pointer line must contain exactly one ASCII space"));
    }
    validate_rel_path(rel)?;
    validate_digest(digest)?;
    Ok((rel, digest))
}

pub fn validate_rel_path(rel: &str) -> Result<Vec<&str>, PeerError> {
    if rel.is_empty() || rel.starts_with('/') || rel.ends_with('/') {
        return Err(PeerError::new("INVALID_POINTER", "artifact path must be a non-empty relative path"));
    }
    if !rel.bytes().all(|b| (0x21..=0x7E).contains(&b) && b != b'\\') {
        return Err(PeerError::new("INVALID_POINTER", "artifact path must use printable ASCII without whitespace or backslashes"));
    }
    let mut parts = Vec::new();
    for seg in rel.split('/') {
        if seg.is_empty() || seg == "." || seg == ".." {
            return Err(PeerError::new("INVALID_POINTER", "artifact path must not contain empty, '.' or '..' segments"));
        }
        parts.push(seg);
    }
    Ok(parts)
}

pub fn validate_digest(digest: &str) -> Result<(), PeerError> {
    if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
        return Err(PeerError::new("INVALID_POINTER", "digest must be 64 lowercase hex characters"));
    }
    Ok(())
}

fn open_dir_root(dir: &Path) -> Result<OwnedFd, PeerError> {
    let cpath = CString::new(dir.as_os_str().as_bytes())
        .map_err(|_| PeerError::new("INVALID_POINTER", "base directory contains NUL"))?;
    let fd = unsafe { libc::open(cpath.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(PeerError::new("INVALID_POINTER", "base directory is inaccessible"));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn openat_nofollow(parent: &OwnedFd, segment: &str, is_dir: bool) -> Result<OwnedFd, PeerError> {
    let cseg = CString::new(segment.as_bytes())
        .map_err(|_| PeerError::new("INVALID_POINTER", "path segment contains NUL"))?;
    let mut flags = libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_CLOEXEC;
    if is_dir {
        flags |= libc::O_DIRECTORY;
    } else {
        flags |= libc::O_NONBLOCK;
    }
    let fd = unsafe { libc::openat(parent.as_raw_fd(), cseg.as_ptr(), flags) };
    if fd < 0 {
        return Err(PeerError::new("INVALID_POINTER", "artifact path rejected or inaccessible"));
    }
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Parses and verifies a single-line `<rel_path> <64-hex>` artifact pointer against `base_dir`.
pub fn verify_pointer_line(base_dir: &Path, line: &str) -> Result<VerifiedArtifact, PeerError> {
    let (rel_path, expected_digest) = parse_pointer_line(line)?;
    verify_artifact(base_dir, rel_path, expected_digest)
}

pub fn verify_artifact(base_dir: &Path, rel_path: &str, expected_digest: &str) -> Result<VerifiedArtifact, PeerError> {
    let segments = validate_rel_path(rel_path)?;
    validate_digest(expected_digest)?;
    let mut cur = open_dir_root(base_dir)?;
    for seg in &segments[..segments.len() - 1] {
        cur = openat_nofollow(&cur, seg, true)?;
    }
    let file_fd = openat_nofollow(&cur, segments[segments.len() - 1], false)?;
    let file = File::from(file_fd);
    let meta = file.metadata().map_err(|_| PeerError::new("INVALID_POINTER", "cannot stat artifact file"))?;
    if !meta.is_file() {
        return Err(PeerError::new("INVALID_POINTER", "artifact is not a regular file"));
    }
    if meta.nlink() != 1 {
        return Err(PeerError::new("INVALID_POINTER", "artifact must not have multiple hard links"));
    }
    if meta.len() > MAX_POINTER_BYTES as u64 {
        return Err(PeerError::new("INVALID_POINTER", "artifact exceeds 256 KiB limit"));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_POINTER_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|_| PeerError::new("INVALID_POINTER", "cannot read artifact file"))?;
    if buf.len() > MAX_POINTER_BYTES {
        return Err(PeerError::new("INVALID_POINTER", "artifact exceeds 256 KiB limit"));
    }
    if buf.contains(&0) {
        return Err(PeerError::new("INVALID_POINTER", "artifact must not contain NUL bytes"));
    }
    let content = String::from_utf8(buf).map_err(|_| PeerError::new("INVALID_POINTER", "artifact must be valid UTF-8"))?;
    let digest = format!("{:x}", Sha256::digest(content.as_bytes()));
    if !constant_time_eq(digest.as_bytes(), expected_digest.as_bytes()) {
        return Err(PeerError::new("DIGEST_MISMATCH", "artifact SHA-256 digest does not match"));
    }
    Ok(VerifiedArtifact { rel_path: rel_path.to_string(), digest, content })
}
