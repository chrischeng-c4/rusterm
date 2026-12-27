#!/usr/bin/env bash
set -euo pipefail

# Rusterm + Rush macOS .app bundle & local atomic installer
#
# Usage:
#   bundle-app.sh                    Build & install ~/.local/bin/rush, ~/Applications/Rusterm.app, and ~/.local/bin/rusterm
#   bundle-app.sh --app-only         Install Rusterm and its CLI; ~/.local/bin/rush is not touched
#   bundle-app.sh --preview          Install Rusterm Preview.app and rusterm-preview only
#   bundle-app.sh --stage-dir <dir>  Build a signed bundle without installing or registering it
#
# Every channel has the paired rush inside the app (Contents/Helpers/rush, signed as com.faberline.rush),
# the licence texts (Contents/Resources/Licenses) and no path of the home folder. Only the default
# run, without --app-only, --preview or --stage-dir, also installs ~/.local/bin/rush.
#   bundle-app.sh --icon-only <path> Generate AppIcon.icns only at <path> (for testing/preview)
#   bundle-app.sh --skip-build       Package & install using pre-built release binaries
#   bundle-app.sh --print-target-dirs Print RUSTERM_TARGET_DIR and RUSH_TARGET_DIR for this checkout, then exit (no build)
#   bundle-app.sh --print-sign-identity Print the signing identity that would be used, or "adhoc", then exit (no build)
#   bundle-app.sh --sign-only <path> [--identifier <id>] Sign <path> (an app bundle or binary) with the signing identity, then exit (no build)
#   bundle-app.sh --prepare-rush     Fetch and check the Rush source of rush.pair, print its folder, then exit (no build)
#
# Signing: Rusterm.app and rush are signed with a stable code-signing identity, so macOS keeps the
# privacy grants (TCC) across rebuilds. The default identity is "Rusterm Local Signing". Create it once
# with scripts/create-signing-identity.sh. If it is not in the keychain, the script signs ad hoc and
# prints a warning. The install never creates the identity.
#
# Cargo target folders are per checkout, so two checkouts never share one folder:
#   <name>             "main" for the main checkout; the worktree folder name for a linked worktree.
#   <repo>             The folder name of the main checkout, read from git's common dir,
#                      so a linked worktree has the same repo name as the main checkout.
#   RUSTERM_TARGET_DIR  default /tmp/cargo-target/<repo>-<name>      (for example /tmp/cargo-target/rusterm-main)
#   RUSH_TARGET_DIR    default /tmp/cargo-target/rush-for-<repo>-<name>
#                      (one folder per rusterm checkout, so two rusterm worktrees do not share a rush folder)
#   Outside a git repo, <repo> is the folder name of RUSTERM_DIR and <name> is "main".
#
# Environment overrides:
#   RUSTERM_DIR        Path to rusterm repo (auto-detected when run from rusterm/scripts/)
#   RUSH_DIR          Build this Rush checkout instead of the paired one (development; the pair is said to be overridden)
#   RUSH_SHA          Build this Rush commit instead of the paired one (development; the tag is not checked)
#   RUSH_REMOTE       Rush repository to fetch from (default: https://github.com/chrischeng-c4/rush.git)
#   RUSTERM_RUSH_CACHE Folder of the fetched Rush copies (default: ~/Library/Caches/rusterm/rush)
#   RUSTERM_TARGET_DIR Cargo target dir for rusterm (default: per checkout, see above)
#   RUSH_TARGET_DIR   Cargo target dir for rush (default: per rusterm checkout, see above)
#   CARGO_BUILD_JOBS  Parallel rustc jobs (default: 2)
#   CARGO_OFFLINE     Pass --offline to cargo build when 1 (default: 1)
#   RUSTERM_SIGN_IDENTITY Code-signing identity name (default: "Rusterm Local Signing")

export PATH="$HOME/.cargo/bin:$PATH"
export CARGO_BUILD_JOBS="${CARGO_BUILD_JOBS:-2}"

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
source "$SCRIPT_DIR/names.sh"
source "$SCRIPT_DIR/home-paths.sh"

if [[ -z "${RUSTERM_DIR:-}" ]]; then
    if [[ -f "$SCRIPT_DIR/../Cargo.toml" ]] && grep -q 'name = "rusterm"' "$SCRIPT_DIR/../Cargo.toml"; then
        RUSTERM_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
    else
        RUSTERM_DIR="$HOME/faberline/rusterm"
    fi
fi

# Prints "<repo>-<name>" for the checkout at $1 (see the header).
checkout_id() {
    local dir="$1"
    local repo name common_dir git_dir toplevel
    if ! git -C "$dir" rev-parse --git-dir >/dev/null 2>&1; then
        printf '%s-main\n' "$(basename "$dir")"
        return
    fi
    common_dir="$(cd "$dir" && cd "$(git rev-parse --git-common-dir)" && pwd -P)"
    git_dir="$(cd "$dir" && cd "$(git rev-parse --git-dir)" && pwd -P)"
    repo="$(basename "$(dirname "$common_dir")")"
    if [[ "$git_dir" == "$common_dir" ]]; then
        name="main"
    else
        toplevel="$(cd "$dir" && git rev-parse --show-toplevel)"
        name="$(basename "$toplevel")"
    fi
    printf '%s-%s\n' "$repo" "$name"
}

# Rush comes from the pair in rush.pair (see docs/rush-upgrade.md). RUSH_DIR is only set for development.
RUSH_DIR="${RUSH_DIR:-}"
RUSH_REMOTE="${RUSH_REMOTE:-https://github.com/chrischeng-c4/rush.git}"
RUSH_CACHE_DIR="${RUSTERM_RUSH_CACHE:-$NAMES_CACHE_DIR/rush}"
PAIR_FILE="$RUSTERM_DIR/rush.pair"
RUSH_STAGE_DIR=""
RUSH_LOCK_FILE=""
RUSH_LOCK_HELD=0
RUSH_LOCK_WAIT="${RUSTERM_RUSH_LOCK_WAIT:-60}"
RUSH_BARE=""
RUSH_SRC=""
PREPARE_RUSH=0
# The Rusterm version, from its Cargo.toml. From 0.7.0 on it is also the Rush version.
APP_VERSION="$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$RUSTERM_DIR/Cargo.toml" 2>/dev/null | head -n 1 || true)"
APP_VERSION="${APP_VERSION:-0.2.0}"
CHECKOUT_ID="$(checkout_id "$RUSTERM_DIR")"
RUSTERM_TARGET_DIR="${RUSTERM_TARGET_DIR:-$NAMES_TARGET_ROOT/$CHECKOUT_ID}"
RUSH_TARGET_DIR="${RUSH_TARGET_DIR:-$NAMES_TARGET_ROOT/$NAMES_RUSH_TARGET_PREFIX$CHECKOUT_ID}"
CARGO_OFFLINE="${CARGO_OFFLINE:-1}"
SIGN_IDENTITY_NAME="${RUSTERM_SIGN_IDENTITY:-$NAMES_SIGN_IDENTITY}"
# Fixed code identifier for rush. Without it, codesign takes the staged file name (.rush.tmp.<pid>),
# so the designated requirement changes with every install.
RUSH_SIGN_IDENTIFIER="$NAMES_RUSH_SIGN_IDENTIFIER"

