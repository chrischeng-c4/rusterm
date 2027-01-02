//! The foldable sections of the Tab Inspector (`docs/inspector.md`,
//! `docs/inspector-questions.md`, #539 PR 1): `Overview`, `Processes`, and
//! `Questions`, their saved folding state, transient pinning of a waiting
//! question, and when command text and ports are asked for.

use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use surface::{Align, Color, Edges, Length, Node, Role, Style};
use surface_app::{CursorStyle, PointDrag, PointDragSession, View};
use surface_material::MaterialSymbol;
use weave_desktop::{action, Action};
use weave_reactive::{effect, ReadSignal};

use crate::inspector::{fitted, memory, one_line, WHOLE, WIDTH};
use crate::look::{
    ON_SECONDARY_CONTAINER, ON_SURFACE, ON_SURFACE_VARIANT, PRIMARY, SECONDARY_CONTAINER, SURFACE,
    SURFACE_HIGH, WAITING, WARNING_CONTAINER,
};
use crate::processes::{ProcessRow, RowOrigin, TabProcesses};
use crate::sessions::Sessions;
use crate::store::{is_default_inspector_sections, SavedInspectorSection};
use crate::view::{group, medium, mono, spacer, symbol, text, V};
use crate::{Program, Rusterm, Session, SessionId, Shared, Ui};

/// The color of the tag of a row.
const CYAN: Color = Color::rgb(0x7f, 0xd8, 0xdc);
/// The width inside a process card inside a section card:
/// panel without outer column padding (2*8), section body padding (2*10),
/// and card padding (2*12).
const ROW: f32 = WIDTH - 2. * 8. - 2. * 10. - 2. * 12.;
/// A column of the 12px mono font, and about one of the 11px tag.
const COMMAND_COLUMN: f32 = 7.2;
const TAG_COLUMN: f32 = 6.2;
/// Height of a section header button in the design (`inspector-539.html`).
pub(crate) const HEADER_HEIGHT: f32 = 38.;
/// Top padding inside a section card body.
pub(crate) const CARD_BODY_TOP: f32 = 2.;
/// Bottom padding inside a section card body.
pub(crate) const CARD_BODY_BOTTOM: f32 = 11.;
/// Border width around a pinned `Questions` card.
pub(crate) const CARD_PINNED_BORDER: f32 = 1.;
/// Width of the right-side drag grip inside a movable section header.
const GRIP_WIDTH: f32 = 28.;
/// Accessible name and tooltip text for a movable section grip (#539 PR 3).
const GRIP_LABEL: &str = "Drag to move. Keyboard: Option and up or down.";
/// Border width around the section card being dragged.
const CARD_DRAG_BORDER: f32 = 2.;
/// Height of the insertion bar shown while dragging a section card.
pub(crate) const DROP_LINE_HEIGHT: f32 = 3.;
/// Folded section card height plus the gap to the next card.
pub(crate) const FOLDED_SLOT_HEIGHT: f32 = HEADER_HEIGHT + 6.;

/// A built-in foldable section of the Tab Inspector (#539).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum InspectorSection {
    Overview,
    Processes,
    Questions,
    Messages,
}

impl InspectorSection {
    pub(crate) const ALL: [Self; 4] = [
        Self::Overview,
        Self::Processes,
        Self::Questions,
        Self::Messages,
    ];

    pub(crate) const fn id(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Processes => "processes",
            Self::Questions => "questions",
            Self::Messages => "messages",
        }
    }

    pub(crate) fn parse(id: &str) -> Option<Self> {
        match id {
            "overview" => Some(Self::Overview),
            "processes" => Some(Self::Processes),
            "questions" => Some(Self::Questions),
            "messages" => Some(Self::Messages),
            _ => None,
        }
    }

    pub(crate) const fn header_id(self) -> &'static str {
        match self {
            Self::Overview => "inspector-section-overview",
            Self::Processes => "inspector-section-processes",
            Self::Questions => "inspector-section-questions",
            Self::Messages => "inspector-section-messages",
        }
    }

    pub(crate) const fn grip_id(self) -> &'static str {
        match self {
            Self::Overview => "inspector-grip-overview",
            Self::Processes => "inspector-grip-processes",
            Self::Questions => "inspector-grip-questions",
            Self::Messages => "inspector-grip-messages",
        }
    }

    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Overview => "Overview",
            Self::Processes => "Processes",
            Self::Questions => "Questions",
            Self::Messages => "Messages",
        }
    }

    pub(crate) const fn default_open(self) -> bool {
        matches!(self, Self::Overview)
    }
}

