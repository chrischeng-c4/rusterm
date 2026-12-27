//! `rusterm update` with stand-ins for the release server, `hdiutil`,
//! `codesign`, `security` and `lsregister`, in a home of its own (#461).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use sha2::{Digest, Sha256};

use crate::update::{
    is_agent, parse, run, Caller, Done, Host, Linked, Next, Options, Question, Running, Rushed,
    Rustermd, Setup, Step, Stop, Tools, MAIN, PREVIEW,
};

const OLD_RUSH: &str = "1111111111111111111111111111111111111111";
const NEW_RUSH: &str = "2222222222222222222222222222222222222222";
const IDENTITY: &str = "Rusterm Local Signing";

fn write(path: &Path, text: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, text).unwrap();
}

fn script(path: &Path, body: &str) {
    write(path, &format!("#!/bin/sh\n{body}\n"));
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// An app as bundle-app.sh makes it. Its programs note in `ran` that they ran.
fn make_app(app: &Path, version: &str, rush: &str, signer: Option<&str>, ran: &Path) {
    let plist = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<plist version=\"1.0\"><dict>\
         <key>CFBundleIdentifier</key><string>com.faberline.rusterm</string>\
         <key>CFBundleName</key><string>Rusterm</string>\
         <key>CFBundleExecutable</key><string>rusterm</string>\
         <key>CFBundleShortVersionString</key><string>{version}</string>\
         <key>CFBundleVersion</key><string>{version}+abcdef1</string>\
         </dict></plist>\n"
    );
    write(&app.join("Contents/Info.plist"), &plist);
    let signed = signer.map_or(String::new(), |by| format!("\n# signed:{by}"));
    script(
        &app.join("Contents/MacOS/rusterm"),
        &format!(
            "echo rusterm >> '{ran}'\necho '{{\"version\":\"{version}\",\
             \"git_sha\":\"abcdef1abcdef1abcdef1abcdef1abcdef1abcde\",\
             \"rustermd_protocol\":2,\"expected_rush_sha\":\"{rush}\"}}'{signed}",
            ran = ran.display()
        ),
    );
    script(
        &app.join("Contents/Helpers/rush"),
        &format!(
            "echo rush >> '{ran}'\necho '{{\"version\":\"{version}\",\"git_sha\":\"{rush}\",\
             \"dirty\":false,\"protocol_version\":2}}'{signed}",
            ran = ran.display()
        ),
    );
    write(
        &app.join("Contents/Resources/rush.sha"),
        &format!("{rush}\n"),
    );
}

/// Every file below `folder` with its text, and every link with its target.
fn tree(folder: &Path) -> BTreeMap<PathBuf, String> {
    let mut found = BTreeMap::new();
    let mut left = vec![folder.to_owned()];
    while let Some(dir) = left.pop() {
        for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let kind = entry.file_type().unwrap();
            let name = path.strip_prefix(folder).unwrap().to_owned();
            if kind.is_symlink() {
                let target = fs::read_link(&path).unwrap();
                found.insert(name, format!("-> {}", target.display()));
            } else if kind.is_dir() {
                left.push(path);
            } else {
                found.insert(
                    name,
                    String::from_utf8_lossy(&fs::read(&path).unwrap()).into(),
                );
            }
        }
    }
    found
}

struct World {
    root: PathBuf,
    setup: Setup,
}

