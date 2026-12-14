# Setting up the HiveR server (Proxmox)

## 1. SSO app (in the SSO admin area)

Add an app:

| Field | Value |
|---|---|
| App ID | `hiver` |
| Redirect URL | `https://<hostname>/auth/callback` |
| Sign-out notice URL | `https://<hostname>/auth/backchannel-logout` |
| Account-deleted notice URL | `https://<hostname>/auth/user-deleted` |
| Roles | `admin` |

Give yourself the `admin` role and keep the client secret.

## 2. Container

An unprivileged **Debian 13** container with nesting on. For the first build: 4 GB RAM, 2 cores. Disk: 20 GB plus room for documents in flight.

## 3. Install

Copy the source folder into the container (the repository is private), then as root:

```
bash deploy/server/install.sh
```

It asks for the public address and the SSO client secret, builds HiveR (several minutes) and starts it on `127.0.0.1:8080`. The dashboard build downloads Node from nodejs.org (pinned version, checksum verified) and packages from npm.

**Back up `/etc/hiver/master-key`.** It encrypts stored files and webhook secrets.

## 4. Cloudflare tunnel

Install `cloudflared` in the same container with the command Cloudflare shows when you create a tunnel, and point its public hostname at `http://127.0.0.1:8080`. No Access application is needed.

## 5. Nodes

```
hiver-node-add laptop-1
```

prints the token once; so does **Add node** on the dashboard's Nodes page. Then follow `node-setup.md` on the machine.

## Updating

Copy the new source folder in and run `bash deploy/server/update.sh`. It dumps the database first, because migrations cannot be undone, and keeps the old binary as `hiver-server.prev`. It also rebuilds what new nodes download; existing nodes are updated as described in `updates.md`.

The database is dumped daily to `/var/backups/hiver` (kept 14 days). Stored files are not backed up: they expire within days.

## Settings (`/etc/hiver/server.env`)

| Variable | Value |
|---|---|
| `HIVER_PUBLIC_URL` | `https://<hostname>` |
| `HIVER_SSO_CLIENT_SECRET_FILE` | the SSO client secret |
| `HIVER_MASTER_KEY_FILE` | 64 hex characters, made by the installer |
| `HIVER_SSO_ISSUER` | default `https://auth.michael-spisak.com` |
| `HIVER_SSO_CLIENT_ID` | default `hiver` |
| `HIVER_BLOB_MAX_BYTES` | default 256 MiB |
| `HIVER_WEB_DIR` | the built dashboard; default `/usr/local/share/hiver/web` |
| `HIVER_UI_AUTH` | default `sso`; `none` only for a local look (`just dev`) |

`hiverctl` is optional. It needs its own SSO app: tick **Service client**, allowed audience `hiver`, allowed scope `hiver:admin`, then set `HIVERCTL_CLIENT_ID` and `HIVERCTL_CLIENT_SECRET`. That secret is full admin access.
