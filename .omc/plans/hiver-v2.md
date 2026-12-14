# HiveR v2 plan: SSO, OCR, embeddings, Angular dashboard, Proxmox

Status: **APPROVED 2026-12-14** (nodes: one token; OCR image public)
Date: 2026-12-14
Replaces the auth, dashboard and topology parts of `hiver-plan.md`.

## Requirements (from the user)

1. OCR for Dossier and embeddings are both needed now.
2. Rebuild the dashboard in Angular, in the style of sso, pastebin and watch-together.
3. Login through the SSO.
4. Server and frontend in a Proxmox container. Work runs on old laptops, an old office PC, and two modern Windows 11 laptops with good hardware.

## Starting point

- `just check` passes (2026-12-14), including database and end-to-end tests.
- Auth today is Cloudflare Access JWT plus `hvr_app_` / `hvr_node_` keys (`crates/server/src/auth/mod.rs`).
- One job type, `echo` (`crates/core/src/job/types.rs`).
- `/v1/ai/embeddings` exists (`crates/server/src/routes/ai.rs`). Installers set up no `llama-server`.
- The agent does not pull images; it only creates containers (`crates/agent/src/sandbox.rs:88-113`).
- Output blobs have no file name (`BlobView`, `crates/core/src/api/app.rs`).
- The SSO issues service tokens since sso issue #1 (`sso/docs/INTEGRATION.md` section 7). **No SSO code change is needed.**

## Design

### Auth

| Caller | Today | New |
|---|---|---|
| Admin browser | Access JWT + `admin_users` | SSO code + PKCE, client `hiver`, role `admin`; server-side session, `__Host-` cookie, CSRF, back-channel logout |
| Apps (Dossier, 2ndBrain) | Access token + `hvr_app_` key | SSO service token: `aud=hiver`, scopes `hiver:jobs`, `hiver:ai`; checked offline against the JWKS |
| Nodes | Access token + `hvr_node_` token | `hvr_node_` token only |
| `hiverctl` | Access login | SSO service client with `hiver:admin` (create only if wanted) |

- An app row is matched by the SSO client id (`client_id` claim). Limits and allowed job types stay per app.
- Check `typ: at+jwt`, ES256, `kid`, `iss`, `aud`, `exp`, scope.
- Cloudflare Access is removed. **This drops one edge check in front of the API; it needs approval.** Rate limits stay; add a per-IP limit on failed auth.
- Webhooks keep their HMAC signature.

### OCR job type `ocr`

- Params: `{blob_id, languages: ["deu","eng"]}`. Input: PDF, PNG, JPEG, TIFF, at most 100 MB (tunnel limit).
- Output files: `searchable.pdf` and `text.json` (`[{page, text}]`). `result`: `{pages, chars}`. Text stays out of the database.
- Add `name` to output blobs so an app can tell the files apart (migration plus `BlobView`).
- Image `handlers/ocr`: Debian, ocrmypdf, Tesseract `deu` and `eng`. CPU only, no network.
- Starting limits: 30 min, 2 GB, one slot.
- The agent pulls a missing image by digest. Image published to GHCR (public: contains only the engine and the script; **needs approval**).

### Embeddings

- Keep the sync route. Model `bge-m3` GGUF (MIT, 1024 dimensions, German and English), placed on at least two nodes.
- Node installer adds a pinned, checksummed `llama-server` and sets `HIVER_LLAMA_BIN`.

### Document privacy

Dossier files are private.
- Encrypt blobs at rest on the server (chunked XChaCha20-Poly1305).
- `DELETE /v1/jobs/{id}` removes a finished job and its blobs at once. OCR output is kept 7 days, not 30.
- Blobs are not backed up. Nodes get full-disk encryption (install guide).

### Dashboard

- `web/`: Angular 22, standalone, signals, lazy routes, Inter, Lucide, en/de, light/dark, the family token CSS and UI components.
- Pages: landing, overview, jobs, dead letters, nodes (schedule, mode, drain), apps, models and placements, OS updates, releases, audit.
- The server serves the build. Askama templates and htmx are removed once the pages match.
- Accent (new row in `THEMES.md`): `#7A5C00`, hover `#5F4800`, dark `#E0BC5A` (honey). **Needs approval.**

### Deployment

