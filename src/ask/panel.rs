//! The question below the terminal, as the artboards "Next: Questions of
//! agents" and the 2026-12-29 interactive prototype draw it. Every control has
//! a name for a screen reader, and none takes the keyboard by itself.

use std::rc::Rc;

use surface::{Align, Color, Length, Node, Role, Style, TextSpan, TextWrap};
use surface_app::{
    CursorStyle, Key, KeyPress, Modifiers, PointerButton, PointerInput, PointerPhase, View,
};
use surface_material::MaterialSymbol;
use weave_desktop::{action, Action};

use super::once::{once, whole};
use super::window::{act, Act, ActTarget, NoticeOrigin, StepContext, Waiting};
use crate::live::{RepeatKey, SessionId};
use crate::look::{
    focusable, DIALOG, DONE, ON_SECONDARY_CONTAINER, ON_SURFACE, ON_SURFACE_VARIANT, OUTLINE,
    PRIMARY, PRIMARY_CONTAINER, SECONDARY_CONTAINER, SURFACE_HIGH, SURFACE_LOWEST, UI_FONT_FAMILY,
    WAITING,
};
use crate::sessions::Sessions;
use crate::view::{control, gap, group, icon_button, pad, symbol, type_style, V};
use crate::{Rusterm, Session, Shared, Ui};

/// Below this room for the panel the option description wraps below its label.
const NARROW: f32 = 640.;
/// Short label+description character budget that fits cleanly on one wide row.
const COMPACT_ROW_CHARS: usize = 56;
/// Minimum height of each vertical option row.
const OPTION_MIN_HEIGHT: f32 = 42.;
/// Comfortable reading measure for stacked long option text on wide windows.
const LONG_OPTION_MAX_WIDTH: f32 = 620.;
/// What the sidebar and the Inspector take from the window.
const SIDEBAR: f32 = 264.;
/// What the window shows above and below the terminal and the panel.
const CHROME: f32 = 162.;
/// Below this height of the window the panel takes a larger part of it.
const SMALL: f32 = 700.;
/// The rows of the terminal that the panel leaves, and the room around them.
const ROWS: f32 = 6.;
const AROUND_ROWS: f32 = 32.;
/// What a notice above the panel takes.
const NOTICE: f32 = 62.;
/// The lowest height that the panel is held to: its header, its buttons and a
/// little between them.
const LOW: f32 = 150.;
/// The width of the thumb of a scroll bar.
const SCROLL_BAR: f32 = 10.;
/// The notice. It takes the keyboard when the question that had it goes.
const HOLD: &str = "ask-notice";

/// Where keyboard focus moves after an ask action completes.
#[derive(Clone, Copy)]
enum FocusAfter {
    FirstNode,
    SendOrFirst(bool),
    Option(usize),
    ForwardConfirm,
}

/// Non-input navigation context for the currently shown step.
#[derive(Clone, Copy)]
struct NavCtx {
    /// `(options_count, multiple)` while on a question step; `None` on Review.
    at_question: Option<(usize, bool)>,
    /// Option index that currently has keyboard focus (if any).
    from_option: Option<usize>,
    /// Whether Review step allows stepping right (false on Review).
    allow_right: bool,
}

impl NavCtx {
    fn for_waiting(one: &Waiting) -> Self {
        let at_question = one
            .questions
            .get(one.draft.at)
            .map(|q| (q.options.len(), q.multiple));
        Self {
            at_question,
            from_option: None,
            allow_right: at_question.is_some(),
        }
    }

    fn with_option(self, option: usize) -> Self {
        Self {
            from_option: Some(option),
            ..self
        }
    }
}

/// What the controls of one panel need.
#[derive(Clone)]
struct Of {
    shared: Shared,
    sessions: Rc<Sessions>,
    id: SessionId,
    /// The question that the panel was drawn for.
    token: Rc<str>,
    /// Transfer generation of the drawn question (`None` when no waiting question).
    generation: Option<u64>,
    /// The step and edit state that this panel was drawn for (`None` when no waiting question).
    step: Option<StepContext>,
}

impl Of {
    fn step_for(&self, what: &Act) -> Option<StepContext> {
        match what {
            Act::Fold(_) | Act::Dismiss { .. } => None,
            _ => self.step,
        }
    }

    fn clear_pending_pointer(&self) {
        self.shared.0.with(|h| {
            if let Some(one) = h.asks.of(self.id).filter(|w| *w.token == *self.token) {
                one.clear_pending_pointer();
            }
        });
    }

    fn does(&self, what: Act) -> Action {
        let of = self.clone();
        action(move || {
            let step = of.step_for(&what);
            act(
                of.shared,
                &of.sessions,
                ActTarget {
                    id: of.id,
                    token: &of.token,
                    generation: of.generation,
                },
                step,
                None,
                what.clone(),
            );
        })
    }

    /// Runs `what` and, when applied on the same question, moves focus.
    fn act_and_focus(
        &self,
        what: Act,
        after: FocusAfter,
        pointer_control: Option<String>,
    ) -> Action {
        let of = self.clone();
        action(move || {
            let step = of.step_for(&what);
            if !act(
                of.shared,
                &of.sessions,
                ActTarget {
                    id: of.id,
                    token: &of.token,
                    generation: of.generation,
                },
                step,
                pointer_control.as_deref(),
                what.clone(),
            ) {
                return;
            }
            let node = of.shared.0.with(|h| {
                let same = h.asks.of(of.id).is_some_and(|one| *one.token == *of.token);
                if !same {
                    return None;
                }
                match after {
                    FocusAfter::FirstNode => super::window::first_node(h),
                    FocusAfter::SendOrFirst(single_question) => {
                        if single_question {
                            Some("ask-send".to_owned())
                        } else {
                            super::window::first_node(h)
                        }
                    }
                    FocusAfter::Option(option) => Some(format!("ask-option-{option}")),
                    FocusAfter::ForwardConfirm => Some("ask-forward-cancel".to_owned()),
                }
            });
            if let Some(node) = node {
                of.sessions.focus_node(&node);
            }
        })
    }

    /// Runs `what` and moves keyboard focus to the target node of the active step.
    fn goes(&self, what: Act) -> Action {
        self.act_and_focus(what, FocusAfter::FirstNode, None)
    }

    /// Pointer variant of [`Self::goes`] that attributes any transition click to `control_id`.
    fn goes_from(&self, control_id: &str, what: Act) -> Action {
        self.act_and_focus(what, FocusAfter::FirstNode, Some(control_id.to_owned()))
    }

    /// Single-choice pick + advance (or focus Answer on a single-question call).
    fn choose_and_go(
        &self,
        option: usize,
        from_key: bool,
        single_question: bool,
        pointer_control: Option<String>,
    ) -> Action {
        self.act_and_focus(
            Act::ChooseAndGo { option, from_key },
            FocusAfter::SendOrFirst(single_question),
            pointer_control,
        )
    }

    /// Multi-choice Enter on a focused option: add without duplicating/clearing, then advance.
    fn add_and_go(&self, option: usize, single_question: bool) -> Action {
        self.act_and_focus(
            Act::AddAndGo { option },
            FocusAfter::SendOrFirst(single_question),
            None,
        )
    }

    fn to_terminal(&self) -> Action {
        let of = self.clone();
        action(move || of.sessions.focus(Some(of.id)))
    }

    fn to_node(&self, node: String) -> Action {
        let of = self.clone();
        action(move || {
            of.sessions.focus_node(&node);
        })
    }

    /// Focuses option `option` in the current question and clears any Enter guard.
    fn focus_option(&self, option: usize) -> Action {
        self.act_and_focus(Act::FocusOption(option), FocusAfter::Option(option), None)
    }

