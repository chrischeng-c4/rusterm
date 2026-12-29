//! The Processes page of the Inspector (`docs/inspector.md`, section 3.1.6):
//! the page row of an agent tab, the list, and when command text is asked for.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use surface::{Align, Color, Edges, Length, Node, Role, Style};
use surface_app::View;
use weave_desktop::{action, Action};
use weave_reactive::{effect, ReadSignal};

use crate::inspector::{memory, one_line, WHOLE, WIDTH};
use crate::look::{ON_SURFACE, ON_SURFACE_VARIANT, OUTLINE, PRIMARY, SURFACE_HIGH, WAITING};
use crate::processes::{ProcessRow, RowOrigin, TabProcesses};
use crate::sessions::Sessions;
use crate::view::{group, medium, mono, spacer, text, V};
use crate::{Program, Rusterm, Session, Shared, Ui};

/// The color of the tag of a row.
const CYAN: Color = Color::rgb(0x7f, 0xd8, 0xdc);
/// The width inside a row: the panel without its padding and that of the row.
const ROW: f32 = WIDTH - 2. * 16. - 2. * 12.;
/// A column of the 12px mono font, and about one of the 11px tag.
const COMMAND_COLUMN: f32 = 7.2;
const TAG_COLUMN: f32 = 6.2;
/// The page of an Inspector tab. One choice for the window, never saved.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum InspectorPage {
    #[default]
    Overview,
    Processes,
    Questions,
}

/// What one row says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RowView {
    pub pid: u32,
    pub command: String,
    pub tag: Option<String>,
    pub line: String,
}

/// What the page says.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Model {
    pub summary: Option<String>,
    pub in_tab: Vec<RowView>,
    pub left: Vec<RowView>,
}

fn running(seconds: u64) -> String {
    match seconds {
        0..=3599 => format!("{:02}:{:02}", seconds / 60, seconds % 60),
        3600..=86_399 => format!("{} h {} min", seconds / 3600, seconds % 3600 / 60),
        _ => format!("{} d {} h", seconds / 86_400, seconds % 86_400 / 3600),
    }
}

fn cpu(percent: f32) -> String {
    let percent = percent.max(0.);
    if percent < 0.05 {
        "0%".to_owned()
    } else if percent < 10. {
        format!("{percent:.1}%")
    } else {
        format!("{percent:.0}%")
    }
}

fn tag(row: &ProcessRow) -> Option<String> {
    let ports = match row.ports.as_slice() {
        [] => None,
        [one] => Some(format!(":{one}")),
        [one, two] => Some(format!(":{one}, :{two}")),
        [one, rest @ ..] => Some(format!(":{one} +{}", rest.len())),
    };
    match (row.origin, ports) {
        (RowOrigin::Detached, Some(ports)) => Some(format!("{ports} · detached")),
        (RowOrigin::Detached, None) => Some("detached".to_owned()),
        (RowOrigin::RushRun, Some(ports)) => Some(format!("{ports} · rush")),
        (RowOrigin::RushRun, None) => Some("run by rush".to_owned()),
        (RowOrigin::InTree, ports) => ports.map(|ports| format!("{ports} listening")),
    }
}

fn row_view(row: &ProcessRow, detailed: bool, now_us: u64) -> RowView {
    let command = one_line(&row.command, WHOLE);
    let command = match (command.is_empty(), detailed) {
        (false, _) => command,
        (true, false) => "Reading…".to_owned(),
        (true, true) => "Command not available".to_owned(),
    };
    let seconds = now_us.saturating_sub(row.started_us) / 1_000_000;
    RowView {
        pid: row.pid,
        command,
        tag: tag(row),
        line: format!(
            "{} · {} CPU · {}",
            running(seconds),
            cpu(row.cpu_pct),
            memory(row.rss_bytes)
        ),
    }
}

/// The words of the page for the last snapshot of a tab. The oldest process
/// is first, so a row does not move when a new process appears.
pub(crate) fn model(tab: Option<&TabProcesses>, now_us: u64) -> Model {
    let Some(tab) = tab else {
        return Model {
            summary: Some("Reading…".to_owned()),
            ..Model::default()
        };
    };
    let mut rows: Vec<&ProcessRow> = tab.rows.iter().collect();
    rows.sort_by_key(|row| (row.started_us, row.pid));
    let summary = if rows.is_empty() {
        "No processes".to_owned()
    } else {
        let word = if rows.len() == 1 {
            "process"
        } else {
            "processes"
        };
        format!(
            "{} {word} · {} CPU · {}",
            rows.len(),
            cpu(rows.iter().map(|row| row.cpu_pct.max(0.)).sum()),
            memory(rows.iter().map(|row| row.rss_bytes).sum())
        )
    };
    let (left, in_tab): (Vec<&ProcessRow>, Vec<&ProcessRow>) = rows
        .into_iter()
        .partition(|row| row.origin == RowOrigin::Detached);
    let shown = |rows: Vec<&ProcessRow>| {
        rows.into_iter()
            .map(|row| row_view(row, tab.detailed, now_us))
            .collect()
    };
    Model {
        summary: Some(summary),
        in_tab: shown(in_tab),
        left: shown(left),
    }
}

