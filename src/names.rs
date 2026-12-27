//! Every name that the user or another program can see: paths, sockets,
//! variables, bundle ids, the Keychain service and the product name in texts.
//! A rename changes this file. MCP tool names and protocol fields are not
//! here: they change where they are defined, with the same switch.

// The words themselves are macros, because `concat!` and `env!` take no
// constant.
macro_rules! app {
    () => {
        "Rusterm"
    };
}
macro_rules! daemon {
    () => {
        "rustermd"
    };
}
/// The program and command. The data folder, the sockets, `~/.<name>` and the
/// Preview channel are named after it.
macro_rules! cli {
    () => {
        "rusterm"
    };
}
macro_rules! var_prefix {
    () => {
        "RUSTERM_"
    };
}
/// Where the releases are, as `owner/name` on GitHub.
macro_rules! repository {
    () => {
        concat!("chrischeng-c4/", $crate::names::cli!())
    };
}
/// An environment variable of this program: `var!("SOCKET")`.
macro_rules! var {
    ($name:literal) => {
        concat!($crate::names::var_prefix!(), $name)
    };
}
pub(crate) use {app, cli, daemon, repository, var, var_prefix};

pub const APP: &str = app!();
pub const APP_PREVIEW: &str = concat!(app!(), " Preview");
pub const DAEMON: &str = daemon!();
pub const CLI: &str = cli!();
pub const CLI_PREVIEW: &str = concat!(cli!(), "-preview");
/// The channel of the Hive preview launcher.
pub const CLI_HIVE: &str = concat!(cli!(), "-hive");
pub const VAR_PREFIX: &str = var_prefix!();
/// The folder below `HOME` for profiles and short socket paths.
pub const HOME_DIR: &str = concat!(".", cli!());
pub const BUNDLE_ID: &str = concat!("com.faberline.", cli!());
pub const BUNDLE_ID_PREVIEW: &str = concat!("com.faberline.", cli!(), ".preview");
pub const KEYCHAIN_SERVICE: &str = concat!("com.faberline.", cli!(), ".claude-api");

/// The words from which all other names follow.
#[derive(Debug, PartialEq, Eq)]
pub struct Names {
    pub app: &'static str,
    pub daemon: &'static str,
    pub cli: &'static str,
    pub var_prefix: &'static str,
    pub bundle_id: &'static str,
    pub keychain_service: &'static str,
}

/// The names of this build.
pub const CURRENT: Names = Names {
    app: APP,
    daemon: DAEMON,
    cli: CLI,
    var_prefix: VAR_PREFIX,
    bundle_id: BUNDLE_ID,
    keychain_service: KEYCHAIN_SERVICE,
};

/// The names since the rename (docs/rename.md).
pub const NEW: Names = Names {
    app: "Rusterm",
    daemon: "rustermd",
    cli: "rusterm",
    var_prefix: "RUSTERM_",
    bundle_id: "com.faberline.rusterm",
    keychain_service: "com.faberline.rusterm.claude-api",
};

/// The names of the installation that the rename replaces. They stay when
/// [`CURRENT`] changes. If both were equal, there would be no old installation.
pub const OLD: Names = Names {
    app: "Hangar",
    daemon: "hangard",
    cli: "hangar",
    var_prefix: "HANGAR_",
    bundle_id: "com.faberline.hangar",
    keychain_service: "com.faberline.hangar.claude-api",
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_build_has_the_names_of_the_design_and_knows_the_old_ones() {
        assert_eq!(CURRENT, NEW);
        assert_ne!(CURRENT, OLD);
        assert_eq!(NEW.cli, "rusterm");
        assert_eq!(OLD.cli, "hangar");
        assert_eq!(var!("SOCKET"), "RUSTERM_SOCKET");
        assert_eq!(APP_PREVIEW, "Rusterm Preview");
        assert_eq!(HOME_DIR, ".rusterm");
        assert_eq!(BUNDLE_ID_PREVIEW, "com.faberline.rusterm.preview");
    }
}
