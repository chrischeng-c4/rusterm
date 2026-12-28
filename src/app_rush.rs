//! The rush that is part of the app (docs/bundled-rush.md).
//!
//! The app holds one rush at `Contents/Helpers/rush`. Tabs do not run that
//! file: they run a copy in the state folder, one folder for each commit and
//! content, so that an update of the app, a drag of the app to another place
//! or an eject of the disk image never changes or removes the program of a
//! running tab or daemon.

use sha2::{Digest, Sha256};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{symlink, DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use crate::build_info::Late;

/// Asks a program for the commit it was built from.
type Revision<'a> = dyn Fn(&Path) -> Result<Option<String>, Late> + 'a;

/// The program of the rush in the app, below `Contents`.
const HELPER: &str = "Contents/Helpers/rush";
/// The commit of that program, written by `scripts/bundle-app.sh`.
const HELPER_COMMIT: &str = "Contents/Resources/rush.sha";
/// The length of a full commit id.
const COMMIT_DIGITS: usize = 40;
/// What the folder name of a copy is made of: the commit, and this many hex
/// digits of the hash of the program.
const HASH_DIGITS: usize = 12;

pub(crate) fn in_bundle(exe: &Path) -> Option<PathBuf> {
    let bundle = crate::restart_window::bundle_of(exe)?;
    let rush = bundle.join(HELPER);
    let meta = fs::metadata(&rush).ok()?;
    (meta.is_file() && meta.permissions().mode() & 0o111 != 0).then_some(rush)
}

fn hash_of(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut digest = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        digest.update(&buffer[..n]);
    }
    Ok(hex(&digest.finalize()))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn refuse(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, message)
}

/// Makes sure `path` is a folder of this user that no link stands for and that
/// nobody else can write to. Makes it (mode 0700) when it is not there.
fn own_folder(path: &Path) -> io::Result<()> {
    if fs::symlink_metadata(path).is_err() {
        // Another first use can be faster. Its folder is checked like any other.
        match DirBuilder::new().mode(0o700).create(path) {
            Err(error) if error.kind() != io::ErrorKind::AlreadyExists => return Err(error),
            _ => {}
        }
    }
    let meta = fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(refuse(format!("{} is a link", path.display())));
    }
    // SAFETY: geteuid has no preconditions.
    if !meta.is_dir() || meta.uid() != unsafe { libc::geteuid() } {
        return Err(refuse(format!(
            "{} is not a folder of this user",
            path.display()
        )));
    }
    if meta.permissions().mode() & 0o022 != 0 {
        return Err(refuse(format!("others can write {}", path.display())));
    }
    Ok(())
}

fn temporary(folder: &Path, name: &str) -> PathBuf {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    folder.join(format!(".{name}.tmp.{}.{seq}", std::process::id()))
}

/// Writes `bytes` to `path` through a temporary name and a rename.
fn write_atomically(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("file");
    let tmp = temporary(path.parent().unwrap_or(Path::new(".")), name);
    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(mode)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// Points the link `link` at `target`, in one step.
fn point_at(link: &Path, target: &Path) -> io::Result<()> {
    let name = link.file_name().and_then(|n| n.to_str()).unwrap_or("link");
    let tmp = temporary(link.parent().unwrap_or(Path::new(".")), name);
    symlink(target, &tmp)?;
    fs::rename(&tmp, link).inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

/// A regular file that no link stands for.
fn is_plain_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file())
}