/// Ordered folding state of Inspector sections, shared across all tabs and
/// profiles. Unknown ids from newer versions are preserved in place and not
/// shown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InspectorSections {
    entries: Vec<SavedInspectorSection>,
}

impl Default for InspectorSections {
    fn default() -> Self {
        Self {
            entries: InspectorSection::ALL
                .into_iter()
                .map(|section| SavedInspectorSection {
                    id: section.id().to_owned(),
                    open: section.default_open(),
                })
                .collect(),
        }
    }
}

impl InspectorSections {
    /// Builds normalized state from saved entries:
    /// - duplicate ids keep only their first entry,
    /// - unknown ids stay in place and are not shown,
    /// - missing built-in sections are inserted at their usual place relative
    ///   to neighboring built-in sections.
    pub(crate) fn from_saved(raw: &[SavedInspectorSection]) -> Self {
        let mut seen = HashSet::new();
        let mut out = Vec::with_capacity(raw.len() + InspectorSection::ALL.len());
        for entry in raw {
            if seen.insert(entry.id.as_str()) {
                out.push(entry.clone());
            }
        }
        for (idx, section) in InspectorSection::ALL.into_iter().enumerate() {
            if out.iter().any(|e| e.id == section.id()) {
                continue;
            }
            let insert_at = if idx + 1 == InspectorSection::ALL.len() {
                out.len()
            } else {
                let after_prev = InspectorSection::ALL[..idx]
                    .iter()
                    .rev()
                    .find_map(|prev| out.iter().position(|e| e.id == prev.id()))
                    .map(|pos| pos + 1);
                let before_next = InspectorSection::ALL[idx + 1..]
                    .iter()
                    .find_map(|next| out.iter().position(|e| e.id == next.id()));
                after_prev.or(before_next).unwrap_or(out.len())
            };
            out.insert(
                insert_at,
                SavedInspectorSection {
                    id: section.id().to_owned(),
                    open: section.default_open(),
                },
            );
        }
        Self { entries: out }
    }

    /// Returns the list to persist, omitting the field when at default state
    /// with no unknown ids.
    pub(crate) fn to_saved(&self) -> Vec<SavedInspectorSection> {
        if is_default_inspector_sections(&self.entries) {
            Vec::new()
        } else {
            self.entries.clone()
        }
    }

    pub(crate) fn is_open(&self, section: InspectorSection) -> bool {
        self.entries
            .iter()
            .find(|e| e.id == section.id())
            .map_or_else(|| section.default_open(), |e| e.open)
    }

    pub(crate) fn set_open(&mut self, section: InspectorSection, open: bool) {
        if let Some(entry) = self.entries.iter_mut().find(|e| e.id == section.id()) {
            entry.open = open;
        } else {
            self.entries.push(SavedInspectorSection {
                id: section.id().to_owned(),
                open,
            });
        }
    }

    /// Built-in sections in their saved order.
    pub(crate) fn order(&self) -> Vec<InspectorSection> {
        self.entries
            .iter()
            .filter_map(|e| InspectorSection::parse(&e.id))
            .collect()
    }

    /// Moves `section` by `delta` steps within `visible_order` (excluding
    /// hidden sections and any pinned question). Unknown entries keep their
    /// exact positions in `entries`. Returns `true` only if the order changed.
    pub(crate) fn move_visible_by(
        &mut self,
        section: InspectorSection,
        visible_order: &[InspectorSection],
        delta: isize,
    ) -> bool {
        let Some(pos) = visible_order.iter().position(|s| *s == section) else {
            return false;
        };
        let target_pos = pos as isize + delta;
        if target_pos < 0 || target_pos >= visible_order.len() as isize || delta == 0 {
            return false;
        }
        let target = visible_order[target_pos as usize];
        self.move_movable_relative(section, visible_order, target, delta > 0)
    }

    /// Moves `section` to insertion slot `slot` (`0..=movable.len()`) relative
    /// to `movable`. Dropping at `pos` or `pos + 1` is a no-op and returns
    /// `false`. Unknown entries, hidden sections, and pinned `Questions` keep
    /// their exact saved positions in `entries`.
    pub(crate) fn move_section_to_slot(
        &mut self,
        section: InspectorSection,
        movable: &[InspectorSection],
        slot: usize,
    ) -> bool {
        let Some(pos) = movable.iter().position(|s| *s == section) else {
            return false;
        };
        if slot > movable.len() || slot == pos || slot == pos + 1 {
            return false;
        }
        let (target, after) = if slot < pos {
            (movable[slot], false)
        } else {
            (movable[slot - 1], true)
        };
        self.move_movable_relative(section, movable, target, after)
    }

