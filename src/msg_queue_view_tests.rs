use super::*;
use crate::look::WAITING;
use crate::msg_queue::{ProgramKind, QueuedMsg};

fn sample_msg(id: u64, sender: &str, text: &str, queued_at_ms: u64) -> QueuedMsg {
    QueuedMsg {
        id,
        profile_id: "default".to_owned(),
        tab_id: "tab-1".to_owned(),
        workspace: "demo".to_owned(),
        from_session_id: Some(id),
        from_label: sender.to_owned(),
        raw_message: text.to_owned(),
        formatted: format!("[Message from {sender}] {text}"),
        expected_program: ProgramKind::Claude,
        expected_live: Some(10),
        queued_at_ms,
        direct_reply: None,
    }
}

fn labels_of(state: Shared, session: Session) -> Vec<String> {
    let weaved = weave_desktop::WeaveApp::new(
        || {},
        move |_| {
            let session = session.clone();
            move || {
                state
                    .0
                    .with(|app| section(app, &session, state, &None))
                    .unwrap_or_else(|| V::new(Node::new(Role::Group, "")))
            }
        },
    );
    let runtime = surface_app::Runtime::new(weaved).expect("runtime");
    runtime
        .dom()
        .iter()
        .map(|(_, node)| node.name().to_owned())
        .filter(|name| !name.is_empty())
        .collect()
}

#[test]
fn count_pill_is_hidden_when_empty_and_never_uses_amber() {
    assert!(count_pill("q-pill", 0).is_none());
    let pill = count_pill("q-pill", 3).expect("non-empty pill");
    let bg = pill.node().style().background;
    assert_eq!(bg, SECONDARY_CONTAINER);
    assert_ne!(bg, WAITING);
}

#[test]
fn wait_label_formats_elapsed_and_flags_long_waits() {
    let base = 1_700_000_000_000u64;
    assert_eq!(wait_label(base, base + 12_000), ("now".to_owned(), false));
    assert_eq!(
        wait_label(base, base + 5 * 60_000),
        ("5 min".to_owned(), false)
    );
    assert_eq!(
        wait_label(base, base + (3 * 3600 + 12 * 60) * 1000),
        ("3 h 12 min".to_owned(), true)
    );
}

#[test]
fn waiting_reason_covers_working_waiting_and_draft_without_mentioning_steer() {
    for (status, retry, expected) in [
        (Status::Running, false, "Agent is working."),
        (Status::Waiting, false, "Waiting for your answer."),
        (
            Status::Idle,
            true,
            "Draft or prompt in input box — waiting to retry.",
        ),
    ] {
        let text = waiting_reason(status, retry);
        assert_eq!(text, expected);
        assert!(!text.to_ascii_lowercase().contains("steer"));
    }
}

#[test]
fn preview_text_truncates_long_messages_and_expands() {
    let short = "Short message.";
    assert_eq!(preview_text(short, false), (short.to_owned(), false));

    let long = "a".repeat(LONG_MSG_CHARS + 40);
    let (collapsed, is_long) = preview_text(&long, false);
    assert!(is_long);
    assert!(collapsed.ends_with('…'));
    assert!(collapsed.chars().count() < long.chars().count());

    let (expanded, is_long_exp) = preview_text(&long, true);
    assert!(is_long_exp);
    assert_eq!(expanded, long);
}

#[test]
fn section_is_implemented_and_contains_no_steer_controls() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-1".to_owned();
    session.program = crate::Program::Claude;
    session.reported = true;
    session.status = Status::Running;
    let mut rusterm = crate::resume_guard::tests::rusterm(vec![session.clone()]);
    rusterm
        .msg_queue
        .enqueue(sample_msg(
            1,
            "worker-ui",
            "Layout check done.",
            wall_now_ms(),
        ))
        .unwrap();
    let state = weave_reactive::signal(rusterm);
    let labels = labels_of(state, session);
    let joined = labels.join(" ").to_ascii_lowercase();
    assert!(joined.contains("layout check done."), "got: {joined}");
    assert!(!joined.contains("steer"), "no steer text allowed: {joined}");
}

