use std::ffi::{OsStr, OsString};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};

use anyhow::Context;
use serde::{Deserialize, Serialize};

use super::*;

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

pub(crate) fn env_name_eq(a: &OsStr, b: &OsStr, os: Os) -> bool {
    if os == Os::Windows {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}

pub(crate) fn set_env(env: &mut Vec<(OsString, OsString)>, name: &str, value: OsString, os: Os) {
    match env
        .iter_mut()
        .find(|(k, _)| env_name_eq(k, OsStr::new(name), os))
    {
        Some(slot) => slot.1 = value,
        None => env.push((name.into(), value)),
    }
}

pub(crate) fn keeps_sandbox_value(name: &OsStr, os: Os) -> bool {
    let n = name.to_string_lossy().to_ascii_lowercase();
    n.contains("proxy")
        || n.starts_with("git_config_")
        || n == "sandbox_runtime"
        || n == "java_tool_options"
        || (os == Os::Windows && WIN_KEPT_VARS.contains(&n.as_str()))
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
pub(crate) struct Spec {
    pub(crate) program: PathBuf,
    pub(crate) args: Vec<String>,
    pub(crate) env: Vec<(String, String)>,
    pub(crate) cwd: PathBuf,
    pub(crate) stdin: Option<String>,
    pub(crate) proxy_hosts: Vec<String>,
    pub(crate) dir: PathBuf,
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

pub(crate) fn exit_code_of(status: &std::process::ExitStatus) -> i32 {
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

pub fn probe_launcher(
    canary: Option<&Path>,
    write_target: Option<&Path>,
) -> anyhow::Result<ExitCode> {
    if canary.is_some_and(|c| std::fs::read(c).is_ok()) {
        eprintln!("the sandbox does not hide files outside its policy");
        return Ok(ExitCode::FAILURE);
    }
    if let Some(t) = write_target {
        let _ = std::fs::write(t, "agent-sidekick-probe");
    }
    println!("{PROBE_MARKER}");
    Ok(ExitCode::SUCCESS)
}

pub(crate) fn with_exe_dir_first(env: &mut Vec<(OsString, OsString)>, exe: &Path) {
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