    /// Moves `section` immediately before (`after == false`) or after
    /// (`after == true`) `target` among `movable` entries while leaving every
    /// unknown entry, hidden section, and excluded (pinned) section at its
    /// exact saved index in `entries`.
    fn move_movable_relative(
        &mut self,
        section: InspectorSection,
        movable: &[InspectorSection],
        target: InspectorSection,
        after: bool,
    ) -> bool {
        if section == target {
            return false;
        }
        let movable_indices: Vec<usize> = self
            .entries
            .iter()
            .enumerate()
            .filter_map(|(i, e)| {
                let sec = InspectorSection::parse(&e.id)?;
                movable.contains(&sec).then_some(i)
            })
            .collect();
        let mut items: Vec<SavedInspectorSection> = movable_indices
            .iter()
            .map(|&i| self.entries[i].clone())
            .collect();
        let Some(from) = items.iter().position(|e| e.id == section.id()) else {
            return false;
        };
        let moved = items.remove(from);
        let Some(to) = items.iter().position(|e| e.id == target.id()) else {
            return false;
        };
        let insert_at = if after { to + 1 } else { to };
        items.insert(insert_at, moved);
        let mut changed = false;
        for (slot, entry) in movable_indices.into_iter().zip(items) {
            if self.entries[slot] != entry {
                self.entries[slot] = entry;
                changed = true;
            }
        }
        changed
    }

    #[cfg(test)]
    pub(crate) fn entries(&self) -> &[SavedInspectorSection] {
        &self.entries
    }
}

/// Computes the insertion slot (`0..=bounds.len()`) for pointer `y` given the
/// rendered bounds of the movable cards in visual order.
pub(crate) fn insertion_slot(
    pointer_y: f32,
    bounds: &[(InspectorSection, surface::Rect)],
) -> usize {
    bounds
        .iter()
        .filter(|(_, r)| r.y + r.height / 2. < pointer_y)
        .count()
}

/// Transient state of an in-progress Inspector section drag (#539 PR 3).
/// The record belongs to `session` and counts only while it matches the
/// current session returned by [`Rusterm::current_drag_session`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SectionDrag {
    pub section: InspectorSection,
    pub session: PointDragSession,
    pub target_slot: usize,
}

/// Everything that ends an active Inspector section gesture when it changes.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SectionDragOwner {
    tab_id: String,
    pin_key: Option<PinKey>,
    movable: Vec<InspectorSection>,
}

/// Identifies the waiting question, forwarded card, or notice currently pinned
/// on a tab so a user's transient fold override ends when that item ends or a
/// different question arrives.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PinKey {
    Ask(String),
    Forwarded(String),
    Notice(String),
    Synthetic,
}

/// Transient fold overrides while a specific waiting item is pinned on a tab.
/// Never saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PinOverride {
    pub key: PinKey,
    pub overview_open: bool,
    pub processes_open: bool,
    pub questions_open: bool,
    pub messages_open: bool,
}

impl PinOverride {
    fn new(key: PinKey) -> Self {
        Self {
            key,
            overview_open: false,
            processes_open: false,
            questions_open: true,
            messages_open: false,
        }
    }

    fn get(&self, section: InspectorSection) -> bool {
        match section {
            InspectorSection::Overview => self.overview_open,
            InspectorSection::Processes => self.processes_open,
            InspectorSection::Questions => self.questions_open,
            InspectorSection::Messages => self.messages_open,
        }
    }

    fn set(&mut self, section: InspectorSection, open: bool) {
        match section {
            InspectorSection::Overview => self.overview_open = open,
            InspectorSection::Processes => self.processes_open = open,
            InspectorSection::Questions => self.questions_open = open,
            InspectorSection::Messages => self.messages_open = open,
        }
    }
}

/// Whether `session` should show the Questions section.
pub(crate) fn has_questions_section(app: &Rusterm, session: &Session) -> bool {
    session.program != Program::Shell
        || session.asking
        || session.forwarded_waiting
        || session.live.is_some_and(|id| app.asks.has_tab_panel(id))
}

/// Whether `session` has a waiting question, forwarded card, or notice.
pub(crate) fn has_waiting_indicator(app: &Rusterm, session: &Session) -> bool {
    session.asking
        || session.forwarded_waiting
        || session
            .live
            .is_some_and(|id| app.asks.notices.contains_key(&id))
}

