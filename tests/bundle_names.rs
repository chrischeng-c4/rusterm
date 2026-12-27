//! Pins the names that `scripts/` writes into the channels: the printed build
//! folders, the bundle of each channel (`Info.plist`, program, staged path), the
//! install folders, the signing identity and the names of the packaged image.
//! The values must stay the same while the scripts take them from one place.
//! Nothing here installs into the real home folder, registers an app or signs
//! with a real identity: every run uses its own HOME and a stage folder.

#[path = "support/home.rs"]
mod home;

mod bundle_support;
use bundle_support::Stand;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

fn scripts_dir() -> PathBuf {
    repo_root().join("scripts")
}

fn bundle_script() -> PathBuf {
    scripts_dir().join("bundle-app.sh")
}

/// The version in the Cargo.toml of the repo, as the scripts read it.
fn cargo_version() -> String {
    let text = fs::read_to_string(repo_root().join("Cargo.toml")).unwrap();
    text.lines()
        .find_map(|line| {
            line.strip_prefix("version = \"")
                .and_then(|rest| rest.strip_suffix('"'))
                .map(str::to_owned)
        })
        .expect("Cargo.toml has a version")
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        let path = std::env::temp_dir().join(format!("rusterm-names-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn folder(&self, name: &str, mode: u32) -> PathBuf {
        let path = self.0.join(name);
        fs::create_dir_all(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        path
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn bash(script: &Path, args: &[&str], scratch: &Scratch) -> Command {
    let mut command = Command::new("/bin/bash");
    command
        .arg(script)
        .args(args)
        .env("HOME", &scratch.0)
        .env("RUSTERM_SIGN_IDENTITY", "no-such-identity-for-a-test")
        .env_remove("RUSH_SHA")
        .env_remove("RUSTERM_RUSH_SHA")
        .env_remove("RUSH_DIR")
        .env_remove("RUSTERM_TARGET_DIR")
        .env_remove("RUSH_TARGET_DIR")
        .env_remove("RUSTERM_DIR");
    command
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

/// Reads one key of a plist with plutil, as a string.
fn plist_value(plist: &Path, key: &str) -> String {
    let output = Command::new("/usr/bin/plutil")
        .args(["-extract", key, "raw"])
        .arg(plist)
        .output()
        .unwrap();
    assert!(output.status.success(), "no key {key}");
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// Stages the app of one channel and returns its bundle folder. The built
/// programs are the stand-ins of tests/bundle_support.
fn stage(scratch: &Scratch, preview: bool) -> PathBuf {
    let stand = Stand::at(scratch.0.clone());
    let (output, stage) = stand.stage(preview.then_some("--preview"), true);
    assert!(output.status.success(), "{}", text(&output));
    let name = if preview {
        "Rusterm Preview"
    } else {
        "Rusterm"
    };
    stage.join(format!("{name}.app"))
}

/// Checks the bundle of one channel: its name, identifier, program and version.
fn assert_bundle(app: &Path, name: &str, identifier: &str, program: &str) {
    let contents = app.join("Contents");
    let plist = contents.join("Info.plist");
    assert_eq!(plist_value(&plist, "CFBundleName"), name);
    assert_eq!(plist_value(&plist, "CFBundleDisplayName"), name);
    assert_eq!(plist_value(&plist, "CFBundleIdentifier"), identifier);
    assert_eq!(plist_value(&plist, "CFBundleExecutable"), program);
    assert_eq!(plist_value(&plist, "CFBundlePackageType"), "APPL");
    assert_eq!(plist_value(&plist, "CFBundleIconFile"), "AppIcon");
    assert_eq!(plist_value(&plist, "LSMinimumSystemVersion"), "14.0");
    let version = cargo_version();
    assert_eq!(plist_value(&plist, "CFBundleShortVersionString"), version);
    let build = plist_value(&plist, "CFBundleVersion");
    assert!(
        build.starts_with(&format!("{version}+")),
        "CFBundleVersion is {build}"
    );
    let binary = contents.join("MacOS").join(program);
    let mode = fs::metadata(&binary).unwrap().permissions().mode();
    assert!(mode & 0o111 != 0, "{} is not executable", binary.display());
    assert!(contents.join("Resources/AppIcon.icns").is_file());
}

#[test]
fn the_printed_folders_are_named_the_same_for_both_channels() {
    let scratch = Scratch::new("printed");
    // A checkout that is not a git repo is named after its folder and "main".
    let checkout = scratch.folder("pin-checkout", 0o755);
    let print = |preview: bool| {
        let mut arguments = vec!["--print-target-dirs"];
        if preview {
            arguments.insert(0, "--preview");
        }
        let output = bash(&bundle_script(), &arguments, &scratch)
            .env("RUSTERM_DIR", &checkout)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output));
        String::from_utf8_lossy(&output.stdout).into_owned()
    };
    let main = print(false);
    assert_eq!(
        main,
        "RUSTERM_TARGET_DIR=/tmp/cargo-target/pin-checkout-main\n\
         RUSH_TARGET_DIR=/tmp/cargo-target/rush-for-pin-checkout-main\n"
    );
    assert_eq!(
        print(true),
        main,
        "the preview channel prints other folders"
    );
}

#[test]
fn the_main_channel_bundle_has_the_names_of_the_release() {
    let scratch = Scratch::new("main");
    let app = stage(&scratch, false);
    assert_eq!(app.file_name().unwrap(), "Rusterm.app");
    assert_bundle(&app, "Rusterm", "com.faberline.rusterm", "rusterm");
}

#[test]
fn the_preview_channel_bundle_has_the_names_of_the_preview() {
    let scratch = Scratch::new("preview");
    let app = stage(&scratch, true);
    assert_eq!(app.file_name().unwrap(), "Rusterm Preview.app");
    assert_bundle(
        &app,
        "Rusterm Preview",
        "com.faberline.rusterm.preview",
        "rusterm-preview",
    );
}

#[test]
fn both_channels_can_be_staged_side_by_side_under_their_own_names() {
    let scratch = Scratch::new("both");
    let main = stage(&scratch, false);
    let preview = stage(&scratch, true);
    assert!(main.join("Contents/MacOS/rusterm").is_file());
    assert!(!main.join("Contents/MacOS/rusterm-preview").exists());
    assert!(preview.join("Contents/MacOS/rusterm-preview").is_file());
    assert!(!preview.join("Contents/MacOS/rusterm").exists());
}

#[test]
fn the_package_names_both_channels_when_the_bundle_is_not_right() {
    // package-dmg.sh checks the bundle first. A bundle without the program
    // stops it at once, and the message names the channel's app and identifier.
    let scratch = Scratch::new("package");
    let script = scripts_dir().join("package-dmg.sh");
    let make = |app: &str, identifier: &str, name: &str| {
        let contents = scratch.0.join(app).join("Contents");
        fs::create_dir_all(&contents).unwrap();
        fs::write(
            contents.join("Info.plist"),
            format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
                 <key>CFBundleIdentifier</key><string>{identifier}</string>\
                 <key>CFBundleName</key><string>{name}</string>\
                 <key>CFBundleExecutable</key><string>{name}</string>\
                 </dict></plist>\n"
            ),
        )
        .unwrap();
        scratch.0.join(app)
    };
    let main = make("Rusterm.app", "com.faberline.rusterm", "Rusterm");
    let output = Command::new("/bin/bash")
        .arg(&script)
        .arg(&main)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        text(&output).contains("Expected Rusterm.app (com.faberline.rusterm)"),
        "{}",
        text(&output)
    );
    let preview = make(
        "Rusterm Preview.app",
        "com.faberline.rusterm.preview",
        "Rusterm Preview",
    );
    let output = Command::new("/bin/bash")
        .arg(&script)
        .arg("--preview")
        .arg(&preview)
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(
        text(&output).contains("Expected Rusterm Preview.app (com.faberline.rusterm.preview)"),
        "{}",
        text(&output)
    );
}

#[test]
fn the_signing_identity_has_the_name_of_the_app() {
    // create-signing-identity.sh stops at once when the identity is already valid.
    let scratch = Scratch::new("identity");
    let stubs = scratch.folder("stubs", 0o755);
    fs::write(
        stubs.join("security"),
        "#!/bin/sh\nif [ \"$1\" = find-identity ]; then\n\
         echo '  1) 0123 \"Rusterm Local Signing\"'\nfi\n",
    )
    .unwrap();
    fs::set_permissions(stubs.join("security"), fs::Permissions::from_mode(0o755)).unwrap();
    let path = format!("{}:/usr/bin:/bin", stubs.display());
    let output = Command::new("/bin/bash")
        .arg(scripts_dir().join("create-signing-identity.sh"))
        .env("HOME", &scratch.0)
        .env("PATH", path)
        .env_remove("RUSTERM_SIGN_IDENTITY")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    assert!(
        String::from_utf8_lossy(&output.stdout).contains(
            "The code-signing identity \"Rusterm Local Signing\" is already in the keychain"
        ),
        "{}",
        text(&output)
    );
}

/// The install folders, the cache, the markers and the temporary names are
/// written in the scripts. Each must still be there, in whichever file of
/// `scripts/` holds it. The non-staged install cannot run here: it registers
/// the app with LaunchServices and links into the real ~/.local/bin.
#[test]
fn the_install_and_temporary_names_are_in_the_scripts() {
    let mut all = String::new();
    for entry in fs::read_dir(scripts_dir()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            if let Ok(body) = fs::read_to_string(&path) {
                all.push_str(&body);
                all.push('\n');
            }
        }
    }
    for needle in [
        "$HOME/Applications",
        "$HOME/.local/bin",
        "rush.sha",
        "rush.previous",
        "$HOME/Library/Caches/rusterm",
        "/tmp/cargo-target",
        "rush-for-",
        "refs/rusterm",
        "rusterm-made",
        "/tmp/rusterm-bundle.",
        "/tmp/rusterm-signing.",
        ".rusterm.tmp.",
        ".rusterm-image.",
        "rusterm-hive",
        "com.faberline.rush",
    ] {
        assert!(all.contains(needle), "scripts/ no longer has {needle}");
    }
}
