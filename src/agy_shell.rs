//! Decides whether `wt exec` keeps Rush's shim folder on `PATH` when starting
//! `agy` (#456). Never writes to `agy`'s settings.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

/// Whether `wt exec` keeps Rush's shim folder on `PATH` for `agy`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Decision {
    KeepRush,
    LeaveOutRush,
}

/// Decides from `agy`'s `settings.json` text, command-line arguments, the shim
/// folder, and the real folder that the shims point to.
pub fn decide(
    _settings: Option<&str>,
    _args: &[String],
    _shims_dir: &Path,
    _real_dir: &Path,
) -> Decision {
    Decision::KeepRush
}

/// Reads `<home>/.gemini/antigravity-cli/settings.json` safely, returning
/// `None` if missing, non-regular, unreadable, oversized, or not UTF-8.
pub fn read_settings(_home: &Path) -> Option<String> {
    None
}

/// Resolves the real folder that the shims inside `shims_dir` point to.
pub fn real_shim_dir(_shims_dir: &Path) -> Option<PathBuf> {
    None
}

/// Removes every `PATH` entry that is `shims_dir` (exact or canonical path),
/// preserving the order of the remaining entries.
pub fn strip_shims_from_path(path: &OsStr, _shims_dir: &Path) -> OsString {
    path.to_os_string()
}

