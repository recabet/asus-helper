# Security

asus-helper includes a daemon that runs as root and writes to `/sys` and to
a HID device. This document describes what protects it, and how to report a
problem.

## Reporting a vulnerability

Please do not open a public issue for a security problem. Use GitHub's
private reporting instead: on the repository page, **Security → Report a
vulnerability**. Describe what an attacker needs (which user, which group
membership) and what they gain. You can expect an answer within a week.

Only the latest release is supported with fixes.

## The model

| Part | Runs as | Privileges |
|------|---------|------------|
| `asus-helperd` | root (systemd service) | Writes to `/sys` and `/dev/hidraw*`, reads `/proc/<pid>/fd`, runs `nvidia-smi` |
| `asus-helper`, `asus-helper-gui` | the logged-in user | None; they only talk to the daemon's socket |

`asus-helper report` does not use the daemon at all: it reads world-readable
files as the calling user.

### Who may control the daemon

The daemon listens on a Unix socket, `/run/asus-helper/asus-helper.sock`.
Access is decided by file permissions and nothing else:

- the socket is owned by `root`, has mode `0660`, and its group is `wheel`
  (set with `--group` in the unit);
- if that group does not exist the socket stays `root`-only;
- there is no further authentication, no polkit prompt and no per-command
  authorisation. **Every member of the group can use every command.**

Membership of the group therefore means: this user may change performance
modes, power limits within the firmware's ranges, fan curves (including,
with an explicit `force`, curves below the overheating guard), the GPU mode
(including a forced power-off of a GPU that is in use, which can hang the
session), the battery charge limit, keyboard lighting and the firmware
switches asus-helper knows about. On most distributions `wheel` already
means "may use sudo", which is why it is the default. If you choose a wider
group, you are giving its members those abilities.

The socket is not reachable over the network: it is a filesystem socket,
and the service runs with `PrivateNetwork=yes`.

### What a client can and cannot make the daemon do

Clients send newline-delimited JSON requests (defined in
`crates/asus-helper-core/src/ipc.rs`). The daemon treats all of it as
untrusted:

- A request is a fixed set of typed commands. No request carries a file
  path, a device node, a shell command or a raw sysfs value; clients cannot
  make the daemon write to a file of their choosing.
- Firmware attributes are addressed by name, and a name is only accepted if
  the kernel exposes that attribute on this machine and it belongs to a
  known class: a power limit, or one of a short list of simple switches
  (panel overdrive, boot sound and the like). Attributes
  such as `dgpu_disable` and `gpu_mux_mode` cannot be written directly;
  they are only changed by the GPU mode logic.
- Every numeric value is checked against the range the kernel reports at
  that moment, and fan curves against the curve rules and the overheating
  guard, before anything is written.
- Mode names are restricted to a short, plain character set, and the number
  of modes is capped.
- A request line is limited to 256 KiB, the number of connections to 64,
  and writes to a client time out, so a stuck or hostile client cannot
  exhaust the daemon. Hardware writes are paced.
- The only program the daemon runs is `nvidia-smi`, by name, with fixed
  arguments, to read the GPU temperature.

The configuration file `/etc/asus-helper/config.toml` is owned by root and
re-validated on every start; an invalid value is dropped rather than
applied.

### Confinement of the daemon

The unit (`packaging/asus-helperd.service`) runs the daemon with
`NoNewPrivileges`, `ProtectSystem=strict` (only `/etc/asus-helper` and its
runtime directory are writable, besides `/sys` and `/dev`),
`ProtectHome`, `PrivateTmp`, `PrivateNetwork`, a `@system-service` system
call filter, and address families restricted to `AF_UNIX` and `AF_NETLINK`.
Some hardening options are deliberately absent because the daemon's job
needs what they would take away; the unit file lists them with the reasons.
In particular the capability set is not reduced.

### The panel's own socket

`asus-helper-gui` keeps a lock file and a socket in `$XDG_RUNTIME_DIR` so
that a second invocation can tell the open panel to close. That directory is
private to the user. The only messages are "close" and "come to the front".

## Things that are not vulnerabilities

- A member of the socket's group changing hardware settings: that is what
  the group is for.
- Settings that are unwise but within the firmware's own limits.
- The simulation mode (`--simulate`), which runs without privileges against
  a directory of the user's choice.
