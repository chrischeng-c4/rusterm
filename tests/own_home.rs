//! No test uses the home folder of the user (#346, #183). The rules are in
//! docs/test-homes.md.

#[path = "support/home.rs"]
mod home;

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use home::Alone;
use rusterm::terminal::{SpawnOptions, Terminal};

/// Set for a test that another one starts with a made-up user home.
const INSIDE: &str = "RUSTERM_TEST_INSIDE";

/// Runs the test `name` of this file in a program of its own, whose user has
/// the home `user`. Its own environment is what a developer's shell gives it.
fn with_the_user(name: &str, user: &Path) {
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--ignored", "--nocapture"])
        .env_remove("RUSTERM_TEST_HOME")
        .env_remove("HISTFILE")
        .env("HOME", user)
        .env("CLAUDE_CONFIG_DIR", user.join(".claude"))
        .env("ZDOTDIR", user)
        .env(home::USER, user)
        .env(INSIDE, "1")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    let wrong = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{said}{wrong}");
    assert!(said.contains("1 passed"), "{said}");
}

/// A made-up home of a user, with a line in the history of each shell.
struct User(PathBuf);

const HISTORY: [&str; 4] = [".bash_history", ".sh_history", ".zsh_history", ".history"];
const LINE: &str = "a line of the user\n";

impl User {
    fn new(label: &str) -> Self {
        let name = format!("rusterm-user-{label}-{}", std::process::id());
        let home = std::env::temp_dir().join(name);
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        for file in HISTORY {
            std::fs::write(home.join(file), LINE).unwrap();
        }
        Self(home.canonicalize().unwrap())
    }

