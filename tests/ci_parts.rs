//! CI runs the tests in two parts (#260). Together the parts of
//! `scripts/test-part.sh` have to run what `cargo test --workspace` runs, each
//! target once, and the workflow has to run both.

#[path = "support/home.rs"]
mod home;

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output};

const PARTS: [&str; 2] = ["1", "2"];

fn root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn part(args: &[&str]) -> Output {
    Command::new(root().join("scripts/test-part.sh"))
        .args(args)
        .output()
        .expect("scripts/test-part.sh starts")
}

fn listed(name: &str) -> Vec<String> {
    let output = part(&["--list", name]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect()
}

/// What `cargo test --workspace` runs, as the arguments that select it.
fn targets() -> Vec<String> {
    let output = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ])
        .current_dir(root())
        .output()
        .expect("cargo starts");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let metadata: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let mut wanted = Vec::new();
    for package in metadata["packages"].as_array().unwrap() {
        for target in package["targets"].as_array().unwrap() {
            let name = target["name"].as_str().unwrap();
            match target["kind"][0].as_str().unwrap() {
                "lib" => wanted.extend(["--lib".to_owned(), "--doc".to_owned()]),
                "bin" => wanted.push("--bins".to_owned()),
                "test" => wanted.push(format!("--test {name}")),
                "custom-build" => {}
                other => panic!("scripts/test-part.sh has no part for the {other} {name}"),
            }
        }
    }
    wanted.sort();
    wanted.dedup();
    wanted
}

#[test]
fn the_parts_run_each_target_once() {
    let mut times = BTreeMap::new();
    for name in PARTS {
        for target in listed(name) {
            *times.entry(target).or_insert(0) += 1;
        }
    }
    let wanted: BTreeMap<String, i32> = targets().into_iter().map(|t| (t, 1)).collect();
    assert_eq!(times, wanted);
}

#[test]
fn an_unknown_part_is_refused() {
    for args in [&[][..], &["3"], &["--list"], &["--list", "0"]] {
        let output = part(args);
        assert!(!output.status.success(), "{args:?}");
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(error.contains("usage: test-part.sh"), "{args:?}: {error}");
    }
}

#[test]
fn the_workflow_runs_both_parts_and_the_gate_waits_for_them() {
    let workflow = std::fs::read_to_string(root().join(".github/workflows/ci.yml")).unwrap();
    for line in [
        "        part: [1, 2]\n",
        "      fail-fast: false\n",
        "      - run: ./scripts/test-part.sh ${{ matrix.part }}\n",
        "    needs: [linux, files, lint, test-workspace]\n",
    ] {
        assert!(workflow.contains(line), "{line}");
    }
}

/// A stand-in for `cargo` on `PATH`, so that the script runs without building the
/// workspace. `metadata` goes to `$REAL_CARGO`. A build (`--no-run`) logs `build`,
/// replaces `$FAKE_BIN` with a new file (new inode, as macOS cargo does), writes
/// its inode to `$FAKE_BIN_INO`, and prints `compiler-artifact` JSON lines whose
/// executables are generated scripts in `$FAKE_DEPS`. Each target that runs logs
/// `start` and, a moment later, `end`, with the target as the script names it
/// (`--lib`, `--bins`, `--test NAME`, `--doc`). An argument that is none of
/// those (or `--message-format=json-render-diagnostics`) and could choose among
/// the tests is logged as `other`. A target named in `$FAKE_CARGO_FAIL` fails
/// with status 101, as cargo does, and `build` there fails the build. A target
/// named in `$FAKE_CARGO_OMIT` is left out of the build JSON. With
/// `$FAKE_CARGO_MEET` a run ends only when a second one has started. With
/// `$FAKE_CARGO_CHECK_BIN`, running `cargo test` for a non-doc target replaces
/// `$FAKE_BIN` and logs `cargo-test <target>`, and each generated test script
/// checks `$FAKE_BIN` still has the post-build inode and logs its environment
/// to `$FAKE_CARGO_ENV_LOG`.
const FAKE_CARGO: &str = r##"#!/bin/bash
if [[ "${1:-}" == metadata ]]; then
    exec "$REAL_CARGO" "$@"
