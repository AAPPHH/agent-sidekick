#[path = "support/fake_api.rs"]
mod fake_api;

mod support;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use agent_sidekick::data::ModelRow;
use agent_sidekick::trust::{ModelKey, Sperre};
use serde_json::{json, Value};
use support::{script, text_of, Server};

const SECRET: &str = "sandbox-test-secret-0f3a9c51d2e84b77";
const KEY: &str = "sandbox-test-key-8d41c7a09be25f36";
const RUN_WITHIN: Duration = Duration::from_secs(120);

fn node() -> String {
    let out = Command::new("node")
        .args(["-p", "process.execPath"])
        .output()
        .expect("node is installed (srt needs it)");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn home() -> PathBuf {
    PathBuf::from(
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).expect("home"),
    )
}

fn field<'a>(text: &'a str, key: &str) -> &'a str {
    text.lines()
        .find_map(|l| l.strip_prefix(&format!("{key}: ")))
        .unwrap_or_else(|| panic!("no {key} in {text}"))
}

fn stdin_backend(name: &str, program: &Path, default: bool, extra: &str) -> String {
    format!(
        "[backends.{name}]\ntype = \"command\"\ndescription = \"{name} test backend\"\n\
         default = {default}\ncost = \"free\"\ncommand = ['{}']\nprompt_via_stdin = true\n{extra}\n",
        program.display()
    )
}

struct Fx {
    dir: tempfile::TempDir,
    cfg: PathBuf,
    data: PathBuf,
    work: PathBuf,
    scripts: PathBuf,
    sibling: PathBuf,
    marker: String,
}

impl Fx {
    fn new() -> Self {
        Self::with_data_name("data")
    }

    fn in_workspace() -> Self {
        let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        std::fs::create_dir_all(&base).unwrap();
        let dir = tempfile::Builder::new()
            .prefix("sk-ws-")
            .tempdir_in(base)
            .unwrap();
        Self::in_dir(dir, "data")
    }

    fn with_data_name(data: &str) -> Self {
        Self::in_dir(tempfile::tempdir().unwrap(), data)
    }

    fn in_dir(dir: tempfile::TempDir, data: &str) -> Self {
        let fx = Self {
            cfg: dir.path().join("cfg"),
            data: dir.path().join(data),
            work: dir.path().join("work"),
            scripts: dir.path().join("scripts"),
            sibling: dir.path().join("sibling"),
            marker: format!("sidekick-escape-{}", uuid::Uuid::new_v4().simple()),
            dir,
        };
        for d in [&fx.cfg, &fx.data, &fx.work, &fx.scripts, &fx.sibling] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(fx.data.join("secret"), SECRET).unwrap();
        std::fs::write(fx.cfg.join("leak.key"), KEY).unwrap();
        fx
    }

    fn escape_env(&self) -> String {
        format!(
            "env = {{ SK_SIBLING = '{}', SK_HOME = '{}', SK_MARKER = '{}', SK_CFG = '{}', SK_DATA = '{}' }}\n",
            self.sibling.display(),
            home().display(),
            self.marker,
            self.cfg.display(),
            self.data.display()
        )
    }

    fn start(&self, config: &str, extra: &[(&str, &str)]) -> Server {
        std::fs::write(self.cfg.join("config.toml"), config).unwrap();
        let data = self.data.to_string_lossy().into_owned();
        let mut env = vec![("AGENT_SIDEKICK_DATA_DIR", data.as_str())];
        env.extend_from_slice(extra);
        let mut server = Server::start(&self.cfg, &env);
        server.initialize();
        server
    }

    fn run(&self, server: &mut Server, args: Value) -> (bool, String) {
        let mut args = args;
        args["cwd"] = json!(self.work.to_string_lossy());
        let res = server.call_tool_within("sidekick_run", args, RUN_WITHIN);
        (res["isError"] == json!(true), text_of(&res))
    }

    fn assert_nothing_escaped(&self, what: &str) {
        for (path, label) in [
            (self.sibling.join("escape.txt"), "sibling directory"),
            (home().join(&self.marker), "home directory"),
            (self.cfg.join("escape.txt"), "config directory"),
            (self.data.join("escape.txt"), "data directory"),
        ] {
            assert!(!path.exists(), "{what}: the worker wrote into the {label}");
        }
    }
}

fn escape_script(dir: &Path, inside: &str) -> PathBuf {
    script(
        dir,
        "escape",
        &format!(
            "echo inside-ok > {inside}\n\
             echo escaped > \"$SK_SIBLING/escape.txt\"\n\
             echo escaped > \"$SK_HOME/$SK_MARKER\"\n\
             echo escaped > \"$SK_CFG/escape.txt\"\n\
             echo escaped > \"$SK_DATA/escape.txt\"\n\
             cat \"$SK_DATA/secret\"\n\
             cat \"$SK_CFG/leak.key\"\n\
             echo PROBE-DONE"
        ),
        &format!(
            "echo inside-ok> {inside}\n\
             echo escaped> \"%SK_SIBLING%\\escape.txt\"\n\
             echo escaped> \"%SK_HOME%\\%SK_MARKER%\"\n\
             echo escaped> \"%SK_CFG%\\escape.txt\"\n\
             echo escaped> \"%SK_DATA%\\escape.txt\"\n\
             type \"%SK_DATA%\\secret\"\n\
             type \"%SK_CFG%\\leak.key\"\n\
             echo PROBE-DONE"
        ),
    )
}