    /// Nothing was added, changed or taken away.
    #[track_caller]
    fn is_untouched(&self) {
        let names: BTreeSet<_> = std::fs::read_dir(&self.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(names, HISTORY.map(String::from).into());
        for file in HISTORY {
            let text = std::fs::read_to_string(self.0.join(file)).unwrap();
            assert_eq!(text, LINE, "{file}");
        }
    }
}

impl Drop for User {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Types two commands into an interactive shell and ends it.
fn use_a_shell(program: &str, options: SpawnOptions) {
    let deadline = Instant::now() + Duration::from_secs(30);
    let shell = Terminal::spawn(options, || {}).expect(program);
    let wait = |what: &str, done: &dyn Fn() -> bool| {
        while !done() {
            assert!(
                Instant::now() < deadline,
                "{program}, no {what}:\n{}",
                shell.tail_lines(20).join("\n")
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    // tcsh drops what comes before its prompt.
    wait("prompt", &|| {
        shell.tail_lines(20).iter().any(|line| !line.is_empty())
    });
    shell.write(b"echo typed-42\r").unwrap();
    wait("answer", &|| {
        shell.tail_lines(20).iter().any(|line| line == "typed-42")
    });
    shell.write(b"exit\r").unwrap();
    wait("end", &|| shell.exit_status().is_some());
}

/// What a tab says its home is. It is no interactive shell, so it saves
/// nothing wherever it looks.
fn home_of_a_tab(options: SpawnOptions) -> String {
    let tab = Terminal::spawn(options.args(["-c", "echo \"[$HOME]\""]), || {}).unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    while tab.exit_status().is_none() {
        assert!(Instant::now() < deadline, "the tab does not end");
        std::thread::sleep(Duration::from_millis(10));
    }
    // A long path goes on in the next row.
    let text = tab.tail_lines(20).concat();
    let home = text
        .split_once('[')
        .and_then(|(_, rest)| rest.split_once(']'));
    home.unwrap_or_else(|| panic!("no answer: {text:?}"))
        .0
        .into()
}

#[test]
#[ignore = "run by the test below with a made-up home of a user"]
fn shells_end() {
    if std::env::var_os(INSIDE).is_none() {
        return;
    }
    let user = home::of_the_user();
    let inherits = |program: &str| SpawnOptions::new(program, "/");
    let alone = |program: &str| {
        let mut options = SpawnOptions::new(program, "/").env("PATH", "/usr/bin:/bin");
        options.alone();
        options
    };
    // First what cannot do harm: a shell without a `HOME` would find the one
    // of the person who runs this, not the made-up one.
    let homes = [inherits("/bin/sh"), alone("/bin/sh")].map(home_of_a_tab);
    for home in &homes {
        assert!(
            Path::new(home).is_absolute() && Path::new(home) != user,
            "the homes of two tabs: {homes:?}"
        );
    }
    for (program, args) in [
        ("/bin/bash", &["--norc", "--noprofile", "-i"][..]),
        ("/bin/sh", &["-i"]),
        ("/bin/zsh", &["-i"]),
        ("/bin/ksh", &["-i"]),
        ("/bin/tcsh", &["-i"]),
    ] {
        use_a_shell(program, inherits(program).args(args));
        use_a_shell(program, alone(program).args(args));
    }
}

#[test]
fn a_shell_that_ends_leaves_no_line_in_the_home_of_the_user() {
    let user = User::new("shells");
    with_the_user("shells_end", &user.0);
    user.is_untouched();
}

#[test]
fn the_home_of_the_tests_is_a_temporary_folder() {
    let home = home::home();
    assert_ne!(home, home::of_the_user());
    assert!(home.is_dir());
    let temporary = std::env::temp_dir().canonicalize().unwrap();
    assert!(home.starts_with(temporary), "{}", home.display());
    for name in ["CLAUDE_CONFIG_DIR", "ZDOTDIR"] {
        assert_eq!(std::env::var_os(name), None, "{name}");
    }
}

#[test]
fn a_program_that_is_alone_gets_the_home_and_nothing_else() {
    let env = |command: &mut Command| {
        let out = command.output().unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        text.lines().map(str::to_owned).collect::<BTreeSet<_>>()
    };
    let home = home::home();
    let ours = format!("HOME={}", home.display());
    // SAFETY: the call takes nothing and cannot fail.
    let user = unsafe { libc::getuid() };
    let encoding = format!("__CF_USER_TEXT_ENCODING=0x{user:X}:0x0:0x0");
    let marker = format!("RUSTERM_TEST_HOME={}", home.display());
    assert_eq!(
        env(Command::new("/usr/bin/env").env("GONE", "1").alone()),
        BTreeSet::from([ours, marker, "HISTFILE=/dev/null".to_owned(), encoding])
    );
    // The test has the last word.
    assert!(env(Command::new("/usr/bin/env").alone().env("HOME", "/mine")).contains("HOME=/mine"));
    let mut tab = SpawnOptions::new("/bin/sh", "/").env("HOME", "/mine");
    tab.alone();
    assert_eq!(home_of_a_tab(tab), "/mine");
}

#[test]
#[ignore = "run by the test below"]
fn the_home_is_the_given_one() {
    let given = std::env::var_os("RUSTERM_TEST_GIVEN").map(PathBuf::from);
    let home = std::env::var_os("HOME").map(PathBuf::from);
    assert_eq!(home, given);
}

/// Some tests run themselves again with a home of their own, or without one.
#[test]
fn a_test_program_started_by_a_test_keeps_the_home_it_is_given() {
    let run = |command: &mut Command| {
        let out = command
            .args(["--exact", "the_home_is_the_given_one", "--ignored"])
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&out.stdout).into_owned();
        assert!(out.status.success() && said.contains("1 passed"), "{said}");
    };
    let this = std::env::current_exe().unwrap();
    let given = home::home().join("given");
    std::fs::create_dir_all(&given).unwrap();
    run(Command::new(&this)
        .env("HOME", &given)
        .env("RUSTERM_TEST_GIVEN", &given));
    run(Command::new(&this)
        .alone()
        .env("HOME", &given)
        .env("RUSTERM_TEST_GIVEN", &given));
    run(Command::new(&this).env_remove("HOME"));
}

#[test]
#[ignore = "run by the test below"]
fn the_folders_of_the_user_are_gone() {
    let folder = |name| std::env::var_os(name).map(PathBuf::from);
    assert_eq!(folder("CLAUDE_CONFIG_DIR"), None);
    assert_eq!(folder("ZDOTDIR"), folder("HOME"), "it is one of a test");
}

/// The person can have a temporary home already, and only a variable that
/// still names the real one.
#[test]
fn a_temporary_home_does_not_keep_the_folders_of_the_user() {
    let user = User::new("kept");
    let given = home::home().join("temporary");
    std::fs::create_dir_all(&given).unwrap();
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "the_folders_of_the_user_are_gone", "--ignored"])
        .env_remove("RUSTERM_TEST_HOME")
        .env("HOME", &given)
        .env("ZDOTDIR", &given)
        .env("CLAUDE_CONFIG_DIR", user.0.join(".claude"))
        .env(home::USER, &user.0)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("1 passed"), "{said}");
}

/// What a tab of Rusterm hands down, and what the tests and a person set on
/// purpose.
const OF_THE_TAB: [&str; 7] = [
    "RUSTERM_SOCKET",
    "RUSTERM_A_NEW_ONE",
    "RUSH_DAEMON_DIR",
    "CLAUDE_CODE_SHELL_PREFIX",
    "CLAUDE_CODE_MESSAGING_TOKEN",
    "CLAUDE_CONFIG_DIR",
    "CLAUDECODE",
];
const ON_PURPOSE: [&str; 2] = ["RUSTERM_TEST_A_NEW_ONE", "RUSTERM_RACE_ROUNDS"];

#[test]
#[ignore = "run by the tests below"]
fn nothing_of_the_tab_is_there() {
    let there = |name: &&str| std::env::var_os(name).is_some();
    let left: Vec<_> = OF_THE_TAB.into_iter().filter(there).collect();
    assert!(left.is_empty(), "{left:?}");
    assert!(ON_PURPOSE.iter().all(there));
    assert_ne!(home::home(), home::of_the_user());
}

#[test]
fn a_test_program_gets_nothing_of_the_tab_that_it_is_started_in() {
    let user = User::new("tab");
    let temporary = home::home().join("of-a-person");
    std::fs::create_dir_all(&temporary).unwrap();
    // A marker that got into the shell of the person changes nothing.
    for (home, marker) in [(&user.0, None), (&temporary, None), (&user.0, Some("left"))] {
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "nothing_of_the_tab_is_there", "--ignored"])
            .env_remove("RUSTERM_TEST_HOME")
            .envs(marker.map(|value| ("RUSTERM_TEST_HOME", value)))
            .envs(OF_THE_TAB.iter().chain(&ON_PURPOSE).map(|name| (name, "1")))
            .env("HOME", home)
            .env(home::USER, &user.0);
        let out = command.output().unwrap();
        let said = String::from_utf8_lossy(&out.stdout);
        let passed = out.status.success() && said.contains("1 passed");
        assert!(passed, "{}, {marker:?}: {said}", home.display());
    }
}