#[test]
fn empty_many_and_long_states_render_without_steer() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-2".to_owned();
    session.program = crate::Program::Claude;
    session.reported = true;
    session.status = Status::Running;

    // Empty state
    let empty_app = crate::resume_guard::tests::rusterm(vec![session.clone()]);
    let empty_state = weave_reactive::signal(empty_app);
    let empty_labels = labels_of(empty_state, session.clone());
    assert!(empty_labels.iter().any(|l| l == "No queued messages."));

    // Many (8+) state with scroll container
    let mut many_app = crate::resume_guard::tests::rusterm(vec![session.clone()]);
    let now = wall_now_ms();
    for i in 1..=8 {
        many_app
            .msg_queue
            .enqueue(QueuedMsg {
                tab_id: "tab-2".to_owned(),
                ..sample_msg(i, "worker-api", &format!("Item {i}"), now - i * 60_000)
            })
            .unwrap();
    }
    let many_state = weave_reactive::signal(many_app);
    let many_labels = labels_of(many_state, session.clone());
    assert!(many_labels.iter().any(|l| l == "Item 1"));
    assert!(many_labels.iter().any(|l| l == "Item 8"));
    assert!(!many_labels.join(" ").to_ascii_lowercase().contains("steer"));

    // Long message (3 h+ wait)
    let mut long_app = crate::resume_guard::tests::rusterm(vec![session.clone()]);
    let long_body =
        "Long queued message content for wrapping and expand/collapse testing. ".repeat(4);
    long_app
        .msg_queue
        .enqueue(QueuedMsg {
            tab_id: "tab-2".to_owned(),
            ..sample_msg(99, "planner", &long_body, now - (3 * 3600 + 12 * 60) * 1000)
        })
        .unwrap();
    let long_state = weave_reactive::signal(long_app);
    let long_labels = labels_of(long_state, session);
    assert!(long_labels.iter().any(|l| l == "Show more"));
    assert!(long_labels
        .iter()
        .any(|l| l.contains("Waiting for a long time")));
}

#[cfg(target_os = "macos")]
fn write_bmp(path: &std::path::Path, shot: &surface_wgpu::Capture) {
    let mut file = b"BM".to_vec();
    let length = 54 + shot.rgba.len() as u32;
    for word in [length, 0, 54, 40, shot.width, shot.height] {
        file.extend(word.to_le_bytes());
    }
    file.extend([1, 0, 32, 0]);
    file.extend([0; 24]);
    for row in shot.rgba.chunks(shot.width as usize * 4).rev() {
        for pixel in row.chunks(4) {
            file.extend([pixel[2], pixel[1], pixel[0], pixel[3]]);
        }
    }
    std::fs::write(path, file).unwrap();
}

