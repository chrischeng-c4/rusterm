//! The side of `rusterm update` that meets the person and the system: who
//! asks, what runs, and the lines that are printed (docs/update.md).

use std::io::{BufRead, IsTerminal, Write};
use std::os::unix::ffi::OsStringExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{json, Value};

use crate::names::{repository, var, APP, CLI, CLI_PREVIEW, DAEMON};
use crate::update::{
    self, Caller, Done, Host, Linked, Next, Options, Question, Report, Running, Rushed, Rustermd,
    Setup, Step, Stop, Tools,
};

const NOTES: &str = concat!("https://github.com/", repository!(), "/releases/tag");

fn identity() -> String {
    std::env::var(var!("SIGN_IDENTITY"))
        .ok()
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("{APP} Local Signing"))
}

/// Runs the command with the tools and folders of this Mac.
pub(crate) fn run<W: Write, E: Write>(options: &Options, stdout: &mut W, stderr: &mut E) -> i32 {
    let Some(home) = std::env::var_os("HOME").filter(|home| !home.is_empty()) else {
        let _ = writeln!(stderr, "Nothing was changed: HOME is not set.");
        return 1;
    };
    // Read once, at the start: after the exchange the path has the new app.
    let app = std::env::current_exe()
        .and_then(|exe| exe.canonicalize())
        .ok()
        .and_then(|exe| crate::restart_window::bundle_of(&exe))
        .unwrap_or_default();
    let setup = Setup {
        tools: Tools {
            curl: "/usr/bin/curl".into(),
            hdiutil: "/usr/bin/hdiutil".into(),
            codesign: "/usr/bin/codesign".into(),
            security: "/usr/bin/security".into(),
            ditto: "/usr/bin/ditto".into(),
            plutil: "/usr/bin/plutil".into(),
            lsregister: "/System/Library/Frameworks/CoreServices.framework/Frameworks/\
                         LaunchServices.framework/Support/lsregister"
                .into(),
        },
        home: home.into(),
        app,
        channel: match crate::instance_name() {
            CLI => update::MAIN,
            _ => update::PREVIEW,
        },
        identity: identity(),
    };
    let mut host = Mac {
        out: stdout,
        setup: &setup,
        named: options.version.is_some(),
        resumed: false,
    };
    let done = update::run(&setup, options, &mut host);
    let resumed = host.resumed;
    let out = host.out;
    match done {
        Ok(done) => say(done, &setup, resumed, out),
        Err(stop) => {
            let _ = writeln!(stderr, "{}", why(&stop, &setup, options, resumed));
            1
        }
    }
}

fn say<W: Write>(done: Done, setup: &Setup, resumed: bool, out: &mut W) -> i32 {
    let _ = match &done {
        Done::Nothing {
            installed,
            adhoc,
            rush_differs,
        } => nothing_new(installed, *adhoc, *rush_differs, out),
        Done::Checked { installed, newest } => writeln!(
            out,
            "Installed: {APP} {installed}  ({})\nNewest:    {APP} {newest}\nNotes:     {NOTES}/v{newest}",
            setup.app.display()
        ),
        Done::Declined if resumed => writeln!(out, "No new version was installed."),
        Done::Declined => writeln!(out, "Nothing was changed."),
        Done::Updated(report) => report_lines(report, out),
    };
    match done {
        Done::Declined => 1,
        _ => 0,
    }
}

fn nothing_new<W: Write>(
    installed: &str,
    adhoc: bool,
    rush_differs: bool,
    out: &mut W,
) -> std::io::Result<()> {
    let published = installed.split('+').next().unwrap_or(installed);
    writeln!(out, "Nothing new: {APP} {installed} is installed.")?;
    if adhoc {
        writeln!(
            out,
            "It is signed ad hoc, so macOS asks for the permissions again after each change. \
             To sign it:"
        )?;
    } else {
        writeln!(out, "To install the published {published} again:")?;
    }
    writeln!(out, "  {CLI} update --version {published}")?;
    if rush_differs {
        writeln!(
            out,
            "~/.local/bin/rush differs from the one of this app; it was left as it is."
        )?;
    }
    Ok(())
}

