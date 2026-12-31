#[path = "support/home.rs"]
mod home;

use rusterm::{
    profiles::{AuthSource, Binding},
    AutoNudgeSource, FeatureFlag, Program, Rusterm, Session, Status, Workspace,
};
use surface::Rect;
use surface_app::Event;
use weave_desktop::testing::Harness;

fn model(n: usize) -> Rusterm {
    Rusterm::new(
        (0..n)
            .map(|i| {
                let path = format!("/tmp/project-{i}");
                let mut t = Session::new(&path, None, Program::Claude, Status::Idle);

                t.claude_session_id = Some(format!("saved-{i}"));
                let mut w = Workspace::new(&format!("devops:project-{i}"), vec![t]);
                w.folder = Some(path.into());
                w
            })
            .collect(),
    )
}
fn open(h: Rusterm, height: f32) -> Harness {
    let mut w = Harness::open(1000., height, move |wake| {
        rusterm::app(move || wake.wake(), h)
    });
    w.draw();
    w.draw();
    w
}
fn bounds(w: &Harness, id: &str) -> Rect {
    let node = w
        .runtime()
        .dom()
        .by_id(id)
        .unwrap_or_else(|| panic!("missing {id}"));
    w.runtime().computed().unwrap().nodes[node.index()].bounds
}
fn click(w: &mut Harness, id: &str) {
    assert!(w.runtime().dom().by_id(id).is_some(), "missing {id}");
    w.runtime_mut().activate(id).unwrap();
    w.draw();
    w.draw();
}
#[test]
fn many_workspaces_keep_chrome_stationary_and_the_last_row_reachable() {
    for n in [20, 50, 100] {
        let mut w = open(model(n), 570.);
        for (height, dense) in [(570., false), (420., true), (720., false)] {
            w.resize(1000., height);
            w.draw();
            let row_height = bounds(&w, "workspace-0").height;
            if dense != (row_height < 40.) {
                click(&mut w, "profile-menu-button");
                click(&mut w, "profile-manage");
                click(&mut w, "profile-dense");
                click(&mut w, "profile-close");
            }
            let top = bounds(&w, "profile-menu-button");
            let filter = bounds(&w, "workspace-filter");
            let list = bounds(&w, "workspace-list");
            let bottom = bounds(&w, "app-settings-button");
            assert!(w.runtime().dom().by_id("hive-button").is_none());
            assert!(
                top.y >= 0. && filter.y > top.y && list.y > filter.y && list.height > 60.,
                "{top:?} {list:?}"
            );
            assert!(
                list.y + list.height <= bottom.y + 0.5 && bottom.y + bottom.height <= height + 0.5
            );
            assert_eq!(
                bounds(&w, "workspace-0").height,
                if dense { 32. } else { 50. }
            );
            for delta in [100000., -100000.] {
                w.runtime_mut()
                    .dispatch(Event::Scroll {
                        x: list.x + 30.,
                        y: list.y + 20.,
                        delta_x: 0.,
                        delta_y: delta,
                    })
                    .unwrap();
                w.draw();
                assert_eq!(bounds(&w, "profile-menu-button"), top);
                assert_eq!(bounds(&w, "app-settings-button"), bottom);
                let row = bounds(
                    &w,
                    &format!("workspace-{}", if delta > 0. { n - 1 } else { 0 }),
                );
                assert!(
                    row.y >= list.y - 1. && row.y + row.height <= list.y + list.height + 1.,
                    "{n}: {row:?} outside {list:?}"
                );
            }
        }
    }
}
#[test]
fn overrides_resolve_all_54_combinations_and_do_not_cross_profiles() {
    use FeatureFlag::{Inherit, Off, On};
    let mut h = model(1);
    let work = h.add_profile("Work").unwrap();
    h.select_profile(work);
    assert_eq!(h.copy_workspaces(0, &[0]), 1);
    let modes = [Inherit, On, Off];
    for global in [false, true] {
        h.features.auto_nudge = global;
        for profile in modes {
            h.profile.features.auto_nudge = profile;
            for ws in modes {
                h.workspaces[0].features.auto_nudge = ws;
                for tab in modes {
                    h.workspaces[0].sessions[0].features.auto_nudge = tab;
                    let val = tab.resolve(ws.resolve(profile.resolve(global)));
                    let src = if tab != Inherit {
                        AutoNudgeSource::Tab
                    } else if ws != Inherit {
                        AutoNudgeSource::Workspace
                    } else if profile != Inherit {
                        AutoNudgeSource::Profile
                    } else {
                        AutoNudgeSource::Global
                    };
                    assert_eq!(h.resolve_auto_nudge(0, 0), (val, src));
                    assert_eq!(
                        h.profiles()[0].effective(global, 0, Some(0)),
                        (global, AutoNudgeSource::Global)
                    );
                }
            }
        }
    }
}
#[test]
fn profiles_are_peers_copy_settings_only_and_remember_selection() {
    let mut h = model(4);
    assert_eq!(h.profile.binding(), Binding::default());
    assert!(h.add_profile("default").is_err());
    assert!(h.add_profile(" ").is_err());
    h.select_workspace(2);
    h.filter = "test".into();
    h.workspaces[1].sessions[0].status = Status::Waiting;
    h.workspaces[2].pinned = true;
    h.workspaces[2].worktree_layout = rusterm::discover::WorktreeLayout::Alongside;
    let index = h.add_profile(" Work ").unwrap();
    assert!(h.add_profile("work").is_err());
    h.select_profile(index);
    assert!(h.workspaces.is_empty() && h.filter.is_empty());
    h.profile.source = AuthSource::ApiKey;
    assert_eq!(h.copy_workspaces(0, &[1, 2, 2, 99]), 2);
    assert_eq!(h.copy_workspaces(0, &[1, 2]), 0);
    assert_eq!(
        h.workspaces[0].worktree_layout,
        rusterm::discover::WorktreeLayout::Alongside
    );
    assert!(h.workspaces[0].pinned);
    for tab in h.workspaces.iter().flat_map(|w| &w.sessions) {
        assert_eq!(tab.auth_source, AuthSource::ApiKey);
        assert_eq!(tab.program, Program::Shell);
        assert!(tab.claude_session_id.is_none());
    }
    h.select_next_waiting();
    assert_eq!(h.profile.name, "Work");
    h.select_waiting_any();
    assert!(h.profile.native());
    assert_eq!(h.selected, 1);
    assert_eq!(
        h.workspaces[1].sessions[0].claude_session_id.as_deref(),
        Some("saved-1")
    );
    h.select_profile(index);
    let dir = h.profile.binding().config(std::path::Path::new("/home"));
    h.profile.source = AuthSource::OAuth;
    assert_eq!(
        h.profile.binding().config(std::path::Path::new("/home")),
        dir
    );
    assert_eq!(
        h.current().unwrap().sessions[0].auth_source,
        AuthSource::ApiKey
    );
}
#[test]
fn add_profile_copy_switch_change_source_and_rename() {
    let mut w = open(model(3), 720.);
    click(&mut w, "profile-menu-button");
    click(&mut w, "profile-add");
    w.runtime_mut()
        .dispatch(Event::Text("Work".into()))
        .unwrap();
    w.draw();
    click(&mut w, "profile-confirm");
    assert!(w.runtime().dom().by_id("profile-login").is_some());
    click(&mut w, "profile-auto-nudge-on");
    click(&mut w, "use-key");
    click(&mut w, "profile-copy");
    click(&mut w, "copy-all");
    click(&mut w, "profile-confirm");
    click(&mut w, "profile-close");
    assert!(w.runtime().dom().by_id("workspace-2").is_some());
    let label = |w: &Harness| {
        let d = w.runtime().dom();
        d.get(d.by_id("info-profile").unwrap())
            .unwrap()
            .name()
            .to_owned()
    };
    assert!(label(&w).contains("API Key"));
    click(&mut w, "profile-0");
    assert!(w.runtime().dom().by_id("info-profile").is_none());
    click(&mut w, "profile-1");
    click(&mut w, "info-profile");
    click(&mut w, "use-oauth");
    click(&mut w, "profile-rename");
    click(&mut w, "profile-confirm");
    click(&mut w, "profile-close");
    assert!(label(&w).contains("API Key"));
    click(&mut w, "new-session");
    assert!(label(&w).contains("OAuth"));
    let b = bounds(&w, "new-session");
    w.runtime_mut()
        .dispatch(Event::SecondaryDown {
            x: b.x + b.width / 2.,
            y: b.y + b.height / 2.,
        })
        .unwrap();
    w.draw();
    click(&mut w, "tab-key");
    assert!(label(&w).contains("API Key"));
    click(&mut w, "info-profile");
    click(&mut w, "profile-tab");
    click(&mut w, "tab-oauth");
    assert!(label(&w).contains("OAuth"));
}

