//! Unique names for workspaces (step 1 of #561).
//!
//! Pure name decision functions live here with no window, disk, or clock.
//! First-start repair writes a backup copy beside `workspaces.json` and records
//! every change in `names-changed.json` (mode `0600`) with a `pending` flag so
//! an interruption at any write recovers cleanly on the next start without
//! losing or duplicating entries.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::names::CLI;
use crate::store::{self, Saved, Saver};
use crate::{Rusterm, Workspace};

/// Maximum length in bytes of a newly given or generated workspace name.
/// Existing older names longer than this are kept untouched.
pub(crate) const WORKSPACE_LIMIT: usize = 64;

/// File beside `workspaces.json` holding changed names until the user closes
/// the notice (step 3 of #561).
pub(crate) const CHANGED_FILE: &str = "names-changed.json";

/// Schema version of [`NamesChangedFile`].
pub(crate) const CHANGED_VERSION: u32 = 1;

/// Backup name prefix placed beside `workspaces.json` before first-start repair.
const BACKUP_SUFFIX: &str = "before-unique-names.bak";

/// Exact approved text when a given workspace name contains a colon.
pub(crate) const ERR_COLON: &str = "A workspace name cannot have a colon.";

/// Approved text when a newly given workspace name exceeds
/// [`WORKSPACE_LIMIT`] bytes.
pub(crate) const ERR_TOO_LONG: &str = "This workspace name is too long.";

const FLUSH_TIMEOUT: Duration = Duration::from_secs(10);

/// An existing workspace name participating in uniqueness checks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TakenWorkspace {
    pub profile_name: String,
    pub same_profile: bool,
    pub name: String,
    pub is_self: bool,
}

/// Comparison key: strips invisible characters (reusing
/// [`crate::pane_name::strip_invisible`]) and lowercases.
pub(crate) fn compare_key(name: &str) -> String {
    crate::pane_name::strip_invisible(name).to_lowercase()
}

/// Normalizes a raw workspace name the same way existing code does: trim outer
/// whitespace and replace control characters with `?`.
pub(crate) fn normalize_raw(raw: &str) -> String {
    raw.trim().replace(char::is_control, "?")
}

/// Cleans a name nobody explicitly chose: trim, replace control characters with
/// `?`, replace `:` with `-`, and fall back to `home` when empty.
pub(crate) fn clean_auto(raw: &str) -> String {
    let cleaned = normalize_raw(raw).replace(':', "-");
    if cleaned.is_empty() {
        "home".to_owned()
    } else {
        cleaned
    }
}

/// Collects every workspace across all profiles in the window.
/// `editing` marks `(profile_index, ws_index)` as `is_self = true`.
pub(crate) fn taken_workspaces(
    rusterm: &Rusterm,
    current_profile: usize,
    editing: Option<(usize, usize)>,
) -> Vec<TakenWorkspace> {
    let mut out = Vec::new();
    for (pi, desk) in rusterm.profiles.iter().enumerate() {
        for (wi, ws) in desk.workspaces.iter().enumerate() {
            out.push(TakenWorkspace {
                profile_name: desk.profile.name.clone(),
                same_profile: pi == current_profile,
                name: ws.name.clone(),
                is_self: editing == Some((pi, wi)),
            });
        }
    }
    out
}

/// Formats the refusal error when `taken` matches a given name.
fn taken_error(existing: &TakenWorkspace) -> String {
    if existing.same_profile {
        format!("Another workspace is called “{}”.", existing.name)
    } else {
        format!(
            "A workspace in the profile “{}” is called “{}”.",
            existing.profile_name, existing.name
        )
    }
}

/// Validates a workspace name that a person, command, or MCP tool explicitly
/// gave. Refuses names that are taken (ignoring case and invisible characters),
/// contain `:`, or exceed [`WORKSPACE_LIMIT`] bytes (except saving or changing
/// only letter case of the workspace's own `current_name`).
pub(crate) fn decide_workspace_given(
    taken: &[TakenWorkspace],
    wished: &str,
    current_name: Option<&str>,
) -> Result<String, String> {
    let normalized = normalize_raw(wished);
    if normalized.contains(':') {
        return Err(ERR_COLON.to_owned());
    }
    let key = compare_key(&normalized);
    let same_as_self = current_name.is_some_and(|cur| compare_key(cur) == key);
    if normalized.len() > WORKSPACE_LIMIT && !same_as_self {
        return Err(ERR_TOO_LONG.to_owned());
    }
    if let Some(conflict) = taken
        .iter()
        .find(|t| !t.is_self && compare_key(&t.name) == key)
    {
        return Err(taken_error(conflict));
    }
    Ok(normalized)
}

/// Computes a unique name when nobody explicitly chose it (folder default,
/// cleared name, `copy_workspaces`, `~`, `home`, `attach_unlisted`, dialog
/// preview). Replaces `:` with `-`, cuts at a whole UTF-8 character within
/// [`WORKSPACE_LIMIT`], and appends `-2`, `-3`, ... when taken.
pub(crate) fn decide_workspace_auto(taken: &[TakenWorkspace], wished: &str) -> String {
    let cleaned = clean_auto(wished);
    let cut_base = crate::start_claude::cut(&cleaned, WORKSPACE_LIMIT).trim();
    let base = if cut_base.is_empty() {
        "home"
    } else {
        cut_base
    };
    let is_taken = |candidate: &str| {
        let key = compare_key(candidate);
        taken
            .iter()
            .any(|t| !t.is_self && compare_key(&t.name) == key)
    };
    if !is_taken(base) {
        return base.to_owned();
    }
    for n in 2u64.. {
        let suffix = format!("-{n}");
        let stem =
            crate::start_claude::cut(base, WORKSPACE_LIMIT.saturating_sub(suffix.len())).trim_end();
        let candidate = if stem.is_empty() {
            format!("home{suffix}")
        } else {
            format!("{stem}{suffix}")
        };
        if !is_taken(&candidate) {
            return candidate;
        }
    }
    unreachable!("unbounded suffix loop always finds a free name")
}

