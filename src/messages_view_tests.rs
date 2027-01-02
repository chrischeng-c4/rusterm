//! State tests for the Tab Inspector `Messages` section (#539 PR 2).
//!
//! Uses unique profile/tab ids in every test because `MSG_HUB` is shared
//! across the test process.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use super::*;
use crate::msg_queue::{ProgramKind, QueuedMsg};
use crate::{Program, Status, Workspace};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

fn unique(label: &str) -> String {
    let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("msgview-{label}-{}-{n}", std::process::id())
}

struct TestRecord<'a> {
    profile: &'a str,
    from_tab_id: Option<&'a str>,
    from_session_id: Option<SessionId>,
    from_label: &'a str,
    to_tab_id: &'a str,
    to_session_id: Option<SessionId>,
    to_name: Option<&'a str>,
    message: &'a str,
    status: &'a str,
    reason: Option<&'a str>,
    outcome_unknown: bool,
    sent_at_ms: u64,
}

fn push_record(r: TestRecord<'_>) -> u64 {
    crate::keep_message(crate::MsgRecord {
        profile_id: r.profile.to_owned(),
        id: 0,
        from_session_id: r.from_session_id,
        from_tab_id: r.from_tab_id.map(str::to_owned),
        from_label: r.from_label.to_owned(),
        tab_id: r.to_tab_id.to_owned(),
        to_session_id: r.to_session_id,
        to_name: r.to_name.map(str::to_owned),
        workspace: "ws".to_owned(),
        message: r.message.to_owned(),
        status: r.status.to_owned(),
        reason: r.reason.map(str::to_owned),
        outcome_unknown: r.outcome_unknown,
        sent_at_ms: r.sent_at_ms,
    })
}

fn make_key(
    profile_id: &str,
    tab_id: &str,
    session_id: Option<SessionId>,
    direction: MessageDirection,
    show_all: bool,
) -> WatchKey {
    WatchKey {
        profile_id: profile_id.to_owned(),
        tab_id: tab_id.to_owned(),
        session_id,
        direction,
        show_all,
    }
}

#[test]
fn status_display_covers_all_states_including_waiting_and_not_certain() {
    assert_eq!(
        status_display("delivered", None, false),
        ("Delivered".to_owned(), false)
    );
    assert_eq!(
        status_display("taken", None, false),
        ("Taken by the agent".to_owned(), false)
    );
    assert_eq!(
        status_display("withdrawn", None, false),
        ("Withdrawn by the sender".to_owned(), false)
    );
    assert_eq!(
        status_display("failed", Some("the tab was closed"), false),
        ("Not delivered: the tab was closed".to_owned(), true)
    );
    assert_eq!(
        status_display("failed", Some("connection lost"), true),
        ("Not certain: connection lost".to_owned(), false)
    );
    assert_eq!(
        status_display("failed", Some("result is not known"), false),
        ("Not delivered: result is not known".to_owned(), true),
        "must not guess uncertainty from reason text"
    );
    assert_eq!(
        status_display("queued", None, false),
        ("Waiting".to_owned(), false)
    );
    assert_eq!(
        status_display("queued", Some("Agent is working."), false),
        ("Waiting: Agent is working.".to_owned(), false)
    );
    assert_eq!(
        status_display("starting", None, false),
        ("Waiting".to_owned(), false)
    );
}

