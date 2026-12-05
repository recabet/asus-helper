# asus-helper

Performance modes, fan curves, GPU switching, battery limit and keyboard
lighting for ASUS laptops on Linux: a small root daemon, a command line
client, and a panel that pops up on a key press.

> asus-helper is an independent, community project. It is **not affiliated
> with, endorsed by or supported by ASUSTeK Computer Inc.**, and it is not
> related to G-Helper, Armoury Crate or asusctl. "ASUS", "ROG", "TUF",
> "Zenbook" and "Vivobook" are trademarks of ASUSTeK Computer Inc.; they are
> used here only to say which hardware the software works with.

## What it does

- **Performance modes**: Silent, Balanced, Turbo and your own, each with
  optional CPU/GPU power limits and fan curves; automatic switching between
  AC and battery.
- **GPU modes**: Eco (dGPU off), Standard (hybrid), Ultimate (display wired
  to the dGPU) and Optimized (Eco on battery, Standard on AC).
- **Fan curves**: an 8-point curve per fan (CPU, GPU and, where there is
  one, the third "mid" fan), with a guard against curves that would let the
  machine overheat.
- **Power limits**: the CPU's sustained and boost limits (PL1/PL2 on Intel,
  SPL/sPPT/fPPT on AMD), GPU power, dynamic boost and temperature target,
  within the ranges the firmware reports.
- **GPU clocks** (NVIDIA): core and memory clock offsets and a maximum core
  clock per mode, like G-Helper's overclocking sliders.
- **Battery**: charge limit and a one-time full charge.
- **Keyboard and lighting**: backlight brightness, colour and effect, and
  which lights stay on while booting, awake, asleep and shut down.
- **Firmware switches**: panel overdrive, boot sound and similar.
- **A hardware report** (`asus-helper report`) to paste into an issue when
  something on your model does not work.

It talks to the kernel's own ASUS interfaces (`asus-wmi`, `asus-armoury`,
`platform_profile`, the `asus_custom_fan_curve` hwmon device) and, where
there is one, to the keyboard's USB lighting controller. Nothing is
hardcoded for a model: what the machine offers is discovered at run time and
anything it lacks is simply left out of the panel and the command line.

| Program           | Runs as | Purpose                                              |
|-------------------|---------|------------------------------------------------------|
| `asus-helperd`    | root    | Daemon. The only part that touches the hardware.     |
| `asus-helper`     | you     | Command line client.                                 |
| `asus-helper-gui` | you     | The panel, a regular window, and a tray icon.        |

## Supported hardware

Any ASUS laptop the kernel's `asus-wmi` driver supports gets at least the
basics. What you get depends on what the kernel exposes on your model:

| Feature | How it is detected | Typically found on |
|---------|--------------------|--------------------|
| Performance modes | `/sys/firmware/acpi/platform_profile`; on older kernels `asus-nb-wmi/throttle_thermal_policy` | ROG, TUF, Zenbook, Vivobook, ProArt |
| Fan speed | hwmon device `asus`, `fanN_input` | most models |
| Fan curves, CPU and GPU | hwmon device `asus_custom_fan_curve`, `pwm1_*` and `pwm2_*` | ROG, TUF |
| Fan curve, third fan | the same device, `pwm3_*` | larger ROG Strix and Zephyrus models |
| Power limits, Intel and AMD | `asus-armoury` firmware attributes (`ppt_pl1_spl`, `ppt_pl2_sppt`, `ppt_pl3_fppt`, `ppt_apu_sppt`, `ppt_platform_sppt`) with the ranges the firmware reports; before kernel 6.19 the `asus-nb-wmi` files with the kernel's fixed bounds | ROG, TUF |
| GPU power, dynamic boost, temperature target | `nv_tgp`, `nv_dynamic_boost`, `nv_temp_target` | models with an NVIDIA dGPU |
| GPU clock offsets and cap | NVML (`libnvidia-ml.so.1`, part of the NVIDIA driver) | models with an NVIDIA dGPU on the proprietary or open driver |
| GPU modes | `dgpu_disable` (Eco), `gpu_mux_mode` (Ultimate) and an NVIDIA display device on the PCI bus | NVIDIA hybrid models; Ultimate needs a MUX |
| Battery charge limit | `charge_control_end_threshold` of the system battery | nearly all |
| Keyboard backlight | LED device `asus::kbd_backlight` | all backlit models |
| Keyboard colour and effect | an ASUS HID device (vendor `0b05`) whose descriptor declares report `0x5d` on usage page `0xff31`; otherwise the `kbd_rgb_mode` attribute | RGB keyboards on ROG and TUF |
| Lighting zones per power state | the USB lighting controller; otherwise `kbd_rgb_state` (keyboard only) | models with a lightbar, logo or lid lights |
| Panel overdrive, boot sound, mini-LED mode, MCU power saving | the firmware attribute of the same name | varies |
| AniMe Matrix, Slash lighting | USB ID and board name | **detected only, not supported yet** |

