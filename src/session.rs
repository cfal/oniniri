//! Session startup, configuration hot reload and the local control socket.
//!
//! [`prepare`] handles command-line parsing and the synchronous subcommands
//! (`check` and `ctl`).  [`run`] runs inside the Tokio runtime owned by the
//! foreground and owns the single-instance lock, the config file watcher and
//! the typed Unix control socket.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, TryLockError};
use std::io::{self, Read, Write};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream as StdUnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use notify::event::EventKind;
use notify::{RecommendedWatcher, RecursiveMode, Watcher};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot, watch};

use crate::model::{Command, Config, MODULES, Service, UiEvent};

const SOCKET_FILE: &str = "control.sock";
const LOCK_FILE: &str = "control.lock";
const MAX_CONTROL_LINE: usize = 4096;
const MAX_CONFIG_BYTES: u64 = 1024 * 1024;
const MAX_CONTROL_CONNECTIONS: usize = 32;
const DEBOUNCE: Duration = Duration::from_millis(200);
const TICK: Duration = Duration::from_millis(500);
const CLIENT_TIMEOUT: Duration = Duration::from_secs(5);
const SERVER_TIMEOUT: Duration = Duration::from_secs(3);
const DELIVERY_TIMEOUT: Duration = Duration::from_secs(2);

const MAX_BAR_HEIGHT: u32 = 256;
const MAX_BUTTON_MIN_WIDTH: u32 = 1024;
const MAX_SPEED_INTERVAL_SECONDS: u64 = 3600;

const USAGE: &str = "\
oniniri - Niri and Sway bar and control panels

USAGE:
  oniniri [--no-tray]
      Start the bar using ~/.config/oniniri/config.toml
      (or $XDG_CONFIG_HOME/oniniri/config.toml).
      --no-tray       Start without the tray module by removing \"tray\" from
                      bar.right; this also applies after configuration reloads.

  oniniri check [--no-tray]
      Validate the configuration file and exit without opening a surface.

  oniniri ctl panel NAME
      Open or toggle a panel. NAME is one of:
      main, audio, network, bluetooth, brightness, power, calendar

  oniniri ctl split next
  oniniri ctl split previous
  oniniri ctl split ID
      Pair the focused window with the next or previous column, or with the
      Niri window ID or Sway container ID.

  oniniri ctl open alone|beside|below [LAUNCHER]
      Launch a configured program in Sway workspace mode (default terminal).

  oniniri ctl cycle-width
      Cycle the focused window width: maximized, half, third, maximized.

  oniniri ctl undo
      Undo the last Niri split.

  oniniri ctl scratchpad
      Toggle the dedicated Niri scratchpad terminal.

  oniniri ctl overview
      Toggle the Niri overview.

  oniniri ctl quit
      Ask the running oniniri session to quit.

  oniniri --help
      Show this help.
";

/// The three modes the command line can select.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Check,
    Run,
    Control,
}

#[derive(Clone, Debug)]
struct Paths {
    config: PathBuf,
    runtime_dir: PathBuf,
}

impl Paths {
    fn from_env() -> Result<Self> {
        let config = resolve_config_path(
            std::env::var_os("XDG_CONFIG_HOME").as_deref(),
            std::env::var_os("HOME").as_deref(),
        )?;
        let uid = current_uid()?;
        let runtime_dir = resolve_runtime_dir(std::env::var_os("XDG_RUNTIME_DIR").as_deref(), uid);
        Ok(Self {
            config,
            runtime_dir,
        })
    }

    fn socket(&self) -> PathBuf {
        self.runtime_dir.join(SOCKET_FILE)
    }

    fn lock(&self) -> PathBuf {
        self.runtime_dir.join(LOCK_FILE)
    }
}

fn resolve_config_path(xdg_config_home: Option<&OsStr>, home: Option<&OsStr>) -> Result<PathBuf> {
    if let Some(value) = xdg_config_home {
        let path = Path::new(value);
        if !value.is_empty() && path.is_absolute() {
            return Ok(path.join("oniniri").join("config.toml"));
        }
    }
    match home {
        Some(value) if !value.is_empty() => Ok(Path::new(value)
            .join(".config")
            .join("oniniri")
            .join("config.toml")),
        _ => bail!("cannot determine configuration path: set HOME or XDG_CONFIG_HOME"),
    }
}

fn resolve_runtime_dir(xdg_runtime_dir: Option<&OsStr>, uid: u32) -> PathBuf {
    if let Some(value) = xdg_runtime_dir {
        let path = Path::new(value);
        if !value.is_empty() && path.is_absolute() {
            return path.join("oniniri");
        }
    }
    let tmp = std::env::temp_dir();
    let tmp = if tmp.is_absolute() {
        tmp
    } else {
        PathBuf::from("/tmp")
    };
    tmp.join(format!("oniniri-{uid}"))
}

fn current_uid() -> Result<u32> {
    let metadata = fs::metadata("/proc/self")
        .context("cannot determine the current user id from /proc/self")?;
    Ok(metadata.uid())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum PanelName {
    Main,
    Audio,
    #[serde(alias = "wifi", alias = "mobile")]
    Network,
    Bluetooth,
    Brightness,
    #[serde(alias = "cpu")]
    Power,
    Calendar,
}

impl PanelName {
    fn parse(value: &str) -> Result<Self, String> {
        match value {
            "main" => Ok(Self::Main),
            "audio" => Ok(Self::Audio),
            "network" | "wifi" | "mobile" => Ok(Self::Network),
            "bluetooth" => Ok(Self::Bluetooth),
            "brightness" => Ok(Self::Brightness),
            "power" | "cpu" => Ok(Self::Power),
            "calendar" => Ok(Self::Calendar),
            _ => Err(format!(
                "unknown panel name '{value}' (expected main, audio, network, \
                 bluetooth, brightness, power or calendar)"
            )),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Audio => "audio",
            Self::Network => "network",
            Self::Bluetooth => "bluetooth",
            Self::Brightness => "brightness",
            Self::Power => "power",
            Self::Calendar => "calendar",
        }
    }
}

/// Typed control requests accepted over the Unix socket or via `oniniri ctl`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "kebab-case", deny_unknown_fields)]
enum CtlRequest {
    Panel {
        name: PanelName,
    },
    SplitNext,
    SplitPrevious,
    Split {
        id: u64,
    },
    Open {
        placement: Placement,
        launcher: String,
    },
    CycleWidth,
    Undo,
    Scratchpad,
    Overview,
    Quit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Placement {
    Alone,
    Beside,
    Below,
}

impl Placement {
    fn verb(self) -> &'static str {
        match self {
            Self::Alone => "open-alone",
            Self::Beside => "open-beside",
            Self::Below => "open-below",
        }
    }
}

impl CtlRequest {
    fn validate(&self) -> Result<(), String> {
        match self {
            Self::Split { id: 0 } => Err("split window ID must be positive".to_string()),
            _ => Ok(()),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "lowercase", deny_unknown_fields)]
enum CtlResponse {
    Ok,
    Error { message: String },
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Cli {
    Run { no_tray: bool },
    Check { no_tray: bool },
    Ctl(CtlRequest),
    Help,
}

fn collect_args(args: impl Iterator<Item = OsString>) -> Result<Vec<String>, String> {
    args.map(|arg| {
        arg.into_string()
            .map_err(|_| "command-line argument is not valid UTF-8".to_string())
    })
    .collect()
}

fn parse_cli(args: &[String]) -> Result<Cli, String> {
    let Some(first) = args.first() else {
        return Ok(Cli::Run { no_tray: false });
    };
    match first.as_str() {
        "-h" | "--help" => Ok(Cli::Help),
        "check" => parse_check(&args[1..]),
        "ctl" => parse_ctl(&args[1..]),
        "--no-tray" => {
            if args.len() > 1 {
                return Err(format!("unexpected argument '{}'", args[1]));
            }
            Ok(Cli::Run { no_tray: true })
        }
        other if other.starts_with('-') => Err(format!("unknown option '{other}'")),
        other => Err(format!("unexpected argument '{other}'")),
    }
}

fn parse_check(args: &[String]) -> Result<Cli, String> {
    let mut no_tray = false;
    for arg in args {
        match arg.as_str() {
            "-h" | "--help" => return Ok(Cli::Help),
            "--no-tray" => no_tray = true,
            other => return Err(format!("unexpected argument '{other}' for 'check'")),
        }
    }
    Ok(Cli::Check { no_tray })
}

fn parse_ctl(args: &[String]) -> Result<Cli, String> {
    if args.is_empty() {
        return Err(
            "missing ctl command (expected panel, split, cycle-width, undo, scratchpad, \
             overview or quit)"
                .to_string(),
        );
    }
    if args.iter().any(|arg| arg == "-h" || arg == "--help") {
        return Ok(Cli::Help);
    }
    let (command, rest) = (args[0].as_str(), &args[1..]);
    let request = match command {
        "panel" => {
            if rest.len() != 1 {
                return Err("usage: oniniri ctl panel NAME".to_string());
            }
            CtlRequest::Panel {
                name: PanelName::parse(&rest[0])?,
            }
        }
        "split" => {
            if rest.len() != 1 {
                return Err("usage: oniniri ctl split next|previous|ID".to_string());
            }
            match rest[0].as_str() {
                "next" => CtlRequest::SplitNext,
                "previous" => CtlRequest::SplitPrevious,
                target => CtlRequest::Split {
                    id: parse_window_id(target)?,
                },
            }
        }
        "open" => {
            let placement = match rest.first().map(String::as_str) {
                Some("alone") => Placement::Alone,
                Some("beside") => Placement::Beside,
                Some("below") => Placement::Below,
                _ => return Err("usage: oniniri ctl open alone|beside|below [LAUNCHER]".into()),
            };
            if rest.len() > 2 {
                return Err("expected at most one launcher name".into());
            }
            CtlRequest::Open {
                placement,
                launcher: rest.get(1).cloned().unwrap_or_else(|| "terminal".into()),
            }
        }
        "cycle-width" => {
            no_extra(command, rest)?;
            CtlRequest::CycleWidth
        }
        "undo" => {
            no_extra(command, rest)?;
            CtlRequest::Undo
        }
        "scratchpad" => {
            no_extra(command, rest)?;
            CtlRequest::Scratchpad
        }
        "overview" => {
            no_extra(command, rest)?;
            CtlRequest::Overview
        }
        "quit" => {
            no_extra(command, rest)?;
            CtlRequest::Quit
        }
        other => return Err(format!("unknown ctl command '{other}'")),
    };
    Ok(Cli::Ctl(request))
}

fn no_extra(command: &str, rest: &[String]) -> Result<(), String> {
    if let Some(extra) = rest.first() {
        return Err(format!("unexpected argument '{extra}' for 'ctl {command}'"));
    }
    Ok(())
}

fn parse_window_id(value: &str) -> Result<u64, String> {
    let valid_digits = !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    if !valid_digits {
        return Err(format!(
            "invalid split target '{value}' (expected next, previous or a positive window ID)"
        ));
    }
    let id: u64 = value
        .parse()
        .map_err(|_| format!("invalid split target '{value}' (window ID is out of range)"))?;
    if id == 0 {
        return Err("invalid split target '0' (window IDs are positive)".to_string());
    }
    Ok(id)
}

fn parse_ctl_request(bytes: &[u8]) -> Result<CtlRequest, String> {
    let value: serde_json::Value = serde_json::from_slice(bytes)
        .map_err(|error| format!("invalid control request: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "invalid control request: expected a JSON object".to_string())?;
    let command = object
        .get("cmd")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "invalid control request: missing string field 'cmd'".to_string())?;
    let expected: &[&str] = match command {
        "panel" => &["cmd", "name"],
        "open" => &["cmd", "placement", "launcher"],
        "split" => &["cmd", "id"],
        "split-next" | "split-previous" | "cycle-width" | "undo" | "scratchpad" | "overview"
        | "quit" => &["cmd"],
        other => {
            return Err(format!(
                "invalid control request: unknown command '{other}'"
            ));
        }
    };
    for key in object.keys() {
        if !expected.contains(&key.as_str()) {
            return Err(format!(
                "invalid control request: unknown field '{key}' for command '{command}'"
            ));
        }
    }
    for key in expected {
        if !object.contains_key(*key) {
            return Err(format!(
                "invalid control request: missing field '{key}' for command '{command}'"
            ));
        }
    }
    let request: CtlRequest = serde_json::from_value(value)
        .map_err(|error| format!("invalid control request: {error}"))?;
    request.validate()?;
    Ok(request)
}

fn usage_error(message: String) -> anyhow::Error {
    anyhow!("{message}\n\n{USAGE}")
}

/// Parse the process arguments and complete `check` and `ctl` requests.
///
/// Returns `Some` with a validated configuration for a normal start, and
/// `None` after a completed `check`, `ctl` request or `--help`.
pub fn prepare() -> Result<Option<Config>> {
    let args = collect_args(std::env::args_os().skip(1)).map_err(usage_error)?;
    let cli = parse_cli(&args).map_err(usage_error)?;
    if cli == Cli::Help {
        print!("{USAGE}");
        let _ = io::stdout().flush();
        return Ok(None);
    }
    let paths = Paths::from_env()?;
    let mut out = io::stdout().lock();
    dispatch_cli(cli, &paths, &mut out)
}

fn dispatch_cli<W: Write>(cli: Cli, paths: &Paths, out: &mut W) -> Result<Option<Config>> {
    match cli {
        Cli::Help => {
            out.write_all(USAGE.as_bytes())?;
            Ok(None)
        }
        Cli::Check { no_tray } => {
            let config = load_config(&paths.config).map_err(anyhow::Error::msg)?;
            let config = apply_overrides(config, no_tray);
            validate_config(&config).map_err(anyhow::Error::msg)?;
            writeln!(out, "{}: ok", paths.config.display())?;
            Ok(None)
        }
        Cli::Ctl(request) => {
            send_ctl_request(&paths.socket(), &request)?;
            Ok(None)
        }
        Cli::Run { no_tray } => {
            let config = load_config(&paths.config).map_err(anyhow::Error::msg)?;
            let config = apply_overrides(config, no_tray);
            if server_is_live(&paths.socket()) {
                bail!("oniniri is already running for this session");
            }
            Ok(Some(config))
        }
    }
}

fn apply_overrides(mut config: Config, no_tray: bool) -> Config {
    if no_tray {
        // --no-tray keeps the tray watcher unowned on every start and reload.
        config.bar.right.retain(|module| module != "tray");
    }
    config
}

fn server_is_live(socket: &Path) -> bool {
    StdUnixStream::connect(socket).is_ok()
}

fn send_ctl_request(socket: &Path, request: &CtlRequest) -> Result<()> {
    let mut stream = StdUnixStream::connect(socket).map_err(|error| match error.kind() {
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused => anyhow!(
            "oniniri is not running for this session (no server at {}): {error}",
            socket.display()
        ),
        _ => anyhow!(
            "cannot connect to oniniri control socket {}: {error}",
            socket.display()
        ),
    })?;
    stream
        .set_write_timeout(Some(CLIENT_TIMEOUT))
        .context("cannot set control socket write timeout")?;
    stream
        .set_read_timeout(Some(CLIENT_TIMEOUT))
        .context("cannot set control socket read timeout")?;
    let mut payload = serde_json::to_vec(request).context("cannot encode control request")?;
    payload.push(b'\n');
    stream
        .write_all(&payload)
        .and_then(|()| stream.flush())
        .with_context(|| format!("cannot send control request to {}", socket.display()))?;
    let line = read_line_bounded_sync(&mut stream, MAX_CONTROL_LINE)
        .map_err(|error| anyhow!("cannot read control response: {error}"))?;
    let line =
        line.ok_or_else(|| anyhow!("oniniri closed the control connection without replying"))?;
    let response: CtlResponse = serde_json::from_slice(&line)
        .map_err(|error| anyhow!("invalid control response from oniniri: {error}"))?;
    match response {
        CtlResponse::Ok => Ok(()),
        CtlResponse::Error { message } => bail!("{message}"),
    }
}

fn read_line_bounded_sync<R: Read>(reader: &mut R, max: usize) -> io::Result<Option<Vec<u8>>> {
    let mut line = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => {
                if line.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(line));
            }
            Ok(count) => {
                if let Some(position) = chunk[..count].iter().position(|&byte| byte == b'\n') {
                    if line.len() + position > max {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "control message too large",
                        ));
                    }
                    line.extend_from_slice(&chunk[..position]);
                    return Ok(Some(line));
                }
                if line.len() + count > max {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "control message too large",
                    ));
                }
                line.extend_from_slice(&chunk[..count]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        }
    }
}

