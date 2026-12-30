//! What a tab gets for Claude Code: the plugin with the Rusterm skills and the
//! startup text. One switch controls both (`docs/new-work.md`).

use std::ffi::{CString, OsStr, OsString};
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::names::{app, cli, var, CLI, CLI_PREVIEW};
use crate::start_hook;
use crate::terminal::SpawnOptions;

/// The words of the card in App settings, as the owner approved them.
pub(crate) const TITLE: &str = concat!(app!(), " Skills and Startup Text");
pub(crate) const TEXT: &str = concat!(
    "Gives Claude Code the ",
    app!(),
    " skill /",
    cli!(),
    ":new-wt and a short text about ",
    app!(),
    " tabs. Applies to tabs you open afterwards. Open tabs and running sessions keep what they \
     have."
);

/// The folders of more plugins that Claude Code loads (2.1.280 or later).
pub(crate) const PLUGIN_DIRS: &str = "CLAUDE_CODE_PLUGIN_DIRS";
/// The plugin, below the data folder of this installation.
const FOLDER: &str = "claude-plugin";

/// The files of the plugin, as this build carries them.
fn plugin_files() -> [(&'static str, String); 6] {
    [
        (
            ".claude-plugin/plugin.json",
            include_str!("../plugin/.claude-plugin/plugin.json").to_owned(),
        ),
        ("hooks/ask", include_str!("../plugin/hooks/ask").to_owned()),
        ("hooks/claude.json", start_hook::output("claude")),
        ("hooks/hooks.json", start_hook::HOOKS.to_owned()),
        ("hooks/start", start_hook::SCRIPT.to_owned()),
        (
            "skills/new-wt/SKILL.md",
            include_str!("../plugin/skills/new-wt/SKILL.md").to_owned(),
        ),
    ]
}

/// A file that is there itself, not through a link.
fn holds(file: &Path, text: &str) -> bool {
    fs::symlink_metadata(file).is_ok_and(|meta| meta.is_file())
        && fs::read(file).is_ok_and(|old| old == text.as_bytes())
}

/// Whether `dir` is a plugin folder of Rusterm whose hook gives the start text.
/// The text itself may be of another build.
pub(crate) fn hook_in(dir: &Path) -> bool {
    let hooks = dir.join("hooks");
    is_ours(dir)
        && fs::symlink_metadata(&hooks).is_ok_and(|meta| meta.is_dir())
        && holds(&hooks.join("hooks.json"), start_hook::HOOKS)
        && holds(&hooks.join("start"), start_hook::SCRIPT)
        && hooks.join("claude.json").is_file()
}

/// The plugin folder below `data`, when it may be given to Claude Code: what it
/// runs or loads from there is what this build writes.
pub(crate) fn plugin_in(data: &Path) -> Option<PathBuf> {
    let folder = data.join(FOLDER);
    intact(&folder, &plugin_files()).then_some(folder)
}

/// Whether `folder` is a folder itself, holds every file as given, and nothing
/// else that could make Claude Code run or load something.
fn intact(folder: &Path, files: &[(&str, String)]) -> bool {
    fs::symlink_metadata(folder).is_ok_and(|meta| meta.is_dir())
        && strangers(folder, files)
            .iter()
            .all(|path| is_note(folder, path))
        && files
            .iter()
            .all(|(file, text)| holds(&folder.join(file), text))
}

/// A file itself that nobody can run.
fn is_data(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 == 0)
}

/// What Finder leaves in a folder that somebody opened. It never counts.
fn is_finder(path: &Path) -> bool {
    path.file_name() == Some(OsStr::new(".DS_Store")) && is_data(path)
}

/// A text file of the user beside the plugin, directly in the folder. Claude Code
/// neither runs nor reads it.
fn is_note(folder: &Path, path: &Path) -> bool {
    path.extension() == Some(OsStr::new("txt")) && path.parent() == Some(folder) && is_data(path)
}

/// Writes the plugin of this build below `data` and returns its folder.
pub(crate) fn write_plugin(data: &Path) -> io::Result<PathBuf> {
    write_folder(data, FOLDER, is_note, &plugin_files())
}

/// Writes these files as the folder `name` below `data`. The folder is replaced
/// in one step, so a session that loaded it always finds a whole one. Nothing is
/// written through a link.
///
/// A folder with something in it that Rusterm did not write is replaced all the
/// same, and kept under another name. Only when `may_stay` says so for all of it,
/// and every file is as written, it is left as it is.
pub(crate) fn write_folder(
    data: &Path,
    name: &str,
    may_stay: fn(&Path, &Path) -> bool,
    files: &[(&str, String)],
) -> io::Result<PathBuf> {
    write_folder_inner(data, name, may_stay, files, false)
}