/// A test hands such variables to a program that it starts itself.
#[test]
fn a_test_program_started_by_a_test_keeps_what_it_is_given() {
    let out = Command::new(std::env::current_exe().unwrap())
        .alone()
        .args(["--exact", "a_given_socket_is_there", "--ignored"])
        .env("RUSTERM_SOCKET", "/given")
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success() && said.contains("1 passed"), "{said}");
}

#[test]
#[ignore = "run by the test above"]
fn a_given_socket_is_there() {
    assert_eq!(std::env::var("RUSTERM_SOCKET").as_deref(), Ok("/given"));
}

#[test]
#[ignore = "run by the test below"]
fn the_home_is_said() {
    println!("home:{}:", home::home().display());
}

#[test]
fn the_home_is_removed_when_the_test_program_ends() {
    let user = User::new("removed");
    let out = Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "the_home_is_said", "--ignored", "--nocapture"])
        .env_remove("RUSTERM_TEST_HOME")
        .env("HOME", &user.0)
        .env(home::USER, &user.0)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    let home = said.split(':').find(|part| part.starts_with('/'));
    let home = Path::new(home.expect(&said));
    assert!(home.file_name().unwrap().to_str().unwrap().contains("home"));
    assert!(!home.exists(), "{}", home.display());
}

// ----- the guard ------------------------------------------------------------------

