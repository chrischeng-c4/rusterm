//! The context usage of Claude Code in the window (`docs/context-usage.md`):
//! the rows MODEL, CONTEXT and COST of the Inspector, the chip of a tab, and
//! which tabs the reader looks at.

use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::OnceLock;
use std::time::Duration;

use surface::{Align, Length, Style};
use surface_material::VectorIcon;
use weave_desktop::Setup;
use weave_reactive::{effect, ReadSignal, WriteSignal};

use crate::context_usage::{
    cost_words, count_words, folders, shown, tokens_words, Folders, Found, Shown, Want, Worker,
    PERIOD,
};
use crate::inspector::{bar, fitted, part, section, CONTENT};
use crate::look::{ON_SURFACE, ON_SURFACE_VARIANT, WAITING, WARNING_CONTAINER};
use crate::profiles::Binding;
use crate::view::{group, icon, medium, text, V};
use crate::{Program, Rusterm, Session, Workspace};

/// A record without a saved tab goes when it is this old.
const STALE: Duration = Duration::from_secs(30 * 24 * 60 * 60);

fn runs_claude(session: &Session) -> bool {
    session.program == Program::Claude && session.exit.is_none() && session.live.is_some()
}

fn usage(app: &Rusterm, session: &Session) -> Option<Shown> {
    let usage = app.context.get(&session.tab_id)?;
    let id = session.claude_session_id.as_deref();
    // What the conversation file said is of the conversation it was read for.
    let same = id == Some(usage.session_id.as_str());
    shown(
        usage.record.as_ref(),
        id,
        runs_claude(session),
        usage.answer.as_ref().filter(|_| same),
        usage.totals.filter(|_| same),
    )
}

/// Material's "data usage" symbol, which Surface does not have: a ring of two
/// parts.
fn data_usage() -> &'static VectorIcon {
    static ICON: OnceLock<VectorIcon> = OnceLock::new();
    ICON.get_or_init(|| {
        let arc = |from: f32, to: f32| {
            let point = |radius: f32, step: usize| {
                let angle = (from + (to - from) * step as f32 / 24.).to_radians();
                [12. + radius * angle.cos(), 12. + radius * angle.sin()]
            };
            let outer = (0..=24).map(|step| point(10., step));
            let inner = (0..=24).rev().map(|step| point(7., step));
            outer.chain(inner).collect::<Vec<_>>()
        };
        VectorIcon::from_contours([arc(-84., 26.), arc(38., 264.)]).expect("two arcs")
    })
}

fn line(words: &str) -> V {
    text(&fitted(words, CONTENT, 13.), 13., ON_SURFACE)
}

fn below(words: &str) -> V {
    text(&fitted(words, CONTENT, 12.), 12., ON_SURFACE_VARIANT)
}

fn context(shown: &Shown) -> Option<V> {
    let tokens = shown.tokens.map(tokens_words);
    let Some(percent) = shown.percent else {
        let tokens = tokens?;
        let row = part(
            "inspector-context",
            &format!("Context {tokens}"),
            Style::row(),
            [line(&tokens)],
        );
        return Some(section("CONTEXT", [row]));
    };
    let full = shown.nearly_full();
    let (fill, color) = if full {
        (WAITING, WAITING)
    } else {
        (ON_SURFACE_VARIANT, ON_SURFACE)
    };
    let mut name = format!("Context {percent}%");
    let mut lines = Vec::new();
    if full {
        name.push_str(", nearly full");
        lines.push(group(
            "",
            Style::row().gap(6.).align(Align::Center),
            [
                icon("inspector-context-icon", data_usage(), WAITING),
                medium("Nearly full", 13., WAITING),
            ],
        ));
    }
    lines.push(group(
        "",
        Style::row().gap(10.).align(Align::Center),
        [
            bar(percent, fill),
            medium(&format!("{percent}%"), 11., color),
        ],
    ));
    if let Some(tokens) = tokens {
        let words = format!("{tokens} in the context");
        name.push_str(&format!(", {words}"));
        lines.push(below(&words));
    }
    let row = part("inspector-context", &name, Style::column().gap(6.), lines);
    Some(section("CONTEXT", [row]))
}

fn cost(shown: &Shown) -> Option<V> {
    let totals = shown.totals.map(|totals| {
        format!(
            "{} input, {} output",
            count_words(totals.input),
            count_words(totals.output)
        )
    });
    let Some(cost) = shown.cost_usd else {
        let totals = totals?;
        let row = part("inspector-tokens", &totals, Style::row(), [line(&totals)]);
        return Some(section("TOKENS USED", [row]));
    };
    let mut name = cost_words(cost);
    let mut lines = vec![line(&name)];
    if let Some(totals) = totals {
        let words = format!("{totals} tokens");
        lines.push(below(&words));
        name.push_str(&format!(", {words}"));
    }
    let row = part("inspector-cost", &name, Style::column().gap(6.), lines);
    Some(section("COST", [row]))
}

/// The rows of the Inspector.
pub(crate) fn parts(app: &Rusterm, session: &Session) -> Vec<V> {
    let Some(shown) = usage(app, session) else {
        return Vec::new();
    };
    let model = shown.model_words().map(|words| {
        let row = part("inspector-model", &words, Style::row(), [line(&words)]);
        section("MODEL", [row])
    });
    [model, context(&shown), cost(&shown)]
        .into_iter()
        .flatten()
        .collect()
}

