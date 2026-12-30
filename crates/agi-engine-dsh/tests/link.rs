//! The DSH adapter against a simulated plugin.
//!
//! `serve` takes channels of text frames rather than a socket, so the whole link
//! can be exercised without a network: the test plays the plugin, and everything
//! between the handshake and a paged history is real code.
//!
//! These are the cases that cost a live host to discover in 0.8.x — the cut that
//! comes from a stream's opening frame, the page that is read below it, the
//! session list that has to be drawn the moment a plugin attaches.

use std::sync::Arc;
use std::time::Duration;

use agi_engine::{
    Engine, EngineError, EngineEvent, FrozenPromptSettings, GoalPlan, PromptMode,
    PromptTurnObservation,
};
use agi_engine_dsh::DshEngine;
use agi_protocol::domain::{AttachmentKind, PromptAttachment, RecordKind, SessionKey};
use agi_protocol::engine::EngineId;
use serde_json::{json, Value};
use tokio::sync::mpsc;

/// One test's worth of plumbing.
struct Harness {
    engine: Arc<DshEngine>,
    /// Frames the engine wants to send to the plugin.
    to_plugin: mpsc::Receiver<String>,
    /// Frames the test sends as the plugin.
    from_plugin: mpsc::Sender<String>,
    handle: tokio::task::JoinHandle<()>,
}

fn start() -> Harness {
    let engine = DshEngine::new("tok");
    let (in_tx, in_rx) = mpsc::channel::<String>(32);
    let (out_tx, out_rx) = mpsc::channel::<String>(32);
    let serving = Arc::clone(&engine);
    let handle = tokio::spawn(async move { serving.serve(in_rx, out_tx).await });
    Harness {
        engine,
        to_plugin: out_rx,
        from_plugin: in_tx,
        handle,
    }
}

impl Harness {
    async fn send(&self, frame: Value) {
        self.from_plugin.send(frame.to_string()).await.unwrap();
    }

    async fn hello(&self) {
        self.hello_with(&["session/list", "session/follow", "session/page"])
            .await;
    }

    async fn hello_with(&self, endpoints: &[&str]) {
        self.send(json!({
            "v": 1, "type": "hello", "token": "tok",
            "plugin": { "name": "dsh-mizar", "version": "0.9.0", "linkVersion": 1 },
            "dsh": { "platform": "darwin", "home": "/tmp", "node": "v22" },
            "endpoints": endpoints,
            "services": ["workspaceRegistry"]
        }))
        .await;
    }

    /// Read one frame the engine sent, failing rather than hanging.
    async fn next(&mut self) -> Value {
        let text = tokio::time::timeout(Duration::from_secs(2), self.to_plugin.recv())
            .await
            .expect("the engine sent nothing")
            .expect("the engine closed its side");
        serde_json::from_str(&text).expect("the engine sent invalid JSON")
    }

    /// Answer the `session/list` call the engine makes on attach.
    async fn answer_session_list(&mut self, items: Value) {
        let frame = self.next().await;
        assert_eq!(
            frame["type"], "invoke",
            "expected the attach-time list call"
        );
        assert_eq!(frame["endpoint"], "session/list");
        let id = frame["id"].as_str().unwrap().to_string();
        self.send(json!({
            "v": 1, "type": "result", "id": id, "ok": true,
            "value": { "items": items }
        }))
        .await;
    }

    /// Answer the next `session/list`, tolerating the projection reads the
    /// background enrichment sends while we wait.
    async fn answer_next_list(&mut self, items: Value) {
        self.answer_next_list_value(json!({ "items": items })).await;
    }

    /// Answer the next `session/list` with the exact result envelope supplied.
    async fn answer_next_list_value(&mut self, value: Value) {
        loop {
            let frame = self.next().await;
            if frame["type"] != "invoke" {
                continue;
            }
            let endpoint = frame["endpoint"].as_str().unwrap_or_default();
            let id = frame["id"].as_str().unwrap_or_default().to_string();
            match endpoint {
                "session/list" => {
                    self.send(json!({
                        "v": 1, "type": "result", "id": id, "ok": true,
                        "value": value
                    }))
                    .await;
                    return;
                }
                "session/projections" => {
                    self.send(json!({
                        "v": 1, "type": "result", "id": id, "ok": true,
                        "value": { "values": {} }
                    }))
                    .await;
                }
                _ => {}
            }
        }
    }

    /// Read frames until the next call to `endpoint`, ignoring cancels.
    async fn next_invoke(&mut self, endpoint: &str) -> Value {
        loop {
            let frame = self.next().await;
            if frame["type"] == "invoke" && frame["endpoint"] == endpoint {
                return frame;
            }
            // A `cancel` for the stream just opened is expected: the opening
            // frame is read, then the subscription is dropped.
            assert_ne!(
                frame["type"], "result",
                "unexpected answer while waiting for {endpoint}"
            );
        }
    }

    /// Read frames until the next `service` call to `method`, ignoring cancels
    /// and the attach-time list.
    async fn next_service(&mut self, method: &str) -> Value {
        loop {
            let frame = self.next().await;
            if frame["type"] == "service" && frame["method"] == method {
                return frame;
            }
        }
    }
}

#[tokio::test]
async fn completes_the_handshake_and_reports_connected() {
    let mut h = start();
    h.hello().await;

    let welcome = h.next().await;
    assert_eq!(welcome["type"], "welcome");
    assert_eq!(welcome["linkVersion"], 1);
    assert!(h.engine.connected());

    h.answer_session_list(json!([])).await;
    h.handle.abort();
}

#[tokio::test]
async fn stable_operation_id_reaches_the_session_prompt_request_unchanged() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([])).await;

    let engine = Arc::clone(&h.engine);
    let session = SessionKey::new(EngineId::Dsh, "session-1");
    let attachments = vec![
        PromptAttachment {
            kind: AttachmentKind::Image,
            name: "screen.png".to_string(),
            media_type: "image/png".to_string(),
            bytes: vec![1, 2],
            path: None,
        },
        PromptAttachment {
            kind: AttachmentKind::File,
            name: "notes.txt".to_string(),
            media_type: "text/plain".to_string(),
            bytes: Vec::new(),
            path: Some("/tmp/notes.txt".to_string()),
        },
    ];
    let call = tokio::spawn(async move {
        engine
            .prompt_with_operation_id(
                &session,
                "keep this text",
                &attachments,
                PromptMode::Steer,
                "operation-42",
            )
            .await
    });

    let frame = h.next_invoke("session/prompt").await;
    let request = &frame["args"]["request"];
    assert_eq!(request["requestId"], "operation-42");
    assert_eq!(request["sessionId"], "session-1");
    assert_eq!(request["mode"], "steer");
    assert_eq!(request["content"][0]["text"], "keep this text");
    assert_eq!(request["content"][1]["data"], "AQI=");
    assert_eq!(request["content"][1]["mediaType"], "image/png");
    assert_eq!(request["content"][1]["name"], "screen.png");
    assert_eq!(
        request["content"][2]["text"],
        "[File: notes.txt]\n/tmp/notes.txt"
    );

    let rpc_id = frame["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": rpc_id, "ok": true, "value": null
    }))
    .await;
    let accepted = call.await.unwrap().unwrap();
    assert_eq!(accepted.request_id, "operation-42");
    h.handle.abort();
}

