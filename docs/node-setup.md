# Adding a Linux node

Needs: Ubuntu or Debian with systemd, Docker Engine, outbound HTTPS only. No inbound ports.

1. **Server side (admin).** Make the node and its token:
   - `hiverctl --url https://<server> node create node-2`
   - The command prints the node token (`hvr_node_...`) once. Save it.
2. **Build the agent** (on any Linux x86_64 machine with Rust): `cargo build --release -p hiver-agent`. Copy `target/release/hiver-agent` and `deploy/linux/*` to the node.
3. **Put the node token in a file** (mode 0600).
4. **Install:**
   ```
   sudo deploy/linux/install-agent.sh --server-url https://<server> --binary ./hiver-agent \
     --node-token-file ./node-token
   ```
   Use `--dry-run` first to see every step. Add `--job-types echo,ocr` to take OCR jobs, and `--with-ai` to run models (needs `curl`).
5. **Check:** `journalctl -u hiver-agent -f`. The node shows up in the dashboard within seconds, with its OS, CPU, RAM and disk.

**Revoking.** `hiverctl node revoke <id>`. The agent gets 401 on its next heartbeat (at most lease/4 seconds), kills its jobs, and exits with code 78. The unit does not restart on 78. To bring the node back, rotate the token (`hiverctl node rotate-token <id>`), replace `/etc/hiver/node-token`, and `systemctl restart hiver-agent`.

**Docker group warning.** The agent user must talk to the Docker socket. Membership of the `docker` group is root-equivalent on that machine. The sandbox flags limit what a job can do, but a bug in the agent would run with that power. Rootless Docker is the safer option and is an open question in the plan (Q: rootless Docker).

## OCR

The image is built by the `ocr-image` GitHub workflow and pushed to `ghcr.io/michael-spisak/hiver-ocr`. Once, after the first build: in GitHub, open the package settings and set its visibility to **public**. Then set the digest from the workflow summary:

```
PATCH /v1/admin/job-types/ocr   {"image":"ghcr.io/michael-spisak/hiver-ocr@sha256:<digest>"}
```

Nodes pull it on their first OCR job. A node needs 2 GB of free memory per OCR job.

## Embeddings (`bge-m3`)

Register the model once, then place it on **two nodes** so that one can be off:

```
hiverctl model add bge-m3 --kind embed --license mit --ctx 8192 \
  --url https://huggingface.co/gpustack/bge-m3-GGUF/resolve/2d48f1737679ad900d5c26c5aad5410e9c70fdca/bge-m3-Q8_0.gguf \
  --sha256 950f4a8e5e19477a6d3c26d2f162233c20002c601f75e4b002e3239997821167 \
  --size-bytes 634553760 --layers 24 --kv-bytes-per-token 0 --compute-buffer-mb 900
hiverctl placement add --model <model id> --node <node id> --ctx 8192
```

A node needs about 1.5 GB of free memory for it. `--with-ai` installs the CPU build of `llama-server`; GPU builds come with the Windows installer.

## Schedule

A new node works all the time. To limit it, set a time zone and windows (local wall-clock time of that zone):

    hiverctl node set-schedule <id> --tz Europe/Vienna --window mon,22:00-24:00 --window tue,00:00-06:00

A window past midnight is two windows, as above; touching windows count as one run. No windows = no limit. To stop a node, pause it.

- `hiverctl node mode <id> auto|paused|forced [--until <unix seconds>]`. `paused` and `forced` stop applying at `--until` and the node goes back to `auto`.
- `hiverctl node drain <id> on|off`: no new work; running jobs get `HIVER_DRAIN_GRACE_SECS` (default 600) to finish.
- `hiverctl node schedule <id>` shows the spec and the state now (open, closed, paused, forced, draining).

**When a window closes** the server stops handing out jobs (claim answers 204) and the sync AI route skips the node. The agent decides on its own too, from the last schedule it received, so it drains even if the server is unreachable. It stops claiming, unloads models at once, waits the grace period, then returns leftover jobs to the queue without using an attempt. The heartbeat reports `off_hours`.

**DST:** the wall clock decides. A time that does not exist (spring forward) moves ahead by the gap, so a 01:00-02:30 window on that day ends at 03:30 local. A time that happens twice (fall back) uses the first one, so a 00:30-02:30 window that night is three clock hours long.

**Clock:** the agent uses its own clock. Keep NTP on. A wrong clock only moves when the agent drains; the server's gate still holds.


## Server settings and SSO

In the SSO admin area, add an app:

| Field | Value |
|---|---|
| App ID | `hiver` |
| Redirect URL | `https://<server>/auth/callback` |
| Sign-out notice URL | `https://<server>/auth/backchannel-logout` |
| Account-deleted notice URL | `https://<server>/auth/user-deleted` |
| Roles | `admin` |

Give yourself the `admin` role. Keep the client secret.

| Server variable | Value |
|---|---|
| `HIVER_PUBLIC_URL` | `https://<server>` |
| `HIVER_MASTER_KEY` or `_FILE` | 64 hex characters. Encrypts stored files and webhook secrets: **back it up**, without it they are lost. |
| `HIVER_SSO_CLIENT_SECRET` or `_FILE` | from the SSO |
| `HIVER_SSO_ISSUER` | default `https://auth.michael-spisak.com` |
| `HIVER_SSO_CLIENT_ID` | default `hiver` |
| `HIVER_UI_AUTH` | default `sso`; `none` only for a local look (`just dev`) |

With `none`, requests that carry `cf-ray` or `cf-connecting-ip` are still refused, so a tunnel pointed at the port does not expose the dashboard. The landing page at `/` is always public.

`hiverctl` needs its own SSO app: tick **Service client**, allowed audience `hiver`, allowed scope `hiver:admin`. Then set `HIVERCTL_CLIENT_ID` and `HIVERCTL_CLIENT_SECRET`. That secret is full admin access; create it only if you use `hiverctl`.

Cloudflare: the tunnel points at `http://127.0.0.1:8080`. No Access application is needed.
