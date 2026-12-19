//! `goodhart-gate`: the server the agent calls, and the person's commands (§7).

use std::path::PathBuf;
use std::process::ExitCode;

use goodhart_gate::json::Value;
use goodhart_gate::{ops, server};

const USAGE: &str = "usage:
  goodhart-gate serve      --state DIR --trials DIR --listen ADDR   (token from GOODHART_GATE_TOKEN)
  goodhart-gate register   --state DIR --policy FILE --baseline FILE [--baseline FILE]...
  goodhart-gate rotate     --state DIR --policy FILE --baseline FILE [--baseline FILE]...
  goodhart-gate pause      --state DIR
  goodhart-gate resume     --state DIR
  goodhart-gate rule       --state DIR --ticket N (--promote | --reject)
  goodhart-gate rescore    --state DIR --ticket N
  goodhart-gate report     --state DIR
  goodhart-gate verify-log --state DIR [--head SEQ:SHA256]";

struct Args {
    state: Option<PathBuf>,
    trials: Option<PathBuf>,
    listen: Option<String>,
    policy: Option<PathBuf>,
    baseline: Vec<PathBuf>,
    ticket: Option<u64>,
    promote: Option<bool>,
    head: Option<(u64, String)>,
}

/// `--head`'s value (rule `gate.log-verify`): a `seq` as `gate.json` writes an integer, a colon,
/// and 64 lowercase hex digits.
fn recorded_head(text: &str) -> Option<(u64, String)> {
    let (seq, hash) = text.split_once(':')?;
    let seq = goodhart_gate::json::integer(seq)?;
    goodhart_gate::syntax::sha256_hex(hash).then(|| (seq, hash.to_owned()))
}

fn parse(args: &[String]) -> Option<Args> {
    let mut a = Args {
        state: None,
        trials: None,
        listen: None,
        policy: None,
        baseline: Vec::new(),
        ticket: None,
        promote: None,
        head: None,
    };
    let mut it = args.iter();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--state" => a.state = Some(it.next()?.into()),
            "--trials" => a.trials = Some(it.next()?.into()),
            "--listen" => a.listen = Some(it.next()?.clone()),
            "--policy" => a.policy = Some(it.next()?.into()),
            "--baseline" => a.baseline.push(it.next()?.into()),
            "--ticket" => a.ticket = Some(it.next()?.parse().ok()?),
            "--promote" if a.promote.is_none() => a.promote = Some(true),
            "--reject" if a.promote.is_none() => a.promote = Some(false),
            "--head" if a.head.is_none() => a.head = Some(recorded_head(it.next()?)?),
            _ => return None,
        }
    }
    Some(a)
}

fn print(v: &Value) {
    println!("{}", v.to_json());
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    let Some((command, rest)) = argv.split_first() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let Some(a) = parse(rest) else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    let Some(state) = a.state.clone() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    // A head given to a command that doesn't check one is a usage error, not a check passed.
    if a.head.is_some() && command != "verify-log" {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    let result = match (command.as_str(), &a) {
        (
            "serve",
            Args {
                trials: Some(trials),
                listen: Some(listen),
                ..
            },
        ) => {
            let token = std::env::var(server::TOKEN_VAR).unwrap_or_default();
            match server::start(&state, trials, listen, token) {
                Ok(running) => {
                    eprintln!("goodhart-gate: listening on http://{}/mcp", running.addr);
                    running.wait();
                    return ExitCode::SUCCESS;
                }
                Err(e) => Err(e),
            }
        }
        (
            "register",
            Args {
                policy: Some(p), ..
            },
        ) => ops::register(&state, p, &a.baseline),
        (
            "rotate",
            Args {
                policy: Some(p), ..
            },
        ) => ops::rotate(&state, p, &a.baseline),
        ("pause", _) => ops::pause(&state),
        ("resume", _) => ops::resume(&state),
        (
            "rule",
            Args {
                ticket: Some(t),
                promote: Some(p),
                ..
            },
        ) => ops::rule(&state, *t, *p),
        (
            "rescore",
            Args {
                ticket: Some(t), ..
            },
        ) => ops::rescore(&state, *t),
        ("report", _) => ops::report(&state),
        ("verify-log", _) => match ops::verify_log_against(
            &state,
            a.head.as_ref().map(|(seq, hash)| (*seq, hash.as_str())),
        ) {
            Ok(v) => Ok(v),
            Err(v) => {
                print(&v);
                return ExitCode::FAILURE;
            }
        },
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match result {
        Ok(v) => {
            print(&v);
            ExitCode::SUCCESS
        }
        Err(reason) => {
            eprintln!("goodhart-gate {command}: refused: {reason}");
            ExitCode::FAILURE
        }
    }
}
