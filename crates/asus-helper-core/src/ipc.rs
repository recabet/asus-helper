// SPDX-License-Identifier: GPL-3.0-or-later

//! Wire protocol between the daemon and its clients.
//!
//! Transport: a Unix stream socket carrying newline-delimited JSON. A client
//! sends [`RequestEnvelope`] lines; the daemon answers each with a
//! [`ServerMsg::Response`] carrying the same `id`. After
//! [`Request::Subscribe`] the daemon additionally pushes
//! [`ServerMsg::Status`] whenever state changes and, if asked,
//! [`ServerMsg::Sensors`] about once per second.

use std::collections::BTreeMap;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::{AutoMode, ModeConfig};
use crate::devices::Accessory;
use crate::error::{Error, ErrorKind};
use crate::fan::{Fan, FanCurve};
use crate::gpu::{GpuMode, Holder};
use crate::gpu_clocks::{ClockField, ClockRanges, GpuClocks};
use crate::keyboard::{KbdRgb, LightingZones, PowerStates, RgbBackend};
use crate::profile::Profile;

pub const DEFAULT_SOCKET: &str = "/run/asus-helper/asus-helper.sock";
/// Environment variable overriding the socket path for clients and daemon.
pub const SOCKET_ENV: &str = "ASUS_HELPER_SOCKET";
/// Upper bound for one protocol line.
pub const MAX_LINE: usize = 256 * 1024;

/// Socket path from the environment, or the default.
pub fn socket_path() -> PathBuf {
    match std::env::var_os(SOCKET_ENV) {
        Some(p) if !p.is_empty() => PathBuf::from(p),
        _ => PathBuf::from(DEFAULT_SOCKET),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    Ping,
    /// Full status snapshot.
    Status,
    /// Turn this connection into an event stream.
    Subscribe {
        /// Also receive periodic sensor readings.
        #[serde(default)]
        sensors: bool,
    },
    SetMode {
        name: String,
    },
    /// Switch to the next mode (meant for a hotkey).
    NextMode,
    SetAutoMode {
        enabled: bool,
        #[serde(default)]
        on_ac: Option<String>,
        #[serde(default)]
        on_battery: Option<String>,
    },
    /// Create a custom mode, or change the base profile of an existing one.
    SaveMode {
        name: String,
        base: Profile,
        /// Copy limits and curves from this mode when creating.
        #[serde(default)]
        copy_from: Option<String>,
    },
    DeleteMode {
        name: String,
    },
    SetGpuMode {
        mode: GpuMode,
        /// Skip the "dGPU in use" check.
        #[serde(default)]
        force: bool,
    },
    /// Set custom power limits (merged into the mode's existing ones).
    SetLimits {
        /// Target mode; the active one when omitted.
        #[serde(default)]
        mode: Option<String>,
        limits: BTreeMap<String, i64>,
    },
    /// Return limits to firmware defaults (all of them when `names` is empty).
    ResetLimits {
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        names: Vec<String>,
    },
    SetFanCurve {
        #[serde(default)]
        mode: Option<String>,
        fan: Fan,
        curve: FanCurve,
        /// Accept a curve that fails the thermal safety guard.
        #[serde(default)]
        force: bool,
    },
    /// Return a fan (or both) to firmware control.
    ResetFanCurve {
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        fan: Option<Fan>,
    },
    /// Set NVIDIA dGPU clock settings for a mode. Only the values given
    /// change; a zero offset removes that offset.
    SetGpuClocks {
        #[serde(default)]
        mode: Option<String>,
        clocks: GpuClocks,
    },
    /// Return GPU clock settings of a mode to the driver defaults (all of
    /// them when `fields` is empty).
    ResetGpuClocks {
        #[serde(default)]
        mode: Option<String>,
        #[serde(default)]
        fields: Vec<ClockField>,
    },
    /// Read the firmware's default curve for the active profile.
    DefaultFanCurve {
        fan: Fan,
    },
    SetBatteryLimit {
        percent: u8,
    },
    /// Charge to 100% once; reverts at the next unplug or daemon restart.
    SetFullCharge {
        enabled: bool,
    },
    SetKbdBrightness {
        level: u8,
    },
    SetKbdRgb {
        rgb: KbdRgb,
        /// Also store the effect in firmware.
        #[serde(default)]
        save: bool,
    },
    /// Power states of the keyboard lighting alone; the other zones keep
    /// what they have.
    SetKbdPowerStates {
        state: PowerStates,
    },
    /// Power states of every lighting zone (USB lighting controllers).
    SetLightingZones {
        zones: LightingZones,
    },
    /// Set a simple firmware switch such as `panel_overdrive`.
    SetAttr {
        name: String,
        value: i64,
    },
}

impl Request {
    /// Requests that only read state.
    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            Request::Ping | Request::Status | Request::Subscribe { .. }
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RequestEnvelope {
    #[serde(default)]
    pub id: u64,
    #[serde(flatten)]
    pub request: Request,
}

/// Outcome of one request.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub id: u64,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<ErrorKind>,
    /// Non-fatal problems (values clamped, verification mismatches, ...).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// Short human readable summary of what happened.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    /// State after the request (present on success for most requests).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<Box<Status>>,
    /// Answer to [`Request::DefaultFanCurve`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curve: Option<FanCurve>,
}

impl Response {
    pub fn ok(id: u64) -> Self {
        Self {
            id,
            ok: true,
            ..Self::default()
        }
    }

    pub fn error(id: u64, err: &Error) -> Self {
        Self {
            id,
            ok: false,
            error: Some(err.to_string()),
            error_kind: Some(err.kind()),
            ..Self::default()
        }
    }

    pub fn failure(id: u64, kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            error: Some(message.into()),
            error_kind: Some(kind),
            ..Self::default()
        }
    }
}