/// Makes the copy of the program `bytes` of `commit` below `bin`, or checks the
/// one that is there, and returns its path. `legacy` is the folder where the
/// install script puts its rush, and `revision` reads the commit of a program.
pub(crate) fn install_bytes(
    bytes: &[u8],
    bin: &Path,
    commit: &str,
    legacy: Option<&Path>,
    revision: &Revision<'_>,
) -> io::Result<PathBuf> {
    if commit.len() != COMMIT_DIGITS
        || !commit
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "the rush commit is not a full lower-case commit id",
        ));
    }
    let hash = hex(&Sha256::digest(bytes));
    // On a new Mac the state folder is not there yet. What is made here is private to this user.
    if let Some(parent) = bin.parent().filter(|_| fs::symlink_metadata(bin).is_err()) {
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
    }
    own_folder(bin)?;
    let folder = bin.join(format!("{commit}-{}", &hash[..HASH_DIGITS]));
    let copy = folder.join("rush");
    own_folder(&folder)?;
    if fs::symlink_metadata(&copy).is_ok() {
        // Never replaced: a tab can run it.
        if !is_plain_file(&copy) {
            return Err(refuse(format!(
                "{} is a link or not a file",
                copy.display()
            )));
        }
    } else {
        write_atomically(&copy, bytes, 0o755)?;
    }
    // Checked before a tab uses it, every time.
    if hash_of(&copy)? != hash {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{} does not match the rush of the app", copy.display()),
        ));
    }
    if !is_plain_file(&folder.join("rush.sha")) {
        write_atomically(
            &folder.join("rush.sha"),
            format!("{commit}\n").as_bytes(),
            0o644,
        )?;
    }
    let current = bin.join("current");
    let former = fs::read_link(&current)
        .ok()
        .map(|name| bin.join(name))
        .filter(|former| former != &folder);
    let previous = folder.join("rush.previous");
    keep_previous(&previous, former.as_deref(), commit, legacy, revision);
    let _ = point_at(&current, Path::new(folder.file_name().unwrap_or_default()));
    Ok(copy)
}

/// Sets `rush.previous` of the copy of `commit`: the version that the running
/// daemon most likely has, which the supervisor compares by commit. `former` is
/// the copy that was current before this one.
fn keep_previous(
    previous: &Path,
    former: Option<&Path>,
    commit: &str,
    legacy: Option<&Path>,
    revision: &Revision<'_>,
) {
    if let Some(former) = former.filter(|former| is_plain_file(&former.join("rush"))) {
        let name = former.file_name().and_then(|name| name.to_str());
        if name.and_then(|name| name.get(..COMMIT_DIGITS)) != Some(commit) {
            let _ = point_at(previous, &former.join("rush"));
            return;
        }
        // The same version with another signature: what came before it still counts.
        // The file itself, not a link to it: that file can be `previous`, and a link
        // to itself would lose it.
        if let Ok(before) = former.join("rush.previous").canonicalize() {
            if previous.canonicalize().ok().as_ref() != Some(&before) {
                let _ = point_at(previous, &before);
            }
            return;
        }
    }
    if previous.is_file() {
        return;
    }
    let Some(legacy) = legacy else { return };
    for name in ["rush", "rush.previous"] {
        let candidate = legacy.join(name);
        if !candidate.is_file() {
            continue;
        }
        // It can be the version that the daemon has. What is written here stays,
        // so the next start asks again.
        let Ok(found) = revision(&candidate) else {
            return;
        };
        if found.is_none_or(|found| found == commit) {
            continue;
        }
        if let Ok(bytes) = fs::read(&candidate) {
            let _ = write_atomically(previous, &bytes, 0o755);
            return;
        }
    }
}

/// The rush that this process uses for its tabs. It is taken from the app once
/// and then stays the same, also when the app is replaced or moved.
struct Resolver(Mutex<Option<Kept>>);

struct Kept {
    copy: PathBuf,
    hash: String,
}

impl Resolver {
    const fn new() -> Self {
        Self(Mutex::new(None))
    }

    /// The copy for a new tab of the program `exe`, which was built for the rush
    /// of `commit`. `None` when `exe` is not in an app with a rush. A failure is
    /// not kept, so the next call looks again.
    fn current(
        &self,
        exe: &Path,
        bin: &Path,
        commit: &str,
        legacy: Option<&Path>,
    ) -> io::Result<Option<PathBuf>> {
        let mut kept = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(kept) = kept.as_ref() {
            if is_plain_file(&kept.copy) && hash_of(&kept.copy).is_ok_and(|hash| hash == kept.hash)
            {
                return Ok(Some(kept.copy.clone()));
            }
        }
        let Some(source) = in_bundle(exe) else {
            return Ok(None);
        };
        let bundle = crate::restart_window::bundle_of(exe).unwrap_or_default();
        // Looked at before and after: an install can replace the program meanwhile.
        check_commit(&bundle, commit)?;
        let bytes = fs::read(&source)?;
        check_commit(&bundle, commit)?;
        let revision = &crate::build_info::ask_revision;
        let copy = install_bytes(&bytes, bin, commit, legacy, revision)?;
        *kept = Some(Kept {
            copy: copy.clone(),
            hash: hex(&Sha256::digest(&bytes)),
        });
        Ok(Some(copy))
    }
}