/// The mark of a tab whose context is nearly full.
pub(crate) fn chip(app: &Rusterm, index: usize, session: &Session) -> Option<V> {
    let shown = usage(app, session).filter(Shown::nearly_full)?;
    let percent = shown.percent?;
    let id = format!("session-{index}-context");
    let pad = || group("", Style::row().width(Length::Px(4.)), []);
    Some(part(
        &id,
        &format!("Context {percent}% full"),
        Style::row()
            .height(Length::Px(20.))
            .radius(10.)
            .gap(3.)
            .shrink(0.)
            .align(Align::Center)
            .background(WARNING_CONTAINER),
        [
            pad(),
            icon(&format!("{id}-icon"), data_usage(), WAITING),
            medium(&format!("{percent}%"), 11., WAITING),
            pad(),
        ],
    ))
}

/// The Claude tabs of all workspaces: the effort of each is kept, also of one
/// that nobody looks at. `home` is the user's folder.
pub(crate) fn wanted(app: &Rusterm, home: &std::path::Path) -> Vec<Want> {
    let inspected = app.inspected().map(|session| &session.tab_id);
    let shown: HashSet<&str> = app
        .current()
        .map(|ws| ws.sessions.iter().map(|s| s.tab_id.as_str()).collect())
        .unwrap_or_default();
    let tabs = app.profiles.iter().flat_map(|desk| {
        let sessions = desk.workspaces.iter().flat_map(|w| &w.sessions);
        sessions.map(move |session| (desk, session))
    });
    tabs.filter(|(_, session)| runs_claude(session))
        .filter_map(|(desk, session)| {
            let binding = Binding {
                profile_id: desk.profile.id.clone(),
                auth_source: session.auth_source,
            };
            Some(Want {
                tab_id: session.tab_id.clone(),
                session_id: session.claude_session_id.clone()?,
                projects: binding.config(home).join("projects"),
                inspected: inspected == Some(&session.tab_id),
                shown: shown.contains(session.tab_id.as_str()),
            })
        })
        .collect()
}

fn all(app: &Rusterm) -> impl Iterator<Item = &Session> {
    app.profiles
        .iter()
        .flat_map(|profile| &profile.workspaces)
        .flat_map(|workspace: &Workspace| &workspace.sessions)
}

impl Rusterm {
    /// Keeps the effort that is known of the conversation of each tab (#384):
    /// what the Inspector shows, so the status of Claude Code before the last
    /// answer. Without either, what was known stays.
    pub(crate) fn note_efforts(&mut self) {
        let found = &self.context;
        let tabs = self
            .profiles
            .iter_mut()
            .flat_map(|profile| &mut profile.workspaces)
            .flat_map(|workspace| &mut workspace.sessions);
        for tab in tabs.filter(|tab| runs_claude(tab)) {
            let Some(id) = tab.claude_session_id.as_deref() else {
                continue;
            };
            let Some(usage) = found.get(&tab.tab_id).filter(|u| u.session_id == id) else {
                continue;
            };
            let record = usage.record.as_ref().filter(|r| r.session_id == id);
            // An answer that was in the file before fills an empty place only:
            // it can be from before `/effort`.
            let may_change = usage.fresh || !tab.efforts.contains_key(id);
            let known = match (record.filter(|r| r.model.is_some()), &usage.answer) {
                (Some(record), _) => &record.effort,
                (None, Some(answer)) if answer.model.is_some() && may_change => &answer.effort,
                _ => continue,
            };
            match known.as_deref().and_then(crate::effort::level) {
                Some(level) => {
                    tab.efforts.insert(id.to_owned(), level.to_owned());
                }
                None => {
                    tab.efforts.remove(id);
                }
            }
        }
    }
}

/// Keeps the reader on the tabs that are shown.
pub(crate) fn watch(cx: &mut Setup, state: ReadSignal<Rusterm>, set_state: WriteSignal<Rusterm>) {
    let Some(Folders { data, home }) = folders() else {
        return;
    };
    let (found, founds) = cx.channel::<Found>();
    let worker = Worker::start(Some(data), PERIOD, move |next| {
        found.send(next);
    });
    worker.prune(
        state.with(|app| all(app).map(|tab| tab.tab_id.clone()).collect()),
        STALE,
    );
    let asked = RefCell::new(Vec::new());
    let running = RefCell::new(HashSet::<String>::new());
    effect(move || {
        let (wants, now, ended) = state.with(|app| {
            let now: HashSet<String> = all(app)
                .filter(|tab| runs_claude(tab))
                .map(|tab| tab.tab_id.clone())
                .collect();
            // Not a closed tab: it can come back with its Claude.
            let ended: Vec<String> = all(app)
                .filter(|tab| running.borrow().contains(&tab.tab_id) && !now.contains(&tab.tab_id))
                .map(|tab| tab.tab_id.clone())
                .collect();
            (wanted(app, &home), now, ended)
        });
        running.replace(now);
        for tab in ended {
            worker.forget(tab);
        }
        if *asked.borrow() != wants {
            asked.replace(wants.clone());
            worker.want(wants);
        }
    });
    cx.receive(founds, move |found| {
        crate::slow_record::came("context");
        set_state.update(|app| {
            app.context = found;
            app.note_efforts();
        });
    });
}
