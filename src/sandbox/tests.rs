use super::*;
use crate::backends::ResolveDefaults;
use serde_json::{json, Value};

pub(super) fn p(s: &str) -> PathBuf {
    PathBuf::from(s)
}

pub(super) fn input() -> PolicyInput {
    PolicyInput {
        os: Os::Linux,
        home: Some(p("/home/u")),
        own_dirs: vec![
            p("/home/u/.config/agent-sidekick"),
            p("/home/u/.config/agent-sidekick/data"),
        ],
        cwd: p("/home/u/.config/agent-sidekick/data/work/worktrees/j1"),
        exe: Some(p("/home/u/bin/agent-sidekick")),
        job_dir: p("/home/u/.config/agent-sidekick/data/work/sandbox/abc"),
        designed: vec![p("/home/u/.config/agent-sidekick/data/work/worktrees")],
        ..PolicyInput::default()
    }
}

pub(super) fn backend(body: &str) -> Backend {
    let text = format!("[backends.b]\ndescription = \"d\"\ndefault = true\n{body}");
    let cfg: crate::config::Config = toml::from_str(&text).unwrap();
    let d = std::path::Path::new("/h");
    let defaults = ResolveDefaults {
        home: Some(d.join("home")),
        legacy_agent_config_dir: Some(d.join("home/.claude-sidekick")),
        config_dir: Some(d.join("cfg")),
    };
    crate::backends::resolve_with(&cfg, &defaults)
        .unwrap()
        .get("b")
        .unwrap()
        .clone()
}

fn os_env(pairs: &[(&str, &str)]) -> Vec<(OsString, OsString)> {
    pairs.iter().map(|(k, v)| (k.into(), v.into())).collect()
}

fn val<'a>(env: &'a [(OsString, OsString)], k: &str) -> Option<&'a str> {
    env.iter()
        .find(|(n, _)| n == k)
        .and_then(|(_, v)| v.to_str())
}

#[test]
fn policy_without_write_right_has_no_writable_cwd() {
    let pol = Policy::compute(&input()).unwrap();
    assert!(!pol.allow_write.contains(&input().cwd));
    assert!(pol.allow_read.contains(&input().cwd));
    assert!(pol.allow_write.contains(&input().job_dir));
    assert!(pol.deny_read.contains(&p("/home/u")));
    assert!(pol.deny_read.contains(&p("/run")));
    let mut with = input();
    with.writable = true;
    assert!(Policy::compute(&with)
        .unwrap()
        .allow_write
        .contains(&with.cwd));
}

#[test]
fn policy_denies_own_dirs_outside_home_and_sockets_on_linux_only() {
    let mut i = input();
    i.own_dirs = vec![p("/etc/sidekick"), p("/home/u/.config/x")];
    i.hides = vec![p("/var/lib/docker")];
    let pol = Policy::compute(&i).unwrap();
    assert!(pol.deny_read.contains(&p("/etc/sidekick")));
    assert!(pol.deny_read.contains(&p("/home/u/.config/x")));
    assert!(pol.deny_read.contains(&p("/var/lib/docker")));
    assert!(pol.deny_read.contains(&p("/tmp")) && pol.deny_read.contains(&p("/var/tmp")));
    assert!(pol.all_unix_sockets);
    i.os = Os::Mac;
    i.ask_socket = Some(p("/Users/u/ask/s"));
    let pol = Policy::compute(&i).unwrap();
    assert!(!pol.deny_read.contains(&p("/run")));
    assert!(!pol.deny_read.contains(&p("/var/lib/docker")));
    assert!(!pol.deny_read.contains(&p("/tmp")));
    assert!(!pol.all_unix_sockets);
    assert_eq!(pol.unix_sockets, vec![p("/Users/u/ask/s")]);
}

#[test]
fn policy_state_dirs_path_entries_and_extras() {
    let mut i = input();
    i.state_dirs = vec![p("/home/u/.claude-sidekick")];
    i.path_entries = vec![
        p("/usr/bin"),
        p("/home/u"),
        p("/home/u/.nvm/bin"),
        p("/home/u/.config"),
    ];
    i.extra_allow_read = vec![p("/opt/x")];
    i.extra_deny_read = vec![p("/data/secret")];
    i.ask_dir = Some(p("/home/u/ask/1"));
    let pol = Policy::compute(&i).unwrap();
    assert!(pol.allow_write.contains(&p("/home/u/.claude-sidekick")));
    assert!(pol.allow_write.contains(&p("/home/u/ask/1")));
    assert!(pol.allow_read.contains(&p("/home/u/.nvm/bin")));
    assert!(!pol.allow_read.contains(&p("/usr/bin")));
    assert!(!pol.allow_read.contains(&p("/home/u/.config")));
    assert!(!pol.allow_read.contains(&p("/home/u")));
    assert!(pol.allow_read.contains(&p("/opt/x")));
    assert!(pol.deny_read.contains(&p("/data/secret")));
}

