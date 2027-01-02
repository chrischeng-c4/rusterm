//! The control commands that start a shell or make a worktree: `tab open`,
//! `ws create` and `tab reopen`. The window checks the command, a thread asks
//! the disk, git and `rustermd`, and the window adds the tab. The rules are in
//! `docs/window-and-rustermd.md`.

use std::path::{Path, PathBuf};
use std::rc::Rc;

use serde_json::{json, Value};
use weave_desktop::Sender;

use crate::control::Call;
use crate::daemon::SessionInfo;
use crate::later::{in_profile, OnWindow, Reply};
use crate::profiles::Binding;
use crate::sessions::{Asker, NoShell, Sessions, Tab};
use crate::window_transport::said_no;
use crate::{
    canonical_or_self, discover, expand_dir_path, git_head, has_not_started, requested_layout,
    resolve_request_workspace_index, rpc_workspace_update, rpc_workspace_update_inner, show,
    tab_id, unique_names, with_kinds, workspace_info_json, Rusterm, Session, SessionId, Shared,
    Workspace,
};

type Shell = Option<Result<SessionInfo, String>>;

/// The error of a time-out while there is no tab yet.
const NO_TAB_YET: &str = "no tab was made yet, and a shell that is still on its way is closed. \
    Check `tab list` before you try again: a second try can make a second tab";

/// Closes a shell that no tab is going to have.
fn unused<E>(sessions: &Sessions, shell: &Option<Result<SessionInfo, E>>) {
    if let Some(Ok(info)) = shell {
        sessions.close_unused(info.id);
    }
}

/// Why a closed tab that is opened again has no shell.
enum Missing {
    /// It would be the same the next time.
    Known(NoShell),
    /// Nobody knows whether there is one.
    Unknown(String),
}

/// A new tab with the shell that was asked for. A window without `rustermd`
/// starts it here. An error leaves nothing behind.
fn new_tab(
    sessions: &Sessions,
    shell: Shell,
    id: &str,
    folder: Option<&Path>,
    workspace: &str,
    visible: bool,
    binding: &Binding,
) -> Result<Session, String> {
    match shell {
        Some(shell) => {
            let shell = shell?;
            let mut tab = sessions.attach_spawned(id, folder, Ok(shell));
            tab.auth_source = binding.auth_source;
            Ok(tab)
        }
        None => {
            let tab = sessions.start_in(id, folder, Some(workspace), visible, binding);
            let number = tab.live.ok_or("failed to assign session id")?;
            if let Some(Tab::Failed(error)) = sessions.tab(number) {
                sessions.close(number);
                return Err(error.to_string());
            }
            Ok(tab)
        }
    }
}

struct Open {
    /// The workspace, wherever it is by the third step.
    workspace: u64,
    tab_id: String,
    binding: Binding,
    layout: discover::WorktreeLayout,
    cwd: Option<String>,
    workspace_folder: Option<PathBuf>,
    home: Option<PathBuf>,
    worktree: Option<String>,
    branch: Option<String>,
    base: Option<String>,
    focus: bool,
    reuse: bool,
    cmd: Option<String>,
    /// `--session-name`, which was checked.
    name: Option<String>,
    /// Whether this tab's agent runs read-only (`--role reviewer`, #515).
    read_only: bool,
    /// Agent launched read-only (used to clear `read_only_launch` when Codex exits).
    read_only_agent: Option<crate::agent_catalog::AgentKind>,
}

/// What the thread of `tab open` found.
struct Found {
    cwd: Option<PathBuf>,
    shell: Shell,
    /// The worktree that is there now, for an error.
    made: Option<String>,
}