async fn read_line_bounded<R: AsyncRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> Result<Option<Vec<u8>>, String> {
    let mut line = Vec::new();
    let mut chunk = [0u8; 256];
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) => {
                if line.is_empty() {
                    return Ok(None);
                }
                return Ok(Some(line));
            }
            Ok(count) => {
                if let Some(position) = chunk[..count].iter().position(|&byte| byte == b'\n') {
                    if line.len() + position > max {
                        return Err("control message too large".to_string());
                    }
                    line.extend_from_slice(&chunk[..position]);
                    return Ok(Some(line));
                }
                if line.len() + count > max {
                    return Err("control message too large".to_string());
                }
                line.extend_from_slice(&chunk[..count]);
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("cannot read control request: {error}")),
        }
    }
}

#[derive(Clone)]
struct WakeSignal {
    sender: watch::Sender<u64>,
}

impl WakeSignal {
    fn new() -> (Self, watch::Receiver<u64>) {
        let (sender, receiver) = watch::channel(0u64);
        (Self { sender }, receiver)
    }

    fn handle(&self, result: &notify::Result<notify::Event>) {
        match result {
            Ok(event) if matches!(event.kind, EventKind::Access(_)) => {}
            Ok(_) | Err(_) => {
                self.sender
                    .send_modify(|version| *version = version.wrapping_add(1));
            }
        }
    }
}

#[cfg(test)]
mod stats {
    use super::WakeSignal;
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};

    type ArmHook = Box<dyn FnOnce() + Send>;

    #[derive(Clone, Copy, Debug, Default)]
    struct Counts {
        loads: u64,
        fallback_polls: u64,
    }

    static COUNTS: OnceLock<Mutex<HashMap<PathBuf, Counts>>> = OnceLock::new();
    static WAKES: OnceLock<Mutex<HashMap<PathBuf, WakeSignal>>> = OnceLock::new();
    static ARM_HOOKS: OnceLock<Mutex<HashMap<PathBuf, ArmHook>>> = OnceLock::new();

    pub fn register_wake(path: &Path, wake: WakeSignal) {
        let map = WAKES.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(mut guard) = map.lock() {
            guard.insert(path.to_path_buf(), wake);
        }
    }

    pub fn register_arm_hook(path: &Path, hook: impl FnOnce() + Send + 'static) {
        let map = ARM_HOOKS.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(mut guard) = map.lock() {
            guard.insert(path.to_path_buf(), Box::new(hook));
        }
    }

    pub fn run_arm_hook(path: &Path) {
        let hook = ARM_HOOKS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .ok()
            .and_then(|mut guard| guard.remove(path));
        if let Some(hook) = hook {
            hook();
        }
    }

    pub fn inject_rescan(path: &Path) -> bool {
        let wake = WAKES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .ok()
            .and_then(|guard| guard.get(path).cloned());
        let Some(wake) = wake else {
            return false;
        };
        let event =
            notify::Event::new(notify::EventKind::Other).set_flag(notify::event::Flag::Rescan);
        wake.handle(&Ok(event));
        true
    }

    pub fn inject_error(path: &Path) -> bool {
        let wake = WAKES
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .ok()
            .and_then(|guard| guard.get(path).cloned());
        let Some(wake) = wake else {
            return false;
        };
        wake.handle(&Err(notify::Error::generic("synthetic watcher error")));
        true
    }

    fn with_counts(path: &Path, update: impl FnOnce(&mut Counts)) {
        let map = COUNTS.get_or_init(|| Mutex::new(HashMap::new()));
        if let Ok(mut guard) = map.lock() {
            update(guard.entry(path.to_path_buf()).or_default());
        }
    }

    pub fn record_load(path: &Path) {
        with_counts(path, |counts| counts.loads += 1);
    }

    pub fn record_fallback_poll(path: &Path) {
        with_counts(path, |counts| counts.fallback_polls += 1);
    }

    pub fn snapshot(path: &Path) -> (u64, u64) {
        let map = COUNTS.get_or_init(|| Mutex::new(HashMap::new()));
        let counts = map
            .lock()
            .ok()
            .and_then(|guard| guard.get(path).copied())
            .unwrap_or_default();
        (counts.loads, counts.fallback_polls)
    }
}