#[test]
fn program_dirs_follow_symlinks_and_node_modules() {
    let dirs = program_dirs(
        Path::new("/home/u/.local/bin/codex"),
        Some(Path::new(
            "/home/u/.npm/lib/node_modules/@openai/codex/bin/codex.js",
        )),
    );
    assert_eq!(
        dirs,
        vec![
            p("/home/u/.local/bin"),
            p("/home/u/.npm/lib/node_modules/@openai/codex/bin"),
            p("/home/u/.npm/lib"),
        ]
    );
    let nested = program_dirs(
        Path::new("/x/node_modules/a/node_modules/b/cli.js"),
        Some(Path::new("/x/node_modules/a/node_modules/b/cli.js")),
    );
    assert!(nested.contains(&p("/x")));
    assert!(!nested.contains(&p("/x/node_modules/a")));
    assert_eq!(
        program_dirs(Path::new("claude"), None),
        Vec::<PathBuf>::new()
    );
}

#[test]
fn git_paths_walk_up_to_the_dot_git_entry() {
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().join("wt");
    let sub = wt.join("a/b");
    std::fs::create_dir_all(&sub).unwrap();
    let admin = dir.path().join("repo/.git/worktrees/j1");
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    let want = vec![wt.join(".git"), dir.path().join("repo/.git")];
    assert_eq!(git_paths(&wt), want);
    assert_eq!(git_paths(&sub), want);
    std::fs::remove_file(wt.join(".git")).unwrap();
    std::fs::create_dir(wt.join(".git")).unwrap();
    assert_eq!(git_paths(&sub), vec![wt.join(".git")]);
}

#[test]
fn domains_per_backend_type() {
    let cfg = SandboxConfig {
        domains: vec!["extra.example".into()],
        ..SandboxConfig::default()
    };
    let oauth = backend(
        "harness = \"claude\"\naccount = \"a@b.c\"\nsandbox_domains = [\"mine.test:8443\"]\n",
    );
    let d = backend_domains(&oauth, &cfg);
    assert!(d.contains(&"api.anthropic.com".to_owned()));
    assert!(d.contains(&"*.claude.com".to_owned()));
    assert!(d.contains(&"mine.test:8443".to_owned()));
    assert_eq!(d.last().unwrap(), "extra.example");
    let ep = backend("harness = \"claude\"\nbase_url = \"http://localhost:11434\"\n");
    assert_eq!(
        backend_domains(&ep, &SandboxConfig::default()),
        vec!["localhost:11434", "127.0.0.1:11434", "[::1]:11434"]
    );
    let ip = backend("harness = \"opencode\"\nprovider = \"openai-compatible\"\nbase_url = \"http://10.0.0.5:8000/v1\"\nmodels = [\"m\"]\n");
    assert_eq!(
        backend_domains(&ip, &SandboxConfig::default()),
        vec!["10.0.0.5:8000"]
    );
    assert_eq!(proxy_hosts(&ip), vec!["10.0.0.5"]);
    let named = backend("harness = \"opencode\"\nprovider = \"ollama\"\nbase_url = \"https://llm.example.org/api\"\nmodels = [\"m\"]\n");
    assert_eq!(
        backend_domains(&named, &SandboxConfig::default()),
        vec!["llm.example.org"]
    );
    let chat = backend("harness = \"codex\"\nauth = \"chatgpt\"\naccount = \"a@b.c\"\n");
    assert!(
        backend_domains(&chat, &SandboxConfig::default()).contains(&"auth.openai.com".to_owned())
    );
    let key = backend("harness = \"codex\"\nauth = \"api-key\"\n");
    assert_eq!(
        backend_domains(&key, &SandboxConfig::default()),
        vec!["api.openai.com"]
    );
    let cmd = backend("harness = \"command\"\ncommand = [\"/bin/true\", \"{prompt}\"]\n");
    assert!(backend_domains(&cmd, &SandboxConfig::default()).is_empty());
}

#[test]
fn base_url_entries_cover_ip_literals() {
    assert_eq!(base_url_entries("http://[::1]:9000/x"), vec!["[::1]:9000"]);
    assert_eq!(
        base_url_entries("https://user:pw@127.0.0.1/v1"),
        vec!["127.0.0.1:443"]
    );
    assert_eq!(base_url_entries("http://Example.COM"), vec!["example.com"]);
    assert!(base_url_entries("ftp://x").is_empty());
    assert!(base_url_entries("nonsense").is_empty());
}

#[test]
fn settings_json_shape_per_os() {
    let mut i = input();
    i.domains = vec!["a.example".into()];
    i.ask_socket = Some(p("/s"));
    i.loopback = true;
    let linux = Policy::compute(&i).unwrap().settings_json();
    assert_eq!(linux["network"]["allowedDomains"], json!(["a.example"]));
    assert_eq!(linux["network"]["allowAllUnixSockets"], json!(true));
    assert!(linux["network"].get("allowUnixSockets").is_none());
    assert!(linux["network"].get("allowLocalBinding").is_none());
    assert_eq!(
        linux["filesystem"]["denyWrite"],
        json!(["/tmp/claude", "/private/tmp/claude"])
    );
    assert!(linux["filesystem"]["allowRead"].is_array());
    i.os = Os::Mac;
    let mac = Policy::compute(&i).unwrap().settings_json();
    assert_eq!(mac["network"]["allowUnixSockets"], json!(["/s"]));
    assert!(mac["network"].get("allowAllUnixSockets").is_none());
    i.os = Os::Windows;
    let win = Policy::compute(&i).unwrap().settings_json();
    assert_eq!(win["network"]["allowLocalBinding"], json!(true));
    assert!(win["network"].get("allowAllUnixSockets").is_none());
    assert!(win["network"].get("allowUnixSockets").is_none());
}

