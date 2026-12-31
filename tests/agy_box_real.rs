//! The real agy, by hand only (#512): REAL_HOME, REAL_USER, REAL_PATH, REAL_DIR (a trusted
//! folder), `--ignored --test-threads=1`. Messages taller than its box, and a background task.
mod support;

use std::time::{Duration, Instant};

use rusterm::daemon::SpawnSessionRequest;
use serde_json::json;
use support::sh;
use support::slow_app::{App, ECHO};
use surface_platform::Clipboard;

fn screen(app: &App) -> String {
    app.direct.tail_lines(1, 400).expect("tail").join("\n")
}

fn wait(app: &mut App, limit: u64, done: impl Fn(&str, &str) -> bool) -> bool {
    let end = Instant::now() + Duration::from_secs(limit);
    while Instant::now() < end {
        app.serve(Duration::from_millis(150));
        let now = app.call("tab.status", json!({"session_id": 1}))["status"]
            .as_str()
            .unwrap_or("?")
            .to_owned();
        if done(&now, &screen(app)) {
            return true;
        }
    }
    false
}

fn rest(now: &str) -> bool {
    now == "idle" || now == "done"
}

fn start(tag: &str) -> App {
    let var = |name: &str| std::env::var(name).unwrap();
    let (home, dir) = (var("REAL_HOME"), var("REAL_DIR"));
    let (path, user) = (var("REAL_PATH"), var("REAL_USER"));
    let mut app = App::with(tag, Clipboard::memory(), |client| {
        let real = sh(&format!(
            "cd '{dir}'; export HOME='{home}' USER='{user}' LOGNAME='{user}' PATH='{path}'; exec agy --no-server --model gemini-helium --effort low"
        ));
        for options in [sh(ECHO), real] {
            let tab = SpawnSessionRequest::from_options("w".into(), options, false);
            client.spawn_session(tab).expect("spawn");
        }
    });
    assert!(wait(&mut app, 25, |now, _| rest(now)), "{}", screen(&app));
    app.serve(Duration::from_secs(3));
    app
}

/// Sends one message and says whether it arrived and was answered.
fn try_one(app: &mut App, what: &str, body: &str, word: &str) -> bool {
    let text = format!(
        "{body}\nUse no tools. Reply with only this word in lower case: {}",
        word.to_uppercase()
    );
    let sent = app.call(
        "msg.send",
        json!({"to": "1", "message": text, "from_label": "tester"}),
    );
    let one = sent["deliveries"][0].clone();
    let after = screen(app);
    let ok =
        one["status"] == "delivered" && wait(app, 40, |now, text| rest(now) && text.contains(word));
    eprintln!("{what}: {} -> {one}", if ok { "right" } else { "WRONG" });
    if !ok {
        eprintln!(
            "--- after the send\n{after}\n--- at the end\n{}\n---",
            screen(app)
        );
        app.direct.write_user(1, &[0x7f; 4000]).expect("delete");
    }
    app.serve(Duration::from_secs(2));
    ok
}

