// language: Rust, file: src/main.rs, runtime: axum 0.8 + tokio, target: DropBeam signaling server
//
// DropBeam — WebRTC signaling server.
// Keeps a room map of WebSocket senders keyed by a 4-digit room code and relays
// JSON signaling frames (OFFER / ANSWER / ICE_CANDIDATE / PEER_JOINED) between the
// two peers of a room. File and clipboard payloads never touch this process: they
// travel directly between browsers over the encrypted RTCDataChannel.

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, Query, State,
    },
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use futures_util::{sink::SinkExt, stream::StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{collections::HashMap, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, Mutex},
};
use tower_http::services::{ServeDir, ServeFile};

/// One unbounded channel per connected peer; the room map holds (user_hash, sender) pairs.
type PeerTx = mpsc::UnboundedSender<Message>;
type RoomEntry = (String, PeerTx); // (user_hash, tx)
type RoomMap = Arc<Mutex<HashMap<String, Vec<RoomEntry>>>>;

/// Per-user reputation tracked by the community shield.
#[derive(Clone, Default)]
struct UserReputation {
    reports: u32,
    spoof_attempts: u32,
}

/// Thread-safe global reputation store keyed by privacy-safe user_hash.
type ReputationMap = Arc<Mutex<HashMap<String, UserReputation>>>;

/// Signaling frames that are relayed verbatim to the other peer in the room.
const SIGNALING_TYPES: [&str; 5] = [
    "OFFER",
    "ANSWER",
    "ICE_CANDIDATE",
    "PEER_JOINED",
    "RESTART_ICE",
];

/// Flag used to mark a user as flagged/banned in relayed metadata.
const FLAGGED_NAME: &str = "⚠️ LikelyHacker — DO NOT ACCEPT";

#[derive(Clone)]
struct AppState {
    rooms: RoomMap,
    /// Root of the served `static/` folder (PWA assets are read from here).
    static_root: Arc<PathBuf>,
    /// Browser-safe ICE configuration. TURN credentials must reach the browser
    /// for WebRTC to use them; the response is therefore marked `no-store`.
    rtc_config: Arc<Value>,
    relay_configured: bool,
    /// Global reputation store for the V2 Malware Shield.
    reputation: ReputationMap,
}

#[derive(Debug, Deserialize)]
struct WsQuery {
    #[serde(default)]
    room: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    fp: Option<String>,
}

#[tokio::main]
async fn main() {
    // Container health probe: `dropbeam --healthcheck` → GET /healthz, exit 0 on 200.
    if std::env::args().any(|arg| arg == "--healthcheck") {
        std::process::exit(healthcheck().await);
    }

    let port = port_from_env();
    let static_root = static_dir();
    let rtc_config = build_rtc_config();
    let relay_configured = rtc_config
        .get("relayConfigured")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let state = AppState {
        rooms: Arc::new(Mutex::new(HashMap::new())),
        static_root: Arc::new(static_root.clone()),
        rtc_config: Arc::new(rtc_config),
        relay_configured,
        reputation: Arc::new(Mutex::new(HashMap::new())),
    };

    let app = Router::new()
        .route("/ws", get(ws_handler))
        .route("/healthz", get(healthz))
        .route("/rtc-config", get(rtc_config_handler))
        // PWA shell with explicit MIME types — the service worker and the manifest
        // are rejected by browsers when served with the wrong Content-Type.
        .route("/manifest.json", get(manifest_handler))
        .route("/sw.js", get(service_worker_handler))
        .route("/icon.svg", get(icon_handler))
        .fallback_service(
            ServeDir::new(static_root.clone()).fallback(ServeFile::new(static_root.join("index.html"))),
        )
        .with_state(state);

    let addr = format!("0.0.0.0:{port}");
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .unwrap_or_else(|err| panic!("DropBeam failed to bind {addr}: {err}"));

    println!("DropBeam listening on http://{addr}  (WebSocket: ws://{addr}/ws)");
    println!(
        "ICE route: {}",
        if relay_configured {
            "STUN + TURN (cross-network relay enabled)"
        } else {
            "STUN only (direct P2P; set TURN_URLS/TURN_USERNAME/TURN_CREDENTIAL for restricted NAT)"
        }
    );

    axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
        .await
        .expect("DropBeam server error");
}

