//! The scripts and the workflow that build the DMG on GitHub
//! (docs/release-dmg.md): the tag check, the check of a finished app, the
//! retries of `hdiutil` and the draft release. `gh` and `hdiutil` are
//! stand-ins, the app is a small one made here. No network, no window, no
//! disk image. The workflow itself runs the checks on a real DMG.

#[path = "support/home.rs"]
mod home;

mod bundle_support;
use bundle_support::{cargo_version, compile, repo_root, script, text, write_executable, Stand};

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
const OTHER: &str = "ffffffffffffffffffffffffffffffffffffffff";

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let path =
            std::env::temp_dir().join(format!("rusterm-release-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn assert_ok(output: &Output) {
    assert!(output.status.success(), "{}", text(output));
}

fn assert_fails(output: &Output, message: &str) {
    assert!(!output.status.success(), "no failure: {}", text(output));
    assert!(text(output).contains(message), "{}", text(output));
}

/// A checkout with only the files that name the versions.
fn checkout(dir: &Path, version: &str, tag: &str) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        format!("[package]\nname = \"rusterm\"\nversion = \"{version}\"\n\n[dependencies]\nx = {{ version = \"9.9.9\" }}\n"),
    )
    .unwrap();
    fs::write(
        dir.join("rush.pair"),
        format!("# tag=v9.9.9 in a comment\ntag={tag}\ncommit={COMMIT}\n"),
    )
    .unwrap();
}

// ---- the tag ----

fn release_check(tag: &str, version: &str, pair: &str) -> Output {
    let scratch = Scratch::new(&format!("tag-{}", tag.replace(['/', ' ', '\n', '$'], "_")));
    checkout(&scratch.0, version, pair);
    Command::new("/bin/bash")
        .arg(script("release-check.sh"))
        .arg(tag)
        .env("RUSTERM_DIR", &scratch.0)
        .output()
        .unwrap()
}

#[test]
fn a_tag_that_names_the_version_and_the_pair_passes() {
    assert_ok(&release_check("v0.8.0", "0.8.0", "v0.8.0"));
}

#[test]
fn a_tag_of_another_version_stops_the_release() {
    assert_fails(&release_check("v0.8.1", "0.8.0", "v0.8.0"), "Cargo.toml");
}

#[test]
fn a_tag_that_is_not_the_tag_of_the_pair_stops_the_release() {
    assert_fails(&release_check("v0.8.2", "0.8.2", "v0.8.0"), "rush.pair");
}

#[test]
fn a_tag_that_is_not_a_version_stops_the_release() {
    for tag in ["0.8.0", "v0.8", "v0.8.0-rc1", "v0.8.0\nv0.8.0", ""] {
        assert_fails(&release_check(tag, "0.8.0", "v0.8.0"), "not a version tag");
    }
}

// ---- the finished app ----

/// What the stand-in app does when it is asked for its version: like the real
/// one, it copies its rush below HOME and reports the versions.
const HONEST: &str = r##"
app="$(cd "$(dirname "$0")/.." && pwd -P)"
bin="$HOME/.rusterm/rush/bin"
sum="$(/usr/bin/shasum -a 256 "$app/Helpers/rush")"
folder="@COMMIT@-$(printf %s "$sum" | /usr/bin/cut -c1-12)"
/bin/mkdir -p "$bin/$folder"
/bin/cp "$app/Helpers/rush" "$bin/$folder/rush"
echo @COMMIT@ > "$bin/$folder/rush.sha"
/bin/ln -s "$folder" "$bin/current"
echo '{"version":"0.8.0","expected_rush_sha":"@COMMIT@","expected_rush_tag":"v0.8.0","rush":{"version":"0.8.0","git_sha":"@COMMIT@","dirty":false}}'
"##;

struct App {
    scratch: Scratch,
    app: PathBuf,
}

impl App {
    /// An app whose program runs `body` with sh.
    fn new(tag: &str, body: &str) -> Self {
        Self::with_identifier(tag, body, "com.faberline.rush")
    }