    /// Toggles/picks the choice `option` and puts the keyboard on it.
    fn picks(&self, option: usize) -> Action {
        self.act_and_focus(Act::Pick(option), FocusAfter::Option(option), None)
    }

    /// Folds the panel. The keyboard goes back to the terminal.
    fn folds(&self, from_enter: bool) -> Action {
        let of = self.clone();
        action(move || {
            act(
                of.shared,
                &of.sessions,
                ActTarget {
                    id: of.id,
                    token: &of.token,
                    generation: of.generation,
                },
                None,
                None,
                Act::Fold(true),
            );
            if from_enter {
                of.sessions.focus_after_key(of.id, RepeatKey::Enter);
            } else {
                of.sessions.focus(Some(of.id));
            }
        })
    }

    /// Guards against rapid same-spot double-clicks across step transitions while
    /// recording `(control_id, position)` for subsequent transitions.
    fn pointer_guard(
        &self,
        control_id: String,
    ) -> impl Fn(PointerInput) -> Option<Action> + 'static {
        let of = self.clone();
        move |input| {
            if input.phase != PointerPhase::Down || input.button != Some(PointerButton::Primary) {
                return None;
            }
            let blocked = of.shared.0.with(|h| {
                let Some(one) = h.asks.of(of.id).filter(|w| *w.token == *of.token) else {
                    return false;
                };
                if one.is_same_spot_double_click(input.position, input.click_count) {
                    return true;
                }
                one.record_pending_pointer(&control_id, input.position);
                false
            });
            blocked.then(|| of.does(Act::Noop))
        }
    }
}

/// The panel of the shown tab, or what it says of its last question.
pub(crate) fn view(app: &Rusterm, session: &Session, state: Shared, ui: &Ui) -> Option<Vec<V>> {
    let id = session.live?;
    let sessions = Rc::clone(ui.as_ref()?);
    let waiting = app.asks.of(id);
    let token = waiting.map_or("", |one| &one.token);
    let generation = waiting.map(|one| one.generation);
    let step = waiting.map(Waiting::step_context);
    let of = Of {
        shared: state,
        sessions,
        id,
        token: token.into(),
        generation,
        step,
    };
    let terminal = crate::live::input_node(id);
    let mut shown = Vec::new();
    // What became of an earlier question stays above the next one.
    if let Some(copy) = app.asks.notices.get(&id) {
        let back = app.asks.went_back.contains(&id);
        let locked = app.asks.notice_locked.contains(&id);
        let origin = app
            .asks
            .notice_origin
            .get(&id)
            .copied()
            .unwrap_or(NoticeOrigin::Local);
        let origin_name = match origin {
            NoticeOrigin::Forwarded(Some(oid)) => app.session_display_name(oid),
            _ => None,
        };
        shown.push(left(
            copy.join("\n\n"),
            back,
            locked,
            origin,
            origin_name.as_deref(),
            &of,
        ));
    }
    if let Some(returned_msg) = app.asks.returned.get(&id) {
        shown.push(returned_banner(returned_msg, &of));
    }
    if let Some(fwd) = app.asks.forwarded_from(id) {
        shown.push(forwarded_strip(app, fwd, &of));
    }
    match waiting {
        Some(one) => {
            let panel = match one.draft.folded {
                true => folded(one, &of),
                false => open(app, session, one, &of),
            };
            let locked = app.asks.notice_locked.contains(&id);
            let held = match app.asks.notices.contains_key(&id) {
                true => HOLD,
                false => &terminal,
            };
            shown.push(match one.fresh.is_some() || locked {
                // It has just taken the place of another one, or the safe
                // cancellation notice holds focus. A click or key meant for the
                // previous question reaches neither this one nor the terminal.
                true => panel.without_interaction(Some(held)),
                false => panel,
            });
        }
        None => {
            if let Some(said) = app.asks.answered.get(&id) {
                shown.push(answered(&said.1));
            }
        }
    }
    if shown.is_empty() {
        return None;
    }
    let wrap = View::new(
        Node::new(Role::Group, "")
            .styled(Style::column().grow(1.).gap(4.))
            .shrink_to_fit_width(),
    )
    .children(shown)
    // The first one that is there: the notice, else the terminal.
    .restore_focus_in_subtree_on_removal(HOLD)
    .restore_focus_in_subtree_on_removal(terminal);
    Some(vec![
        group("", Style::row(), [pad(8.), wrap, pad(8.)]),
        gap(4.),
    ])
}

/// Text that takes as many lines as it needs, with an optional stable ID.
fn wrapped_id(id: Option<&str>, content: &str, style: Style) -> V {
    let mut node = Node::new(Role::Text, content)
        .text_spans(vec![TextSpan::new(content)])
        .styled(style)
        .shrink_to_fit_width();
    if let Some(id) = id {
        node = node.id(id);
    }
    once(node)
}

/// Text that takes as many lines as it needs.
fn wrapped(content: &str, style: Style) -> V {
    wrapped_id(None, content, style)
}

/// One line. A text node with `text` alone loses the foot of its letters at
/// these sizes, so this has spans.
fn label(content: &str, size: f32, color: Color, weight: u16) -> V {
    once(line_of(content, size, color, weight))
}

fn line_of(content: &str, size: f32, color: Color, weight: u16) -> Node {
    let style = type_style(size, color, UI_FONT_FAMILY).font_weight(weight);
    Node::new(Role::Text, content)
        .text_spans(vec![TextSpan::new(content)])
        .styled(style)
}

/// One line that takes the room of its row, and is cut with "…".
fn one_line(content: &str, size: f32, color: Color, weight: u16) -> Node {
    let style = type_style(size, color, UI_FONT_FAMILY)
        .font_weight(weight)
        .height(Length::Px(size * 1.5))
        .grow(1.)
        .width(Length::Px(0.));
    Node::new(Role::Text, content)
        .text(content)
        .text_wrap(TextWrap::words().max_lines(1))
        .styled(style)
}

fn medium(content: &str, size: f32, color: Color) -> V {
    label(content, size, color, 500)
}

/// A text button. `resume_notice::button` draws its word with `text`.
fn word(id: &str, name: &str, press: Action) -> V {
    let style = Style::row()
        .height(Length::Px(32.))
        .radius(16.)
        .align(Align::Center)
        .state_layer(PRIMARY);
    control(
        id,
        name,
        style,
        [pad(10.), medium(name, 13., PRIMARY), pad(10.)],
    )
    .suppress_repeated_activation()
    .on_press(press)
}

fn plain(content: &str, size: f32, color: Color) -> V {
    wrapped(content, type_style(size, color, UI_FONT_FAMILY))
}

/// A column that takes the room of its row, whatever its text would like to
/// have, so that the text wraps. Only for a child of a row.
fn column(spacing: f32, children: impl IntoIterator<Item = V>) -> V {
    let style = Style::column().grow(1.).gap(spacing);
    View::new(
        Node::new(Role::Group, "")
            .styled(style)
            .shrink_to_fit_width(),
    )
    .children(children)
}

/// A column that takes the width of the column it is in.
fn stack(spacing: f32, children: impl IntoIterator<Item = V>) -> V {
    View::new(
        Node::new(Role::Group, "")
            .styled(Style::column().gap(spacing).shrink(0.))
            .shrink_to_fit_width(),
    )
    .children(children)
}