fn port_from_env() -> u16 {
    std::env::var("PORT")
        .ok()
        .and_then(|raw| raw.trim().parse::<u16>().ok())
        .unwrap_or(3000)
}

/// Read a comma/semicolon/whitespace separated URL list from the environment.
fn env_urls(name: &str) -> Vec<String> {
    std::env::var(name)
        .unwrap_or_default()
        .split(|c: char| c == ',' || c == ';' || c.is_whitespace())
        .map(str::trim)
        .filter(|url| !url.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn server_has_turn(server: &Value) -> bool {
    let urls = match server.get("urls") {
        Some(Value::String(url)) => vec![url.as_str()],
        Some(Value::Array(urls)) => urls.iter().filter_map(Value::as_str).collect(),
        _ => Vec::new(),
    };
    urls.iter()
        .any(|url| url.starts_with("turn:") || url.starts_with("turns:"))
}

/// Keep only the RTCIceServer fields browsers understand, and reject arbitrary
/// URL schemes so a malformed environment value cannot become client-side input.
fn sanitize_ice_servers(value: &Value) -> Vec<Value> {
    value
        .as_array()
        .map(|entries| {
            entries
                .iter()
                .take(16)
                .filter_map(|entry| {
                    let object = entry.as_object()?;
                    let raw_urls: Vec<&str> = match object.get("urls") {
                        Some(Value::String(url)) => vec![url.as_str()],
                        Some(Value::Array(urls)) => {
                            urls.iter().filter_map(Value::as_str).collect()
                        }
                        _ => Vec::new(),
                    };
                    let urls: Vec<String> = raw_urls
                        .into_iter()
                        .map(str::trim)
                        .filter(|url| {
                            ["stun:", "stuns:", "turn:", "turns:"]
                                .iter()
                                .any(|scheme| url.starts_with(scheme))
                        })
                        .take(16)
                        .map(ToOwned::to_owned)
                        .collect();
                    if urls.is_empty() {
                        return None;
                    }

                    let uses_turn = urls
                        .iter()
                        .any(|url| url.starts_with("turn:") || url.starts_with("turns:"));
                    let mut clean = serde_json::Map::new();
                    clean.insert("urls".to_string(), json!(urls));
                    if uses_turn {
                        for field in ["username", "credential"] {
                            if let Some(value) = object.get(field).and_then(Value::as_str) {
                                clean.insert(field.to_string(), json!(value));
                            }
                        }
                    }
                    Some(Value::Object(clean))
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Build the public browser ICE configuration.
///
/// `ICE_SERVERS_JSON` (a complete provider-supplied array) takes precedence.
/// Otherwise `STUN_URLS` gets sensible public defaults and the optional
/// `TURN_URLS` + `TURN_USERNAME` + `TURN_CREDENTIAL` triple adds a relay.
fn build_rtc_config() -> Value {
    let default_stun = || {
        let configured: Vec<String> = env_urls("STUN_URLS")
            .into_iter()
            .filter(|url| url.starts_with("stun:") || url.starts_with("stuns:"))
            .collect();
        if configured.is_empty() {
            vec![
                "stun:stun.l.google.com:19302".to_string(),
                "stun:stun.cloudflare.com:3478".to_string(),
            ]
        } else {
            configured
        }
    };

    let custom_servers = std::env::var("ICE_SERVERS_JSON")
        .ok()
        .and_then(|raw| match serde_json::from_str::<Value>(&raw) {
            Ok(value) => {
                let clean = sanitize_ice_servers(&value);
                if clean.is_empty() {
                    eprintln!("dropbeam: ICE_SERVERS_JSON had no valid ICE servers; ignoring it");
                    None
                } else {
                    Some(clean)
                }
            }
            Err(err) => {
                eprintln!("dropbeam: invalid ICE_SERVERS_JSON ({err}); ignoring it");
                None
            }
        });

    let mut servers = if let Some(custom) = custom_servers {
        custom
    } else {
        let mut servers = vec![json!({ "urls": default_stun() })];
        let turn_urls: Vec<String> = env_urls("TURN_URLS")
            .into_iter()
            .filter(|url| url.starts_with("turn:") || url.starts_with("turns:"))
            .collect();
        if !turn_urls.is_empty() {
            let username = std::env::var("TURN_USERNAME").unwrap_or_default();
            let credential = std::env::var("TURN_CREDENTIAL").unwrap_or_default();
            if username.trim().is_empty() || credential.is_empty() {
                eprintln!(
                    "dropbeam: TURN_URLS is set but TURN_USERNAME/TURN_CREDENTIAL is missing; relay disabled"
                );
            } else {
                servers.push(json!({
                    "urls": turn_urls,
                    "username": username,
                    "credential": credential,
                }));
            }
        }
        servers
    };

    // Keep the default STUN entry even when a provider returned only TURN URLs.
    if !servers.is_empty()
        && !servers.iter().any(|server| {
            server
                .get("urls")
                .map(|urls| {
                    urls.as_str()
                        .map(|url| url.starts_with("stun:") || url.starts_with("stuns:"))
                        .unwrap_or_else(|| {
                            urls.as_array()
                                .map(|entries| {
                                    entries.iter().filter_map(Value::as_str).any(|url| {
                                        url.starts_with("stun:") || url.starts_with("stuns:")
                                    })
                                })
                                .unwrap_or(false)
                        })
                })
                .unwrap_or(false)
        })
    {
        servers.insert(0, json!({ "urls": default_stun() }));
    }

    let relay_configured = servers.iter().any(server_has_turn);
    json!({
        "iceServers": servers,
        "relayConfigured": relay_configured,
    })
}

/// Serve `static/` from the working directory when present, otherwise from the crate root.
fn static_dir() -> PathBuf {
    let local = PathBuf::from("static");
    if local.exists() {
        local
    } else {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("static")
    }
}

/// Minimal HTTP probe used by the container HEALTHCHECK — no extra dependencies.
async fn healthcheck() -> i32 {
    let addr = format!("127.0.0.1:{}", port_from_env());
    let mut stream = match tokio::net::TcpStream::connect(&addr).await {
        Ok(stream) => stream,
        Err(_) => return 1,
    };
    let request = format!(
        "GET /healthz HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nUser-Agent: dropbeam-healthcheck\r\n\r\n"
    );
    if stream.write_all(request.as_bytes()).await.is_err() {
        return 1;
    }

    let mut response = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk).await {
            Ok(0) => break,
            Ok(n) => {
                response.extend_from_slice(&chunk[..n]);
                if response.len() > 4096 {
                    break;
                }
            }
            Err(_) => return 1,
        }
    }

    if String::from_utf8_lossy(&response).starts_with("HTTP/1.1 200") {
        0
    } else {
        1
    }
}

async fn healthz(State(state): State<AppState>) -> impl IntoResponse {
    let rooms = state.rooms.lock().await;
    axum::Json(json!({
        "ok": true,
        "service": "dropbeam",
        "rooms": rooms.len(),
        "peers": rooms.values().map(|peers| peers.len()).sum::<usize>(),
        "turnRelay": state.relay_configured,
    }))
}

/// Public ICE configuration consumed before each room's signaling starts.
/// Never cache it: rotating TURN credentials must take effect on the next load.
async fn rtc_config_handler(State(state): State<AppState>) -> Response {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store, max-age=0"),
    );
    (headers, axum::Json(state.rtc_config.as_ref().clone())).into_response()
}

/// Serve a file from `static/` with an explicit Content-Type and cache policy.
async fn serve_asset(
    state: &AppState,
    file: &str,
    content_type: &'static str,
    cache_control: &'static str,
    extra: &[(&'static str, &'static str)],
) -> Response {
    let path = state.static_root.join(file);
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static(content_type),
            );
            headers.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static(cache_control),
            );
            for (name, value) in extra {
                headers.insert(
                    HeaderName::from_static(name),
                    HeaderValue::from_static(value),
                );
            }
            (headers, bytes).into_response()
        }
        Err(err) => {
            eprintln!("dropbeam: cannot read {}: {err}", path.display());
            (StatusCode::NOT_FOUND, format!("{file} not found")).into_response()
        }
    }
}

