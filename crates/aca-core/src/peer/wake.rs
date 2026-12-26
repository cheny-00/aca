//! Post-commit sibling wake helper invoked by `aca-peer` after `submit` / `reply` succeeds.
//!
//! Spawns sibling `aca inbox peer-wake <request_id>` with null stdio and inherited environment
//! (removing only the 5 caller-session identity variables, never `env_clear()`), waits up to
//! 5 seconds without killing on timeout (reaped by the background waiter thread), and records
//! sanitized diagnostics on the caller session without altering the G2 response or exit status.

use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::time::{Duration, Instant};

use crate::paths;

const WAKE_TIMEOUT: Duration = Duration::from_secs(5);

const STRIPPED_ENV: [&str; 5] = [
    "ACA_SESSION_ID",
    "ACA_INSTANCE_TOKEN",
    "ACA_ATTEMPT_ID",
    "ACA_RUN_GEN",
    "ACA_ROUTER_SHIFT",
];

fn map_exit_code(code: Option<i32>) -> &'static str {
    match code {
        Some(10) => "wake_ticket_unavailable",
        Some(11) => "wake_registry_unavailable",
        Some(12) => "wake_pair_invalid",
        Some(13) => "wake_cage_closed",
        Some(14) => "wake_enqueue_failed",
        Some(15) => "wake_delivery_failed",
        _ => "wake_failed",
    }
}

fn sibling_aca_bin() -> Option<PathBuf> {
    let path = paths::aca_bin_path()?;
    let meta = std::fs::metadata(&path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if !meta.is_file() || (meta.permissions().mode() & 0o111 == 0) {
            return None;
        }
    }
    #[cfg(not(unix))]
    if !meta.is_file() {
        return None;
    }
    Some(path)
}

fn write_stderr_best_effort(line: &str) {
    let _ = writeln!(std::io::stderr(), "{line}");
}

fn record_failure(caller_sid: &str, effect: &str, error_class: &str, detail: &str) {
    let _ = crate::inbox::record_peer_wake_diag(caller_sid, effect, error_class);
    write_stderr_best_effort(&format!("aca-peer: wake failed ({error_class}): {detail}"));
}

fn wait_child_polling(caller_sid: &str, mut child: Child, timeout: Duration, spawn_err: &std::io::Error) {
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return,
            Ok(Some(status)) => {
                let cls = map_exit_code(status.code());
                record_failure(
                    caller_sid,
                    "none",
                    cls,
                    &format!("sibling aca peer-wake exited with {:?}", status.code()),
                );
                return;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    record_failure(
                        caller_sid,
                        "unknown",
                        "wake_timeout",
                        &format!("waiter thread spawn failed ({spawn_err}); sibling aca peer-wake timed out"),
                    );
                    return;
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(wait_err) => {
                record_failure(
                    caller_sid,
                    "none",
                    "wake_failed",
                    &format!("waiter thread spawn failed ({spawn_err}); try_wait failed: {wait_err}"),
                );
                return;
            }
        }
    }
}

/// Trigger sibling `aca inbox peer-wake <request_id>` after a committed `submit` or `reply`.
/// Never alters the caller's protocol response or stdout.
pub(crate) fn notify(caller_sid: &str, request_id: &str) {
    notify_with_timeout(caller_sid, request_id, WAKE_TIMEOUT);
}

fn notify_with_timeout(caller_sid: &str, request_id: &str, timeout: Duration) {
    let Some(bin) = sibling_aca_bin() else {
        record_failure(caller_sid, "none", "wake_missing_bin", "sibling aca binary missing or not executable");
        return;
    };
    let mut cmd = Command::new(&bin);
    cmd.args(["inbox", "peer-wake", request_id])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for key in STRIPPED_ENV {
        cmd.env_remove(key);
    }
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(err) => {
            let cls = if err.kind() == std::io::ErrorKind::NotFound {
                "wake_missing_bin"
            } else {
                "wake_failed"
            };
            record_failure(caller_sid, "none", cls, &format!("spawn failed: {err}"));
            return;
        }
    };
    let (tx, rx) = mpsc::channel();
    let (child_tx, child_rx) = mpsc::channel::<Child>();
    match std::thread::Builder::new().name("peer-wake-waiter".into()).spawn(move || {
        if let Ok(mut child) = child_rx.recv() {
            let res = child.wait();
            let _ = tx.send(res);
        }
    }) {
        Ok(_) => {
            let _ = child_tx.send(child);
            match rx.recv_timeout(timeout) {
                Ok(Ok(status)) if status.success() => {}
                Ok(Ok(status)) => {
                    let cls = map_exit_code(status.code());
                    record_failure(
                        caller_sid,
                        "none",
                        cls,
                        &format!("sibling aca peer-wake exited with {:?}", status.code()),
                    );
                }
                Ok(Err(err)) => {
                    record_failure(caller_sid, "none", "wake_failed", &format!("wait failed: {err}"));
                }
                Err(RecvTimeoutError::Timeout) => {
                    // Do not kill the child on timeout; the waiter thread continues waiting and reaps it on exit.
                    record_failure(caller_sid, "unknown", "wake_timeout", "sibling aca peer-wake timed out");
                }
                Err(RecvTimeoutError::Disconnected) => {
                    record_failure(caller_sid, "none", "wake_failed", "waiter channel disconnected");
                }
            }
        }
        Err(spawn_err) => {
            wait_child_polling(caller_sid, child, timeout, &spawn_err);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn peer_wake_exit_code_mapping_covers_all_classes() {
        assert_eq!(map_exit_code(Some(10)), "wake_ticket_unavailable");
        assert_eq!(map_exit_code(Some(11)), "wake_registry_unavailable");
        assert_eq!(map_exit_code(Some(12)), "wake_pair_invalid");
        assert_eq!(map_exit_code(Some(13)), "wake_cage_closed");
        assert_eq!(map_exit_code(Some(14)), "wake_enqueue_failed");
        assert_eq!(map_exit_code(Some(15)), "wake_delivery_failed");
        assert_eq!(map_exit_code(Some(1)), "wake_failed");
        assert_eq!(map_exit_code(None), "wake_failed");
        assert!(paths::with_aca_bin_for_test(None, sibling_aca_bin).is_none());
    }
}