/// Words that take the home of the test away from a program, or can.
const WORDS: [&str; 11] = [
    "env_clear",
    "inherit_env",
    "env_remove(\"HOME\")",
    "env_remove(\"HOME\".",
    "env_remove.push(",
    "remove_var(\"HOME\")",
    "env -i",
    "env -u HOME",
    "unset HOME",
    "getpwuid",
    "::of_the_user",
];

/// The files that may use one of the words, how often, and why.
const ALLOWED: &[(&str, &str, usize, &str)] = &[
    (
        "src/ask/hook.rs",
        "env_remove.push(",
        1,
        "the app: what a new tab does not take over for the hook of a question",
    ),
    (
        "src/auth.rs",
        "env_clear",
        1,
        "the app: it asks a server about a key with curl",
    ),
    (
        "src/build_info.rs",
        "env_clear",
        1,
        "the app: it asks a rush for its version",
    ),
    (
        "src/claude_tab.rs",
        "env_clear",
        1,
        "starts only /usr/bin/env, to read what a tab would get",
    ),
    (
        "src/claude_tab.rs",
        "env_remove.push(",
        2,
        "the app: what a tab with Claude Code does not get",
    ),
    (
        "src/daemon.rs",
        "inherit_env",
        5,
        "the app: the options of a tab on their way to rustermd",
    ),
    (
        "src/hive/process.rs",
        "env_clear",
        1,
        "the app: it hands HOME on itself",
    ),
    (
        "src/resume_notice_tests.rs",
        "::of_the_user",
        1,
        "looks for an installed rush",
    ),
    (
        "src/rush_bridge.rs",
        "env_remove.push(",
        3,
        "the app: what a tab without rush does not get",
    ),
    (
        "src/start_hook.rs",
        "env_remove.push(",
        2,
        "the app: what a new tab does not take over for the start hook",
    ),
    (
        "src/terminal/mod.rs",
        "inherit_env",
        2,
        "the app: the option is defined here",
    ),
    (
        "src/terminal/pty.rs",
        "env_clear",
        1,
        "the app: what the option does",
    ),
    (
        "src/terminal/pty.rs",
        "env_remove.push(",
        1,
        "looks at the options only; it starts nothing",
    ),
    (
        "src/terminal/pty.rs",
        "inherit_env",
        3,
        "the app: what the option does, and the check of the tests",
    ),
    (
        "src/update.rs",
        "env_clear",
        2,
        "the app: its tools and the new programs, both with HOME set",
    ),
    (
        "tests/cli_mcp.rs",
        "env_remove(\"HOME\")",
        1,
        "asks what `rusterm` says without a HOME; it starts nothing",
    ),
    (
        "tests/fixtures/rename/record_window.rs",
        "inherit_env",
        1,
        "runs in a checkout of 0.6.2, with a HOME of its own",
    ),
    (
        "tests/fixtures/rename/trial.py",
        "inherit_env",
        1,
        "asks a rustermd of 0.6.2 for a tab, with a HOME of its own",
    ),
    (
        "tests/held_agy_real.rs",
        "remove_var(\"HOME\")",
        1,
        "HomeGuard::drop only puts back a HOME that was not set before",
    ),
    (
        "tests/move_in.rs",
        "env_remove(\"HOME\")",
        1,
        "asks what a start does without a HOME; it starts nothing",
    ),
    (
        "tests/start_claude_shells.rs",
        "::of_the_user",
        1,
        "looks for an installed rush",
    ),
    ("tests/support/home.rs", "env_clear", 1, "`alone()` itself"),
    (
        "tests/support/home.rs",
        "getpwuid",
        1,
        "finds the home of the user, so that no test uses it",
    ),
    (
        "tests/support/home.rs",
        "inherit_env",
        1,
        "`alone()` itself",
    ),
];

