//! What the judge of #468 shows: the page of Auto-Ask in the settings dialog
//! and the notices in a tab. Artboard `Next-question-judge`.

use surface::{Align, Color, Edges, Insets, Length, Node, Role, Style, TextWrap};
use surface_app::{CursorStyle, ModalDismissal, View};
use surface_material::MaterialSymbol;
use weave_desktop::{action, Action};
use weave_surface::desktop::{BannerSeverity, SegmentedChoice, SegmentedControl};

use crate::auto_nudge::AutoNudgeNotice;
use crate::judge::{JudgeChoice, JudgeFailure, Notice, WhenAlone};
use crate::look::{
    DIALOG, ON_SURFACE, ON_SURFACE_VARIANT, OUTLINE, PRIMARY, SECONDARY_CONTAINER, SURFACE_HIGH,
    SURFACE_LOWEST, UI_FONT_FAMILY,
};
use crate::view::{
    control, group, icon_button, icon_button_colored, inline, medium, pad, spacer, symbol, text,
    type_style, V,
};
use crate::{Rusterm, Shared, Ui};

/// How much of the question is looked for in the terminal. A longer part can
/// be broken over two lines there.
const LOOKED_FOR: usize = 16;

/// The message, the look and the button of the notice.
pub(crate) type Strip = (
    String,
    BannerSeverity,
    MaterialSymbol,
    Option<(&'static str, &'static str, Action)>,
);

pub(crate) fn notice(notice: &AutoNudgeNotice, state: Shared, ui: &Ui) -> Strip {
    match Notice::of(&notice.reason) {
        Notice::Nudged => {
            let secs = notice.debounce_ms as f32 / 1000.0;
            let message = format!("Auto-nudged → AskUserQuestion ({secs:.1}s) · anti-loop 1/1");
            (message, BannerSeverity::Info, MaterialSymbol::Bolt, None)
        }
        Notice::Decided { question } => (
            format!("Told the agent to decide by itself: {question}"),
            BannerSeverity::Info,
            MaterialSymbol::Info,
            Some((
                "auto-nudge-show",
                "Show the question",
                show(&question, state, ui),
            )),
        ),
        Notice::Failed(why) => {
            let why = match why {
                JudgeFailure::Timeout => "it took longer than 5 seconds",
                JudgeFailure::SignedOut => "the login has ended",
                JudgeFailure::Failed | JudgeFailure::Busy | JudgeFailure::Gateway => {
                    "the call failed"
                }
            };
            (
                format!("Claude Haiku did not answer: {why}. The rules decide until it works."),
                BannerSeverity::Warning,
                MaterialSymbol::Warning,
                Some(("auto-nudge-settings", "Open settings", open(state))),
            )
        }
    }
}

/// A notice with a button, in the look of the banner of Surface. Its message
/// breaks into lines: a banner keeps it in one, which pushes the buttons out
/// of the window when the question is long.
pub(crate) fn wrapped((message, severity, artwork, button): Strip, dismiss: Action) -> V {
    let colors = crate::dialog::theme().colors;
    let (fill, border, ink, pressed) = match severity {
        BannerSeverity::Warning => (
            colors.tertiary_container,
            colors.tertiary,
            colors.on_tertiary_container,
            colors.on_tertiary_container,
        ),
        _ => (
            colors.secondary_container,
            colors.outline_variant,
            colors.on_secondary_container,
            colors.primary,
        ),
    };
    let words = type_style(14., ink, UI_FONT_FAMILY)
        .width(Length::Px(0.))
        .grow(1.);
    let message = View::new(
        Node::new(Role::Status, &message)
            .id("auto-nudge-message")
            .text(&message)
            .text_wrap(TextWrap::words().max_lines(4))
            .styled(words),
    );
    let mut parts = vec![symbol("auto-nudge-icon", artwork, ink), pad(12.), message];
    if let Some((id, label, press)) = button {
        let style = Style::row()
            .height(Length::Px(32.))
            .radius(16.)
            .align(Align::Center)
            .state_layer(pressed);
        let words = [pad(12.), medium(label, 13., pressed), pad(12.)];
        parts.extend([pad(8.), control(id, label, style, words).on_press(press)]);
    }
    let close = icon_button_colored(
        "auto-nudge-dismiss",
        "Dismiss auto-nudge notice",
        32.,
        MaterialSymbol::Close,
        ink,
    );
    parts.extend([pad(4.), close.on_press(dismiss)]);
    let style = Style::row()
        .grow(1.)
        .align(Align::Center)
        .radius(12.)
        .padding_edges(Edges::new(16., 6., 8., 6.))
        .background(fill)
        .border(1., border);
    View::new(
        Node::new(Role::Group, "Auto-Ask")
            .id("auto-nudge")
            .styled(style),
    )
    .children(parts)
}