/// Matches a daemon session's `info.workspace` against the workspaces of one
/// profile when no list has the session (`attach_unlisted`).
///
/// Checks exact match against the original `raw_workspace` first so `a:b`
/// stays attached to `a:b` instead of being diverted to `a-b` before repair.
/// Otherwise cleans `:` to `-` and checks:
/// 1. Exact or case/invisible-insensitive match against `cleaned`.
/// 2. The **only** workspace in `list` named `<cleaned>-<digits>`.
pub(crate) fn match_unlisted_workspace(list: &[Workspace], raw_workspace: &str) -> Option<usize> {
    if let Some(pos) = list.iter().position(|w| w.name == raw_workspace) {
        return Some(pos);
    }
    let cleaned = clean_auto(raw_workspace);
    let key = compare_key(&cleaned);
    if let Some(pos) = list.iter().position(|w| w.name == cleaned) {
        return Some(pos);
    }
    if let Some(pos) = list.iter().position(|w| compare_key(&w.name) == key) {
        return Some(pos);
    }
    let prefix = format!("{key}-");
    let mut numbered = list.iter().enumerate().filter(|(_, w)| {
        let wk = compare_key(&w.name);
        wk.strip_prefix(&prefix)
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
    });
    let first = numbered.next()?;
    numbered.next().is_none().then_some(first.0)
}

/// One recorded entry in `names-changed.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NameChange {
    pub kind: ChangeKind,
    pub profile: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    pub old: String,
    pub new: String,
    pub why: ChangeReason,
    /// True until the renamed state has been flushed to `workspaces.json`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub pending: bool,
    /// Stable tab IDs of the workspace being renamed while `pending` is true,
    /// used on restart to prove `new` belongs to that same workspace rather
    /// than another workspace that took the name later. Cleared once finalized.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_workspace_tabs: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ChangeKind {
    Workspace,
    #[allow(dead_code)]
    Tab,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum ChangeReason {
    Taken,
    Colon,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct NamesChangedFile {
    pub version: u32,
    pub changes: Vec<NameChange>,
}

impl Default for NamesChangedFile {
    fn default() -> Self {
        Self {
            version: CHANGED_VERSION,
            changes: Vec::new(),
        }
    }
}

/// Computes all workspace renames needed for `rusterm` in profile order and
/// workspace order. A name that is valid and stands alone always stays
/// (wherever it appears in the list); for duplicates the first stays; `:`
/// becomes `-` first; older names longer than [`WORKSPACE_LIMIT`] are not cut.
pub(crate) fn plan_workspace_repairs(rusterm: &Rusterm) -> Vec<((usize, usize), NameChange)> {
    let mut claimed: Vec<String> = Vec::new();
    let mut keep = std::collections::HashSet::new();

    // Pass 1: claim every valid standalone name (and the first of duplicates)
    // so a name that is already right never gets displaced by a repaired one
    // (e.g. `a:b` before `a-b` becomes `a-b-2`; `api`, `api`, `api-2` keeps `api-2`).
    for (pi, desk) in rusterm.profiles.iter().enumerate() {
        for (wi, ws) in desk.workspaces.iter().enumerate() {
            if ws.name.contains(':') {
                continue;
            }
            let key = compare_key(&ws.name);
            if !claimed.contains(&key) {
                claimed.push(key);
                keep.insert((pi, wi));
            }
        }
    }

    // Pass 2: assign free names to everything not kept in pass 1.
    let mut repairs = Vec::new();
    for (pi, desk) in rusterm.profiles.iter().enumerate() {
        for (wi, ws) in desk.workspaces.iter().enumerate() {
            if keep.contains(&(pi, wi)) {
                continue;
            }
            let has_colon = ws.name.contains(':');
            let cleaned = ws.name.replace(':', "-");
            let base_key = compare_key(&cleaned);
            let new_name = if !claimed.contains(&base_key) {
                cleaned
            } else {
                let mut picked = None;
                for n in 2u64.. {
                    let candidate = format!("{cleaned}-{n}");
                    if !claimed.contains(&compare_key(&candidate)) {
                        picked = Some(candidate);
                        break;
                    }
                }
                picked.unwrap()
            };
            claimed.push(compare_key(&new_name));
            let why = if has_colon {
                ChangeReason::Colon
            } else {
                ChangeReason::Taken
            };
            repairs.push((
                (pi, wi),
                NameChange {
                    kind: ChangeKind::Workspace,
                    profile: desk.profile.name.clone(),
                    tab_id: None,
                    old: ws.name.clone(),
                    new: new_name,
                    why,
                    pending: true,
                    pending_workspace_tabs: ws.sessions.iter().map(|s| s.tab_id.clone()).collect(),
                },
            ));
        }
    }
    repairs
}

fn names_changed_path(ws_file: &Path) -> PathBuf {
    ws_file.with_file_name(CHANGED_FILE)
}

fn next_backup_path(ws_file: &Path, bytes: &[u8]) -> io::Result<Option<PathBuf>> {
    let stem = ws_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("workspaces");
    let mut n = 1usize;
    loop {
        let name = if n == 1 {
            format!("{stem}.{BACKUP_SUFFIX}")
        } else {
            format!("{stem}.{BACKUP_SUFFIX}.{n}")
        };
        let path = ws_file.with_file_name(name);
        if !path.exists() {
            return Ok(Some(path));
        }
        if fs::read(&path).ok().as_deref() == Some(bytes) {
            return Ok(None);
        }
        n += 1;
    }
}

fn set_aside_corrupt(path: &Path) -> io::Result<PathBuf> {
    let file_name = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(CHANGED_FILE);
    let mut n = 1usize;
    loop {
        let bad_name = if n == 1 {
            format!("{file_name}.bad")
        } else {
            format!("{file_name}.bad.{n}")
        };
        let dest = path.with_file_name(bad_name);
        if !dest.exists() {
            fs::rename(path, &dest)?;
            return Ok(dest);
        }
        n += 1;
    }
}

/// Reads `names-changed.json`. Only `NotFound` means "no list"; any other read
/// error is returned so an unreadable file is never overwritten. Returns
/// `Ok((file_data, was_corrupt))`.
fn load_changed_file(path: &Path) -> io::Result<(NamesChangedFile, bool)> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok((NamesChangedFile::default(), false));
        }
        Err(err) => return Err(err),
    };
    match serde_json::from_slice::<NamesChangedFile>(&bytes) {
        Ok(parsed) if parsed.version == CHANGED_VERSION => Ok((parsed, false)),
        _ => Ok((NamesChangedFile::default(), true)),
    }
}

