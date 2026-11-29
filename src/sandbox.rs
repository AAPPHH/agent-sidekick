use std::ffi::OsString;
use std::io::{Read, Write};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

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

const WIN_REJECTED: &str = "\"%^&!<>|";

const WIN_NAME_REJECTED: &str = ",;=()";

const STALE_UNLAUNCHED: Duration = Duration::from_secs(600);

const STALE_ANY: Duration = Duration::from_secs(86_400);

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
            check_configured_domain(d).map_err(|e| format!("sandbox.domains: {e}"))?;
        }
        for (key, list) in [
            ("allow_read", &self.allow_read),
            ("deny_read", &self.deny_read),
        ] {
            for p in list {
                if !(p.is_absolute() || p.starts_with("~"))
                    || p.components().any(|c| c == std::path::Component::ParentDir)
                {
                    return Err(format!(
                        "sandbox.{key}: `{}` is not an absolute path without `..`",
                        p.display()
                    ));
                }
            }
        }
        if let Some(p) = &self.srt {
            if p.as_os_str().is_empty() {
                return Err("sandbox.srt: empty path".into());
            }
            if !p.is_absolute() {
                return Err(format!(
                    "sandbox.srt: `{}` is not an absolute path (`~` is not expanded)",
                    p.display()
                ));
            }
        }
        Ok(())
    }

    fn expanded(list: &[PathBuf], home: Option<&Path>) -> Vec<PathBuf> {
        list.iter()
            .map(|p| crate::backends::resolve::expand_tilde(p, home))
            .collect()
    }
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
        format!(
            "srt {} ({}{})",
            self.version,
            Os::current().mechanism(),
            if self.loopback { ", loopback open" } else { "" }
        )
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
    let key = format!("{:?}|{:?}|{:?}", std::env::var_os(ENV_SRT), cfg, exe);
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
    for root in [std::env::temp_dir(), PathBuf::from("/tmp")] {
        let Ok(entries) = std::fs::read_dir(&root) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let ours = name.strip_prefix("sk-").is_some_and(|h| {
                matches!(h.len(), 8 | 16) && h.chars().all(|c| c.is_ascii_hexdigit())
            });
            if ours && age_of(&entry.path()).is_some_and(|a| a > STALE_ANY) {
                let _ = std::fs::remove_dir_all(entry.path());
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
    pub worktree: bool,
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

fn create_exclusive_dir(path: &Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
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

fn srt_tmp_dir(root: &Path) -> std::io::Result<PathBuf> {
    let mut last = None;
    for _ in 0..8 {
        let suffix = &uuid::Uuid::new_v4().simple().to_string()[..8];
        let own = root.join("s").join(suffix);
        let candidate = if own.as_os_str().len() + 36 <= 100 {
            create_private_dir(&root.join("s"))?;
            own
        } else {
            PathBuf::from("/tmp").join(format!("sk-{suffix}"))
        };
        match create_exclusive_dir(&candidate) {
            Ok(()) => return Ok(candidate),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| std::io::Error::other("no free srt tmp dir")))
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
        let write_target = place.join(format!("probe-{}.write", &id[..16]));
        let _guard = JobGuard {
            paths: vec![
                dir.clone(),
                settings.clone(),
                canary.clone(),
                write_target.clone(),
            ],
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
        let line = command_line(
            &exe,
            &[
                "--probe",
                &canary.to_string_lossy(),
                &write_target.to_string_lossy(),
            ],
            os,
        )
        .map_err(fail)?;
        write_private(&settings, policy.settings_json().to_string().as_bytes())
            .map_err(|e| fail(format!("probe settings: {e}")))?;
        let mut cmd = self.srt.command();
        cmd.arg("-s").arg(&settings).arg("-c").arg(line);
        cmd.current_dir(&dir);
        if os == Os::Linux {
            cmd.env("TMPDIR", &dir);
        }
        if os == Os::Windows {
            let mut env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
            with_exe_dir_first(&mut env, &exe);
            cmd.env_clear().envs(env);
        }
        let out = capture(cmd, PROBE_TIMEOUT).map_err(fail)?;
        if out.code == Some(0) && out.stdout.contains(PROBE_MARKER) {
            if write_target.exists() {
                return Err(fail(
                    "srt probe failed: the sandbox does not confine writes (a file outside the allowed paths was created)"
                        .to_owned(),
                ));
            }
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
        let srt_tmp = (os == Os::Linux)
            .then(|| srt_tmp_dir(job.root).map_err(|e| io("srt tmp dir", e)))
            .transpose()?;
        if let Some(t) = &srt_tmp {
            guard.paths.push(t.clone());
        }
        create_private_dir(&base).map_err(|e| io("work dir", e))?;
        create_exclusive_dir(&dir).map_err(|e| io("job dir", e))?;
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
        let state = state_dirs(job.backend);
        let exec_locations = exec_locations(job.backend);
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
        let hides: Vec<PathBuf> = if os == Os::Linux {
            LINUX_SERVICE_DIRS
                .iter()
                .map(PathBuf::from)
                .filter(|d| d.exists())
                .collect()
        } else {
            Vec::new()
        };
        let mut protect: Vec<PathBuf> = vec![exe.clone(), program.clone()];
        protect.extend(canonical.iter().cloned());
        protect.extend(node_modules_root(canonical.as_deref()));
        if os == Os::Linux {
            protect.extend(
                ["/tmp/claude", "/private/tmp/claude"]
                    .map(PathBuf::from)
                    .into_iter()
                    .filter(|p| p.exists()),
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
            designed: if job.worktree {
                vec![cwd.clone()]
            } else {
                Vec::new()
            },
            srt_tmp: srt_tmp.as_deref().map(resolve_path),
            hides: resolve_all(&hides),
            deny_write: resolve_all(&exec_locations),
            protect: resolve_all(&protect),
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

mod launch;
mod policy;
pub use launch::*;
pub use policy::*;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_more;
