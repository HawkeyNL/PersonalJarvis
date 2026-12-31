//! The whole service against a local mock Discord (WebSocket and REST on one
//! port). All ids and messages are synthetic.

use std::{
    io::Write,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{unix::OwnedReadHalf, TcpListener, TcpStream, UnixStream},
    sync::mpsc,
};
use tokio_tungstenite::{
    tungstenite::{
        handshake::derive_accept_key,
        protocol::{frame::CloseFrame, Role},
        Message as Frame,
    },
    WebSocketStream,
};

use crate::{
    creds::Token,
    discord::{gateway_base, Discord, MAX_FRAME_BYTES},
    gateway::{self, Shared},
    hub::{Hub, RING_EVENTS},
    server, Channel, Disconnect, EventKind, GapReason, IngestError, Issue, Message, Request,
    Snowflake, State, MAX_CONTENT_CHARS, MAX_REQUEST_BYTES,
};

const TOKEN: &str = "fake-token-for-tests-0001";
const TEXT: &str = "synthetic BUY text";
const WAIT: Duration = Duration::from_secs(10);

fn id(raw: u64) -> Snowflake {
    raw.to_string().try_into().unwrap()
}

fn channel() -> Channel {
    Channel {
        guild_id: id(500),
        channel_id: id(600),
    }
}

type RestReply = (u16, Vec<(&'static str, String)>, Value);
type Rest = Box<dyn FnMut(&str) -> RestReply + Send>;

struct Mock {
    base: String,
    sockets: mpsc::UnboundedReceiver<WebSocketStream<TcpStream>>,
    /// REST request heads, in order.
    requests: Arc<Mutex<Vec<String>>>,
}

impl Mock {
    async fn start(mut rest: Rest) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (sender, sockets) = mpsc::unbounded_channel();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let log = requests.clone();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    head.push(stream.read_u8().await.unwrap());
                }
                let head = String::from_utf8(head).unwrap();
                let lower = head.to_lowercase();
                assert!(lower.contains("\r\nuser-agent: jarvis-signal-ingest/"));
                if let Some(key) = lower.find("sec-websocket-key: ").map(|at| at + 19) {
                    // The token goes in IDENTIFY only.
                    assert!(!head.contains(TOKEN));
                    let key = head[key..].split("\r\n").next().unwrap();
                    let accept = derive_accept_key(key.as_bytes());
                    let reply = format!("HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Accept: {accept}\r\n\r\n");
                    stream.write_all(reply.as_bytes()).await.unwrap();
                    let socket = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
                    let _ = sender.send(socket);
                    continue;
                }
                assert!(head.starts_with("GET "));
                assert!(head.contains(&format!("authorization: {TOKEN}\r\n")));
                let path = head.split(' ').nth(1).unwrap().to_string();
                let (status, headers, body) = rest(&path);
                log.lock().unwrap().push(path);
                let body = body.to_string();
                let mut reply = format!(
                    "HTTP/1.1 {status} X\r\nConnection: close\r\nContent-Length: {}\r\n",
                    body.len()
                );
                for (name, value) in headers {
                    reply.push_str(&format!("{name}: {value}\r\n"));
                }
                let _ = stream
                    .write_all(format!("{reply}\r\n{body}").as_bytes())
                    .await;
            }
        });
        Self {
            base,
            sockets,
            requests,
        }
    }

    fn discord(&self) -> Discord {
        Discord::build(
            Token::parse(TOKEN.as_bytes()).unwrap(),
            self.base.clone(),
            self.base.clone(),
            false,
            Duration::from_millis(10),
        )
        .unwrap()
    }

    /// The service with one allowlisted channel, its gateway running.
    fn run(&self) -> Arc<Shared> {
        let shared = Arc::new(Shared::new(
            Some(self.discord()),
            vec![channel()],
            "/nonexistent".into(),
            false,
        ));
        tokio::spawn(gateway::run(shared.clone()));
        shared
    }

    /// The next gateway connection, after HELLO.
    async fn gateway(&mut self, heartbeat_ms: u64) -> Gateway {
        let socket = tokio::time::timeout(WAIT, self.sockets.recv()).await;
        let mut gateway = Gateway(socket.expect("no connection").unwrap());
        gateway
            .send(
                json!({"op": 10, "d": {"heartbeat_interval": heartbeat_ms}, "s": null, "t": null}),
            )
            .await;
        gateway
    }

    /// A connection that identified and got READY.
    async fn ready(&mut self) -> Gateway {
        let mut gateway = self.gateway(60_000).await;
        assert_eq!(gateway.recv().await["op"], 2);
        gateway.send_ready().await;
        assert_eq!(gateway.recv().await["op"], 14);
        gateway
    }

    async fn no_new_connection(&mut self) {
        let more = tokio::time::timeout(Duration::from_millis(400), self.sockets.recv()).await;
        assert!(more.is_err(), "reconnected after a refusal");
    }
}

