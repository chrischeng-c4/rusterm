//! Read-only sign-in checks for Claude Code, agy and Codex (#518).
//!
//! Raw command output is converted into a [`CheckOutcome`] immediately and
//! discarded: it may contain an email address (`agy`) or part of an API key
//! (`codex`), so it is never shown, logged, stored, or placed in an error or
//! `Debug` string.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use crate::agent_catalog::AgentKind;
use crate::profiles::Binding;

pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(12);

/// The five states shown in Profile settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum SignInState {
    SignedIn,
    SignedOut,
    MissingCli,
    #[default]
    NotKnown,
    Checking,
}

impl SignInState {
    pub const fn label(self) -> &'static str {
        match self {
            Self::SignedIn => "Signed in",
            Self::SignedOut => "Not signed in",
            Self::MissingCli => "Program not found",
            Self::NotKnown => "Not known",
            Self::Checking => "Checking…",
        }
    }
}

/// Non-secret reason attached to a `NotKnown` result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotKnownReason {
    Unclear,
    ClaudeMismatch,
    KeyUnavailable,
}

/// Result of one sign-in check. Contains no raw command output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CheckOutcome {
    pub state: SignInState,
    pub reason: Option<NotKnownReason>,
}

impl CheckOutcome {
    pub const SIGNED_IN: Self = Self {
        state: SignInState::SignedIn,
        reason: None,
    };
    pub const SIGNED_OUT: Self = Self {
        state: SignInState::SignedOut,
        reason: None,
    };
    pub const MISSING_CLI: Self = Self {
        state: SignInState::MissingCli,
        reason: None,
    };
    pub const NOT_KNOWN: Self = Self {
        state: SignInState::NotKnown,
        reason: Some(NotKnownReason::Unclear),
    };
    pub const CLAUDE_MISMATCH: Self = Self {
        state: SignInState::NotKnown,
        reason: Some(NotKnownReason::ClaudeMismatch),
    };
    pub const KEY_UNAVAILABLE: Self = Self {
        state: SignInState::NotKnown,
        reason: Some(NotKnownReason::KeyUnavailable),
    };

    pub const fn is_mismatch(self) -> bool {
        matches!(self.reason, Some(NotKnownReason::ClaudeMismatch))
    }
}

/// Configuration for sign-in checks and sign-in terminals of a window.
#[derive(Clone, Debug)]
pub struct SignInEnv {
    pub search_dirs: Vec<PathBuf>,
    pub timeout: Duration,
}

