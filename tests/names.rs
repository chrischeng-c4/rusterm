//! No name value is written outside `src/names.rs`: a rename changes one file.
//! This file uses only the standard library: `scripts/ci-names.sh` compiles it
//! on Linux, where the crate does not build.
use std::path::Path;

/// The string literals of the program code of `source`: comments and
/// `#[cfg(test)]` items are left out. Each comes with its line and the code
/// just before it.
fn literals(source: &str) -> Vec<(usize, String, String)> {
    let text: Vec<char> = source.chars().collect();
    let mut found = Vec::new();
    let (mut at, mut line, mut depth) = (0, 1, 0usize);
    // The depth at which a `#[cfg(test)]` item began.
    let mut test: Option<usize> = None;
    let mut code = String::new();
    while at < text.len() {
        let c = text[at];
        let next = text.get(at + 1).copied().unwrap_or(' ');
        if c == '/' && next == '/' {
            while at < text.len() && text[at] != '\n' {
                at += 1;
            }
            continue;
        }
        if c == '/' && next == '*' {
            while at + 1 < text.len() && !(text[at] == '*' && text[at + 1] == '/') {
                line += usize::from(text[at] == '\n');
                at += 1;
            }
            at += 2;
            continue;
        }
        let word_before = at > 0 && (text[at - 1].is_alphanumeric() || text[at - 1] == '_');
        let hashes = text[at + 1..].iter().take_while(|&&c| c == '#').count();
        let raw = c == 'r' && !word_before && text.get(at + 1 + hashes) == Some(&'"');
        if c == '"' || raw {
            let start = line;
            let mut value = String::new();
            at += if raw { hashes + 2 } else { 1 };
            while at < text.len() {
                if text[at] == '"'
                    && (!raw || text[at + 1..].iter().take(hashes).all(|&c| c == '#'))
                {
                    at += if raw { hashes + 1 } else { 1 };
                    break;
                }
                if text[at] == '\\' && !raw {
                    value.push(text[at]);
                    at += 1;
                }
                line += usize::from(text[at] == '\n');
                value.push(text[at]);
                at += 1;
            }
            if test.is_none() {
                found.push((start, value, code.trim_end().to_owned()));
            }
            continue;
        }
        // A char literal, so that `'"'` and `'{'` are not read as code.
        if c == '\'' && (next == '\\' || text.get(at + 2) == Some(&'\'')) {
            at += 2;
            while at < text.len() && text[at] != '\'' {
                at += 1;
            }
            at += 1;
            continue;
        }
        line += usize::from(c == '\n');
        code.push(c);
        if code.ends_with("#[cfg(test)]") && test.is_none() {
            test = Some(depth);
        }
        match c {
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if test == Some(depth) {
                    test = None;
                }
            }
            ';' if test == Some(depth) => test = None,
            _ => {}
        }
        at += 1;
    }
    found
}

/// MCP tool names and protocol fields (`rusterm_…`, `rustermd_protocol`) are
/// written where they are defined.
fn without_identifiers(value: &str) -> String {
    let mut rest = value.to_lowercase();
    for prefix in ["rusterm_", "rustermd_"] {
        rest = rest.replace(prefix, "");
    }
    rest
}

fn check(dir: &Path, wrong: &mut Vec<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            check(&path, wrong);
            continue;
        }
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        if name == "names.rs" || name.ends_with("_tests.rs") || !name.ends_with(".rs") {
            continue;
        }
        let source = std::fs::read_to_string(&path).unwrap();
        for (line, value, before) in literals(&source) {
            // Thread names are internal.
            if !before.ends_with(".name(") && without_identifiers(&value).contains("rusterm") {
                wrong.push(format!("{}:{line}: {value:?}", path.display()));
            }
        }
    }
}

#[test]
fn the_scan_reads_code_and_skips_comments_and_tests() {
    let source = "// \"no\"\nfn f() { g('\"', \"a\") }\n#[cfg(test)]\nmod t { const X: &str = \"b\"; }\n#[cfg(test)]\nuse x;\nconst Y: &str = r#\"c\"d\"#;";
    let values: Vec<String> = literals(source).into_iter().map(|l| l.1).collect();
    assert_eq!(values, ["a", "c\"d"]);
}