/// Key identifying the currently pinned item of `session`, if any.
pub(crate) fn pin_key(app: &Rusterm, session: &Session) -> Option<PinKey> {
    if !has_waiting_indicator(app, session) {
        return None;
    }
    if let Some(id) = session.live {
        if let Some(one) = app.asks.of(id) {
            return Some(PinKey::Ask(one.token.clone()));
        }
        if let Some(one) = app.asks.forwarded_from(id) {
            return Some(PinKey::Forwarded(one.token.clone()));
        }
        if let Some(texts) = app.asks.notices.get(&id) {
            return Some(PinKey::Notice(texts.join("\n")));
        }
    }
    Some(PinKey::Synthetic)
}

/// What one row says.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RowView {
    pub pid: u32,
    pub command: String,
    pub tag: Option<String>,
    pub line: String,
}

/// What the section says.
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

/// The words of the Processes section for the last snapshot of a tab. The
/// oldest process is first, so a row does not move when a new process appears.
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
    let columns = ((ROW - tag_width) / COMMAND_COLUMN).max(1.) as usize - 1;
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

/// The Processes body itself: the summary, the two groups and the note.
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
        "Command text and ports are read while this section is open.",
        11.,
        ON_SURFACE_VARIANT,
    ));
    part(
        "inspector-processes",
        "Processes",
        Style::column().gap(10.),
        parts,
    )
}

/// In-memory summary for the `Overview` header (rule 4): branch and last
/// known changed file count. Never starts a read; omits unknown pieces.
pub(crate) fn overview_summary(app: &Rusterm, session: &Session) -> Option<String> {
    let mut pieces = Vec::new();
    if let Some(branch) = session.branch.as_deref().filter(|b| !b.is_empty()) {
        pieces.push(branch.to_owned());
    }
    if let Some(files) = session
        .path
        .as_ref()
        .and_then(|path| app.changes.get(path))
        .map(|changes| changes.files)
        .filter(|&files| files > 0)
    {
        pieces.push(if files == 1 {
            "1 file".to_owned()
        } else {
            format!("{files} files")
        });
    }
    (!pieces.is_empty()).then(|| pieces.join(" · "))
}

/// In-memory summary for the `Processes` header (rule 4): number of processes
/// if known without detailed reading, omitted when unknown or zero.
pub(crate) fn processes_summary(
    app: &Rusterm,
    session: &Session,
    tab: Option<&TabProcesses>,
) -> Option<String> {
    let from_rows = tab.map(|t| t.rows.len()).filter(|&n| n > 0);
    let from_metrics = app
        .sys_metrics
        .as_ref()
        .and_then(|sys| sys.session(session.live?))
        .map(|u| u.procs)
        .filter(|&n| n > 0);
    from_rows.or(from_metrics).map(|n| n.to_string())
}

impl Rusterm {
    /// Visible sections for `session` in their effective order (pinned waiting
    /// `Questions` moved first without touching saved order).
    pub(crate) fn effective_section_order(&self, session: &Session) -> Vec<InspectorSection> {
        let show_processes = session.program != Program::Shell;
        let show_questions = has_questions_section(self, session);
        let mut order: Vec<InspectorSection> = self
            .inspector_sections
            .order()
            .into_iter()
            .filter(|section| match section {
                InspectorSection::Overview | InspectorSection::Messages => true,
                InspectorSection::Processes => show_processes,
                InspectorSection::Questions => show_questions,
            })
            .collect();
        if pin_key(self, session).is_some() && show_questions {
            order.retain(|s| *s != InspectorSection::Questions);
            order.insert(0, InspectorSection::Questions);
        }
        order
    }

    /// Whether `section` is currently unfolded for `session`.
    pub(crate) fn section_open(&self, session: &Session, section: InspectorSection) -> bool {
        if section == InspectorSection::Processes && session.program == Program::Shell {
            return false;
        }
        if section == InspectorSection::Questions && !has_questions_section(self, session) {
            return false;
        }
        if let Some(key) = pin_key(self, session) {
            if let Some(ov) = self
                .inspector_pin_overrides
                .get(&session.tab_id)
                .filter(|ov| ov.key == key)
            {
                return ov.get(section);
            }
            return section == InspectorSection::Questions;
        }
        self.inspector_sections.is_open(section)
    }

    /// Toggles `section` for `session`. While a waiting item is pinned, edits
    /// only the transient per-tab override so saved state never changes.
    /// Returns the new open state.
    pub(crate) fn toggle_section(&mut self, session: &Session, section: InspectorSection) -> bool {
        if let Some(key) = pin_key(self, session) {
            let entry = self
                .inspector_pin_overrides
                .entry(session.tab_id.clone())
                .or_insert_with(|| PinOverride::new(key.clone()));
            if entry.key != key {
                *entry = PinOverride::new(key);
            }
            let next = !entry.get(section);
            entry.set(section, next);
            return next;
        }
        let next = !self.inspector_sections.is_open(section);
        self.inspector_sections.set_open(section, next);
        next
    }