/// What the panel has between its header and its buttons. It scrolls when the
/// panel has not the height for all of it.
fn body(one: &Waiting, parts: Vec<V>) -> V {
    // Each question has a scroll area of its own, so that none starts where
    // another one was left.
    let node = Node::new(Role::Group, "The question and its answers")
        .id(format!("ask-scroll-{}-{}", one.token, one.draft.at))
        .persistent_scrollbar()
        .styled(Style::column().clip(true))
        .shrink_to_fit_width()
        .shrink_to_fit_height();
    // The thumb of the scroll bar lies over what is at the right edge.
    let beside = Node::new(Role::Group, "")
        .styled(Style::row().shrink(0.))
        .shrink_to_fit_width();
    let inside = View::new(beside).children([column(8., parts), pad(SCROLL_BAR)]);
    View::new(node)
        .children([inside])
        .on_scroll_input(|_| None)
        .vertical_touch_scroll()
        .accessibility_scroll_pages()
}

/// The most height of the panel: half of what it shares with the terminal, 60 %
/// in a small window, and never the last rows of the terminal.
fn height(app: &Rusterm) -> f32 {
    let area = app.window.1 - CHROME;
    let share = if app.window.1 < SMALL { 0.6 } else { 0.5 };
    let rows = ROWS * crate::cells::line_height(app.font_size) + AROUND_ROWS;
    let session = app.current().and_then(|ws| ws.current()?.live);
    let notice = match session.is_some_and(|id| app.asks.notices.contains_key(&id)) {
        true => NOTICE,
        false => 0.,
    };
    (area * share).min(area - rows - notice).max(LOW)
}

/// The panel.
fn panel(app: &Rusterm, name: String, parts: Vec<V>) -> V {
    let mut style = frame_style(14.);
    style.max_height = Length::Px(height(app));
    let node = Node::new(Role::Group, name)
        .id("ask-panel")
        .styled(style)
        .shrink_to_fit_width()
        .shrink_to_fit_height();
    View::new(node).children(parts)
}

fn row(spacing: f32, children: impl IntoIterator<Item = V>) -> V {
    group("", Style::row().align(Align::Center).gap(spacing), children)
}

fn frame_style(padding: f32) -> Style {
    Style::column()
        .background(DIALOG)
        .border(1., OUTLINE)
        .radius(14.)
        .padding(padding)
        .gap(8.)
        .clip(true)
}

/// The frame of the lines that stand for the panel.
fn frame(node: Node, id: &str, padding: f32, children: Vec<V>) -> V {
    let style = frame_style(padding).shrink(0.);
    View::new(node.id(id).styled(style).shrink_to_fit_width()).children(children)
}

fn ago(one: &Waiting) -> String {
    match one.since.elapsed().as_secs() / 60 {
        0 => "just now".to_owned(),
        minutes => format!("{minutes} min ago"),
    }
}

fn open(app: &Rusterm, session: &Session, one: &Waiting, of: &Of) -> V {
    let count = one.questions.len();
    let at = one.draft.at;
    let nav = NavCtx::for_waiting(one);
    let is_forwarded = one.is_forwarded();
    let queue_len = app.asks.queue_len(of.id);
    let origin_name = app
        .session_display_name(one.origin)
        .unwrap_or_else(|| session.display_name().to_owned());
    let title = if is_forwarded {
        format!("From {origin_name}")
    } else {
        format!("{} asks", session.display_name())
    };
    // With little room the names of several questions have a line of their
    // own, always arranged horizontally.
    let inline = count > 1 && !narrow(app);
    let mut about = Vec::new();
    if is_forwarded || queue_len > 1 {
        about.push(whole(
            line_of(&format!("Pending 1 / {queue_len}"), 12., WAITING, 600).id("ask-queue-count"),
        ));
    }
    about.push(whole(line_of(&title, 13., ON_SURFACE, 500).id(
        if is_forwarded {
            "ask-source"
        } else {
            "ask-title"
        },
    )));
    if !is_forwarded {
        about.push(whole(
            line_of(
                &format!("{}, {}", one.program.label(), ago(one)),
                12.,
                ON_SURFACE_VARIANT,
                400,
            )
            .id("ask-by"),
        ));
    }
    if let Some(next_q) = app.asks.next_after(of.id) {
        if is_forwarded || next_q.origin != of.id {
            let next_name = app
                .session_display_name(next_q.origin)
                .unwrap_or_else(|| "worker".to_owned());
            about.push(whole(
                line_of(&format!("Next: {next_name}"), 12., ON_SURFACE_VARIANT, 400)
                    .id("ask-queue-next"),
            ));
        }
    }
    about.push(group("", Style::default().grow(1.), []));
    if inline {
        about.extend((0..count).map(|n| name_of(one, n, of, false)));
    }
    let about = group(
        "",
        Style::row()
            .grow(1.)
            .width(Length::Px(0.))
            .align(Align::Center)
            .gap(8.)
            .clip(true),
        about,
    );
    let console_live = app.workspace_console_for_session(of.id).live();
    let show_forward = !is_forwarded && console_live.is_some_and(|dest| dest != of.id);
    let fold_keys = of.clone();
    let close_keys = of.clone();
    let close_tab_to_first =
        nav.at_question.is_some() && (count == 1 || inline || one.draft.editing.is_some());
    let mut head = vec![symbol("ask-symbol", MaterialSymbol::Help, WAITING), about];
    if show_forward {
        let fwd_keys = of.clone();
        head.push(
            word(
                "ask-forward",
                "Forward to console",
                of.act_and_focus(Act::StartForwardConfirm, FocusAfter::ForwardConfirm, None),
            )
            .on_key(move |press| {
                if let Some(action) = nav_key_action(&fwd_keys, nav, press) {
                    return Some(action);
                }
                (unmodified(press) && !press.repeat && press.key == Key::Enter).then(|| {
                    fwd_keys.act_and_focus(
                        Act::StartForwardConfirm,
                        FocusAfter::ForwardConfirm,
                        None,
                    )
                })
            }),
        );
    }
    head.push(
        icon_button(
            "ask-fold",
            "Fold the question",
            32.,
            MaterialSymbol::KeyboardArrowDown,
        )
        .suppress_repeated_activation()
        .on_press(of.folds(false))
        .on_key(move |press| {
            if let Some(action) = nav_key_action(&fold_keys, nav, press) {
                return Some(action);
            }
            (unmodified(press) && !press.repeat && press.key == Key::Enter)
                .then(|| fold_keys.folds(true))
        }),
    );
    head.push(
        icon_button("ask-close", "Do not answer", 32., MaterialSymbol::Close)
            .suppress_repeated_activation()
            .on_press(of.does(Act::Dismiss { from_enter: false }))
            .on_key(move |press| {
                if let Some(action) = nav_key_action(&close_keys, nav, press) {
                    return Some(action);
                }
                if !unmodified(press) {
                    return None;
                }
                match press.key {
                    Key::Enter if !press.repeat => {
                        Some(close_keys.does(Act::Dismiss { from_enter: true }))
                    }
                    Key::Tab if close_tab_to_first => Some(close_keys.focus_option(0)),
                    _ => None,
                }
            }),
    );
    let mut all = vec![group(
        "",
        Style::row()
            .height(Length::Px(32.))
            .align(Align::Center)
            .gap(8.)
            .shrink(0.),
        head,
    )];
    if one.draft.confirming_forward {
        let console_name = console_live
            .and_then(|cid| app.session_display_name(cid))
            .unwrap_or_else(|| "console".to_owned());
        let confirm_keys = of.clone();
        let cancel_keys = of.clone();
        let seq = one.draft.confirm_forward_seq;
        let confirm_act = of.does(Act::ForwardToConsole { seq, key: None });
        let cancel_act = of.act_and_focus(Act::CancelForwardConfirm, FocusAfter::FirstNode, None);
        let confirm_btn =
            word("ask-forward-confirm", "Forward", confirm_act).on_key(move |press| {
                if matches!(press.key, Key::Enter | Key::Space)
                    && (press.repeat || !unmodified(press))
                {
                    return Some(confirm_keys.does(Act::Noop));
                }
                match press.key {
                    Key::Escape if unmodified(press) => Some(confirm_keys.act_and_focus(
                        Act::CancelForwardConfirm,
                        FocusAfter::FirstNode,
                        None,
                    )),
                    Key::Enter if unmodified(press) => {
                        Some(confirm_keys.does(Act::ForwardToConsole {
                            seq,
                            key: Some(RepeatKey::Enter),
                        }))
                    }
                    Key::Space if unmodified(press) => {
                        Some(confirm_keys.does(Act::ForwardToConsole {
                            seq,
                            key: Some(RepeatKey::Space),
                        }))
                    }
                    _ => None,
                }
            });
        let cancel_btn = word("ask-forward-cancel", "Cancel", cancel_act).on_key(move |press| {
            if matches!(press.key, Key::Enter | Key::Space) && (press.repeat || !unmodified(press))
            {
                return Some(cancel_keys.does(Act::Noop));
            }
            match press.key {
                Key::Escape if unmodified(press) => Some(cancel_keys.act_and_focus(
                    Act::CancelForwardConfirm,
                    FocusAfter::FirstNode,
                    None,
                )),
                _ => None,
            }
        });
        let bar = row(
            10.,
            [
                label(
                    &format!("Move this question and draft to {console_name}?"),
                    12.,
                    ON_SURFACE,
                    500,
                ),
                group("", Style::default().grow(1.), []),
                cancel_btn,
                confirm_btn,
            ],
        );
        all.push(frame(
            Node::new(Role::Group, "Forward to console"),
            "ask-forward-bar",
            6.,
            vec![bar],
        ));
    }
    if count > 1 && !inline {
        let names = (0..count).map(|n| name_of(one, n, of, true));
        let style = Style::row().height(Length::Px(32.)).gap(4.).shrink(0.);
        all.push(group("", style, names));
    }
    let (parts, buttons, shortcuts) = match at == count {
        true => list(one, of),
        false => question(app, one, of),
    };
    all.extend([body(one, parts), buttons, shortcuts]);
    let name = format!("Question of the agent in {}", session.display_name());
    panel(app, name, all)
}