#[tokio::test]
async fn ordinary_prompt_keeps_its_generated_id_and_queue_mode() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([])).await;

    let engine = Arc::clone(&h.engine);
    let session = SessionKey::new(EngineId::Dsh, "session-1");
    let call =
        tokio::spawn(async move { engine.prompt_with(&session, "ordinary prompt", &[]).await });

    let frame = h.next_invoke("session/prompt").await;
    let request = &frame["args"]["request"];
    assert!(request["requestId"]
        .as_str()
        .is_some_and(|request_id| request_id.starts_with("agi-")));
    assert_eq!(request["mode"], "queue");
    assert_eq!(request["content"][0]["text"], "ordinary prompt");

    let rpc_id = frame["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": rpc_id, "ok": true, "value": null
    }))
    .await;
    call.await.unwrap().unwrap();
    h.handle.abort();
}

#[tokio::test]
async fn stable_create_sends_and_accepts_the_caller_owned_session_id() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([])).await;

    let engine = Arc::clone(&h.engine);
    let creating =
        tokio::spawn(async move { engine.create_with_session_id(None, "planned-session").await });

    let frame = h.next_invoke("session/create").await;
    assert_eq!(
        frame["args"]["request"],
        json!({ "sessionId": "planned-session" })
    );
    let rpc_id = frame["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": rpc_id, "ok": true,
        "value": { "sessionId": "planned-session" }
    }))
    .await;
    h.answer_next_list(json!([{
        "sessionId": "planned-session",
        "updatedAt": 1
    }]))
    .await;

    let created = creating.await.unwrap().unwrap();
    assert_eq!(created, SessionKey::new(EngineId::Dsh, "planned-session"));
    h.handle.abort();
}

#[tokio::test]
async fn stable_create_rejects_a_minted_replacement_identity() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([])).await;

    let engine = Arc::clone(&h.engine);
    let creating =
        tokio::spawn(async move { engine.create_with_session_id(None, "planned-session").await });

    let frame = h.next_invoke("session/create").await;
    let rpc_id = frame["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": rpc_id, "ok": true,
        "value": { "sessionId": "replacement-session" }
    }))
    .await;

    let error = creating.await.unwrap().unwrap_err();
    assert!(error
        .to_string()
        .contains("instead of the caller-supplied session id"));
    h.handle.abort();
}

#[tokio::test]
async fn stable_create_rejects_an_empty_identity_before_connecting() {
    let engine = DshEngine::new("tok");
    let error = engine.create_with_session_id(None, "  ").await.unwrap_err();
    assert!(error
        .to_string()
        .contains("caller-supplied session id cannot be empty"));
}

#[tokio::test]
async fn generic_prompt_contract_cannot_claim_a_frozen_dsh_turn() {
    let engine = DshEngine::new("tok");
    let session = SessionKey::new(EngineId::Dsh, "session-1");
    let settings = FrozenPromptSettings {
        provider: "provider-1".to_string(),
        model: "model-1".to_string(),
        reasoning_effort: Some("high".to_string()),
        permission: "workspace-write".to_string(),
        approval_policy: json!(null),
    };
    let error = engine
        .prompt_with_frozen_settings(
            &session,
            "exact turn",
            &[],
            PromptMode::Queue,
            "operation-1",
            &settings,
        )
        .await
        .unwrap_err();

    assert_eq!(error.code(), "UNSUPPORTED");
    assert!(error.to_string().contains("FROZEN_PROMPT_SETTINGS"));
}

#[tokio::test]
async fn prompt_turn_observation_correlates_rpc_id_with_journal_turn() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([])).await;

    let engine = Arc::clone(&h.engine);
    let session = SessionKey::new(EngineId::Dsh, "session-1");
    let reading = tokio::spawn(async move {
        engine
            .prompt_turn_observation(&session, "operation-42")
            .await
    });

    let follow = h.next_invoke("session/follow").await;
    let follow_id = follow["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "stream.item", "id": follow_id,
        "value": { "type": "baseline", "cursor": 42 }
    }))
    .await;
    h.send(json!({
        "v": 1, "type": "stream.end", "id": follow_id, "reason": "done"
    }))
    .await;

    let page = h.next_invoke("session/page").await;
    let page_id = page["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": page_id, "ok": true,
        "value": { "hasMore": false, "records": [
            { "type": "event", "event": {
                "type": "permission/preset", "seq": 0, "time": 1,
                "data": { "preset": "workspace-write" }
            }},
            { "type": "event", "event": {
                "type": "turn/start", "seq": 7, "time": 2,
                "data": { "turn": 1 }
            }},
            { "type": "event", "event": {
                "type": "user/message", "seq": 11, "time": 3,
                "data": {
                    "id": "message-1",
                    "source": { "kind": "user", "rpcId": "operation-42" },
                    "content": [{ "type": "text", "text": "hello" }]
                }
            }},
            { "type": "event", "event": {
                "type": "request/header", "seq": 16, "time": 4,
                "data": {
                    "reason": "initial",
                    "header": { "config": {
                        "provider": "provider-1",
                        "model": "model-1",
                        "reasoningEffort": "high"
                    }}
                }
            }},
            { "type": "event", "event": {
                "type": "turn/end", "seq": 20, "time": 5,
                "data": { "turn": 1, "reason": { "kind": "completed" } }
            }}
        ] }
    }))
    .await;

    let PromptTurnObservation::Observed { receipt } = reading.await.unwrap().unwrap() else {
        panic!("the journal receipt was not observed");
    };
    assert_eq!(receipt.request_id, "operation-42");
    assert_eq!(receipt.message_id, "message-1");
    assert_eq!(receipt.turn, Some(1));
    assert_eq!(receipt.config.provider.as_deref(), Some("provider-1"));
    assert_eq!(receipt.config.model.as_deref(), Some("model-1"));
    assert_eq!(receipt.config.reasoning_effort.as_deref(), Some("high"));
    assert_eq!(
        receipt.config.permission.as_deref(),
        Some("workspace-write")
    );
    assert!(receipt.turn_ended);
    assert_eq!(receipt.end_reason.as_deref(), Some("completed"));
    h.handle.abort();
}

#[tokio::test]
async fn refuses_a_hello_with_the_wrong_token() {
    let h = start();
    h.send(json!({
        "v": 1, "type": "hello", "token": "wrong",
        "plugin": { "name": "dsh-mizar", "version": "0.9.0", "linkVersion": 1 },
        "dsh": { "platform": "darwin", "home": "/tmp", "node": "v22" },
        "endpoints": [], "services": []
    }))
    .await;

    // The connection ends without a welcome and without ever reporting up.
    let _ = tokio::time::timeout(Duration::from_secs(1), h.handle).await;
    assert!(!h.engine.connected());
}

#[tokio::test]
async fn draws_the_session_list_the_moment_a_plugin_attaches() {
    let mut h = start();
    // Subscribed before the handshake: the list is read as part of attaching, so
    // a subscriber that arrives afterwards misses the only interesting event.
    let mut events = h.engine.subscribe();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");

    h.answer_session_list(json!([
        { "sessionId": "s1", "updatedAt": 1_700_000_000_000i64, "running": false, "title": "First" }
    ]))
    .await;

    loop {
        match tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
            Ok(Ok(EngineEvent::SessionUpdated(session))) => {
                assert_eq!(session.key, SessionKey::new(EngineId::Dsh, "s1"));
                assert_eq!(session.title.as_deref(), Some("First"));
                break;
            }
            Ok(Ok(_)) => continue,
            _ => panic!("the attach-time session list was never folded in"),
        }
    }
    h.handle.abort();
}

