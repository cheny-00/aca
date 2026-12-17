//! Command dispatch and its shared help and completion tables.

mod cli;
mod complete;
mod help;

pub use cli::main as run;

// Run the real CLI and completions with a private registry, synthetic records and an empty tmux server.
#[cfg(test)]
fn isolated(test: impl FnOnce(aca_core::store::Store)) {
    use std::{env, fs, process::Command};

    if let Some(root) = env::var_os("ACA_TEST_CLI_HOME") {
        for key in ["HOME", "ACA_HOME", "PATH"] {
            assert_eq!(env::var_os(key).as_ref(), Some(&root));
        }
        test(aca_core::store::Store::open_scoped().unwrap());
        return;
    }
    let root = env::temp_dir().join(format!("aca-cli-{}", aca_core::paths::short_id()));
    fs::create_dir(&root).unwrap();
    std::os::unix::fs::symlink("/usr/bin/true", root.join("tmux")).unwrap();
    let output = Command::new(env::current_exe().unwrap())
        .args(["--exact", std::thread::current().name().unwrap(), "--test-threads=1", "--nocapture"])
        .env_clear()
        .env("ACA_TEST_CLI_HOME", &root)
        .env("ACA_HOME", &root)
        .env("HOME", &root)
        .env("PATH", &root)
        .env("ACA_BACKEND", "tmux")
        .env("ACA_LANG", "zh")
        .output()
        .unwrap();
    fs::remove_dir_all(root).unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
}