fn no_rest() -> Rest {
    Box::new(|path| panic!("unexpected REST call {path}"))
}

/// The allowlisted channel exists and has no missed messages.
fn quiet_rest() -> Rest {
    Box::new(|path| match path {
        "/channels/600" => (
            200,
            vec![],
            json!({"id": "600", "type": 0, "guild_id": "500"}),
        ),
        _ => (200, vec![], json!([])),
    })
}

struct Gateway(WebSocketStream<TcpStream>);

impl Gateway {
    async fn send(&mut self, value: Value) {
        self.0.send(Frame::text(value.to_string())).await.unwrap();
    }

    async fn dispatch(&mut self, seq: u64, name: &str, data: Value) {
        self.send(json!({"op": 0, "s": seq, "t": name, "d": data}))
            .await;
    }

    async fn send_ready(&mut self) {
        // The resume URL is not a Discord host, so it must be ignored.
        let ready = json!({"session_id": "s-1", "resume_gateway_url": "wss://evil.example", "guilds": [{"id": "1"}]});
        self.dispatch(1, "READY", ready).await;
    }

    /// The next frame the client sent; panics when it hung up instead.
    async fn recv(&mut self) -> Value {
        let frame = tokio::time::timeout(WAIT, self.0.next()).await.unwrap();
        serde_json::from_str(frame.unwrap().unwrap().to_text().unwrap()).unwrap()
    }

    async fn close(&mut self, code: u16) {
        let frame = CloseFrame {
            code: code.into(),
            reason: "".into(),
        };
        self.0.close(Some(frame)).await.unwrap();
    }
}

fn message(raw: u64, content: &str) -> Value {
    json!({
        "id": raw.to_string(), "channel_id": "600", "guild_id": "500", "type": 0,
        "author": {"id": "700", "username": "someone"}, "content": content,
        "timestamp": "2026-01-01T00:00:00+00:00", "edited_timestamp": null, "attachments": []
    })
}

fn with(mut base: Value, extra: Value) -> Value {
    for (key, value) in extra.as_object().unwrap() {
        base[key] = value.clone();
    }
    base
}

