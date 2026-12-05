// SPDX-License-Identifier: GPL-3.0-or-later

//! `asus-helper`: command line client for the asus-helper daemon.
//!
//! Every command is a thin wrapper around one daemon request; validation of
//! hardware values happens in the daemon, which knows the real ranges.

mod render;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

use asus_helper_core::attrs::{BOOT_SOUND, PANEL_OVERDRIVE};
use asus_helper_core::fan::{Fan, FanCurve};
use asus_helper_core::gpu::GpuMode;
use asus_helper_core::gpu_clocks::{ClockField, GpuClocks};
use asus_helper_core::ipc::{self, Client, ClientError, Request, Response, ServerMsg, Status};
use asus_helper_core::keyboard::{Color, KbdRgb, LightZone, PowerStates, RgbMode, RgbSpeed};
use asus_helper_core::profile::Profile;
use asus_helper_core::{report, SysFs};
use clap::{Args, Parser, Subcommand, ValueEnum};

/// Exit status when the daemon refused or failed a request.
const EXIT_FAILED: u8 = 1;
/// Exit status when the daemon could not be reached.
const EXIT_UNREACHABLE: u8 = 3;

#[derive(Parser)]
#[command(
    name = "asus-helper",
    version,
    about = "Performance, fan, GPU and battery control for ASUS ROG laptops",
    after_help = "All commands talk to the asus-helperd service. Fan duty is given in percent \
                  (0-100) unless --pwm is used."
)]
struct Cli {
    /// Daemon socket [default: $ASUS_HELPER_SOCKET or /run/asus-helper/asus-helper.sock]
    #[arg(long, global = true, value_name = "PATH")]
    socket: Option<PathBuf>,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Show mode, GPU, sensors, limits and battery
    Status {
        /// Machine-readable output
        #[arg(long)]
        json: bool,
    },
    /// Performance modes (Silent, Balanced, Turbo and custom ones)
    #[command(subcommand)]
    Mode(ModeCmd),
    /// GPU mode: eco, standard, ultimate or optimized
    #[command(subcommand)]
    Gpu(GpuCmd),
    /// Power limits (PL1/PL2, GPU power, temperature target)
    #[command(subcommand)]
    Limits(LimitsCmd),
    /// Fan curves
    #[command(subcommand)]
    Fan(FanCmd),
    /// Battery charge limit
    #[command(subcommand)]
    Battery(BatteryCmd),
    /// Keyboard backlight
    #[command(subcommand)]
    Kbd(KbdCmd),
    /// Lighting zones (keyboard, logo, lightbar, lid, rear glow)
    #[command(subcommand)]
    Lighting(LightingCmd),
    /// Panel overdrive
    Overdrive { state: OnOff },
    /// POST boot sound
    BootSound { state: OnOff },
    /// Print a hardware support report as Markdown, ready for an issue
    ///
    /// Reads what the kernel exposes on this machine (model, firmware
    /// attributes and their ranges, fans, battery, keyboard, GPUs, ASUS HID
    /// devices). Nothing is written, the daemon is not needed, and no serial
    /// numbers, UUIDs or MAC addresses are included.
    Report,
    /// Print status changes (and optionally sensor readings) as JSON lines
    Watch {
        /// Include periodic sensor readings
        #[arg(long)]
        sensors: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum OnOff {
    On,
    Off,
}

impl OnOff {
    fn enabled(self) -> bool {
        matches!(self, OnOff::On)
    }
}

#[derive(Subcommand)]
enum ModeCmd {
    /// Print the active mode
    Get,
    /// List all modes
    List,
    /// Switch to a mode
    Set { name: String },
    /// Switch to the next mode (bind this to a key)
    Next,
    /// Create a custom mode, or change the base profile of an existing one
    Add {
        name: String,
        /// Firmware profile the mode builds on: silent, balanced or turbo
        #[arg(long, default_value = "balanced")]
        base: Profile,
        /// Start with the limits and fan curves of another mode
        #[arg(long, value_name = "MODE")]
        copy_from: Option<String>,
    },
    /// Delete a custom mode
    Remove { name: String },
    /// Switch modes automatically with the power source
    Auto {
        state: OnOff,
        /// Mode to use on AC power
        #[arg(long, value_name = "MODE")]
        ac: Option<String>,
        /// Mode to use on battery
        #[arg(long, value_name = "MODE")]
        battery: Option<String>,
    },
}

#[derive(Subcommand)]
enum GpuCmd {
    /// Show the GPU mode and dGPU state
    Get,
    /// Switch GPU mode
    Set {
        /// eco, standard, ultimate or optimized
        mode: GpuMode,
        /// Power the dGPU off even if processes are still using it
        #[arg(long)]
        force: bool,
    },
    /// NVIDIA clock offsets and core clock cap (per mode)
    #[command(subcommand)]
    Clocks(ClocksCmd),
}

#[derive(Subcommand)]
enum ClocksCmd {
    /// Show the clock settings of a mode and what is in force
    Get {
        #[command(flatten)]
        target: ModeArg,
    },
    /// Set clock settings for a mode (only the values given change; 0 removes an offset)
    Set {
        /// Core clock offset in MHz (-500..+300)
        #[arg(long, value_name = "MHZ", allow_hyphen_values = true)]
        core: Option<i32>,
        /// Memory clock offset in MHz, NVML units: the reported memory clock rises by half of it (-1000..+1500)
        #[arg(long, value_name = "MHZ", allow_hyphen_values = true)]
        mem: Option<i32>,
        /// Highest core clock in MHz (a cap, for quieter or cooler running)
        #[arg(long, value_name = "MHZ")]
        max_clock: Option<u32>,
        #[command(flatten)]
        target: ModeArg,
    },
    /// Return clock settings to the driver defaults (all of them if none is named)
    Reset {
        #[arg(long)]
        core: bool,
        #[arg(long)]
        mem: bool,
        #[arg(long)]
        max_clock: bool,
        #[command(flatten)]
        target: ModeArg,
    },
}

#[derive(Args)]
struct ModeArg {
    /// Mode to change instead of the active one
    #[arg(long, value_name = "MODE")]
    mode: Option<String>,
}

#[derive(Subcommand)]
enum LimitsCmd {
    /// Show limits with their allowed ranges
    Get {
        #[command(flatten)]
        target: ModeArg,
    },
    /// Set custom limits for a mode
    Set {
        /// CPU sustained power limit in W (ppt_pl1_spl; PL1 on Intel, SPL on AMD)
        #[arg(long, visible_alias = "spl", value_name = "W")]
        pl1: Option<i64>,
        /// CPU short-term power limit in W (ppt_pl2_sppt; PL2 on Intel, sPPT on AMD)
        #[arg(long, visible_alias = "sppt", value_name = "W")]
        pl2: Option<i64>,
        /// CPU fast boost limit in W (ppt_pl3_fppt; PL3 or fPPT), where available
        #[arg(long, visible_alias = "fppt", value_name = "W")]
        pl3: Option<i64>,
        /// APU limit in W (ppt_apu_sppt), on all-AMD machines
        #[arg(long, value_name = "W")]
        apu: Option<i64>,
        /// Platform limit in W (ppt_platform_sppt), on all-AMD machines
        #[arg(long, value_name = "W")]
        platform: Option<i64>,
        /// GPU base power in W (nv_tgp)
        #[arg(long, value_name = "W")]
        tgp: Option<i64>,
        /// GPU dynamic boost in W (nv_dynamic_boost)
        #[arg(long, value_name = "W")]
        boost: Option<i64>,
        /// GPU temperature target in °C (nv_temp_target)
        #[arg(long, value_name = "C")]
        temp: Option<i64>,
        /// Any other limit by attribute name, e.g. --set nv_tgp=90
        #[arg(long = "set", value_name = "NAME=VALUE", value_parser = parse_assignment)]
        other: Vec<(String, i64)>,
        #[command(flatten)]
        target: ModeArg,
    },
    /// Remove custom limits and write the defaults back (all limits if none are named)
    Reset {
        /// pl1, pl2, pl3, apu, platform, tgp, boost, temp or attribute names
        names: Vec<String>,
        #[command(flatten)]
        target: ModeArg,
    },
}

#[derive(Subcommand)]
enum FanCmd {
    /// Show fan speeds and curves
    Show {
        #[command(flatten)]
        target: ModeArg,
    },
    /// Set a custom 8-point curve
    Set {
        /// cpu, gpu or mid
        #[arg(long)]
        fan: Fan,
        /// Eight "temp:duty" points, e.g. "30:0,40:10,50:20,60:35,70:50,80:70,90:85,100:100"
        #[arg(long)]
        curve: String,
        /// Duty values are raw PWM (0-255) instead of percent
        #[arg(long)]
        pwm: bool,
        /// Accept a curve that fails the overheating guard
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        target: ModeArg,
    },
    /// Return a fan (or both) to the firmware curve
    Reset {
        /// cpu, gpu or mid; all when omitted
        #[arg(long)]
        fan: Option<Fan>,
        #[command(flatten)]
        target: ModeArg,
    },
    /// Print the firmware's default curve for the current profile
    Default {
        /// cpu, gpu or mid
        #[arg(long)]
        fan: Fan,
    },
}

#[derive(Subcommand)]
enum BatteryCmd {
    /// Show charge state and limit
    Get,
    /// Stop charging at this percentage (20-100)
    Limit { percent: u8 },
    /// Charge to 100 % once, then return to the limit
    FullCharge {
        /// Cancel a full charge in progress
        #[arg(long)]
        off: bool,
    },
}

#[derive(Subcommand)]
enum KbdCmd {
    /// Set backlight brightness (0-3 on most models)
    Brightness { level: u8 },
    /// Set the lighting effect; unspecified parts keep their last value
    Rgb {
        /// Colour as rrggbb or r,g,b
        #[arg(long)]
        color: Option<Color>,
        /// static, breathe, cycle or strobe
        #[arg(long)]
        mode: Option<RgbMode>,
        /// slow, normal or fast
        #[arg(long)]
        speed: Option<RgbSpeed>,
        /// Also store the effect in firmware (WMI keyboards only; a USB
        /// lighting controller is always sent its set and apply reports)
        #[arg(long)]
        save: bool,
    },
    /// Choose in which power states the keyboard lighting is on
    State {
        #[arg(long, value_name = "on|off")]
        boot: Option<OnOff>,
        #[arg(long, value_name = "on|off")]
        awake: Option<OnOff>,
        #[arg(long, value_name = "on|off")]
        sleep: Option<OnOff>,
        #[arg(long, value_name = "on|off")]
        shutdown: Option<OnOff>,
    },
}

#[derive(Subcommand)]
enum LightingCmd {
    /// Show or set in which power states each lighting zone is on
    ///
    /// Without arguments the current settings are printed. `zones lightbar
    /// off` switches a zone off altogether, `zones lightbar --sleep off`
    /// changes one power state, and `zones all on --shutdown off` does both
    /// for every zone. Which zones a machine has differs between models;
    /// the lighting controller ignores the others.
    Zones {
        /// keyboard, logo, lightbar, lid, rear-glow or all
        zone: Option<ZoneArg>,
        /// Value for all four power states of the zone
        #[arg(value_name = "on|off")]
        state: Option<OnOff>,
        #[arg(long, value_name = "on|off")]
        boot: Option<OnOff>,
        #[arg(long, value_name = "on|off")]
        awake: Option<OnOff>,
        #[arg(long, value_name = "on|off")]
        sleep: Option<OnOff>,
        #[arg(long, value_name = "on|off")]
        shutdown: Option<OnOff>,
    },
}

/// A lighting zone, or all of them.
#[derive(Clone, Copy)]
enum ZoneArg {
    One(LightZone),
    All,
}

impl std::str::FromStr for ZoneArg {
    type Err = asus_helper_core::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.eq_ignore_ascii_case("all") {
            Ok(ZoneArg::All)
        } else {
            s.parse().map(ZoneArg::One)
        }
    }
}

fn parse_assignment(s: &str) -> Result<(String, i64), String> {
    let (name, value) = s
        .split_once('=')
        .ok_or_else(|| "expected NAME=VALUE".to_string())?;
    let value = value
        .trim()
        .parse()
        .map_err(|_| format!("'{value}' is not a whole number"))?;
    Ok((limit_name(name.trim()), value))
}

/// Expand the short names used on the command line to attribute names.
fn limit_name(name: &str) -> String {
    match name.to_ascii_lowercase().as_str() {
        "pl1" | "spl" => "ppt_pl1_spl",
        "pl2" | "sppt" => "ppt_pl2_sppt",
        "pl3" | "fppt" => "ppt_pl3_fppt",
        "apu" => "ppt_apu_sppt",
        "platform" => "ppt_platform_sppt",
        "tgp" => "nv_tgp",
        "boost" => "nv_dynamic_boost",
        "temp" => "nv_temp_target",
        other => return other.to_string(),
    }
    .to_string()
}

/// What went wrong, mapped to an exit status in `main`.
enum Failure {
    Client(ClientError),
    Usage(String),
}

impl From<ClientError> for Failure {
    fn from(e: ClientError) -> Self {
        Failure::Client(e)
    }
}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        Failure::Client(ClientError::Io(e))
    }
}