/// A line that does not wrap.
fn plain_line(content: &str) -> V {
    label(content, 12., ON_SURFACE_VARIANT, 400)
}

/// The name of the question `n` at the top. In a line of their own the names
/// share it, and each is cut to what it gets. Locked while editing from review.
fn name_of(one: &Waiting, n: usize, of: &Of, shares: bool) -> V {
    let question = &one.questions[n];
    let chosen = one.draft.at == n;
    let locked = one.draft.editing.is_some();
    let done = one.is_answered(n) && !chosen;
    let color = match (chosen, locked) {
        (true, _) => ON_SECONDARY_CONTAINER,
        (false, true) => OUTLINE,
        (false, false) => ON_SURFACE_VARIANT,
    };
    let mut style = Style::row()
        .height(Length::Px(32.))
        .radius(16.)
        .align(Align::Center)
        .gap(6.)
        .clip(true)
        .state_layer(ON_SURFACE);
    if chosen {
        style = style.background(SECONDARY_CONTAINER);
    }
    // In the line of the header it gives way, and its name ends in "…".
    style = match shares {
        true => style.grow(1.).width(Length::Px(0.)),
        false => style.shrink(1.),
    };
    let name = format!("Question {}: {}", n + 1, question.name);
    let node = focusable(Role::Tab, name, style)
        .id(format!("ask-tab-{n}"))
        .selected(chosen)
        .disabled(locked)
        .shrink_to_fit_width();
    let mark = match done {
        true => symbol(&format!("ask-tab-{n}-done"), MaterialSymbol::Check, DONE),
        // It keeps its width whatever the names need.
        false => {
            whole(line_of(&(n + 1).to_string(), 12., color, 500).id(format!("ask-tab-{n}-number")))
        }
    };
    let view = View::new(node).children([
        pad(6.),
        mark,
        match shares {
            true => {
                View::new(one_line(&question.name, 12., color, 500).id(format!("ask-tab-{n}-name")))
            }
            // As wide as its text, and cut when the row has less.
            false => View::new(
                Node::new(Role::Text, question.name.as_str())
                    .id(format!("ask-tab-{n}-name"))
                    .text(question.name.as_str())
                    .text_wrap(TextWrap::words().max_lines(1))
                    .styled(
                        type_style(12., color, UI_FONT_FAMILY)
                            .font_weight(500)
                            .height(Length::Px(18.))
                            .shrink(1.),
                    ),
            ),
        },
        pad(6.),
    ]);
    if locked {
        view
    } else {
        let tab_id = format!("ask-tab-{n}");
        let press = if one.draft.at == one.questions.len() {
            Act::EditFromReview(n)
        } else {
            Act::At(n)
        };
        let nav = NavCtx::for_waiting(one);
        let tab_to_first = nav.at_question.is_some() && shares && n + 1 == one.questions.len();
        let keys = of.clone();
        let handle = one.press_handle(&tab_id, || of.goes_from(&tab_id, press));
        view.cursor(CursorStyle::Pointer)
            .suppress_repeated_activation()
            .on_pointer_input(of.pointer_guard(tab_id))
            .on_accessible_press(handle)
            .on_key(move |press| {
                if let Some(action) = nav_key_action(&keys, nav, press) {
                    return Some(action);
                }
                (tab_to_first && unmodified(press) && press.key == Key::Tab)
                    .then(|| keys.focus_option(0))
            })
    }
}

fn unmodified(press: &KeyPress) -> bool {
    press.modifiers == Modifiers::default()
}

fn shift_only(press: &KeyPress) -> bool {
    press.modifiers
        == Modifiers {
            shift: true,
            ..Modifiers::default()
        }
}

/// Escape returns focus to the terminal; held Enter repeats and modified
/// Enter/Space are absorbed so they cannot fall through to default activation.
fn panel_escape(of: &Of) -> impl Fn(&KeyPress) -> Option<Action> + 'static {
    let of = of.clone();
    move |press| {
        of.clear_pending_pointer();
        if matches!(press.key, Key::Enter | Key::Space) && (press.repeat || !unmodified(press)) {
            return Some(of.does(Act::Noop));
        }
        (press.key == Key::Escape && unmodified(press)).then(|| of.to_terminal())
    }
}

/// Shared key handler for non-input controls in the question panel:
/// - Absorbs held Enter repeats and modified Enter/Space (so Surface cannot Activate)
/// - Escape returns focus to the terminal
/// - Left/Right switch questions (locked during review edit; Right stops on Review)
/// - 1..=options focus (single) or toggle+focus (multi) while on a question step
fn nav_key_action(of: &Of, ctx: NavCtx, press: &KeyPress) -> Option<Action> {
    of.clear_pending_pointer();
    if matches!(press.key, Key::Enter | Key::Space) && !unmodified(press) {
        return Some(of.does(Act::Noop));
    }
    if press.repeat && press.key == Key::Enter {
        return Some(of.does(Act::Noop));
    }
    if !unmodified(press) {
        return None;
    }
    match &press.key {
        Key::Escape => Some(of.to_terminal()),
        Key::ArrowLeft => {
            if press.repeat {
                Some(of.does(Act::Noop))
            } else {
                Some(of.goes(Act::Step {
                    delta: -1,
                    from_option: ctx.from_option,
                }))
            }
        }
        Key::ArrowRight if ctx.allow_right => {
            if press.repeat {
                Some(of.does(Act::Noop))
            } else {
                Some(of.goes(Act::Step {
                    delta: 1,
                    from_option: ctx.from_option,
                }))
            }
        }
        Key::Character(text) => {
            let (options, multiple) = ctx.at_question?;
            let number: usize = text.parse().ok()?;
            if !(1..=options).contains(&number) {
                return None;
            }
            if press.repeat {
                return Some(of.does(Act::Noop));
            }
            if multiple {
                Some(of.picks(number - 1))
            } else {
                Some(of.focus_option(number - 1))
            }
        }
        _ => None,
    }
}