/// `application/manifest+json` — the browser rejects a manifest served as text/plain.
async fn manifest_handler(State(state): State<AppState>) -> Response {
    serve_asset(
        &state,
        "manifest.json",
        "application/manifest+json; charset=utf-8",
        "public, max-age=3600",
        &[],
    )
    .await
}

/// `text/javascript` + `Service-Worker-Allowed: /` — never cache the worker script,
/// otherwise a redeployed service worker would never reach the browser.
async fn service_worker_handler(State(state): State<AppState>) -> Response {
    serve_asset(
        &state,
        "sw.js",
        "text/javascript; charset=utf-8",
        "no-cache, no-store, must-revalidate",
        &[("service-worker-allowed", "/")],
    )
    .await
}

/// `image/svg+xml` for the home-screen / favicon icon.
async fn icon_handler(State(state): State<AppState>) -> Response {
    serve_asset(
        &state,
        "icon.svg",
        "image/svg+xml; charset=utf-8",
        "public, max-age=86400",
        &[],
    )
    .await
}

/// WebSocket upgrade endpoint: `/ws?room=1234&name=Cyber-Falcon&fp=<device_fingerprint>`.
async fn ws_handler(
    ws: WebSocketUpgrade,
    Query(query): Query<WsQuery>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    State(state): State<AppState>,
) -> Response {
    let room: String = query
        .room
        .unwrap_or_default()
        .chars()
        .filter(|c| c.is_ascii_digit())
        .take(4)
        .collect();

    if room.len() != 4 {
        return (
            StatusCode::BAD_REQUEST,
            axum::Json(json!({ "type": "ERROR", "message": "room code must be 4 digits" })),
        )
            .into_response();
    }

    // Extract real client IP: X-Forwarded-For (Render's reverse proxy) -> ConnectInfo fallback
    let client_ip = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.split(',').next())
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|| addr.ip().to_string());

    // Device fingerprint from client (random UUID persisted in localStorage)
    let fp = query.fp.unwrap_or_default();

    // Privacy-safe user hash: SHA-256(client_ip + ":" + fp) -> hex
    let user_hash = {
        let mut hasher = Sha256::new();
        hasher.update(format!("{}:{}", client_ip, fp));
        hex::encode(hasher.finalize())
    };

    let peer_name = sanitize_name(query.name);
    ws.on_upgrade(move |socket| handle_socket(socket, state, room, peer_name, user_hash))
}