ICON_ONLY_OUT=""
SKIP_BUILD=0
APP_ONLY=0
STAGE_DIR=""
APP_NAME="$NAMES_MAIN_APP"
APP_ID="$NAMES_MAIN_APP_ID"
EXECUTABLE="$NAMES_MAIN_PROGRAM"
PRINT_TARGET_DIRS=0
PRINT_SIGN_IDENTITY=0
SIGN_ONLY_PATH=""
SIGN_ONLY_IDENTIFIER=""
while [[ $# -gt 0 ]]; do
    case "$1" in
        --preview)
            APP_ONLY=1
            APP_NAME="$NAMES_PREVIEW_APP"
            APP_ID="$NAMES_PREVIEW_APP_ID"
            EXECUTABLE="$NAMES_PREVIEW_PROGRAM"
            shift
            ;;
        --app-only)
            APP_ONLY=1
            shift
            ;;
        --stage-dir)
            STAGE_DIR="${2:?--stage-dir requires a directory}"
            APP_ONLY=1
            shift 2
            ;;
        --icon-only)
            if [[ $# -lt 2 ]]; then
                echo "error: --icon-only requires an output .icns path" >&2
                exit 1
            fi
            ICON_ONLY_OUT="$2"
            shift 2
            ;;
        --skip-build)
            SKIP_BUILD=1
            shift
            ;;
        --print-target-dirs)
            PRINT_TARGET_DIRS=1
            shift
            ;;
        --print-sign-identity)
            PRINT_SIGN_IDENTITY=1
            shift
            ;;
        --prepare-rush)
            PREPARE_RUSH=1
            shift
            ;;
        --sign-only)
            if [[ $# -lt 2 ]]; then
                echo "error: --sign-only requires a path to sign" >&2
                exit 1
            fi
            SIGN_ONLY_PATH="$2"
            shift 2
            ;;
        --identifier)
            if [[ $# -lt 2 ]]; then
                echo "error: --identifier requires a code identifier" >&2
                exit 1
            fi
            SIGN_ONLY_IDENTIFIER="$2"
            shift 2
            ;;
        -h|--help)
            # The usage is the comment block at the top. awk works with BSD and GNU, unlike a sed range.
            awk 'NR > 3 { if (/^#/) print; else exit }' "${BASH_SOURCE[0]}"
            exit 0
            ;;
        *)
            echo "error: unknown argument: $1" >&2
            exit 1
            ;;
    esac
done

# Sets SIGN_IDENTITY to SIGN_IDENTITY_NAME when the keychain has it as a valid code-signing
# identity. Otherwise sets SIGN_IDENTITY to "-" (ad hoc) and prints one warning.
resolve_sign_identity() {
    local listing
    listing="$(security find-identity -v -p codesigning 2>/dev/null || true)"
    if [[ "$listing" == *"\"$SIGN_IDENTITY_NAME\""* ]]; then
        SIGN_IDENTITY="$SIGN_IDENTITY_NAME"
        return
    fi
    SIGN_IDENTITY="-"
    local renamed=""
    if [[ "$SIGN_IDENTITY_NAME" == "$NAMES_SIGN_IDENTITY" && "$listing" == *"\"$NAMES_FORMER_SIGN_IDENTITY\""* ]]; then
        renamed=" The identity has a new name: the keychain has only \"$NAMES_FORMER_SIGN_IDENTITY\". Create the new one, or set RUSTERM_SIGN_IDENTITY to the old name to keep it."
    fi
    echo "warning: code-signing identity \"$SIGN_IDENTITY_NAME\" is not in the keychain, so signing ad hoc: macOS asks for folder and notification permissions again after every rebuild. Create the identity once with scripts/create-signing-identity.sh (see README.md), or set RUSTERM_SIGN_IDENTITY.$renamed" >&2
}

# Signs $1 (an app bundle or binary) with SIGN_IDENTITY, deep, replacing any existing signature.
# $2, when given, is the code identifier to set.
sign_path() {
    if [[ -n "${2:-}" ]]; then
        codesign --force --deep --identifier "$2" --sign "$SIGN_IDENTITY" "$1"
    else
        codesign --force --deep --sign "$SIGN_IDENTITY" "$1"
    fi
}

if [[ "$PRINT_TARGET_DIRS" -eq 1 ]]; then
    echo "RUSTERM_TARGET_DIR=$RUSTERM_TARGET_DIR"
    echo "RUSH_TARGET_DIR=$RUSH_TARGET_DIR"
    exit 0
fi

if [[ "$PRINT_SIGN_IDENTITY" -eq 1 ]]; then
    resolve_sign_identity
    if [[ "$SIGN_IDENTITY" == "-" ]]; then
        echo "adhoc"
    else
        echo "$SIGN_IDENTITY"
    fi
    exit 0
fi

if [[ -n "$SIGN_ONLY_PATH" ]]; then
    if [[ ! -e "$SIGN_ONLY_PATH" ]]; then
        echo "error: nothing to sign at $SIGN_ONLY_PATH" >&2
        exit 1
    fi
    resolve_sign_identity
    sign_path "$SIGN_ONLY_PATH" "$SIGN_ONLY_IDENTIFIER"
    exit 0
fi

CARGO_FLAGS=(--release)
if [[ "$CARGO_OFFLINE" == "1" ]]; then
    CARGO_FLAGS+=(--offline)
fi

# The script runs and installs what it finds in its build folders, and the default ones are below
# /tmp, where every account can create files. Each folder on the way to $1 must be one that no other
# account can write or replace, and $1 itself must belong to this user. Creates what is missing.
require_own_dir() {
    local wanted="$1" path="" next rest part owner mode target me links=0
    me="$(id -u)"
    [[ "$wanted" == /* ]] || wanted="$PWD/$wanted"
    rest="${wanted#/}"
    # Component by component, and through each link by hand, so that every link and every folder on
    # the way is looked at.
    while [[ -n "$rest" ]]; do
        part="${rest%%/*}"
        if [[ "$rest" == */* ]]; then rest="${rest#*/}"; else rest=""; fi
        case "$part" in
            "" | .) continue ;;
            ..)
                path="${path%/*}"
                continue
                ;;
        esac
        next="$path/$part"
        # Fails when another process was first. The owner check below decides.
        [[ -e "$next" || -L "$next" ]] || mkdir -m 755 "$next" 2>/dev/null || true
        read -r owner mode < <(/usr/bin/stat -f '%u %p' "$next") || unsafe_dir "$1" "$next cannot be read"
        [[ "$owner" == "$me" || "$owner" == 0 ]] || unsafe_dir "$1" "$next belongs to another user"
        if [[ -L "$next" ]]; then
            links=$((links + 1))
            [[ "$links" -le 32 ]] || unsafe_dir "$1" "$next leads nowhere"
            target="$(/usr/bin/readlink "$next")" || unsafe_dir "$1" "$next cannot be read"
            [[ "$target" != /* ]] || path=""
            rest="${target#/}${rest:+/$rest}"
            continue
        fi
        require_closed "$1" "$next" "$owner" "$mode" "$me"
        path="$next"
    done
    read -r owner mode < <(/usr/bin/stat -f '%u %p' "${path:-/}")
    [[ "$owner" == "$me" ]] || unsafe_dir "$1" "${path:-/} belongs to another user"
    (( (8#$mode & 8#022) == 0 )) || unsafe_dir "$1" "others can write $path"
}

# Refuses the folder $2 on the way to $1 when another account owns it or can replace what is in it.
# $3 and $4 are its owner and mode, $5 is this user.
require_closed() {
    [[ "$3" == "$5" || "$3" == 0 ]] || unsafe_dir "$1" "$2 belongs to another user"
    # In a sticky folder such as /tmp, others cannot rename or remove what is not theirs.
    if (( (8#$4 & 8#022) != 0 && (8#$4 & 8#1000) == 0 )); then
        unsafe_dir "$1" "others can write $2"
    fi
}

unsafe_dir() {
    echo "error: not building in $1: $2" >&2
    exit 1
}

# A target folder and the folder in it that the programs are taken from.
require_target_dir() {
    require_own_dir "$1"
    if [[ -e "$1/release" || -L "$1/release" ]]; then
        require_own_dir "$1/release"
    fi
}

# The folder cargo builds in for the project in $1, which `build.build-dir` can put outside the
# target folder $2. What is in it goes into the programs. A cargo before 1.91 names none: it builds
# in the target folder.
require_build_dir() {
    local report dir
    report="$(cd "$1" && CARGO_TARGET_DIR="$2" cargo metadata --no-deps --format-version 1 9>&-)"
    dir="$(python3 -c 'import json,sys; print(json.load(sys.stdin).get("build_directory") or "")' <<<"$report")"
    if [[ -n "$dir" ]]; then
        require_target_dir "$dir"
    fi
}

if [[ -z "$ICON_ONLY_OUT" ]]; then
    require_target_dir "$RUSTERM_TARGET_DIR"
    require_target_dir "$RUSH_TARGET_DIR"
    if [[ -n "$STAGE_DIR" ]]; then
        require_own_dir "$STAGE_DIR"
    fi
fi

WORK_TMP="$(mktemp -d "$NAMES_WORK_TMP")"
cleanup() {
    rm -rf "$WORK_TMP"
    if [[ -n "$RUSH_STAGE_DIR" ]]; then
        rm -rf "$RUSH_STAGE_DIR"
    fi
    if [[ "$RUSH_LOCK_HELD" -eq 1 ]]; then
        exec 9>&-
    fi
}
trap cleanup EXIT

generate_icns() {
    local out_icns="$1"
    local iconset_dir="$WORK_TMP/AppIcon.iconset"
    local swift_src="$WORK_TMP/gen_icon.swift"
    mkdir -p "$iconset_dir" "$(dirname "$out_icns")"

    cat > "$swift_src" << 'SWIFT'
import Foundation
import CoreGraphics
import ImageIO
import UniformTypeIdentifiers

func srgb(_ hex: UInt32, alpha: CGFloat = 1.0) -> CGColor {
    let r = CGFloat((hex >> 16) & 0xFF) / 255.0
    let g = CGFloat((hex >> 8) & 0xFF) / 255.0
    let b = CGFloat(hex & 0xFF) / 255.0
    let space = CGColorSpace(name: CGColorSpace.sRGB)!
    return CGColor(colorSpace: space, components: [r, g, b, alpha])!
}

/// Superellipse-inspired continuous squircle path matching macOS app icon curvature.
func squirclePath(rect: CGRect) -> CGPath {
    let path = CGMutablePath()
    let cx = rect.midX
    let cy = rect.midY
    let rx = rect.width / 2.0
    let ry = rect.height / 2.0
    // Power n ~ 4.4 closely approximates Apple's continuous rounded rectangle.
    let n: CGFloat = 4.4
    let invN = 2.0 / n
    let steps = 256
    for i in 0...steps {
        let theta = (CGFloat(i) / CGFloat(steps)) * (.pi * 2.0)
        let cosT = cos(theta)
        let sinT = sin(theta)
        let x = cx + rx * (cosT >= 0 ? 1.0 : -1.0) * pow(abs(cosT), invN)
        let y = cy + ry * (sinT >= 0 ? 1.0 : -1.0) * pow(abs(sinT), invN)
        if i == 0 {
            path.move(to: CGPoint(x: x, y: y))
        } else {
            path.addLine(to: CGPoint(x: x, y: y))
        }
    }
    path.closeSubpath()
    return path
}

func renderIcon(size: Int, to url: URL) throws {
    let px = CGFloat(size)
    let scale = px / 1024.0
    let space = CGColorSpace(name: CGColorSpace.sRGB)!
    guard let ctx = CGContext(
        data: nil,
        width: size,
        height: size,
        bitsPerComponent: 8,
        bytesPerRow: 0,
        space: space,
        bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
    ) else {
        fatalError("Failed to create CGContext for size \(size)")
    }

    ctx.setAllowsAntialiasing(true)
    ctx.setShouldAntialias(true)
    ctx.interpolationQuality = .high

    // Scale into 1024x1024 virtual space (CoreGraphics origin is bottom-left).
    ctx.scaleBy(x: scale, y: scale)

    // Standard macOS icon canvas margin (~100px inset on 1024px grid).
    let iconRect = CGRect(x: 100, y: 100, width: 824, height: 824)
    let bodyPath = squirclePath(rect: iconRect)

    // 1. Soft outer drop shadow on transparent canvas.
    ctx.saveGState()
    ctx.setShadow(
        offset: CGSize(width: 0, height: -18),
        blur: 36,
        color: srgb(0x000000, alpha: 0.55)
    )
    ctx.addPath(bodyPath)
    ctx.setFillColor(srgb(0x111318))
    ctx.fillPath()
    ctx.restoreGState()

    // 2. Clip to squircle body for internal Material dark layers.
    ctx.saveGState()
    ctx.addPath(bodyPath)
    ctx.clip()

    // Base dark slate gradient (#1D2024 top -> #111318 bottom).
    let bgGrad = CGGradient(
        colorsSpace: space,
        colors: [srgb(0x1D2024), srgb(0x15181E), srgb(0x111318)] as CFArray,
        locations: [0.0, 0.55, 1.0]
    )!
    ctx.drawLinearGradient(
        bgGrad,
        start: CGPoint(x: 512, y: 924),
        end: CGPoint(x: 512, y: 100),
        options: []
    )

    // Subtle radial ambient glow behind prompt (#A8C7FA).
    let glowGrad = CGGradient(
        colorsSpace: space,
        colors: [srgb(0xA8C7FA, alpha: 0.16), srgb(0xA8C7FA, alpha: 0.04), srgb(0xA8C7FA, alpha: 0.0)] as CFArray,
        locations: [0.0, 0.48, 1.0]
    )!
    ctx.drawRadialGradient(
        glowGrad,
        startCenter: CGPoint(x: 512, y: 450),
        startRadius: 0,
        endCenter: CGPoint(x: 512, y: 450),
        endRadius: 380,
        options: [.drawsBeforeStartLocation]
    )

    // Subtle top Material header bay + divider.
    let headerRect = CGRect(x: 100, y: 744, width: 824, height: 180)
    ctx.setFillColor(srgb(0x23272F, alpha: 0.55))
    ctx.fill(headerRect)

    ctx.setFillColor(srgb(0xA8C7FA, alpha: 0.10))
    ctx.fill(CGRect(x: 100, y: 742, width: 824, height: 3))

    // Multi-agent status dots in top-left of header bay:
    // done (#4EE6AA), running (#A8C7FA), waiting (#FFB95F).
    let dotSpecs: [(x: CGFloat, color: UInt32)] = [
        (232, 0x4EE6AA),
        (302, 0xA8C7FA),
        (372, 0xFFB95F),
    ]
    let dotY: CGFloat = 822
    let dotR: CGFloat = 20
    for spec in dotSpecs {
        let halo = CGGradient(
            colorsSpace: space,
            colors: [srgb(spec.color, alpha: 0.30), srgb(spec.color, alpha: 0.0)] as CFArray,
            locations: [0.0, 1.0]
        )!
        ctx.drawRadialGradient(
            halo,
            startCenter: CGPoint(x: spec.x, y: dotY),
            startRadius: 0,
            endCenter: CGPoint(x: spec.x, y: dotY),
            endRadius: dotR * 2.1,
            options: [.drawsBeforeStartLocation]
        )
        ctx.setFillColor(srgb(spec.color, alpha: 0.96))
        ctx.fillEllipse(in: CGRect(
            x: spec.x - dotR,
            y: dotY - dotR,
            width: dotR * 2,
            height: dotR * 2
        ))
    }

    // Subtle agent-lane pill in top-right of header bay.
    let pillRect = CGRect(x: 604, y: 806, width: 204, height: 32)
    let pillPath = CGPath(roundedRect: pillRect, cornerWidth: 16, cornerHeight: 16, transform: nil)
    ctx.addPath(pillPath)
    ctx.setFillColor(srgb(0xA8C7FA, alpha: 0.12))
    ctx.fillPath()
    ctx.addPath(pillPath)
    ctx.setStrokeColor(srgb(0xA8C7FA, alpha: 0.24))
    ctx.setLineWidth(3)
    ctx.strokePath()

    // Primary ">_" prompt mark in #A8C7FA.
    ctx.saveGState()
    ctx.setShadow(
        offset: CGSize(width: 0, height: -4),
        blur: 28,
        color: srgb(0xA8C7FA, alpha: 0.35)
    )
    ctx.setStrokeColor(srgb(0xA8C7FA))
    ctx.setLineWidth(58)
    ctx.setLineCap(.round)
    ctx.setLineJoin(.round)

    let chevron = CGMutablePath()
    chevron.move(to: CGPoint(x: 274, y: 556))
    chevron.addLine(to: CGPoint(x: 458, y: 422))
    chevron.addLine(to: CGPoint(x: 274, y: 288))
    ctx.addPath(chevron)
    ctx.strokePath()

    let underscore = CGMutablePath()
    underscore.move(to: CGPoint(x: 526, y: 288))
    underscore.addLine(to: CGPoint(x: 748, y: 288))
    ctx.addPath(underscore)
    ctx.strokePath()
    ctx.restoreGState()

    // Subtle bottom accent reflection inside squircle.
    let bottomSheen = CGGradient(
        colorsSpace: space,
        colors: [srgb(0xA8C7FA, alpha: 0.0), srgb(0xA8C7FA, alpha: 0.06)] as CFArray,
        locations: [0.0, 1.0]
    )!
    ctx.drawLinearGradient(
        bottomSheen,
        start: CGPoint(x: 512, y: 220),
        end: CGPoint(x: 512, y: 100),
        options: []
    )

    // Inner top specular rim highlight.
    ctx.addPath(bodyPath)
    ctx.setStrokeColor(srgb(0xFFFFFF, alpha: 0.12))
    ctx.setLineWidth(6)
    ctx.strokePath()

    ctx.restoreGState() // End squircle clip

    // Crisp outer rim stroke.
    ctx.addPath(bodyPath)
    ctx.setStrokeColor(srgb(0x090B0E, alpha: 0.85))
    ctx.setLineWidth(3)
    ctx.strokePath()

    guard let image = ctx.makeImage() else {
        fatalError("Failed to finalize CGImage")
    }
    guard let dest = CGImageDestinationCreateWithURL(
        url as CFURL,
        UTType.png.identifier as CFString,
        1,
        nil
    ) else {
        fatalError("Failed to create PNG destination at \(url.path)")
    }
    CGImageDestinationAddImage(dest, image, nil)
    if !CGImageDestinationFinalize(dest) {
        fatalError("Failed to write PNG at \(url.path)")
    }
}

let args = CommandLine.arguments
guard args.count == 2 else {
    fputs("Usage: gen_icon.swift <iconset_dir>\n", stderr)
    exit(1)
}
let outDir = URL(fileURLWithPath: args[1], isDirectory: true)
let specs: [(String, Int)] = [
    ("icon_16x16.png", 16),
    ("icon_16x16@2x.png", 32),
    ("icon_32x32.png", 32),
    ("icon_32x32@2x.png", 64),
    ("icon_128x128.png", 128),
    ("icon_128x128@2x.png", 256),
    ("icon_256x256.png", 256),
    ("icon_256x256@2x.png", 512),
    ("icon_512x512.png", 512),
    ("icon_512x512@2x.png", 1024),
]
for (name, px) in specs {
    try renderIcon(size: px, to: outDir.appendingPathComponent(name))
}
SWIFT

    echo "==> Generating Rusterm AppIcon.icns..."
    /usr/bin/swift -module-cache-path "$WORK_TMP/swift-module-cache" "$swift_src" "$iconset_dir"
    if ! /usr/bin/iconutil -c icns "$iconset_dir" -o "$out_icns" 2>/dev/null; then
        echo "==> iconutil -c icns unavailable in current environment; packing standard .icns container directly..."
        local pack_swift="$WORK_TMP/pack_icns.swift"
        cat > "$pack_swift" << 'PACK_SWIFT'
import Foundation

let args = CommandLine.arguments
guard args.count == 3 else {
    fputs("Usage: pack_icns.swift <iconset_dir> <out_icns>\n", stderr)
    exit(1)
}
let iconset = URL(fileURLWithPath: args[1], isDirectory: true)
let outURL = URL(fileURLWithPath: args[2])

let mapping: [(String, String)] = [
    ("icp4", "icon_16x16.png"),
    ("ic11", "icon_16x16@2x.png"),
    ("icp5", "icon_32x32.png"),
    ("ic12", "icon_32x32@2x.png"),
    ("ic07", "icon_128x128.png"),
    ("ic13", "icon_128x128@2x.png"),
    ("ic08", "icon_256x256.png"),
    ("ic14", "icon_256x256@2x.png"),
    ("ic09", "icon_512x512.png"),
    ("ic10", "icon_512x512@2x.png"),
]

var body = Data()
for (tag, filename) in mapping {
    let png = try Data(contentsOf: iconset.appendingPathComponent(filename))
    body.append(contentsOf: tag.utf8)
    var len = UInt32(8 + png.count).bigEndian
    withUnsafeBytes(of: &len) { body.append(contentsOf: $0) }
    body.append(png)
}

var out = Data()
out.append(contentsOf: "icns".utf8)
var totalLen = UInt32(8 + body.count).bigEndian
withUnsafeBytes(of: &totalLen) { out.append(contentsOf: $0) }
out.append(body)

try out.write(to: outURL, options: .atomic)
PACK_SWIFT
        /usr/bin/swift -module-cache-path "$WORK_TMP/swift-module-cache" "$pack_swift" "$iconset_dir" "$out_icns"
    fi
}

if [[ -n "$ICON_ONLY_OUT" ]]; then
    generate_icns "$ICON_ONLY_OUT"
    echo "==> Wrote $ICON_ONLY_OUT"
    exit 0
fi

fail() {
    echo "error: $*" >&2
    exit 1
}

# Succeeds when version $1 is at least version $2. Both are X.Y.Z.
version_at_least() {
    local a b c x y z
    IFS=. read -r a b c <<<"$1"
    IFS=. read -r x y z <<<"$2"
    if (( a != x )); then
        if (( a > x )); then return 0; else return 1; fi
    fi
    if (( b != y )); then
        if (( b > y )); then return 0; else return 1; fi
    fi
    if (( c >= z )); then return 0; else return 1; fi
}

# Reads PAIR_TAG and PAIR_COMMIT from rush.pair.
read_pair_file() {
    local key value
    PAIR_TAG=""
    PAIR_COMMIT=""
    [[ -f "$PAIR_FILE" ]] || fail "rush.pair not found at $PAIR_FILE"
    while IFS='=' read -r key value || [[ -n "$key" ]]; do
        case "$key" in
            "" | \#*) ;;
            tag) PAIR_TAG="$value" ;;
            commit) PAIR_COMMIT="$value" ;;
            *) fail "unknown line in rush.pair: $key" ;;
        esac
    done < "$PAIR_FILE"
    [[ "$PAIR_TAG" =~ ^v[0-9]+\.[0-9]+\.[0-9]+$ ]] || fail "rush.pair has no valid tag"
    [[ "$PAIR_COMMIT" =~ ^[0-9a-f]{40}$ ]] || fail "rush.pair has no full commit id"
}

# The proxy and certificate settings that git needs behind a proxy. These are the only variables from the
# caller's environment that reach git.
RGIT_PASS=(http_proxy HTTP_PROXY https_proxy HTTPS_PROXY all_proxy ALL_PROXY no_proxy NO_PROXY \
    SSL_CERT_FILE SSL_CERT_DIR GIT_SSL_CAINFO)

# Every git call of the Rush cache goes through here. The system and user configuration are not read,
# and neither are the programs that a repository names: no hooks, no fsmonitor. No prompts.
rgit() {
    local pass=() name
    for name in "${RGIT_PASS[@]}"; do
        if [[ -n "${!name+x}" ]]; then
            pass+=("$name=${!name}")
        fi
    done
    env -i PATH="$PATH" LANG=C ${pass[@]+"${pass[@]}"} \
        GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null GIT_TERMINAL_PROMPT=0 \
        git -c core.hooksPath=/dev/null -c core.fsmonitor=false "$@" 9>&-
}

# Fails unless the checkout $1 has no changed, untracked or ignored files. A git that cannot report
# its status fails the check; it is never taken for a clean tree.
git_clean() {
    local changed
    changed="$(rgit -C "$1" status --porcelain --ignored)" || fail "git status failed in $1"
    [[ -z "$changed" ]] || fail "$1 has changed or ignored files"
}

# Prints the commit that tag $1 points to on the remote: the peeled commit of an annotated tag, or
# the tag itself. Returns 1 when the remote has no such tag and 2 when the remote cannot be reached.
remote_tag_commit() {
    local tag="$1" listing sha ref peeled="" plain=""
    listing="$(rgit ls-remote --tags "$RUSH_REMOTE" "refs/tags/$tag*" 2>/dev/null)" || return 2
    # The trailing * also lists the peeled line of an annotated tag. Only the exact names are used.
    while IFS=$'\t' read -r sha ref; do
        case "$ref" in
            "refs/tags/$tag^{}") peeled="$sha" ;;
            "refs/tags/$tag") plain="$sha" ;;
        esac
    done <<<"$listing"
    if [[ -n "$peeled" ]]; then
        echo "$peeled"
    elif [[ -n "$plain" ]]; then
        echo "$plain"
    else
        return 1
    fi
}

# Fails when the remote's tag $1 does not point to commit $2. Returns 2 when the remote cannot be reached.
check_remote_tag() {
    local tag="$1" commit="$2" found status=0
    found="$(remote_tag_commit "$tag")" || status=$?
    case "$status" in
        0)
            [[ "$found" == "$commit" ]] || fail "tag $tag points to $found, not $commit: the Rush tag was moved"
            ;;
        1) fail "tag $tag is not on $RUSH_REMOTE" ;;
        *) return 2 ;;
    esac
}

# Takes the lock of the Rush cache: lockf holds the file .lock for the whole run. A second install waits up to
# RUSH_LOCK_WAIT seconds, then stops with a message. The system releases the lock when the process ends, also
# after a crash, so no lock can be left behind. The file is kept; it is never removed.
acquire_rush_lock() {
    local status=0
    RUSH_LOCK_FILE="$RUSH_CACHE_DIR/.lock"
    if [[ -L "$RUSH_LOCK_FILE" || ( -e "$RUSH_LOCK_FILE" && ! -f "$RUSH_LOCK_FILE" ) ]]; then
        fail "$RUSH_LOCK_FILE is not a file; remove it and try again"
    fi
    exec 9>>"$RUSH_LOCK_FILE" || fail "cannot open $RUSH_LOCK_FILE"
    /usr/bin/lockf -s -t "$RUSH_LOCK_WAIT" 9 || status=$?
    case "$status" in
        0) ;;
        75) fail "another install is using the Rush cache ($RUSH_LOCK_FILE); wait for it to finish" ;;
        *) fail "cannot take the Rush cache lock ($RUSH_LOCK_FILE): lockf exited $status" ;;
    esac
    RUSH_LOCK_HELD=1
}

# The bare repository holds the objects only. Its configuration is written again on every run, so no
# setting left by an earlier run is used.
prepare_bare_repo() {
    if [[ ! -f "$RUSH_BARE/HEAD" ]]; then
        rm -rf "$RUSH_BARE"
        rgit init -q --bare --template= "$RUSH_BARE" || fail "cannot create the Rush cache at $RUSH_BARE"
    fi
    require_own_dir "$RUSH_BARE"
    rm -rf "$RUSH_BARE/hooks"
    printf '[core]\n\trepositoryformatversion = 0\n\tbare = true\n' > "$RUSH_BARE/config"
}

# Fails when a Cargo configuration file above the build folder $1 would change the build. The home folder
# is not checked: its configuration belongs to the user.
check_no_cargo_config() {
    local dir
    dir="$(dirname "$1")"
    while [[ "$dir" != "/" && "$dir" != "." && "$dir" != "$HOME" ]]; do
        if [[ -e "$dir/.cargo/config.toml" || -e "$dir/.cargo/config" ]]; then
            fail "$dir/.cargo would change the Rush build; move it away and try again"
        fi
        dir="$(dirname "$dir")"
    done
}

# Removes the .new.* folders that an interrupted install left in the folder $1. Only folders of this user that
# are not links are removed. Called with the lock held.
clear_new_folders() {
    local entry
    for entry in "$1"/.new.*; do
        if [[ -L "$entry" || ! -d "$entry" ]]; then
            continue
        fi
        if [[ "$(/usr/bin/stat -f '%u' "$entry")" == "$(id -u)" ]]; then
            rm -rf "$entry"
        fi
    done
}

# Makes a new build folder at $RUSH_CACHE_DIR/work/rush from the cache and checks that its HEAD is commit $1.
# The folder is made beside its final name, under work/.new.*, and is put in place only after all checks have
# passed, so an interrupted install never leaves a folder at work/rush. The folder that an earlier run made is
# removed first. The folder is marked by .git/rusterm-made, which git status does not report. A folder without
# that mark, or a link in its place, is refused, and nothing is removed.
make_work_folder() {
    local commit="$1" work folder tmp clone head
    work="$RUSH_CACHE_DIR/work"
    folder="$work/rush"
    if [[ -L "$work" ]]; then
        fail "$work is a link; remove it and try again"
    fi
    require_own_dir "$work"
    clear_new_folders "$work"
    if [[ -L "$folder" ]]; then
        fail "$folder is a link; remove it and try again"
    fi
    if [[ -e "$folder" ]]; then
        [[ -f "$folder/.git/$NAMES_RUSH_MARKER" && ! -L "$folder/.git/$NAMES_RUSH_MARKER" ]] \
            || fail "$folder was not made by rusterm; remove it and try again"
        rm -rf "$folder"
    fi
    check_no_cargo_config "$folder"
    tmp="$(mktemp -d "$work/.new.XXXXXX")" || fail "cannot make a build folder in $work"
    clone="$tmp/rush"
    rgit clone -q --no-local --no-checkout --template= "$RUSH_BARE" "$clone" || fail "cannot make the build folder $clone"
    : > "$clone/.git/$NAMES_RUSH_MARKER"
    rgit -C "$clone" checkout -q --detach "$commit" || fail "cannot check out $commit in $clone"
    head="$(rgit -C "$clone" rev-parse HEAD)" || fail "git rev-parse failed in $clone"
    [[ "$head" == "$commit" ]] || fail "$clone is at $head, not $commit"
    git_clean "$clone"
    mv "$clone" "$folder" || fail "cannot put the build folder at $folder"
    rm -rf "$tmp"
    require_own_dir "$folder"
    RUSH_SRC="$folder"
}

# Makes the cache hold commit $1 as checked, and makes a fresh build folder of it. The tag $2 is checked
# against the remote when it is given. A commit that was checked before is used without a network.
prepare_rush_source() {
    local commit="$1" tag="$2" have=0 status=0
    require_own_dir "$RUSH_CACHE_DIR"
    RUSH_BARE="$RUSH_CACHE_DIR/rush.git"
    acquire_rush_lock
    prepare_bare_repo
    if rgit -C "$RUSH_BARE" show-ref --verify --quiet "$NAMES_RUSH_REF/$commit" \
        && rgit -C "$RUSH_BARE" cat-file -e "$commit^{commit}" 2>/dev/null; then
        have=1
    fi
    if [[ "$have" -eq 0 ]]; then
        echo "==> Fetching Rush commit $commit from $RUSH_REMOTE..." >&2
        rgit -C "$RUSH_BARE" fetch -q --depth 1 "$RUSH_REMOTE" "$commit" \
            || fail "cannot fetch commit $commit from $RUSH_REMOTE; nothing was replaced"
        rgit -C "$RUSH_BARE" cat-file -e "$commit^{commit}" || fail "the fetched commit $commit is missing"
    fi
    if [[ -n "$tag" ]]; then
        check_remote_tag "$tag" "$commit" || status=$?
        if [[ "$status" -eq 2 ]]; then
            if [[ "$have" -eq 0 ]]; then
                fail "cannot reach $RUSH_REMOTE to check tag $tag; nothing was replaced"
            fi
            echo "==> Rush remote not reached; using the commit checked before" >&2
        fi
    fi
    rgit -C "$RUSH_BARE" update-ref "$NAMES_RUSH_REF/$commit" "$commit" || fail "cannot record commit $commit"
    rgit -C "$RUSH_BARE" update-ref refs/heads/rush-pair "$commit" || fail "cannot record commit $commit"
    rgit -C "$RUSH_BARE" symbolic-ref HEAD refs/heads/rush-pair || fail "cannot set HEAD of the Rush cache"
    make_work_folder "$commit"
}

# Sets RUSH_COMMIT_EXPECT and RUSH_TAG_EXPECT (empty when the tag is not checked), and says when the
# pair is overridden for development.
plan_rush() {
    local head dirty
    if [[ -n "$RUSH_DIR" ]]; then
        [[ -f "$RUSH_DIR/Cargo.toml" ]] || fail "Rush Cargo.toml not found at $RUSH_DIR/Cargo.toml"
        dirty="$(rgit -C "$RUSH_DIR" status --porcelain)" || fail "git status failed in $RUSH_DIR"
        [[ -z "$dirty" ]] || fail "commit or isolate Rush changes before release"
        if [[ -n "${RUSH_SHA:-}" ]]; then
            RUSH_COMMIT_EXPECT="$RUSH_SHA"
        else
            head="$(rgit -C "$RUSH_DIR" rev-parse HEAD)" || fail "git rev-parse failed in $RUSH_DIR"
            RUSH_COMMIT_EXPECT="$head"
        fi
        RUSH_TAG_EXPECT=""
        echo "==> Rush pair overridden by RUSH_DIR=$RUSH_DIR: commit $RUSH_COMMIT_EXPECT, the tag is not checked" >&2
        return
    fi
    read_pair_file
    RUSH_COMMIT_EXPECT="$PAIR_COMMIT"
    RUSH_TAG_EXPECT="$PAIR_TAG"
    if version_at_least "$APP_VERSION" 0.7.0 && [[ "$PAIR_TAG" != "v$APP_VERSION" ]]; then
        fail "rush.pair names $PAIR_TAG, but from 0.7.0 on the Rush tag is v$APP_VERSION"
    fi
    if [[ -n "${RUSH_SHA:-}" ]]; then
        RUSH_COMMIT_EXPECT="$RUSH_SHA"
        RUSH_TAG_EXPECT=""
        echo "==> Rush pair overridden by RUSH_SHA=$RUSH_SHA: the tag is not checked" >&2
    fi
    [[ "$RUSH_COMMIT_EXPECT" =~ ^[0-9a-f]{40}$ ]] || fail "RUSH_SHA is not a full commit id"
}

# Which Rush revision and tag the build must have. The fetch happens when Rush is built, and for the
# licence texts when it is not.
RUSH_COMMIT_EXPECT=""
RUSH_TAG_EXPECT=""
plan_rush
if [[ "$PREPARE_RUSH" -eq 1 ]]; then
    if [[ -n "$RUSH_DIR" ]]; then
        echo "$RUSH_DIR"
    else
        prepare_rush_source "$RUSH_COMMIT_EXPECT" "$RUSH_TAG_EXPECT"
        echo "$RUSH_SRC"
    fi
    exit 0
fi

# Decide the signing identity once, before the long build, so a missing identity warns early.
resolve_sign_identity

# The Rush source: the override, or the checked copy of the pair. Its checkout is clean, so that its
# build reports the revision and a clean tree.
if [[ -n "$RUSH_DIR" ]]; then
    RUSH_SRC="$RUSH_DIR"
else
    prepare_rush_source "$RUSH_COMMIT_EXPECT" "$RUSH_TAG_EXPECT"
fi
[[ -f "$RUSH_SRC/Cargo.toml" ]] || fail "Rush Cargo.toml not found at $RUSH_SRC/Cargo.toml"

# The paths of this build are mapped to fixed names, so that no program carries the home folder of the
# person who built it. The flags of the caller stay. BUILD_ENCODED is for CARGO_ENCODED_RUSTFLAGS.
# CFLAGS is only set when no path has a space, as C compilers read it split at spaces.
build_flags() {
    local sep=$'\x1f' flags="" path name real
    if [[ -n "${CARGO_ENCODED_RUSTFLAGS+x}" ]]; then
        flags="$CARGO_ENCODED_RUSTFLAGS"
    elif [[ -n "${RUSTFLAGS:-}" ]]; then
        flags="${RUSTFLAGS// /$sep}"
    fi
    BUILD_CFLAGS="${CFLAGS:-}"
    # The most general first: the last mapping that fits is the one that is used.
    for pair in "HOME:$HOME" "cargo:${CARGO_HOME:-}" "rusterm:$RUSTERM_DIR" "rush:$RUSH_SRC"; do
        name="${pair%%:*}"
        path="${pair#*:}"
        while IFS= read -r real; do
            flags+="${flags:+$sep}--remap-path-prefix=$real=/build/$name"
            if [[ "$real" != *[[:space:]]* ]]; then
                BUILD_CFLAGS+="${BUILD_CFLAGS:+ }-ffile-prefix-map=$real=/build/$name"
            fi
        done < <(path_spellings "$path")
    done
    BUILD_ENCODED="$flags"
}
build_flags

# 1. Build Rush (unless --skip-build)
if [[ "$SKIP_BUILD" -eq 0 ]]; then
    require_build_dir "$RUSH_SRC" "$RUSH_TARGET_DIR"
    echo "==> Building rush ${RUSH_TAG_EXPECT:-overridden} at $RUSH_COMMIT_EXPECT (release, target-dir: $RUSH_TARGET_DIR)..."
    (cd "$RUSH_SRC" && CARGO_ENCODED_RUSTFLAGS="$BUILD_ENCODED" CFLAGS="$BUILD_CFLAGS" \
        cargo build "${CARGO_FLAGS[@]}" --locked --target-dir "$RUSH_TARGET_DIR" 9>&-)
fi

RUSH_BIN="$RUSH_TARGET_DIR/release/rush"
if [[ ! -x "$RUSH_BIN" ]]; then
    fail "built rush binary missing at $RUSH_BIN"
fi

# Validate Rush, but install it only after the app has been built and signed.
export RUSTERM_RUSH_SHA="$RUSH_COMMIT_EXPECT"
export RUSTERM_RUSH_TAG="$RUSH_TAG_EXPECT"
RUSH_EXPECT_VERSION=""
if [[ -n "$RUSH_TAG_EXPECT" ]]; then RUSH_EXPECT_VERSION="${RUSH_TAG_EXPECT#v}"; fi
export RUSH_EXPECT_VERSION
# The report is read whole first: a reader that stops early would end the program with SIGPIPE.
validate_rush() {
    local report
    report="$("$1" --version --json 9>&-)"
    python3 -c 'import json,os,sys
b=json.load(sys.stdin)
want=os.environ["RUSTERM_RUSH_SHA"]
version=os.environ.get("RUSH_EXPECT_VERSION","")
if b.get("git_sha")!=want:
    sys.exit("Rush revision mismatch: expected %s, built %s" % (want, b.get("git_sha")))
if version and b.get("version")!=version:
    sys.exit("Rush version mismatch: expected %s, built %s" % (version, b.get("version")))
if b.get("dirty") is not False:
    sys.exit("Rush build is dirty: commit or remove the changes first")
if b.get("protocol_version")!=2:
    sys.exit("Rush protocol version mismatch")' <<<"$report"
}
validate_rush "$RUSH_BIN"

# 2. Build (unless --skip-build) and assemble ~/Applications/Rusterm.app
if [[ "$SKIP_BUILD" -eq 0 ]]; then
    if [[ ! -f "$RUSTERM_DIR/Cargo.toml" ]]; then
        echo "error: Rusterm Cargo.toml not found at $RUSTERM_DIR/Cargo.toml" >&2
        exit 1
    fi
    require_build_dir "$RUSTERM_DIR" "$RUSTERM_TARGET_DIR"
    echo "==> Building rusterm (release, target-dir: $RUSTERM_TARGET_DIR)..."
    (cd "$RUSTERM_DIR" && CARGO_ENCODED_RUSTFLAGS="$BUILD_ENCODED" CFLAGS="$BUILD_CFLAGS" \
        cargo build "${CARGO_FLAGS[@]}" --target-dir "$RUSTERM_TARGET_DIR" 9>&-)
fi

RUSTERM_BIN="$RUSTERM_TARGET_DIR/release/$NAMES_BUILT_PROGRAM"
if [[ ! -x "$RUSTERM_BIN" ]]; then
    echo "error: built rusterm binary missing at $RUSTERM_BIN" >&2
    exit 1
fi

RUSTERM_REPORT="$("$RUSTERM_BIN" --version --json 9>&-)"
python3 -c 'import json,os,sys
report=json.load(sys.stdin)
want=os.environ.get("RUSTERM_RUSH_SHA")
tag=os.environ.get("RUSTERM_RUSH_TAG")
if want and report.get("expected_rush_sha")!=want:
    sys.exit("Rusterm does not match the requested Rush build")
if tag and report.get("expected_rush_tag")!=tag:
    sys.exit("Rusterm does not match the requested Rush tag")' <<<"$RUSTERM_REPORT"

# No program of the app may carry a path of this machine. Checked on what is packaged, also for a
# --skip-build of an older build.
assert_no_builder_path rusterm "$RUSTERM_BIN" "$RUSTERM_DIR" "$RUSH_SRC" "${CARGO_HOME:-}" || exit 1
assert_no_builder_path rush "$RUSH_BIN" "$RUSTERM_DIR" "$RUSH_SRC" "${CARGO_HOME:-}" || exit 1

# The licence texts of both programs. A crate without one stops the script, before an app is made.
licence_metadata() {
    local dir="$1" out="$2" triple
    triple="$(uname -m | sed 's/^arm64$/aarch64/')-apple-darwin"
    local flags=(--format-version 1 --locked --filter-platform "$triple")
    if [[ "$CARGO_OFFLINE" == "1" ]]; then flags+=(--offline); fi
    (cd "$dir" && cargo metadata "${flags[@]}" 9>&-) > "$out" \
        || fail "cargo metadata failed in $dir, so the licence texts cannot be collected"
}
LICENCES_STAGE="$WORK_TMP/Licenses"
licence_metadata "$RUSTERM_DIR" "$WORK_TMP/rusterm-metadata.json"
licence_metadata "$RUSH_SRC" "$WORK_TMP/rush-metadata.json"
python3 -I "$SCRIPT_DIR/licenses.py" "$LICENCES_STAGE" "$RUSTERM_DIR" "$WORK_TMP/rusterm-metadata.json" \
    "$RUSH_SRC" "$WORK_TMP/rush-metadata.json" "$SCRIPT_DIR/../licenses" 9>&- || exit 1

ICNS_STAGE="$WORK_TMP/AppIcon.icns"
generate_icns "$ICNS_STAGE"

# The rush of the pair goes into the app with its fixed identifier. It is signed and checked here,
# before the app is touched: a failure must not leave an installed app half updated.
RUSH_HELPER_READY="$WORK_TMP/rush"
cp "$RUSH_BIN" "$RUSH_HELPER_READY"
chmod 755 "$RUSH_HELPER_READY"
sign_path "$RUSH_HELPER_READY" "$RUSH_SIGN_IDENTIFIER"
validate_rush "$RUSH_HELPER_READY"

APP_DIR="${STAGE_DIR:-$NAMES_APPS_DIR}/$APP_NAME.app"
CONTENTS_DIR="$APP_DIR/Contents"
MACOS_DIR="$CONTENTS_DIR/MacOS"
RESOURCES_DIR="$CONTENTS_DIR/Resources"

mkdir -p "$MACOS_DIR" "$RESOURCES_DIR"

# Write Info.plist
APP_SHA="$(GIT_CONFIG_GLOBAL=/dev/null git -C "$RUSTERM_DIR" rev-parse --short HEAD 2>/dev/null || echo unknown)"
cat > "$CONTENTS_DIR/Info.plist" << PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>CFBundleName</key>
    <string>$APP_NAME</string>
    <key>CFBundleDisplayName</key>
    <string>$APP_NAME</string>
    <key>CFBundleIdentifier</key>
    <string>$APP_ID</string>
    <key>CFBundleVersion</key>
    <string>${APP_VERSION}+${APP_SHA}</string>
    <key>CFBundleShortVersionString</key>
    <string>${APP_VERSION}</string>
    <key>CFBundlePackageType</key>
    <string>APPL</string>
    <key>CFBundleExecutable</key>
    <string>$EXECUTABLE</string>
    <key>CFBundleIconFile</key>
    <string>AppIcon</string>
    <key>LSMinimumSystemVersion</key>
    <string>14.0</string>
    <key>NSHighResolutionCapable</key>
    <true/>
    <key>NSSupportsAutomaticGraphicsSwitching</key>
    <true/>
</dict>
</plist>
PLIST

# Atomically place binary via fresh temp file (new inode for Apple Silicon vnode cache)
# What a run that was stopped left behind goes first: codesign refuses an app with half a program.
# A codesign that was stopped can leave a .cstemp file, which it then refuses too.
rm -f "$MACOS_DIR/$NAMES_PROGRAM_TMP"* "$MACOS_DIR/$EXECUTABLE.cstemp" "$RESOURCES_DIR"/.AppIcon.icns.tmp.*
RUSTERM_BIN_STAGE="$MACOS_DIR/${NAMES_PROGRAM_TMP}$$"
cp "$RUSTERM_BIN" "$RUSTERM_BIN_STAGE"
chmod 755 "$RUSTERM_BIN_STAGE"
mv -f "$RUSTERM_BIN_STAGE" "$MACOS_DIR/$EXECUTABLE"

# Copy AppIcon.icns via temp file
ICNS_DEST_STAGE="$RESOURCES_DIR/.AppIcon.icns.tmp.$$"
cp "$ICNS_STAGE" "$ICNS_DEST_STAGE"
mv -f "$ICNS_DEST_STAGE" "$RESOURCES_DIR/AppIcon.icns"

# The app names the commit of its rush in Resources (Helpers is for code only). A running Rusterm
# refuses a rush without it, so it is away while the program changes.
RUSH_SHA_FILE="$RESOURCES_DIR/$NAMES_RUSH_SHA_FILE"
rm -f "$RUSH_SHA_FILE"
HELPERS_DIR="$CONTENTS_DIR/Helpers"
mkdir -p "$HELPERS_DIR"
# What a run that was stopped left behind.
rm -f "$HELPERS_DIR"/.rush.tmp.*
RUSH_HELPER_STAGE="$HELPERS_DIR/.rush.tmp.$$"
cp "$RUSH_HELPER_READY" "$RUSH_HELPER_STAGE"
mv -f "$RUSH_HELPER_STAGE" "$HELPERS_DIR/rush"
printf '%s\n' "$RUSTERM_RUSH_SHA" > "$RUSH_SHA_FILE.tmp"
mv -f "$RUSH_SHA_FILE.tmp" "$RUSH_SHA_FILE"
rm -rf "$RESOURCES_DIR/Licenses"
cp -R "$LICENCES_STAGE" "$RESOURCES_DIR/Licenses"

# Sign the bundle and register it with LaunchServices. Without --deep, which would sign rush again
# under the name of its file.
codesign --force --sign "$SIGN_IDENTITY" "$APP_DIR"
/usr/bin/codesign --verify --deep --strict "$APP_DIR"
if [[ -n "$STAGE_DIR" ]]; then
    echo "==> Staged $APP_DIR"
    exit 0
fi
# A test names another program here, so that the Mac does not learn of its app.
LSREGISTER="${RUSTERM_LSREGISTER:-/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister}"
"$LSREGISTER" -f "$APP_DIR"

# The commit that the rush $1 reports. Nothing when it does not say one within 5 seconds: the app is
# already in place here, and an old rush that hangs must not stop the rest of the install.
rush_commit() {
    python3 -c 'import json,subprocess,sys
try:
    report=subprocess.run([sys.argv[1],"--version","--json"],stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,stderr=subprocess.DEVNULL,timeout=5,check=True).stdout
    print(json.loads(report).get("git_sha") or "")
except Exception:
    pass' "$1" 9>&-
}

if [[ "$APP_ONLY" -eq 0 ]]; then
    mkdir -p "$NAMES_BIN_DIR"
    RUSH_STAGE="$NAMES_BIN_DIR/.$NAMES_RUSH_PROGRAM.tmp.$$"
    cp "$RUSH_BIN" "$RUSH_STAGE"
    chmod 755 "$RUSH_STAGE"
    sign_path "$RUSH_STAGE" "$RUSH_SIGN_IDENTIFIER"
    validate_rush "$RUSH_STAGE"
    # The same commit again is no earlier version: the one before it stays, as the daemon may run it.
    if [[ -x "$NAMES_BIN_DIR/$NAMES_RUSH_PROGRAM" \
        && "$(rush_commit "$NAMES_BIN_DIR/$NAMES_RUSH_PROGRAM")" != "$RUSTERM_RUSH_SHA" ]]; then
        cp "$NAMES_BIN_DIR/$NAMES_RUSH_PROGRAM" "$RUSH_STAGE.previous"
        mv -f "$RUSH_STAGE.previous" "$NAMES_BIN_DIR/$NAMES_RUSH_PREVIOUS_FILE"
    fi
    mv -f "$RUSH_STAGE" "$NAMES_BIN_DIR/$NAMES_RUSH_PROGRAM"
    echo "==> Installed $NAMES_BIN_DIR/$NAMES_RUSH_PROGRAM (fresh inode)"

    printf '%s\n' "$RUSTERM_RUSH_SHA" > "$RUSH_STAGE.sha"
    mv -f "$RUSH_STAGE.sha" "$NAMES_BIN_DIR/$NAMES_RUSH_SHA_FILE"
fi
echo "==> Installed and registered $APP_DIR"

# Each channel owns one fixed application path and one CLI link.
mkdir -p "$NAMES_BIN_DIR"
ln -sfn "$MACOS_DIR/$EXECUTABLE" "$NAMES_BIN_DIR/$EXECUTABLE"
echo "==> Linked $NAMES_BIN_DIR/$EXECUTABLE -> $MACOS_DIR/$EXECUTABLE"