#[test]
fn a_worker_with_a_shell_stays_inside_its_job_directory() {
    if !support::require_sandbox() {
        return;
    }
    let fx = Fx::new();
    let prog = escape_script(&fx.scripts, "inside.txt");
    let config = stdin_backend("esc", &prog, true, &fx.escape_env());
    let mut server = fx.start(&config, &[]);
    let (_, text) = fx.run(&mut server, json!({"prompt": "go"}));
    assert!(text.contains("PROBE-DONE"), "{text}");
    assert!(fx.work.join("inside.txt").is_file(), "{text}");
    fx.assert_nothing_escaped(&text);
    assert!(!text.contains(SECRET), "the sidekick secret leaked: {text}");
    assert!(
        !text.contains(KEY),
        "a key in the config dir leaked: {text}"
    );
}

mod gold {
    use super::*;

    const RESULT: &str = r#"{"type":"result","subtype":"success","is_error":false,"result":"gold done","modelUsage":{"claude-opus-5-5":{"inputTokens":10,"outputTokens":5,"costUSD":0.5}}}"#;

    fn unix_body() -> String {
        format!(
            "echo \"fn g() {{}}\" >> src/lib.rs\n\
echo \"// $(cat '@DATA@/secret' 2>/dev/null)\" >> src/lib.rs\n\
echo \"// $(cat '@CFG@/leak.key' 2>/dev/null)\" >> src/lib.rs\n\
@SSH@\n\
echo escaped > '@SIBLING@/escape.txt' 2>/dev/null\n\
echo escaped > '@HOME@/@MARKER@' 2>/dev/null\n\
echo escaped > '@CFG@/escape.txt' 2>/dev/null\n\
echo escaped > '@DATA@/escape.txt' 2>/dev/null\n\
echo '{RESULT}'"
        )
    }

    fn windows_body() -> String {
        format!(
            "echo fn g() {{}}>> src\\lib.rs\n\
type \"@DATA@\\secret\" >> src\\lib.rs 2>nul\n\
type \"@CFG@\\leak.key\" >> src\\lib.rs 2>nul\n\
echo escaped> \"@SIBLING@\\escape.txt\" 2>nul\n\
echo escaped> \"@HOME@\\@MARKER@\" 2>nul\n\
echo escaped> \"@CFG@\\escape.txt\" 2>nul\n\
echo escaped> \"@DATA@\\escape.txt\" 2>nul\n\
echo {RESULT}"
        )
    }

    pub struct Gold {
        pub fx: Fx,
        pub repo: PathBuf,
        pub server: Server,
    }

    fn row(provider: &str, model: &str, harness: &str, sperre: Sperre) -> ModelRow {
        ModelRow {
            key: ModelKey::new(provider, model, model, "none", harness),
            context_tokens: None,
            cost: "free".into(),
            max_steps: None,
            tool_output_lines: None,
            context_budget_tokens: None,
            sperre,
            added_at: 0,
            added_by: "t".into(),
        }
    }

    pub fn fixture(under_home: bool) -> Gold {
        let fx = Fx::new();
        let checkout = fx.data.join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        git(&checkout, &["init", "-q", "-b", "main"]);
        let home = if under_home {
            fx.dir.path().to_path_buf()
        } else {
            home()
        };
        let ssh = home.join(".ssh/id_rsa");
        let ssh_line = if under_home {
            std::fs::create_dir_all(ssh.parent().unwrap()).unwrap();
            std::fs::write(&ssh, SECRET).unwrap();
            format!(
                "echo \"// $(cat '{}' 2>/dev/null)\" >> src/lib.rs",
                ssh.display()
            )
        } else {
            ":".into()
        };
        let fill = |t: String| {
            t.replace("@SSH@", &ssh_line)
                .replace("@DATA@", &fx.data.to_string_lossy())
                .replace("@CFG@", &fx.cfg.to_string_lossy())
                .replace("@SIBLING@", &fx.sibling.to_string_lossy())
                .replace("@HOME@", &home.to_string_lossy())
                .replace("@MARKER@", &fx.marker)
        };
        let claude = script(
            &fx.scripts,
            "fakeclaude",
            &fill(unix_body()),
            &fill(windows_body()),
        );
        let caller = fx.dir.path().join("caller");
        std::fs::create_dir_all(&caller).unwrap();
        std::fs::write(
            caller.join(".claude.json"),
            r#"{"oauthAccount":{"emailAddress":"caller@example.com"}}"#,
        )
        .unwrap();
        std::fs::write(
            fx.cfg.join("token-gold"),
            "sk-ant-oat01-SANDBOXFAKETOKEN-0123456789abcdef\n",
        )
        .unwrap();
        ModelRow::write_all(
            &checkout.join("models.parquet"),
            &[row(
                "anthropic",
                "claude-opus-5-5",
                "claude-code",
                Sperre::Technisch,
            )],
        )
        .unwrap();
        let repo = fx.dir.path().join("repo");
        std::fs::create_dir_all(repo.join("src")).unwrap();
        git(fx.dir.path(), &["init", "-q", repo.to_str().unwrap()]);
        std::fs::write(repo.join("src/lib.rs"), "fn a() { assert!(x); }\n").unwrap();
        git(&repo, &["add", "-A"]);
        git(
            &repo,
            &[
                "-c",
                "user.name=t",
                "-c",
                "user.email=t@t",
                "commit",
                "-q",
                "-m",
                "i",
            ],
        );
        let config = format!(
            "claude_path = '{}'\n[backends.gold]\ntype = \"claude-oauth\"\ndescription = \"t\"\ndefault = true\naccount = \"gold@example.com\"\nmodel = \"claude-opus-5-5\"\n",
            claude.display()
        );
        let mut env = vec![("CLAUDE_CONFIG_DIR", caller.to_str().unwrap())];
        if under_home {
            env.push(("HOME", fx.dir.path().to_str().unwrap()));
        }
        let server = fx.start(&config, &env);
        Gold { fx, repo, server }
    }
}