    /// Unfolds `Questions` for an explicit jump (`⌘J` or "Go to console").
    /// Leaves saved state untouched when a waiting item is pinned.
    pub(crate) fn open_questions_for_jump(&mut self, id: SessionId) {
        let Some((ws, at)) = crate::find_session_location(self, id) else {
            return;
        };
        let session = self.workspaces[ws].sessions[at].clone();
        if let Some(key) = pin_key(self, &session) {
            let entry = self
                .inspector_pin_overrides
                .entry(session.tab_id)
                .or_insert_with(|| PinOverride::new(key.clone()));
            if entry.key != key {
                *entry = PinOverride::new(key);
            }
            entry.questions_open = true;
        } else {
            self.inspector_sections
                .set_open(InspectorSection::Questions, true);
        }
    }

    /// Movable sections for `session` in their effective order (excluding a
    /// pinned waiting `Questions` card).
    pub(crate) fn movable_section_order(&self, session: &Session) -> Vec<InspectorSection> {
        let mut order = self.effective_section_order(session);
        if pin_key(self, session).is_some() {
            order.retain(|s| *s != InspectorSection::Questions);
        }
        order
    }

    /// Returns the active drag if its session matches the current one.
    pub(crate) fn active_section_drag(&self, _session: &Session) -> Option<&SectionDrag> {
        let current = self.current_drag_session()?;
        self.inspector_section_drag
            .as_ref()
            .filter(|drag| drag.session == current)
    }

    /// Whether a live drag is currently active for the current session.
    pub(crate) fn has_active_section_drag(&self) -> bool {
        let Some(current) = self.current_drag_session() else {
            return false;
        };
        self.inspector_section_drag
            .as_ref()
            .is_some_and(|drag| drag.session == current)
    }
}

/// Retained pointer drag session scoped to [`SectionDragOwner`] so any change
/// of Inspector visibility, shown tab, waiting question, or movable section list
/// invalidates pending and recorded gestures immediately.
#[derive(Default)]
pub(crate) struct SectionDragSession {
    owner: Option<SectionDragOwner>,
    session: PointDragSession,
}

impl Rusterm {
    /// Returns the current pointer drag session, replacing it whenever what the
    /// Inspector shows changes (visibility, tab, waiting question, or movable
    /// sections).
    pub(crate) fn current_drag_session(&self) -> Option<PointDragSession> {
        let next = self.inspected().map(|session| SectionDragOwner {
            tab_id: session.tab_id.clone(),
            pin_key: pin_key(self, session),
            movable: self.movable_section_order(session),
        });
        let mut slot = self.section_drag_session.borrow_mut();
        if slot.owner != next {
            slot.owner = next;
            slot.session = PointDragSession::new();
        }
        slot.owner.is_some().then(|| slot.session.clone())
    }

    /// Applies a `Move` event for `handler_session`. Stale sessions are ignored;
    /// a current session updates its own record or replaces any older record
    /// without cancelling the running gesture.
    pub(crate) fn record_section_drag_move(
        &mut self,
        section: InspectorSection,
        handler_session: &PointDragSession,
        slot: usize,
    ) {
        let Some(current) = self.current_drag_session() else {
            return;
        };
        if *handler_session != current {
            return;
        }
        match self.inspector_section_drag.as_mut() {
            Some(existing)
                if existing.session == *handler_session && existing.section == section =>
            {
                existing.target_slot = slot;
            }
            _ => {
                self.inspector_section_drag = Some(SectionDrag {
                    section,
                    session: handler_session.clone(),
                    target_slot: slot,
                });
            }
        }
    }

    /// Applies an `End` event for `handler_session`, committing only when the
    /// recorded drag belongs to this exact session and section.
    pub(crate) fn finish_section_drag(
        &mut self,
        section: InspectorSection,
        handler_session: &PointDragSession,
        slot: usize,
    ) {
        let Some(current) = self.current_drag_session() else {
            return;
        };
        if *handler_session != current {
            return;
        }
        let matches = self
            .inspector_section_drag
            .as_ref()
            .is_some_and(|existing| {
                existing.session == *handler_session && existing.section == section
            });
        if !matches {
            return;
        }
        self.inspector_section_drag = None;
        if let Some(session) = self.inspected().cloned() {
            let movable = self.movable_section_order(&session);
            let _ = self
                .inspector_sections
                .move_section_to_slot(section, &movable, slot);
        }
    }