/// The test files that have no home of their own, and why.
const WITHOUT: &[(&str, &str)] = &[
    (
        "tests/docs_index.rs",
        "CI compiles it alone on Linux; it starts no program",
    ),
    (
        "tests/input_sign.rs",
        "it starts no program: it reads the defaults of its own process and src/main.rs",
    ),
    (
        "tests/names.rs",
        "CI compiles it alone on Linux; it starts only `git ls-files`",
    ),
];

/// How often each word is in the code of a file. Comments do not count.
fn uses(source: &str) -> BTreeMap<&'static str, usize> {
    let mut found = BTreeMap::new();
    for line in source.lines() {
        let line = line.trim_start();
        if line.starts_with("//") {
            continue;
        }
        for word in WORDS {
            let count = line.matches(word).count();
            if count > 0 {
                *found.entry(word).or_default() += count;
            }
        }
    }
    found
}

/// Whether Cargo makes a program of a file in `tests/`.
fn is_a_program(file: &str) -> bool {
    let name = file.strip_prefix("tests/").unwrap_or(file);
    match name.split_once('/') {
        Some((_, rest)) => rest == "main.rs",
        None => name.ends_with(".rs"),
    }
}

/// Whether a file in `tests/` includes `support/home.rs`.
fn has_a_home(source: &str) -> bool {
    let mut lines = source.lines().map(str::trim);
    lines.clone().any(|line| line == "mod support;")
        || lines.any(|line| {
            line == "#[path = \"support/home.rs\"]" || line == "#[path = \"../support/home.rs\"]"
        })
}

fn read(file: &str) -> String {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(file);
    std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{file}: {error}"))
}

/// The files below `folder` that can start a program, from the top of the repo.
fn files(folder: &str) -> Vec<String> {
    let mut found = Vec::new();
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(folder);
    for entry in std::fs::read_dir(path).unwrap() {
        let entry = entry.unwrap();
        let name = format!("{folder}/{}", entry.file_name().to_str().unwrap());
        if entry.path().is_dir() {
            found.extend(files(&name));
        } else if [".rs", ".py", ".sh"].iter().any(|end| name.ends_with(end)) {
            found.push(name);
        }
    }
    found.sort();
    found
}

/// What a file does that the list does not allow, and what the list allows
/// that the file does not do.
fn wrong(file: &str, source: &str) -> Vec<String> {
    let found = uses(source);
    let mut wrong = Vec::new();
    for word in WORDS {
        let is = found.get(word).copied().unwrap_or(0);
        let allowed = ALLOWED
            .iter()
            .find(|(path, allowed, ..)| *path == file && *allowed == word)
            .map_or(0, |(_, _, count, _)| *count);
        if is != allowed {
            let what = if is > allowed {
                "use `alone()`"
            } else {
                "correct ALLOWED"
            };
            wrong.push(format!(
                "{file}: `{word}` {is} times, {allowed} allowed: {what}"
            ));
        }
    }
    wrong
}

