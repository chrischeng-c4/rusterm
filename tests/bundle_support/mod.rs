//! Stand-ins for the tests of `scripts/bundle-app.sh` that go as far as the
//! bundle: a Rush source that is a git repository, a `cargo` that reports
//! packages and "builds" the stand-in programs, and two real Mach-O programs
//! (built by `cc`, which signs them ad hoc) that print a version report.
//! No network, no real home folder, no keychain change, no window.

// Each test binary uses its own part of this.
#![allow(dead_code)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

pub const RUSH_VERSION: &str = "0.9.5";

pub fn repo_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

pub fn script(name: &str) -> PathBuf {
    repo_root().join("scripts").join(name)
}

pub fn cargo_version() -> String {
    let text = fs::read_to_string(repo_root().join("Cargo.toml")).unwrap();
    text.lines()
        .find_map(|line| {
            line.strip_prefix("version = \"")
                .and_then(|rest| rest.strip_suffix('"'))
                .map(str::to_owned)
        })
        .expect("Cargo.toml has a version")
}

pub fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

pub fn write_executable(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, body).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn git(dir: &Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=test", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

/// A Mach-O program that answers `--version --json` with `json`, and holds
/// `note` in its data. `cc` signs it ad hoc.
pub fn compile(dir: &Path, name: &str, json: &str, note: &str) -> PathBuf {
    let escape = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let source = dir.join(format!("{name}.c"));
    fs::create_dir_all(dir).unwrap();
    fs::write(
        &source,
        format!(
            "#include <stdio.h>\n#include <string.h>\n\
             __attribute__((used)) static const char note[] = \"{}\";\n\
             int main(int c, char **v) {{\n\
               if (c >= 2 && !strcmp(v[1], \"--version\")) {{ puts(\"{}\"); return note[0] == 'x'; }}\n\
               return 0;\n}}\n",
            escape(note),
            escape(json)
        ),
    )
    .unwrap();
    let out = dir.join(name);
    let status = Command::new("cc")
        .args(["-O0", "-o"])
        .arg(&out)
        .arg(&source)
        .status()
        .expect("cc");
    assert!(status.success(), "cc failed");
    out
}

/// Everything one test needs, below `root` (which is also `HOME`).
pub struct Stand {
    pub root: PathBuf,
    pub rush_src: PathBuf,
    pub rusterm_src: PathBuf,
    pub commit: String,
    pub target: PathBuf,
    pub rush_target: PathBuf,
}

impl Stand {
    pub fn new(tag: &str) -> Self {
        let root = std::env::temp_dir().join(format!("rusterm-stand-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        Self::at(root)
    }

    /// The stand-ins inside `root`, which is the home folder of the test, with the
    /// programs in the target folders. Calling it again for the same folder is fine.
    pub fn at(root: PathBuf) -> Self {
        let stand = Self::bare_at(root);
        stand.place(&stand.commit.clone());
        stand
    }

    /// The same without programs in the target folders.
    pub fn bare_at(root: PathBuf) -> Self {
        fs::create_dir_all(&root).unwrap();
        let stand = root.join("stand");
        let rush_src = stand.join("rush-src");
        let rusterm_src = stand.join("rusterm-src");
        let target = root.join("target");
        let rush_target = root.join("rush-target");
        let fresh = !rush_src.join(".git").exists();
        if fresh {
            fs::create_dir_all(&rush_src).unwrap();
            fs::create_dir_all(&rusterm_src).unwrap();
            fs::write(
                rush_src.join("Cargo.toml"),
                format!("[package]\nname = \"rush\"\nversion = \"{RUSH_VERSION}\"\n"),
            )
            .unwrap();
            fs::write(rush_src.join("LICENSE"), "The rush licence text\n").unwrap();
            git(&rush_src, &["init", "-q"]);
            git(
                &rush_src,
                &["config", "uploadpack.allowReachableSHA1InWant", "true"],
            );
            git(&rush_src, &["add", "-A"]);
            git(&rush_src, &["commit", "-q", "-m", "rush"]);
            git(&rush_src, &["tag", &format!("v{}", cargo_version())]);
            fs::write(
                rusterm_src.join("Cargo.toml"),
                format!(
                    "[package]\nname = \"rusterm\"\nversion = \"{}\"\n",
                    cargo_version()
                ),
            )
            .unwrap();
            fs::write(rusterm_src.join("LICENSE"), "The rusterm licence text\n").unwrap();
        }
        let commit = git(&rush_src, &["rev-parse", "HEAD"]);
        for dir in [&target, &rush_target] {
            if !dir.exists() {
                fs::create_dir_all(dir.join("release")).unwrap();
                fs::set_permissions(dir, fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        let stand = Self {
            root,
            rush_src,
            rusterm_src,
            commit,
            target,
            rush_target,
        };
        stand.install_cargo();
        stand.make(RUSH_VERSION, &stand.commit.clone(), "");
        stand
    }

    pub fn rush_json(&self, version: &str, sha: &str) -> String {
        format!(
            "{{\"name\":\"rush\",\"version\":\"{version}\",\"git_sha\":\"{sha}\",\"dirty\":false,\"protocol_version\":2}}"
        )
    }

    /// Makes the two programs in `made/`. `note` is text that the Rusterm program carries.
    pub fn make(&self, version: &str, sha: &str, note: &str) {
        let made = self.root.join("made");
        compile(&made, "rush", &self.rush_json(version, sha), "");
        compile(
            &made,
            "rusterm",
            &format!(
                "{{\"expected_rush_sha\":\"{}\",\"expected_rush_tag\":null}}",
                self.commit
            ),
            note,
        );
    }

    /// Puts the two programs into the target folders, as a build would.
    pub fn place(&self, _sha: &str) {
        let made = self.root.join("made");
        fs::copy(made.join("rush"), self.rush_target.join("release/rush")).unwrap();
        fs::copy(made.join("rusterm"), self.target.join("release/rusterm")).unwrap();
    }

    /// Makes and places the programs.
    pub fn programs(&self, version: &str, sha: &str, note: &str) {
        self.make(version, sha, note);
        self.place(sha);
    }

    /// Packages for the licence texts: `(name, version, spdx, folder)`.
    pub fn metadata(&self, checkout: &Path, packages: &[(&str, &str, &str, &Path)]) {
        let id = |name: &str| format!("{name} 1.0.0 (stand)");
        let mut list = vec![format!(
            "{{\"id\":\"root 1.0.0 (stand)\",\"name\":\"root\",\"version\":\"1.0.0\",\"license\":\"MIT\",\"manifest_path\":\"{}/Cargo.toml\"}}",
            checkout.display()
        )];
        let mut deps = Vec::new();
        let mut nodes = vec![];
        for (name, version, spdx, folder) in packages {
            list.push(format!(
                "{{\"id\":\"{}\",\"name\":\"{name}\",\"version\":\"{version}\",\"license\":\"{spdx}\",\"manifest_path\":\"{}/Cargo.toml\"}}",
                id(name),
                folder.display()
            ));
            deps.push(format!(
                "{{\"pkg\":\"{}\",\"dep_kinds\":[{{\"kind\":null,\"target\":null}}]}}",
                id(name)
            ));
            nodes.push(format!("{{\"id\":\"{}\",\"deps\":[]}}", id(name)));
        }
        nodes.push(format!(
            "{{\"id\":\"root 1.0.0 (stand)\",\"deps\":[{}]}}",
            deps.join(",")
        ));
        let json = format!(
            "{{\"packages\":[{}],\"resolve\":{{\"root\":\"root 1.0.0 (stand)\",\"nodes\":[{}]}}}}",
            list.join(","),
            nodes.join(",")
        );
        let file = self.root.join("stand").join(format!(
            "{}.json",
            checkout.file_name().unwrap().to_str().unwrap()
        ));
        fs::write(file, json).unwrap();
    }

    /// A crate folder with the given files.
    pub fn crate_folder(&self, name: &str, files: &[(&str, &str)]) -> PathBuf {
        let dir = self.root.join("stand/crates").join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("Cargo.toml"), "").unwrap();
        for (file, body) in files {
            let path = dir.join(file);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, body).unwrap();
        }
        dir
    }

    fn install_cargo(&self) {
        // A test that put a cargo of its own there keeps it.
        if self.root.join(".cargo/bin/cargo").exists() {
            return;
        }
        write_executable(
            &self.root.join(".cargo/bin/cargo"),
            r##"#!/bin/bash
case "$1" in
  metadata)
    f="$STAND_DIR/$(basename "$PWD").json"
    if [ -f "$f" ]; then cat "$f"; else echo '{"packages":[],"resolve":{"root":"root 1.0.0 (stand)","nodes":[]}}'; fi ;;
  build)
    echo "BUILD $PWD ENCODED=$CARGO_ENCODED_RUSTFLAGS CFLAGS=$CFLAGS" >> "$HOME/cargo-build.log"
    target=""; prev=""
    for arg in "$@"; do [ "$prev" = "--target-dir" ] && target="$arg"; prev="$arg"; done
    mkdir -p "$target/release"
    if grep -q 'name = "rush"' Cargo.toml 2>/dev/null; then
      cp "$STAND_MADE/rush" "$target/release/rush"
    else
      cp "$STAND_MADE/rusterm" "$target/release/rusterm"
    fi ;;
  *) exit 0 ;;
esac
"##,
        );
    }

    /// The script with this stand's environment.
    pub fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new("/bin/bash");
        cmd.arg(script("bundle-app.sh"))
            .args(args)
            .env("HOME", &self.root)
            .env("RUSTERM_DIR", &self.rusterm_src)
            .env("RUSH_DIR", &self.rush_src)
            .env("RUSTERM_TARGET_DIR", &self.target)
            .env("RUSH_TARGET_DIR", &self.rush_target)
            .env("RUSTERM_RUSH_CACHE", self.root.join("cache"))
            .env("RUSTERM_SIGN_IDENTITY", "no-such-identity-for-a-test")
            // The Mac must not learn of an app in a temporary folder.
            .env("RUSTERM_LSREGISTER", "/usr/bin/true")
            .env("STAND_DIR", self.root.join("stand"))
            .env("STAND_MADE", self.root.join("made"))
            .env_remove("RUSH_SHA")
            .env_remove("RUSTERM_RUSH_SHA")
            .env_remove("RUSTERM_RUSH_TAG")
            .env_remove("RUSTFLAGS")
            .env_remove("CARGO_ENCODED_RUSTFLAGS");
        cmd
    }

    /// Stages the app of a channel into `stage` and returns the output.
    pub fn stage(&self, channel: Option<&str>, skip_build: bool) -> (Output, PathBuf) {
        let stage = self.root.join("stage");
        let mut args: Vec<&str> = channel.into_iter().collect();
        if skip_build {
            args.push("--skip-build");
        }
        args.extend(["--stage-dir", stage.to_str().unwrap()]);
        (self.command(&args).output().unwrap(), stage)
    }
}

impl Drop for Stand {
    fn drop(&mut self) {
        // A stand inside the folder of a test is removed with that folder.
        if self.root.starts_with(std::env::temp_dir())
            && self
                .root
                .file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("rusterm-stand-"))
        {
            let _ = fs::remove_dir_all(&self.root);
        }
    }
}