/// Everything the daemon sends.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Response(Response),
    Status { status: Box<Status> },
    Sensors { sensors: Sensors },
}

/// Live readings, cheap enough to poll every second.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Sensors {
    pub cpu_temp: Option<f32>,
    /// dGPU readings; only present while the GPU is awake.
    pub gpu_temp: Option<f32>,
    pub gpu_power_w: Option<f32>,
    pub gpu_util: Option<f32>,
    /// Whether the dGPU is awake (PCI runtime status `active`).
    pub gpu_active: bool,
    pub cpu_fan_rpm: Option<u32>,
    pub gpu_fan_rpm: Option<u32>,
    #[serde(default)]
    pub mid_fan_rpm: Option<u32>,
    pub battery_percent: Option<u8>,
    /// Positive while charging, negative while discharging.
    pub battery_power_w: Option<f32>,
    pub battery_state: Option<String>,
    pub ac_online: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ModeStatus {
    /// Name of the active mode.
    pub active: String,
    /// Firmware profile currently set (`None` if unknown to asus-helper).
    pub profile: Option<Profile>,
    /// Profiles the firmware offers; empty when profiles are unsupported.
    pub profiles: Vec<Profile>,
    pub modes: Vec<ModeConfig>,
    pub auto: AutoMode,
}