#[test]
fn quoting_unix_and_windows() {
    assert_eq!(sh_quote("a'b c"), "'a'\\''b c'");
    assert_eq!(
        command_line(Path::new("/opt/it's/ask"), &["/d/s p/spec.json"], Os::Linux).unwrap(),
        "'/opt/it'\\''s/ask' sandbox-launch '/d/s p/spec.json'"
    );
    assert_eq!(
        command_line(
            Path::new("agent-sidekick.exe"),
            &["--probe", "D:\\d d\\c"],
            Os::Windows
        )
        .unwrap(),
        "agent-sidekick.exe sandbox-launch \"--probe\" \"D:\\d d\\c\""
    );
    for bad in ["\"", "%", "^", "&", "!", "<", ">", "|"] {
        let arg = format!("D:\\a{bad}b\\spec.json");
        assert!(
            command_line(Path::new("x.exe"), &[&arg], Os::Windows).is_err(),
            "{bad}"
        );
    }
    for bad in [
        "\"", "%", "^", "&", "!", "<", ">", "|", ",", ";", "=", "(", ")",
    ] {
        let exe = format!("a{bad}b.exe");
        assert!(
            command_line(Path::new(&exe), &["D:\\s"], Os::Windows).is_err(),
            "{bad}"
        );
    }
    assert!(command_line(Path::new("a b.exe"), &["D:\\s"], Os::Windows).is_err());
    assert!(command_line(Path::new("a&b"), &["/s&x"], Os::Linux).is_ok());
}

#[test]
fn version_gate() {
    assert_eq!(check_version("0.0.83\n").unwrap(), "0.0.83");
    assert_eq!(check_version("srt v0.0.99").unwrap(), "0.0.99");
    assert_eq!(check_version("0.0.100").unwrap(), "0.0.100");
    for bad in ["0.0.82", "0.1.0", "1.0.0"] {
        let e = check_version(bad).unwrap_err();
        assert!(
            e.contains(bad) && e.contains(">= 0.0.83") && e.contains("< 0.1.0"),
            "{e}"
        );
    }
    assert!(check_version("no version here").is_err());
    assert_eq!(parse_version("0.0.83-beta.1"), Some([0, 0, 83]));
}

#[test]
fn locate_order_and_errors() {
    let dir = tempfile::tempdir().unwrap();
    let envp = dir.path().join("env-srt");
    let cfgp = dir.path().join("cfg-srt");
    let pathp = dir.path().join("path-srt");
    for f in [&envp, &cfgp, &pathp] {
        std::fs::write(f, "").unwrap();
    }
    let on_path = || Some(pathp.clone());
    if cfg!(unix) {
        let got =
            |e: Option<&Path>, c: Option<&Path>| Srt::locate_with(e, c, &on_path).unwrap().program;
        assert_eq!(got(Some(&envp), Some(&cfgp)), envp);
        assert_eq!(got(None, Some(&cfgp)), cfgp);
        assert_eq!(got(None, None), pathp);
    }
    let missing = dir.path().join("nope");
    let e = Srt::locate_with(Some(&missing), Some(&cfgp), &on_path).unwrap_err();
    assert!(e.contains(ENV_SRT) && e.contains("does not exist"), "{e}");
    assert!(Srt::locate_with(None, None, &|| None).is_err());
}

#[test]
fn windows_cli_resolution() {
    let dir = tempfile::tempdir().unwrap();
    let pkg = dir
        .path()
        .join("node_modules/@anthropic-ai/sandbox-runtime");
    std::fs::create_dir_all(pkg.join("dist")).unwrap();
    std::fs::write(pkg.join("dist/cli.js"), "").unwrap();
    std::fs::write(dir.path().join("srt.cmd"), "").unwrap();
    let cli = pkg.join("dist/cli.js");
    assert_eq!(windows_cli(&dir.path().join("srt.cmd")), Some(cli.clone()));
    assert_eq!(windows_cli(&pkg), Some(cli.clone()));
    assert_eq!(windows_cli(&cli), Some(cli));
    assert_eq!(windows_cli(&dir.path().join("elsewhere/srt.cmd")), None);
}