fn report_lines<W: Write>(report: &Report, out: &mut W) -> std::io::Result<()> {
    writeln!(
        out,
        "Installed {APP} {}. The old app is kept at\n  {}",
        report.version,
        report.kept.display()
    )?;
    if !report.signed {
        writeln!(out, "The app is signed ad hoc.")?;
    }
    match &report.link {
        Linked::Made => writeln!(out, "Made ~/.local/bin/{CLI}.")?,
        Linked::Foreign => writeln!(
            out,
            "~/.local/bin/{CLI} is not a link to this app; it was left as it is."
        )?,
        Linked::Failed(why) => writeln!(
            out,
            "Warning: cannot make the command ~/.local/bin/{CLI}: {why}."
        )?,
        Linked::Kept => {}
    }
    match report.rush {
        Rushed::Updated => writeln!(out, "Updated ~/.local/bin/rush.")?,
        Rushed::Foreign => writeln!(
            out,
            "~/.local/bin/rush was not installed by {APP}; it was left as it is."
        )?,
        Rushed::KeptSigned => writeln!(
            out,
            "~/.local/bin/rush has a fixed signature and the new one has none; it was left as it is."
        )?,
        Rushed::Current | Rushed::Absent => {}
    }
    if let Some(previous) = &report.rush_previous {
        writeln!(out, "The earlier rush is at {}.", previous.display())?;
    }
    if let Some(warning) = &report.warning {
        writeln!(out, "Warning: {warning}.")?;
    }
    if let Some(old) = &report.opens_old {
        writeln!(
            out,
            "Warning: macOS would open the old copy at {}.",
            old.display()
        )?;
    }
    writeln!(out)?;
    if report.asks_again {
        writeln!(
            out,
            "macOS will ask for the permissions once more: the signature is not the one of the old app."
        )?;
    }
    match report.next {
        Next::Open => writeln!(out, "Next: open {APP}.")?,
        Next::Restart => writeln!(
            out,
            "Next: choose Restart {APP}. {DAEMON} stays the old version until everything \
             is stopped once."
        )?,
        Next::StopAll => {
            writeln!(
                out,
                "Next: quit with ⌘Q and choose \"全部停止並離開\" once, then open {APP}.\n\
                 Why: the {DAEMON} that runs now has another signature or protocol than the new app."
            )?;
            match &report.agy_tabs {
                Some(tabs) if !tabs.is_empty() => writeln!(
                    out,
                    "These tabs do not resume their conversation: {}",
                    tabs.iter()
                        .map(|tab| format!("{tab} (agy)"))
                        .collect::<Vec<_>>()
                        .join(", ")
                )?,
                Some(_) => {}
                None => writeln!(
                    out,
                    "The tabs could not be listed. Tabs that run agy may not resume their conversation."
                )?,
            }
            if let Some(profile) = &report.agy_profile {
                writeln!(
                    out,
                    "Only the tabs of profile {profile} were looked at; a full stop ends the tabs of all profiles."
                )?;
            }
        }
    }
    if report.old_rush_daemon {
        writeln!(
            out,
            "A rush daemon of an earlier version still runs. It is replaced when it is idle. \
             One of 0.9.1 or older may need the steps in docs/rush-upgrade.md."
        )?;
    }
    Ok(())
}