#[test]
fn received_and_sent_follow_tab_id_across_session_number_changes_and_restored_fallback() {
    let profile = unique("prof-tabid");
    let sender_tab = unique("sender");
    let receiver_tab = unique("receiver");
    let now = msg_queue_view::wall_now_ms();

    push_record(TestRecord {
        profile: &profile,
        from_tab_id: Some(&sender_tab),
        from_session_id: Some(10),
        from_label: "alpha",
        to_tab_id: &receiver_tab,
        to_session_id: Some(20),
        to_name: Some("beta"),
        message: "sent with tab_id",
        status: "delivered",
        reason: None,
        outcome_unknown: false,
        sent_at_ms: now - 10_000,
    });
    // Restored message without from_tab_id keeps from_session_id fallback.
    push_record(TestRecord {
        profile: &profile,
        from_tab_id: None,
        from_session_id: Some(99),
        from_label: "alpha-old",
        to_tab_id: &receiver_tab,
        to_session_id: Some(20),
        to_name: Some("beta"),
        message: "restored no from_tab_id",
        status: "delivered",
        reason: None,
        outcome_unknown: false,
        sent_at_ms: now - 5_000,
    });
    // Waiting message must be excluded from Received, kept in Sent.
    push_record(TestRecord {
        profile: &profile,
        from_tab_id: Some(&sender_tab),
        from_session_id: Some(10),
        from_label: "alpha",
        to_tab_id: &receiver_tab,
        to_session_id: Some(20),
        to_name: Some("beta"),
        message: "still queued",
        status: "queued",
        reason: Some("Agent is working."),
        outcome_unknown: false,
        sent_at_ms: now - 1_000,
    });

    // Sender reopened with a completely different session number (777).
    let sender_sent = read_history_snapshot(make_key(
        &profile,
        &sender_tab,
        Some(777),
        MessageDirection::Sent,
        true,
    ));
    assert_eq!(sender_sent.total_count, 2);
    assert_eq!(sender_sent.entries[0].preview, "still queued");
    assert_eq!(sender_sent.entries[0].status, "queued");
    assert_eq!(sender_sent.entries[1].preview, "sent with tab_id");

    // Restored record without from_tab_id matches only by current session_id (99).
    let restored_sent = read_history_snapshot(make_key(
        &profile,
        &unique("other"),
        Some(99),
        MessageDirection::Sent,
        true,
    ));
    assert_eq!(restored_sent.total_count, 1);
    assert_eq!(restored_sent.entries[0].preview, "restored no from_tab_id");

    // Receiver reopened with a completely different session number (888).
    let recv = read_history_snapshot(make_key(
        &profile,
        &receiver_tab,
        Some(888),
        MessageDirection::Received,
        true,
    ));
    assert_eq!(
        recv.total_count, 2,
        "queued message must be excluded from Received"
    );
    assert_eq!(recv.entries[0].preview, "restored no from_tab_id");
    assert_eq!(recv.entries[1].preview, "sent with tab_id");
}

#[test]
fn other_tab_name_uses_current_name_when_open_and_stored_name_when_closed() {
    let profile = unique("prof-names");
    let mut sender = Session::new("~/a", None, Program::Claude, Status::Running);
    sender.tab_id = unique("sender-open");
    sender.session_name = Some("renamed-sender".to_owned());
    let mut receiver = Session::new("~/b", None, Program::Claude, Status::Running);
    receiver.tab_id = unique("receiver-open");
    receiver.session_name = Some("renamed-receiver".to_owned());

    let app = Rusterm::new(vec![Workspace::new(
        "w",
        vec![sender.clone(), receiver.clone()],
    )]);

    let recv_open = HistoryEntryView {
        id: 1,
        other_tab_id: Some(sender.tab_id.clone()),
        stored_other_name: "old-sender".to_owned(),
        sent_at_ms: 1000,
        preview: "hi".to_owned(),
        truncated: false,
        status: "delivered".to_owned(),
        reason: None,
        outcome_unknown: false,
    };
    assert_eq!(
        other_tab_label(&app, &recv_open, MessageDirection::Received),
        "renamed-sender"
    );

    let recv_closed = HistoryEntryView {
        other_tab_id: Some(unique("closed-tab")),
        ..recv_open.clone()
    };
    assert_eq!(
        other_tab_label(&app, &recv_closed, MessageDirection::Received),
        "old-sender"
    );

    let sent_open = HistoryEntryView {
        other_tab_id: Some(receiver.tab_id.clone()),
        stored_other_name: "old-receiver".to_owned(),
        ..recv_open.clone()
    };
    assert_eq!(
        other_tab_label(&app, &sent_open, MessageDirection::Sent),
        "To renamed-receiver"
    );

    let sent_closed = HistoryEntryView {
        other_tab_id: Some(unique("closed-recv")),
        ..sent_open
    };
    assert_eq!(
        other_tab_label(&app, &sent_closed, MessageDirection::Sent),
        "To old-receiver"
    );

    // Prevent unused warning on profile helper.
    assert!(!profile.is_empty());
}

