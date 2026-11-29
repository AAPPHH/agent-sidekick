use std::ffi::{OsStr, OsString};
use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

use super::*;

pub(crate) const SRT_SHARED_TMP: [&str; 2] = ["/tmp/claude", "/private/tmp/claude"];
pub(crate) const TMP_ROOTS: [&str; 2] = ["/tmp", "/var/tmp"];

pub(crate) const LINUX_SERVICE_DIRS: [&str; 4] = [
    "/var/snap/lxd",
    "/var/lib/lxd",
    "/var/lib/incus",
    "/var/lib/docker",
];

pub(crate) const ANTHROPIC_DOMAINS: [&str; 5] = [
    "api.anthropic.com",
    "*.anthropic.com",
    "claude.ai",
    "*.claude.ai",
    "*.claude.com",
];

pub(crate) const CHATGPT_DOMAINS: [&str; 4] = [
    "chatgpt.com",
    "*.chatgpt.com",
    "api.openai.com",
    "auth.openai.com",
];

pub(crate) const OPENROUTER_DOMAINS: [&str; 2] = ["openrouter.ai", "*.openrouter.ai"];

pub(crate) const LOOPBACK_NO_PROXY: [&str; 3] = ["localhost", "127.0.0.1", "::1"];

pub(crate) const LINK_LOCAL_NO_PROXY: [&str; 1] = ["169.254.0.0/16"];

pub(crate) const PRIVATE_NO_PROXY: [&str; 3] = ["10.0.0.0/8", "172.16.0.0/12", "192.168.0.0/16"];

pub(crate) fn port_suffix(s: &str) -> Option<u16> {
    let ok = !s.starts_with('0') && s.len() <= 5 && s.chars().all(|c| c.is_ascii_digit());
    ok.then(|| s.parse::<u16>().ok())
        .flatten()
        .filter(|p| *p > 0)
}

