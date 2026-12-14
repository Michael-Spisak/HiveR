# Windows 11 sandbox: decision (Q2)

Status: **proposed, not yet verified on hardware.** Nobody has run this on a Windows 11 machine yet. The spike below must pass before Windows nodes take jobs. Until then Windows nodes run no job containers.

## Problem
The agent needs a Docker API it can reach from a service that starts at boot with nobody logged in. Docker Desktop is built around a logged-in user session and a named pipe (`docker_engine`) owned by that user. A SYSTEM service cannot rely on it.

## Options
| Option | Boot without login | Sandbox strength | Cost |
|---|---|---|---|
| A. Docker Desktop + agent as a user-session app | No | Same as Linux | Auto-logon needed. Rejected. |
| B. Docker Engine inside a WSL2 distro, **Linux agent runs inside the same distro** | Yes, via a scheduled task at startup | Same as Linux (real Linux kernel, same flags) | Two pieces: the Linux agent in WSL2 and a small native Windows service for OS updates |
| C. Windows containers | Yes | Weaker; different image set, no handlers built for it | Rejected. |
| D. Windows nodes run only AI and OS tasks | Yes | None needed | Fallback if B fails |

## Decision
**Option B.** The agent on a Windows node is the unchanged Linux agent, running in a dedicated WSL2 Ubuntu distro with systemd enabled and Docker Engine inside it. No Docker socket is exposed to Windows, so there is no TCP port to protect. A scheduled task (run as SYSTEM, at startup) runs `wsl.exe -d hiver --exec /bin/true` to start the distro and systemd does the rest. Fallback: option D.

Windows-only duties (Windows Update through the WUA API, reboot flow, GPU model host if CUDA/Vulkan on the host is needed) belong to a separate native service in Step 9. It talks to the same server with its own node identity.

**2026-12-14:** `deploy/windows/spike.ps1` runs items 2, 3 and 7. It uses a dedicated local account (`hiver-node`) instead of SYSTEM, because WSL distributions belong to one user.

## Spike checklist (about an hour, needs the machine)
1. Windows 11 Pro or Home? WSL2 works on both. Record it.
2. `wsl --install -d Ubuntu`, enable systemd in `/etc/wsl.conf`, install Docker Engine.
3. Reboot with **no user logged in**. Does the distro start and does `docker ps` work inside it? (Scheduled task as SYSTEM.)
4. Run `deploy/linux/install-agent.sh` inside the distro. Does the node register and show OS = linux?
5. Run the echo job. Does the container get the same flags (read-only, no network, cap_drop)? `docker inspect` to confirm.
6. Memory: WSL2 takes up to half of RAM by default. Set `.wslconfig` limits so Windows keeps enough.
7. After a Windows Update reboot, does everything come back without a login?

If 3 or 7 fails and cannot be fixed with the scheduled task, take option D.

## Consequences
- Windows nodes report `os = linux` from inside WSL2. The dashboard cannot tell them from Linux nodes. Step 9 adds the Windows service identity for OS updates.
- Node disk and RAM figures come from the WSL2 VM, not the host.