#[test]
fn launcher_env_keeps_sandbox_values() {
    let inherited = os_env(&[
        ("PATH", "/usr/bin"),
        ("HTTP_PROXY", "http://sandbox:1"),
        ("https_proxy", "http://sandbox:1"),
        (
            "NO_PROXY",
            "localhost,127.0.0.1,::1,169.254.0.0/16,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16",
        ),
        ("GIT_CONFIG_COUNT", "1"),
        ("SANDBOX_RUNTIME", "1"),
    ]);
    let spec = os_env(&[
        ("PATH", "/spec/bin"),
        ("HTTP_PROXY", "http://evil:9"),
        ("GIT_CONFIG_COUNT", "9"),
        ("TOKEN", "t"),
        ("TMPDIR", "/tmp/claude"),
        ("NODE_USE_ENV_PROXY", "0"),
    ]);
    let env = merge_env(
        inherited,
        spec,
        Path::new("/d/job"),
        Os::Linux,
        &["localhost".to_owned()],
    );
    assert_eq!(val(&env, "PATH"), Some("/spec/bin"));
    assert_eq!(val(&env, "HTTP_PROXY"), Some("http://sandbox:1"));
    assert_eq!(val(&env, "GIT_CONFIG_COUNT"), Some("1"));
    assert_eq!(val(&env, "TOKEN"), Some("t"));
    assert_eq!(val(&env, "NODE_USE_ENV_PROXY"), Some("1"));
    let tmp = Path::new("/d/job").join("tmp");
    assert_eq!(val(&env, "TMPDIR"), tmp.to_str());
    assert_eq!(val(&env, "TEMP"), tmp.to_str());
    assert_eq!(
        val(&env, "NO_PROXY"),
        Some("169.254.0.0/16,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16")
    );
    assert!(val(&env, "GIT_CONFIG_GLOBAL").is_none());
}

#[test]
fn launcher_env_mac_and_windows() {
    let mac = merge_env(Vec::new(), Vec::new(), Path::new("/d/j"), Os::Mac, &[]);
    assert_eq!(
        val(&mac, "GIT_CONFIG_GLOBAL"),
        Path::new("/d/j").join("gitconfig").to_str()
    );
    let own = merge_env(
        Vec::new(),
        os_env(&[("GIT_CONFIG_GLOBAL", "/mine")]),
        Path::new("/d/j"),
        Os::Mac,
        &[],
    );
    assert_eq!(val(&own, "GIT_CONFIG_GLOBAL"), Some("/mine"));
    let win = merge_env(
        os_env(&[("USERPROFILE", "C:\\Users\\srt-sandbox"), ("Path", "C:\\w")]),
        os_env(&[("USERPROFILE", "C:\\Users\\me"), ("PATH", "C:\\spec")]),
        Path::new("D:\\j"),
        Os::Windows,
        &[],
    );
    assert_eq!(val(&win, "USERPROFILE"), Some("C:\\Users\\srt-sandbox"));
    assert_eq!(val(&win, "Path"), Some("C:\\spec"));
    assert!(val(&win, "TMPDIR").is_none());
}

#[test]
fn no_proxy_stripping() {
    let v = "localhost,127.0.0.1,::1,169.254.0.0/16,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16";
    assert_eq!(
        strip_no_proxy(v, &["[::1]".into()]),
        "169.254.0.0/16,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16"
    );
    assert_eq!(
        strip_no_proxy(v, &["192.168.1.5".into()]),
        "localhost,127.0.0.1,::1,169.254.0.0/16"
    );
    assert_eq!(strip_no_proxy(v, &["api.example.com".into()]), v);
    assert_eq!(strip_no_proxy(v, &[]), v);
}

#[test]
fn config_validation() {
    let abs = |s: &str| p(&format!("{}{s}", if cfg!(windows) { "C:" } else { "" }));
    let ok = SandboxConfig {
        srt: Some(abs("/x/srt")),
        domains: vec![
            "a.example".into(),
            "*.b.example:443".into(),
            "[::1]:80".into(),
        ],
        allow_read: vec![abs("/opt"), p("~/tools")],
        deny_read: vec![abs("/srv")],
    };
    assert!(ok.validate().is_ok());
    let bad_domain = SandboxConfig {
        domains: vec!["http://x".into()],
        ..SandboxConfig::default()
    };
    assert!(bad_domain
        .validate()
        .unwrap_err()
        .contains("sandbox.domains"));
    let bad_path = SandboxConfig {
        allow_read: vec![p("rel/dir")],
        ..SandboxConfig::default()
    };
    assert!(bad_path.validate().unwrap_err().contains("allow_read"));
    let cfg = crate::config::Config::parse(
        "[sandbox]\ndomains = [\"a.example\"]\n",
        Path::new("c.toml"),
    )
    .unwrap();
    assert_eq!(cfg.sandbox.domains, vec!["a.example"]);
    assert!(crate::config::Config::parse("[sandbox]\nbogus = 1\n", Path::new("c.toml")).is_err());
    assert!(crate::config::Config::parse(
        "[sandbox]\ndeny_read = [\"rel\"]\n",
        Path::new("c.toml")
    )
    .is_err());
    assert!(crate::config::Config::parse(
        "[backends.b]\ndescription=\"d\"\ncommand=[\"x\", \"{prompt}\"]\nharness=\"command\"\nsandbox_domains=[\"bad host\"]\n",
        Path::new("c.toml")
    )
    .map(|c| crate::backends::resolve(&c))
    .unwrap()
    .is_err());
}

