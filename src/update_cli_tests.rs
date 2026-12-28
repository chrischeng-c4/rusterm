use std::process::{Command, Stdio};

use super::*;
use crate::update::MAIN;

fn setup() -> Setup {
    Setup {
        tools: Tools {
            curl: "/usr/bin/false".into(),
            hdiutil: "/usr/bin/false".into(),
            codesign: "/usr/bin/codesign".into(),
            security: "/usr/bin/false".into(),
            ditto: "/usr/bin/false".into(),
            plutil: "/usr/bin/false".into(),
            lsregister: "/usr/bin/false".into(),
        },
        home: std::env::var_os("HOME").unwrap().into(),
        app: "/Applications/Rusterm.app".into(),
        channel: MAIN,
        identity: "Rusterm Local Signing".into(),
    }
}

fn run_cli(args: &[&str]) -> (i32, String, String) {
    let args: Vec<String> = std::iter::once("rusterm")
        .chain(args.iter().copied())
        .map(str::to_owned)
        .collect();
    let (mut out, mut err) = (Vec::new(), Vec::new());
    let code = crate::cli::run_with_io(&args, Path::new("/nowhere.sock"), None, &mut out, &mut err)
        .expect("a command");
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (code, text(out), text(err))
}

#[test]
fn update_and_upgrade_are_one_command_and_the_help_names_update() {
    // A test program is no app, so the command ends before it asks anything.
    for name in ["update", "upgrade"] {
        let (code, out, err) = run_cli(&[name, "--check"]);
        assert_eq!((code, out.as_str()), (1, ""), "{err}");
        assert!(
            err.starts_with("Nothing was changed: the command does not run from an app"),
            "{err}"
        );
    }
    let (code, _, err) = run_cli(&["update", "--now"]);
    assert_eq!(code, 2, "{err}");
    for args in [&["help"][..], &["help", "update"], &["upgrade", "--help"]] {
        let (code, out, _) = run_cli(args);
        assert_eq!(code, 0);
        assert!(out.contains("update"), "{out}");
        assert!(!out.contains("upgrade"), "{out}");
    }
}

#[test]
fn an_agent_reads_what_works_in_claude_code_and_in_a_terminal() {
    let text = why(&Stop::Agent, &setup(), &Options::default(), false);
    assert!(text.starts_with("Nothing was changed: "), "{text}");
    assert!(text.contains("do not run it yourself"), "{text}");
    assert!(text.contains("! rusterm update --yes\n"), "{text}");
    assert!(text.ends_with("rusterm update"), "{text}");
    let named = Options {
        version: Some("0.9.2".into()),
        ..Options::default()
    };
    let text = why(&Stop::Agent, &setup(), &named, false);
    assert!(
        text.contains("! rusterm update --yes --version 0.9.2\n"),
        "{text}"
    );
}

#[test]
fn nothing_new_shows_the_build_and_how_to_install_the_published_one() {
    let mut out = Vec::new();
    let done = Done::Nothing {
        installed: "0.9.2+abcdef1".into(),
        adhoc: false,
        rush_differs: false,
    };
    assert_eq!(say(done, &setup(), false, &mut out), 0);
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("Rusterm 0.9.2+abcdef1 is installed"),
        "{text}"
    );
    assert!(text.contains("rusterm update --version 0.9.2\n"), "{text}");
}

