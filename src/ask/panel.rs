//! The question below the terminal, as the artboards "Next: Questions of
//! agents" draw it. Every control has a name for a screen reader, and none
//! takes the keyboard by itself.

use std::rc::Rc;

use surface::{Align, Color, Length, Node, Role, Style, TextSpan, TextWrap};
use surface_app::{CursorStyle, Key, KeyPress, Modifiers, View};
use surface_material::MaterialSymbol;
use weave_desktop::{action, Action};

use super::once::{once, whole};
use super::window::{act, Act, Waiting};
use crate::live::SessionId;
use crate::look::{
    focusable, DIALOG, DONE, ON_SECONDARY_CONTAINER, ON_SURFACE, ON_SURFACE_VARIANT, OUTLINE,
    PRIMARY, PRIMARY_CONTAINER, SECONDARY_CONTAINER, SURFACE_HIGH, SURFACE_LOWEST, UI_FONT_FAMILY,
    WAITING,
};
use crate::sessions::Sessions;
use crate::view::{control, gap, group, icon_button, pad, symbol, type_style, V};
use crate::{Rusterm, Session, Shared, Ui};

/// Below this room for the panel the choices stand below each other.
const NARROW: f32 = 640.;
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

/// What the controls of one panel need.
#[derive(Clone)]
struct Of {
    shared: Shared,
    sessions: Rc<Sessions>,
    id: SessionId,
    /// The question that the panel was drawn for.
    token: Rc<str>,
}

impl Of {
    fn does(&self, what: Act) -> Action {
        let of = self.clone();
        action(move || act(of.shared, &of.sessions, of.id, &of.token, what.clone()))
    }