fi
runs=()
build=0
args=("$@")
[[ "${args[0]}" == test ]] || echo "other ${args[0]}" >> "$FAKE_CARGO_LOG"
for ((i = 1; i < ${#args[@]}; i++)); do
    case "${args[$i]}" in
        --workspace|--locked|--no-fail-fast|--message-format=json-render-diagnostics) ;;
        --no-run) build=1 ;;
        --doc|--lib|--bins) runs+=("${args[$i]}") ;;
        --test) i=$((i + 1)); runs+=("--test ${args[$i]}") ;;
        *) echo "other ${args[$i]}" >> "$FAKE_CARGO_LOG" ;;
    esac
done

inode() {
    stat -f %i "$1" 2>/dev/null || stat -c %i "$1"
}

replace_bin() {
    local pause="$1"
    rm -f "$FAKE_BIN"
    if [[ "$pause" == 1 ]]; then
        sleep 0.03
    fi
    printf '#!/bin/sh\nexit 0\n' > "$FAKE_BIN"
    chmod 755 "$FAKE_BIN"
}

write_exe() {
    local path="$1"
    local run="$2"
    local key="${run#--test }"
    cat > "$path" <<EOF
#!/bin/bash
if [[ -n "\$FAKE_CARGO_CHECK_BIN" ]]; then
    if [[ ! -e "\$FAKE_BIN" ]]; then
        echo "bin-missing $run" >> "\$FAKE_CARGO_LOG"
    else
        expected="\$(cat "\$FAKE_BIN_INO")"
        actual="\$(stat -f %i "\$FAKE_BIN" 2>/dev/null || stat -c %i "\$FAKE_BIN")"
        if [[ "\$actual" != "\$expected" ]]; then
            echo "bin-changed $run" >> "\$FAKE_CARGO_LOG"
        fi
    fi
    if [[ -n "\$FAKE_CARGO_ENV_LOG" ]]; then
        python3 -I -c '
import json, os, sys
entry = {
    "target": sys.argv[1],
    "cwd": os.getcwd(),
    "CARGO": os.environ.get("CARGO"),
    "CARGO_MANIFEST_DIR": os.environ.get("CARGO_MANIFEST_DIR"),
    "CARGO_MANIFEST_PATH": os.environ.get("CARGO_MANIFEST_PATH"),
    "CARGO_PKG_NAME": os.environ.get("CARGO_PKG_NAME"),
    "CARGO_PKG_VERSION": os.environ.get("CARGO_PKG_VERSION"),
    "CARGO_PKG_VERSION_MAJOR": os.environ.get("CARGO_PKG_VERSION_MAJOR"),
    "CARGO_PKG_VERSION_MINOR": os.environ.get("CARGO_PKG_VERSION_MINOR"),
    "CARGO_PKG_VERSION_PATCH": os.environ.get("CARGO_PKG_VERSION_PATCH"),
    "CARGO_PKG_VERSION_PRE": os.environ.get("CARGO_PKG_VERSION_PRE"),
    "CARGO_BIN_EXE_rusterm": os.environ.get("CARGO_BIN_EXE_rusterm"),
    "DYLD_FALLBACK_LIBRARY_PATH": os.environ.get("DYLD_FALLBACK_LIBRARY_PATH"),
}
with open(os.environ["FAKE_CARGO_ENV_LOG"], "a", encoding="utf-8") as f:
    f.write(json.dumps(entry) + "\n")
' "$run"
    fi
fi
echo "start $run" >> "\$FAKE_CARGO_LOG"
echo "output of $run"
if [[ -n "\$FAKE_CARGO_MEET" ]]; then
    tries=0
    while [[ \$(grep -c '^start ' "\$FAKE_CARGO_LOG") -lt 2 ]]; do
        tries=\$((tries + 1))
        [[ \$tries -lt 200 ]] || exit 7
        sleep 0.1
    done
else
    sleep 0.02
fi
echo "end $run" >> "\$FAKE_CARGO_LOG"
[[ " \$FAKE_CARGO_FAIL " != *" $key "* ]] || exit 101
exit 0
EOF
    chmod 755 "$path"
}

if [[ $build == 1 ]]; then
    echo "build" >> "$FAKE_CARGO_LOG"
    [[ " $FAKE_CARGO_FAIL " != *" build "* ]] || exit 101
    replace_bin 0
    inode "$FAKE_BIN" > "$FAKE_BIN_INO"
    mkdir -p "$FAKE_DEPS"
    python3 -I -c '
