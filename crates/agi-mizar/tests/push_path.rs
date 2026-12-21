//! What the computer tells the relay to push, and when.
//!
//! The island is drawn on a phone that is not running this program, so the only
//! thing this side can be tested on is the request it sends. A fake relay records
//! one request per push and the assertions are on the JSON body: the fields the
//! relay reads (`phase`, `rows`, `approvals`, `endLiveActivity`) are the contract
//! between three repositories, and a rename here is a card that never appears.

use std::sync::{Arc, Mutex};

use agi_core::Core;
use agi_mizar::activity::{self, Tracker};
use agi_mizar::net::identity::{Identity, Purpose};
use agi_mizar::{DeviceStore, MizarServer, RelayClient};
use agi_protocol::domain::{Interaction, InteractionKind, Session, SessionKey};
use agi_protocol::engine::EngineId;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

/// One request the fake relay received.
#[derive(Clone, Debug)]
struct Received {
    path: String,
    body: Value,
}

/// The requests that reached one path.
///
/// The activity loop reconciles once at startup, and its empty card can land
/// before a test's own push. Assertions should name the path they mean rather
/// than trusting arrival order.
fn requests_to(seen: &Arc<Mutex<Vec<Received>>>, path: &str) -> Vec<Received> {
    seen.lock()
        .unwrap()
        .iter()
        .filter(|request| request.path == path)
        .cloned()
        .collect()
}

/// A relay that records what it is told and answers `{"ok":true}`.
async fn fake_relay() -> (String, Arc<Mutex<Vec<Received>>>) {
    fake_relay_answering(r#"{"ok":true}"#).await
}

/// The same relay, answering an outcome a test needs to inspect.
async fn fake_relay_answering(answer: &'static str) -> (String, Arc<Mutex<Vec<Received>>>) {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let address = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((mut socket, _)) = listener.accept().await else {
                return;
            };
            let recorded = Arc::clone(&recorded);
            tokio::spawn(async move {
                let mut buffer = Vec::new();
                let mut chunk = [0u8; 4096];
                let (head_end, length) = loop {
                    let read = socket.read(&mut chunk).await.unwrap_or(0);
                    if read == 0 {
                        return;
                    }
                    buffer.extend_from_slice(&chunk[..read]);
                    if let Some(position) = buffer.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buffer[..position]).to_string();
                        let length = head
                            .lines()
                            .find_map(|line| {
                                let (name, value) = line.split_once(':')?;
                                name.eq_ignore_ascii_case("content-length")
                                    .then(|| value.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        if buffer.len() >= position + 4 + length {
                            break (position + 4, length);
                        }
                    }
                };
                let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
                let path = head
                    .lines()
                    .next()
                    .and_then(|line| line.split_whitespace().nth(1))
                    .unwrap_or_default()
                    .to_string();
                let body = serde_json::from_slice::<Value>(&buffer[head_end..head_end + length])
                    .unwrap_or(Value::Null);
                recorded.lock().unwrap().push(Received { path, body });
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{answer}",
                    answer.len()
                );
                let _ = socket.write_all(response.as_bytes()).await;
                let _ = socket.flush().await;
            });
        }
    });
    (format!("http://{address}"), seen)
}

async fn start() -> (Arc<MizarServer>, Arc<DeviceStore>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let store = DeviceStore::open(dir.path().join("devices.json"), "test-host").unwrap();
    // Pin the notification language so the English assertions below do not
    // depend on the machine running the test: the store falls back to the
    // desktop's own language until a phone registers one.
    let phone = store.issue("phone", None).unwrap();
    store.set_locale(&phone.device.id, "en-US").unwrap();
    let core = Core::new(Vec::new());
    core.start().await;
    let server = MizarServer::new(core, Arc::clone(&store), "/tmp/dsh-home");
    server.bind(0).await.unwrap();
    (server, store, dir)
}

fn card() -> activity::Card {
    activity::Card {
        rows: vec![activity::Row {
            session_id: "dsh:s-1".to_string(),
            title: "Refactor the parser".to_string(),
            running_since: 1_700_000_000_000,
            waiting_since: None,
            status: activity::RowStatus::Running,
            focus: None,
        }],
        approvals: vec![],
        pending: vec![],
    }
}