```
Proxmox LXC: hiver-server + PostgreSQL + blob folder + cloudflared
     ▲ HTTPS / WSS, outbound from each node
Old laptops and office PC: hiver-agent + rootless or system Docker + llama-server
Two Windows 11 laptops:    the same Linux agent inside a WSL2 distro
```

- `deploy/server/`: systemd unit (hardened like the other systems), install and `update.sh`, database dump timer.
- No agent in the server container.
- Old nodes: Debian or Ubuntu, 64-bit. Guide covers lid-close and sleep settings.
- Windows 11 nodes: option B of `docs/windows-sandbox-decision.md` (Ubuntu in WSL2 with Docker Engine, started by a scheduled task at boot). That decision is **not yet verified on hardware**: run its spike checklist on one laptop first. Fallback: the node serves embeddings only.
- **Start at boot, no login.** A scheduled task (trigger: startup, run whether a user is logged on or not) under a dedicated local account `hiver-node` that owns the distro, and keeps a process open so WSL does not shut it down. Not SYSTEM, as the old decision says: current WSL is expected to refuse it; the spike confirms. Linux nodes use the existing systemd unit.
- Both Windows laptops have NVIDIA GPUs: CUDA build of `llama-server` inside WSL2, using the Windows driver. The agent reports VRAM from `nvidia-smi`, replacing the manual setting.
- Windows nodes keep updating through Windows Update on their own. The HiveR Windows update service is not part of this plan.
- Schedules and `paused` keep a laptop free while its owner uses it.

### Guided node installer

- `deploy/windows/install-node.ps1` (run as administrator) and an interactive mode of `deploy/linux/install-agent.sh`.
- Walks through: checks (Windows version, virtualization, NVIDIA driver, disk), WSL2 and Ubuntu, Docker, `llama-server`, agent, boot task, sleep and lid settings on mains power.
- Every question says what the value is and where to get it. With Access removed there are two: the server URL and the node token.
- Checks each value against the server at once. Secrets are not echoed or logged.
- Safe to run again: continues after the WSL2 reboot and repairs a half-done install. Ends with a test that the node shows online.
- Token source: `hiver-server node add <name>` on the container (new, step 3); from step 4 the dashboard's Add node page.

## Steps and acceptance

Ordered so Dossier can start as early as possible.

1. **SSO auth.** Service tokens, admin login, Access removed.
   Accept: tests refuse wrong `aud`, `typ`, algorithm, expiry, missing scope, and a disabled app; non-admin SSO user gets 403; back-channel logout ends the session.
2. **OCR and embeddings.** Job type, image, output names, image pull, blob encryption, delete call, `llama-server` install.
   Accept: a German scanned PDF returns a searchable PDF and per-page text end to end; a stored blob file is unreadable without the key; `/v1/ai/embeddings` returns 1024 values through a real node.
3. **Deploy.** Server container, guided installers, then one Windows 11 laptop (spike first), then the rest.
   Accept: an OCR job submitted over the public URL finishes on a laptop; after a reboot every node is online with nobody logged in; a fresh machine is set up with the installer and its on-screen text only; embeddings run on the NVIDIA GPU.
4. **Angular dashboard.**
   Accept: every action of the old dashboard works; axe has no serious findings; no horizontal scroll at 360 px; old templates deleted.
5. **Docs.** Update `docs/api.md` with token flow, `ocr`, and Dossier / 2ndBrain steps.

`just check` passes after every step; from step 4 it also lints, tests and builds `web/`.

## Risks

| Risk | Handling |
|---|---|
| Old laptops are slow or lack CPU features `llama-server` needs | Measure one laptop first in step 2; build without AVX2 if needed |
| WSL2 does not start without a logged-in user, or not after a Windows update | Spike items 3 and 7; fallback above |
| WSL2 takes too much RAM from Windows | Limit in `.wslconfig` |
| Sync embeddings fail while laptops are off | Apps retry on `503`; keep one node always on |
| SSO down | Cached JWKS keeps HiveR verifying; apps cannot get new tokens until it returns |
| Large scans exceed 100 MB | Refused with a clear error; chunked upload only if it happens |
| OCR handler parses hostile files | Already sandboxed: no network, read-only, no capabilities, memory limit |

## Steps only the user can do

- SSO admin: add app `hiver` (roles `admin`); add service clients for Dossier and 2ndBrain with audience `hiver`.
- Proxmox container, Cloudflare tunnel hostname, node OS install.
- Changes inside Dossier and 2ndBrain (their repos, not touched here).
