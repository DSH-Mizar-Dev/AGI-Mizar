//! Run the OpenCode probe against the local shared service.
//!
//! The password is never accepted on the command line: it comes from the
//! service registration, or from an environment variable when `--url` names a
//! standalone server.

use std::collections::BTreeMap;
use std::process::ExitCode;
use std::time::Duration;

use agi_engine_opencode::permission::Decision;
use agi_engine_opencode::projection::{self, SeqMode};
use agi_engine_opencode::{ProbeConfig, ProbeReport, Service};
use serde_json::{json, Value};

const USAGE: &str = "\
opencode-probe

Creates a scratch OpenCode session, asks for one shell command, answers the
permission request, and checks the seq/turn projection. It never reads an
existing session.

USAGE:
  opencode-probe [--url <url>] [--password-env <var>] [--decision once|reject]
                 [--seq timestamp|ordinal] [--keep] [--json]
                 [--permission-timeout <secs>] [--turn-timeout <secs>]
                 [--inspect <session-id>]

OPTIONS:
  --url <url>            Use an explicit server instead of the shared service.
  --password-env <var>   Read the password from this environment variable
                         (default: OPENCODE_PASSWORD). Only with --url.
  --decision <decision>  Answer the permission with once (default) or reject.
  --seq <mode>           timestamp (default) or ordinal.
  --keep                 Keep the scratch session and directory for inspection.
  --json                 Print only the JSON report.
  --inspect <id>         Read one existing session and project it; no writes.
  --permission-timeout   Seconds to wait for a permission (default: 60).
  --turn-timeout         Seconds to wait for a turn to end (default: 180).
  -h, --help             Print this help.