fn same_change(a: &NameChange, b: &NameChange) -> bool {
    a.kind == b.kind
        && a.profile == b.profile
        && a.tab_id == b.tab_id
        && a.old == b.old
        && a.new == b.new
        && a.why == b.why
}

fn merge_changes(existing: &mut Vec<NameChange>, incoming: &[NameChange]) {
    for item in incoming {
        if let Some(prev) = existing.iter_mut().find(|e| same_change(e, item)) {
            if item.pending {
                prev.pending = true;
                prev.pending_workspace_tabs
                    .clone_from(&item.pending_workspace_tabs);
            }
        } else {
            existing.push(item.clone());
        }
    }
}

fn write_json_atomic<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    store::replace(path, &bytes)
}

fn workspace_matches_pending(rusterm: &Rusterm, change: &NameChange) -> bool {
    if change.pending_workspace_tabs.is_empty() {
        return false;
    }
    rusterm
        .profiles
        .iter()
        .filter(|desk| desk.profile.name == change.profile)
        .flat_map(|desk| desk.workspaces.iter())
        .filter(|ws| {
            ws.name == change.new
                && change
                    .pending_workspace_tabs
                    .iter()
                    .all(|tab_id| ws.sessions.iter().any(|s| s.tab_id == *tab_id))
        })
        .count()
        == 1
}

/// Verifies pending entries against the current window state before clearing
/// them: a pending workspace rename is kept only when **exactly one** workspace
/// in that profile has its `new` name **and** holds **every** recorded
/// `pending_workspace_tabs` id. Doubtful, split, or ambiguous entries are
/// dropped so `names-changed.json` never claims a rename that did not stay.
/// Non-workspace pending entries are left untouched for step 2b.
fn reconcile_pending_entries(changes: &mut Vec<NameChange>, rusterm: &Rusterm) {
    changes.retain(|c| {
        if !c.pending {
            return true;
        }
        match c.kind {
            ChangeKind::Workspace => workspace_matches_pending(rusterm, c),
            ChangeKind::Tab => true,
        }
    });
    for c in changes.iter_mut() {
        if c.pending && c.kind == ChangeKind::Workspace {
            c.pending = false;
            c.pending_workspace_tabs.clear();
        }
    }
}

/// Runs first-start workspace name repair after both start paths have built the
/// full window state and before any tab starts a shell.
///
/// If `ws_file` is `Some` and `saver` is `None` (for example `Loaded::LeaveAlone`
/// or a read-only folder), nothing is renamed and a message is printed to
/// `stderr`. When there are no faults and no pending entries, no file is written.
pub(crate) fn apply_first_start_repair(
    rusterm: &mut Rusterm,
    ws_file: Option<&Path>,
    saver: Option<&Saver>,
) {
    let _ = apply_first_start_repair_with(rusterm, ws_file, saver, FLUSH_TIMEOUT, |_| Ok(()));
}