#[test]
fn the_report_says_what_is_left_to_do() {
    let report = |next| Report {
        version: "0.9.2".into(),
        kept: "/kept/Rusterm.app".into(),
        signed: true,
        next,
        agy_tabs: Some(vec!["review".into()]),
        link: Linked::Foreign,
        rush: Rushed::Foreign,
        rush_previous: Some("/home/.local/bin/rush.previous".into()),
        asks_again: true,
        agy_profile: Some("work".into()),
        warning: Some("cannot remove a file".into()),
        old_rush_daemon: true,
        opens_old: Some("/kept/Rusterm.app".into()),
    };
    let text = |next| {
        let mut out = Vec::new();
        report_lines(&report(next), &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };
    let stop = text(Next::StopAll);
    for part in [
        "/kept/Rusterm.app",
        "全部停止並離開",
        "review (agy)",
        "~/.local/bin/rusterm is not a link",
        "~/.local/bin/rush was not installed",
        "rush daemon",
        "Warning: macOS would open",
        "rush.previous",
        "macOS will ask",
        "profile work",
        "cannot remove a file",
    ] {
        assert!(stop.contains(part), "{part}: {stop}");
    }
    // A restart of the window keeps the tabs, so none is named.
    assert!(!text(Next::Restart).contains("(agy)"));
}

/// A program that runs from a kept copy keeps that copy, also after the copy
/// was moved there.
#[test]
fn a_running_program_is_found_after_its_folder_was_renamed() {
    const WAIT: &str = "RUSTERM_TEST_UPDATE_WAIT";
    if std::env::var_os(WAIT).is_some() {
        std::thread::sleep(std::time::Duration::from_secs(30));
        return;
    }
    let root = std::env::temp_dir().join(format!("rusterm-update-runs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (from, to) = (root.join("from"), root.join("to"));
    std::fs::create_dir_all(&from).unwrap();
    std::fs::copy(std::env::current_exe().unwrap(), from.join("program")).unwrap();
    let mut child = Command::new(from.join("program"))
        .args(["a_running_program_is_found_after", "--test-threads=1"])
        .env(WAIT, "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let before = (0..100).any(|_| {
        std::thread::sleep(std::time::Duration::from_millis(100));
        runs_from(&from)
    });
    std::fs::rename(&from, &to).unwrap();
    let after = runs_from(&to);
    let _ = child.kill();
    let _ = child.wait();
    let gone = runs_from(&to);
    let _ = std::fs::remove_dir_all(&root);
    assert!(before && after && !gone, "{before} {after} {gone}");
}

/// The whole update against the release that is published, with the real
/// curl, hdiutil, ditto and codesign, in a temporary home. No keychain is
/// asked for and Launch Services is not told. It needs the network, so it is
/// started by hand: `cargo test --lib published_release -- --ignored`.
#[test]
#[ignore]
fn an_update_from_the_published_release_in_a_temporary_folder() {
    struct Yes;
    impl Host for Yes {
        fn caller(&self) -> Caller {
            Caller {
                terminal: true,
                ..Caller::default()
            }
        }
        fn ask(&mut self, _: &Question) -> bool {
            true
        }
        fn in_use(&self, folder: &Path) -> bool {
            runs_from(folder)
        }
        fn opens(&self, _: &str) -> Option<PathBuf> {
            None
        }
        fn running(&self) -> Running {
            Running::default()
        }
    }
    let root = std::env::temp_dir().join(format!("rusterm-update-real-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(&root).unwrap();
    let home = root.canonicalize().unwrap();
    let app = home.join("Applications/Rusterm.app");
    std::fs::create_dir_all(app.join("Contents/MacOS")).unwrap();
    std::fs::write(
        app.join("Contents/Info.plist"),
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><plist version=\"1.0\"><dict>\
         <key>CFBundleIdentifier</key><string>com.faberline.rusterm</string>\
         <key>CFBundleShortVersionString</key><string>0.9.1</string>\
         <key>CFBundleVersion</key><string>0.9.1+0000000</string></dict></plist>",
    )
    .unwrap();
    let mut setup = setup();
    setup.home = home.clone();
    setup.app = app;
    setup.tools = Tools {
        curl: "/usr/bin/curl".into(),
        hdiutil: "/usr/bin/hdiutil".into(),
        codesign: "/usr/bin/codesign".into(),
        // Says that there is no identity.
        security: "/usr/bin/true".into(),
        ditto: "/usr/bin/ditto".into(),
        plutil: "/usr/bin/plutil".into(),
        lsregister: "/usr/bin/true".into(),
    };
    let done = update::run(&setup, &Options::default(), &mut Yes);
    println!("{done:?}");
    let updated = matches!(&done, Ok(Done::Updated(report)) if !report.signed);
    // As the real codesign says it, for an app and for a process.
    let of_app = update::requirement(&setup, setup.app.as_os_str());
    let own = std::ffi::OsString::from(format!("+{}", std::process::id()));
    let of_process = update::requirement(&setup, &own);
    let again = update::run(&setup, &Options::default(), &mut Yes);
    let _ = std::fs::remove_dir_all(&root);
    assert!(updated, "{done:?}");
    assert!(of_app.is_some_and(|line| line.contains("cdhash")));
    assert!(of_process.is_some());
    assert!(matches!(again, Ok(Done::Nothing { .. })), "{again:?}");
}

#[test]
fn ad_hoc_and_another_rush_are_said_when_nothing_is_new() {
    let mut out = Vec::new();
    let done = Done::Nothing {
        installed: "0.9.2+abcdef1".into(),
        adhoc: true,
        rush_differs: true,
    };
    say(done, &setup(), false, &mut out);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("signed ad hoc"), "{text}");
    assert!(text.contains("~/.local/bin/rush differs"), "{text}");
}

#[test]
fn only_the_proxy_settings_are_passed_on() {
    for name in crate::update::PASSED_ON {
        assert!(name.to_ascii_lowercase().ends_with("_proxy"), "{name}");
    }
}

#[test]
fn after_a_cut_update_was_finished_something_was_changed() {
    let mut out = Vec::new();
    say(Done::Declined, &setup(), true, &mut out);
    let text = String::from_utf8(out).unwrap();
    assert_eq!(text, "No new version was installed.\n");
    let text = why(&Stop::Network, &setup(), &Options::default(), true);
    assert!(text.starts_with("No new version was installed: "), "{text}");
}

#[test]
fn only_an_agy_tab_that_will_not_come_back_is_named() {
    let list = json!({ "tabs": [
        { "name": "comes back", "program": "agy", "agy_comes_back": true },
        { "name": "does not", "program": "agy", "agy_comes_back": false },
        // A window of an older version does not say.
        { "name": "unsaid", "program": "agy" },
        { "name": "claude", "program": "claude" },
        // A stopped one leaves its tab a shell.
        { "name": "stopped", "program": "shell", "agy_comes_back": false },
        { "name": "shell", "program": "shell", "agy_comes_back": null },
    ] });
    let named = super::agy_tabs(&list).unwrap();
    assert_eq!(named, ["does not", "unsaid", "stopped"]);
}

#[test]
fn tabs_that_cannot_be_listed_may_not_resume() {
    let report = Report {
        version: "0.9.2".into(),
        kept: "/kept/Rusterm.app".into(),
        signed: true,
        next: Next::StopAll,
        agy_tabs: None,
        link: Linked::Foreign,
        rush: Rushed::Foreign,
        rush_previous: None,
        asks_again: false,
        agy_profile: None,
        warning: None,
        old_rush_daemon: false,
        opens_old: None,
    };
    let mut out = Vec::new();
    report_lines(&report, &mut out).unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(
        text.contains("Tabs that run agy may not resume their conversation."),
        "{text}"
    );
}