    /// The same, and the keyboard goes to the question that is shown then.
    fn goes(&self, what: Act) -> Action {
        let of = self.clone();
        action(move || {
            act(of.shared, &of.sessions, of.id, &of.token, what.clone());
            // Another question in its place does not get the keyboard.
            let node = of.shared.0.with(|h| {
                let same = h.asks.of(of.id).is_some_and(|one| *one.token == *of.token);
                super::window::first_node(h).filter(|_| same)
            });
            if let Some(node) = node {
                of.sessions.focus_node(node);
            }
        })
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

    /// Picks the choice `option`, and puts the keyboard on it.
    fn picks(&self, option: usize) -> Action {
        let of = self.clone();
        action(move || {
            act(of.shared, &of.sessions, of.id, &of.token, Act::Pick(option));
            let node = format!("ask-option-{option}");
            of.sessions.focus_node(&node);
        })
    }

    /// Folds the panel. The keyboard goes back to the terminal.
    fn folds(&self) -> Action {
        let of = self.clone();
        action(move || {
            act(of.shared, &of.sessions, of.id, &of.token, Act::Fold(true));
            of.sessions.focus(Some(of.id));
        })
    }
}

/// The panel of the shown tab, or what it says of its last question.
pub(crate) fn view(app: &Rusterm, session: &Session, state: Shared, ui: &Ui) -> Option<Vec<V>> {
    let id = session.live?;
    let sessions = Rc::clone(ui.as_ref()?);
    let waiting = app.asks.of(id);
    let token = waiting.map_or("", |one| &one.token);
    let of = Of {
        shared: state,
        sessions,
        id,
        token: token.into(),
    };
    let terminal = crate::live::input_node(id);
    let mut shown = Vec::new();
    // What became of an earlier question stays above the next one.
    if let Some(copy) = app.asks.notices.get(&id) {
        let back = app.asks.went_back.contains(&id);
        shown.push(left(copy.join("\n\n"), back, &of));
    }
    match waiting {
        Some(one) => {
            let panel = match one.draft.folded {
                true => folded(one, &of),
                false => open(app, session, one, &of),
            };
            let held = match app.asks.notices.contains_key(&id) {
                true => HOLD,
                false => &terminal,
            };
            shown.push(match one.fresh {
                // It has just taken the place of another one. A click was
                // still meant for that, so nothing here takes one. A keyboard
                // that was on that one stays here and not in the terminal,
                // where its keys would answer the program.
                Some(_) => panel.without_interaction(Some(held)),
                None => panel,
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

/// Text that takes as many lines as it needs.
fn wrapped(content: &str, style: Style) -> V {
    once(
        Node::new(Role::Text, content)
            .text_spans(vec![TextSpan::new(content)])
            .styled(style)
            .shrink_to_fit_width(),
    )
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
    let inside = View::new(beside).children([column(10., parts), pad(SCROLL_BAR)]);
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
        .gap(10.)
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
    let title = format!("{} asks", session.display_name());
    // With little room the names of several questions have a line of their
    // own.
    let inline = count > 1 && !narrow(app);
    let mut about = vec![
        whole(line_of(&title, 13., ON_SURFACE, 500).id("ask-title")),
        whole(
            line_of(
                &format!("{}, {}", one.program.label(), ago(one)),
                12.,
                ON_SURFACE_VARIANT,
                400,
            )
            .id("ask-by"),
        ),
        group("", Style::default().grow(1.), []),
    ];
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
    let head = [
        symbol("ask-symbol", MaterialSymbol::Help, WAITING),
        about,
        icon_button(
            "ask-fold",
            "Fold the question",
            32.,
            MaterialSymbol::KeyboardArrowDown,
        )
        .on_press(of.folds())
        .on_key(escape(of)),
        icon_button("ask-close", "Do not answer", 32., MaterialSymbol::Close)
            .on_press(of.does(Act::Dismiss))
            .on_key(escape(of)),
    ];
    let mut all = vec![group(
        "",
        Style::row()
            .height(Length::Px(32.))
            .align(Align::Center)
            .gap(8.)
            .shrink(0.),
        head,
    )];
    if count > 1 && !inline {
        let names = (0..count).map(|n| name_of(one, n, of, true));
        let style = Style::row().height(Length::Px(32.)).gap(4.).shrink(0.);
        all.push(group("", style, names));
    }
    let (parts, buttons) = match at == count {
        true => list(one, of),
        false => question(app, one, of),
    };
    all.extend([body(one, parts), buttons]);
    let name = format!("Question of the agent in {}", session.display_name());
    panel(app, name, all)
}

/// A line that does not wrap.
fn plain_line(content: &str) -> V {
    label(content, 12., ON_SURFACE_VARIANT, 400)
}

/// The name of the question `n` at the top. In a line of their own the names
/// share it, and each is cut to what it gets.
fn name_of(one: &Waiting, n: usize, of: &Of, shares: bool) -> V {
    let question = &one.questions[n];
    let chosen = one.draft.at == n;
    let done = one.is_answered(n) && !chosen;
    let color = match chosen {
        true => ON_SECONDARY_CONTAINER,
        false => ON_SURFACE_VARIANT,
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
        .shrink_to_fit_width();
    let mark = match done {
        true => symbol(&format!("ask-tab-{n}-done"), MaterialSymbol::Check, DONE),
        // It keeps its width whatever the names need.
        false => {
            whole(line_of(&(n + 1).to_string(), 12., color, 500).id(format!("ask-tab-{n}-number")))
        }
    };
    View::new(node)
        .children([
            pad(6.),
            mark,
            match shares {
                true => View::new(
                    one_line(&question.name, 12., color, 500).id(format!("ask-tab-{n}-name")),
                ),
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
        ])
        .cursor(CursorStyle::Pointer)
        .on_press(of.goes(Act::At(n)))
        .on_key(escape(of))
}

fn unmodified(press: &KeyPress) -> bool {
    press.modifiers == Modifiers::default()
}

fn escape(of: &Of) -> impl Fn(&KeyPress) -> Option<Action> + 'static {
    let of = of.clone();
    move |press| (press.key == Key::Escape && unmodified(press)).then(|| of.to_terminal())
}

/// The keys of a choice and of the button: the numbers pick, Enter goes on and
/// the arrows move.
fn choosing(
    of: &Of,
    here: usize,
    options: usize,
) -> impl Fn(&KeyPress) -> Option<Action> + 'static {
    let of = of.clone();
    move |press| {
        if !unmodified(press) {
            return None;
        }
        // The choices, then the own answer, then the button.
        let node = |n: usize| match n {
            n if n < options => format!("ask-option-{n}"),
            n if n == options => "ask-own".to_owned(),
            _ => "ask-send".to_owned(),
        };
        let stops = options + 2;
        match &press.key {
            Key::Escape => Some(of.to_terminal()),
            Key::Enter => Some(of.goes(Act::Go)),
            Key::ArrowDown | Key::ArrowRight => Some(of.to_node(node((here + 1) % stops))),
            Key::ArrowUp | Key::ArrowLeft => Some(of.to_node(node((here + stops - 1) % stops))),
            Key::Character(text) => {
                let number: usize = text.parse().ok()?;
                (1..=options)
                    .contains(&number)
                    .then(|| of.picks(number - 1))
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

/// The shown question with its choices, and the line of buttons.
fn question(app: &Rusterm, one: &Waiting, of: &Of) -> (Vec<V>, V) {
    let at = one.draft.at;
    let count = one.questions.len();
    let question = &one.questions[at];
    let options = question.options.len();
    let asks = Node::new(Role::Text, question.text.as_str())
        .id("ask-question")
        .text_spans(vec![TextSpan::new(question.text.as_str())])
        .styled(type_style(16., ON_SURFACE, UI_FONT_FAMILY).font_weight(500))
        .shrink_to_fit_width();
    let mut head = vec![once(asks)];
    if question.multiple {
        head.push(plain("Choose one or more.", 12., ON_SURFACE_VARIANT));
    }
    let narrow = narrow(app);
    let choices = (0..options).map(|n| choice(one, n, of, narrow));
    let style = match narrow {
        true => Style::column(),
        false => Style::row(),
    };
    let choices = View::new(
        Node::new(Role::Group, "Answers")
            .id("ask-answers")
            .styled(style.gap(8.))
            .shrink_to_fit_width(),
    )
    .children(choices);

    let mut bottom = Vec::new();
    if at > 0 {
        let back = word("ask-back", "Back", of.goes(Act::Back));
        bottom.push(back.on_key(escape(of)));
    }
    bottom.push(own_field(one, of, options));
    if question.multiple {
        let chosen = format!("{} chosen", one.draft.picks[at].len());
        bottom.push(plain_line(&chosen));
    }
    let label = match count {
        1 => "Answer",
        _ => "Next",
    };
    bottom.push(plain_line("Enter"));
    bottom.push(send(one.is_answered(at), label, of, options));
    (vec![stack(2., head), choices], buttons(bottom))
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
fn send(ready: bool, label: &str, of: &Of, options: usize) -> V {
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
        true => view
            .cursor(CursorStyle::Pointer)
            .on_press(of.goes(Act::Go))
            .on_key(choosing(of, options + 1, options)),
        false => view,
    }
}

fn own_field(one: &Waiting, of: &Of, options: usize) -> V {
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
            if !unmodified(press) {
                return None;
            }
            match press.key {
                Key::Escape => Some(keys.to_terminal()),
                Key::Enter => Some(keys.goes(Act::Go)),
                Key::ArrowUp => Some(keys.to_node(format!("ask-option-{}", options - 1))),
                Key::ArrowDown => Some(keys.to_node("ask-send".to_owned())),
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

fn choice(one: &Waiting, n: usize, of: &Of, narrow: bool) -> V {
    let question = &one.questions[one.draft.at];
    let choice = &question.options[n];
    let picked = one.draft.picks[one.draft.at].contains(&n);
    let (fill, line, about) = match picked {
        true => (SECONDARY_CONTAINER, PRIMARY, ON_SECONDARY_CONTAINER),
        false => (SURFACE_HIGH, OUTLINE, ON_SURFACE_VARIANT),
    };
    let mut label = vec![column(
        2.,
        [wrapped(
            &choice.label,
            type_style(14., ON_SURFACE, UI_FONT_FAMILY).font_weight(500),
        )],
    )];
    if choice.recommended {
        label.push(chip("Recommended"));
    }
    let mut lines = vec![row(8., label)];
    if let Some(description) = &choice.description {
        lines.push(plain(description, 12., about));
    }
    let number = medium(&(n + 1).to_string(), 12., ON_SURFACE_VARIANT);
    let mut parts = vec![pad(12.), number, pad(10.), column(4., lines)];
    if question.multiple {
        parts.push(pad(8.));
        parts.push(tick(n, picked));
    }
    parts.push(pad(12.));
    let mut style = Style::row()
        .radius(12.)
        .border(1., line)
        .background(fill)
        .state_layer(ON_SURFACE);
    if !narrow {
        style = style.grow(1.).width(Length::Px(0.));
    }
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
        .checked(picked);
    let inside = group(
        "",
        Style::column().grow(1.).width(Length::Px(0.)),
        [gap(10.), group("", Style::row(), parts), gap(10.)],
    );
    View::new(node)
        .children([inside])
        .cursor(CursorStyle::Pointer)
        .on_press(of.does(Act::Pick(n)))
        .on_key(choosing(of, n, question.options.len()))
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
fn list(one: &Waiting, of: &Of) -> (Vec<V>, V) {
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
        View::new(node)
            .children([inside])
            .cursor(CursorStyle::Pointer)
            .on_press(of.goes(Act::At(n)))
            .on_key(escape(of))
    });
    let back = word("ask-back", "Back", of.goes(Act::Back)).on_key(escape(of));
    let ready = (0..count).all(|n| one.is_answered(n));
    let bottom = vec![
        back,
        group("", Style::default().grow(1.), []),
        plain_line("Enter"),
        send(ready, "Send answers", of, 0),
    ];
    let parts = vec![medium(&title, 16., ON_SURFACE), stack(6., rows)];
    (parts, buttons(bottom))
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
            open.on_key(escape(of)),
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

/// The caller left before the answer.
fn left(copy: String, back: bool, of: &Of) -> V {
    let (title, about) = match back {
        true => (
            "The question went back to the agent",
            "Nothing was sent. Answer it in the terminal.",
        ),
        false => (
            "The agent no longer waits for an answer",
            "Nothing was sent. You can write to it in the terminal.",
        ),
    };
    let lines = column(
        0.,
        [
            medium(title, 14., ON_SURFACE),
            plain(about, 13., ON_SURFACE_VARIANT),
        ],
    );
    let sessions = Rc::clone(&of.sessions);
    let copy = action(move || sessions.copy_text(&copy));
    let copy = word("ask-notice-copy", "Copy the question", copy);
    let (of_now, id) = (of.clone(), of.id);
    let dismiss = action(move || {
        of_now.shared.1.update(|app| {
            app.asks.notices.remove(&id);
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
    .on_press(dismiss);
    let line = row(
        12.,
        [
            symbol("ask-notice-symbol", MaterialSymbol::Info, ON_SURFACE),
            lines,
            copy.on_key(escape(of)),
            close.on_key(escape(of)),
        ],
    );
    // Keys do nothing here but Esc and Tab. It is no stop of Tab itself, so it
    // says where Tab goes from it.
    let keys = of.clone();
    let style = frame_style(8.).shrink(0.);
    let node = focusable(Role::Status, title, style)
        .id(HOLD)
        .tab_index(-1)
        .shrink_to_fit_width();
    View::new(node)
        .children([line])
        .on_key(move |press| match press.key {
            Key::Escape if unmodified(press) => Some(keys.to_terminal()),
            Key::Tab if unmodified(press) => Some(keys.to_node("ask-notice-copy".to_owned())),
            Key::Tab if press.modifiers.shift => {
                Some(keys.to_node("ask-notice-dismiss".to_owned()))
            }
            _ => None,
        })
}
