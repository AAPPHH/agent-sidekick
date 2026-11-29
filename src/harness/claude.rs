//! The `claude` harness: the official Claude Code CLI, run as `claude -p`.
//!
//! Two modes, chosen by the backend config (see `crate::backends::resolve`):
//! - OAuth (`harness = "claude"` without `base_url`, legacy `type = "claude-oauth"`): a Claude
//!   account's token in `CLAUDE_CODE_OAUTH_TOKEN`. This is the only place an OAuth token is
//!   ever put into a child environment.
//! - Endpoint (`harness = "claude"` with `base_url`, legacy `type = "claude-endpoint"`):
//!   `ANTHROPIC_BASE_URL` plus an API key in `ANTHROPIC_API_KEY` or `ANTHROPIC_AUTH_TOKEN`;
//!   an inherited `CLAUDE_CODE_OAUTH_TOKEN` is removed (defence in depth).
//!
//! Both modes get their own `CLAUDE_CONFIG_DIR` and the common session isolation of
//! [`crate::backends::launch::child_env`]. argv comes from [`crate::runner::claude_launch`].

use std::path::{Path, PathBuf};

use super::{wrong_harness, CheckDeps, Harness, HarnessKind, LaunchInput, SecretLoader};
use crate::backends::launch::{child_env, eq_name, BASE_URL_ENV, BASE_URL_WARNING};
use crate::backends::{is_primary_oauth_name, Backend, BackendKind, Credential, Reachability};
use crate::redact::Secrets;
use crate::runner::{Launch, RunRequest};
use crate::token::{SecretId, Token, TokenError};

/// Official install commands, from code.claude.com/docs/en/setup (checked 2026-10-21).
const INSTALL_HINT: &str = "\
macOS, Linux, WSL:   curl -fsSL https://claude.ai/install.sh | bash
Windows PowerShell:  irm https://claude.ai/install.ps1 | iex
Windows CMD:         curl -fsSL https://claude.ai/install.cmd -o install.cmd && install.cmd && del install.cmd
Homebrew:            brew install --cask claude-code
WinGet:              winget install Anthropic.ClaudeCode
(see https://code.claude.com/docs/en/setup)";

#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeReport {
    pub text: String,
    pub is_error: bool,
    pub subtype: String,
    pub models: Vec<String>,
}

fn usage_weight(v: &serde_json::Value) -> f64 {
    ["costUSD", "outputTokens", "inputTokens"]
        .iter()
        .map(|k| v.get(k).and_then(|x| x.as_f64()).unwrap_or(0.0))
        .fold(0.0, |a, x| a * 1e6 + x)
}

pub fn parse_report(raw: &str) -> Option<ClaudeReport> {
    let json = std::iter::once(raw.trim())
        .chain(raw.lines().rev().map(str::trim))
        .filter(|l| l.starts_with('{'))
        .find_map(|l| {
            serde_json::from_str::<serde_json::Value>(l)
                .ok()
                .filter(|v| v.get("type").and_then(|t| t.as_str()) == Some("result"))
        })?;
    let mut usage: Vec<(String, f64)> = json
        .get("modelUsage")
        .and_then(|m| m.as_object())
        .map(|m| {
            m.iter()
                .map(|(k, v)| (k.clone(), usage_weight(v)))
                .collect()
        })
        .unwrap_or_default();
    usage.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    Some(ClaudeReport {
        text: json
            .get("result")
            .and_then(|r| r.as_str())
            .map(str::to_string)
            .unwrap_or_else(|| {
                json.get("errors")
                    .and_then(|e| e.as_array())
                    .map(|a| {
                        a.iter()
                            .filter_map(|x| x.as_str())
                            .collect::<Vec<_>>()
                            .join("\n")
                    })
                    .unwrap_or_default()
            }),
        is_error: json
            .get("is_error")
            .and_then(|e| e.as_bool())
            .unwrap_or(false),
        subtype: json
            .get("subtype")
            .and_then(|e| e.as_str())
            .unwrap_or_default()
            .to_string(),
        models: usage.into_iter().map(|(k, _)| k).collect(),
    })
}