#[cfg(target_os = "macos")]
fn capture_panel(name: &str, size: (f32, f32), setup: impl FnOnce(&mut Rusterm, &mut Session)) {
    let out_dir = std::path::Path::new("work/part2-screenshots");
    std::fs::create_dir_all(out_dir).unwrap();

    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-shot".to_owned();
    session.program = crate::Program::Claude;
    session.reported = true;
    session.status = Status::Running;
    session.status_since = Some(Instant::now() - Duration::from_secs(240));
    session.session_name = Some("console".to_owned());

    let mut app = crate::resume_guard::tests::rusterm(vec![session.clone()]);
    app.window = size;
    app.inspector_open = true;
    setup(&mut app, &mut session);
    app.workspaces[0].sessions[0] = session.clone();

    let state = weave_reactive::signal(app);
    let weaved = weave_desktop::WeaveApp::new(
        || {},
        move |_| {
            move || {
                let app_view = state.0.with(|a| {
                    let s = &a.workspaces[0].sessions[0];
                    crate::inspector::panel(a, s, state, &None)
                });
                V::new(
                    Node::new(Role::Group, "Root").styled(
                        Style::row()
                            .width(Length::Px(size.0))
                            .height(Length::Px(size.1))
                            .justify(Align::End)
                            .background(crate::look::SURFACE),
                    ),
                )
                .children([app_view])
            }
        },
    );
    let mut runtime = surface_app::Runtime::new(weaved).expect("a window");
    runtime.set_viewport(size.0, size.1).expect("viewport");

    let instance = wgpu::Instance::default();
    let adapter =
        pollster::block_on(surface_wgpu::Renderer::request(&instance, None)).expect("wgpu adapter");
    let mut gpu = pollster::block_on(surface_wgpu::Renderer::new(
        &adapter,
        wgpu::TextureFormat::Rgba8Unorm,
    ))
    .expect("wgpu renderer");
    for font in crate::fonts() {
        gpu.text.add_font(font);
    }
    let mut list = None;
    for _ in 0..4 {
        list = Some(
            runtime
                .render_extended(size.0, size.1, &mut gpu.text)
                .expect("frame"),
        );
    }
    let shot = gpu
        .capture_extended(
            &list.expect("frame"),
            size.0 as u32 * 2,
            size.1 as u32 * 2,
            2.,
        )
        .expect("capture");
    write_bmp(&out_dir.join(format!("{name}.bmp")), &shot);
}

#[cfg(target_os = "macos")]
#[test]
#[ignore = "writes headless Part 2 screenshots to work/part2-screenshots"]
fn capture_part2_screenshots() {
    let now = wall_now_ms();
    capture_panel("empty", (320., 560.), |_, _| {});
    capture_panel("single", (320., 560.), |app, _| {
        app.msg_queue
            .enqueue(QueuedMsg {
                tab_id: "tab-shot".to_owned(),
                ..sample_msg(
                    1,
                    "worker-ui",
                    "Layout check finished cleanly.",
                    now - 45_000,
                )
            })
            .unwrap();
    });
    capture_panel("many", (320., 620.), |app, _| {
        for i in 1..=9 {
            app.msg_queue
                .enqueue(QueuedMsg {
                    tab_id: "tab-shot".to_owned(),
                    ..sample_msg(
                        i,
                        if i % 2 == 0 {
                            "worker-api"
                        } else {
                            "worker-ui"
                        },
                        &format!("Queued update #{i} waiting for turn end."),
                        now - i * 90_000,
                    )
                })
                .unwrap();
        }
    });
    capture_panel("long", (320., 620.), |app, _| {
        let body = "This is a long queued message demonstrating three-line collapsing with an inline Show more toggle, plus a calm long-wait indicator after three hours without using amber. ".repeat(2);
        app.msg_queue
            .enqueue(QueuedMsg {
                tab_id: "tab-shot".to_owned(),
                ..sample_msg(10, "planner", &body, now - (3 * 3600 + 12 * 60) * 1000)
            })
            .unwrap();
        app.msg_queue
            .enqueue(QueuedMsg {
                tab_id: "tab-shot".to_owned(),
                ..sample_msg(11, "planner", &body, now - 4 * 60_000)
            })
            .unwrap();
        app.expanded_queued_msgs.insert(11);
    });
    capture_panel("narrow", (360., 560.), |app, _| {
        app.msg_queue
            .enqueue(QueuedMsg {
                tab_id: "tab-shot".to_owned(),
                ..sample_msg(20, "worker-ui", "Narrow overlay preview.", now - 120_000)
            })
            .unwrap();
    });
    capture_window("tab-count", (640., 160.), |app, _| {
        for i in 1..=3 {
            app.msg_queue
                .enqueue(QueuedMsg {
                    tab_id: "tab-shot".to_owned(),
                    ..sample_msg(
                        30 + i,
                        "worker-ui",
                        &format!("Queued item {i}"),
                        now - i * 30_000,
                    )
                })
                .unwrap();
        }
    });
}