pub(crate) fn tab_open(
    (state, _): Shared,
    sessions: &Rc<Sessions>,
    params: &Value,
    call: &Call,
) -> Result<Reply, String> {
    let (ws_idx, key, ws_name, ws_folder, layout) = state.with(|rusterm| {
        let idx = resolve_request_workspace_index(rusterm, params)?;
        let ws = &rusterm.workspaces[idx];
        Ok::<_, String>((
            idx,
            ws.key.number(),
            ws.name.clone(),
            ws.folder.clone(),
            ws.worktree_layout,
        ))
    })?;
    let mut binding = state.with(|h| h.profile.binding());
    if let Some(source) = params.get("auth_source") {
        binding.auth_source =
            serde_json::from_value(source.clone()).map_err(|_| "Invalid auth_source")?;
        if !binding.valid() {
            return Err("Invalid source for this profile".into());
        }
    }
    let text = |name: &str| {
        let value = params.get(name).and_then(Value::as_str);
        value.filter(|s| !s.is_empty()).map(str::to_owned)
    };
    let flag = |name: &str, default| params.get(name).and_then(Value::as_bool).unwrap_or(default);
    let open = Open {
        workspace: key,
        tab_id: tab_id::new(),
        binding,
        layout,
        cwd: text("cwd").filter(|s| !s.trim().is_empty()),
        workspace_folder: ws_folder,
        home: sessions.home().map(Path::to_path_buf),
        worktree: text("worktree"),
        branch: text("branch"),
        base: text("base"),
        focus: flag("focus", true),
        reuse: flag("reuse_existing", false),
        cmd: text("cmd"),
        // Checked before a worktree or a tab is made.
        name: text("session_name")
            .map(|name| crate::pane_name::checked(&name))
            .transpose()?,
        read_only: flag("read_only", false),
        read_only_agent: text("read_only_agent")
            .and_then(|name| crate::agent_catalog::AgentKind::parse(&name)),
    };
    // The folders of the tabs that could be used again. To resolve them asks
    // the disk, so the thread does it.
    let tabs: Vec<PathBuf> = match open.reuse {
        true => state.with(|h| {
            let tabs = h.workspaces[ws_idx].sessions.iter();
            tabs.filter(|s| s.tty_parent.is_none() && s.auth_source == open.binding.auth_source)
                .filter_map(|s| folder_of(sessions, s))
                .collect()
        }),
        false => Vec::new(),
    };
    let asker = sessions.asker(&open.tab_id, &ws_name, &open.binding);
    let counted = sessions.shell_on_the_way();
    call.exists(NO_TAB_YET);
    Ok(Reply::Then(Box::new(move |call| {
        let mut open = open;
        let found = look_and_start(&mut open, tabs, asker, call);
        Box::new(move |shared, sessions, call| {
            drop(counted);
            add_tab(shared, sessions, open, found, call)
        })
    })))
}

fn folder_of(sessions: &Sessions, tab: &Session) -> Option<PathBuf> {
    let live = tab.live.and_then(|id| sessions.live(id));
    live.map(|live| live.folder()).or_else(|| tab.path.clone())
}

/// The second step: the shell to use, the folder, git, the look for a tab that
/// can be used again, and the start.
fn look_and_start(
    open: &mut Open,
    tabs: Vec<PathBuf>,
    asker: Option<Asker>,
    call: &Call,
) -> Result<Found, String> {
    // Before a worktree is made: without a shell to use, it would be left.
    let ready = asker.map(Asker::ready).transpose()?;
    if call.timed_out() {
        return Err(NO_TAB_YET.to_owned());
    }
    let home = open.home.as_deref();
    let base = open.workspace_folder.as_deref().or(home);
    let mut cwd = match &open.cwd {
        Some(raw) => Some(expand_dir_path(raw, home, base)?),
        None => open
            .workspace_folder
            .as_deref()
            .map(canonical_or_self)
            .or_else(|| home.map(canonical_or_self)),
    };
    let mut left = None;
    if let Some(name) = &open.worktree {
        let repo = cwd
            .as_deref()
            .ok_or("cannot create worktree without a workspace or cwd path")?;
        let branch = open.branch.as_deref().unwrap_or(name);
        if let Ok((base, place)) = discover::worktree_target(repo, name, open.layout) {
            let (path, repo) = (place.display(), repo.display());
            call.exists(
                match discover::is_there_but_new(&base, &place, open.branch.as_deref()) {
                    true => format!(
                        "the worktree {path} is there. The call waits because a worktree of this \
                         repository is being made; {NO_TAB_YET}"
                    ),
                    false => format!(
                        "git still works on the worktree {path} (branch {branch}); `git worktree \
                         list` in {repo} shows it. Check `tab list` before you try again: a second \
                         try can make a second tab"
                    ),
                },
            );
        }
        let made = discover::ensure_worktree(
            repo,
            name,
            open.branch.as_deref(),
            open.base.as_deref(),
            open.layout,
        )?;
        let there = format!("worktree {} with branch {branch} is there", made.display());
        call.exists(format!("the {there}. {NO_TAB_YET}"));
        cwd = Some(made);
        left = Some(there);
    }
    let there = cwd
        .as_ref()
        .is_some_and(|want| tabs.iter().any(|tab| canonical_or_self(tab) == *want));
    let shell = match ready {
        Some(ready) if !there && !call.timed_out() => Some(ready.ask(cwd.as_deref(), None)),
        _ => None,
    };
    Ok(Found {
        cwd,
        shell,
        made: left,
    })
}