pub(crate) fn split_pattern_port(pattern: &str) -> String {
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

pub(crate) fn valid_host_pattern(val: &str) -> bool {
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
    pub hides: Vec<PathBuf>,
    pub deny_write: Vec<PathBuf>,
    pub protect: Vec<PathBuf>,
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
    pub deny_write: Vec<PathBuf>,
    pub domains: Vec<String>,
    pub unix_sockets: Vec<PathBuf>,
    pub all_unix_sockets: bool,
    pub loopback: bool,
}

pub(crate) fn dedup<T: PartialEq>(list: Vec<T>) -> Vec<T> {
    let mut out: Vec<T> = Vec::new();
    for item in list {
        if !out.contains(&item) {
            out.push(item);
        }
    }
    out
}

pub fn fold_lexical(path: &Path) -> Option<PathBuf> {
    if !path.has_root() {
        return None;
    }
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                if !out.pop() {
                    return None;
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    Some(out)
}

pub fn covers(os: Os, outer: &Path, inner: &Path) -> bool {
    if os != Os::Linux {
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
        } else if i.os == Os::Linux && TMP_ROOTS.iter().any(|t| c(path, Path::new(t))) {
            Some("is or contains a shared temp directory")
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

    fn folded(path: &Path) -> Result<PathBuf, String> {
        fold_lexical(path).ok_or_else(|| {
            format!(
                "refusing to open `{}` to the sandboxed job: the path is relative or leaves the root with `..`",
                path.display()
            )
        })
    }

    fn unshadow(os: Os, reads: Vec<PathBuf>, writes: &[PathBuf]) -> Result<Vec<PathBuf>, String> {
        const LIMIT: usize = 512;
        let writes: Vec<PathBuf> = writes
            .iter()
            .map(|w| fold_lexical(w).unwrap_or_else(|| w.clone()))
            .collect();
        let inside = |outer: &Path, inner: &Path| covers(os, outer, inner);
        let mut out = Vec::new();
        for read in reads {
            if !writes.iter().any(|w| w != &read && inside(&read, w)) {
                out.push(read);
                continue;
            }
            let mut dirs = vec![read.clone()];
            let mut parts = Vec::new();
            while let Some(dir) = dirs.pop() {
                let entries = match std::fs::read_dir(&dir) {
                    Ok(e) => e,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(e) => {
                        return Err(format!(
                            "refusing to open `{}` to the sandboxed job: it contains a writable directory and cannot be listed ({e}); list the subdirectories you need instead",
                            read.display()
                        ))
                    }
                };
                for path in entries.flatten().map(|e| e.path()) {
                    if writes.iter().any(|w| inside(w, &path)) || std::fs::metadata(&path).is_err()
                    {
                        continue;
                    }
                    if writes.iter().any(|w| inside(&path, w)) {
                        dirs.push(path);
                    } else {
                        parts.push(path);
                    }
                }
            }
            if parts.len() > LIMIT {
                return Err(format!(
                    "refusing to open `{}` to the sandboxed job: it contains the writable working directory and has more than {LIMIT} entries (a read-only mount of it would hide the writable one); list the subdirectories you need instead",
                    read.display()
                ));
            }
            out.extend(parts);
        }
        Ok(out)
    }

    pub fn compute(i: &PolicyInput) -> Result<Self, String> {
        let mut deny: Vec<PathBuf> = i.home.iter().cloned().collect();
        deny.extend(i.own_dirs.iter().cloned());
        if i.os == Os::Linux {
            deny.extend(["/run", "/var/run"].map(PathBuf::from));
            deny.extend(TMP_ROOTS.map(PathBuf::from));
            deny.extend(i.hides.iter().cloned());
        }
        deny.extend(i.extra_deny_read.iter().cloned());
        let mut wanted = vec![i.cwd.clone()];
        wanted.extend(i.git_paths.iter().cloned());
        wanted.extend(i.exe.iter().cloned());
        wanted.extend(i.program_dirs.iter().cloned());
        wanted.extend(i.state_dirs.iter().cloned());
        wanted.extend(i.ask_dir.iter().cloned());
        wanted.extend(i.srt_tmp.iter().cloned());
        wanted.push(i.job_dir.clone());
        wanted.extend(i.extra_allow_read.iter().cloned());
        let mut allow_read = Vec::new();
        for p in &wanted {
            let p = Self::folded(p)?;
            Self::check_open(i, &p)?;
            allow_read.push(p);
        }
        allow_read.extend(
            i.path_entries
                .iter()
                .filter_map(|p| fold_lexical(p))
                .filter(|p| {
                    i.home
                        .as_deref()
                        .is_some_and(|h| covers(i.os, h, p) && p.as_path() != h)
                        && Self::check_open(i, p).is_ok()
                }),
        );
        let mut allow_write: Vec<PathBuf> = Vec::new();
        if i.writable {
            allow_write.push(i.cwd.clone());
        }
        allow_write.extend(i.state_dirs.iter().cloned());
        allow_write.extend(i.ask_dir.iter().cloned());
        allow_write.push(i.job_dir.clone());
        let mut deny_write: Vec<PathBuf> = i.deny_write.clone();
        deny_write.extend(
            i.protect
                .iter()
                .filter(|p| allow_write.iter().any(|w| covers(i.os, w, p)))
                .cloned(),
        );
        if i.os != Os::Windows {
            deny_write.extend(SRT_SHARED_TMP.map(PathBuf::from));
        }
        if i.os == Os::Linux {
            allow_read = Self::unshadow(i.os, allow_read, &allow_write)?;
        }
        Ok(Self {
            deny_read: dedup(deny),
            allow_read: dedup(allow_read),
            allow_write: dedup(allow_write),
            deny_write: dedup(deny_write),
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
                "denyWrite": paths(&self.deny_write),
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

pub fn node_modules_root(canonical: Option<&Path>) -> Option<PathBuf> {
    canonical.and_then(|c| {
        c.ancestors()
            .filter(|a| a.file_name().is_some_and(|n| n == "node_modules"))
            .last()
            .map(Path::to_path_buf)
    })
}

pub fn state_dirs(backend: Option<&Backend>) -> Vec<PathBuf> {
    let Some(b) = backend else {
        return Vec::new();
    };
    match &b.kind {
        BackendKind::ClaudeOauth { config_dir, .. }
        | BackendKind::ClaudeEndpoint { config_dir, .. } => vec![config_dir.clone()],
        BackendKind::Codex { base_dir, .. } => vec![base_dir.clone()],
        BackendKind::OpenCode { base_dir, .. } => {
            let d = crate::harness::opencode::Dirs::new(base_dir);
            vec![d.home, d.config, d.data, d.state, d.cache]
        }
        BackendKind::Command { .. } => Vec::new(),
    }
}

pub fn exec_locations(backend: Option<&Backend>) -> Vec<PathBuf> {
    let Some(b) = backend else {
        return Vec::new();
    };
    let at = |base: &Path, names: &[&str]| -> Vec<PathBuf> {
        names.iter().map(|n| base.join(n)).collect()
    };
    match &b.kind {
        BackendKind::ClaudeOauth { config_dir, .. }
        | BackendKind::ClaudeEndpoint { config_dir, .. } => at(
            config_dir,
            &[
                "settings.json",
                "settings.local.json",
                "plugins",
                "hooks",
                "commands",
                "agents",
                "skills",
            ],
        ),
        BackendKind::Codex { base_dir, .. } => at(
            base_dir,
            &["config.toml", "hooks", "plugins", "skills", "prompts"],
        ),
        BackendKind::OpenCode { base_dir, .. } => {
            let d = crate::harness::opencode::Dirs::new(base_dir);
            let mut v = at(
                &d.config.join("opencode"),
                &[
                    "opencode.json",
                    "opencode.jsonc",
                    "config.json",
                    "config",
                    "plugin",
                    "plugins",
                    "command",
                    "commands",
                    "agent",
                    "agents",
                    "tool",
                    "tools",
                    "mode",
                    "modes",
                ],
            );
            v.push(d.home.join(".opencode"));
            v
        }
        BackendKind::Command { .. } => Vec::new(),
    }
}

pub fn ensure_exec_locations(locations: &[PathBuf]) -> std::io::Result<()> {
    for p in locations.iter().filter(|p| !p.exists()) {
        if let Some(parent) = p.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let name = p.file_name().and_then(OsStr::to_str).unwrap_or_default();
        if name.ends_with(".json") || name.ends_with(".jsonc") {
            std::fs::write(p, "{}")?;
        } else if name == "config" || name.ends_with(".toml") {
            std::fs::write(p, "")?;
        } else {
            std::fs::create_dir_all(p)?;
        }
    }
    Ok(())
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

pub(crate) fn linked_git_common(dir: &Path, dot_git: &Path) -> Option<PathBuf> {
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
        Err(_) if is_loopback_name(&host) => {
            let name = host.trim_end_matches('.');
            vec![
                format!("{name}:{port}"),
                format!("127.0.0.1:{port}"),
                format!("[::1]:{port}"),
            ]
        }
        Err(_) => vec![host],
    }
}

pub(crate) fn base_url_of(backend: &Backend) -> Option<&str> {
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

pub(crate) fn special_address(ip: &IpAddr) -> bool {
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
    if is_loopback_name(&host) || host.parse::<IpAddr>().is_ok() {
        return Vec::new();
    }
    let ips: Vec<(IpAddr, u16)> = resolve(&host, port)
        .into_iter()
        .map(|ip| ip.to_canonical())
        .filter(|ip| special_address(ip) && !link_local(ip))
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

pub fn is_loopback_name(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    h == "localhost" || h.ends_with(".localhost")
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    let h = host.trim_matches(['[', ']']);
    is_loopback_name(h) || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub fn link_local(ip: &IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(v4) => v4.is_link_local(),
        IpAddr::V6(v6) => v6.segments()[0] & 0xffc0 == 0xfe80,
    }
}

pub fn check_configured_domain(d: &str) -> Result<(), String> {
    check_domain(d)?;
    let host = split_pattern_port(d);
    let has_port = !d.ends_with(']')
        && d.rsplit_once(':')
            .is_some_and(|(_, p)| port_suffix(p).is_some());
    let literal = host.trim_matches(['[', ']']).parse::<IpAddr>().ok();
    if literal.is_some_and(|ip| ip.is_unspecified()) {
        return Err(format!(
            "`{d}` is an unspecified address and cannot be allowed"
        ));
    }
    let local = is_loopback_name(&host)
        || literal.is_some_and(|ip| ip.is_loopback() || special_address(&ip));
    if local && !has_port {
        return Err(format!(
            "`{d}` is a loopback, private or link-local host; give it a port (host:port)"
        ));
    }
    Ok(())
}

pub(crate) fn is_private_v4(host: &str) -> bool {
    host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_private())
}

pub(crate) fn is_link_local_v4(host: &str) -> bool {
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