struct Session {
    socket: PathBuf,
    client: Option<Client>,
}

impl Session {
    fn client(&mut self) -> Result<&mut Client, ClientError> {
        if self.client.is_none() {
            self.client = Some(Client::connect(&self.socket)?);
        }
        Ok(self.client.as_mut().expect("connected above"))
    }

    /// Send a request; failures reported by the daemon become errors.
    fn call(&mut self, request: Request) -> Result<Response, ClientError> {
        let response = self.client()?.call(request)?;
        for warning in &response.warnings {
            eprintln!("warning: {warning}");
        }
        Ok(response)
    }

    /// Send a request and print the daemon's summary line.
    fn run(&mut self, request: Request) -> Result<Response, ClientError> {
        let response = self.call(request)?;
        if let Some(message) = &response.message {
            println!("{message}");
        }
        Ok(response)
    }

    fn status(&mut self) -> Result<Status, ClientError> {
        let response = self.call(Request::Status)?;
        response
            .status
            .map(|s| *s)
            .ok_or_else(|| ClientError::Protocol("the daemon sent no status".into()))
    }
}

fn set_attr(session: &mut Session, name: &str, state: OnOff) -> Result<(), Failure> {
    session.run(Request::SetAttr {
        name: name.to_string(),
        value: i64::from(state.enabled()),
    })?;
    Ok(())
}