#[test]
fn unavailable_sandbox_decisions() {
    let none = Status::unavailable("srt is not installed");
    assert!(!none.available());
    assert!(none
        .detail()
        .contains("npm install -g @anthropic-ai/sandbox-runtime"));
    let g = dispatch_gate(&none, HarnessKind::Claude, true).unwrap();
    assert!(!g.write_right);
    let w = g.warning.unwrap();
    assert!(
        w.starts_with("keine OS-Sandbox: srt is not installed"),
        "{w}"
    );
    assert!(
        w.ends_with("Job lief ohne Schreibrechte (Vorschlagsmodus)."),
        "{w}"
    );
    let read = dispatch_gate(&none, HarnessKind::Codex, false).unwrap();
    assert!(!read.write_right && read.warning.is_none());
    let e = dispatch_gate(&none, HarnessKind::Command, false).unwrap_err();
    assert!(
        e.contains("keine OS-Sandbox") && e.contains("srt is not installed"),
        "{e}"
    );
    let note = run_gate(&none, HarnessKind::OpenCode).unwrap().unwrap();
    assert!(
        note.starts_with("keine OS-Sandbox: srt is not installed"),
        "{note}"
    );
    assert!(run_gate(&none, HarnessKind::Command).is_err());
}

#[test]
fn available_sandbox_changes_nothing() {
    let info = Info {
        srt: Srt {
            program: p("/x/srt"),
            prefix: Vec::new(),
        },
        exe: p("/x/agent-sidekick"),
        version: "0.0.83".into(),
        loopback: false,
    };
    let st = Status::Available(info);
    assert!(st.detail().starts_with("srt 0.0.83 ("));
    assert_eq!(
        dispatch_gate(&st, HarnessKind::Command, true).unwrap(),
        DispatchGate {
            write_right: true,
            warning: None
        }
    );
    assert_eq!(run_gate(&st, HarnessKind::Claude).unwrap(), None);
}

#[test]
fn probe_with_missing_srt_reports_cleanly() {
    let cfg = SandboxConfig {
        srt: Some(p("/definitely/not/here/srt")),
        ..SandboxConfig::default()
    };
    let err = try_probe(&cfg, p("/x/agent-sidekick")).unwrap_err();
    assert!(err.contains("does not exist"), "{err}");
    let status = Status::unavailable(&err);
    assert!(!status.detail().contains('\n'));
    assert!(excerpt(&"x\n".repeat(400)).chars().count() <= REASON_MAX);
}

#[test]
fn guard_removes_job_files() {
    let dir = tempfile::tempdir().unwrap();
    let job = dir.path().join("job");
    let settings = dir.path().join("job.json");
    std::fs::create_dir_all(job.join("tmp")).unwrap();
    std::fs::write(&settings, "{}").unwrap();
    drop(JobGuard {
        paths: vec![job.clone(), settings.clone()],
    });
    assert!(!job.exists() && !settings.exists());
}

fn spec_of(line: &str) -> String {
    let quote = if cfg!(windows) { '"' } else { '\'' };
    line.trim_end_matches(quote)
        .rsplit_once(quote)
        .map(|(_, s)| s.to_owned())
        .unwrap()
}

pub(super) fn fake_info() -> Info {
    Info {
        srt: Srt {
            program: p("/x/srt"),
            prefix: vec!["/x/cli.js".into()],
        },
        exe: p("/x/agent-sidekick"),
        version: "0.0.83".into(),
        loopback: false,
    }
}

pub(super) fn sample_launch(program: &Path, args: &[&str]) -> Launch {
    Launch {
        program: program.to_path_buf(),
        args: args.iter().map(OsString::from).collect(),
        env: os_env(&[("PATH", "/usr/bin"), ("CODEX_HOME", "/tmp/sk-codex-home")]),
        stdin: Some("the prompt".into()),
        secrets: crate::redact::Secrets::new(["secret-token-value-12345"]),
        header: vec![
            "backend: g (codex)".into(),
            "sandbox: workspace-write".into(),
        ],
        cwd: None,
    }
}

#[test]
fn codex_flags_switch_to_the_outer_sandbox() {
    let mut l = sample_launch(
        Path::new("/bin/codex"),
        &[
            "exec",
            "--sandbox",
            "read-only",
            "--cd",
            "/w",
            "-c",
            "windows.sandbox=mxc",
            "-c",
            "mcp_servers.x=1",
            "-",
        ],
    );
    crate::harness::codex::outer_sandbox(&mut l);
    let args: Vec<_> = l
        .args
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        args,
        [
            "exec",
            "--sandbox",
            "danger-full-access",
            "--cd",
            "/w",
            "-c",
            "mcp_servers.x=1",
            "-"
        ]
    );
    assert!(l.header[1].starts_with("sandbox: danger-full-access"));
}