#[tokio::test]
async fn missing_or_non_array_session_items_do_not_erase_the_good_list() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s1", "updatedAt": 1_700_000_000_000i64, "running": false }
    ]))
    .await;

    let engine = Arc::clone(&h.engine);
    let missing = tokio::spawn(async move { engine.sessions().await });
    h.answer_next_list_value(json!({})).await;
    let error = missing.await.unwrap().unwrap_err();
    assert!(error.to_string().contains("no items array"), "{error}");

    let engine = Arc::clone(&h.engine);
    let non_array = tokio::spawn(async move { engine.sessions().await });
    h.answer_next_list_value(json!({ "items": {} })).await;
    let error = non_array.await.unwrap().unwrap_err();
    assert!(error.to_string().contains("no items array"), "{error}");
    h.handle.abort();
}

#[tokio::test]
async fn one_bad_required_row_rejects_the_whole_session_list() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s1", "updatedAt": 1_700_000_000_000i64, "running": false }
    ]))
    .await;
    let mut events = h.engine.subscribe();

    let engine = Arc::clone(&h.engine);
    let bad = tokio::spawn(async move { engine.sessions().await });
    h.answer_next_list(json!([
        { "sessionId": "s2", "updatedAt": 2i64, "running": false },
        { "sessionId": "s3", "running": false }
    ]))
    .await;
    let error = bad.await.unwrap().unwrap_err();
    assert!(error.to_string().contains("integer updatedAt"), "{error}");
    while let Ok(event) = events.try_recv() {
        match event {
            EngineEvent::SessionUpdated(session) => {
                assert_ne!(
                    session.key.id, "s2",
                    "a rejected list inserted a prefix row"
                );
                assert_ne!(
                    session.key.id, "s3",
                    "a rejected list inserted a suffix row"
                );
            }
            EngineEvent::SessionRemoved(key) => {
                panic!("a rejected list removed {}", key.id);
            }
            _ => {}
        }
    }
    h.handle.abort();
}

#[tokio::test]
async fn projects_a_forwarded_event_into_a_record() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s1", "updatedAt": 1i64, "running": false }
    ]))
    .await;

    let mut events = h.engine.subscribe();

    h.send(json!({
        "v": 1, "type": "event", "seq": 1, "at": "2026-10-27T00:00:00Z",
        "sessionId": "s1", "name": "session/event",
        "payload": {
            "header": { "origin": "session" },
            "event": {
                "type": "user/message", "seq": 7, "time": 1_700_000_000_000i64,
                "data": { "turn": 1, "content": [{ "type": "text", "text": "hello" }] }
            }
        }
    }))
    .await;

    let mut saw_record = false;
    for _ in 0..8 {
        match tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
            Ok(Ok(EngineEvent::RecordAppended { record, .. })) => {
                assert_eq!(record.kind, RecordKind::UserMessage);
                assert_eq!(record.text.as_deref(), Some("hello"));
                assert_eq!(record.seq, 7);
                saw_record = true;
                break;
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }
    assert!(saw_record, "no record was projected");

    let key = SessionKey::new(EngineId::Dsh, "s1");
    let records = h.engine.records(&key, 50, None).await.unwrap();
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].text.as_deref(), Some("hello"));
    h.handle.abort();
}

#[tokio::test]
async fn reads_a_history_page_from_follow_then_page() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s2", "updatedAt": 1i64, "running": false }
    ]))
    .await;

    let engine = Arc::clone(&h.engine);
    let key = SessionKey::new(EngineId::Dsh, "s2");
    let reading = tokio::spawn(async move { engine.records(&key, 50, None).await });

    // 1. The log cut comes from the opening frame of a follow stream.
    let follow = h.next_invoke("session/follow").await;
    assert_eq!(follow["mode"], "stream");
    let follow_id = follow["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "stream.item", "id": follow_id,
        "value": { "type": "baseline", "cursor": 42 }
    }))
    .await;
    h.send(json!({ "v": 1, "type": "stream.end", "id": follow_id, "reason": "done" }))
        .await;

    // 2. The page is read below that cut.
    let page = h.next_invoke("session/page").await;
    assert_eq!(page["args"]["request"]["throughSeq"], 42);
    let page_id = page["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": page_id, "ok": true,
        "value": { "records": [
            { "type": "user/message", "seq": 1, "time": 10,
              "data": { "turn": 1, "content": [{ "type": "text", "text": "older" }] } },
            { "type": "assistant/message", "seq": 2, "time": 11,
              "data": { "turn": 1, "step": 1, "message": { "content": [{ "type": "text", "text": "reply" }] } } }
        ] }
    }))
    .await;

    let records = reading.await.unwrap().unwrap();
    assert_eq!(records.len(), 2);
    assert_eq!(records[0].text.as_deref(), Some("older"));
    assert_eq!(records[1].kind, RecordKind::AssistantMessage);
    h.handle.abort();
}

#[tokio::test]
async fn usage_history_pages_every_session_once_and_reuses_the_fold() {
    let mut h = start();
    let mut events = h.engine.subscribe();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s1", "updatedAt": 2_000i64, "running": false, "model": "deepseek-v4" },
        { "sessionId": "s2", "updatedAt": 1_000i64, "running": false, "model": "deepseek-v4" }
    ]))
    .await;

    // Both sessions are folded before the fold starts: a fold that begins
    // before the attach-time list landed would ask the host for the list again.
    let mut listed = 0;
    while listed < 2 {
        if let Ok(Ok(EngineEvent::SessionUpdated(_))) =
            tokio::time::timeout(Duration::from_secs(2), events.recv()).await
        {
            listed += 1;
        }
    }

    let engine = Arc::clone(&h.engine);
    let folding = tokio::spawn(async move { engine.usage_history().await });
    // The fold lists sessions itself, so that a fold started before the attach
    // list landed still sees every session.
    h.answer_next_list(json!([
        { "sessionId": "s1", "updatedAt": 2_000i64, "running": false, "model": "deepseek-v4" },
        { "sessionId": "s2", "updatedAt": 1_000i64, "running": false, "model": "deepseek-v4" }
    ]))
    .await;

    // Two sessions, so two follows and two pages, newest session first.
    let pages = [
        json!([
            { "type": "user/message", "seq": 1, "time": 1_700_000_000_000i64,
              "data": { "turn": 1, "content": [{ "type": "text", "text": "hello" }] } },
            { "type": "tool/call", "seq": 2, "time": 1_700_000_001_000i64,
              "data": { "turn": 1, "step": 1, "callId": "c1", "name": "bash" } },
            { "type": "assistant/message", "seq": 3, "time": 1_700_000_002_000i64,
              "data": { "turn": 1, "step": 1,
                        "message": { "content": [{ "type": "text", "text": "hi" }],
                                     "source": { "kind": "model", "provider": "deepseek-account",
                                                 "model": "deepseek-flash" } },
                        "usage": { "inputTokens": 100, "outputTokens": 10,
                                   "cacheReadTokens": 50, "cacheWriteTokens": 0 } } }
        ]),
        json!([
            { "type": "user/message", "seq": 1, "time": 1_700_000_003_000i64,
              "data": { "turn": 1, "source": { "kind": "runtime-context" },
                        "content": [{ "type": "text", "text": "injected" }] } },
            { "type": "user/message", "seq": 2, "time": 1_700_000_004_000i64,
              "data": { "turn": 1, "content": [{ "type": "text", "text": "second" }] } }
        ]),
    ];
    for records in pages {
        let follow = h.next_invoke("session/follow").await;
        let follow_id = follow["id"].as_str().unwrap().to_string();
        h.send(json!({
            "v": 1, "type": "stream.item", "id": follow_id,
            "value": { "type": "baseline", "cursor": 42 }
        }))
        .await;
        h.send(json!({ "v": 1, "type": "stream.end", "id": follow_id, "reason": "done" }))
            .await;

        let page = h.next_invoke("session/page").await;
        let page_id = page["id"].as_str().unwrap().to_string();
        // The shape the host's `session/page` descriptor answers with: each
        // record wrapped in an event, which is what a live page looks like.
        let wrapped: Vec<Value> = records
            .as_array()
            .unwrap()
            .iter()
            .map(|event| json!({ "type": "event", "event": event }))
            .collect();
        h.send(json!({
            "v": 1, "type": "result", "id": page_id, "ok": true,
            "value": { "records": wrapped, "hasMore": false }
        }))
        .await;
    }

    let days = folding.await.unwrap().unwrap();
    assert_eq!(days.len(), 1);
    // The tool call is not a message, the injected context is not a person's.
    assert_eq!(days[0].messages, 3);
    assert_eq!(days[0].hours.iter().sum::<u64>(), 3);
    // The record's own `data.usage` lands on the day: billed input is
    // uncached + written + read, the sum the host's projection reports.
    assert_eq!(days[0].input_tokens, 150);
    assert_eq!(days[0].output_tokens, 10);
    // The record's own model wins over the one the session list named; the
    // prompts, which name none, keep the session's.
    assert_eq!(days[0].models.len(), 2);
    let answered = days[0]
        .models
        .iter()
        .find(|entry| entry.model == "deepseek-flash")
        .expect("the record's own model");
    assert_eq!(answered.input_tokens, 150);
    assert_eq!(answered.messages, 1);
    let prompted = days[0]
        .models
        .iter()
        .find(|entry| entry.model == "deepseek-v4")
        .expect("the session's model");
    assert_eq!(prompted.messages, 2);
    assert_eq!(prompted.input_tokens, 0);

    // A second ask inside the cache window pages nothing again.
    let again = h.engine.usage_history().await.unwrap();
    assert_eq!(
        serde_json::to_value(&again).unwrap(),
        serde_json::to_value(&days).unwrap()
    );
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while let Ok(Some(text)) = tokio::time::timeout_at(deadline, h.to_plugin.recv()).await {
        let frame: Value = serde_json::from_str(&text).expect("invalid JSON");
        let endpoint = frame["endpoint"].as_str().unwrap_or_default();
        assert!(
            endpoint != "session/follow" && endpoint != "session/page",
            "the fold was not reused: {frame}"
        );
    }
    h.handle.abort();
}

