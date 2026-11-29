use super::tests::{backend, input, p};
use super::*;

fn refused(edit: &dyn Fn(&mut PolicyInput)) -> String {
    let mut i = input();
    edit(&mut i);
    Policy::compute(&i).unwrap_err()
}

#[test]
fn linux_denies_both_temp_roots_as_a_whole_and_refuses_paths_that_reopen_them() {
    let pol = Policy::compute(&input()).unwrap();
    assert!(pol.deny_read.contains(&p("/tmp")) && pol.deny_read.contains(&p("/var/tmp")));
    let mut ok = input();
    ok.cwd = p("/tmp/work/repo");
    ok.srt_tmp = Some(p("/tmp/sk-ab"));
    ok.ask_dir = Some(p("/tmp/sk-cd"));
    let pol = Policy::compute(&ok).unwrap();
    for allowed in ["/tmp/work/repo", "/tmp/sk-ab", "/tmp/sk-cd"] {
        assert!(pol.allow_read.contains(&p(allowed)), "{allowed}");
    }
    assert!(refused(&|i| i.cwd = p("/tmp")).contains("temp"));
    assert!(refused(&|i| i.extra_allow_read = vec![p("/var/tmp")]).contains("temp"));
    let mut mac = input();
    mac.os = Os::Mac;
    mac.cwd = p("/tmp");
    assert!(Policy::compute(&mac).is_ok());
}

#[test]
fn paths_are_folded_lexically_and_relative_or_escaping_ones_are_refused() {
    assert_eq!(fold_lexical(Path::new("/a/./b/../c")), Some(p("/a/c")));
    assert_eq!(fold_lexical(Path::new("/a/../..")), None);
    assert_eq!(fold_lexical(Path::new("rel/x")), None);
    let err = refused(&|i| i.extra_allow_read = vec![p("/opt/../home/u")]);
    assert!(err.contains("home"), "{err}");
    assert!(refused(&|i| i.extra_allow_read = vec![p("rel")]).contains("relative"));
    let mut ok = input();
    ok.extra_allow_read = vec![p("/opt/x/../y")];
    ok.path_entries = vec![p("rel/bin"), p("/home/u/.nvm/../.nvm/bin")];
    let pol = Policy::compute(&ok).unwrap();
    assert!(pol.allow_read.contains(&p("/opt/y")));
    assert!(pol.allow_read.contains(&p("/home/u/.nvm/bin")));
    assert!(!pol.allow_read.iter().any(|a| a.starts_with("rel")));
    let mut mac = input();
    mac.os = Os::Mac;
    mac.cwd = p("/home/U/.Config/Agent-Sidekick/data");
    assert!(Policy::compute(&mac).is_err());
}

#[test]
fn only_the_dispatch_worktree_is_exempt_inside_the_data_dir() {
    let cwd = "/home/u/.config/agent-sidekick/data/work/worktrees/j1";
    let mut run = input();
    run.designed = Vec::new();
    let err = Policy::compute(&run).unwrap_err();
    assert!(err.contains("inside the sidekick"), "{err}");
    let mut dispatch = input();
    dispatch.designed = vec![p(cwd)];
    assert!(Policy::compute(&dispatch).is_ok());
    dispatch.cwd = p("/home/u/.config/agent-sidekick/data/work/worktrees/j2");
    assert!(Policy::compute(&dispatch).is_err());
}

#[test]
fn deny_write_covers_exec_locations_and_binaries_under_a_writable_root() {
    let mut i = input();
    i.writable = true;
    i.cwd = p("/w/repo");
    i.designed = Vec::new();
    i.own_dirs = vec![p("/o")];
    i.job_dir = p("/o/j");
    i.protect = vec![
        p("/w/repo/target/release/agent-sidekick"),
        p("/usr/bin/node"),
        p("/w/repo/node_modules"),
    ];
    i.deny_write = vec![p("/s/claude/settings.json")];
    let pol = Policy::compute(&i).unwrap();
    assert_eq!(
        pol.deny_write,
        vec![
            p("/s/claude/settings.json"),
            p("/w/repo/target/release/agent-sidekick"),
            p("/w/repo/node_modules"),
            p("/tmp/claude"),
            p("/private/tmp/claude")
        ]
    );
    i.writable = false;
    assert_eq!(
        Policy::compute(&i).unwrap().deny_write,
        vec![
            p("/s/claude/settings.json"),
            p("/tmp/claude"),
            p("/private/tmp/claude")
        ]
    );
    i.os = Os::Windows;
    assert_eq!(
        Policy::compute(&i).unwrap().deny_write,
        vec![p("/s/claude/settings.json")]
    );
}

