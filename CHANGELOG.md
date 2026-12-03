# Changelog

All notable changes to asus-helper are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project
uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.0] - unreleased

The first public version. Before publication the project was called
Kestrel; `packaging/install.sh` replaces such an installation.

### Added

- `asus-helperd`, a root daemon that owns every hardware write and is
  controlled over a Unix socket by members of the `wheel` group.
- Performance modes on top of the firmware profiles (Silent, Balanced,
  Turbo and custom ones) with per-mode power limits and fan curves, and
  automatic switching between AC and battery.
- Power limits for Intel and AMD machines within the ranges the firmware
  reports, written in the order the firmware needs and returned to their
  defaults when a mode no longer sets them.
- GPU clocks on NVIDIA machines: per-mode core and memory clock offsets
  and a maximum core clock, applied through NVML (`asus-helper gpu clocks`
  and the Fans & Power section of the panel).
- Fan curves for the CPU, GPU and third ("mid") fan, with a guard against
  curves that would let the machine overheat.
- GPU modes: Eco, Standard, Ultimate and Optimized, with a check for
  programs that still use the dGPU before it is powered off.
- Battery charge limit and one-time full charge.
- Keyboard backlight, colour and effect, over the keyboard's USB lighting
  controller where there is one and over WMI otherwise.
- Lighting zones: which of keyboard, logo, lightbar, lid and rear glow are
  lit while booting, awake, asleep and shut down (`asus-helper lighting
  zones`).
- Firmware switches such as panel overdrive and boot sound.
- `asus-helper`, the command line client, with JSON output and a `watch`
  stream for status bars.
- `asus-helper report`, a read-only hardware support report in Markdown
  without serial numbers.
- `asus-helper-gui`: a small overlay panel that toggles on a key, a regular
  window (`--window`) and a tray icon (`--tray`).
- Support for older kernels through the `asus-nb-wmi` attributes and
  `throttle_thermal_policy`.
- Detection of AniMe Matrix and Slash lighting (reported, not driven).
- A simulation mode (`asus-helperd --simulate DIR --model MODEL`) with five
  model families, used by the test suite.
- Install script, systemd unit, desktop entries and an Arch `PKGBUILD`.

[0.1.0]: https://github.com/recabet/asus-helper/releases/tag/v0.1.0