#[tokio::test]
async fn usage_history_pages_backwards_through_a_long_session() {
    let mut h = start();
    let mut events = h.engine.subscribe();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "long", "updatedAt": 1i64, "running": false, "model": "deepseek-v4" }
    ]))
    .await;
    // The attach-time list has to be folded in before the fold starts, or the
    // engine would ask the host for the list again mid-test.
    while let Ok(received) = tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
        if matches!(received, Ok(EngineEvent::SessionUpdated(_))) {
            break;
        }
    }

    let engine = Arc::clone(&h.engine);
    let folding = tokio::spawn(async move { engine.usage_history().await });
    // The fold lists sessions itself; answer that call, then the pages.
    h.answer_next_list(json!([
        { "sessionId": "long", "updatedAt": 1i64, "running": false, "model": "deepseek-v4" }
    ]))
    .await;

    // One full page, so the engine must ask for the one below it, then a short
    // page, which is the start of the history.
    let full: Vec<Value> = (1..=500i64)
        .map(|index| {
            json!({
                "type": "event",
                "event": {
                    "type": "assistant/message", "seq": index, "time": 1_700_000_000_000i64,
                    "data": { "turn": 1, "step": index,
                              "message": { "content": [{ "type": "text", "text": "step" }],
                                           "source": { "kind": "model", "model": "deepseek-flash" } },
                              "usage": { "inputTokens": 2, "outputTokens": 1 } }
                }
            })
        })
        .collect();
    let mut pages = vec![full];
    pages.push(vec![json!({
        "type": "event",
        "event": {
            "type": "assistant/message", "seq": 3, "time": 1_600_000_000_000i64,
            "data": { "turn": 0, "step": 0,
                      "message": { "content": [{ "type": "text", "text": "older" }] },
                      "usage": { "inputTokens": 7, "outputTokens": 3 } }
        }
    })]);

    let mut cursors = Vec::new();
    for records in pages {
        let follow = h.next_invoke("session/follow").await;
        let follow_id = follow["id"].as_str().unwrap().to_string();
        h.send(json!({
            "v": 1, "type": "stream.item", "id": follow_id,
            "value": { "type": "baseline", "cursor": 5_000 }
        }))
        .await;
        h.send(json!({ "v": 1, "type": "stream.end", "id": follow_id, "reason": "done" }))
            .await;

        let page = h.next_invoke("session/page").await;
        cursors.push(page["args"]["request"]["beforeSeq"].clone());
        let page_id = page["id"].as_str().unwrap().to_string();
        h.send(json!({
            "v": 1, "type": "result", "id": page_id, "ok": true,
            "value": { "records": records, "hasMore": true }
        }))
        .await;
    }

    let days = folding.await.unwrap().unwrap();
    // The first page asked from the cut, the second from the oldest seq it got.
    assert!(cursors[0].is_null(), "the first page is read from the cut");
    assert_eq!(cursors[1], 1);

    let input: u64 = days.iter().map(|day| day.input_tokens).sum();
    let output: u64 = days.iter().map(|day| day.output_tokens).sum();
    let messages: u64 = days.iter().map(|day| day.messages).sum();
    assert_eq!(input, 500 * 2 + 7);
    assert_eq!(output, 500 + 3);
    assert_eq!(messages, 501);
    assert_eq!(days.len(), 2, "the older page belongs to an earlier day");
    h.handle.abort();
}

#[tokio::test]
async fn a_vanished_plugin_withdraws_what_it_was_waiting_on() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([])).await;

    let mut events = h.engine.subscribe();
    h.send(json!({
        "v": 1, "type": "approval", "id": "a1",
        "request": { "toolName": "bash", "agent": { "id": "s1" }, "reason": "needs a shell" }
    }))
    .await;

    // Wait for the request to be announced, then drop the plugin's side.
    loop {
        match tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
            Ok(Ok(EngineEvent::InteractionRequested(interaction))) => {
                assert_eq!(interaction.id, "a1");
                assert_eq!(interaction.title, "bash");
                break;
            }
            Ok(Ok(_)) => continue,
            _ => panic!("the approval was never announced"),
        }
    }

    drop(h.from_plugin);
    let _ = tokio::time::timeout(Duration::from_secs(1), h.handle).await;

    let mut resolved = false;
    for _ in 0..8 {
        match tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
            Ok(Ok(EngineEvent::InteractionResolved { id })) => {
                assert_eq!(id, "a1");
                resolved = true;
                break;
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }
    assert!(resolved, "a dropped plugin left an approval outstanding");
    assert!(!h.engine.connected());
}

#[tokio::test]
async fn a_question_answered_in_the_dsh_gui_is_withdrawn_from_the_desktop() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([])).await;

    let mut events = h.engine.subscribe();
    h.send(json!({
        "v": 1, "type": "question", "id": "q1",
        "request": {
            "questions": [{ "id": "q1", "question": "Which one?", "options": [] }],
            "agent": { "id": "s1" }
        }
    }))
    .await;

    loop {
        match tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
            Ok(Ok(EngineEvent::InteractionRequested(interaction))) => {
                assert_eq!(interaction.id, "q1");
                break;
            }
            Ok(Ok(_)) => continue,
            _ => panic!("the question was never announced"),
        }
    }

    // What the plugin sends when the DSH GUI answers first: the batch is no
    // longer pending anywhere, and the phone must stop drawing it.
    h.send(json!({ "v": 1, "type": "interaction-resolved", "id": "q1" }))
        .await;

    let mut resolved = false;
    for _ in 0..8 {
        match tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
            Ok(Ok(EngineEvent::InteractionResolved { id })) => {
                assert_eq!(id, "q1");
                resolved = true;
                break;
            }
            Ok(Ok(_)) => continue,
            _ => break,
        }
    }
    assert!(
        resolved,
        "the GUI answer left the question pending on the desktop"
    );
    h.handle.abort();
}