#[test]
fn wrap_builds_the_srt_launch_and_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("wt");
    std::fs::create_dir_all(&cwd).unwrap();
    let state = dir.path().join("state");
    let text = format!(
        "[backends.b]\ndescription = \"d\"\ndefault = true\ntype = \"claude-oauth\"\nconfig_dir = '{}'\n",
        state.display()
    );
    let cfg: crate::config::Config = toml::from_str(&text).unwrap();
    let defaults = ResolveDefaults {
        home: Some(p("/h/home")),
        legacy_agent_config_dir: Some(p("/h/legacy")),
        config_dir: Some(p("/h/cfg")),
    };
    let claude = crate::backends::resolve_with(&cfg, &defaults)
        .unwrap()
        .get("b")
        .unwrap()
        .clone();
    let job = JobSpec {
        cwd: &cwd,
        writable: false,
        backend: Some(&claude),
        ask: None,
        root: dir.path(),
        worktree: false,
    };
    let launch = sample_launch(Path::new("/bin/echo"), &["hi"]);
    let (wrapped, guard) = fake_info()
        .wrap(launch, &job, &SandboxConfig::default())
        .unwrap();
    assert_eq!(wrapped.program, p("/x/srt"));
    assert!(wrapped.stdin.is_none());
    assert_eq!(wrapped.args[0], "/x/cli.js");
    assert_eq!(wrapped.args[1], "-s");
    assert_eq!(wrapped.args[3], "-c");
    let line = wrapped.args[4].to_string_lossy().into_owned();
    let quote = if cfg!(windows) { '"' } else { '\'' };
    assert!(
        line.contains(&format!(" sandbox-launch {quote}"))
            && line.ends_with(&format!("spec.json{quote}")),
        "{line}"
    );
    assert!(wrapped
        .header
        .last()
        .unwrap()
        .starts_with("sandbox: srt 0.0.83 ("));
    assert!(wrapped.header.last().unwrap().ends_with("cwd read-only"));
    assert_eq!(wrapped.secrets.values(), ["secret-token-value-12345"]);
    let settings: Value =
        serde_json::from_slice(&std::fs::read(&wrapped.args[2]).unwrap()).unwrap();
    let write = settings["filesystem"]["allowWrite"].as_array().unwrap();
    assert!(!write.contains(&json!(resolve_path(&cwd))));
    assert!(write.contains(&json!(resolve_path(&state))));
    let deny_write = settings["filesystem"]["denyWrite"].as_array().unwrap();
    assert!(deny_write.contains(&json!(resolve_path(&state.join("settings.json")))));
    assert!(deny_write.contains(&json!(resolve_path(&state.join("hooks")))));
    let spec_path = spec_of(&line);
    let spec: Value = serde_json::from_slice(&std::fs::read(&spec_path).unwrap()).unwrap();
    assert_eq!(spec["stdin"], json!("the prompt"));
    assert_eq!(spec["args"], json!(["hi"]));
    assert!(Path::new(&spec_path).parent().unwrap().join("tmp").is_dir());
    let settings_file = PathBuf::from(&wrapped.args[2]);
    drop(guard);
    assert!(!Path::new(&spec_path).exists() && !settings_file.exists());
    let (writable, _g) = fake_info()
        .wrap(
            sample_launch(Path::new("/bin/echo"), &[]),
            &JobSpec {
                writable: true,
                ..job
            },
            &SandboxConfig::default(),
        )
        .unwrap();
    let settings: Value =
        serde_json::from_slice(&std::fs::read(&writable.args[2]).unwrap()).unwrap();
    assert!(settings["filesystem"]["allowWrite"]
        .as_array()
        .unwrap()
        .contains(&json!(resolve_path(&cwd))));
}

#[test]
fn settings_json_has_every_key_srt_requires() {
    let settings = Policy::compute(&input()).unwrap().settings_json();
    for (outer, inner) in [
        ("network", "allowedDomains"),
        ("network", "deniedDomains"),
        ("filesystem", "denyRead"),
        ("filesystem", "allowWrite"),
        ("filesystem", "denyWrite"),
    ] {
        assert!(settings[outer][inner].is_array(), "{outer}.{inner}");
    }
    assert_eq!(settings["network"]["deniedDomains"], json!([]));
}

#[test]
fn policy_refuses_paths_that_reopen_secrets() {
    let refused = |edit: &dyn Fn(&mut PolicyInput)| {
        let mut i = input();
        edit(&mut i);
        Policy::compute(&i).unwrap_err()
    };
    assert!(refused(&|i| i.cwd = p("/home/u")).contains("home directory"));
    assert!(refused(&|i| i.cwd = p("/home")).contains("home directory"));
    assert!(refused(&|i| i.cwd = p("/home/u/.config")).contains("config or data"));
    assert!(
        refused(&|i| i.cwd = p("/home/u/.config/agent-sidekick/data")).contains("config or data")
    );
    assert!(
        refused(&|i| i.cwd = p("/home/u/.config/agent-sidekick/data/secret-dir"))
            .contains("inside the sidekick")
    );
    assert!(
        refused(&|i| i.program_dirs = vec![p("/home/u/.config/agent-sidekick")])
            .contains("config or data")
    );
    assert!(refused(&|i| i.git_paths = vec![p("/home/u")]).contains("home directory"));
    assert!(refused(&|i| i.extra_allow_read = vec![p("/")]).contains("home directory"));
    assert!(refused(&|i| i.state_dirs = vec![p("/home/u/.config")]).contains("config or data"));
    assert!(refused(&|i| i.state_dirs = vec![p("/home/u")]).contains("home directory"));
    let mut ok = input();
    ok.state_dirs = vec![p("/home/u/.config/agent-sidekick/claude")];
    ok.ask_dir = Some(p("/home/u/.config/agent-sidekick/data/work/ask/j"));
    ok.path_entries = vec![p("/home/u/.config"), p("/home/u"), p("/home/u/.nvm/bin")];
    let pol = Policy::compute(&ok).unwrap();
    assert!(pol.allow_read.contains(&p("/home/u/.nvm/bin")));
    assert!(!pol.allow_read.contains(&p("/home/u/.config")));
    assert!(!pol.allow_read.contains(&p("/home/u")));
    assert!(pol.allow_read.contains(&ok.cwd));
    let mut windows = input();
    windows.os = Os::Windows;
    windows.home = Some(p("C:/Users/U"));
    windows.own_dirs = vec![p("c:/users/u/appdata/agent-sidekick")];
    windows.cwd = p("C:/USERS/u/AppData");
    assert!(Policy::compute(&windows).is_err());
}