/// A named box with an id.
fn part(id: &str, name: &str, style: Style, children: impl IntoIterator<Item = V>) -> V {
    V::new(Node::new(Role::Group, name).id(id).styled(style)).children(children)
}

fn card(row: RowView) -> V {
    let tag_width = row
        .tag
        .as_ref()
        .map_or(0., |tag| tag.chars().count() as f32 * TAG_COLUMN + 8.);
    // One column stays for the ellipsis.
    let columns = ((ROW - tag_width) / COMMAND_COLUMN) as usize - 1;
    let mut first = vec![group(
        "",
        Style::row().clip(true),
        [mono(&one_line(&row.command, columns), 12., ON_SURFACE)],
    )];
    if let Some(tag) = &row.tag {
        first.push(spacer());
        first.push(group("", Style::row().shrink(0.), [text(tag, 11., CYAN)]));
    }
    let name = match &row.tag {
        Some(tag) => format!("{}, {tag}, {}", row.command, row.line),
        None => format!("{}, {}", row.command, row.line),
    };
    part(
        &format!("inspector-process-{}", row.pid),
        &name,
        Style::column()
            .gap(4.)
            .padding_edges(Edges {
                left: 12.,
                right: 12.,
                top: 10.,
                bottom: 10.,
            })
            .radius(12.)
            .background(SURFACE_HIGH),
        [
            group("", Style::row().gap(8.).align(Align::Center), first),
            text(&row.line, 11., ON_SURFACE_VARIANT),
        ],
    )
}

fn cards(id: &str, heading: &str, rows: Vec<RowView>) -> Option<V> {
    if rows.is_empty() {
        return None;
    }
    let heading = medium(heading, 11., ON_SURFACE_VARIANT);
    Some(part(
        id,
        "",
        Style::column().gap(8.),
        [heading].into_iter().chain(rows.into_iter().map(card)),
    ))
}

/// The page itself: the summary, the two groups and the note.
pub(crate) fn list(tab: Option<&TabProcesses>, now_us: u64) -> V {
    let shown = model(tab, now_us);
    let mut parts = Vec::new();
    parts.extend(
        shown
            .summary
            .map(|summary| text(&summary, 12., ON_SURFACE_VARIANT)),
    );
    parts.extend(cards(
        "inspector-processes-here",
        "IN THIS TAB",
        shown.in_tab,
    ));
    parts.extend(cards(
        "inspector-processes-left",
        "LEFT THIS TAB (STILL RUNNING)",
        shown.left,
    ));
    parts.push(text(
        "Command text and ports are read while this page is open.",
        11.,
        ON_SURFACE_VARIANT,
    ));
    part(
        "inspector-processes",
        "Processes",
        Style::column().gap(12.),
        parts,
    )
}

impl Rusterm {
    /// The tab whose command text and ports are wanted now: the one whose
    /// Processes page is on the screen.
    pub(crate) fn process_detail(&self) -> Option<String> {
        if self.quit_confirmed || self.inspector_page != InspectorPage::Processes {
            return None;
        }
        self.inspected()
            .filter(|session| session.program != Program::Shell)
            .map(|session| session.tab_id.clone())
    }
}

fn open_page((_, set_state): Shared, ui: &Ui, page: InspectorPage) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut shown = None;
        let mut locked_notice = false;
        set_state.update(|rusterm| {
            rusterm.inspector_page = page;
            shown = rusterm.shown_live();
            if page == InspectorPage::Questions {
                locked_notice = shown.is_some_and(|id| rusterm.asks.notice_locked.contains(&id));
            }
        });
        if let Some(sessions) = &ui {
            if locked_notice {
                sessions.focus_node("ask-notice");
            } else {
                sessions.focus(shown);
            }
        }
    })
}

fn page_tab(id: &str, name: &str, open: bool, muted: bool, waiting: bool, press: Action) -> V {
    let (color, line) = if open {
        (ON_SURFACE, PRIMARY)
    } else if muted {
        (OUTLINE, Color(0, 0, 0, 0))
    } else {
        (ON_SURFACE_VARIANT, Color(0, 0, 0, 0))
    };
    let words = if open {
        medium(name, 13., color)
    } else {
        text(name, 13., color)
    };
    let label = if waiting {
        let dot = V::new(
            Node::new(Role::Group, "").id(format!("{id}-dot")).styled(
                Style::default()
                    .width(Length::Px(6.))
                    .height(Length::Px(6.))
                    .radius(3.)
                    .background(WAITING),
            ),
        );
        group("", Style::row().gap(5.).align(Align::Center), [words, dot])
    } else {
        words
    };
    let underline = group(
        "",
        Style::row()
            .height(Length::Px(3.))
            .radius(1.5)
            .background(line),
        [],
    );
    V::new(
        crate::look::focusable(
            Role::Tab,
            name,
            Style::column().gap(6.).state_layer(ON_SURFACE),
        )
        .id(id)
        .selected(open),
    )
    .children([label, underline])
    .cursor(surface_app::CursorStyle::Pointer)
    .on_press(press)
}