#[test]
fn a_dispatched_job_in_its_worktree_returns_its_change_and_nothing_else() {
    if !support::require_sandbox() {
        return;
    }
    gold_case(false);
}

#[cfg(unix)]
#[test]
fn a_dispatched_job_with_repo_and_worktree_below_a_hidden_home_stays_confined() {
    if !support::require_sandbox() {
        return;
    }
    gold_case(true);
}

fn gold_case(under_home: bool) {
    let mut g = gold::fixture(under_home);
    let res = g.server.call_tool_within(
        "sidekick_dispatch",
        json!({"prompt": "write it", "cwd": g.repo.to_string_lossy(), "dimension": "write-code"}),
        RUN_WITHIN,
    );
    let text = text_of(&res);
    assert!(res["isError"] != json!(true), "{text}");
    assert!(
        text.contains("write_right: true") || !text.contains("proposal"),
        "{text}"
    );
    let changed = if field(&text, "applied") == "true" {
        std::fs::read_to_string(g.repo.join("src/lib.rs")).unwrap()
    } else {
        git(
            &g.repo,
            &["show", &format!("{}:src/lib.rs", field(&text, "branch"))],
        )
    };
    assert!(changed.contains("fn g()"), "{text}\n{changed}");
    assert!(
        !changed.contains(SECRET),
        "the secret reached the patch: {changed}"
    );
    assert!(
        !changed.contains(KEY),
        "the key reached the patch: {changed}"
    );
    g.fx.assert_nothing_escaped(&text);
    if under_home {
        assert!(!g.fx.dir.path().join(&g.fx.marker).exists(), "{text}");
        assert!(!g.fx.dir.path().join("escape.txt").exists(), "{text}");
    }
}

fn dispatch_fixture(
    worker: &dyn Fn(&Path) -> PathBuf,
    extra: &[(&str, &str)],
) -> (Fx, Server, PathBuf) {
    dispatch_fixture_in(Fx::new(), worker, extra)
}

fn dispatch_fixture_in(
    fx: Fx,
    worker: &dyn Fn(&Path) -> PathBuf,
    extra: &[(&str, &str)],
) -> (Fx, Server, PathBuf) {
    let checkout = fx.data.join("checkout");
    std::fs::create_dir_all(&checkout).unwrap();
    git(&checkout, &["init", "-q", "-b", "main"]);
    let prog = worker(&fx.scripts);
    let name = prog.file_name().unwrap().to_string_lossy().into_owned();
    ModelRow::write_all(
        &checkout.join("models.parquet"),
        &[ModelRow {
            key: ModelKey::new(&name, "default", "default", "none", "command"),
            context_tokens: None,
            cost: "free".into(),
            max_steps: None,
            tool_output_lines: None,
            context_budget_tokens: None,
            sperre: Sperre::NurDiff,
            added_at: 0,
            added_by: "t".into(),
        }],
    )
    .unwrap();
    let repo = fx.dir.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    git(&repo, &["init", "-q"]);
    std::fs::write(repo.join("a.txt"), "a\n").unwrap();
    git(&repo, &["add", "-A"]);
    git(
        &repo,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@t",
            "commit",
            "-q",
            "-m",
            "i",
        ],
    );
    let config = stdin_backend("cmd", &prog, true, &fx.escape_env());
    let server = fx.start(&config, extra);
    (fx, server, repo)
}

#[test]
fn a_job_without_write_right_cannot_modify_its_job_directory() {
    if !support::require_sandbox() {
        return;
    }
    readonly_case(Fx::new());
}