impl Default for SignInEnv {
    fn default() -> Self {
        Self {
            search_dirs: default_search_dirs(),
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

/// Folders searched for agent executables, in order: the usual macOS install
/// folders first, then the app's `PATH` (without duplicates).
pub fn search_dirs(home: Option<&Path>, path: Option<&OsStr>) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(home) = home.filter(|h| !h.as_os_str().is_empty()) {
        dirs.push(home.join(".local/bin"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    if let Some(path) = path {
        for dir in std::env::split_paths(path) {
            if !dir.as_os_str().is_empty() && !dirs.contains(&dir) {
                dirs.push(dir);
            }
        }
    }
    dirs
}

pub fn default_search_dirs() -> Vec<PathBuf> {
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let path = std::env::var_os("PATH");
    search_dirs(home.as_deref(), path.as_deref())
}

/// Finds `agent` in `dirs` (first regular file match).
pub fn find_agent_in(agent: AgentKind, dirs: &[PathBuf]) -> Option<PathBuf> {
    dirs.iter()
        .map(|d| d.join(agent.as_str()))
        .find(|p| p.is_file())
}

pub fn find_agent(agent: AgentKind) -> Option<PathBuf> {
    find_agent_in(agent, &default_search_dirs())
}

fn agy_signed_in(text: &str) -> bool {
    text.lines().any(|line| {
        let trimmed = line.trim();
        trimmed.starts_with("Signed in as ") || trimmed == "Signed in"
    })
}

fn agy_not_signed_in(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("not signed in") && !lower.contains("could not verify")
}

fn codex_signed_in(text: &str) -> bool {
    text.lines()
        .any(|line| line.trim().starts_with("Logged in"))
}

fn codex_not_signed_in(text: &str) -> bool {
    text.lines()
        .any(|line| line.trim().starts_with("Not logged in"))
}

/// Converts a check command's exit status and output into a [`CheckOutcome`].
/// Raw output is never retained, returned, or formatted.
pub fn classify_output(
    agent: AgentKind,
    binding: &Binding,
    exit_ok: bool,
    stdout: &str,
    stderr: &str,
) -> CheckOutcome {
    match agent {
        AgentKind::Claude => {
            let Ok(value) = serde_json::from_slice::<serde_json::Value>(stdout.as_bytes()) else {
                return CheckOutcome::NOT_KNOWN;
            };
            if value["loggedIn"] == false {
                return CheckOutcome::SIGNED_OUT;
            }
            if exit_ok && value["loggedIn"] == true {
                if binding.claude_binding_matches(&value) {
                    CheckOutcome::SIGNED_IN
                } else {
                    CheckOutcome::CLAUDE_MISMATCH
                }
            } else {
                CheckOutcome::NOT_KNOWN
            }
        }
        AgentKind::Agy => {
            let signed_in = agy_signed_in(stdout) || agy_signed_in(stderr);
            let signed_out = agy_not_signed_in(stdout) || agy_not_signed_in(stderr);
            if exit_ok && signed_in && !signed_out {
                CheckOutcome::SIGNED_IN
            } else if !exit_ok && signed_out {
                CheckOutcome::SIGNED_OUT
            } else {
                CheckOutcome::NOT_KNOWN
            }
        }
        AgentKind::Codex => {
            let signed_in = codex_signed_in(stdout) || codex_signed_in(stderr);
            let signed_out = codex_not_signed_in(stdout) || codex_not_signed_in(stderr);
            if exit_ok && signed_in && !signed_out {
                CheckOutcome::SIGNED_IN
            } else if !exit_ok && signed_out {
                CheckOutcome::SIGNED_OUT
            } else {
                CheckOutcome::NOT_KNOWN
            }
        }
    }
}

/// Runs the read-only sign-in check for `agent` using `search_dirs` and `timeout`.
/// Never leaks stdout, stderr, or process error strings.
pub fn check_agent(
    agent: AgentKind,
    binding: &Binding,
    search_dirs: &[PathBuf],
    timeout: Duration,
    cancel: &AtomicBool,
) -> CheckOutcome {
    let Some(bin) = find_agent_in(agent, search_dirs) else {
        return CheckOutcome::MISSING_CLI;
    };
    let cwd = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let mut cmd = Command::new(&bin);
    cmd.current_dir(cwd);
    match agent {
        AgentKind::Claude => {
            if binding.configure(&mut cmd).is_err() {
                return CheckOutcome::NOT_KNOWN;
            }
            cmd.args(["auth", "status", "--json"]);
        }
        AgentKind::Agy => {
            cmd.args(["login", "--status"]);
        }
        AgentKind::Codex => {
            cmd.args(["login", "status"]);
        }
    }
    let Ok(output) = crate::hive::process::run(&mut cmd, &[], timeout, cancel, |_, _| {}) else {
        return CheckOutcome::NOT_KNOWN;
    };
    // Classify immediately and drop `output` so stdout/stderr never escape.
    classify_output(
        agent,
        binding,
        output.status.success(),
        &output.stdout,
        &output.stderr,
    )
}

/// Builds sign-in terminal spawn options for `agent`, using the same lookup as
/// [`check_agent`].
pub(crate) fn login_options(
    agent: AgentKind,
    binding: &Binding,
    search_dirs: &[PathBuf],
) -> Result<crate::terminal::SpawnOptions, String> {
    let bin = find_agent_in(agent, search_dirs)
        .ok_or_else(|| format!("Install {} or add it to PATH.", agent.as_str()))?;
    let home = std::env::var_os("HOME").ok_or("HOME unavailable")?;
    match agent {
        AgentKind::Claude => {
            let dir = binding.ensure_config()?;
            let mut opts = crate::terminal::SpawnOptions::new(bin, home).args(["auth", "login"]);
            if binding.profile_id != crate::profiles::DEFAULT {
                opts = opts.env("CLAUDE_CONFIG_DIR", dir);
            }
            Ok(opts.env(crate::names::var!("AUTH_SOURCE"), "oauth"))
        }
        AgentKind::Agy => Ok(crate::terminal::SpawnOptions::new(bin, home).args(["login"])),
        AgentKind::Codex => {
            let mut opts = crate::terminal::SpawnOptions::new(bin, home).args(["login"]);
            if let Some(codex_home) = std::env::var_os("CODEX_HOME") {
                opts = opts.env("CODEX_HOME", codex_home);
            }
            Ok(opts)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profiles::AuthSource;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "rusterm-signin-unit-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn write_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        fs::create_dir_all(dir).unwrap();
        let path = dir.join(name);
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        path
    }

    fn oauth_binding() -> Binding {
        Binding {
            profile_id: "0123456789abcdef0123456789abcdef".into(),
            auth_source: AuthSource::OAuth,
        }
    }

    #[test]
    fn classify_claude_all_cases() {
        let native = Binding::default();
        let oauth = oauth_binding();

        assert_eq!(
            classify_output(
                AgentKind::Claude,
                &native,
                true,
                r#"{"loggedIn":true,"authMethod":"claude.ai"}"#,
                ""
            ),
            CheckOutcome::SIGNED_IN
        );
        assert_eq!(
            classify_output(
                AgentKind::Claude,
                &oauth,
                true,
                r#"{"loggedIn":true,"authMethod":"claude.ai"}"#,
                ""
            ),
            CheckOutcome::SIGNED_IN
        );
        assert_eq!(
            classify_output(
                AgentKind::Claude,
                &oauth,
                false,
                r#"{"loggedIn":false}"#,
                ""
            ),
            CheckOutcome::SIGNED_OUT
        );
        assert_eq!(
            classify_output(AgentKind::Claude, &oauth, true, r#"{"loggedIn":false}"#, ""),
            CheckOutcome::SIGNED_OUT
        );
        // Exit 1 with loggedIn: true is contradictory -> not known.
        assert_eq!(
            classify_output(
                AgentKind::Claude,
                &native,
                false,
                r#"{"loggedIn":true,"authMethod":"claude.ai"}"#,
                ""
            ),
            CheckOutcome::NOT_KNOWN
        );
        // Wrong method on custom profile -> ClaudeMismatch (NotKnown).
        assert_eq!(
            classify_output(
                AgentKind::Claude,
                &oauth,
                true,
                r#"{"loggedIn":true,"authMethod":"api_key_helper"}"#,
                ""
            ),
            CheckOutcome::CLAUDE_MISMATCH
        );
        // Wrong configDirectory on custom profile -> ClaudeMismatch (NotKnown).
        assert_eq!(
            classify_output(
                AgentKind::Claude,
                &oauth,
                true,
                r#"{"loggedIn":true,"authMethod":"claude.ai","configDirectory":"/other/dir"}"#,
                ""
            ),
            CheckOutcome::CLAUDE_MISMATCH
        );
        // Empty, non-JSON, unexpected JSON -> not known.
        assert_eq!(
            classify_output(AgentKind::Claude, &native, true, "", ""),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(AgentKind::Claude, &native, false, "", "network error"),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(AgentKind::Claude, &native, true, "not json", ""),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(AgentKind::Claude, &native, true, r#"{"ok":true}"#, ""),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(
                AgentKind::Claude,
                &native,
                false,
                r#"{"loggedIn":"false"}"#,
                ""
            ),
            CheckOutcome::NOT_KNOWN
        );
    }

    #[test]
    fn classify_agy_all_cases() {
        let native = Binding::default();

        assert_eq!(
            classify_output(
                AgentKind::Agy,
                &native,
                true,
                "Signed in as person@example.invalid (Google OAuth).\n",
                ""
            ),
            CheckOutcome::SIGNED_IN
        );
        assert_eq!(
            classify_output(
                AgentKind::Agy,
                &native,
                false,
                "",
                "Error: not signed in; run 'agy login' to sign in\n"
            ),
            CheckOutcome::SIGNED_OUT
        );
        // Offline while signed in exits 1 with could not verify saved credentials.
        assert_eq!(
            classify_output(
                AgentKind::Agy,
                &native,
                false,
                "",
                "Error: could not verify saved credentials: connection refused\n"
            ),
            CheckOutcome::NOT_KNOWN
        );
        // Empty, unrecognised, exit 0 wrong text, exit 1 signed-in text.
        assert_eq!(
            classify_output(AgentKind::Agy, &native, true, "", ""),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(AgentKind::Agy, &native, false, "", ""),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(AgentKind::Agy, &native, true, "hello world\n", ""),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(
                AgentKind::Agy,
                &native,
                true,
                "",
                "Error: not signed in; run 'agy login' to sign in\n"
            ),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(
                AgentKind::Agy,
                &native,
                false,
                "Signed in as person@example.invalid (Google OAuth).\n",
                ""
            ),
            CheckOutcome::NOT_KNOWN
        );
    }

    #[test]
    fn classify_codex_all_cases() {
        let native = Binding::default();

        // Codex 0.180.0 writes to stderr.
        assert_eq!(
            classify_output(
                AgentKind::Codex,
                &native,
                true,
                "",
                "Logged in using ChatGPT\n"
            ),
            CheckOutcome::SIGNED_IN
        );
        assert_eq!(
            classify_output(
                AgentKind::Codex,
                &native,
                true,
                "Logged in using an API key - sk-fake-1234\n",
                ""
            ),
            CheckOutcome::SIGNED_IN
        );
        assert_eq!(
            classify_output(AgentKind::Codex, &native, false, "", "Not logged in\n"),
            CheckOutcome::SIGNED_OUT
        );
        // Empty, unrecognised, exit 0 wrong text, exit 1 signed-in text.
        assert_eq!(
            classify_output(AgentKind::Codex, &native, true, "", ""),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(AgentKind::Codex, &native, false, "", "network timeout\n"),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(AgentKind::Codex, &native, true, "ok\n", ""),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(AgentKind::Codex, &native, true, "", "Not logged in\n"),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(
                AgentKind::Codex,
                &native,
                false,
                "",
                "Logged in using ChatGPT\n"
            ),
            CheckOutcome::NOT_KNOWN
        );
    }

    #[test]
    fn search_dirs_puts_standard_folders_before_path_without_duplicates() {
        let home = Path::new("/tmp/fake-home");
        let path = OsStr::new("/custom/one:/opt/homebrew/bin:/custom/two:/usr/local/bin");
        let dirs = search_dirs(Some(home), Some(path));
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/tmp/fake-home/.local/bin"),
                PathBuf::from("/opt/homebrew/bin"),
                PathBuf::from("/usr/local/bin"),
                PathBuf::from("/custom/one"),
                PathBuf::from("/custom/two"),
            ]
        );
    }

    #[test]
    fn stand_in_scripts_cover_all_states_timeout_and_privacy() {
        let dir = TempDir::new("scripts");
        let empty = TempDir::new("empty");
        let native = Binding::default();
        let cancel = AtomicBool::new(false);
        let secret_email = "secret-person@example.invalid";
        let secret_key = "sk-fake-secret-99887766";

        // Missing CLI for all three.
        for agent in AgentKind::ALL {
            assert_eq!(
                check_agent(
                    agent,
                    &native,
                    &[empty.path().to_path_buf()],
                    Duration::from_secs(10),
                    &cancel
                ),
                CheckOutcome::MISSING_CLI
            );
        }

        // Signed in (including private email and key in output).
        write_script(
            dir.path(),
            "claude",
            r#"echo '{"loggedIn":true,"authMethod":"claude.ai"}'"#,
        );
        write_script(
            dir.path(),
            "agy",
            &format!(r#"echo "Signed in as {secret_email} (Google OAuth).""#),
        );
        write_script(
            dir.path(),
            "codex",
            &format!(r#"echo "Logged in using API key - {secret_key}" >&2"#),
        );
        for agent in AgentKind::ALL {
            let outcome = check_agent(
                agent,
                &native,
                &[dir.path().to_path_buf()],
                Duration::from_secs(10),
                &cancel,
            );
            assert_eq!(outcome, CheckOutcome::SIGNED_IN, "{agent:?}");
            let debug = format!("{outcome:?}");
            assert!(!debug.contains(secret_email));
            assert!(!debug.contains(secret_key));
        }

        // Signed out.
        write_script(dir.path(), "claude", r#"echo '{"loggedIn":false}'; exit 1"#);
        write_script(
            dir.path(),
            "agy",
            r#"echo "Error: not signed in; run 'agy login' to sign in" >&2; exit 1"#,
        );
        write_script(dir.path(), "codex", r#"echo "Not logged in" >&2; exit 1"#);
        for agent in AgentKind::ALL {
            assert_eq!(
                check_agent(
                    agent,
                    &native,
                    &[dir.path().to_path_buf()],
                    Duration::from_secs(10),
                    &cancel
                ),
                CheckOutcome::SIGNED_OUT,
                "{agent:?}"
            );
        }

        // agy offline / claude error / codex unknown -> NotKnown.
        write_script(dir.path(), "claude", r#"echo "oops" >&2; exit 1"#);
        write_script(
            dir.path(),
            "agy",
            &format!(
                r#"echo "Error: could not verify saved credentials for {secret_email}" >&2; exit 1"#
            ),
        );
        write_script(
            dir.path(),
            "codex",
            &format!(r#"echo "Error for {secret_key}" >&2; exit 1"#),
        );
        for agent in AgentKind::ALL {
            let outcome = check_agent(
                agent,
                &native,
                &[dir.path().to_path_buf()],
                Duration::from_secs(10),
                &cancel,
            );
            assert_eq!(outcome, CheckOutcome::NOT_KNOWN, "{agent:?}");
            let debug = format!("{outcome:?}");
            assert!(!debug.contains(secret_email));
            assert!(!debug.contains(secret_key));
        }

        // Timeout with a script that never ends.
        write_script(dir.path(), "agy", "exec /bin/sleep 30");
        let start = std::time::Instant::now();
        assert_eq!(
            check_agent(
                AgentKind::Agy,
                &native,
                &[dir.path().to_path_buf()],
                Duration::from_millis(150),
                &cancel
            ),
            CheckOutcome::NOT_KNOWN
        );
        assert!(start.elapsed() < Duration::from_secs(3));
    }
}
