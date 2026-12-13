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
        Query, State,
    },
    http::{header, HeaderMap, HeaderName, HeaderValue, StatusCode},
    response::{IntoResponse, Response},
    routing::get,
    Router,
};
use futures_util::{sink::SinkExt, stream::StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::HashMap, path::PathBuf, sync::Arc, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::{mpsc, Mutex},
};
use tower_http::services::{ServeDir, ServeFile};

/// One unbounded channel per connected peer; the room map holds the senders.
type PeerTx = mpsc::UnboundedSender<Message>;
type RoomMap = Arc<Mutex<HashMap<String, Vec<PeerTx>>>>;

/// Signaling frames that are relayed verbatim to the other peer in the room.
const SIGNALING_TYPES: [&str; 4] = ["OFFER", "ANSWER", "ICE_CANDIDATE", "PEER_JOINED"];

#[derive(Clone)]
struct AppState {
    rooms: RoomMap,
    /// Root of the served `static/` folder (PWA assets are read from here).
    static_root: Arc<PathBuf>,
}

#[derive(Debug, Deserialize)]
struct WsQuery {
    #[serde(default)]
    room: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[tokio::main]
async fn main() {
    // Container health probe: `dropbeam --healthcheck` → GET /healthz, exit 0 on 200.
    if std::env::args().any(|arg| arg == "--healthcheck") {
        std::process::exit(healthcheck().await);
    }

    let port = port_from_env();
    let static_root = static_dir();

    let state = AppState {
        rooms: Arc::new(Mutex::new(HashMap::new())),
        static_root: Arc::new(static_root.clone()),
    };

    let app = Router::new()
        .route("/ws", get(ws_handler))
        .route("/healthz", get(healthz))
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

    axum::serve(listener, app)
        .await
        .expect("DropBeam server error");
}

fn port_from_env() -> u16 {
    std::env::var("PORT")
        .ok()
        .and_then(|raw| raw.trim().parse::<u16>().ok())
        .unwrap_or(3000)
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
    }))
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

/// WebSocket upgrade endpoint: `/ws?room=1234&name=Cyber-Falcon`.
async fn ws_handler(
    ws: WebSocketUpgrade,
    Query(query): Query<WsQuery>,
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

    let peer_name = sanitize_name(query.name);
    ws.on_upgrade(move |socket| handle_socket(socket, state, room, peer_name))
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

/// Relay one frame to every *other* peer currently in the room.
///
/// The room map is consulted at send time instead of using the membership snapshot
/// taken at join time — otherwise the peer that opened the room could never reach
/// the peer that joined afterwards.
async fn relay_to_room(state: &AppState, room: &str, self_tx: &PeerTx, payload: Message) {
    let guard = state.rooms.lock().await;
    if let Some(peers) = guard.get(room) {
        for peer in peers {
            if !peer.same_channel(self_tx) {
                let _ = peer.send(payload.clone());
            }
        }
    }
}

/// Room membership lifecycle: admit (max 2 peers) → relay → clean up on close.
async fn handle_socket(socket: WebSocket, state: AppState, room: String, peer_name: String) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<Message>();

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
            // Close the rejected peer: send the close frame, then let it answer.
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
        guard.entry(room.clone()).or_default().push(tx.clone());
    }

    // --- tell the peer already in the room that somebody joined ----------
    let join_notice = json!({
        "type": "PEER_JOINED",
        "peerName": peer_name,
        "room": room,
    })
    .to_string();
    relay_to_room(&state, &room, &tx, Message::text(join_notice)).await;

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
                if let Ok(value) = serde_json::from_str::<Value>(raw) {
                    let frame_type = value.get("type").and_then(Value::as_str).unwrap_or("");
                    if SIGNALING_TYPES.contains(&frame_type) {
                        relay_to_room(&state, &room, &tx, Message::text(raw.to_string())).await;
                    }
                }
            }
            Message::Binary(binary) => {
                relay_to_room(&state, &room, &tx, Message::binary(binary.clone())).await;
            }
            Message::Ping(_) | Message::Pong(_) => {}
            Message::Close(_) => break,
        }
    }

    // --- cleanup: remove this peer, drop the room when it empties --------
    {
        let mut guard = state.rooms.lock().await;
        if let Some(peers) = guard.get_mut(&room) {
            peers.retain(|peer| !peer.same_channel(&tx));
            if peers.is_empty() {
                guard.remove(&room);
            }
        }
    }

    // --- notify the survivor that the peer left --------------------------
    let leave_notice = json!({
        "type": "PEER_LEFT",
        "peerName": peer_name,
        "room": room,
    })
    .to_string();
    relay_to_room(&state, &room, &tx, Message::text(leave_notice)).await;

    // dropping `tx` ends the writer pump cleanly
    drop(tx);
    let _ = writer.await;
}