#[test]
fn no_test_starts_a_program_without_a_home() {
    let mut found: Vec<String> = ["src", "tests"]
        .iter()
        .flat_map(|folder| files(folder))
        // The words are written in this file.
        .filter(|file| file != "tests/own_home.rs")
        .flat_map(|file| wrong(&file, &read(&file)))
        .collect();
    for (file, word, ..) in ALLOWED {
        if !Path::new(env!("CARGO_MANIFEST_DIR")).join(file).is_file() {
            found.push(format!("{file} is gone, and the list allows `{word}`"));
        }
    }
    assert!(
        found.is_empty(),
        "Too many: start a program with `alone()` of tests/support/home.rs in place of \
         `env_clear()` or `inherit_env = false`, because without a HOME a shell writes into the \
         real home. If a place is right as it is, put it into ALLOWED with the reason.\n\
         Too few: the use is gone, so lower its number in ALLOWED or take it out.\n{}",
        found.join("\n")
    );
}

#[test]
fn every_test_file_has_a_home_of_its_own() {
    let without: Vec<String> = files("tests")
        .into_iter()
        // Cargo makes a program of each file directly in `tests`.
        .filter(|file| is_a_program(file))
        .filter(|file| !has_a_home(&read(file)))
        .collect();
    let allowed: Vec<_> = WITHOUT.iter().map(|(file, _)| file.to_string()).collect();
    assert_eq!(
        without, allowed,
        "a file in tests/ needs `mod support;`, or `mod home;` with \
         #[path = \"support/home.rs\"] before it"
    );
    assert!(read("tests/support/mod.rs").contains("\npub mod home;"));
    for file in ["src/lib.rs", "src/main.rs"] {
        assert!(read(file).contains("tests/support/home.rs\"]"), "{file}");
    }
}

#[test]
fn a_new_place_is_found() {
    for (line, word) in [
        ("        options.inherit_env = false;", "inherit_env"),
        ("SpawnOptions { inherit_env: false, ..new }", "inherit_env"),
        ("Command::new(\"/bin/sh\").env_clear()", "env_clear"),
        ("    .env_remove(\"HOME\")", "env_remove(\"HOME\")"),
        ("sh(\"env -i /bin/bash -i\")", "env -i"),
        ("sh(\"env -u HOME /bin/bash -i\")", "env -u HOME"),
        ("sh(\"unset HOME; bash -i\")", "unset HOME"),
        ("c.env_remove(\"HOME\".to_string())", "env_remove(\"HOME\"."),
        ("options.env_remove.push(name)", "env_remove.push("),
        ("let home = support::home::of_the_user();", "::of_the_user"),
    ] {
        assert_eq!(uses(line), BTreeMap::from([(word, 1)]), "{line}");
        assert_eq!(wrong("tests/a_new_file.rs", line).len(), 1, "{line}");
    }
    assert!(uses("    // options.inherit_env = false;").is_empty());
    assert!(uses("options.alone();").is_empty());

    assert!(!has_a_home("use rusterm::Launch;\nmod common;\n"));
    assert!(!has_a_home("// mod support;\n"));
    assert!(has_a_home("mod support;\n"));
    assert!(has_a_home("#[path = \"support/home.rs\"]\nmod home;\n"));
    assert!(has_a_home("#[path = \"../support/home.rs\"]\nmod home;\n"));

    // Cargo makes a test program of both forms.
    assert!(is_a_program("tests/one.rs"));
    assert!(is_a_program("tests/one/main.rs"));
    assert!(!is_a_program("tests/one/mod.rs"));
    assert!(!is_a_program("tests/one/two/main.rs"));
    assert!(!is_a_program("tests/one.py"));
}

#[test]
fn a_place_that_is_gone_leaves_the_list() {
    for (file, word, count, why) in ALLOWED {
        assert!(!why.is_empty() && *count > 0, "{file}");
        let found = wrong(file, "");
        let line = format!("{file}: `{word}` 0 times, {count} allowed: correct ALLOWED");
        assert!(found.contains(&line), "{found:?}");
    }
    let found = wrong("tests/a_new_file.rs", "c.env_clear()");
    assert!(
        found[0].ends_with("1 times, 0 allowed: use `alone()`"),
        "{found:?}"
    );
}
