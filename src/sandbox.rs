use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::ask::AskWire;
use crate::backends::{Backend, BackendKind, CodexAuth, OpencodeProvider};
use crate::harness::HarnessKind;
use crate::runner::Launch;

pub const ENV_SRT: &str = "AGENT_SIDEKICK_SRT";
pub const PROBE_MARKER: &str = "agent-sidekick-sandbox-ok";
const MIN_VERSION: [u32; 3] = [0, 0, 83];
const MAX_VERSION: [u32; 3] = [0, 1, 0];
const PROBE_TTL: Duration = Duration::from_secs(300);
const PROBE_TIMEOUT: Duration = Duration::from_secs(60);
const VERSION_TIMEOUT: Duration = Duration::from_secs(20);
const REASON_MAX: usize = 300;
const SCAN_ROOTS: [&str; 2] = ["/tmp", "/var/tmp"];
#[cfg(unix)]
const SCAN_LIMIT: usize = 4096;
#[cfg(unix)]
const SCAN_INNER_LIMIT: usize = 256;
const WIN_REJECTED: &str = "\"%^&!<>|";
const WIN_NAME_REJECTED: &str = ",;=()";
const LINUX_SERVICE_DIRS: [&str; 4] = [
    "/var/snap/lxd",
    "/var/lib/lxd",
    "/var/lib/incus",
    "/var/lib/docker",
];
const STALE_UNLAUNCHED: Duration = Duration::from_secs(600);
const STALE_ANY: Duration = Duration::from_secs(86_400);
const STATE_VARS: [&str; 7] = [
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "CODEX_SQLITE_HOME",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
];
const WIN_KEPT_VARS: [&str; 9] = [
    "userprofile",
    "appdata",
    "localappdata",
    "temp",
    "tmp",
    "homedrive",
    "homepath",
    "username",
    "userdomain",
];
const ANTHROPIC_DOMAINS: [&str; 5] = [
    "api.anthropic.com",
    "*.anthropic.com",
    "claude.ai",
    "*.claude.ai",
    "*.claude.com",
];
const CHATGPT_DOMAINS: [&str; 4] = [
    "chatgpt.com",
    "*.chatgpt.com",
    "api.openai.com",
    "auth.openai.com",
];
const OPENROUTER_DOMAINS: [&str; 2] = ["openrouter.ai", "*.openrouter.ai"];
const LOOPBACK_NO_PROXY: [&str; 3] = ["localhost", "127.0.0.1", "::1"];
const LINK_LOCAL_NO_PROXY: [&str; 1] = ["169.254.0.0/16"];
const PRIVATE_NO_PROXY: [&str; 3] = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"];

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SandboxConfig {
    pub srt: Option<PathBuf>,
    pub domains: Vec<String>,
    pub allow_read: Vec<PathBuf>,
    pub deny_read: Vec<PathBuf>,
}

impl SandboxConfig {
    pub fn validate(&self) -> Result<(), String> {
        for d in &self.domains {
            check_domain(d).map_err(|e| format!("sandbox.domains: {e}"))?;
        }
        for (key, list) in [
            ("allow_read", &self.allow_read),
            ("deny_read", &self.deny_read),
        ] {
            for p in list {
                if !(p.is_absolute() || p.starts_with("~")) {
                    return Err(format!(
                        "sandbox.{key}: `{}` is not an absolute path",
                        p.display()
                    ));
                }
            }
        }
        if self.srt.as_ref().is_some_and(|p| p.as_os_str().is_empty()) {
            return Err("sandbox.srt: empty path".into());
        }
        Ok(())
    }

    fn expanded(list: &[PathBuf], home: Option<&Path>) -> Vec<PathBuf> {
        list.iter()
            .map(|p| crate::backends::resolve::expand_tilde(p, home))
            .collect()
    }
}

fn port_suffix(s: &str) -> Option<u16> {
    let ok = !s.starts_with('0') && s.len() <= 5 && s.chars().all(|c| c.is_ascii_digit());
    ok.then(|| s.parse::<u16>().ok())
        .flatten()
        .filter(|p| *p > 0)
}

fn split_pattern_port(pattern: &str) -> String {
    if let Some(rest) = pattern.strip_prefix('[') {
        let Some((inner, after)) = rest.split_once(']') else {
            return pattern.to_owned();
        };
        let inner = inner.split('%').next().unwrap_or(inner);
        return match after {
            "" => inner.to_owned(),
            _ if after.starts_with(':') && port_suffix(&after[1..]).is_some() => inner.to_owned(),
            _ => pattern.to_owned(),
        };
    }
    match pattern.rfind(':') {
        None => pattern.to_owned(),
        Some(idx) if pattern.find(':') != Some(idx) => {
            pattern.split('%').next().unwrap_or(pattern).to_owned()
        }
        Some(idx) => match port_suffix(&pattern[idx + 1..]) {
            Some(_) => pattern[..idx].to_owned(),
            None => pattern.to_owned(),
        },
    }
}

fn valid_host_pattern(val: &str) -> bool {
    if val.parse::<std::net::Ipv6Addr>().is_ok() {
        return true;
    }
    if val.contains("://") || val.contains('/') || val.contains(':') {
        return false;
    }
    if val == "localhost" {
        return true;
    }
    if let Some(domain) = val.strip_prefix("*.") {
        return domain.contains('.')
            && !domain.starts_with('.')
            && !domain.ends_with('.')
            && domain.split('.').all(|p| !p.is_empty());
    }
    !val.contains('*') && val.contains('.') && !val.starts_with('.') && !val.ends_with('.')
}

pub fn check_domain(d: &str) -> Result<(), String> {
    let first = d.find(':');
    let multi = first.is_some_and(|f| d[f + 1..].contains(':'));
    let ok = (!multi || d.starts_with('[')) && valid_host_pattern(&split_pattern_port(d));
    ok.then_some(()).ok_or_else(|| {
        format!(
            "`{d}` is not a valid domain entry (host, *.host with at least two labels, a bracketed IPv6 literal, optionally with :port 1-65535)"
        )
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Linux,
    Mac,
    Windows,
}

impl Os {
    pub fn current() -> Self {
        if cfg!(windows) {
            Os::Windows
        } else if cfg!(target_os = "macos") {
            Os::Mac
        } else {
            Os::Linux
        }
    }

    fn mechanism(self) -> &'static str {
        match self {
            Os::Linux => "bubblewrap",
            Os::Mac => "seatbelt",
            Os::Windows => "srt-sandbox user + WFP",
        }
    }

    fn install_hint(self) -> &'static str {
        match self {
            Os::Linux => "install bubblewrap, socat and ripgrep, then `npm install -g @anthropic-ai/sandbox-runtime`; on Ubuntu 24.04+ allow unprivileged user namespaces for bwrap in AppArmor",
            Os::Mac => "install ripgrep, then `npm install -g @anthropic-ai/sandbox-runtime`",
            Os::Windows => "install npm, `npm install -g @anthropic-ai/sandbox-runtime`, then run `srt windows-install` from an elevated prompt",
        }
    }
}