fn apply_first_start_repair_with(
    rusterm: &mut Rusterm,
    ws_file: Option<&Path>,
    saver: Option<&Saver>,
    flush_timeout: Duration,
    mut hook: impl FnMut(&'static str) -> io::Result<()>,
) -> Result<Vec<NameChange>, String> {
    let repairs = plan_workspace_repairs(rusterm);
    let Some(file) = ws_file else {
        // In-memory window with no backing file: repair in memory only.
        for ((pi, wi), change) in &repairs {
            rusterm.profiles[*pi].workspaces[*wi].name = change.new.clone();
        }
        return Ok(repairs.into_iter().map(|(_, c)| c).collect());
    };
    let changed_path = names_changed_path(file);
    let (mut existing, corrupt) = match load_changed_file(&changed_path) {
        Ok(loaded) => loaded,
        Err(err) => {
            eprintln!("{CLI}: cannot read {CHANGED_FILE}, keeping old names: {err}");
            return Err(err.to_string());
        }
    };
    let has_pending = existing.changes.iter().any(|c| c.pending);

    if repairs.is_empty() && !has_pending {
        return Ok(Vec::new());
    }
    let Some(saver) = saver else {
        if !repairs.is_empty() {
            eprintln!(
                "{CLI}: cannot repair workspace names because {} is not writable or left alone",
                file.display()
            );
        }
        return Err("workspaces file is not writable or left alone".to_owned());
    };

    if repairs.is_empty() && has_pending {
        // Recover from an interruption after `workspaces.json` was flushed but
        // before `pending` was cleared in `names-changed.json`. Only keep
        // pending workspace entries whose `new` name is actually present.
        reconcile_pending_entries(&mut existing.changes, rusterm);
        if let Err(err) =
            hook("before_clear_pending").and_then(|()| write_json_atomic(&changed_path, &existing))
        {
            eprintln!("{CLI}: cannot update {CHANGED_FILE}: {err}");
            return Err(err.to_string());
        }
        return Ok(Vec::new());
    }

    // Drop stale pending workspace entries (and clear any whose rename landed
    // before the crash) before merging the new repairs.
    reconcile_pending_entries(&mut existing.changes, rusterm);

    // Step 1: backup copy of the window state *before* the rename.
    let before_saved: Saved = rusterm.saved();
    let backup_bytes = match store::serialize_saved(&before_saved) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("{CLI}: cannot prepare workspace backup: {err}");
            return Err(err.to_string());
        }
    };
    if let Err(err) = hook("before_backup").and_then(|()| {
        if let Some(backup) = next_backup_path(file, &backup_bytes)? {
            store::replace(&backup, &backup_bytes)?;
        }
        Ok(())
    }) {
        eprintln!("{CLI}: cannot write workspace backup, keeping old names: {err}");
        return Err(err.to_string());
    }

    // Step 2: set aside any unreadable list, then write `names-changed.json`
    // with `pending: true` before changing `workspaces.json`.
    let new_changes: Vec<NameChange> = repairs.iter().map(|(_, c)| c.clone()).collect();
    merge_changes(&mut existing.changes, &new_changes);
    if let Err(err) = hook("before_list").and_then(|()| {
        if corrupt && changed_path.exists() {
            let _ = set_aside_corrupt(&changed_path)?;
        }
        write_json_atomic(&changed_path, &existing)
    }) {
        eprintln!("{CLI}: cannot write {CHANGED_FILE}, keeping old names: {err}");
        return Err(err.to_string());
    }

    // Step 3: apply renames in memory and flush `workspaces.json`. Revert in
    // memory if flushing fails.
    for ((pi, wi), change) in &repairs {
        rusterm.profiles[*pi].workspaces[*wi].name = change.new.clone();
    }
    let after_saved = rusterm.saved();
    let flush_res = hook("before_flush")
        .map_err(|e| e.to_string())
        .and_then(|()| {
            let (tx, rx) = mpsc::channel();
            saver.flush(after_saved, tx);
            rx.recv_timeout(flush_timeout)
                .map_err(|e| format!("flush timed out: {e}"))?
        });
    if let Err(err) = flush_res {
        for ((pi, wi), change) in &repairs {
            rusterm.profiles[*pi].workspaces[*wi].name = change.old.clone();
        }
        eprintln!("{CLI}: cannot save repaired workspace names, keeping old names: {err}");
        return Err(err);
    }

    // Step 4: clear `pending` (and internal proof field) in `names-changed.json`.
    for c in &mut existing.changes {
        if c.kind == ChangeKind::Workspace {
            c.pending = false;
            c.pending_workspace_tabs.clear();
        }
    }
    if let Err(err) =
        hook("before_clear_pending").and_then(|()| write_json_atomic(&changed_path, &existing))
    {
        eprintln!("{CLI}: cannot clear pending entries in {CHANGED_FILE}: {err}");
        return Err(err.to_string());
    }

    Ok(new_changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Program, Session, Status};
    use std::sync::atomic::{AtomicU64, Ordering};

    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

    struct Dir(PathBuf);
    impl Dir {
        fn new(label: &str) -> Self {
            let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let p = std::env::temp_dir().join(format!(
                "rusterm-un-test-{label}-{}-{n}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&p);
            fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn ws(name: &str) -> Workspace {
        Workspace::new(
            name,
            vec![Session::new("~", None, Program::Shell, Status::Idle)],
        )
    }

    fn taken(name: &str, profile: &str, same: bool, is_self: bool) -> TakenWorkspace {
        TakenWorkspace {
            profile_name: profile.to_owned(),
            same_profile: same,
            name: name.to_owned(),
            is_self,
        }
    }

    #[test]
    fn given_name_rule_table() {
        let existing = vec![
            taken("Notes", "Default", true, false),
            taken("WorkApi", "Work", false, false),
            taken(&"z".repeat(70), "Default", true, true),
        ];
        // Free.
        assert_eq!(
            decide_workspace_given(&existing, "api", None).unwrap(),
            "api"
        );
        // Taken same profile, case-insensitive.
        assert_eq!(
            decide_workspace_given(&existing, "notes", None).unwrap_err(),
            "Another workspace is called “Notes”."
        );
        // Taken invisible char.
        assert_eq!(
            decide_workspace_given(&existing, "no\u{200b}tes", None).unwrap_err(),
            "Another workspace is called “Notes”."
        );
        // Taken other profile.
        assert_eq!(
            decide_workspace_given(&existing, "workapi", None).unwrap_err(),
            "A workspace in the profile “Work” is called “WorkApi”."
        );
        // Colon.
        assert_eq!(
            decide_workspace_given(&existing, "a:b", None).unwrap_err(),
            "A workspace name cannot have a colon."
        );
        // 64 bytes ok, 65 bytes refused.
        assert_eq!(
            decide_workspace_given(&existing, &"a".repeat(64), None).unwrap(),
            "a".repeat(64)
        );
        assert_eq!(
            decide_workspace_given(&existing, &"a".repeat(65), None).unwrap_err(),
            "This workspace name is too long."
        );
        // Self unchanged or case-only change works even when > 64 bytes.
        let long_self = "z".repeat(70);
        assert_eq!(
            decide_workspace_given(&existing, &long_self, Some(&long_self)).unwrap(),
            long_self
        );
        let upper_self = "Z".repeat(70);
        assert_eq!(
            decide_workspace_given(&existing, &upper_self, Some(&long_self)).unwrap(),
            upper_self
        );
    }

    #[test]
    fn auto_name_rule_table_handles_colons_utf8_and_taken_suffixes() {
        let existing = vec![
            taken("api", "Default", true, false),
            taken("api-2", "Default", true, false),
        ];
        assert_eq!(decide_workspace_auto(&existing, "api"), "api-3");
        assert_eq!(decide_workspace_auto(&existing, "API"), "API-3");
        assert_eq!(decide_workspace_auto(&existing, "a:b"), "a-b");
        assert_eq!(decide_workspace_auto(&existing, "   "), "home");
        // Multi-byte UTF-8 cut at char boundary within 64 bytes.
        let cjk = "中".repeat(30); // 90 bytes
        let got = decide_workspace_auto(&[], &cjk);
        assert!(got.len() <= 64);
        assert_eq!(got.len() % 3, 0);
        // Suffix fits inside 64 bytes.
        let taken_long = vec![taken(&got, "Default", true, false)];
        let got2 = decide_workspace_auto(&taken_long, &cjk);
        assert!(got2.len() <= 64);
        assert!(got2.ends_with("-2"));
    }

    #[test]
    fn match_unlisted_workspace_handles_colons_numbers_and_ambiguity() {
        let list = vec![ws("a-b"), ws("api-2")];
        assert_eq!(match_unlisted_workspace(&list, "a:b"), Some(0));
        assert_eq!(match_unlisted_workspace(&list, "api"), Some(1));
        assert_eq!(match_unlisted_workspace(&list, "unknown"), None);
        // Ambiguous numbered matches return None so a new workspace is created.
        let ambig = vec![ws("api-2"), ws("api-3")];
        assert_eq!(match_unlisted_workspace(&ambig, "api"), None);
    }

    #[test]
    fn interruption_at_each_write_recovers_cleanly_with_each_change_once() {
        for stop_at in [
            "before_backup",
            "before_list",
            "before_flush",
            "before_clear_pending",
        ] {
            let dir = Dir::new(stop_at);
            let file = dir.0.join("workspaces.json");
            let mut app = Rusterm::new(vec![ws("dup"), ws("dup")]);
            store::write(&file, &app.saved()).unwrap();
            let saver = Saver::new(file.clone(), Some(app.saved())).unwrap();

            let res = apply_first_start_repair_with(
                &mut app,
                Some(&file),
                Some(&saver),
                FLUSH_TIMEOUT,
                |pt| {
                    if pt == stop_at {
                        Err(io::Error::other("simulated crash"))
                    } else {
                        Ok(())
                    }
                },
            );
            assert!(res.is_err(), "{stop_at} should fail");
            drop(saver);

            // Next start recovers cleanly.
            let loaded = match store::load(&file) {
                store::Loaded::Saved(s) => s,
                other => panic!("unexpected loaded: {other:?}"),
            };
            let mut app2 = Rusterm::restored(&loaded, |p| p.display().to_string());
            let saver2 = Saver::new(file.clone(), Some(loaded)).unwrap();
            apply_first_start_repair(&mut app2, Some(&file), Some(&saver2));
            drop(saver2);

            let names: Vec<&str> = app2.workspaces.iter().map(|w| w.name.as_str()).collect();
            assert_eq!(names, vec!["dup", "dup-2"], "after {stop_at}");
            let (changed, corrupt) = load_changed_file(&names_changed_path(&file)).unwrap();
            assert!(!corrupt, "after {stop_at}");
            assert_eq!(changed.changes.len(), 1, "after {stop_at}: {changed:?}");
            assert!(!changed.changes[0].pending, "after {stop_at}");
        }
    }

    #[test]
    fn read_only_saver_none_keeps_old_names_and_writes_nothing() {
        let dir = Dir::new("readonly");
        let file = dir.0.join("workspaces.json");
        let mut app = Rusterm::new(vec![ws("dup"), ws("dup"), ws("a:b")]);
        store::write(&file, &app.saved()).unwrap();
        let before = fs::read(&file).unwrap();

        apply_first_start_repair(&mut app, Some(&file), None);

        let names: Vec<&str> = app.workspaces.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["dup", "dup", "a:b"]);
        assert_eq!(fs::read(&file).unwrap(), before);
        assert!(!names_changed_path(&file).exists());
        assert!(!dir.0.join("workspaces.before-unique-names.bak").exists());
    }

    #[test]
    fn copy_workspaces_and_close_workspace_tilde_pick_free_names() {
        let mut app = Rusterm::new(vec![ws("~")]);
        let mut work = crate::ProfileState::default();
        work.profile.id = "0123456789abcdef0123456789abcdef".to_owned();
        work.profile.name = "Work".to_owned();
        work.profile.source = crate::AuthSource::OAuth;
        let mut src_ws = ws("~");
        src_ws.folder = Some(PathBuf::from("/tmp/unique-copy-src"));
        work.workspaces.push(src_ws);
        app.profiles.push(work);

        // Close the only workspace in Default while Work already owns "~".
        app.close_workspace(0);
        assert_eq!(app.workspaces[0].name, "~-2");

        // Copy Work's "~" workspace into Default: gets "~-3" (not "~" or "~-2").
        assert_eq!(app.copy_workspaces(1, &[0]), 1);
        assert_eq!(app.workspaces[1].name, "~-3");
    }

    #[test]
    fn first_start_repair_preserves_tabs_conversations_pins_console_folders_and_order() {
        let dir = Dir::new("preserve");
        let file = dir.0.join("workspaces.json");
        let mut first_tab = Session::new("console", None, Program::Claude, Status::Idle);
        first_tab.tab_id = "tab-1".to_owned();
        first_tab.session_name = Some("boss".to_owned());
        first_tab.claude_session_id = Some("conv-123".to_owned());
        first_tab.pinned = true;
        let mut second_tab = Session::new("worker", None, Program::Shell, Status::Idle);
        second_tab.tab_id = "tab-2".to_owned();
        second_tab.session_name = Some("helper".to_owned());
        let mut w1 = Workspace::new("dup", vec![first_tab]);
        w1.folder = Some(PathBuf::from("/tmp/ws-one"));
        w1.pinned = true;
        w1.console_tab_id = Some("tab-1".to_owned());
        let mut w2 = Workspace::new("dup", vec![second_tab]);
        w2.folder = Some(PathBuf::from("/tmp/ws-two"));
        w2.console_tab_id = Some("tab-2".to_owned());
        let mut app = Rusterm::new(vec![w1, w2]);
        store::write(&file, &app.saved()).unwrap();
        let saver = Saver::new(file.clone(), Some(app.saved())).unwrap();

        apply_first_start_repair(&mut app, Some(&file), Some(&saver));
        drop(saver);

        assert_eq!(app.workspaces.len(), 2);
        assert_eq!(app.workspaces[0].name, "dup");
        assert_eq!(app.workspaces[1].name, "dup-2");
        assert!(app.workspaces[0].pinned);
        assert_eq!(
            app.workspaces[0].folder.as_deref(),
            Some(Path::new("/tmp/ws-one"))
        );
        assert_eq!(
            app.workspaces[1].folder.as_deref(),
            Some(Path::new("/tmp/ws-two"))
        );
        assert_eq!(app.workspaces[0].console_tab_id.as_deref(), Some("tab-1"));
        assert_eq!(app.workspaces[1].console_tab_id.as_deref(), Some("tab-2"));
        assert_eq!(app.workspaces[0].sessions[0].tab_id, "tab-1");
        assert_eq!(
            app.workspaces[0].sessions[0].session_name.as_deref(),
            Some("boss")
        );
        assert_eq!(
            app.workspaces[0].sessions[0].claude_session_id.as_deref(),
            Some("conv-123")
        );
        assert!(app.workspaces[0].sessions[0].pinned);
        assert_eq!(app.workspaces[1].sessions[0].tab_id, "tab-2");
        assert_eq!(
            app.workspaces[1].sessions[0].session_name.as_deref(),
            Some("helper")
        );
    }

    #[test]
    fn form_name_shown_follows_folder_with_free_number() {
        let mut form = crate::new_workspace::Form::default();
        form.folder = "/tmp/api".to_owned();
        let existing = vec![taken("api", "Default", true, false)];
        assert_eq!(form.name_shown(None, &existing), "api-2");
        form.name = Some("api".to_owned());
        // Once the user types a name explicitly, show what they typed.
        assert_eq!(form.name_shown(None, &existing), "api");
    }

    #[test]
    fn stale_pending_entry_whose_new_name_is_absent_is_dropped() {
        let dir = Dir::new("stale-pending");
        let file = dir.0.join("workspaces.json");
        // User renamed the duplicate by hand to "manual" before this start,
        // while "real-2" actually landed with its recorded tab id.
        let mut real_tab = Session::new("~", None, Program::Shell, Status::Idle);
        real_tab.tab_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_owned();
        let real_ws = Workspace::new("real-2", vec![real_tab]);
        let mut app = Rusterm::new(vec![ws("dup"), ws("manual"), ws("real"), real_ws]);
        store::write(&file, &app.saved()).unwrap();
        let saver = Saver::new(file.clone(), Some(app.saved())).unwrap();
        let pending_list = NamesChangedFile {
            version: CHANGED_VERSION,
            changes: vec![
                NameChange {
                    kind: ChangeKind::Workspace,
                    profile: "Default".to_owned(),
                    tab_id: None,
                    old: "dup".to_owned(),
                    new: "dup-2".to_owned(),
                    why: ChangeReason::Taken,
                    pending: true,
                    pending_workspace_tabs: vec!["bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb".to_owned()],
                },
                NameChange {
                    kind: ChangeKind::Workspace,
                    profile: "Default".to_owned(),
                    tab_id: None,
                    old: "real".to_owned(),
                    new: "real-2".to_owned(),
                    why: ChangeReason::Taken,
                    pending: true,
                    pending_workspace_tabs: vec!["aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_owned()],
                },
                NameChange {
                    kind: ChangeKind::Tab,
                    profile: "Default".to_owned(),
                    tab_id: Some("tab-9".to_owned()),
                    old: "x".to_owned(),
                    new: "real:x".to_owned(),
                    why: ChangeReason::Taken,
                    pending: true,
                    pending_workspace_tabs: Vec::new(),
                },
            ],
        };
        write_json_atomic(&names_changed_path(&file), &pending_list).unwrap();

        apply_first_start_repair(&mut app, Some(&file), Some(&saver));
        drop(saver);

        let (changed, corrupt) = load_changed_file(&names_changed_path(&file)).unwrap();
        assert!(!corrupt);
        // Stale `dup -> dup-2` dropped; real `real -> real-2` cleared (and proof removed); tab left pending.
        assert_eq!(changed.changes.len(), 2, "{changed:?}");
        assert_eq!(changed.changes[0].new, "real-2");
        assert!(!changed.changes[0].pending);
        assert!(changed.changes[0].pending_workspace_tabs.is_empty());
        assert_eq!(changed.changes[1].kind, ChangeKind::Tab);
        assert!(changed.changes[1].pending);
    }

    #[test]
    fn flush_timeout_reverts_memory_while_late_flush_writes_file_and_next_start_reconciles() {
        let dir = Dir::new("timeout-late-flush");
        let file = dir.0.join("workspaces.json");
        let mut app = Rusterm::new(vec![ws("dup"), ws("dup")]);
        store::write(&file, &app.saved()).unwrap();

        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let write_file = file.clone();
        let saver = Saver::writing(
            Duration::from_millis(5),
            Duration::from_millis(10),
            Some(app.saved()),
            move |saved| {
                let _ = started_tx.send(());
                let _ = release_rx.recv();
                store::write(&write_file, saved)
            },
        )
        .unwrap();

        let res = apply_first_start_repair_with(
            &mut app,
            Some(&file),
            Some(&saver),
            Duration::from_millis(40),
            |_| Ok(()),
        );
        assert!(res.is_err());
        assert!(res.unwrap_err().contains("flush timed out"));
        // Make sure the saver thread really entered the blocked write.
        started_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Right after timeout: window reverted to old names, file still has old
        // names, list still has `pending: true`.
        let mem_names: Vec<&str> = app.workspaces.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(mem_names, vec!["dup", "dup"]);
        let disk_during = match store::load(&file) {
            store::Loaded::Saved(s) => s,
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(disk_during.workspaces[1].name, "dup");
        let (list_during, _) = load_changed_file(&names_changed_path(&file)).unwrap();
        assert_eq!(list_during.changes.len(), 1);
        assert!(list_during.changes[0].pending);

        // Now release the blocked write: the saver writes the new names anyway.
        let _ = release_tx.send(());
        drop(saver);
        let disk_after = match store::load(&file) {
            store::Loaded::Saved(s) => s,
            other => panic!("unexpected: {other:?}"),
        };
        assert_eq!(disk_after.workspaces[0].name, "dup");
        assert_eq!(disk_after.workspaces[1].name, "dup-2");
        // Window in memory still had old names; list still has pending: true.
        let (list_after, _) = load_changed_file(&names_changed_path(&file)).unwrap();
        assert_eq!(list_after.changes.len(), 1);
        assert!(list_after.changes[0].pending);

        // Next start sees the flushed new names, keeps the single entry, and
        // clears `pending`.
        let mut app2 = Rusterm::restored(&disk_after, |p| p.display().to_string());
        let saver2 = Saver::new(file.clone(), Some(disk_after)).unwrap();
        apply_first_start_repair(&mut app2, Some(&file), Some(&saver2));
        drop(saver2);
        let (list_final, _) = load_changed_file(&names_changed_path(&file)).unwrap();
        assert_eq!(list_final.changes.len(), 1);
        assert!(!list_final.changes[0].pending);
    }

    #[test]
    fn match_unlisted_workspace_prefers_exact_original_name_with_colon() {
        let list = vec![ws("a:b"), ws("a-b")];
        assert_eq!(match_unlisted_workspace(&list, "a:b"), Some(0));
        assert_eq!(match_unlisted_workspace(&list, "a-b"), Some(1));
    }

    #[test]
    fn auto_name_trims_after_cut_before_checking_taken() {
        let base = "a".repeat(60);
        let existing = vec![taken(&base, "Default", true, false)];
        let wished = format!("{base}     z");
        let got = decide_workspace_auto(&existing, &wished);
        assert_eq!(got.trim(), got);
        assert_ne!(
            got.trim(),
            base,
            "trimmed result collided with existing workspace: {got:?}"
        );
        assert_eq!(got, format!("{base}-2"));

        // Also when cutting for the `-2` suffix leaves trailing whitespace.
        let stem58 = "b".repeat(58);
        let spaced = format!("{stem58}    cccccc");
        let first = decide_workspace_auto(&[], &spaced);
        assert_eq!(first.trim(), first);
        let got2 = decide_workspace_auto(&[taken(&first, "Default", true, false)], &spaced);
        assert_eq!(got2.trim(), got2);
        assert!(
            !got2.ends_with(" -2"),
            "unexpected space before suffix: {got2:?}"
        );
        assert!(got2.len() <= WORKSPACE_LIMIT);
    }

    #[test]
    fn unreadable_names_changed_keeps_file_and_renames_nothing() {
        let dir = Dir::new("unreadable-list");
        let file = dir.0.join("workspaces.json");
        let mut app = Rusterm::new(vec![ws("dup"), ws("dup")]);
        store::write(&file, &app.saved()).unwrap();
        let saver = Saver::new(file.clone(), Some(app.saved())).unwrap();

        // A directory at `names-changed.json` yields a non-NotFound read error
        // reliably across users (even root).
        let changed_path = names_changed_path(&file);
        fs::create_dir(&changed_path).unwrap();

        let res = apply_first_start_repair_with(
            &mut app,
            Some(&file),
            Some(&saver),
            FLUSH_TIMEOUT,
            |_| Ok(()),
        );
        assert!(res.is_err(), "expected read error to fail repair");
        assert!(
            res.unwrap_err().contains("directory") || changed_path.is_dir(),
            "must fail while reading, before touching names-changed.json"
        );
        let names: Vec<&str> = app.workspaces.iter().map(|w| w.name.as_str()).collect();
        assert_eq!(names, vec!["dup", "dup"]);
        assert!(changed_path.is_dir(), "existing entry must be left alone");
        assert!(
            !dir.0.join("names-changed.json.bad").exists(),
            "read error must not be treated as corrupt"
        );
        // Also verify `load_changed_file` returns Err (not Ok((default, false))).
        let load_err = load_changed_file(&changed_path).expect_err("must return Err");
        assert_ne!(load_err.kind(), io::ErrorKind::NotFound);

        // And with an unreadable regular file (mode 0000) for non-root users,
        // the file bytes stay untouched and no repair happens.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // SAFETY: `geteuid` has no preconditions.
            if unsafe { libc::geteuid() } != 0 {
                fs::remove_dir(&changed_path).unwrap();
                let original = b"{\"version\":1,\"changes\":[{\"kind\":\"workspace\",\"profile\":\"Default\",\"old\":\"x\",\"new\":\"x-2\",\"why\":\"taken\"}]}";
                fs::write(&changed_path, original).unwrap();
                fs::set_permissions(&changed_path, fs::Permissions::from_mode(0o000)).unwrap();

                let res2 = apply_first_start_repair_with(
                    &mut app,
                    Some(&file),
                    Some(&saver),
                    FLUSH_TIMEOUT,
                    |_| Ok(()),
                );
                assert!(res2.is_err(), "expected PermissionDenied to fail repair");
                let names2: Vec<&str> = app.workspaces.iter().map(|w| w.name.as_str()).collect();
                assert_eq!(names2, vec!["dup", "dup"]);
                assert!(!dir.0.join("names-changed.json.bad").exists());

                fs::set_permissions(&changed_path, fs::Permissions::from_mode(0o600)).unwrap();
                assert_eq!(fs::read(&changed_path).unwrap(), original);
            }
        }
        drop(saver);
    }

    #[test]
    fn pending_entry_with_new_name_taken_by_another_workspace_or_no_proof_is_dropped() {
        let dir = Dir::new("pending-proof");
        let file = dir.0.join("workspaces.json");
        let mut t1 = Session::new("a", None, Program::Shell, Status::Idle);
        t1.tab_id = "11111111-1111-4111-8111-111111111111".to_owned();
        let mut t_other = Session::new("b", None, Program::Shell, Status::Idle);
        t_other.tab_id = "22222222-2222-4222-8222-222222222222".to_owned();
        let mut app = Rusterm::new(vec![
            Workspace::new("dup", vec![t1]),
            Workspace::new("dup-2", vec![t_other]),
        ]);
        store::write(&file, &app.saved()).unwrap();
        let saver = Saver::new(file.clone(), Some(app.saved())).unwrap();

        // A pending entry for `dup -> dup-2` without matching tab proof must
        // be dropped even though a different workspace now has the name `dup-2`.
        let list = json_pending_list(&[
            serde_json::json!({
                "kind": "workspace",
                "profile": "Default",
                "old": "dup",
                "new": "dup-2",
                "why": "taken",
                "pending": true,
                "pending_workspace_tabs": ["11111111-1111-4111-8111-111111111111"]
            }),
            serde_json::json!({
                "kind": "workspace",
                "profile": "Default",
                "old": "old",
                "new": "dup-2",
                "why": "taken",
                "pending": true
            }),
        ]);
        fs::write(
            names_changed_path(&file),
            serde_json::to_vec(&list).unwrap(),
        )
        .unwrap();

        apply_first_start_repair(&mut app, Some(&file), Some(&saver));
        drop(saver);

        let (after, corrupt) = load_changed_file(&names_changed_path(&file)).unwrap();
        assert!(!corrupt);
        assert!(
            after.changes.is_empty(),
            "doubtful pending entries must be dropped: {after:?}"
        );
    }

    #[test]
    fn pending_entry_with_split_or_ambiguous_tab_proof_is_dropped() {
        let dir = Dir::new("pending-strict-proof");
        let file = dir.0.join("workspaces.json");
        let mk_tab = |id: &str| {
            let mut s = Session::new("a", None, Program::Shell, Status::Idle);
            s.tab_id = id.to_owned();
            s
        };
        let t1 = "11111111-1111-4111-8111-111111111111";
        let t2 = "22222222-2222-4222-8222-222222222222";
        let t3 = "33333333-3333-4333-8333-333333333333";
        let t4 = "44444444-4444-4444-8444-444444444444";

        // Split case: original second `dup` had [t1, t2]. Now `dup-2` holds [t1]
        // and `dup-3` holds [t2]. Neither fits all recorded tab ids, so both drop.
        let mut app = Rusterm::new(vec![
            Workspace::new("dup", vec![mk_tab(t4)]),
            Workspace::new("dup-2", vec![mk_tab(t1)]),
            Workspace::new("dup-3", vec![mk_tab(t2)]),
            Workspace::new("exact-2", vec![mk_tab(t3), mk_tab(t4)]),
        ]);
        // Exact single match (recorded [t3], workspace also holds extra t4) stays.
        let mut exact_app = Rusterm::new(vec![
            Workspace::new("exact", vec![mk_tab(t1)]),
            Workspace::new("exact-2", vec![mk_tab(t3), mk_tab(t4)]),
        ]);
        store::write(&file, &app.saved()).unwrap();
        let saver = Saver::new(file.clone(), Some(app.saved())).unwrap();
        let list = json_pending_list(&[
            serde_json::json!({
                "kind": "workspace",
                "profile": "Default",
                "old": "dup",
                "new": "dup-2",
                "why": "taken",
                "pending": true,
                "pending_workspace_tabs": [t1, t2]
            }),
            serde_json::json!({
                "kind": "workspace",
                "profile": "Default",
                "old": "dup",
                "new": "dup-3",
                "why": "taken",
                "pending": true,
                "pending_workspace_tabs": [t1, t2]
            }),
        ]);
        fs::write(
            names_changed_path(&file),
            serde_json::to_vec(&list).unwrap(),
        )
        .unwrap();
        apply_first_start_repair(&mut app, Some(&file), Some(&saver));
        drop(saver);
        let (after, _) = load_changed_file(&names_changed_path(&file)).unwrap();
        assert!(
            after.changes.is_empty(),
            "split tab proofs must drop both entries: {after:?}"
        );

        // Exact single match where all recorded tabs are present stays and clears pending.
        let file2 = dir.0.join("workspaces-exact.json");
        store::write(&file2, &exact_app.saved()).unwrap();
        let saver2 = Saver::new(file2.clone(), Some(exact_app.saved())).unwrap();
        let list2 = json_pending_list(&[serde_json::json!({
            "kind": "workspace",
            "profile": "Default",
            "old": "exact",
            "new": "exact-2",
            "why": "taken",
            "pending": true,
            "pending_workspace_tabs": [t3]
        })]);
        fs::write(
            names_changed_path(&file2),
            serde_json::to_vec(&list2).unwrap(),
        )
        .unwrap();
        apply_first_start_repair(&mut exact_app, Some(&file2), Some(&saver2));
        drop(saver2);
        let (after2, _) = load_changed_file(&names_changed_path(&file2)).unwrap();
        assert_eq!(after2.changes.len(), 1);
        assert!(!after2.changes[0].pending);
        assert_eq!(after2.changes[0].new, "exact-2");

        // Ambiguous case: two workspaces in the matching profile both fit [t3] -> dropped.
        let mut amb_app = Rusterm::new(vec![
            Workspace::new("amb-2", vec![mk_tab(t3)]),
            Workspace::new("amb-2", vec![mk_tab(t3)]),
        ]);
        let mut amb_changes = vec![NameChange {
            kind: ChangeKind::Workspace,
            profile: "Default".to_owned(),
            old: "amb".to_owned(),
            new: "amb-2".to_owned(),
            why: ChangeReason::Taken,
            tab_id: None,
            pending: true,
            pending_workspace_tabs: vec![t3.to_owned()],
        }];
        reconcile_pending_entries(&mut amb_changes, &amb_app);
        assert!(
            amb_changes.is_empty(),
            "ambiguous matching workspaces must drop pending entry: {amb_changes:?}"
        );
        let _ = &mut amb_app;
    }

    fn json_pending_list(entries: &[serde_json::Value]) -> serde_json::Value {
        serde_json::json!({
            "version": CHANGED_VERSION,
            "changes": entries,
        })
    }
}