#[test]
fn preview_limits_5_6_and_500_entries_work_with_show_all() {
    let profile = unique("prof-counts");
    let recv_tab = unique("recv-counts");
    let now = msg_queue_view::wall_now_ms();

    for i in 1..=5 {
        push_record(TestRecord {
            profile: &profile,
            from_tab_id: Some("s"),
            from_session_id: Some(1),
            from_label: "alpha",
            to_tab_id: &recv_tab,
            to_session_id: Some(2),
            to_name: Some("beta"),
            message: &format!("five-{i}"),
            status: "delivered",
            reason: None,
            outcome_unknown: false,
            sent_at_ms: now - i * 1000,
        });
    }
    let snap5 = read_history_snapshot(make_key(
        &profile,
        &recv_tab,
        Some(2),
        MessageDirection::Received,
        false,
    ));
    assert_eq!(snap5.total_count, 5);
    assert_eq!(snap5.entries.len(), 5);

    push_record(TestRecord {
        profile: &profile,
        from_tab_id: Some("s"),
        from_session_id: Some(1),
        from_label: "alpha",
        to_tab_id: &recv_tab,
        to_session_id: Some(2),
        to_name: Some("beta"),
        message: "six-6",
        status: "delivered",
        reason: None,
        outcome_unknown: false,
        sent_at_ms: now,
    });
    let snap6 = read_history_snapshot(make_key(
        &profile,
        &recv_tab,
        Some(2),
        MessageDirection::Received,
        false,
    ));
    assert_eq!(snap6.total_count, 6);
    assert_eq!(snap6.entries.len(), 5);
    assert_eq!(snap6.entries[0].preview, "six-6");

    let snap6_all = read_history_snapshot(make_key(
        &profile,
        &recv_tab,
        Some(2),
        MessageDirection::Received,
        true,
    ));
    assert_eq!(snap6_all.total_count, 6);
    assert_eq!(snap6_all.entries.len(), 6);

    // 500 entries use an isolated MessageHub so sibling tests sharing the
    // process-wide MSG_HUB never have their records evicted.
    let profile500 = unique("prof-500");
    let recv500 = unique("recv-500");
    let mut local_hub = crate::MessageHub::default();
    for i in 1..=500 {
        local_hub.history.push_back(crate::MsgRecord {
            profile_id: profile500.clone(),
            id: i,
            from_session_id: Some(1),
            from_tab_id: Some("s".to_owned()),
            from_label: "alpha".to_owned(),
            tab_id: recv500.clone(),
            to_session_id: Some(2),
            to_name: Some("beta".to_owned()),
            workspace: "ws".to_owned(),
            message: format!("m-{i}"),
            status: "delivered".to_owned(),
            reason: None,
            outcome_unknown: false,
            sent_at_ms: now - i,
        });
    }
    let snap500_cap = read_history_snapshot_from(
        &local_hub,
        make_key(
            &profile500,
            &recv500,
            Some(2),
            MessageDirection::Received,
            false,
        ),
    );
    assert_eq!(snap500_cap.total_count, 500);
    assert_eq!(snap500_cap.entries.len(), 5);

    let snap500_all = read_history_snapshot_from(
        &local_hub,
        make_key(
            &profile500,
            &recv500,
            Some(2),
            MessageDirection::Received,
            true,
        ),
    );
    assert_eq!(snap500_all.total_count, 500);
    assert_eq!(snap500_all.entries.len(), 500);
}

#[test]
fn sanitize_prefix_and_two_lines_handle_control_chars_64kb_and_wide_cjk() {
    let dirty = "hi\x1b\x07\u{202e}\u{2066}\u{200f}there\r\nsecond\nthird";
    let (clean, cut) = sanitize_prefix(dirty, HISTORY_COPY_CHARS, false);
    assert_eq!(clean, "hithere\nsecond");
    assert!(cut, "3rd line must mark truncated");

    let big = "a".repeat(64 * 1024);
    let (big_clean, big_cut) = sanitize_prefix(&big, HISTORY_COPY_CHARS, false);
    assert_eq!(big_clean.chars().count(), HISTORY_COPY_CHARS);
    assert!(big_cut);

    let wide = "測試中文寬字元顯示長度".repeat(8);
    let (wide_clean, wide_cut) = sanitize_prefix(&wide, HISTORY_COPY_CHARS, false);
    let lines = two_lines(&wide_clean, wide_cut, BODY_TEXT_WIDTH, BODY_TEXT_SIZE);
    assert!(lines.len() <= 2, "must clamp to at most 2 lines: {lines:?}");
    assert!(
        lines.last().unwrap().ends_with('…'),
        "truncated wide text must end with ellipsis: {lines:?}"
    );
    for line in &lines {
        assert!(
            crate::inspector::width_of(line, BODY_TEXT_SIZE) <= BODY_TEXT_WIDTH + 0.5,
            "line exceeded width: {line}"
        );
    }
}

#[test]
fn history_is_never_read_while_folded_closed_or_hidden() {
    let mut s = Session::new("~/a", None, Program::Claude, Status::Running);
    s.tab_id = unique("tab-read-count");
    let mut app = Rusterm::new(vec![Workspace::new("w", vec![s])]);
    app.window = (1280., 800.);

    // Inspector closed, Messages folded.
    app.inspector_open = false;
    app.sync_messages_history(true);
    assert_eq!(app.messages_panel.read_count(), 0);

    // Inspector open, Messages still folded.
    app.inspector_open = true;
    app.sync_messages_history(true);
    assert_eq!(app.messages_panel.read_count(), 0);

    // Narrow window hides docked Inspector.
    app.inspector_sections
        .set_open(InspectorSection::Messages, true);
    app.window = (800., 800.);
    app.sync_messages_history(true);
    assert_eq!(app.messages_panel.read_count(), 0);

    // Wide window with Messages unfolded reads once, then skips duplicate non-forced sync.
    app.window = (1280., 800.);
    app.sync_messages_history(false);
    assert_eq!(app.messages_panel.read_count(), 1);
    app.sync_messages_history(false);
    assert_eq!(app.messages_panel.read_count(), 1);
    app.sync_messages_history(true);
    assert_eq!(app.messages_panel.read_count(), 2);
}

