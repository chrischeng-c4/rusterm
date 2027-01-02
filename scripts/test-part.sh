#!/bin/bash
# Run one of the two parts of the tests. CI runs both at the same time (#260).
# Together they run what `cargo test --workspace --locked` runs.
# Usage: test-part.sh [--list] 1|2
#   --list  Print what the part runs, one target on each line, and run nothing.
#
# The part builds its targets once and then runs the built test programs at the
# same time (#487), without calling cargo per target (#324): on macOS, cargo
# removes and replaces the built binary even when nothing is rebuilt, so another
# test running at the same time can get ENOENT when spawning it. Each file is
# still one program, so what a lock inside a file keeps apart stays apart.
# Beside one heavy file run RUSTERM_TEST_JOBS others, by default 2.
set -euo pipefail

# One target, its output in a file and then in one piece on the screen. The
# script calls itself for this.
if [[ "${1:-}" == "--one" ]]; then
    logs="$2"
    target="$3"
    file="$logs/${target// /_}"
    status=0
    SECONDS=0
    python3 -I -c '
import json, os, subprocess, sys

with open(sys.argv[1], "r", encoding="utf-8") as f:
    plan = json.load(f)
target = sys.argv[2]
exes = plan["executables"]
if not exes:
    print(f"missing built executable for {target}", file=sys.stderr)
    sys.exit(1)
env = os.environ.copy()
env.update(plan["env"])
status = 0
for exe in exes:
    print(f"     Running {target} ({exe})", flush=True)
    rc = subprocess.run([exe], cwd=plan["cwd"], env=env).returncode
    if rc < 0:
        rc = 128 - rc
    if status == 0 and rc != 0:
        status = rc
sys.exit(status)
' "$file.run" "$target" >"$file.log" 2>&1 || status=$?
    echo "$status" >"$file.status"
    echo "$SECONDS" >"$file.seconds"
    until mkdir "$logs/printing" 2>/dev/null; do sleep 0.1; done
    cat "$file.log"
    rmdir "$logs/printing"
    exit 0
fi

cd "$(dirname "$0")/.."

# Part 1 is the unit tests, the doc tests and these files. Part 2 is every other
# file in tests/, so a new file needs no change here. When the parts need
# clearly different times on CI, move a file. The slowest come first, so that
# none of them starts last.
part_1="start_on_show message_draft bundle_rush control_starts daemon_reopen hive ask_user new_tabs control_waits"

# These use the processor or the disk, so they get slower beside each other
# instead of faster: one of them at a time. The others mostly wait. The runner
# has three cores.
heavy="move_in rush_pair bundle_rush bundle_names bundle_folders beside_old_app"

# These and the unit tests run after the others, with nothing beside them: they
# fail when what they wait for comes a second or two late. The unit tests have
# many tests of that kind.
alone="ask_user control_waits daemon_find_clear late_answer link_open_failed links live new_tabs quick_tabs rename_standin run_button seen small_waits start_disk window_redraws window_waits workspace"

list=""
if [[ "${1:-}" == "--list" ]]; then
    list=1
    shift
