//! One conversation in two tabs (#291, docs/restart-window.md): what a tab
//! says of it, and "Go to that tab". All of it compares what the window holds
//! already: no process and no file is looked at.

use std::rc::Rc;

use surface::{Node, Role, TextSpan};
use surface_app::View;
use surface_material::MaterialSymbol;
use weave_desktop::{action, Action};
use weave_surface::desktop::BannerSeverity;

use crate::look::UI_FONT_FAMILY;
use crate::profiles::ProfileState;
use crate::resume_look::{has_by_now, own_by_now};
use crate::resume_notice::{Notice, State};
use crate::view::{banner_inset, icon_button_colored, medium, type_style, V};
use crate::{Program, Rusterm, Session, Shared, Ui, Workspace};

/// How long a name is shown whole.
const NAME: usize = 23;

/// What the notice of a tab says of the other tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Says {
    pub title: &'static str,
    pub text: String,
    /// The id of the tab that is named: "Go to that tab" shows it.
    pub go: String,
}

/// A conversation: the kind of agent and its id. Two kinds can use one id.
type Conversation = (Program, String);

/// What the X of a tab has hidden: the conversation, and the tabs that had it.
pub(crate) type Hidden = (Conversation, Vec<String>);

/// A tab and where it is.
#[derive(Clone, Copy)]
struct At<'a> {
    place: (usize, usize, usize),
    desk: &'a ProfileState,
    workspace: &'a Workspace,
    tab: &'a Session,
}

fn all(app: &Rusterm) -> impl Iterator<Item = At<'_>> {
    app.profiles.iter().enumerate().flat_map(|(p, desk)| {
        let workspaces = desk.workspaces.iter().enumerate();
        workspaces.flat_map(move |(w, workspace)| {
            let tabs = workspace.sessions.iter().enumerate();
            tabs.map(move |(t, tab)| At {
                place: (p, w, t),
                desk,
                workspace,
                tab,
            })
        })
    })
}

fn find<'a>(app: &'a Rusterm, tab_id: &str) -> Option<At<'a>> {
    all(app).find(|at| at.tab.tab_id == tab_id)
}

/// The conversation that runs in `tab`, of Claude Code or of `agy`.
fn running(tab: &Session) -> Option<Conversation> {
    if tab.live.is_none() || tab.exit.is_some() {
        return None;
    }
    let id = match tab.program {
        Program::Claude => own_by_now(tab)?,
        Program::Agy => {
            let agent = tab.other_agent.as_ref().filter(|agent| !agent.waits)?;
            (agent.kind == crate::other_agent::AGY).then(|| agent.session_id.clone())?
        }
        _ => return None,
    };
    Some((tab.program, id))
}

/// The tabs in which the conversation of `me` runs, `me` among them, in the
/// order of their ids.
fn holders<'a>(app: &'a Rusterm, me: At<'a>) -> Option<(Conversation, Vec<At<'a>>)> {
    let mine = running(me.tab)?;
    let mut tabs: Vec<_> = all(app)
        .filter(|at| running(at.tab).as_ref() == Some(&mine))
        .collect();
    tabs.sort_by(|a, b| a.tab.tab_id.cmp(&b.tab.tab_id));
    (tabs.len() > 1).then_some((mine, tabs))
}

fn hidden_by_now(app: &Rusterm, tab_id: &str) -> Option<Hidden> {
    let (conversation, tabs) = holders(app, find(app, tab_id)?)?;
    let ids = tabs.iter().map(|at| at.tab.tab_id.clone()).collect();
    Some((conversation, ids))
}

/// `name` as it is shown, cut at its end when it is long.
fn short(name: &str) -> String {
    let mut chars = name.chars();
    let whole: String = chars.by_ref().take(NAME).collect();
    if chars.next().is_none() {
        return whole;
    }
    let cut: String = whole.chars().take(NAME - 1).collect();
    format!("{}…", cut.trim_end())
}

/// "Tab “x”", with its workspace and profile when that is another one than
/// that of `me`.
fn named(me: At<'_>, other: At<'_>) -> String {
    let mut name = format!("Tab “{}”", short(other.tab.display_name()));
    let profile = me.place.0 != other.place.0;
    if profile || me.place.1 != other.place.1 {
        name.push_str(&format!(" in workspace “{}”", short(&other.workspace.name)));
    }
    if profile {
        name.push_str(&format!(
            " of profile “{}”",
            short(&other.desk.profile.name)
        ));
    }
    name
}

/// How the notice of the tab `me` names the tab `other`.
pub(crate) fn named_by_id(app: &Rusterm, me: &str, other: &str) -> Option<String> {
    Some(named(find(app, me)?, find(app, other)?))
}

/// What a tab that waits for the conversation of `notice` says, when a tab has
/// it, under its id or the one that it went on with.
/// One in which it runs is named before one that only holds its id.
fn left(app: &Rusterm, me: At<'_>, notice: &Notice) -> Option<Says> {
    let ids = [Some(&notice.id), notice.end.as_ref()];
    let has = |tab: &Session| ids.iter().flatten().any(|id| has_by_now(tab, id));
    let other = all(app)
        .filter(|at| at.tab.tab_id != me.tab.tab_id && has(at.tab))
        .min_by_key(|at| (running(at.tab).is_none(), at.tab.tab_id.clone()))?;
    Some(Says {
        title: "This tab’s Claude conversation is open in another tab",
        text: format!(
            "It was not opened a second time. {} has it.",
            named(me, other)
        ),
        go: other.tab.tab_id.clone(),
    })
}