/// The third step of `tab open`.
fn add_tab(
    shared: Shared,
    sessions: &Rc<Sessions>,
    open: Open,
    found: Result<Found, String>,
    call: &Call,
) -> Result<Reply, String> {
    let Found { cwd, shell, made } = found?;
    let named = |why: String| match &made {
        Some(there) => format!("{why}. The {there}"),
        None => why,
    };
    let Some(profile) = shared.0.with(|h| h.profile_of_workspace(open.workspace)) else {
        unused(sessions, &shell);
        return Err(named(
            "the workspace was closed meanwhile; no tab was opened".to_owned(),
        ));
    };
    if call.timed_out() {
        unused(sessions, &shell);
        return Err(NO_TAB_YET.to_owned());
    }
    let worktree = made.clone();
    in_profile(shared, sessions, profile, move || {
        add_tab_here(shared, sessions, open, cwd, shell, worktree, call)
    })
    .map_err(named)
}

/// With the profile of the workspace as the one that is looked at.
fn add_tab_here(
    shared: Shared,
    sessions: &Rc<Sessions>,
    open: Open,
    cwd: Option<PathBuf>,
    shell: Shell,
    made: Option<String>,
    call: &Call,
) -> Result<Reply, String> {
    let (state, set_state) = shared;
    let (ws_idx, ws_name) = state
        .with(|h| {
            let idx = h.workspace_of(open.workspace)?;
            Some((idx, h.workspaces[idx].name.clone()))
        })
        .ok_or("the workspace was closed meanwhile; no tab was opened")?;
    if let Some(want) = cwd.as_deref().filter(|_| open.reuse) {
        if let Some(existing) = state.with(|h| reusable(h, sessions, &open, ws_idx, want)) {
            unused(sessions, &shell);
            return use_again(shared, sessions, open, existing, want.to_owned(), call);
        }
    }
    if shell.is_none() && sessions.has_daemon() {
        // The tab that was going to be used again has gone meanwhile.
        let mut open = open;
        let asker = sessions.asker(&open.tab_id, &ws_name, &open.binding);
        (open.cwd, open.worktree) = (None, None);
        let counted = sessions.shell_on_the_way();
        return Ok(Reply::Then(Box::new(move |call| {
            let ready = asker.map(Asker::ready).transpose();
            let found = ready.map(|ready| {
                let ready = ready.filter(|_| !call.timed_out());
                let shell = ready.map(|ready| ready.ask(cwd.as_deref(), None));
                Found { cwd, shell, made }
            });
            Box::new(move |shared, sessions, call| {
                drop(counted);
                add_tab(shared, sessions, open, found, call)
            })
        })));
    }
    // A dialog that is open keeps the keyboard and what is shown behind it.
    let focus = open.focus && !state.with(Rusterm::has_modal_open);
    let mut tab = new_tab(
        sessions,
        shell,
        &open.tab_id,
        cwd.as_deref(),
        &ws_name,
        focus,
        &open.binding,
    )?;
    tab.read_only = open.read_only;
    tab.read_only_launch = open.read_only;
    tab.read_only_agent = open.read_only.then_some(open.read_only_agent).flatten();
    let number = tab.live.ok_or("failed to assign session id")?;
    let folder = tab.folder.clone();
    let path = tab.path.as_ref().map(|p| p.to_string_lossy().into_owned());
    let branch = tab.branch.clone();

    let mut index = 0;
    if focus {
        show(set_state, &Some(Rc::clone(sessions)), |rusterm| {
            let seq = rusterm.next_activity_seq();
            tab.last_active_seq = seq;
            if let Some(ws) = rusterm.workspaces.get_mut(ws_idx) {
                ws.last_active_seq = seq;
                let pushed = ws.sessions.len();
                ws.sessions.push(tab);
                ws.selected = pushed;
                ws.apply_tab_sort();
                index = ws.selected;
                rusterm.selected = ws_idx;
            }
            rusterm.apply_workspace_sort();
        });
        sessions.show(Some(number));
    } else {
        let mut shown = None;
        set_state.update(|rusterm| {
            let seq = rusterm.next_activity_seq();
            tab.last_active_seq = seq;
            if let Some(ws) = rusterm.workspaces.get_mut(ws_idx) {
                ws.last_active_seq = seq;
                let pushed = ws.sessions.len();
                ws.sessions.push(tab);
                index = ws.apply_tab_sort_tracking(Some(pushed)).unwrap_or(pushed);
            }
            rusterm.apply_workspace_sort();
            shown = rusterm.shown_live();
        });
        sessions.show(shown);
    }

    let mut answer = json!({
        "session_id": number,
        "workspace": ws_name,
        "profile_id": open.binding.profile_id,
        "auth_source": open.binding.auth_source,
        "index": index,
        "folder": folder,
        "path": path,
        "branch": branch,
        "reused": false,
    });
    name_tab(shared, &open, &open.tab_id, &mut answer);
    type_then_answer(sessions, open.cmd, Some(number), answer, call)
}