fn page_row(open: InspectorPage, session: &Session, waiting: bool, state: Shared, ui: &Ui) -> V {
    let tabs: Vec<V> = if session.program == Program::Shell {
        vec![
            page_tab(
                "inspector-tab-overview",
                "Overview",
                open == InspectorPage::Overview,
                false,
                false,
                open_page(state, ui, InspectorPage::Overview),
            ),
            page_tab(
                "inspector-tab-questions",
                "Questions",
                open == InspectorPage::Questions,
                !waiting,
                waiting,
                open_page(state, ui, InspectorPage::Questions),
            ),
        ]
    } else {
        vec![
            page_tab(
                "inspector-tab-overview",
                "Overview",
                open == InspectorPage::Overview,
                false,
                false,
                open_page(state, ui, InspectorPage::Overview),
            ),
            page_tab(
                "inspector-tab-processes",
                "Processes",
                open == InspectorPage::Processes,
                false,
                false,
                open_page(state, ui, InspectorPage::Processes),
            ),
            page_tab(
                "inspector-tab-questions",
                "Questions",
                open == InspectorPage::Questions,
                !waiting,
                waiting,
                open_page(state, ui, InspectorPage::Questions),
            ),
        ]
    };
    View::new(Node::new(Role::TabList, "Inspector pages").styled(
        Style::row().gap(16.).border_edges(
            Edges {
                left: 0.,
                right: 0.,
                top: 0.,
                bottom: 1.,
            },
            SURFACE_HIGH,
        ),
    ))
    .children(tabs)
}

/// Whether `session` should show the Questions tab in the Inspector page bar.
pub(crate) fn has_questions_tab(app: &Rusterm, session: &Session) -> bool {
    session.program != Program::Shell
        || session.asking
        || session.forwarded_waiting
        || session.live.is_some_and(|id| app.asks.has_tab_panel(id))
}

/// Whether `session` should display the amber waiting indicator on Questions.
pub(crate) fn has_waiting_indicator(app: &Rusterm, session: &Session) -> bool {
    session.asking
        || session.forwarded_waiting
        || session
            .live
            .is_some_and(|id| app.asks.notices.contains_key(&id))
}

/// Adds the page row below the status line of an agent tab, or of a shell tab
/// that has a question, forwarded card, or notice. Returns `Some((row, page))`
/// when `Questions` is active so the Inspector can pin header/footer outside
/// the outer scroll container.
pub(crate) fn pages(
    app: &Rusterm,
    session: &Session,
    state: Shared,
    ui: &Ui,
    below_status: usize,
    parts: &mut Vec<V>,
) -> Option<(V, V)> {
    if !has_questions_tab(app, session) {
        return None;
    }
    let waiting = has_waiting_indicator(app, session);
    let effective =
        if session.program == Program::Shell && app.inspector_page == InspectorPage::Processes {
            InspectorPage::Overview
        } else {
            app.inspector_page
        };
    let row = page_row(effective, session, waiting, state, ui);
    match effective {
        InspectorPage::Overview => {
            parts.insert(below_status, row);
            None
        }
        InspectorPage::Processes => {
            let tab = ui.as_ref().and_then(|sessions| {
                sessions
                    .processes()
                    .into_iter()
                    .find(|tab| tab.tab_id == session.tab_id)
            });
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |since| since.as_micros() as u64);
            parts.truncate(below_status);
            parts.push(row);
            parts.push(list(tab.as_ref(), now));
            None
        }
        InspectorPage::Questions => {
            parts.truncate(below_status);
            Some((
                row,
                crate::inspector::questions_page(app, session, state, ui),
            ))
        }
    }
}

/// Tells the sampler which tab is on the page, whenever that changes.
pub(crate) fn watch(state: ReadSignal<Rusterm>, sessions: Rc<Sessions>) {
    let last = RefCell::new(None::<String>);
    effect(move || {
        let next = state.with(Rusterm::process_detail);
        if *last.borrow() != next {
            last.replace(next.clone());
            #[cfg(test)]
            sent::SENT.with(|sent| sent.borrow_mut().push(next.clone()));
            sessions.set_process_detail(next);
        }
    });
}

/// The values that were asked of the sampler, for the tests of the wiring.
#[cfg(test)]
pub(crate) mod sent {
    use std::cell::RefCell;
    thread_local! {
        pub(crate) static SENT: RefCell<Vec<Option<String>>> = const { RefCell::new(Vec::new()) };
    }
}