impl Default for Os {
    fn default() -> Self {
        Os::current()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Srt {
    program: PathBuf,
    prefix: Vec<OsString>,
}

impl Srt {
    pub fn locate(cfg: &SandboxConfig) -> Result<Self, String> {
        let env = std::env::var_os(ENV_SRT)
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        Self::locate_with(env.as_deref(), cfg.srt.as_deref(), &|| {
            which::which("srt").ok()
        })
    }

    fn locate_with(
        env: Option<&Path>,
        cfg: Option<&Path>,
        on_path: &dyn Fn() -> Option<PathBuf>,
    ) -> Result<Self, String> {
        let (path, origin) = match (env, cfg) {
            (Some(p), _) => (p.to_path_buf(), ENV_SRT),
            (None, Some(p)) => (p.to_path_buf(), "[sandbox] srt"),
            _ => (
                on_path().ok_or_else(|| "srt is not installed (not on PATH)".to_owned())?,
                "PATH",
            ),
        };
        if !path.exists() {
            return Err(format!("{origin}: {} does not exist", path.display()));
        }
        Self::from_path(&path, cfg!(windows))
    }

    fn from_path(path: &Path, windows: bool) -> Result<Self, String> {
        if !windows {
            return Ok(Self {
                program: path.to_path_buf(),
                prefix: Vec::new(),
            });
        }
        let cli = windows_cli(path).ok_or_else(|| {
            format!(
                "no sandbox-runtime dist/cli.js found for {}",
                path.display()
            )
        })?;
        let node = which::which("node").map_err(|_| "node.exe not found on PATH".to_owned())?;
        Ok(Self {
            program: node,
            prefix: vec![cli.into_os_string()],
        })
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.prefix);
        cmd
    }
}

fn windows_cli(path: &Path) -> Option<PathBuf> {
    let dist = |p: PathBuf| Some(p.join("dist").join("cli.js")).filter(|c| c.is_file());
    let package = |base: &Path| {
        let mut p = base.to_path_buf();
        p.extend(["node_modules", "@anthropic-ai", "sandbox-runtime"]);
        p
    };
    if path.is_file()
        && path
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("js"))
    {
        return Some(path.to_path_buf());
    }
    if path.is_dir() {
        return dist(path.to_path_buf()).or_else(|| dist(package(path)));
    }
    path.parent().and_then(|d| dist(package(d)))
}

pub fn parse_version(text: &str) -> Option<[u32; 3]> {
    text.split_whitespace().find_map(|word| {
        let mut parts = word.trim_start_matches('v').split('.');
        let mut next = || {
            let part = parts.next()?;
            let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
            digits.parse::<u32>().ok()
        };
        Some([next()?, next()?, next()?])
    })
}

pub fn check_version(text: &str) -> Result<String, String> {
    let v = parse_version(text)
        .ok_or_else(|| format!("cannot read the srt version from `{}`", excerpt(text)))?;
    let shown = format!("{}.{}.{}", v[0], v[1], v[2]);
    if v >= MIN_VERSION && v < MAX_VERSION {
        Ok(shown)
    } else {
        Err(format!(
            "srt {shown} is not supported (supported: >= {}.{}.{}, < {}.{}.{})",
            MIN_VERSION[0],
            MIN_VERSION[1],
            MIN_VERSION[2],
            MAX_VERSION[0],
            MAX_VERSION[1],
            MAX_VERSION[2]
        ))
    }
}

pub fn excerpt(text: &str) -> String {
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = one_line.chars().take(REASON_MAX).collect();
    crate::redact::redact_all(&cut)
}

