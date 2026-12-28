//! Which shell a new session runs. The default is rush.

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use crate::rush_bridge::RushDirs;

/// Names the shell to run, as a path or as a name on `PATH`.
pub const SHELL_VARIABLE: &str = crate::names::var!("SHELL");
const DEFAULT_SHELL: &str = "rush";
/// Where rush is installed, under the home folder.
const INSTALLED: &str = ".local/bin/rush";

/// The shell to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shell {
    pub program: PathBuf,
    /// rush was not found, and this is the user's `$SHELL`.
    pub fallback: bool,
}

/// No shell to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellError {
    /// `RUSTERM_SHELL` does not name an executable file. Nothing else is
    /// tried then.
    NotExecutable(OsString),
    /// There is no rush, and `$SHELL` is not an executable file.
    NotFound,
}

impl fmt::Display for ShellError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShellError::NotExecutable(value) => write!(
                f,
                "{SHELL_VARIABLE} is {}, which is not an executable file",
                Path::new(value).display()
            ),
            ShellError::NotFound => write!(
                f,
                "no {DEFAULT_SHELL} in the app, in ~/{INSTALLED} or on PATH, and $SHELL is not \
                 an executable file; set {SHELL_VARIABLE} to the path of the shell"
            ),
        }
    }
}

impl std::error::Error for ShellError {}

/// The shell for a new session, from rusterm's own environment. The order is
/// in [`resolve_shell_in_app`].
pub fn default_shell() -> Result<Shell, ShellError> {
    shell_from(|name| std::env::var_os(name), crate::app_rush::current)
}

/// The same with the environment `value` and the rush of the app `app`, which is
/// only asked when `RUSTERM_SHELL` names nothing.
fn shell_from(
    value: impl Fn(&str) -> Option<OsString>,
    app: impl FnOnce() -> Option<PathBuf>,
) -> Result<Shell, ShellError> {
    let chosen = value(SHELL_VARIABLE).filter(|chosen| !chosen.is_empty());
    let app = if chosen.is_none() { app() } else { None };
    resolve_shell_in_app(
        chosen.as_deref(),
        app.as_deref(),
        value("HOME").as_deref(),
        value("PATH").as_deref(),
        value("SHELL").as_deref(),
    )
}

/// The same with the values of `RUSTERM_SHELL`, `HOME`, `PATH` and `SHELL`
/// given. The order is: `RUSTERM_SHELL`, `~/.local/bin/rush`, `rush` on
/// `PATH`, `SHELL`.
pub fn resolve_shell(
    chosen: Option<&OsStr>,
    home: Option<&OsStr>,
    path: Option<&OsStr>,
    login: Option<&OsStr>,
) -> Result<Shell, ShellError> {
    resolve_shell_in_app(chosen, None, home, path, login)
}

/// The same with the rush of the app (`app`, when this program runs from an
/// app that has one) between `RUSTERM_SHELL` and `~/.local/bin/rush`.
pub fn resolve_shell_in_app(
    chosen: Option<&OsStr>,
    app: Option<&Path>,
    home: Option<&OsStr>,
    path: Option<&OsStr>,
    login: Option<&OsStr>,
) -> Result<Shell, ShellError> {
    let found = |program| Shell {
        program,
        fallback: false,
    };
    if let Some(value) = chosen.filter(|value| !value.is_empty()) {
        let program = if value.as_bytes().contains(&b'/') {
            Some(PathBuf::from(value)).filter(|p| is_executable(p))
        } else {
            search(value, path, home)
        };
        return program
            .map(found)
            .ok_or_else(|| ShellError::NotExecutable(value.to_owned()));
    }
    app.map(Path::to_path_buf)
        .filter(|p| is_executable(p))
        .or_else(|| {
            home.map(|home| Path::new(home).join(INSTALLED))
                .filter(|p| p.is_absolute() && is_executable(p))
        })
        .or_else(|| search(OsStr::new(DEFAULT_SHELL), path, home))
        .map(found)
        .or_else(|| {
            login
                .map(PathBuf::from)
                .filter(|p| p.is_absolute() && is_executable(p))
                .map(|program| Shell {
                    program,
                    fallback: true,
                })
        })
        .ok_or(ShellError::NotFound)
}