#[tokio::test]
async fn a_running_session_becomes_a_card_the_relay_can_start() {
    let (server, store, _dir) = start().await;
    let (base, seen) = fake_relay().await;
    server.attach_relay(RelayClient::new(base, "a-tunnel-token", 1));

    server.publish_card_for_tests(&card()).await;

    let requests: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|request| {
            request.body["rows"]
                .as_array()
                .is_some_and(|rows| !rows.is_empty())
        })
        .cloned()
        .collect();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].path, "/push/v1/activity");
    let body = &requests[0].body;
    // `start` is an upsert: the relay turns it into an update on a phone that
    // already has a card, so this side never has to know which phones do.
    assert_eq!(body["phase"], "start");
    assert_eq!(body["rows"][0]["sessionId"], "dsh:s-1");
    assert_eq!(body["rows"][0]["runningSince"], 1_700_000_000_000i64);
    assert_eq!(body["rows"][0]["status"], "running");
    assert_eq!(body["hostId"], store.host_id());
    assert_eq!(body["hostName"], "test-host");
    assert_eq!(body["snapshotVersion"], 2);
    assert!(body["eventId"]
        .as_str()
        .is_some_and(|id| id.starts_with("activity:")));
    assert_eq!(body["staleAfter"], 180);
    assert!(body["sentAt"].as_i64().is_some_and(|sent_at| sent_at > 0));
    assert!(body["rows"][0]["allowedDeviceIds"]
        .as_array()
        .is_some_and(|audience| audience
            .iter()
            .any(|id| id == &json!(store.devices()[0].id))));
    assert!(body["approvals"].as_array().unwrap().is_empty());
    // A stale foreground report must not suppress the start: the card is the
    // only thing that can appear when the phone was never opened for this turn.
    assert!(body["exceptDeviceIds"]
        .as_array()
        .is_some_and(Vec::is_empty));
}