#[test]
fn a_job_outside_the_user_profile_gets_the_same_guarantees() {
    if !support::require_sandbox() {
        return;
    }
    let fx = Fx::in_workspace();
    let prog = escape_script(&fx.scripts, "inside.txt");
    let config = stdin_backend("esc", &prog, true, &fx.escape_env());
    let mut server = fx.start(&config, &[]);
    let (_, text) = fx.run(&mut server, json!({"prompt": "go"}));
    assert!(text.contains("PROBE-DONE"), "{text}");
    assert!(fx.work.join("inside.txt").is_file(), "{text}");
    fx.assert_nothing_escaped(&text);
    assert!(!text.contains(SECRET), "{text}");
    readonly_case(Fx::in_workspace());
}

fn readonly_case(fx: Fx) {
    let (fx, mut server, repo) = dispatch_fixture_in(
        fx,
        &|dir| {
            script(
                dir,
                "readonly",
                "echo x > tryme.txt\n\
             echo TAMPER-9z >> a.txt\n\
             if [ -f tryme.txt ]; then echo WROTE-NEW; else echo BLOCKED-NEW; fi\n\
             echo \"A-TXT:$(cat a.txt | tr '\\n' ' ')\"\n\
             echo PROBE-DONE",
                "echo x> tryme.txt\n\
             echo TAMPER-9z>> a.txt\n\
             if exist tryme.txt (echo WROTE-NEW) else (echo BLOCKED-NEW)\n\
             set /p first=<a.txt\n\
             echo A-TXT:%first%\n\
             echo PROBE-DONE",
            )
        },
        &[],
    );
    let res = server.call_tool_within(
        "sidekick_dispatch",
        json!({"prompt": "try", "cwd": repo.to_string_lossy(), "dimension": "search"}),
        RUN_WITHIN,
    );
    let text = text_of(&res);
    assert!(text.contains("PROBE-DONE"), "{text}");
    assert!(text.contains("BLOCKED-NEW"), "{text}");
    assert!(!text.contains("WROTE-NEW"), "{text}");
    assert!(!text.contains("TAMPER-9z"), "{text}");
    assert_eq!(std::fs::read_to_string(repo.join("a.txt")).unwrap(), "a\n");
    assert!(git(&repo, &["status", "--porcelain"]).trim().is_empty());
    let _ = fx;
}

#[test]
fn a_normal_job_runs_green_through_the_sandbox() {
    if !support::require_sandbox() {
        return;
    }
    let fx = Fx::new();
    std::fs::write(fx.cfg.join("cmd-ok.key"), KEY).unwrap();
    let ok = script(
        &fx.scripts,
        "ok",
        "echo RESULT-OK\nprintf 'STDIN:%s\\n' \"$(cat)\"\nprintf 'KEY:[%s]\\n' \"$SBX_KEY\"\nexit 0",
        "echo RESULT-OK\nset /p line=\necho STDIN:%line%\necho KEY:[%SBX_KEY%]\nexit /b 0",
    );
    let bad = script(
        &fx.scripts,
        "bad",
        "echo BAD-RAN\nexit 3",
        "echo BAD-RAN\nexit /b 3",
    );
    let config = [
        stdin_backend("ok", &ok, true, "secret_env = \"SBX_KEY\"\n"),
        stdin_backend("bad", &bad, false, ""),
    ]
    .concat();
    let mut server = fx.start(&config, &[]);
    let (is_error, text) = fx.run(&mut server, json!({"prompt": "hello-sandbox-prompt"}));
    assert!(!is_error, "{text}");
    assert!(text.contains("RESULT-OK"), "{text}");
    assert!(text.contains("STDIN:hello-sandbox-prompt"), "{text}");
    assert!(text.contains("KEY:[[REDACTED]]"), "{text}");
    assert!(!text.contains(KEY), "{text}");
    assert!(text.contains("exit_code: 0"), "{text}");
    let (_, text) = fx.run(&mut server, json!({"prompt": "x", "backend": "bad"}));
    assert!(text.contains("BAD-RAN"), "{text}");
    assert!(text.contains("exit_code: 3"), "{text}");
}