fn why(stop: &Stop, setup: &Setup, options: &Options, resumed: bool) -> String {
    // A cut update that was finished first did change something.
    let nothing = match resumed {
        true => "No new version was installed: ",
        false => "Nothing was changed: ",
    };
    let text = match stop {
        Stop::NoRelease => {
            format!("there is no published build of {APP} Preview, so {CLI_PREVIEW} cannot update.")
        }
        Stop::Agent => {
            let version = options
                .version
                .as_deref()
                .map(|v| format!(" --version {v}"))
                .unwrap_or_default();
            return format!(
                "{nothing}this was run by an agent or without a terminal.\n\
                 If you are an agent, ask the user to type this; do not run it yourself.\n\
                 In Claude Code, type:  ! {CLI} update --yes{version}\n\
                 In a terminal, type:   {CLI} update{version}"
            );
        }
        Stop::NoIdentity => format!(
            "there is no identity \"{}\" in the keychain, and only a person at a terminal can \
             install without it (--yes does not answer this). Ask the user to type this in a terminal; \
             do not run it yourself:\n  {CLI} update",
            setup.identity
        ),
        Stop::Busy => "another update is running.".to_owned(),
        Stop::Place(why) => format!("{why} ({}).", setup.app.display()),
        Stop::Network => "cannot get an answer from GitHub.".to_owned(),
        Stop::NotPublished(version) => {
            format!("there is no DMG of {APP} {version} to download.")
        }
        Stop::Checksum => "the checksum of the download does not match.".to_owned(),
        Stop::Image(why) => format!("the downloaded image was not accepted: {why}."),
        Stop::Sign => "the app could not be signed or its signature does not verify.".to_owned(),
        Stop::Requirement => "the signature of the new app would change with each version \
                              (its requirement holds a cdhash)."
            .to_owned(),
        Stop::Program(why) => format!("{why}."),
        Stop::Failed(why) => return format!("Stopped: {why}."),
    };
    format!("{nothing}{text}")
}

/// The person at this terminal, and what runs on this Mac.
struct Mac<'a, W: Write> {
    out: &'a mut W,
    setup: &'a Setup,
    named: bool,
    /// A cut update was finished before the rest of the run.
    resumed: bool,
}

/// `(parent, name of the program)` of `pid`.
fn process(pid: u32) -> Option<(u32, Vec<String>)> {
    let out = Command::new("/bin/ps")
        .args(["-ww", "-o", "ppid=,command=", "-p", &pid.to_string()])
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let line = String::from_utf8_lossy(&out.stdout);
    let mut words = line.split_whitespace();
    let parent = words.next()?.parse().ok()?;
    let name = |word: &str| {
        let name = word.rsplit('/').next().unwrap_or(word);
        name.trim_start_matches('-').to_owned()
    };
    let program = name(words.next()?);
    let mut names = vec![program.clone()];
    // Codex is a script that node runs.
    if program == "node" {
        names.extend(words.next().map(name));
    }
    Some((parent, names))
}

fn parents() -> Vec<String> {
    // SAFETY: the call takes nothing and cannot fail.
    let mut pid = unsafe { libc::getppid() } as u32;
    let mut found = Vec::new();
    for _ in 0..32 {
        if pid <= 1 {
            break;
        }
        let Some((parent, names)) = process(pid) else {
            break;
        };
        found.extend(names);
        pid = parent;
    }
    found
}

/// Whether a process runs a program below `folder`, where it is now: a folder
/// that was renamed counts under its new name.
fn runs_from(folder: &Path) -> bool {
    // When the processes cannot be listed, each copy counts as in use.
    let Ok(folder) = folder.canonicalize() else {
        return true;
    };
    // SAFETY: with no buffer the call only counts.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return true;
    }
    let mut pids = vec![0 as libc::pid_t; count as usize + 64];
    let size = std::mem::size_of_val(pids.as_slice()) as libc::c_int;
    // SAFETY: the buffer is as long as the call is told.
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), size) };
    if count <= 0 {
        return true;
    }
    pids.iter().take(count as usize).any(|&pid| {
        let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: the buffer is as long as the call is told.
        let length =
            unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
        let Ok(length @ 1..) = usize::try_from(length) else {
            return false;
        };
        buffer.truncate(length);
        PathBuf::from(std::ffi::OsString::from_vec(buffer)).starts_with(&folder)
    })
}

/// The tabs of `tab.list` whose `agy` conversation is not resumed.
fn agy_tabs(list: &Value) -> Option<Vec<String>> {
    let tabs = list["tabs"].as_array()?;
    Some(
        tabs.iter()
            // A window of an older version does not say whether it comes back.
            .filter(|tab| match tab["agy_comes_back"].as_bool() {
                Some(comes_back) => !comes_back,
                None => tab["program"] == "agy",
            })
            .filter_map(|tab| tab["name"].as_str().map(str::to_owned))
            .collect(),
    )
}

fn control(method: &str, params: Value) -> Option<Value> {
    crate::cli::send_request(&crate::cli::socket_path(), method, params).ok()
}