struct Captured {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

fn capture(mut cmd: Command, timeout: Duration) -> Result<Captured, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let mut child = cmd.spawn().map_err(|e| format!("cannot start srt: {e}"))?;
    let reader = |s: Option<Box<dyn Read + Send>>| {
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut s) = s {
                let _ = s.read_to_end(&mut buf);
            }
            String::from_utf8_lossy(&buf).into_owned()
        })
    };
    let out = reader(child.stdout.take().map(|s| Box::new(s) as _));
    let err = reader(child.stderr.take().map(|s| Box::new(s) as _));
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(20)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("srt did not answer within {}s", timeout.as_secs()));
            }
            Err(e) => return Err(format!("waiting for srt failed: {e}")),
        }
    };
    Ok(Captured {
        code: status.code(),
        stdout: out.join().unwrap_or_default(),
        stderr: err.join().unwrap_or_default(),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Info {
    srt: Srt,
    exe: PathBuf,
    pub version: String,
    loopback: bool,
}

impl Info {
    pub fn describe(&self) -> String {
        format!("srt {} ({})", self.version, Os::current().mechanism())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Status {
    Available(Info),
    Unavailable { reason: String, hint: String },
}

impl Status {
    pub fn unavailable(reason: &str) -> Self {
        Status::Unavailable {
            reason: excerpt(reason),
            hint: Os::current().install_hint().to_owned(),
        }
    }

    pub fn info(&self) -> Option<&Info> {
        match self {
            Status::Available(i) => Some(i),
            Status::Unavailable { .. } => None,
        }
    }

    pub fn available(&self) -> bool {
        self.info().is_some()
    }

    pub fn detail(&self) -> String {
        match self {
            Status::Available(i) => i.describe(),
            Status::Unavailable { reason, hint } => format!("{reason} ({hint})"),
        }
    }
}

static CACHE: Mutex<Option<(Instant, String, Status)>> = Mutex::new(None);

pub fn probe_cached(cfg: &SandboxConfig, exe: Option<&Path>) -> Status {
    let key = format!("{:?}|{:?}|{:?}", std::env::var_os(ENV_SRT), cfg.srt, exe);
    let mut cache = CACHE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((at, k, status)) = cache.as_ref() {
        if *k == key && at.elapsed() < PROBE_TTL {
            return status.clone();
        }
    }
    let status = match launcher_exe(exe).and_then(|exe| try_probe(cfg, exe)) {
        Ok(info) => Status::Available(info),
        Err(reason) => Status::unavailable(&reason),
    };
    *cache = Some((Instant::now(), key, status.clone()));
    status
}

struct ProbeFailure {
    reason: String,
    wants_loopback: bool,
}

impl ProbeFailure {
    fn plain(reason: String) -> Self {
        Self {
            reason,
            wants_loopback: false,
        }
    }
}

pub fn wants_loopback(os: Os, raw_stderr: &str) -> bool {
    os == Os::Windows && raw_stderr.contains("allowLocalBinding")
}

fn launcher_exe(exe: Option<&Path>) -> Result<PathBuf, String> {
    match exe {
        Some(e) => Ok(e.to_path_buf()),
        None => std::env::current_exe().map_err(|e| format!("current exe: {e}")),
    }
}

fn try_probe(cfg: &SandboxConfig, exe: PathBuf) -> Result<Info, String> {
    let srt = Srt::locate(cfg)?;
    let mut version_cmd = srt.command();
    version_cmd.arg("--version");
    let out = capture(version_cmd, VERSION_TIMEOUT)?;
    if out.code != Some(0) {
        return Err(format!("srt --version failed: {}", excerpt(&out.stderr)));
    }
    let mut info = Info {
        version: check_version(&format!("{} {}", out.stdout, out.stderr))?,
        srt,
        exe,
        loopback: false,
    };
    match info.run_probe(cfg) {
        Err(f) if f.wants_loopback => {
            info.loopback = true;
            info.run_probe(cfg).map_err(|f| f.reason)?;
        }
        other => other.map_err(|f| f.reason)?,
    }
    Ok(info)
}

#[derive(Debug, Clone, Default)]
pub struct Sandbox {
    cfg: SandboxConfig,
    forced: Option<Status>,
    exe: Option<PathBuf>,
}

impl Sandbox {
    pub fn new(cfg: SandboxConfig) -> Self {
        Self {
            cfg,
            forced: None,
            exe: None,
        }
    }

    pub fn with_exe(mut self, exe: PathBuf) -> Self {
        self.exe = Some(exe);
        self
    }

    pub fn with_status(status: Status) -> Self {
        Self {
            cfg: SandboxConfig::default(),
            forced: Some(status),
            exe: None,
        }
    }

    pub fn config(&self) -> &SandboxConfig {
        &self.cfg
    }

    pub fn status(&self) -> Status {
        self.forced
            .clone()
            .unwrap_or_else(|| probe_cached(&self.cfg, self.exe.as_deref()))
    }

    pub async fn status_async(&self) -> Status {
        let me = self.clone();
        tokio::task::spawn_blocking(move || me.status())
            .await
            .unwrap_or_else(|e| Status::unavailable(&format!("probe failed: {e}")))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchGate {
    pub write_right: bool,
    pub warning: Option<String>,
}

pub fn dispatch_gate(
    status: &Status,
    kind: HarnessKind,
    write_right: bool,
) -> Result<DispatchGate, String> {
    if status.available() {
        return Ok(DispatchGate {
            write_right,
            warning: None,
        });
    }
    if kind == HarnessKind::Command {
        return Err(format!(
            "keine OS-Sandbox: {}. Ein Command-Backend kann Schreibwerkzeuge nicht entziehen und wird ohne Sandbox nicht gestartet.",
            status.detail()
        ));
    }
    Ok(DispatchGate {
        write_right: false,
        warning: write_right.then(|| {
            format!(
                "keine OS-Sandbox: {}. Job lief ohne Schreibrechte (Vorschlagsmodus).",
                status.detail()
            )
        }),
    })
}

pub fn run_gate(status: &Status, kind: HarnessKind) -> Result<Option<String>, String> {
    if status.available() {
        return Ok(None);
    }
    if kind == HarnessKind::Command {
        return Err(format!(
            "keine OS-Sandbox: {}. Ein Command-Backend kann Schreibwerkzeuge nicht entziehen und wird ohne Sandbox nicht gestartet.",
            status.detail()
        ));
    }
    Ok(Some(format!(
        "keine OS-Sandbox: {}. Lauf ohne Schreibrechte (Schreibwerkzeuge entzogen).",
        status.detail()
    )))
}

pub fn job_writable(write_right: bool, backend: &Backend) -> bool {
    write_right && !read_only_backend(backend)
}

pub fn read_only_backend(backend: &Backend) -> bool {
    matches!(
        backend.kind,
        BackendKind::Codex {
            read_only: true,
            ..
        } | BackendKind::OpenCode {
            read_only: true,
            ..
        }
    )
}

#[derive(Debug, Clone, Default)]
pub struct PolicyInput {
    pub os: Os,
    pub home: Option<PathBuf>,
    pub own_dirs: Vec<PathBuf>,
    pub cwd: PathBuf,
    pub writable: bool,
    pub git_paths: Vec<PathBuf>,
    pub exe: Option<PathBuf>,
    pub program_dirs: Vec<PathBuf>,
    pub path_entries: Vec<PathBuf>,
    pub state_dirs: Vec<PathBuf>,
    pub ask_dir: Option<PathBuf>,
    pub ask_socket: Option<PathBuf>,
    pub job_dir: PathBuf,
    pub designed: Vec<PathBuf>,
    pub srt_tmp: Option<PathBuf>,
    pub socket_hides: Vec<PathBuf>,
    pub domains: Vec<String>,
    pub extra_allow_read: Vec<PathBuf>,
    pub extra_deny_read: Vec<PathBuf>,
    pub loopback: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Policy {
    pub deny_read: Vec<PathBuf>,
    pub allow_read: Vec<PathBuf>,
    pub allow_write: Vec<PathBuf>,
    pub domains: Vec<String>,
    pub unix_sockets: Vec<PathBuf>,
    pub all_unix_sockets: bool,
    pub loopback: bool,
}

fn dedup<T: PartialEq>(list: Vec<T>) -> Vec<T> {
    let mut out: Vec<T> = Vec::new();
    for item in list {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

pub fn covers(os: Os, outer: &Path, inner: &Path) -> bool {
    if os == Os::Windows {
        let fold = |p: &Path| PathBuf::from(p.to_string_lossy().to_lowercase());
        fold(inner).starts_with(fold(outer))
    } else {
        inner.starts_with(outer)
    }
}

pub fn resolve_path(path: &Path) -> PathBuf {
    let mut rest: Vec<OsString> = Vec::new();
    let mut cur = path.to_path_buf();
    let mut base = loop {
        if let Ok(c) = std::fs::canonicalize(&cur) {
            break c;
        }
        match (cur.file_name().map(OsStr::to_owned), cur.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name);
                cur = parent.to_path_buf();
            }
            _ => break cur,
        }
    };
    if cfg!(windows) {
        let text = base.to_string_lossy().into_owned();
        if let Some(unc) = text.strip_prefix(r"\\?\UNC\") {
            base = PathBuf::from(format!(r"\\{unc}"));
        } else if let Some(plain) = text.strip_prefix(r"\\?\") {
            base = PathBuf::from(plain);
        }
    }
    base.extend(rest.iter().rev());
    base
}

impl Policy {
    fn check_open(i: &PolicyInput, path: &Path) -> Result<(), String> {
        let c = |outer: &Path, inner: &Path| covers(i.os, outer, inner);
        let why = if i.home.as_deref().is_some_and(|h| c(path, h)) {
            Some("is or contains the home directory")
        } else if i.own_dirs.iter().any(|d| c(path, d)) {
            Some("is or contains the sidekick config or data directory")
        } else if i.own_dirs.iter().any(|d| c(d, path))
            && !i.designed.iter().any(|d| c(d, path))
            && !i.srt_tmp.iter().any(|d| c(d, path))
            && !i.state_dirs.iter().any(|d| c(d, path))
            && !i.ask_dir.iter().any(|d| c(d, path))
            && !c(&i.job_dir, path)
        {
            Some("lies inside the sidekick config or data directory")
        } else {
            None
        };
        match why {
            Some(w) => Err(format!(
                "refusing to open `{}` to the sandboxed job: it {w}; use another working directory or program location",
                path.display()
            )),
            None => Ok(()),
        }
    }

    pub fn compute(i: &PolicyInput) -> Result<Self, String> {
        let keep: Vec<&PathBuf> = [Some(&i.cwd), i.ask_dir.as_ref(), Some(&i.job_dir)]
            .into_iter()
            .flatten()
            .collect();
        let mut deny: Vec<PathBuf> = i.home.iter().cloned().collect();
        deny.extend(i.own_dirs.iter().cloned());
        if i.os == Os::Linux {
            deny.extend(["/run", "/var/run"].map(PathBuf::from));
            deny.extend(
                i.socket_hides
                    .iter()
                    .filter(|h| !keep.iter().any(|k| covers(i.os, h, k)))
                    .cloned(),
            );
        }
        deny.extend(i.extra_deny_read.iter().cloned());
        let mut allow_read = vec![i.cwd.clone()];
        allow_read.extend(i.git_paths.iter().cloned());
        allow_read.extend(i.exe.iter().cloned());
        allow_read.extend(i.program_dirs.iter().cloned());
        allow_read.extend(i.state_dirs.iter().cloned());
        allow_read.extend(i.ask_dir.iter().cloned());
        allow_read.extend(i.srt_tmp.iter().cloned());
        allow_read.push(i.job_dir.clone());
        allow_read.extend(i.extra_allow_read.iter().cloned());
        for p in &allow_read {
            Self::check_open(i, p)?;
        }
        allow_read.extend(
            i.path_entries
                .iter()
                .filter(|p| {
                    i.home
                        .as_deref()
                        .is_some_and(|h| covers(i.os, h, p) && p.as_path() != h)
                        && Self::check_open(i, p).is_ok()
                })
                .cloned(),
        );
        let mut allow_write: Vec<PathBuf> = Vec::new();
        if i.writable {
            allow_write.push(i.cwd.clone());
        }
        allow_write.extend(i.state_dirs.iter().cloned());
        allow_write.extend(i.ask_dir.iter().cloned());
        allow_write.push(i.job_dir.clone());
        Ok(Self {
            deny_read: dedup(deny),
            allow_read: dedup(allow_read),
            allow_write: dedup(allow_write),
            domains: dedup(i.domains.clone()),
            unix_sockets: if i.os == Os::Mac {
                i.ask_socket.iter().cloned().collect()
            } else {
                Vec::new()
            },
            all_unix_sockets: i.os == Os::Linux,
            loopback: i.os == Os::Windows && i.loopback,
        })
    }

    pub fn settings_json(&self) -> Value {
        let paths = |l: &[PathBuf]| -> Vec<String> {
            l.iter().map(|p| p.to_string_lossy().into_owned()).collect()
        };
        let mut network = json!({ "allowedDomains": self.domains, "deniedDomains": [] });
        if self.all_unix_sockets {
            network["allowAllUnixSockets"] = json!(true);
        }
        if !self.unix_sockets.is_empty() {
            network["allowUnixSockets"] = json!(paths(&self.unix_sockets));
        }
        if self.loopback {
            network["allowLocalBinding"] = json!(true);
        }
        json!({
            "network": network,
            "filesystem": {
                "denyRead": paths(&self.deny_read),
                "allowRead": paths(&self.allow_read),
                "allowWrite": paths(&self.allow_write),
                "denyWrite": [],
            }
        })
    }
}

pub fn program_dirs(program: &Path, canonical: Option<&Path>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = [Some(program), canonical]
        .into_iter()
        .flatten()
        .filter_map(Path::parent)
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .collect();
    let top = canonical.and_then(|c| {
        c.ancestors()
            .filter(|a| a.file_name().is_some_and(|n| n == "node_modules"))
            .last()
            .and_then(Path::parent)
    });
    dirs.extend(top.map(Path::to_path_buf));
    dedup(dirs)
}

pub fn state_dirs(env: &[(OsString, OsString)], home: Option<&Path>) -> Vec<PathBuf> {
    let dirs = env
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .filter(|(k, v)| {
            let name = k.to_string_lossy();
            STATE_VARS.iter().any(|s| name.eq_ignore_ascii_case(s))
                || (name.eq_ignore_ascii_case("HOME") && Some(Path::new(v)) != home)
        })
        .map(|(_, v)| PathBuf::from(v))
        .collect();
    dedup(dirs)
}

pub fn git_paths(cwd: &Path) -> Vec<PathBuf> {
    for dir in cwd.ancestors() {
        let dot = dir.join(".git");
        if dot.is_dir() {
            return vec![dot];
        }
        if dot.is_file() {
            let mut out = vec![dot.clone()];
            out.extend(linked_git_common(dir, &dot));
            return out;
        }
    }
    Vec::new()
}

fn linked_git_common(dir: &Path, dot_git: &Path) -> Option<PathBuf> {
    let text = std::fs::read_to_string(dot_git).ok()?;
    let admin = PathBuf::from(text.trim().strip_prefix("gitdir:")?.trim());
    let admin = if admin.is_absolute() {
        admin
    } else {
        dir.join(admin)
    };
    let worktrees = admin.parent()?;
    (worktrees.file_name()? == "worktrees")
        .then(|| worktrees.parent().map(Path::to_path_buf))
        .flatten()
}

#[cfg(unix)]
pub fn scan_sockets(roots: &[&str]) -> Vec<PathBuf> {
    use std::os::unix::fs::FileTypeExt;
    let mut hides = Vec::new();
    for root in roots {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten().take(SCAN_LIMIT) {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_socket() {
                hides.push(path);
            } else if kind.is_dir() {
                match std::fs::read_dir(&path) {
                    Err(_) => hides.push(path),
                    Ok(inner) => {
                        if inner
                            .flatten()
                            .take(SCAN_INNER_LIMIT)
                            .any(|e| e.file_type().is_ok_and(|t| t.is_socket()))
                        {
                            hides.push(path);
                        }
                    }
                }
            }
        }
    }
    hides
}

#[cfg(not(unix))]
pub fn scan_sockets(_roots: &[&str]) -> Vec<PathBuf> {
    Vec::new()
}

pub fn split_base_url(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?.rsplit('@').next()?;
    let (host, port) = match authority.strip_prefix('[') {
        Some(r) => {
            let (h, after) = r.split_once(']')?;
            (h, after.strip_prefix(':'))
        }
        None => match authority.rsplit_once(':') {
            Some((h, p)) => (h, Some(p)),
            None => (authority, None),
        },
    };
    let port = match port {
        Some(p) => p.parse().ok()?,
        None => match scheme.to_ascii_lowercase().as_str() {
            "https" => 443,
            "http" => 80,
            _ => return None,
        },
    };
    (!host.is_empty()).then(|| (host.to_ascii_lowercase(), port))
}

pub fn base_url_entries(url: &str) -> Vec<String> {
    let Some((host, port)) = split_base_url(url) else {
        return Vec::new();
    };
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(_)) => vec![format!("{host}:{port}")],
        Ok(IpAddr::V6(_)) => vec![format!("[{host}]:{port}")],
        Err(_) if host == "localhost" => {
            vec![format!("localhost:{port}"), format!("127.0.0.1:{port}")]
        }
        Err(_) => vec![host],
    }
}

fn base_url_of(backend: &Backend) -> Option<&str> {
    match &backend.kind {
        BackendKind::ClaudeEndpoint { base_url, .. } => Some(base_url),
        BackendKind::OpenCode { base_url, .. } | BackendKind::Codex { base_url, .. } => {
            base_url.as_deref()
        }
        _ => None,
    }
}

pub fn backend_domains(backend: &Backend, cfg: &SandboxConfig) -> Vec<String> {
    let strings = |l: &[&str]| l.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();
    let url = base_url_of(backend).map(base_url_entries);
    let mut domains = match &backend.kind {
        BackendKind::ClaudeOauth { .. } => strings(&ANTHROPIC_DOMAINS),
        BackendKind::ClaudeEndpoint { .. } => url.unwrap_or_default(),
        BackendKind::OpenCode {
            provider: OpencodeProvider::Openrouter,
            ..
        } => strings(&OPENROUTER_DOMAINS),
        BackendKind::OpenCode { .. } => url.unwrap_or_default(),
        BackendKind::Codex {
            auth: CodexAuth::Chatgpt,
            ..
        } => strings(&CHATGPT_DOMAINS),
        BackendKind::Codex { .. } => url.unwrap_or_else(|| strings(&["api.openai.com"])),
        BackendKind::Command { .. } => Vec::new(),
    };
    domains.extend(backend.sandbox_domains.iter().cloned());
    domains.extend(cfg.domains.iter().cloned());
    dedup(domains)
}

fn special_address(ip: &IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => {
            v4.is_loopback()
                || v4.is_unspecified()
                || v4.is_link_local()
                || v4.is_private()
                || v4.is_multicast()
                || v4.is_broadcast()
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || first & 0xfe00 == 0xfc00
                || first & 0xffc0 == 0xfe80
        }
    }
}

pub fn system_resolve(host: &str, port: u16) -> Vec<IpAddr> {
    std::net::ToSocketAddrs::to_socket_addrs(&(host, port))
        .map(|a| a.map(|s| s.ip()).collect())
        .unwrap_or_default()
}

pub fn resolved_specials(
    backend: &Backend,
    resolve: &dyn Fn(&str, u16) -> Vec<IpAddr>,
) -> Vec<(IpAddr, u16)> {
    let Some((host, port)) = base_url_of(backend).and_then(split_base_url) else {
        return Vec::new();
    };
    if host == "localhost" || host.parse::<IpAddr>().is_ok() {
        return Vec::new();
    }
    let ips: Vec<(IpAddr, u16)> = resolve(&host, port)
        .into_iter()
        .map(|ip| ip.to_canonical())
        .filter(special_address)
        .map(|ip| (ip, port))
        .collect();
    dedup(ips)
}

pub fn literal_entry(ip: &IpAddr, port: u16) -> String {
    match ip {
        IpAddr::V4(_) => format!("{ip}:{port}"),
        IpAddr::V6(_) => format!("[{ip}]:{port}"),
    }
}

pub fn proxy_hosts(backend: &Backend) -> Vec<String> {
    base_url_of(backend)
        .and_then(split_base_url)
        .map(|(h, _)| vec![h])
        .unwrap_or_default()
}

pub fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

pub fn command_line(exe: &Path, args: &[&str], os: Os) -> Result<String, String> {
    if os == Os::Windows {
        let name = exe
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("the executable name is not valid UTF-8")?;
        if name
            .chars()
            .any(|c| WIN_REJECTED.contains(c) || WIN_NAME_REJECTED.contains(c) || c.is_whitespace())
        {
            return Err(format!(
                "the executable name `{name}` contains characters cmd.exe would interpret; rename the executable"
            ));
        }
        let mut line = format!("{name} sandbox-launch");
        for arg in args {
            if arg.chars().any(|c| WIN_REJECTED.contains(c)) {
                return Err(format!(
                    "the path `{arg}` contains characters cmd.exe would interpret (one of {WIN_REJECTED}); use another data directory"
                ));
            }
            line.push_str(&format!(" \"{arg}\""));
        }
        return Ok(line);
    }
    let exe = exe
        .to_str()
        .ok_or("the executable path is not valid UTF-8")?;
    let mut line = format!("{} sandbox-launch", sh_quote(exe));
    for arg in args {
        line.push(' ');
        line.push_str(&sh_quote(arg));
    }
    Ok(line)
}

fn env_name_eq(a: &OsStr, b: &OsStr, os: Os) -> bool {
    if os == Os::Windows {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

fn set_env(env: &mut Vec<(OsString, OsString)>, name: &str, value: OsString, os: Os) {
    match env
        .iter_mut()
        .find(|(k, _)| env_name_eq(k, OsStr::new(name), os))
    {
        Some(slot) => slot.1 = value,
        None => env.push((name.into(), value)),
    }
}

fn keeps_sandbox_value(name: &OsStr, os: Os) -> bool {
    let n = name.to_string_lossy().to_ascii_lowercase();
    n.contains("proxy")
        || n.starts_with("git_config_")
        || n == "sandbox_runtime"
        || n == "java_tool_options"
        || (os == Os::Windows && WIN_KEPT_VARS.contains(&n.as_str()))
}

fn is_loopback_host(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']);
    h.eq_ignore_ascii_case("localhost") || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn is_private_v4(host: &str) -> bool {
    host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_private())
}

fn is_link_local_v4(host: &str) -> bool {
    host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_link_local())
}

pub fn strip_no_proxy(value: &str, hosts: &[String]) -> String {
    let mut dropped: Vec<&str> = Vec::new();
    if hosts.iter().any(|h| is_loopback_host(h)) {
        dropped.extend(LOOPBACK_NO_PROXY);
    }
    if hosts.iter().any(|h| is_private_v4(h)) {
        dropped.extend(PRIVATE_NO_PROXY);
    }
    if hosts.iter().any(|h| is_link_local_v4(h)) {
        dropped.extend(LINK_LOCAL_NO_PROXY);
    }
    value
        .split(',')
        .filter(|e| !dropped.contains(&e.trim()))
        .collect::<Vec<_>>()
        .join(",")
}

pub fn merge_env(
    inherited: Vec<(OsString, OsString)>,
    spec: Vec<(OsString, OsString)>,
    dir: &Path,
    os: Os,
    hosts: &[String],
) -> Vec<(OsString, OsString)> {
    let mut env = inherited;
    for (k, v) in spec {
        match env.iter_mut().find(|(n, _)| env_name_eq(n, &k, os)) {
            Some(_) if keeps_sandbox_value(&k, os) => {}
            Some(slot) => slot.1 = v,
            None => env.push((k, v)),
        }
    }
    set_env(&mut env, "NODE_USE_ENV_PROXY", "1".into(), os);
    if os != Os::Windows {
        let tmp = dir.join("tmp").into_os_string();
        for name in ["TMPDIR", "TMP", "TEMP"] {
            set_env(&mut env, name, tmp.clone(), os);
        }
    }
    if os == Os::Mac
        && !env
            .iter()
            .any(|(k, _)| k == OsStr::new("GIT_CONFIG_GLOBAL"))
    {
        env.push((
            "GIT_CONFIG_GLOBAL".into(),
            dir.join("gitconfig").into_os_string(),
        ));
    }
    for (k, v) in env.iter_mut() {
        if k.to_string_lossy().eq_ignore_ascii_case("no_proxy") {
            *v = strip_no_proxy(&v.to_string_lossy(), hosts).into();
        }
    }
    env
}

#[derive(Debug, Serialize, Deserialize)]
struct Spec {
    program: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
    cwd: PathBuf,
    stdin: Option<String>,
    proxy_hosts: Vec<String>,
    dir: PathBuf,
}

pub fn run_launcher(spec_path: &Path) -> anyhow::Result<ExitCode> {
    let text = std::fs::read_to_string(spec_path)
        .with_context(|| format!("reading {}", spec_path.display()))?;
    let _ = std::fs::remove_file(spec_path);
    let spec: Spec = serde_json::from_str(&text).context("parsing the sandbox spec")?;
    let os = Os::current();
    if os == Os::Mac {
        let _ = std::fs::write(spec.dir.join("gitconfig"), "");
    }
    let env = merge_env(
        std::env::vars_os().collect(),
        spec.env
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .collect(),
        &spec.dir,
        os,
        &spec.proxy_hosts,
    );
    let mut child = Command::new(&spec.program)
        .args(&spec.args)
        .env_clear()
        .envs(env)
        .current_dir(&spec.cwd)
        .stdin(if spec.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .spawn()
        .with_context(|| format!("starting {}", spec.program.display()))?;
    if let (Some(text), Some(mut stdin)) = (spec.stdin, child.stdin.take()) {
        std::thread::spawn(move || {
            let _ = stdin.write_all(text.as_bytes());
        });
    }
    let status = child.wait()?;
    std::process::exit(exit_code_of(&status))
}

fn exit_code_of(status: &std::process::ExitStatus) -> i32 {
    if let Some(code) = status.code() {
        return code;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

pub fn probe_launcher(canary: Option<&Path>) -> anyhow::Result<ExitCode> {
    if canary.is_some_and(|c| std::fs::read(c).is_ok()) {
        eprintln!("the sandbox does not hide files outside its policy");
        return Ok(ExitCode::FAILURE);
    }
    println!("{PROBE_MARKER}");
    Ok(ExitCode::SUCCESS)
}

pub fn check_command(cfg: &SandboxConfig) -> anyhow::Result<ExitCode> {
    let status = probe_cached(cfg, None);
    println!("{}", status.detail());
    Ok(if status.available() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}

#[derive(Debug)]
pub struct JobGuard {
    paths: Vec<PathBuf>,
}

impl Drop for JobGuard {
    fn drop(&mut self) {
        for p in &self.paths {
            let _ = std::fs::remove_dir_all(p);
            let _ = std::fs::remove_file(p);
        }
    }
}

pub const START_ATTEMPTS: u32 = 6;

pub fn lost_start_race(exit_code: Option<i32>, output: &str, ran: Duration) -> bool {
    ran < Duration::from_secs(10)
        && match exit_code {
            Some(1) => output.contains("bwrap: Can't"),
            Some(16) => cfg!(windows) && output.trim().is_empty(),
            _ => false,
        }
}

pub enum StartError {
    Wrap(String),
    Run(crate::runner::RunError),
}

pub async fn run_retrying<F, Fut>(
    cancelled: &(dyn Fn() -> bool + Sync),
    mut attempt: F,
) -> Result<crate::runner::RunOutcome, StartError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<crate::runner::RunOutcome, StartError>>,
{
    let mut starts = 0;
    loop {
        let result = attempt().await;
        starts += 1;
        let raced = result
            .as_ref()
            .is_ok_and(|o| lost_start_race(o.exit_code, &o.output, o.duration));
        if raced && starts < START_ATTEMPTS && !cancelled() {
            tokio::time::sleep(start_backoff(starts)).await;
            continue;
        }
        return result;
    }
}

pub fn start_backoff(attempt: u32) -> Duration {
    let jitter = uuid::Uuid::new_v4().as_bytes()[0] as u64;
    Duration::from_millis(150 * u64::from(attempt) + jitter)
}

pub fn is_stale(unlaunched_age: Option<Duration>, age: Duration) -> bool {
    age > STALE_ANY || unlaunched_age.is_some_and(|a| a > STALE_UNLAUNCHED)
}

pub fn sweep_stale(work: &Path) -> usize {
    let age_of = |p: &Path| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
    };
    let mut removed = 0;
    for name in ["sandbox", "s"] {
        let Ok(entries) = std::fs::read_dir(work.join(name)) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let unlaunched = age_of(&path.join("spec.json"));
            let Some(age) = age_of(&path) else {
                continue;
            };
            if is_stale(unlaunched, age) {
                let _ = std::fs::remove_dir_all(&path);
                let _ = std::fs::remove_file(&path);
                removed += 1;
            }
        }
    }
    removed
}

pub struct JobSpec<'a> {
    pub cwd: &'a Path,
    pub writable: bool,
    pub backend: Option<&'a Backend>,
    pub ask: Option<&'a AskWire>,
    pub root: &'a Path,
}

fn write_private(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(data)
}

fn create_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

fn own_dirs() -> Vec<PathBuf> {
    [crate::paths::config_dir(), crate::paths::data_dir()]
        .into_iter()
        .flatten()
        .collect()
}

fn srt_tmp_dir(root: &Path, id: &str) -> PathBuf {
    let own = root.join("s").join(&id[16..24]);
    if own.as_os_str().len() + 36 <= 100 {
        own
    } else {
        PathBuf::from("/tmp").join(format!("sk-{}", &id[16..24]))
    }
}

fn existing(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    dedup(
        dirs.into_iter()
            .filter(|d| d.exists())
            .map(|d| resolve_path(&d))
            .collect(),
    )
}

fn resolve_all(list: &[PathBuf]) -> Vec<PathBuf> {
    list.iter().map(|p| resolve_path(p)).collect()
}

fn env_value<'a>(env: &'a [(OsString, OsString)], name: &str) -> Option<&'a OsString> {
    env.iter()
        .find(|(k, _)| k.to_string_lossy().eq_ignore_ascii_case(name))
        .map(|(_, v)| v)
}

fn with_exe_dir_first(env: &mut Vec<(OsString, OsString)>, exe: &Path) {
    let Some(dir) = exe.parent() else {
        return;
    };
    let old = env_value(env, "PATH").cloned().unwrap_or_default();
    let mut paths = vec![dir.to_path_buf()];
    paths.extend(std::env::split_paths(&old));
    if let Ok(joined) = std::env::join_paths(paths) {
        set_env(env, "PATH", joined, Os::Windows);
    }
}

impl Info {
    fn run_probe(&self, cfg: &SandboxConfig) -> Result<(), ProbeFailure> {
        let os = Os::current();
        let fail = ProbeFailure::plain;
        let exe = self.exe.clone();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let dir = std::env::temp_dir().join(format!("agent-sidekick-probe-{}", &id[..16]));
        let settings = dir.with_extension("json");
        let home = crate::paths::home_dir().ok().map(|h| resolve_path(&h));
        let own: Vec<PathBuf> = existing(own_dirs());
        let place = own
            .last()
            .cloned()
            .or_else(|| home.clone())
            .ok_or_else(|| fail("no directory for the probe canary".to_owned()))?;
        let canary = place.join(format!("probe-{}.canary", &id[..16]));
        let _guard = JobGuard {
            paths: vec![dir.clone(), settings.clone(), canary.clone()],
        };
        create_private_dir(&dir).map_err(|e| fail(format!("probe dir: {e}")))?;
        std::fs::write(&canary, "agent-sidekick-canary")
            .map_err(|e| fail(format!("probe canary: {e}")))?;
        let mut program_dirs = Vec::new();
        if os == Os::Windows {
            program_dirs.extend(exe.parent().map(resolve_path));
        }
        let policy = Policy::compute(&PolicyInput {
            os,
            home: home.clone(),
            own_dirs: own,
            cwd: resolve_path(&dir),
            exe: Some(resolve_path(&exe)),
            program_dirs,
            job_dir: resolve_path(&dir),
            extra_allow_read: resolve_all(&SandboxConfig::expanded(
                &cfg.allow_read,
                home.as_deref(),
            )),
            loopback: self.loopback,
            ..PolicyInput::default()
        })
        .map_err(fail)?;
        let line = command_line(&exe, &["--probe", &canary.to_string_lossy()], os).map_err(fail)?;
        write_private(&settings, policy.settings_json().to_string().as_bytes())
            .map_err(|e| fail(format!("probe settings: {e}")))?;
        let mut cmd = self.srt.command();
        cmd.arg("-s").arg(&settings).arg("-c").arg(line);
        cmd.current_dir(&dir);
        if os == Os::Windows {
            let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
            with_exe_dir_first(&mut env, &exe);
            cmd.env_clear().envs(env);
        }
        let out = capture(cmd, PROBE_TIMEOUT).map_err(fail)?;
        if out.code == Some(0) && out.stdout.contains(PROBE_MARKER) {
            return Ok(());
        }
        let why = if out.stderr.trim().is_empty() {
            &out.stdout
        } else {
            &out.stderr
        };
        Err(ProbeFailure {
            wants_loopback: wants_loopback(os, &out.stderr),
            reason: format!(
                "srt probe failed (exit {}): {}",
                out.code
                    .map_or_else(|| "none".to_owned(), |c| c.to_string()),
                excerpt(why)
            ),
        })
    }

    pub fn wrap(
        &self,
        launch: Launch,
        job: &JobSpec,
        cfg: &SandboxConfig,
    ) -> Result<(Launch, JobGuard), String> {
        self.wrap_with(launch, job, cfg, &system_resolve)
    }

    pub fn wrap_with(
        &self,
        launch: Launch,
        job: &JobSpec,
        cfg: &SandboxConfig,
        resolve: &dyn Fn(&str, u16) -> Vec<IpAddr>,
    ) -> Result<(Launch, JobGuard), String> {
        let os = Os::current();
        let exe = self.exe.clone();
        let id = uuid::Uuid::new_v4().simple().to_string();
        let base = job.root.join("sandbox");
        let dir = base.join(&id[..16]);
        let settings = base.join(format!("{}.json", &id[..16]));
        let spec_path = dir.join("spec.json");
        let mut guard = JobGuard {
            paths: vec![dir.clone(), settings.clone()],
        };
        let io = |what: &str, e: std::io::Error| format!("sandbox {what}: {e}");
        let srt_tmp = (os == Os::Linux).then(|| srt_tmp_dir(job.root, &id));
        if let Some(t) = &srt_tmp {
            create_private_dir(t).map_err(|e| io("srt tmp dir", e))?;
            guard.paths.push(t.clone());
        }
        create_private_dir(&base).map_err(|e| io("work dir", e))?;
        create_private_dir(&dir).map_err(|e| io("job dir", e))?;
        create_private_dir(&dir.join("tmp")).map_err(|e| io("job dir", e))?;
        let line = command_line(&exe, &[&spec_path.to_string_lossy()], os)?;
        let raw_home = crate::paths::home_dir().ok();
        let home = raw_home.as_deref().map(resolve_path);
        let mut launch = launch;
        if job
            .backend
            .is_some_and(|b| b.harness_kind() == HarnessKind::Codex)
        {
            crate::harness::codex::outer_sandbox(&mut launch);
        }
        let state = state_dirs(&launch.env, raw_home.as_deref());
        for d in &state {
            let _ = std::fs::create_dir_all(d);
        }
        let resolved = if launch.program.components().count() > 1 {
            Some(launch.program.clone())
        } else {
            let path = env_value(&launch.env, "PATH").cloned();
            which::which_in(&launch.program, path, job.cwd).ok()
        };
        let program = resolved.unwrap_or_else(|| launch.program.clone());
        let canonical = std::fs::canonicalize(&program).ok();
        let path_entries = env_value(&launch.env, "PATH")
            .map(|p| std::env::split_paths(p).collect::<Vec<_>>())
            .unwrap_or_default();
        let mut program_dirs = program_dirs(&program, canonical.as_deref());
        if os == Os::Windows {
            program_dirs.extend(exe.parent().map(Path::to_path_buf));
        }
        let cwd = resolve_path(job.cwd);
        let job_dir = resolve_path(&dir);
        let specials = job
            .backend
            .map(|b| resolved_specials(b, resolve))
            .unwrap_or_default();
        let mut domains = job
            .backend
            .map(|b| backend_domains(b, cfg))
            .unwrap_or_else(|| cfg.domains.clone());
        domains.extend(specials.iter().map(|(ip, port)| literal_entry(ip, *port)));
        for d in &domains {
            check_domain(d).map_err(|e| {
                format!("the sandbox cannot allow this backend's host: {e}; use a fully qualified name or an IP address in `base_url`")
            })?;
        }
        let mut hosts = job.backend.map(proxy_hosts).unwrap_or_default();
        hosts.extend(specials.iter().map(|(ip, _)| ip.to_string()));
        let ask_dir = job.ask.and_then(AskWire::job_dir);
        let mut socket_hides = if os == Os::Linux {
            scan_sockets(&SCAN_ROOTS)
        } else {
            Vec::new()
        };
        if os == Os::Linux {
            socket_hides.extend(
                LINUX_SERVICE_DIRS
                    .iter()
                    .map(PathBuf::from)
                    .filter(|d| d.exists()),
            );
        }
        let policy = Policy::compute(&PolicyInput {
            os,
            home: home.clone(),
            own_dirs: existing(own_dirs()),
            cwd: cwd.clone(),
            writable: job.writable,
            git_paths: resolve_all(&git_paths(job.cwd)),
            exe: Some(resolve_path(&exe)),
            program_dirs: resolve_all(&program_dirs),
            path_entries: resolve_all(&path_entries),
            state_dirs: resolve_all(&state),
            ask_dir: ask_dir.as_deref().map(resolve_path),
            ask_socket: job
                .ask
                .and_then(AskWire::unix_socket)
                .map(|p| resolve_path(&p)),
            job_dir: job_dir.clone(),
            designed: vec![resolve_path(&job.root.join("worktrees"))],
            srt_tmp: srt_tmp.as_deref().map(resolve_path),
            socket_hides: resolve_all(&socket_hides),
            domains,
            extra_allow_read: resolve_all(&SandboxConfig::expanded(
                &cfg.allow_read,
                home.as_deref(),
            )),
            extra_deny_read: resolve_all(&SandboxConfig::expanded(&cfg.deny_read, home.as_deref())),
            loopback: self.loopback,
        })?;
        let spec = Spec {
            program: launch.program.clone(),
            args: launch
                .args
                .iter()
                .map(|a| a.to_string_lossy().into_owned())
                .collect(),
            env: launch
                .env
                .iter()
                .map(|(k, v)| {
                    (
                        k.to_string_lossy().into_owned(),
                        v.to_string_lossy().into_owned(),
                    )
                })
                .collect(),
            cwd: job.cwd.to_path_buf(),
            stdin: launch.stdin.clone(),
            proxy_hosts: hosts,
            dir: dir.clone(),
        };
        let spec_json = serde_json::to_vec(&spec).map_err(|e| io("spec", e.into()))?;
        write_private(&spec_path, &spec_json).map_err(|e| io("spec", e))?;
        write_private(&settings, policy.settings_json().to_string().as_bytes())
            .map_err(|e| io("settings", e))?;
        let mut env = launch.env;
        if let Some(t) = &srt_tmp {
            set_env(&mut env, "TMPDIR", t.clone().into_os_string(), os);
        }
        if os == Os::Windows {
            with_exe_dir_first(&mut env, &exe);
        }
        let mut args = self.srt.prefix.clone();
        args.extend([
            OsString::from("-s"),
            settings.into_os_string(),
            OsString::from("-c"),
            OsString::from(line),
        ]);
        let mut header = launch.header;
        header.push(format!(
            "sandbox: {}, cwd {}",
            self.describe(),
            if job.writable {
                "writable"
            } else {
                "read-only"
            }
        ));
        Ok((
            Launch {
                program: self.srt.program.clone(),
                args,
                env,
                stdin: None,
                secrets: launch.secrets,
                header,
                cwd: (os == Os::Windows).then_some(dir),
            },
            guard,
        ))
    }
}

#[cfg(test)]
mod tests;