/// Key handler for an option row:
/// - Up/Down move within this question's options (never jumping questions)
/// - Tab/Shift+Tab move between options and remember focus
/// - Left/Right switch previous/next question (stopping at boundaries, locked during review edit)
/// - 1..=options focus on single-choice, toggle on multi-choice
/// - Native Key::Space toggles on multi-choice, picks+advances on single-choice
/// - Enter picks+advances on single-choice, adds+advances on multi-choice
fn option_keys(
    of: &Of,
    here: usize,
    options: usize,
    multiple: bool,
    single_question: bool,
    nav: NavCtx,
) -> impl Fn(&KeyPress) -> Option<Action> + 'static {
    let of = of.clone();
    let nav = nav.with_option(here);
    move |press| {
        if let Some(action) = nav_key_action(&of, nav, press) {
            return Some(action);
        }
        if shift_only(press) && press.key == Key::Tab && here > 0 {
            return Some(of.focus_option(here - 1));
        }
        if !unmodified(press) {
            return None;
        }
        match &press.key {
            Key::Tab if here + 1 < options => Some(of.focus_option(here + 1)),
            Key::ArrowDown => Some(of.focus_option((here + 1) % options)),
            Key::ArrowUp => Some(of.focus_option((here + options - 1) % options)),
            Key::Enter => {
                if multiple {
                    Some(of.add_and_go(here, single_question))
                } else {
                    Some(of.choose_and_go(here, true, single_question, None))
                }
            }
            Key::Space => {
                if press.repeat {
                    return Some(of.does(Act::Noop));
                }
                if multiple {
                    Some(of.picks(here))
                } else {
                    Some(of.choose_and_go(here, true, single_question, None))
                }
            }
            _ => None,
        }
    }
}

/// Key handler for the primary action button (`Next` / `Answer` / `Send answers`).
fn send_keys(
    of: &Of,
    in_review: bool,
    review_rows: usize,
    nav: NavCtx,
) -> impl Fn(&KeyPress) -> Option<Action> + 'static {
    let of = of.clone();
    move |press| {
        if let Some(action) = nav_key_action(&of, nav, press) {
            return Some(action);
        }
        if !unmodified(press) {
            return None;
        }
        match &press.key {
            Key::Enter => Some(of.goes(Act::Go {
                from_key: true,
                submit_key: Some(RepeatKey::Enter),
            })),
            Key::Space => {
                if press.repeat {
                    Some(of.does(Act::Noop))
                } else {
                    Some(of.goes(Act::Go {
                        from_key: true,
                        submit_key: Some(RepeatKey::Space),
                    }))
                }
            }
            Key::ArrowUp if in_review && review_rows > 0 => {
                Some(of.to_node(format!("ask-row-{}", review_rows - 1)))
            }
            _ => None,
        }
    }
}

/// Whether there is little room beside the sidebar and the Inspector.
fn narrow(app: &Rusterm) -> bool {
    let inspector = match app.inspector_shown() {
        true => crate::inspector::WIDTH,
        false => 0.,
    };
    app.window.0 - SIDEBAR - inspector < NARROW
}

fn shortcut_line(text: &str) -> V {
    group(
        "",
        Style::row()
            .height(Length::Px(18.))
            .align(Align::Center)
            .shrink(0.),
        [View::new(one_line(text, 11., ON_SURFACE_VARIANT, 400))],
    )
}

fn guarded_word(
    id: &str,
    name: &str,
    what: Act,
    one: &Waiting,
    of: &Of,
    nav: NavCtx,
    shift_tab_option: Option<usize>,
) -> V {
    let handle = one.press_handle(id, || of.goes_from(id, what));
    let keys = of.clone();
    word(id, name, of.does(Act::Noop))
        .on_pointer_input(of.pointer_guard(id.to_owned()))
        .on_accessible_press(handle)
        .on_key(move |press| {
            if let Some(action) = nav_key_action(&keys, nav, press) {
                return Some(action);
            }
            if let Some(option) = shift_tab_option {
                if shift_only(press) && press.key == Key::Tab {
                    return Some(keys.focus_option(option));
                }
            }
            None
        })
}

/// The shown question with its choices, the line of buttons, and the shortcut hint.
fn question(app: &Rusterm, one: &Waiting, of: &Of) -> (Vec<V>, V, V) {
    let at = one.draft.at;
    let count = one.questions.len();
    let question = &one.questions[at];
    let options = question.options.len();
    let editing = one.draft.editing.is_some();
    let is_last = at + 1 == count;
    let has_own = !one.draft.own[at].trim().is_empty();

    let asks = Node::new(Role::Text, question.text.as_str())
        .id("ask-question")
        .text_spans(vec![TextSpan::new(question.text.as_str())])
        .styled(type_style(15., ON_SURFACE, UI_FONT_FAMILY).font_weight(500))
        .shrink_to_fit_width();
    let hint = match (question.multiple, count == 1, editing, is_last) {
        (false, true, _, _) => "Click or press Enter to pick, then confirm Answer.",
        (false, false, true, _) => "Click or press Enter to update and return to review.",
        (false, false, false, true) => "Click or press Enter to pick and review.",
        (false, false, false, false) => "Click or press Enter to pick and continue.",
        (true, true, _, _) => "Press Space or click to toggle. Enter picks this item to confirm.",
        (true, false, true, _) => {
            "Press Space or click to toggle. Enter picks this item and returns to review."
        }
        (true, false, false, _) => {
            "Press Space or click to toggle. Enter picks this item and continues."
        }
    };
    let mut head = vec![once(asks), plain(hint, 12., ON_SURFACE_VARIANT)];
    if let Some(notice) = &one.draft.notice {
        head.push(plain(notice, 12., WAITING));
    }

    let is_narrow = narrow(app);
    let choices = (0..options).map(|n| choice(one, n, of, is_narrow));
    let choices = View::new(
        Node::new(Role::Group, "Answers")
            .id("ask-answers")
            .styled(Style::column().gap(6.))
            .shrink_to_fit_width(),
    )
    .children(choices);

    let show_send = count == 1 || question.multiple || has_own;
    let nav = NavCtx::for_waiting(one);
    let last_option = options.checked_sub(1);
    let mut bottom = Vec::new();
    let has_left_button = editing || at > 0;
    if editing {
        bottom.push(guarded_word(
            "ask-cancel",
            "Cancel",
            Act::CancelEdit,
            one,
            of,
            nav,
            last_option,
        ));
    } else if at > 0 {
        bottom.push(guarded_word(
            "ask-back",
            "Back",
            Act::Back,
            one,
            of,
            nav,
            last_option,
        ));
    }
    bottom.push(own_field(
        one,
        of,
        (!has_left_button).then_some(last_option).flatten(),
    ));
    if question.multiple {
        let chosen = format!("{} chosen", one.draft.picks[at].len());
        bottom.push(plain_line(&chosen));
    }
    if show_send {
        let label = match (count == 1, editing, question.multiple) {
            (true, _, _) => "Answer",
            (false, true, true) => "Done",
            (false, false, true) => "Next",
            (false, true, false) => "Use",
            (false, false, false) => "Use",
        };
        bottom.push(plain_line("Enter"));
        bottom.push(send(one, one.is_answered(at), label, of, false, 0, nav));
    }

    let shortcuts = match (question.multiple, count == 1, editing, is_last) {
        (false, true, _, _) => {
            format!("↑↓ Options · 1–{options} Focus · Enter Pick · Esc Terminal")
        }
        (false, false, true, _) => {
            format!("↑↓ Options · 1–{options} Focus · Enter Return to review · Esc Terminal")
        }
        (false, false, false, true) => {
            format!("↑↓ Options · ←→ Switch · 1–{options} Focus · Enter Review · Esc Terminal")
        }
        (false, false, false, false) => {
            format!("↑↓ Options · ←→ Switch · 1–{options} Focus · Enter Pick & next · Esc Terminal")
        }
        (true, true, _, _) => {
            format!("↑↓ Options · 1–{options} Toggle · Space Toggle · Enter Pick · Esc Terminal")
        }
        (true, false, true, _) => {
            format!(
                "↑↓ Options · 1–{options} Toggle · Space Toggle · Enter Return to review · Esc Terminal"
            )
        }
        (true, false, false, _) => {
            format!(
                "↑↓ Options · ←→ Switch · 1–{options} Toggle · Space Toggle · Enter Pick & next · Esc Terminal"
            )
        }
    };

    (
        vec![stack(2., head), choices],
        buttons(bottom),
        shortcut_line(&shortcuts),
    )
}