/// Types the line of `--cmd` into the queue of the tab. The answer comes when
/// it is written.
fn type_then_answer(
    sessions: &Sessions,
    cmd: Option<String>,
    number: Option<SessionId>,
    answer: Value,
    call: &Call,
) -> Result<Reply, String> {
    let live = number.and_then(|id| Some((id, sessions.live(id)?)));
    let (Some(cmd), Some((id, live))) = (cmd, live) else {
        return Ok(Reply::Now(answer));
    };
    // The tab stays without its line, so a second try makes a second tab.
    let without = {
        let call = call.clone();
        move |why: &str| {
            call.is_in_doubt();
            format!("{why}. But the tab is open as session {id}")
        }
    };
    let written = match live.type_line(format!("{cmd}\r")) {
        Ok(written) => written,
        // It is not in the queue, and the tab was there before.
        Err(why) if answer["reused"] == true => return Err(why),
        Err(why) => return Err(without(&why)),
    };
    call.exists(format!(
        "the tab is open as session {}, and the line of --cmd is still on its way into it. A \
         second try can make a second tab",
        id
    ));
    Ok(Reply::Later(Box::new(move |_| match written.recv() {
        Ok(true) => Ok(answer),
        _ => Err(without(
            "failed to write to terminal: nobody knows whether the line of --cmd was typed",
        )),
    })))
}

/// The tab that `tab open --reuse` takes.
struct Reused {
    live: Option<SessionId>,
    tab_id: String,
    name: String,
    /// Its conversation is still to be resumed in it.
    resumes: bool,
}

fn reusable(
    rusterm: &Rusterm,
    sessions: &Sessions,
    open: &Open,
    ws_idx: usize,
    want: &Path,
) -> Option<Reused> {
    let ws = rusterm.workspaces.get(ws_idx)?;
    let mut all = ws.sessions.iter().filter_map(|s| {
        if s.tty_parent.is_some() || s.auth_source != open.binding.auth_source {
            return None;
        }
        let tab_path = canonical_or_self(&folder_of(sessions, s)?);
        (tab_path == want).then(|| Reused {
            live: s.live,
            tab_id: s.tab_id.clone(),
            name: s.display_name().to_owned(),
            resumes: s.has_conversation() && (s.live.is_none() || s.starting.is_some()),
        })
    });
    // One that runs comes first.
    let first = all.next()?;
    if first.resumes {
        return all.find(|tab| !tab.resumes).or(Some(first));
    }
    Some(first)
}