fn load_config(path: &Path) -> Result<Config, String> {
    #[cfg(test)]
    stats::record_load(path);
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(error) => {
            return Err(format!(
                "cannot read configuration {}: {error}",
                path.display()
            ));
        }
    };
    let metadata = file
        .metadata()
        .map_err(|error| format!("cannot read configuration {}: {error}", path.display()))?;
    if metadata.is_dir() {
        return Err(format!(
            "cannot read configuration {}: path is a directory",
            path.display()
        ));
    }
    if metadata.len() > MAX_CONFIG_BYTES {
        return Err(format!(
            "configuration {} is too large ({} bytes; limit is {} bytes)",
            path.display(),
            metadata.len(),
            MAX_CONFIG_BYTES
        ));
    }
    let mut bytes = Vec::new();
    let mut limited = file.take(MAX_CONFIG_BYTES + 1);
    limited
        .read_to_end(&mut bytes)
        .map_err(|error| format!("cannot read configuration {}: {error}", path.display()))?;
    if bytes.len() as u64 > MAX_CONFIG_BYTES {
        return Err(format!(
            "configuration {} is too large (limit is {} bytes)",
            path.display(),
            MAX_CONFIG_BYTES
        ));
    }
    let text = String::from_utf8(bytes).map_err(|_| {
        format!(
            "invalid configuration {}: file is not valid UTF-8",
            path.display()
        )
    })?;
    let mut config: Config = toml::from_str(&text).map_err(|error| {
        format!(
            "invalid configuration {}: {}",
            path.display(),
            describe_toml_error(&text, &error)
        )
    })?;
    consolidate_power_modules(&mut config.bar.right);
    validate_config(&config)
        .map_err(|error| format!("invalid configuration {}: {error}", path.display()))?;
    Ok(config)
}

fn describe_toml_error(input: &str, error: &toml::de::Error) -> String {
    let message = sanitize_toml_message(error.message());
    match error.span() {
        Some(span) => {
            let (line, column) = line_column(input, span.start);
            format!("line {line}, column {column}: {message}")
        }
        None => message,
    }
}

fn line_column(input: &str, offset: usize) -> (usize, usize) {
    let bytes = input.as_bytes();
    let offset = offset.min(bytes.len());
    let mut line = 1;
    let mut line_start = 0;
    for (index, &byte) in bytes[..offset].iter().enumerate() {
        if byte == b'\n' {
            line += 1;
            line_start = index + 1;
        }
    }
    (line, offset - line_start + 1)
}

/// Keep schema-authored wording and locations while never echoing values from
/// the configuration file.
fn sanitize_toml_message(message: &str) -> String {
    let expected_after = |message: &str| {
        message
            .split_once(", expected ")
            .map(|(_, expected)| expected.to_string())
    };
    if message.starts_with("unknown field") {
        return match expected_after(message) {
            Some(expected) => format!("unknown field, expected {expected}"),
            None => "unknown field".to_string(),
        };
    }
    for prefix in ["invalid type", "invalid value", "invalid length"] {
        if message.starts_with(prefix) {
            return match expected_after(message) {
                Some(expected) => format!("{prefix}, expected {expected}"),
                None => prefix.to_string(),
            };
        }
    }
    if message.starts_with("missing field") {
        return "missing field".to_string();
    }
    if message.starts_with("duplicate field") {
        return "duplicate field".to_string();
    }
    if let Some((base, expected)) = message.split_once(", expected ") {
        return format!("{}, expected {expected}", redact_quoted(base));
    }
    redact_quoted(message)
}

fn redact_quoted(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        if ch == '`' || ch == '"' {
            let quote = ch;
            output.push(quote);
            output.push('\u{2026}');
            output.push(quote);
            let mut escaped = false;
            for next in chars.by_ref() {
                if quote == '"' && escaped {
                    escaped = false;
                    continue;
                }
                if quote == '"' && next == '\\' {
                    escaped = true;
                    continue;
                }
                if next == quote {
                    break;
                }
            }
        } else {
            output.push(ch);
        }
    }
    output
}

/// Older configurations listed battery, profile, CPU, display and idle separately.
/// Keep the battery position when possible. Never rewrite the user's file.
fn consolidate_power_modules(right: &mut Vec<String>) {
    let legacy = ["battery", "profile", "refresh_rate", "cpu", "idle"];
    if !right.iter().any(|name| name == "power")
        && let Some(slot) = legacy
            .iter()
            .find_map(|name| right.iter().position(|id| id == name))
    {
        right[slot] = "power".into();
    }
    right.retain(|name| !legacy.contains(&name.as_str()));
}

fn validate_config(config: &Config) -> Result<(), String> {
    let mut errors = Vec::new();

    if !(1..=MAX_BAR_HEIGHT).contains(&config.bar.height) {
        errors.push(format!("bar.height must be between 1 and {MAX_BAR_HEIGHT}"));
    }
    if !(1..=MAX_BUTTON_MIN_WIDTH).contains(&config.bar.button_min_width) {
        errors.push(format!(
            "bar.button_min_width must be between 1 and {MAX_BUTTON_MIN_WIDTH}"
        ));
    }
    let mut seen_modules = std::collections::BTreeSet::new();
    for module in &config.bar.right {
        if !MODULES.iter().any(|(name, _)| *name == module) {
            errors.push(format!(
                "bar.right contains an unknown module id (expected one of: {})",
                MODULES
                    .iter()
                    .map(|(name, _)| *name)
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        } else if !seen_modules.insert(module.as_str()) {
            errors.push(format!(
                "bar.right contains a duplicate module id '{module}'"
            ));
        }
    }

    if !(1..=MAX_SPEED_INTERVAL_SECONDS).contains(&config.speed.interval_seconds) {
        errors.push(format!(
            "speed.interval_seconds must be between 1 and {MAX_SPEED_INTERVAL_SECONDS}"
        ));
    }
    let mut seen_interfaces = std::collections::BTreeSet::new();
    for (index, interface) in config.speed.interfaces.iter().enumerate() {
        if let Err(reason) = validate_interface_name(interface) {
            errors.push(format!("speed.interfaces[{index}] {reason}"));
        } else if !seen_interfaces.insert(interface.as_str()) {
            errors.push(format!(
                "speed.interfaces[{index}] is a duplicate interface"
            ));
        }
    }

    for key in config.icons.keys() {
        validate_entry_key("icons", key, &mut errors);
    }
    for value in config.icons.values() {
        if value.trim().is_empty() {
            errors.push("icons contains an empty icon name".to_string());
        } else if value.chars().any(char::is_control) {
            errors.push("icons contains an icon name with a control character".to_string());
        }
    }
    for key in config.colors.keys() {
        validate_entry_key("colors", key, &mut errors);
    }
    for (name, argv) in &config.sway.launchers {
        if name.trim().is_empty()
            || argv.first().is_none_or(|a| a.trim().is_empty())
            || argv.iter().any(|arg| arg.contains(char::from(0)))
        {
            errors.push("sway.launchers must contain named, nonempty argument vectors".into());
        }
    }
    if config.sway.reserved_workspaces.contains(&0) {
        errors.push("sway.reserved_workspaces must be positive".into());
    }
    for app in &config.hidden_apps {
        if app.trim().is_empty() {
            errors.push("hidden_apps contains an empty app id".to_string());
        } else if app.chars().any(char::is_control) {
            errors.push("hidden_apps contains an app id with a control character".to_string());
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

fn validate_entry_key(section: &str, key: &str, errors: &mut Vec<String>) {
    if key.trim().is_empty() {
        errors.push(format!("{section} contains an empty key"));
    } else if key.chars().any(char::is_control) {
        errors.push(format!("{section} contains a key with a control character"));
    }
}

fn validate_interface_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("must not be empty".to_string());
    }
    if name.len() >= 16 {
        return Err("must be at most 15 bytes".to_string());
    }
    if name == "." || name == ".." {
        return Err("must not be '.' or '..'".to_string());
    }
    if name
        .chars()
        .any(|ch| ch == '/' || ch == ':' || ch.is_whitespace() || ch.is_control())
    {
        return Err("contains an invalid character".to_string());
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, Default)]
struct RunOptions {
    no_tray: bool,
}

/// Run the session until the UI asks to quit or its channels are closed.
///
/// The `ready` sender fires once exclusive startup and the control socket are
/// established so the caller can launch the UI knowing no second instance won.
pub async fn run(
    config: watch::Sender<Arc<Config>>,
    error: watch::Sender<Option<String>>,
    commands: mpsc::Sender<Command>,
    events: async_channel::Sender<UiEvent>,
    ready: oneshot::Sender<()>,
) -> Result<()> {
    let paths = Paths::from_env()?;
    let no_tray = std::env::args_os()
        .skip(1)
        .any(|arg| arg.to_str() == Some("--no-tray"));
    run_at(
        paths,
        RunOptions { no_tray },
        config,
        error,
        commands,
        events,
        ready,
    )
    .await
}

fn publish_config(sender: &watch::Sender<Arc<Config>>, config: Config) -> bool {
    let changed = {
        let current = sender.borrow();
        **current != config
    };
    if changed {
        sender.send_replace(Arc::new(config));
    }
    changed
}

fn publish_error(sender: &watch::Sender<Option<String>>, error: Option<String>) -> bool {
    let changed = {
        let current = sender.borrow();
        *current != error
    };
    if changed {
        sender.send_replace(error);
    }
    changed
}

fn combined_error(config_error: &Option<String>, watch_error: &Option<String>) -> Option<String> {
    match (config_error.as_deref(), watch_error.as_deref()) {
        (Some(config), Some(watch)) => Some(format!("{config}; {watch}")),
        (Some(config), None) => Some(config.to_string()),
        (None, Some(watch)) => Some(watch.to_string()),
        (None, None) => None,
    }
}

fn update_error(
    sender: &watch::Sender<Option<String>>,
    config_error: &Option<String>,
    watch_error: &Option<String>,
) -> bool {
    publish_error(sender, combined_error(config_error, watch_error))
}

fn reload_config_file(
    paths: &Paths,
    options: RunOptions,
    config: &watch::Sender<Arc<Config>>,
    config_error: &mut Option<String>,
) -> bool {
    match load_config(&paths.config) {
        Ok(raw) => {
            let config_value = apply_overrides(raw, options.no_tray);
            *config_error = None;
            publish_config(config, config_value)
        }
        Err(message) => {
            *config_error = Some(format!("{message} (keeping previous configuration)"));
            false
        }
    }
}

fn config_parent(config_path: &Path) -> PathBuf {
    match config_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

fn watch_ancestor(parent: &Path) -> PathBuf {
    let mut current = if parent.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        parent.to_path_buf()
    };
    loop {
        if current.is_dir() {
            return current;
        }
        match current.parent() {
            Some(next) if !next.as_os_str().is_empty() => current = next.to_path_buf(),
            _ => {
                return if current.is_absolute() {
                    PathBuf::from("/")
                } else {
                    PathBuf::from(".")
                };
            }
        }
    }
}

struct WatchState {
    parent: PathBuf,
    watched: PathBuf,
    on_parent: bool,
    error: Option<String>,
}

impl WatchState {
    fn new(config_path: &Path) -> Self {
        Self {
            parent: config_parent(config_path),
            watched: PathBuf::new(),
            on_parent: false,
            error: None,
        }
    }

    /// Arm the watcher on the config parent, or the nearest existing ancestor.
    fn rearm(&mut self, watcher: &mut RecommendedWatcher, force: bool) {
        let desired = if self.parent.is_dir() {
            self.parent.clone()
        } else {
            watch_ancestor(&self.parent)
        };
        let invalid_watched = self.watched.as_os_str().is_empty() || !self.watched.is_dir();
        if force || invalid_watched || self.watched != desired {
            if !self.watched.as_os_str().is_empty() {
                let _ = watcher.unwatch(&self.watched);
            }
            match watcher.watch(&desired, RecursiveMode::NonRecursive) {
                Ok(()) => {
                    self.watched = desired;
                    self.error = None;
                    #[cfg(test)]
                    stats::run_arm_hook(&self.parent);
                }
                Err(error) => {
                    self.watched.clear();
                    self.on_parent = false;
                    self.error = Some(format!(
                        "cannot watch configuration directory {}: {error}",
                        desired.display()
                    ));
                    return;
                }
            }
        }
        self.on_parent = self.watched == self.parent;
    }
}

#[allow(clippy::too_many_arguments)]
fn full_recheck(
    watcher: &mut RecommendedWatcher,
    watch_state: &mut WatchState,
    force_rearm: bool,
    paths: &Paths,
    options: RunOptions,
    config: &watch::Sender<Arc<Config>>,
    error: &watch::Sender<Option<String>>,
    config_error: &mut Option<String>,
    events: &async_channel::Sender<UiEvent>,
) {
    watch_state.rearm(watcher, force_rearm);
    let mut changed = false;
    if force_rearm || watch_state.on_parent {
        changed |= reload_config_file(paths, options, config, config_error);
    }
    changed |= update_error(error, config_error, &watch_state.error);
    if changed {
        let _ = events.try_send(UiEvent::Changed);
    }
}

struct ServerGuard {
    socket: PathBuf,
    _lock: File,
}

impl Drop for ServerGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}

fn ensure_runtime_dir(dir: &Path) -> Result<()> {
    let uid = current_uid()?;
    match fs::symlink_metadata(dir) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.file_type().is_dir() {
                bail!(
                    "runtime path {} is not a directory owned by this user",
                    dir.display()
                );
            }
            if metadata.uid() != uid {
                bail!(
                    "runtime directory {} is not owned by this user",
                    dir.display()
                );
            }
            if metadata.permissions().mode() & 0o077 != 0 {
                fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).with_context(|| {
                    format!("cannot secure runtime directory {}", dir.display())
                })?;
            }
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            if let Some(base) = dir.parent()
                && !base.exists()
            {
                fs::DirBuilder::new()
                    .mode(0o700)
                    .recursive(true)
                    .create(base)
                    .with_context(|| {
                        format!("cannot create runtime directory {}", base.display())
                    })?;
            }
            fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .with_context(|| format!("cannot create runtime directory {}", dir.display()))?;
            let metadata = fs::symlink_metadata(dir)
                .with_context(|| format!("cannot inspect runtime directory {}", dir.display()))?;
            if !metadata.file_type().is_dir() || metadata.uid() != uid {
                bail!(
                    "runtime directory {} is not owned by this user",
                    dir.display()
                );
            }
            fs::set_permissions(dir, fs::Permissions::from_mode(0o700))
                .with_context(|| format!("cannot secure runtime directory {}", dir.display()))?;
            Ok(())
        }
        Err(error) => Err(error)
            .with_context(|| format!("cannot inspect runtime directory {}", dir.display())),
    }
}