/// The line below what scrolls. It is always there in full.
fn buttons(parts: Vec<V>) -> V {
    group(
        "",
        Style::row().align(Align::Center).gap(8.).shrink(0.),
        parts,
    )
}

/// The filled button. It is off until there is an answer.
fn send(
    one: &Waiting,
    ready: bool,
    label: &str,
    of: &Of,
    in_review: bool,
    review_rows: usize,
    nav: NavCtx,
) -> V {
    let (fill, ink) = match ready {
        true => (PRIMARY, SURFACE_LOWEST),
        false => (SURFACE_HIGH, ON_SURFACE_VARIANT),
    };
    let style = Style::row()
        .height(Length::Px(32.))
        .radius(16.)
        .align(Align::Center)
        .background(fill)
        .state_layer(ink);
    let node = focusable(Role::Button, label, style)
        .id("ask-send")
        .disabled(!ready);
    let view = View::new(node).children([pad(14.), medium(label, 13., ink), pad(14.)]);
    match ready {
        true => {
            let handle = one.press_handle("ask-send", || {
                of.goes_from(
                    "ask-send",
                    Act::Go {
                        from_key: false,
                        submit_key: None,
                    },
                )
            });
            view.cursor(CursorStyle::Pointer)
                .suppress_repeated_activation()
                .on_pointer_input(of.pointer_guard("ask-send".to_owned()))
                .on_accessible_press(handle)
                .on_key(send_keys(of, in_review, review_rows, nav))
        }
        false => view,
    }
}

fn own_field(one: &Waiting, of: &Of, shift_tab_option: Option<usize>) -> V {
    let text = one.draft.own[one.draft.at].as_str();
    let style = type_style(13., ON_SURFACE, UI_FONT_FAMILY)
        .height(Length::Px(24.))
        .grow(1.)
        .width(Length::Px(0.));
    let node = focusable(Role::TextInput, "Own answer", style)
        .id("ask-own")
        .text(text);
    let typed = of.clone();
    let keys = of.clone();
    let input = View::new(node)
        .on_input(move |text| typed.does(Act::Own(text.clone())))
        .on_key(move |press| {
            keys.clear_pending_pointer();
            if press.repeat && press.key == Key::Enter {
                return Some(keys.does(Act::Noop));
            }
            if shift_only(press) && press.key == Key::Tab {
                if let Some(option) = shift_tab_option {
                    return Some(keys.focus_option(option));
                }
            }
            if !unmodified(press) {
                return None;
            }
            match press.key {
                Key::Escape => Some(keys.to_terminal()),
                Key::Enter => Some(keys.goes(Act::SubmitOwn)),
                // All four arrow keys stay with the text cursor.
                _ => None,
            }
        })
        .text_input_placeholder("Or write your own answer", ON_SURFACE_VARIANT)
        .center_single_line_text();
    let style = Style::row()
        .grow(1.)
        .width(Length::Px(0.))
        .height(Length::Px(36.))
        .radius(18.)
        .border(1., OUTLINE)
        .align(Align::Center)
        .background(SURFACE_LOWEST)
        .clip(true);
    View::new(
        Node::new(Role::Group, "")
            .styled(style)
            .shrink_to_fit_width(),
    )
    .children([pad(14.), input, pad(14.)])
}

fn choice(one: &Waiting, n: usize, of: &Of, is_narrow: bool) -> V {
    let count = one.questions.len();
    let question = &one.questions[one.draft.at];
    let choice = &question.options[n];
    let picked = one.draft.picks[one.draft.at].contains(&n);
    let (fill, line, about) = match picked {
        true => (SECONDARY_CONTAINER, PRIMARY, ON_SECONDARY_CONTAINER),
        false => (SURFACE_HIGH, OUTLINE, ON_SURFACE_VARIANT),
    };

    let desc_chars = choice
        .description
        .as_deref()
        .map_or(0, |d| d.chars().count());
    let inline_row = !is_narrow && (choice.label.chars().count() + desc_chars <= COMPACT_ROW_CHARS);
    let label_id = format!("ask-option-{n}-label");
    let desc_id = format!("ask-option-{n}-desc");

    let content = if inline_row {
        let mut items = vec![once(
            line_of(&choice.label, 13., ON_SURFACE, 500).id(&label_id),
        )];
        if choice.recommended {
            items.push(chip("Recommended"));
        }
        if let Some(description) = &choice.description {
            items.push(column(
                0.,
                [wrapped_id(
                    Some(&desc_id),
                    description,
                    type_style(12., about, UI_FONT_FAMILY),
                )],
            ));
        }
        group(
            "",
            Style::row()
                .grow(1.)
                .width(Length::Px(0.))
                .align(Align::Center)
                .gap(8.),
            items,
        )
    } else {
        let mut title_row = vec![column(
            2.,
            [wrapped_id(
                Some(&label_id),
                &choice.label,
                type_style(13., ON_SURFACE, UI_FONT_FAMILY).font_weight(500),
            )],
        )];
        if choice.recommended {
            title_row.push(chip("Recommended"));
        }
        let mut lines = vec![row(8., title_row)];
        if let Some(description) = &choice.description {
            lines.push(wrapped_id(
                Some(&desc_id),
                description,
                type_style(12., about, UI_FONT_FAMILY),
            ));
        }
        let mut col_style = Style::column().grow(1.).width(Length::Px(0.)).gap(4.);
        col_style.max_width = Length::Px(LONG_OPTION_MAX_WIDTH);
        let text_col = View::new(
            Node::new(Role::Group, "")
                .styled(col_style)
                .shrink_to_fit_width(),
        )
        .children(lines);
        View::new(
            Node::new(Role::Group, "")
                .styled(Style::row().grow(1.).width(Length::Px(0.)))
                .shrink_to_fit_width(),
        )
        .children([text_col])
    };

    let number = medium(&(n + 1).to_string(), 12., ON_SURFACE_VARIANT);
    let mut parts = vec![pad(12.), number, pad(10.), content];
    if question.multiple {
        parts.push(pad(8.));
        parts.push(tick(n, picked));
    } else {
        if picked {
            parts.push(pad(8.));
            parts.push(symbol(
                &format!("ask-option-{n}-picked"),
                MaterialSymbol::Check,
                PRIMARY,
            ));
        }
        parts.push(pad(8.));
        parts.push(medium("↵", 12., ON_SURFACE_VARIANT));
    }
    parts.push(pad(12.));

    let mut style = Style::row()
        .radius(12.)
        .border(1., line)
        .background(fill)
        .state_layer(ON_SURFACE);
    style.min_height = OPTION_MIN_HEIGHT;

    let mut name = choice.label.clone();
    if choice.recommended {
        name.push_str(", recommended");
    }
    if let Some(description) = &choice.description {
        name.push_str(": ");
        name.push_str(description);
    }
    let role = match question.multiple {
        true => Role::Checkbox,
        false => Role::Radio,
    };
    let node = focusable(role, name, style)
        .id(format!("ask-option-{n}"))
        .checked(picked)
        .shrink_to_fit_width();
    let row_align = if inline_row {
        Align::Center
    } else {
        Align::Start
    };
    let vpad = if inline_row { 8. } else { 10. };
    let inside = group(
        "",
        Style::column()
            .grow(1.)
            .width(Length::Px(0.))
            .justify(Align::Center),
        [
            gap(vpad),
            group("", Style::row().align(row_align), parts),
            gap(vpad),
        ],
    );
    let nav = NavCtx::for_waiting(one);
    let opt_id = format!("ask-option-{n}");
    let handle = one.press_handle(&opt_id, || {
        if question.multiple {
            of.picks(n)
        } else {
            of.choose_and_go(n, false, count == 1, Some(opt_id.clone()))
        }
    });
    View::new(node)
        .children([inside])
        .cursor(CursorStyle::Pointer)
        .suppress_repeated_activation()
        .on_pointer_input(of.pointer_guard(opt_id))
        .on_accessible_press(handle)
        .on_key(option_keys(
            of,
            n,
            question.options.len(),
            question.multiple,
            count == 1,
            nav,
        ))
}