fn use_again(
    shared: Shared,
    sessions: &Rc<Sessions>,
    open: Open,
    existing: Reused,
    want: PathBuf,
    call: &Call,
) -> Result<Reply, String> {
    let (state, set_state) = shared;
    if existing.resumes && open.cmd.is_some() {
        return Err(format!(
            "{}. It resumes a Claude conversation, so --cmd is not typed into it",
            has_not_started(&existing.name)
        ));
    }
    if existing.live.is_none() {
        // A conversation is resumed as when its tab is shown, never with a
        // plain shell. It is not started twice.
        set_state.update(|h| h.start_tab(&existing.tab_id, None, sessions));
        // Its number comes later.
        let waits = !existing.resumes
            && state.with(|h| {
                let tabs = h.workspaces.iter().flat_map(|w| &w.sessions);
                let mut same = tabs.filter(|tab| tab.tab_id == existing.tab_id);
                same.any(|tab| tab.live.is_none())
            });
        if waits {
            call.exists("the tab is there and its shell is starting; it stays");
            let tab_id = existing.tab_id.clone();
            return Ok(Reply::WithShell(
                existing.tab_id.clone(),
                Box::new(move |shared, sessions, call| {
                    let profile = shared
                        .0
                        .with(|h| h.profile_of_tab(&tab_id))
                        .ok_or("the tab was closed while its shell started")?;
                    in_profile(shared, sessions, profile, || {
                        answer_again(shared, sessions, open, existing, want, call)
                    })
                }),
            ));
        }
    }
    answer_again(shared, sessions, open, existing, want, call)
}

/// Names the pane of the tab `tab_id` as `tab open` was asked, and says so in
/// its answer.
fn name_tab((state, set_state): Shared, open: &Open, tab_id: &str, answer: &mut Value) {
    let Some(name) = &open.name else {
        return;
    };
    let place = state.with(|h| {
        h.workspaces.iter().enumerate().find_map(|(w, ws)| {
            let t = ws.sessions.iter().position(|s| s.tab_id == tab_id)?;
            Some((w, t))
        })
    });
    if let Some((ws_idx, tab_idx)) = place {
        set_state.update(|h| h.name_pane_at(ws_idx, tab_idx, name));
        answer["session_name"] = json!(name);
    }
}

/// Shows the tab that is used again, if wanted, and answers with it.
fn answer_again(
    (state, set_state): Shared,
    sessions: &Rc<Sessions>,
    open: Open,
    existing: Reused,
    want: PathBuf,
    call: &Call,
) -> Result<Reply, String> {
    let (ws_idx, tab_idx, number) = state
        .with(|h| {
            h.workspaces.iter().enumerate().find_map(|(w, ws)| {
                let t = ws
                    .sessions
                    .iter()
                    .position(|s| s.tab_id == existing.tab_id)?;
                Some((w, t, ws.sessions[t].live))
            })
        })
        .ok_or("the tab was closed while its shell started")?;
    if let Some(Tab::Failed(error)) = number.and_then(|id| sessions.tab(id)) {
        return Err(error.to_string());
    }
    let ws_name = state.with(|h| h.workspaces[ws_idx].name.clone());
    let mut index = tab_idx;
    if open.focus && !state.with(Rusterm::has_modal_open) {
        show(set_state, &Some(Rc::clone(sessions)), |rusterm| {
            let seq = rusterm.next_activity_seq();
            rusterm.selected = ws_idx;
            if let Some(ws) = rusterm.workspaces.get_mut(ws_idx) {
                ws.selected = tab_idx;
                ws.last_active_seq = seq;
                if let Some(s) = ws.sessions.get_mut(tab_idx) {
                    s.last_active_seq = seq;
                }
                ws.apply_tab_sort();
                index = ws.selected;
            }
            rusterm.apply_workspace_sort();
        });
        sessions.show(number);
    } else {
        sessions.show(state.with(Rusterm::shown_live));
    }
    let live = number.and_then(|id| sessions.live(id));
    let (folder, path, branch) = match live {
        Some(live) => {
            let p = live.folder();
            (sessions.shown_folder(&p), Some(p), live.branch())
        }
        None => (
            sessions.shown_folder(&want),
            Some(want.clone()),
            git_head::branch_for(&want),
        ),
    };
    let mut answer = json!({
        "session_id": number,
        "tab_id": existing.tab_id,
        "name": existing.name,
        "workspace": ws_name,
        "profile_id": open.binding.profile_id,
        "auth_source": open.binding.auth_source,
        "index": index,
        "folder": folder,
        "path": path.as_ref().map(|p| p.to_string_lossy().into_owned()),
        "branch": branch,
        "reused": true,
    });
    name_tab((state, set_state), &open, &existing.tab_id, &mut answer);
    type_then_answer(sessions, open.cmd, number, answer, call)
}

