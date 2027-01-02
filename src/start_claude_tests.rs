//! The naming rules, the typed line and the recent sessions of #75.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::claude_session::encode_project_dir;
use crate::start_claude::*;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("rusterm-start-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn name(
    former: Option<&str>,
    worktree: Option<&str>,
    folder: &str,
    branch: Option<&str>,
    others: &[&str],
) -> String {
    propose(former, worktree, "rusterm", folder, branch, others).name
}

const CONSOLE: &[&str] = &["rusterm:console"];

#[test]
fn rule_1_a_name_the_tab_had_wins_over_all() {
    let got = name(Some("old:name"), Some("issue-7"), "x", Some("main"), &[]);
    assert_eq!(got, "old:name");
    // A name of nothing is no name.
    assert_eq!(name(Some("  "), None, "x", None, &[]), "rusterm:console");
}

#[test]
fn rule_2_a_linked_worktree_is_named_after_it() {
    let got = name(None, Some("issue-74"), "src", Some("main"), &[]);
    assert_eq!(got, "rusterm:issue-74");
}

#[test]
fn rule_3_the_first_tab_of_a_workspace_is_its_console() {
    assert_eq!(name(None, None, "web", None, &[]), "rusterm:console");
    let others = ["weave:console"];
    assert_eq!(name(None, None, "web", None, &others), "rusterm:console");
    // Upper and lower case do not matter.
    let others = ["RUSTERM:Console"];
    assert_eq!(name(None, None, "web", None, &others), "rusterm:web");
}

#[test]
fn rule_4_the_folder_or_the_branch() {
    assert_eq!(
        name(None, None, "web", Some("main"), CONSOLE),
        "rusterm:web"
    );
    let got = name(None, None, "Rusterm", Some("feat/x"), CONSOLE);
    assert_eq!(got, "rusterm:feat/x");
    assert_eq!(
        name(None, None, "rusterm", None, CONSOLE),
        "rusterm:rusterm"
    );
    assert_eq!(name(None, None, "", Some("main"), CONSOLE), "rusterm:main");
    assert_eq!(name(None, None, "", None, CONSOLE), "rusterm");
}

#[test]
fn a_name_in_use_gets_the_next_free_number() {
    let others = ["rusterm:console", "rusterm:web"];
    let got = propose(None, None, "rusterm", "web", None, &others);
    assert_eq!(got.name, "rusterm:web-2");
    assert_eq!(got.base, "rusterm:web");
    let others = ["rusterm:console", "Rusterm:WEB", "rusterm:web-2"];
    assert_eq!(name(None, None, "web", None, &others), "rusterm:web-3");
    // Also the name of rule 1.
    assert_eq!(name(Some("a"), None, "web", None, &["A"]), "a-2");
}

#[test]
fn a_proposal_holds_no_control_character_and_keeps_the_limit() {
    let got = name(None, None, "a\nb\u{2028}c\u{202e}d", None, CONSOLE);
    assert_eq!(got, "rusterm:abcd");
    let long = "é".repeat(200);
    let got = name(None, None, &long, None, CONSOLE);
    assert!(got.len() <= NAME_LIMIT, "{}", got.len());
    let again = name(None, None, &long, None, &["rusterm:console", &got]);
    assert!(again.ends_with("-2"), "{again}");
    assert!(again.len() <= NAME_LIMIT, "{again}");
}

#[test]
fn clean_drops_what_a_name_may_not_hold() {
    for bad in [
        '\0', '\x01', '\t', '\n', '\r', '\x1b', '\x7f', '\u{80}', '\u{85}', '\u{9f}', '\u{2028}',
        '\u{2029}', '\u{202e}', '\u{2066}',
    ] {
        assert_eq!(clean(&format!("a{bad}b")), "ab", "{bad:?}");
        assert_eq!(start_line(&format!("a{bad}b")), None, "{bad:?}");
    }
    assert_eq!(clean("a b $x 'y' 中"), "a b $x 'y' 中");
    assert_eq!(clean(&"a".repeat(200)).len(), NAME_LIMIT);
    assert_eq!(clean(&"中".repeat(100)), "中".repeat(42));
    assert_eq!(start_line(&"a".repeat(NAME_LIMIT + 1)), None);
}

#[test]
fn the_line_quotes_the_name_and_an_empty_name_has_no_flag() {
    for (typed, line) in [
        ("rusterm:issue-74", r"claude --name='rusterm:issue-74'"),
        ("it's $HOME", r"claude --name='it'\''s $HOME'"),
        ("a; b", r"claude --name='a; b'"),
        ("`id`", r"claude --name='`id`'"),
        ("-n", r"claude --name='-n'"),
        ("", "claude"),
        ("   ", "claude"),
    ] {
        assert_eq!(start_line(typed).as_deref(), Some(line), "{typed:?}");
    }
}

