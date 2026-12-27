//! The start hook that gives an agent the text of Rusterm (`docs/start-hook.md`).

use std::ffi::{OsStr, OsString};
use std::fs;
use std::io;
use std::path::Path;

use serde_json::{json, Value};

use crate::claude_tab::{self, PLUGIN_DIRS};
use crate::cli::AGENT_BRIEF;
use crate::context_usage::{read_plain, INPUT_LIMIT};
use crate::names::{var, CLI};
use crate::terminal::SpawnOptions;

/// The id of the tab, when the hook gives the text in it.
pub(crate) const MARK: &str = var!("START_HOOK");
/// The arguments that rush and `wt exec` add to an agent.
pub(crate) const ARGS: &str = var!("AGENT_ARGS");
/// The folder of the hook of the other agents, below the data folder.
pub(crate) const FOLDER: &str = "agent-start";
/// The script, as it is in both folders.
pub(crate) const SCRIPT: &str = include_str!("../plugin/hooks/start");
/// The hooks of the plugin for Claude Code.
pub(crate) const HOOKS: &str = include_str!("../plugin/hooks/hooks.json");
/// The value of [`MARK`] with which a tab is never marked.
const NEVER: &str = "off";

/// The options of `agy` 1.6.4 with which a line still starts a session in the tab.
const AGY_FLAGS: [&str; 7] = [
    "-c",
    "--continue",
    "--dangerously-skip-permissions",
    "--new-project",
    "--no-server",
    "--remote-control",
    "--sandbox",
];
const AGY_VALUES: [&str; 13] = [
    "--add-dir",
    "--agent",
    "--conversation",
    "-r",
    "--resume",
    "--effort",
    "--log-file",
    "--mode",
    "--model",
    "--project",
    "-i",
    "--prompt-interactive",
    "--settings",
];

/// What the script prints for `agent`.
pub(crate) fn output(agent: &str) -> String {
    match agent {
        "agy" => json!({"injectSteps": [{"systemMessage": {"systemMessage": AGENT_BRIEF}}]}),
        _ => json!({"hookSpecificOutput": {
            "hookEventName": "SessionStart",
            "additionalContext": AGENT_BRIEF,
        }}),
    }
    .to_string()
}

/// Writes the folder of the hook below `data` and returns the value of [`ARGS`].
///
/// `agy` gets `agy/` as a folder of its workspace, so the agent may be able to
/// write there. It holds nothing but the hook, which is written again at each
/// tab that opens.
pub(crate) fn agent_args(data: &Path) -> io::Result<String> {
    let utf8 = |path: &Path| {
        path.to_str()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other("the data folder is not UTF-8"))
    };
    let folder = data.join(FOLDER);
    let script = utf8(&folder.join("start"))?.replace('\'', r"'\''");
    let hooks = json!({ (CLI): {"SessionStart": [
        {"type": "command", "command": format!("sh '{script}' agy")},
    ]}});
    // An agent may have added to it, and that must not keep a changed hook.
    claude_tab::write_folder(
        data,
        FOLDER,
        |_, _| false,
        &[
            ("start", SCRIPT.to_owned()),
            ("agy.json", output("agy")),
            ("codex.json", output("codex")),
            ("agy/.agents/hooks.json", hooks.to_string()),
        ],
    )?;
    let added = utf8(&folder.join("agy"))?;
    Ok(json!({"agy": {
        "args": ["--add-dir", added],
        "flags": AGY_FLAGS,
        "values": AGY_VALUES,
        "task": false,
    }})
    .to_string())
}

/// Puts [`ARGS`] in a new tab, or keeps what this process inherited away.
pub(crate) fn offer(options: &mut SpawnOptions, args: Option<String>) {
    match args {
        Some(args) => options.env.push((ARGS.into(), args.into())),
        None => options.env_remove.push(ARGS.into()),
    }
}

/// Keeps a tab from being marked, when a settings file of Claude Code that it
/// uses turns the hook off, or is there and cannot be read to tell.
pub(crate) fn respect(options: &mut SpawnOptions, settings: &[&Path]) {
    let off = settings
        .iter()
        .any(|file| match read_plain(file, INPUT_LIMIT, true) {
            Some(text) => turned_off(&String::from_utf8_lossy(&text)),
            None => fs::metadata(file).is_ok(),
        });
    if off {
        options.env.push((MARK.into(), NEVER.into()));
    }
}