struct Create {
    profile: String,
    tab_id: String,
    binding: Binding,
    layout: Option<discover::WorktreeLayout>,
    explicit_name: bool,
    select: bool,
}

/// What the thread of `ws create` found.
struct Made {
    folder: PathBuf,
    layout: discover::WorktreeLayout,
    name: String,
    shell: Shell,
}

pub(crate) fn workspace_create(
    (state, _): Shared,
    sessions: &Rc<Sessions>,
    params: &Value,
    call: &Call,
) -> Result<Reply, String> {
    let layout = requested_layout(params)?;
    let folder = params
        .get("folder")
        .and_then(Value::as_str)
        .ok_or("missing required parameter 'folder'")?
        .to_owned();
    let explicit_name = params
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if let Some(ref raw) = explicit_name {
        state.with(|rusterm| {
            let taken = unique_names::taken_workspaces(rusterm, rusterm.profile_index, None);
            unique_names::decide_workspace_given(&taken, raw, None)
        })?;
    }
    let name = explicit_name
        .as_deref()
        .map(|custom| custom.replace(char::is_control, "?"));
    let has_explicit_name = explicit_name.is_some();
    let create = Create {
        profile: state.with(|h| h.profile.id.clone()),
        tab_id: tab_id::new(),
        binding: state.with(|h| h.profile.binding()),
        layout,
        explicit_name: has_explicit_name,
        select: params
            .get("select")
            .and_then(Value::as_bool)
            .unwrap_or(true),
    };
    let home = sessions.home().map(Path::to_path_buf);
    let asker = sessions.asker(&create.tab_id, "", &create.binding);
    let counted = sessions.shell_on_the_way();
    call.exists(
        "no workspace was made yet, and a shell that is still on its way is closed. Check `ws \
         list` before you try again: a second try can make a second workspace",
    );
    Ok(Reply::Then(Box::new(move |call| {
        let ready = asker.map(Asker::ready).transpose();
        let made = ready.and_then(|ready| {
            let folder = expand_dir_path(&folder, home.as_deref(), None)?;
            let layout = create
                .layout
                .unwrap_or_else(|| discover::default_layout(&folder));
            // The symlinks of this folder are followed already.
            let name = name.unwrap_or_else(|| discover::default_name(Some(&folder)));
            let shell = ready
                .filter(|_| !call.timed_out())
                .map(|ready| ready.ask(Some(&folder), Some(&name)));
            Ok(Made {
                folder,
                layout,
                name,
                shell,
            })
        });
        Box::new(move |shared, sessions, call| {
            drop(counted);
            add_workspace(shared, sessions, create, made, call)
        })
    })))
}

/// A name that is cleared is that of the folder that the workspace is on. The
/// window kept the folder as it was typed, so a thread follows its symlinks.
pub(crate) fn workspace_update(
    shared: Shared,
    sessions: &Rc<Sessions>,
    params: &Value,
    call: &Call,
) -> Result<Reply, String> {
    let given = |key: &str| params.get(key).filter(|value| !value.is_null());
    let cleared = given("name")
        .and_then(Value::as_str)
        .is_some_and(|name| name.trim().is_empty());
    let on = if cleared && given("folder").is_none() {
        shared.0.with(|h| {
            let index = resolve_request_workspace_index(h, params)?;
            let ws = &h.workspaces[index];
            Ok::<_, String>(ws.folder.clone().map(|folder| (folder, ws.key.number())))
        })?
    } else {
        None
    };
    let Some((folder, key)) = on else {
        return rpc_workspace_update(shared, sessions, params).map(with_kinds);
    };
    let mut params = params.clone();
    call.nothing_yet("the workspace was not changed");
    Ok(Reply::Then(Box::new(move |_| {
        params["name"] = discover::real_name(&folder).into();
        Box::new(move |shared, sessions, call| {
            // Taken away first: a time-out that still had it has set its flag.
            call.exists("");
            if call.timed_out() {
                return Err("the caller did not wait; the workspace was not changed".to_owned());
            }
            let profile = shared
                .0
                .with(|h| h.profile_of_workspace(key))
                .ok_or("the workspace was closed meanwhile")?;
            in_profile(shared, sessions, profile, || {
                params["workspace"] = shared.0.with(|h| h.workspace_of(key)).into();
                if let Some(obj) = params.as_object_mut() {
                    obj.remove("workspace_from_env");
                }
                call.exists("the workspace was changed, and only its folder was not looked at");
                rpc_workspace_update_inner(shared, sessions, &params, true).map(with_kinds)
            })
        })
    })))
}

