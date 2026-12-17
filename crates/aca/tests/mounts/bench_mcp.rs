//! Standalone fixture for benchmark.rs. Both test clients send compact JSON with numeric ids.
use std::io::{BufRead, Write};
use std::time::Duration;

fn main() {
    let mut memory = vec![0u8; 16 * 1024 * 1024];
    for byte in memory.iter_mut().step_by(4096) {
        *byte = 1;
    }
    let pid = std::process::id();
    let cwd = std::env::current_dir().unwrap();
    let log = std::env::current_exe().unwrap().with_file_name("starts");
    let mut file = std::fs::OpenOptions::new().create(true).append(true).open(log).unwrap();
    file.write_all(format!("{pid}\n").as_bytes()).unwrap();
    let tools = (0..10).map(|i| format!(r#"{{"name":"tool_{i}","inputSchema":{{"type":"object"}}}}"#)).collect::<Vec<_>>().join(",");
    for line in std::io::stdin().lock().lines() {
        let line = line.unwrap();
        let Some((_, tail)) = line.split_once(r#""id":"#) else { continue };
        let id: u64 = tail.split([',', '}']).next().unwrap().parse().unwrap();
        let result = if line.contains(r#""method":"initialize""#) {
            r#"{"protocolVersion":"2025-11-25","serverInfo":{"name":"bench","version":"1"},"capabilities":{"tools":{}}}"#.to_owned()
        } else if line.contains(r#""method":"tools/list""#) {
            format!(r#"{{"tools":[{tools}]}}"#)
        } else {
            assert!(line.contains(r#""method":"tools/call""#));
            std::thread::sleep(Duration::from_millis(50));
            let reply = format!("{} {}", pid, cwd.display());
            format!(r#"{{"content":[{{"type":"text","text":{reply:?}}}]}}"#)
        };
        std::hint::black_box(&memory);
        println!(r#"{{"jsonrpc":"2.0","id":{id},"result":{result}}}"#);
    }
}
