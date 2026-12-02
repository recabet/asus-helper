# Contributing to asus-helper

Thank you for helping. The most useful contributions right now are reports
from machines other than the one asus-helper was developed on.

By taking part you agree to the [code of conduct](CODE_OF_CONDUCT.md).
Contributions are accepted under the project's license, GPL-3.0-or-later.

## Reporting how it works on your laptop

Run

```sh
asus-helper report
```

and paste the output into a **hardware support report** issue. The command
only reads; it lists the model, kernel, the ASUS interfaces the kernel
exposes with their ranges, and the ASUS USB devices. It contains no serial
numbers, UUIDs or MAC addresses, but please read it before posting, like
anything you paste from your machine.

Say what works and what does not. For something that does not, the daemon's
log helps: `journalctl -u asus-helperd -b`.

## Reporting a bug

Use the bug report form. Include the output of `asus-helper status`, the
relevant part of the journal and, if the problem is specific to your model,
the hardware report as well. Security problems go through
[SECURITY.md](SECURITY.md), not the issue tracker.

## Building and testing

You need Rust 1.95 or newer.

```sh
cargo build
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

All four must pass; CI runs the same commands. **No test may touch the real
`/sys` or `/dev`.** Hardware access goes through `SysFs`
(`crates/asus-helper-core/src/sysfs.rs`), which maps paths below a root
directory, and the tests point that root at a simulated machine
(`crates/asus-helper-core/src/fake.rs`) that emulates how the firmware
reacts.

To try your change by hand without root and without touching the hardware:

```sh
./target/debug/asus-helperd --simulate /tmp/asus-helper-sim --model strix-scar &
export ASUS_HELPER_SOCKET=/tmp/asus-helper-sim/asus-helper.sock
./target/debug/asus-helper status
./target/debug/asus-helper-gui --no-autohide
```

Models: `zephyrus-g16`, `strix-scar`, `zephyrus-g14`, `tuf-a15`,
`zenbook-14`.

## Where things are

```
crates/asus-helper-core   sysfs layer, discovery, validation, config, IPC types, the simulated machines
crates/asus-helperd       the daemon: state machine (daemon.rs), socket server, logind watcher
crates/asus-helper-cli    the asus-helper command and its text output
crates/asus-helper-gui    panel, regular window, tray icon
packaging/                unit, desktop entries, icon, install script, PKGBUILD
```

## Guidelines

- **Discover, do not assume.** Nothing is keyed to a model name. A feature
  exists if its kernel interface exists; ranges come from the kernel. If a
  model needs special treatment, detect the condition that makes it
  special. (The one exception so far is telling AniMe Matrix and Slash
  hardware apart, where the kernel offers nothing to go by.)
- **Hide what is absent.** A machine without a feature must not show a
  disabled control for it, and commands for it must say "not supported on
  this machine" rather than fail obscurely.
- **Validate in the daemon.** Clients are untrusted. Every value is checked
  against what the hardware reports before it is written, and requests never
  carry paths or raw sysfs values.
- **Keep the guard rails.** Changes that weaken the overheating guard for
  fan curves or the "dGPU in use" check need a very good reason.
- **Support for a new model family comes with a fixture.** Add or extend a
  simulated machine in `fake.rs` from a hardware report, and a test in
  `crates/asus-helperd/tests/models.rs` showing that the daemon starts, the
  status is right, absent features are hidden and writes are validated.
- **Protocol knowledge belongs in pure functions with tests** (see
  `aura.rs` for the lighting packets), with a note on where the knowledge
  comes from. Do not copy code from other projects unless its license is
  compatible with GPL-3.0-or-later and you say so in the pull request.
- New source files start with `// SPDX-License-Identifier: GPL-3.0-or-later`.
- Comments say why, not what. User-visible text is plain English without
  jargon where a plain word exists.

## Pull requests

Keep them focused: one change, with its tests, and a commit message that
says what changed and why. If the change affects behaviour, update
`README.md` and add a line to `CHANGELOG.md`. If you could only test against
the simulation, say so; if you tested on hardware, say which model.