fn execute(cli: Cli) -> Result<(), Failure> {
    let mut session = Session {
        socket: cli.socket.unwrap_or_else(ipc::socket_path),
        client: None,
    };
    let s = &mut session;

    match cli.command {
        Command::Status { json } => {
            let status = s.status()?;
            if json {
                let text = serde_json::to_string_pretty(&status)
                    .map_err(|e| ClientError::Protocol(e.to_string()))?;
                println!("{text}");
            } else {
                print!("{}", render::status(&status));
            }
        }

        Command::Report => {
            let mut text = report::hardware_report(&SysFs::from_env());
            text.push_str("\n### Daemon\n\n");
            text.push_str(&match s.status() {
                Ok(status) => format!("- asus-helperd: running, version {}\n", status.version),
                Err(_) => "- asus-helperd: not reachable\n".to_string(),
            });
            print!("{text}");
        }

        Command::Mode(cmd) => match cmd {
            ModeCmd::Get => println!("{}", s.status()?.mode.active),
            ModeCmd::List => print!("{}", render::modes(&s.status()?)),
            ModeCmd::Set { name } => {
                s.run(Request::SetMode { name })?;
            }
            ModeCmd::Next => {
                s.run(Request::NextMode)?;
            }
            ModeCmd::Add {
                name,
                base,
                copy_from,
            } => {
                s.run(Request::SaveMode {
                    name,
                    base,
                    copy_from,
                })?;
            }
            ModeCmd::Remove { name } => {
                s.run(Request::DeleteMode { name })?;
            }
            ModeCmd::Auto { state, ac, battery } => {
                s.run(Request::SetAutoMode {
                    enabled: state.enabled(),
                    on_ac: ac,
                    on_battery: battery,
                })?;
            }
        },

        Command::Gpu(cmd) => match cmd {
            GpuCmd::Get => print!("{}", render::gpu(&s.status()?.gpu)),
            GpuCmd::Set { mode, force } => {
                s.run(Request::SetGpuMode { mode, force })?;
            }
            GpuCmd::Clocks(cmd) => match cmd {
                ClocksCmd::Get { target } => {
                    let status = s.status()?;
                    require_mode(&status, target.mode.as_deref())?;
                    print!("{}", render::gpu_clocks(&status, target.mode.as_deref()));
                }
                ClocksCmd::Set {
                    core,
                    mem,
                    max_clock,
                    target,
                } => {
                    if core.is_none() && mem.is_none() && max_clock.is_none() {
                        return Err(Failure::Usage(
                            "give at least one of --core, --mem or --max-clock".into(),
                        ));
                    }
                    s.run(Request::SetGpuClocks {
                        mode: target.mode,
                        clocks: GpuClocks {
                            core_offset: core,
                            mem_offset: mem,
                            max_clock,
                        },
                    })?;
                }
                ClocksCmd::Reset {
                    core,
                    mem,
                    max_clock,
                    target,
                } => {
                    let fields = [
                        (core, ClockField::CoreOffset),
                        (mem, ClockField::MemOffset),
                        (max_clock, ClockField::MaxClock),
                    ]
                    .into_iter()
                    .filter_map(|(on, f)| on.then_some(f))
                    .collect();
                    s.run(Request::ResetGpuClocks {
                        mode: target.mode,
                        fields,
                    })?;
                }
            },
        },

        Command::Limits(cmd) => match cmd {
            LimitsCmd::Get { target } => {
                let status = s.status()?;
                require_mode(&status, target.mode.as_deref())?;
                print!("{}", render::limits(&status, target.mode.as_deref()));
            }
            LimitsCmd::Set {
                pl1,
                pl2,
                pl3,
                tgp,
                boost,
                temp,
                apu,
                platform,
                other,
                target,
            } => {
                let mut limits: BTreeMap<String, i64> = other.into_iter().collect();
                for (short, value) in [
                    ("pl1", pl1),
                    ("pl2", pl2),
                    ("pl3", pl3),
                    ("apu", apu),
                    ("platform", platform),
                    ("tgp", tgp),
                    ("boost", boost),
                    ("temp", temp),
                ] {
                    if let Some(value) = value {
                        limits.insert(limit_name(short), value);
                    }
                }
                if limits.is_empty() {
                    return Err(Failure::Usage(
                        "nothing to set: give at least one of --pl1, --pl2, --pl3, --apu, \
                         --platform, --tgp, --boost, --temp or --set NAME=VALUE"
                            .into(),
                    ));
                }
                s.run(Request::SetLimits {
                    mode: target.mode,
                    limits,
                })?;
            }
            LimitsCmd::Reset { names, target } => {
                s.run(Request::ResetLimits {
                    mode: target.mode,
                    names: names.iter().map(|n| limit_name(n)).collect(),
                })?;
            }
        },

        Command::Fan(cmd) => match cmd {
            FanCmd::Show { target } => {
                let status = s.status()?;
                require_mode(&status, target.mode.as_deref())?;
                print!("{}", render::fans(&status, target.mode.as_deref()));
            }
            FanCmd::Set {
                fan,
                curve,
                pwm,
                force,
                target,
            } => {
                let curve = if pwm {
                    FanCurve::parse_pwm(&curve)
                } else {
                    curve.parse()
                }
                .and_then(|curve: FanCurve| curve.validate().map(|()| curve))
                .map_err(|e| Failure::Usage(e.to_string()))?;
                s.run(Request::SetFanCurve {
                    mode: target.mode,
                    fan,
                    curve,
                    force,
                })?;
            }
            FanCmd::Reset { fan, target } => {
                s.run(Request::ResetFanCurve {
                    mode: target.mode,
                    fan,
                })?;
            }
            FanCmd::Default { fan } => {
                let response = s.call(Request::DefaultFanCurve { fan })?;
                let curve = response
                    .curve
                    .ok_or_else(|| ClientError::Protocol("the daemon sent no curve".to_string()))?;
                println!("{curve}");
            }
        },

        Command::Battery(cmd) => match cmd {
            BatteryCmd::Get => print!("{}", render::battery(&s.status()?)),
            BatteryCmd::Limit { percent } => {
                s.run(Request::SetBatteryLimit { percent })?;
            }
            BatteryCmd::FullCharge { off } => {
                s.run(Request::SetFullCharge { enabled: !off })?;
            }
        },

        Command::Kbd(cmd) => match cmd {
            KbdCmd::Brightness { level } => {
                s.run(Request::SetKbdBrightness { level })?;
            }
            KbdCmd::Rgb {
                color,
                mode,
                speed,
                save,
            } => {
                // The hardware cannot be queried; start from what was last set.
                let last = s.status()?.keyboard.and_then(|k| k.rgb);
                let base = last.unwrap_or(KbdRgb {
                    mode: RgbMode::Static,
                    color: Color::new(255, 255, 255),
                    speed: RgbSpeed::Normal,
                });
                let rgb = KbdRgb {
                    mode: mode.unwrap_or(base.mode),
                    color: color.unwrap_or(base.color),
                    speed: speed.unwrap_or(base.speed),
                };
                s.run(Request::SetKbdRgb { rgb, save })?;
            }
            KbdCmd::State {
                boot,
                awake,
                sleep,
                shutdown,
            } => {
                let base = s
                    .status()?
                    .keyboard
                    .and_then(|k| k.rgb_state)
                    .unwrap_or_default();
                let pick = |arg: Option<OnOff>, old: bool| arg.map_or(old, OnOff::enabled);
                let state = PowerStates {
                    boot: pick(boot, base.boot),
                    awake: pick(awake, base.awake),
                    sleep: pick(sleep, base.sleep),
                    shutdown: pick(shutdown, base.shutdown),
                };
                s.run(Request::SetKbdPowerStates { state })?;
            }
        },

        Command::Lighting(LightingCmd::Zones {
            zone,
            state,
            boot,
            awake,
            sleep,
            shutdown,
        }) => {
            let keyboard = s.status()?.keyboard;
            let Some(zone) = zone else {
                print!("{}", render::lighting_zones(keyboard.as_ref()));
                return Ok(());
            };
            if state.is_none() && [boot, awake, sleep, shutdown].iter().all(Option::is_none) {
                return Err(Failure::Usage(
                    "say what to change: on, off, or one of --boot, --awake, --sleep, --shutdown"
                        .to_string(),
                ));
            }
            // The hardware cannot be queried; start from what was last set.
            let mut zones = keyboard.and_then(|k| k.zones).unwrap_or_default();
            let targets = match zone {
                ZoneArg::One(zone) => vec![zone],
                ZoneArg::All => LightZone::ALL.to_vec(),
            };
            for zone in targets {
                let states = zones.get_mut(zone);
                if let Some(all) = state {
                    *states = PowerStates::all(all.enabled());
                }
                let set = |target: &mut bool, arg: Option<OnOff>| {
                    if let Some(value) = arg {
                        *target = value.enabled();
                    }
                };
                set(&mut states.boot, boot);
                set(&mut states.awake, awake);
                set(&mut states.sleep, sleep);
                set(&mut states.shutdown, shutdown);
            }
            s.run(Request::SetLightingZones { zones })?;
        }

        Command::Overdrive { state } => set_attr(s, PANEL_OVERDRIVE, state)?,
        Command::BootSound { state } => set_attr(s, BOOT_SOUND, state)?,

        Command::Watch { sensors } => watch(s, sensors)?,
    }
    Ok(())
}