#[tokio::test]
async fn two_asks_at_once_share_one_fold() {
    let mut h = start();
    let mut events = h.engine.subscribe();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s1", "updatedAt": 2_000i64, "running": false, "model": "deepseek-v4" }
    ]))
    .await;
    while let Ok(received) = tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
        if matches!(received, Ok(EngineEvent::SessionUpdated(_))) {
            break;
        }
    }

    // Both ask before either has an answer: a dashboard opened while another
    // window refreshes must not page the same logs twice.
    let first = {
        let engine = Arc::clone(&h.engine);
        tokio::spawn(async move { engine.usage_history().await })
    };
    let second = {
        let engine = Arc::clone(&h.engine);
        tokio::spawn(async move { engine.usage_history().await })
    };

    h.answer_next_list(json!([
        { "sessionId": "s1", "updatedAt": 2_000i64, "running": false, "model": "deepseek-v4" }
    ]))
    .await;

    let follow = h.next_invoke("session/follow").await;
    let follow_id = follow["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "stream.item", "id": follow_id,
        "value": { "type": "baseline", "cursor": 9 }
    }))
    .await;
    h.send(json!({ "v": 1, "type": "stream.end", "id": follow_id, "reason": "done" }))
        .await;

    let page = h.next_invoke("session/page").await;
    let page_id = page["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": page_id, "ok": true,
        "value": { "records": [
            { "type": "event", "event": {
                "type": "assistant/message", "seq": 1, "time": 1_700_000_000_000i64,
                "data": { "turn": 1, "step": 1,
                          "message": { "content": [{ "type": "text", "text": "hi" }],
                                       "source": { "kind": "model", "model": "deepseek-flash" } },
                          "usage": { "inputTokens": 5, "outputTokens": 1 } } } }
        ], "hasMore": false }
    }))
    .await;

    let left = first.await.unwrap().unwrap();
    let right = second.await.unwrap().unwrap();
    assert_eq!(left, right);
    assert_eq!(left.iter().map(|day| day.messages).sum::<u64>(), 1);

    // A second fold would announce itself with one of these three calls.
    let mut extra = 0;
    while let Ok(Some(text)) =
        tokio::time::timeout(Duration::from_millis(400), h.to_plugin.recv()).await
    {
        let frame: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
        if frame["type"] == "invoke"
            && matches!(
                frame["endpoint"].as_str(),
                Some("session/list" | "session/follow" | "session/page")
            )
        {
            extra += 1;
        }
    }
    assert_eq!(extra, 0, "the second ask folded the logs again");
    h.handle.abort();
}

#[tokio::test]
async fn an_unchanged_session_list_emits_nothing() {
    let mut h = start();
    let mut events = h.engine.subscribe();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");

    let list = json!([
        { "sessionId": "s1", "updatedAt": 1_700_000_000_000i64, "running": false, "title": "First" }
    ]);
    h.answer_session_list(list.clone()).await;
    while let Ok(received) = tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
        if matches!(received, Ok(EngineEvent::SessionUpdated(_))) {
            break;
        }
    }
    // Let the attach-time enrichment settle before the second read.
    tokio::time::sleep(Duration::from_millis(200)).await;
    while events.try_recv().is_ok() {}

    let engine = Arc::clone(&h.engine);
    let refresh = tokio::spawn(async move { engine.sessions().await });
    h.answer_next_list(list).await;
    refresh.await.unwrap().unwrap();

    // The same rows again: the wire must stay quiet. One event here is what
    // turned a phone's single refresh into a loop.
    match tokio::time::timeout(Duration::from_millis(400), events.recv()).await {
        Err(_) => {}
        Ok(Ok(EngineEvent::SessionUpdated(session))) => {
            panic!("an unchanged list re-emitted {}", session.key)
        }
        Ok(Ok(_)) | Ok(Err(_)) => {}
    }
    h.handle.abort();
}

#[tokio::test]
async fn an_unchanged_enrichment_emits_nothing() {
    let mut h = start();
    let mut events = h.engine.subscribe();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s1", "updatedAt": 1_700_000_000_000i64, "running": false }
    ]))
    .await;
    while let Ok(received) = tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
        if matches!(received, Ok(EngineEvent::SessionUpdated(_))) {
            break;
        }
    }

    // First enrichment: it learns a title.
    let first = h.next_invoke("session/projections").await;
    let id = first["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": id, "ok": true,
        "value": { "values": { "title": "T" } }
    }))
    .await;
    while let Ok(received) = tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
        if matches!(received, Ok(EngineEvent::SessionUpdated(_))) {
            break;
        }
    }

    // A second list that already agrees with the enriched row.
    let engine = Arc::clone(&h.engine);
    let refresh = tokio::spawn(async move { engine.sessions().await });
    h.answer_next_list(json!([
        { "sessionId": "s1", "updatedAt": 1_700_000_000_000i64, "running": false, "title": "T" }
    ]))
    .await;
    refresh.await.unwrap().unwrap();

    // The same projections again: nothing changed, so the wire stays quiet.
    let second = h.next_invoke("session/projections").await;
    let id = second["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": id, "ok": true,
        "value": { "values": { "title": "T" } }
    }))
    .await;
    match tokio::time::timeout(Duration::from_millis(400), events.recv()).await {
        Err(_) => {}
        Ok(Ok(EngineEvent::SessionUpdated(session))) => {
            panic!("an unchanged enrichment re-emitted {}", session.key)
        }
        Ok(Ok(_)) | Ok(Err(_)) => {}
    }
    h.handle.abort();
}

#[tokio::test]
async fn a_list_does_not_blank_the_title_enrichment_learned() {
    let mut h = start();
    let mut events = h.engine.subscribe();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    let raw = json!([
        { "sessionId": "s1", "updatedAt": 1_700_000_000_000i64, "running": false }
    ]);
    h.answer_session_list(raw.clone()).await;

    // First enrichment: the projections know the title and the turn count.
    let first = h.next_invoke("session/projections").await;
    let id = first["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": id, "ok": true,
        "value": { "values": { "title": "T", "sessionStats": { "turns": 4 } } }
    }))
    .await;
    let mut enriched = None;
    while let Ok(received) = tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
        if let Ok(EngineEvent::SessionUpdated(session)) = received {
            if session.title.as_deref() == Some("T") {
                enriched = Some(session);
                break;
            }
        }
    }
    assert_eq!(enriched.expect("the title was never folded in").turns, 4);

    // A repeated list carries neither title nor turns: it must not blank them.
    let engine = Arc::clone(&h.engine);
    let refresh = tokio::spawn(async move { engine.sessions().await });
    h.answer_next_list(raw).await;
    let sessions = refresh.await.unwrap().unwrap();
    assert_eq!(sessions[0].title.as_deref(), Some("T"));
    assert_eq!(sessions[0].turns, 4);

    // And the merged row is not news: no re-emit.
    match tokio::time::timeout(Duration::from_millis(400), events.recv()).await {
        Err(_) => {}
        Ok(Ok(EngineEvent::SessionUpdated(session))) => {
            panic!("the repeated list re-emitted {}", session.key)
        }
        Ok(Ok(_)) | Ok(Err(_)) => {}
    }
    h.handle.abort();
}