#[cfg(target_os = "macos")]
fn capture_window(name: &str, size: (f32, f32), setup: impl FnOnce(&mut Rusterm, &mut Session)) {
    let out_dir = std::path::Path::new("work/part2-screenshots");
    std::fs::create_dir_all(out_dir).unwrap();

    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-shot".to_owned();
    session.program = crate::Program::Claude;
    session.reported = true;
    session.status = Status::Running;
    session.status_since = Some(Instant::now() - Duration::from_secs(240));
    session.session_name = Some("console".to_owned());

    let mut app = crate::resume_guard::tests::rusterm(vec![session.clone()]);
    app.window = size;
    app.inspector_open = false;
    setup(&mut app, &mut session);
    app.workspaces[0].sessions[0] = session;

    let state = weave_reactive::signal(app);
    let weaved = weave_desktop::WeaveApp::new(
        || {},
        move |_| move || state.0.with(|a| crate::view::window(a, state, &None)),
    );
    let mut runtime = surface_app::Runtime::new(weaved).expect("a window");
    runtime.set_viewport(size.0, size.1).expect("viewport");

    let instance = wgpu::Instance::default();
    let adapter =
        pollster::block_on(surface_wgpu::Renderer::request(&instance, None)).expect("wgpu adapter");
    let mut gpu = pollster::block_on(surface_wgpu::Renderer::new(
        &adapter,
        wgpu::TextureFormat::Rgba8Unorm,
    ))
    .expect("wgpu renderer");
    for font in crate::fonts() {
        gpu.text.add_font(font);
    }
    let mut list = None;
    for _ in 0..4 {
        list = Some(
            runtime
                .render_extended(size.0, size.1, &mut gpu.text)
                .expect("frame"),
        );
    }
    let shot = gpu
        .capture_extended(
            &list.expect("frame"),
            size.0 as u32 * 2,
            size.1 as u32 * 2,
            2.,
        )
        .expect("capture");
    write_bmp(&out_dir.join(format!("{name}.bmp")), &shot);
}

fn find_by_id<A: surface_app::Application>(
    runtime: &surface_app::Runtime<A>,
    target: &str,
) -> Option<surface::Color> {
    runtime
        .dom()
        .iter()
        .find(|(_, node)| node.stable_id() == Some(target))
        .map(|(_, node)| node.style().background)
}

#[test]
fn tab_strip_and_inspector_toggle_show_quiet_queue_pill_only_when_nonzero() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-pill".to_owned();
    session.program = crate::Program::Claude;
    session.reported = true;
    session.status = Status::Running;
    let empty_app = crate::resume_guard::tests::rusterm(vec![session.clone()]);
    let empty_state = weave_reactive::signal(empty_app);
    let empty_rt = surface_app::Runtime::new(weave_desktop::WeaveApp::new(
        || {},
        move |_| {
            move || {
                empty_state
                    .0
                    .with(|app| crate::view::window(app, empty_state, &None))
            }
        },
    ))
    .expect("runtime");
    assert!(find_by_id(&empty_rt, "session-0-queue").is_none());
    assert!(find_by_id(&empty_rt, "inspector-queue-count").is_none());

    let mut busy_app = crate::resume_guard::tests::rusterm(vec![session]);
    busy_app
        .msg_queue
        .enqueue(QueuedMsg {
            tab_id: "tab-pill".to_owned(),
            ..sample_msg(1, "worker-a", "First queued.", wall_now_ms())
        })
        .unwrap();
    busy_app
        .msg_queue
        .enqueue(QueuedMsg {
            tab_id: "tab-pill".to_owned(),
            ..sample_msg(2, "worker-b", "Second queued.", wall_now_ms())
        })
        .unwrap();
    let busy_state = weave_reactive::signal(busy_app);
    let busy_rt = surface_app::Runtime::new(weave_desktop::WeaveApp::new(
        || {},
        move |_| {
            move || {
                busy_state
                    .0
                    .with(|app| crate::view::window(app, busy_state, &None))
            }
        },
    ))
    .expect("runtime");
    let tab_pill_bg = find_by_id(&busy_rt, "session-0-queue").expect("tab strip pill");
    assert_eq!(tab_pill_bg, SECONDARY_CONTAINER);
    assert_ne!(tab_pill_bg, WAITING);
    let toggle_pill_bg =
        find_by_id(&busy_rt, "inspector-queue-count").expect("inspector toggle pill");
    assert_eq!(toggle_pill_bg, SECONDARY_CONTAINER);
    assert_ne!(toggle_pill_bg, WAITING);
}