/// Fails when the app `bundle` does not say that its rush is of `commit`.
fn check_commit(bundle: &Path, commit: &str) -> io::Result<()> {
    let said = fs::read_to_string(bundle.join(HELPER_COMMIT)).unwrap_or_default();
    if said.trim() == commit {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidData,
        format!(
            "the rush in {} is not of the commit {commit}",
            bundle.display()
        ),
    ))
}

/// The copy of the rush of the app `exe` for the folders `dirs`.
fn of_app(
    resolver: &Resolver,
    exe: &Path,
    dirs: &crate::rush_bridge::RushDirs,
    commit: &str,
    legacy: Option<&Path>,
) -> io::Result<Option<PathBuf>> {
    let bin = dirs.root.join("bin");
    if let Some(former) = dirs.former.as_ref().filter(|_| in_bundle(exe).is_some()) {
        carry_over(&former.join("bin"), &bin);
    }
    resolver.current(exe, &bin, commit, legacy)
}

/// Lets the first copy in `bin` know the current one in `former`, where the
/// copies were up to 0.9.2: the daemon can still run it, and the handover to the
/// new version compares with it (#456). The copies in `former` stay.
pub(crate) fn carry_over(former: &Path, bin: &Path) {
    let current = bin.join("current");
    if fs::symlink_metadata(&current).is_ok() {
        return;
    }
    let Ok(name) = fs::read_link(former.join("current")) else {
        return;
    };
    let made = DirBuilder::new().recursive(true).mode(0o700).create(bin);
    if made.and_then(|()| own_folder(bin)).is_ok() {
        // The next copy replaces the link with a name in `bin`.
        let _ = point_at(&current, &former.join(name));
    }
}