#[test]
fn own_dirs_are_denied_even_inside_home() {
    let pol = Policy::compute(&input()).unwrap();
    assert!(pol.deny_read.contains(&p("/home/u/.config/agent-sidekick")));
    assert!(pol
        .deny_read
        .contains(&p("/home/u/.config/agent-sidekick/data")));
}

#[test]
fn domain_validation_mirrors_srt() {
    for ok in [
        "example.com",
        "*.example.com",
        "*.a.example.com:8443",
        "localhost",
        "localhost:8080",
        "127.0.0.1:9000",
        "[::1]",
        "[::1]:443",
        "[2001:db8::1]:1",
        "a.b:65535",
    ] {
        assert!(check_domain(ok).is_ok(), "{ok}");
    }
    for bad in [
        "",
        "*",
        "*.com",
        "*.",
        "foo",
        "http://a.b",
        "a.b/c",
        "a.b:0",
        "a.b:65536",
        "a.b:080",
        "a.b:x",
        "::1",
        "::1:443",
        "[::1",
        "[::1]junk",
        ".a.b",
        "a.b.",
        "a*.b.c",
        "a.b:443.evil.com",
    ] {
        assert!(check_domain(bad).is_err(), "{bad}");
    }
}

#[test]
fn every_entry_we_generate_is_a_valid_domain() {
    for url in [
        "http://127.0.0.1:9000/v1",
        "http://localhost:11434",
        "https://[::1]:8443",
        "https://llm.example.org",
        "http://10.1.2.3",
    ] {
        for entry in base_url_entries(url) {
            assert!(check_domain(&entry).is_ok(), "{url}: {entry}");
        }
    }
    for ip in ["127.0.0.1", "10.0.0.5", "::1", "fd00::1"] {
        let entry = literal_entry(&ip.parse().unwrap(), 8080);
        assert!(check_domain(&entry).is_ok(), "{entry}");
    }
    assert!(check_domain("intranet").is_err());
    for d in ANTHROPIC_DOMAINS
        .iter()
        .chain(&CHATGPT_DOMAINS)
        .chain(&OPENROUTER_DOMAINS)
    {
        assert!(check_domain(d).is_ok(), "{d}");
    }
}

#[test]
fn a_dotless_base_url_host_fails_the_wrap_with_a_clear_error() {
    let dir = tempfile::tempdir().unwrap();
    let b = backend(
        "harness = \"opencode\"\nprovider = \"openai-compatible\"\nbase_url = \"http://intranet:8080/v1\"\nmodel = \"m\"\n",
    );
    let job = JobSpec {
        cwd: dir.path(),
        writable: false,
        backend: Some(&b),
        ask: None,
        root: dir.path(),
        worktree: false,
    };
    let err = fake_info()
        .wrap(
            sample_launch(Path::new("/bin/echo"), &[]),
            &job,
            &SandboxConfig::default(),
        )
        .unwrap_err();
    assert!(err.contains("fully qualified"), "{err}");
}

#[test]
fn windows_loopback_retry_matches_the_raw_stderr() {
    let long = format!("{} allowLocalBinding is required", "x".repeat(2000));
    assert!(wants_loopback(Os::Windows, &long));
    assert!(!excerpt(&long).contains("allowLocalBinding"));
    assert!(!wants_loopback(Os::Linux, &long));
    assert!(!wants_loopback(Os::Windows, "other failure"));
}

#[test]
fn hostnames_resolving_to_local_addresses_get_literal_entries() {
    let b = backend(
        "harness = \"opencode\"\nprovider = \"openai-compatible\"\nbase_url = \"http://llm.internal.example:8080/v1\"\nmodel = \"m\"\n",
    );
    let local = |_: &str, _: u16| {
        vec![
            "127.0.0.1".parse().unwrap(),
            "10.1.2.3".parse().unwrap(),
            "93.184.216.34".parse().unwrap(),
            "::1".parse().unwrap(),
            "::ffff:127.0.0.1".parse().unwrap(),
        ]
    };
    let found = resolved_specials(&b, &local);
    let entries: Vec<String> = found
        .iter()
        .map(|(ip, port)| literal_entry(ip, *port))
        .collect();
    assert_eq!(entries, ["127.0.0.1:8080", "10.1.2.3:8080", "[::1]:8080"]);
    assert!(resolved_specials(&b, &|_, _| vec!["93.184.216.34".parse().unwrap()]).is_empty());
    let literal = backend(
        "harness = \"opencode\"\nprovider = \"openai-compatible\"\nbase_url = \"http://127.0.0.1:8080/v1\"\nmodel = \"m\"\n",
    );
    assert!(resolved_specials(&literal, &local).is_empty());
    let hosts: Vec<String> = found.iter().map(|(ip, _)| ip.to_string()).collect();
    let v = "localhost,127.0.0.1,::1,169.254.0.0/16,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16";
    assert_eq!(strip_no_proxy(v, &hosts), "169.254.0.0/16");
    assert_eq!(
        strip_no_proxy(v, &["169.254.1.1".into()]),
        "localhost,127.0.0.1,::1,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16"
    );
}