    fn with_identifier(tag: &str, body: &str, identifier: &str) -> Self {
        let scratch = Scratch::new(&format!("app-{tag}"));
        checkout(&scratch.0.join("checkout"), "0.8.0", "v0.8.0");
        let app = scratch.0.join("Rusterm.app");
        let contents = app.join("Contents");
        for dir in ["MacOS", "Helpers", "Resources"] {
            fs::create_dir_all(contents.join(dir)).unwrap();
        }
        fs::write(
            contents.join("Info.plist"),
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
             <key>CFBundleIdentifier</key><string>com.faberline.rusterm</string>\
             <key>CFBundleName</key><string>Rusterm</string>\
             <key>CFBundlePackageType</key><string>APPL</string>\
             <key>CFBundleExecutable</key><string>rusterm</string>\
             </dict></plist>\n",
        )
        .unwrap();
        // The program is a real one, for codesign and lipo. It runs the script beside the app.
        let run = scratch.0.join("run.sh");
        fs::write(&run, body.replace("@COMMIT@", COMMIT)).unwrap();
        let source = scratch.0.join("main.c");
        fs::write(
            &source,
            format!(
                "#include <unistd.h>\nint main(int c, char **v) {{\n\
                 execl(\"/bin/bash\", \"bash\", \"-c\", \"source '{}'\", v[0], v[1], v[2], (char *)0);\n\
                 return 127;\n}}\n",
                run.display()
            ),
        )
        .unwrap();
        let cc = Command::new("cc")
            .arg("-o")
            .arg(contents.join("MacOS/rusterm"))
            .arg(&source)
            .status()
            .unwrap();
        assert!(cc.success());
        let rush = compile(&scratch.0.join("made"), "rush", "{}", "");
        fs::copy(rush, contents.join("Helpers/rush")).unwrap();
        fs::write(contents.join("Resources/rush.sha"), format!("{COMMIT}\n")).unwrap();
        let made = Self { scratch, app };
        made.sign(&["--identifier", identifier], "Contents/Helpers/rush");
        made.sign(&[], "");
        made
    }

    fn sign(&self, args: &[&str], path: &str) {
        let output = Command::new("/usr/bin/codesign")
            .args(["--force", "--sign", "-"])
            .args(args)
            .arg(self.app.join(path))
            .output()
            .unwrap();
        assert_ok(&output);
    }

    fn check(&self) -> Output {
        Command::new("/bin/bash")
            .arg(script("check-app.sh"))
            .arg(&self.app)
            .env("RUSTERM_DIR", self.scratch.0.join("checkout"))
            .output()
            .unwrap()
    }
}

#[test]
fn an_app_that_uses_its_own_rush_passes() {
    let app = App::new("honest", HONEST);
    let output = app.check();
    assert_ok(&output);
    assert!(text(&output).contains(COMMIT), "{}", text(&output));
}

#[test]
fn an_app_that_makes_no_copy_of_its_rush_fails() {
    let report = HONEST.lines().last().unwrap();
    assert_fails(&App::new("no-copy", report).check(), "copy of rush");
}

#[test]
fn a_copy_that_is_not_the_rush_of_the_app_fails() {
    let body = format!("{HONEST}\necho more >> \"$bin/$folder/rush\"\n");
    assert_fails(
        &App::new("changed", &body).check(),
        "not the rush of the app",
    );
}

#[test]
fn a_second_rush_below_the_home_folder_fails() {
    let body = format!("{HONEST}\n/bin/mkdir -p \"$HOME/.local/bin\"\n/bin/cp \"$app/Helpers/rush\" \"$HOME/.local/bin/rush\"\n");
    assert_fails(&App::new("second", &body).check(), "copy of rush");
}

#[test]
fn another_commit_version_or_a_dirty_rush_fails() {
    for (tag, from, to) in [
        (
            "commit",
            "\"git_sha\":\"@COMMIT@\"",
            &*format!("\"git_sha\":\"{OTHER}\""),
        ),
        (
            "expected",
            "\"expected_rush_sha\":\"@COMMIT@\"",
            "\"expected_rush_sha\":null",
        ),
        (
            "version",
            "\"rush\":{\"version\":\"0.8.0\"",
            "\"rush\":{\"version\":\"0.7.1\"",
        ),
        (
            "app-version",
            "{\"version\":\"0.8.0\",\"expected",
            "{\"version\":\"0.7.1\",\"expected",
        ),
        ("dirty", "\"dirty\":false", "\"dirty\":true"),
    ] {
        assert!(HONEST.contains(from), "{from}");
        assert_fails(
            &App::new(tag, &HONEST.replace(from, to)).check(),
            "the app reports",
        );
    }
}

