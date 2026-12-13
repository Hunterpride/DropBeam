# DropBeam — launch runbook

Everything below is zero-cost: no database, no API key, no paid tier.

## 0. Live deployment

| | |
|---|---|
| URL | https://dropbeam-j5z7.onrender.com |
| Health | `GET https://dropbeam-j5z7.onrender.com/healthz` → `{"ok":true,...}` |
| Render service | `dropbeam` (`srv-dcf8q70473hc739r7lb0`) — Docker, free, region `oregon` |
| Blueprint | `exs-dcf8pqivcj2c73ce5640` — auto-deploys on every commit to `main` |
| Repository | https://github.com/Hunterpride/DropBeam |

## 1. Push to GitHub

```bash
cd C:/Users/ARNAV/Downloads/DropBeam
git init -b main
git add .
git commit -m "DropBeam v1.0 - Encrypted P2P File Teleport PWA"
git remote add origin https://github.com/<YOUR-USERNAME>/DropBeam.git
git push -u origin main
```

The repo is already initialised and committed locally — you only need the two
commands that need your account:

```bash
cd C:/Users/ARNAV/Downloads/DropBeam
git remote add origin https://github.com/<YOUR-USERNAME>/DropBeam.git
git push -u origin main
```

Push over HTTPS with a personal access token (scope: `repo`), or install the
GitHub CLI and run `gh auth login` first. `target/` is ignored, so only the 15
source files ship.

## 2. Deploy on Render (free)

**Fastest — Blueprint:** open
`https://render.com/deploy?repo=<YOUR-USERNAME>/DropBeam`
and accept the plan in `render.yaml`. That creates the Docker web service with
`/healthz` as the health check and deploys on every commit to `main`.

**Manual:** New → Web Service → connect the repo → Runtime: **Docker** →
Plan: **Free**. Leave every other field alone; Render injects `PORT` and the
binary binds `0.0.0.0:$PORT`.

First build compiles the release binary (~2 min, cold). The free tier sleeps
after inactivity — the first request after a sleep takes ~30 s while the
container wakes. The app shows **“Waking up signaling server…”** and retries
the socket with backoff, so a cold start reads as a wait, not a failure.

## 2b. Deploy on Koyeb (free, alternative)

```bash
# Koyeb CLI
koyeb app init dropbeam
koyeb service create --app dropbeam --type web --ports 8000:80 --builder docker
koyeb service deploy --app dropbeam --service <service-name>
```

Same contract: the service must listen on `$PORT`; DropBeam reads it.

## 3. Smoke test the live URL

1. Open the Render URL on two devices (or two tabs).
2. **Create Room** → scan the QR / read the 4-digit code → **Join Room** on the
   other device.
3. Both badges should read **Same Local Wi-Fi** (green) or **⚠️ External
   Network** (amber), and both screens show the **same 4-emoji fingerprint**.
4. Drag a file in → the receiver gets the warning modal → **Collect Package** →
   progress bar, MB/s, then the download starts.
5. **Beam Text** → the snippet appears on the other device with a Copy button.
6. **📲 Install App** → Chrome should offer the install (it needs HTTPS, which
   Render provides; iOS uses Share → Add to Home Screen).

Health check: `GET https://<your-service>.onrender.com/healthz` → `{"ok":true,...}`.

## Production notes worth knowing before you scale

- **STUN only.** The peer connection uses `stun:stun.l.google.com:19302`. Peers
  behind symmetric NAT or a strict corporate firewall will not connect — add a
  TURN server (`turn:host:3478?transport=udp`) to `RTCPeerConnection`'s
  `iceServers` in `static/index.html` if you need to punch through those.
- **No server-side storage.** Rooms live in memory and disappear when the
  container restarts — by design.
- **Free tier limits.** Render's free web service sleeps when idle and is
  suspended after sustained load; the container restarts clear all rooms.
- **HTTPS matters.** A plain-HTTP LAN address works for the core transfer, but
  browsers only expose the install prompt and `crypto.subtle` on a secure
  context. Render's HTTPS URL gives you both.
