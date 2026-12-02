# asus-helper

Performance, fan, GPU and battery control for ASUS ROG laptops on Linux.

asus-helper talks to the kernel's own ASUS interfaces (`asus-armoury`,
`platform_profile`, the `asus_custom_fan_curve` hwmon device), and to the
keyboard's USB lighting controller where there is one, and gives you:

- **Performance modes**: Silent, Balanced, Turbo and your own, each with
  optional CPU/GPU power limits and fan curves; automatic switching between
  AC and battery.
- **GPU modes**: Eco (dGPU off), Standard (hybrid), Ultimate (display wired
  to the dGPU) and Optimized (Eco on battery, Standard on AC).
- **Fan curves**: an 8-point curve per fan, with a guard against curves that
  would let the machine overheat.
- **Battery**: charge limit and a one-time full charge.
- **Keyboard**: backlight brightness and RGB effect.
- **Panel overdrive** and other firmware switches.

It consists of three programs:

| Program       | Runs as | Purpose                                                    |
|---------------|---------|------------------------------------------------------------|
| `asus-helperd`    | root    | Daemon. The only part that touches the hardware.           |
| `asus-helper`     | you     | Command line client.                                       |
| `asus-helper-gui` | you     | Control panel window, and a tray icon with `--tray`.       |

## Status

Version 0.1. asus-helper was developed for a ROG Zephyrus G16 (GU605CR) on kernel
7.x. Nothing is hardcoded for that model: attributes, ranges, fans and the GPU
are discovered at run time, and anything the machine does not offer is simply
left out. The automated tests run against a *simulated* machine that mimics
the kernel's behaviour, so expect rough edges on real hardware, especially
with GPU mode switching, and please read the GPU section before using Eco.

## Requirements

- An ASUS laptop supported by the kernel's `asus-wmi` driver. The
  `asus-armoury` driver (kernel 6.19 or newer) is needed for power limits and
  GPU switching; older kernels work with a reduced feature set through the
  legacy `asus-nb-wmi` attributes.
- systemd, and a Rust toolchain to build (`cargo`, Rust 1.95 or newer).
- For the GPU temperature: the NVIDIA driver's `nvidia-smi`.
- For the tray icon: a StatusNotifierItem host (Waybar, Noctalia, KDE, ...).