fn search(name: &OsStr, path: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    // The shim folder of a tab has a `rush` that only points at the real one. It
    // is known by its place: a folder of the user can have a `rush-agent` too.
    let shims = home.filter(|_| name == DEFAULT_SHELL).map(|home| {
        [crate::names::CLI, crate::names::CLI_PREVIEW]
            .into_iter()
            .flat_map(|channel| {
                let dirs = RushDirs::for_channel(Path::new(home), channel);
                let former = dirs.former.as_ref().map(|root| root.join("shims"));
                std::iter::once(dirs.shims()).chain(former)
            })
            .collect::<Vec<_>>()
    });
    std::env::split_paths(path?)
        // A relative entry would depend on the folder of the session.
        .filter(|folder| folder.is_absolute())
        .filter(|folder| {
            !shims
                .iter()
                .flatten()
                .any(|shims| same_folder(shims, folder))
        })
        .map(|folder| folder.join(name))
        .find(|candidate| is_executable(candidate))
}

/// Whether both paths name one folder, also through a link.
fn same_folder(one: &Path, other: &Path) -> bool {
    one == other
        || matches!((one.canonicalize(), other.canonicalize()), (Ok(one), Ok(other)) if one == other)
}

fn is_executable(path: &Path) -> bool {
    path.metadata()
        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(
        chosen: Option<&str>,
        home: &str,
        path: &str,
        login: &str,
    ) -> Result<Shell, ShellError> {
        resolve_shell(
            chosen.map(OsStr::new),
            Some(OsStr::new(home)),
            Some(OsStr::new(path)),
            Some(OsStr::new(login)),
        )
    }

    fn shell(program: impl Into<PathBuf>, fallback: bool) -> Result<Shell, ShellError> {
        Ok(Shell {
            program: program.into(),
            fallback,
        })
    }

    /// A new folder with an executable file at `name` in it.
    fn with_program(folder: &str, name: &str) -> (PathBuf, PathBuf) {
        let folder =
            std::env::temp_dir().join(format!("rusterm-shell-{}-{folder}", std::process::id()));
        let program = folder.join(name);
        std::fs::create_dir_all(program.parent().unwrap()).unwrap();
        std::fs::write(&program, "").unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        (folder, program)
    }

    #[test]
    fn a_path_or_a_name_in_the_variable_wins() {
        let (home, _) = with_program("chosen", INSTALLED);
        let at = home.to_str().unwrap();
        assert_eq!(
            resolve(Some("/bin/sh"), at, "", ""),
            shell("/bin/sh", false)
        );
        assert_eq!(resolve(Some("sh"), at, "/bin", ""), shell("/bin/sh", false));
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn a_wrong_value_is_an_error_and_not_replaced() {
        for value in ["/no/such/rush", "/bin", "/etc/hosts", "no-such-name"] {
            assert_eq!(
                resolve(Some(value), "/", "/bin", "/bin/sh"),
                Err(ShellError::NotExecutable(value.into()))
            );
        }
    }

    #[test]
    fn then_the_installed_rush_then_rush_on_path_then_the_login_shell() {
        let (home, installed) = with_program("home", INSTALLED);
        let (bin, on_path) = with_program("path", "rush");
        let path = format!("relative:/no/such:{}:/bin", bin.display());
        let at = home.to_str().unwrap();

        assert_eq!(resolve(None, at, &path, "/bin/sh"), shell(installed, false));
        assert_eq!(
            resolve(Some(""), "/no/such", &path, "/bin/sh"),
            shell(on_path, false)
        );
        assert_eq!(
            resolve(None, "/no/such", "/bin", "/bin/sh"),
            shell("/bin/sh", true)
        );
        for login in ["", "sh", "/no/such", "/etc/hosts"] {
            assert_eq!(
                resolve(None, "/no/such", "/bin", login),
                Err(ShellError::NotFound)
            );
        }
        assert_eq!(
            resolve_shell(None, None, None, None),
            Err(ShellError::NotFound)
        );
        std::fs::remove_dir_all(home).unwrap();
        std::fs::remove_dir_all(bin).unwrap();
    }

    #[test]
    fn shell_error_display_and_default_shell_resolution() {
        let not_exec = ShellError::NotExecutable("/no/such/shell".into()).to_string();
        assert!(not_exec.contains(SHELL_VARIABLE));
        assert!(not_exec.contains("/no/such/shell"));

        let not_found = ShellError::NotFound.to_string();
        assert!(not_found.contains(DEFAULT_SHELL));
        assert!(not_found.contains(SHELL_VARIABLE));

        // `default_shell()` reads the current environment and returns either a valid shell or ShellError.
        let _ = default_shell();
    }

    fn resolve_app(
        chosen: Option<&str>,
        app: Option<&Path>,
        home: &str,
        path: &str,
        login: &str,
    ) -> Result<Shell, ShellError> {
        resolve_shell_in_app(
            chosen.map(OsStr::new),
            app,
            Some(OsStr::new(home)),
            Some(OsStr::new(path)),
            Some(OsStr::new(login)),
        )
    }

    #[test]
    fn the_rush_of_the_app_comes_after_the_variable_and_before_the_rest() {
        let (home, _installed) = with_program("app-home", INSTALLED);
        let (bin, _on_path) = with_program("app-path", "rush");
        // A space in the name of the app does not matter.
        let (app, inside) = with_program("app Preview.app", "Contents/Helpers/rush");
        let at = home.to_str().unwrap();
        let path = bin.to_str().unwrap();
        assert_eq!(
            resolve_app(None, Some(&inside), at, path, "/bin/sh"),
            shell(&inside, false)
        );
        assert_eq!(
            resolve_app(Some("/bin/sh"), Some(&inside), at, path, ""),
            shell("/bin/sh", false)
        );
        for folder in [home, bin, app] {
            std::fs::remove_dir_all(folder).unwrap();
        }
    }

    #[test]
    fn an_app_from_a_disk_image_has_a_rush_when_the_mac_has_no_other() {
        let (app, inside) = with_program("app-only.app", "Contents/Helpers/rush");
        assert_eq!(
            resolve_app(None, Some(&inside), "/no/such", "/usr/bin:/bin", "/bin/sh"),
            shell(&inside, false)
        );
        std::fs::remove_dir_all(app).unwrap();
    }

    #[test]
    fn a_rush_of_the_app_that_cannot_run_is_left_out() {
        let (home, installed) = with_program("app-gone-home", INSTALLED);
        let at = home.to_str().unwrap();
        for app in [
            Path::new("/no/such/Rusterm.app/Contents/Helpers/rush"),
            Path::new("/etc"),
        ] {
            assert_eq!(
                resolve_app(None, Some(app), at, "", "/bin/sh"),
                shell(&installed, false)
            );
        }
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn without_an_app_the_order_is_the_old_one() {
        let (home, installed) = with_program("app-none-home", INSTALLED);
        let at = home.to_str().unwrap();
        assert_eq!(
            resolve_app(None, None, at, "", "/bin/sh"),
            shell(installed, false)
        );
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn the_shim_folder_of_a_tab_is_not_taken_for_rush_on_the_path() {
        for channel in [crate::names::CLI, crate::names::CLI_PREVIEW] {
            for shims in [
                format!(".{channel}/rush/shims"),
                format!("Library/Application Support/{channel}/rush/shims"),
            ] {
                let (home, shim) = with_program("app-shims", &format!("{shims}/rush"));
                let folder = shim.parent().unwrap();
                assert_eq!(
                    resolve_app(
                        None,
                        None,
                        home.to_str().unwrap(),
                        folder.to_str().unwrap(),
                        "/bin/sh"
                    ),
                    shell("/bin/sh", true),
                    "{shims}"
                );
                std::fs::remove_dir_all(home).unwrap();
            }
        }
    }

    #[test]
    fn a_folder_of_the_user_with_a_rush_agent_is_not_the_shim_folder() {
        let (own, rush) = with_program("own-agent", "tools/rush");
        let folder = rush.parent().unwrap();
        std::os::unix::fs::symlink("rush", folder.join("rush-agent")).unwrap();
        assert_eq!(
            resolve_app(None, None, "/no/such", folder.to_str().unwrap(), "/bin/sh"),
            shell(&rush, false)
        );
        std::fs::remove_dir_all(own).unwrap();
    }

    #[test]
    fn a_new_tab_asks_for_the_rush_of_the_app_unless_the_variable_names_a_shell() {
        let (app, inside) = with_program("wired.app", "copy/rush");
        let with = |chosen: Option<&str>, app: &dyn Fn() -> Option<PathBuf>| {
            shell_from(
                |name| match name {
                    SHELL_VARIABLE => chosen.map(OsString::from),
                    "SHELL" => Some("/bin/sh".into()),
                    _ => None,
                },
                app,
            )
        };
        let found = || Some(inside.clone());
        assert_eq!(with(None, &found), shell(&inside, false));
        assert_eq!(with(Some(""), &found), shell(&inside, false));
        assert_eq!(with(None, &|| None), shell("/bin/sh", true));
        assert_eq!(
            with(Some("/bin/sh"), &|| panic!("the app was asked")),
            shell("/bin/sh", false)
        );
        std::fs::remove_dir_all(app).unwrap();
    }
}
