//! The conversation of an `agy` tab is resumed in it (#412, docs/agy.md): when
//! the tab is first shown, and only when `agy` has the conversation and nothing
//! else has it open.

use std::ffi::{CStr, CString};
use std::io::ErrorKind;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::other_agent::AgentSession;
use crate::resume_notice::{Notice, State};
use crate::two_tabs::Says;
use crate::{Program, Rusterm, Session, Status};

const PROC_ALL_PIDS: u32 = 1;

#[link(name = "proc")]
extern "C" {
    fn proc_listpidspath(
        kind: u32,
        info: u32,
        path: *const libc::c_char,
        flags: u32,
        buffer: *mut libc::c_void,
        size: libc::c_int,
    ) -> libc::c_int;
}

/// The command that resumes the conversation `id`, without its Enter.
pub(crate) fn line(id: &str) -> String {
    format!("agy --no-server --conversation {id}")
}

/// Returns the resume line for `id` when `read_only` is false. Because `agy`
/// has no reliable read-only mode that can report (#515), a read-only `agy` tab
/// returns `None` so it stays waiting instead of resuming with write access.
pub(crate) fn line_for_mode(id: &str, read_only: bool) -> Option<String> {
    (!read_only).then(|| line(id))
}

/// What the reservation of one conversation for one tab is kept under.
pub(crate) fn key(id: &str) -> String {
    format!("agy:{id}")
}

fn data_dir(home: Option<&Path>) -> Option<PathBuf> {
    Some(home?.join(".gemini/antigravity-cli"))
}

fn file_of(dir: &Path, id: &str) -> PathBuf {
    dir.join("conversations").join(format!("{id}.db"))
}

/// When the conversation `id` was last written.
pub(crate) fn last_used(home: Option<&Path>, id: &str) -> Option<SystemTime> {
    let file = file_of(&data_dir(home)?, id);
    std::fs::metadata(file).ok()?.modified().ok()
}

/// Whether a process has `path` open. `None` when that cannot be told.
fn held(path: &Path) -> Option<bool> {
    // The kernel compares the whole path.
    let path = std::fs::canonicalize(path).ok()?;
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut pids = [0 as libc::pid_t; 16];
    // SAFETY: `path` ends with a nul, and the buffer has the size that is told.
    let got = unsafe {
        proc_listpidspath(
            PROC_ALL_PIDS,
            0,
            CStr::as_ptr(&path),
            0,
            pids.as_mut_ptr().cast(),
            std::mem::size_of_val(&pids) as libc::c_int,
        )
    };
    (got >= 0).then_some(got > 0)
}

/// Whether the conversation `id` can be resumed. Reads files and processes: not
/// for the thread that draws.
pub(crate) fn check(home: Option<&Path>, id: &str) -> State {
    let unknown = State::Unknown { end: None };
    let Some(dir) = data_dir(home) else {
        return unknown;
    };
    match std::fs::metadata(file_of(&dir, id)) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => return State::Missing,
        Err(_) => return unknown,
    }
    // `agy` holds this file for as long as it has the conversation open. One
    // that is left behind is held by nothing.
    let lock = dir.join("presence").join(format!("{id}.lock"));
    match std::fs::metadata(&lock) {
        Ok(_) => match held(&lock) {
            Some(true) => State::Elsewhere,
            Some(false) => State::Free,
            None => unknown,
        },
        Err(error) if error.kind() == ErrorKind::NotFound => State::Free,
        Err(_) => unknown,
    }
}

impl Session {
    /// The conversation of `agy` that waits for the new shell of the tab.
    pub(crate) fn waiting_agy(&self) -> Option<&str> {
        // A tab without a shell waits, also as it was saved.
        let agent = self.other_agent.as_ref();
        let agent = agent.filter(|agent| agent.waits || self.live.is_none())?;
        (agent.kind == crate::other_agent::AGY && agent.is_well_formed())
            .then_some(agent.session_id.as_str())
    }

    /// Whether the conversation `id` of `agy` runs in the tab, or is on its way.
    fn has_agy(&self, id: &str) -> bool {
        let ours = |a: &AgentSession| a.kind == crate::other_agent::AGY && a.session_id == id;
        self.other_agent.as_ref().is_some_and(|agent| {
            ours(agent) && self.live.is_some() && (!agent.waits || agent.asked)
        })
    }

    /// Whether the `agy` that Rusterm resumes in the tab, or that has its
    /// conversation, is the program of the tab.
    pub(crate) fn runs_agy(&self) -> bool {
        let runs = |a: &AgentSession| a.kind == crate::other_agent::AGY && (!a.waits || a.asked);
        self.program == Program::Agy && self.other_agent.as_ref().is_some_and(runs)
    }

    /// Whether the line is typed and its `agy` not yet seen.
    pub(crate) fn asked_agy(&self) -> bool {
        self.other_agent.as_ref().is_some_and(|agent| agent.asked)
    }

    /// The line of `agy` is typed into the tab.
    pub(crate) fn typed_agy(&mut self) {
        if let Some(agent) = &mut self.other_agent {
            agent.asked = true;
        }
        self.program = Program::Agy;
    }

    /// The tab does not resume `agy` now. What it waits for stays, the
    /// conversations of Claude Code too.
    pub(crate) fn leave_for_agy(&mut self) {
        // A plain shell must not clear the saved id of Claude Code: it waits.
        if let Some(claude) = self.claude_session_id.take() {
            if self.waiting_claude_session_id.is_none() {
                self.waiting_claude_session_id = Some(claude);
            } else {
                self.also_waits_for(claude);
            }
            self.tidy_waiting();
        }
        self.resume_pending = false;
        self.restored_status_pending = false;
        self.program = Program::Shell;
        self.status = Status::Idle;
    }
}

/// The tab other than `tab_id` in which the conversation `id` is.
pub(crate) fn holder<'a>(app: &'a Rusterm, tab_id: &str, id: &str) -> Option<&'a Session> {
    let workspaces = app.profiles.iter().flat_map(|desk| &desk.workspaces);
    let mut tabs = workspaces.flat_map(|workspace| &workspace.sessions);
    tabs.find(|tab| tab.tab_id != tab_id && tab.has_agy(id))
}

/// What the notice of a tab says when another tab has the conversation.
pub(crate) fn says(app: &Rusterm, tab_id: &str, notice: &Notice) -> Option<Says> {
    let other = holder(app, tab_id, &notice.id)?;
    Some(Says {
        title: "This tab’s agy conversation is open in another tab",
        text: format!(
            "It was not opened a second time. {} has it.",
            crate::two_tabs::named_by_id(app, tab_id, &other.tab_id)?
        ),
        go: other.tab_id.clone(),
    })
}

impl Rusterm {
    /// Notes that the tab did not resume the conversation `id` of `agy`.
    pub(crate) fn note_agy(&mut self, tab_id: &str, id: &str, state: State) {
        let mut notice = Notice::new(id, state, &Default::default(), None);
        notice.agy = true;
        self.notices.insert(tab_id.to_owned(), notice);
    }
}

#[cfg(test)]
mod tests {
    use super::line_for_mode;

    #[test]
    fn read_only_agy_refuses_to_resume_writable() {
        assert_eq!(
            line_for_mode("conv-123", false).as_deref(),
            Some("agy --no-server --conversation conv-123")
        );
        assert_eq!(line_for_mode("conv-123", true), None);
    }
}