#[tokio::test]
async fn rewrites_a_draft_through_the_enhance_service() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([])).await;

    // The trait call is a one-shot completion: it must not ask the plugin for a
    // turn, a page, or a session write — only the service call.
    let engine = Arc::clone(&h.engine);
    let key = SessionKey::new(EngineId::Dsh, "s1");
    let asking = tokio::spawn(async move {
        engine
            .enhance(
                &key,
                "deepseek-account",
                "deepseek-v4",
                "Rewrite the draft as one sentence.",
                "hey can u fix this",
                512,
            )
            .await
    });

    let frame = h.next_service("rewrite").await;
    assert_eq!(frame["service"], "mizarEnhance");
    // Five positional arguments, in the order the plugin's signature names them.
    assert_eq!(
        frame["args"],
        json!([
            "deepseek-account",
            "deepseek-v4",
            "Rewrite the draft as one sentence.",
            "hey can u fix this",
            512,
            "s1"
        ])
    );
    let id = frame["id"].as_str().unwrap().to_string();
    // The plugin's service channel returns one value verbatim, and the plugin
    // answers with its own JSON envelope as a string.
    h.send(json!({
        "v": 1, "type": "result", "id": id, "ok": true,
        "value": "{\"text\":\"Could you fix this?\"}"
    }))
    .await;

    let text = asking.await.unwrap().unwrap();
    assert_eq!(text, "Could you fix this?");
    h.handle.abort();
}

#[tokio::test]
async fn an_enhance_error_frame_becomes_an_upstream_failure() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([])).await;

    let engine = Arc::clone(&h.engine);
    let key = SessionKey::new(EngineId::Dsh, "s1");
    let asking = tokio::spawn(async move {
        engine
            .enhance(
                &key,
                "deepseek-account",
                "deepseek-v4",
                "Rewrite.",
                "hey",
                256,
            )
            .await
    });

    let frame = h.next_service("rewrite").await;
    let id = frame["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": id, "ok": false,
        "code": "MODEL_UNAVAILABLE", "message": "no such model"
    }))
    .await;

    match asking.await.unwrap() {
        Err(EngineError::Upstream { code, message, .. }) => {
            assert_eq!(code, "MODEL_UNAVAILABLE");
            assert_eq!(message, "no such model");
        }
        other => panic!("an error frame did not become Upstream: {other:?}"),
    }
    h.handle.abort();
}

#[tokio::test]
async fn an_enhance_answer_that_is_not_a_string_is_an_upstream_failure() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([])).await;

    let engine = Arc::clone(&h.engine);
    let key = SessionKey::new(EngineId::Dsh, "s1");
    let asking = tokio::spawn(async move {
        engine
            .enhance(
                &key,
                "deepseek-account",
                "deepseek-v4",
                "Rewrite.",
                "hey",
                256,
            )
            .await
    });

    let frame = h.next_service("rewrite").await;
    let id = frame["id"].as_str().unwrap().to_string();
    // An object envelope is a plugin this adapter does not understand; putting
    // its JSON on the composer would be worse than saying so.
    h.send(json!({
        "v": 1, "type": "result", "id": id, "ok": true,
        "value": { "text": "Could you fix this?" }
    }))
    .await;

    assert!(matches!(
        asking.await.unwrap(),
        Err(EngineError::Upstream { .. })
    ));
    h.handle.abort();
}

#[tokio::test]
async fn enhance_without_a_link_says_not_connected() {
    // No hello: the plugin has not attached, so there is no model service to
    // call and no frame may be sent into a channel nobody reads.
    let h = start();
    let key = SessionKey::new(EngineId::Dsh, "s1");
    let error = h
        .engine
        .enhance(
            &key,
            "deepseek-account",
            "deepseek-v4",
            "Rewrite.",
            "hey",
            256,
        )
        .await
        .unwrap_err();
    assert!(matches!(error, EngineError::NotConnected { .. }), "{error}");
    h.handle.abort();
}

#[tokio::test]
async fn reads_the_goal_and_plan_from_one_projection_call() {
    let mut h = start();
    let mut events = h.engine.subscribe();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s1", "updatedAt": 1i64, "running": false }
    ]))
    .await;
    // The attach-time enrichment reads projections too; answer it first so the
    // call under test is the next one on the wire.
    let enrich = h.next_invoke("session/projections").await;
    let id = enrich["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": id, "ok": true,
        "value": { "values": {} }
    }))
    .await;
    while let Ok(received) = tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
        if matches!(received, Ok(EngineEvent::SessionUpdated(_))) {
            break;
        }
    }

    let engine = Arc::clone(&h.engine);
    let reading = tokio::spawn(async move {
        engine
            .goal_plan(&SessionKey::new(EngineId::Dsh, "s1"))
            .await
    });

    let frame = h.next_invoke("session/projections").await;
    let id = frame["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": id, "ok": true,
        "value": { "values": {
            "goal": {
                "goal": {
                    "id": "g1", "revision": 2, "objective": "Ship it",
                    "phase": "blocked",
                    "blockedReason": {"code": "needs-input", "message": "Answer the question"},
                    "maxGoalRounds": 12,
                },
                "roundsStarted": 3,
                "createdAt": 1_796_000_000_000i64,
                "updatedAt": 1_796_000_100_000i64,
            },
            "todos": [
                {"content": "Read", "status": "completed"},
                {"content": "Write", "status": "in_progress"},
            ],
        }}
    }))
    .await;

    let plan = reading.await.unwrap().unwrap();
    let goal = plan.goal.expect("the goal was not read");
    assert_eq!(goal.id, "g1");
    assert_eq!(goal.revision, 2);
    assert_eq!(goal.objective, "Ship it");
    assert_eq!(goal.phase, "blocked");
    assert_eq!(goal.blocked_reason.as_deref(), Some("Answer the question"));
    assert_eq!(goal.rounds_started, 3);
    assert_eq!(goal.max_goal_rounds, 12);
    assert_eq!(goal.created_at, 1_796_000_000_000);
    assert_eq!(goal.updated_at, 1_796_000_100_000);
    let plan = plan.plan.expect("the plan was not read");
    assert_eq!(plan.steps.len(), 2);
    assert_eq!(plan.steps[1].status, "in_progress");
    h.handle.abort();
}

#[tokio::test]
async fn a_session_this_engine_never_listed_is_unknown() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([])).await;

    let engine = Arc::clone(&h.engine);
    let reading = tokio::spawn(async move {
        engine
            .goal_plan(&SessionKey::new(EngineId::Dsh, "missing"))
            .await
    });
    let frame = h.next_invoke("session/projections").await;
    let id = frame["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": id, "ok": false,
        "code": "UNKNOWN_SESSION", "message": "no such session"
    }))
    .await;

    match reading.await.unwrap() {
        Err(EngineError::Upstream { code, .. }) => assert_eq!(code, "UNKNOWN_SESSION"),
        other => panic!("an unknown session did not fail: {other:?}"),
    }
    h.handle.abort();
}