#[test]
fn earliest_messages_tick_includes_shown_history_and_skips_zero_timestamp() {
    let mut s = Session::new("~/a", None, Program::Claude, Status::Idle);
    s.tab_id = unique("tab-tick-hist");
    let mut app = Rusterm::new(vec![Workspace::new("w", vec![s.clone()])]);
    app.window = (1280., 800.);
    app.inspector_open = true;
    app.inspector_sections
        .set_open(InspectorSection::Messages, true);

    let now_wall = msg_queue_view::wall_now_ms();
    let now_mono = Instant::now();

    assert_eq!(app.earliest_messages_tick(&s, now_wall, now_mono), None);

    let key = app.messages_watch_key().expect("watch key");
    app.messages_panel.snapshot = Some(HistorySnapshot {
        key,
        entries: vec![
            HistoryEntryView {
                id: 1,
                other_tab_id: None,
                stored_other_name: "a".to_owned(),
                sent_at_ms: 0,
                preview: "unknown time".to_owned(),
                truncated: false,
                status: "delivered".to_owned(),
                reason: None,
                outcome_unknown: false,
            },
            HistoryEntryView {
                id: 2,
                other_tab_id: None,
                stored_other_name: "b".to_owned(),
                sent_at_ms: now_wall - 10_000,
                preview: "recent".to_owned(),
                truncated: false,
                status: "delivered".to_owned(),
                reason: None,
                outcome_unknown: false,
            },
            HistoryEntryView {
                id: 3,
                other_tab_id: None,
                stored_other_name: "c".to_owned(),
                sent_at_ms: now_wall - 7_200_000,
                preview: "old".to_owned(),
                truncated: false,
                status: "delivered".to_owned(),
                reason: None,
                outcome_unknown: false,
            },
        ],
        total_count: 3,
        has_any_in_other_direction: false,
    });
    let tick = app
        .earliest_messages_tick(&s, now_wall, now_mono)
        .expect("history tick");
    let wait = tick.saturating_duration_since(now_mono);
    assert!(
        wait <= Duration::from_secs(60),
        "recent entry (10s old) must schedule tick within 60s, got {wait:?}"
    );

    // Waiting message newer than history entry pulls tick earlier still.
    app.msg_queue
        .enqueue(QueuedMsg {
            id: 99,
            profile_id: app.profile.id.clone(),
            tab_id: s.tab_id.clone(),
            workspace: "w".to_owned(),
            from_session_id: Some(2),
            from_label: "alpha".to_owned(),
            raw_message: "wait".to_owned(),
            formatted: "wait".to_owned(),
            expected_program: ProgramKind::Claude,
            expected_live: Some(1),
            queued_at_ms: now_wall - 55_000,
            direct_reply: None,
        })
        .unwrap();
    let tick_with_wait = app
        .earliest_messages_tick(&s, now_wall, now_mono)
        .expect("wait tick");
    assert!(
        tick_with_wait < tick,
        "55s-old waiting message ticks sooner than 10s-old history entry"
    );
}

#[test]
fn history_orders_by_sent_at_ms_then_id_before_limiting() {
    let profile = unique("prof-order");
    let recv = unique("recv-order");
    let mut hub = crate::MessageHub::default();
    let push = |hub: &mut crate::MessageHub, id: u64, sent_at_ms: u64, body: &str| {
        hub.history.push_back(crate::MsgRecord {
            profile_id: profile.clone(),
            id,
            from_session_id: Some(1),
            from_tab_id: Some("s".to_owned()),
            from_label: "alpha".to_owned(),
            tab_id: recv.clone(),
            to_session_id: Some(2),
            to_name: Some("beta".to_owned()),
            workspace: "ws".to_owned(),
            message: body.to_owned(),
            status: "delivered".to_owned(),
            reason: None,
            outcome_unknown: false,
            sent_at_ms,
        });
    };

    // Five newer messages recorded first (including two with equal sent_at_ms).
    push(&mut hub, 1, 2_000, "t-2000");
    push(&mut hub, 2, 2_100, "t-2100");
    push(&mut hub, 3, 2_200, "t-2200");
    push(&mut hub, 10, 3_000, "tie-10");
    push(&mut hub, 11, 3_000, "tie-11");
    // Slow earlier message appended last must NOT push out any newer message.
    push(&mut hub, 99, 1_000, "slow-old");

    let snap = read_history_snapshot_from(
        &hub,
        make_key(&profile, &recv, Some(2), MessageDirection::Received, false),
    );
    assert_eq!(snap.total_count, 6);
    let ids: Vec<u64> = snap.entries.iter().map(|e| e.id).collect();
    assert_eq!(ids, vec![11, 10, 3, 2, 1]);
}

