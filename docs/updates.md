# Updates: agent releases and OS patches

## Signed agent releases

The private key stays on your own machine. The agent has the public key built in; nothing at runtime can change it.

1. **Make a key once:** `hiverctl release keygen --out ~/hiver-release.key`. Back it up offline. Lose it and no node can be updated by signature; leak it and anyone can push code to every node.
2. **Build the agent with the public key:** `HIVER_RELEASE_PUBKEY=<64 hex from keygen> cargo build --release --locked -p hiver-agent`. Without the key, the agent refuses `agent_update` commands.
3. **Sign:** `hiverctl release sign --key ~/hiver-release.key --binary ./hiver-agent --version 0.2.0 --os linux --arch x86_64` prints a signature.
4. **Upload:** `hiverctl release upload --binary ./hiver-agent --version 0.2.0 --os linux --arch x86_64 --signature <hex>` (needs `--url` and an admin token). A version can be uploaded once. The server holds no key and cannot check the signature, so a bad upload (for example a higher version nobody signed) is removed with `hiverctl release delete --version X --os linux --arch x86_64`; agents never fall back by themselves.
5. **Roll out, one node at a time:** `hiverctl node update <node id>`. The node stops claiming, waits until idle (10 minutes at most), downloads, checks, swaps the file and exits so systemd starts the new one. The old binary stays as `hiver-agent.prev`.

What the agent checks, in this order: the release is for its OS and CPU; the SHA-256 of the bytes it got equals the signed hash; the Ed25519 signature over (hash, version, os, arch) is valid; the version is strictly higher than its own. Any failure: nothing is written.

**Rollback** is manual: stop the service, `mv hiver-agent.prev hiver-agent`, start it. The agent will not roll back by itself, and it will not accept an older signed release.

## Key rotation

A new signing key is valid only if the old one signed it. Each agent starts from the key built into its binary and follows the chain the server sends. A step counts only if the key trusted so far signed it. Forged or out-of-order entries are skipped, so a hacked server cannot move agents to its own key.

1. `hiverctl release keygen --out ~/hiver-release-2.key`
2. `hiverctl release rotate --old-key ~/hiver-release.key --new-key ~/hiver-release-2.key` prints `{new_key, signature}`.
3. `hiverctl release rotation --new-key <hex> --signature <hex>` publishes it.
4. Sign later releases with the new key. Agents accept them after they fetch the chain (it comes with every release lookup).

Limits: the old key can sign a rotation at any time, so a leaked old key stays dangerous until every agent is rebuilt with the new key as its built-in root. Rotation does not revoke. A node that has not updated since before the rotation still needs the chain, which it gets from the server.

## OS updates (Linux, Debian/Ubuntu)

    hiverctl os check <node>            # read-only: lists upgradable packages
    hiverctl os show <run>              # see the list
    hiverctl os approve <run> curl openssl
    hiverctl os reboot <run> --confirm <node name>     # only if the run says REBOOT_REQUIRED
    hiverctl os cancel <run>            # before the install starts

Steps: `CHECKING → AWAITING_APPROVAL → APPROVED → DRAINING → INSTALLING → REBOOT_REQUIRED → REBOOTING → DONE`. Any step can end in `FAILED`.

- Only an admin (Access login plus the `admin_users` list) can start or approve. Anyone else gets 401, the same answer as for a bad login.
- **One machine at a time, fleet-wide.** A second approval while another run is between APPROVED and DONE gets 409. A run waiting for its reboot still holds the slot.
- Approval is a list of package names. It must be a subset of what the check found. The agent installs only that list (`apt-get install --only-upgrade`).
- The node is drained first: no new jobs. Install starts only when the server sees no running job on that node, whatever the agent says.
- The reboot needs the node's name typed again and an empty node. The agent acks, then reboots; when it registers again the run is DONE and the node works again.
- A failed step ends the run as FAILED and lifts the drain. Nothing retries by itself.
- Each step is in the audit log.

**Root access on the node.** The agent user may run exactly three things through sudo (`deploy/linux/sudoers-hiver-agent`): `os-update`, `os-install *` and `systemctl reboot`. `os-install` takes names, so its line has a wildcard. The script checks every name again and refuses anything that is not a plain package name, and it runs `apt-get` through `systemd-run`, outside the agent's sandbox. To see what the agent can do: `sudo -l -U hiver-agent` (save the output with your install notes).

To allow sudo the unit does not set `NoNewPrivileges` or `RestrictSUIDSGID`. That is a trade: a bug in the agent can reach those three commands.

## OS updates (Windows)

**Written, not run on Windows.** `crates/agent/src/os/windows.rs` drives the Windows Update Agent through PowerShell COM (fixed script, input only through environment variables). Package names are lowercase KB ids (`kb5034441`). Result code 2 counts as success; code 3 (succeeded with errors) counts as failure. Reboot uses `shutdown.exe /r /t 5`. The server accepts runs on Windows nodes.

Not done: the active-hours mapping from the node schedule, and the Windows service wrapper. Run `hiverctl os check` on a real Windows 11 node and read the result before you trust any of this.

## Upkeep (server)

Every 5 minutes the server fails OS runs that sit too long in a state (CHECKING 1 h, AWAITING_APPROVAL 24 h, APPROVED/DRAINING 6 h, INSTALLING 2 h, REBOOT_REQUIRED 24 h, REBOOTING 30 min), lifts the drain and frees the update slot. It also purges: DONE and CANCELED jobs after 30 days, DEAD after 90, expired blobs (file and row; a blob read by an unfinished job stays), sent webhook rows after 7 days. Audit rows are never purged.