/// Returns the real shell (`login_shell` or `/bin/zsh`) when `shell` points
/// into `shims_dir` (exact or canonical path), or `None` otherwise.
pub fn real_shell_if_shim(
    _shell: Option<&OsStr>,
    _shims_dir: &Path,
    _login_shell: Option<&OsStr>,
) -> Option<OsString> {
    None
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::process::Command;

    use super::*;

    const SHIMS: &str = "/Users/alice/.rusterm/rush/shims";
    const REAL: &str = "/Users/alice/.rusterm/rush/bin/0.9.4";

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = PathBuf::from(format!("/tmp/rt-agy-shell-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn decide_table() {
        let shims = Path::new(SHIMS);
        let real = Path::new(REAL);
        let cases: Vec<(&str, Option<&str>, &[&str], Decision)> = vec![
            // --- permissions.allow ---
            (
                "both exact read_file",
                Some(
                    r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush/shims)","read_file(/Users/alice/.rusterm/rush/bin/0.9.4)"]}}"#,
                ),
                &[],
                Decision::KeepRush,
            ),
            (
                "both exact write_file",
                Some(
                    r#"{"permissions":{"allow":["write_file(/Users/alice/.rusterm/rush/shims)","write_file(/Users/alice/.rusterm/rush/bin/0.9.4)"]}}"#,
                ),
                &[],
                Decision::KeepRush,
            ),
            (
                "mixed read_file and write_file",
                Some(
                    r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush/shims)","write_file(/Users/alice/.rusterm/rush/bin/0.9.4)"]}}"#,
                ),
                &[],
                Decision::KeepRush,
            ),
            (
                "parent folder on component border",
                Some(r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush)"]}}"#),
                &[],
                Decision::KeepRush,
            ),
            (
                "wildcard read_file(*)",
                Some(r#"{"permissions":{"allow":["read_file(*)"]}}"#),
                &[],
                Decision::KeepRush,
            ),
            (
                "wildcard write_file(*)",
                Some(r#"{"permissions":{"allow":["write_file(*)"]}}"#),
                &[],
                Decision::KeepRush,
            ),
            (
                "root slash covers both",
                Some(r#"{"permissions":{"allow":["read_file(/)"]}}"#),
                &[],
                Decision::KeepRush,
            ),
            (
                "sibling prefix not on border",
                Some(
                    r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush/shim)","read_file(/Users/alice/.rusterm/rush/bin/0.9.4)"]}}"#,
                ),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "only shims allowed",
                Some(r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush/shims)"]}}"#),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "only real dir allowed",
                Some(
                    r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush/bin/0.9.4)"]}}"#,
                ),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "relative path does not count",
                Some(
                    r#"{"permissions":{"allow":["read_file(.rusterm/rush/shims)","read_file(.rusterm/rush/bin/0.9.4)"]}}"#,
                ),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "parent dir traversal in allow does not count",
                Some(
                    r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush/shims/../shims)","read_file(/Users/alice/.rusterm/rush/bin/0.9.4)"]}}"#,
                ),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "command rule does not count",
                Some(r#"{"permissions":{"allow":["command(*)"]}}"#),
                &[],
                Decision::LeaveOutRush,
            ),
            // --- permissions.deny / ask ---
            (
                "deny read_file on shims",
                Some(
                    r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush)"],"deny":["read_file(/Users/alice/.rusterm/rush/shims)"]}}"#,
                ),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "deny read_file on real dir",
                Some(
                    r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush)"],"deny":["read_file(/Users/alice/.rusterm/rush/bin/0.9.4)"]}}"#,
                ),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "deny read_file on parent",
                Some(
                    r#"{"permissions":{"allow":["read_file(*)"],"deny":["read_file(/Users/alice/.rusterm)"]}}"#,
                ),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "deny read_file inside shims",
                Some(
                    r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush)"],"deny":["read_file(/Users/alice/.rusterm/rush/shims/zsh)"]}}"#,
                ),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "deny read_file(*)",
                Some(
                    r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush)"],"deny":["read_file(*)"]}}"#,
                ),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "ask read_file on shims",
                Some(
                    r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush)"],"ask":["read_file(/Users/alice/.rusterm/rush/shims)"]}}"#,
                ),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "ask read_file inside real dir",
                Some(
                    r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush)"],"ask":["read_file(/Users/alice/.rusterm/rush/bin/0.9.4/rush)"]}}"#,
                ),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "deny read_file with dotdot blocks conservatively",
                Some(
                    r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush)"],"deny":["read_file(/Users/alice/../alice/.rusterm/rush/shims)"]}}"#,
                ),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "deny read_file on unrelated sibling keeps rush",
                Some(
                    r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush)"],"deny":["read_file(/Users/alice/.rusterm/rush-other)"]}}"#,
                ),
                &[],
                Decision::KeepRush,
            ),
            (
                "deny write_file does not block read",
                Some(
                    r#"{"permissions":{"allow":["read_file(/Users/alice/.rusterm/rush)"],"deny":["write_file(/Users/alice/.rusterm/rush/shims)"]}}"#,
                ),
                &[],
                Decision::KeepRush,
            ),
            // --- sandbox surely off ---
            (
                "sandbox false and agentMode empty",
                Some(r#"{"enableTerminalSandbox":false,"agentMode":""}"#),
                &[],
                Decision::KeepRush,
            ),
            (
                "sandbox false and agentMode accept-edits",
                Some(r#"{"enableTerminalSandbox":false,"agentMode":"accept-edits"}"#),
                &[],
                Decision::KeepRush,
            ),
            (
                "sandbox false and agentMode plan",
                Some(r#"{"enableTerminalSandbox":false,"agentMode":"plan"}"#),
                &[],
                Decision::KeepRush,
            ),
            (
                "sandbox false and agentMode auto",
                Some(r#"{"enableTerminalSandbox":false,"agentMode":"auto"}"#),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "sandbox false and agentMode missing",
                Some(r#"{"enableTerminalSandbox":false}"#),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "sandbox true and agentMode plan",
                Some(r#"{"enableTerminalSandbox":true,"agentMode":"plan"}"#),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "sandbox missing and agentMode plan",
                Some(r#"{"agentMode":"plan"}"#),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "sandbox off overridden by --sandbox",
                Some(r#"{"enableTerminalSandbox":false,"agentMode":"plan"}"#),
                &["--sandbox"],
                Decision::LeaveOutRush,
            ),
            (
                "sandbox off overridden by --mode",
                Some(r#"{"enableTerminalSandbox":false,"agentMode":"plan"}"#),
                &["--mode", "auto"],
                Decision::LeaveOutRush,
            ),
            (
                "sandbox off overridden by --mode=auto",
                Some(r#"{"enableTerminalSandbox":false,"agentMode":"plan"}"#),
                &["--mode=auto"],
                Decision::LeaveOutRush,
            ),
            (
                "sandbox off keeps rush when flags are after --",
                Some(r#"{"enableTerminalSandbox":false,"agentMode":"plan"}"#),
                &["--", "--sandbox", "--mode", "auto"],
                Decision::KeepRush,
            ),
            // --- --settings ---
            (
                "--settings arg leaves rush out even with allow rules",
                Some(r#"{"permissions":{"allow":["read_file(*)"]}}"#),
                &["--settings", "/tmp/other.json"],
                Decision::LeaveOutRush,
            ),
            (
                "--settings= arg leaves rush out even with sandbox off",
                Some(r#"{"enableTerminalSandbox":false,"agentMode":"plan"}"#),
                &["--settings=/tmp/other.json"],
                Decision::LeaveOutRush,
            ),
            (
                "--settings after -- is ignored",
                Some(r#"{"permissions":{"allow":["read_file(*)"]}}"#),
                &["--", "--settings"],
                Decision::KeepRush,
            ),
            // --- missing, invalid, wrong types ---
            ("no file", None, &[], Decision::LeaveOutRush),
            ("empty file", Some(""), &[], Decision::LeaveOutRush),
            ("not json", Some("{bad"), &[], Decision::LeaveOutRush),
            ("top-level array", Some("[]"), &[], Decision::LeaveOutRush),
            (
                "permissions wrong type",
                Some(
                    r#"{"enableTerminalSandbox":false,"agentMode":"plan","permissions":"bad"}"#,
                ),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "allow wrong type",
                Some(r#"{"permissions":{"allow":"bad"}}"#),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "allow entry wrong type",
                Some(r#"{"permissions":{"allow":["read_file(*)",123]}}"#),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "deny wrong type",
                Some(r#"{"permissions":{"allow":["read_file(*)"],"deny":"bad"}}"#),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "ask entry wrong type",
                Some(r#"{"permissions":{"allow":["read_file(*)"],"ask":[true]}}"#),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "enableTerminalSandbox wrong type",
                Some(r#"{"enableTerminalSandbox":"false","agentMode":"plan"}"#),
                &[],
                Decision::LeaveOutRush,
            ),
            (
                "agentMode wrong type",
                Some(r#"{"enableTerminalSandbox":false,"agentMode":1}"#),
                &[],
                Decision::LeaveOutRush,
            ),
        ];

        for (label, settings, argv, expected) in cases {
            assert_eq!(
                decide(settings, &args(argv), shims, real),
                expected,
                "case: {label}"
            );
        }
    }

    #[test]
    fn strip_shims_removes_exact_and_symlink_spellings_preserving_order() {
        let root = temp_dir("strip");
        let shims = root.join("shims");
        let alias = root.join("alias");
        let first = root.join("first");
        let last = root.join("last");
        fs::create_dir_all(&shims).unwrap();
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&last).unwrap();
        symlink(&shims, &alias).unwrap();

        let path = std::env::join_paths([&first, &shims, &alias, &last, &shims]).unwrap();
        let stripped = strip_shims_from_path(&path, &shims);
        let got: Vec<PathBuf> = std::env::split_paths(&stripped).collect();
        assert_eq!(got, vec![first, last]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn real_shell_if_shim_handles_exact_symlink_and_other_shells() {
        let root = temp_dir("shell");
        let shims = root.join("shims");
        let alias = root.join("alias");
        fs::create_dir_all(&shims).unwrap();
        symlink(&shims, &alias).unwrap();

        let exact = shims.join("rush");
        let via_alias = alias.join("zsh");
        assert_eq!(
            real_shell_if_shim(Some(exact.as_os_str()), &shims, Some(OsStr::new("/bin/bash"))),
            Some(OsString::from("/bin/bash"))
        );
        assert_eq!(
            real_shell_if_shim(Some(via_alias.as_os_str()), &shims, None),
            Some(OsString::from("/bin/zsh"))
        );
        assert_eq!(
            real_shell_if_shim(Some(OsStr::new("/bin/bash")), &shims, Some(OsStr::new("/bin/zsh"))),
            None
        );
        assert_eq!(real_shell_if_shim(None, &shims, None), None);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn read_settings_handles_plain_missing_fifo_and_oversize() {
        let home = temp_dir("read");
        let dir = home.join(".gemini/antigravity-cli");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("settings.json");

        assert_eq!(read_settings(&home), None);

        fs::write(&file, "{}").unwrap();
        assert_eq!(read_settings(&home).as_deref(), Some("{}"));

        fs::write(&file, vec![0xff, 0xfe]).unwrap();
        assert_eq!(read_settings(&home), None);

        let large = " ".repeat(crate::context_usage::INPUT_LIMIT as usize + 1);
        fs::write(&file, large).unwrap();
        assert_eq!(read_settings(&home), None);

        fs::remove_file(&file).unwrap();
        let made = Command::new("/usr/bin/mkfifo").arg(&file).status().unwrap();
        assert!(made.success());
        assert_eq!(read_settings(&home), None);
        let _ = fs::remove_dir_all(&home);
    }

    #[test]
    fn real_shim_dir_resolves_symlink_parent() {
        let root = temp_dir("real");
        let shims = root.join("shims");
        let bin = root.join("bin/0.9.4");
        fs::create_dir_all(&shims).unwrap();
        fs::create_dir_all(&bin).unwrap();
        let rush = bin.join("rush");
        fs::write(&rush, "#!/bin/sh\n").unwrap();
        assert_eq!(real_shim_dir(&shims), None);
        symlink(&rush, shims.join("zsh")).unwrap();
        let expected = fs::canonicalize(&bin).unwrap();
        assert_eq!(real_shim_dir(&shims), Some(expected));
        let _ = fs::remove_dir_all(&root);
    }
}