/// Finds the question in the terminal of the tab, with the search bar.
fn show(question: &str, state: Shared, ui: &Ui) -> Action {
    let part = question.trim_end_matches('…');
    let part: String = part.chars().take(LOOKED_FOR).collect();
    let ui = ui.clone();
    action(move || {
        state.1.update(|rusterm| rusterm.search_open = true);
        crate::update_search_query(state, &ui, part.clone());
    })
}

/// Opens the page of Auto-Ask.
fn open(state: Shared) -> Action {
    action(move || {
        state.1.update(|rusterm| {
            rusterm.tab_list = false;
            rusterm.tab_menu = None;
            rusterm.workspace_menu = None;
            rusterm.picker = None;
            rusterm.tab_settings_open = false;
            rusterm.hive = None;
            rusterm.app_settings_open = true;
            rusterm.judge_settings = true;
            // Read here, not while the page is drawn.
            let binding = rusterm.profile.binding();
            rusterm.judge_gateway = crate::judge_route::keeps_the_rules(&binding);
        });
    })
}

fn button(id: &str, label: &str, background: Color, color: Color, press: Action) -> V {
    let style = Style::row()
        .height(Length::Px(36.))
        .radius(18.)
        .align(Align::Center)
        .background(background)
        .state_layer(color);
    View::new(crate::look::focusable(Role::Button, label, style).id(id))
        .children([pad(18.), medium(label, 13., color), pad(18.)])
        .cursor(CursorStyle::Pointer)
        .on_press(press)
}

/// The way from the App settings to the page.
pub(crate) fn more(state: Shared) -> V {
    inline(
        0.,
        [button(
            "app-auto-judge-more",
            "Judge and more",
            SURFACE_HIGH,
            PRIMARY,
            open(state),
        )],
    )
}

/// A segmented control keeps this much free around its outline, for its focus
/// ring. Everything else is set in by as much, so that all have one left edge.
const AROUND_SEGMENTS: f32 = 5.;

fn inset(children: impl IntoIterator<Item = V>) -> V {
    let beside = Edges {
        left: AROUND_SEGMENTS,
        right: AROUND_SEGMENTS,
        top: 0.,
        bottom: 0.,
    };
    let style = Style::column().gap(10.).padding_edges(beside);
    group("", style, children)
}

/// One of the judges.
fn radio(
    state: Shared,
    id: &str,
    title: &str,
    note: &str,
    side: &str,
    choice: JudgeChoice,
    chosen: JudgeChoice,
) -> V {
    let style = Style::row()
        .width(Length::Percent(1.))
        .padding(10.)
        .gap(10.)
        .radius(12.)
        .align(Align::Center)
        .border(1., if choice == chosen { PRIMARY } else { OUTLINE })
        .background(if choice == chosen {
            SECONDARY_CONTAINER
        } else {
            SURFACE_HIGH
        })
        .state_layer(ON_SURFACE);
    let node = crate::look::focusable(Role::Radio, title, style)
        .id(id)
        .checked(choice == chosen)
        .focus_outline_radius(12.);
    let mark = if choice == chosen { "◉" } else { "○" };
    View::new(node)
        .children([
            medium(mark, 14., PRIMARY),
            group(
                "",
                Style::column().gap(2.).grow(1.),
                [
                    medium(title, 13., ON_SURFACE),
                    text(note, 11., ON_SURFACE_VARIANT),
                ],
            ),
            text(side, 11., ON_SURFACE_VARIANT),
        ])
        .cursor(CursorStyle::Pointer)
        .on_press(action(move || {
            state
                .1
                .update(|rusterm| rusterm.features.judge.judge = choice);
        }))
}

