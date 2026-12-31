//! Read-only sign-in checks for Claude Code, agy and Codex (#518).
//!
//! Raw command output is converted into a [`CheckOutcome`] immediately and
//! discarded: it may contain an email address (`agy`) or part of an API key
//! (`codex`), so it is never shown, logged, stored, or placed in an error or
//! `Debug` string.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

/// Sets its shared cancellation flag to `true` when dropped, so closing a
/// dialog, removing a profile, or dropping the window cancels running checks.
pub(crate) struct CancelOnDrop(Arc<AtomicBool>);

impl CancelOnDrop {
    pub(crate) fn new() -> (Self, Arc<AtomicBool>) {
        let flag = Arc::new(AtomicBool::new(false));
        (Self(Arc::clone(&flag)), flag)
    }

    pub(crate) fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.cancel();
    }
}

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

const AGY_NOT_SIGNED_IN: &str = "Error: not signed in; run 'agy login' to sign in";
const CODEX_NOT_SIGNED_IN: &str = "Not logged in";

fn agy_signed_in(text: &str) -> bool {
    text.lines().any(|line| {
        let trimmed = line.trim();
        trimmed
            .strip_prefix("Signed in as ")
            .is_some_and(|rest| !rest.is_empty())
            || trimmed == "Signed in"
    })
}

fn agy_not_signed_in(text: &str) -> bool {
    text.lines().any(|line| line.trim() == AGY_NOT_SIGNED_IN)
}

fn agy_unclear(text: &str) -> bool {
    text.to_ascii_lowercase().contains("could not verify")
}

fn codex_signed_in(text: &str) -> bool {
    text.lines()
        .any(|line| line.trim().starts_with("Logged in using "))
}

fn codex_not_signed_in(text: &str) -> bool {
    text.lines().any(|line| line.trim() == CODEX_NOT_SIGNED_IN)
}

/// Captures `(pid, start_sec, start_usec)` for safe exit polling without PID-reuse confusion.
pub(crate) fn process_identity(pid: u32) -> Option<(u32, u64, u64)> {
    let info = bsd_info(pid as libc::c_int)?;
    if info.pbi_status == libc::SZOMB {
        return None;
    }
    Some((pid, info.pbi_start_tvsec, info.pbi_start_tvusec))
}

fn bsd_info(pid: libc::c_int) -> Option<libc::proc_bsdinfo> {
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: zeroed `proc_bsdinfo` is valid and its exact size is passed.
    unsafe {
        let mut info: libc::proc_bsdinfo = std::mem::zeroed();
        let got = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTBSDINFO,
            0,
            std::ptr::addr_of_mut!(info).cast(),
            size,
        );
        (got == size).then_some(info)
    }
}

/// Returns `true` if the exact process identified by `id` is still alive
/// (neither exited nor a zombie nor replaced by a reused PID).
pub(crate) fn is_same_process_alive(id: (u32, u64, u64)) -> bool {
    bsd_info(id.0 as libc::c_int).is_some_and(|info| {
        info.pbi_status != libc::SZOMB
            && info.pbi_start_tvsec == id.1
            && info.pbi_start_tvusec == id.2
    })
}

