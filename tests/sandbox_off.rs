mod support;

use std::path::Path;
use std::time::Duration;

use serde_json::{json, Value};
use support::{command_backend, script, text_of, Server};

const MISSING_SRT: &str = "/nonexistent/agent-sidekick-test/srt";
const RUN_WITHIN: Duration = Duration::from_secs(60);

fn server(dir: &tempfile::TempDir, config: &str, extra: &[(&str, &str)]) -> Server {
    std::fs::write(dir.path().join("config.toml"), config).unwrap();
    let mut env = vec![("AGENT_SIDEKICK_SRT", MISSING_SRT)];
    env.extend_from_slice(extra);
    let mut server = Server::start(dir.path(), &env);
    server.initialize();
    server
}

fn run(server: &mut Server, cwd: &Path) -> (bool, String) {
    let res = server.call_tool_within(
        "sidekick_run",
        json!({"prompt": "hi", "cwd": cwd.to_string_lossy()}),
        RUN_WITHIN,
    );
    (res["isError"] == json!(true), text_of(&res))
}

#[test]
fn command_backend_is_refused_without_a_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let prog = script(
        dir.path(),
        "cmd",
        "echo RAN > ran.txt",
        "echo RAN > ran.txt",
    );
    let mut s = server(&dir, &command_backend("c", &prog, true, ""), &[]);
    let (is_error, text) = run(&mut s, &work);
    assert!(is_error, "{text}");
    assert!(text.contains("keine OS-Sandbox"), "{text}");
    assert!(!work.join("ran.txt").exists());
}

#[test]
fn claude_run_without_a_sandbox_loses_write_tools_and_says_why() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let args = dir.path().join("args.txt");
    let claude = script(
        dir.path(),
        "claude",
        &format!("printf '%s\\n' \"$@\" > '{}'\necho done", args.display()),
        &format!(
            "for %%a in (%*) do echo %%~a>>\"{}\"\necho done",
            args.display()
        ),
    );
    let mut s = server(
        &dir,
        "",
        &[
            ("AGENT_SIDEKICK_CLAUDE", claude.to_str().unwrap()),
            (
                "AGENT_SIDEKICK_TOKEN",
                "sk-ant-oat01-TESTTOKEN-0123456789abcdef",
            ),
        ],
    );
    let (is_error, text) = run(&mut s, &work);
    assert!(!is_error, "{text}");
    assert!(text.starts_with("keine OS-Sandbox:"), "{text}");
    assert!(text.contains("Lauf ohne Schreibrechte"), "{text}");
    let seen = std::fs::read_to_string(&args).unwrap();
    let lines: Vec<&str> = seen.lines().map(str::trim).collect();
    let at = lines
        .iter()
        .position(|l| *l == "--disallowedTools")
        .unwrap_or_else(|| panic!("{seen}"));
    for t in ["Edit", "Write", "Bash"] {
        assert!(lines[at + 1..].contains(&t), "{t}: {seen}");
    }
}

#[test]
fn backends_report_names_the_missing_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = server(&dir, "", &[]);
    let text = text_of(&s.call_tool("sidekick_backends", json!({})));
    let v: Value = serde_json::from_str(&text).unwrap();
    assert_eq!(v["sandbox"]["available"], json!(false));
    let detail = v["sandbox"]["detail"].as_str().unwrap();
    assert!(detail.contains("does not exist"), "{detail}");
}

#[test]
fn sandbox_check_exits_one_without_a_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_agent-sidekick"))
        .arg("sandbox-check")
        .env("AGENT_SIDEKICK_SRT", MISSING_SRT)
        .env("AGENT_SIDEKICK_CONFIG_DIR", dir.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stdout).contains("does not exist"));
}

#[test]
fn launcher_runs_a_spec_and_deletes_it() {
    let dir = tempfile::tempdir().unwrap();
    let spec = dir.path().join("spec.json");
    let job = dir.path().join("job");
    std::fs::create_dir_all(job.join("tmp")).unwrap();
    let (program, args) = if cfg!(windows) {
        (
            "cmd",
            json!([
                "/c",
                "findstr \"^\" & echo P=%NODE_USE_ENV_PROXY% & exit /b 7"
            ]),
        )
    } else {
        (
            "/bin/sh",
            json!([
                "-c",
                "cat; echo \"T=$TMPDIR P=$NODE_USE_ENV_PROXY\"; exit 7"
            ]),
        )
    };
    let body = json!({
        "program": program,
        "args": args,
        "env": [],
        "cwd": dir.path(),
        "stdin": "from-stdin\n",
        "proxy_hosts": [],
        "dir": job,
    });
    std::fs::write(&spec, body.to_string()).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_agent-sidekick"))
        .arg("sandbox-launch")
        .arg(&spec)
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(7), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    if !cfg!(windows) {
        assert!(stdout.contains("from-stdin"), "{stdout}");
        assert!(
            stdout.contains(&format!("T={}", job.join("tmp").display())),
            "{stdout}"
        );
    }
    assert!(stdout.contains("P=1"), "{stdout}");
    assert!(!spec.exists());
    let probe = std::process::Command::new(env!("CARGO_BIN_EXE_agent-sidekick"))
        .args(["sandbox-launch", "--probe"])
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&probe.stdout).contains("agent-sidekick-sandbox-ok"));
    let canary = dir.path().join("canary");
    std::fs::write(&canary, "x").unwrap();
    let visible = std::process::Command::new(env!("CARGO_BIN_EXE_agent-sidekick"))
        .args(["sandbox-launch", "--probe"])
        .arg(&canary)
        .output()
        .unwrap();
    assert_eq!(visible.status.code(), Some(1));
    assert!(!String::from_utf8_lossy(&visible.stdout).contains("agent-sidekick-sandbox-ok"));
}

#[cfg(unix)]
#[test]
fn a_pass_through_srt_does_not_count_as_a_sandbox() {
    let dir = tempfile::tempdir().unwrap();
    let fake = script(
        dir.path(),
        "srt",
        "if [ \"$1\" = --version ]; then echo 0.0.83; exit 0; fi\nexec sh -c \"$4\"",
        "",
    );
    let data = tempfile::tempdir().unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_agent-sidekick"))
        .arg("sandbox-check")
        .env("AGENT_SIDEKICK_SRT", &fake)
        .env("AGENT_SIDEKICK_CONFIG_DIR", dir.path().join("cfg"))
        .env("AGENT_SIDEKICK_DATA_DIR", data.path())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.contains("does not hide files"), "{stdout}");
    assert_eq!(std::fs::read_dir(data.path()).unwrap().count(), 0);
}