fn acquire_lock(lock_path: &Path) -> Result<File> {
    let lock = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(lock_path)
        .with_context(|| format!("cannot open session lock {}", lock_path.display()))?;
    fs::set_permissions(lock_path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("cannot secure session lock {}", lock_path.display()))?;
    match lock.try_lock() {
        Ok(()) => Ok(lock),
        Err(TryLockError::WouldBlock) => bail!("oniniri is already running for this session"),
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("cannot lock {}", lock_path.display()))
        }
    }
}

fn clear_stale_socket(socket: &Path) -> Result<()> {
    let uid = current_uid()?;
    let metadata = match fs::symlink_metadata(socket) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => {
            return Err(error)
                .with_context(|| format!("cannot inspect control socket {}", socket.display()));
        }
    };
    if !metadata.file_type().is_socket() {
        bail!(
            "refusing to replace non-socket path {} with the control socket",
            socket.display()
        );
    }
    if metadata.uid() != uid {
        bail!(
            "control socket {} is not owned by this user",
            socket.display()
        );
    }
    match StdUnixStream::connect(socket) {
        Ok(_) => bail!("oniniri is already running for this session"),
        Err(error)
            if matches!(
                error.kind(),
                io::ErrorKind::ConnectionRefused | io::ErrorKind::NotFound
            ) =>
        {
            fs::remove_file(socket).with_context(|| {
                format!("cannot remove stale control socket {}", socket.display())
            })?;
            Ok(())
        }
        Err(error) => Err(error)
            .with_context(|| format!("cannot probe existing control socket {}", socket.display())),
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_at(
    paths: Paths,
    options: RunOptions,
    config: watch::Sender<Arc<Config>>,
    error: watch::Sender<Option<String>>,
    commands: mpsc::Sender<Command>,
    events: async_channel::Sender<UiEvent>,
    ready: oneshot::Sender<()>,
) -> Result<()> {
    ensure_runtime_dir(&paths.runtime_dir)?;
    let lock = acquire_lock(&paths.lock())?;
    let socket = paths.socket();
    clear_stale_socket(&socket)?;
    let listener = UnixListener::bind(&socket)
        .with_context(|| format!("cannot bind control socket {}", socket.display()))?;
    let _guard = ServerGuard {
        socket: socket.clone(),
        _lock: lock,
    };
    fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("cannot secure control socket {}", socket.display()))?;

    // Capacity-one latest-value channel: bursts coalesce into a single wake
    // and can never overflow a queue. Every wake triggers a full re-arm and a
    // full config reload, including pathless rescan and watcher error notices.
    let (wake, mut wake_rx) = WakeSignal::new();
    #[cfg(test)]
    stats::register_wake(&paths.config, wake.clone());
    let wake_callback = wake.clone();
    let mut watcher = notify::recommended_watcher(move |result: notify::Result<notify::Event>| {
        wake_callback.handle(&result)
    })
    .context("cannot initialize configuration watcher")?;
    let mut watch_state = WatchState::new(&paths.config);
    watch_state.rearm(&mut watcher, true);

    // Registering the watch before the authoritative startup read closes the
    // window where a save racing with startup could be missed.
    let mut config_error = None;
    let initial = match load_config(&paths.config) {
        Ok(raw) => apply_overrides(raw, options.no_tray),
        Err(message) => {
            config_error = Some(message);
            let current = config.borrow().clone();
            apply_overrides((*current).clone(), options.no_tray)
        }
    };
    publish_config(&config, initial);
    update_error(&error, &config_error, &watch_state.error);

    let (quit_tx, mut quit_rx) = watch::channel(false);
    let semaphore = Arc::new(tokio::sync::Semaphore::new(MAX_CONTROL_CONNECTIONS));
    let mut pending: Option<tokio::time::Instant> = None;

    let _ = ready.send(());

    loop {
        if commands.is_closed() || events.is_closed() {
            break;
        }
        tokio::select! {
            _ = wait_quit(&mut quit_rx) => break,
            _ = commands.closed() => break,
            _ = events.closed() => break,
            changed = wake_rx.changed() => {
                if changed.is_err() {
                    break;
                }
                pending = Some(tokio::time::Instant::now() + DEBOUNCE);
            }
            _ = sleep_until_opt(pending), if pending.is_some() => {
                pending = None;
                full_recheck(
                    &mut watcher,
                    &mut watch_state,
                    true,
                    &paths,
                    options,
                    &config,
                    &error,
                    &mut config_error,
                    &events,
                );
            }
            _ = tokio::time::sleep(TICK), if !watch_state.on_parent => {
                // Only poll while the configuration directory is missing; an
                // active parent-directory watch never uses this timer.
                #[cfg(test)]
                {
                    stats::record_fallback_poll(&paths.config);
                }
                full_recheck(
                    &mut watcher,
                    &mut watch_state,
                    false,
                    &paths,
                    options,
                    &config,
                    &error,
                    &mut config_error,
                    &events,
                );
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, _address)) => {
                        if let Ok(permit) = semaphore.clone().try_acquire_owned() {
                            let commands = commands.clone();
                            let events = events.clone();
                            let quit_tx = quit_tx.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                handle_connection(stream, commands, events, quit_tx).await;
                            });
                        }
                    }
                    Err(_) => {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    }
                }
            }
        }
    }
    Ok(())
}

async fn wait_quit(receiver: &mut watch::Receiver<bool>) {
    loop {
        let stopped = { *receiver.borrow_and_update() };
        if stopped {
            return;
        }
        if receiver.changed().await.is_err() {
            return;
        }
    }
}

async fn sleep_until_opt(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(deadline).await,
        None => std::future::pending::<()>().await,
    }
}

async fn handle_connection(
    mut stream: UnixStream,
    commands: mpsc::Sender<Command>,
    events: async_channel::Sender<UiEvent>,
    quit_tx: watch::Sender<bool>,
) {
    let line = match tokio::time::timeout(
        SERVER_TIMEOUT,
        read_line_bounded(&mut stream, MAX_CONTROL_LINE),
    )
    .await
    {
        Ok(Ok(Some(line))) => line,
        Ok(Ok(None)) => return,
        Ok(Err(message)) => {
            let _ = tokio::time::timeout(
                SERVER_TIMEOUT,
                send_response(&mut stream, &CtlResponse::Error { message }),
            )
            .await;
            return;
        }
        Err(_) => {
            let _ = tokio::time::timeout(
                SERVER_TIMEOUT,
                send_response(
                    &mut stream,
                    &CtlResponse::Error {
                        message: "timed out waiting for control request".to_string(),
                    },
                ),
            )
            .await;
            return;
        }
    };
    let request = match parse_ctl_request(&line) {
        Ok(request) => request,
        Err(message) => {
            let _ = tokio::time::timeout(
                SERVER_TIMEOUT,
                send_response(&mut stream, &CtlResponse::Error { message }),
            )
            .await;
            return;
        }
    };
    let quit_requested = matches!(request, CtlRequest::Quit);
    let response = match dispatch_request(request, &commands, &events).await {
        Ok(()) => CtlResponse::Ok,
        Err(message) => CtlResponse::Error { message },
    };
    let _ = tokio::time::timeout(SERVER_TIMEOUT, send_response(&mut stream, &response)).await;
    if quit_requested {
        quit_tx.send_replace(true);
    }
}