";

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_writer(std::io::stderr)
        .init();

    let args = match Args::parse(std::env::args().skip(1)) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("{error}\n\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    if args.help {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }

    let mut config = args.config;
    if config.url.is_some() {
        let name = args.password_env;
        match std::env::var(&name) {
            Ok(password) if !password.is_empty() => config.password = Some(password),
            _ => {
                eprintln!("--url requires a password in ${name}");
                return ExitCode::FAILURE;
            }
        }
    } else if args.password_env != "OPENCODE_PASSWORD" {
        eprintln!("--password-env only applies with --url");
        return ExitCode::FAILURE;
    }

    if let Some(session_id) = args.inspect {
        return inspect(&config, &session_id, args.json).await;
    }

    match agi_engine_opencode::probe::run(config).await {
        Ok(report) => {
            if args.json {
                match serde_json::to_string_pretty(&report) {
                    Ok(text) => println!("{text}"),
                    Err(error) => eprintln!("could not render the report: {error}"),
                }
            } else {
                print_human(&report);
                match serde_json::to_string_pretty(&report) {
                    Ok(text) => println!("\nJSON report:\n{text}"),
                    Err(error) => eprintln!("could not render the report: {error}"),
                }
            }
            if report.passed() {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(error) => {
            eprintln!("probe failed: {error:#}");
            ExitCode::FAILURE
        }
    }
}

async fn inspect(config: &ProbeConfig, session_id: &str, json_output: bool) -> ExitCode {
    let raw = session_id.strip_prefix("opencode:").unwrap_or(session_id);
    let service = match Service::discover(config.url.clone(), config.password.clone()) {
        Ok(service) => service,
        Err(error) => {
            eprintln!("could not discover the OpenCode service: {error}");
            return ExitCode::FAILURE;
        }
    };
    let messages = match service.messages(raw).await {
        Ok(messages) => messages,
        Err(error) => {
            eprintln!("could not read {raw}: {error}");
            return ExitCode::FAILURE;
        }
    };
    let projection = projection::project(&messages, config.seq_mode);
    let mut types: BTreeMap<String, usize> = BTreeMap::new();
    for message in &messages {
        let kind = message
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("?")
            .to_string();
        *types.entry(kind).or_insert(0) += 1;
    }
    let preview: Vec<String> = projection
        .records
        .iter()
        .take(20)
        .map(|record| {
            let text = record
                .record
                .text
                .as_deref()
                .map(|text| text.chars().take(80).collect::<String>())
                .unwrap_or_default();
            format!(
                "#{} turn={:?} step={:?} {:?} {}",
                record.record.seq, record.record.turn, record.record.step, record.record.kind, text
            )
        })
        .collect();
    let report = json!({
        "session": raw,
        "seq": config.seq_mode.as_str(),
        "messages": projection.messages,
        "turns": projection.turns,
        "records": projection.records.len(),
        "unknown_types": projection.unknown_types,
        "skipped_parts": projection.skipped_parts,
        "types": types,
        "record_preview": preview,
    });
    if json_output {
        match serde_json::to_string_pretty(&report) {
            Ok(text) => println!("{text}"),
            Err(error) => eprintln!("could not render the inspection: {error}"),
        }
    } else {
        println!(
            "session {raw} · {} messages · {} turns · {} records · seq={}",
            projection.messages,
            projection.turns,
            projection.records.len(),
            config.seq_mode.as_str()
        );
        println!("types: {:?}", types);
        if !projection.unknown_types.is_empty() {
            println!("unknown types: {}", projection.unknown_types.join(", "));
        }
        if projection.skipped_parts > 0 {
            println!("skipped assistant parts: {}", projection.skipped_parts);
        }
        println!();
        for line in &preview {
            println!("  {line}");
        }
    }
    ExitCode::SUCCESS
}

fn print_human(report: &ProbeReport) {
    println!(
        "OpenCode probe — {} at {}",
        report.version, report.service_url
    );
    println!(
        "session {} in {} (kept={})",
        report.session_id, report.directory, report.kept
    );
    println!(
        "seq={} · {} turns · {} records · {} messages",
        report.seq_mode, report.turns, report.records, report.messages
    );
    println!();
    for check in &report.checks {
        let mark = if check.pass { "PASS" } else { "FAIL" };
        println!("{mark}  {:<28} {}", check.name, check.detail);
    }
    println!();
    println!(
        "permission: asked={} mapped={} replied={} decision={} pendingSeen={}",
        report.permission.asked,
        report.permission.mapped,
        report.permission.replied,
        report.permission.decision,
        report.permission.pending_seen
    );
    for request in &report.permission.requests {
        println!(
            "  {}  {}  {}",
            request.request_id, request.action, request.title
        );
    }
    if !report.notes.is_empty() {
        println!();
        println!("notes:");
        for note in &report.notes {
            println!("  - {note}");
        }
    }
    if !report.record_preview.is_empty() {
        println!();
        println!("records:");
        for record in &report.record_preview {
            println!("  {record}");
        }
    }
}

struct Args {
    config: ProbeConfig,
    json: bool,
    help: bool,
    password_env: String,
    inspect: Option<String>,
}

impl Args {
    fn parse(mut args: impl Iterator<Item = String>) -> Result<Self, String> {
        let mut config = ProbeConfig::default();
        let mut json = false;
        let mut help = false;
        let mut password_env = "OPENCODE_PASSWORD".to_string();
        let mut inspect = None;
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--url" => {
                    config.url = Some(next_value(&mut args, "--url")?);
                }
                "--password-env" => {
                    password_env = next_value(&mut args, "--password-env")?;
                }
                "--inspect" => {
                    inspect = Some(next_value(&mut args, "--inspect")?);
                }
                "--decision" => {
                    config.decision = match next_value(&mut args, "--decision")?.as_str() {
                        "once" => Decision::Once,
                        "reject" => Decision::Reject,
                        other => {
                            return Err(format!("--decision must be once or reject, not {other:?}"))
                        }
                    };
                }
                "--seq" => {
                    config.seq_mode = match next_value(&mut args, "--seq")?.as_str() {
                        "timestamp" => SeqMode::Timestamp,
                        "ordinal" => SeqMode::Ordinal,
                        other => {
                            return Err(format!(
                                "--seq must be timestamp or ordinal, not {other:?}"
                            ))
                        }
                    };
                }
                "--keep" => config.keep = true,
                "--json" => json = true,
                "--permission-timeout" => {
                    config.permission_timeout = seconds(&mut args, "--permission-timeout")?;
                }
                "--turn-timeout" => {
                    config.turn_timeout = seconds(&mut args, "--turn-timeout")?;
                }
                "-h" | "--help" => help = true,
                other => return Err(format!("unknown argument {other:?}")),
            }
        }
        Ok(Self {
            config,
            json,
            help,
            password_env,
            inspect,
        })
    }
}

fn next_value(args: &mut impl Iterator<Item = String>, name: &str) -> Result<String, String> {
    args.next().ok_or_else(|| format!("{name} needs a value"))
}

fn seconds(args: &mut impl Iterator<Item = String>, name: &str) -> Result<Duration, String> {
    let value = next_value(args, name)?;
    let seconds: u64 = value
        .parse()
        .map_err(|_| format!("{name} must be a whole number of seconds, not {value:?}"))?;
    if seconds == 0 {
        return Err(format!("{name} must be greater than zero"));
    }
    Ok(Duration::from_secs(seconds))
}