#[test]
fn hidden_panel_clears_snapshot_and_resets_show_all_on_tab_change() {
    let profile = unique("prof-reopen");
    let mut s1 = Session::new("~/a", None, Program::Claude, Status::Running);
    s1.tab_id = unique("tab-a");
    let mut s2 = Session::new("~/b", None, Program::Claude, Status::Running);
    s2.tab_id = unique("tab-b");
    let mut app = Rusterm::new(vec![Workspace::new("w", vec![s1.clone(), s2])]);
    app.profile.id = profile.clone();
    app.window = (1280., 800.);
    app.inspector_open = true;
    app.inspector_sections
        .set_open(InspectorSection::Messages, true);

    app.sync_messages_history(false);
    assert!(app.messages_panel.snapshot.is_some());
    assert_eq!(app.messages_panel.read_count(), 1);
    app.messages_panel.activate_show_all(&s1.tab_id);
    assert!(app.messages_panel.is_show_all(&s1.tab_id));

    // Fold Messages: snapshot cleared (no extra history read).
    app.inspector_sections
        .set_open(InspectorSection::Messages, false);
    app.sync_messages_history(false);
    assert!(app.messages_panel.snapshot.is_none());
    assert_eq!(app.messages_panel.read_count(), 1);

    // Reopen on same tab: reads fresh once immediately.
    app.inspector_sections
        .set_open(InspectorSection::Messages, true);
    app.sync_messages_history(false);
    assert!(app.messages_panel.snapshot.is_some());
    assert_eq!(app.messages_panel.read_count(), 2);

    // Fold Messages, switch to tab 2, switch back to tab 1, reopen:
    // Show all must have been cleared.
    app.inspector_sections
        .set_open(InspectorSection::Messages, false);
    app.sync_messages_history(false);
    app.workspaces[0].selected = 1;
    app.sync_messages_history(false);
    app.workspaces[0].selected = 0;
    app.inspector_sections
        .set_open(InspectorSection::Messages, true);
    app.sync_messages_history(false);
    assert!(!app.messages_panel.is_show_all(&s1.tab_id));
}

#[test]
fn raw_prefix_bounds_control_char_flood_and_sanitizes_after() {
    let profile = unique("prof-ctrl");
    let recv = unique("recv-ctrl");
    let mut hub = crate::MessageHub::default();

    let mut flood = "\x07".repeat(64 * 1024);
    flood.push_str("after-secret");
    hub.history.push_back(crate::MsgRecord {
        profile_id: profile.clone(),
        id: 1,
        from_session_id: Some(1),
        from_tab_id: Some("s".to_owned()),
        from_label: "alpha".to_owned(),
        tab_id: recv.clone(),
        to_session_id: Some(2),
        to_name: Some("beta".to_owned()),
        workspace: "ws".to_owned(),
        message: flood,
        status: "delivered".to_owned(),
        reason: None,
        outcome_unknown: false,
        sent_at_ms: 5_000,
    });
    hub.history.push_back(crate::MsgRecord {
        profile_id: profile.clone(),
        id: 2,
        from_session_id: Some(1),
        from_tab_id: Some("s".to_owned()),
        from_label: "alpha".to_owned(),
        tab_id: recv.clone(),
        to_session_id: Some(2),
        to_name: Some("beta".to_owned()),
        workspace: "ws".to_owned(),
        message: "\x07\x1b\u{202e}".to_owned(),
        status: "delivered".to_owned(),
        reason: None,
        outcome_unknown: false,
        sent_at_ms: 6_000,
    });

    let snap = read_history_snapshot_from(
        &hub,
        make_key(&profile, &recv, Some(2), MessageDirection::Received, true),
    );
    // id=1 had 64 KiB of control chars followed by visible text past the raw cap.
    // Because we bound the raw prefix under the lock, "after-secret" is NOT read
    // or displayed; the entry keeps empty preview with truncated=true -> ["…"].
    let entry_flood = snap.entries.iter().find(|e| e.id == 1).unwrap();
    assert_eq!(entry_flood.preview, "");
    assert!(entry_flood.truncated);
    assert_eq!(
        two_lines(
            &entry_flood.preview,
            entry_flood.truncated,
            BODY_TEXT_WIDTH,
            BODY_TEXT_SIZE
        ),
        vec!["…".to_owned()]
    );

    // id=2 was short and control-only (not truncated): empty preview, no lines.
    let entry_short = snap.entries.iter().find(|e| e.id == 2).unwrap();
    assert_eq!(entry_short.preview, "");
    assert!(!entry_short.truncated);
    assert!(two_lines(
        &entry_short.preview,
        entry_short.truncated,
        BODY_TEXT_WIDTH,
        BODY_TEXT_SIZE
    )
    .is_empty());
}