fi
part="${1:-}"
if [[ $# -ne 1 || ! "$part" =~ ^[12]$ ]]; then
    echo "usage: test-part.sh [--list] 1|2" >&2
    exit 1
fi

targets=()
if [[ "$part" == 1 ]]; then
    targets+=(--lib --bins)
    for name in $part_1; do
        targets+=("--test $name")
    done
else
    for file in tests/*.rs; do
        name="$(basename "$file" .rs)"
        [[ " $part_1 " == *" $name "* ]] || targets+=("--test $name")
    done
fi

if [[ -n "$list" ]]; then
    printf '%s\n' "${targets[@]}"
    [[ "$part" != 1 ]] || echo "--doc"
    exit 0
fi

one_by_one=()
together=()
later=()
for target in "${targets[@]}"; do
    if [[ "$target" == --lib || " $alone " == *" ${target#--test } "* ]]; then
        later+=("$target")
    elif [[ " $heavy " == *" ${target#--test } "* ]]; then
        one_by_one+=("$target")
    else
        together+=("$target")
    fi
done

logs="$(mktemp -d "${TMPDIR:-/tmp}/test-part.XXXXXX")"
trap 'rm -rf "$logs"' EXIT

SECONDS=0
# One build for all, so that nothing calls cargo while the tests run (#324).
# shellcheck disable=SC2068 # "--test NAME" is two arguments.
cargo test --workspace --locked --no-run --message-format=json-render-diagnostics ${targets[@]} >"$logs/build.jsonl"
build=$SECONDS

cargo_bin="$(command -v cargo)"
cargo metadata --no-deps --offline --format-version 1 >"$logs/metadata.json"
rustc_sysroot="$(rustc --print sysroot)"
rustc_host="$(rustc -vV | sed -n 's/^host: //p')"

python3 -I - "$logs" "$cargo_bin" "$rustc_sysroot" "$rustc_host" "${targets[@]}" <<'PY'
import json, os, sys

logs, cargo_bin, sysroot, host = sys.argv[1:5]
targets = sys.argv[5:]

with open(os.path.join(logs, "metadata.json"), "r", encoding="utf-8") as f:
    metadata = json.load(f)

packages = {}
for pkg in metadata["packages"]:
    manifest = os.path.normpath(pkg["manifest_path"])
    packages[manifest] = pkg

bin_exes = {}
profile_dirs = []
matched = {t: [] for t in targets}

def add_unique(items, value):
    if value and value not in items:
        items.append(value)

with open(os.path.join(logs, "build.jsonl"), "r", encoding="utf-8") as f:
    for line in f:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        if msg.get("reason") != "compiler-artifact":
            continue
        exe = msg.get("executable")
        if not exe:
            continue
        manifest = os.path.normpath(msg.get("manifest_path", ""))
        if manifest not in packages:
            continue
        kind = msg.get("target", {}).get("kind", [])
        name = msg.get("target", {}).get("name", "")
        is_test = bool(msg.get("profile", {}).get("test", False))
        if not is_test and "bin" in kind:
            bin_exes.setdefault(manifest, {})[name] = exe
            add_unique(profile_dirs, os.path.dirname(exe))
        if not is_test:
            continue
        if "lib" in kind and "--lib" in matched:
            add_unique(matched["--lib"], (manifest, exe))
        if "bin" in kind and "--bins" in matched:
            add_unique(matched["--bins"], (manifest, exe))
        if "test" in kind:
            key = f"--test {name}"
            if key in matched:
                add_unique(matched[key], (manifest, exe))

def pkg_env(pkg, manifest):
    version = pkg.get("version") or ""
    core, _, pre = version.split("+", 1)[0].partition("-")
    nums = (core.split(".") + ["", "", ""])[:3]
    return {
        "CARGO": cargo_bin,
        "CARGO_MANIFEST_DIR": os.path.dirname(manifest),
        "CARGO_MANIFEST_PATH": manifest,
        "CARGO_PKG_AUTHORS": ":".join(pkg.get("authors") or []),
        "CARGO_PKG_DESCRIPTION": pkg.get("description") or "",
        "CARGO_PKG_HOMEPAGE": pkg.get("homepage") or "",
        "CARGO_PKG_LICENSE": pkg.get("license") or "",
        "CARGO_PKG_LICENSE_FILE": pkg.get("license_file") or "",
        "CARGO_PKG_NAME": pkg.get("name") or "",
        "CARGO_PKG_README": pkg.get("readme") or "",
        "CARGO_PKG_REPOSITORY": pkg.get("repository") or "",
        "CARGO_PKG_RUST_VERSION": pkg.get("rust_version") or "",
        "CARGO_PKG_VERSION": version,
        "CARGO_PKG_VERSION_MAJOR": nums[0],
        "CARGO_PKG_VERSION_MINOR": nums[1],
        "CARGO_PKG_VERSION_PATCH": nums[2],
        "CARGO_PKG_VERSION_PRE": pre,
    }

def dylib_fallback(exes):
    dirs = []
    for d in profile_dirs:
        add_unique(dirs, d)
    for exe in exes:
        deps_dir = os.path.dirname(exe)
        add_unique(dirs, os.path.dirname(deps_dir))
        add_unique(dirs, deps_dir)
    if sysroot and host:
        add_unique(dirs, os.path.join(sysroot, "lib", "rustlib", host, "lib"))
    if sysroot:
        add_unique(dirs, os.path.join(sysroot, "lib"))
    existing = os.environ.get("DYLD_FALLBACK_LIBRARY_PATH")
    if existing:
        for d in existing.split(":"):
            add_unique(dirs, d)
    else:
        home = os.environ.get("HOME", "")
        if home:
            add_unique(dirs, os.path.join(home, "lib"))
        add_unique(dirs, "/usr/local/lib")
        add_unique(dirs, "/usr/lib")
    return ":".join(dirs)

missing = []
for target in targets:
    entries = matched[target]
    if not entries:
        missing.append(target)
        continue
    manifest = entries[0][0]
    exes = [exe for _, exe in entries]
    pkg = packages[manifest]
    env = pkg_env(pkg, manifest)
    if target.startswith("--test "):
        for name, exe in bin_exes.get(manifest, {}).items():
            env[f"CARGO_BIN_EXE_{name}"] = exe
    if sys.platform == "darwin":
        env["DYLD_FALLBACK_LIBRARY_PATH"] = dylib_fallback(exes)
    plan_path = os.path.join(logs, target.replace(" ", "_") + ".run")
    with open(plan_path, "w", encoding="utf-8") as f:
        json.dump({"cwd": os.path.dirname(manifest), "env": env, "executables": exes}, f)

if missing:
    for target in missing:
        print(f"missing built executable for {target}", file=sys.stderr)
    sys.exit(1)
PY

script="scripts/test-part.sh"
# The heavy ones in a row of their own, beside the others.
(
    for target in ${one_by_one[@]+"${one_by_one[@]}"}; do
        "$script" --one "$logs" "$target"
    done
) &
heavy_row=$!
printf '%s\0' "${together[@]}" |
    xargs -0 -n 1 -P "${RUSTERM_TEST_JOBS:-2}" "$script" --one "$logs"
wait "$heavy_row"
for target in ${later[@]+"${later[@]}"}; do
    "$script" --one "$logs" "$target"
done

# A failure does not stop what is behind it, so one run shows every failure
# (#290). The part still fails, with the status of the first target that failed.
# A target without a status did not run, and that is a failure too.
status=0
for target in "${targets[@]}"; do
    one="$(cat "$logs/${target// /_}.status" 2>/dev/null || echo 1)"
    if [[ "$one" != 0 ]]; then
        echo "failed: $target" >&2
        [[ "$status" != 0 ]] || status=$one
    fi
done
if [[ "$part" == 1 ]]; then
    # Cargo does not run doc tests together with chosen targets.
    doc_status=0
    cargo test --workspace --locked --no-fail-fast --doc || doc_status=$?
    [[ "$status" != 0 ]] || status=$doc_status
fi

# For the next split of the parts: no need to read the whole log.
for target in "${targets[@]}"; do
    echo "$(cat "$logs/${target// /_}.seconds" 2>/dev/null || echo 0) $target"
done | sort -rn >"$logs/times"
printf '== times of part %s ==\n%5ss  build\n%5ss  the whole part\n' "$part" "$build" "$SECONDS"
head -n 10 "$logs/times" | while read -r seconds target; do
    printf '%5ss  %s\n' "$seconds" "$target"
done
exit "$status"