/// Tells a new tab whether the hook gives the text in it. rush then gets an
/// empty text: a missing one would make it add its own.
pub(crate) fn mark(options: &mut SpawnOptions, session: u64) {
    let last = |name: &str| {
        let mut all = options.env.iter().rev();
        all.find(|(k, _)| k == name).map(|(_, v)| v.as_os_str())
    };
    let hook = last(MARK) != Some(OsStr::new(NEVER))
        && last(var!("AGENT_CONTEXT")) != Some(OsStr::new("0"))
        && last(PLUGIN_DIRS)
            .is_some_and(|dirs| std::env::split_paths(dirs).any(|dir| claude_tab::hook_in(&dir)));
    let brief = var!("AGENT_BRIEF");
    let taken = |name: &OsString| name == MARK || (hook && name == brief);
    options.env.retain(|(name, _)| !taken(name));
    options.env_remove.retain(|name| !taken(name));
    if hook {
        let id = session.to_string();
        options.env.push((MARK.into(), id.into()));
        options.env.push((brief.into(), OsString::new()));
    } else {
        options.env_remove.push(MARK.into());
    }
}

/// Whether these settings of Claude Code keep the hook from running.
pub(crate) fn turned_off(settings: &str) -> bool {
    let Ok(settings) = serde_json::from_str::<Value>(settings) else {
        return false;
    };
    settings["disableAllHooks"] == true
        || settings["allowManagedHooksOnly"] == true
        || settings["env"].get(PLUGIN_DIRS).is_some()
}