async fn send_response(stream: &mut UnixStream, response: &CtlResponse) -> io::Result<()> {
    let mut payload = serde_json::to_vec(response).map_err(io::Error::other)?;
    payload.push(b'\n');
    stream.write_all(&payload).await?;
    stream.flush().await
}

async fn dispatch_request(
    request: CtlRequest,
    commands: &mpsc::Sender<Command>,
    events: &async_channel::Sender<UiEvent>,
) -> Result<(), String> {
    match request {
        CtlRequest::Panel { name } => {
            deliver_event(events, UiEvent::Panel(name.as_str().to_string())).await
        }
        CtlRequest::SplitNext => {
            deliver_command(commands, Command::new(Service::Desktop, "split-next", "")).await
        }
        CtlRequest::SplitPrevious => {
            deliver_command(
                commands,
                Command::new(Service::Desktop, "split-previous", ""),
            )
            .await
        }
        CtlRequest::Split { id } => {
            deliver_command(
                commands,
                Command::new(Service::Desktop, "split", id.to_string()),
            )
            .await
        }
        CtlRequest::Open {
            placement,
            launcher,
        } => {
            deliver_command(
                commands,
                Command::new(Service::Desktop, placement.verb(), launcher),
            )
            .await
        }
        CtlRequest::CycleWidth => {
            deliver_command(commands, Command::new(Service::Desktop, "cycle", "")).await
        }
        CtlRequest::Undo => {
            deliver_command(commands, Command::new(Service::Desktop, "undo", "")).await
        }
        CtlRequest::Scratchpad => {
            deliver_command(commands, Command::new(Service::Desktop, "scratchpad", "")).await
        }
        CtlRequest::Overview => {
            deliver_command(commands, Command::new(Service::Desktop, "overview", "")).await
        }
        CtlRequest::Quit => {
            let _ = tokio::time::timeout(DELIVERY_TIMEOUT, events.send(UiEvent::Quit)).await;
            Ok(())
        }
    }
}

async fn deliver_command(commands: &mpsc::Sender<Command>, command: Command) -> Result<(), String> {
    match tokio::time::timeout(DELIVERY_TIMEOUT, commands.send(command)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err("oniniri command channel is closed".to_string()),
        Err(_) => Err("timed out delivering command to oniniri".to_string()),
    }
}

