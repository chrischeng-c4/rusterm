//! Whether Claude Code, as a tab or a login runs it, sends its requests
//! somewhere that the call of the judge would not (#468). The call reads no
//! settings and no variables of the tab, so then none is made: it would go
//! around a gateway of the user. What cannot be read counts as a gateway.
//!
//! Only names are looked at. No value is kept, printed or passed on.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde::de::IgnoredAny;
use serde::Deserialize;

use crate::claude_session;
use crate::profiles::{AuthSource, Binding};

/// Where an administrator puts settings for everybody on the Mac.
pub(crate) const MANAGED: &str = "/Library/Application Support/ClaudeCode";

/// Whether a variable of this name says where the requests go, or how they are
/// signed.
pub(crate) fn routes(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    name.starts_with("ANTHROPIC_")
        || name.starts_with("CLAUDE_CODE_USE_")
        || matches!(upper.as_str(), "HTTP_PROXY" | "HTTPS_PROXY" | "ALL_PROXY")
}

/// The names in settings that matter here. Values are not read.
#[derive(Deserialize)]
struct Names {
    #[serde(default, rename = "apiKeyHelper")]
    helper: Option<IgnoredAny>,
    #[serde(default)]
    env: Option<BTreeMap<String, IgnoredAny>>,
}

fn settings_name_it(settings: &[u8]) -> bool {
    let Ok(names) = serde_json::from_slice::<Names>(settings) else {
        return true;
    };
    let env = names.env.unwrap_or_default();
    names.helper.is_some() || env.keys().any(|name| routes(name))
}

/// A file of settings. One that is not there says nothing.
fn file_names_it(file: &Path) -> bool {
    match std::fs::read(file) {
        Ok(settings) => settings_name_it(&settings),
        Err(error) => error.kind() != ErrorKind::NotFound,
    }
}

/// The settings of the login of `binding` and the managed ones in `managed`.
pub(crate) fn login_goes_elsewhere(binding: &Binding, managed: &Path) -> bool {
    let own = binding.directory().map(|dir| dir.join("settings.json"));
    let drop_ins = match std::fs::read_dir(managed.join("managed-settings.d")) {
        Ok(entries) => match entries
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<PathBuf>>>()
        {
            Ok(files) => files,
            Err(_) => return true,
        },
        Err(error) if error.kind() == ErrorKind::NotFound => Vec::new(),
        Err(_) => return true,
    };
    own.into_iter()
        .chain([managed.join("managed-settings.json")])
        .chain(
            drop_ins
                .into_iter()
                .filter(|path| path.extension().is_some_and(|e| e == "json")),
        )
        .any(|file| file_names_it(&file))
}

/// Whether `value` of a `--settings` is what Rusterm writes for this profile
/// now, made by the function that writes it for a tab.
fn written_for(binding: &Binding, value: &str) -> bool {
    if binding.auth_source != AuthSource::ApiKey {
        return false;
    }
    let Ok(mut settings) = serde_json::from_str::<serde_json::Value>(value) else {
        return false;
    };
    let line = settings.get_mut("statusLine").map(serde_json::Value::take);
    binding
        .settings_argument(line)
        .is_ok_and(|ours| ours.as_deref() == Some(value))
}

/// The `--settings` among `args`: a JSON text, or a file.
fn arguments_go_elsewhere(args: &[String], binding: &Binding) -> bool {
    let mut args = args.iter().skip(1);
    while let Some(arg) = args.next() {
        let value = match arg.as_str() {
            // What follows is the prompt.
            "--" => break,
            "--settings" => match args.next() {
                Some(value) => value,
                None => return true,
            },
            _ => match arg.strip_prefix("--settings=") {
                Some(_) => &arg["--settings=".len()..],
                None => continue,
            },
        };
        let elsewhere = if value.trim_start().starts_with('{') {
            !written_for(binding, value) && settings_name_it(value.as_bytes())
        } else {
            // The folder of a relative path is not known for certain.
            let file = Path::new(value);
            !file.is_absolute() || !file.exists() || file_names_it(file)
        };
        if elsewhere {
            return true;
        }
    }
    false
}

/// What the arguments and the variable names of a process say by themselves.
/// Every process has some of both: none means that they are not shown.
fn read_goes_elsewhere(args: &[String], names: &[String]) -> bool {
    args.is_empty() || names.is_empty() || names.iter().any(|name| routes(name))
}

/// Whether the `claude` with the process `pid`, in the folder `folder`, may go
/// another way than the call: by a variable or a `--settings` of its own, or by
/// the settings of its project.
pub fn process_goes_elsewhere(pid: u32, folder: &Path, binding: &Binding) -> bool {
    let (args, names) = claude_session::process_args_and_names(pid);
    read_goes_elsewhere(&args, &names)
        || arguments_go_elsewhere(&args, binding)
        || ["settings.json", "settings.local.json"]
            .iter()
            .any(|file| file_names_it(&folder.join(".claude").join(file)))
}

/// [`process_goes_elsewhere`] for the `claude` of a tab, which may not be
/// found: then nothing is known about it.
pub fn tab_goes_elsewhere(claude: Option<u32>, folder: &Path, binding: &Binding) -> bool {
    claude.is_none_or(|pid| process_goes_elsewhere(pid, folder, binding))
}

/// Whether the settings of the login of `binding` keep the judge out.
pub(crate) fn keeps_the_rules(binding: &Binding) -> bool {
    login_goes_elsewhere(binding, Path::new(MANAGED))
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    use super::*;
    use crate::home::Alone;

    #[test]
    fn what_is_not_shown_counts_as_elsewhere() {
        let shown = [String::from("claude")];
        let names = [String::from("HOME")];
        assert!(read_goes_elsewhere(&[], &names), "no arguments");
        assert!(read_goes_elsewhere(&shown, &[]), "no variables");
        assert!(!read_goes_elsewhere(&shown, &names));
    }

    /// Whether macOS shows the variables of a program of the system depends on
    /// its system protection, so what was really read decides what is expected.
    #[test]
    fn a_program_of_the_system_is_judged_by_what_can_be_read() {
        let mut sleeper = Command::new("/bin/sleep")
            .alone()
            .arg("30")
            .spawn()
            .unwrap();
        let (args, names) = claude_session::process_args_and_names(sleeper.id());
        let got = process_goes_elsewhere(sleeper.id(), Path::new("/"), &Binding::default());
        let _ = sleeper.kill();
        let _ = sleeper.wait();
        let hidden = args.is_empty() || names.is_empty();
        assert_eq!(got, hidden || names.iter().any(|name| routes(name)));
    }
}