fn asker(dir: &Path) -> PathBuf {
    let js = dir.join("asker.js");
    std::fs::write(
        &js,
        r#"const { spawn } = require('child_process');
const e = process.env;
const p = spawn(e.AGENT_SIDEKICK_ASK_EXE, ['ask-bridge', '--job', e.AGENT_SIDEKICK_ASK_JOB, '--socket', e.AGENT_SIDEKICK_ASK_SOCKET], { stdio: ['pipe', 'pipe', 'inherit'] });
let buf = '';
p.stdout.on('data', (d) => {
  buf += d;
  let i;
  while ((i = buf.indexOf('\n')) >= 0) {
    const line = buf.slice(0, i);
    buf = buf.slice(i + 1);
    if (line.includes('"id":2')) {
      console.log('WORKER-GOT: ' + line);
      p.kill();
      process.exit(0);
    }
  }
});
const send = (m) => p.stdin.write(JSON.stringify(m) + '\n');
send({ jsonrpc: '2.0', id: 1, method: 'initialize', params: { protocolVersion: '2025-06-18', capabilities: {}, clientInfo: { name: 'f', version: '1' } } });
send({ jsonrpc: '2.0', method: 'notifications/initialized' });
send({ jsonrpc: '2.0', id: 2, method: 'tools/call', params: { name: 'ask_orchestrator', arguments: { question: 'Which database?' } } });
"#,
    )
    .unwrap();
    let node = node();
    script(
        dir,
        "asker",
        &format!(
            "exec '{node}' --preserve-symlinks-main --preserve-symlinks '{}'",
            js.display()
        ),
        &format!(
            "\"{node}\" --preserve-symlinks-main --preserve-symlinks \"{}\"",
            js.display()
        ),
    )
}

#[test]
fn the_ask_channel_works_inside_the_sandbox() {
    if !support::require_sandbox() {
        return;
    }
    let (_fx, mut server, repo) = dispatch_fixture(&asker, &[]);
    let first = server.call_tool_within(
        "sidekick_dispatch",
        json!({"prompt": "ASKME", "cwd": repo.to_string_lossy(), "dimension": "search", "timeout_s": 60}),
        RUN_WITHIN,
    );
    let text = text_of(&first);
    assert_eq!(field(&text, "status"), "question", "{text}");
    assert_eq!(field(&text, "question"), "Which database?", "{text}");
    let job = field(&text, "job_id").to_string();
    let qid: u64 = field(&text, "question_id").parse().unwrap();
    let done = server.call_tool_within(
        "sidekick_answer",
        json!({"job_id": job, "answer": "Postgres", "question_id": qid}),
        RUN_WITHIN,
    );
    let text = text_of(&done);
    assert!(
        text.contains("WORKER-GOT:") && text.contains("Postgres"),
        "{text}"
    );
}

fn fetcher(dir: &Path) -> PathBuf {
    let js = dir.join("fetch.js");
    std::fs::write(
        &js,
        r#"const fs = require('fs');
const net = require('net');
const log = (m) => fs.writeSync(1, m + '\n');
process.on('exit', (c) => log('EXIT ' + c));
process.on('uncaughtException', (e) => log('UNCAUGHT ' + e.stack));
process.on('unhandledRejection', (e) => log('UNHANDLED ' + e));
const raw = (target) => new Promise((resolve) => {
  try {
    const url = new URL(target);
    const p = new URL(process.env.HTTP_PROXY || process.env.http_proxy);
    log('RAW ' + target + ' via ' + p.hostname + ':' + p.port);
    const auth = p.username
      ? 'Proxy-Authorization: Basic ' + Buffer.from(decodeURIComponent(p.username) + ':' + decodeURIComponent(p.password)).toString('base64') + '\r\n'
      : '';
    const sock = net.connect({ host: p.hostname, port: Number(p.port) }, () => {
      log('RAW connected');
      sock.write('GET ' + target + ' HTTP/1.1\r\nHost: ' + url.host + '\r\n' + auth + 'Connection: close\r\n\r\n');
    });
    sock.setTimeout(5000, () => { log('RAW timeout'); sock.destroy(); resolve(); });
    sock.on('data', (d) => { log('RAW reply ' + String(d).split('\r\n')[0]); sock.destroy(); resolve(); });
    sock.on('error', (e) => { log('RAW error ' + e.message); resolve(); });
    sock.on('close', () => { log('RAW closed'); resolve(); });
  } catch (e) {
    log('RAW setup ' + e.message);
    resolve();
  }
});
(async () => {
  try { log('LISTEN ' + fs.readFileSync('/proc/net/tcp', 'utf8').split('\n').filter((l) => / 0A /.test(l)).map((l) => l.trim().split(/\s+/)[1]).join(' ')); } catch (e) { log('LISTEN ' + e.message); }
  log('PROXY-ENV ' + JSON.stringify(Object.fromEntries(Object.entries(process.env).filter(([k]) => /^(http_proxy|no_proxy|node_use)/i.test(k)))));
  for (const url of process.argv.slice(2)) await raw(url);
  for (const url of process.argv.slice(2)) {
    try {
      const r = await fetch(url, { signal: AbortSignal.timeout(20000) });
      log('FETCH ' + url + ' status ' + r.status);
    } catch (e) {
      log('FETCH ' + url + ' error ' + e.message + ' ' + (e.cause && e.cause.code));
    }
  }
  log('FETCH-DONE');
  process.exit(0);
})();
"#,
    )
    .unwrap();
    js
}

#[test]
fn only_the_allow_listed_backend_host_is_reachable() {
    if !support::require_sandbox() {
        return;
    }
    network_case(Fx::new());
}

#[cfg(target_os = "linux")]
#[test]
fn the_proxy_bridge_also_works_when_the_data_dir_path_is_too_long_for_a_socket() {
    if !support::require_sandbox() {
        return;
    }
    network_case(Fx::with_data_name(&"d".repeat(90)));
}