#[test]
fn every_name_value_is_in_the_names_module() {
    let mut wrong = Vec::new();
    check(
        &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
        &mut wrong,
    );
    wrong.sort();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The files that are about the old app: they read, move or try its
/// installation, or test that. `names.rs` holds both sets of names.
const ABOUT_THE_OLD_APP: [&str; 20] = [
    // Saves the records of a rush daemon that the old app started.
    "scripts/rush-migrate.py",
    "scripts/try-rename.sh",
    "src/move_in.rs",
    "src/move_view.rs",
    "src/move_view_tests.rs",
    "src/names.rs",
    "src/old_install.rs",
    "src/old_rush.rs",
    "src/old_rush_tests.rs",
    "src/resume_guard_tests.rs",
    "tests/fixtures/rename/",
    "tests/move_in.rs",
    "tests/names.rs",
    "tests/old_install.rs",
    "tests/rename_compare.rs",
    "tests/rename_recordings.rs",
    "tests/rename_rush.rs",
    "tests/rename_standin.rs",
    "tests/rename_trial.rs",
    // The trial of the move from the old app.
    "tests/trial_move.rs",
];

/// What other files may say: a file and the words in it.
const ALLOWED: &[(&str, &str)] = &[
    // The former name of the certificate (#458), which a keychain can still have.
    ("scripts/names.sh", SIGNING_IDENTITY),
    ("tests/bundle_signing.rs", SIGNING_IDENTITY),
    // The history: a design system, a session, and a mistake of old versions.
    ("src/dialog.rs", "Hangar Material: Quit"),
    ("src/look.rs", "design system \"Hangar"),
    ("src/processes.rs", "changed by hangar:console"),
    ("src/resume_once.rs", "an older Hangar could save"),
    // The refusal of the move, a build of the old name, and old tabs.
    ("src/cli.rs", "Refusal::HangarRuns"),
    ("src/restart.rs", "\"hangard_protocol\""),
    ("src/rush_bridge.rs", "/tmp/hangar-rush-501/shims"),
    ("src/rush_bridge.rs", "Support/hangar"),
    ("src/rush_bridge.rs", "/Users/a/.hangar"),
    ("src/rush_bridge.rs", "/Users/a/hangar/bin"),
    ("src/rush_bridge.rs", "\"HANGAR_\""),
    // The rush folder of the old app, and a folder of the user with the word.
    ("src/rush_bridge.rs", "\"/tmp/hangar-rush-501\","),
    ("src/rush_bridge.rs", "/Users/a/work/hangar/rush"),
    // Models a tab of the old app and an installation of it, beside Rusterm.
    ("tests/beside_old_app.rs", "Support/hangar/rush"),
    ("tests/beside_old_app.rs", "contains(\"Support/hangar\")"),
    ("tests/beside_old_app.rs", "\"HANGAR_SESSION_ID\""),
    ("tests/beside_old_app.rs", "\"HANGAR_SOCKET\""),
    ("tests/beside_old_app.rs", "\"HANGAR_WORKSPACE\""),
    ("tests/beside_old_app.rs", "\"HANGAR_AGENT_BRIEF\""),
    ("tests/beside_old_app.rs", "\"HANGAR_ANYTHING_ELSE\""),
    ("tests/beside_old_app.rs", "starts_with(\"HANGAR_\")"),
    (
        "tests/beside_old_app.rs",
        "(\"Hangar\", \"hangar\"), (\"Hangar Preview\", \"hangar-preview\")",
    ),
    ("tests/beside_old_app.rs", "\".hangar/profiles/"),
    ("tests/beside_old_app.rs", "alias h=hangar"),
    ("tests/beside_old_app.rs", "[mcp_servers.hangar]"),
    ("tests/beside_old_app.rs", "contains(\"hangar\")"),
    // README: the Stitch project of that time, data of a version before the rename, and
    // tabs and a background program of the old app.
    ("README.md", "Stitch 專案「Hangar Design」"),
    ("README.md", "改名前的版本（Hangar）"),
    ("README.md", "舊版 Hangar 的 `hangard`"),
    (
        "README.md",
        "舊版 Hangar 在這個變更之前啟動的分頁仍使用舊的 `/tmp/hangar-rush-<uid>`",
    ),
    // Screens and a project of the design before the rename: a link and a title
    // that must stay as they are, and the two sentences about the old artboards.
    ("docs/auto-nudge.md", "#artboard-Dialogs-Quit-hangar"),
    ("docs/md3-adoption.md", "Hangar — MD3 Expressive Compact"),
    (
        "docs/design-versions.md",
        "Many Current artboards show the name Hangar.",
    ),
    (
        "docs/design-versions.md",
        "for example \"Hangar tabs found\"",
    ),
    (
        "docs/design-versions.md",
        "the Stitch project \"Hangar Design\"",
    ),
    // What a build with the old name prints, and the program still reads.
    (
        "docs/restart-window.md",
        "A build with the old name (Hangar) prints `hangard_protocol`",
    ),
    // Only a build with the old name could save one id in two tabs.
    (
        "docs/restart-window.md",
        "an older Hangar could save a wrong one",
    ),
    // The runtime folder of the old app, which rush still knows.
    (
        "docs/rush-runtime.md",
        "舊版 Hangar 在這個變更之前啟動的分頁仍使用舊的 `/tmp/hangar-rush-<uid>`",
    ),
    (
        "docs/rush-runtime.md",
        "`/tmp/hangar-rush-<uid>` 認成舊版 Hangar 的 runtime",
    ),
    (
        "docs/rush-runtime.md",
        "~/Library/Application Support/Rush/hangar",
    ),
    // The steps for a rush daemon that the old app started.
    ("docs/rush-upgrade.md", "舊版 Hangar 預設 runtime"),
    ("docs/rush-upgrade.md", "舊版 Hangar 的 `hangard`"),
    ("docs/rush-upgrade.md", "/tmp/hangar-rush-$(id -u)"),
    ("docs/rush-upgrade.md", "舊版 Hangar 在 `/tmp`"),
    // The background program of the old app was never connected (another protocol).
    (
        "docs/terminal-input-and-rendering.md",
        "A released `hangard` of the old app (Hangar)",
    ),
    (
        "docs/terminal-input-and-rendering.md",
        "a `hangard` that the old app Hangar built",
    ),
    // The upgrade to profiles, which happened before the rename, with the commands
    // and screens of that time.
    ("docs/upgrading-to-profiles.md", "改名前的版本（Hangar）"),
    (
        "docs/upgrading-to-profiles.md",
        "從 Hangar 0.6.2 換到 Rusterm",
    ),
    (
        "docs/upgrading-to-profiles.md",
        "這一版把 `hangard` 協定改為 2",
    ),
    ("docs/upgrading-to-profiles.md", "執行 `hangar daemon stop`"),
    ("docs/upgrading-to-profiles.md", "舊的 `hangard` 仍在執行"),
    (
        "docs/upgrading-to-profiles.md",
        "停止舊的 `hangard` 與所有分頁，再重新開啟 Hangar",
    ),
    ("docs/upgrading-to-profiles.md", "結束新版與它的 `hangard`"),
];
const SIGNING_IDENTITY: &str = "Hangar Local Signing";

/// Whether `line` of `file` still has the old name beside what it may say.
fn has_old_name(file: &str, line: &str) -> bool {
    let mut rest = line.to_owned();
    for (_, words) in ALLOWED.iter().filter(|(allowed, _)| *allowed == file) {
        rest = rest.replace(words, "");
    }
    rest.to_lowercase().contains("hangar")
}

#[test]
fn a_test_beside_the_old_app_may_say_only_what_it_models() {
    let file = "tests/beside_old_app.rs";
    for line in [
        r#".env("HANGAR_SOMETHING_NEW", "x")"#,
        r#"home.join("Library/Application Support/hangar-preview/rush")"#,
    ] {
        assert!(has_old_name(file, line), "{line}");
    }
}

/// What is history and is not searched: the design of the rename
/// (docs/rename.md, 2.7), and the design snapshots and Stitch exports
/// (docs/design-versions.md).
fn is_history(file: &str) -> bool {
    let Some(design) = file.strip_prefix("design/") else {
        return file == "docs/rename.md";
    };
    match design.split_once('/') {
        // A snapshot of a release, `design/v<version>/`.
        Some((folder, _)) => folder
            .strip_prefix('v')
            .is_some_and(|version| version.starts_with(|c: char| c.is_ascii_digit())),
        None => design.ends_with(".html") || design.ends_with(".png"),
    }
}

/// Every file that git tracks.
fn tracked_files(root: &Path) -> Vec<String> {
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        // Not the settings of the person who runs this (docs/test-homes.md).
        .env("HOME", "/var/empty")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env_remove("XDG_CONFIG_HOME")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .split_terminator('\0')
        .map(str::to_owned)
        .collect()
}

#[test]
fn only_history_is_not_searched() {
    for file in [
        "docs/rename.md",
        "design/v0.7.1/Main.dc.html",
        "design/main-window.html",
        "design/main-window.png",
    ] {
        assert!(is_history(file), "{file}");
    }
    for file in [
        "docs/hive.md",
        "design/profiles.md",
        "design/views/a.html",
        "README.md",
    ] {
        assert!(!is_history(file), "{file}");
    }
}

/// The rename is complete, also in comments and documents (docs/rename.md, 2.7).
#[test]
fn the_old_name_is_only_where_the_old_app_is_meant() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let files = tracked_files(root);
    assert!(files.iter().any(|file| file == "README.md"), "{files:?}");
    let mut wrong = Vec::new();
    for file in &files {
        let about_the_old_app = ABOUT_THE_OLD_APP
            .iter()
            .any(|about| file == about || (about.ends_with('/') && file.starts_with(about)));
        if about_the_old_app || is_history(file) {
            continue;
        }
        if file.to_lowercase().contains("hangar") {
            wrong.push(format!("{file}: the name of the file"));
        }
        // A picture or a font has no names.
        let Ok(text) = std::fs::read_to_string(root.join(file)) else {
            continue;
        };
        for (at, line) in text.lines().enumerate() {
            if has_old_name(file, line) {
                wrong.push(format!("{file}:{}: {}", at + 1, line.trim()));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    for (file, words) in ALLOWED {
        let text = std::fs::read_to_string(root.join(file)).unwrap();
        assert!(text.contains(words), "{file} no longer says {words:?}");
    }
}