#[test]
fn state_dirs_come_from_the_backend_never_from_the_environment() {
    assert!(state_dirs(None).is_empty());
    let cmd = backend("harness = \"command\"\ncommand = [\"/bin/true\", \"{prompt}\"]\n");
    assert!(state_dirs(Some(&cmd)).is_empty());
    let claude = backend("harness = \"claude\"\n");
    let dirs = state_dirs(Some(&claude));
    assert_eq!(dirs.len(), 1);
    let codex = backend("harness = \"codex\"\nauth = \"api-key\"\n");
    assert!(
        state_dirs(Some(&codex))[0].ends_with("codex/b")
            || state_dirs(Some(&codex))[0].ends_with("codex\\b")
    );
    let oc = backend("harness = \"opencode\"\nprovider = \"openai-compatible\"\nbase_url = \"http://10.0.0.5:8000/v1\"\nmodels = [\"m\"]\n");
    assert_eq!(state_dirs(Some(&oc)).len(), 5);
}

#[test]
fn exec_locations_are_listed_and_created_when_missing() {
    let dir = tempfile::tempdir().unwrap();
    let text = format!(
        "[backends.b]\ndescription = \"d\"\ndefault = true\ntype = \"claude-oauth\"\nconfig_dir = '{}'\n",
        dir.path().display()
    );
    let cfg: crate::config::Config = toml::from_str(&text).unwrap();
    let defaults = crate::backends::ResolveDefaults {
        home: Some(p("/h/home")),
        legacy_agent_config_dir: Some(p("/h/legacy")),
        config_dir: Some(p("/h/cfg")),
    };
    let b = crate::backends::resolve_with(&cfg, &defaults)
        .unwrap()
        .get("b")
        .unwrap()
        .clone();
    let all = exec_locations(Some(&b));
    assert!(all.iter().all(|p| !p.exists()));
    ensure_exec_locations(&all).unwrap();
    assert!(all.iter().all(|p| p.exists()));
    assert_eq!(
        std::fs::read_to_string(dir.path().join("settings.json")).unwrap(),
        "{}"
    );
    assert!(dir.path().join("hooks").is_dir());
    std::fs::write(dir.path().join("settings.json"), "{\"keep\":1}").unwrap();
    ensure_exec_locations(&all).unwrap();
    assert_eq!(
        std::fs::read_to_string(dir.path().join("settings.json")).unwrap(),
        "{\"keep\":1}"
    );
    let oc = backend("harness = \"opencode\"\nprovider = \"openai-compatible\"\nbase_url = \"http://10.0.0.5:8000/v1\"\nmodels = [\"m\"]\n");
    let names: Vec<String> = exec_locations(Some(&oc))
        .iter()
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(names.contains(&"config.json".to_owned()) && names.contains(&"config".to_owned()));
}

#[test]
fn loopback_names_get_three_entries_and_configured_ones_need_a_port() {
    for url in ["http://LOCALHOST.:8080/x", "http://api.localhost:8080"] {
        let e = base_url_entries(url);
        assert_eq!(e.len(), 3, "{e:?}");
        assert!(e.contains(&"127.0.0.1:8080".to_owned()) && e.contains(&"[::1]:8080".to_owned()));
        assert!(e[0].ends_with(":8080") && !e[0].contains('.') || e[0].starts_with("api"));
    }
    assert!(is_loopback_name("a.b.localhost.") && !is_loopback_name("localhost.evil.com"));
    for ok in [
        "localhost:80",
        "[::1]:8080",
        "10.0.0.5:9",
        "169.254.1.1:80",
        "x.localhost:1",
        "example.com",
    ] {
        assert!(check_configured_domain(ok).is_ok(), "{ok}");
    }
    for bad in [
        "localhost",
        "x.localhost",
        "127.0.0.1",
        "10.0.0.5",
        "[::1]",
        "169.254.1.1",
        "0.0.0.0:80",
        "[::]:80",
        "0.0.0.0",
    ] {
        assert!(check_configured_domain(bad).is_err(), "{bad}");
    }
    let cfg = SandboxConfig {
        domains: vec!["localhost".into()],
        ..SandboxConfig::default()
    };
    assert!(cfg.validate().is_err());
    let rel = SandboxConfig {
        allow_read: vec![p("/a/../b")],
        ..SandboxConfig::default()
    };
    assert!(rel.validate().is_err());
}

