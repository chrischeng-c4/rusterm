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
/// workspace. Each target that the script runs goes to `$FAKE_CARGO_LOG` as
/// `start` and, a moment later, `end`, with the target as the script names it
/// (`--lib`, `--bins`, `--test NAME`, `--doc`). An argument that is none of
/// those and could choose among the tests is logged as `other`. A build
/// (`--no-run`) logs `build`. A target named in `$FAKE_CARGO_FAIL` fails with
/// status 101, as cargo does, and `build` there fails the build. With
/// `$FAKE_CARGO_MEET` a run ends only when a second one has started.
const FAKE_CARGO: &str = r##"#!/bin/bash
runs=()
build=0
args=("$@")
[[ "${args[0]}" == test ]] || echo "other ${args[0]}" >> "$FAKE_CARGO_LOG"
for ((i = 1; i < ${#args[@]}; i++)); do
    case "${args[$i]}" in
        --workspace|--locked|--no-fail-fast) ;;
        --no-run) build=1 ;;
        --doc|--lib|--bins) runs+=("${args[$i]}") ;;
        --test) i=$((i + 1)); runs+=("--test ${args[$i]}") ;;
        *) echo "other ${args[$i]}" >> "$FAKE_CARGO_LOG" ;;
    esac
done
if [[ $build == 1 ]]; then
    echo "build" >> "$FAKE_CARGO_LOG"
    [[ " $FAKE_CARGO_FAIL " != *" build "* ]] || exit 101
    exit 0
fi
# A run that died while it printed leaves the folder that says so.
if [[ -n "$FAKE_CARGO_STALE_LOCK" ]]; then
    for logs in "$TMPDIR"/test-part.*; do
        [[ ! -d "$logs" ]] || mkdir "$logs/printing" 2>/dev/null
    done
fi
status=0
for run in "${runs[@]}"; do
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
    let dir = std::env::temp_dir().join(format!("ci-parts-{}-{label}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cargo = dir.join("cargo");
    std::fs::write(&cargo, FAKE_CARGO).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    let log = dir.join("runs.txt");
    let path = format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let output = Command::new(root().join("scripts/test-part.sh"))
        .arg(part)
        .env("PATH", path)
        .env("FAKE_CARGO_LOG", &log)
        .env("FAKE_CARGO_FAIL", fail.join(" "))
        .env("FAKE_CARGO_MEET", if meet { "1" } else { "" })
        .env_remove("RUSTERM_TEST_JOBS")
        .output()
        .expect("scripts/test-part.sh starts");
    let log = std::fs::read_to_string(&log)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect();
    let _ = std::fs::remove_dir_all(&dir);
    PartRun { output, log }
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

/// The output of a file comes when it ends, so a hung one would be unknown when
/// the job reaches its time limit.
#[test]
fn each_file_is_named_when_it_starts() {
    let run = run_part_with_fake_cargo("starts", "2", &[], false);
    let text = run.text();
    for target in listed("2") {
        let start = text.find(&format!("start {target}\n"));
        let output = text.find(&format!("output of {target}\n"));
        assert!(start.is_some() && start < output, "{target}: {text}");
    }
}

/// A run that dies while it prints must not keep the others waiting until the
/// job reaches its time limit.
#[test]
fn a_print_lock_that_is_left_behind_is_not_waited_for_for_ever() {
    let dir = std::env::temp_dir().join(format!("ci-parts-{}-stale", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cargo = dir.join("cargo");
    std::fs::write(&cargo, FAKE_CARGO).unwrap();
    std::fs::set_permissions(&cargo, std::fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!(
        "{}:{}",
        dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut child = Command::new(root().join("scripts/test-part.sh"))
        .arg("1")
        .env("PATH", path)
        .env("TMPDIR", &dir)
        .env("FAKE_CARGO_LOG", dir.join("runs.txt"))
        .env("FAKE_CARGO_FAIL", "")
        .env("FAKE_CARGO_MEET", "")
        .env("FAKE_CARGO_STALE_LOCK", "1")
        .env("RUSTERM_PRINT_WAIT", "1")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("scripts/test-part.sh starts");
    let began = std::time::Instant::now();
    let mut late = false;
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        // Without an end of the wait, take the folders away so the test ends.
        if began.elapsed() > std::time::Duration::from_secs(60) {
            late = true;
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let _ = std::fs::remove_dir(entry.path().join("printing"));
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    };
    let _ = std::fs::remove_dir_all(&dir);
    assert!(!late, "it waited for the lock");
    assert!(status.success(), "{status:?}");
}