Do not run asus-helper together with `asusd`/`asusctl` or `supergfxd`: they drive
the same hardware and the two would undo each other's settings.
`power-profiles-daemon` is fine, see [Coexistence](#coexistence).

## Install

```sh
./packaging/install.sh
```

This builds the release binaries as your user and then uses `sudo` to install
them to `/usr/local/bin`, install `asus-helperd.service`, and enable and start
the daemon. Members of the `wheel` group may control the daemon.

To remove everything except your settings in `/etc/asus-helper`:

```sh
./packaging/install.sh --uninstall
```

### Tray icon at login

Start `asus-helper-gui --tray` with your session. With Hyprland's Lua
configuration:

```lua
hl.on("hyprland.start", function ()
    hl.exec_cmd("asus-helper-gui --tray")
end)
```

On desktops that honour XDG autostart, copy
`packaging/asus-helper-tray.desktop` to `~/.config/autostart/` instead.

A left click on the icon opens the window (and closes it again); the menu
switches performance and GPU mode. The icon is a small gauge whose colour and
needle follow the active mode.

### A key for switching modes

`asus-helper mode next` cycles through the modes, which makes it a good target
for the ROG/Armoury key or the fan key. With Hyprland:

```lua
hl.bind("XF86Launch4", hl.dsp.exec_cmd("asus-helper mode next"))
```

Key names differ between models: run `wev`, press the key and use the `sym`
it reports. Note that the kernel already handles the fan key (Fn+F5) itself by
cycling the firmware profile; asus-helper notices that and follows, so on most
models that key works without any binding.

## Using it

### Command line

```sh
asus-helper status                 # overview; add --json for scripts
asus-helper mode set turbo         # silent | balanced | turbo | <custom mode>
asus-helper mode next
asus-helper mode list
asus-helper mode add Travel --base silent
asus-helper mode auto on --ac Turbo --battery Silent

asus-helper gpu get
asus-helper gpu set eco            # eco | standard | ultimate | optimized

asus-helper limits get
asus-helper limits set --pl1 45 --pl2 60          # CPU sustained / boost, W
asus-helper limits set --tgp 90 --boost 15 --temp 80 --mode Turbo
asus-helper limits reset           # drop the mode's limits, write the defaults back

asus-helper fan show
asus-helper fan set --fan cpu --curve "30:0,40:5,50:10,60:20,70:35,80:55,90:70,100:100"
asus-helper fan default --fan cpu  # print the firmware's own curve
asus-helper fan reset              # hand the fans back to the firmware

asus-helper battery limit 80
asus-helper battery full-charge    # charge to 100 % once
asus-helper kbd brightness 2
asus-helper kbd rgb --color ff4000 --mode breathe --speed slow
asus-helper overdrive on
```

Every subcommand has `--help`. Commands that change something print what the
daemon did; errors go to stderr with exit status 1 (2 for usage errors, 3 if
the daemon cannot be reached).

### Window

`asus-helper-gui` (also in the application launcher as *asus-helper*) has two pages:

- **Overview**: live temperatures and fan speeds, performance mode, GPU mode,
  battery charge limit, keyboard and firmware switches.
- **Fans & power**: power limit sliders (with the ranges the kernel reports
  for the current power source) and a fan curve editor for the active mode.
  Drag the points; the vertical marker shows the current temperature and the
  duty the curve gives for it. *Load firmware default* reads the firmware's
  own curve into the editor as a starting point.

`asus-helper-gui --tab tuning` opens the second page directly.

## How it behaves

### Modes

A mode is a firmware profile (`quiet`, `balanced` or `performance`) plus
optional overrides. Applying a mode always happens in the same order:

1. put power limits the mode does not set, but which asus-helper changed
   earlier, back to their defaults,
2. set the firmware profile,
3. wait a moment for the firmware to settle, then enable the custom fan
   curves,
4. write the mode's power limits.

Every profile change switches custom fan curves off, and the firmware may
drop overrides after resume from suspend and when the charger is plugged in
or removed. asus-helper re-applies the active mode in all three cases, and also
when something else changes the profile (the fan key,
`power-profiles-daemon`). Values that have not changed are not written
again.

Modes without overrides leave everything to the firmware.

### Power limits

`asus-helper limits get` lists what the machine offers, with ranges. Ranges come
from the kernel and differ between AC and battery; a value is checked against
the range that applies right now before it is written, and limits that are
fixed in the current power state (GPU power on battery, for instance) are
skipped until they become adjustable again.

Short names: `--pl1` is `ppt_pl1_spl`, `--pl2` is `ppt_pl2_sppt`, `--pl3` is
`ppt_pl3_fppt`, `--tgp` is `nv_tgp`, `--boost` is `nv_dynamic_boost` and
`--temp` is `nv_temp_target`. Anything else the kernel exposes can be set by
name: `asus-helper limits set --set ppt_platform_sppt=70`.

On some models (the GU605CR among them) the kernel only accepts CPU power
limits while a custom fan curve is enabled. If a mode has limits but no
curve of its own, asus-helper enables the firmware's default curve as a "custom"
curve for that purpose, which changes nothing about how the fans behave. The
curve stays enabled for as long as the mode with the limits is active.

A limit stays in force until another value is written: on the GU605CR
neither a profile change nor re-applying the profile resets it. asus-helper
therefore keeps track of the limits it has written since boot (in
`/run/asus-helper/limits_written`). When a mode no longer sets one of them,
because you switched modes or ran `asus-helper limits reset`, it writes the
default the kernel reports for that limit (`default_value`). `asus-helper limits
reset` on the active mode goes one step further and also resets limits that
something else changed. Limits without a usable default, or which are fixed
in the current power state, are left alone and named in the answer; the
latter are reset as soon as they can be.

`asus-helper limits get` and `asus-helper status` show the value the kernel reports
as being in force for the active mode, marked `custom` or `default`. Note
that the kernel's default is one number per power source, not per profile;
for the CPU limits it usually equals the maximum, which means "no extra
cap".

### Fan curves

A curve has eight points of *temperature in °C : fan duty in percent*.
Temperatures must increase from point to point and the duty must not
decrease. Below the first point the firmware's minimum applies; above the
last point the last duty holds.

asus-helper uses percent everywhere. The kernel's files use a 0-255 PWM scale; if
you have such numbers, pass `--pwm` and they are converted.

**Overheating guard.** A curve that gives the fan less than 40 % at 85 °C is
refused. If you really want one, the command line needs `--force` and the
window an explicit confirmation; such a curve is marked in the configuration
file (`allow_unsafe_curves`). The firmware's own thermal protection stays in
effect regardless, but do not rely on it for day-to-day cooling.

### GPU modes

| Mode      | What it does                                                   | Takes effect |
|-----------|----------------------------------------------------------------|--------------|
| Eco       | Powers the dGPU off (`dgpu_disable=1`).                         | At once, if nothing uses the dGPU |
| Standard  | Hybrid graphics; the dGPU sleeps until something needs it.      | At once |
| Ultimate  | Switches the display MUX so the panel is driven by the dGPU.    | After a reboot |
| Optimized | Eco on battery, Standard on AC.                                 | On every power source change |

Until you pick a mode, asus-helper leaves the GPU alone.

**Eco and programs using the dGPU.** Cutting power to a GPU that is in use
can hang the session, so asus-helper first checks which processes have the
NVIDIA device files (or the dGPU's DRM nodes) open. If there are any, the
switch is refused and they are listed; `--force` (or *Switch anyway* in the
window) overrides this at your own risk. Your choice is remembered either
way and applied when the daemon starts at the next boot, before anyone has
logged in. In Optimized mode a busy dGPU simply stays on until it is free at
the next power source change.

On a typical Wayland session the compositor itself keeps the dGPU open, which
means Eco can never be entered from inside the session. To make Eco usable,
keep the compositor on the integrated GPU only. For Hyprland that is the
`AQ_DRM_DEVICES` environment variable (see "Multi-GPU" in the Hyprland
wiki), set to the integrated GPU's card only. External displays that are
wired to the dGPU will not work in that setup.

Before powering the dGPU off, asus-helper removes it from the PCI bus so that no
driver is left talking to a device without power; switching back rescans the
bus.

**Ultimate.** Changing the MUX needs a reboot; until then the status shows
"reboot required" and the mode that is really in effect. Changing your mind
before rebooting cancels it. Going from Ultimate to Eco takes a reboot too,
because the dGPU cannot be powered off while it drives the display; asus-helper
finishes the switch on the next boot.

**GPU temperature.** It is read with `nvidia-smi`, only while the dGPU is
already awake (the query would otherwise wake it up), only while a client is
showing sensors, and in short bursts so that asus-helper's own polling does not
keep an idle GPU from going back to sleep. While the dGPU sleeps the display
shows "asleep".

### Battery

`asus-helper battery limit 80` stops charging at 80 % (20-100). The limit is
stored and re-applied at boot and after resume. `asus-helper battery
full-charge` lifts it once; the limit returns when the charger is unplugged
or the daemon restarts.

### Keyboard

Brightness is the usual 0-3 and goes through the kernel's LED class. The
RGB effect (`static`, `breathe`, `cycle`, `strobe`; speed `slow`, `normal`,
`fast`) takes one of two routes:

- **USB lighting controller.** On recent models (the GU605CR among them)
  the LEDs belong to the keyboard's own USB controller. The daemon looks
  through `/sys/class/hidraw` for an ASUS device (vendor `0b05`) whose
  report descriptor declares report `0x5d` on usage page `0xff31`, and talks
  to it through its `/dev/hidraw*` node with the Aura protocol. Neither the
  node number nor the product ID is assumed. This route is used whenever
  such a device exists.
- **WMI.** Otherwise the effect is written to the kernel's `kbd_rgb_mode`
  attribute. `--save` additionally stores it in the keyboard's own memory;
  the USB route always sends the controller's set and apply reports, so the
  flag changes nothing there.

`asus-helper status` tells which route is in use. The effect is sent again when
the daemon starts and after resume, since the keyboard cannot be asked what
it is showing. `asus-helper kbd state` chooses whether the lighting is on during
boot, while awake, while asleep and when shut down (WMI only).

### Coexistence

- **power-profiles-daemon**, the kernel's fan key handling and anything else
  that writes `platform_profile`: supported. asus-helper sees the new profile,
  switches to the matching built-in mode and re-applies its overrides. Set
  `follow_external_profile = false` under `[settings]` to turn this off.
- **asusctl / supergfxctl**: not supported side by side.
- Brightness keys and other tools changing the keyboard backlight or charge
  limit are noticed and shown; asus-helper does not fight over them.

## Configuration

The daemon keeps its state in `/etc/asus-helper/config.toml` and rewrites the
file whenever you change something. You can edit it by hand while the daemon
is stopped (`sudo systemctl stop asus-helperd`). Values are validated again when
it starts: anything invalid is reported in the journal and left out, and a
file that cannot be parsed at all is kept as `config.toml.invalid` while the
daemon starts with defaults.

```toml
active_mode = "Turbo"
gpu_mode = "optimized"
battery_limit = 80

[auto_mode]
enabled = true
on_ac = "Turbo"
on_battery = "Silent"

[keyboard]
# aura_transport = "output"      # how reports reach a USB lighting
#                                # controller: "feature" (default) or "output"

[keyboard.rgb]
mode = "static"
color = "#ff4000"
speed = "normal"

[settings]
settle_ms = 300                  # pause after a profile change, 100-2000
follow_external_profile = true
# ppt_needs_fan_curve = true     # override the automatic detection

[[mode]]
name = "Silent"
base = "quiet"

[[mode]]
name = "Balanced"
base = "balanced"

[[mode]]
name = "Turbo"
base = "performance"
cpu_curve = "30:0,45:8,55:18,62:30,70:45,78:62,86:80,95:100"

[mode.limits]
ppt_pl1_spl = 70
ppt_pl2_sppt = 95
nv_tgp = 100
```

(The daemon writes curves as lists of `[temperature, percent]` pairs; both
forms are accepted.)

## Scripting

`asus-helper status --json` prints the complete state. `asus-helper watch` prints one
JSON object per line whenever something changes (`--sensors` adds a reading
every second), which is convenient for status bars:

```sh
asus-helper watch | jq --unbuffered -r 'select(.type == "status") | .status.mode.active'
```

The daemon's protocol is plain newline-delimited JSON on
`/run/asus-helper/asus-helper.sock`:

```sh
printf '{"id":1,"cmd":"set_mode","name":"Turbo"}\n' | socat - UNIX-CONNECT:/run/asus-helper/asus-helper.sock
```

Requests are defined in `crates/asus-helper-core/src/ipc.rs`.

## Trying it without touching the hardware

```sh
cargo build
./target/debug/asus-helperd --simulate /tmp/asus-helper-sim &
export ASUS_HELPER_SOCKET=/tmp/asus-helper-sim/asus-helper.sock
./target/debug/asus-helper status
./target/debug/asus-helper-gui
```

`--simulate` needs no root. It creates a fake `/sys` tree in the given
directory, modelled on the GU605CR, with an emulation of the firmware's
behaviour (profile changes switching fan curves off, limit ranges, the
keyboard's lighting controller, the PCI bus and so on),
and never touches the real one.

## Troubleshooting

- **"cannot reach the asus-helper daemon"**: `systemctl status asus-helperd`; check
  that you are in the `wheel` group (`id`), and log in again after being
  added.
- **Logs**: `journalctl -u asus-helperd -b`. For more detail, add
  `Environment=ASUS_HELPER_LOG=debug` to the unit (`systemctl edit asus-helperd`).
- **Power limits are refused (`EBUSY`)**: the kernel wants a fan curve to be
  active first; asus-helper normally handles this itself. If the detection is
  wrong for your model, set `ppt_needs_fan_curve` under `[settings]`.
- **Eco is refused**: see [GPU modes](#gpu-modes). `asus-helper gpu get` lists
  the programs in the way.
- **The keyboard colour does not change**: `asus-helper status` shows whether
  the lighting goes over USB or WMI, and the journal names the device at
  startup ("keyboard lighting: ..."). Check that the backlight is not off
  (`asus-helper kbd brightness 3`). A controller that refuses the reports it is
  sent is switched to the other report type automatically, with a line in
  the journal. One that accepts them and still ignores the effect cannot be
  told apart from a working one, so try the other report type by hand: stop
  the daemon, put `aura_transport = "output"` under `[keyboard]` in
  `/etc/asus-helper/config.toml`, and start it again.

## Development

```
crates/asus-helper-core   hardware access behind a virtual /sys root, configuration, protocol types
crates/asus-helperd       the daemon (state machine, socket server, logind watcher)
crates/asus-helper-cli    the `asus-helper` command
crates/asus-helper-gui    window and tray
packaging/            systemd unit, desktop entries, icon, install script
```

```sh
cargo test                       # everything runs against a simulated machine
cargo clippy --all-targets -- -D warnings
```

No test touches the real `/sys`. The simulated machine lives in
`crates/asus-helper-core/src/fake.rs`; set `ASUS_HELPER_SYSFS_ROOT` to point any of
the programs' hardware layer at another directory tree.