pub fn model_matches(reported: &str, expected: &str) -> bool {
    reported.strip_prefix(expected).is_some_and(|rest| {
        rest.is_empty()
            || rest.starts_with('[')
            || rest
                .strip_prefix('-')
                .is_some_and(|d| !d.is_empty() && d.bytes().all(|b| b.is_ascii_digit()))
    })
}

/// Adapter of the `claude` harness.
#[derive(Debug, Clone, Copy, Default)]
pub struct ClaudeHarness;

impl Harness for ClaudeHarness {
    fn kind(&self) -> HarnessKind {
        HarnessKind::Claude
    }

    fn locate(&self, _backend: &Backend, claude_path: Option<&Path>) -> Result<PathBuf, String> {
        find_claude(claude_path)
    }

    fn locate_installed(&self, claude_path: Option<&Path>) -> Option<Result<PathBuf, String>> {
        Some(find_claude(claude_path))
    }

    fn load_credential(
        &self,
        backend: &Backend,
        env_lookup: &dyn Fn(&str) -> Option<String>,
        secret_loader: SecretLoader<'_>,
    ) -> Result<(Credential, String), String> {
        let name = &backend.name;
        match &backend.kind {
            BackendKind::ClaudeOauth { .. } => {
                let id = SecretId::Oauth(name.clone());
                match secret_loader(&id) {
                    Ok((token, source)) => Ok((Credential::OauthToken(token), source.to_string())),
                    Err(TokenError::Missing) | Err(TokenError::Empty) => {
                        Err(missing_oauth_message(name))
                    }
                    Err(TokenError::Invalid) => Err(format!(
                        "The stored {id} is invalid (it contains line breaks or control \
                         characters). Run 'agent-sidekick setup --backend {name}' to store it again."
                    )),
                    Err(TokenError::Storage(e)) => Err(format!(
                        "Cannot read the {id}: {e}. Run 'agent-sidekick doctor' or \
                         'agent-sidekick setup --backend {name}' in a terminal."
                    )),
                }
            }
            BackendKind::ClaudeEndpoint {
                api_key_env: Some(var),
                ..
            } => {
                let value = env_lookup(var).map(Token::new);
                match value {
                    Some(t) if !t.expose().is_empty() => {
                        Ok((Credential::ApiKey(t), format!("environment variable {var}")))
                    }
                    _ => Err(format!(
                        "Environment variable {var} (api_key_env of backend '{name}') is not set in \
                         the MCP server's environment; set it in the registration \
                         (claude mcp add ... -e) or store a key with \
                         'agent-sidekick setup --backend {name}'"
                    )),
                }
            }
            BackendKind::ClaudeEndpoint {
                api_key_env: None, ..
            } => {
                let id = SecretId::Endpoint(name.clone());
                match secret_loader(&id) {
                    Ok((key, source)) => Ok((Credential::ApiKey(key), source.to_string())),
                    Err(TokenError::Missing) | Err(TokenError::Empty) => Err(format!(
                        "No API key stored for backend '{name}'. Run \
                         'agent-sidekick setup --backend {name}' in a terminal (local servers that \
                         ignore keys accept any value such as 'ollama'), or set api_key_env in \
                         config.toml."
                    )),
                    Err(TokenError::Invalid) => Err(format!(
                        "The stored {id} is invalid (it contains line breaks or control \
                         characters). Run 'agent-sidekick setup --backend {name}' to store it again."
                    )),
                    Err(TokenError::Storage(e)) => Err(format!(
                        "Cannot read the {id}: {e}. Run 'agent-sidekick doctor' or \
                         'agent-sidekick setup --backend {name}' in a terminal."
                    )),
                }
            }
            BackendKind::Command { .. }
            | BackendKind::OpenCode { .. }
            | BackendKind::Codex { .. } => Err(wrong_harness(self, backend)),
        }
    }