#[test]
fn hold_and_save_failed_reasons_render_without_steer_even_when_empty() {
    use crate::msg_queue::{HoldReason, Phase, RetryReason, StepEvent, TabState};
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-hold-view".to_owned();
    session.program = crate::Program::Claude;
    session.reported = true;
    session.status = Status::Idle;
    session.live = Some(10);

    let tab_state = TabState {
        exists: true,
        program: crate::Program::Claude,
        reported: true,
        status: Status::Idle,
        exited: false,
        live: Some(10),
        turn_over: false,
    };
    let now = Instant::now();

    for (box_check, expected_text) in [
        (
            crate::msg_queue::BoxCheck::HasDraft,
            HoldReason::HasDraft.label(false),
        ),
        (
            crate::msg_queue::BoxCheck::Unreadable,
            HoldReason::Unreadable.label(false),
        ),
    ] {
        let mut app = crate::resume_guard::tests::rusterm(vec![session.clone()]);
        // Move tab into Hold with 0 queued messages by simulating unclear handover.
        app.msg_queue
            .enqueue(QueuedMsg {
                tab_id: "tab-hold-view".to_owned(),
                ..sample_msg(1, "worker-a", "unclear", wall_now_ms())
            })
            .unwrap();
        let _ = app
            .msg_queue
            .apply_event("tab-hold-view", StepEvent::Tick, tab_state, now);
        let _ = app.msg_queue.apply_event(
            "tab-hold-view",
            StepEvent::Saved {
                msg_id: 1,
                result: Ok(()),
            },
            tab_state,
            now,
        );
        let _ = app.msg_queue.apply_event(
            "tab-hold-view",
            StepEvent::Delivered {
                msg_id: 1,
                delivered: false,
                retryable: false,
                unclear: true,
                reason: Some("result is not known".to_owned()),
                to_session_id: Some(10),
                reply_json: serde_json::json!({}),
            },
            tab_state,
            now,
        );
        let _ = app.msg_queue.apply_event(
            "tab-hold-view",
            StepEvent::BoxChecked { result: box_check },
            tab_state,
            now,
        );
        let state = weave_reactive::signal(app);
        let labels = labels_of(state, session.clone());
        assert!(labels.iter().any(|l| l == "No queued messages."));
        assert!(
            labels.iter().any(|l| l == expected_text),
            "expected '{expected_text}' in {labels:?}"
        );
        assert!(!labels.join(" ").to_ascii_lowercase().contains("steer"));
    }

    // SaveFailed with a queued message displays retry save reason without steer.
    let mut app = crate::resume_guard::tests::rusterm(vec![session.clone()]);
    app.msg_queue
        .enqueue(QueuedMsg {
            tab_id: "tab-hold-view".to_owned(),
            ..sample_msg(2, "worker-a", "retry-save", wall_now_ms())
        })
        .unwrap();
    let _ = app
        .msg_queue
        .apply_event("tab-hold-view", StepEvent::Tick, tab_state, now);
    let _ = app.msg_queue.apply_event(
        "tab-hold-view",
        StepEvent::Saved {
            msg_id: 2,
            result: Err("disk full".to_owned()),
        },
        tab_state,
        now,
    );
    assert!(matches!(
        app.msg_queue.phase_of("tab-hold-view"),
        Phase::Retry {
            reason: RetryReason::SaveFailed,
            ..
        }
    ));
    let state = weave_reactive::signal(app);
    let labels = labels_of(state, session);
    assert!(labels.iter().any(|l| l.contains("Could not save")));
    assert!(!labels.join(" ").to_ascii_lowercase().contains("steer"));
}