fn chip(text: &str) -> V {
    let style = Style::row()
        .height(Length::Px(20.))
        .radius(10.)
        .align(Align::Center)
        .background(PRIMARY_CONTAINER);
    group(
        "",
        style,
        [pad(8.), medium(text, 11., ON_SECONDARY_CONTAINER), pad(8.)],
    )
}

/// The box of a question with several choices.
fn tick(n: usize, picked: bool) -> V {
    let style = Style::row()
        .width(Length::Px(20.))
        .height(Length::Px(20.))
        .radius(4.)
        .border(2., if picked { PRIMARY } else { ON_SURFACE_VARIANT })
        .align(Align::Center)
        .justify(Align::Center);
    let mark = picked.then(|| symbol(&format!("ask-tick-{n}"), MaterialSymbol::Check, PRIMARY));
    group("", style, mark)
}

/// All answers once more, before they are sent.
fn list(one: &Waiting, of: &Of) -> (Vec<V>, V, V) {
    let count = one.questions.len();
    let title = format!("Send these {count} answers?");
    let rows = (0..count).map(|n| {
        let said = one.said(n);
        let text = &one.questions[n].text;
        let style = Style::row()
            .radius(12.)
            .background(SURFACE_HIGH)
            .state_layer(ON_SURFACE);
        let name = format!("Change the answer to {text}: {said}");
        let node = focusable(Role::Button, name, style)
            .id(format!("ask-row-{n}"))
            .shrink_to_fit_width();
        let lines = column(
            2.,
            [
                plain(text, 12., ON_SURFACE_VARIANT),
                wrapped(
                    &said,
                    type_style(13., ON_SURFACE, UI_FONT_FAMILY).font_weight(500),
                ),
            ],
        );
        let inside = group(
            "",
            Style::column().grow(1.).width(Length::Px(0.)),
            [
                gap(8.),
                group(
                    "",
                    Style::row(),
                    [
                        pad(12.),
                        lines,
                        symbol(
                            &format!("ask-row-{n}-edit"),
                            MaterialSymbol::Edit,
                            ON_SURFACE_VARIANT,
                        ),
                        pad(12.),
                    ],
                ),
                gap(8.),
            ],
        );
        let keys = of.clone();
        let nav = NavCtx::for_waiting(one);
        let row_id = format!("ask-row-{n}");
        let handle = one.press_handle(&row_id, || of.goes_from(&row_id, Act::EditFromReview(n)));
        View::new(node)
            .children([inside])
            .cursor(CursorStyle::Pointer)
            .suppress_repeated_activation()
            .on_pointer_input(of.pointer_guard(row_id))
            .on_accessible_press(handle)
            .on_key(move |press| {
                if let Some(action) = nav_key_action(&keys, nav, press) {
                    return Some(action);
                }
                if !unmodified(press) {
                    return None;
                }
                match &press.key {
                    Key::ArrowDown => {
                        if n + 1 < count {
                            Some(keys.to_node(format!("ask-row-{}", n + 1)))
                        } else {
                            Some(keys.to_node("ask-send".to_owned()))
                        }
                    }
                    Key::ArrowUp if n > 0 => Some(keys.to_node(format!("ask-row-{}", n - 1))),
                    Key::Enter => Some(keys.goes(Act::EditFromReview(n))),
                    _ => None,
                }
            })
    });
    let nav = NavCtx::for_waiting(one);
    let back = guarded_word("ask-back", "Back", Act::Back, one, of, nav, None);
    let ready = (0..count).all(|n| one.is_answered(n));
    let bottom = vec![
        back,
        group("", Style::default().grow(1.), []),
        plain_line("Enter"),
        send(one, ready, "Send answers", of, true, count, nav),
    ];
    let head = stack(
        2.,
        [
            medium(&title, 15., ON_SURFACE),
            plain("Click any row to change it.", 12., ON_SURFACE_VARIANT),
        ],
    );
    let parts = vec![head, stack(6., rows)];
    (
        parts,
        buttons(bottom),
        shortcut_line("↑↓ Rows · ← Back · Enter Edit or send · Esc Terminal"),
    )
}

/// The panel as one line. The question still waits.
fn folded(one: &Waiting, of: &Of) -> V {
    let at = one.draft.at.min(one.questions.len() - 1);
    let style = type_style(13., ON_SURFACE, UI_FONT_FAMILY).height(Length::Px(20.));
    let question = &one.questions[at].text;
    let text = View::new(Node::new(Role::Text, question).text(question).styled(style));
    let text = group("", Style::row().grow(1.).clip(true), [text]);
    let open = word("ask-open", "Open", of.goes(Act::Fold(false)));
    let line = row(
        10.,
        [
            symbol("ask-symbol", MaterialSymbol::Help, WAITING),
            text,
            open.on_key(panel_escape(of)),
        ],
    );
    let node = Node::new(Role::Group, "A question waits");
    frame(node, "ask-folded", 6., vec![line])
}

/// The answers that were sent, one line each.
fn answered(said: &str) -> V {
    let text = format!("Answered: {}", said.replace('\n', "; "));
    let lines = said.split('\n').enumerate().map(|(n, said)| {
        let line = match n {
            0 => format!("Answered: {said}"),
            _ => said.to_owned(),
        };
        // A row, so that the line takes the width and not the height.
        let line = View::new(one_line(&line, 13., ON_SURFACE, 400));
        group("", Style::row(), [line])
    });
    let line = row(
        12.,
        [
            symbol("ask-answered-symbol", MaterialSymbol::CheckCircle, DONE),
            column(0., lines.collect::<Vec<_>>()),
        ],
    );
    let node = Node::new(Role::Status, text);
    frame(node, "ask-answered", 10., vec![line])
}

