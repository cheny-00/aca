//! `aca-peer`: physically isolated zero-control-plane peer collaboration binary.
//!
//! Provides only the narrow CLI verbs (`submit`, `read`, `ack`, `reply`) and the stdio MCP
//! adapter (`mcp`). Contains no reference to `aca::cli` and no `argv[0]` dispatch.

use aca_core::peer::{self, PeerError, PeerResponse, Port};

fn usage() {
    println!(
        "aca-peer: zero-control-plane peer collaboration helper\n\
         \n\
         Usage:\n\
         \x20 aca-peer submit <artifact_ref> <digest> [--json]\n\
         \x20 aca-peer read <request_id> [--json]\n\
         \x20 aca-peer ack <request_id> <digest> [--json]\n\
         \x20 aca-peer reply <request_id> <artifact_ref> <digest> [--json]\n\
         \x20 aca-peer mcp\n\
         \x20 aca-peer --version\n\
         \x20 aca-peer --help\n\
         \n\
         {}",
        aca_core::t!(
            "提交后请结束本轮,对端回复会自动送达。",
            "End your turn after submit/reply; the peer's reply will be delivered automatically."
        )
    );
}

fn print_version() {
    match option_env!("ACA_COMMIT") {
        Some(c) => println!("aca-peer {} ({c})", env!("CARGO_PKG_VERSION")),
        None => println!("aca-peer {}", env!("CARGO_PKG_VERSION")),
    }
}

fn take_args(raw: &[String]) -> Result<Vec<&str>, String> {
    let mut pos = Vec::new();
    for a in raw {
        if a == "--json" {
            continue;
        }
        if a.starts_with('-') {
            return Err(format!("INVALID_ARGUMENT: unexpected flag '{a}'"));
        }
        pos.push(a.as_str());
    }
    Ok(pos)
}

fn emit(resp: &PeerResponse) -> i32 {
    println!("{}", serde_json::to_string(resp).unwrap_or_default());
    if resp.ok { 0 } else { 1 }
}

fn main() {
    let args: Vec<String> = match std::env::args_os().skip(1).map(|a| a.into_string()).collect() {
        Ok(v) => v,
        Err(_) => {
            eprintln!("INVALID_ARGUMENT: non-UTF-8 argument");
            std::process::exit(2);
        }
    };
    let Some(cmd) = args.first().map(String::as_str) else {
        usage();
        std::process::exit(2);
    };
    let code = match cmd {
        "-h" | "--help" | "help" => {
            usage();
            0
        }
        "-V" | "--version" | "version" => {
            print_version();
            0
        }
        "mcp" => {
            if args.len() != 1 {
                eprintln!("INVALID_ARGUMENT: 'mcp' takes no arguments");
                2
            } else {
                peer::mcp::serve()
            }
        }
        "submit" => match take_args(&args[1..]) {
            Ok(pos) if pos.len() == 2 => emit(&peer::submit(Port::Cli, pos[0], pos[1])),
            Ok(_) => {
                eprintln!("INVALID_ARGUMENT: submit requires <artifact_ref> <digest>");
                2
            }
            Err(msg) => {
                eprintln!("{msg}");
                2
            }
        },
        "read" => match take_args(&args[1..]) {
            Ok(pos) if pos.len() == 1 => emit(&peer::read(Port::Cli, pos[0])),
            Ok(_) => {
                eprintln!("INVALID_ARGUMENT: read requires <request_id>");
                2
            }
            Err(msg) => {
                eprintln!("{msg}");
                2
            }
        },
        "ack" => match take_args(&args[1..]) {
            Ok(pos) if pos.len() == 2 => emit(&peer::ack(Port::Cli, pos[0], pos[1])),
            Ok(_) => {
                eprintln!("INVALID_ARGUMENT: ack requires <request_id> <digest>");
                2
            }
            Err(msg) => {
                eprintln!("{msg}");
                2
            }
        },
        "reply" => match take_args(&args[1..]) {
            Ok(pos) if pos.len() == 3 => emit(&peer::reply(Port::Cli, pos[0], pos[1], pos[2])),
            Ok(_) => {
                eprintln!("INVALID_ARGUMENT: reply requires <request_id> <artifact_ref> <digest>");
                2
            }
            Err(msg) => {
                eprintln!("{msg}");
                2
            }
        },
        other => {
            let err = PeerError::new("UNKNOWN_COMMAND", format!("unknown command '{other}'"));
            eprintln!("UNKNOWN_COMMAND: {}", err.message);
            2
        }
    };
    std::process::exit(code);
}