#[tokio::test]
async fn a_listed_session_without_projections_degrades_to_nothing() {
    // An older host may list a session but not answer `session/projections`.
    // That is not a missing session: the phone keeps drawing the rest of the
    // page and simply has no goal or plan to show.
    let mut h = start();
    let mut events = h.engine.subscribe();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s1", "updatedAt": 1i64, "running": false }
    ]))
    .await;
    let enrich = h.next_invoke("session/projections").await;
    let id = enrich["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": id, "ok": false,
        "code": "NOT_IMPLEMENTED", "message": "no such endpoint"
    }))
    .await;
    while let Ok(received) = tokio::time::timeout(Duration::from_secs(2), events.recv()).await {
        if matches!(received, Ok(EngineEvent::SessionUpdated(_))) {
            break;
        }
    }

    let engine = Arc::clone(&h.engine);
    let reading = tokio::spawn(async move {
        engine
            .goal_plan(&SessionKey::new(EngineId::Dsh, "s1"))
            .await
    });
    let frame = h.next_invoke("session/projections").await;
    let id = frame["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": id, "ok": false,
        "code": "NOT_IMPLEMENTED", "message": "no such endpoint"
    }))
    .await;

    assert_eq!(reading.await.unwrap().unwrap(), GoalPlan::default());
    h.handle.abort();
}

#[tokio::test]
async fn model_catalog_paths_use_the_current_models_catalog_endpoint() {
    // DSH 0.3.0-rc.4 exports the model catalogue as `models/catalog`, not the
    // old `session/modelCatalog`. Both engine views must ask the endpoint the
    // running host actually registers.
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([])).await;

    let payload = json!({
        "default": {
            "provider": "deepseek-account",
            "model": "deepseek-v4",
            "reasoningEffort": "high"
        },
        "routableProviders": ["deepseek-account"],
        "groups": [{
            "id": "deepseek-account",
            "name": "DeepSeek",
            "models": [{
                "id": "deepseek-v4",
                "name": "DeepSeek V4",
                "reasoning": {
                    "efforts": [
                        { "id": "low", "name": "Low" },
                        { "id": "high", "name": "High" }
                    ],
                    "defaultEffort": "high"
                }
            }]
        }],
        "failures": []
    });

    let engine = Arc::clone(&h.engine);
    let reading = tokio::spawn(async move { engine.model_catalog().await });
    let frame = h.next_invoke("models/catalog").await;
    assert_eq!(frame["args"], json!({}));
    let id = frame["id"].as_str().unwrap().to_string();
    h.send(json!({ "v": 1, "type": "result", "id": id, "ok": true, "value": payload }))
        .await;

    let catalog = reading.await.unwrap().unwrap();
    assert_eq!(catalog.default.as_ref().unwrap().model, "deepseek-v4");
    assert_eq!(catalog.providers[0].name, "DeepSeek");
    assert_eq!(catalog.providers[0].models[0].efforts.len(), 2);

    let engine = Arc::clone(&h.engine);
    let listing = tokio::spawn(async move { engine.models().await });
    let frame = h.next_invoke("models/catalog").await;
    assert_eq!(frame["args"], json!({}));
    let id = frame["id"].as_str().unwrap().to_string();
    h.send(json!({ "v": 1, "type": "result", "id": id, "ok": true, "value": payload }))
        .await;

    let models = listing.await.unwrap().unwrap();
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "deepseek-account/deepseek-v4");
    assert_eq!(models[0].label, "DeepSeek V4");
    assert_eq!(models[0].reasoning, vec!["low", "high"]);
    h.handle.abort();
}

fn selection(seq: i64, model: &str, effort: &str) -> Value {
    json!({
        "type": "model/selection",
        "seq": seq,
        "time": seq * 10,
        "data": { "provider": "deepseek", "model": model, "reasoningEffort": effort, "turn": 1 }
    })
}

async fn answer_follow_and_page(h: &mut Harness, records: Value) {
    let follow = h.next_invoke("session/follow").await;
    let follow_id = follow["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "stream.item", "id": follow_id,
        "value": { "type": "baseline", "cursor": 80 }
    }))
    .await;
    h.send(json!({ "v": 1, "type": "stream.end", "id": follow_id, "reason": "done" }))
        .await;
    let page = h.next_invoke("session/page").await;
    assert_eq!(page["args"]["request"]["throughSeq"], 80);
    let page_id = page["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": page_id, "ok": true,
        "value": { "records": records }
    }))
    .await;
}

#[tokio::test]
async fn a_history_page_projects_compaction_and_model_switches() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s1", "updatedAt": 1i64, "running": false }
    ]))
    .await;

    let engine = Arc::clone(&h.engine);
    let reading = tokio::spawn(async move {
        engine
            .records(&SessionKey::new(EngineId::Dsh, "s1"), 50, None)
            .await
    });
    answer_follow_and_page(
        &mut h,
        json!([
            selection(6, "gamma", "max"),
            selection(1, "alpha", "low"),
            {
                "type": "user/message", "seq": 2, "time": 20,
                "data": { "turn": 1, "content": [{ "type": "text", "text": "hello" }] }
            },
            selection(3, "beta", "low"),
            selection(4, "beta", "high"),
            selection(5, "gamma", "max"),
            { "type": "compaction/start", "seq": 7, "time": 70, "data": { "turn": 1 } },
            { "type": "compaction/end", "seq": 8, "time": 80, "data": {} },
            {
                "type": "compaction/end", "seq": 9, "time": 90,
                "data": { "error": "context grew" }
            },
            {
                "type": "command/done", "seq": 10, "time": 100,
                "data": { "kind": "success", "text": "Compacted 3 history items (~10 tokens)." }
            }
        ]),
    )
    .await;

    let records = reading.await.unwrap().unwrap();
    let text: Vec<_> = records
        .iter()
        .map(|record| record.text.clone().unwrap_or_default())
        .collect();
    assert_eq!(
        text,
        [
            "hello",
            "mizar:model:beta",
            "mizar:effort:high",
            "mizar:model-effort:gamma|max",
            "mizar:compacting",
            "mizar:compacted",
            "mizar:compaction-cancelled",
            "Compacted 3 history items (~10 tokens).",
        ]
    );
    assert!(records
        .iter()
        .all(|record| record.kind == RecordKind::UserMessage || record.kind == RecordKind::Notice));
    h.handle.abort();
}

#[tokio::test]
async fn background_tasks_fold_one_raw_page() {
    let mut h = start();
    h.hello().await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s1", "updatedAt": 1i64, "running": false }
    ]))
    .await;

    let engine = Arc::clone(&h.engine);
    let reading = tokio::spawn(async move {
        engine
            .background_tasks(&SessionKey::new(EngineId::Dsh, "s1"))
            .await
    });
    let follow = h.next_invoke("session/follow").await;
    let follow_id = follow["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "stream.item", "id": follow_id,
        "value": { "type": "baseline", "cursor": 12 }
    }))
    .await;
    h.send(json!({ "v": 1, "type": "stream.end", "id": follow_id, "reason": "done" }))
        .await;
    let page = h.next_invoke("session/page").await;
    assert_eq!(page["args"]["request"]["maxMessages"], 500);
    let page_id = page["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": page_id, "ok": true,
        "value": { "records": [
            {
                "type": "job/settled", "seq": 2, "time": 2,
                "data": {
                    "jobId": "job-1", "kind": "other", "label": "from-settled",
                    "startedAt": 9, "finishedAt": 2_000, "status": "completed", "exitCode": 0
                }
            },
            {
                "type": "job/registered", "seq": 1, "time": 1,
                "data": {
                    "jobId": "job-1", "kind": "bash", "label": "from-registered", "startedAt": 1_000
                }
            },
            {
                "type": "job/settled", "seq": 3, "time": 3,
                "data": {
                    "jobId": "job-2", "kind": "bash", "label": "orphan",
                    "startedAt": 50, "finishedAt": 80, "status": "killed"
                }
            },
            {
                "type": "job/registered", "seq": 4, "time": 4,
                "data": {
                    "jobId": "job-3", "kind": "bash", "label": "still going", "startedAt": 9_000
                }
            }
        ] }
    }))
    .await;

    let tasks = reading.await.unwrap().unwrap();
    let ids: Vec<_> = tasks.iter().map(|task| task.id.as_str()).collect();
    assert_eq!(ids, ["job-3", "job-1", "job-2"]);
    assert_eq!(tasks[0].status, agi_engine::BackgroundTaskStatus::Running);
    assert_eq!(tasks[1].status, agi_engine::BackgroundTaskStatus::Completed);
    assert_eq!(tasks[1].label, "from-registered");
    assert_eq!(tasks[1].kind, "bash");
    assert_eq!(tasks[1].started_at, 1_000);
    assert_eq!(tasks[1].exit_code, Some(0));
    assert_eq!(tasks[2].status, agi_engine::BackgroundTaskStatus::Killed);
    assert_eq!(tasks[2].label, "orphan");
    h.handle.abort();
}