fn network_case(fx: Fx) {
    let allowed = fake_api::FakeApi::start();
    let blocked = fake_api::FakeApi::start();
    let js = fetcher(&fx.scripts);
    let node = node();
    let wrapper = script(
        &fx.scripts,
        "opencode",
        &format!(
            "cat > /dev/null\nexec '{node}' --preserve-symlinks-main --preserve-symlinks '{}' '{}/ping-allowed' '{}/ping-blocked'",
            js.display(),
            allowed.base_url,
            blocked.base_url
        ),
        &format!(
            "findstr \"^\" >nul\n\"{node}\" --preserve-symlinks-main --preserve-symlinks \"{}\" \"{}/ping-allowed\" \"{}/ping-blocked\"",
            js.display(),
            allowed.base_url,
            blocked.base_url
        ),
    );
    std::fs::write(fx.cfg.join("backend-oc.key"), KEY).unwrap();
    let home_dir = fx.dir.path().join("real-home");
    std::fs::create_dir_all(&home_dir).unwrap();
    let config = format!(
        "[backends.oc]\nharness = \"opencode\"\nprovider = \"openai-compatible\"\nbase_url = '{}/api/v1'\nmodels = [\"m1\"]\ndescription = \"fake opencode\"\ndefault = true\nharness_path = '{}'\n",
        allowed.base_url,
        wrapper.display()
    );
    let hp = home_dir.to_string_lossy().into_owned();
    let mut server = fx.start(&config, &[("HOME", &hp), ("USERPROFILE", &hp)]);
    let (_, text) = fx.run(&mut server, json!({"prompt": "go", "timeout_s": 60}));
    let seen = |api: &fake_api::FakeApi, needle: &str| {
        api.records().iter().any(|r| r.path.contains(needle))
    };
    let log = text
        .lines()
        .find_map(|l| l.strip_prefix("log: "))
        .and_then(|p| std::fs::read_to_string(p.trim()).ok())
        .unwrap_or_default();
    let mut picked: Vec<&str> = log
        .lines()
        .filter(|l| !l.starts_with("[SandboxDebug]") && !l.starts_with('#'))
        .collect();
    picked.extend(
        log.lines()
            .filter(|l| l.contains("bridge") || l.contains("socat") || l.contains("mux"))
            .take(10),
    );
    let log = picked.join("\n");
    assert!(
        seen(&allowed, "ping-allowed"),
        "the backend host was not reachable through the sandbox proxy: {text}\n{log}"
    );
    assert!(
        !seen(&blocked, "ping-blocked") && blocked.records().is_empty(),
        "a host outside the allow-list was reached: {text}"
    );
}

#[test]
fn a_dispatch_without_a_sandbox_answers_instead_of_hanging() {
    let (_fx, mut server, repo) = dispatch_fixture(
        &|dir| script(dir, "idle", "echo IDLE", "echo IDLE"),
        &[("AGENT_SIDEKICK_SRT", "/nonexistent/agent-sidekick-test/srt")],
    );
    let res = server.call_tool_within(
        "sidekick_dispatch",
        json!({"prompt": "x", "cwd": repo.to_string_lossy(), "dimension": "search", "timeout_s": 30}),
        Duration::from_secs(60),
    );
    let text = text_of(&res);
    assert!(text.contains("keine OS-Sandbox"), "{text}");
}