pub(crate) fn dialog(app: &Rusterm, state: Shared, ui: &Ui) -> V {
    let settings = app.features.judge;
    let close = || {
        let ui = ui.clone();
        action(move || crate::close_app_settings(state, &ui))
    };
    let on_off = {
        let ui = ui.clone();
        let segments = crate::dialog::on_off_segments(
            "judge-auto-ask",
            "Auto-Ask",
            app.features.auto_nudge,
            move |enabled| {
                let ui = ui.clone();
                action(move || crate::set_global_auto_nudge(state, &ui, enabled))
            },
        );
        let header = inset([group(
            "",
            Style::column().gap(2.),
            [
                medium("Auto-Ask", 13., ON_SURFACE),
                text(
                    "When an agent ends with a question in its text, show it as a question with answers. Workspaces and tabs can override this.",
                    11.,
                    ON_SURFACE_VARIANT,
                ),
            ],
        )]);
        group("", Style::column().gap(8.), [header, segments])
    };
    let alone = |value: WhenAlone| {
        action(move || {
            state
                .1
                .update(|rusterm| rusterm.features.judge.alone = value);
        })
    };
    let selected = match settings.alone {
        WhenAlone::Leave => "judge-alone-leave",
        WhenAlone::Decide => "judge-alone-decide",
    };
    let segments = SegmentedControl::new("judge-alone", "When the agent can decide it alone")
        .width(300.)
        .single_line_labels(true)
        .choices([
            SegmentedChoice::new(
                "judge-alone-leave",
                "Leave it to me",
                alone(WhenAlone::Leave),
            ),
            SegmentedChoice::new(
                "judge-alone-decide",
                "Tell it to decide",
                alone(WhenAlone::Decide),
            ),
        ])
        .single(crate::dialog::theme(), selected)
        .unwrap_or_else(|| group("", Style::row(), []));
    let body = View::new(
        Node::new(Role::Group, "Judge settings")
            .id("judge-body")
            .styled(Style {
                max_height: Length::Px((app.window.1 - 160.).max(0.)),
                ..Style::column().gap(10.).clip(true)
            }),
    )
    .children([
        on_off,
        inset([
        medium("Who judges whether you are needed", 13., ON_SURFACE),
        radio(
            state,
            "judge-rules",
            "Rules only",
            "Word patterns, as today",
            "Stays on this Mac",
            JudgeChoice::Rules,
            settings.judge,
        ),
        radio(
            state,
            "judge-haiku",
            "Claude Haiku 5.5",
            "Uses your Claude login",
            "No key",
            JudgeChoice::Haiku,
            settings.judge,
        ),
        text(
            if app.judge_gateway {
                "Your Claude settings use a gateway; the rules decide"
            } else {
                ""
            },
            11.,
            ON_SURFACE,
        ),
        text(
            "The rules look first: without a sign of a question nothing is sent. Otherwise only the last message of the agent goes to the judge. If it fails, takes longer than 5 seconds or is not sure, the rules decide.",
            11.,
            ON_SURFACE_VARIANT,
        ),
        medium("When the agent can decide it alone", 13., ON_SURFACE),
        ]),
        segments,
        inset([text(
            "Never told for a merge, a deletion, a release, a cost or a permission: those are always shown to you.",
            11.,
            ON_SURFACE_VARIANT,
        )]),
    ])
    .vertical_touch_scroll()
    .accessibility_scroll_pages();
    let footer = inline(
        8.,
        [
            spacer(),
            button("judge-done", "Done", PRIMARY, SURFACE_LOWEST, close()),
        ],
    );
    let header = inline(
        8.,
        [
            medium("Auto-Ask", 20., ON_SURFACE),
            spacer(),
            icon_button("judge-close", "Close", 32., MaterialSymbol::Close).on_press(close()),
        ],
    );
    let width = (app.window.0 - 32.).clamp(280., 560.);
    let panel = View::new(
        Node::new(Role::Dialog, "Auto-Ask")
            .id("judge-dialog")
            .styled(
                Style::column()
                    .width(Length::Px(width))
                    .padding(24. - AROUND_SEGMENTS)
                    .gap(14.)
                    .radius(16.)
                    .background(DIALOG)
                    .foreground(ON_SURFACE),
            ),
    )
    .children([inset([header]), body, inset([footer])]);
    let backdrop = Node::new(Role::Group, "").id("judge-backdrop").styled(
        Style::column()
            .align(Align::Center)
            .justify(Align::Center)
            .background(Color(0, 0, 0, 153))
            .absolute(Insets::all(0.)),
    );
    panel
        .modal_with_backdrop(backdrop, close())
        .modal_dismissal(ModalDismissal::Escape)
        .modal_initial_focus("judge-done")
}
