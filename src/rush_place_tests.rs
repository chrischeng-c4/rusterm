//! Where the shims of a tab and the `rush` behind them are (#456). The sandbox
//! of `agy` does not let a program read `~/Library/Application Support`, so
//! nothing that a tab executes can be there. These tests run a real
//! `sandbox-exec` with such a rule over a made-up home.

use super::*;
use crate::profiles::{AuthSource, Binding};
use std::process::{Command, Output};

const COMMIT_ONE: &str = "1111111111111111111111111111111111111111";
const COMMIT_TWO: &str = "2222222222222222222222222222222222222222";

/// A made-up home, by its real path, which is what a sandbox rule names.
struct Home(PathBuf);

impl Home {
    fn new(tag: &str) -> Self {
        let path = PathBuf::from(format!(
            "/private/tmp/rt-place-{}-{tag}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// A stand-in for `rush`: a shell that says its version in `$V`.
fn stand_in(version: u8) -> String {
    format!(
        "#!/bin/sh\n[ \"$1\" = --daemon ] && exit 0\nV={version}; export V\nexec /bin/sh \"$@\"\n"
    )
}

/// The copy of the stand-in, made as the app makes it.
fn copy_into(bin: &Path, commit: &str, version: u8) -> PathBuf {
    crate::app_rush::install_bytes(stand_in(version).as_bytes(), bin, commit, None, &|_| {
        Ok(None)
    })
    .unwrap()
}

/// `echo ok$V` through `shim`, in a sandbox that cannot read
/// `Library/Application Support` of `home`.
fn in_sandbox(home: &Path, shim: &Path) -> Output {
    use crate::home::Alone as _;
    let denied = home
        .canonicalize()
        .unwrap()
        .join("Library/Application Support");
    fs::create_dir_all(&denied).unwrap();
    let profile = format!(
        "(version 1)(allow default)(deny file-read* (subpath \"{}\"))",
        denied.display()
    );
    Command::new("/usr/bin/sandbox-exec")
        .alone()
        .env("HOME", home)
        .args(["-p", &profile])
        .arg(shim)
        .args(["-c", "echo ok$V"])
        .output()
        .unwrap()
}

fn printed(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn old_root(home: &Path, channel: &str) -> PathBuf {
    home.join("Library/Application Support")
        .join(channel)
        .join("rush")
}

#[test]
fn the_shims_of_a_tab_run_where_the_sandbox_denies_application_support() {
    let home = Home::new("tab");
    let dirs = RushDirs::for_home(&home.0);
    let rush = copy_into(&dirs.root.join("bin"), COMMIT_ONE, 1);
    setup_shims(&dirs.root, &rush).unwrap();

    for name in SHIM_NAMES {
        let output = in_sandbox(&home.0, &dirs.shims().join(name));
        assert_eq!(printed(&output), "ok1\n", "{name}");
    }
    // The socket stays in the folder that the sandbox denies: a command runs
    // without the daemon.
    assert!(dirs
        .daemon
        .starts_with(home.0.join("Library/Application Support")));
}

#[test]
fn the_shims_of_a_profile_run_there_too() {
    // The test program has a home of its own.
    let home = PathBuf::from(std::env::var_os("HOME").unwrap());
    let dirs = RushDirs::for_home(&home);
    let rush = copy_into(&dirs.root.join("bin"), COMMIT_ONE, 1);
    let binding = Binding {
        profile_id: "45600000000000000000000000000456".into(),
        auth_source: AuthSource::OAuth,
    };
    let mut options = SpawnOptions::new(rush, &home);
    options
        .env
        .push(("RUSH_SHIM_DIR".into(), dirs.shims().into_os_string()));

    binding.prepare_shell(&mut options).unwrap();

    let shims = options
        .env
        .iter()
        .rev()
        .find(|(k, _)| k == "RUSH_SHIM_DIR")
        .map(|(_, v)| PathBuf::from(v))
        .unwrap();
    assert_ne!(shims, dirs.shims());
    for name in ["sh", "bash", "zsh"] {
        assert_eq!(printed(&in_sandbox(&home, &shims.join(name))), "ok1\n");
    }
}

#[test]
fn each_channel_has_a_private_folder_outside_library_and_tmp() {
    let home = Path::new("/Users/a");
    let long = PathBuf::from(format!("/Users/{}", "a".repeat(100)));
    for home in [home, long.as_path()] {
        let stable = RushDirs::for_channel(home, "rusterm");
        let preview = RushDirs::for_channel(home, "rusterm-preview");
        assert_eq!(stable.root, home.join(".rusterm/rush"));
        assert_eq!(preview.root, home.join(".rusterm-preview/rush"));
    }

    let made = Home::new("mode");
    let dirs = RushDirs::for_home(&made.0);
    let rush = copy_into(&dirs.root.join("bin"), COMMIT_ONE, 1);
    setup_shims(&dirs.root, &rush).unwrap();
    for folder in [dirs.root.clone(), dirs.shims(), dirs.root.join("bin")] {
        let mode = fs::metadata(&folder).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700, "{}", folder.display());
    }
}

#[test]
fn a_tab_with_the_old_folder_keeps_working_after_an_update() {
    let home = Home::new("update");
    let old = old_root(&home.0, crate::instance_name());
    // The version before: shims and copy in one folder.
    let one = copy_into(&old.join("bin"), COMMIT_ONE, 1);
    let old_shim = setup_shims(&old, &one).unwrap().join("zsh");

    let dirs = RushDirs::for_home(&home.0);
    let two = copy_into(&dirs.root.join("bin"), COMMIT_TWO, 2);
    repair(&dirs, &two, &Mutex::new(true)).unwrap();

    // As before, the old tab gets the newest rush.
    assert_eq!(fs::read_link(&old_shim).unwrap(), two);
    assert!(one.exists(), "nothing that a tab can use is deleted");

    // The older version, started again, points its own tabs at its own copy,
    // and leaves the new folder as it is.
    setup_shims(&old, &one).unwrap();
    assert_eq!(fs::read_link(dirs.shims().join("zsh")).unwrap(), two);
}

#[test]
fn the_old_folder_is_not_made_where_there_is_none() {
    let home = Home::new("none");
    let dirs = RushDirs::for_home(&home.0);
    let rush = copy_into(&dirs.root.join("bin"), COMMIT_ONE, 1);

    repair(&dirs, &rush, &Mutex::new(true)).unwrap();

    assert!(!old_root(&home.0, crate::instance_name())
        .join("shims")
        .exists());
}

#[test]
fn the_first_copy_at_the_new_place_knows_the_one_that_the_daemon_runs() {
    let home = Home::new("previous");
    let old = old_root(&home.0, crate::instance_name()).join("bin");
    let one = copy_into(&old, COMMIT_ONE, 1);
    let bin = RushDirs::for_home(&home.0).root.join("bin");

    crate::app_rush::carry_over(&old, &bin);
    let two = copy_into(&bin, COMMIT_TWO, 2);

    let previous = two.with_extension("previous");
    assert_eq!(previous.canonicalize().unwrap(), one);
}

#[test]
fn a_new_tab_drops_the_old_folder_from_its_path() {
    let dirs = RushDirs::for_home(Path::new("/Users/a"));
    let old = old_root(Path::new("/Users/a"), crate::instance_name()).join("shims");
    let path = std::env::join_paths([old.clone(), PathBuf::from("/usr/bin")]).unwrap();
    let mut options = SpawnOptions::new("sh", "/");

    fallback_env(&mut options, &dirs, |name| {
        (name == "PATH").then(|| path.clone())
    });

    assert_eq!(options.env, [("PATH".into(), OsString::from("/usr/bin"))]);
}

/// What stands in the way below a made-up home: a file, or a link to a folder
/// of the user.
fn block(home: &Path, at: &str, link: bool) -> PathBuf {
    let path = home.join(at);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let elsewhere = home.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    if link {
        std::os::unix::fs::symlink(&elsewhere, &path).unwrap();
    } else {
        fs::write(&path, "").unwrap();
    }
    elsewhere
}

#[test]
fn a_new_folder_that_cannot_be_used_leaves_the_former_one_and_says_why() {
    let channel = crate::instance_name();
    let hidden = format!(".{channel}");
    let places = [
        hidden.clone(),
        format!("{hidden}/rush"),
        format!("{hidden}/rush/shims"),
    ];
    for (n, at) in places.iter().enumerate() {
        for link in [false, true] {
            let home = Home::new(&format!("blocked-{n}-{link}"));
            let elsewhere = block(&home.0, at, link);

            let dirs = RushDirs::for_home(&home.0).usable();

            let old = old_root(&home.0, channel);
            assert_eq!(dirs.root, old, "{at} {link}");
            assert_eq!(dirs.daemon, old);
            assert_eq!(dirs.former, None);
            let what = if link { "a link" } else { "not a folder" };
            assert_eq!(
                dirs.problem,
                Some(format!("Old shim folder · ~/{at} is {what}"))
            );
            let rush = copy_into(&dirs.root.join("bin"), COMMIT_ONE, 1);
            let shims = setup_shims(&dirs.root, &rush).unwrap();
            assert_eq!(fs::read_link(shims.join("zsh")).unwrap(), rush);
            assert_eq!(fs::read_dir(elsewhere).unwrap().count(), 0);
        }
    }
}

#[test]
fn a_new_folder_that_can_be_used_is_kept_and_nothing_is_made_by_looking() {
    let home = Home::new("usable");
    let dirs = RushDirs::for_home(&home.0);

    assert_eq!(dirs.clone().usable(), dirs);

    assert_eq!(fs::read_dir(&home.0).unwrap().count(), 0);
}

#[test]
fn the_state_of_the_daemon_says_why_the_former_folder_is_used() {
    let home = Home::new("says");
    let rush = copy_into(&home.0.join("bin"), COMMIT_ONE, 1);
    let mut dirs = RushDirs::under(home.0.join("rt"));
    dirs.problem = Some("Old shim folder · made up".into());
    let (sent, seen) = std::sync::mpsc::channel();

    let _bridge = RushBridge::start_with(rush, dirs, REPAIR_INTERVAL, move |snapshot| {
        let _ = sent.send(snapshot.sync_state);
    })
    .unwrap();

    let state = seen.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(state, "Old shim folder · made up");
}
