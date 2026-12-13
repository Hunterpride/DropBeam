# DropBeam

[![Deploy to Render](https://render.com/images/deploy-to-render-button.svg)](https://render.com/deploy?repo=Hunterpride/DropBeam)

**Live:** https://dropbeam-j5z7.onrender.com

Peer-to-peer encrypted file and clipboard transfer. Rust (axum + WebSockets) runs the
signaling server and serves one single-page app; the actual payloads travel browser-to-browser
over an encrypted `RTCDataChannel` and never touch the server.

Installable as a **PWA** and packaged for **zero-cost Docker deploys** (Render / Koyeb / Fly).

Deployed on Render's free tier via the `render.yaml` Blueprint — Docker runtime, `/healthz`
health check, auto-deploy on every push to `main`. The free instance sleeps when idle, so the
first request after a pause can take ~30 s to wake.

```
DropBeam/
├── Cargo.toml
├── Cargo.lock
├── Dockerfile            multi-stage: rust:1-slim-bookworm → debian:bookworm-slim
├── .dockerignore
├── src/
│   └── main.rs           axum server: static hosting, PWA routes, /ws signaling, room map
└── static/
    ├── index.html        Tailwind + Vanilla JS single-page app (WebRTC client)
    ├── manifest.json     PWA manifest
    ├── sw.js             service worker (app-shell cache, /ws bypassed)
    ├── icon.svg          app icon (glowing cyan/emerald beam bolt)
    ├── icon-192.png      raster icon for Android/Chrome install prompts
    ├── icon-512.png
    └── icon-maskable-512.png
```

## Run

```bash
cargo run --release          # http://0.0.0.0:3000
PORT=8080 cargo run --release
```

Open `http://localhost:3000` on two machines on the same network (or use the LAN IP),
create a room, scan the QR / share the code, and approve the package on the receiver.

> WebRTC needs a secure context for some APIs. `localhost` qualifies; a plain-HTTP LAN IP does
> not, so the fingerprint hash uses a pure-JS implementation instead of `crypto.subtle`.

## Docker

```bash
docker build -t dropbeam .
docker run --rm -p 3000:3000 -e PORT=3000 dropbeam
```

The image is a two-stage build: `rust:1-slim-bookworm` compiles the release binary and caches
the dependency graph in its own layer, `debian:bookworm-slim` carries only the binary, the
`static/` tree and `ca-certificates`. It runs as a non-root user and ships a `HEALTHCHECK`
that calls `/healthz` through the binary's own `--healthcheck` mode.

### Render

1. New → **Web Service** → connect the repo.
2. Environment: `Docker`, or **Rust** with build `cargo build --release` and start
   `./target/release/dropbeam`.
3. Render injects `PORT` automatically — the binary binds `0.0.0.0:$PORT` (default 3000).
4. Health check path: `/healthz`.

### Koyeb

1. New → Service → Dockerfile (or the Rust runtime preset).
2. Port: `3000` (or let Koyeb inject `PORT`).
3. Health check path: `/healthz`.

Both platforms inject `PORT`; nothing else is required — no database, no API key.

## PWA

- `manifest.json` — standalone display, `#020617` theme/background, SVG + 192/512 + maskable icons.
- `sw.js` — precaches `/`, `/manifest.json` and the icons for an instant launch. Navigations are
  network-first (a redeploy lands immediately) with the cached shell as the offline fallback.
  `/ws` and every other WebSocket frame bypass the cache entirely.
- The header carries a **📲 Install App** button wired to `beforeinstallprompt`; without a prompt
  it explains the manual path (browser menu → Install app, or Share → Add to Home Screen).
- A **“Waking up signaling server…”** pill appears while the socket connects, and the client
  retries with exponential backoff (6 attempts) so a free-tier cold start does not look like a
  failure. The socket URL is automatically `wss://` under HTTPS and `ws://` on localhost.

## Server

| Route | Purpose |
|---|---|
| `GET /` | serves `static/index.html` (plus the static dir) |
| `GET /manifest.json` | `application/manifest+json` |
| `GET /sw.js` | `text/javascript`, `Service-Worker-Allowed: /`, never cached |
| `GET /icon.svg` | `image/svg+xml` |
| `GET /ws?room=1234&name=Cyber-Falcon` | WebSocket signaling endpoint |
| `GET /healthz` | JSON room/peer counters |
| `dropbeam --healthcheck` | CLI probe: `GET /healthz`, exit 0 on 200 |

- Room map: `Arc<Mutex<HashMap<String, Vec<mpsc::UnboundedSender<Message>>>>>` keyed by a 4-digit code.
- Maximum 2 peers per room; a third peer receives `{"type":"ROOM_FULL"}` and is closed.
- Relays `OFFER`, `ANSWER`, `ICE_CANDIDATE`, `PEER_JOINED` between the two peers of a room.
- Disconnecting peers are removed automatically; empty rooms are dropped from the map.
- Binds `0.0.0.0:$PORT` (default `3000`).

## Client

- **Identity** — random editable username (`Cyber-Falcon` style) persisted in `localStorage`.
- **Rooms** — create a random 4-digit code with a QR invite (`?room=XXXX`), or join by code; the
  join field auto-fills from the URL.
- **Transport** — `RTCPeerConnection` with `stun:stun.l.google.com:19302` and a reliable, ordered,
  binary data channel named `dropbeam`.
- **Network detection** — `getStats()` inspects the selected ICE candidate pair: a `host` (or
  peer-reflexive) remote candidate means *Same Local Wi-Fi* (green); `srflx`/`relay` means
  *External Network* (amber).
- **Verification fingerprint** — 4 emojis derived from `room code + offer SDP`; both peers hash the
  identical offer string, so the code matches on both screens.
- **Handshake** — the sender sends `TRANSFER_OFFER` (name, size, sender, device info) and sends no
  bytes until the receiver answers `TRANSFER_ACCEPTED`; `TRANSFER_DECLINED` resets the sender.
- **Streaming** — 64 KB (65536 byte) chunks with `bufferedAmount` backpressure (pause at 8 MB queued,
  resume at 1 MB). The receiver writes straight to disk through the File System Access API when
  available, otherwise it assembles a Blob and triggers the download.
- **Feedback** — live progress bar, MB/s speed, ETA.
- **Clipboard Beam** — sends a text snippet instantly; the receiver gets a one-click Copy button.

## Build

```bash
cargo check      # clean
cargo build --release
```

