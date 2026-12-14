# Adding a node

## Linux (Debian 12+, Ubuntu 22.04+)

Needs outbound HTTPS only. No inbound ports.

1. On the server: `hiver-node-add <name>`, or **Add node** on the dashboard's Nodes page. Either prints the node token once.
2. On the machine:
   ```
   curl -fsSLo hiver-install.sh https://<server>/install.sh && sudo bash hiver-install.sh
   ```
3. Answer the two questions (server address, token). It installs Docker and the agent, offers the AI option and keeps the machine awake, then waits until the node is online. It starts by itself after every boot.

Running it again is safe. The agent comes from the server, which builds it during `update.sh`.

Turn on disk encryption when you install the operating system: jobs put documents on the disk while they run.

## Windows 11

**Not ready.** Whether a node can start with nobody logged in has to be proven on one of your laptops first (`windows-sandbox-decision.md`). Copy `deploy/windows/spike.ps1` to the laptop, then in an administrator PowerShell:

```
powershell -ExecutionPolicy Bypass -File .\spike.ps1
```

Restart, wait 3 minutes before logging in, then run it with `-Report`. `-Cleanup` removes everything it made.

**Revoking.** `hiverctl node revoke <id>`. The agent gets 401 on its next heartbeat (at most lease/4 seconds), kills its jobs, and exits with code 78. The unit does not restart on 78. To bring the node back, rotate the token (`hiverctl node rotate-token <id>`), replace `/etc/hiver/node-token`, and `systemctl restart hiver-agent`.

**Docker group warning.** The agent user must talk to the Docker socket. Membership of the `docker` group is root-equivalent on that machine. The sandbox flags limit what a job can do, but a bug in the agent would run with that power. Rootless Docker is the safer option and is an open question in the plan (Q: rootless Docker).

## OCR

The image is built by the `ocr-image` GitHub workflow and pushed to `ghcr.io/michael-spisak/hiver-ocr`. **Once:** open the package's settings on GitHub and set its visibility to **public**, or nodes cannot download it. The server already knows the digest; nodes pull it on their first OCR job. A node needs 2 GB of free memory per OCR job.

After changing `handlers/ocr`, put the new digest (shown in the workflow summary) into `OCR_IMAGE` in `crates/core/src/job/types.rs`.

## Embeddings (`bge-m3`)

With `hiverctl` (see `server-setup.md`), register the model once, then place it on **two nodes** so that one can be off:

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

Server settings and SSO: `server-setup.md`.
