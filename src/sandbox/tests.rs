use super::*;
use crate::backends::ResolveDefaults;
use serde_json::{json, Value};

fn p(s: &str) -> PathBuf {
    PathBuf::from(s)
}

fn input() -> PolicyInput {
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
        ..PolicyInput::default()
    }
}

fn backend(body: &str) -> Backend {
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
    let pol = Policy::compute(&input());
    assert!(!pol.allow_write.contains(&input().cwd));
    assert!(pol.allow_read.contains(&input().cwd));
    assert!(pol.allow_write.contains(&input().job_dir));
    assert!(pol.deny_read.contains(&p("/home/u")));
    assert!(pol.deny_read.contains(&p("/run")));
    let mut with = input();
    with.writable = true;
    assert!(Policy::compute(&with).allow_write.contains(&with.cwd));
}

#[test]
fn policy_denies_own_dirs_outside_home_and_sockets_on_linux_only() {
    let mut i = input();
    i.own_dirs = vec![p("/etc/sidekick"), p("/home/u/.config/x")];
    i.socket_hides = vec![p("/tmp/ssh-abc")];
    let pol = Policy::compute(&i);
    assert!(pol.deny_read.contains(&p("/etc/sidekick")));
    assert!(!pol.deny_read.contains(&p("/home/u/.config/x")));
    assert!(pol.deny_read.contains(&p("/tmp/ssh-abc")));
    assert!(pol.all_unix_sockets);
    i.os = Os::Mac;
    i.ask_socket = Some(p("/Users/u/ask/s"));
    let pol = Policy::compute(&i);
    assert!(!pol.deny_read.contains(&p("/run")));
    assert!(!pol.deny_read.contains(&p("/tmp/ssh-abc")));
    assert!(!pol.all_unix_sockets);
    assert_eq!(pol.unix_sockets, vec![p("/Users/u/ask/s")]);
}

#[test]
fn policy_state_dirs_path_entries_and_extras() {
    let mut i = input();
    i.state_dirs = vec![
        p("/home/u/.claude-sidekick"),
        p("/home/u/.config"),
        p("/home/u"),
    ];
    i.path_entries = vec![
        p("/usr/bin"),
        p("/home/u"),
        p("/home/u/.nvm/bin"),
        p("/home/u/.config"),
    ];
    i.extra_allow_read = vec![p("/opt/x")];
    i.extra_deny_read = vec![p("/data/secret")];
    i.ask_dir = Some(p("/home/u/ask/1"));
    let pol = Policy::compute(&i);
    assert!(pol.allow_write.contains(&p("/home/u/.claude-sidekick")));
    assert!(pol.allow_write.contains(&p("/home/u/ask/1")));
    assert!(!pol.allow_write.contains(&p("/home/u/.config")));
    assert!(!pol.allow_write.contains(&p("/home/u")));
    assert!(pol.allow_read.contains(&p("/home/u/.nvm/bin")));
    assert!(!pol.allow_read.contains(&p("/usr/bin")));
    assert!(!pol.allow_read.contains(&p("/home/u/.config")));
    assert!(!pol.allow_read.contains(&p("/home/u")));
    assert!(pol.allow_read.contains(&p("/opt/x")));
    assert!(pol.deny_read.contains(&p("/data/secret")));
}