/// Same as [`write_folder`], except that when any managed file differs (even
/// with no unexpected filenames), the previous folder is kept aside under
/// `.<name>-kept-<id>` rather than deleted.
pub(crate) fn write_folder_keeping_changed(
    data: &Path,
    name: &str,
    may_stay: fn(&Path, &Path) -> bool,
    files: &[(&str, String)],
) -> io::Result<PathBuf> {
    write_folder_inner(data, name, may_stay, files, true)
}

fn write_folder_inner(
    data: &Path,
    name: &str,
    may_stay: fn(&Path, &Path) -> bool,
    files: &[(&str, String)],
    keep_changed: bool,
) -> io::Result<PathBuf> {
    let folder = data.join(name);
    let there = match fs::symlink_metadata(&folder) {
        Ok(meta) if !meta.is_dir() => {
            return Err(io::Error::other(format!(
                "{} is not a folder",
                folder.display()
            )));
        }
        Ok(_) => true,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err),
    };
    let strange = if there {
        strangers(&folder, files)
    } else {
        Vec::new()
    };
    let added = !strange.is_empty();
    let written = || {
        files
            .iter()
            .all(|(file, text)| holds(&folder.join(file), text))
    };
    if strange.iter().all(|path| may_stay(&folder, path)) && written() {
        return Ok(folder);
    }
    fs::create_dir_all(data)?;
    let fresh = data.join(format!(".{name}-{}", crate::tab_id::new()));
    let made = files.iter().try_for_each(|(file, text)| {
        let file = fresh.join(file);
        fs::create_dir_all(file.parent().unwrap_or(&fresh))?;
        fs::write(file, text)
    });
    let placed = made.and_then(|()| {
        if there {
            swap(&fresh, &folder)
        } else {
            fs::rename(&fresh, &folder)
        }
    });
    // Holds the old folder now, or a new one that was not placed.
    if (added || (keep_changed && there)) && placed.is_ok() {
        let kept = data.join(format!(".{name}-kept-{}", crate::tab_id::new()));
        eprintln!(
            "{CLI}: {} held files that are not of {CLI}. They are kept in {}.",
            folder.display(),
            kept.display()
        );
        fs::rename(&fresh, kept)?;
    } else {
        remove_ours(&fresh, files);
    }
    // Another tab that opened at the same time may have written it.
    match placed {
        Err(err) if added || !written() => Err(err),
        _ => Ok(folder),
    }
}

/// What stands in `folder` that Rusterm did not write. A folder that cannot be
/// listed counts too, because nobody knows what it holds.
fn strangers(folder: &Path, files: &[(&str, String)]) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let mut open = vec![folder.to_path_buf()];
    while let Some(dir) = open.pop() {
        let Ok(entries) = fs::read_dir(&dir).and_then(Iterator::collect::<io::Result<Vec<_>>>)
        else {
            found.push(dir);
            continue;
        };
        for entry in entries {
            let path = entry.path();
            let name = path.strip_prefix(folder).unwrap_or(&path);
            let is_dir = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir());
            let ours = files.iter().any(|(file, _)| match is_dir {
                true => Path::new(file).starts_with(name),
                false => Path::new(file) == name,
            });
            if !ours && !is_finder(&path) {
                found.push(path);
            } else if ours && is_dir {
                open.push(path);
            }
        }
    }
    found
}