/// What the tab `tab_id` says, if its conversation is in another tab. While
/// the notice of a conversation that was not resumed is shown, it is about that
/// one.
pub(crate) fn says(app: &Rusterm, tab_id: &str) -> Option<Says> {
    let me = find(app, tab_id)?;
    if let Some(notice) = app.notice(tab_id).filter(|notice| !notice.dismissed) {
        return match notice.state {
            State::Elsewhere if notice.agy => crate::agy_resume::says(app, tab_id, notice),
            State::Elsewhere => left(app, me, notice),
            _ => None,
        };
    }
    let (conversation, tabs) = holders(app, me)?;
    let ids: Vec<_> = tabs.iter().map(|at| at.tab.tab_id.clone()).collect();
    let kind = conversation.0;
    let hidden = app.two_tabs_hidden.borrow();
    if hidden.get(tab_id) == Some(&(conversation, ids)) {
        return None;
    }
    // Each names the next one, so the button leads through all of them.
    let mine = tabs.iter().position(|at| at.tab.tab_id == tab_id)?;
    let other = tabs[(mine + 1) % tabs.len()];
    let (more, have) = match tabs.len() - 2 {
        0 => (String::new(), "has"),
        1 => (" and 1 more tab".to_owned(), "have"),
        more => (format!(" and {more} more tabs"), "have"),
    };
    let title = match kind {
        Program::Agy => "This tab’s agy conversation is also open in another tab",
        _ => "This tab’s Claude conversation is also open in another tab",
    };
    Some(Says {
        title,
        text: format!(
            "{}{more} {have} it too. What you write in one does not appear in the other.",
            named(me, other)
        ),
        go: other.tab.tab_id.clone(),
    })
}

/// Forgets what the X has hidden and has changed since.
pub(crate) fn forget_dismissals(app: &Rusterm) {
    let mut hidden = app.two_tabs_hidden.borrow_mut();
    hidden.retain(|tab_id, was| hidden_by_now(app, tab_id).as_ref() == Some(was));
}

/// The action of "Go to that tab".
pub(crate) fn go(state: Shared, ui: &Ui, tab_id: String) -> Action {
    let ui = ui.clone();
    action(move || {
        crate::show(state.1, &ui, |app| app.show_tab(&tab_id));
        if let Some(sessions) = &ui {
            let live = state.0.with(|app| {
                let tab = app.current().and_then(Workspace::current);
                tab.and_then(|tab| tab.live)
            });
            sessions.focus(live);
        }
    })
}

/// The "Go to that tab" button.
pub(crate) fn go_button(color: surface::Color, go: Action) -> V {
    crate::resume_notice::button("two-tabs-go", "Go to that tab", color, Some(go))
}

/// The bar of a tab whose conversation another tab has too.
pub(crate) fn bar(says: &Says, go: Action, dismiss: Action) -> V {
    let theme = crate::dialog::theme();
    let ink = theme.colors.on_secondary_container;
    let close = icon_button_colored(
        "two-tabs-dismiss",
        "Dismiss notice",
        32.,
        MaterialSymbol::Close,
        ink,
    );
    let text = View::new(
        Node::new(Role::Status, says.text.as_str())
            .text_spans(vec![TextSpan::new(says.text.as_str())])
            .styled(type_style(14., ink, UI_FONT_FAMILY)),
    );
    crate::resume_notice::frame(
        "two-tabs-notice",
        &says.text,
        (BannerSeverity::Info, MaterialSymbol::Info, ink),
        [medium(says.title, 14., ink), text],
        vec![go_button(theme.colors.primary, go), close.on_press(dismiss)],
    )
}

/// The notice above the terminal of the tab.
pub(crate) fn view(app: &Rusterm, session: &Session, state: Shared, ui: &Ui) -> Option<[V; 2]> {
    let says = says(app, &session.tab_id)?;
    let sessions = ui.as_ref()?;
    let (sessions, tab_id) = (Rc::clone(sessions), session.tab_id.clone());
    let live = session.live;
    let dismiss = action(move || {
        state.1.update(|app| app.dismiss_two_tabs(&tab_id));
        sessions.focus(live);
    });
    Some(banner_inset(bar(
        &says,
        go(state, ui, says.go.clone()),
        dismiss,
    )))
}

impl Rusterm {
    /// The X of the notice of a conversation that runs in two tabs.
    pub(crate) fn dismiss_two_tabs(&mut self, tab_id: &str) {
        if let Some(now) = hidden_by_now(self, tab_id) {
            self.two_tabs_hidden
                .borrow_mut()
                .insert(tab_id.to_owned(), now);
        }
    }

    /// Shows the tab `tab_id`, of whatever workspace and profile.
    pub(crate) fn show_tab(&mut self, tab_id: &str) {
        let Some((p, w, t)) = find(self, tab_id).map(|at| at.place) else {
            return;
        };
        self.select_profile(p);
        self.selected = w;
        self.reveal_waiting_workspace();
        self.select_session(t);
    }
}

#[cfg(test)]
#[path = "two_tabs_tests.rs"]
mod tests;
