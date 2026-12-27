//! Which conversation the `agy` in front of a tab has: the
//! `presence/<id>.lock` that its process holds open (`docs/agy.md`). Only the
//! names of open files are read, and nothing is written.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The names of the process. The second is what the `agy` of Homebrew starts.
pub(crate) const NAMES: &[&[u8]] = &[b"agy", b"antigravity"];

#[derive(Clone, Debug)]
pub(crate) struct Process {
    pub pid: u32,
    pub ppid: u32,
    pub group: u32,
    /// When it started, so that a reused pid is another process.
    pub born: u64,
    pub name: Vec<u8>,
}

/// The processes on the terminal of a shell.
pub(crate) struct Terminal {
    /// The process group in the foreground.
    pub front: u32,
    pub all: Vec<Process>,
}

/// What is asked of the system.
pub(crate) trait Processes {
    /// `None` when it cannot be told, as for a shell that has ended.
    fn terminal(&self, shell: u32) -> Option<Terminal>;
    fn open_files(&self, pid: u32) -> Option<Vec<PathBuf>>;
}

/// What is known of the `agy` of a tab.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) enum Look {
    /// Nothing was told yet: the tab keeps what it has.
    #[default]
    Unknown,
    /// No `agy` is on the terminal: a conversation of one has ended.
    Gone,
    /// Another `agy` than the one that had it is in front, with none yet.
    Fresh,
    Conversation(String),
}

/// What the looks at one tab have said.
#[derive(Debug, Default)]
pub(crate) struct Seen {
    pub look: Look,
    /// The process that the id was read from, and the id.
    from: Option<(u32, u64, String)>,
}

/// Shared by the thread that looks and the window.
pub(crate) type Slot = Arc<Mutex<Seen>>;

impl Seen {
    /// Looks at the terminal of `shell`. What cannot be told changes nothing.
    /// Returns whether [`Self::look`] changed.
    pub(crate) fn see(&mut self, _shell: u32, _system: &dyn Processes, _data: &Path) -> bool {
        let _ = &self.from;
        false
    }
}

/// `~/.gemini/antigravity-cli`, as `agy` keeps it.
pub(crate) fn default_data_dir() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".gemini/antigravity-cli"))
}

/// The processes of this Mac.
pub(crate) struct Mac;

impl Processes for Mac {
    fn terminal(&self, _shell: u32) -> Option<Terminal> {
        None
    }

    fn open_files(&self, _pid: u32) -> Option<Vec<PathBuf>> {
        None
    }
}

#[cfg(test)]
#[path = "agy_scan_tests.rs"]
mod tests;