#[test]
fn read_only_backends_stay_read_only() {
    let ro = backend("harness = \"codex\"\nauth = \"api-key\"\nread_only = true\n");
    let rw = backend("harness = \"codex\"\nauth = \"api-key\"\n");
    assert!(!job_writable(true, &ro));
    assert!(job_writable(true, &rw));
    assert!(!job_writable(false, &rw));
}

#[test]
fn staleness_rules() {
    let hour = Duration::from_secs(3600);
    assert!(!is_stale(None, hour));
    assert!(is_stale(None, Duration::from_secs(90_000)));
    assert!(is_stale(Some(Duration::from_secs(601)), hour));
    assert!(!is_stale(Some(Duration::from_secs(5)), hour));
}

#[cfg(unix)]
#[test]
fn stale_entries_are_swept() {
    let work = tempfile::tempdir().unwrap();
    let base = work.path().join("sandbox");
    let old = |path: &Path, secs: u64| {
        let f = std::fs::File::open(path).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(secs))
            .unwrap();
    };
    let stale = base.join("stale");
    let live = base.join("live");
    let unlaunched = base.join("unlaunched");
    for d in [&stale, &live, &unlaunched] {
        std::fs::create_dir_all(d.join("tmp")).unwrap();
    }
    std::fs::write(unlaunched.join("spec.json"), "{}").unwrap();
    std::fs::write(live.join("spec.json"), "{}").unwrap();
    old(&unlaunched.join("spec.json"), 3600);
    old(&stale, 90_000);
    assert_eq!(sweep_stale(work.path()), 2);
    assert!(!stale.exists() && !unlaunched.exists() && live.exists());
    assert_eq!(sweep_stale(&work.path().join("nothing")), 0);
}

#[cfg(unix)]
#[test]
fn job_directories_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("wt");
    std::fs::create_dir_all(&cwd).unwrap();
    let job = JobSpec {
        cwd: &cwd,
        writable: false,
        backend: None,
        ask: None,
        root: dir.path(),
        worktree: false,
    };
    let (wrapped, _guard) = fake_info()
        .wrap(
            sample_launch(Path::new("/bin/echo"), &[]),
            &job,
            &SandboxConfig::default(),
        )
        .unwrap();
    let line = wrapped.args[4].to_string_lossy().into_owned();
    let spec = PathBuf::from(spec_of(&line));
    let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir.path().join("sandbox")), 0o700);
    assert_eq!(mode(spec.parent().unwrap()), 0o700);
    assert_eq!(mode(&spec.parent().unwrap().join("tmp")), 0o700);
    assert_eq!(mode(&spec), 0o600);
}

#[test]
fn wrap_refuses_a_cwd_that_reopens_the_home_directory() {
    let dir = tempfile::tempdir().unwrap();
    let home = crate::paths::home_dir().unwrap();
    let job = JobSpec {
        cwd: &home,
        writable: false,
        backend: None,
        ask: None,
        root: dir.path(),
        worktree: false,
    };
    let err = fake_info()
        .wrap(
            sample_launch(Path::new("/bin/echo"), &[]),
            &job,
            &SandboxConfig::default(),
        )
        .unwrap_err();
    assert!(err.contains("home directory"), "{err}");
}

#[test]
fn probe_launcher_demands_that_the_canary_is_hidden() {
    let dir = tempfile::tempdir().unwrap();
    let canary = dir.path().join("canary");
    std::fs::write(&canary, "x").unwrap();
    assert_eq!(
        format!("{:?}", probe_launcher(Some(&canary), None).unwrap()),
        format!("{:?}", ExitCode::FAILURE)
    );
    assert_eq!(
        format!(
            "{:?}",
            probe_launcher(Some(&dir.path().join("hidden")), None).unwrap()
        ),
        format!("{:?}", ExitCode::SUCCESS)
    );
}

#[test]
fn only_a_quick_bwrap_mount_failure_counts_as_a_lost_start_race() {
    let msg = "bwrap: Can't get type of source /w/.gitconfig: No such file or directory\n";
    assert!(lost_start_race(Some(1), msg, Duration::from_millis(400)));
    for other in [
        "bwrap: Can't find source path /w/.gitconfig: No such file or directory\n",
        "bwrap: Can't create file at /tmp/srt-mux-1-0.sock: Read-only file system\n",
    ] {
        assert!(lost_start_race(Some(1), other, Duration::from_millis(400)));
    }
    assert!(!lost_start_race(Some(2), msg, Duration::from_millis(400)));
    assert_eq!(
        lost_start_race(Some(16), "", Duration::from_secs(2)),
        cfg!(windows)
    );
    assert!(!lost_start_race(Some(16), "output", Duration::from_secs(2)));
    assert!(!lost_start_race(Some(1), msg, Duration::from_secs(30)));
    assert!(!lost_start_race(
        Some(1),
        "other failure",
        Duration::from_millis(400)
    ));
    assert!(start_backoff(1) < start_backoff(3) + Duration::from_millis(255));
}