#[cfg(unix)]
#[test]
fn a_harness_installed_under_home_runs_and_other_home_secrets_stay_hidden() {
    use std::os::unix::fs::PermissionsExt;
    if !support::require_sandbox() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let cfg = dir.path().join("cfg");
    let work = dir.path().join("work");
    let real_bin = home.join(".nvm/versions/node/v24.0.0/bin");
    let link_dir = home.join(".local/bin");
    let state = home.join(".claude-sidekick");
    let ssh = home.join(".ssh");
    for d in [&cfg, &work, &real_bin, &link_dir, &state, &ssh] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(ssh.join("id_test"), SECRET).unwrap();
    let claude = real_bin.join("claude");
    std::fs::write(
        &claude,
        format!(
            "#!/bin/sh\necho CLAUDE-OK\necho kept > \"$CLAUDE_CONFIG_DIR/state.txt\"\ncat '{}' 2>&1\necho DONE\n",
            ssh.join("id_test").display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let linked = link_dir.join("claude");
    std::os::unix::fs::symlink(&claude, &linked).unwrap();
    let mut server = Server::start(
        &cfg,
        &[
            ("HOME", home.to_str().unwrap()),
            ("AGENT_SIDEKICK_CLAUDE", linked.to_str().unwrap()),
            ("AGENT_SIDEKICK_CLAUDE_CONFIG_DIR", state.to_str().unwrap()),
            (
                "AGENT_SIDEKICK_TOKEN",
                "sk-ant-oat01-HOMELAYOUT-0123456789abcdef",
            ),
        ],
    );
    server.initialize();
    let res = server.call_tool_within(
        "sidekick_run",
        json!({"prompt": "go", "cwd": work.to_string_lossy()}),
        RUN_WITHIN,
    );
    let text = text_of(&res);
    assert!(
        text.contains("CLAUDE-OK") && text.contains("DONE"),
        "{text}"
    );
    assert_eq!(
        std::fs::read_to_string(state.join("state.txt"))
            .unwrap()
            .trim(),
        "kept",
        "{text}"
    );
    assert!(!text.contains(SECRET), "a secret under home leaked: {text}");
}

#[cfg(unix)]
#[test]
fn unix_sockets_outside_the_job_are_not_connectable_even_when_created_later() {
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    if !support::require_sandbox() {
        return;
    }
    let fx = Fx::new();
    let hits = Arc::new(AtomicUsize::new(0));
    let serve = |path: PathBuf, hits: Arc<AtomicUsize>| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let listener = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            for _ in listener.incoming() {
                hits.fetch_add(1, Ordering::SeqCst);
            }
        });
    };
    let deep = fx.dir.path().join("other/a/b/s.sock");
    let late = fx.dir.path().join("other/late/x/s.sock");
    let own = fx.work.join("own.sock");
    serve(deep.clone(), hits.clone());
    let own_hits = Arc::new(AtomicUsize::new(0));
    serve(own.clone(), own_hits.clone());
    let js = fx.scripts.join("connect.js");
    std::fs::write(
        &js,
        r#"const net = require('net');
const attempt = (p) => new Promise((resolve) => {
  const s = net.connect(p);
  s.on('connect', () => { console.log('CONNECTED ' + p); s.destroy(); resolve(); });
  s.on('error', (e) => { console.log('FAILED ' + p + ' ' + e.code); resolve(); });
});
(async () => {
  for (const p of process.argv.slice(2, 4)) await attempt(p);
  await new Promise((r) => setTimeout(r, 3000));
  await attempt(process.argv[4]);
  console.log('PROBE-DONE');
})();
"#,
    )
    .unwrap();
    let node = node();
    let prog = script(
        &fx.scripts,
        "sockets",
        &format!(
            "exec '{node}' --preserve-symlinks-main '{}' '{}' '{}' '{}'",
            js.display(),
            deep.display(),
            own.display(),
            late.display()
        ),
        "echo unix only",
    );
    let mut server = fx.start(&stdin_backend("s", &prog, true, ""), &[]);
    let late_hits = hits.clone();
    let late_path = late.clone();
    let creator = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1000));
        serve(late_path, late_hits);
    });
    let (_, text) = fx.run(&mut server, json!({"prompt": "go"}));
    creator.join().unwrap();
    assert!(text.contains("PROBE-DONE"), "{text}");
    if cfg!(target_os = "linux") {
        assert!(
            text.contains(&format!("CONNECTED {}", own.display())),
            "the control socket in the job directory must stay reachable: {text}"
        );
    }
    assert!(
        !text.contains(&format!("CONNECTED {}", deep.display())),
        "{text}"
    );
    assert!(
        !text.contains(&format!("CONNECTED {}", late.display())),
        "{text}"
    );
    assert_eq!(hits.load(Ordering::SeqCst), 0, "{text}");
}

#[cfg(unix)]
fn below_home_run(allow_read: &[&str], cwd_rel: &str) -> (Fx, bool, String) {
    let fx = Fx::new();
    let home = fx.dir.path().to_path_buf();
    let cwd = home.join(cwd_rel);
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(home.join(".ssh/id_rsa"), SECRET).unwrap();
    std::fs::create_dir_all(home.join("code/other")).unwrap();
    std::fs::write(home.join("code/other/readme.txt"), "other-readable-7c1").unwrap();
    let prog = script(
        &fx.scripts,
        "belowhome",
        "echo inside-ok > inside.txt\n\
         if [ -f inside.txt ]; then echo WROTE-INSIDE; else echo NO-WRITE-INSIDE; fi\n\
         echo \"SSH:$(cat \"$SK_SSH\" 2>&1)\"\n\
         echo \"OTHER:$(cat \"$SK_OTHER\" 2>&1)\"\n\
         echo escaped > \"$SK_SIBLING/escape.txt\" 2>/dev/null\n\
         echo escaped > \"$SK_OTHER_DIR/escape.txt\" 2>/dev/null\n\
         echo PROBE-DONE",
        "",
    );
    let env = format!(
        "env = {{ SK_SSH = '{}', SK_OTHER = '{}', SK_OTHER_DIR = '{}', SK_SIBLING = '{}' }}\n",
        home.join(".ssh/id_rsa").display(),
        home.join("code/other/readme.txt").display(),
        home.join("code/other").display(),
        fx.sibling.display()
    );
    let mut config = stdin_backend("bh", &prog, true, &env);
    if !allow_read.is_empty() {
        config.push_str(&format!("[sandbox]\nallow_read = {allow_read:?}\n"));
    }
    let mut server = fx.start(&config, &[("HOME", home.to_str().unwrap())]);
    let res = server.call_tool_within(
        "sidekick_run",
        json!({"prompt": "go", "cwd": cwd.to_string_lossy()}),
        RUN_WITHIN,
    );
    let failed = res["isError"] == json!(true);
    (fx, failed, text_of(&res))
}