#[test]
fn a_rush_that_did_not_answer_in_time_is_asked_again_in_a_new_home_folder() {
    // The app waits half a second for rush. The first start of a new copy can take longer.
    let slow = HONEST.replace(
        "\"rush\":{\"version\":\"0.8.0\",\"git_sha\":\"@COMMIT@\",\"dirty\":false}",
        "\"rush\":{\"version\":null}",
    );
    assert_ne!(slow, HONEST);
    let counter = Scratch::new("slow-counter");
    let seen = counter.0.join("seen");
    let body = format!(
        "echo \"$HOME\" >> '{seen}'\nif [ $(/usr/bin/wc -l < '{seen}') -lt 2 ]; then {slow}\nelse {HONEST}\nfi\n",
        seen = seen.display()
    );
    assert_ok(&App::new("slow-once", &body).check());
    let homes = fs::read_to_string(&seen).unwrap();
    let homes: Vec<_> = homes.lines().collect();
    assert_eq!(homes.len(), 2);
    assert_ne!(homes[0], homes[1]);

    let always = App::new("slow-always", &slow);
    assert_fails(&always.check(), "did not report the version of rush");
}

#[test]
fn a_process_that_is_left_behind_fails() {
    let body = format!("{HONEST}\n(exec -a \"$app/MacOS/left\" /bin/sleep 20) >/dev/null 2>&1 &\n");
    assert_fails(&App::new("left", &body).check(), "still running");
}

#[test]
fn an_app_that_ends_with_an_error_fails() {
    let body = format!("{HONEST}\nexit 3\n");
    assert_fails(&App::new("exit", &body).check(), "exit status 3");
}

#[test]
fn a_changed_app_or_another_identifier_fails() {
    let app = App::new("unsigned", HONEST);
    fs::write(app.app.join("Contents/Resources/more"), "x").unwrap();
    assert!(!app.check().status.success());
    let app = App::with_identifier("identifier", HONEST, "rush");
    assert_fails(&app.check(), "com.faberline.rush");
}

#[test]
fn an_app_that_names_another_commit_fails() {
    let app = App::new("sha-file", HONEST);
    fs::write(
        app.app.join("Contents/Resources/rush.sha"),
        format!("{OTHER}\n"),
    )
    .unwrap();
    app.sign(&[], "");
    assert_fails(&app.check(), "rush.sha");
}

// ---- hdiutil ----

/// Runs `package-dmg.sh` with an `hdiutil` that fails `failures` times with
/// `message`. Returns the output, the number of `create` calls and the folder.
fn package(tag: &str, failures: u32, message: &str) -> (Output, usize, PathBuf, Stand) {
    let stand = Stand::new(&format!("retry-{tag}"));
    let (staged, stage) = stand.stage(None, true);
    assert_ok(&staged);
    let log = stand.root.join("hdiutil.log");
    let hdiutil = stand.root.join("hdiutil");
    write_executable(
        &hdiutil,
        &format!(
            "#!/bin/bash\n[ \"$1\" = create ] || exit 0\necho create >> '{log}'\n\
             if [ $(wc -l < '{log}') -le {failures} ]; then echo 'hdiutil: create failed - {message}' >&2; exit 1; fi\n\
             for last in \"$@\"; do :; done\necho image > \"$last\"\n",
            log = log.display()
        ),
    );
    let out = stand.root.join("dmg");
    let output = Command::new("/bin/bash")
        .arg(script("package-dmg.sh"))
        .arg(stage.join("Rusterm.app"))
        .env("HOME", &stand.root)
        .env("RUSTERM_HDIUTIL", &hdiutil)
        .env("RUSTERM_DMG_DIR", &out)
        .env("RUSTERM_DMG_WAIT", "0")
        .output()
        .unwrap();
    let calls = fs::read_to_string(&log).unwrap_or_default().lines().count();
    (output, calls, out, stand)
}

#[test]
fn a_busy_hdiutil_is_tried_again_and_the_checksum_is_written() {
    let (output, calls, out, _stand) = package("busy", 2, "Resource busy");
    assert_ok(&output);
    assert_eq!(calls, 3);
    let mut names: Vec<_> = fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    assert_eq!(names.len(), 2, "{names:?}");
    assert!(names[0].starts_with(&format!("Rusterm-{}-", cargo_version())));
    assert_eq!(names[1], format!("{}.sha256", names[0]));
    // The checksum names the file without a folder, so it can be checked where it is downloaded.
    let checked = Command::new("/usr/bin/shasum")
        .args(["-a", "256", "-c", &names[1]])
        .current_dir(&out)
        .output()
        .unwrap();
    assert_ok(&checked);
}

#[test]
fn a_hdiutil_that_stays_busy_ends_after_five_tries() {
    let (output, calls, out, _stand) = package("always", 99, "Resource busy");
    assert_fails(&output, "Resource busy");
    assert_eq!(calls, 5);
    assert_eq!(fs::read_dir(out).unwrap().count(), 0, "something is left");
}