    /// Cancels any active or pending drag and replaces the drag session so
    /// Surface drops remaining events even if the gesture has not moved yet.
    pub(crate) fn cancel_section_drag(&mut self) {
        self.inspector_section_drag = None;
        self.section_drag_session.borrow_mut().session = PointDragSession::new();
    }

    /// Drops transient pin overrides whose waiting item has ended or changed.
    pub(crate) fn clear_stale_inspector_pin_overrides(&mut self) {
        if self.inspector_pin_overrides.is_empty() {
            return;
        }
        let mut keep = HashSet::new();
        for profile in &self.profiles {
            for ws in &profile.workspaces {
                for session in &ws.sessions {
                    if let (Some(key), Some(ov)) = (
                        pin_key(self, session),
                        self.inspector_pin_overrides.get(&session.tab_id),
                    ) {
                        if ov.key == key {
                            keep.insert(session.tab_id.clone());
                        }
                    }
                }
            }
        }
        self.inspector_pin_overrides
            .retain(|tab_id, _| keep.contains(tab_id));
    }

    /// The tab whose command text and ports are wanted now: the one whose
    /// `Processes` section is unfolded on the screen.
    pub(crate) fn process_detail(&self) -> Option<String> {
        if self.quit_confirmed {
            return None;
        }
        let session = self.inspected()?;
        if session.program == Program::Shell
            || !self.section_open(session, InspectorSection::Processes)
        {
            return None;
        }
        Some(session.tab_id.clone())
    }
}

fn toggle_section_action(
    (_, set_state): Shared,
    ui: &Ui,
    section: InspectorSection,
    return_terminal_focus: bool,
) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut now_open = false;
        let mut locked_notice = false;
        let mut shown = None;
        set_state.update(|rusterm| {
            let Some(session) = rusterm
                .current()
                .and_then(crate::Workspace::current)
                .cloned()
            else {
                return;
            };
            shown = rusterm.shown_live();
            now_open = rusterm.toggle_section(&session, section);
            if now_open && section == InspectorSection::Questions {
                locked_notice = session
                    .live
                    .is_some_and(|id| rusterm.asks.notice_locked.contains(&id));
            }
        });
        if let Some(sessions) = &ui {
            if now_open && locked_notice {
                sessions.focus_node("ask-notice");
            } else if !now_open {
                sessions.focus_node(section.header_id());
            } else if return_terminal_focus {
                sessions.focus(shown);
            }
        }
    })
}

fn waiting_pill(label: &str) -> V {
    V::new(
        Node::new(Role::Group, label)
            .id("inspector-section-questions-badge")
            .styled(
                Style::row()
                    .height(Length::Px(18.))
                    .radius(9.)
                    .padding_edges(Edges {
                        left: 7.,
                        right: 7.,
                        top: 0.,
                        bottom: 0.,
                    })
                    .align(Align::Center)
                    .background(WARNING_CONTAINER)
                    .shrink(0.),
            ),
    )
    .children([medium(label, 11., WAITING)])
}

fn section_summary(
    app: &Rusterm,
    session: &Session,
    section: InspectorSection,
    tab: Option<&TabProcesses>,
    waiting: bool,
) -> Option<V> {
    match section {
        InspectorSection::Overview => {
            let summary = overview_summary(app, session)?;
            let shown = fitted(&summary, 120., 11.);
            Some(group(
                "",
                Style::row().shrink(0.).clip(true),
                [text(&shown, 11., ON_SURFACE_VARIANT)],
            ))
        }
        InspectorSection::Processes => {
            let summary = processes_summary(app, session, tab)?;
            Some(group(
                "",
                Style::row().shrink(0.),
                [text(&summary, 11., ON_SURFACE_VARIANT)],
            ))
        }
        InspectorSection::Questions => {
            if waiting {
                Some(waiting_pill("1 waits"))
            } else {
                Some(group(
                    "",
                    Style::row().shrink(0.),
                    [text("None", 11., ON_SURFACE_VARIANT)],
                ))
            }
        }
        InspectorSection::Messages => {
            let count = app.msg_queue.count_for_tab(&session.tab_id);
            if count > 0 {
                let label = format!("{count} waiting");
                Some(
                    V::new(
                        Node::new(Role::Group, label.as_str())
                            .id("inspector-section-messages-badge")
                            .styled(
                                Style::row()
                                    .height(Length::Px(18.))
                                    .radius(9.)
                                    .padding_edges(Edges {
                                        left: 7.,
                                        right: 7.,
                                        top: 0.,
                                        bottom: 0.,
                                    })
                                    .align(Align::Center)
                                    .background(SECONDARY_CONTAINER)
                                    .shrink(0.),
                            ),
                    )
                    .children([medium(&label, 11., ON_SECONDARY_CONTAINER)]),
                )
            } else {
                Some(group(
                    "",
                    Style::row().shrink(0.),
                    [text("None waiting", 11., ON_SURFACE_VARIANT)],
                ))
            }
        }
    }
}