fn swap(one: &Path, other: &Path) -> io::Result<()> {
    let path = |p: &Path| CString::new(p.as_os_str().as_bytes()).map_err(io::Error::other);
    let (one, other) = (path(one)?, path(other)?);
    // SAFETY: two NUL-terminated paths that live through the call.
    match unsafe { libc::renamex_np(one.as_ptr(), other.as_ptr(), libc::RENAME_SWAP) } {
        0 => Ok(()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Removes the files that Rusterm writes, and the folders that are then empty.
fn remove_ours(folder: &Path, files: &[(&str, String)]) {
    for (name, _) in files {
        let file = folder.join(name);
        let _ = fs::remove_file(&file);
        for dir in file.ancestors().skip(1) {
            if !dir.starts_with(folder) {
                break;
            }
            let finder = dir.join(".DS_Store");
            if is_finder(&finder) {
                let _ = fs::remove_file(finder);
            }
            if fs::remove_dir(dir).is_err() {
                break;
            }
        }
    }
}

/// Whether `dir` is the plugin folder of some installation of Rusterm.
fn is_ours(dir: &Path) -> bool {
    let data = dir.parent();
    dir.file_name() == Some(OsStr::new(FOLDER))
        && data
            .and_then(Path::file_name)
            .and_then(OsStr::to_str)
            .is_some_and(|name| name == CLI || name == CLI_PREVIEW)
        && data
            .and_then(Path::parent)
            .is_some_and(|parent| parent.ends_with("Library/Application Support"))
}

/// Set beside [`var!`]`("AGENT_CONTEXT")`, so that a Rusterm which was started
/// from such a tab knows that it did not come from the user.
const PLAIN: &str = var!("PLAIN_TAB");

/// Sets what a new tab gets. `plugin` is the folder that was written, `on` the
/// switch, `inherited` the environment of this process.
pub(crate) fn apply(
    options: &mut SpawnOptions,
    plugin: Option<&Path>,
    on: bool,
    inherited: impl Fn(&str) -> Option<OsString>,
) {
    let mut remove = |name: &str| options.env_remove.push(name.into());
    let mut dirs: Vec<PathBuf> = inherited(PLUGIN_DIRS)
        .map(|value| {
            std::env::split_paths(&value)
                .filter(|dir| !dir.as_os_str().is_empty() && !is_ours(dir))
                .collect()
        })
        .unwrap_or_default();
    dirs.extend(plugin.filter(|_| on).map(Path::to_path_buf));
    match std::env::join_paths(&dirs) {
        Ok(value) if !dirs.is_empty() => options.env.push((PLUGIN_DIRS.into(), value)),
        _ => {
            remove(PLUGIN_DIRS);
            // A daemon from before `env_remove` ignores it, and a tab
            // would inherit what the daemon has.
            options.env.push((PLUGIN_DIRS.into(), OsString::new()));
        }
    }
    if !on {
        remove(var!("AGENT_BRIEF"));
        for name in [var!("AGENT_CONTEXT"), PLAIN] {
            let value = if name == PLAIN { "1" } else { "0" };
            options.env.push((name.into(), value.into()));
        }
    } else if inherited(PLAIN).is_some() {
        remove(PLAIN);
        remove(var!("AGENT_CONTEXT"));
    }
}

/// The settings that Rush gives a Claude launch as `--settings`
/// (`docs/context-usage.md`, 2.2).
const SETTINGS: &str = var!("CLAUDE_SETTINGS");

/// Connects the status line of Claude Code in a new tab, or keeps what this
/// process inherited away from it.
pub(crate) fn connect(options: &mut SpawnOptions, settings: Option<String>, on: bool) {
    match settings.filter(|_| on) {
        Some(settings) => options.env.push((SETTINGS.into(), settings.into())),
        None => options.env_remove.push(SETTINGS.into()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::os::unix::fs::symlink;
    use std::process::Command;

    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rt-ct-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn files(dir: &Path) -> Vec<String> {
        let mut all = Vec::new();
        let mut open = vec![dir.to_path_buf()];
        while let Some(next) = open.pop() {
            for entry in fs::read_dir(next).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    open.push(path);
                } else {
                    all.push(path.strip_prefix(dir).unwrap().display().to_string());
                }
            }
        }
        all.sort();
        all
    }

    /// What a stand-in `claude` in a tab with these options sees.
    fn seen(
        on: bool,
        plugin: Option<&Path>,
        inherited: &[(&str, &str)],
    ) -> HashMap<String, String> {
        launched(on, plugin, inherited, true)
    }

    /// The same for a daemon from before `env_remove`, which ignores it and
    /// adds the startup text of its own.
    fn seen_by_an_old_daemon(
        on: bool,
        plugin: Option<&Path>,
        inherited: &[(&str, &str)],
    ) -> HashMap<String, String> {
        launched(on, plugin, inherited, false)
    }

    fn launched(
        on: bool,
        plugin: Option<&Path>,
        inherited: &[(&str, &str)],
        knows_env_remove: bool,
    ) -> HashMap<String, String> {
        let inherited: HashMap<String, String> = inherited
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let mut options = SpawnOptions::new("/bin/sh", "/");
        apply(&mut options, plugin, on, |name| {
            inherited.get(name).map(Into::into)
        });
        // As a terminal does it: what is inherited, without `env_remove`, with `env`.
        let mut command = Command::new("/usr/bin/env");
        command.env_clear().envs(&inherited);
        if knows_env_remove {
            for name in &options.env_remove {
                command.env_remove(name);
            }
        }
        command.envs(options.env.iter().map(|(k, v)| (k, v)));
        if !knows_env_remove
            && !options
                .env
                .iter()
                .any(|(k, v)| k == var!("AGENT_CONTEXT") && v == "0")
        {
            command.env(var!("AGENT_BRIEF"), "text");
        }
        let out = command.output().unwrap();
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| line.split_once('='))
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
            .collect()
    }

    #[test]
    fn settings_argument_on_off() {
        let set = |on, settings: Option<&str>| {
            let mut options = SpawnOptions::new("/bin/sh", "/");
            connect(&mut options, settings.map(str::to_owned), on);
            (options.env, options.env_remove)
        };
        let name = || OsString::from("RUSTERM_CLAUDE_SETTINGS");
        assert_eq!(
            set(true, Some("{}")),
            (vec![(name(), "{}".into())], Vec::new())
        );
        // Nothing of the tab that this app was started from stays.
        assert_eq!(set(false, Some("{}")), (Vec::new(), vec![name()]));
        assert_eq!(set(true, None), (Vec::new(), vec![name()]));
    }

    const PREVIEW: &str = "/Users/a/Library/Application Support/rusterm-preview/claude-plugin";
    const RELEASE: &str = "/Users/a/Library/Application Support/rusterm/claude-plugin";

    #[test]
    fn the_plugin_is_written_whole_and_again_after_an_update() {
        let data = temp("write");
        let folder = write_plugin(&data).unwrap();
        assert_eq!(folder, data.join("claude-plugin"));
        let expected = [
            ".claude-plugin/plugin.json",
            "hooks/ask",
            "hooks/claude.json",
            "hooks/hooks.json",
            "hooks/start",
            "skills/new-wt/SKILL.md",
        ];
        assert_eq!(files(&folder), expected);
        let manifest = folder.join(expected[0]);
        assert_eq!(
            fs::read_to_string(&manifest).unwrap(),
            include_str!("../plugin/.claude-plugin/plugin.json")
        );
        // An older version.
        fs::write(&manifest, "old").unwrap();
        write_plugin(&data).unwrap();
        assert_ne!(fs::read_to_string(&manifest).unwrap(), "old");
        assert_eq!(files(&data).len(), 6, "no temporary folder stays");
        fs::remove_dir_all(data).unwrap();
    }

    /// (#422) A note keeps the folder as it is only while nothing of ours has to
    /// change. An update must not stop at it.
    #[test]
    fn a_note_stays_until_an_update_and_is_then_kept_aside() {
        let data = temp("foreign");
        let folder = write_plugin(&data).unwrap();
        fs::write(folder.join("notes.txt"), "mine").unwrap();
        assert_eq!(write_plugin(&data).unwrap(), folder);
        assert!(folder.join("notes.txt").is_file());
        assert_eq!(aside(&data), 0);
        for file in [".claude-plugin/plugin.json", "skills/new-wt/SKILL.md"] {
            fs::write(folder.join(file), "old").unwrap();
            fs::write(folder.join("notes.txt"), file).unwrap();
            write_plugin(&data).unwrap();
            assert_eq!(plugin_in(&data), Some(folder.clone()), "{file}");
            assert!(!folder.join("notes.txt").exists(), "{file}");
        }
        let mut kept: Vec<_> = fs::read_dir(&data)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|path| *path != folder)
            .filter_map(|path| fs::read_to_string(path.join("notes.txt")).ok())
            .collect();
        kept.sort();
        assert_eq!(
            kept,
            [".claude-plugin/plugin.json", "skills/new-wt/SKILL.md"],
            "each note is kept as it was"
        );
        fs::remove_dir_all(data).unwrap();
    }

    /// (#422) Finder leaves this in a folder that somebody opened.
    #[test]
    fn what_finder_leaves_stops_nothing_and_leaves_nothing_behind() {
        let data = temp("finder");
        let folder = write_plugin(&data).unwrap();
        fs::write(folder.join(".DS_Store"), "finder").unwrap();
        put(folder.join("skills/.DS_Store"), "finder");
        assert_eq!(write_plugin(&data).unwrap(), folder);
        assert_eq!(plugin_in(&data), Some(folder.clone()));
        fs::write(folder.join(".claude-plugin/plugin.json"), "old").unwrap();
        write_plugin(&data).unwrap();
        assert_eq!(plugin_in(&data), Some(folder.clone()));
        let names: Vec<_> = fs::read_dir(&data)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["claude-plugin"]);
        fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn off_also_works_with_a_daemon_that_does_not_know_env_remove() {
        let inherited = [(PLUGIN_DIRS, RELEASE)];
        let got = seen_by_an_old_daemon(false, None, &inherited);
        assert_eq!(got.get(PLUGIN_DIRS).map_or("", String::as_str), "");
        // The text is there, but rush does not add it.
        assert_eq!(got[var!("AGENT_CONTEXT")], "0");
        let on = seen_by_an_old_daemon(true, None, &[]);
        assert_eq!(on[var!("AGENT_BRIEF")], "text");
        assert!(!on.contains_key(var!("AGENT_CONTEXT")));
    }

    #[test]
    fn the_daemon_is_told_what_not_to_inherit() {
        let mut options = SpawnOptions::new("/bin/sh", "/");
        apply(&mut options, None, false, |_| None);
        let wire = crate::daemon::WireSpawnOptions::from(&options);
        let sent = serde_json::to_string(&wire).unwrap();
        let back: crate::daemon::WireSpawnOptions = serde_json::from_str(&sent).unwrap();
        assert_eq!(back.into_spawn_options().env_remove, options.env_remove);
    }

    fn mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    }

    /// The folders that were set aside below `data`.
    fn aside(data: &Path) -> usize {
        fs::read_dir(data)
            .unwrap()
            .filter(|e| {
                let name = e.as_ref().unwrap().file_name();
                name.to_string_lossy().contains("-kept-")
            })
            .count()
    }

    fn put(file: PathBuf, text: &str) {
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(file, text).unwrap();
    }

    /// (#422) Claude Code gets the folder only when what it runs or loads from
    /// there is what this build writes.
    #[test]
    fn a_folder_that_is_not_as_written_is_not_given() {
        let data = temp("given");
        let folder = write_plugin(&data).unwrap();
        assert_eq!(plugin_in(&data), Some(folder.clone()));
        // A note can make nothing run.
        put(folder.join("notes.txt"), "mine");
        assert_eq!(plugin_in(&data), Some(folder.clone()));
        fs::remove_file(folder.join("notes.txt")).unwrap();
        for file in [
            ".claude-plugin/plugin.json",
            "hooks/hooks.json",
            "hooks/start",
            "hooks/claude.json",
            "skills/new-wt/SKILL.md",
            "hooks/more",
            "commands/x.md",
            "agents/x.md",
            "bin/git",
            ".mcp.json",
            ".lsp.json",
            "settings.json",
            "SKILL.md",
        ] {
            fs::remove_dir_all(&folder).unwrap();
            write_plugin(&data).unwrap();
            put(folder.join(file), "changed");
            assert_eq!(plugin_in(&data), None, "{file}");
        }
        // The right bytes behind a link can change later.
        fs::remove_dir_all(&folder).unwrap();
        write_plugin(&data).unwrap();
        let outside = temp("given-outside");
        fs::rename(folder.join("hooks"), outside.join("hooks")).unwrap();
        symlink(outside.join("hooks"), folder.join("hooks")).unwrap();
        assert_eq!(plugin_in(&data), None);
        fs::remove_dir_all(data).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn a_folder_with_something_that_can_run_is_set_aside_and_made_again() {
        for (name, file) in [
            ("hook", "hooks/more"),
            ("command", "commands/x.md"),
            ("mcp", ".mcp.json"),
            // A note, and a hook that was changed.
            ("note", "notes.txt"),
        ] {
            let data = temp(name);
            let folder = write_plugin(&data).unwrap();
            fs::write(folder.join("hooks/start"), "changed").unwrap();
            put(folder.join(file), "added");
            write_plugin(&data).unwrap();
            assert_eq!(plugin_in(&data), Some(folder.clone()), "{file}");
            assert!(!folder.join(file).exists(), "{file}");
            assert_eq!(aside(&data), 1, "nothing is deleted: {file}");
            fs::remove_dir_all(data).unwrap();
        }
        // A linked folder of hooks is not written through.
        let data = temp("linked-hooks");
        let outside = temp("linked-hooks-outside");
        let folder = write_plugin(&data).unwrap();
        fs::remove_dir_all(folder.join("hooks")).unwrap();
        symlink(&outside, folder.join("hooks")).unwrap();
        write_plugin(&data).unwrap();
        assert_eq!(plugin_in(&data), Some(folder));
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 0);
        fs::remove_dir_all(data).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[test]
    fn a_folder_that_cannot_be_listed_is_made_again() {
        let data = temp("unlisted");
        let folder = write_plugin(&data).unwrap();
        fs::write(folder.join("hooks/more"), "added").unwrap();
        // It can be entered and written, not listed.
        mode(&folder.join("hooks"), 0o311);
        assert_eq!(plugin_in(&data), None);
        write_plugin(&data).unwrap();
        assert!(!folder.join("hooks/more").exists());
        assert_eq!(plugin_in(&data), Some(folder));
        for entry in fs::read_dir(&data).unwrap() {
            let hooks = entry.unwrap().path().join("hooks");
            mode(&hooks, 0o755);
        }
        fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn a_folder_that_cannot_be_made_again_is_not_given() {
        let data = temp("stuck");
        let folder = write_plugin(&data).unwrap();
        put(folder.join("commands/x.md"), "added");
        // Every file of ours is right, and no new folder can be made beside it.
        mode(&data, 0o555);
        let written = write_plugin(&data);
        let given = plugin_in(&data);
        mode(&data, 0o755);
        assert!(written.is_err());
        assert_eq!(given, None);
        fs::remove_dir_all(data).unwrap();
    }

    #[test]
    fn a_symlink_in_its_place_is_refused() {
        let data = temp("link");
        let elsewhere = temp("elsewhere");
        symlink(&elsewhere, data.join("claude-plugin")).unwrap();
        assert!(write_plugin(&data).is_err());
        assert_eq!(fs::read_dir(&elsewhere).unwrap().count(), 0);
        fs::remove_dir_all(data).unwrap();
        fs::remove_dir_all(elsewhere).unwrap();
    }

    #[test]
    fn on_adds_this_plugin_and_keeps_the_folders_of_the_user() {
        let own = Path::new(RELEASE);
        assert_eq!(seen(true, Some(own), &[])[PLUGIN_DIRS], RELEASE);
        let inherited = format!("/mine:{PREVIEW}:~/more");
        let got = seen(true, Some(own), &[(PLUGIN_DIRS, &inherited)]);
        assert_eq!(got[PLUGIN_DIRS], format!("/mine:~/more:{RELEASE}"));
        // Only the two folders of the app are ours, not any other name that
        // starts the same.
        let other = "/Users/a/Library/Application Support/rusterm-other/claude-plugin";
        let got = seen(true, Some(own), &[(PLUGIN_DIRS, other)]);
        assert_eq!(got[PLUGIN_DIRS], format!("{other}:{RELEASE}"));
    }

    #[test]
    fn off_is_a_plain_terminal_also_from_inside_a_rusterm_tab() {
        let inherited = [(PLUGIN_DIRS, RELEASE), (var!("AGENT_BRIEF"), "text")];
        let got = seen(false, Some(Path::new(RELEASE)), &inherited);
        assert_eq!(got.get(PLUGIN_DIRS).map_or("", String::as_str), "");
        assert!(!got.contains_key(var!("AGENT_BRIEF")));
        assert_eq!(got[var!("AGENT_CONTEXT")], "0");

        let both = format!("{RELEASE}:/mine");
        let got = seen(false, None, &[(PLUGIN_DIRS, &both)]);
        assert_eq!(got[PLUGIN_DIRS], "/mine");
    }

    #[test]
    fn on_again_drops_what_an_off_tab_left_but_not_what_the_user_set() {
        let mut options = SpawnOptions::new("/bin/sh", "/");
        apply(&mut options, None, false, |_| None);
        let off: Vec<(String, String)> = options
            .env
            .iter()
            .map(|(k, v)| {
                (
                    k.to_str().unwrap().to_owned(),
                    v.to_str().unwrap().to_owned(),
                )
            })
            .collect();
        let off: Vec<(&str, &str)> = off.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
        assert!(!seen(true, None, &off).contains_key(var!("AGENT_CONTEXT")));
        let got = seen(true, None, &[(var!("AGENT_CONTEXT"), "0")]);
        assert_eq!(got[var!("AGENT_CONTEXT")], "0", "the user's own setting");
    }
}