#[test]
fn idle_section_does_not_repeat_delivery_hint() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-idle-hint".to_owned();
    session.program = crate::Program::Claude;
    session.reported = true;
    session.status = Status::Idle;
    let mut app = crate::resume_guard::tests::rusterm(vec![session.clone()]);
    app.msg_queue
        .enqueue(QueuedMsg {
            tab_id: "tab-idle-hint".to_owned(),
            ..sample_msg(1, "worker-a", "Ready next.", wall_now_ms())
        })
        .unwrap();
    let state = weave_reactive::signal(app);
    let labels = labels_of(state, session);
    let hint_count = labels
        .iter()
        .filter(|l| l.as_str() == DELIVERY_HINT)
        .count();
    assert_eq!(
        hint_count, 1,
        "delivery hint should appear once: {labels:?}"
    );
}

#[test]
fn inspector_messages_section_lists_waiting_and_overview_does_not() {
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-order".to_owned();
    session.program = crate::Program::Claude;
    session.reported = true;
    session.status = Status::Running;
    session.session_name = Some("console".to_owned());
    let long_body = "Long update body for expand and collapse testing. ".repeat(4);
    let mut app = crate::resume_guard::tests::rusterm(vec![session.clone()]);
    app.inspector_open = true;
    let now = wall_now_ms();
    app.msg_queue
        .enqueue(QueuedMsg {
            tab_id: "tab-order".to_owned(),
            ..sample_msg(10, "worker-alpha", "First item.", now - 60_000)
        })
        .unwrap();
    app.msg_queue
        .enqueue(QueuedMsg {
            tab_id: "tab-order".to_owned(),
            ..sample_msg(11, "worker-beta", &long_body, now - 10_000)
        })
        .unwrap();
    let state = weave_reactive::signal(app);
    let render_panel = |s: &Session| {
        let s = s.clone();
        let rt = surface_app::Runtime::new(weave_desktop::WeaveApp::new(
            || {},
            move |_| {
                let s = s.clone();
                move || {
                    state
                        .0
                        .with(|a| crate::inspector::panel(a, &s, state, &None))
                }
            },
        ))
        .expect("runtime");
        let labels: Vec<String> = rt
            .dom()
            .iter()
            .map(|(_, node)| node.name().to_owned())
            .filter(|n| !n.is_empty())
            .collect();
        let has_queue_section = rt.dom().by_id("inspector-queue-section").is_some();
        let has_msg_header = rt.dom().by_id("inspector-section-messages").is_some();
        (labels, has_queue_section, has_msg_header)
    };

    // With Overview open and Messages folded, waiting cards are NOT in Overview.
    let (folded_labels, has_queue_folded, has_msg_header) = render_panel(&session);
    assert!(has_msg_header, "Messages header must exist");
    assert!(
        !has_queue_folded,
        "waiting queue must move out of Overview into Messages"
    );
    assert!(
        folded_labels.iter().any(|l| l.contains("2 waiting")),
        "folded Messages header must say '2 waiting': {folded_labels:?}"
    );

    // Unfold Messages: waiting cards appear in FIFO order with Show more and no steer.
    state.1.update(|a| {
        a.inspector_sections
            .set_open(crate::process_page::InspectorSection::Messages, true);
    });
    let (panel_labels, has_queue_open, _) = render_panel(&session);
    assert!(has_queue_open, "waiting queue must render inside Messages");
    let joined = panel_labels.join(" ");
    let first_pos = joined.find("worker-alpha").expect("worker-alpha");
    let second_pos = joined.find("worker-beta").expect("worker-beta");
    assert!(first_pos < second_pos, "must preserve FIFO order: {joined}");
    assert!(joined.contains("First item."));
    assert!(joined.contains("Show more"));
    assert!(!joined.to_ascii_lowercase().contains("steer"));

    // Toggle expanded state and verify label flips to "Show less" + full body.
    state.1.update(|a| {
        a.expanded_queued_msgs.insert(11);
    });
    let expanded_labels = labels_of(state, session);
    assert!(expanded_labels.iter().any(|l| l == "Show less"));
    assert!(expanded_labels.iter().any(|l| l == &long_body));
}