/// Everything in the ring once it holds `count` entries.
async fn events(hub: &Hub, count: u64) -> Vec<Value> {
    let mut latest = hub.latest.subscribe();
    tokio::time::timeout(WAIT, latest.wait_for(|seq| *seq >= count))
        .await
        .expect("too few events")
        .unwrap();
    let lines = hub.read(0, RING_EVENTS).lines;
    lines
        .iter()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

async fn until(shared: &Shared, state: State) {
    tokio::time::timeout(WAIT, async {
        while shared.status().state != state {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never {state:?}: {:?}", shared.status()));
}

#[tokio::test]
async fn identifies_honestly_and_streams_allowlisted_messages_only() {
    let mut mock = Mock::start(quiet_rest()).await;
    let shared = mock.run();
    let mut gateway = mock.gateway(60_000).await;
    assert_eq!(
        gateway.recv().await,
        json!({"op": 2, "d": {"token": TOKEN, "compress": false, "properties": {
            "os": "linux", "browser": "jarvis-signal-ingest", "device": "jarvis-signal-ingest"}}})
    );
    gateway.send_ready().await;
    let subscription = gateway.recv().await;
    assert_eq!(
        (&subscription["op"], &subscription["d"]["guild_id"]),
        (&json!(14), &json!("500"))
    );
    until(&shared, State::Connected).await;

    let edit = json!({"edited_timestamp": "2026-01-01T00:01:00.250000+00:00", "content": "edited"});
    for (name, data) in [
        // Dropped: another channel, another guild, a direct message, noise.
        (
            "MESSAGE_CREATE",
            with(message(1, TEXT), json!({"channel_id": "601"})),
        ),
        (
            "MESSAGE_CREATE",
            with(message(2, TEXT), json!({"guild_id": "501"})),
        ),
        (
            "MESSAGE_CREATE",
            with(message(3, TEXT), json!({"guild_id": null})),
        ),
        (
            "TYPING_START",
            json!({"channel_id": "600", "guild_id": "500"}),
        ),
        (
            "MESSAGE_REACTION_ADD",
            json!({"channel_id": "600", "guild_id": "500"}),
        ),
        // Kept.
        ("MESSAGE_CREATE", message(4 << 22, TEXT)),
        (
            "MESSAGE_CREATE",
            with(
                message(5, "reply"),
                json!({"type": 19,
            "message_reference": {"type": 0, "message_id": "9"}, "attachments": [{"id": "1"}]}),
            ),
        ),
        (
            "MESSAGE_CREATE",
            with(
                message(6, "forward"),
                json!({
            "message_reference": {"type": 1, "message_id": "9"}}),
            ),
        ),
        // Link previews: without content, and as a full message.
        (
            "MESSAGE_UPDATE",
            json!({"id": "5", "channel_id": "600", "guild_id": "500", "embeds": []}),
        ),
        ("MESSAGE_UPDATE", message(5, "reply")),
        ("MESSAGE_UPDATE", with(message(5, "reply"), edit.clone())),
        // The preview of the edited text repeats its edit time.
        ("MESSAGE_UPDATE", with(message(5, "reply"), edit)),
        (
            "MESSAGE_DELETE",
            json!({"id": "6", "channel_id": "600", "guild_id": "500"}),
        ),
        (
            "MESSAGE_DELETE_BULK",
            json!({"ids": ["4", "5"], "channel_id": "600", "guild_id": "500"}),
        ),
        (
            "MESSAGE_CREATE",
            with(message(7, TEXT), json!({"author": 12})),
        ),
        (
            "MESSAGE_CREATE",
            message(8, &"é".repeat(MAX_CONTENT_CHARS + 1)),
        ),
    ] {
        gateway.dispatch(2, name, data).await;
    }
    let events = events(&shared.hub, 9).await;
    let kinds: Vec<_> = events
        .iter()
        .map(|line| match line.get("event") {
            Some(event) => format!(
                "{} {}",
                event["kind"].as_str().unwrap(),
                event["message_id"].as_str().unwrap()
            ),
            None => line["gap"]["reason"].as_str().unwrap().to_string(),
        })
        .collect();
    assert_eq!(
        kinds,
        [
            "create 16777216",
            "create 5",
            "create 6",
            "update 5",
            "delete 6",
            "delete 4",
            "delete 5",
            "undecodable",
            "create 8"
        ]
    );
    assert_eq!(
        events[0]["event"],
        json!({"seq": 1, "kind": "create", "backfilled": false, "message_id": "16777216",
            "channel_id": "600", "guild_id": "500", "author_id": "700", "content": TEXT,
            "content_truncated": false, "reply_to": null, "created_at_ms": 1_420_070_400_004_i64,
            "edited_at_ms": null, "has_attachments": false})
    );
    assert_eq!(events[1]["event"]["reply_to"], "9");
    assert_eq!(events[1]["event"]["has_attachments"], true);
    assert_eq!(events[2]["event"]["reply_to"], Value::Null);
    assert_eq!(events[3]["event"]["content"], "edited");
    assert_eq!(events[3]["event"]["edited_at_ms"], 1_767_225_660_250_i64);
    assert_eq!(events[4]["event"]["content"], Value::Null);
    assert_eq!(
        events[7]["gap"],
        json!({"seq": 8, "reason": "undecodable", "channel_id": "600"})
    );
    assert_eq!(
        events[8]["event"]["content"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        MAX_CONTENT_CHARS
    );
    assert_eq!(events[8]["event"]["content_truncated"], true);

    // An empty allowlist hangs up and stays idle.
    shared.set_channels(vec![]);
    until(&shared, State::Idle).await;
    mock.no_new_connection().await;
}

#[tokio::test]
async fn resumes_after_a_missed_heartbeat_ack_and_a_reconnect_request() {
    // One backfill check for READY, none for the resumed sessions.
    let mut mock = Mock::start(quiet_rest()).await;
    let shared = mock.run();
    let mut gateway = mock.gateway(100).await;
    assert_eq!(gateway.recv().await["op"], 2);
    gateway.send_ready().await;
    gateway
        .dispatch(5, "MESSAGE_CREATE", message(1, TEXT))
        .await;
    let mut beats = Vec::new();
    // Ack the first heartbeat only.
    while beats.len() < 2 {
        let frame = gateway.recv().await;
        if frame["op"] == 1 {
            if beats.is_empty() {
                gateway.send(json!({"op": 11})).await;
            }
            beats.push(frame["d"].clone());
        }
    }
    assert_eq!(beats[1], 5);
    assert!(!matches!(
        tokio::time::timeout(WAIT, gateway.0.next()).await.unwrap(),
        Some(Ok(_))
    ));

    let resume = json!({"op": 6, "d": {"token": TOKEN, "session_id": "s-1", "seq": 5}});
    let mut gateway = mock.gateway(60_000).await;
    assert_eq!(gateway.recv().await, resume);
    assert_eq!(
        shared.status().last_disconnect,
        Some(Disconnect::HeartbeatTimeout)
    );
    gateway.dispatch(6, "RESUMED", json!({})).await;
    assert_eq!(gateway.recv().await["op"], 14);
    // A heartbeat asked for by the server is answered at once.
    gateway.send(json!({"op": 1, "d": null})).await;
    assert_eq!(gateway.recv().await, json!({"op": 1, "d": 6}));
    gateway.send(json!({"op": 7, "d": null})).await;

    let mut gateway = mock.gateway(60_000).await;
    assert_eq!(gateway.recv().await["d"]["seq"], 6);
    gateway.dispatch(7, "RESUMED", json!({})).await;
    until(&shared, State::Connected).await;
    let channel_checks = mock
        .requests
        .lock()
        .unwrap()
        .iter()
        .filter(|p| *p == "/channels/600")
        .count();
    assert_eq!(channel_checks, 1);
}

#[tokio::test]
async fn a_lost_session_backfills_from_the_last_seen_message() {
    let seen = u64::from_str_radix("7fffffffffff0000", 16).unwrap();
    let mut mock = Mock::start(Box::new(move |path| {
        let missed = json!([
            message(seen + 3, "third"),
            message(seen + 2, "second"),
            message(seen + 1, "first")
        ]);
        match path {
            "/channels/600" => (
                200,
                vec![],
                json!({"id": "600", "type": 0, "guild_id": "500"}),
            ),
            _ if path == format!("/channels/600/messages?limit=100&after={seen}") => {
                (200, vec![], missed)
            }
            _ => (200, vec![], json!([])),
        }
    }))
    .await;
    let shared = mock.run();
    let mut gateway = mock.ready().await;
    gateway
        .dispatch(2, "MESSAGE_CREATE", message(seen, TEXT))
        .await;
    events(&shared.hub, 1).await;
    drop(gateway);

    let mut gateway = mock.gateway(60_000).await;
    assert_eq!(gateway.recv().await["op"], 6);
    gateway.send(json!({"op": 9, "d": false})).await;
    drop(gateway);
    let mut gateway = mock.ready().await;
    let lines = events(&shared.hub, 4).await;
    let got: Vec<_> = lines
        .iter()
        .map(|l| {
            (
                l["event"]["content"].as_str().unwrap(),
                l["event"]["backfilled"].as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        got,
        [
            (TEXT, false),
            ("first", true),
            ("second", true),
            ("third", true)
        ]
    );
    // The live copy of a backfilled message still arrives, once.
    for seq in [2, 3] {
        gateway
            .dispatch(seq, "MESSAGE_CREATE", message(seen + 3, "third"))
            .await;
    }
    gateway
        .dispatch(4, "MESSAGE_CREATE", message(seen + 4, "fourth"))
        .await;
    let lines = events(&shared.hub, 6).await;
    assert_eq!(lines.len(), 6);
    assert_eq!(lines[4]["event"]["message_id"], (seen + 3).to_string());
    assert_eq!(lines[4]["event"]["backfilled"], false);
}

#[tokio::test]
async fn an_unfinished_backfill_leaves_a_gap() {
    // Always a full page: the page limit is reached.
    let mut next = 1 << 62;
    let mut mock = Mock::start(Box::new(move |path| match path {
        "/channels/600" => (
            200,
            vec![],
            json!({"id": "600", "type": 0, "guild_id": "500"}),
        ),
        _ => {
            next += 100;
            (
                200,
                vec![],
                (0..100).map(|n| message(next + n, TEXT)).collect(),
            )
        }
    }))
    .await;
    let shared = mock.run();
    let _gateway = mock.ready().await;
    let lines = events(&shared.hub, 501).await;
    assert_eq!(
        lines[500],
        json!({"gap": {"seq": 501, "reason": "backfill_incomplete", "channel_id": "600"}})
    );

    // A channel that belongs to another guild is not read.
    let mut mock = Mock::start(Box::new(|path| {
        assert_eq!(path, "/channels/600");
        (200, vec![], json!({"id": "600", "type": 1}))
    }))
    .await;
    let shared = mock.run();
    let _gateway = mock.ready().await;
    assert_eq!(
        events(&shared.hub, 1).await[0]["gap"]["reason"],
        "backfill_incomplete"
    );
}

#[tokio::test]
async fn a_refused_session_stops_for_good() {
    for code in [4004, 4014] {
        let mut mock = Mock::start(no_rest()).await;
        let shared = mock.run();
        let mut gateway = mock.gateway(60_000).await;
        gateway.recv().await;
        gateway.close(code).await;
        until(&shared, State::Stopped).await;
        mock.no_new_connection().await;
        let status = shared.status();
        assert_eq!(status.last_close_code, Some(code));
        assert_eq!(status.issues, [Issue::SessionRefused]);
        // REST is refused locally too.
        let guilds = shared.discord.as_ref().unwrap().guilds().await;
        assert_eq!(guilds.unwrap_err(), IngestError::SessionRefused);
    }

    // IDENTIFY answered with INVALID_SESSION five times in a row.
    let mut mock = Mock::start(no_rest()).await;
    let shared = mock.run();
    for _ in 0..5 {
        let mut gateway = mock.gateway(60_000).await;
        assert_eq!(gateway.recv().await["op"], 2);
        gateway.send(json!({"op": 9, "d": false})).await;
    }
    until(&shared, State::Stopped).await;
    mock.no_new_connection().await;

    // A REST 401 stops a live gateway at its next heartbeat.
    let mut mock = Mock::start(Box::new(|_| (401, vec![], json!({})))).await;
    let shared = mock.run();
    let mut gateway = mock.gateway(50).await;
    gateway.recv().await;
    gateway.send_ready().await;
    until(&shared, State::Stopped).await;
    mock.no_new_connection().await;
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_rejected_subscription_frame_is_not_sent_again() {
    let mut mock = Mock::start(quiet_rest()).await;
    let shared = mock.run();
    mock.ready().await.close(4001).await;
    let mut gateway = mock.gateway(60_000).await;
    assert_eq!(gateway.recv().await["op"], 6);
    gateway.dispatch(2, "RESUMED", json!({})).await;
    gateway.send(json!({"op": 1, "d": null})).await;
    assert_eq!(gateway.recv().await["op"], 1);
    assert_eq!(shared.status().issues, [Issue::SubscriptionRefused]);
}

#[tokio::test]
async fn an_oversized_frame_ends_the_session() {
    let mut mock = Mock::start(quiet_rest()).await;
    let shared = mock.run();
    let mut gateway = mock.ready().await;
    let _ = gateway
        .0
        .send(Frame::text("x".repeat(MAX_FRAME_BYTES + 1)))
        .await;
    let mut gateway = mock.gateway(60_000).await;
    assert_eq!(gateway.recv().await["op"], 2);
    assert_eq!(
        shared.status().last_disconnect,
        Some(Disconnect::FrameTooLarge)
    );
}

#[tokio::test]
async fn rest_honours_rate_limits_and_refusals() {
    let replies = |list: Vec<RestReply>| -> Rest {
        let mut list = list.into_iter();
        Box::new(move |_| list.next().expect("too many requests"))
    };
    let limited = |seconds: &str| (429, vec![("Retry-After", seconds.to_string())], json!({}));
    let guilds = || {
        (
            200,
            vec![],
            json!([{"id": "500", "name": "g", "icon": null}]),
        )
    };

    let mock = Mock::start(replies(vec![limited("0.3"), guilds()])).await;
    let started = std::time::Instant::now();
    assert_eq!(mock.discord().guilds().await.unwrap()[0].name, "g");
    assert!(started.elapsed() >= Duration::from_millis(300));

    // A long limit is not waited for, and holds for later calls.
    let mock = Mock::start(replies(vec![limited("3600")])).await;
    let discord = mock.discord();
    for _ in 0..2 {
        assert_eq!(
            discord.guilds().await.unwrap_err(),
            IngestError::RateLimited
        );
    }
    assert_eq!(mock.requests.lock().unwrap().len(), 1);

    // An exhausted bucket delays the next call.
    let headers = vec![
        ("X-RateLimit-Remaining", "0".into()),
        ("X-RateLimit-Reset-After", "0.3".into()),
    ];
    let mock = Mock::start(replies(vec![(200, headers, json!([])), guilds()])).await;
    let discord = mock.discord();
    discord.guilds().await.unwrap();
    let started = std::time::Instant::now();
    discord.guilds().await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(250));

    let unavailable = || (503, vec![], json!({}));
    for (list, error) in [
        (vec![limited("0"); 3], IngestError::RateLimited),
        (
            vec![unavailable(), unavailable(), unavailable()],
            IngestError::Unavailable,
        ),
        (
            vec![(403, vec![], json!({"code": 50001}))],
            IngestError::Forbidden,
        ),
        (
            vec![(403, vec![], json!({"code": 40002}))],
            IngestError::SessionRefused,
        ),
        (vec![(401, vec![], json!({}))], IngestError::SessionRefused),
        (vec![(404, vec![], json!({}))], IngestError::NotFound),
        (
            vec![(
                302,
                vec![("Location", "http://127.0.0.1:1/".into())],
                json!({}),
            )],
            IngestError::BadResponse,
        ),
        (
            vec![(200, vec![], json!("x".repeat(9 * 1024 * 1024)))],
            IngestError::BadResponse,
        ),
    ] {
        let mock = Mock::start(replies(list)).await;
        let discord = mock.discord();
        assert_eq!(discord.guilds().await.unwrap_err(), error);
        assert_eq!(discord.refused(), error == IngestError::SessionRefused);
    }
}

#[test]
fn only_discord_gateway_hosts_are_resumed() {
    assert_eq!(
        gateway_base("wss://gateway-us-east1-b.discord.gg").as_deref(),
        Some("https://gateway-us-east1-b.discord.gg")
    );
    for bad in [
        "ws://gateway.discord.gg",
        "wss://discord.gg.evil.example",
        "wss://evildiscord.gg",
        "wss://user@gateway.discord.gg",
        "wss://gateway.discord.gg:8443",
        "nonsense",
    ] {
        assert_eq!(gateway_base(bad), None, "{bad}");
    }
}

#[test]
fn requests_are_a_closed_set() {
    let parse = |raw: &str| serde_json::from_str::<Request>(raw);
    assert!(parse(r#"{"kind":"subscribe","after_seq":0}"#).is_ok());
    assert!(
        parse(r#"{"kind":"set_channels","channels":[{"guild_id":"1","channel_id":"2"}]}"#).is_ok()
    );
    for bad in [
        r#"{"kind":"send_message","channel_id":"1"}"#,
        r#"{"kind":"status","token":true}"#,
        r#"{"kind":"list_channels","guild_id":"1/../2"}"#,
        r#"{"kind":"list_channels","guild_id":"0"}"#,
        r#"{"kind":"list_channels","guild_id":1}"#,
        r#"{"kind":"list_channels","guild_id":"+1"}"#,
        r#"{"kind":"history","channel_id":"99999999999999999999","days":1,"limit":1}"#,
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
    let status = Request::Status {};
    let list = Request::ListGuilds {};
    assert!(server::authorize(7, 7, &list).is_ok());
    assert!(server::authorize(0, 7, &status).is_ok());
    assert_eq!(
        server::authorize(0, 7, &list),
        Err(IngestError::PeerNotAllowed)
    );
    assert_eq!(
        server::authorize(8, 7, &status),
        Err(IngestError::PeerNotAllowed)
    );
}

fn plain(raw: u64, content: &str) -> Message {
    Message {
        message_id: id(raw),
        channel_id: id(600),
        guild_id: id(500),
        author_id: Some(id(700)),
        content: Some(content.into()),
        content_truncated: false,
        reply_to: None,
        created_at_ms: 0,
        edited_at_ms: None,
        has_attachments: Some(false),
    }
}

/// Keeps the write half open: closing it ends a subscription.
struct Reader(
    BufReader<OwnedReadHalf>,
    #[expect(dead_code)] tokio::net::unix::OwnedWriteHalf,
);

impl Reader {
    async fn open(socket: &Path, request: &str) -> Self {
        let (read, mut write) = UnixStream::connect(socket).await.unwrap().into_split();
        let _ = write.write_all(format!("{request}\n").as_bytes()).await;
        Self(BufReader::new(read), write)
    }

    /// The next line, or `Null` at the end.
    async fn next(&mut self) -> Value {
        let mut line = String::new();
        let read = tokio::time::timeout(WAIT, self.0.read_line(&mut line)).await;
        // A refused peer may see a reset instead of the end.
        let _ = read.expect("no line");
        serde_json::from_str(&line).unwrap_or(Value::Null)
    }
}

/// Serve `shared` on a socket in `dir`.
fn serve(shared: &Arc<Shared>, dir: &Path, core_uid: u32) -> std::path::PathBuf {
    let socket = dir.join("ingest.sock");
    let listener = server::bind(&socket).unwrap();
    tokio::spawn(server::serve(
        listener,
        shared.clone(),
        core_uid,
        std::future::pending(),
    ));
    socket
}

fn own_uid() -> u32 {
    unsafe { libc::geteuid() }
}

#[tokio::test]
async fn subscribers_get_gap_markers_and_never_block_the_gateway() {
    let dir = tempfile::tempdir().unwrap();
    let shared = Arc::new(Shared::new(None, vec![], dir.path().into(), false));
    let socket = serve(&shared, dir.path(), own_uid());
    let hub = &shared.hub;
    let first = r#"{"kind":"subscribe","after_seq":0}"#;

    hub.publish(EventKind::Create, false, plain(1, "a"));
    let mut reader = Reader::open(&socket, first).await;
    assert_eq!(
        reader.next().await["ok"],
        json!({"instance_id": hub.instance_id, "next_seq": 2})
    );
    assert_eq!(reader.next().await["event"]["seq"], 1);
    hub.publish(EventKind::Create, false, plain(2, "b"));
    assert_eq!(reader.next().await["event"]["seq"], 2);
    // One subscriber at a time; the place is free again when it leaves.
    let mut second = Reader::open(&socket, first).await;
    assert_eq!(second.next().await, json!({"error": {"code": "busy"}}));

    // The subscriber stops reading while more than a ring of large messages
    // arrives. Publishing finishes; the subscriber then finds a gap.
    let text = "x".repeat(MAX_CONTENT_CHARS);
    let total = 3 * RING_EVENTS as u64;
    for n in 3..=total {
        hub.publish(EventKind::Create, false, plain(n, &text));
        if n % 64 == 0 {
            tokio::task::yield_now().await;
        }
    }
    let (mut position, mut gaps) = (2, 0);
    while position < total {
        let line = reader.next().await;
        if let Some(gap) = line.get("gap") {
            assert_eq!(gap["reason"], "overflow");
            assert!(gap["seq"].as_u64().unwrap() > position);
            position = gap["seq"].as_u64().unwrap();
            gaps += 1;
        } else {
            assert_eq!(line["event"]["seq"], position + 1);
            position += 1;
        }
    }
    assert!(gaps >= 1);
    drop(reader);

    let subscribe = |after: u64, instance: Option<uuid::Uuid>| {
        json!({"kind": "subscribe", "after_seq": after, "instance_id": instance}).to_string()
    };
    let instance = Some(hub.instance_id);
    for (request, expected) in [
        (subscribe(total - 1, instance), json!(null)),
        (subscribe(total - 1, None), json!("restarted")),
        (subscribe(0, Some(uuid::Uuid::now_v7())), json!("restarted")),
        (subscribe(total + 1, instance), json!("restarted")),
        (subscribe(5, instance), json!("overflow")),
    ] {
        // The previous subscriber's slot is freed when its close is seen.
        let mut reader = loop {
            let mut reader = Reader::open(&socket, &request).await;
            if reader.next().await.get("ok").is_some() {
                break reader;
            }
        };
        assert_eq!(reader.next().await["gap"]["reason"], expected, "{request}");
    }
}

#[tokio::test]
async fn socket_requests_history_and_allowlist_storage() {
    let now = String::from(Snowflake::now()).parse::<u64>().unwrap();
    let day = 86_400_000u64 << 22;
    let mock = Mock::start(Box::new(move |path| {
        let page = |from: u64, count: u64, step: u64| {
            (
                200,
                vec![],
                (0..count)
                    .map(|n| message(from - n * step, TEXT))
                    .collect::<Value>(),
            )
        };
        match path {
            "/users/@me/guilds?limit=200" => (200, vec![], json!([{"id": "500", "name": "g"}])),
            "/guilds/500/channels" => (
                200,
                vec![],
                json!([
                {"id": "600", "type": 0, "name": "text", "parent_id": "1", "position": 3},
                {"id": "602", "type": 2, "name": "voice"}]),
            ),
            "/channels/600" | "/channels/603" => (
                200,
                vec![],
                json!({"id": "600", "type": 0, "guild_id": "500"}),
            ),
            "/channels/601" => (200, vec![], json!({"id": "601", "type": 1})),
            "/channels/600/messages?limit=100" => page(now, 100, 1),
            "/channels/600/messages?limit=20" => page(now, 20, 1),
            _ if path == format!("/channels/600/messages?limit=100&before={}", now - 99) => {
                // Two in range, the rest older than the asked two days.
                page(now - 100, 100, day - 1)
            }
            _ => (404, vec![], json!({})),
        }
    }))
    .await;
    let dir = tempfile::tempdir().unwrap();
    let shared = Arc::new(Shared::new(
        Some(mock.discord()),
        vec![],
        dir.path().into(),
        false,
    ));
    let socket = serve(&shared, dir.path(), own_uid());
    let ask = |request: String| {
        let socket = socket.clone();
        async move { Reader::open(&socket, &request).await.next().await }
    };

    let status = ask(r#"{"kind":"status"}"#.into()).await;
    assert_eq!(status["ok"]["state"], "idle");
    assert_eq!(status["ok"]["issues"], json!([]));
    assert_eq!(
        ask(r#"{"kind":"list_guilds"}"#.into()).await,
        json!({"ok": [{"id": "500", "name": "g"}]})
    );
    assert_eq!(
        ask(r#"{"kind":"list_channels","guild_id":"500"}"#.into()).await,
        json!({"ok": [{"id": "600", "name": "text", "parent_id": "1", "position": 3}]})
    );

    let history = |channel: u64, days: u32, limit: u32| {
        json!({"kind": "history", "channel_id": channel.to_string(), "days": days, "limit": limit})
            .to_string()
    };
    let mut reader = Reader::open(&socket, &history(600, 2, 5000)).await;
    let mut last = u64::MAX;
    for _ in 0..102 {
        let line = reader.next().await;
        let id: u64 = line["message"]["message_id"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(id < last);
        last = id;
    }
    assert_eq!(
        reader.next().await,
        json!({"end": {"count": 102, "complete": true}})
    );
    let mut reader = Reader::open(&socket, &history(600, 2, 20)).await;
    for _ in 0..20 {
        assert!(reader.next().await.get("message").is_some());
    }
    assert_eq!(
        reader.next().await,
        json!({"end": {"count": 20, "complete": false}})
    );
    // A direct message is never read.
    assert_eq!(
        ask(history(601, 1, 1)).await,
        json!({"error": {"code": "not_found"}})
    );
    assert!(!mock
        .requests
        .lock()
        .unwrap()
        .iter()
        .any(|p| p.starts_with("/channels/601/")));

    let invalid = json!({"error": {"code": "invalid_request"}});
    for bad in [
        history(600, 61, 1),
        history(600, 1, 5001),
        history(600, 0, 1),
        r#"{"kind":"send"}"#.into(),
        format!(
            r#"{{"kind":"status","pad":"{}"}}"#,
            "x".repeat(MAX_REQUEST_BYTES)
        ),
    ] {
        assert_eq!(ask(bad).await, invalid);
    }

    // The allowlist survives a restart; a damaged file means no channel.
    let set = |channels: Value| json!({"kind": "set_channels", "channels": channels}).to_string();
    let one = json!([{"guild_id": "500", "channel_id": "600"}]);
    assert_eq!(server::load_channels(dir.path()), (vec![], false));
    assert_eq!(
        ask(set(one.clone())).await,
        json!({"ok": {"channels": one}})
    );
    assert_eq!(server::load_channels(dir.path()), (vec![channel()], false));
    assert_eq!(*shared.channels.borrow(), [channel()]);
    let many: Vec<_> = (1..=51)
        .map(|n| json!({"guild_id": "1", "channel_id": n.to_string()}))
        .collect();
    assert_eq!(ask(set(many.into())).await, invalid);
    assert_eq!(ask(set(json!([one[0], one[0]]))).await, invalid);
    assert_eq!(*shared.channels.borrow(), [channel()]);
    std::fs::write(dir.path().join("channels.json"), "[{").unwrap();
    assert_eq!(server::load_channels(dir.path()), (vec![], true));

    // Another uid gets no answer at all.
    if own_uid() != 0 {
        let other = tempfile::tempdir().unwrap();
        let socket = serve(&shared, other.path(), own_uid() + 1);
        assert_eq!(
            Reader::open(&socket, r#"{"kind":"status"}"#)
                .await
                .next()
                .await,
            Value::Null
        );
    }
}

#[tokio::test]
async fn without_a_token_nothing_connects() {
    let dir = tempfile::tempdir().unwrap();
    let shared = Arc::new(Shared::new(None, vec![channel()], dir.path().into(), false));
    // Returns at once instead of connecting.
    tokio::time::timeout(WAIT, gateway::run(shared.clone()))
        .await
        .unwrap();
    let socket = serve(&shared, dir.path(), own_uid());
    let status = Reader::open(&socket, r#"{"kind":"status"}"#)
        .await
        .next()
        .await;
    assert_eq!(status["ok"]["state"], "no_credentials");
    assert_eq!(status["ok"]["issues"], json!(["no_credentials"]));
    let guilds = Reader::open(&socket, r#"{"kind":"list_guilds"}"#)
        .await
        .next()
        .await;
    assert_eq!(guilds, json!({"error": {"code": "no_credentials"}}));
}

#[derive(Clone, Default)]
struct Log(Arc<Mutex<Vec<u8>>>);

impl Write for Log {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Runs on one thread, so the thread-local subscriber sees every task.
#[tokio::test]
async fn token_and_text_never_reach_logs_or_status() {
    let log = Log::default();
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);

    let mut mock = Mock::start(Box::new(|_| (403, vec![], json!({"message": TEXT})))).await;
    let shared = mock.run();
    let mut gateway = mock.ready().await;
    gateway
        .dispatch(2, "MESSAGE_CREATE", message(1, TEXT))
        .await;
    gateway
        .dispatch(
            3,
            "MESSAGE_CREATE",
            with(message(2, TEXT), json!({"author": TEXT})),
        )
        .await;
    events(&shared.hub, 3).await;
    gateway.close(4004).await;
    until(&shared, State::Stopped).await;

    let log = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
    assert!(
        log.contains("gateway connected") && log.contains("undecodable"),
        "{log}"
    );
    let status = serde_json::to_string(&shared.status()).unwrap();
    let debug = format!("{:?} {:?}", shared.status(), Token::parse(TOKEN.as_bytes()));
    for output in [&log, &status, &debug] {
        assert!(!output.contains(TOKEN), "{output}");
        assert!(!output.contains(TEXT), "{output}");
    }
    let reasons = [GapReason::BackfillIncomplete, GapReason::Undecodable].map(|r| json!(r));
    let lines = events(&shared.hub, 3).await;
    assert_eq!(
        lines
            .iter()
            .filter(|l| reasons.contains(&l["gap"]["reason"]))
            .count(),
        2
    );
}

/// tungstenite logs whole frames through `log` at trace level.
#[test]
fn dependency_logging_is_capped() {
    crate::init_logging();
    assert_eq!(log::max_level(), log::LevelFilter::Info);
}