#[test]
fn local_jump_stays_put_and_cross_profile_jump_reveals_waiting_workspace() {
    use surface_app::{Key, KeyPress, Modifiers};
    let mut h = model(100);
    h.workspaces[99].sessions[0].status = Status::Waiting;
    h.filter = "project-0".into();
    let work = h.add_profile("Work").unwrap();
    h.select_profile(work);
    h.copy_workspaces(0, &[0]);
    let mut w = open(h, 460.);
    let jump = |w: &mut Harness, shift| {
        let key = KeyPress::new(
            Key::Character("j".into()),
            Modifiers {
                meta: true,
                shift,
                ..Default::default()
            },
        );
        assert!(w.runtime_mut().shortcut(&key).unwrap());
        w.draw();
        w.draw();
    };
    jump(&mut w, false);
    assert!(w.runtime().dom().by_id("info-profile").is_some());
    jump(&mut w, true);
    assert!(w.runtime().dom().by_id("info-profile").is_none());
    let list = bounds(&w, "workspace-list");
    let row = bounds(&w, "workspace-99");
    assert!(
        row.y >= list.y - 1. && row.y + row.height <= list.y + list.height + 1.,
        "{row:?} vs {list:?}"
    );
}

#[test]
fn management_switcher_and_destructive_confirmation_return_to_default() {
    let mut h = model(2);
    h.workspaces[0].sessions[0].status = Status::Waiting;
    let work = h.add_profile("Work").unwrap();
    let third = h.add_profile("A longer third profile").unwrap();
    h.select_profile(third);
    assert_eq!(h.copy_workspaces(third, &[0]), 0);
    // It was set up before, so **Remove key** is not disabled.
    h.select_profile(work);
    h.profile.configured = true;
    h.select_profile(third);
    let mut w = open(h, 480.);
    click(&mut w, "profile-menu-button");
    click(&mut w, &format!("profile-pick-{work}"));
    click(&mut w, "empty-connect");
    click(&mut w, "profile-key-remove");
    click(&mut w, "profile-close");
    click(&mut w, "profile-check");
    click(&mut w, "profile-login");
    click(&mut w, "profile-copy");
    click(&mut w, "copy-next");
    click(&mut w, "copy-next");
    click(&mut w, "copy-item-0");
    click(&mut w, "copy-item-0");
    click(&mut w, "profile-close");
    click(&mut w, "profile-remove");
    click(&mut w, "profile-close");
    click(&mut w, "profile-remove");
    click(&mut w, "profile-confirm");
    assert!(w.runtime().dom().by_id("workspace-1").is_some());
    click(&mut w, "profile-menu-button");
    click(&mut w, "profile-manage");
    assert!(w.runtime().dom().by_id("profile-remove").is_none());
    assert!(w.runtime().dom().by_id("profile-rename").is_none());
    click(&mut w, "profile-copy");
    click(&mut w, "profile-close");
    click(&mut w, "profile-new");
    click(&mut w, "profile-confirm");
    assert!(w.runtime().dom().by_id("profile-name").is_some());
}