**How well it is tested.** Development and all tests on real hardware
happened on one machine, a ROG Zephyrus G16 (GU605CR, Intel with an NVIDIA
dGPU, kernel 7.x). Every other family is covered by simulated machines built
from what the kernel drivers expose: a three-fan Strix, an all-AMD Zephyrus
G14, a TUF on the older `asus-nb-wmi` interface and a Zenbook with nothing
but a profile and a charge limit. That finds logic errors, not firmware
quirks. If something is missing or wrong on your model, run
`asus-helper report` and open a "hardware support report" issue with its
output.

Known gaps: AMD and Intel discrete GPUs are not switched (the GPU modes look
for an NVIDIA device), AniMe Matrix and Slash lighting are not driven, and
per-key lighting is not available.

## Before you use it

- **It runs a daemon as root.** The daemon accepts commands from members of
  the `wheel` group over a Unix socket and validates every value before it
  writes anything; see [SECURITY.md](SECURITY.md) for the details.
- **Do not run it next to `asusd`/`asusctl` or `supergfxd`.** They drive the
  same hardware and the two would undo each other's settings.
  `power-profiles-daemon` is fine, see [Coexistence](#coexistence).
- **Eco mode powers the dGPU off.** Doing that under a program that uses
  the GPU can hang the session. asus-helper checks who has the GPU open and
  refuses unless you force it; read [GPU modes](#gpu-modes) before forcing.
- **Fan curves can cook a laptop.** A curve that gives a fan less than 40 %
  at 85 °C is refused unless you explicitly override the guard; see
  [Fan curves](#fan-curves). The firmware's own thermal protection stays in
  effect, but do not rely on it for day-to-day cooling.
- **No warranty.** This is free software under the GPL, provided as is. You
  are changing power and cooling settings of your own machine.

## Requirements

- An ASUS laptop with the `asus-wmi` kernel driver. Power limits with real
  ranges and GPU switching need the `asus-armoury` driver (kernel 6.19 or
  newer); older kernels work with a reduced feature set.
- systemd.
- To build: a Rust toolchain (`cargo`, Rust 1.95 or newer).
- For the panel: Wayland or X11 with OpenGL (`libxkbcommon`, `wayland`,
  `libglvnd`; for X11 also `libx11`, `libxcursor`, `libxi`).
- For the GPU temperature: the NVIDIA driver's `nvidia-smi`.
- For the tray icon: a StatusNotifierItem host (Waybar, Noctalia, KDE; on
  GNOME the AppIndicator extension).

## Install

### With the install script

```sh
git clone https://github.com/recabet/asus-helper.git
cd asus-helper
./packaging/install.sh
```

This builds the release binaries as your user and then uses `sudo` to
install them to `/usr/local/bin`, install `asus-helperd.service` to
`/usr/local/lib/systemd/system`, and enable and start the daemon. An
unedited unit left in `/etc/systemd/system` by an earlier version is
removed; an edited one is kept, with a warning. `./packaging/install.sh --dry-run` prints what it
would do without doing it.

Members of the `wheel` group may control the daemon. To use another group,
add a drop-in with `sudo systemctl edit asus-helperd` (it survives upgrades):

```ini
[Service]
ExecStart=
ExecStart=/usr/local/bin/asus-helperd --group sudo
```

### From a release archive

Releases on GitHub come with an archive of binaries for x86_64, built on
Ubuntu 24.04 (they need glibc 2.39 or newer). Check it against the
`.sha256` file next to it, unpack it and run the same script, which then
installs the binaries from `bin/` instead of building them:

```sh
sha256sum -c asus-helper-0.1.0-x86_64-linux.tar.gz.sha256
tar xf asus-helper-0.1.0-x86_64-linux.tar.gz
cd asus-helper-0.1.0-x86_64-linux
./packaging/install.sh
```

### From source, by hand

```sh
cargo build --release --locked
sudo install -Dm755 -t /usr/local/bin \
    target/release/asus-helperd target/release/asus-helper target/release/asus-helper-gui
sudo install -Dm644 packaging/asus-helperd.service /usr/local/lib/systemd/system/asus-helperd.service
sudo install -Dm644 packaging/asus-helper.desktop /usr/local/share/applications/asus-helper.desktop
sudo install -Dm644 packaging/asus-helper.svg /usr/local/share/icons/hicolor/scalable/apps/asus-helper.svg
sudo systemctl daemon-reload
sudo systemctl enable --now asus-helperd
```

For another prefix, change `ExecStart=` in the unit to match.

### Arch Linux

A `PKGBUILD` is in [`packaging/aur`](packaging/aur). It builds a tagged
release, installs to `/usr` and ships the unit in
`/usr/lib/systemd/system`:

```sh
cd packaging/aur
makepkg -si
sudo systemctl enable --now asus-helperd
```

### Coming from Kestrel

Kestrel was the name of this project before it was published. The install
script replaces such an installation: it stops and removes `kestreld` and
the old binaries, copies `/etc/kestrel/config.toml` to
`/etc/asus-helper/config.toml` unless that exists already, and leaves
`/etc/kestrel` in place for you to delete. Afterwards replace `kestrel`,
`kestrel-gui` and any toggle script in your autostart and key bindings with
`asus-helper` and `asus-helper-gui`; the window class is now `asus-helper`.

### Uninstall

```sh
./packaging/install.sh --uninstall
```

removes everything except your settings in `/etc/asus-helper`. By hand:
`sudo systemctl disable --now asus-helperd`, then delete the files listed
under "From source". The firmware keeps whatever was applied last until the
next reboot; `asus-helper limits reset` and `asus-helper fan reset` before
uninstalling put limits and fans back to the firmware's defaults.

In Eco mode asus-helper also writes `/etc/modprobe.d/asus-helper-gpu.conf`,
which blacklists the NVIDIA driver while the firmware keeps the dGPU powered
off (it stays off across reboots, and the driver would otherwise fail at
boot). The uninstaller switches the dGPU back on before removing that file.

## Using it

### The panel

`asus-helper-gui` opens a small panel (400 × 680) with everything on it:

- a row of mode buttons and a row of GPU mode buttons,
- one line of live readings: temperatures, GPU power, fan speeds, battery,
- the charge limit,
- three sections that unfold: **Fans & Power** (power limit sliders, GPU
  clocks and the fan curve editor for the active mode), **Keyboard & Lighting** (backlight,
  colour and effect, and the lighting zones) and **Other** (panel overdrive,
  boot sound and whatever else the firmware has). Which ones are open is
  remembered.

The button with the three sliders in the header opens the settings:
automatic mode switching with the power source, custom modes, and whether
the panel stays open.

**It is a toggle.** Running `asus-helper-gui` while the panel is open closes
it, so a single key shows and hides it. The panel also closes on `Esc`, with
the button in its corner, and when another window gets the focus, the way a
menu does. It stays while you drag a slider or a curve point and while it is
asking you something. So that it does not vanish before you reach it on
desktops where the focus follows the pointer, closing on focus loss only
starts once the pointer has been inside the panel.

| Option | Effect |
|--------|--------|
| `--no-autohide` | Keep the panel open when it loses the focus. |
| `--show` | Open the panel if there is none; never close one (for launchers). |
| `--window` | A regular, resizable window with a title bar instead. |
| `--section fans` | Open with a section unfolded: `fans`, `keyboard`, `other`, `settings`. |
| `--tray` | Run as a tray icon. |

In the curve editor, drag the points; the vertical marker shows the current
temperature and the duty the curve gives for it. *Firmware default* reads
the firmware's own curve into the editor as a starting point.

### Tray icon

`asus-helper-gui --tray` shows a small gauge whose colour and needle follow
the active mode (blue for Silent, neutral for Balanced, red for Turbo). A
left click toggles the panel; the menu switches performance and GPU mode.
Start it with your session: on desktops that honour XDG autostart, copy
`packaging/asus-helper-tray.desktop` to `~/.config/autostart/`.

### Command line

```sh
asus-helper status                 # overview; add --json for scripts
asus-helper report                 # hardware support report, as Markdown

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
asus-helper limits set --apu 45 --platform 70     # all-AMD machines
asus-helper limits reset           # drop the mode's limits, write the defaults back

asus-helper gpu clocks get
asus-helper gpu clocks set --core 100 --mem 500  # offsets in MHz
asus-helper gpu clocks set --max-clock 1500      # cap the core clock
asus-helper gpu clocks reset --max-clock         # drop one setting; no flag drops all

asus-helper fan show
asus-helper fan set --fan cpu --curve "30:0,40:5,50:10,60:20,70:35,80:55,90:70,100:100"
asus-helper fan default --fan cpu  # print the firmware's own curve
asus-helper fan reset              # hand the fans back to the firmware

asus-helper battery limit 80
asus-helper battery full-charge    # charge to 100 % once

asus-helper kbd brightness 2
asus-helper kbd rgb --color ff4000 --mode breathe --speed slow
asus-helper kbd state --sleep off  # keyboard lights per power state
asus-helper lighting zones                       # show every zone
asus-helper lighting zones lightbar off          # a zone off in every state
asus-helper lighting zones logo --sleep on --shutdown off
asus-helper lighting zones all on

asus-helper overdrive on
asus-helper boot-sound off
```

Every subcommand has `--help`. Commands that change something print what
the daemon did; errors go to stderr with exit status 1 (2 for usage errors,
3 if the daemon cannot be reached).

### Keys

`asus-helper-gui` on a key gives you the panel; `asus-helper mode next`
cycles through the modes. Key names differ between models: run `wev` (or
`xev`), press the key and use the name it reports. On many ROG models the
Armoury/M4 key is `XF86Launch1`. The kernel already handles the fan key
(Fn+F5) itself by cycling the firmware profile; asus-helper notices that and
follows, so that key usually works without any binding.

## Desktop notes

On Wayland a program cannot place its own windows, so where the panel
appears is up to the compositor. Its app ID (window class) is `asus-helper`
and its title is `asus-helper`; the regular window from `--window` has the
same class and the title `asus-helper (window)`, so rules can tell the two
apart.

### Hyprland

For the Lua configuration (Hyprland 0.57):

```lua
-- The asus-helper panel: floating, on every workspace, in the bottom-right corner.
hl.window_rule({
    name  = "asus-helper-panel",
    match = { class = "^asus-helper$", title = "^asus-helper$" },
    float       = true,
    pin         = true,
    size        = { 400, 680 },
    -- 16 px from the right and bottom edges; raise the second number if a
    -- bar sits at the bottom of the screen.
    move        = { "monitor_w - window_w - 16", "monitor_h - window_h - 16" },
    border_size = 0,
    animation   = "popin 85%",
    -- With the hyprbars plugin, no title bar on the panel:
    -- ["hyprbars:no_bar"] = true,
})

-- Show and hide the panel with the Armoury (M4) key.
hl.bind("XF86Launch1", hl.dsp.exec_cmd("asus-helper-gui"))

-- Tray icon.
hl.on("hyprland.start", function ()
    hl.exec_cmd("asus-helper-gui --tray")
end)
```

Notes:

- With `input:follow_mouse = 1` the focus follows the pointer, so the panel
  closes when the pointer leaves it for another window. If you would rather
  close it yourself, bind the key to `asus-helper-gui --no-autohide`.
- If your configuration moves or centres new floating windows from a
  `window.open` handler, exempt the class `asus-helper` there, or the
  handler will undo the `move` above.
- The rule above is all the panel needs; without it Hyprland still floats
  the panel (it has a fixed size) and puts it in the middle of the screen.
- To use Eco mode, the compositor must not hold the dGPU open; see
  [GPU modes](#gpu-modes).

### KDE Plasma

The tray icon works out of the box. For the panel, add a window rule
(System Settings → Window Management → Window Rules) matching the window
class `asus-helper` exactly and the title `asus-helper` exactly, with
*Position* set to *Apply Initially* at the corner you like, *Keep above
other windows*, *Skip taskbar* and *Skip switcher* forced to *Yes*. Assign
the key under System Settings → Keyboard → Shortcuts → Add New → Command,
with `asus-helper-gui` as the command.

### GNOME

GNOME has no window rules: the panel opens in the middle of the screen and
otherwise behaves the same (it closes on `Esc` and on focus loss). Add the
key under Settings → Keyboard → View and Customize Shortcuts → Custom
Shortcuts with the command `asus-helper-gui`. The tray icon needs the
"AppIndicator and KStatusNotifierItem Support" extension.

### X11

On X11 the panel places itself in the bottom-right corner of the screen and
asks to be kept above other windows and out of the task bar. It assumes the
screen it opens on starts at the top-left of the desktop; with several
monitors, a rule of your window manager may do better.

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
or removed. asus-helper re-applies the active mode in all three cases, and
also when something else changes the profile (the fan key,
`power-profiles-daemon`). Values that have not changed are not written
again.

Modes without overrides leave everything to the firmware.

### Power limits

`asus-helper limits get` lists what the machine offers, with ranges. Ranges
come from the kernel and differ between AC and battery; a value is checked
against the range that applies right now before it is written, and limits
that are fixed in the current power state (GPU power on battery, for
instance) are skipped until they become adjustable again.

| Option | Attribute | Meaning |
|--------|-----------|---------|
| `--pl1` (`--spl`) | `ppt_pl1_spl` | CPU sustained limit: PL1 on Intel, SPL on AMD |
| `--pl2` (`--sppt`) | `ppt_pl2_sppt` | CPU boost limit: PL2 on Intel, sPPT on AMD |
| `--pl3` (`--fppt`) | `ppt_pl3_fppt` | CPU fast boost limit: PL3 or fPPT, where available |
| `--apu` | `ppt_apu_sppt` | APU limit on all-AMD machines |
| `--platform` | `ppt_platform_sppt` | Platform limit on all-AMD machines |
| `--tgp` | `nv_tgp` | GPU power |
| `--boost` | `nv_dynamic_boost` | Power the GPU may borrow from the CPU |
| `--temp` | `nv_temp_target` | GPU temperature target |

Anything else the kernel exposes can be set by name:
`asus-helper limits set --set NAME=VALUE`.

On some models (the GU605CR among them) the kernel only accepts CPU power
limits while a custom fan curve is enabled. If a mode has limits but no
curve of its own, asus-helper enables the firmware's default curve as a
"custom" curve for that purpose, which changes nothing about how the fans
behave. The curve stays enabled for as long as the mode with the limits is
active.

A limit stays in force until another value is written: on the GU605CR
neither a profile change nor re-applying the profile resets it. asus-helper
therefore keeps track of the limits it has written since boot (in
`/run/asus-helper/limits_written`). When a mode no longer sets one of them,
because you switched modes or ran `asus-helper limits reset`, it writes the
default the kernel reports for that limit (`default_value`). `asus-helper
limits reset` on the active mode goes one step further and also resets
limits that something else changed. Limits without a usable default, or
which are fixed in the current power state, are left alone and named in the
answer; the latter are reset as soon as they can be.

`asus-helper limits get` and `asus-helper status` show the value the kernel
reports as being in force for the active mode, marked `custom` or `default`.
Note that the kernel's default is one number per power source, not per
profile; for the CPU limits it usually equals the maximum, which means "no
extra cap".

### GPU clocks

On machines with an NVIDIA dGPU each mode can set a core clock offset, a
memory clock offset and a maximum core clock, through NVML, the driver's
own management library. The offsets shift the GPU's whole
voltage/frequency curve, as MSI Afterburner and G-Helper do; the cap locks
the core clock below a value, which makes the GPU cooler and quieter under
load at some cost in speed.

- The ranges offered are deliberately narrower than what the driver
  accepts: core −500 to +300 MHz, memory −1000 to +1500 MHz, cap 600 to
  4000 MHz. Raise an offset in small steps and test under load; an unstable
  offset crashes games or CUDA programs, not the machine, and is gone after
  a reset or a reboot.
- The memory offset is in NVML's units: the memory clock `nvidia-smi`
  reports rises by half the offset.
- The settings are applied when the mode is applied and again after the
  dGPU powers up (resume, leaving Eco). While the dGPU is asleep they are
  not applied, so as not to wake it; asus-helper checks every 15 seconds
  and applies them once it is awake.
- In Eco the dGPU is off and the settings wait until it is on again.
- Power limits still apply: an offset raises the clock at a given power,
  it does not raise the power.

### Fan curves

A curve has eight points of *temperature in °C : fan duty in percent*.
Temperatures must increase from point to point and the duty must not
decrease. Below the first point the firmware's minimum applies; above the
last point the last duty holds. `--fan` takes `cpu`, `gpu` or, on machines
with a third fan, `mid`.

asus-helper uses percent everywhere. The kernel's files use a 0-255 PWM
scale; if you have such numbers, pass `--pwm` and they are converted.

**Overheating guard.** A curve that gives the fan less than 40 % at 85 °C
is refused, for every fan. If you really want one, the command line needs
`--force` and the panel an explicit confirmation; such a curve is marked in
the configuration file (`allow_unsafe_curves`).

### GPU modes

| Mode      | What it does                                                   | Takes effect |
|-----------|----------------------------------------------------------------|--------------|
| Eco       | Powers the dGPU off (`dgpu_disable=1`).                         | At once, if nothing uses the dGPU |
| Standard  | Hybrid graphics; the dGPU sleeps until something needs it.      | At once |
| Ultimate  | Switches the display MUX so the panel is driven by the dGPU.    | After a reboot |
| Optimized | Eco on battery, Standard on AC.                                 | On every power source change |

Only the modes the machine can do are offered. Until you pick one,
asus-helper leaves the GPU alone.

**Eco and programs using the dGPU.** Cutting power to a GPU that is in use
can hang the session, so asus-helper first checks which processes have the
NVIDIA device files (or the dGPU's DRM nodes) open. If there are any, the
switch is refused and they are listed; `--force` (or *Switch anyway* in the
panel) overrides this at your own risk. Your choice is remembered either
way and applied when the daemon starts at the next boot, before anyone has
logged in. In Optimized mode a busy dGPU simply stays on until it is free at
the next power source change.

On a typical Wayland session the compositor itself keeps the dGPU open,
which means Eco can never be entered from inside the session. To make Eco
usable, keep the compositor on the integrated GPU only. For Hyprland that is
the `AQ_DRM_DEVICES` environment variable (see "Multi-GPU" in the Hyprland
wiki), set to the integrated GPU's card only. External displays that are
wired to the dGPU will not work in that setup.

Before powering the dGPU off, asus-helper removes it from the PCI bus so
that no driver is left talking to a device without power; switching back
rescans the bus.

**Ultimate.** Changing the MUX needs a reboot; until then the status shows
"reboot required" and the mode that is really in effect. Changing your mind
before rebooting cancels it. Going from Ultimate to Eco takes a reboot too,
because the dGPU cannot be powered off while it drives the display;
asus-helper finishes the switch on the next boot.

**GPU temperature.** It is read with `nvidia-smi`, only while the dGPU is
already awake (the query would otherwise wake it up), only while a client is
showing sensors, and in short bursts so that asus-helper's own polling does
not keep an idle GPU from going back to sleep. While the dGPU sleeps the
display shows "asleep".

### Battery

`asus-helper battery limit 80` stops charging at 80 % (20-100). The limit is
stored and re-applied at boot and after resume. `asus-helper battery
full-charge` lifts it once; the limit returns when the charger is unplugged
or the daemon restarts.

### Keyboard

Brightness is the usual 0-3 and goes through the kernel's LED class. The
colour and effect (`static`, `breathe`, `cycle`, `strobe`; speed `slow`,
`normal`, `fast`) take one of two routes:

- **USB lighting controller.** On recent models (the GU605CR among them)
  the LEDs belong to the keyboard's own USB controller. The daemon looks
  through `/sys/class/hidraw` for an ASUS device (vendor `0b05`) whose
  report descriptor declares report `0x5d` on usage page `0xff31`, and talks
  to it through its `/dev/hidraw*` node. Neither the node number nor the
  product ID is assumed. This route is used whenever such a device exists.
- **WMI.** Otherwise the effect is written to the kernel's `kbd_rgb_mode`
  attribute. `--save` additionally stores it in the keyboard's own memory;
  the USB route always sends the controller's set and apply reports, so the
  flag changes nothing there.

`asus-helper status` tells which route is in use. The effect is sent again
when the daemon starts and after resume, since the keyboard cannot be asked
what it is showing.

### Lighting zones

Besides the keyboard, a laptop may have a logo, a lightbar, lights on the
lid and a glow at the rear. For each of these zones asus-helper can say
whether it is lit in four power states: while booting, awake, asleep and
shut down.

```sh
asus-helper lighting zones lightbar off              # never lit
asus-helper lighting zones lightbar --awake on --sleep off
asus-helper lighting zones all --shutdown off
asus-helper kbd state --sleep on                     # the keyboard zone
```

With a USB lighting controller all five zones are sent in one report;
without one, only the keyboard can be switched, through the kernel's
`kbd_rgb_state` attribute. The controller cannot be asked which zones a
model really has, so all of them are offered: a zone your machine lacks
simply ignores its switches. The settings are sent again when the daemon
starts and after resume. A light that keeps ignoring its zone is probably
not part of this scheme at all: AniMe Matrix displays and the Slash bar on
recent Zephyrus lids are separate devices, which asus-helper recognises but
does not drive yet.

### Coexistence

- **power-profiles-daemon**, the kernel's fan key handling and anything else
  that writes `platform_profile`: supported. asus-helper sees the new
  profile, switches to the matching built-in mode and re-applies its
  overrides. Set `follow_external_profile = false` under `[settings]` to
  turn this off.
- **asusctl / supergfxctl**: not supported side by side.
- Brightness keys and other tools changing the keyboard backlight or charge
  limit are noticed and shown; asus-helper does not fight over them.

## Configuration

The daemon keeps its state in `/etc/asus-helper/config.toml` and rewrites
the file whenever you change something. You can edit it by hand while the
daemon is stopped (`sudo systemctl stop asus-helperd`). Values are validated
again when it starts: anything invalid is reported in the journal and left
out, and a file that cannot be parsed at all is kept as
`config.toml.invalid` while the daemon starts with defaults.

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

[keyboard.zones.lightbar]        # one table per zone: keyboard, logo,
boot = true                      # lightbar, lid, rear_glow
awake = true
sleep = false
shutdown = false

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
forms are accepted. A third fan's curve is `mid_curve`.)

The panel keeps one thing of its own, the sections that were open, in
`~/.local/state/asus-helper/panel`.

## Scripting

`asus-helper status --json` prints the complete state. `asus-helper watch`
prints one JSON object per line whenever something changes (`--sensors`
adds a reading every second), which is convenient for status bars:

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
./target/debug/asus-helper-gui --no-autohide
```

`--simulate` needs no root. It creates a fake `/sys` tree in the given
directory with an emulation of the firmware's behaviour (profile changes
switching fan curves off, limit ranges, the keyboard's lighting controller,
the PCI bus and so on), and never touches the real one. `--model` picks the
machine: `zephyrus-g16` (the default), `strix-scar` (three fans),
`zephyrus-g14` (all AMD, AniMe Matrix), `tuf-a15` (the older kernel
interfaces) or `zenbook-14` (a profile and a charge limit, nothing else).

## Troubleshooting

- **"cannot reach the asus-helper daemon"**: `systemctl status
  asus-helperd`; check that you are in the `wheel` group (`id`), and log in
  again after being added.
- **Logs**: `journalctl -u asus-helperd -b`. For more detail, add
  `Environment=ASUS_HELPER_LOG=debug` to the unit (`systemctl edit
  asus-helperd`).
- **Something is missing on my model**: `asus-helper report` shows what the
  kernel exposes and what asus-helper makes of it. A feature whose kernel
  interface is absent cannot be offered; a newer kernel often helps. If the
  interface is there and asus-helper does not use it, please open a
  hardware support report.
- **Power limits are refused (`EBUSY`)**: the kernel wants a fan curve to be
  active first; asus-helper normally handles this itself. If the detection
  is wrong for your model, set `ppt_needs_fan_curve` under `[settings]`.
- **Eco is refused**: see [GPU modes](#gpu-modes). `asus-helper gpu get`
  lists the programs in the way.
- **The panel closes as soon as I move the mouse, or will not close**: see
  [The panel](#the-panel) and the notes for your desktop. `--no-autohide`
  turns closing on focus loss off; `Esc` and a second `asus-helper-gui`
  always close it.
- **The panel opens in the wrong place**: on Wayland that is decided by the
  compositor; see [Desktop notes](#desktop-notes).
- **No tray icon**: the desktop needs a StatusNotifierItem host. The panel
  and the command line work without it.
- **The keyboard colour does not change**: `asus-helper status` shows
  whether the lighting goes over USB or WMI, and the journal names the
  device at startup ("keyboard lighting: ..."). Check that the backlight is
  not off (`asus-helper kbd brightness 3`). A controller that refuses the
  reports it is sent is switched to the other report type automatically,
  with a line in the journal. One that accepts them and still ignores the
  effect cannot be told apart from a working one, so try the other report
  type by hand: stop the daemon, put `aura_transport = "output"` under
  `[keyboard]` in `/etc/asus-helper/config.toml`, and start it again.
- **A light ignores its zone**: see [Lighting zones](#lighting-zones).

## Contributing

Bug reports, hardware reports and patches are welcome; see
[CONTRIBUTING.md](CONTRIBUTING.md) and the [code of
conduct](CODE_OF_CONDUCT.md). Security problems: [SECURITY.md](SECURITY.md).

```
crates/asus-helper-core   hardware access behind a virtual /sys root, configuration, protocol types
crates/asus-helperd       the daemon (state machine, socket server, logind watcher)
crates/asus-helper-cli    the `asus-helper` command
crates/asus-helper-gui    panel, window and tray
packaging/                systemd unit, desktop entries, icon, install script, PKGBUILD
```

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace           # everything runs against a simulated machine
```

No test touches the real `/sys`. The simulated machines live in
`crates/asus-helper-core/src/fake.rs`; set `ASUS_HELPER_SYSFS_ROOT` to point
any of the programs' hardware layer at another directory tree.

## License

asus-helper is free software: you can redistribute it and/or modify it under
the terms of the GNU General Public License as published by the Free
Software Foundation, either version 3 of the License, or (at your option)
any later version. It is distributed in the hope that it will be useful, but
WITHOUT ANY WARRANTY; see [LICENSE](LICENSE) for the full text.