fn move_section_action(
    (_, set_state): Shared,
    ui: &Ui,
    section: InspectorSection,
    delta: isize,
) -> Action {
    let ui = ui.clone();
    action(move || {
        let mut moved = false;
        set_state.update(|rusterm| {
            let Some(session) = rusterm
                .current()
                .and_then(crate::Workspace::current)
                .cloned()
            else {
                return;
            };
            if section == InspectorSection::Questions && pin_key(rusterm, &session).is_some() {
                return;
            }
            let movable = rusterm.movable_section_order(&session);
            moved = rusterm
                .inspector_sections
                .move_visible_by(section, &movable, delta);
        });
        if moved {
            if let Some(sessions) = &ui {
                sessions.focus_node(section.header_id());
                sessions.scroll_to_child_top("inspector-scroll", section.header_id());
            }
        }
    })
}

struct HeaderDrag {
    can_drag: bool,
    session: PointDragSession,
    movable_ids: Rc<[String]>,
}

fn section_header(
    section: InspectorSection,
    open: bool,
    summary: Option<V>,
    drag: HeaderDrag,
    state: Shared,
    ui: &Ui,
) -> V {
    let HeaderDrag {
        can_drag,
        session: drag_session,
        movable_ids,
    } = drag;
    let chevron = if open {
        MaterialSymbol::ArrowDropDown
    } else {
        MaterialSymbol::PlayArrow
    };
    let mut children = vec![
        symbol(
            &format!("{}-chevron", section.header_id()),
            chevron,
            ON_SURFACE_VARIANT,
        ),
        medium(section.label(), 13., ON_SURFACE),
        spacer(),
    ];
    children.extend(summary);
    let key_ui = ui.clone();
    let header_btn = V::new(
        crate::look::focusable(
            Role::Button,
            section.label(),
            Style::row()
                .height(Length::Px(HEADER_HEIGHT))
                .gap(7.)
                .padding_edges(Edges {
                    left: 10.,
                    right: if can_drag { 4. } else { 10. },
                    top: 0.,
                    bottom: 0.,
                })
                .radius(12.)
                .align(Align::Center)
                .state_layer(ON_SURFACE)
                .clip(true)
                .grow(1.),
        )
        .id(section.header_id())
        .disclosure_expanded(open)
        .shrink_to_fit_width(),
    )
    .children(children)
    .cursor(CursorStyle::Pointer)
    .on_key(move |press| {
        if press.modifiers == surface_app::Modifiers::default() {
            return matches!(press.key, surface_app::Key::Enter | surface_app::Key::Space)
                .then(|| toggle_section_action(state, &key_ui, section, false));
        }
        if press.modifiers
            == (surface_app::Modifiers {
                alt: true,
                ..surface_app::Modifiers::default()
            })
        {
            let delta = match press.key {
                surface_app::Key::ArrowUp => -1,
                surface_app::Key::ArrowDown => 1,
                _ => return None,
            };
            return Some(move_section_action(state, &key_ui, section, delta));
        }
        None
    })
    .on_press(toggle_section_action(state, ui, section, true));

    if !can_drag {
        return header_btn;
    }

    let (_, set_state) = state;
    let handler_session = drag_session.clone();
    let grip = V::new(
        Node::new(Role::Group, GRIP_LABEL)
            .id(section.grip_id())
            .styled(
                Style::row()
                    .width(Length::Px(GRIP_WIDTH))
                    .height(Length::Px(HEADER_HEIGHT))
                    .justify(Align::Center)
                    .align(Align::Center)
                    .shrink(0.),
            ),
    )
    .children([symbol(
        &format!("inspector-grip-icon-{}", section.id()),
        MaterialSymbol::DragIndicator,
        ON_SURFACE_VARIANT,
    )])
    .cursor(CursorStyle::Grab)
    .on_point_drag_with_layout(drag_session, movable_ids, move |drag, _bounds, layout| {
        let mut card_bounds: Vec<(InspectorSection, surface::Rect)> = layout
            .targets()
            .filter_map(|(id, target)| {
                let sec = InspectorSection::parse(id.strip_prefix("inspector-card-")?)?;
                Some((sec, target?.bounds))
            })
            .collect();
        card_bounds.sort_by(|a, b| a.1.y.total_cmp(&b.1.y));
        match drag {
            PointDrag::Tap { .. } => None,
            PointDrag::Cancel => {
                let session_token = handler_session.clone();
                Some(action(move || {
                    set_state.update(|rusterm| {
                        if rusterm.current_drag_session().as_ref() == Some(&session_token) {
                            rusterm.cancel_section_drag();
                        }
                    });
                }))
            }
            PointDrag::Move { position, .. } => {
                let slot = insertion_slot(position.1, &card_bounds);
                let session_token = handler_session.clone();
                Some(action(move || {
                    set_state.update(|rusterm| {
                        rusterm.record_section_drag_move(section, &session_token, slot);
                    });
                }))
            }
            PointDrag::End { position, .. } => {
                let slot = insertion_slot(position.1, &card_bounds);
                let session_token = handler_session.clone();
                Some(action(move || {
                    set_state.update(|rusterm| {
                        rusterm.finish_section_drag(section, &session_token, slot);
                    });
                }))
            }
            _ => None,
        }
    });

    View::new(
        Node::new(Role::Group, "")
            .styled(Style::row().align(Align::Center).shrink(0.))
            .shrink_to_fit_width(),
    )
    .children([header_btn, grip])
}