fn sanitize_name(raw: Option<String>) -> String {
    let cleaned = raw
        .unwrap_or_default()
        .trim()
        .chars()
        .filter(|c| !c.is_control())
        .take(40)
        .collect::<String>();
    if cleaned.is_empty() {
        "Anonymous Peer".to_string()
    } else {
        cleaned
    }
}

/// Check reputation and return (is_banned, is_flagged, display_name).
async fn check_reputation(reputation: &ReputationMap, user_hash: &str) -> (bool, bool, String) {
    let guard = reputation.lock().await;
    if let Some(rep) = guard.get(user_hash) {
        if rep.reports >= 4 {
            return (true, true, FLAGGED_NAME.to_string());
        }
        if rep.reports >= 2 || rep.spoof_attempts >= 1 {
            return (false, true, FLAGGED_NAME.to_string());
        }
    }
    (false, false, String::new())
}

/// Apply flagging to a JSON signaling message if the sender is flagged.
fn apply_flagging_to_message(value: &mut Value, is_flagged: bool) {
    if is_flagged {
        value["peerName"] = json!(FLAGGED_NAME);
        value["isFlagged"] = json!(true);
    }
}

/// Relay one frame to every *other* peer currently in the room.
///
/// The room map is consulted at send time instead of using the membership snapshot
/// taken at join time — otherwise the peer that opened the room could never reach
/// the peer that joined afterwards.
async fn relay_to_room(
    state: &AppState,
    room: &str,
    self_tx: &PeerTx,
    payload: Message,
    sender_flagged: bool,
) {
    let guard = state.rooms.lock().await;
    if let Some(peers) = guard.get(room) {
        // Clone payload early since we may need to modify it
        let relay_payload = if sender_flagged {
            if let Message::Text(text) = &payload {
                if let Ok(mut value) = serde_json::from_str::<Value>(text) {
                    apply_flagging_to_message(&mut value, true);
                    Message::text(value.to_string())
                } else {
                    payload.clone()
                }
            } else {
                payload.clone()
            }
        } else {
            payload.clone()
        };
        for (_, peer_tx) in peers {
            if !peer_tx.same_channel(self_tx) {
                let _ = peer_tx.send(relay_payload.clone());
            }
        }
    }
}