fn add_workspace(
    shared: Shared,
    sessions: &Rc<Sessions>,
    create: Create,
    made: Result<Made, String>,
    call: &Call,
) -> Result<Reply, String> {
    let made = made?;
    let profile = shared.0.with(|h| {
        h.profiles
            .iter()
            .position(|p| p.profile.id == create.profile)
    });
    let Some(profile) = profile else {
        unused(sessions, &made.shell);
        return Err("the profile was closed meanwhile; no workspace was made".to_owned());
    };
    if call.timed_out() {
        unused(sessions, &made.shell);
        return Err("the caller did not wait; no workspace was made".to_owned());
    }
    in_profile(shared, sessions, profile, move || {
        let (state, set_state) = shared;
        let Made {
            folder,
            layout,
            name,
            shell,
        } = made;
        let name = state.with(|rusterm| {
            let taken = unique_names::taken_workspaces(rusterm, rusterm.profile_index, None);
            if create.explicit_name {
                unique_names::decide_workspace_given(&taken, &name, None)
            } else {
                Ok(unique_names::decide_workspace_auto(&taken, &name))
            }
        });
        let name = match name {
            Ok(name) => name,
            Err(err) => {
                unused(sessions, &shell);
                return Err(err);
            }
        };
        let select = create.select && !state.with(Rusterm::has_modal_open);
        let tab = new_tab(
            sessions,
            shell,
            &create.tab_id,
            Some(&folder),
            &name,
            select,
            &create.binding,
        )?;
        let number = tab.live;
        let mut workspace = Workspace::new(&name, vec![tab]);
        workspace.worktree_layout = layout;
        workspace.folder = Some(folder);
        let mut index = 0;
        if select {
            show(set_state, &Some(Rc::clone(sessions)), |rusterm| {
                rusterm.add_workspace(workspace);
                rusterm.filter.clear();
                index = rusterm.selected;
            });
            sessions.show(number);
        } else {
            let mut shown = None;
            set_state.update(|rusterm| {
                let seq = rusterm.next_activity_seq();
                workspace.last_active_seq = seq;
                for s in &mut workspace.sessions {
                    s.last_active_seq = seq;
                }
                let pushed = rusterm.workspaces.len();
                rusterm.workspaces.push(workspace);
                index = rusterm
                    .apply_workspace_sort_tracking(Some(pushed))
                    .unwrap_or(pushed);
                shown = rusterm.shown_live();
            });
            sessions.show(shown);
        }
        let mut info = state
            .with(|rusterm| workspace_info_json(rusterm, index))
            .ok_or("created workspace not found")?;
        if let Some(object) = info.as_object_mut() {
            object.insert("session_id".to_owned(), json!(number));
        }
        call.exists("the workspace is there, and only its folder was not looked at in time");
        Ok(with_kinds(info))
    })
}

fn reopened_json(reopened: &crate::ReopenedTab, sessions: &Sessions) -> Value {
    let mut answer = json!({
        "session_id": reopened.session_id,
        "workspace": reopened.workspace,
        "workspace_index": reopened.workspace_index,
        "index": reopened.index,
        "revived_live": reopened.revived_live,
        "resumed_claude": reopened.resumed_claude,
    });
    if reopened.checking {
        answer["claude_resume"] = "checking".into();
    }
    if let Some(Tab::Failed(error)) = reopened.session_id.and_then(|id| sessions.tab(id)) {
        answer["shell_error"] = error.to_string().into();
    }
    answer
}

/// A closed tab that has left its list. When its command ends on the way, as
/// without a thread, the tab goes back by itself.
struct Taken {
    closed: Option<crate::Reopening>,
    profile: String,
    back: Option<Sender<OnWindow>>,
}

impl Taken {
    fn take(mut self) -> Option<crate::Reopening> {
        self.closed.take()
    }
}

