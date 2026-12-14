# Adding a Linux node

Needs: Ubuntu or Debian with systemd, Docker Engine, outbound HTTPS only. No inbound ports.

1. **Server side (admin).** Make the node and its two credentials:
   - In Cloudflare Zero Trust, create a service token for the node. Add it to the Access policy of the agent application (the one whose AUD is `HIVER_AUD_AGENT`).
   - `hiverctl --url https://<server> node create node-2 --access-client-id <client id of that token>`
   - The command prints the node token (`hvr_node_...`) once. Save it.
2. **Build the agent** (on any Linux x86_64 machine with Rust): `cargo build --release -p hiver-agent`. Copy `target/release/hiver-agent` and `deploy/linux/*` to the node.
3. **Put secrets in two files** (mode 0600): the Access client secret and the node token.
4. **Install:**
   ```
   sudo deploy/linux/install-agent.sh --server-url https://<server> --binary ./hiver-agent \
     --client-id <client id> --client-secret-file ./client-secret --node-token-file ./node-token
   ```
   Use `--dry-run` first to see every step.
5. **Check:** `journalctl -u hiver-agent -f`. The node shows up in the dashboard within seconds, with its OS, CPU, RAM and disk.

**Revoking.** `hiverctl node revoke <id>`. The agent gets 401 on its next heartbeat (at most lease/4 seconds), kills its jobs, and exits with code 78. The unit does not restart on 78. To bring the node back, rotate the token (`hiverctl node rotate-token <id>`), replace `/etc/hiver/node-token`, and `systemctl restart hiver-agent`.

**Docker group warning.** The agent user must talk to the Docker socket. Membership of the `docker` group is root-equivalent on that machine. The sandbox flags limit what a job can do, but a bug in the agent would run with that power. Rootless Docker is the safer option and is an open question in the plan (Q: rootless Docker).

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


## Dashboard login

`HIVER_UI_AUTH=none` (default) serves `/ui` with no login. `HIVER_UI_AUTH=access` requires a Cloudflare Access login and the admin allow-list. With login off, requests that carry `cf-ray`, `cf-connecting-ip` or `cf-access-jwt-assertion` are still refused, so a tunnel pointed at the port does not expose the dashboard. Do not run production with `none`. The landing page at `/` is always public. For a local look: `just dev`, then open `http://127.0.0.1:8099/`.
