//! Live smoke test for the OpenCode engine adapter.
//!
//! Run it while OpenCode is running:
//!
//! ```sh
//! cargo run -p agi-engine-opencode --example adapter-smoke
//! ```
//!
//! It creates one scratch session in a temporary directory, asks for a one-word
//! reply, waits for the projected turn end, prints the records, then archives
//! the session. It does not read an existing session.

use std::time::Duration;

use agi_engine::{Answer, Engine, EngineEvent};
use agi_engine_opencode::{OpenCodeConfig, OpenCodeEngine};
use agi_protocol::domain::InteractionKind;
use agi_protocol::domain::RecordKind;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let engine = OpenCodeEngine::new(OpenCodeConfig::default());
    for _ in 0..50 {
        if engine.status().0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!("status: {:?}", engine.status());

    let sessions = engine.sessions().await?;
    println!("existing sessions: {}", sessions.len());
    let models = engine.models().await?;
    println!("chat models: {}", models.len());
    let permissions = engine.permissions().await?;
    println!(
        "permission presets: {:?}",
        permissions
            .iter()
            .map(|preset| &preset.id)
            .collect::<Vec<_>>()
    );

    let dir = tempfile::tempdir()?;
    let key = engine
        .create(Some(dir.path().to_str().unwrap_or_default()))
        .await?;
    println!("scratch session: {key}");

    let mut events = engine.subscribe();
    engine
        .prompt(&key, "Reply with the single word OK. Do not use any tools.")
        .await?;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let mut saw_running = false;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("timed out waiting for the turn to end");
        }
        let event = tokio::time::timeout(remaining, events.recv()).await;
        let Ok(Ok(event)) = event else {
            anyhow::bail!("the event stream ended");
        };
        match event {
            EngineEvent::SessionUpdated(session) if session.key == key => {
                saw_running |= session.running;
                if saw_running && !session.running {
                    println!("turn ended (session edge)");
                    break;
                }
            }
            EngineEvent::RecordAppended { session, record }
                if session == key && record.kind == RecordKind::TurnEnd =>
            {
                println!("turn ended (record edge)");
                break;
            }
            _ => {}
        }
    }

    let records = engine.records(&key, 50, None).await?;
    println!("projected records: {}", records.len());
    for record in &records {
        println!(
            "  #{} turn={:?} {:?} {}",
            record.seq,
            record.turn,
            record.kind,
            record
                .text
                .as_deref()
                .map(|text| text.chars().take(70).collect::<String>())
                .unwrap_or_default()
        );
    }
    let stats = engine.stats(&key).await?;
    println!(
        "stats: turns={} steps={} input={} output={}",
        stats.turns, stats.steps, stats.input_tokens, stats.output_tokens
    );
    let activity = engine.activity(&key, 20).await?;
    println!(
        "activity entries: {} (first turn: {:?})",
        activity.len(),
        activity.first().and_then(|entry| entry.turn)
    );
    let usage = engine.usage(&key).await?;
    println!(
        "usage: context={:?} permission={:?}",
        usage.context, usage.permission_preset
    );
    let history = engine.usage_history().await?;
    println!("usage history days: {}", history.len());

    let frozen = engine.read_frozen_settings(&key).await?;
    println!(
        "frozen settings: {}/{} effort={:?} permission={}",
        frozen.provider, frozen.model, frozen.reasoning_effort, frozen.permission
    );
    let applied = engine.apply_frozen_settings(&key, &frozen).await?;
    println!(
        "applied settings: {}/{} permission={}",
        applied.provider, applied.model, applied.permission
    );
    let plan = engine.goal_plan(&key).await?;
    println!(
        "goal plan steps: {:?}",
        plan.plan.map(|plan| plan.steps.len())
    );

    // Approval round trip: ask for every tool, run one shell command, answer the
    // request through the same path a phone uses, and wait for the next end.
    engine.set_permission(&key, "ask").await?;
    engine
        .prompt(
            &key,
            "Use the shell tool to run exactly `printf adapter-ok` and report the output.",
        )
        .await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let mut approvals = 0;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            anyhow::bail!("timed out waiting for the approval turn");
        }
        match tokio::time::timeout(remaining, events.recv()).await {
            Ok(Ok(EngineEvent::InteractionRequested(interaction)))
                if interaction.session.as_ref() == Some(&key)
                    && interaction.kind == InteractionKind::Approval =>
            {
                approvals += 1;
                println!("approval {}: {}", interaction.id, interaction.title);
                engine
                    .answer(
                        &interaction.id,
                        Answer {
                            outcome: Some("allowed-once".to_string()),
                            answers: None,
                        },
                    )
                    .await?;
            }
            Ok(Ok(EngineEvent::RecordAppended { session, record }))
                if session == key && record.kind == RecordKind::TurnEnd =>
            {
                println!("approval turn ended");
                break;
            }
            Ok(Ok(_)) => {}
            Ok(Err(error)) => {
                println!("event receiver: {error}; continuing");
            }
            Err(_) => anyhow::bail!("timed out waiting for the approval turn"),
        }
    }
    println!("approvals answered: {approvals}");
    let records = engine.records(&key, 50, None).await?;
    println!("records after approval: {}", records.len());

    engine.archive(&key, true).await?;
    println!("archived the scratch session");
    Ok(())
}