/// Room membership lifecycle: admit (max 2 peers) → relay → clean up on close.
async fn handle_socket(
    socket: WebSocket,
    state: AppState,
    room: String,
    peer_name: String,
    user_hash: String,
) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();

    // --- reputation check on connect -------------------------------------
    let (is_banned, is_flagged, forced_name) = check_reputation(&state.reputation, &user_hash).await;
    let effective_name = if is_flagged { forced_name } else { peer_name.clone() };

    if is_banned {
        let _ = sink
            .send(Message::text(
                json!({
                    "type": "BANNED",
                    "reason": "Multiple malware or spoofing reports"
                })
                .to_string(),
            ))
            .await;
        let _ = sink.send(Message::Close(None)).await;
        return;
    }

    // --- admission -------------------------------------------------------
    {
        let mut guard = state.rooms.lock().await;
        let peer_count = guard.get(&room).map(|peers| peers.len()).unwrap_or(0);
        if peer_count >= 2 {
            drop(guard);
            let _ = sink
                .send(Message::text(
                    json!({ "type": "ROOM_FULL", "room": room, "message": "This room already has two peers." })
                        .to_string(),
                ))
                .await;
            let _ = sink.send(Message::Close(None)).await;
            let _ = tokio::time::timeout(Duration::from_millis(750), async {
                while let Some(Ok(message)) = stream.next().await {
                    if matches!(message, Message::Close(_)) {
                        break;
                    }
                }
            })
            .await;
            return;
        }
        guard.entry(room.clone()).or_default().push((user_hash.clone(), tx.clone()));
    }

    // --- tell the peer already in the room that somebody joined ----------
    let join_notice = json!({
        "type": "PEER_JOINED",
        "peerName": effective_name,
        "room": room,
        "isFlagged": is_flagged,
    })
    .to_string();
    relay_to_room(&state, &room, &tx, Message::text(join_notice), is_flagged).await;

    // --- writer pump: room map → this socket -----------------------------
    let writer = tokio::spawn(async move {
        while let Some(message) = rx.recv().await {
            if sink.send(message).await.is_err() {
                break;
            }
        }
        let _ = sink.send(Message::Close(None)).await;
    });

    // --- reader pump: this socket → the other peer -----------------------
    while let Some(Ok(message)) = stream.next().await {
        match message {
            Message::Text(text) => {
                let raw = text.as_str();
                if let Ok(mut value) = serde_json::from_str::<Value>(raw) {
                    let frame_type = value.get("type").and_then(Value::as_str).unwrap_or("");

                    // Handle REPORT_PEER messages (not relayed, handled server-side)
                    if frame_type == "REPORT_PEER" {
                        let is_spoof = value.get("isSpoof").and_then(Value::as_bool).unwrap_or(false);

                        // Find the other peer's user_hash in this room
                        let other_hash = {
                            let rooms_guard = state.rooms.lock().await;
                            rooms_guard
                                .get(&room)
                                .and_then(|peers| {
                                    peers
                                        .iter()
                                        .find(|(_, peer_tx)| !peer_tx.same_channel(&tx))
                                        .map(|(hash, _)| hash.clone())
                                })
                        };

                        if let Some(target_hash) = other_hash {
                            let mut rep_guard = state.reputation.lock().await;
                            let entry = rep_guard.entry(target_hash.clone()).or_default();
                            entry.reports = entry.reports.saturating_add(1);
                            if is_spoof {
                                entry.spoof_attempts = entry.spoof_attempts.saturating_add(1);
                            }

                            // Check if the reported peer crosses thresholds
                            let (target_banned, target_flagged, target_forced_name) =
                                check_reputation(&state.reputation, &target_hash).await;

                            if target_banned {
                                // Send BANNED to the reported peer and close their connection
                                let banned_msg = json!({
                                    "type": "BANNED",
                                    "reason": "Multiple malware or spoofing reports"
                                })
                                .to_string();
                                let rooms_guard = state.rooms.lock().await;
                                if let Some(peers) = rooms_guard.get(&room) {
                                    for (_, peer_tx) in peers {
                                        if peer_tx.same_channel(&tx) {
                                            continue; // don't send to reporter
                                        }
                                        let _ = peer_tx.send(Message::text(banned_msg.clone()));
                                    }
                                }
                            } else if target_flagged {
                                // Send FLAGGED to the reported peer
                                let flagged_msg = json!({
                                    "type": "FLAGGED",
                                    "name": target_forced_name,
                                })
                                .to_string();
                                let rooms_guard = state.rooms.lock().await;
                                if let Some(peers) = rooms_guard.get(&room) {
                                    for (_, peer_tx) in peers {
                                        if peer_tx.same_channel(&tx) {
                                            continue;
                                        }
                                        let _ = peer_tx.send(Message::text(flagged_msg.clone()));
                                    }
                                }
                            }
                        }
                        continue;
                    }

                    if SIGNALING_TYPES.contains(&frame_type) {
                        // Apply flagging to outgoing relayed messages
                        apply_flagging_to_message(&mut value, is_flagged);
                        relay_to_room(&state, &room, &tx, Message::text(value.to_string()), is_flagged).await;
                    }
                }
            }
            Message::Binary(binary) => {
                relay_to_room(&state, &room, &tx, Message::binary(binary.clone()), is_flagged).await;
            }
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(_) => break,
        }
    }

    // --- cleanup: remove this peer, drop the room when it empties --------
    {
        let mut guard = state.rooms.lock().await;
        if let Some(peers) = guard.get_mut(&room) {
            peers.retain(|(_, peer_tx)| !peer_tx.same_channel(&tx));
            if peers.is_empty() {
                guard.remove(&room);
            }
        }
    }

    // --- notify the survivor that the peer left --------------------------
    let leave_notice = json!({
        "type": "PEER_LEFT",
        "peerName": effective_name,
        "room": room,
    })
    .to_string();
    relay_to_room(&state, &room, &tx, Message::text(leave_notice), is_flagged).await;

    // dropping `tx` ends the writer pump cleanly
    drop(tx);
    let _ = writer.await;
}
