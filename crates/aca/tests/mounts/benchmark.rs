//! Run with cargo test -p aca --test e2e mounts::benchmark -- --nocapture
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Barrier;
use std::thread;
use std::time::Duration;

use crate::{GwConn, Sandbox, git, write};

const IDLE_MS: u64 = 750;

struct Bench {
    sb: Sandbox,
    sessions: Vec<(String, PathBuf)>,
    config: String,
    summary: String,
}

impl Bench {
    fn new() -> Self {
        let sb = Sandbox::new("mount-bench").expect("tmux required");
        let bin = sb.home.join("bench-mcp");
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/mounts/bench_mcp.rs");
        assert!(
            Command::new("rustc")
                .args(["--edition=2024", "-C", "codegen-units=2"])
                .arg(src)
                .arg("-o")
                .arg(&bin)
                .status()
                .unwrap()
                .success()
        );
        let cfg = sb.home.join("config/config.toml");
        let config = format!("{}\n[mcps.bench]\ncommand={bin:?}\nglobal=true\n", fs::read_to_string(&cfg).unwrap());
        write(&cfg, &format!("{config}via='direct'\n"));
        let repo = sb.home.join("proj");
        git(&repo, &["init", "-q"]);
        git(&repo, &["commit", "--allow-empty", "-qm", "base"]);
        let mut sessions = vec![];
        for i in 1..=3 {
            let wt = sb.home.join(format!("wt-{i}"));
            git(&repo, &["worktree", "add", "-q", "--detach", wt.to_str().unwrap(), "HEAD"]);
            let root = wt.canonicalize().unwrap();
            for _ in 0..4 {
                let id = sb.aca(&["new", "fake", wt.to_str().unwrap()]);
                sessions.push((id, root.clone()));
            }
        }
        Self { sb, sessions, config, summary: String::new() }
    }

    fn connect(&self, scope: &str, lazy: bool) -> Vec<GwConn> {
        let direct = scope == "direct";
        let idle = if scope == "session" { 0 } else { 1 };
        let config = if direct {
            format!("{}via='direct'\n", self.config)
        } else {
            format!("{}via='gateway'\nscope='{scope}'\nlazy={lazy}\nidle_minutes={idle}\n", self.config)
        };
        write(&self.sb.home.join("config/config.toml"), &config);
        write(&self.sb.home.join("starts"), "");
        let digest = aca_core::mount::mcp_spec_digest(&aca_core::config::parse(&config).mcps["bench"]);
        self.sessions
            .iter()
            .map(|(id, _)| {
                let mut cmd = GwConn::v2_cmd(&self.sb, id);
                if direct {
                    GwConn::start(cmd.args(["mcp", "exec", "bench", "--digest", &digest]))
                } else {
                    cmd.env("ACA_GATEWAY_IDLE_UNIT_MS", IDLE_MS.to_string());
                    GwConn::connect(cmd, id)
                }
            })
            .collect()
    }

    fn started(&self) -> Vec<u32> {
        fs::read_to_string(self.sb.home.join("starts")).unwrap().lines().map(|s| s.parse().unwrap()).collect()
    }

    fn gateway(&self) -> u32 {
        fs::read_to_string(self.sb.home.join("state/gateway/gw.pid")).unwrap().trim().parse().unwrap()
    }

    fn sample(&mut self, label: &str, clients: &[GwConn], expected: usize, starts: usize) {
        let direct = label == "direct";
        let gateway = (!direct).then(|| self.gateway());
        let ids: Vec<_> = clients.iter().map(|c| c.child.id()).collect();
        let mut totals = [(0, 0u64); 4];
        let mut downstream = BTreeSet::new();
        let ps = Command::new("ps").args(["-A", "-o", "pid,ppid,rss,comm"]).output().unwrap();
        assert!(ps.status.success());
        println!("\n{label} | role PID PPID RSS(KiB) COMM");
        for line in String::from_utf8_lossy(&ps.stdout).lines().skip(1) {
            let mut fields = line.split_whitespace();
            let pid: u32 = fields.next().unwrap().parse().unwrap();
            let ppid: u32 = fields.next().unwrap().parse().unwrap();
            let rss: u64 = fields.next().unwrap().parse().unwrap();
            let comm = fields.collect::<Vec<_>>().join(" ");
            let role = if Some(pid) == gateway {
                0
            } else if !direct && ids.contains(&pid) {
                1
            } else if direct && ids.contains(&pid) || Some(ppid) == gateway {
                if comm.ends_with("bench-mcp") { 2 } else { 3 }
            } else {
                continue;
            };
            println!("{} {pid} {ppid} {rss} {comm}", ["gateway", "relay", "downstream", "plugin"][role]);
            if role == 2 {
                assert!(rss >= 16 * 1024, "touched buffer missing: {line}");
                downstream.insert(pid);
            }
            totals[role].0 += 1;
            totals[role].1 += rss;
        }
        let log = self.started();
        assert_eq!(log.len(), starts, "{label}: startups {log:?}");
        assert_eq!(totals.map(|(n, _)| n), [usize::from(!direct), if direct { 0 } else { ids.len() }, expected, 0], "{label}");
        assert!(downstream.iter().all(|pid| log.contains(pid)));
        self.summary.push_str(&format!("| {label} | {starts} |"));
        for (n, kib) in totals {
            self.summary.push_str(&format!(" {n} / {kib} / {:.2} |", kib as f64 / 1024.0));
        }
        self.summary.push('\n');
    }