/// Waits until the process identified by `id` has exited (or becomes a zombie /
/// is replaced by another PID). Returns `false` if cancelled or `limit` expires.
pub(crate) fn wait_for_process_exit(
    id: (u32, u64, u64),
    limit: Duration,
    cancel: &AtomicBool,
) -> bool {
    let start = std::time::Instant::now();
    loop {
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return false;
        }
        if !is_same_process_alive(id) {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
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
            let unclear = agy_unclear(stdout) || agy_unclear(stderr);
            if unclear || (signed_in && signed_out) {
                CheckOutcome::NOT_KNOWN
            } else if exit_ok && signed_in {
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
            if signed_in && signed_out {
                CheckOutcome::NOT_KNOWN
            } else if exit_ok && signed_in {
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
        // Exact measured not-signed-in line only — substrings/extra text are NotKnown.
        assert_eq!(
            classify_output(
                AgentKind::Agy,
                &native,
                false,
                "",
                "Error: not signed in; extra unexpected details\n"
            ),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(AgentKind::Agy, &native, false, "", "not signed in\n"),
            CheckOutcome::NOT_KNOWN
        );
        // Contradictory stdout and stderr -> NotKnown.
        assert_eq!(
            classify_output(
                AgentKind::Agy,
                &native,
                false,
                "Signed in as person@example.invalid (Google OAuth).\n",
                "Error: not signed in; run 'agy login' to sign in\n"
            ),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(
                AgentKind::Agy,
                &native,
                true,
                "Signed in as person@example.invalid (Google OAuth).\n",
                "Error: not signed in; run 'agy login' to sign in\n"
            ),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(
                AgentKind::Agy,
                &native,
                true,
                "Signed in as person@example.invalid (Google OAuth).\n",
                "Error: could not verify saved credentials: offline\n"
            ),
            CheckOutcome::NOT_KNOWN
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
        // Exact measured not-signed-in line only — prefix/extra text are NotKnown.
        assert_eq!(
            classify_output(
                AgentKind::Codex,
                &native,
                false,
                "",
                "Not logged in: network unreachable\n"
            ),
            CheckOutcome::NOT_KNOWN
        );
        // Contradictory stdout and stderr -> NotKnown.
        assert_eq!(
            classify_output(
                AgentKind::Codex,
                &native,
                false,
                "Logged in using ChatGPT\n",
                "Not logged in\n"
            ),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(
                AgentKind::Codex,
                &native,
                true,
                "Logged in using ChatGPT\n",
                "Not logged in\n"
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
        // Exact measured not-signed-in line only — prefix/extra text are NotKnown.
        assert_eq!(
            classify_output(
                AgentKind::Codex,
                &native,
                false,
                "",
                "Not logged in: network unreachable\n"
            ),
            CheckOutcome::NOT_KNOWN
        );
        // Contradictory stdout and stderr -> NotKnown.
        assert_eq!(
            classify_output(
                AgentKind::Codex,
                &native,
                false,
                "Logged in using ChatGPT\n",
                "Not logged in\n"
            ),
            CheckOutcome::NOT_KNOWN
        );
        assert_eq!(
            classify_output(
                AgentKind::Codex,
                &native,
                true,
                "Logged in using ChatGPT\n",
                "Not logged in\n"
            ),
            CheckOutcome::NOT_KNOWN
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

        // Timeout with a script that never ends: process must be gone afterwards.
        let pid_file = dir.path().join("timeout.pid");
        write_script(
            dir.path(),
            "agy",
            &format!("echo $$ > '{}'; exec /bin/sleep 30", pid_file.display()),
        );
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
        assert!(pid_file.exists(), "timeout stand-in never wrote its pid");
        let timeout_pid: libc::pid_t = fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while is_alive(timeout_pid) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !is_alive(timeout_pid),
            "timed-out check left pid {timeout_pid} running"
        );

        // Cancellation with a script that never ends: returns promptly and kills process.
        let cancel_pid_file = dir.path().join("cancel.pid");
        write_script(
            dir.path(),
            "agy",
            &format!(
                "echo $$ > '{}'; exec /bin/sleep 30",
                cancel_pid_file.display()
            ),
        );
        let cancel_flag = std::sync::Arc::new(AtomicBool::new(false));
        let flag_for_thread = std::sync::Arc::clone(&cancel_flag);
        let dir_for_thread = dir.path().to_path_buf();
        let handle = std::thread::spawn(move || {
            check_agent(
                AgentKind::Agy,
                &Binding::default(),
                &[dir_for_thread],
                Duration::from_secs(30),
                &flag_for_thread,
            )
        });
        let started_deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !cancel_pid_file.exists() && std::time::Instant::now() < started_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            cancel_pid_file.exists(),
            "cancel stand-in never wrote its pid"
        );
        let cancel_pid: libc::pid_t = fs::read_to_string(&cancel_pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let cancel_start = std::time::Instant::now();
        cancel_flag.store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(handle.join().unwrap(), CheckOutcome::NOT_KNOWN);
        assert!(cancel_start.elapsed() < Duration::from_secs(3));
        let reap_deadline = std::time::Instant::now() + Duration::from_secs(2);
        while is_alive(cancel_pid) && std::time::Instant::now() < reap_deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !is_alive(cancel_pid),
            "cancelled check left pid {cancel_pid} running"
        );
    }

    fn is_alive(pid: libc::pid_t) -> bool {
        // SAFETY: signal 0 only checks process existence.
        unsafe { libc::kill(pid, 0) == 0 }
    }
}