impl Drop for Taken {
    fn drop(&mut self) {
        let (Some(closed), Some(back)) = (self.closed.take(), &self.back) else {
            return;
        };
        let profile = std::mem::take(&mut self.profile);
        back.send(Box::new(move |shared, sessions| {
            let index = shared.0.with(|h| h.profile_with_id(&profile));
            if let Some(index) = index {
                in_profile(shared, sessions, index, || {
                    crate::keep_closed_tab(shared.1, closed);
                });
            }
        }));
    }
}

pub(crate) fn tab_reopen(
    shared: Shared,
    sessions: &Rc<Sessions>,
    call: &Call,
) -> Result<Reply, String> {
    let ui = Some(Rc::clone(sessions));
    let closed = crate::take_closed_tab(shared, &ui)?;
    let focus = !shared.0.with(Rusterm::has_modal_open);
    if closed.revived {
        let reopened = crate::restore_closed_tab(shared, &ui, closed, None, focus);
        return Ok(Reply::Now(reopened_json(&reopened, sessions)));
    }
    let key = shared
        .0
        .with(|h| h.workspaces[closed.workspace].key.number());
    let profile = shared.0.with(|h| h.profile.id.clone());
    let (id, folder, binding, name) = closed.to_start(shared.0);
    let asker = sessions.asker(&id, &name, &binding);
    let counted = sessions.shell_on_the_way();
    if asker.is_some() {
        shared.1.update(|h| h.begin_reopening(&closed));
    }
    call.exists(concat!(
        "the closed tab is not open yet, and a shell that is still on its way is closed. The tab ",
        "goes back to the list of closed tabs when ",
        crate::names::daemon!(),
        " has answered; until then `tab reopen` takes the next older one"
    ));
    let taken = Taken {
        closed: Some(closed),
        profile,
        back: sessions.way_back(),
    };
    Ok(Reply::Then(Box::new(move |call| {
        let shell = asker.and_then(|asker| {
            // It would be the same the next time, as when `rustermd` says no.
            let ready = asker.ready().map_err(std::io::Error::other);
            if call.timed_out() {
                return None;
            }
            Some(ready.and_then(|ready| ready.ask_why(folder.as_deref(), None)))
        });
        let shell = shell.map(|shell| {
            shell.map_err(|error| match said_no(&error) {
                true => Missing::Known(NoShell::new(error.to_string(), folder.as_deref())),
                false => Missing::Unknown(error.to_string()),
            })
        });
        Box::new(move |shared, sessions, call| {
            drop(counted);
            // It is on its way until the tab, or the entry, takes its place
            // in one step: the saved file and the held texts need it.
            let index = shared.0.with(|h| h.profile_with_id(&taken.profile));
            let (Some(index), Some(mut closed)) = (index, taken.take()) else {
                shared.1.update(|h| h.end_reopening(&id));
                unused(sessions, &shell);
                return Err("the profile was closed meanwhile; no tab was opened".to_owned());
            };
            in_profile(shared, sessions, index, || {
                let (state, set_state) = shared;
                let workspace = match state.with(|h| h.workspace_of(key)) {
                    Some(workspace) if !call.timed_out() => workspace,
                    _ => {
                        unused(sessions, &shell);
                        crate::keep_closed_tab(set_state, closed);
                        return Err(
                            "the workspace was closed meanwhile; no tab was opened".to_owned()
                        );
                    }
                };
                closed.workspace = workspace;
                let name = state.with(|h| h.workspaces[workspace].name.clone());
                let folder = folder.as_deref();
                let shell = match shell {
                    Some(Err(Missing::Unknown(error))) => {
                        crate::keep_closed_tab(set_state, closed);
                        return Err(error);
                    }
                    // The answer would be the same the next time, so the tab
                    // opens with the reason, as with the key.
                    Some(Err(Missing::Known(why))) => Some(Err(why)),
                    Some(Ok(info)) => Some(Ok(info)),
                    None => None,
                };
                let started = match shell {
                    Some(shell) => {
                        let mut tab = sessions.attach_spawned(&id, folder, shell);
                        tab.auth_source = binding.auth_source;
                        tab
                    }
                    None => sessions.start_in(&id, folder, Some(&name), focus, &binding),
                };
                let focus = !state.with(Rusterm::has_modal_open);
                let ui = Some(Rc::clone(sessions));
                let reopened = crate::restore_closed_tab(shared, &ui, closed, Some(started), focus);
                Ok(Reply::Now(reopened_json(&reopened, sessions)))
            })
        })
    })))
}