    fn wait_for_downstreams(&self, n: usize) {
        let starts = self.started();
        let pids = starts.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
        assert!(
            self.sb.until(|| {
                let ps = Command::new("ps").args(["-p", &pids, "-o", "pid="]).output().unwrap();
                String::from_utf8(ps.stdout).unwrap().split_whitespace().count() == n
            }),
            "expected {n} survivors from {starts:?}"
        );
    }

    fn call(&self, client: &mut GwConn, index: usize) -> u32 {
        let reply = client.call(3, "bench__tool_0");
        let (pid, cwd) = reply.split_once(' ').unwrap();
        let pid = pid.parse().unwrap();
        assert!(self.started().contains(&pid));
        assert_eq!(Path::new(cwd), self.sessions[index].1);
        pid
    }
}

fn discover(clients: &mut [GwConn], prefix: &str) {
    assert_eq!(clients.len(), 12);
    let barrier = Barrier::new(12);
    let tools: Vec<_> = (0..10).map(|i| format!("{prefix}tool_{i}")).collect();
    thread::scope(|sc| {
        for client in clients {
            sc.spawn(|| {
                barrier.wait();
                assert_eq!(client.tools(), tools);
            });
        }
    });
}

fn close(clients: Vec<GwConn>) {
    clients.into_iter().for_each(GwConn::close);
}

#[test]
fn twelve_sessions_three_worktrees() {
    let mut bench = Bench::new();
    let mut clients = bench.connect("direct", false);
    discover(&mut clients, "");
    bench.sample("direct", &clients, 12, 12);
    close(clients);
    bench.wait_for_downstreams(0);

    bench.sb.aca(&["plugin", "install", "aca.gateway"]);
    let mut clients = bench.connect("project", false);
    discover(&mut clients, "bench__");
    let gateway = bench.gateway();
    bench.sample("project", &clients, 3, 3);
    let mut projects = BTreeSet::new();
    for i in [0, 4, 8] {
        projects.insert(bench.call(&mut clients[i], i));
    }
    assert_eq!(projects.len(), 3);
    bench.wait_for_downstreams(0);
    bench.sample("project idle", &clients, 0, 3);
    close(clients);

    let mut clients = bench.connect("shared", false);
    discover(&mut clients, "bench__");
    bench.sample("shared", &clients, 1, 1);
    let reply = clients[0].call(3, "bench__tool_0");
    assert_eq!(reply.split_once(' ').unwrap().0, bench.started()[0].to_string());
    bench.wait_for_downstreams(0);
    bench.sample("shared idle", &clients, 0, 1);
    close(clients);

    let schemas = bench.sb.home.join("state/gateway/schemas");
    fs::remove_dir_all(&schemas).unwrap();
    let mut clients = bench.connect("project", true);
    discover(&mut clients, "bench__");
    bench.sample("lazy A cold", &clients, 3, 3);
    assert_eq!(fs::read_dir(&schemas).unwrap().count(), 3);
    bench.sb.aca(&["mcp", "stop", "--all"]);
    bench.wait_for_downstreams(0);
    bench.sample("lazy A stop", &clients, 0, 3);
    close(clients);

    let mut clients = bench.connect("project", true);
    discover(&mut clients, "bench__");
    bench.sample("lazy B hot", &clients, 0, 0);
    bench.call(&mut clients[0], 0);
    bench.sample("lazy B wt-1 call", &clients, 1, 1);
    bench.wait_for_downstreams(0);
    bench.sample("lazy B idle", &clients, 0, 1);
    close(clients);

    let mut clients = bench.connect("session", false);
    discover(&mut clients, "bench__");
    bench.sample("session", &clients, 12, 12);
    thread::sleep(Duration::from_millis(2 * IDLE_MS));
    bench.sample("session idle=0", &clients, 12, 12);
    bench.sb.aca(&["mcp", "stop", "--session", &bench.sessions[0].0]);
    bench.wait_for_downstreams(11);
    bench.sample("session stop one", &clients, 11, 12);
    bench.sb.aca(&["archive", &bench.sessions[1].0]);
    bench.wait_for_downstreams(10);
    clients.remove(1).close();
    bench.sample("session revoke one", &clients, 10, 12);
    close(clients);
    bench.wait_for_downstreams(0);
    bench.sample("session disconnected", &[], 0, 12);
    assert_eq!(bench.gateway(), gateway);
    bench.sb.aca(&["plugin", "gateway", "stop"]);
    println!(
        "\nProcesses / KiB / MiB\n| Scenario | Spawns | Gateway | Relays | Downstream | Plugin commands |\n|---|---:|---:|---:|---:|---:|\n{}",
        bench.summary
    );
}
