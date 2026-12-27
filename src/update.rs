//! `rusterm update`: installs a published release over the app that runs the
//! command (#461, docs/update.md).
//!
//! What it starts and what it asks come from the caller, so that a test gives
//! stand-ins and a home of its own. No variable of the environment changes an
//! address or a tool.

use std::path::PathBuf;

/// The programs that the update starts.
#[derive(Clone, Debug)]
pub(crate) struct Tools {
    pub curl: PathBuf,
    pub hdiutil: PathBuf,
    pub codesign: PathBuf,
    pub security: PathBuf,
    pub ditto: PathBuf,
    pub plutil: PathBuf,
    pub lsregister: PathBuf,
}

/// The app of one channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Channel {
    pub cli: &'static str,
    pub app: &'static str,
    pub bundle_id: &'static str,
}

pub(crate) const MAIN: Channel = Channel {
    cli: crate::names::CLI,
    app: crate::names::APP,
    bundle_id: crate::names::BUNDLE_ID,
};

pub(crate) const PREVIEW: Channel = Channel {
    cli: crate::names::CLI_PREVIEW,
    app: crate::names::APP_PREVIEW,
    bundle_id: crate::names::BUNDLE_ID_PREVIEW,
};

/// Where one update works.
#[derive(Clone, Debug)]
pub(crate) struct Setup {
    pub tools: Tools,
    pub home: PathBuf,
    /// The bundle that the command runs from.
    pub app: PathBuf,
    pub channel: Channel,
    /// The name of the signing identity.
    pub identity: String,
}

/// The arguments of the command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Options {
    pub check: bool,
    pub yes: bool,
    pub version: Option<String>,
}

/// What is known of the one who started the command.
#[derive(Clone, Debug, Default)]
pub(crate) struct Caller {
    /// Standard input and output are both a terminal.
    pub terminal: bool,
    /// `CLAUDECODE` is set.
    pub claudecode: bool,
    /// The names of the programs above this one.
    pub parents: Vec<String>,
    /// What the tab of Rusterm runs, when the command runs in one.
    pub tab_program: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Question {
    /// Whether to install `newest` over the build `installed`.
    Version { installed: String, newest: String },
    /// Whether to install although there is no signing identity.
    Unsigned,
}

/// The `rustermd` that runs now.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Rustermd {
    pub pid: u32,
    pub protocol: Option<u32>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Running {
    pub window: bool,
    pub rustermd: Option<Rustermd>,
    /// The tabs whose conversation is not resumed. `None`: nobody to ask.
    pub agy_tabs: Option<Vec<String>>,
}

/// The points at which a test stops an update as a kill would.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Downloaded,
    Copied,
    Signed,
    /// Right before the exchange.
    Prepared,
    Swapped,
    /// The old app is in its place.
    Kept,
}

/// What the update asks of the system and of the person.
pub(crate) trait Host {
    fn caller(&self) -> Caller;
    fn ask(&mut self, question: &Question) -> bool;
    /// Whether a process runs from a file below `folder`.
    fn in_use(&self, folder: &std::path::Path) -> bool;
    /// The app that macOS opens for this bundle id.
    fn opens(&self, bundle_id: &str) -> Option<PathBuf>;
    fn running(&self) -> Running;
    fn reached(&mut self, _step: Step) {}
}

/// What is left to do after an update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Next {
    Open,
    Restart,
    StopAll,
}

/// What became of the command in `~/.local/bin`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Linked {
    Kept,
    Made,
    /// Something else is there.
    Foreign,
}

/// What became of `~/.local/bin/rush`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Rushed {
    Updated,
    Current,
    Absent,
    /// Rusterm did not install it.
    Foreign,
}

#[derive(Clone, Debug)]
pub(crate) struct Report {
    pub version: String,
    /// The old app.
    pub kept: PathBuf,
    pub signed: bool,
    pub next: Next,
    pub agy_tabs: Option<Vec<String>>,
    pub link: Linked,
    pub rush: Rushed,
    /// macOS would open this old copy for the bundle id.
    pub opens_old: Option<PathBuf>,
}

#[derive(Debug)]
pub(crate) enum Done {
    Nothing {
        installed: String,
    },
    Checked {
        installed: String,
        newest: String,
    },
    Declined,
    Updated(Report),
    /// The app was up to date; the commands were not.
    Repaired {
        rush: Rushed,
    },
}

/// Why nothing, or not all, was done.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Stop {
    /// Preview has no published build.
    NoRelease,
    Agent,
    NoIdentity,
    /// Another update runs.
    Busy,
    /// The app is not one that can be updated, and why.
    Place(&'static str),
    Network,
    NotPublished(String),
    Checksum,
    Image(&'static str),
    Sign,
    /// The requirement of the signature holds a `cdhash`.
    Requirement,
    Program(&'static str),
    Failed(String),
}

/// Reads the arguments after `update`.
pub(crate) fn parse(_args: &[String]) -> Result<Options, String> {
    todo!("#461")
}

/// Whether an agent, or nobody at a terminal, started the command.
pub(crate) fn is_agent(_caller: &Caller) -> bool {
    todo!("#461")
}

pub(crate) fn run(_setup: &Setup, _options: &Options, _host: &mut dyn Host) -> Result<Done, Stop> {
    todo!("#461")
}