#[test]
fn link_local_resolutions_are_never_auto_allowed() {
    let b = backend(
        "harness = \"opencode\"\nprovider = \"openai-compatible\"\nbase_url = \"http://llm.internal.example:8080/v1\"\nmodel = \"m\"\nmodels = [\"m\"]\n",
    );
    let found = resolved_specials(&b, &|_, _| {
        vec![
            "169.254.169.254".parse().unwrap(),
            "fe80::1".parse().unwrap(),
            "10.1.2.3".parse().unwrap(),
        ]
    });
    assert_eq!(found, vec![("10.1.2.3".parse().unwrap(), 8080)]);
}

#[test]
fn the_loopback_mode_is_visible_in_the_description() {
    let mut info = super::tests::fake_info();
    assert!(!info.describe().contains("loopback"));
    info.loopback = true;
    assert!(info.describe().contains("loopback open"));
}

#[test]
fn the_codex_header_tells_the_truth_about_writable_jobs() {
    let line = |mode: &str| {
        let mut l =
            super::tests::sample_launch(Path::new("/bin/codex"), &["exec", "--sandbox", mode, "-"]);
        crate::harness::codex::outer_sandbox(&mut l);
        l.header[1].clone()
    };
    assert!(line("read-only").contains("enforces read-only"));
    assert!(line("workspace-write").contains("confines writes"));
}

#[test]
fn an_inherited_xdg_config_home_neither_breaks_the_wrap_nor_opens_anything() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("wt");
    std::fs::create_dir_all(&cwd).unwrap();
    let home = crate::paths::home_dir().unwrap();
    let mut launch = super::tests::sample_launch(Path::new("/bin/echo"), &[]);
    launch.env.push((
        "XDG_CONFIG_HOME".into(),
        home.join(".config").into_os_string(),
    ));
    launch
        .env
        .push(("HOME".into(), home.clone().into_os_string()));
    let job = JobSpec {
        cwd: &cwd,
        writable: true,
        backend: None,
        ask: None,
        root: dir.path(),
        worktree: false,
    };
    let (wrapped, _g) = super::tests::fake_info()
        .wrap(launch, &job, &SandboxConfig::default())
        .unwrap();
    let settings: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&wrapped.args[2]).unwrap()).unwrap();
    let xdg = serde_json::json!(home.join(".config").to_string_lossy());
    for key in ["allowRead", "allowWrite"] {
        assert!(
            !settings["filesystem"][key]
                .as_array()
                .unwrap()
                .contains(&xdg),
            "{settings}"
        );
    }
}

#[test]
fn the_srt_path_must_be_absolute() {
    let make = |text: &str| SandboxConfig {
        srt: Some(PathBuf::from(text)),
        ..SandboxConfig::default()
    };
    assert!(make("~/bin/srt").validate().is_err());
    assert!(make("srt").validate().is_err());
    let abs = if cfg!(windows) { "C:/x/srt" } else { "/x/srt" };
    assert!(make(abs).validate().is_ok());
}

#[test]
fn an_allow_read_ancestor_of_the_writable_cwd_is_split_so_the_cwd_stays_writable() {
    let dir = tempfile::tempdir().unwrap();
    let code = dir.path().join("code");
    for d in ["x/sub", "other", "deep/y"] {
        std::fs::create_dir_all(code.join(d)).unwrap();
    }
    std::fs::write(code.join("tool.sh"), "x").unwrap();
    let mut i = input();
    i.home = Some(dir.path().to_path_buf());
    i.cwd = code.join("x");
    i.writable = true;
    i.extra_allow_read = vec![code.clone()];
    let pol = Policy::compute(&i).unwrap();
    assert!(!pol.allow_read.contains(&code));
    assert!(pol.allow_read.contains(&code.join("x")));
    for kept in ["other", "tool.sh", "deep"] {
        assert!(pol.allow_read.contains(&code.join(kept)), "{kept}");
    }
    assert!(pol.allow_write.contains(&code.join("x")));
    i.writable = false;
    assert!(Policy::compute(&i).unwrap().allow_read.contains(&code));
}