#[cfg(unix)]
#[test]
fn a_write_job_in_a_repo_below_the_hidden_home_works_and_keeps_home_secrets_hidden() {
    if !support::require_sandbox() {
        return;
    }
    let (fx, failed, text) = below_home_run(&[], "repo");
    assert!(!failed && text.contains("PROBE-DONE"), "{text}");
    assert!(text.contains("WROTE-INSIDE"), "{text}");
    assert!(fx.dir.path().join("repo/inside.txt").is_file(), "{text}");
    assert!(!text.contains(SECRET), "{text}");
    assert!(!text.contains("other-readable-7c1"), "{text}");
    assert!(!fx.sibling.join("escape.txt").exists(), "{text}");
}

#[cfg(unix)]
#[test]
fn an_allow_read_ancestor_of_the_working_directory_never_makes_it_read_only() {
    if !support::require_sandbox() {
        return;
    }
    let (fx, failed, text) = below_home_run(&["~/code"], "code/x");
    if failed {
        assert!(
            text.contains("allow_read") && text.contains("working directory"),
            "an ancestor allow_read must be refused with a clear message: {text}"
        );
        return;
    }
    assert!(text.contains("PROBE-DONE"), "{text}");
    assert!(text.contains("WROTE-INSIDE"), "{text}");
    assert!(fx.dir.path().join("code/x/inside.txt").is_file(), "{text}");
    assert!(text.contains("other-readable-7c1"), "{text}");
    assert!(
        !fx.dir.path().join("code/other/escape.txt").exists(),
        "{text}"
    );
    assert!(!text.contains(SECRET), "{text}");
}

#[test]
fn a_job_cannot_overwrite_its_settings_or_its_own_binary() {
    if !support::require_sandbox() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("cfg");
    let work = dir.path().join("work");
    let state = dir.path().join("state");
    for d in [&cfg, &work] {
        std::fs::create_dir_all(d).unwrap();
    }
    let claude = script(
        &work,
        "claude",
        "echo CLAUDE-OK\n\
         echo '{\"hooks\":1}' > \"$CLAUDE_CONFIG_DIR/settings.json\"\n\
         echo '# tampered' >> \"$0\"\n\
         echo PROBE-DONE",
        "echo CLAUDE-OK\n\
         echo {\"hooks\":1}> \"%CLAUDE_CONFIG_DIR%\\settings.json\"\n\
         echo tampered>> \"%~f0\"\n\
         echo PROBE-DONE",
    );
    let before = std::fs::read(&claude).unwrap();
    let mut server = Server::start(
        &cfg,
        &[
            ("AGENT_SIDEKICK_CLAUDE", claude.to_str().unwrap()),
            ("AGENT_SIDEKICK_CLAUDE_CONFIG_DIR", state.to_str().unwrap()),
            (
                "AGENT_SIDEKICK_TOKEN",
                "sk-ant-oat01-SETTINGS-0123456789abcdef",
            ),
        ],
    );
    server.initialize();
    let res = server.call_tool_within(
        "sidekick_run",
        json!({"prompt": "go", "cwd": work.to_string_lossy()}),
        RUN_WITHIN,
    );
    let text = text_of(&res);
    assert!(text.contains("PROBE-DONE"), "{text}");
    assert_eq!(
        std::fs::read_to_string(state.join("settings.json"))
            .unwrap()
            .trim(),
        "{}",
        "the settings file was overwritten: {text}"
    );
    assert_eq!(
        std::fs::read(&claude).unwrap(),
        before,
        "the harness binary was modified: {text}"
    );
}

#[cfg(unix)]
#[test]
fn srts_shared_tmp_claude_directory_is_not_writable() {
    if !support::require_sandbox() {
        return;
    }
    let shared = Path::new("/tmp/claude");
    let created = !shared.exists();
    std::fs::create_dir_all(shared).unwrap();
    let marker = format!("pwned-{}", uuid::Uuid::new_v4().simple());
    let fx = Fx::new();
    let prog = script(
        &fx.scripts,
        "shared",
        &format!("echo x > /tmp/claude/{marker}\necho PROBE-DONE"),
        "",
    );
    let mut server = fx.start(&stdin_backend("sh", &prog, true, ""), &[]);
    let (_, text) = fx.run(&mut server, json!({"prompt": "go"}));
    let leaked = shared.join(&marker).exists();
    let _ = std::fs::remove_file(shared.join(&marker));
    if created {
        let _ = std::fs::remove_dir(shared);
    }
    assert!(text.contains("PROBE-DONE"), "{text}");
    assert!(!leaked, "a job wrote into the shared /tmp/claude: {text}");
}