#[test]
fn settings_offer_no_agent_profiles_while_hive_is_off() {
    let mut w = open(model(1), 720.);
    click(&mut w, "app-settings-button");
    let dom = w.runtime().dom();
    assert!(dom.by_id("app-settings-dialog").is_some());
    assert!(dom.by_id("app-agent-profiles").is_none());
}

fn name_of(w: &Harness, id: &str) -> String {
    let dom = w.runtime().dom();
    let node = dom.by_id(id).unwrap_or_else(|| panic!("missing {id}"));
    dom.get(node).unwrap().name().to_owned()
}
fn said(w: &Harness, words: &str) -> bool {
    let dom = w.runtime().dom();
    let mut stack = vec![dom.by_id("window").unwrap()];
    while let Some(node) = stack.pop() {
        if dom.get(node).unwrap().name() == words {
            return true;
        }
        stack.extend(dom.children(node));
    }
    false
}
/// A window with the selected profile `Work`, whose tab has `source` while the
/// profile's new tabs use OAuth.
fn work(source: AuthSource) -> Rusterm {
    let mut h = model(1);
    let index = h.add_profile("Work").unwrap();
    h.select_profile(index);
    h.profile.source = AuthSource::OAuth;
    h.profile.configured = true;
    let mut tab = Session::new("/tmp/work", None, Program::Claude, Status::Idle);
    tab.auth_source = source;
    h.workspaces = vec![Workspace::new("work", vec![tab])];
    h
}