async fn answer_follow(h: &mut Harness, cursor: i64) {
    let follow = h.next_invoke("session/follow").await;
    let follow_id = follow["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "stream.item", "id": follow_id,
        "value": { "type": "baseline", "cursor": cursor }
    }))
    .await;
    h.send(json!({ "v": 1, "type": "stream.end", "id": follow_id, "reason": "done" }))
        .await;
}

fn history_page(records: Value) -> Value {
    json!({ "records": records, "cursor": 42, "hasMore": false })
}

fn failed_turn_without_assistant() -> Value {
    json!([
        { "type": "event", "event": {
            "type": "turn/start", "seq": 1, "time": 10, "data": { "turn": 1 }
        }},
        { "type": "event", "event": {
            "type": "user/message", "seq": 2, "time": 11,
            "data": {
                "id": "message-1",
                "role": "user",
                "source": { "kind": "user" },
                "content": [{ "type": "text", "text": "Reply with exactly: linux-latest-ok" }]
            }
        }},
        { "type": "event", "event": {
            "type": "turn/end", "seq": 3, "time": 12,
            "data": { "turn": 1, "reason": { "kind": "error" } }
        }}
    ])
}

#[tokio::test]
async fn reads_history_from_session_events_on_a_new_dsh() {
    let mut h = start();
    h.hello_with(&["session/list", "session/follow", "session/events"])
        .await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s-new", "updatedAt": 1i64, "running": false }
    ]))
    .await;

    let engine = Arc::clone(&h.engine);
    let key = SessionKey::new(EngineId::Dsh, "s-new");
    let reading = tokio::spawn(async move { engine.records(&key, 50, None).await });

    answer_follow(&mut h, 42).await;
    let page = h.next_invoke("session/events").await;
    assert_eq!(page["args"]["request"]["throughSeq"], 42);
    assert_eq!(page["args"]["request"]["maxMessages"], 50);
    let page_id = page["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": page_id, "ok": true,
        "value": history_page(failed_turn_without_assistant())
    }))
    .await;

    let records = reading.await.unwrap().unwrap();
    let user = records
        .iter()
        .find(|record| record.kind == RecordKind::UserMessage)
        .expect("the prompt");
    assert_eq!(
        user.text.as_deref(),
        Some("Reply with exactly: linux-latest-ok")
    );
    assert_eq!(user.turn, Some(1));
    h.handle.abort();
}

#[tokio::test]
async fn prefers_session_events_when_an_old_dsh_exports_both() {
    let mut h = start();
    h.hello_with(&[
        "session/list",
        "session/follow",
        "session/page",
        "session/events",
    ])
    .await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s-old", "updatedAt": 1i64, "running": false }
    ]))
    .await;

    let engine = Arc::clone(&h.engine);
    let key = SessionKey::new(EngineId::Dsh, "s-old");
    let reading = tokio::spawn(async move { engine.records(&key, 50, None).await });

    answer_follow(&mut h, 7).await;
    let page = h.next_invoke("session/events").await;
    let page_id = page["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": page_id, "ok": true,
        "value": history_page(failed_turn_without_assistant())
    }))
    .await;

    let records = reading.await.unwrap().unwrap();
    assert!(records
        .iter()
        .any(|record| record.kind == RecordKind::UserMessage
            && record.text.as_deref() == Some("Reply with exactly: linux-latest-ok")
            && record.turn == Some(1)));
    h.handle.abort();
}

#[tokio::test]
async fn falls_back_to_session_page_when_events_is_unavailable() {
    let mut h = start();
    h.hello_with(&["session/list", "session/follow"]).await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s-fallback", "updatedAt": 1i64, "running": false }
    ]))
    .await;

    let engine = Arc::clone(&h.engine);
    let key = SessionKey::new(EngineId::Dsh, "s-fallback");
    let reading = tokio::spawn(async move { engine.records(&key, 50, None).await });

    answer_follow(&mut h, 9).await;
    let missing = h.next_invoke("session/events").await;
    let missing_id = missing["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": missing_id, "ok": false,
        "code": "gateway/invocation-unavailable",
        "message": "typert gateway: session/events: no active Remote method exports this endpoint"
    }))
    .await;
    let page = h.next_invoke("session/page").await;
    let page_id = page["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": page_id, "ok": true,
        "value": history_page(json!([
            { "type": "user/message", "seq": 1, "time": 10,
              "data": { "turn": 1, "content": [{ "type": "text", "text": "older" }] } }
        ]))
    }))
    .await;

    let records = reading.await.unwrap().unwrap();
    assert_eq!(records[0].text.as_deref(), Some("older"));
    h.handle.abort();
}

#[tokio::test]
async fn usage_history_reads_session_events_on_a_new_dsh() {
    let mut h = start();
    h.hello_with(&["session/list", "session/follow", "session/events"])
        .await;
    assert_eq!(h.next().await["type"], "welcome");
    h.answer_session_list(json!([
        { "sessionId": "s1", "updatedAt": 1_700_000_000_000i64, "running": false, "model": "deepseek-v4" }
    ]))
    .await;

    let engine = Arc::clone(&h.engine);
    let folding = tokio::spawn(async move { engine.usage_history().await });
    h.answer_next_list(json!([
        { "sessionId": "s1", "updatedAt": 1_700_000_000_000i64, "running": false, "model": "deepseek-v4" }
    ]))
    .await;
    answer_follow(&mut h, 42).await;
    let page = h.next_invoke("session/events").await;
    let page_id = page["id"].as_str().unwrap().to_string();
    h.send(json!({
        "v": 1, "type": "result", "id": page_id, "ok": true,
        "value": history_page(json!([
            { "type": "event", "event": {
                "type": "user/message", "seq": 1, "time": 1_700_000_000_000i64,
                "data": {
                    "id": "message-1", "role": "user", "source": { "kind": "user" },
                    "content": [{ "type": "text", "text": "hello" }]
                }
            }},
            { "type": "event", "event": {
                "type": "assistant/message", "seq": 2, "time": 1_700_000_001_000i64,
                "data": { "turn": 1, "step": 1,
                          "message": { "content": [{ "type": "text", "text": "hi" }],
                                       "source": { "kind": "model", "model": "deepseek-flash" } },
                          "usage": { "inputTokens": 20, "outputTokens": 2 } }
            }}
        ]))
    }))
    .await;

    let days = folding.await.unwrap().unwrap();
    assert_eq!(days.len(), 1);
    assert_eq!(days[0].messages, 2);
    assert_eq!(days[0].input_tokens, 20);
    assert_eq!(days[0].output_tokens, 2);
    h.handle.abort();
}