#[test]
fn only_a_strict_session_id_is_resumed() {
    let id = "550e8400-e29b-41d4-a716-446655440000";
    let line = format!("claude --resume {id}");
    assert_eq!(resume_line(id), Some(line));
    let ro = read_only_resume_line(id, std::path::Path::new("/tmp/ro/a'b.json")).unwrap();
    assert_eq!(
        ro,
        format!("claude --resume {id} --permission-mode dontAsk --tools Read,Glob,Grep,Bash --settings '/tmp/ro/a'\\''b.json'")
    );
    for bad in ["", "-p", "--help", "a b", "a;b", "a\nb", "$(id)", "../x"] {
        assert_eq!(resume_line(bad), None, "{bad:?}");
    }
}

#[test]
fn a_linked_worktree_is_found_from_inside_and_nothing_else_is() {
    let root = scratch("wt");
    let worktree = root.join("repo-wt/issue-7");
    fs::create_dir_all(worktree.join("src")).unwrap();
    let pointer = "gitdir: /r/repo/.git/worktrees/issue-7\n";
    fs::write(worktree.join(".git"), pointer).unwrap();
    assert_eq!(worktree_name(&worktree).as_deref(), Some("issue-7"));
    let inside = worktree.join("src");
    assert_eq!(worktree_name(&inside).as_deref(), Some("issue-7"));

    let plain = root.join("plain");
    fs::create_dir_all(plain.join(".git")).unwrap();
    assert_eq!(worktree_name(&plain), None);
    let sub = root.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join(".git"), "gitdir: ../plain/.git/modules/sub\n").unwrap();
    assert_eq!(worktree_name(&sub), None);
    assert_eq!(worktree_name(&root.join("nothing")), None);
    let _ = fs::remove_dir_all(root);
}

fn transcript(dir: &Path, id: &str, age: u64, lines: &str) {
    let path = dir.join(format!("{id}.jsonl"));
    fs::write(&path, lines).unwrap();
    let at = SystemTime::now() - Duration::from_secs(age);
    let file = fs::File::options().write(true).open(path).unwrap();
    file.set_modified(at).unwrap();
}

#[test]
fn recent_sessions_are_newest_first_titled_and_of_this_folder() {
    let projects = scratch("recent");
    let cwd = Path::new("/w/web-shop");
    let dir = projects.join(encode_project_dir(cwd));
    fs::create_dir_all(&dir).unwrap();
    let line = |extra: &str| format!("{{\"type\":\"user\",\"cwd\":\"/w/web-shop\"{extra}}}\n");
    let branch = line(",\"gitBranch\":\"fix/cart\"");
    transcript(&dir, "aaaaaaaa-1", 400, &branch);
    let titles = concat!(
        "{\"type\":\"ai-title\",\"aiTitle\":\"generated\"}\n",
        "{\"type\":\"custom-title\",\"customTitle\":\"named\\nby hand\"}\n",
    );
    transcript(&dir, "bbbbbbbb-2", 300, &format!("{}{titles}", line("")));
    transcript(&dir, "cccccccc-3", 200, &line(""));
    transcript(&dir, "dddddddd-4", 100, &line(""));
    // Another folder that has the same directory name.
    let other = "{\"type\":\"user\",\"cwd\":\"/w/web/shop\"}\n";
    transcript(&dir, "eeeeeeee-5", 50, other);
    transcript(&dir, "bad id;x", 10, &line(""));
    transcript(&dir, "-p", 10, &line(""));
    transcript(&dir, "empty", 5, "");
    fs::write(dir.join("notes.txt"), "x").unwrap();

    let got = recent_sessions(&projects, cwd, &[]);
    let ids: Vec<&str> = got.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids, ["dddddddd-4", "cccccccc-3", "bbbbbbbb-2"]);
    assert_eq!(got.len(), RECENT_LIMIT);
    assert_eq!(got[0].title, "dddddddd");
    assert_eq!(got[2].title, "named by hand");
    fs::remove_file(dir.join("dddddddd-4.jsonl")).unwrap();
    fs::remove_file(dir.join("cccccccc-3.jsonl")).unwrap();
    assert_eq!(recent_sessions(&projects, cwd, &[])[1].title, "fix/cart");
    assert!(recent_sessions(&projects, Path::new("/w/none"), &[]).is_empty());
    let _ = fs::remove_dir_all(projects);
}