import json, os, sys
manifest = os.path.join(sys.argv[1], "Cargo.toml")
pkg_id = f"path+file://{sys.argv[1]}#rusterm@0.0.0"
print(json.dumps({
    "reason": "compiler-artifact",
    "package_id": pkg_id,
    "manifest_path": manifest,
    "target": {"kind": ["bin"], "name": "rusterm"},
    "profile": {"test": False},
    "executable": os.environ["FAKE_BIN"],
}))
' "$PWD"
    for run in "${runs[@]}"; do
        key="${run#--test }"
        [[ " $FAKE_CARGO_OMIT " != *" $key "* ]] || continue
        case "$run" in
            --lib) kind="lib"; name="rusterm"; exe="$FAKE_DEPS/lib-rusterm" ;;
            --bins) kind="bin"; name="rusterm"; exe="$FAKE_DEPS/bin-rusterm" ;;
            --test\ *) kind="test"; name="$key"; exe="$FAKE_DEPS/test-$name" ;;
            *) continue ;;
        esac
        write_exe "$exe" "$run"
        python3 -I -c '
import json, os, sys
manifest = os.path.join(sys.argv[1], "Cargo.toml")
pkg_id = f"path+file://{sys.argv[1]}#rusterm@0.0.0"
print(json.dumps({
    "reason": "compiler-artifact",
    "package_id": pkg_id,
    "manifest_path": manifest,
    "target": {"kind": [sys.argv[2]], "name": sys.argv[3]},
    "profile": {"test": True},
    "executable": sys.argv[4],
}))
' "$PWD" "$kind" "$name" "$exe"
    done
    exit 0
fi

status=0
for run in "${runs[@]}"; do
    if [[ "$run" != "--doc" ]]; then
        if [[ -n "$FAKE_CARGO_CHECK_BIN" ]]; then
            echo "cargo-test $run" >> "$FAKE_CARGO_LOG"
            replace_bin 1
        else
            replace_bin 0
        fi
    fi
    echo "start $run" >> "$FAKE_CARGO_LOG"
    echo "output of $run"
    if [[ -n "$FAKE_CARGO_MEET" ]]; then
        tries=0
        while [[ $(grep -c '^start ' "$FAKE_CARGO_LOG") -lt 2 ]]; do
            tries=$((tries + 1))
            [[ $tries -lt 200 ]] || exit 7
            sleep 0.1
        done
    else
        sleep 0.02
    fi
    echo "end $run" >> "$FAKE_CARGO_LOG"
    key="${run#--test }"
    [[ " $FAKE_CARGO_FAIL " != *" $key "* ]] || status=101
done
exit $status
"##;

/// No other target runs beside these. The files fail when what they wait for
/// comes only a second or two late. The unit tests have many of that kind, and
/// alone they run as they did when everything ran one after the other.
const ALONE: [&str; 18] = [
    "--lib",
    "--test ask_user",
    "--test control_waits",
    "--test daemon_find_clear",
    "--test late_answer",
    "--test link_open_failed",
    "--test links",
    "--test live",
    "--test new_tabs",
    "--test quick_tabs",
    "--test rename_standin",
    "--test run_button",
    "--test seen",
    "--test small_waits",
    "--test start_disk",
    "--test window_redraws",
    "--test window_waits",
    "--test workspace",
];

/// These use the processor or the disk, so they get slower beside each other
/// instead of faster: one of them at a time.
const HEAVY: [&str; 6] = [
    "--test beside_old_app",
    "--test bundle_folders",
    "--test bundle_names",
    "--test bundle_rush",
    "--test move_in",
    "--test rush_pair",
];

struct PartRun {
    output: Output,
    log: Vec<String>,
    env_log: Vec<serde_json::Value>,
    fake_cargo: String,
    fake_bin: String,
    fake_bin_dir: String,
    fake_deps: String,
}

impl PartRun {
    /// The targets that ran, each as often as it ran, and whatever else the
    /// script asked of cargo.
    fn runs(&self) -> Vec<String> {
        let mut runs: Vec<String> = self
            .log
            .iter()
            .filter(|line| *line != "build" && !line.starts_with("end "))
            .map(|line| line.strip_prefix("start ").unwrap_or(line).to_owned())
            .collect();
        runs.sort();
        runs
    }

    fn text(&self) -> String {
        format!(
            "{}{}",
            String::from_utf8_lossy(&self.output.stdout),
            String::from_utf8_lossy(&self.output.stderr)
        )
    }
}