/// Layout flags for rendering one Inspector section card.
pub(crate) struct CardState<'a> {
    pub section: InspectorSection,
    pub open: bool,
    pub waiting: bool,
    pub pinned: bool,
    pub dragging: bool,
    pub drag_session: PointDragSession,
    pub movable_ids: Rc<[String]>,
    pub grow: bool,
    pub min_height: f32,
    pub explicit_height: Option<f32>,
    pub body: Option<V>,
    pub tab: Option<&'a TabProcesses>,
}

/// One section card (header + optional body).
pub(crate) fn section_card(
    app: &Rusterm,
    session: &Session,
    card: CardState<'_>,
    state: Shared,
    ui: &Ui,
) -> V {
    let CardState {
        section,
        open,
        waiting,
        pinned,
        dragging,
        drag_session,
        movable_ids,
        grow,
        min_height,
        explicit_height,
        body,
        tab,
    } = card;
    let can_drag = !(section == InspectorSection::Questions && pinned);
    let summary = section_summary(app, session, section, tab, waiting);
    let header = section_header(
        section,
        open,
        summary,
        HeaderDrag {
            can_drag,
            session: drag_session,
            movable_ids,
        },
        state,
        ui,
    );
    let mut style = Style::column()
        .radius(12.)
        .background(if dragging { SURFACE_HIGH } else { SURFACE })
        .clip(true);
    if dragging {
        style = style.border(CARD_DRAG_BORDER, PRIMARY);
    } else if section == InspectorSection::Questions && pinned {
        style = style.border(CARD_PINNED_BORDER, WAITING);
    }
    if grow {
        style = style.grow(1.);
        style.min_height = min_height;
    } else if let Some(h) = explicit_height {
        style = style.height(Length::Px(h)).shrink(0.);
    } else {
        style = style.shrink(0.);
    }
    let bounded = grow || explicit_height.is_some();
    let mut children = vec![header];
    if let Some(body_view) = body {
        let mut body_style = Style::column()
            .padding_edges(Edges {
                left: 10.,
                right: 10.,
                top: CARD_BODY_TOP,
                bottom: CARD_BODY_BOTTOM,
            })
            .gap(9.)
            .clip(true);
        body_style = if bounded {
            body_style.grow(1.)
        } else {
            body_style.shrink(0.)
        };
        let node = Node::new(Role::Group, "")
            .styled(body_style)
            .shrink_to_fit_width();
        let node = if bounded {
            node.shrink_to_fit_height()
        } else {
            node
        };
        children.push(View::new(node).children([body_view]));
    }
    let card_node = Node::new(Role::Group, section.label())
        .id(format!("inspector-card-{}", section.id()))
        .styled(style)
        .shrink_to_fit_width();
    let card_node = if grow {
        card_node.shrink_to_fit_height()
    } else {
        card_node
    };
    View::new(card_node).children(children)
}

/// Returns the cached `TabProcesses` snapshot for `session`, if available.
pub(crate) fn tab_processes(session: &Session, ui: &Ui) -> Option<TabProcesses> {
    ui.as_ref().and_then(|sessions| {
        sessions
            .processes()
            .into_iter()
            .find(|tab| tab.tab_id == session.tab_id)
    })
}

/// Returns the current wall clock in Unix microseconds for process durations.
pub(crate) fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_micros() as u64)
}

/// Tells the sampler which tab has its Processes section unfolded, whenever
/// that changes.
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