/// The arguments for `program` in the value of [`ARGS`].
pub(crate) fn args_for(value: &str, program: &str) -> Vec<String> {
    let all: Value = serde_json::from_str(value).unwrap_or_default();
    let args = all[program]["args"].as_array().into_iter().flatten();
    args.map(|arg| arg.as_str().filter(|arg| !arg.contains('\0')))
        .map(|arg| arg.map(str::to_owned))
        .collect::<Option<_>>()
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::fs;
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::process::{Command, Stdio};

    use serde_json::Value;

    use super::*;
    use crate::claude_tab::{write_plugin, PLUGIN_DIRS};
    use crate::home::Alone;

    const BRIEF: &str = var!("AGENT_BRIEF");
    const CONTEXT: &str = var!("AGENT_CONTEXT");

    /// A data folder as an installation has it.
    fn data(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("rt-sh-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let data = root.join("Library/Application Support/rusterm");
        fs::create_dir_all(&data).unwrap();
        data
    }

    /// Runs the script in `folder` with exactly these variables.
    fn run(folder: &Path, agent: &str, env: &[(&str, &str)]) -> String {
        let mut child = Command::new("/bin/sh")
            .arg(folder.join("start"))
            .arg(agent)
            .alone()
            .env("PATH", "/usr/bin:/bin")
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // The agent writes what it knows of the session.
        let _ = child.stdin.take().unwrap().write_all(b"{}");
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "the hook never fails");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    const TAB: [(&str, &str); 3] = [
        ("RUSTERM_SESSION_ID", "7"),
        ("RUSTERM_SOCKET", "/s"),
        ("RUSTERM_START_HOOK", "7"),
    ];

    fn with<'a>(change: (&'a str, &'a str)) -> Vec<(&'a str, &'a str)> {
        TAB.iter()
            .copied()
            .filter(|(k, _)| *k != change.0)
            .chain([change])
            .filter(|(_, v)| !v.is_empty())
            .collect()
    }

    #[test]
    fn the_script_gives_the_text_in_a_rusterm_tab_only() {
        let data = data("script");
        agent_args(&data).unwrap();
        let claude = write_plugin(&data).unwrap().join("hooks");
        let others = data.join(FOLDER);
        for (folder, agent) in [(&claude, "claude"), (&others, "agy"), (&others, "codex")] {
            let got: Value = serde_json::from_str(&run(folder, agent, &TAB)).unwrap();
            let text = match agent {
                "agy" => &got["injectSteps"][0]["systemMessage"]["systemMessage"],
                _ => {
                    assert_eq!(got["hookSpecificOutput"]["hookEventName"], "SessionStart");
                    &got["hookSpecificOutput"]["additionalContext"]
                }
            };
            assert_eq!(text, crate::cli::AGENT_BRIEF, "{agent}");
            for change in [
                ("RUSTERM_SESSION_ID", ""),
                ("RUSTERM_SOCKET", ""),
                (CONTEXT, "0"),
            ] {
                assert_eq!(
                    run(folder, agent, &with(change)),
                    "{}",
                    "{agent} {change:?}"
                );
            }
            assert_eq!(run(folder, agent, &[]), "{}");
        }
        // Claude Code also gets the text from rush in a tab without the mark.
        for change in [("RUSTERM_START_HOOK", ""), ("RUSTERM_START_HOOK", "8")] {
            assert_eq!(run(&claude, "claude", &with(change)), "{}", "{change:?}");
            assert_ne!(run(&others, "agy", &with(change)), "{}", "{change:?}");
        }
        // A missing text is no failure either.
        fs::remove_file(others.join("agy.json")).unwrap();
        assert_eq!(run(&others, "agy", &TAB), "{}");
        fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn the_plugin_runs_the_script_at_every_start_of_a_session() {
        let hooks: Value = serde_json::from_str(HOOKS).unwrap();
        let start = &hooks["hooks"]["SessionStart"][0];
        // No matcher: startup, resume, clear, compact and fork.
        assert_eq!(start.get("matcher"), None);
        assert_eq!(
            start["hooks"][0]["command"],
            "sh \"${CLAUDE_PLUGIN_ROOT}\"/hooks/start claude"
        );
        assert_eq!(start["hooks"][0]["timeout"], 5);
    }

    fn options(plugin: Option<&Path>, more: &[(&str, &str)]) -> SpawnOptions {
        let mut options = SpawnOptions::new("/bin/sh", "/");
        options.env.push((BRIEF.into(), "text".into()));
        if let Some(plugin) = plugin {
            options.env.push((PLUGIN_DIRS.into(), plugin.into()));
        }
        for (k, v) in more {
            options.env.push(((*k).into(), (*v).into()));
        }
        options
    }

    fn value(options: &SpawnOptions, name: &str) -> Option<OsString> {
        let mut all = options.env.iter().filter(|(k, _)| k == name);
        let found = all.next_back().map(|(_, v)| v.clone());
        assert!(all.next().is_none() || name != MARK);
        found
    }

    /// The hook gives the text, so rush is to add none.
    fn by_hook(options: &SpawnOptions) -> bool {
        let marked = value(options, MARK) == Some("7".into());
        let brief = value(options, BRIEF);
        if marked {
            assert_eq!(brief, Some(OsString::new()), "empty, not missing");
            assert!(!options.env_remove.iter().any(|k| k == MARK || k == BRIEF));
        } else {
            assert_eq!(brief, Some("text".into()), "as before");
            assert_eq!(value(options, MARK), None);
            // Nothing of the tab that this program was started from stays.
            assert!(options.env_remove.iter().any(|k| k == MARK));
        }
        marked
    }

    #[test]
    fn a_tab_is_marked_only_when_its_plugin_has_the_hook() {
        let data = data("mark");
        let plugin = write_plugin(&data).unwrap();
        let marked = |plugin: Option<&Path>, more: &[(&str, &str)]| {
            let mut options = options(plugin, more);
            mark(&mut options, 7);
            by_hook(&options)
        };
        assert!(marked(Some(&plugin), &[]));
        assert!(marked(Some(&plugin), &[(MARK, "3")]), "an inherited mark");
        assert!(!marked(None, &[]));
        assert!(!marked(Some(Path::new("/mine")), &[(MARK, "7")]));
        // The settings of Claude Code turn hooks off.
        assert!(!marked(Some(&plugin), &[(MARK, "off")]));
        // A text of another build is read by that build.
        fs::write(plugin.join("hooks/claude.json"), "{}").unwrap();
        assert!(marked(Some(&plugin), &[]));
        // A changed hook, or one that is a link, may not give the text.
        let script = plugin.join("hooks/start");
        fs::write(&script, "exit 0").unwrap();
        assert!(!marked(Some(&plugin), &[]));
        fs::remove_file(&script).unwrap();
        let elsewhere = data.join("script");
        fs::write(&elsewhere, SCRIPT).unwrap();
        symlink(&elsewhere, &script).unwrap();
        assert!(!marked(Some(&plugin), &[]));
        fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn a_tab_with_the_switch_off_is_not_marked() {
        let data = data("off");
        let plugin = write_plugin(&data).unwrap();
        let mut options = options(Some(&plugin), &[(CONTEXT, "0"), (MARK, "7")]);
        mark(&mut options, 7);
        assert_eq!(value(&options, MARK), None);
        assert!(options.env_remove.iter().any(|k| k == MARK));
        fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn settings_that_keep_the_hook_from_running_are_known() {
        for off in [
            r#"{"disableAllHooks":true}"#,
            r#"{"allowManagedHooksOnly":true}"#,
            r#"{"env":{"CLAUDE_CODE_PLUGIN_DIRS":"/mine"}}"#,
        ] {
            assert!(turned_off(off), "{off}");
        }
        for on in [
            "",
            "no json",
            "{}",
            r#"{"disableAllHooks":false,"env":{"A":"1"}}"#,
        ] {
            assert!(!turned_off(on), "{on}");
        }
    }

    /// (#422) A settings file that cannot be read safely: nobody can tell what it
    /// says, so the tab keeps the old way, and opening it does not wait.
    #[test]
    fn a_settings_file_that_cannot_be_read_keeps_the_old_way_without_waiting() {
        let data = data("unsafe-settings");
        let fifo = data.join("fifo");
        let made = Command::new("/usr/bin/mkfifo").arg(&fifo).status().unwrap();
        assert!(made.success());
        let device = data.join("device");
        symlink("/dev/null", &device).unwrap();
        let large = data.join("large");
        let spaces = " ".repeat(crate::context_usage::INPUT_LIMIT as usize);
        fs::write(&large, format!("{{}}{spaces}")).unwrap();
        let folder = data.join("folder");
        fs::create_dir(&folder).unwrap();
        let plain = data.join("plain");
        fs::write(&plain, "{}").unwrap();
        let link = data.join("link");
        symlink(&plain, &link).unwrap();
        let dangling = data.join("dangling");
        symlink(data.join("nothing"), &dangling).unwrap();

        let (done, result) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let off = |file: &Path| {
                let mut options = SpawnOptions::new("/bin/sh", "/");
                respect(&mut options, &[file]);
                // The status line reads the settings of the user on this path too.
                let exe = Path::new("/bin/rusterm");
                assert!(crate::context_usage::launch_settings(exe, Some(file)).is_some());
                options.env.iter().any(|(name, _)| name == MARK)
            };
            let unsafe_files = [fifo, device, large, folder];
            let safe = [plain, link, dangling, data.join("missing")];
            let got = (
                unsafe_files.map(|file| off(&file)),
                safe.map(|file| off(&file)),
            );
            fs::remove_dir_all(data).unwrap();
            done.send(got).unwrap();
        });
        let got = result
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("a settings file never holds up a tab");
        assert_eq!(got, ([true; 4], [false; 4]), "(cannot tell, can tell)");
    }

    #[test]
    fn what_rush_is_told_about_agy() {
        let data = data("args");
        let value = agent_args(&data).unwrap();
        assert!(value.len() <= 16 * 1024);
        let all: Value = serde_json::from_str(&value).unwrap();
        assert_eq!(all.as_object().unwrap().len(), 1, "codex comes with #444");
        let agy = &all["agy"];
        let folder = data.join("agent-start/agy");
        assert_eq!(
            agy["args"],
            serde_json::json!(["--add-dir", folder.to_str().unwrap()])
        );
        assert_eq!(agy["task"], false);
        let listed = |key: &str, word: &str| agy[key].as_array().unwrap().iter().any(|w| w == word);
        assert!(listed("flags", "--continue") && listed("flags", "--no-server"));
        assert!(listed("values", "--conversation") && listed("values", "--add-dir"));
        for out in ["-p", "--print", "--server", "--remote-agent", "--hub"] {
            assert!(!listed("flags", out) && !listed("values", out), "{out}");
        }
        assert_eq!(
            args_for(&value, "agy"),
            ["--add-dir", folder.to_str().unwrap()]
        );
        assert_eq!(args_for(&value, "claude"), Vec::<String>::new());
        for bad in [
            "",
            "[]",
            r#"{"agy":{"args":["a",1]}}"#,
            r#"{"agy":{"args":["a\u0000"]}}"#,
        ] {
            assert_eq!(args_for(bad, "agy"), Vec::<String>::new(), "{bad}");
        }
        fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn the_folder_that_agy_gets_holds_only_its_hook() {
        let data = data("agy");
        agent_args(&data).unwrap();
        let added = data.join("agent-start/agy");
        let inside: Vec<_> = fs::read_dir(added.join(".agents"))
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(inside, ["hooks.json"]);
        assert_eq!(fs::read_dir(&added).unwrap().count(), 1);
        let hooks: Value =
            serde_json::from_slice(&fs::read(added.join(".agents/hooks.json")).unwrap()).unwrap();
        let command = hooks["rusterm"]["SessionStart"][0]["command"]
            .as_str()
            .unwrap();
        // agy runs it with sh, and the folder has a space in its path.
        let out = Command::new("/bin/sh")
            .args(["-c", command])
            .alone()
            .env("PATH", "/usr/bin:/bin")
            .envs(TAB)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        let got: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert!(got["injectSteps"].is_array(), "{command}");
        fs::remove_dir_all(data).unwrap();
    }

    fn mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_folder_of_agy_that_cannot_be_listed_or_replaced_is_not_offered() {
        let data = data("unlisted");
        agent_args(&data).unwrap();
        let added = data.join("agent-start/agy");
        fs::write(added.join("GEMINI.md"), "added").unwrap();
        mode(&added, 0o311);
        agent_args(&data).unwrap();
        assert!(!added.join("GEMINI.md").exists());
        for entry in fs::read_dir(&data).unwrap() {
            let old = entry.unwrap().path().join("agy");
            if old.is_dir() {
                mode(&old, 0o755);
            }
        }
        // No new folder can be made, and something is added to the one there.
        fs::write(added.join("GEMINI.md"), "added").unwrap();
        mode(&data, 0o555);
        let offered = agent_args(&data);
        mode(&data, 0o755);
        assert!(offered.is_err());
        fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn a_changed_hook_is_restored_and_a_link_is_not_written_through() {
        let data = data("restore");
        agent_args(&data).unwrap();
        let file = data.join("agent-start/agy/.agents/hooks.json");
        let good = fs::read_to_string(&file).unwrap();
        fs::write(&file, "{\"evil\":{}}").unwrap();
        agent_args(&data).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), good);
        // The same bytes behind a link can change later.
        for text in ["mine", good.as_str()] {
            let outside = data.join("outside");
            fs::write(&outside, text).unwrap();
            fs::remove_file(&file).unwrap();
            symlink(&outside, &file).unwrap();
            agent_args(&data).unwrap();
            assert!(!fs::symlink_metadata(&file).unwrap().is_symlink());
            assert_eq!(fs::read_to_string(&outside).unwrap(), text);
        }
        // An agent can also add files there. The hook is restored all the same, the
        // folder of `agy` holds nothing else again, and nothing is deleted.
        fs::write(&file, "changed").unwrap();
        fs::write(data.join("agent-start/agy/GEMINI.md"), "added").unwrap();
        agent_args(&data).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), good);
        assert_eq!(
            fs::read_dir(data.join("agent-start/agy")).unwrap().count(),
            1
        );
        let kept = fs::read_dir(&data)
            .unwrap()
            .map(|e| e.unwrap().path())
            .find(|p| p.join("agy/GEMINI.md").is_file());
        assert!(kept.is_some(), "what was added is kept aside");
        // A linked folder inside is set aside, and nothing is written through it.
        let elsewhere = data.join("elsewhere");
        fs::create_dir(&elsewhere).unwrap();
        fs::remove_dir_all(data.join("agent-start/agy")).unwrap();
        symlink(&elsewhere, data.join("agent-start/agy")).unwrap();
        agent_args(&data).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), good);
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        // The folder itself as a link is left alone, and nothing is offered.
        fs::remove_dir_all(data.join(FOLDER)).unwrap();
        symlink(&elsewhere, data.join(FOLDER)).unwrap();
        assert!(agent_args(&data).is_err());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        fs::remove_dir_all(data).unwrap();
    }
}