#[test]
fn status_lines_wrap_and_ellipsize_without_overflowing_width() {
    let medium = "Not certain: handed over before restart; result is not known";
    let lines = status_lines(medium, BODY_TEXT_WIDTH);
    assert!(
        lines.len() >= 2,
        "expected wrapping for long reason: {lines:?}"
    );
    for line in &lines {
        assert!(
            crate::inspector::width_of(line, STATUS_TEXT_SIZE) <= BODY_TEXT_WIDTH + 0.5,
            "status line overflowed width: {line}"
        );
    }
    assert_eq!(lines.join(" "), medium);

    let huge = format!("Not certain: {}", "very long reason detail ".repeat(8));
    let huge_lines = status_lines(&huge, BODY_TEXT_WIDTH);
    assert!(
        huge_lines.len() <= 2,
        "must cap status lines: {huge_lines:?}"
    );
    assert!(
        huge_lines.last().unwrap().ends_with('…'),
        "truncated status must end with ellipsis: {huge_lines:?}"
    );
    for line in &huge_lines {
        assert!(
            crate::inspector::width_of(line, STATUS_TEXT_SIZE) <= BODY_TEXT_WIDTH + 0.5,
            "status line overflowed width: {line}"
        );
    }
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
fn capture_window_state(out_dir: &std::path::Path, name: &str, size: (f32, f32), mut app: Rusterm) {
    app.window = size;
    app.inspector_open = true;
    app.inspector_overlay_open = !crate::inspector::fits(size.0, app.font_size);

    let state = weave_reactive::signal(app);
    let weaved = weave_desktop::WeaveApp::new(
        || {},
        move |_| move || state.0.with(|a| crate::view::window(a, state, &None)),
    );
    let mut runtime = surface_app::Runtime::new(weaved).expect("runtime");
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
        gpu.text.add_shared_font(std::sync::Arc::new(font));
    }
    for path in crate::system_fallback_font_paths() {
        let _ = gpu.text.add_font_file(path);
    }
    let mut list = None;
    for _ in 0..6 {
        list = Some(
            runtime
                .render_extended(size.0, size.1, &mut gpu.text)
                .expect("frame"),
        );
        if !runtime.needs_frame() {
            break;
        }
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
#[ignore = "draws on a GPU and writes pictures to RUSTERM_TEST_PICTURES"]
fn messages_539_in_pictures() {
    let out_dir = std::env::var_os("RUSTERM_TEST_PICTURES")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("rusterm-539-messages-pictures"));
    std::fs::create_dir_all(&out_dir).unwrap();

    let now = msg_queue_view::wall_now_ms();
    let make_agent = |idle: bool| {
        let mut s = Session::new(
            "~/checkout",
            Some("main"),
            Program::Claude,
            if idle { Status::Done } else { Status::Running },
        );
        s.tab_id = "tab-pic-login".to_owned();
        s.reported = true;
        s.status_since = Some(Instant::now() - Duration::from_secs(240));
        s.session_name = Some("checkout:login".to_owned());
        s.task_title = Some("Refactor the checkout form".to_owned());
        s.branch = Some("main".to_owned());
        s
    };
    let make_shell = || {
        let mut s = Session::new("~/checkout", Some("main"), Program::Shell, Status::Idle);
        s.tab_id = "tab-pic-shell".to_owned();
        s.branch = Some("main".to_owned());
        s
    };
    let sample_waiting = |app: &mut Rusterm, both: bool| {
        if both {
            app.msg_queue
                .enqueue(QueuedMsg {
                    id: 1,
                    profile_id: app.profile.id.clone(),
                    tab_id: "tab-pic-login".to_owned(),
                    workspace: "checkout".to_owned(),
                    from_session_id: Some(2),
                    from_label: "checkout:console".to_owned(),
                    raw_message: "The first tests of the checkout form are ready. Please check: 1. Is the error text clear when the network is down? 2. Can the migration run twice without a second copy of the records? 3. Write what you did not test.".to_owned(),
                    formatted: String::new(),
                    expected_program: ProgramKind::Claude,
                    expected_live: Some(1),
                    queued_at_ms: now - (3 * 3600 + 12 * 60) * 1000,
                    direct_reply: None,
                })
                .unwrap();
        }
        app.msg_queue
            .enqueue(QueuedMsg {
                id: 2,
                profile_id: app.profile.id.clone(),
                tab_id: "tab-pic-login".to_owned(),
                workspace: "checkout".to_owned(),
                from_session_id: Some(3),
                from_label: "checkout:tests".to_owned(),
                raw_message: "214 tests pass on my branch.".to_owned(),
                formatted: String::new(),
                expected_program: ProgramKind::Claude,
                expected_live: Some(1),
                queued_at_ms: now - 18 * 60_000,
                direct_reply: None,
            })
            .unwrap();
    };
    let sample_received = |app: &mut Rusterm| {
        app.messages_panel.direction = MessageDirection::Received;
        app.messages_panel.snapshot = Some(HistorySnapshot {
            key: make_key(
                &app.profile.id,
                "tab-pic-login",
                None,
                MessageDirection::Received,
                false,
            ),
            entries: vec![
                HistoryEntryView {
                    id: 10,
                    other_tab_id: None,
                    stored_other_name: "checkout:console".to_owned(),
                    sent_at_ms: now - 42 * 60_000,
                    preview: "Start with the form, then the migration.".to_owned(),
                    truncated: false,
                    status: "delivered".to_owned(),
                    reason: None,
                    outcome_unknown: false,
                },
                HistoryEntryView {
                    id: 11,
                    other_tab_id: None,
                    stored_other_name: "checkout:tests".to_owned(),
                    sent_at_ms: now - 3_600_000,
                    preview: "Which branch do you use?".to_owned(),
                    truncated: false,
                    status: "taken".to_owned(),
                    reason: None,
                    outcome_unknown: false,
                },
                HistoryEntryView {
                    id: 12,
                    other_tab_id: None,
                    stored_other_name: "docs:console".to_owned(),
                    sent_at_ms: now - 2 * 3_600_000,
                    preview: "Please add the new field to the guide.".to_owned(),
                    truncated: false,
                    status: "withdrawn".to_owned(),
                    reason: None,
                    outcome_unknown: false,
                },
            ],
            total_count: 3,
            has_any_in_other_direction: true,
        });
    };
    let sample_sent = |app: &mut Rusterm, entries: Vec<HistoryEntryView>| {
        app.messages_panel.direction = MessageDirection::Sent;
        let total = entries.len();
        app.messages_panel.snapshot = Some(HistorySnapshot {
            key: make_key(
                &app.profile.id,
                "tab-pic-login",
                None,
                MessageDirection::Sent,
                false,
            ),
            entries,
            total_count: total,
            has_any_in_other_direction: true,
        });
    };

    for (prefix, size) in [("wide", (1280., 800.)), ("narrow", (760., 720.))] {
        // 1. messages
        let mut app = Rusterm::new(vec![Workspace::new("checkout", vec![make_agent(false)])]);
        app.inspector_sections
            .set_open(InspectorSection::Overview, false);
        app.inspector_sections
            .set_open(InspectorSection::Messages, true);
        sample_waiting(&mut app, true);
        sample_received(&mut app);
        capture_window_state(&out_dir, &format!("539-{prefix}-messages"), size, app);

        // 2. sent
        let mut app = Rusterm::new(vec![Workspace::new("checkout", vec![make_agent(false)])]);
        app.inspector_sections
            .set_open(InspectorSection::Overview, false);
        app.inspector_sections
            .set_open(InspectorSection::Messages, true);
        sample_sent(
            &mut app,
            vec![
                HistoryEntryView {
                    id: 20,
                    other_tab_id: None,
                    stored_other_name: "checkout:console".to_owned(),
                    sent_at_ms: now - 35 * 60_000,
                    preview: "The form is split into three parts.".to_owned(),
                    truncated: false,
                    status: "delivered".to_owned(),
                    reason: None,
                    outcome_unknown: false,
                },
                HistoryEntryView {
                    id: 21,
                    other_tab_id: None,
                    stored_other_name: "checkout:old".to_owned(),
                    sent_at_ms: now - 3_600_000,
                    preview: "Do you still need the old API?".to_owned(),
                    truncated: false,
                    status: "failed".to_owned(),
                    reason: Some("the tab was closed".to_owned()),
                    outcome_unknown: false,
                },
            ],
        );
        capture_window_state(&out_dir, &format!("539-{prefix}-sent"), size, app);

        // 3. empty
        let mut app = Rusterm::new(vec![Workspace::new("checkout", vec![make_agent(false)])]);
        app.inspector_sections
            .set_open(InspectorSection::Overview, false);
        app.inspector_sections
            .set_open(InspectorSection::Messages, true);
        capture_window_state(&out_dir, &format!("539-{prefix}-empty"), size, app);

        // 4. long (Messages first, 5 shown + Show all (63))
        let mut app = Rusterm::new(vec![Workspace::new("checkout", vec![make_agent(true)])]);
        app.inspector_sections = crate::process_page::InspectorSections::from_saved(&[
            crate::store::SavedInspectorSection {
                id: "messages".to_owned(),
                open: true,
            },
            crate::store::SavedInspectorSection {
                id: "overview".to_owned(),
                open: false,
            },
            crate::store::SavedInspectorSection {
                id: "processes".to_owned(),
                open: false,
            },
            crate::store::SavedInspectorSection {
                id: "questions".to_owned(),
                open: false,
            },
        ]);
        app.messages_panel.direction = MessageDirection::Received;
        let long_entries: Vec<HistoryEntryView> = (0..5)
            .map(|i| HistoryEntryView {
                id: 100 + i,
                other_tab_id: None,
                stored_other_name: ["checkout:tests", "checkout:notes", "checkout:api"]
                    [i as usize % 3]
                    .to_owned(),
                sent_at_ms: now - (i * 7 + 5) * 60_000,
                preview: [
                    "214 tests pass on my branch.",
                    "The guide is ready to read.",
                    "The API returns the new field.",
                ][i as usize % 3]
                    .to_owned(),
                truncated: false,
                status: "delivered".to_owned(),
                reason: None,
                outcome_unknown: false,
            })
            .collect();
        app.messages_panel.snapshot = Some(HistorySnapshot {
            key: make_key(
                &app.profile.id,
                "tab-pic-login",
                None,
                MessageDirection::Received,
                false,
            ),
            entries: long_entries,
            total_count: 63,
            has_any_in_other_direction: false,
        });
        capture_window_state(&out_dir, &format!("539-{prefix}-long"), size, app);

        // 5. open (Overview + Messages)
        let mut app = Rusterm::new(vec![Workspace::new("checkout", vec![make_agent(false)])]);
        app.inspector_sections
            .set_open(InspectorSection::Overview, true);
        app.inspector_sections
            .set_open(InspectorSection::Messages, true);
        sample_waiting(&mut app, false);
        sample_received(&mut app);
        capture_window_state(&out_dir, &format!("539-{prefix}-open"), size, app);

        // 6. folded
        let mut app = Rusterm::new(vec![Workspace::new("checkout", vec![make_agent(false)])]);
        app.inspector_sections
            .set_open(InspectorSection::Overview, false);
        sample_waiting(&mut app, true);
        capture_window_state(&out_dir, &format!("539-{prefix}-folded"), size, app);

        // 7. shell
        let mut app = Rusterm::new(vec![Workspace::new("checkout", vec![make_shell()])]);
        app.inspector_sections
            .set_open(InspectorSection::Overview, true);
        app.inspector_sections
            .set_open(InspectorSection::Messages, true);
        capture_window_state(&out_dir, &format!("539-{prefix}-shell"), size, app);
    }

    // 8. Waiting and long Not certain reasons in Sent (wide and narrow)
    for (prefix, size) in [("wide", (1280., 800.)), ("narrow", (760., 720.))] {
        let mut app = Rusterm::new(vec![Workspace::new("checkout", vec![make_agent(false)])]);
        app.inspector_sections
            .set_open(InspectorSection::Overview, false);
        app.inspector_sections
            .set_open(InspectorSection::Messages, true);
        sample_sent(
            &mut app,
            vec![
                HistoryEntryView {
                    id: 30,
                    other_tab_id: None,
                    stored_other_name: "checkout:tests".to_owned(),
                    sent_at_ms: now - 2 * 60_000,
                    preview: "Please re-run the migration check.".to_owned(),
                    truncated: false,
                    status: "queued".to_owned(),
                    reason: Some("Agent is working.".to_owned()),
                    outcome_unknown: false,
                },
                HistoryEntryView {
                    id: 31,
                    other_tab_id: None,
                    stored_other_name: "checkout:api".to_owned(),
                    sent_at_ms: now - 15 * 60_000,
                    preview: "Check if the endpoint responds.".to_owned(),
                    truncated: false,
                    status: "failed".to_owned(),
                    reason: Some(
                        "handed over before restart; result is not known after the tab closed during handover"
                            .to_owned(),
                    ),
                    outcome_unknown: true,
                },
                HistoryEntryView {
                    id: 32,
                    other_tab_id: None,
                    stored_other_name: "checkout:old".to_owned(),
                    sent_at_ms: now - 3_600_000,
                    preview: "Do you still need the old API?".to_owned(),
                    truncated: false,
                    status: "failed".to_owned(),
                    reason: Some("the tab was closed while the draft check waited".to_owned()),
                    outcome_unknown: false,
                },
            ],
        );
        capture_window_state(
            &out_dir,
            &format!("539-{prefix}-sent-waiting-uncertain"),
            size,
            app,
        );
    }
}