#[tokio::test]
async fn a_dropped_end_is_not_a_delivered_card() {
    // An end addressed to a retired activity token comes back as `dropped`.
    // Treating that as success is how a finished card stayed on the Lock
    // Screen: the activity loop had no reason to publish the empty card again.
    let (server, _store, _dir) = start().await;
    let (base, _seen) =
        fake_relay_answering(r#"{"ok":true,"sent":0,"failed":0,"dropped":1}"#).await;
    server.attach_relay(RelayClient::new(base, "a-tunnel-token", 1));

    assert!(
        !server
            .publish_card_for_tests(&activity::Card::default())
            .await
    );
}

#[tokio::test]
async fn an_approval_rides_on_the_card_with_the_id_an_answer_will_name() {
    let (server, _store, _dir) = start().await;
    let (base, seen) = fake_relay().await;
    server.attach_relay(RelayClient::new(base, "a-tunnel-token", 1));

    let mut tracker = Tracker::default();
    let mut session = Session::bare(SessionKey::new(EngineId::Dsh, "s-1"), 1);
    session.running = true;
    session.title = Some("Refactor the parser".to_string());
    tracker.running(&session, 1_700_000_000_000);
    let interaction = Interaction {
        id: "request-1".to_string(),
        session: Some(SessionKey::new(EngineId::Dsh, "s-1")),
        kind: InteractionKind::Approval,
        title: "Bash".to_string(),
        detail: Some("rm -rf build".to_string()),
        requested_at: 1,
        questions: Vec::new(),
    };
    let card = tracker
        .approval_requested(&interaction)
        .expect("the card changed");

    server.publish_card_for_tests(&card).await;

    let requests = requests_to(&seen, "/push/v1/activity");
    let body = requests
        .iter()
        .find(|request| {
            request.body["approvals"]
                .as_array()
                .is_some_and(|a| !a.is_empty())
        })
        .map(|request| &request.body)
        .expect("the card with the approval");
    assert_eq!(body["approvals"][0]["requestId"], "request-1");
    assert_eq!(body["approvals"][0]["tool"], "Bash");
    assert_eq!(body["approvals"][0]["detail"], "rm -rf build");
    // The row stays: the turn is blocked, not over.
    assert_eq!(body["rows"][0]["sessionId"], "dsh:s-1");
}

#[tokio::test]
async fn a_finished_turn_ends_the_card_and_says_which_session() {
    let (server, store, _dir) = start().await;
    let (base, seen) = fake_relay().await;
    server.attach_relay(RelayClient::new(base, "a-tunnel-token", 1));

    let key = SessionKey::new(EngineId::Dsh, "s-1");
    server
        .publish_turn_end_for_tests(&key, "Refactor the parser", true)
        .await;

    let requests = requests_to(&seen, "/push/v1/notify");
    assert_eq!(requests[0].path, "/push/v1/notify");
    let body = &requests[0].body;
    assert_eq!(body["kind"], "turn_end");
    assert_eq!(body["sessionId"], "dsh:s-1");
    // The last row finished, so the same request brings the island down: one
    // call, because the two facts are only true together.
    assert_eq!(body["endLiveActivity"], true);
    assert_eq!(body["hostId"], store.host_id());
    assert_eq!(body["hostName"], "test-host");
    assert_eq!(body["reason"], "completed");
    assert!(body["eventId"]
        .as_str()
        .is_some_and(|id| id.starts_with("turn:")));
    assert_eq!(
        body["allowedDeviceIds"],
        json!([store.devices()[0].id.clone()])
    );
    assert_eq!(
        body["iosAllowedDeviceIds"],
        json!([store.devices()[0].id.clone()])
    );
    assert_eq!(body["body"], "Refactor the parser is done");
    // An end push must reach even a device the host still believes is on
    // screen: a stale presence report must not leave the card counting.
    assert!(body["exceptDeviceIds"]
        .as_array()
        .is_some_and(Vec::is_empty));
}

#[tokio::test]
async fn a_finished_turn_does_not_exclude_a_foreground_device_from_the_end_push() {
    let (server, _store, _dir) = start().await;
    let (base, seen) = fake_relay().await;
    server.attach_relay(RelayClient::new(base, "a-tunnel-token", 1));
    server.set_foreground_for_tests("phone-1", true);
    let key = SessionKey::new(EngineId::Dsh, "s-1");
    server
        .publish_turn_end_for_tests(&key, "Refactor the parser", true)
        .await;
    let requests = requests_to(&seen, "/push/v1/notify");
    let body = &requests[0].body;
    assert_eq!(body["endLiveActivity"], true);
    assert!(body["exceptDeviceIds"]
        .as_array()
        .is_some_and(Vec::is_empty));
}

/// One question batch, shaped the way the DSH adapter hands it over.
fn question_batch() -> Interaction {
    Interaction {
        id: "qs-1".to_string(),
        session: Some(SessionKey::new(EngineId::Dsh, "s-1")),
        kind: InteractionKind::Question,
        title: "Which database should this use?".to_string(),
        detail: None,
        requested_at: 1_700_000_000_000,
        questions: vec![agi_protocol::domain::Question {
            id: "q1".to_string(),
            text: "Which database should this use?".to_string(),
            header: Some("Storage".to_string()),
            detail: None,
            options: vec!["Postgres".to_string(), "SQLite".to_string()],
            multi_select: false,
        }],
    }
}

#[tokio::test]
async fn a_question_reaches_a_device_the_host_still_believes_is_on_screen() {
    // The incident this pins (2026-11-13, iPhone app 0.9.9): the operator asked
    // for help on the desktop, the DSH window drew the question with its
    // options, and the phone was never woken. The app had reported itself on
    // screen seconds before, iOS suspended it without delivering the scene
    // change, and the host kept excluding it from the only push that could have
    // told anybody -- for the whole seven minutes the agent sat blocked. An
    // interaction is one push, so the exclusion has to fail open.
    let (server, _store, _dir) = start().await;
    let (base, seen) = fake_relay().await;
    server.attach_relay(RelayClient::new(base, "a-tunnel-token", 1));
    server.set_foreground_for_tests("phone-1", true);

    server.notify_interaction_for_tests(&question_batch()).await;

    let requests: Vec<_> = seen
        .lock()
        .unwrap()
        .iter()
        .filter(|request| request.path == "/push/v1/notify")
        .cloned()
        .collect();
    assert_eq!(requests.len(), 1, "one wake-up per interaction");
    assert_eq!(requests[0].path, "/push/v1/notify");
    assert!(
        requests[0].body["exceptDeviceIds"]
            .as_array()
            .is_some_and(Vec::is_empty),
        "a stale foreground report suppressed the only wake-up: {}",
        requests[0].body
    );
}

#[tokio::test]
async fn a_question_push_names_the_session_and_the_text_to_draw() {
    let (server, store, _dir) = start().await;
    let (base, seen) = fake_relay().await;
    server.attach_relay(RelayClient::new(base, "a-tunnel-token", 1));

    server.notify_interaction_for_tests(&question_batch()).await;

    let requests = requests_to(&seen, "/push/v1/notify");
    let body = &requests[0].body;
    // The phone's delegate classifies by `kind`, opens by `sessionId`, and shows
    // `title`/`body` as they are: the copy itself is written on this side.
    assert_eq!(body["kind"], "question");
    assert_eq!(body["sessionId"], "dsh:s-1");
    assert_eq!(body["threadId"], "dsh:s-1");
    assert_eq!(body["body"], "Which database should this use?");
    assert!(body["title"].is_string());
    assert_eq!(body["timeSensitive"], true);
    // The banner has to name the machine that is blocked. The session is not in
    // this core's snapshot, so the subtitle is the host alone -- never the
    // dangling "test-host · " a naive join would leave.
    assert_eq!(body["hostName"], "test-host");
    assert_eq!(body["hostId"], store.host_id());
    assert_eq!(body["subtitle"], "test-host");
    assert_eq!(body["callId"], "qs-1");
    assert!(body["eventId"]
        .as_str()
        .is_some_and(|id| id.starts_with(&format!("alert:{}:", store.host_id()))));
    assert!(body["sentAt"].as_i64().is_some_and(|sent_at| sent_at > 0));
    assert_eq!(
        body["allowedDeviceIds"],
        json!([store.devices()[0].id.clone()])
    );
    assert_eq!(
        body["iosAllowedDeviceIds"],
        json!([store.devices()[0].id.clone()])
    );
    // A repeated wake-up for the same interaction replaces its banner instead
    // of stacking a second one.
    assert_eq!(body["collapseId"], "qs-1");
}

#[tokio::test]
async fn an_approval_alert_carries_its_request_and_authorized_audience() {
    let (server, store, _dir) = start().await;
    let (base, seen) = fake_relay().await;
    server.attach_relay(RelayClient::new(base, "a-tunnel-token", 1));
    let mut approval = question_batch();
    approval.id = "approval-1".to_string();
    approval.kind = InteractionKind::Approval;
    approval.detail = Some("rm -rf build".to_string());

    server.notify_interaction_for_tests(&approval).await;

    let body = &requests_to(&seen, "/push/v1/notify")[0].body;
    assert_eq!(body["kind"], "approval");
    assert_eq!(body["hostId"], store.host_id());
    assert_eq!(body["requestId"], "approval-1");
    assert_eq!(
        body["eventId"],
        format!("alert:{}:approval-1", store.host_id())
    );
    assert_eq!(
        body["allowedDeviceIds"],
        json!([store.devices()[0].id.clone()])
    );
}

#[tokio::test]
async fn a_card_for_a_punched_connection_advertises_what_the_phone_needs() {
    // `host.info` is how a phone learns there is a direct path at all; the
    // candidate list is what the signalling channel then hands out.
    let (server, _store, _dir) = start().await;
    let reach = agi_mizar::net::engine::Reach::default();
    reach.set_port(51_234);
    let (punches, _punches) = tokio::sync::mpsc::channel(1);
    server.attach_direct_path("an-endpoint-id", reach, punches);
    assert_eq!(server.net_endpoint_id().as_deref(), Some("an-endpoint-id"));

    // The identity the engine derives is base64url of an Ed25519 key: 43
    // characters, so a phone can put it in a ticket without escaping.
    let identity = Identity::derive(b"a tunnel secret", Purpose::Host);
    assert_eq!(identity.endpoint_id().len(), 43);
    assert_eq!(
        serde_json::to_string(&json!(identity.endpoint_id()))
            .unwrap()
            .len(),
        45
    );
}

#[tokio::test]
async fn the_signal_channel_answers_in_the_shape_the_phone_decodes() {
    // Cross-language contract: `MizarNetSignal` on the phone decodes exactly
    // these keys, and a `v` it does not know is a channel it refuses. The
    // candidate keys are the ones `MizarNetCandidate` reads.
    let (server, store, _dir) = start().await;
    let issued = store.issue("phone", None).expect("a token");
    let reach = agi_mizar::net::engine::Reach::default();
    reach.set_port(51_234);
    let (punches, _punches) = tokio::sync::mpsc::channel(1);
    server.attach_direct_path("an-endpoint-id", reach, punches);

    let url = format!("ws://127.0.0.1:{}/mizar-net/signal", server.port());
    let (mut socket, _) = connect_async(url).await.expect("a socket");
    socket
        .send(Message::Text(
            json!({
                "v": 1,
                "type": "hello",
                "endpointId": "the-phone",
                "candidates": [],
                "token": issued.token,
            })
            .to_string(),
        ))
        .await
        .expect("the hello goes out");

    let reply = socket.next().await.expect("an answer").expect("a frame");
    let value: Value = serde_json::from_str(reply.to_text().expect("text")).expect("JSON");
    assert_eq!(value["v"], 1);
    assert_eq!(value["type"], "hello");
    assert_eq!(value["endpointId"], "an-endpoint-id");
    let candidates = value["candidates"].as_array().expect("an array");
    // A machine with no interfaces enumerated still answers with an array; when
    // there is one, every row has the four keys the phone reads.
    for candidate in candidates {
        assert_eq!(candidate["kind"], "host");
        assert!(candidate["address"].is_string());
        assert_eq!(candidate["port"], 51_234);
        assert!(candidate["priority"].is_u64());
    }
}

#[tokio::test]
async fn the_signal_channel_refuses_a_phone_this_host_never_paired() {
    let (server, _store, _dir) = start().await;
    let reach = agi_mizar::net::engine::Reach::default();
    reach.set_port(51_234);
    let (punches, _punches) = tokio::sync::mpsc::channel(1);
    server.attach_direct_path("an-endpoint-id", reach, punches);

    let url = format!("ws://127.0.0.1:{}/mizar-net/signal", server.port());
    let (mut socket, _) = connect_async(url).await.expect("a socket");
    socket
        .send(Message::Text(
            json!({
                "v": 1,
                "type": "hello",
                "endpointId": "a-stranger",
                "candidates": [],
                "token": "not-a-token-this-host-issued",
            })
            .to_string(),
        ))
        .await
        .expect("sent");

    // The endpoint sits on the whole network: a stranger must not be told where
    // this computer is, so the channel ends without an answer.
    let next = socket.next().await;
    match next {
        None => {}
        Some(Ok(Message::Close(_))) => {}
        Some(Ok(other)) => panic!("a stranger was answered with {other:?}"),
        Some(Err(_)) => {}
    }
}

/// Send one hello over a fresh socket and return the first frame the host sends.
async fn handshake(server: &Arc<MizarServer>, token: &str, account: Option<&str>) -> Value {
    let url = format!("ws://127.0.0.1:{}/mizar/v1/ws", server.port());
    let (mut socket, _) = connect_async(url).await.expect("a socket");
    let mut hello = json!({ "v": 1, "type": "hello", "token": token, "protocolVersion": 1 });
    if let Some(account) = account {
        hello["accountId"] = json!(account);
    }
    socket
        .send(Message::Text(hello.to_string()))
        .await
        .expect("the hello goes out");
    let frame = socket.next().await.expect("an answer").expect("a frame");
    let value: Value =
        serde_json::from_str(frame.to_text().expect("text")).expect("the answer is JSON");
    let _ = socket.close(None).await;
    value
}

#[tokio::test]
async fn a_phone_signed_in_to_another_account_is_refused() {
    let (server, store, _dir) = start().await;
    let issued = store.issue("phone", None).expect("a token");
    server.set_account_user(Some("account-a".to_string()));

    // Same phone, same token, different account: the pairing code proves whoever
    // scanned it stood at the screen, not that the two accounts are the same.
    let refused = handshake(&server, &issued.token, Some("account-b")).await;
    assert_eq!(refused["type"], "error");
    assert_eq!(refused["code"], "UNAUTHENTICATED");

    // The same account is the ordinary case.
    let welcome = handshake(&server, &issued.token, Some("account-a")).await;
    assert_eq!(welcome["type"], "welcome");
}

#[tokio::test]
async fn a_phone_that_says_nothing_about_its_account_is_left_as_it_was() {
    // Every phone built before this field existed omits it, and a host that
    // treated "silent" as "different" would have stranded them all.
    let (server, store, _dir) = start().await;
    let issued = store.issue("phone", None).expect("a token");
    server.set_account_user(Some("account-a".to_string()));
    assert_eq!(
        handshake(&server, &issued.token, None).await["type"],
        "welcome"
    );

    // A desktop that is signed out asks nothing of anybody.
    server.set_account_user(None);
    assert_eq!(
        handshake(&server, &issued.token, Some("account-b")).await["type"],
        "welcome"
    );
}

/// Open a phone socket, say hello, and return it ready for commands.
async fn phone(server: &Arc<MizarServer>, token: &str) -> PhoneSocket {
    let url = format!("ws://127.0.0.1:{}/mizar/v1/ws", server.port());
    let (mut socket, _) = connect_async(url).await.expect("a socket");
    socket
        .send(Message::Text(
            json!({
                "v": 1, "type": "hello", "id": "h1",
                "payload": { "token": token, "appVersion": "0.1.0" },
            })
            .to_string(),
        ))
        .await
        .expect("the hello goes out");
    let welcome = next_frame(&mut socket).await;
    assert_eq!(welcome["type"], "welcome", "{welcome}");
    socket
}

type PhoneSocket = tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>;

/// Read one frame from a phone socket, skipping whatever arrives before it.
async fn next_frame(socket: &mut PhoneSocket) -> Value {
    let message = socket.next().await.expect("a frame").expect("text");
    let value: Value = serde_json::from_str(message.to_text().expect("text")).expect("JSON");
    value
}

/// Send one command and return its answer, ignoring frames that are not it.
async fn call(socket: &mut PhoneSocket, method: &str, payload: Value) -> Value {
    socket
        .send(Message::Text(
            json!({ "v": 1, "type": method, "id": "command-1", "payload": payload }).to_string(),
        ))
        .await
        .expect("the command goes out");
    loop {
        let value = next_frame(socket).await;
        if value.get("id").and_then(Value::as_str) == Some("command-1") {
            return value;
        }
    }
}

#[tokio::test]
async fn the_mute_list_a_phone_registers_with_is_forwarded_to_the_relay() {
    // The switch lives in the app, but the app is not asked before iOS draws a
    // banner for a backgrounded phone. The only place it can take effect is the
    // sender, so `push.register` has to carry it to the relay -- which is what
    // this asserts, on the wire rather than on the parsed struct.
    let (server, store, _dir) = start().await;
    let (base, seen) = fake_relay().await;
    server.attach_relay(RelayClient::new(base, "a-tunnel-token", 1));
    let issued = store.issue("phone", None).expect("a token");
    let mut socket = phone(&server, &issued.token).await;

    let answer = call(
        &mut socket,
        "push.register",
        json!({
            "token": "push-token",
            "platform": "ios",
            "environment": "sandbox",
            "mutedKinds": ["approval"],
        }),
    )
    .await;
    assert_eq!(answer["type"], "ok", "{answer}");
    let registrations = requests_to(&seen, "/push/v1/register");
    let body = &registrations
        .last()
        .expect("the registration reached the relay")
        .body;
    assert_eq!(body["mutedKinds"], json!(["approval"]));

    // A list the host cannot use is forwarded as an empty array, not as the
    // garbage and not by leaving the key out. Either would work for the relay --
    // it treats both as "nothing muted" -- but an absent key is
    // indistinguishable from a phone built before the setting existed, and the
    // operator reading `/push/v1/status` is better served by "it sent a list and
    // nothing in it was usable".
    let answer = call(
        &mut socket,
        "push.register",
        json!({
            "token": "push-token",
            "platform": "ios",
            "environment": "sandbox",
            "mutedKinds": ["invented", 7, "   "],
        }),
    )
    .await;
    assert_eq!(answer["type"], "ok", "{answer}");
    let registrations = requests_to(&seen, "/push/v1/register");
    let body = &registrations
        .last()
        .expect("the second registration reached the relay")
        .body;
    assert_eq!(body["mutedKinds"], json!([]));

    // And a phone that never heard of the setting sends no key at all.
    let answer = call(
        &mut socket,
        "push.register",
        json!({ "token": "push-token", "platform": "ios", "environment": "sandbox" }),
    )
    .await;
    assert_eq!(answer["type"], "ok", "{answer}");
    let registrations = requests_to(&seen, "/push/v1/register");
    let body = &registrations
        .last()
        .expect("the third registration reached the relay")
        .body;
    assert!(body.get("mutedKinds").is_none(), "{body}");
}

#[tokio::test]
async fn android_push_capability_is_forwarded_only_for_the_supported_version() {
    let (server, store, _dir) = start().await;
    let (base, seen) = fake_relay().await;
    server.attach_relay(RelayClient::new(base, "a-tunnel-token", 1));
    let issued = store.issue("android", None).expect("a token");
    let mut socket = phone(&server, &issued.token).await;

    let supported = call(
        &mut socket,
        "push.register",
        json!({
            "token": "fcm-token",
            "platform": "android",
            "androidPushVersion": 1,
        }),
    )
    .await;
    assert_eq!(supported["type"], "ok", "{supported}");
    let registrations = requests_to(&seen, "/push/v1/register");
    let body = &registrations
        .last()
        .expect("the registration reached the relay")
        .body;
    assert_eq!(body["androidPushVersion"], 1);

    let unsupported = call(
        &mut socket,
        "push.register",
        json!({
            "token": "fcm-token",
            "platform": "android",
            "androidPushVersion": 2,
        }),
    )
    .await;
    assert_eq!(unsupported["type"], "ok", "{unsupported}");
    let registrations = requests_to(&seen, "/push/v1/register");
    let body = &registrations
        .last()
        .expect("the second registration reached the relay")
        .body;
    assert!(body.get("androidPushVersion").is_none(), "{body}");
}

#[tokio::test]
async fn an_unbridged_turn_end_is_silent() {
    let (server, _store, _dir) = start().await;
    let (base, seen) = fake_relay().await;
    server.attach_relay(RelayClient::new(base, "a-tunnel-token", 1));

    let key = SessionKey::new(EngineId::Dsh, "s-unbridged");
    server
        .publish_turn_end_unbridged_for_tests(&key, "Never announced", true)
        .await;

    assert!(
        requests_to(&seen, "/push/v1/notify").is_empty(),
        "a completion for a turn that never had a bridge must not reach the relay"
    );
}

#[tokio::test]
async fn a_heartbeat_republishes_the_card_with_a_marker() {
    let (server, _store, _dir) = start().await;
    let (base, seen) = fake_relay().await;
    server.attach_relay(RelayClient::new(base, "a-tunnel-token", 1));

    server.publish_card_heartbeat_for_tests(&card()).await;

    let requests = requests_to(&seen, "/push/v1/activity");
    let body = requests
        .iter()
        .find(|request| request.body["heartbeat"] == true)
        .map(|request| &request.body)
        .expect("the heartbeat reached the relay");
    assert!(!body["rows"].as_array().unwrap().is_empty());
    assert!(body["revision"].as_u64().is_some());
}
