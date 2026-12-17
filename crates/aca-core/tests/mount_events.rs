//! Isolate the gateway socket from the user's ACA home.

use std::fs;
use std::os::unix::net::UnixListener;

use aca_core::session::{MountChange, notify_mount_change};
use aca_core::{gateway, paths};

#[test]
fn mount_events_only_invalidate_a_running_gateway_and_never_send_tokens() {
    let home = std::env::temp_dir().join(format!("aca-change-{}", paths::short_id()));
    paths::keep_in(home.clone());
    notify_mount_change(MountChange::PluginChanged { plugin: None });
    assert!(!gateway::dir().exists());

    fs::create_dir_all(gateway::dir()).unwrap();
    let socket = gateway::sock_path();
    let listener = UnixListener::bind(&socket).unwrap();
    listener.set_nonblocking(true).unwrap();
    for change in [
        MountChange::GroupChanged { group: "team".into() },
        MountChange::PluginChanged { plugin: Some("demo".into()) },
        MountChange::SessionRevoked { session: "id".into(), run_gen: 1, instance_token: "private".into() },
    ] {
        // Deliberately withhold the response to exercise best-effort dispatch.
        notify_mount_change(change);
        let (request, _) = listener.accept().unwrap();
        let msg: serde_json::Value = serde_json::from_reader(request).unwrap();
        assert_eq!(msg, serde_json::json!({"aca":"ctl", "cmd":"changed"}));
    }
    fs::remove_file(socket).unwrap();
    fs::remove_dir_all(home).unwrap();
}