/// The rush for a new tab, from the app this program runs in. `None` outside
/// an app, or when the copy cannot be made (the reason goes to stderr).
pub(crate) fn current() -> Option<PathBuf> {
    static THIS: Resolver = Resolver::new();
    let exe = std::env::current_exe().ok()?;
    let exe = exe.canonicalize().unwrap_or(exe);
    let commit = option_env!(crate::names::var!("RUSH_SHA"))?;
    let dirs = crate::rush_bridge::default_dirs()?;
    let legacy = std::env::var_os("HOME").map(|home| Path::new(&home).join(".local/bin"));
    match of_app(&THIS, &exe, &dirs, commit, legacy.as_deref()) {
        Ok(copy) => copy,
        Err(error) => {
            eprintln!(
                "{}: cannot use the rush of the app: {error}",
                crate::names::CLI
            );
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    const COMMIT: &str = "5890618e1fb2d7e28111c982e9f234eac0a18b2f";
    const OTHER: &str = "0123456789abcdef0123456789abcdef01234567";
    const THIRD: &str = "89abcdef0123456789abcdef0123456789abcdef";

    /// A stand-in rush that [`says`] can read the commit of. `note` makes its
    /// bytes differ, as another signature does.
    fn program(commit: &str, note: &str) -> Vec<u8> {
        format!("rush {commit} {note}").into_bytes()
    }

    fn says(path: &Path) -> Option<String> {
        let text = fs::read_to_string(path).ok()?;
        let mut words = text.split(' ');
        (words.next() == Some("rush")).then(|| words.next().map(str::to_owned))?
    }

    fn install_copy(
        source: &Path,
        bin: &Path,
        commit: &str,
        legacy: Option<&Path>,
    ) -> io::Result<PathBuf> {
        install_bytes(&fs::read(source)?, bin, commit, legacy, &|path| {
            Ok(says(path))
        })
    }

    /// A folder of its own for one test, removed at the end.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("rusterm-app-rush-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn file(&self, relative: &str, bytes: &[u8]) -> PathBuf {
            let path = self.0.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, bytes).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
            path
        }

        /// The folder of the copies, private to this user.
        fn bin(&self) -> PathBuf {
            let bin = self.0.join("state/rush/bin");
            fs::create_dir_all(&bin).unwrap();
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
            bin
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn the_rush_of_a_bundle_is_found_also_with_a_space_in_the_name() {
        let scratch = Scratch::new("bundle");
        for app in ["Rusterm.app", "Rusterm Preview.app"] {
            let rush = scratch.file(&format!("{app}/Contents/Helpers/rush"), b"rush");
            let exe = scratch.file(&format!("{app}/Contents/MacOS/rusterm"), b"app");
            assert_eq!(in_bundle(&exe), Some(rush));
        }
    }

    #[test]
    fn no_rush_without_a_bundle_or_without_the_file() {
        let scratch = Scratch::new("none");
        let loose = scratch.file("target/release/rusterm", b"app");
        assert_eq!(in_bundle(&loose), None);
        let bare = scratch.file("Rusterm.app/Contents/MacOS/rusterm", b"app");
        assert_eq!(in_bundle(&bare), None);
        // A folder, or a file that cannot run, is no rush.
        fs::create_dir_all(scratch.0.join("Rusterm.app/Contents/Helpers/rush")).unwrap();
        assert_eq!(in_bundle(&bare), None);
    }

    #[test]
    fn the_copy_is_the_same_program_in_a_folder_of_its_own() {
        let scratch = Scratch::new("copy");
        let source = scratch.file("app/rush", b"the program");
        let bin = scratch.bin();
        let copy = install_copy(&source, &bin, COMMIT, None).unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"the program");
        assert_eq!(copy.file_name().unwrap(), "rush");
        let folder = copy.parent().unwrap();
        assert_eq!(folder.parent().unwrap(), bin);
        assert!(folder
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with(&format!("{COMMIT}-")));
        assert_eq!(
            fs::metadata(&copy).unwrap().permissions().mode() & 0o777,
            0o755
        );
        assert_eq!(
            fs::read_to_string(folder.join("rush.sha")).unwrap().trim(),
            COMMIT
        );
        // No temporary name is left behind.
        let names: Vec<_> = fs::read_dir(folder)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(names.iter().all(|n| !n.contains("tmp")), "{names:?}");
    }

    #[test]
    fn a_copy_that_is_there_is_used_and_not_written_again() {
        let scratch = Scratch::new("again");
        let source = scratch.file("app/rush", b"the program");
        let bin = scratch.bin();
        let first = install_copy(&source, &bin, COMMIT, None).unwrap();
        let inode = fs::metadata(&first).unwrap().ino();
        let second = install_copy(&source, &bin, COMMIT, None).unwrap();
        assert_eq!(first, second);
        assert_eq!(fs::metadata(&second).unwrap().ino(), inode);
    }

    #[test]
    fn another_program_of_the_same_commit_gets_a_folder_and_the_first_stays() {
        let scratch = Scratch::new("signed");
        let bin = scratch.bin();
        let first = install_copy(&scratch.file("a/rush", b"unsigned"), &bin, COMMIT, None).unwrap();
        let second = install_copy(&scratch.file("b/rush", b"signed"), &bin, COMMIT, None).unwrap();
        assert_ne!(first, second);
        assert_eq!(fs::read(&first).unwrap(), b"unsigned");
        assert_eq!(fs::read(&second).unwrap(), b"signed");
    }

    /// A rush that is only slow must not lose its place for good to an older
    /// one: `rush.previous` is written once.
    #[test]
    fn an_installed_rush_that_is_late_is_asked_again_at_the_next_start() {
        let scratch = Scratch::new("late-legacy");
        let bin = scratch.bin();
        let installed = scratch.file("local/rush", &program(OTHER, "installed"));
        scratch.file("local/rush.previous", &program(THIRD, "older"));
        let start = |late: &[&str]| {
            let answer = |path: &Path| match path.file_name().and_then(|name| name.to_str()) {
                Some(name) if late.contains(&name) => Err(Late),
                _ => Ok(says(path)),
            };
            let new = program(COMMIT, "new");
            install_bytes(&new, &bin, COMMIT, installed.parent(), &answer).unwrap()
        };
        let previous = start(&["rush"]).with_extension("previous");
        assert!(!previous.exists(), "the older one took its place");
        start(&["rush", "rush.previous"]);
        assert!(!previous.exists());
        start(&[]);
        assert_eq!(fs::read(&previous).unwrap(), program(OTHER, "installed"));
        // What is there stays, whoever is late.
        start(&["rush", "rush.previous"]);
        assert_eq!(fs::read(&previous).unwrap(), program(OTHER, "installed"));
    }

    #[test]
    fn a_damaged_copy_is_refused_and_not_replaced() {
        let scratch = Scratch::new("damaged");
        let source = scratch.file("app/rush", b"the program");
        let bin = scratch.bin();
        let copy = install_copy(&source, &bin, COMMIT, None).unwrap();
        fs::write(&copy, b"cut short").unwrap();
        let error = install_copy(&source, &bin, COMMIT, None).unwrap_err();
        assert!(error.to_string().contains("does not match"), "{error}");
        assert_eq!(fs::read(&copy).unwrap(), b"cut short");
    }

    #[test]
    fn a_link_in_place_of_the_copy_is_refused() {
        let scratch = Scratch::new("link");
        let source = scratch.file("app/rush", b"the program");
        let bin = scratch.bin();
        let copy = install_copy(&source, &bin, COMMIT, None).unwrap();
        let target = scratch.file("elsewhere/rush", b"the program");
        fs::remove_file(&copy).unwrap();
        symlink(&target, &copy).unwrap();
        let error = install_copy(&source, &bin, COMMIT, None).unwrap_err();
        assert!(error.to_string().contains("link"), "{error}");
    }

    #[test]
    fn a_link_in_place_of_a_folder_is_refused() {
        let scratch = Scratch::new("folderlink");
        let source = scratch.file("app/rush", b"the program");
        let real = scratch.0.join("real-bin");
        fs::create_dir_all(&real).unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).unwrap();
        let bin = scratch.0.join("state-bin");
        symlink(&real, &bin).unwrap();
        let error = install_copy(&source, &bin, COMMIT, None).unwrap_err();
        assert!(error.to_string().contains("link"), "{error}");
        assert_eq!(fs::read_dir(&real).unwrap().count(), 0);
    }

    #[test]
    fn a_folder_that_others_can_write_is_refused() {
        let scratch = Scratch::new("open");
        let source = scratch.file("app/rush", b"the program");
        let bin = scratch.bin();
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o775)).unwrap();
        let error = install_copy(&source, &bin, COMMIT, None).unwrap_err();
        assert!(error.to_string().contains("others can write"), "{error}");
        assert_eq!(fs::read_dir(&bin).unwrap().count(), 0);
        // The folder of one commit too.
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o700)).unwrap();
        let copy = install_copy(&source, &bin, COMMIT, None).unwrap();
        let folder = copy.parent().unwrap();
        fs::set_permissions(folder, fs::Permissions::from_mode(0o757)).unwrap();
        let error = install_copy(&source, &bin, COMMIT, None).unwrap_err();
        assert!(error.to_string().contains("others can write"), "{error}");
    }

    #[test]
    fn the_folders_above_the_copies_are_made_on_a_new_mac() {
        let scratch = Scratch::new("fresh");
        let source = scratch.file("app/rush", b"the program");
        // Nothing of the state folder is there yet, as on the first start of an app from a disk image.
        let bin = scratch
            .0
            .join("Library/Application Support/rusterm/rush/bin");
        let copy = install_copy(&source, &bin, COMMIT, None).unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"the program");
        assert_eq!(
            fs::metadata(&bin).unwrap().permissions().mode() & 0o777,
            0o700
        );
    }

    #[test]
    fn a_commit_that_is_not_a_full_id_is_refused() {
        let scratch = Scratch::new("commit");
        let source = scratch.file("app/rush", b"the program");
        let bin = scratch.bin();
        for commit in [
            "",
            "abc",
            "../../x",
            &COMMIT.to_uppercase(),
            &format!("{COMMIT}0"),
        ] {
            assert!(
                install_copy(&source, &bin, commit, None).is_err(),
                "{commit}"
            );
        }
        assert_eq!(fs::read_dir(&bin).unwrap().count(), 0);
    }

    #[test]
    fn a_missing_source_is_an_error_and_makes_nothing() {
        let scratch = Scratch::new("missing");
        let bin = scratch.bin();
        assert!(install_copy(&scratch.0.join("no/rush"), &bin, COMMIT, None).is_err());
        assert_eq!(fs::read_dir(&bin).unwrap().count(), 0);
    }

    #[test]
    fn the_previous_copy_is_kept_for_the_handover_and_the_current_one_moves() {
        let scratch = Scratch::new("previous");
        let bin = scratch.bin();
        let old = install_copy(&scratch.file("a/rush", b"old"), &bin, OTHER, None).unwrap();
        let new = install_copy(&scratch.file("b/rush", b"new"), &bin, COMMIT, None).unwrap();
        let previous = new.with_extension("previous");
        assert_eq!(fs::read(&previous).unwrap(), b"old");
        assert_eq!(
            fs::canonicalize(&previous).unwrap(),
            fs::canonicalize(&old).unwrap()
        );
        assert_eq!(
            fs::canonicalize(bin.join("current")).unwrap(),
            fs::canonicalize(new.parent().unwrap()).unwrap()
        );
        // The same copy again does not make it its own previous.
        install_copy(&scratch.file("b/rush", b"new"), &bin, COMMIT, None).unwrap();
        assert_eq!(fs::read(&previous).unwrap(), b"old");
    }

    #[test]
    fn the_first_copy_takes_the_old_install_of_another_commit_as_previous() {
        let scratch = Scratch::new("legacy");
        let local = scratch.0.join("local-bin");
        // The same commit, signed again: its bytes differ, but it is no other version.
        scratch.file("local-bin/rush", &program(COMMIT, "signed before"));
        scratch.file("local-bin/rush.previous", &program(OTHER, ""));
        let source = scratch.file("a/rush", &program(COMMIT, "signed now"));
        let new = install_copy(&source, &scratch.bin(), COMMIT, Some(&local)).unwrap();
        let previous = new.with_extension("previous");
        assert_eq!(fs::read(&previous).unwrap(), program(OTHER, ""));
        // The installed one is taken when it is another commit.
        scratch.file("local-bin/rush", &program(THIRD, ""));
        let bin = scratch.0.join("state2-bin");
        let new = install_copy(&source, &bin, COMMIT, Some(&local)).unwrap();
        let previous = new.with_extension("previous");
        assert_eq!(fs::read(&previous).unwrap(), program(THIRD, ""));
    }

    #[test]
    fn a_program_that_does_not_name_its_commit_is_no_previous() {
        let scratch = Scratch::new("unknown");
        let local = scratch.0.join("local-bin");
        scratch.file("local-bin/rush", b"says nothing");
        let source = scratch.file("a/rush", &program(COMMIT, ""));
        let new = install_copy(&source, &scratch.bin(), COMMIT, Some(&local)).unwrap();
        assert!(fs::symlink_metadata(new.with_extension("previous")).is_err());
    }

    #[test]
    fn the_same_commit_signed_again_keeps_the_previous_of_the_first() {
        let scratch = Scratch::new("resigned");
        let bin = scratch.bin();
        install_copy(&scratch.file("a/rush", b"old"), &bin, OTHER, None).unwrap();
        install_copy(&scratch.file("b/rush", b"new"), &bin, COMMIT, None).unwrap();
        let again = install_copy(&scratch.file("c/rush", b"signed"), &bin, COMMIT, None).unwrap();
        assert_eq!(
            fs::read(again.with_extension("previous")).unwrap(),
            b"old",
            "the daemon still runs the old commit"
        );
    }

    #[test]
    fn going_back_to_the_first_signature_keeps_the_saved_old_install() {
        let scratch = Scratch::new("signature-back");
        let bin = scratch.bin();
        let local = scratch.0.join("local-bin");
        scratch.file("local-bin/rush", &program(OTHER, ""));
        let one = scratch.file("a/rush", &program(COMMIT, "signed once"));
        let two = scratch.file("b/rush", &program(COMMIT, "signed twice"));
        // The first copy saves the program itself, and the second links to that file.
        for source in [&one, &two, &one, &two] {
            let copy = install_copy(source, &bin, COMMIT, Some(&local)).unwrap();
            assert_eq!(
                fs::read(copy.with_extension("previous")).unwrap(),
                program(OTHER, "")
            );
            // From here on only the saved one is left.
            let _ = fs::remove_file(local.join("rush"));
        }
    }

    #[test]
    fn going_back_to_a_version_makes_the_one_in_between_its_previous() {
        let scratch = Scratch::new("back");
        let bin = scratch.bin();
        let (a, b) = (scratch.file("a/rush", b"a"), scratch.file("b/rush", b"b"));
        install_copy(&scratch.file("c/rush", b"c"), &bin, THIRD, None).unwrap();
        let first = install_copy(&a, &bin, COMMIT, None).unwrap();
        assert_eq!(fs::read(first.with_extension("previous")).unwrap(), b"c");
        install_copy(&b, &bin, OTHER, None).unwrap();
        let back = install_copy(&a, &bin, COMMIT, None).unwrap();
        assert_eq!(first, back);
        assert_eq!(fs::read(back.with_extension("previous")).unwrap(), b"b");
    }

    #[test]
    fn a_first_copy_that_was_cut_short_gets_its_previous_later() {
        let scratch = Scratch::new("cut");
        let bin = scratch.bin();
        let source = scratch.file("a/rush", &program(COMMIT, ""));
        let new = install_copy(&source, &bin, COMMIT, None).unwrap();
        assert!(!new.with_extension("previous").exists());
        // As it is when the program ended after the copy and before the rest.
        fs::remove_file(bin.join("current")).unwrap();
        scratch.file("local-bin/rush", &program(OTHER, ""));
        let local = scratch.0.join("local-bin");
        install_copy(&source, &bin, COMMIT, Some(&local)).unwrap();
        let previous = new.with_extension("previous");
        assert_eq!(fs::read(&previous).unwrap(), program(OTHER, ""));
    }

    #[test]
    fn two_first_uses_at_once_both_get_the_copy() {
        let scratch = Scratch::new("race");
        for round in 0..50 {
            let bin = scratch.0.join(format!("state-{round}/rush/bin"));
            let source = scratch.file("app/rush", b"the program");
            let gate = std::sync::Barrier::new(4);
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        gate.wait();
                        let copy = install_copy(&source, &bin, COMMIT, None).unwrap();
                        assert_eq!(fs::read(copy).unwrap(), b"the program");
                    });
                }
            });
        }
    }

    /// Puts a stand-in app named `name` there, or changes the one that is there,
    /// and returns its program.
    fn app(scratch: &Scratch, name: &str, commit: Option<&str>, rush: &[u8]) -> PathBuf {
        scratch.file(&format!("{name}/Contents/Helpers/rush"), rush);
        let sha = scratch.file(&format!("{name}/Contents/Resources/rush.sha"), b"");
        match commit {
            Some(commit) => fs::write(sha, format!("{commit}\n")).unwrap(),
            None => fs::remove_file(sha).unwrap(),
        }
        scratch.file(&format!("{name}/Contents/MacOS/rusterm"), b"app")
    }

    #[test]
    fn the_first_copy_of_an_updated_app_knows_the_one_of_the_former_folder() {
        let scratch = Scratch::new("first-new");
        let dirs = crate::rush_bridge::RushDirs::for_home(&scratch.0);
        let former = dirs.former.as_ref().unwrap().join("bin");
        let source = scratch.file("old/rush", &program(COMMIT, "old"));
        let old = install_copy(&source, &former, COMMIT, None).unwrap();
        let exe = app(&scratch, "Rusterm.app", Some(OTHER), &program(OTHER, "new"));

        let copy = of_app(&Resolver::new(), &exe, &dirs, OTHER, None)
            .unwrap()
            .unwrap();

        assert!(copy.starts_with(dirs.root.join("bin")));
        assert_eq!(
            copy.with_extension("previous").canonicalize().unwrap(),
            old.canonicalize().unwrap()
        );
    }

    fn folders(bin: &Path) -> usize {
        fs::read_dir(bin).map_or(0, |all| {
            all.filter(|e| e.as_ref().unwrap().file_type().unwrap().is_dir())
                .count()
        })
    }

    #[test]
    fn a_running_window_keeps_its_rush_when_the_app_is_replaced_or_moved() {
        for name in ["Rusterm.app", "Rusterm Preview.app"] {
            let scratch = Scratch::new("swap");
            let bin = scratch.bin();
            let exe = app(&scratch, name, Some(COMMIT), b"mine");
            let window = Resolver::new();
            let mine = window.current(&exe, &bin, COMMIT, None).unwrap().unwrap();
            assert_eq!(fs::read(&mine).unwrap(), b"mine");

            app(&scratch, name, Some(OTHER), b"the next one");
            let again = window.current(&exe, &bin, COMMIT, None).unwrap();
            assert_eq!(again.as_ref(), Some(&mine));
            assert_eq!(folders(&bin), 1, "the next rush under the old commit");

            fs::rename(scratch.0.join(name), scratch.0.join("Moved.app")).unwrap();
            let again = window.current(&exe, &bin, COMMIT, None).unwrap();
            assert_eq!(again, Some(mine));
        }
    }

    #[test]
    fn a_rush_that_the_app_names_with_another_commit_or_none_is_refused() {
        let scratch = Scratch::new("other");
        let bin = scratch.bin();
        let window = Resolver::new();
        for commit in [Some(OTHER), None] {
            let exe = app(&scratch, "Rusterm.app", commit, b"rush");
            let error = window.current(&exe, &bin, COMMIT, None).unwrap_err();
            assert!(error.to_string().contains("commit"), "{error}");
            assert_eq!(folders(&bin), 0);
        }
        // A failure is not kept: the next tab looks again.
        let exe = app(&scratch, "Rusterm.app", Some(COMMIT), b"rush");
        assert!(window.current(&exe, &bin, COMMIT, None).unwrap().is_some());
    }

    #[test]
    fn a_kept_copy_is_checked_again_for_each_tab() {
        let scratch = Scratch::new("kept");
        let bin = scratch.bin();
        let exe = app(&scratch, "Rusterm.app", Some(COMMIT), b"rush");
        let window = Resolver::new();
        let copy = window.current(&exe, &bin, COMMIT, None).unwrap().unwrap();
        fs::write(&copy, b"changed").unwrap();
        assert!(window.current(&exe, &bin, COMMIT, None).is_err());
        // Removed: it is made again from the app.
        fs::remove_dir_all(copy.parent().unwrap()).unwrap();
        let again = window.current(&exe, &bin, COMMIT, None).unwrap().unwrap();
        assert_eq!(fs::read(again).unwrap(), b"rush");
    }

    #[test]
    fn outside_an_app_there_is_no_rush_and_no_error() {
        let scratch = Scratch::new("outside");
        let exe = scratch.file("target/release/rusterm", b"app");
        let found = Resolver::new().current(&exe, &scratch.bin(), COMMIT, None);
        assert_eq!(found.unwrap(), None);
    }

    #[test]
    fn without_an_old_install_there_is_no_previous() {
        let scratch = Scratch::new("noprevious");
        let bin = scratch.bin();
        let new = install_copy(
            &scratch.file("a/rush", b"new"),
            &bin,
            COMMIT,
            Some(&scratch.0.join("none")),
        )
        .unwrap();
        assert!(!new.with_extension("previous").exists());
    }
}