fn require_mode(status: &Status, name: Option<&str>) -> Result<(), Failure> {
    match name {
        Some(name) if render::find_mode(status, Some(name)).is_none() => {
            Err(Failure::Usage(format!("there is no mode named '{name}'")))
        }
        _ => Ok(()),
    }
}

/// Stream events as JSON lines until the daemon goes away or stdout closes.
fn watch(session: &mut Session, sensors: bool) -> Result<(), Failure> {
    use std::io::Write;
    let client = session.client()?;
    let first = client.call(Request::Subscribe { sensors })?;
    let stdout = std::io::stdout();
    let emit = |msg: &ServerMsg| -> std::io::Result<()> {
        let mut out = stdout.lock();
        serde_json::to_writer(&mut out, msg).map_err(std::io::Error::other)?;
        out.write_all(b"\n")?;
        out.flush()
    };
    if let Some(status) = first.status {
        if emit(&ServerMsg::Status { status }).is_err() {
            return Ok(());
        }
    }
    loop {
        let msg = client.recv()?;
        if matches!(msg, ServerMsg::Response(_)) {
            continue;
        }
        // A closed pipe (e.g. `asus-helper watch | head`) is a normal way to stop.
        if emit(&msg).is_err() {
            return Ok(());
        }
    }
}

fn main() -> ExitCode {
    // Rust ignores SIGPIPE, so printing into a closed pipe
    // (`asus-helper status | head -1`) would panic. Restore the default:
    // the process ends quietly, as command-line tools do.
    // SAFETY: called before any other thread exists; SIG_DFL is always valid.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    match execute(cli) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Usage(message)) => {
            eprintln!("asus-helper: {message}");
            ExitCode::from(2)
        }
        Err(Failure::Client(e)) => {
            eprintln!("asus-helper: {e}");
            ExitCode::from(match e {
                ClientError::Daemon { .. } => EXIT_FAILED,
                _ => EXIT_UNREACHABLE,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_is_well_formed() {
        use clap::CommandFactory;
        Cli::command().debug_assert();
    }

    #[test]
    fn short_limit_names_expand() {
        assert_eq!(limit_name("pl1"), "ppt_pl1_spl");
        assert_eq!(limit_name("PL2"), "ppt_pl2_sppt");
        assert_eq!(limit_name("tgp"), "nv_tgp");
        assert_eq!(limit_name("boost"), "nv_dynamic_boost");
        assert_eq!(limit_name("temp"), "nv_temp_target");
        assert_eq!(limit_name("ppt_apu_sppt"), "ppt_apu_sppt");
        assert_eq!(
            parse_assignment("pl1=45"),
            Ok(("ppt_pl1_spl".to_string(), 45))
        );
        assert_eq!(
            parse_assignment("ppt_platform_sppt = 60"),
            Ok(("ppt_platform_sppt".to_string(), 60))
        );
        assert!(parse_assignment("pl1").is_err());
        assert!(parse_assignment("pl1=fast").is_err());
    }

    #[test]
    fn spec_examples_parse() {
        for args in [
            "asus-helper status --json",
            "asus-helper mode get",
            "asus-helper mode set Turbo",
            "asus-helper mode next",
            "asus-helper gpu get",
            "asus-helper gpu set eco --force",
            "asus-helper gpu set optimized",
            "asus-helper limits get",
            "asus-helper limits set --pl1 45 --pl2 60 --tgp 90 --boost 15 --temp 80 --mode Turbo",
            "asus-helper fan show",
            "asus-helper fan set --fan cpu --curve 30:0,40:10,50:20,60:35,70:50,80:70,90:85,100:100 --mode Turbo",
            "asus-helper fan reset",
            "asus-helper fan set --fan mid --curve 30:0,40:10,50:20,60:35,70:50,80:70,90:85,100:100",
            "asus-helper lighting zones",
            "asus-helper lighting zones lightbar off",
            "asus-helper lighting zones rear-glow --sleep off --shutdown off",
            "asus-helper lighting zones all on --boot off",
            "asus-helper kbd state --sleep off",
            "asus-helper battery limit 80",
            "asus-helper battery full-charge",
            "asus-helper kbd brightness 2",
            "asus-helper kbd rgb --color ff0000 --mode breathe --speed fast",
            "asus-helper overdrive on",
            "asus-helper overdrive off",
            "asus-helper boot-sound off",
            "asus-helper --socket /tmp/x.sock mode next",
            "asus-helper mode next --socket /tmp/x.sock",
        ] {
            let parsed = Cli::try_parse_from(args.split(' '));
            assert!(parsed.is_ok(), "{args}: {}", parsed.err().unwrap());
        }
        for args in [
            "asus-helper gpu set turbo",
            "asus-helper fan set --fan left --curve 1:1",
            "asus-helper overdrive maybe",
            "asus-helper battery limit 300",
        ] {
            assert!(Cli::try_parse_from(args.split(' ')).is_err(), "{args}");
        }
    }
}