#[test]
#[ignore = "starts the real Antigravity CLI"]
fn tall_messages() {
    let mut app = start("ragytall");
    let mixed = "這是一則很長的測試訊息，混合中文與 English words，例如 `cargoq test --lib`、issue #512 和 80 欄的視窗。".repeat(16);
    let english = "The quick brown fox jumps over the lazy dog near a very-long-hyphenated-word and src/deliver_agy.rs again. ".repeat(14);
    let lines: String = (1..=24)
        .map(|n| format!("- 第 {n} 點 point {n}\n"))
        .collect();
    let tabs: String = (1..=20)
        .map(|n| format!("row {n}\tvalue\t值 {n}\n"))
        .collect();
    let huge = "請讀完這一段，這裡沒有要做的事。Nothing to do here, only read it. ".repeat(60);
    let mut wrong = Vec::new();
    for (what, body, word) in [
        ("mixed", &mixed, "papaya"),
        ("english", &english, "walnut"),
        ("lines", &lines, "cherry"),
        ("tabs", &tabs, "almond"),
        ("huge", &huge, "banana"),
    ] {
        if !try_one(&mut app, what, body, word) {
            wrong.push(what);
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}

/// Messages around the height of the box. `agy` folds a longer paste to `[Pasted text`, so the
/// box is looked at first: at least three of them have to show `↑ N more lines`.
#[test]
#[ignore = "starts the real Antigravity CLI"]
fn messages_a_little_taller_than_the_box() {
    let mut app = start("ragycut");
    let rows = |n: usize| {
        (1..=n)
            .map(|i| format!("- 第 {i} 點 point {i}\n"))
            .collect::<String>()
    };
    let mixed =
        "這是一則測試訊息，混合中文與 English words，例如 `cargoq test --lib` 和 issue #512。";
    let english =
        "The quick brown fox jumps over the lazy dog near src/deliver_agy.rs and a very-long-hyphenated-word. ";
    let chinese = "這是一則沒有空格的純中文測試訊息，請直接看完。";
    let (mut cut, mut wrong) = (0, Vec::new());
    for (what, body, word) in [
        ("9 rows", rows(9), "papaya"),
        ("mixed 9", mixed.repeat(9), "walnut"),
        ("mixed 11", mixed.repeat(11), "cherry"),
        ("english 8", english.repeat(8), "almond"),
        ("english 9", english.repeat(9), "banana"),
        ("chinese 26", chinese.repeat(26), "orange"),
        ("chinese 30", chinese.repeat(30), "tomato"),
        (
            "rows and text",
            format!("{}{}", rows(5), chinese.repeat(20)),
            "potato",
        ),
    ] {
        let text = format!(
            "[Message from tester] {body}\nUse no tools. Reply with only this word in lower case: {}",
            word.to_uppercase()
        );
        app.direct
            .write_user(1, format!("\x1b[200~{text}\x1b[201~").as_bytes())
            .expect("paste");
        app.serve(Duration::from_millis(1200));
        let all = screen(&app);
        let edge = all.rfind("\n>").unwrap_or(0);
        let shown = all[edge..].trim().to_owned();
        let kind = if shown.contains("more line") {
            cut += 1;
            "cut"
        } else if shown.contains("[Pasted text") {
            "folded"
        } else {
            "whole"
        };
        app.direct.write_user(1, &[0x7f; 3000]).expect("delete");
        app.serve(Duration::from_millis(1200));
        eprintln!("{what}: {} characters, {kind}", text.chars().count());
        if kind == "cut" {
            eprintln!("{shown}\n---");
        }
        if !try_one(&mut app, what, &body, word) {
            wrong.push(what);
        }
    }
    assert!(wrong.is_empty() && cut >= 3, "cut {cut}, wrong {wrong:?}");
}

#[test]
#[ignore = "starts the real Antigravity CLI"]
fn background_task() {
    let mut app = start("ragytask");
    let t0 = Instant::now();
    app.call("msg.send", json!({"to": "1", "from_label": "tester", "message":
        "Run the shell command `sleep 40` as a background task. Do not wait for it and do nothing else. Then reply with only: started"}));
    let up = wait(&mut app, 30, |_, text| {
        text.contains("/tasks") && text.contains("  started")
    });
    assert!(up, "no task below the box:\n{}", screen(&app));
    app.serve(Duration::from_secs(3));
    let state = app.call("tab.status", json!({"session_id": 1}))["status"].clone();
    eprintln!(
        "{:.1}s with a task: {state}\n{}",
        t0.elapsed().as_secs_f32(),
        screen(&app)
    );
    let sent = app.call(
        "msg.send",
        json!({"to": "1", "from_label": "tester", "message":
        "Use no tools. Reply with only this word in lower case: PAPAYA"}),
    );
    eprintln!(
        "{:.1}s sent: {}",
        t0.elapsed().as_secs_f32(),
        sent["deliveries"][0]
    );
    let mut last = String::new();
    let ok = {
        let end = Instant::now() + Duration::from_secs(70);
        loop {
            app.serve(Duration::from_millis(150));
            let text = screen(&app);
            let now = app.call("tab.status", json!({"session_id": 1}))["status"].to_string();
            let line = format!(
                "{now} task {} asked {} answered {}",
                text.contains("/tasks"),
                text.contains("PAPAYA"),
                text.contains("papaya")
            );
            if line != last {
                eprintln!("{:.1}s {line}", t0.elapsed().as_secs_f32());
                last = line;
            }
            if text.contains("papaya") {
                break true;
            }
            if Instant::now() > end {
                break false;
            }
        }
    };
    let text = screen(&app);
    assert!(ok, "{text}");
    assert_eq!(text.matches("PAPAYA").count(), 1, "{text}");
}

/// Manual live verification for #540 across 60, 80, and 120 columns.
/// Only writes into its own newly spawned `agy --no-server` conversation.
/// Run by hand outside the sandbox with:
/// `REAL_HOME=... REAL_USER=... REAL_PATH=... REAL_DIR=... cargo test --test agy_box_real issue_540_wrap_matrix_60_80_120 -- --ignored --test-threads=1 --nocapture`
#[test]
#[ignore = "starts the real Antigravity CLI"]
fn issue_540_wrap_matrix_60_80_120() {
    let mut app = start("ragy540");
    // Sized below 1000 chars (including wrapper) and below 30 hard lines so
    // `agy` exercises `↑ N more lines` instead of `[Pasted text …]` folding
    // while still wrapping over a tall box even at 120 columns.
    let pure_cjk =
        "這是一段沒有空格的純中文長訊息，用來測量真實終端在各種寬度下的折行行為與輸入框捲動計數。"
            .repeat(18);
    let pure_en = format!(
        "{}\n{}",
        "The quick brown fox jumps over the lazy dog while verifying paragraph wrapping across multiple widths. ".repeat(3),
        (1..=12)
            .map(|n| format!("English line {n}: check wrapping and count"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let mixed = "請先確認本機服務 ready（例如沿用 ECHO）。接著驗證 shell 收到 0 個字、新檔案與舊紀錄都保持不變。".repeat(12);
    let long_word = format!(
        "URL:\nhttps://example.invalid/{}\n{}",
        "abcdefghij0123456789".repeat(25),
        (1..=12)
            .map(|n| format!("longword tail row {n}"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let blank_lines = format!(
        "開頭第一行\n\n{}\n\n\n{}\n\n{}",
        "這是一段沒有空格的純中文長訊息，用來測量真實終端在各種寬度下的折行行為。".repeat(8),
        "請先確認本機服務 ready（例如沿用 ECHO）。接著驗證 shell 收到 0 個字。".repeat(8),
        (1..=6)
            .map(|n| format!("空白段後第 {n} 行"))
            .collect::<Vec<_>>()
            .join("\n")
    );
    let fullwidth_punct =
        "甲，乙。丙、丁；戊：己（「庚」『辛』）！壬？癸，子。丑、寅；卯：辰（「巳」『午』）！未？"
            .repeat(16);

    // Every (width, case) pair uses a unique reply word so `text.contains(word)`
    // can never match an answer from an earlier turn.
    let words: [[&str; 6]; 3] = [
        ["apricot", "walnut", "cherry", "almond", "banana", "orange"],
        [
            "cashew", "figment", "ginger", "hazelnut", "indigo", "juniper",
        ],
        ["kumquat", "lychee", "mango", "nectar", "olive", "papaya"],
    ];
    let mut seen_words = std::collections::HashSet::new();
    for row in &words {
        for word in row {
            assert!(seen_words.insert(*word), "duplicate reply word: {word}");
        }
    }

    let cases: [(&str, &str); 6] = [
        ("cjk", &pure_cjk),
        ("english", &pure_en),
        ("mixed", &mixed),
        ("longword", &long_word),
        ("blanks", &blank_lines),
        ("punct", &fullwidth_punct),
    ];

    let mut wrong = Vec::new();
    for (w_idx, cols) in [60u16, 80, 120].into_iter().enumerate() {
        app.direct.resize(1, cols, 40, 8, 16).expect("resize");
        app.serve(Duration::from_millis(500));
        let (mut cut, mut folded, mut whole) = (0usize, 0usize, 0usize);
        for (c_idx, (name, body)) in cases.into_iter().enumerate() {
            let word = words[w_idx][c_idx];
            let label = format!("{name}@{cols}");
            let probe = format!(
                "[Message from tester] {body}\nUse no tools. Reply with only this word in lower case: {}",
                word.to_uppercase()
            );
            app.direct
                .write_user(1, format!("\x1b[200~{probe}\x1b[201~").as_bytes())
                .expect("paste probe");
            app.serve(Duration::from_millis(1200));
            let all = screen(&app);
            let edge = all.rfind("\n>").unwrap_or(0);
            let shown = all[edge..].trim().to_owned();
            let kind = if shown.contains("more line") {
                cut += 1;
                "cut"
            } else if shown.contains("[Pasted text") {
                folded += 1;
                "folded"
            } else {
                whole += 1;
                "whole"
            };
            eprintln!("{label}: {} chars, {kind}", probe.chars().count());
            if kind == "cut" {
                eprintln!("{shown}\n---");
            }
            app.direct.write_user(1, &[0x7f; 4000]).expect("delete");
            app.serve(Duration::from_millis(1200));
            if !try_one(&mut app, &label, body, word) {
                wrong.push(label);
            }
        }
        eprintln!("cols={cols}: cut={cut} folded={folded} whole={whole}");
        assert!(
            cut >= 1,
            "cols={cols} never exercised `↑ N more lines` (cut={cut}, folded={folded}, whole={whole})"
        );
    }
    assert!(wrong.is_empty(), "failed cases: {wrong:?}");
}