#[test]
fn a_long_transcript_is_read_at_its_ends_only() {
    let projects = scratch("long");
    let cwd = Path::new("/w/big");
    let dir = projects.join(encode_project_dir(cwd));
    fs::create_dir_all(&dir).unwrap();
    let mut text = String::from("{\"type\":\"user\",\"cwd\":\"/w/big\"}\n");
    let filler = "{\"type\":\"progress\",\"data\":\"xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx\"}\n";
    while text.len() < 200_000 {
        text.push_str(filler);
    }
    // In the middle: not read.
    text.push_str("{\"type\":\"custom-title\",\"customTitle\":\"middle\"}\n");
    while text.len() < 400_000 {
        text.push_str(filler);
    }
    transcript(&dir, "big", 1, &text);
    assert_eq!(recent_sessions(&projects, cwd, &[])[0].title, "big");
    text.push_str("{\"type\":\"agent-name\",\"agentName\":\"at the end\"}\n");
    transcript(&dir, "big", 1, &text);
    assert_eq!(recent_sessions(&projects, cwd, &[])[0].title, "at the end");
    let _ = fs::remove_dir_all(projects);
}

#[test]
fn the_last_name_of_a_tab_is_saved_only_when_the_name_is_gone() {
    let mut saved: crate::store::SavedTab =
        serde_json::from_str("{\"folder\":null,\"former_name\":\"earlier\"}").expect("a saved tab");
    let mut session = crate::Session::new("w", None, crate::Program::Shell, crate::Status::Idle);
    crate::apply_saved_tab_settings(&mut session, &saved);
    assert_eq!(session.former_name.as_deref(), Some("earlier"));
    saved.former_name = None;
    saved.session_name = Some("now".to_owned());
    crate::apply_saved_tab_settings(&mut session, &saved);
    assert_eq!(session.former_name.as_deref(), Some("now"));
}

#[test]
fn a_session_that_another_tab_holds_is_not_listed_and_the_next_moves_up() {
    let projects = std::env::temp_dir().join(format!("rusterm-start-open-{}", std::process::id()));
    let cwd = std::path::Path::new("/w/open");
    let folder = projects.join(crate::claude_session::encode_project_dir(cwd));
    std::fs::create_dir_all(&folder).unwrap();
    let start = std::time::SystemTime::now() - std::time::Duration::from_secs(1000);
    // `s5` is the newest.
    for number in 1..=5 {
        let path = folder.join(format!("s{number}.jsonl"));
        std::fs::write(&path, "{\"type\":\"user\",\"cwd\":\"/w/open\"}\n").unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(start + std::time::Duration::from_secs(number))
            .unwrap();
    }
    let ids = |open: &[&str]| {
        let open: Vec<String> = open.iter().map(|id| (*id).to_owned()).collect();
        recent_sessions(&projects, cwd, &open)
            .into_iter()
            .map(|entry| entry.id)
            .collect::<Vec<_>>()
    };
    assert_eq!(ids(&[]), ["s5", "s4", "s3"]);
    assert_eq!(ids(&["s5"]), ["s4", "s3", "s2"]);
    assert_eq!(ids(&["s5", "s3"]), ["s4", "s2", "s1"]);
    std::fs::remove_dir_all(projects).unwrap();
}

#[test]
fn a_click_types_nothing_for_a_session_that_is_open_in_another_tab() {
    let saved: crate::store::Saved = serde_json::from_str(
        r#"{"version":1,"selected":0,"workspaces":[
            {"name":"a","folder":null,"selected":0,"tabs":[
                {"tab_id":"00000000-0000-4000-8000-000000000001","folder":"/"}]},
            {"name":"b","folder":null,"selected":0,"tabs":[
                {"tab_id":"00000000-0000-4000-8000-000000000002","folder":"/",
                 "claude_session_id":"abc-1"}]}]}"#,
    )
    .expect("a saved state");
    let mut rusterm = crate::Rusterm::restored(&saved, |_| "~".to_owned());
    let shell = "00000000-0000-4000-8000-000000000001";
    let holder = "00000000-0000-4000-8000-000000000002";
    assert_eq!(open_elsewhere(&rusterm, shell), ["abc-1"]);
    assert!(resume_now(&rusterm, shell, "abc-1").is_none());
    assert!(resume_now(&rusterm, shell, "abc-2").is_some());
    // The tab that holds it is not another tab for itself.
    assert!(open_elsewhere(&rusterm, holder).is_empty());
    rusterm.workspaces[1].sessions[0].claude_session_id = None;
    assert!(open_elsewhere(&rusterm, shell).is_empty());
    let line = resume_now(&rusterm, shell, "abc-1")
        .and_then(|click| click.line().ok())
        .map(|(_, line)| line);
    assert_eq!(line.as_deref(), Some("claude --resume abc-1"));
}