/// A per-mode power limit the hardware offers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LimitInfo {
    pub name: String,
    pub label: String,
    pub unit: String,
    pub min: i64,
    pub max: i64,
    pub step: i64,
    pub default: Option<i64>,
    /// Value the kernel reports as being in force: the last one it
    /// accepted, which the firmware keeps until it is changed again.
    pub current: Option<i64>,
    /// Value asus-helper has written for the active mode and not taken back;
    /// `None` when the active mode does not set this limit.
    #[serde(default)]
    pub applied: Option<i64>,
    /// False when the range collapses in the current power state.
    pub adjustable: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FanStatus {
    pub fan: Fan,
    pub rpm: Option<u32>,
    pub curve_supported: bool,
    /// Whether a custom curve is in effect right now.
    pub curve_enabled: bool,
    /// Curve data held by the kernel (last custom curve or firmware default).
    pub kernel_curve: Option<FanCurve>,
    /// The firmware's own curve for the current profile, once it has been
    /// read (see [`Request::DefaultFanCurve`]).
    #[serde(default)]
    pub default_curve: Option<FanCurve>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DgpuStatus {
    pub pci: String,
    /// Whether the device is currently on the PCI bus.
    pub present: bool,
    pub runtime_status: Option<String>,
}

/// NVIDIA dGPU clock tuning. Nothing here is read from the GPU while it is
/// asleep or off: that would wake it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuClockStatus {
    /// The dGPU is on the PCI bus (not powered off by Eco).
    pub dgpu_present: bool,
    /// The dGPU is awake; settings are only written then.
    pub dgpu_awake: bool,
    /// Allowed values. `None` until the dGPU has been seen awake since the
    /// daemon started (asus-helper's safety ranges apply until then).
    pub ranges: Option<ClockRanges>,
    /// Offsets the driver reports, read while the dGPU is awake; `None`
    /// while it is asleep or off. (A clock cap cannot be read back.)
    pub current: Option<GpuClocks>,
    /// Settings asus-helper has written for the active mode and believes
    /// to be in force; `None` while that is unknown (dGPU asleep since a
    /// change, or off).
    pub applied: Option<GpuClocks>,
    /// Last problem applying the settings.
    pub message: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct GpuStatus {
    pub can_eco: bool,
    pub can_mux: bool,
    /// Mode the user selected (`None`: asus-helper is not managing the GPU).
    pub mode: Option<GpuMode>,
    /// Mode the hardware is in right now.
    pub effective: Option<GpuMode>,
    pub pending_reboot: bool,
    /// Mode the hardware will be in after the pending reboot.
    pub after_reboot: Option<GpuMode>,
    pub dgpu: Option<DgpuStatus>,
    /// Outcome of the last switch attempt when it needs attention.
    pub message: Option<String>,
    /// Processes that blocked the last attempt to power the dGPU off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub holders: Vec<Holder>,
    /// Clock tuning; `None` without an NVIDIA dGPU and driver library.
    #[serde(default)]
    pub clocks: Option<GpuClockStatus>,
}

impl GpuStatus {
    pub fn supported(&self) -> bool {
        self.can_eco || self.can_mux
    }

    pub fn supports(&self, mode: GpuMode) -> bool {
        match mode {
            GpuMode::Eco | GpuMode::Optimized => self.can_eco,
            GpuMode::Standard => self.can_eco || self.can_mux,
            GpuMode::Ultimate => self.can_mux,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BatteryStatus {
    pub name: String,
    pub percent: Option<u8>,
    pub state: String,
    pub power_w: Option<f32>,
    pub limit_supported: bool,
    /// Limit the kernel currently reports.
    pub limit: Option<u8>,
    /// Limit stored in the configuration.
    pub configured_limit: Option<u8>,
    /// One-time full charge in progress.
    pub full_charge: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct KeyboardStatus {
    pub brightness: Option<u8>,
    pub max_brightness: u8,
    pub rgb_supported: bool,
    /// How colour and effect reach the keyboard.
    #[serde(default)]
    pub rgb_backend: Option<RgbBackend>,
    /// The USB lighting controller in use (`0b05:19b6 on hidraw0`).
    #[serde(default)]
    pub rgb_device: Option<String>,
    /// The keyboard lighting can be switched per power state.
    pub rgb_state_supported: bool,
    /// Zones besides the keyboard can be switched too (USB controllers).
    #[serde(default)]
    pub zones_supported: bool,
    /// Last effect set through asus-helper (the hardware cannot be queried).
    pub rgb: Option<KbdRgb>,
    /// Last power states set for the keyboard.
    pub rgb_state: Option<PowerStates>,
    /// Last power states set for all zones.
    #[serde(default)]
    pub zones: Option<LightingZones>,
}

/// A simple firmware switch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToggleInfo {
    pub name: String,
    pub label: String,
    pub value: Option<i64>,
    pub values: Vec<i64>,
}

/// Complete state snapshot.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub version: String,
    pub model: Option<String>,
    pub mode: ModeStatus,
    pub limits: Vec<LimitInfo>,
    pub fans: Vec<FanStatus>,
    pub gpu: GpuStatus,
    pub battery: Option<BatteryStatus>,
    pub keyboard: Option<KeyboardStatus>,
    pub toggles: Vec<ToggleInfo>,
    pub sensors: Sensors,
    /// Hardware that was recognised but cannot be controlled yet.
    #[serde(default)]
    pub accessories: Vec<Accessory>,
    /// Things the user should know about (pending reboot, config repairs).
    pub notices: Vec<String>,
}

impl Status {
    pub fn fan(&self, fan: Fan) -> Option<&FanStatus> {
        self.fans.iter().find(|f| f.fan == fan)
    }

    pub fn active_mode(&self) -> Option<&ModeConfig> {
        self.mode
            .modes
            .iter()
            .find(|m| m.name.eq_ignore_ascii_case(&self.mode.active))
    }

    pub fn toggle(&self, name: &str) -> Option<&ToggleInfo> {
        self.toggles.iter().find(|t| t.name == name)
    }
}

/// Serialise one protocol line (JSON plus a trailing newline).
pub fn encode<T: Serialize>(msg: &T) -> io::Result<Vec<u8>> {
    let mut line = serde_json::to_vec(msg).map_err(io::Error::other)?;
    line.push(b'\n');
    Ok(line)
}

/// Read one line, enforcing [`MAX_LINE`]. Returns `None` at end of stream.
pub fn read_line<R: BufRead>(reader: &mut R) -> io::Result<Option<String>> {
    let mut buf = Vec::new();
    let n = Read::take(&mut *reader, MAX_LINE as u64 + 1).read_until(b'\n', &mut buf)?;
    if n == 0 {
        return Ok(None);
    }
    if buf.len() > MAX_LINE {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "protocol line too long",
        ));
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Errors a client can hit.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    #[error(
        "cannot reach the asus-helper daemon at {path}: {source}\n\
         Is asus-helperd running (systemctl status asus-helperd) and are you in the wheel group?"
    )]
    Connect {
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("connection to the daemon failed: {0}")]
    Io(#[from] io::Error),
    #[error("unexpected reply from the daemon: {0}")]
    Protocol(String),
    /// The daemon answered with an error.
    #[error("{message}")]
    Daemon {
        kind: Option<ErrorKind>,
        message: String,
    },
}

/// Blocking client connection.
pub struct Client {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    next_id: u64,
}

impl Client {
    pub fn connect(path: &Path) -> Result<Self, ClientError> {
        let stream = UnixStream::connect(path).map_err(|source| ClientError::Connect {
            path: path.display().to_string(),
            source,
        })?;
        let writer = stream.try_clone()?;
        Ok(Self {
            reader: BufReader::new(stream),
            writer,
            next_id: 1,
        })
    }

    /// Connect to the socket from the environment or the default path.
    pub fn connect_default() -> Result<Self, ClientError> {
        Self::connect(&socket_path())
    }

    pub fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.reader.get_ref().set_read_timeout(timeout)
    }

    /// Send a request without waiting for the answer.
    pub fn send(&mut self, request: Request) -> Result<u64, ClientError> {
        let id = self.next_id;
        self.next_id += 1;
        let line = encode(&RequestEnvelope { id, request })?;
        self.writer.write_all(&line)?;
        Ok(id)
    }

    /// Next message from the daemon (blocks; honours the read timeout).
    pub fn recv(&mut self) -> Result<ServerMsg, ClientError> {
        let line = read_line(&mut self.reader)?
            .ok_or_else(|| ClientError::Protocol("the daemon closed the connection".into()))?;
        serde_json::from_str(&line).map_err(|e| ClientError::Protocol(e.to_string()))
    }

    /// Send a request and wait for its response. Pushed events that arrive
    /// in between are skipped. The response is returned even when it reports
    /// a failure; see [`Client::call`] for the checked variant.
    pub fn request(&mut self, request: Request) -> Result<Response, ClientError> {
        let id = self.send(request)?;
        loop {
            if let ServerMsg::Response(resp) = self.recv()? {
                if resp.id == id {
                    return Ok(resp);
                }
            }
        }
    }

    /// Like [`Client::request`] but turns a failed response into an error.
    pub fn call(&mut self, request: Request) -> Result<Response, ClientError> {
        let resp = self.request(request)?;
        if resp.ok {
            Ok(resp)
        } else {
            Err(ClientError::Daemon {
                kind: resp.error_kind,
                message: resp.error.unwrap_or_else(|| "request failed".into()),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_have_a_flat_tagged_encoding() {
        let env = RequestEnvelope {
            id: 7,
            request: Request::SetMode {
                name: "Turbo".into(),
            },
        };
        let json = serde_json::to_string(&env).unwrap();
        assert_eq!(json, r#"{"id":7,"cmd":"set_mode","name":"Turbo"}"#);
        assert_eq!(serde_json::from_str::<RequestEnvelope>(&json).unwrap(), env);

        // Hand-written requests: id and optional fields may be omitted.
        let env: RequestEnvelope = serde_json::from_str(r#"{"cmd":"next_mode"}"#).unwrap();
        assert_eq!(env.id, 0);
        assert_eq!(env.request, Request::NextMode);
        let env: RequestEnvelope =
            serde_json::from_str(r#"{"cmd":"set_gpu_mode","mode":"eco"}"#).unwrap();
        assert_eq!(
            env.request,
            Request::SetGpuMode {
                mode: GpuMode::Eco,
                force: false
            }
        );
        let env: RequestEnvelope = serde_json::from_str(
            r#"{"id":3,"cmd":"set_limits","limits":{"ppt_pl1_spl":45,"nv_tgp":90}}"#,
        )
        .unwrap();
        match env.request {
            Request::SetLimits { mode, limits } => {
                assert_eq!(mode, None);
                assert_eq!(limits["ppt_pl1_spl"], 45);
                assert_eq!(limits["nv_tgp"], 90);
            }
            other => panic!("{other:?}"),
        }
        let env: RequestEnvelope = serde_json::from_str(
            r#"{"cmd":"set_gpu_clocks","clocks":{"core_offset":100,"max_clock":2000}}"#,
        )
        .unwrap();
        assert_eq!(
            env.request,
            Request::SetGpuClocks {
                mode: None,
                clocks: GpuClocks {
                    core_offset: Some(100),
                    mem_offset: None,
                    max_clock: Some(2000)
                }
            }
        );
        let env: RequestEnvelope =
            serde_json::from_str(r#"{"cmd":"reset_gpu_clocks","mode":"Turbo"}"#).unwrap();
        assert_eq!(
            env.request,
            Request::ResetGpuClocks {
                mode: Some("Turbo".into()),
                fields: vec![]
            }
        );
        assert!(serde_json::from_str::<RequestEnvelope>(r#"{"cmd":"explode"}"#).is_err());
        assert!(serde_json::from_str::<RequestEnvelope>(r#"{"id":1}"#).is_err());
    }

    #[test]
    fn every_request_roundtrips() {
        let curve: FanCurve = "30:0,40:5,50:10,60:20,70:35,80:55,90:65,100:100"
            .parse()
            .unwrap();
        let requests = vec![
            Request::Ping,
            Request::Status,
            Request::Subscribe { sensors: true },
            Request::NextMode,
            Request::SetAutoMode {
                enabled: true,
                on_ac: Some("Turbo".into()),
                on_battery: None,
            },
            Request::SaveMode {
                name: "Gaming".into(),
                base: Profile::Performance,
                copy_from: Some("Turbo".into()),
            },
            Request::DeleteMode {
                name: "Gaming".into(),
            },
            Request::SetGpuMode {
                mode: GpuMode::Optimized,
                force: true,
            },
            Request::ResetLimits {
                mode: Some("Silent".into()),
                names: vec!["nv_tgp".into()],
            },
            Request::SetFanCurve {
                mode: None,
                fan: Fan::Gpu,
                curve,
                force: false,
            },
            Request::ResetFanCurve {
                mode: None,
                fan: Some(Fan::Cpu),
            },
            Request::DefaultFanCurve { fan: Fan::Cpu },
            Request::SetGpuClocks {
                mode: Some("Turbo".into()),
                clocks: GpuClocks {
                    core_offset: Some(150),
                    mem_offset: Some(-200),
                    max_clock: Some(2400),
                },
            },
            Request::ResetGpuClocks {
                mode: None,
                fields: vec![ClockField::MaxClock],
            },
            Request::SetBatteryLimit { percent: 80 },
            Request::SetFullCharge { enabled: true },
            Request::SetKbdBrightness { level: 2 },
            Request::SetKbdRgb {
                rgb: KbdRgb {
                    mode: crate::keyboard::RgbMode::Static,
                    color: "#102030".parse().unwrap(),
                    speed: Default::default(),
                },
                save: false,
            },
            Request::SetKbdPowerStates {
                state: PowerStates {
                    boot: true,
                    awake: true,
                    sleep: false,
                    shutdown: false,
                },
            },
            Request::SetAttr {
                name: "panel_overdrive".into(),
                value: 1,
            },
        ];
        for (i, request) in requests.into_iter().enumerate() {
            let env = RequestEnvelope {
                id: i as u64,
                request,
            };
            let line = encode(&env).unwrap();
            assert_eq!(line.last(), Some(&b'\n'));
            assert_eq!(line.iter().filter(|b| **b == b'\n').count(), 1);
            let back: RequestEnvelope = serde_json::from_slice(&line).unwrap();
            assert_eq!(back, env);
        }
    }

    #[test]
    fn server_messages_are_tagged() {
        let resp = ServerMsg::Response(Response {
            warnings: vec!["clamped".into()],
            ..Response::ok(4)
        });
        let json = serde_json::to_string(&resp).unwrap();
        assert_eq!(
            json,
            r#"{"type":"response","id":4,"ok":true,"warnings":["clamped"]}"#
        );
        assert_eq!(serde_json::from_str::<ServerMsg>(&json).unwrap(), resp);

        let err = Response::error(9, &Error::Unsafe("too quiet".into()));
        assert_eq!(err.error_kind, Some(ErrorKind::Unsafe));
        let json = serde_json::to_string(&ServerMsg::Response(err.clone())).unwrap();
        assert!(json.contains(r#""error_kind":"unsafe""#));
        assert_eq!(
            serde_json::from_str::<ServerMsg>(&json).unwrap(),
            ServerMsg::Response(err)
        );

        let sensors = ServerMsg::Sensors {
            sensors: Sensors {
                cpu_temp: Some(51.0),
                ..Sensors::default()
            },
        };
        let json = serde_json::to_string(&sensors).unwrap();
        assert!(json.starts_with(r#"{"type":"sensors","sensors":{"cpu_temp":51.0"#));
        assert_eq!(serde_json::from_str::<ServerMsg>(&json).unwrap(), sensors);
    }

    #[test]
    fn read_line_enforces_the_size_limit() {
        let mut ok = io::Cursor::new(b"{\"cmd\":\"ping\"}\nrest".to_vec());
        assert_eq!(
            read_line(&mut ok).unwrap().as_deref(),
            Some("{\"cmd\":\"ping\"}\n")
        );
        assert_eq!(read_line(&mut ok).unwrap().as_deref(), Some("rest"));
        assert_eq!(read_line(&mut ok).unwrap(), None);

        let mut huge = io::Cursor::new(vec![b'x'; MAX_LINE + 10]);
        assert!(read_line(&mut huge).is_err());
    }

    #[test]
    fn socket_path_default() {
        // The environment override is exercised by the integration tests.
        if std::env::var_os(SOCKET_ENV).is_none() {
            assert_eq!(socket_path(), PathBuf::from(DEFAULT_SOCKET));
        }
    }
}