async fn deliver_event(
    events: &async_channel::Sender<UiEvent>,
    event: UiEvent,
) -> Result<(), String> {
    match tokio::time::timeout(DELIVERY_TIMEOUT, events.send(event)).await {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) => Err("oniniri event channel is closed".to_string()),
        Err(_) => Err("timed out delivering event to oniniri".to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::task::JoinHandle;

    fn paths_in(dir: &TempDir) -> Paths {
        Paths {
            config: dir.path().join("config").join("config.toml"),
            runtime_dir: dir.path().join("runtime"),
        }
    }

    fn write_config(paths: &Paths, text: &str) {
        if let Some(parent) = paths.config.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&paths.config, text).unwrap();
    }

    struct Running {
        _dir: TempDir,
        paths: Paths,
        cfg_rx: watch::Receiver<Arc<Config>>,
        err_rx: watch::Receiver<Option<String>>,
        cmd_rx: mpsc::Receiver<Command>,
        ev_rx: async_channel::Receiver<UiEvent>,
        handle: Option<JoinHandle<Result<()>>>,
    }

    impl Drop for Running {
        fn drop(&mut self) {
            if let Some(handle) = &self.handle {
                handle.abort();
            }
        }
    }

    impl Running {
        async fn quit(mut self) {
            dispatch_cli(Cli::Ctl(CtlRequest::Quit), &self.paths, &mut Vec::new()).unwrap();
            let result = tokio::time::timeout(Duration::from_secs(5), self.handle.take().unwrap())
                .await
                .expect("server did not stop")
                .expect("server task panicked");
            result.expect("server returned an error");
            assert!(
                !self.paths.socket().exists(),
                "control socket was not removed"
            );
        }
    }

    async fn start_server(options: RunOptions, config_text: Option<&str>) -> Running {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);
        if let Some(text) = config_text {
            write_config(&paths, text);
        }
        let (cfg_tx, cfg_rx) = watch::channel(Arc::new(Config::default()));
        let (err_tx, err_rx) = watch::channel(None);
        let (cmd_tx, cmd_rx) = mpsc::channel(32);
        let (ev_tx, ev_rx) = async_channel::bounded(64);
        let (ready_tx, ready_rx) = oneshot::channel();
        let handle = tokio::spawn(run_at(
            paths.clone(),
            options,
            cfg_tx.clone(),
            err_tx.clone(),
            cmd_tx.clone(),
            ev_tx.clone(),
            ready_tx,
        ));
        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("server startup timed out")
            .expect("server failed before becoming ready");
        Running {
            _dir: dir,
            paths,
            cfg_rx,
            err_rx,
            cmd_rx,
            ev_rx,
            handle: Some(handle),
        }
    }

    async fn wait_config(
        rx: &mut watch::Receiver<Arc<Config>>,
        predicate: impl Fn(&Config) -> bool,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                {
                    let current = rx.borrow_and_update();
                    if predicate(&current) {
                        return;
                    }
                }
                rx.changed().await.expect("config sender dropped");
            }
        })
        .await
        .expect("timed out waiting for config update");
    }

    async fn wait_error(
        rx: &mut watch::Receiver<Option<String>>,
        predicate: impl Fn(Option<&str>) -> bool,
    ) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                {
                    let current = rx.borrow_and_update();
                    if predicate(current.as_deref()) {
                        return;
                    }
                }
                rx.changed().await.expect("error sender dropped");
            }
        })
        .await
        .expect("timed out waiting for error update");
    }

    async fn next_command(rx: &mut mpsc::Receiver<Command>) -> Command {
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("timed out waiting for command")
            .expect("command channel closed")
    }

    async fn next_event(rx: &mut async_channel::Receiver<UiEvent>) -> UiEvent {
        tokio::time::timeout(Duration::from_secs(3), rx.recv())
            .await
            .expect("timed out waiting for event")
            .expect("event channel closed")
    }

    async fn raw_request(socket: &Path, payload: &[u8]) -> Option<String> {
        let mut stream = UnixStream::connect(socket).await.unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            stream.write_all(payload).await.unwrap();
            stream.flush().await.unwrap();
            let mut response = Vec::new();
            let mut chunk = [0u8; 256];
            loop {
                match stream.read(&mut chunk).await {
                    Ok(0) => break,
                    Ok(count) => {
                        response.extend_from_slice(&chunk[..count]);
                        if response.contains(&b'\n') {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            if response.is_empty() {
                None
            } else {
                Some(String::from_utf8_lossy(&response).into_owned())
            }
        })
        .await
        .expect("timed out reading raw response")
    }

    #[test]
    fn mode_is_public() {
        assert_eq!(Mode::Check, Mode::Check);
        assert_ne!(Mode::Run, Mode::Control);
    }

    #[test]
    fn run_future_is_send() {
        fn assert_send<T: Send>(_: &T) {}
        let (cfg_tx, _cfg_rx) = watch::channel(Arc::new(Config::default()));
        let (err_tx, _err_rx) = watch::channel(None);
        let (cmd_tx, _cmd_rx) = mpsc::channel(1);
        let (ev_tx, _ev_rx) = async_channel::bounded(1);
        let (ready_tx, _ready_rx) = oneshot::channel();
        let future = run(cfg_tx, err_tx, cmd_tx, ev_tx, ready_tx);
        assert_send(&future);
    }

    #[test]
    fn parse_cli_accepts_documented_forms() {
        let strings =
            |args: &[&str]| -> Vec<String> { args.iter().map(|arg| arg.to_string()).collect() };
        assert_eq!(
            parse_cli(&strings(&[])).unwrap(),
            Cli::Run { no_tray: false }
        );
        assert_eq!(
            parse_cli(&strings(&["--no-tray"])).unwrap(),
            Cli::Run { no_tray: true }
        );
        assert_eq!(
            parse_cli(&strings(&["check"])).unwrap(),
            Cli::Check { no_tray: false }
        );
        assert_eq!(
            parse_cli(&strings(&["check", "--no-tray"])).unwrap(),
            Cli::Check { no_tray: true }
        );
        assert_eq!(parse_cli(&strings(&["--help"])).unwrap(), Cli::Help);
        assert_eq!(parse_cli(&strings(&["-h"])).unwrap(), Cli::Help);
        assert_eq!(parse_cli(&strings(&["ctl", "--help"])).unwrap(), Cli::Help);
        assert_eq!(
            parse_cli(&strings(&["ctl", "panel", "calendar"])).unwrap(),
            Cli::Ctl(CtlRequest::Panel {
                name: PanelName::Calendar
            })
        );
        assert_eq!(
            parse_cli(&strings(&["ctl", "split", "next"])).unwrap(),
            Cli::Ctl(CtlRequest::SplitNext)
        );
        assert_eq!(
            parse_cli(&strings(&["ctl", "split", "previous"])).unwrap(),
            Cli::Ctl(CtlRequest::SplitPrevious)
        );
        assert_eq!(
            parse_cli(&strings(&["ctl", "split", "42"])).unwrap(),
            Cli::Ctl(CtlRequest::Split { id: 42 })
        );
        assert_eq!(
            parse_cli(&strings(&["ctl", "cycle-width"])).unwrap(),
            Cli::Ctl(CtlRequest::CycleWidth)
        );
        assert_eq!(
            parse_cli(&strings(&["ctl", "quit"])).unwrap(),
            Cli::Ctl(CtlRequest::Quit)
        );
        assert_eq!(
            parse_cli(&strings(&["ctl", "undo"])).unwrap(),
            Cli::Ctl(CtlRequest::Undo)
        );
        assert_eq!(
            parse_cli(&strings(&["ctl", "scratchpad"])).unwrap(),
            Cli::Ctl(CtlRequest::Scratchpad)
        );
        assert_eq!(
            parse_cli(&strings(&["ctl", "overview"])).unwrap(),
            Cli::Ctl(CtlRequest::Overview)
        );
    }

    #[test]
    fn parse_cli_rejects_invalid_arguments() {
        let strings =
            |args: &[&str]| -> Vec<String> { args.iter().map(|arg| arg.to_string()).collect() };
        for args in [
            &["--bogus"][..],
            &["extra"][..],
            &["--no-tray", "extra"][..],
            &["check", "extra"][..],
            &["ctl"][..],
            &["ctl", "bogus"][..],
            &["ctl", "panel"][..],
            &["ctl", "panel", "bogus"][..],
            &["ctl", "panel", "audio", "extra"][..],
            &["ctl", "split"][..],
            &["ctl", "split", "0"][..],
            &["ctl", "split", "-1"][..],
            &["ctl", "split", "abc"][..],
            &["ctl", "split", "99999999999999999999999999"][..],
            &["ctl", "split", "next", "extra"][..],
            &["ctl", "cycle-width", "extra"][..],
            &["ctl", "undo", "extra"][..],
        ] {
            assert!(
                parse_cli(&strings(args)).is_err(),
                "expected {args:?} to be rejected"
            );
        }
    }

    #[test]
    fn help_documents_commands_and_flags() {
        for needle in [
            "--no-tray",
            "--help",
            "oniniri check",
            "oniniri ctl panel NAME",
            "oniniri ctl split next",
            "oniniri ctl split previous",
            "oniniri ctl split ID",
            "oniniri ctl cycle-width",
            "oniniri ctl quit",
            "oniniri ctl undo",
            "oniniri ctl scratchpad",
            "oniniri ctl overview",
            "main, audio, network, bluetooth, brightness, power, calendar",
        ] {
            assert!(USAGE.contains(needle), "usage is missing {needle:?}");
        }
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);
        let mut out = Vec::new();
        assert_eq!(dispatch_cli(Cli::Help, &paths, &mut out).unwrap(), None);
        assert_eq!(String::from_utf8(out).unwrap(), USAGE);
    }

    #[test]
    fn panel_names_cover_all_documented_panels() {
        for name in [
            "main",
            "audio",
            "network",
            "bluetooth",
            "brightness",
            "power",
            "calendar",
        ] {
            let panel = PanelName::parse(name).unwrap();
            assert_eq!(panel.as_str(), name);
        }
        assert_eq!(PanelName::parse("cpu").unwrap(), PanelName::Power);
        for alias in ["wifi", "mobile"] {
            assert_eq!(PanelName::parse(alias).unwrap(), PanelName::Network);
            let legacy = format!(r#"{{"cmd":"panel","name":"{alias}"}}"#);
            assert_eq!(
                serde_json::from_str::<CtlRequest>(&legacy).unwrap(),
                CtlRequest::Panel {
                    name: PanelName::Network
                }
            );
        }
        assert!(PanelName::parse("Audio").is_err());
    }

    #[test]
    fn old_power_modules_collapse_to_one_without_altering_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);
        for right in [
            r#""cpu","tray","profile","refresh_rate","battery","clock""#,
            r#""battery","tray","power","clock","cpu""#,
            r#""tray","refresh_rate","clock""#,
            r#""tray","cpu","clock""#,
            r#""tray","idle","clock""#,
            r#""idle","tray","power","clock""#,
        ] {
            let text = format!("[bar]\nright = [{right}]\n");
            write_config(&paths, &text);
            let cfg = load_config(&paths.config).unwrap();
            assert_eq!(cfg.bar.right, ["tray", "power", "clock"]);
            assert_eq!(std::fs::read_to_string(&paths.config).unwrap(), text);
        }
        write_config(
            &paths,
            r#"[bar]
right = ["power", "power"]"#,
        );
        assert!(load_config(&paths.config).is_err());
    }

    #[test]
    fn resolves_paths_from_environment_values() {
        let config = resolve_config_path(
            Some(OsStr::new("/run/config")),
            Some(OsStr::new("/home/user")),
        )
        .unwrap();
        assert_eq!(config, PathBuf::from("/run/config/oniniri/config.toml"));
        let relative_ignored =
            resolve_config_path(Some(OsStr::new("rel")), Some(OsStr::new("/home/user"))).unwrap();
        assert_eq!(
            relative_ignored,
            PathBuf::from("/home/user/.config/oniniri/config.toml")
        );
        assert!(resolve_config_path(None, None).is_err());
        assert_eq!(
            resolve_runtime_dir(Some(OsStr::new("/run/user/1000")), 1000),
            PathBuf::from("/run/user/1000/oniniri")
        );
        assert_eq!(
            resolve_runtime_dir(Some(OsStr::new("relative")), 1000),
            std::env::temp_dir().join("oniniri-1000")
        );
    }

    #[test]
    fn defaults_are_valid() {
        validate_config(&Config::default()).unwrap();
    }

    #[test]
    fn sway_open_uses_named_launchers_only() {
        let strings =
            |args: &[&str]| -> Vec<String> { args.iter().map(|arg| arg.to_string()).collect() };
        for (position, placement) in [
            ("beside", Placement::Beside),
            ("below", Placement::Below),
            ("alone", Placement::Alone),
        ] {
            assert_eq!(
                parse_cli(&strings(&["ctl", "open", position])).unwrap(),
                Cli::Ctl(CtlRequest::Open {
                    placement,
                    launcher: "terminal".into()
                })
            );
            let named = CtlRequest::Open {
                placement,
                launcher: "editor".into(),
            };
            assert_eq!(
                parse_cli(&strings(&["ctl", "open", position, "editor"])).unwrap(),
                Cli::Ctl(named.clone())
            );
            assert_eq!(
                parse_ctl_request(&serde_json::to_vec(&named).unwrap()).unwrap(),
                named
            );
        }
        for args in [
            &["ctl", "open"][..],
            &["ctl", "open", "somewhere"],
            &["ctl", "open", "below", "app", "extra"],
        ] {
            assert!(parse_cli(&strings(args)).is_err());
        }
        let mut c = Config::default();
        c.sway.launchers.insert("app".into(), vec![]);
        assert!(validate_config(&c).is_err());
    }

    #[test]
    fn example_and_defaults_keep_the_device_controls_together() {
        let example: Config = toml::from_str(include_str!("../examples/config.toml")).unwrap();
        let right = Config::default().bar.right;
        assert_eq!(example.bar.right, right);
        assert!(right.windows(6).any(|group| {
            group
                == [
                    "tray",
                    "sound",
                    "bluetooth",
                    "network",
                    "brightness",
                    "power",
                ]
        }));
    }

    #[test]
    fn rejects_invalid_module_ids() {
        let mut config = Config::default();
        config.bar.right.push("bogus".to_string());
        let error = validate_config(&config).unwrap_err();
        assert!(error.contains("unknown module id"), "{error}");
        assert!(!error.contains("bogus"), "{error}");

        let mut config = Config::default();
        config.bar.right.push("clock".to_string());
        let error = validate_config(&config).unwrap_err();
        assert!(error.contains("duplicate module id 'clock'"), "{error}");
    }

    #[test]
    fn rejects_invalid_config_values() {
        let mut config = Config::default();
        config.bar.height = 0;
        assert!(validate_config(&config).unwrap_err().contains("bar.height"));
        config.bar.height = MAX_BAR_HEIGHT + 1;
        assert!(validate_config(&config).unwrap_err().contains("bar.height"));

        let mut config = Config::default();
        config.bar.button_min_width = 0;
        assert!(
            validate_config(&config)
                .unwrap_err()
                .contains("bar.button_min_width")
        );

        let mut config = Config::default();
        config.speed.interval_seconds = 0;
        assert!(
            validate_config(&config)
                .unwrap_err()
                .contains("speed.interval_seconds")
        );

        for bad in [
            "",
            "this-name-is-way-too-long",
            "bad/name",
            "bad:name",
            "bad name",
            "..",
        ] {
            let mut config = Config::default();
            config.speed.interfaces.push(bad.to_string());
            let error = validate_config(&config).unwrap_err();
            assert!(error.contains("speed.interfaces"), "for {bad:?}: {error}");
        }

        let mut config = Config::default();
        config.speed.interfaces = vec!["eth0".into(), "eth0".into()];
        assert!(validate_config(&config).unwrap_err().contains("duplicate"));

        let mut config = Config::default();
        config.hidden_apps.push("   ".to_string());
        assert!(
            validate_config(&config)
                .unwrap_err()
                .contains("hidden_apps")
        );

        let mut config = Config::default();
        config.icons.insert("app".to_string(), String::new());
        assert!(validate_config(&config).unwrap_err().contains("icons"));

        let mut config = Config::default();
        config.colors.insert(String::new(), 0xffffff);
        assert!(validate_config(&config).unwrap_err().contains("colors"));
    }

    #[test]
    fn parses_full_config_and_rejects_unknown_fields() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);
        write_config(
            &paths,
            r#"
hidden_apps = ["niri.f1.ghostty"]

[bar]
height = 32
button_min_width = 90
right = ["idle", "clock", "speed"]

[speed]
interval_seconds = 5
interfaces = ["eth0", "wlan0"]

[icons]
firefox = "firefox"

[colors]
clock = 0x000000
"#,
        );
        let config = load_config(&paths.config).unwrap();
        assert_eq!(config.bar.height, 32);
        assert_eq!(config.bar.button_min_width, 90);
        assert_eq!(config.bar.right, vec!["power", "clock", "speed"]);
        assert_eq!(
            config.icons.get("firefox").map(String::as_str),
            Some("firefox")
        );
        assert_eq!(config.colors.get("clock"), Some(&0));

        write_config(&paths, "[bar]\nunknown = 1\n");
        let error = load_config(&paths.config).unwrap_err();
        assert!(error.contains("invalid configuration"), "{error}");
    }

    #[test]
    fn missing_config_uses_defaults_and_large_config_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);
        assert_eq!(load_config(&paths.config).unwrap(), Config::default());

        write_config(&paths, &"#".repeat(MAX_CONFIG_BYTES as usize + 1));
        let error = load_config(&paths.config).unwrap_err();
        assert!(error.contains("too large"), "{error}");
    }

    #[test]
    fn no_tray_override_removes_tray_and_preserves_other_modules() {
        let config = Config::default();
        assert!(config.bar.right.iter().any(|module| module == "tray"));
        let config = apply_overrides(config, true);
        assert!(!config.bar.right.iter().any(|module| module == "tray"));
        assert!(config.bar.right.iter().any(|module| module == "clock"));
        let config = apply_overrides(config, true);
        assert!(!config.bar.right.iter().any(|module| module == "tray"));
    }

    #[test]
    fn check_command_validates_without_network_or_socket() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);
        write_config(&paths, "[bar]\nheight = 30\n");
        let mut out = Vec::new();
        assert_eq!(
            dispatch_cli(Cli::Check { no_tray: false }, &paths, &mut out).unwrap(),
            None
        );
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("ok"), "{rendered}");

        write_config(&paths, "[bar]\nheight = 0\n");
        let error = dispatch_cli(Cli::Check { no_tray: false }, &paths, &mut Vec::new())
            .unwrap_err()
            .to_string();
        assert!(error.contains("bar.height"), "{error}");
    }

    #[test]
    fn prepare_run_rejects_live_server_and_returns_config() {
        // The live-server branch is also covered by the async lifecycle test.
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);
        write_config(&paths, "[bar]\nright = [\"tray\", \"clock\"]\n");
        let config = dispatch_cli(Cli::Run { no_tray: true }, &paths, &mut Vec::new())
            .unwrap()
            .unwrap();
        assert_eq!(config.bar.right, vec!["clock"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ctl_panel_and_desktop_actions_and_quit() {
        let mut running = start_server(RunOptions::default(), None).await;
        let socket = running.paths.socket();

        dispatch_cli(
            Cli::Ctl(CtlRequest::Panel {
                name: PanelName::Audio,
            }),
            &running.paths,
            &mut Vec::new(),
        )
        .unwrap();
        match next_event(&mut running.ev_rx).await {
            UiEvent::Panel(name) => assert_eq!(name, "audio"),
            other => panic!("unexpected event: {other:?}"),
        }

        for (request, verb, target) in [
            (CtlRequest::SplitNext, "split-next", ""),
            (CtlRequest::SplitPrevious, "split-previous", ""),
            (CtlRequest::Split { id: 77 }, "split", "77"),
            (CtlRequest::CycleWidth, "cycle", ""),
            (CtlRequest::Undo, "undo", ""),
            (CtlRequest::Scratchpad, "scratchpad", ""),
            (CtlRequest::Overview, "overview", ""),
        ] {
            dispatch_cli(Cli::Ctl(request), &running.paths, &mut Vec::new()).unwrap();
            let command = next_command(&mut running.cmd_rx).await;
            assert_eq!(command.service, Service::Desktop);
            assert_eq!(command.verb, verb);
            assert_eq!(command.target, target);
            assert_eq!(command.value, 0);
            assert!(command.input.is_empty());
        }

        // A live server must also be detected by the normal-start path.
        let error = dispatch_cli(Cli::Run { no_tray: false }, &running.paths, &mut Vec::new())
            .unwrap_err()
            .to_string();
        assert!(error.contains("already running"), "{error}");

        running.quit().await;
        assert!(!socket.exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ctl_quit_sends_quit_event() {
        let mut running = start_server(RunOptions::default(), None).await;
        dispatch_cli(Cli::Ctl(CtlRequest::Quit), &running.paths, &mut Vec::new()).unwrap();
        match next_event(&mut running.ev_rx).await {
            UiEvent::Quit => {}
            other => panic!("unexpected event: {other:?}"),
        }
        let result = tokio::time::timeout(Duration::from_secs(5), running.handle.take().unwrap())
            .await
            .expect("server did not stop")
            .expect("server panicked");
        result.unwrap();
        assert!(!running.paths.socket().exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ctl_reports_not_running() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);
        let error = dispatch_cli(Cli::Ctl(CtlRequest::Quit), &paths, &mut Vec::new())
            .unwrap_err()
            .to_string();
        assert!(error.contains("not running"), "{error}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn second_instance_fails_and_stale_socket_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);
        ensure_runtime_dir(&paths.runtime_dir).unwrap();
        // Bind and drop a listener to leave a stale socket file behind.
        {
            let _stale = std::os::unix::net::UnixListener::bind(paths.socket()).unwrap();
        }
        assert!(paths.socket().exists());

        let (cfg_tx, _cfg_rx) = watch::channel(Arc::new(Config::default()));
        let (err_tx, _err_rx) = watch::channel(None);
        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let (ev_tx, _ev_rx) = async_channel::bounded(8);
        let (ready_tx, ready_rx) = oneshot::channel();
        let handle = tokio::spawn(run_at(
            paths.clone(),
            RunOptions::default(),
            cfg_tx.clone(),
            err_tx.clone(),
            cmd_tx.clone(),
            ev_tx.clone(),
            ready_tx,
        ));
        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("startup timed out")
            .expect("startup failed");
        assert_eq!(
            fs::symlink_metadata(paths.socket())
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let (cfg2, _cfg2_rx) = watch::channel(Arc::new(Config::default()));
        let (err2, _err2_rx) = watch::channel(None);
        let (cmd2, _cmd2_rx) = mpsc::channel(8);
        let (ev2, _ev2_rx) = async_channel::bounded(8);
        let (ready2, ready2_rx) = oneshot::channel();
        let error = run_at(
            paths.clone(),
            RunOptions::default(),
            cfg2,
            err2,
            cmd2,
            ev2,
            ready2,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("already running"), "{error}");
        assert!(
            ready2_rx.await.is_err(),
            "second instance should not signal ready"
        );

        dispatch_cli(Cli::Ctl(CtlRequest::Quit), &paths, &mut Vec::new()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("server did not stop")
            .expect("server panicked");
        result.unwrap();
        assert!(!paths.socket().exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refuses_to_replace_non_socket_path() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);
        ensure_runtime_dir(&paths.runtime_dir).unwrap();
        fs::write(paths.socket(), b"precious").unwrap();
        let (cfg_tx, _cfg_rx) = watch::channel(Arc::new(Config::default()));
        let (err_tx, _err_rx) = watch::channel(None);
        let (cmd_tx, _cmd_rx) = mpsc::channel(1);
        let (ev_tx, _ev_rx) = async_channel::bounded(1);
        let (ready_tx, _ready_rx) = oneshot::channel();
        let error = run_at(
            paths.clone(),
            RunOptions::default(),
            cfg_tx,
            err_tx,
            cmd_tx,
            ev_tx,
            ready_tx,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("non-socket"), "{error}");
        assert_eq!(fs::read(paths.socket()).unwrap(), b"precious");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rejects_malformed_and_unknown_control_requests() {
        let mut running = start_server(RunOptions::default(), None).await;
        let socket = running.paths.socket();

        for payload in [
            "not json\n".to_string(),
            "{\"cmd\":\"exec\",\"argv\":[\"sh\"]}\n".to_string(),
            "{\"cmd\":\"panel\",\"name\":\"bogus\"}\n".to_string(),
            "{\"cmd\":\"split\",\"id\":0}\n".to_string(),
            "{\"cmd\":\"split\",\"id\":\"next\"}\n".to_string(),
            "{\"cmd\":\"panel\",\"name\":\"audio\",\"extra\":1}\n".to_string(),
            "{\"cmd\":\"overview\",\"extra\":1}\n".to_string(),
            "{\"cmd\":\"unknown\"}\n".to_string(),
        ] {
            let response = raw_request(&socket, payload.as_bytes()).await.unwrap();
            let parsed: CtlResponse = serde_json::from_str(response.trim()).unwrap();
            assert!(
                matches!(parsed, CtlResponse::Error { .. }),
                "payload {payload:?} produced {parsed:?}"
            );
        }

        // Oversized frames are rejected without taking the server down.
        let oversized = format!("{}\n", "x".repeat(MAX_CONTROL_LINE + 100));
        let _ = raw_request(&socket, oversized.as_bytes()).await;

        dispatch_cli(
            Cli::Ctl(CtlRequest::Panel {
                name: PanelName::Main,
            }),
            &running.paths,
            &mut Vec::new(),
        )
        .unwrap();
        match next_event(&mut running.ev_rx).await {
            UiEvent::Panel(name) => assert_eq!(name, "main"),
            other => panic!("unexpected event: {other:?}"),
        }
        running.quit().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hot_reload_valid_invalid_and_last_good() {
        let mut running = start_server(
            RunOptions::default(),
            Some("[bar]\nheight = 31\nright = [\"clock\"]\n"),
        )
        .await;
        assert_eq!(running.cfg_rx.borrow().bar.height, 31);

        write_config(&running.paths, "[bar]\nheight = 32\nright = [\"clock\"]\n");
        wait_config(&mut running.cfg_rx, |config| config.bar.height == 32).await;

        write_config(&running.paths, "[bar]\nheight = 0\n");
        wait_error(&mut running.err_rx, |error| {
            error.is_some_and(|message| {
                message.contains("bar.height") && message.contains("keeping previous configuration")
            })
        })
        .await;
        assert_eq!(
            running.cfg_rx.borrow().bar.height,
            32,
            "invalid config must keep the last good value"
        );

        // Atomic rename save, as used by editors.
        let temp = running.paths.config.with_extension("toml.tmp");
        fs::write(&temp, "[bar]\nheight = 33\nright = [\"clock\"]\n").unwrap();
        fs::rename(&temp, &running.paths.config).unwrap();
        wait_config(&mut running.cfg_rx, |config| config.bar.height == 33).await;
        wait_error(&mut running.err_rx, |error| error.is_none()).await;
        running.quit().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_tray_is_applied_on_reload() {
        let mut running = start_server(
            RunOptions { no_tray: true },
            Some("[bar]\nheight = 31\nright = [\"tray\", \"clock\"]\n"),
        )
        .await;
        assert_eq!(running.cfg_rx.borrow().bar.right, vec!["clock"]);

        write_config(
            &running.paths,
            "[bar]\nheight = 44\nright = [\"clock\", \"tray\"]\n",
        );
        wait_config(&mut running.cfg_rx, |config| config.bar.height == 44).await;
        assert_eq!(running.cfg_rx.borrow().bar.right, vec!["clock"]);
        running.quit().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watches_missing_config_directory_until_created() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);
        // config/ does not exist yet; the watcher must fall back to an ancestor.
        let (cfg_tx, mut cfg_rx) = watch::channel(Arc::new(Config::default()));
        let (err_tx, _err_rx) = watch::channel(None);
        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let (ev_tx, _ev_rx) = async_channel::bounded(8);
        let (ready_tx, ready_rx) = oneshot::channel();
        let handle = tokio::spawn(run_at(
            paths.clone(),
            RunOptions::default(),
            cfg_tx,
            err_tx,
            cmd_tx,
            ev_tx,
            ready_tx,
        ));
        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("startup timed out")
            .expect("startup failed");

        write_config(&paths, "[bar]\nheight = 47\n");
        wait_config(&mut cfg_rx, |config| config.bar.height == 47).await;

        dispatch_cli(Cli::Ctl(CtlRequest::Quit), &paths, &mut Vec::new()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("server did not stop")
            .expect("server panicked");
        result.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closes_socket_when_ui_channels_shutdown() {
        let mut running = start_server(RunOptions::default(), None).await;
        running.cmd_rx.close();
        running.ev_rx.close();
        let result = tokio::time::timeout(Duration::from_secs(5), running.handle.take().unwrap())
            .await
            .expect("server did not stop after channels closed")
            .expect("server panicked");
        result.unwrap();
        assert!(!running.paths.socket().exists());
    }

    #[test]
    fn wire_requests_round_trip() {
        for request in [
            CtlRequest::Panel {
                name: PanelName::Brightness,
            },
            CtlRequest::SplitNext,
            CtlRequest::SplitPrevious,
            CtlRequest::Split { id: 9 },
            CtlRequest::CycleWidth,
            CtlRequest::Undo,
            CtlRequest::Scratchpad,
            CtlRequest::Overview,
            CtlRequest::Quit,
        ] {
            let encoded = serde_json::to_string(&request).unwrap();
            let decoded: CtlRequest = serde_json::from_str(&encoded).unwrap();
            assert_eq!(decoded, request);
        }
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watcher_burst_coalesces_and_full_recheck_applies_final_state() {
        let mut running = start_server(
            RunOptions::default(),
            Some("[bar]\nheight = 31\nright = [\"clock\"]\n"),
        )
        .await;
        let initial_loads = stats::snapshot(&running.paths.config).0;
        // Many rapid writes plus an invalid intermediate state exercise the
        // coalesced wake path; the final full recheck must observe the last
        // file contents and clear any transient error.
        for index in 0..192u32 {
            if index % 3 == 0 {
                fs::write(
                    &running.paths.config,
                    format!("[bar]\nheight = 0\n# burst {index}\n"),
                )
                .unwrap();
            } else {
                fs::write(
                    &running.paths.config,
                    format!("[bar]\nheight = {}\nright = [\"clock\"]\n", 32 + index % 40),
                )
                .unwrap();
            }
        }
        write_config(
            &running.paths,
            "[bar]\nheight = 64\nright = [\"clock\", \"speed\"]\n",
        );
        wait_config(&mut running.cfg_rx, |config| {
            config.bar.height == 64 && config.bar.right == ["clock", "speed"]
        })
        .await;
        wait_error(&mut running.err_rx, |error| error.is_none()).await;
        let final_loads = stats::snapshot(&running.paths.config).0;
        assert!(
            final_loads > initial_loads,
            "burst did not trigger a reload"
        );
        assert!(
            final_loads - initial_loads < 192,
            "burst should coalesce into full rechecks, not one reload per write"
        );
        running.quit().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_fallback_poll_when_parent_watch_is_active() {
        let mut running = start_server(
            RunOptions::default(),
            Some("[bar]\nheight = 31\nright = [\"clock\"]\n"),
        )
        .await;
        let (loads_before, polls_before) = stats::snapshot(&running.paths.config);
        tokio::time::sleep(TICK * 2 + Duration::from_millis(150)).await;
        let (loads_after_idle, polls_after_idle) = stats::snapshot(&running.paths.config);
        assert_eq!(
            polls_after_idle, polls_before,
            "parent-directory watch must not poll on a timer"
        );
        assert_eq!(
            loads_after_idle, loads_before,
            "idle session must not reload config on a timer"
        );

        write_config(&running.paths, "[bar]\nheight = 45\nright = [\"clock\"]\n");
        wait_config(&mut running.cfg_rx, |config| config.bar.height == 45).await;
        let (loads_after_write, polls_after_write) = stats::snapshot(&running.paths.config);
        assert!(loads_after_write > loads_after_idle);
        assert_eq!(
            polls_after_write, polls_before,
            "event-driven reload must not fall back to polling"
        );
        running.quit().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fallback_polling_runs_only_while_config_dir_missing() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);
        // Parent directory is absent, so the watcher starts on an ancestor.
        let (cfg_tx, mut cfg_rx) = watch::channel(Arc::new(Config::default()));
        let (err_tx, _err_rx) = watch::channel(None);
        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let (ev_tx, _ev_rx) = async_channel::bounded(8);
        let (ready_tx, ready_rx) = oneshot::channel();
        let handle = tokio::spawn(run_at(
            paths.clone(),
            RunOptions::default(),
            cfg_tx,
            err_tx,
            cmd_tx,
            ev_tx,
            ready_tx,
        ));
        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("startup timed out")
            .expect("startup failed");
        let (_, polls_before) = stats::snapshot(&paths.config);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if stats::snapshot(&paths.config).1 > polls_before {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("missing config directory should poll for its creation");

        write_config(&paths, "[bar]\nheight = 41\n");
        wait_config(&mut cfg_rx, |config| config.bar.height == 41).await;
        let (_, polls_after_parent) = stats::snapshot(&paths.config);
        tokio::time::sleep(TICK * 2).await;
        assert_eq!(
            stats::snapshot(&paths.config).1,
            polls_after_parent,
            "polling must stop once the config parent is watched"
        );

        dispatch_cli(Cli::Ctl(CtlRequest::Quit), &paths, &mut Vec::new()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("server did not stop")
            .expect("server panicked");
        result.unwrap();
    }

    #[test]
    fn invalid_config_errors_do_not_echo_file_contents() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);

        for (text, secret, expected) in [
            (
                "[bar]\nheight = \"TOP-SECRET-VALUE\"\n",
                "TOP-SECRET-VALUE",
                "invalid type",
            ),
            (
                "[bar]\nTOP_SECRET_FIELD = 1\n",
                "TOP_SECRET_FIELD",
                "unknown field",
            ),
            (
                "not toml TOP-SECRET-SYNTAX\n",
                "TOP-SECRET-SYNTAX",
                "line 1",
            ),
            (
                "[bar]\nheight = 999999999999999999999999999\n",
                "999999999999999999999999999",
                "invalid",
            ),
            (
                "[bar]\nright = [\"TOP-SECRET-MODULE\"]\n",
                "TOP-SECRET-MODULE",
                "module id",
            ),
            (
                "[speed]\ninterfaces = [\"TOP-SECRET-IFACE\"]\n",
                "TOP-SECRET-IFACE",
                "speed.interfaces",
            ),
            (
                "hidden_apps = [\"TOP-SECRET-APP\\u0007\"]\n",
                "TOP-SECRET-APP",
                "hidden_apps",
            ),
            (
                "[icons]\n\"TOP-SECRET-ICON\\u0007\" = \"value\"\n",
                "TOP-SECRET-ICON",
                "icons",
            ),
            (
                "[icons]\nicon = \"TOP-SECRET-ICON-VALUE\\u0007\"\n",
                "TOP-SECRET-ICON-VALUE",
                "icons",
            ),
            (
                "[colors]\n\"TOP-SECRET-COLOR\\u0007\" = 1\n",
                "TOP-SECRET-COLOR",
                "colors",
            ),
        ] {
            write_config(&paths, text);
            let error = load_config(&paths.config).unwrap_err();
            assert!(
                !error.contains(secret),
                "error for {text:?} echoed file contents: {error}"
            );
            assert!(
                !error.contains("TOP-SECRET"),
                "error for {text:?} leaked secret text: {error}"
            );
            assert!(
                error.contains(expected),
                "error for {text:?} lost context {expected:?}: {error}"
            );
            assert!(
                error.contains(&paths.config.display().to_string()),
                "error missing config path: {error}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reload_error_does_not_echo_config_contents() {
        let mut running = start_server(
            RunOptions::default(),
            Some("[bar]\nheight = 33\nright = [\"clock\"]\n"),
        )
        .await;
        write_config(&running.paths, "[bar]\nheight = \"TOP-SECRET-RELOAD\"\n");
        wait_error(&mut running.err_rx, |error| {
            error.is_some_and(|message| message.contains("invalid configuration"))
        })
        .await;
        let message = running.err_rx.borrow().clone().unwrap();
        assert!(
            !message.contains("TOP-SECRET-RELOAD"),
            "reload error echoed config contents: {message}"
        );
        assert!(
            message.contains("keeping previous configuration"),
            "{message}"
        );
        assert_eq!(running.cfg_rx.borrow().bar.height, 33);
        running.quit().await;
    }
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn startup_read_follows_watcher_registration() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);
        write_config(&paths, "[bar]\nheight = 31\nright = [\"clock\"]\n");

        let hook_config = paths.config.clone();
        stats::register_arm_hook(paths.config.parent().unwrap(), move || {
            // Save races with watcher registration before the startup read.
            fs::write(&hook_config, "[bar]\nheight = 52\nright = [\"clock\"]\n").unwrap();
        });

        let (cfg_tx, mut cfg_rx) = watch::channel(Arc::new(Config::default()));
        let (err_tx, _err_rx) = watch::channel(None);
        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let (ev_tx, _ev_rx) = async_channel::bounded(8);
        let (ready_tx, ready_rx) = oneshot::channel();
        let handle = tokio::spawn(run_at(
            paths.clone(),
            RunOptions::default(),
            cfg_tx,
            err_tx,
            cmd_tx,
            ev_tx,
            ready_tx,
        ));
        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("startup timed out")
            .expect("startup failed");
        assert_eq!(
            cfg_rx.borrow().bar.height,
            52,
            "authoritative startup read must observe a save racing registration"
        );

        write_config(&paths, "[bar]\nheight = 53\nright = [\"clock\"]\n");
        wait_config(&mut cfg_rx, |config| config.bar.height == 53).await;

        dispatch_cli(Cli::Ctl(CtlRequest::Quit), &paths, &mut Vec::new()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("server did not stop")
            .expect("server panicked");
        result.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn pathless_rescan_and_watcher_error_trigger_full_recheck() {
        let dir = tempfile::tempdir().unwrap();
        let paths = paths_in(&dir);
        fs::create_dir_all(paths.config.parent().unwrap()).unwrap();
        let target = dir.path().join("target-config.toml");
        fs::write(&target, "[bar]\nheight = 35\nright = [\"clock\"]\n").unwrap();
        std::os::unix::fs::symlink(&target, &paths.config).unwrap();

        let (cfg_tx, mut cfg_rx) = watch::channel(Arc::new(Config::default()));
        let (err_tx, _err_rx) = watch::channel(None);
        let (cmd_tx, _cmd_rx) = mpsc::channel(8);
        let (ev_tx, _ev_rx) = async_channel::bounded(8);
        let (ready_tx, ready_rx) = oneshot::channel();
        let handle = tokio::spawn(run_at(
            paths.clone(),
            RunOptions::default(),
            cfg_tx,
            err_tx,
            cmd_tx,
            ev_tx,
            ready_tx,
        ));
        tokio::time::timeout(Duration::from_secs(5), ready_rx)
            .await
            .expect("startup timed out")
            .expect("startup failed");
        assert_eq!(cfg_rx.borrow().bar.height, 35);

        // Updating the symlink target produces no event in the watched config
        // directory; only a pathless rescan notice can reconcile it.
        fs::write(&target, "[bar]\nheight = 58\nright = [\"clock\"]\n").unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(cfg_rx.borrow().bar.height, 35);
        let loads_before = stats::snapshot(&paths.config).0;
        assert!(stats::inject_rescan(&paths.config));
        wait_config(&mut cfg_rx, |config| config.bar.height == 58).await;

        fs::write(&target, "[bar]\nheight = 61\nright = [\"clock\"]\n").unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(cfg_rx.borrow().bar.height, 58);
        assert!(stats::inject_error(&paths.config));
        wait_config(&mut cfg_rx, |config| config.bar.height == 61).await;
        assert!(stats::snapshot(&paths.config).0 > loads_before);

        dispatch_cli(Cli::Ctl(CtlRequest::Quit), &paths, &mut Vec::new()).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(5), handle)
            .await
            .expect("server did not stop")
            .expect("server panicked");
        result.unwrap();
    }
}