impl Drop for World {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl World {
    /// Rusterm 0.9.1, signed with the identity, installed with its commands;
    /// 0.9.2 is published.
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("rusterm-update-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let home = root.join("home");
        let app = home.join("Applications/Rusterm.app");
        let f = root.join("server");
        let log = f.join("log");
        make_app(&app, "0.9.1", OLD_RUSH, Some(IDENTITY), &f.join("ran-old"));
        fs::create_dir_all(home.join(".local/bin")).unwrap();
        std::os::unix::fs::symlink(
            app.join("Contents/MacOS/rusterm"),
            home.join(".local/bin/rusterm"),
        )
        .unwrap();
        script(&home.join(".local/bin/rush"), "echo old-rush");
        write(&home.join(".local/bin/rush.sha"), &format!("{OLD_RUSH}\n"));
        write(
            &home.join("Library/Application Support/rusterm/workspaces.json"),
            "{\"saved\":1}",
        );
        write(&f.join("identities"), &format!("  1) AB \"{IDENTITY}\"\n"));

        let tools = root.join("tools");
        let at = f.display().to_string();
        script(
            &tools.join("curl"),
            &format!(
                r#"F='{at}'
echo "curl $*" >> "$F/log"
[ -e "$F/offline" ] && exit 6
out= url=
while [ $# -gt 0 ]; do
  case "$1" in -o|--output) out="$2"; shift ;; https://*) url="$1" ;; esac
  shift
done
case "$url" in
  https://api.github.com/repos/chrischeng-c4/rusterm/releases/latest) from="$F/latest" ;;
  https://github.com/chrischeng-c4/rusterm/releases/download/*) from="$F/download/${{url#*/releases/download/}}" ;;
  https://raw.githubusercontent.com/chrischeng-c4/rusterm/*) from="$F/raw/${{url#*/chrischeng-c4/rusterm/}}" ;;
  *) exit 3 ;;
esac
[ -f "$from" ] || exit 22
if [ -n "$out" ]; then /bin/cp "$from" "$out"; else /bin/cat "$from"; fi"#
            ),
        );
        script(
            &tools.join("hdiutil"),
            &format!(
                r#"F='{at}'
echo "hdiutil $*" >> "$F/log"
verb="$1" mount= last=
while [ $# -gt 0 ]; do
  [ "$1" = -mountpoint ] && mount="$2"
  last="$1"; shift
done
case "$verb" in
  attach) /bin/cp -R "$(/bin/cat "$last")/." "$mount/" ;;
  detach) /bin/rm -rf "$last"/* ;;
esac"#
            ),
        );
        script(
            &tools.join("security"),
            &format!("echo \"security $*\" >> '{at}/log'\n/bin/cat '{at}/identities'"),
        );
        script(
            &tools.join("codesign"),
            &format!(
                r##"F='{at}'
echo "codesign $*" >> "$F/log"
mode= id= last=
while [ $# -gt 0 ]; do
  case "$1" in
    --sign) mode=sign; id="$2"; shift ;;
    --verify) mode=verify ;;
    -d) mode=show ;;
  esac
  last="$1"; shift
done
program="$last"
[ -d "$last" ] && program="$last/Contents/MacOS/rusterm"
case "$mode" in
  sign) [ -e "$F/sign-fails" ] && exit 1; echo "# signed:$id" >> "$program" ;;
  verify) [ -e "$F/verify-fails" ] && exit 1; exit 0 ;;
  show)
    case "$last" in +*) /bin/cat "$F/running-requirement"; exit 0 ;; esac
    by="$(/usr/bin/sed -n 's/^# signed://p' "$program" | /usr/bin/tail -n 1)"
    if [ -n "$by" ] && [ ! -e "$F/cdhash" ]; then
      echo "designated => identifier \"x\" and certificate leaf = H\"$by\""
    else
      echo "# designated => cdhash H\"00\""
    fi ;;
esac"##
            ),
        );
        script(
            &tools.join("lsregister"),
            &format!("echo \"lsregister $*\" >> '{}'", log.display()),
        );

        let setup = Setup {
            tools: Tools {
                curl: tools.join("curl"),
                hdiutil: tools.join("hdiutil"),
                codesign: tools.join("codesign"),
                security: tools.join("security"),
                ditto: "/usr/bin/ditto".into(),
                plutil: "/usr/bin/plutil".into(),
                lsregister: tools.join("lsregister"),
            },
            home,
            app,
            channel: MAIN,
            identity: IDENTITY.into(),
        };
        let world = Self { root, setup };
        world.publish("0.9.2", NEW_RUSH);
        world
    }

    fn server(&self) -> PathBuf {
        self.root.join("server")
    }

    fn publish(&self, version: &str, rush: &str) {
        let f = self.server();
        let image = f.join(format!("image-{version}"));
        make_app(
            &image.join("Rusterm.app"),
            version,
            rush,
            None,
            &f.join("ran"),
        );
        let name = format!("Rusterm-{version}-arm64.dmg");
        let folder = f.join(format!("download/v{version}"));
        let dmg = image.display().to_string();
        write(&folder.join(&name), &dmg);
        let sum: String = Sha256::digest(dmg.as_bytes())
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect();
        write(
            &folder.join(format!("{name}.sha256")),
            &format!("{sum}  {name}\n"),
        );
        write(
            &f.join(format!("raw/v{version}/rush.pair")),
            &format!("tag=v{version}\ncommit={rush}\n"),
        );
        write(
            &f.join("latest"),
            &format!("{{\"tag_name\":\"v{version}\"}}"),
        );
    }

    fn image_app(&self) -> PathBuf {
        self.server().join("image-0.9.2/Rusterm.app")
    }

    fn log(&self) -> String {
        fs::read_to_string(self.server().join("log")).unwrap_or_default()
    }

    /// Whether a program of the download ran.
    fn ran(&self) -> bool {
        self.server().join("ran").exists()
    }

    fn home(&self) -> &Path {
        &self.setup.home
    }

    fn data(&self) -> PathBuf {
        self.home().join("Library/Application Support/rusterm")
    }

    fn installed(&self) -> BTreeMap<PathBuf, String> {
        tree(&self.setup.app)
    }

    fn installed_version(&self) -> &'static str {
        let plist = fs::read_to_string(self.setup.app.join("Contents/Info.plist")).unwrap();
        ["0.9.1", "0.9.2"]
            .into_iter()
            .find(|v| plist.contains(&format!("<string>{v}+")))
            .expect("a known version")
    }

    fn run(&self, options: Options, person: &mut Person) -> Result<Done, Stop> {
        run(&self.setup, &options, person)
    }

    fn update(&self) -> Result<Done, Stop> {
        self.run(Options::default(), &mut Person::default())
    }

    /// Fails with `stop` and leaves the app, the commands and the saved tabs.
    fn refuses(&self, options: Options, person: &mut Person, stop: Stop) {
        let before = tree(self.home());
        assert_eq!(self.run(options, person).unwrap_err(), stop);
        let mut after = tree(self.home());
        after.retain(|path, _| before.contains_key(path) || !is_of_the_update(path));
        assert_eq!(after, before);
    }
}

/// The lock of the update is the one file that a refusal may leave.
fn is_of_the_update(path: &Path) -> bool {
    path.ends_with("update.lock")
}

/// A person at a terminal who says yes.
struct Person {
    caller: Caller,
    answers: bool,
    asked: Vec<Question>,
    running: Running,
    used: Vec<PathBuf>,
    opens: Option<PathBuf>,
    killed_at: Option<Step>,
    unsure: Vec<PathBuf>,
    resumed: Vec<crate::update::Report>,
    /// Runs when the person is asked.
    on_ask: Option<Box<dyn FnMut()>>,
    /// At this step a file that cannot be removed appears in this folder.
    stuck: Option<(Step, PathBuf)>,
}

impl Default for Person {
    fn default() -> Self {
        Self {
            caller: Caller {
                terminal: true,
                ..Caller::default()
            },
            answers: true,
            asked: Vec::new(),
            running: Running::default(),
            used: Vec::new(),
            opens: None,
            killed_at: None,
            unsure: Vec::new(),
            resumed: Vec::new(),
            on_ask: None,
            stuck: None,
        }
    }
}

impl Host for Person {
    fn caller(&self) -> Caller {
        self.caller.clone()
    }
    fn ask(&mut self, question: &Question) -> bool {
        self.asked.push(question.clone());
        if let Some(on_ask) = &mut self.on_ask {
            on_ask();
        }
        self.answers
    }
    fn in_use(&self, folder: &Path) -> bool {
        self.used.iter().any(|used| used.starts_with(folder))
    }
    fn opens(&self, _: &str) -> Option<PathBuf> {
        self.opens.clone()
    }
    fn running(&self) -> Running {
        self.running.clone()
    }
    fn kept_unsure(&mut self, at: &Path) {
        self.unsure.push(at.to_owned());
    }
    fn resumed(&mut self, report: &crate::update::Report) {
        self.resumed.push(report.clone());
    }
    fn reached(&mut self, step: Step) {
        if let Some((_, folder)) = self.stuck.as_ref().filter(|(at, _)| *at == step) {
            write(&folder.join("stuck"), "");
            chflags("uchg", &folder.join("stuck"));
        }
        assert!(self.killed_at != Some(step), "killed at {step:?}");
    }
}

fn updated(done: Result<Done, Stop>) -> crate::update::Report {
    match done {
        Ok(Done::Updated(report)) => report,
        other => panic!("not updated: {other:?}"),
    }
}

fn args(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| (*arg).to_owned()).collect()
}

#[test]
fn the_arguments() {
    assert_eq!(parse(&[]), Ok(Options::default()));
    assert_eq!(
        parse(&args(&["--check", "--yes", "--version", "0.9.2"])),
        Ok(Options {
            check: true,
            yes: true,
            version: Some("0.9.2".into())
        })
    );
    for wrong in [
        &["--version"][..],
        &["--version", "v0.9"],
        &["--version", "0.7.1"],
        &["--version", "0.9.2/../x"],
        &["now"],
    ] {
        assert!(parse(&args(wrong)).is_err(), "{wrong:?}");
    }
}

#[test]
fn who_is_an_agent() {
    let person = Person::default().caller;
    assert!(!is_agent(&person));
    let cases = [
        Caller {
            terminal: false,
            ..person.clone()
        },
        Caller {
            claudecode: true,
            ..person.clone()
        },
        Caller {
            parents: vec!["zsh".into(), "claude".into()],
            ..person.clone()
        },
        Caller {
            parents: vec!["codex".into()],
            ..person.clone()
        },
        Caller {
            parents: vec!["agy".into()],
            ..person.clone()
        },
        Caller {
            tab_program: Some("claude".into()),
            ..person.clone()
        },
    ];
    for case in cases {
        assert!(is_agent(&case), "{case:?}");
    }
    let shell = Caller {
        tab_program: Some("shell".into()),
        parents: vec!["rush".into(), "rustermd".into()],
        ..person
    };
    assert!(!is_agent(&shell));
}

#[test]
fn an_update_replaces_the_app_and_keeps_the_old_one() {
    let world = World::new();
    let old = world.installed();
    let mut person = Person::default();
    let report = updated(world.run(Options::default(), &mut person));

    assert_eq!(world.installed_version(), "0.9.2");
    assert_eq!(report.version, "0.9.2");
    assert!(report.signed);
    assert_eq!(report.next, Next::Open);
    assert_eq!(
        person.asked,
        [Question::Version {
            installed: "0.9.1+abcdef1".into(),
            newest: "0.9.2".into()
        }]
    );
    let kept = world.data().join("previous.noindex/0.9.1+abcdef1");
    assert_eq!(report.kept, kept.join("Rusterm.app"));
    assert_eq!(tree(&report.kept), old);
    assert_eq!(
        fs::read_to_string(kept.join("workspaces.json")).unwrap(),
        "{\"saved\":1}"
    );
    assert_eq!(report.link, Linked::Kept);
    assert_eq!(report.rush, Rushed::Updated);
    let bin = world.home().join(".local/bin");
    let rush = fs::read_to_string(bin.join("rush")).unwrap();
    assert!(
        rush.contains(NEW_RUSH) && rush.contains("signed:"),
        "{rush}"
    );
    assert_eq!(
        fs::read_to_string(bin.join("rush.sha")).unwrap().trim(),
        NEW_RUSH
    );
    assert!(fs::read_to_string(bin.join("rush.previous"))
        .unwrap()
        .contains("old-rush"));
}

#[test]
fn the_download_is_over_https_only_and_reads_no_curlrc() {
    let world = World::new();
    updated(world.update());
    for line in world.log().lines().filter(|l| l.starts_with("curl ")) {
        assert!(line.starts_with("curl -q "), "{line}");
        assert!(line.contains("--proto =https"), "{line}");
        assert!(line.contains("--proto-redir =https"), "{line}");
    }
}

#[test]
fn rush_is_signed_first_then_the_app_without_deep() {
    let world = World::new();
    updated(world.update());
    let log = world.log();
    let signs: Vec<&str> = log
        .lines()
        .filter(|l| l.starts_with("codesign ") && l.contains("--sign"))
        .collect();
    assert_eq!(signs.len(), 2, "{signs:?}");
    assert!(signs[0].contains("--identifier com.faberline.rush"));
    assert!(signs[0].ends_with("Contents/Helpers/rush"), "{}", signs[0]);
    assert!(signs[1].ends_with("Rusterm.app"), "{}", signs[1]);
    assert!(signs.iter().all(|l| !l.contains("--deep")));
    // Never the installed app itself.
    let installed = world.setup.app.display().to_string();
    assert!(signs.iter().all(|l| !l.contains(&installed)), "{signs:?}");
    assert!(log.lines().any(|l| l.contains("--verify --deep --strict")));
}

#[test]
fn launch_services_learns_the_new_app_and_forgets_the_old() {
    let world = World::new();
    let report = updated(world.update());
    let log = world.log();
    assert!(log.contains(&format!("lsregister -f {}", world.setup.app.display())));
    assert!(log.contains(&format!("lsregister -u {}", report.kept.display())));
    assert_eq!(report.opens_old, None);
}

#[test]
fn an_old_copy_that_macos_would_open_is_said() {
    let world = World::new();
    let old = world
        .data()
        .join("previous.noindex/0.9.1+abcdef1/Rusterm.app");
    let mut person = Person {
        opens: Some(old.clone()),
        ..Person::default()
    };
    let report = updated(world.run(Options::default(), &mut person));
    assert_eq!(report.opens_old, Some(old));
}

#[test]
fn check_only_looks() {
    let world = World::new();
    let before = tree(world.home());
    let options = Options {
        check: true,
        ..Options::default()
    };
    let mut person = Person::default();
    person.caller.claudecode = true;
    match world.run(options, &mut person) {
        Ok(Done::Checked { installed, newest }) => {
            assert_eq!(installed, "0.9.1+abcdef1");
            assert_eq!(newest, "0.9.2");
        }
        other => panic!("{other:?}"),
    }
    assert!(person.asked.is_empty());
    assert_eq!(tree(world.home()), before);
    assert!(!world.log().contains("download"));
}

#[test]
fn a_second_run_changes_nothing() {
    let world = World::new();
    updated(world.update());
    let before = tree(world.home());
    let signed = world.log().matches("--sign").count();
    match world.update() {
        Ok(Done::Nothing { installed, .. }) => assert_eq!(installed, "0.9.2+abcdef1"),
        other => panic!("{other:?}"),
    }
    assert_eq!(tree(world.home()), before);
    assert_eq!(world.log().matches("--sign").count(), signed);
}

#[test]
fn a_version_that_is_named_is_installed_also_when_it_is_the_same() {
    let world = World::new();
    updated(world.update());
    let options = Options {
        version: Some("0.9.2".into()),
        ..Options::default()
    };
    let report = updated(world.run(options, &mut Person::default()));
    assert!(report.kept.ends_with("0.9.2+abcdef1/Rusterm.app"));
}

#[test]
fn an_agent_changes_nothing_without_yes() {
    let world = World::new();
    let mut person = Person::default();
    person.caller.parents = vec!["claude".into()];
    world.refuses(Options::default(), &mut person, Stop::Agent);
    assert!(person.asked.is_empty());
    assert!(!world.log().contains("download"));

    let yes = Options {
        yes: true,
        ..Options::default()
    };
    updated(world.run(yes, &mut person));
    assert!(person.asked.is_empty());
}

#[test]
fn no_answers_no() {
    let world = World::new();
    let before = tree(world.home());
    let mut person = Person {
        answers: false,
        ..Person::default()
    };
    assert!(matches!(
        world.run(Options::default(), &mut person),
        Ok(Done::Declined)
    ));
    assert_eq!(tree(world.home()), before);
    assert!(!world.log().contains("download"));
}

#[test]
fn without_an_identity_yes_is_not_enough() {
    let world = World::new();
    write(
        &world.server().join("identities"),
        "     0 valid identities found\n",
    );
    let yes = Options {
        yes: true,
        ..Options::default()
    };
    let mut agent = Person::default();
    agent.caller.claudecode = true;
    world.refuses(yes.clone(), &mut agent, Stop::NoIdentity);
    assert!(agent.asked.is_empty());

    let mut person = Person {
        answers: false,
        ..Person::default()
    };
    assert!(matches!(
        world.run(yes.clone(), &mut person),
        Ok(Done::Declined)
    ));
    assert_eq!(person.asked, [Question::Unsigned]);

    let report = updated(world.run(yes, &mut Person::default()));
    assert!(!report.signed);
    assert!(!world.log().contains("--sign"));
}

#[test]
fn preview_has_no_release_and_touches_nothing() {
    let mut world = World::new();
    world.setup.channel = PREVIEW;
    for check in [false, true] {
        let options = Options {
            check,
            ..Options::default()
        };
        world.refuses(options, &mut Person::default(), Stop::NoRelease);
    }
    assert_eq!(world.log(), "");
}

#[test]
fn an_app_that_is_not_this_channel_or_not_a_bundle_is_refused() {
    let mut world = World::new();
    world.setup.app = world.home().join("Applications/Nothing.app");
    assert!(matches!(world.update(), Err(Stop::Place(_))));

    let world = World::new();
    let plist = world.setup.app.join("Contents/Info.plist");
    let other = fs::read_to_string(&plist)
        .unwrap()
        .replace("com.faberline.rusterm<", "com.example.other<");
    write(&plist, &other);
    assert!(matches!(world.update(), Err(Stop::Place(_))));
}

#[test]
fn a_folder_that_cannot_be_written_is_refused() {
    let world = World::new();
    let folder = world.home().join("Applications");
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
    let done = world.update();
    fs::set_permissions(&folder, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(done, Err(Stop::Place(_))), "{done:?}");
    assert_eq!(world.installed_version(), "0.9.1");
}

#[test]
fn no_network() {
    let world = World::new();
    write(&world.server().join("offline"), "");
    world.refuses(Options::default(), &mut Person::default(), Stop::Network);
}

#[test]
fn a_release_without_a_dmg() {
    let world = World::new();
    fs::remove_dir_all(world.server().join("download")).unwrap();
    world.refuses(
        Options::default(),
        &mut Person::default(),
        Stop::NotPublished("0.9.2".into()),
    );
}

#[test]
fn a_tag_that_is_no_version_is_not_used() {
    let world = World::new();
    write(
        &world.server().join("latest"),
        "{\"tag_name\":\"v1/../../x\"}",
    );
    world.refuses(Options::default(), &mut Person::default(), Stop::Network);
    assert!(!world.log().contains(".."));
}

#[test]
fn a_wrong_sum_is_not_mounted() {
    let world = World::new();
    let dmg = world
        .server()
        .join("download/v0.9.2/Rusterm-0.9.2-arm64.dmg");
    write(&dmg, "something else");
    world.refuses(Options::default(), &mut Person::default(), Stop::Checksum);
    assert!(!world.log().contains("hdiutil attach"));
}

#[test]
fn a_sum_of_another_name_is_refused() {
    let world = World::new();
    let file = world
        .server()
        .join("download/v0.9.2/Rusterm-0.9.2-arm64.dmg.sha256");
    let text = fs::read_to_string(&file)
        .unwrap()
        .replace("Rusterm-", "Other-");
    write(&file, &text);
    world.refuses(Options::default(), &mut Person::default(), Stop::Checksum);
}

#[test]
fn a_wrong_app_in_the_image_is_not_run() {
    type Spoil = fn(&World);
    fn plist(world: &World, from: &str, to: &str) {
        let file = world.image_app().join("Contents/Info.plist");
        let text = fs::read_to_string(&file).unwrap().replace(from, to);
        write(&file, &text);
    }
    let cases: [Spoil; 4] = [
        |w| plist(w, "com.faberline.rusterm<", "com.example.other<"),
        |w| plist(w, "<string>0.9.2</string>", "<string>0.9.0</string>"),
        |w| {
            let file = w.image_app().join("Contents/Resources/rush.sha");
            write(&file, &format!("{OLD_RUSH}\n"));
        },
        |w| {
            let rush = w.image_app().join("Contents/Helpers/rush");
            fs::remove_file(&rush).unwrap();
            std::os::unix::fs::symlink("/bin/sh", &rush).unwrap();
        },
    ];
    for spoil in cases {
        let world = World::new();
        spoil(&world);
        let done = world.update();
        assert!(matches!(done, Err(Stop::Image(_))), "{done:?}");
        assert!(!world.ran());
        assert_eq!(world.installed_version(), "0.9.1");
        assert!(world.log().contains("hdiutil detach"));
    }
}

#[test]
fn a_failed_signature_leaves_the_old_app() {
    for (file, stop) in [
        ("sign-fails", Stop::Sign),
        ("verify-fails", Stop::Sign),
        ("cdhash", Stop::Requirement),
    ] {
        let world = World::new();
        write(&world.server().join(file), "");
        world.refuses(Options::default(), &mut Person::default(), stop);
        assert!(!world.ran(), "{file}");
    }
}

#[test]
fn a_kill_leaves_the_old_app_or_the_new_one_and_the_next_run_ends_it() {
    let steps = [
        (Step::Downloaded, "0.9.1"),
        (Step::Copied, "0.9.1"),
        (Step::Signed, "0.9.1"),
        (Step::Prepared, "0.9.1"),
        (Step::Swapped, "0.9.2"),
        (Step::Kept, "0.9.2"),
    ];
    for (step, version) in steps {
        let world = World::new();
        let old = world.installed();
        let mut person = Person {
            killed_at: Some(step),
            ..Person::default()
        };
        let killed = catch_unwind(AssertUnwindSafe(|| {
            world.run(Options::default(), &mut person)
        }));
        assert!(killed.is_err(), "{step:?}");
        assert_eq!(world.installed_version(), version, "{step:?}");

        let done = world.update();
        assert_eq!(world.installed_version(), "0.9.2", "{step:?} {done:?}");
        let kept = world
            .data()
            .join("previous.noindex/0.9.1+abcdef1/Rusterm.app");
        assert_eq!(tree(&kept), old, "{step:?}");
        let rush = fs::read_to_string(world.home().join(".local/bin/rush.sha")).unwrap();
        assert_eq!(rush.trim(), NEW_RUSH, "{step:?}");
    }
}

#[test]
fn an_older_copy_goes_unless_a_program_runs_from_it() {
    for used in [false, true] {
        let world = World::new();
        let older = world
            .data()
            .join("previous.noindex/0.9.0+0000000/Rusterm.app");
        write(&older.join("Contents/MacOS/rusterm"), "older");
        let mut person = Person::default();
        if used {
            person.used = vec![older.join("Contents/MacOS/rusterm")];
        }
        updated(world.run(Options::default(), &mut person));
        assert_eq!(older.exists(), used);
    }
}

#[test]
fn what_is_left_to_do_for_a_rustermd_that_runs() {
    let leaf = format!("designated => identifier \"x\" and certificate leaf = H\"{IDENTITY}\"\n");
    let cases = [
        (Some(2), leaf.as_str(), Next::Restart),
        (Some(1), leaf.as_str(), Next::StopAll),
        (None, leaf.as_str(), Next::StopAll),
        (Some(2), "# designated => cdhash H\"11\"\n", Next::StopAll),
    ];
    for (protocol, requirement, next) in cases {
        let world = World::new();
        write(&world.server().join("running-requirement"), requirement);
        let running = Running {
            window: true,
            rustermd: Some(Rustermd {
                pid: 4242,
                protocol,
            }),
            agy_tabs: Some(vec!["review".into()]),
            agy_profile: Some("work".into()),
            rush_daemon: Some(OLD_RUSH.into()),
        };
        let mut person = Person {
            running,
            ..Person::default()
        };
        let report = updated(world.run(Options::default(), &mut person));
        assert_eq!(report.next, next, "{protocol:?} {requirement}");
        assert_eq!(report.agy_tabs, Some(vec!["review".into()]));
        assert!(report.old_rush_daemon);
        assert_eq!(report.agy_profile.as_deref(), Some("work"));
    }
}

#[test]
fn the_commands() {
    // No link: it is made. No rush: none is installed.
    let world = World::new();
    let bin = world.home().join(".local/bin");
    for name in ["rusterm", "rush", "rush.sha"] {
        fs::remove_file(bin.join(name)).unwrap();
    }
    let report = updated(world.update());
    assert_eq!((report.link, report.rush), (Linked::Made, Rushed::Absent));
    assert_eq!(
        fs::read_link(bin.join("rusterm")).unwrap(),
        world.setup.app.join("Contents/MacOS/rusterm")
    );
    assert!(!bin.join("rush").exists());

    // Something else under these names stays.
    let world = World::new();
    let bin = world.home().join(".local/bin");
    fs::remove_file(bin.join("rusterm")).unwrap();
    write(&bin.join("rusterm"), "my own");
    fs::remove_file(bin.join("rush.sha")).unwrap();
    let report = updated(world.update());
    assert_eq!(
        (report.link, report.rush),
        (Linked::Foreign, Rushed::Foreign)
    );
    assert_eq!(fs::read_to_string(bin.join("rusterm")).unwrap(), "my own");
    assert!(fs::read_to_string(bin.join("rush"))
        .unwrap()
        .contains("old-rush"));
}

#[test]
fn a_rush_that_cannot_be_replaced_brings_the_old_app_back() {
    let world = World::new();
    let previous = world.home().join(".local/bin/rush.previous");
    fs::create_dir_all(previous.join("in-the-way")).unwrap();
    let old = world.installed();
    assert!(matches!(world.update(), Err(Stop::Failed(_))));
    assert_eq!(world.installed(), old);
}

#[test]
fn one_update_at_a_time() {
    let world = World::new();
    let lock = world.data().join("update.lock");
    let held = fs::File::create(&lock).unwrap();
    held.try_lock().unwrap();
    world.refuses(Options::default(), &mut Person::default(), Stop::Busy);
}

fn kill(world: &World, step: Step) {
    let mut person = Person {
        killed_at: Some(step),
        ..Person::default()
    };
    let killed = catch_unwind(AssertUnwindSafe(|| {
        world.run(Options::default(), &mut person)
    }));
    assert!(killed.is_err(), "{step:?}");
}

const LEAF: &str =
    "designated => identifier \"x\" and certificate leaf = H\"Rusterm Local Signing\"\n";

/// A person whose `rustermd` of an older protocol runs.
fn with_rustermd(world: &World, protocol: u32) -> Person {
    write(&world.server().join("running-requirement"), LEAF);
    Person {
        running: Running {
            window: true,
            rustermd: Some(Rustermd {
                pid: 4242,
                protocol: Some(protocol),
            }),
            ..Running::default()
        },
        ..Person::default()
    }
}

#[test]
fn a_cut_update_ends_with_the_steps_and_the_report_of_a_whole_one() {
    for step in [Step::Swapped, Step::Kept, Step::RushRenamed, Step::Switched] {
        let world = World::new();
        let old = world.installed();
        kill(&world, step);
        let before = world.log().len();

        let mut person = with_rustermd(&world, 1);
        let report = updated(world.run(Options::default(), &mut person));
        assert_eq!(report.version, "0.9.2", "{step:?}");
        assert_eq!(report.next, Next::StopAll, "{step:?}");
        assert_eq!(report.rush, Rushed::Updated, "{step:?}");
        assert_eq!(tree(&report.kept), old, "{step:?}");
        let said = format!("lsregister -f {}", world.setup.app.display());
        assert!(world.log()[before..].contains(&said), "{step:?}");
        let bin = world.home().join(".local/bin");
        assert_eq!(
            fs::read_to_string(bin.join("rush.sha")).unwrap().trim(),
            NEW_RUSH,
            "{step:?}"
        );
        let previous = fs::read_to_string(bin.join("rush.previous")).unwrap();
        assert!(previous.contains("old-rush"), "{step:?} {previous}");
        assert_eq!(report.rush_previous, Some(bin.join("rush.previous")));
        assert!(matches!(world.update(), Ok(Done::Nothing { .. })));
    }
}

#[test]
fn nothing_new_leaves_a_rush_that_was_built_by_hand() {
    let world = World::new();
    updated(world.update());
    let bin = world.home().join(".local/bin");
    script(&bin.join("rush"), "echo my-own");
    write(&bin.join("rush.sha"), &format!("{OLD_RUSH}\n"));
    let before = tree(world.home());
    match world.update() {
        Ok(Done::Nothing {
            rush_differs,
            adhoc,
            ..
        }) => assert_eq!((rush_differs, adhoc), (true, false)),
        other => panic!("{other:?}"),
    }
    assert_eq!(tree(world.home()), before);
}

#[test]
fn a_signed_rush_is_not_replaced_by_one_without_an_identity() {
    let world = World::new();
    write(&world.server().join("identities"), "");
    let rush = world.home().join(".local/bin/rush");
    script(&rush, &format!("echo old-rush\n# signed:{IDENTITY}"));
    let report = updated(world.update());
    assert_eq!(report.rush, Rushed::KeptSigned);
    assert_eq!(report.rush_previous, None);
    assert!(fs::read_to_string(rush).unwrap().contains("old-rush"));
}

#[test]
fn a_command_that_cannot_be_made_does_not_stop_the_rest() {
    let world = World::new();
    let bin = world.home().join(".local/bin");
    for name in ["rusterm", "rush", "rush.sha"] {
        fs::remove_file(bin.join(name)).unwrap();
    }
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o555)).unwrap();
    let mut person = with_rustermd(&world, 1);
    let done = world.run(Options::default(), &mut person);
    fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
    let report = updated(done);
    assert!(
        matches!(report.link, Linked::Failed(_)),
        "{:?}",
        report.link
    );
    assert_eq!(report.next, Next::StopAll);
    assert!(world.log().contains("lsregister -f"));
}

#[test]
fn another_signature_than_the_old_app_has_needs_a_full_stop() {
    // The old app has the identity: the new one shares its permissions.
    let world = World::new();
    let mut person = with_rustermd(&world, 2);
    let report = updated(world.run(Options::default(), &mut person));
    assert_eq!((report.asks_again, report.next), (false, Next::Restart));

    // The old app is signed ad hoc, as one from the DMG is.
    let world = World::new();
    make_app(
        &world.setup.app,
        "0.9.1",
        OLD_RUSH,
        None,
        &world.server().join("ran-old"),
    );
    let mut person = with_rustermd(&world, 2);
    let report = updated(world.run(Options::default(), &mut person));
    assert_eq!((report.asks_again, report.next), (true, Next::StopAll));

    let world = World::new();
    make_app(
        &world.setup.app,
        "0.9.2",
        NEW_RUSH,
        None,
        &world.server().join("ran-old"),
    );
    match world.update() {
        Ok(Done::Nothing { adhoc, .. }) => assert!(adhoc),
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_rush_sha_that_cannot_be_written_brings_app_and_rush_back() {
    let world = World::new();
    let bin = world.home().join(".local/bin");
    let flag = |flag: &str| {
        let done = std::process::Command::new("/usr/bin/chflags")
            .arg(flag)
            .arg(bin.join("rush.sha"))
            .status()
            .unwrap();
        assert!(done.success());
    };
    let (app, commands) = (world.installed(), tree(&bin));
    flag("uchg");
    let done = world.update();
    flag("nouchg");
    assert!(matches!(done, Err(Stop::Failed(_))), "{done:?}");
    assert_eq!(world.installed(), app);
    assert_eq!(tree(&bin), commands);
}

#[test]
fn a_kept_copy_is_not_updated() {
    let mut world = World::new();
    let kept = world
        .data()
        .join("previous.noindex/0.9.1+abcdef1/Rusterm.app");
    make_app(
        &kept,
        "0.9.1",
        OLD_RUSH,
        None,
        &world.server().join("ran-old"),
    );
    world.setup.app = kept;
    assert!(matches!(world.update(), Err(Stop::Place(_))));
}

#[test]
fn without_a_readable_mark_no_app_is_deleted() {
    for garbage in [Some("garbage"), None] {
        let world = World::new();
        let old = world.installed();
        kill(&world, Step::Swapped);
        let mark = world.data().join("update.pending");
        match garbage {
            Some(text) => write(&mark, text),
            None => {
                let _ = fs::remove_file(&mark);
            }
        }
        let mut person = Person::default();
        let done = world.run(Options::default(), &mut person);
        assert!(matches!(done, Ok(Done::Nothing { .. })), "{done:?}");
        let kept = world
            .data()
            .join("previous.noindex/0.9.1+abcdef1/Rusterm.app");
        assert_eq!(tree(&kept), old, "{garbage:?}");
        assert_eq!(person.unsure, [kept]);
    }
}

fn chflags(flag: &str, file: &Path) {
    let done = std::process::Command::new("/usr/bin/chflags")
        .arg(flag)
        .arg(file)
        .status()
        .unwrap();
    assert!(done.success());
}

fn named(version: &str) -> Options {
    Options {
        version: Some(version.into()),
        ..Options::default()
    }
}

#[test]
fn every_run_finishes_a_cut_update_before_it_goes_on() {
    for step in [Step::Swapped, Step::Kept, Step::RushRenamed, Step::Switched] {
        // A later install that fails, and one that the person does not want.
        for fails in [true, false] {
            let world = World::new();
            kill(&world, step);
            if fails {
                write(&world.server().join("sign-fails"), "");
            }
            let mut person = Person {
                answers: fails,
                ..Person::default()
            };
            let done = world.run(named("0.9.2"), &mut person);
            match fails {
                true => assert!(matches!(done, Err(Stop::Sign)), "{step:?} {done:?}"),
                false => assert!(matches!(done, Ok(Done::Declined)), "{step:?} {done:?}"),
            }
            assert_eq!(person.resumed.len(), 1, "{step:?} {fails}");
            assert_eq!(person.resumed[0].rush, Rushed::Updated, "{step:?}");
            let rush = fs::read_to_string(world.home().join(".local/bin/rush.sha")).unwrap();
            assert_eq!(rush.trim(), NEW_RUSH, "{step:?}");
            assert!(!world.data().join("update.pending").exists(), "{step:?}");
        }
    }
}

#[test]
fn an_agent_without_yes_finishes_nothing() {
    let world = World::new();
    kill(&world, Step::Kept);
    let before = tree(world.home());
    let mut person = Person::default();
    person.caller.claudecode = true;
    let done = world.run(named("0.9.2"), &mut person);
    assert!(matches!(done, Err(Stop::Agent)), "{done:?}");
    assert_eq!(tree(world.home()), before);
}

#[test]
fn a_mark_is_not_trusted_for_another_build_in_the_same_folder() {
    for (version, commit) in [("0.9.3", NEW_RUSH), ("0.9.2", OLD_RUSH)] {
        let world = World::new();
        kill(&world, Step::Swapped);
        // As scripts/bundle-app.sh does: the folder stays, the files are new.
        let ran = world.server().join("ran-old");
        make_app(&world.setup.app, version, commit, Some(IDENTITY), &ran);
        let mut person = Person::default();
        let done = world.run(Options::default(), &mut person);
        assert!(
            matches!(done, Ok(Done::Nothing { .. })),
            "{version} {done:?}"
        );
        assert!(person.resumed.is_empty());
        assert!(!world.data().join("update.pending").exists(), "{version}");
    }
}

#[test]
fn a_finished_update_reports_the_rush_that_it_found() {
    let world = World::new();
    kill(&world, Step::Kept);
    fs::remove_file(world.home().join(".local/bin/rush")).unwrap();
    let report = updated(world.update());
    assert_eq!(report.rush, Rushed::Absent);
    assert_eq!(report.rush_previous, None);
}

#[test]
fn a_cleanup_that_fails_keeps_the_mark_and_the_report() {
    // After a failed install: the mark says what the staged app is.
    let world = World::new();
    write(&world.server().join("sign-fails"), "");
    let staging = world.data().join("update.noindex");
    let mut person = Person {
        stuck: Some((Step::Copied, staging.clone())),
        ..Person::default()
    };
    let done = world.run(Options::default(), &mut person);
    let marked = world.data().join("update.pending").exists();
    chflags("nouchg", &staging.join("stuck"));
    assert!(matches!(done, Err(Stop::Sign)), "{done:?}");
    assert!(marked);

    // After a good one: the report is there, with a warning.
    let world = World::new();
    let staging = world.data().join("update.noindex");
    let mut person = Person {
        stuck: Some((Step::Kept, staging.clone())),
        ..Person::default()
    };
    let done = world.run(Options::default(), &mut person);
    chflags("nouchg", &staging.join("stuck"));
    let report = updated(done);
    assert!(report.warning.is_some());
}

#[test]
fn an_update_that_another_run_made_meanwhile_is_not_made_again() {
    let world = World::new();
    let app = world.setup.app.clone();
    let ran = world.server().join("ran-old");
    let mut person = Person {
        on_ask: Some(Box::new(move || {
            make_app(&app, "0.9.2", NEW_RUSH, Some(IDENTITY), &ran);
        })),
        ..Person::default()
    };
    let done = world.run(Options::default(), &mut person);
    assert!(matches!(done, Ok(Done::Nothing { .. })), "{done:?}");
}

#[test]
fn a_rush_that_cannot_be_replaced_does_not_stop_the_finishing() {
    let world = World::new();
    kill(&world, Step::Kept);
    let sha = world.home().join(".local/bin/rush.sha");
    let before = world.log().len();
    chflags("uchg", &sha);
    let done = world.update();
    chflags("nouchg", &sha);
    let report = updated(done);
    assert_ne!(report.rush, Rushed::Updated);
    let warning = report.warning.expect("a warning");
    assert!(warning.contains(".local/bin/rush"), "{warning}");
    assert!(world.log()[before..].contains("lsregister -f"));
    assert!(matches!(world.update(), Ok(Done::Nothing { .. })));
}

#[test]
fn a_rebuild_of_the_same_version_is_not_the_cut_update() {
    let world = World::new();
    kill(&world, Step::Swapped);
    let plist = world.setup.app.join("Contents/Info.plist");
    let text = fs::read_to_string(&plist).unwrap();
    write(&plist, &text.replace("+abcdef1", "+fffffff"));
    let mut person = Person::default();
    let done = world.run(Options::default(), &mut person);
    assert!(matches!(done, Ok(Done::Nothing { .. })), "{done:?}");
    assert!(!world.data().join("update.pending").exists());
}