fn sorted(mut list: Vec<String>) -> Vec<String> {
    list.sort();
    list
}

fn run_part_with_fake_cargo(label: &str, part: &str, fail: &[&str], meet: bool) -> PartRun {
    run_part_with_options(label, part, fail, &[], meet, false)
}

fn run_part_with_options(
    label: &str,
    part: &str,
    fail: &[&str],
    omit: &[&str],
    meet: bool,
    check_bin: bool,
) -> PartRun {
    let dir = std::env::temp_dir().join(format!("ci-parts-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cargo = dir.join("cargo");
    std::fs::write(&cargo, FAKE_CARGO).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    let bin_dir = dir.join("profile");
    let deps_dir = bin_dir.join("deps");
    std::fs::create_dir_all(&deps_dir).unwrap();
    let fake_bin = bin_dir.join("rusterm");
    let fake_bin_ino = dir.join("rusterm.ino");
    let log = dir.join("runs.txt");
    let env_log = dir.join("env.jsonl");
    let path = format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = Command::new(root().join("scripts/test-part.sh"))
        .arg(part)
        .env("PATH", path)
        .env("REAL_CARGO", env!("CARGO"))
        .env("FAKE_BIN", &fake_bin)
        .env("FAKE_BIN_INO", &fake_bin_ino)
        .env("FAKE_DEPS", &deps_dir)
        .env("FAKE_CARGO_LOG", &log)
        .env(
            "FAKE_CARGO_ENV_LOG",
            if check_bin {
                env_log.as_os_str()
            } else {
                std::ffi::OsStr::new("")
            },
        )
        .env("FAKE_CARGO_FAIL", fail.join(" "))
        .env("FAKE_CARGO_OMIT", omit.join(" "))
        .env("FAKE_CARGO_MEET", if meet { "1" } else { "" })
        .env("FAKE_CARGO_CHECK_BIN", if check_bin { "1" } else { "" })
        .env_remove("RUSTERM_TEST_JOBS")
        .output()
        .expect("scripts/test-part.sh starts");
    let log = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let env_log = std::fs::read_to_string(&env_log)
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    PartRun {
        output,
        log,
        env_log,
        fake_cargo: cargo.display().to_string(),
        fake_bin: fake_bin.display().to_string(),
        fake_bin_dir: bin_dir.display().to_string(),
        fake_deps: deps_dir.display().to_string(),
    }
}

#[test]
fn a_clean_part_builds_first_and_runs_each_whole_target_once() {
    for part in PARTS {
        let run = run_part_with_fake_cargo(&format!("clean-{part}"), part, &[], false);
        assert_eq!(run.output.status.code(), Some(0), "{}", run.text());
        assert_eq!(run.log.first().map(String::as_str), Some("build"));
        assert_eq!(run.log.iter().filter(|line| *line == "build").count(), 1);
        assert_eq!(run.runs(), sorted(listed(part)));
    }
}

#[test]
fn the_files_of_a_part_run_at_the_same_time() {
    let run = run_part_with_fake_cargo("meet", "2", &[], true);
    assert_eq!(run.output.status.code(), Some(0), "{}", run.text());
}

#[test]
fn a_file_that_measures_time_runs_alone() {
    let mut seen = 0;
    for part in PARTS {
        let run = run_part_with_fake_cargo(&format!("alone-{part}"), part, &[], false);
        for name in ALONE {
            let start = format!("start {name}");
            let Some(at) = run.log.iter().position(|line| *line == start) else {
                continue;
            };
            seen += 1;
            assert_eq!(run.log[at + 1], format!("end {name}"), "{name}");
            // Nothing that started before it still runs.
            let before = &run.log[..at];
            let count = |word: &str| before.iter().filter(|l| l.starts_with(word)).count();
            assert_eq!(count("start "), count("end "), "{name}");
        }
    }
    assert_eq!(seen, ALONE.len());
}

#[test]
fn a_build_that_fails_runs_no_test() {
    let run = run_part_with_fake_cargo("no-build", "1", &["build"], false);
    assert_eq!(run.output.status.code(), Some(101), "{}", run.text());
    assert_eq!(run.log, ["build"]);
}

#[test]
fn a_failed_test_file_does_not_stop_the_other_files_of_its_part() {
    let run = run_part_with_fake_cargo("part-2", "2", &["menu_height"], false);
    assert_eq!(run.output.status.code(), Some(101), "{}", run.text());
    assert_eq!(run.runs(), sorted(listed("2")));
    // Its output is shown, and the end names it.
    let text = run.text();
    assert!(text.contains("output of --test menu_height"), "{text}");
    assert!(text.contains("failed: --test menu_height"), "{text}");
}

#[test]
fn a_failed_file_that_runs_alone_fails_its_part() {
    let part = PARTS
        .into_iter()
        .find(|part| listed(part).contains(&"--test new_tabs".to_owned()))
        .unwrap();
    let run = run_part_with_fake_cargo("alone-fails", part, &["new_tabs"], false);
    assert_eq!(run.output.status.code(), Some(101), "{}", run.text());
    assert_eq!(run.runs(), sorted(listed(part)));
}

#[test]
fn the_doc_tests_of_part_1_run_when_a_test_of_part_1_failed() {
    let run = run_part_with_fake_cargo("part-1-test", "1", &["hive"], false);
    assert_eq!(run.output.status.code(), Some(101), "{}", run.text());
    assert_eq!(run.runs(), sorted(listed("1")));
}

#[test]
fn a_failed_doc_test_fails_part_1_and_the_tests_still_run() {
    let run = run_part_with_fake_cargo("part-1-doc", "1", &["--doc"], false);
    assert_eq!(run.output.status.code(), Some(101), "{}", run.text());
    assert_eq!(run.runs(), sorted(listed("1")));
}

/// A name with a typing error would be left out without a word: the file would
/// run beside others, or stay in part 2.
#[test]
fn every_name_in_the_lists_of_the_script_is_a_test_file() {
    let script = std::fs::read_to_string(root().join("scripts/test-part.sh")).unwrap();
    let list = |name: &str| -> Vec<String> {
        let start = format!("\n{name}=\"");
        let rest = script.split_once(&start).expect(name).1;
        let names = rest.split_once('"').expect(name).0;
        names.split_whitespace().map(str::to_owned).collect()
    };
    let lists = ["part_1", "alone", "heavy"];
    for name in lists.into_iter().flat_map(list) {
        let file = root().join("tests").join(format!("{name}.rs"));
        assert!(file.is_file(), "scripts/test-part.sh names {name}");
    }
    let alone = list("alone").into_iter().map(|n| format!("--test {n}"));
    assert_eq!(sorted(alone.collect()), ALONE[1..]);
    let heavy = list("heavy").into_iter().map(|n| format!("--test {n}"));
    assert_eq!(sorted(heavy.collect()), HEAVY);
}

/// The next split needs the times, without reading the whole log (#487).
#[test]
fn a_part_ends_with_its_times() {
    let run = run_part_with_fake_cargo("times", "2", &[], false);
    let text = run.text();
    let table = text.split_once("== times of part 2 ==").expect(&text).1;
    let lines: Vec<&str> = table.trim().lines().collect();
    assert!(lines[0].ends_with("s  build"), "{table}");
    assert!(lines[1].ends_with("s  the whole part"), "{table}");
    let slowest = &lines[2..];
    assert_eq!(slowest.len(), 10, "{table}");
    for line in slowest {
        let (seconds, target) = line.trim().split_once("s  ").expect(line);
        seconds.parse::<u32>().expect(line);
        assert!(listed("2").contains(&target.to_owned()), "{line}");
    }
}

/// The runner has three cores: one heavy file, and two that mostly wait.
#[test]
fn heavy_files_run_one_at_a_time_and_at_most_three_runs_go_on() {
    let mut seen = 0;
    for part in PARTS {
        let run = run_part_with_fake_cargo(&format!("heavy-{part}"), part, &[], false);
        let (mut running, mut heavy) = (0, 0);
        for line in &run.log {
            let (step, target) = if let Some(target) = line.strip_prefix("start ") {
                (1, target)
            } else if let Some(target) = line.strip_prefix("end ") {
                (-1, target)
            } else {
                continue;
            };
            running += step;
            if HEAVY.contains(&target) {
                heavy += step;
                seen += i32::from(step == 1);
            }
            assert!(heavy <= 1, "{line}: two heavy files at once");
            assert!(running <= 3, "{line}: {running} at once");
        }
    }
    assert_eq!(seen, i32::try_from(HEAVY.len()).unwrap());
}

/// On macOS, cargo removes and replaces the built program even when nothing is
/// rebuilt. Running `cargo test --test ...` in parallel therefore leaves the
/// program missing for a moment (#324).
#[test]
fn the_program_stays_the_same_file_and_cargo_is_not_called_per_target() {
    let sysroot = String::from_utf8(
        Command::new("rustc")
            .args(["--print", "sysroot"])
            .output()
            .expect("rustc starts")
            .stdout,
    )
    .unwrap()
    .trim()
    .to_owned();
    let manifest_dir = root().display().to_string();
    let manifest_path = root().join("Cargo.toml").display().to_string();
    let version = env!("CARGO_PKG_VERSION");
    let mut parts = version.splitn(2, '-');
    let core = parts.next().unwrap();
    let pre = parts.next().unwrap_or("");
    let nums: Vec<&str> = core.split('.').collect();

    for part in PARTS {
        let run = run_part_with_options(&format!("steady-{part}"), part, &[], &[], false, true);
        assert_eq!(run.output.status.code(), Some(0), "{}", run.text());
        assert_eq!(
            run.log
                .iter()
                .filter(|line| line.starts_with("bin-missing ")
                    || line.starts_with("bin-changed ")
                    || line.starts_with("cargo-test "))
                .collect::<Vec<_>>(),
            Vec::<&String>::new(),
            "log: {:?}",
            run.log
        );
        assert_eq!(run.runs(), sorted(listed(part)));
        let expected_env: Vec<String> = listed(part).into_iter().filter(|t| t != "--doc").collect();
        assert_eq!(
            run.env_log.len(),
            expected_env.len(),
            "env entries for part {part}"
        );
        for entry in &run.env_log {
            let target = entry["target"].as_str().unwrap();
            assert_eq!(
                entry["cwd"].as_str(),
                Some(manifest_dir.as_str()),
                "{target}"
            );
            assert_eq!(
                entry["CARGO"].as_str(),
                Some(run.fake_cargo.as_str()),
                "{target}"
            );
            assert_eq!(
                entry["CARGO_MANIFEST_DIR"].as_str(),
                Some(manifest_dir.as_str()),
                "{target}"
            );
            assert_eq!(
                entry["CARGO_MANIFEST_PATH"].as_str(),
                Some(manifest_path.as_str()),
                "{target}"
            );
            assert_eq!(
                entry["CARGO_PKG_NAME"].as_str(),
                Some("rusterm"),
                "{target}"
            );
            assert_eq!(
                entry["CARGO_PKG_VERSION"].as_str(),
                Some(version),
                "{target}"
            );
            assert_eq!(
                entry["CARGO_PKG_VERSION_MAJOR"].as_str(),
                Some(nums[0]),
                "{target}"
            );
            assert_eq!(
                entry["CARGO_PKG_VERSION_MINOR"].as_str(),
                Some(nums[1]),
                "{target}"
            );
            assert_eq!(
                entry["CARGO_PKG_VERSION_PATCH"].as_str(),
                Some(nums[2]),
                "{target}"
            );
            assert_eq!(
                entry["CARGO_PKG_VERSION_PRE"].as_str(),
                Some(pre),
                "{target}"
            );
            if target.starts_with("--test ") {
                assert_eq!(
                    entry["CARGO_BIN_EXE_rusterm"].as_str(),
                    Some(run.fake_bin.as_str()),
                    "{target}"
                );
            }
            if cfg!(target_os = "macos") {
                let dylib = entry["DYLD_FALLBACK_LIBRARY_PATH"].as_str().unwrap_or("");
                let dirs: Vec<&str> = dylib.split(':').collect();
                assert!(
                    dirs.contains(&run.fake_bin_dir.as_str()),
                    "{target}: {dylib}"
                );
                assert!(dirs.contains(&run.fake_deps.as_str()), "{target}: {dylib}");
                assert!(
                    dirs.contains(&format!("{sysroot}/lib").as_str()),
                    "{target}: {dylib}"
                );
            }
        }
    }
}

#[test]
fn a_target_without_a_built_executable_fails_the_part() {
    let run = run_part_with_options("omit", "2", &[], &["menu_height"], false, false);
    assert!(!run.output.status.success(), "{}", run.text());
    let text = run.text();
    assert!(text.contains("menu_height"), "{text}");
}