#[test]
fn another_error_of_hdiutil_is_not_tried_again() {
    let (output, calls, _out, _stand) = package("other", 99, "No space left on device");
    assert_fails(&output, "No space left on device");
    assert_eq!(calls, 1);
}

// ---- the draft release ----

/// Runs `draft-release.sh v0.8.0` with a `gh` that lists `releases`, one
/// `tag<TAB>is-a-draft` per line. Returns the output and the calls of `gh`.
fn draft(tag: &str, releases: Option<&str>) -> (Output, String) {
    let scratch = Scratch::new(&format!("draft-{tag}"));
    let files = scratch.0.join("files");
    fs::create_dir_all(&files).unwrap();
    let dmg = "Rusterm-0.8.0-arm64.dmg";
    fs::write(files.join(dmg), "image\n").unwrap();
    let sum = Command::new("/usr/bin/shasum")
        .args(["-a", "256", dmg])
        .current_dir(&files)
        .output()
        .unwrap();
    fs::write(files.join(format!("{dmg}.sha256")), sum.stdout).unwrap();
    if tag == "damaged" {
        fs::write(files.join(dmg), "another image\n").unwrap();
    }
    run_draft(&scratch, &files, releases)
}

fn run_draft(scratch: &Scratch, files: &Path, releases: Option<&str>) -> (Output, String) {
    let log = scratch.0.join("gh.log");
    fs::write(&log, "").unwrap();
    let list = scratch.0.join("releases");
    let answer = match releases {
        Some(lines) => {
            fs::write(&list, lines).unwrap();
            format!("cat '{}'", list.display())
        }
        None => "echo 'HTTP 502' >&2; exit 1".to_owned(),
    };
    write_executable(
        &scratch.0.join("bin/gh"),
        &format!(
            "#!/bin/bash\necho \"$*\" >> '{}'\nif [ \"$1\" = api ]; then {answer}; fi\n",
            log.display()
        ),
    );
    let output = Command::new("/bin/bash")
        .arg(script("draft-release.sh"))
        .arg("v0.8.0")
        .arg(files)
        .env(
            "PATH",
            format!("{}:/usr/bin:/bin", scratch.0.join("bin").display()),
        )
        .output()
        .unwrap();
    let calls = fs::read_to_string(&log).unwrap();
    (output, calls)
}

#[test]
fn a_new_tag_gets_a_draft_with_both_files() {
    let (output, calls) = draft("new", Some("v0.7.1\tfalse\nv0.8.0-old\tfalse\n"));
    assert_ok(&output);
    let create = calls
        .lines()
        .find(|l| l.starts_with("release create v0.8.0 "))
        .unwrap_or_else(|| panic!("{calls}"));
    assert!(create.contains("--draft"), "{create}");
    assert!(create.contains("--verify-tag"), "{create}");
    assert!(create.contains("Rusterm-0.8.0-arm64.dmg "), "{create}");
    assert!(
        create.contains("Rusterm-0.8.0-arm64.dmg.sha256"),
        "{create}"
    );
    assert!(!calls.contains("release upload"), "{calls}");
}

#[test]
fn a_published_release_is_not_changed() {
    for releases in ["v0.8.0\tfalse\n", "v0.8.0\ttrue\nv0.8.0\tfalse\n"] {
        let (output, calls) = draft("published", Some(releases));
        assert_fails(&output, "already published");
        assert!(!calls.contains("release "), "{calls}");
    }
}

#[test]
fn a_draft_gets_new_files_and_keeps_its_text() {
    let (output, calls) = draft("again", Some("v0.8.0\ttrue\nv0.7.1\tfalse\n"));
    assert_ok(&output);
    assert!(calls.contains("release upload v0.8.0 "), "{calls}");
    assert!(calls.contains("--clobber"), "{calls}");
    for word in ["release create", "release edit", "release delete"] {
        assert!(!calls.contains(word), "{calls}");
    }
}

#[test]
fn two_drafts_of_one_tag_stop_the_release() {
    let (output, calls) = draft("two", Some("v0.8.0\ttrue\nv0.8.0\ttrue\n"));
    assert_fails(&output, "more than one draft");
    assert!(!calls.contains("release "), "{calls}");
}

#[test]
fn releases_that_cannot_be_listed_stop_the_release() {
    let (output, calls) = draft("offline", None);
    assert_fails(&output, "cannot list the releases");
    assert!(!calls.contains("release "), "{calls}");
}