#[test]
fn preview_text_clamps_to_three_lines_and_strips_control_and_direction_chars() {
    let four_lines = "one\ntwo\nthree\nfour";
    let (collapsed, is_long) = preview_text(four_lines, false);
    assert!(is_long, "4 short lines must be treated as long");
    assert_eq!(collapsed, "one\ntwo\nthree…");
    let (expanded, _) = preview_text(four_lines, true);
    assert_eq!(expanded, "one\ntwo\nthree\nfour");

    let dirty = "hi\x1b\x07\u{202e}\u{2066}\u{200f}there\r\nnext";
    let (cleaned, is_long_dirty) = preview_text(dirty, false);
    assert!(!is_long_dirty);
    assert_eq!(cleaned, "hithere\nnext");
}

#[test]
fn hold_label_reflects_whether_a_check_is_scheduled() {
    use crate::msg_queue::{BoxCheck, HoldReason, StepEvent, TabState};
    let mut session = crate::resume_guard::tests::tab(None, None);
    session.tab_id = "tab-hold-empty".to_owned();
    session.program = crate::Program::Claude;
    session.reported = true;
    session.status = Status::Idle;
    session.live = Some(10);
    let tab_state = TabState {
        exists: true,
        program: crate::Program::Claude,
        reported: true,
        status: Status::Idle,
        exited: false,
        live: Some(10),
        turn_over: false,
    };
    let now = Instant::now();
    for box_check in [BoxCheck::HasDraft, BoxCheck::Unreadable] {
        let mut app = crate::resume_guard::tests::rusterm(vec![session.clone()]);
        app.msg_queue
            .enqueue(QueuedMsg {
                tab_id: "tab-hold-empty".to_owned(),
                ..sample_msg(1, "worker-a", "unclear", wall_now_ms())
            })
            .unwrap();
        let _ = app
            .msg_queue
            .apply_event("tab-hold-empty", StepEvent::Tick, tab_state, now);
        let _ = app.msg_queue.apply_event(
            "tab-hold-empty",
            StepEvent::Saved {
                msg_id: 1,
                result: Ok(()),
            },
            tab_state,
            now,
        );
        let _ = app.msg_queue.apply_event(
            "tab-hold-empty",
            StepEvent::Delivered {
                msg_id: 1,
                delivered: false,
                retryable: false,
                unclear: true,
                reason: Some("result is not known".to_owned()),
                to_session_id: Some(10),
                reply_json: serde_json::json!({}),
            },
            tab_state,
            now,
        );
        let _ = app.msg_queue.apply_event(
            "tab-hold-empty",
            StepEvent::BoxChecked { result: box_check },
            tab_state,
            now,
        );
        let empty_reason = app
            .msg_queue
            .block_reason("tab-hold-empty")
            .expect("hold reason");
        assert!(
            !empty_reason.contains("30 s"),
            "empty Hold has no 30 s timer: {empty_reason}"
        );
        assert!(HoldReason::HasDraft.label(true).contains("30 s"));
    }
}