    fn build_launch(&self, input: LaunchInput<'_>) -> Result<Launch, String> {
        let LaunchInput {
            backend,
            req,
            credential,
            program,
            base,
            global_pass_env,
            model,
            mut header,
        } = input;
        if matches!(
            backend.kind,
            BackendKind::Command { .. } | BackendKind::OpenCode { .. } | BackendKind::Codex { .. }
        ) {
            return Err(wrong_harness(self, backend));
        }
        let permissions = backend.claude_permissions().cloned().unwrap_or_default();
        let env = child_env(backend, base, global_pass_env, credential);
        match &backend.kind {
            BackendKind::ClaudeEndpoint { base_url, .. } => {
                header.push(format!("endpoint: {base_url}"));
            }
            _ => {
                if env.iter().any(|(k, _)| eq_name(k, BASE_URL_ENV)) {
                    tracing::warn!(
                        "{BASE_URL_ENV} is inherited from the server environment; the agent's requests go to that endpoint"
                    );
                    header.push(BASE_URL_WARNING.to_owned());
                }
            }
        }
        header.extend(permissions.header_lines(req.allowed_tools.as_deref()));
        let req2 = RunRequest {
            model,
            ..req.clone()
        };
        let secrets = match credential.secret() {
            Some(t) => Secrets::new([t.expose()]),
            None => Secrets::none(),
        };
        Ok(crate::runner::claude_launch(
            program,
            &req2,
            env,
            secrets,
            header,
            &permissions,
        ))
    }

    fn check(&self, backend: &Backend, deps: &CheckDeps<'_>) -> Reachability {
        match &backend.kind {
            BackendKind::ClaudeOauth { .. } => {
                let claude = match (deps.find_claude)() {
                    Ok(p) => p,
                    Err(e) => return Reachability::unreachable(format!("claude not found: {e}")),
                };
                let id = SecretId::Oauth(backend.name.clone());
                match (deps.secret)(&id) {
                    Ok(source) => Reachability::ok(format!(
                        "claude {}; token from {source}",
                        claude.display()
                    )),
                    Err(TokenError::Missing) => Reachability::unreachable(format!(
                        "no token stored; run `agent-sidekick setup --backend {}`",
                        backend.name
                    )),
                    Err(e) => Reachability::unreachable(format!("cannot read the {id}: {e}")),
                }
            }
            BackendKind::ClaudeEndpoint {
                base_url,
                api_key_env,
                ..
            } => {
                if let Err(e) = (deps.find_claude)() {
                    return Reachability::unreachable(format!("claude not found: {e}"));
                }
                match api_key_env {
                    Some(var) => {
                        if (deps.env_lookup)(var).is_none_or(|v| v.trim().is_empty()) {
                            return Reachability::unreachable(format!(
                                "env var {var} (api_key_env) is not set"
                            ));
                        }
                    }
                    None => {
                        let id = SecretId::Endpoint(backend.name.clone());
                        match (deps.secret)(&id) {
                            Ok(_) => {}
                            Err(TokenError::Missing) => {
                                return Reachability::unreachable(format!(
                                    "no API key stored; run `agent-sidekick setup --backend {}` \
                                     (for local servers that ignore keys, enter any value, e.g. `ollama`)",
                                    backend.name
                                ))
                            }
                            Err(e) => {
                                return Reachability::unreachable(format!(
                                    "cannot read the {id}: {e}"
                                ))
                            }
                        }
                    }
                }
                (deps.probe)(base_url)
            }
            BackendKind::Command { .. }
            | BackendKind::OpenCode { .. }
            | BackendKind::Codex { .. } => Reachability::unreachable(wrong_harness(self, backend)),
        }
    }

    fn install_hint(&self) -> Option<&'static str> {
        Some(INSTALL_HINT)
    }
}

/// `claude` via [`crate::locate::find_claude`] (`AGENT_SIDEKICK_CLAUDE`, `claude_path`, PATH,
/// well-known install locations).
fn find_claude(claude_path: Option<&Path>) -> Result<PathBuf, String> {
    crate::locate::find_claude(claude_path)
        .map(|l| l.path)
        .map_err(|e| e.to_string())
}