#[test]
fn a_dmg_that_does_not_fit_its_checksum_or_the_tag_is_not_put_on_a_release() {
    let (output, calls) = draft("damaged", Some(""));
    assert!(!output.status.success(), "{}", text(&output));
    assert!(!calls.contains("release "), "{calls}");

    let scratch = Scratch::new("draft-name");
    let files = scratch.0.join("files");
    fs::create_dir_all(&files).unwrap();
    fs::write(files.join("Rusterm-0.7.1-arm64.dmg"), "image\n").unwrap();
    let (output, calls) = run_draft(&scratch, &files, Some(""));
    assert_fails(&output, "Rusterm-0.8.0-arm64.dmg");
    assert!(!calls.contains("release "), "{calls}");
}

#[test]
fn a_release_script_does_not_follow_a_link_for_its_files() {
    let scratch = Scratch::new("draft-link");
    let files = scratch.0.join("files");
    fs::create_dir_all(&files).unwrap();
    symlink("/etc/hosts", files.join("Rusterm-0.8.0-arm64.dmg")).unwrap();
    let (output, calls) = run_draft(&scratch, &files, Some(""));
    assert_fails(&output, "Rusterm-0.8.0-arm64.dmg");
    assert!(!calls.contains("release "), "{calls}");
}

// ---- the workflow ----

fn workflow() -> String {
    fs::read_to_string(repo_root().join(".github/workflows/dmg.yml")).expect("the workflow dmg.yml")
}

/// The text of one job, up to the next key at the same depth.
fn job<'a>(all: &'a str, name: &str) -> &'a str {
    let start = all
        .find(&format!("\n  {name}:\n"))
        .unwrap_or_else(|| panic!("no job {name}"))
        + 1;
    let rest = &all[start..];
    let mut end = rest.len();
    let mut at = 0;
    for (index, line) in rest.split_inclusive('\n').enumerate() {
        if index > 0
            && line.starts_with("  ")
            && !line.starts_with("   ")
            && !line.starts_with("  #")
        {
            end = at;
            break;
        }
        at += line.len();
    }
    &rest[..end]
}

#[test]
fn only_the_job_of_the_draft_can_write_and_only_for_a_tag() {
    let all = workflow();
    assert!(all.contains("\npermissions:\n  contents: read\n"));
    assert_eq!(all.matches(": write").count(), 1);
    assert!(!all.contains("write-all"));
    let draft = job(&all, "draft");
    assert!(draft.contains("contents: write"));
    assert!(
        draft.contains("if: github.event_name != 'pull_request' && github.ref_type == 'tag'"),
        "{draft}"
    );
    assert!(draft.contains("needs: [dmg]"));
    assert!(!draft.contains("cargo"), "the job that can write builds");
    assert!(!all.contains("pull_request_target"));
    assert!(!all.contains("secrets."));
}

#[test]
fn the_actions_are_pinned_and_no_input_goes_into_a_shell_line() {
    let all = workflow();
    let mut uses = 0;
    for line in all.lines() {
        if let Some((_, action)) = line.split_once("uses: ") {
            uses += 1;
            let commit = action.split_once('@').expect("a version").1;
            let commit = commit.split_whitespace().next().unwrap();
            assert!(
                commit.len() == 40 && commit.bytes().all(|b| b.is_ascii_hexdigit()),
                "not pinned: {line}"
            );
        }
        // An expression is allowed as the value of a key, and never inside a script.
        if line.contains("${{") {
            let key = line.trim_start().split(':').next().unwrap();
            assert!(
                ["group", "cancel-in-progress", "TAG", "GH_TOKEN", "GH_REPO"].contains(&key),
                "an expression outside a plain value: {line}"
            );
        }
    }
    assert!(uses >= 4);
}

#[test]
fn the_tag_is_checked_before_the_build_and_the_dmg_before_it_is_kept() {
    let all = workflow();
    let dmg = job(&all, "dmg");
    let at = |what: &str| {
        dmg.find(what)
            .unwrap_or_else(|| panic!("no {what} in {dmg}"))
    };
    let order = [
        at("scripts/release-check.sh"),
        at("scripts/bundle-app.sh --stage-dir"),
        at("scripts/package-dmg.sh"),
        at("scripts/check-dmg.sh"),
        at("actions/upload-artifact@"),
    ];
    assert!(order.windows(2).all(|w| w[0] < w[1]), "{order:?}");
    assert_eq!(all.matches("RUSTERM_SIGN_IDENTITY:").count(), 1);
}