#[test]
fn state_dirs_read_the_launch_env() {
    let env = os_env(&[
        ("CLAUDE_CONFIG_DIR", "/c"),
        ("HOME", "/h/sandbox"),
        ("PATH", "/usr/bin"),
        ("CODEX_HOME", ""),
        ("XDG_DATA_HOME", "/x/data"),
    ]);
    assert_eq!(
        state_dirs(&env, Some(Path::new("/home/u"))),
        vec![p("/c"), p("/h/sandbox"), p("/x/data")]
    );
    let same = os_env(&[("HOME", "/home/u")]);
    assert!(state_dirs(&same, Some(Path::new("/home/u"))).is_empty());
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
fn linked_worktree_common_dir() {
    let dir = tempfile::tempdir().unwrap();
    let wt = dir.path().join("wt");
    std::fs::create_dir(&wt).unwrap();
    let admin = dir.path().join("repo/.git/worktrees/j1");
    std::fs::write(wt.join(".git"), format!("gitdir: {}\n", admin.display())).unwrap();
    assert_eq!(linked_git_common(&wt), Some(dir.path().join("repo/.git")));
    assert_eq!(linked_git_common(dir.path()), None);
    std::fs::remove_file(wt.join(".git")).unwrap();
    std::fs::create_dir(wt.join(".git")).unwrap();
    assert_eq!(linked_git_common(&wt), None);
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
        vec!["localhost:11434", "127.0.0.1:11434"]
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
    let linux = Policy::compute(&i).settings_json();
    assert_eq!(linux["network"]["allowedDomains"], json!(["a.example"]));
    assert_eq!(linux["network"]["allowAllUnixSockets"], json!(true));
    assert!(linux["network"].get("allowUnixSockets").is_none());
    assert!(linux["network"].get("allowLocalBinding").is_none());
    assert_eq!(linux["filesystem"]["denyWrite"], json!([]));
    assert!(linux["filesystem"]["allowRead"].is_array());
    i.os = Os::Mac;
    let mac = Policy::compute(&i).settings_json();
    assert_eq!(mac["network"]["allowUnixSockets"], json!(["/s"]));
    assert!(mac["network"].get("allowAllUnixSockets").is_none());
    i.os = Os::Windows;
    let win = Policy::compute(&i).settings_json();
    assert_eq!(win["network"]["allowLocalBinding"], json!(true));
    assert!(win["network"].get("allowAllUnixSockets").is_none());
    assert!(win["network"].get("allowUnixSockets").is_none());
}

#[test]
fn quoting_unix_and_windows() {
    assert_eq!(sh_quote("a'b c"), "'a'\\''b c'");
    assert_eq!(
        command_line(Path::new("/opt/it's/ask"), "/d/s p/spec.json", Os::Linux).unwrap(),
        "'/opt/it'\\''s/ask' sandbox-launch '/d/s p/spec.json'"
    );
    assert_eq!(
        command_line(
            Path::new("agent-sidekick.exe"),
            "D:\\d d\\spec.json",
            Os::Windows
        )
        .unwrap(),
        "agent-sidekick.exe sandbox-launch \"D:\\d d\\spec.json\""
    );
    for bad in ["\"", "%", "^", "&", "!", "<", ">", "|"] {
        let arg = format!("D:\\a{bad}b\\spec.json");
        assert!(
            command_line(Path::new("x.exe"), &arg, Os::Windows).is_err(),
            "{bad}"
        );
        let exe = format!("a{bad}b.exe");
        assert!(
            command_line(Path::new(&exe), "D:\\s", Os::Windows).is_err(),
            "{bad}"
        );
    }
    assert!(command_line(Path::new("a b.exe"), "D:\\s", Os::Windows).is_err());
    assert!(command_line(Path::new("a&b"), "/s&x", Os::Linux).is_ok());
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
    let got =
        |e: Option<&Path>, c: Option<&Path>| Srt::locate_with(e, c, &on_path).unwrap().program;
    assert_eq!(got(Some(&envp), Some(&cfgp)), envp);
    assert_eq!(got(None, Some(&cfgp)), cfgp);
    assert_eq!(got(None, None), pathp);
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
    assert_eq!(val(&env, "TMPDIR"), Some("/d/job/tmp"));
    assert_eq!(val(&env, "TEMP"), Some("/d/job/tmp"));
    assert_eq!(
        val(&env, "NO_PROXY"),
        Some("169.254.0.0/16,10.0.0.0/8,172.16.0.0/12,192.168.0.0/16")
    );
    assert!(val(&env, "GIT_CONFIG_GLOBAL").is_none());
}

#[test]
fn launcher_env_mac_and_windows() {
    let mac = merge_env(Vec::new(), Vec::new(), Path::new("/d/j"), Os::Mac, &[]);
    assert_eq!(val(&mac, "GIT_CONFIG_GLOBAL"), Some("/d/j/gitconfig"));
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
    let ok = SandboxConfig {
        srt: Some(p("/x/srt")),
        domains: vec![
            "a.example".into(),
            "*.b.example:443".into(),
            "[::1]:80".into(),
        ],
        allow_read: vec![p("/opt"), p("~/tools")],
        deny_read: vec![p("/srv")],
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
        "[sandbox]\ndomains = [\"a.example\"]\nsrt = \"/x/srt\"\n",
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
    let err = try_probe(&cfg).unwrap_err();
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

fn fake_info() -> Info {
    Info {
        srt: Srt {
            program: p("/x/srt"),
            prefix: vec!["/x/cli.js".into()],
        },
        version: "0.0.83".into(),
        loopback: false,
    }
}

fn sample_launch(program: &Path, args: &[&str]) -> Launch {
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
    let job = JobSpec {
        cwd: &cwd,
        writable: false,
        backend: None,
        ask: None,
        root: dir.path(),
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
    assert!(
        line.contains(" sandbox-launch '") && line.ends_with("spec.json'"),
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
    assert!(!write.contains(&json!(cwd.to_string_lossy())));
    assert!(write.contains(&json!("/tmp/sk-codex-home")));
    let spec_path = line
        .rsplit_once(" '")
        .map(|(_, s)| s.trim_end_matches('\'').to_owned())
        .unwrap();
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
        .contains(&json!(cwd.to_string_lossy())));
}