/// Compact read-only waiting strip shown on the origin tab while its question
/// is queued in the workspace console (#499).
fn forwarded_strip(app: &Rusterm, fwd: &Waiting, of: &Of) -> V {
    let dest_id = fwd.answering;
    let console_name = app
        .session_display_name(dest_id)
        .unwrap_or_else(|| "console".to_owned());
    let pos_text = match app.asks.queue_position(dest_id, &fwd.token) {
        Some((pos, total)) if total > 1 => format!(" ({pos} of {total})"),
        _ => String::new(),
    };
    let title = format!("Waiting in {console_name}{pos_text}");
    let about = "Answers return only to this tab. If the console closes, your draft returns here.";
    let lines = column(
        0.,
        [
            medium(&title, 13., ON_SURFACE),
            plain(about, 12., ON_SURFACE_VARIANT),
        ],
    );
    let go_state = of.shared;
    let go_sessions = Rc::clone(&of.sessions);
    let go = word(
        "ask-go-console",
        "Go to console",
        action(move || {
            let mut node = None;
            go_state.1.update(|h| {
                if let Some(p_idx) = h.owner(dest_id) {
                    h.profile_index = p_idx;
                    if let Some((ws_idx, tab_idx)) = crate::find_session_location(h, dest_id) {
                        h.selected = ws_idx;
                        h.workspaces[ws_idx].selected = tab_idx;
                        node = super::window::first_node(h);
                    }
                }
            });
            if let Some(n) = node {
                go_sessions.focus_node(&n);
            } else {
                go_sessions.focus(Some(dest_id));
            }
        }),
    );
    let line = row(
        12.,
        [
            symbol("ask-forwarded-symbol", MaterialSymbol::Info, PRIMARY),
            lines,
            group("", Style::default().grow(1.), []),
            go.on_key(panel_escape(of)),
        ],
    );
    frame(
        Node::new(Role::Status, title),
        "ask-forwarded",
        10.,
        vec![line],
    )
}

/// Dismissible banner shown on the origin tab after a question returned from a
/// closed or unset workspace console (#499).
fn returned_banner(message: &str, of: &Of) -> V {
    let lines = column(0., [plain(message, 12.5, WAITING)]);
    let (of_now, id) = (of.clone(), of.id);
    let dismiss = action(move || {
        of_now.shared.1.update(|app| {
            app.asks.returned.remove(&id);
        });
    });
    let close = control(
        "ask-returned-dismiss",
        "Dismiss return notice",
        Style::row()
            .width(Length::Px(28.))
            .height(Length::Px(28.))
            .radius(14.)
            .align(Align::Center)
            .justify(Align::Center)
            .state_layer(ON_SURFACE),
        [symbol(
            "ask-returned-dismiss-symbol",
            MaterialSymbol::Close,
            ON_SURFACE_VARIANT,
        )],
    )
    .suppress_repeated_activation()
    .on_press(dismiss);
    let line = row(
        10.,
        [
            symbol("ask-returned-symbol", MaterialSymbol::Info, WAITING),
            lines,
            group("", Style::default().grow(1.), []),
            close.on_key(panel_escape(of)),
        ],
    );
    frame(
        Node::new(Role::Status, message.to_owned()),
        "ask-returned",
        8.,
        vec![line],
    )
}

fn notice_escape(of: &Of) -> impl Fn(&KeyPress) -> Option<Action> + 'static {
    let of = of.clone();
    move |press| {
        of.clear_pending_pointer();
        if matches!(press.key, Key::Enter | Key::Space) && (press.repeat || !unmodified(press)) {
            return Some(of.does(Act::Noop));
        }
        if press.key == Key::Escape && unmodified(press) {
            let shared = of.shared;
            let id = of.id;
            let sessions = Rc::clone(&of.sessions);
            return Some(action(move || {
                shared.1.update(|app| {
                    app.asks.notice_locked.remove(&id);
                });
                sessions.focus(Some(id));
            }));
        }
        None
    }
}

/// The caller left before the answer.
fn left(
    copy: String,
    back: bool,
    locked: bool,
    origin: NoticeOrigin,
    origin_name: Option<&str>,
    of: &Of,
) -> V {
    let (title, about) = match (origin, back) {
        (NoticeOrigin::Forwarded(_), _) => (
            "The agent no longer waits for an answer",
            match origin_name {
                Some(name) => {
                    format!("Nothing was sent. Return to {name} if it still needs a reply.")
                }
                None => "Nothing was sent. Reply in the source tab if needed.".to_owned(),
            },
        ),
        (NoticeOrigin::Local, true) => (
            "The question went back to the agent",
            "Nothing was sent. Answer it in the terminal.".to_owned(),
        ),
        (NoticeOrigin::Local, false) => (
            "The agent no longer waits for an answer",
            "Nothing was sent. You can write to it in the terminal.".to_owned(),
        ),
    };
    let lines = column(
        0.,
        [
            medium(title, 14., ON_SURFACE),
            plain(&about, 13., ON_SURFACE_VARIANT),
        ],
    );
    let sessions = Rc::clone(&of.sessions);
    let copy = action(move || sessions.copy_text(&copy));
    let copy = word("ask-notice-copy", "Copy the question", copy);
    let (of_now, id) = (of.clone(), of.id);
    let dismiss = action(move || {
        of_now.shared.1.update(|app| {
            app.asks.notices.remove(&id);
            app.asks.went_back.remove(&id);
            app.asks.notice_origin.remove(&id);
            app.asks.notice_locked.remove(&id);
        });
        of_now.sessions.focus(Some(id));
    });
    let close = control(
        "ask-notice-dismiss",
        "Dismiss notice",
        Style::row()
            .width(Length::Px(32.))
            .height(Length::Px(32.))
            .radius(16.)
            .align(Align::Center)
            .justify(Align::Center)
            .state_layer(ON_SURFACE),
        [symbol(
            "ask-notice-dismiss-symbol",
            MaterialSymbol::Close,
            ON_SURFACE_VARIANT,
        )],
    )
    .suppress_repeated_activation()
    .on_press(dismiss);
    let line = row(
        12.,
        [
            symbol("ask-notice-symbol", MaterialSymbol::Info, ON_SURFACE),
            lines,
            copy.on_key(notice_escape(of)),
            close.on_key(notice_escape(of)),
        ],
    );
    let keys = of.clone();
    let esc_shared = of.shared;
    let esc_id = of.id;
    let style = frame_style(8.).shrink(0.);
    let node = focusable(Role::Status, title, style)
        .id(HOLD)
        .tab_index(-1)
        .shrink_to_fit_width();
    View::new(node)
        .children([line])
        .on_key(move |press| match press.key {
            Key::Escape if unmodified(press) => {
                esc_shared.1.update(|app| {
                    app.asks.notice_locked.remove(&esc_id);
                });
                Some(keys.to_terminal())
            }
            // When another question waits behind this notice, lock Tab, Enter,
            // Space, digits and arrows here so stray keys cannot answer it.
            // `⌘J` unlocks and jumps directly to that next question.
            _ if locked => Some(action(|| {})),
            Key::Tab if unmodified(press) => Some(keys.to_node("ask-notice-copy".to_owned())),
            Key::Tab if press.modifiers.shift => {
                Some(keys.to_node("ask-notice-dismiss".to_owned()))
            }
            _ => None,
        })
}
