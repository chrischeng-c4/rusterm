#!/bin/bash
# Check a finished Rusterm.app of the main channel: its signature, its programs, and that it uses the
# rush inside it. The app is asked for its version with an empty home folder. No window opens, and
# nothing outside a temporary folder changes. See docs/release-dmg.md.
# Usage: check-app.sh <path to Rusterm.app>
# RUSTERM_DIR names another checkout to read the versions from (tests).
set -euo pipefail
root="$(cd "$(dirname "$0")/.." && pwd)"
source "$root/scripts/names.sh"
dir="${RUSTERM_DIR:-$root}"

fail() {
    echo "error: $*" >&2
    exit 1
}

app="$(cd "${1:?usage: check-app.sh <path to Rusterm.app>}" && pwd -P)"
exe="$app/Contents/MacOS/$NAMES_MAIN_PROGRAM"
helper="$app/Contents/Helpers/$NAMES_RUSH_PROGRAM"
version="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$dir/Cargo.toml" | head -n 1)"
tag="$(sed -n 's/^tag=//p' "$dir/rush.pair")"
commit="$(sed -n 's/^commit=//p' "$dir/rush.pair")"
[[ -n "$version" && "$tag" == v* && "$commit" =~ ^[0-9a-f]{40}$ ]] || fail "cannot read the versions in $dir"

/usr/bin/codesign --verify --deep --strict "$app" || fail "the signature of $app is not valid"
signature="$(/usr/bin/codesign -d -vv "$helper" 2>&1)"
[[ $'\n'"$signature"$'\n' == *$'\n'"Identifier=$NAMES_RUSH_SIGN_IDENTIFIER"$'\n'* ]] \
    || fail "rush in the app is not signed as $NAMES_RUSH_SIGN_IDENTIFIER: $signature"
for program in "$exe" "$helper"; do
    archs="$(/usr/bin/lipo -archs "$program")"
    [[ "$archs" == arm64 ]] || fail "$program is for $archs, not only for arm64"
done
named="$(cat "$app/Contents/Resources/$NAMES_RUSH_SHA_FILE")"
[[ "$named" == "$commit" ]] || fail "$NAMES_RUSH_SHA_FILE in the app names $named, not $commit"

work="$(cd "$(mktemp -d "$NAMES_CHECK_TMP")" && pwd -P)"
trap 'rm -rf "$work"' EXIT

# Asks the app for its version with the home folder $1. Returns 75 when the app got no version from rush.
ask() {
    python3 -I -c '
import json, os, subprocess, sys
exe, home, tmp, version, tag, commit = sys.argv[1:]
env = {"HOME": home, "PATH": "/usr/bin:/bin", "TMPDIR": tmp}
try:
    done = subprocess.run([exe, "--version", "--json"], env=env, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, timeout=60)
except subprocess.TimeoutExpired:
    sys.exit("error: the app did not end within 60 seconds")
if done.returncode != 0:
    sys.exit("error: the app ended with exit status %d" % done.returncode)
print(done.stdout.decode(errors="replace").strip())
report = json.loads(done.stdout)
rush = report.get("rush") or {}
if not rush.get("version"):
    sys.exit(75)
for name, found, want in [
    ("version", report.get("version"), version),
    ("expected_rush_sha", report.get("expected_rush_sha"), commit),
    ("expected_rush_tag", report.get("expected_rush_tag"), tag),
    ("rush.version", rush.get("version"), tag[1:]),
    ("rush.git_sha", rush.get("git_sha"), commit),
    ("rush.dirty", rush.get("dirty"), False),
]:
    if found != want:
        sys.exit("error: the app reports %s %r, not %r" % (name, found, want))
' "$exe" "$1" "$work" "$version" "$tag" "$commit"
}

# The app waits only half a second for the version of rush, and the first start of a new copy can take
# longer. Then it is asked again, each time with a new home folder. A wrong version is never asked again.
for attempt in 1 2 3; do
    home="$work/home-$attempt"
    mkdir "$home"
    status=0
    ask "$home" || status=$?
    [[ "$status" -eq 75 ]] || break
    echo "The app got no version from rush (attempt $attempt)" >&2
done
[[ "$status" -ne 75 ]] || fail "the app did not report the version of rush in $attempt attempts"
[[ "$status" -eq 0 ]] || exit 1

# The copy that the app made is the proof that it used its own rush: there was no other one.
bin="$home/.$NAMES_MAIN_PROGRAM/rush/bin"
sum="$(/usr/bin/shasum -a 256 "$helper")"
copy="$bin/$commit-${sum:0:12}"
programs="$(find "$home" -type f -name "$NAMES_RUSH_PROGRAM")"
[[ -n "$programs" ]] || fail "the app made no copy of rush"
[[ "$programs" != *$'\n'* && "$programs" == "$bin/$commit-"*/"$NAMES_RUSH_PROGRAM" ]] \
    || fail "expected one copy of rush, at $copy, but found: $programs"
cmp -s "$programs" "$helper" || fail "$programs is not the rush of the app"
[[ "$programs" == "$copy/$NAMES_RUSH_PROGRAM" ]] || fail "the copy of rush is at $programs, not in $copy"
[[ "$(cat "$copy/$NAMES_RUSH_SHA_FILE")" == "$commit" ]] || fail "the copy of rush does not name $commit"
[[ "$(cd "$bin/current" && pwd -P)" == "$copy" ]] || fail "$bin/current does not lead to $copy"
[[ ! -e "$copy/$NAMES_RUSH_PREVIOUS_FILE" && ! -L "$copy/$NAMES_RUSH_PREVIOUS_FILE" ]] \
    || fail "there is a $NAMES_RUSH_PREVIOUS_FILE, but no version came before"

# Nothing of the app or of the copy may still run. The folders are given in the environment, so that
# the command line of this check does not contain them.
CHECK_APP="$app/Contents/" CHECK_HOME="$home/" python3 -I -c '
import os, subprocess, sys, time
folders = [os.environ["CHECK_APP"], os.environ["CHECK_HOME"]]
for attempt in range(10):
    lines = subprocess.run(["/bin/ps", "-axww", "-o", "pid=,command="], stdout=subprocess.PIPE,
                           check=True).stdout.decode(errors="replace").splitlines()
    left = [line for line in lines if any(folder in line for folder in folders)]
    if not left:
        sys.exit(0)
    time.sleep(0.3)
sys.exit("error: still running after the app ended:\n" + "\n".join(left))'

echo "Checked $app: rush $commit"