#[test]
fn the_chip_says_when_a_tab_does_not_use_the_default_sign_in() {
    let w = open(work(AuthSource::OAuth), 720.);
    assert_eq!(name_of(&w, "info-profile"), "Work · OAuth");
    let w = open(work(AuthSource::ApiKey), 720.);
    assert_eq!(name_of(&w, "info-profile"), "Work · API Key · not default");
}

#[test]
fn a_new_profile_shows_that_it_needs_setup() {
    let mut h = work(AuthSource::OAuth);
    h.profile.configured = false;
    let mut w = open(h, 720.);
    click(&mut w, "profile-menu-button");
    click(&mut w, "profile-manage");
    for words in ["OAuth · Not signed in", "API key", "New tabs · needs setup"] {
        assert!(said(&w, words), "{words}");
    }
    for id in ["profile-logout", "profile-key-remove"] {
        assert!(w.runtime().dom().by_id(id).is_some(), "missing {id}");
        let _ = w.runtime_mut().activate(id);
        w.draw();
        let dom = w.runtime().dom();
        assert!(dom.by_id("profile-confirm").is_none(), "{id} is disabled");
    }
}

#[test]
fn the_default_profile_does_not_claim_to_be_signed_out() {
    let mut w = open(model(1), 720.);
    click(&mut w, "profile-menu-button");
    click(&mut w, "profile-manage");
    assert!(said(&w, "Claude Code · Not known"));
    assert!(!said(&w, "Claude Code · Not signed in"));
    assert!(!said(&w, "OAuth · Not signed in"));
}

#[test]
fn the_switcher_and_the_copy_list_show_icons() {
    let mut w = open(work(AuthSource::OAuth), 720.);
    click(&mut w, "profile-menu-button");
    click(&mut w, "profile-manage");
    click(&mut w, "profile-copy");
    assert!(w.runtime().dom().by_id("copy-ring-0").is_some());
    click(&mut w, "copy-all");
    assert!(w.runtime().dom().by_id("copy-check-0").is_some());
    assert_eq!(name_of(&w, "copy-item-0"), "devops:project-0");
}

fn key(w: &mut Harness, key: surface_app::Key) {
    use surface_app::{KeyStroke, Modifiers};
    // As the platform does: what the key leaves is dispatched.
    let outcome = w
        .runtime_mut()
        .key_stroke(&KeyStroke::new(Some(key), Modifiers::default()), || None)
        .unwrap();
    if let surface_app::KeyOutcome::Dispatch(event) = outcome {
        w.runtime_mut().dispatch(event).unwrap();
    }
    w.draw();
    w.draw();
}

#[track_caller]
fn focus(w: &Harness, id: &str) {
    assert_eq!(w.runtime().focused(), Some(id));
}

fn with(names: &[&str]) -> Rusterm {
    let mut h = model(1);
    for name in names {
        h.add_profile(name).unwrap();
    }
    h.select_profile(0);
    h
}

#[test]
fn the_profile_menu_moves_with_the_arrows_and_selects_with_enter() {
    use surface_app::Key;
    let mut w = open(with(&["Work", "Personal"]), 700.);
    click(&mut w, "profile-menu-button");
    focus(&w, "profile-pick-0");
    for id in [
        "profile-pick-1",
        "profile-pick-2",
        "profile-add",
        "profile-manage",
        "profile-pick-0",
    ] {
        key(&mut w, Key::ArrowDown);
        focus(&w, id);
    }
    key(&mut w, Key::ArrowUp);
    focus(&w, "profile-manage");
    for _ in 0..3 {
        key(&mut w, Key::ArrowUp);
    }
    focus(&w, "profile-pick-1");
    key(&mut w, Key::Enter);
    assert!(w.runtime().dom().by_id("profile-pick-1").is_none(), "open");
    assert!(name_of(&w, "profile-menu-button") == "Profiles");
    click(&mut w, "profile-menu-button");
    focus(&w, "profile-pick-1");
}

#[test]
fn the_two_profile_buttons_move_with_left_and_right() {
    use surface_app::Key;
    let mut w = open(with(&["Work"]), 700.);
    for _ in 0..40 {
        if w.runtime().focused() == Some("profile-0") {
            break;
        }
        w.runtime_mut()
            .dispatch(Event::FocusNext { reverse: false })
            .unwrap();
        w.draw();
    }
    focus(&w, "profile-0");
    key(&mut w, Key::ArrowRight);
    focus(&w, "profile-1");
    key(&mut w, Key::ArrowLeft);
    focus(&w, "profile-0");
    key(&mut w, Key::ArrowRight);
    key(&mut w, Key::Enter);
    click(&mut w, "profile-menu-button");
    focus(&w, "profile-pick-1");
}