fn missing_oauth_message(name: &str) -> String {
    if is_primary_oauth_name(name) {
        format!(
            "No token stored for backend '{name}'. Run 'agent-sidekick setup' (or \
             'agent-sidekick setup --backend {name}') in a terminal."
        )
    } else {
        format!(
            "No token stored for backend '{name}'. Run 'agent-sidekick setup --backend {name}' \
             in a terminal."
        )
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::{Path, PathBuf};
    use std::time::Duration;

    use crate::backends::{
        build_launch, resolve_with, BackendKind, Backends, Credential, PermissionMode,
        ResolveDefaults,
    };
    use crate::commands::wizard::templates::CLAUDE;
    use crate::config::Config;
    use crate::runner::{Launch, RunRequest};
    use crate::token::Token;

    fn abs(rel: &str) -> PathBuf {
        let root = if cfg!(windows) { "C:\\" } else { "/" };
        Path::new(root).join(rel)
    }

    fn resolved(text: &str) -> Backends {
        let cfg: Config = toml::from_str(text).unwrap();
        resolve_with(
            &cfg,
            &ResolveDefaults {
                home: Some(abs("home")),
                legacy_agent_config_dir: Some(abs("home").join(".claude-sidekick")),
                config_dir: Some(abs("config").join("agent-sidekick")),
            },
        )
        .unwrap()
    }

    fn config(extra: &str) -> String {
        format!(
            "[backends.s]\nharness = \"claude\"\ndescription = \"d\"\ndefault = true\n{extra}\n\
             [backends.e]\nharness = \"claude\"\ndescription = \"d\"\n\
             base_url = \"http://localhost:11434\"\n{extra}\n"
        )
    }

    fn launch(backends: &Backends, name: &str, tools: Option<&[&str]>) -> Launch {
        let b = backends.get(name).unwrap();
        let credential = if matches!(b.kind, BackendKind::ClaudeOauth { .. }) {
            Credential::OauthToken(Token::new("sk-ant-oat01-test"))
        } else {
            Credential::ApiKey(Token::new("endpoint-key"))
        };
        let req = RunRequest {
            prompt: "do it".to_owned(),
            cwd: abs("work"),
            max_turns: 5,
            model: None,
            allowed_tools: tools.map(|t| t.iter().map(|s| (*s).to_owned()).collect()),
            timeout: Duration::from_secs(60),
        };
        build_launch(
            b,
            &req,
            &credential,
            &abs("bin").join("claude"),
            Vec::<(OsString, OsString)>::new(),
            &[],
        )
        .unwrap()
    }

    fn args(l: &Launch) -> Vec<&str> {
        l.args.iter().map(|a| a.to_str().unwrap()).collect()
    }

    fn has(l: &Launch, line: &str) -> bool {
        l.header.iter().any(|h| h == line)
    }

    #[test]
    fn default_mode_passes_no_permission_flags() {
        for extra in ["", "permission_mode = \"default\""] {
            let b = resolved(&config(extra));
            for name in ["s", "e"] {
                let l = launch(&b, name, None);
                assert_eq!(
                    args(&l),
                    [
                        "-p",
                        "--max-turns",
                        "5",
                        "--strict-mcp-config",
                        "--",
                        "do it"
                    ]
                );
                assert!(has(&l, "permission_mode: default"), "{:?}", l.header);
                assert!(has(&l, "allowed_tools: (none: read-only tools)"));
                assert!(has(&l, "disallowed_tools: (none)"));
            }
        }
    }

    #[test]
    fn permission_mode_is_passed() {
        let b = resolved(&config("permission_mode = \"acceptEdits\""));
        for name in ["s", "e"] {
            assert_eq!(
                args(&launch(&b, name, Some(&["Read"]))),
                [
                    "-p",
                    "--max-turns",
                    "5",
                    "--strict-mcp-config",
                    "--permission-mode",
                    "acceptEdits",
                    "--allowedTools",
                    "Read",
                    "--",
                    "do it"
                ]
            );
        }
    }

    #[test]
    fn backend_allowed_tools_apply_without_request_tools() {
        let b = resolved(&config("allowed_tools = [\"Bash\", \"Edit\"]"));
        for name in ["s", "e"] {
            let l = launch(&b, name, None);
            assert_eq!(
                args(&l),
                [
                    "-p",
                    "--max-turns",
                    "5",
                    "--strict-mcp-config",
                    "--allowedTools",
                    "Bash",
                    "Edit",
                    "--",
                    "do it"
                ]
            );
            assert!(has(&l, "allowed_tools: Bash Edit (backend default)"));
        }
    }

    #[test]
    fn request_allowed_tools_replace_the_backend_default() {
        let b = resolved(&config("allowed_tools = [\"Bash\", \"Edit\"]"));
        for name in ["s", "e"] {
            let l = launch(&b, name, Some(&["Read", "Grep"]));
            assert_eq!(
                args(&l),
                [
                    "-p",
                    "--max-turns",
                    "5",
                    "--strict-mcp-config",
                    "--allowedTools",
                    "Read",
                    "Grep",
                    "--",
                    "do it"
                ]
            );
            assert!(has(&l, "allowed_tools: Read Grep (request)"));
        }
    }

    #[test]
    fn disallowed_tools_are_always_passed() {
        let b = resolved(&config(
            "permission_mode = \"dontAsk\"\nallowed_tools = [\"Bash\"]\n\
             disallowed_tools = [\"Bash(git push:*)\", \"Read(~/.ssh/**)\"]",
        ));
        for name in ["s", "e"] {
            for tools in [None, Some(&["Bash(git:*)"][..])] {
                let l = launch(&b, name, tools);
                let allowed = if tools.is_some() {
                    "Bash(git:*)"
                } else {
                    "Bash"
                };
                assert_eq!(
                    args(&l),
                    [
                        "-p",
                        "--max-turns",
                        "5",
                        "--strict-mcp-config",
                        "--permission-mode",
                        "dontAsk",
                        "--allowedTools",
                        allowed,
                        "--disallowedTools",
                        "Bash(git push:*)",
                        "Read(~/.ssh/**)",
                        "--",
                        "do it"
                    ]
                );
                assert!(has(
                    &l,
                    "disallowed_tools: Bash(git push:*) Read(~/.ssh/**)"
                ));
            }
        }
        let b = resolved(&config("disallowed_tools = [\"WebFetch\"]"));
        assert_eq!(
            args(&launch(&b, "s", None)),
            [
                "-p",
                "--max-turns",
                "5",
                "--strict-mcp-config",
                "--disallowedTools",
                "WebFetch",
                "--",
                "do it"
            ]
        );
    }

    #[test]
    fn the_wizard_template_resolves_and_launches() {
        let text = CLAUDE.replace("[backends.claude]\n", "[backends.claude]\ndefault = true\n");
        let b = resolved(&text);
        let p = b.get("claude").unwrap().claude_permissions().unwrap();
        assert_eq!(p.mode, PermissionMode::AcceptEdits);
        let l = launch(&b, "claude", None);
        let a = args(&l);
        let at = |flag: &str| a.iter().position(|x| *x == flag).unwrap();
        assert_eq!(a[at("--permission-mode") + 1], "acceptEdits");
        assert_eq!(
            a[at("--allowedTools") + 1..at("--disallowedTools")],
            [
                "Bash",
                "Read",
                "Edit",
                "Write",
                "Glob",
                "Grep",
                "NotebookEdit",
                "WebFetch",
                "WebSearch",
                "TodoWrite"
            ]
        );
        assert_eq!(
            a[at("--disallowedTools") + 1..at("--")],
            [
                "Bash(git push:*)",
                "Bash(sudo:*)",
                "Bash(npm publish:*)",
                "Bash(cargo publish:*)",
                "Bash(twine upload:*)",
                "Read(~/.ssh/**)",
                "Read(~/.config/agent-sidekick/**)",
                "Read(~/AppData/Roaming/agent-sidekick/**)",
                "Read(~/.claude-sidekick/.credentials.json)"
            ]
        );
        assert_eq!(a[a.len() - 2..], ["--", "do it"]);
        for line in CLAUDE.lines().filter(|l| l.starts_with('#')) {
            assert!(line.len() < 100, "{line}");
        }
    }
}