impl<W: Write> Host for Mac<'_, W> {
    fn caller(&self) -> Caller {
        let tab_program = std::env::var(var!("SESSION_ID"))
            .ok()
            .and_then(|id| id.parse::<u64>().ok())
            .and_then(|id| control("tab.status", json!({ "session_id": id })))
            .and_then(|tab| tab["program"].as_str().map(str::to_owned));
        Caller {
            terminal: std::io::stdin().is_terminal() && std::io::stdout().is_terminal(),
            claudecode: std::env::var_os("CLAUDECODE").is_some(),
            parents: parents(),
            tab_program,
        }
    }

    fn found(&mut self, installed: &str, version: &str) {
        let label = if self.named {
            "Asked:    "
        } else {
            "Newest:   "
        };
        let _ = writeln!(
            self.out,
            "Installed: {APP} {installed}  ({})\n{label} {APP} {version}\n\
             Notes:     {NOTES}/v{version}",
            self.setup.app.display()
        );
    }

    fn ask(&mut self, question: &Question) -> bool {
        let _ = match question {
            Question::Version { .. } => write!(self.out, "Update now? [y/N] "),
            Question::Unsigned => write!(
                self.out,
                "Signing:   no identity \"{}\" in the keychain.\n\
                 Without it the app stays signed ad hoc: macOS asks again for folder and\n\
                 notification permissions, and can keep asking while {DAEMON} is older.\n\
                 To make one (once): scripts/create-signing-identity.sh in the {APP} repository.\n\
                 Install without it? [y/N] ",
                self.setup.identity
            ),
        };
        let _ = self.out.flush();
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer).is_ok()
            && matches!(answer.trim(), "y" | "Y" | "yes")
    }

    fn in_use(&self, folder: &Path) -> bool {
        runs_from(folder)
    }

    fn opens(&self, bundle_id: &str) -> Option<PathBuf> {
        let workspace = objc2_app_kit::NSWorkspace::sharedWorkspace();
        let id = objc2_foundation::NSString::from_str(bundle_id);
        let url = workspace.URLForApplicationWithBundleIdentifier(&id)?;
        url.path().map(|path| PathBuf::from(path.to_string()))
    }

    fn running(&self) -> Running {
        let tabs = control("tab.list", json!({}));
        let agy_tabs = tabs.as_ref().and_then(agy_tabs);
        let socket = crate::daemon::default_pty_socket_path();
        // One that cannot say what it is counts as another.
        let rustermd = crate::daemon_client::DaemonClient::connect_any_version(socket)
            .ok()
            .map(|client| match client.status() {
                Ok(status) => Rustermd {
                    pid: status.daemon_pid,
                    protocol: Some(status.protocol_version),
                },
                Err(_) => Rustermd {
                    pid: 0,
                    protocol: None,
                },
            });
        let rush = crate::rush_bridge::RushDirs::for_home(&self.setup.home);
        let rush_daemon = crate::rush_bridge::fetch_status(&rush.daemon)
            .ok()
            .and_then(|status| status.build["build_id"].as_str().map(str::to_owned));
        Running {
            window: tabs.is_some(),
            rustermd,
            agy_tabs,
            agy_profile: control("profile.current", json!({}))
                .and_then(|profile| profile["name"].as_str().map(str::to_owned)),
            rush_daemon,
        }
    }

    fn resumed(&mut self, report: &Report) {
        self.resumed = true;
        let _ = writeln!(self.out, "An earlier update was cut; it is finished now.");
        let _ = report_lines(report, self.out);
        let _ = writeln!(self.out);
    }

    fn kept_unsure(&mut self, at: &Path) {
        let _ = writeln!(
            self.out,
            "An app that an earlier update left was kept, and no update removes it:\n  {}",
            at.display()
        );
    }

    fn reached(&mut self, step: Step) {
        let line = match step {
            Step::Downloaded => "Downloaded, checksum OK.",
            Step::Copied => "The app in the image is the one of the release.",
            Step::Signed => "Signature OK.",
            Step::Prepared | Step::Swapped | Step::Kept | Step::RushRenamed | Step::Switched => {
                return
            }
        };
        let _ = writeln!(self.out, "{line}");
    }
}

#[cfg(test)]
#[path = "update_cli_tests.rs"]
mod tests;
