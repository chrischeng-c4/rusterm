//! Tests for `"nameSource": "auto"`, inner `claude` detection (rules 5–9),
//! and ancestry query costs.

use super::*;
use std::sync::Mutex;

fn scratch(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rusterm-claude-inner-{label}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn claude_folder(label: &str, files: &[(u32, &str)]) -> PathBuf {
    let root = scratch(label);
    let dir = root.join("sessions");
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(root.join("projects/-p")).unwrap();
    for (pid, body) in files {
        fs::write(dir.join(format!("{pid}.json")), body).unwrap();
    }
    dir
}

fn detect_one(
    dir: &Path,
    shell: u32,
    edges: Vec<(u32, u32)>,
    names: &[(u32, &str)],
    args: &[(u32, &[&str])],
) -> Detection {
    let folder = Folder::load(dir);
    detect_one_in(&folder, shell, edges, names, args)
}

fn detect_one_in(
    folder: &Folder,
    shell: u32,
    edges: Vec<(u32, u32)>,
    names: &[(u32, &str)],
    args: &[(u32, &[&str])],
) -> Detection {
    let name_of = |pid: u32| {
        names
            .iter()
            .find(|(p, _)| *p == pid)
            .map(|(_, n)| n.as_bytes().to_vec())
    };
    let args_of = |pid: u32| {
        args.iter()
            .find(|(p, _)| *p == pid)
            .map(|(_, a)| a.iter().map(|s| (*s).to_owned()).collect())
            .unwrap_or_default()
    };
    detect_trees_with_names(
        &[shell],
        folder,
        || edges,
        args_of,
        name_of,
        &mut Transcripts::default(),
    )
    .and_then(|mut found| found.pop())
    .unwrap()
}

fn is_inner_flag(found: &Detection) -> bool {
    let Detection::Found(info) = found else {
        panic!("expected Found, got {found:?}");
    };
    let val = serde_json::to_value(info).unwrap();
    val["inner"] == true
}

fn found_id(found: &Detection) -> &str {
    let Detection::Found(info) = found else {
        panic!("expected Found, got {found:?}");
    };
    &info.id
}

#[test]
fn a_name_with_auto_source_is_marked_as_auto() {
    let dir = scratch("auto-source");
    for (source, derived, auto) in [
        (r#","nameSource":"derived""#, true, false),
        (r#","nameSource":"auto""#, false, true),
        (r#","nameSource":"user""#, false, false),
        (r#","nameSource":"later""#, false, false),
        (r#","nameSource":7"#, false, false),
        ("", false, false),
    ] {
        let file = format!(r#"{{"sessionId":"one","name":"Title"{source}}}"#);
        fs::write(dir.join("101.json"), file).unwrap();
        let read = read_session_in(&dir, &[101]).expect(source);
        let said = serde_json::to_value(read).unwrap();
        assert_eq!(said["derived"] == true, derived, "derived for {source}");
        assert_eq!(said["auto"] == true, auto, "auto for {source}");
    }
    fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn inner_claude_under_claude_code_agy_and_codex() {
    // 1. Interactive Claude Code -> inner interactive Claude Code.
    let dir = claude_folder(
        "inner-claude",
        &[
            (
                101,
                r#"{"sessionId":"outer","name":"main-tab","startedAt":100}"#,
            ),
            (
                102,
                r#"{"sessionId":"inner","name":"inner-tab","startedAt":200}"#,
            ),
        ],
    );
    let found = detect_one(
        &dir,
        100,
        vec![(100, 1), (101, 100), (102, 101)],
        &[(100, "zsh")],
        &[],
    );
    // #558: outer Claude Code is found even while an inner one runs.
    assert_eq!(found_id(&found), "outer");
    assert!(!is_inner_flag(&found), "outer claude kept while inner runs");
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();

    // 2. `claude -p` (headless) -> bash -> interactive Claude Code.
    let dir = claude_folder(
        "inner-headless",
        &[
            (
                101,
                r#"{"sessionId":"helper","entrypoint":"sdk-cli","startedAt":100}"#,
            ),
            (
                103,
                r#"{"sessionId":"inner","name":"inner-tab","startedAt":200}"#,
            ),
        ],
    );
    let found = detect_one(
        &dir,
        100,
        vec![(100, 1), (101, 100), (102, 101), (103, 102)],
        &[(102, "bash")],
        &[],
    );
    // #558: inner claude under `claude -p` is skipped; only the helper remains.
    assert_eq!(found, Detection::Helpers(vec!["helper".to_owned()]));
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();

    // 3. Background job (`kind: "bg"`) -> interactive Claude Code.
    let dir = claude_folder(
        "inner-bg-job",
        &[
            (
                101,
                r#"{"sessionId":"bg","kind":"bg","jobId":"j1","startedAt":100}"#,
            ),
            (
                102,
                r#"{"sessionId":"inner","name":"inner-tab","startedAt":200}"#,
            ),
        ],
    );
    let found = detect_one(&dir, 100, vec![(100, 1), (101, 100), (102, 101)], &[], &[]);
    // #558: inner claude under a background job is skipped; a job belongs to no tab.
    assert_eq!(found, Detection::Gone);
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();

    // 4. agy (direct and via bash) and antigravity.
    let dir = claude_folder(
        "inner-agy",
        &[(
            103,
            r#"{"sessionId":"inner","name":"Auto title","startedAt":200}"#,
        )],
    );
    for agent_name in ["agy", "antigravity"] {
        let found = detect_one(
            &dir,
            100,
            vec![(100, 1), (101, 100), (102, 101), (103, 102)],
            &[(101, agent_name), (102, "zsh")],
            &[],
        );
        // #558: inner claude under agy/antigravity is none of the tab.
        assert_eq!(found, Detection::Gone, "{agent_name} via zsh");
    }
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();

    // 5. Codex (direct and below `node`).
    let dir = claude_folder(
        "inner-codex",
        &[(
            104,
            r#"{"sessionId":"inner","name":"inner-tab","startedAt":200}"#,
        )],
    );
    let direct = detect_one(
        &dir,
        100,
        vec![(100, 1), (101, 100), (104, 101)],
        &[(101, "codex")],
        &[],
    );
    // #558: inner claude under codex is none of the tab.
    assert_eq!(direct, Detection::Gone, "direct codex parent");

    let below_node = detect_one(
        &dir,
        100,
        vec![(100, 1), (101, 100), (102, 101), (103, 102), (104, 103)],
        &[(101, "node"), (102, "codex"), (103, "sh")],
        &[],
    );
    assert_eq!(below_node, Detection::Gone, "codex below node");
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}

#[test]
fn not_inner_cases_of_rule_7() {
    let dir = claude_folder(
        "not-inner",
        &[
            (101, r#"{"sessionId":"first","startedAt":100}"#),
            (102, r#"{"sessionId":"second","startedAt":200}"#),
        ],
    );
    // Direct child of shell.
    let found = detect_one(&dir, 100, vec![(100, 1), (101, 100)], &[(100, "zsh")], &[]);
    assert!(!is_inner_flag(&found), "direct in shell");

    // Started by a script (`bash`) or `make`.
    for wrapper in ["bash", "make", "node"] {
        let found = detect_one(
            &dir,
            100,
            vec![(100, 1), (200, 100), (101, 200)],
            &[(100, "zsh"), (200, wrapper)],
            &[],
        );
        assert!(!is_inner_flag(&found), "behind {wrapper}");
    }

    // Second claude after the first has ended (only second in table).
    let found = detect_one(&dir, 100, vec![(100, 1), (102, 100)], &[(100, "zsh")], &[]);
    assert_eq!(found_id(&found), "second");
    assert!(!is_inner_flag(&found), "after first ended");

    // Second claude after the first was stopped with Ctrl+Z (both children of shell).
    let found = detect_one(
        &dir,
        100,
        vec![(100, 1), (101, 100), (102, 100)],
        &[(100, "zsh")],
        &[],
    );
    assert_eq!(found_id(&found), "second");
    assert!(!is_inner_flag(&found), "after first stopped with Ctrl+Z");

    // Started in a tab after its agy has ended (agy not in tree).
    let found = detect_one(&dir, 100, vec![(100, 1), (102, 100)], &[(100, "zsh")], &[]);
    assert!(!is_inner_flag(&found), "after agy ended");
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();

    // `claude attach`: never inner.
    let root = scratch("not-inner-attach");
    let dir = root.join("sessions");
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(root.join("projects/-p")).unwrap();
    fs::write(
        dir.join("111.json"),
        r#"{"sessionId":"bg-a","kind":"bg","jobId":"aaaa","startedAt":9}"#,
    )
    .unwrap();
    fs::write(root.join("projects/-p/bg-a.jsonl"), "{}").unwrap();
    let found = detect_one(
        &dir,
        300,
        vec![(300, 1), (301, 300), (111, 1)],
        &[(300, "zsh"), (301, "claude")],
        &[(301, &["/x/bin/claude", "attach", "aaaa"])],
    );
    assert_eq!(found_id(&found), "bg-a");
    assert!(!is_inner_flag(&found), "claude attach");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn unreadable_way_up_keeps_name_unchanged_rule_8() {
    let dir = claude_folder(
        "rule-8",
        &[(
            102,
            r#"{"sessionId":"inner","name":"ShouldStay","startedAt":200}"#,
        )],
    );

    // Ancestor name cannot be read (process just ended).
    let found = detect_one(
        &dir,
        100,
        vec![(100, 1), (101, 100), (102, 101)],
        &[], // 101 returns None
        &[],
    );
    // #558: when ancestry cannot be read, what was known before stays (Unknown).
    assert_eq!(found, Detection::Unknown, "unreadable ancestor name");

    // Parent link missing or cycle before shell: `is_inner` returns `None`.
    let folder = Folder::load(&dir);
    let cycle = Children::of(&[(100, 1), (102, 101), (101, 102)]);
    assert_eq!(
        is_inner(100, 102, &cycle, &folder, &|_| Some(b"bash".to_vec())),
        None,
        "cycle before shell"
    );
    let detached = Children::of(&[(100, 1), (102, 999)]);
    assert_eq!(
        is_inner(100, 102, &detached, &folder, &|_| Some(b"bash".to_vec())),
        None,
        "missing parent link to shell"
    );
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();

    // Unreadable session file on an ancestor.
    let dir = claude_folder(
        "rule-8-bad-file",
        &[
            (101, "{not json"),
            (102, r#"{"sessionId":"own","name":"x","startedAt":200}"#),
        ],
    );
    let found = detect_one(
        &dir,
        100,
        vec![(100, 1), (101, 100), (102, 101)],
        &[(101, "bash")],
        &[],
    );
    // #558: unreadable ancestor session file yields Unknown.
    assert_eq!(
        found,
        Detection::Unknown,
        "unreadable ancestor session file"
    );
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();

    // Ancestor Claude session file whose writer start cannot be asked.
    let body = r#"{"sessionId":"maybe-old","startedAt":100}"#;
    let dir = claude_folder(
        "rule-8-no-start",
        &[
            (300_201, body),
            (300_202, r#"{"sessionId":"own","name":"x","startedAt":200}"#),
        ],
    );
    let mut folder = Folder::load(&dir);
    folder.starts = Arc::new(|pid| (pid == 300_202).then_some(1_800_000_000));
    let found = detect_one_in(
        &folder,
        300_200,
        vec![(300_200, 1), (300_201, 300_200), (300_202, 300_201)],
        &[(300_201, "bash")],
        &[],
    );
    // #558: unknown start on ancestor yields Unknown.
    assert_eq!(found, Detection::Unknown, "unknown start on ancestor");

    // Stale Claude session file on an ancestor (another process reused the pid,
    // and that process is `bash`): NOT inner!
    let stale_body = format!(
        r#"{{"sessionId":"old","startedAt":100,"procStart":"{}"}}"#,
        crate::old_install::ps_time(1_700_000_000 * 1_000_000)
    );
    fs::write(dir.join("300201.json"), stale_body).unwrap();
    let mut folder = Folder::load(&dir);
    folder.starts = Arc::new(|_| Some(1_800_000_000));
    let found = detect_one_in(
        &folder,
        300_200,
        vec![(300_200, 1), (300_201, 300_200), (300_202, 300_201)],
        &[(300_200, "zsh"), (300_201, "bash")],
        &[],
    );
    assert!(!is_inner_flag(&found), "stale file on bash ancestor");
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}

#[test]
fn ancestors_are_only_asked_when_an_interactive_claude_is_found_rule_9() {
    let asked = Mutex::new(Vec::new());
    let run = |shells: &[u32],
               folder: &Folder,
               edges: Vec<(u32, u32)>,
               names: &[(u32, &str)],
               args: &[(u32, &[&str])]| {
        asked.lock().unwrap().clear();
        let name_of = |pid: u32| {
            asked.lock().unwrap().push(pid);
            names
                .iter()
                .find(|(p, _)| *p == pid)
                .map(|(_, n)| n.as_bytes().to_vec())
        };
        let args_of = |pid: u32| {
            args.iter()
                .find(|(p, _)| *p == pid)
                .map(|(_, a)| a.iter().map(|s| (*s).to_owned()).collect())
                .unwrap_or_default()
        };
        let _ = detect_trees_with_names(
            shells,
            folder,
            || edges,
            args_of,
            name_of,
            &mut Transcripts::default(),
        );
        asked.lock().unwrap().clone()
    };

    // No session files -> 0 queries.
    let dir = claude_folder("cost-empty", &[]);
    let folder = Folder::load(&dir);
    assert_eq!(
        run(&[100], &folder, vec![(100, 1), (101, 100)], &[], &[]),
        Vec::<u32>::new(),
        "empty folder"
    );
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();

    // Only headless / bg job / unrelated tab -> 0 queries.
    let dir = claude_folder(
        "cost-no-interactive",
        &[
            (101, r#"{"sessionId":"p","entrypoint":"sdk-cli"}"#),
            (102, r#"{"sessionId":"bg","kind":"bg","jobId":"j1"}"#),
        ],
    );
    let folder = Folder::load(&dir);
    assert_eq!(
        run(
            &[100, 200],
            &folder,
            vec![
                (100, 1),
                (101, 100),
                (102, 100),
                (200, 1),
                (201, 200),
                (202, 201),
            ],
            &[(201, "agy")],
            &[],
        ),
        Vec::<u32>::new(),
        "no interactive claude"
    );
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();

    // Interactive claude directly under shell -> checks only shell pid 100
    // (in case `exec agy`, `exec codex`, or `exec claude attach` replaced it).
    let dir = claude_folder(
        "cost-direct",
        &[(101, r#"{"sessionId":"own","startedAt":100}"#)],
    );
    let folder = Folder::load(&dir);
    assert_eq!(
        run(
            &[100],
            &folder,
            vec![(100, 1), (101, 100)],
            &[(100, "zsh")],
            &[],
        ),
        vec![100],
        "direct child of shell"
    );
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();

    // Interactive claude directly under interactive claude: inner 102 stops at 101
    // (seen in folder.files), and outer 101 checks shell pid 100 once.
    let dir = claude_folder(
        "cost-claude-parent",
        &[
            (101, r#"{"sessionId":"outer","startedAt":100}"#),
            (102, r#"{"sessionId":"inner","startedAt":200}"#),
        ],
    );
    let folder = Folder::load(&dir);
    assert_eq!(
        run(
            &[100],
            &folder,
            vec![(100, 1), (101, 100), (102, 101)],
            &[(100, "zsh")],
            &[],
        ),
        vec![100],
        "direct claude parent"
    );
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();

    // Interactive claude under wrapper -> agy -> bash -> sh -> claude:
    // asks ONLY sh, bash, agy (stops at agy, never asks wrapper, shell, sibling, or claude).
    let dir = claude_folder(
        "cost-walk-up",
        &[(105, r#"{"sessionId":"inner","startedAt":200}"#)],
    );
    let folder = Folder::load(&dir);
    assert_eq!(
        run(
            &[100, 200],
            &folder,
            vec![
                (100, 1),
                (101, 100), // wrapper above agy: must NOT be asked
                (102, 101), // agy: stop here
                (103, 102), // bash
                (104, 103), // sh
                (105, 104), // inner claude
                (106, 103), // sibling: must NOT be asked
                (200, 1),   // another tab without claude
                (201, 200),
            ],
            &[
                (101, "node"),
                (102, "agy"),
                (103, "bash"),
                (104, "sh"),
                (106, "sleep"),
                (201, "codex"),
            ],
            &[],
        ),
        vec![104, 103, 102],
        "only way up, stopping at agent"
    );
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}

#[test]
fn shown_under_and_pid_of_session_skip_inner_claude() {
    let dir = claude_folder(
        "shown-and-pid",
        &[
            (101, r#"{"sessionId":"outer","startedAt":100}"#),
            (102, r#"{"sessionId":"inner","startedAt":200}"#),
        ],
    );
    let folder = Folder::load(&dir);
    let edges = vec![(100, 1), (101, 100), (102, 101)];
    let children = Children::of(&edges);
    let tree = children.under(100);
    // `shown_under` (used by `for_process_tree_in`) returns outer, not inner.
    set_test_process_names(Some(HashMap::from([(100, b"zsh".to_vec())])));
    let seen = shown_under(&folder, 100, &edges).map(|i| i.id);
    set_test_process_names(None);
    assert_eq!(seen, Some("outer".to_owned()));
    // `pid_of_session_in_table` (used by `pid_of_session`) returns 101 for outer and None for inner.
    let shell_names = |pid: u32| (pid == 100).then(|| b"zsh".to_vec());
    assert_eq!(
        pid_of_session_in_table(
            &folder,
            100,
            &children,
            &tree,
            &|_| Vec::new(),
            &shell_names,
            "outer"
        ),
        Some(101)
    );
    assert_eq!(
        pid_of_session_in_table(
            &folder,
            100,
            &children,
            &tree,
            &|_| Vec::new(),
            &shell_names,
            "inner"
        ),
        None
    );
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();

    // Under agy, neither `shown_under` nor `pid_of_session_in_table` sees the inner claude.
    let dir = claude_folder(
        "shown-and-pid-agy",
        &[(102, r#"{"sessionId":"inner","startedAt":200}"#)],
    );
    let folder = Folder::load(&dir);
    let edges = vec![(100, 1), (101, 100), (102, 101)];
    let children = Children::of(&edges);
    let tree = children.under(100);
    let agy_names = |pid: u32| (pid == 101).then(|| b"agy".to_vec());
    assert_eq!(
        pid_of_session_in_table(
            &folder,
            100,
            &children,
            &tree,
            &|_| Vec::new(),
            &agy_names,
            "inner"
        ),
        None
    );
    set_test_process_names(Some(HashMap::from([(101, b"agy".to_vec())])));
    let seen = shown_under(&folder, 100, &edges);
    set_test_process_names(None);
    assert_eq!(seen, None);
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}

#[test]
fn exec_claude_agy_codex_and_real_shell_under_shell_pid() {
    // 1. `exec claude`: outer Claude Code replaced shell PID 100; inner claude is PID 101.
    let dir = claude_folder(
        "exec-claude",
        &[
            (
                100,
                r#"{"sessionId":"outer-exec","name":"main","startedAt":100}"#,
            ),
            (
                101,
                r#"{"sessionId":"inner-child","name":"inner","startedAt":200}"#,
            ),
        ],
    );
    let found = detect_one(&dir, 100, vec![(100, 1), (101, 100)], &[], &[]);
    assert_eq!(
        found_id(&found),
        "outer-exec",
        "exec claude at shell pid must win over inner claude"
    );
    assert!(!is_inner_flag(&found));
    // `exec claude` alone with no child also returns outer.
    let alone = detect_one(&dir, 100, vec![(100, 1)], &[], &[]);
    assert_eq!(found_id(&alone), "outer-exec");
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();

    // 2. `exec agy` / `exec antigravity` at shell PID 100 with inner claude at PID 101.
    let dir = claude_folder(
        "exec-agy",
        &[(101, r#"{"sessionId":"inner","startedAt":200}"#)],
    );
    for agent_name in ["agy", "antigravity"] {
        let found = detect_one(
            &dir,
            100,
            vec![(100, 1), (101, 100)],
            &[(100, agent_name)],
            &[],
        );
        assert_eq!(found, Detection::Gone, "exec {agent_name} at shell pid");
    }

    // 3. `exec codex` at shell PID 100 with inner claude at PID 101.
    let found = detect_one(
        &dir,
        100,
        vec![(100, 1), (101, 100)],
        &[(100, "codex")],
        &[],
    );
    assert_eq!(found, Detection::Gone, "exec codex at shell pid");

    // 4. Real shell (`zsh`, `bash`) at shell PID 100 with interactive claude at PID 101.
    for shell_name in ["zsh", "bash"] {
        let found = detect_one(
            &dir,
            100,
            vec![(100, 1), (101, 100)],
            &[(100, shell_name)],
            &[],
        );
        assert_eq!(
            found_id(&found),
            "inner",
            "real shell {shell_name} at shell pid"
        );
        assert!(!is_inner_flag(&found));
    }
    fs::remove_dir_all(dir.parent().unwrap()).unwrap();
}

#[test]
fn claude_attach_as_ancestor_keeps_attached_job_conversation() {
    let root = scratch("attach-ancestor");
    let dir = root.join("sessions");
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(root.join("projects/-p")).unwrap();
    fs::write(
        dir.join("111.json"),
        r#"{"sessionId":"bg-a","kind":"bg","jobId":"aaaa","startedAt":9}"#,
    )
    .unwrap();
    fs::write(
        dir.join("302.json"),
        r#"{"sessionId":"inner","startedAt":200}"#,
    )
    .unwrap();
    fs::write(
        dir.join("303.json"),
        r#"{"sessionId":"inner-via-bash","startedAt":200}"#,
    )
    .unwrap();
    fs::write(root.join("projects/-p/bg-a.jsonl"), "{}").unwrap();

    // Direct child: shell (300) -> claude attach aaaa (301) -> inner claude (302).
    let found = detect_one(
        &dir,
        300,
        vec![(300, 1), (301, 300), (302, 301), (111, 1)],
        &[(300, "zsh"), (301, "claude")],
        &[(301, &["/x/bin/claude", "attach", "aaaa"])],
    );
    assert_eq!(
        found_id(&found),
        "bg-a",
        "inner claude directly below claude attach must not win"
    );

    // Through bash: shell (300) -> claude attach aaaa (301) -> bash (304) -> inner claude (303).
    let via_bash = detect_one(
        &dir,
        300,
        vec![(300, 1), (301, 300), (304, 301), (303, 304), (111, 1)],
        &[(300, "zsh"), (301, "claude"), (304, "bash")],
        &[(301, &["/x/bin/claude", "attach", "aaaa"])],
    );
    assert_eq!(
        found_id(&via_bash),
        "bg-a",
        "inner claude below claude attach via bash must not win"
    );

    // `exec claude attach aaaa`: shell PID 300 itself is `claude attach aaaa`.
    let exec_attach = detect_one(
        &dir,
        300,
        vec![(300, 1), (302, 300), (111, 1)],
        &[(300, "claude")],
        &[(300, &["/x/bin/claude", "attach", "aaaa"])],
    );
    assert_eq!(
        found_id(&exec_attach),
        "bg-a",
        "inner claude below exec claude attach must not win"
    );

    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn claude_attach_with_unreadable_args_keeps_saved_id() {
    let root = scratch("attach-unreadable-args");
    let dir = root.join("sessions");
    fs::create_dir_all(&dir).unwrap();
    fs::create_dir_all(root.join("projects/-p")).unwrap();
    fs::write(
        dir.join("111.json"),
        r#"{"sessionId":"bg-a","kind":"bg","jobId":"aaaa","startedAt":9}"#,
    )
    .unwrap();
    fs::write(
        dir.join("302.json"),
        r#"{"sessionId":"inner","startedAt":200}"#,
    )
    .unwrap();
    fs::write(root.join("projects/-p/bg-a.jsonl"), "{}").unwrap();
    let folder = Folder::load(&dir);

    // 1. Parent 301 is named "claude" with no session file and empty args (unreadable once):
    // must return transient Unknown so the saved job id stays and the next pass retries.
    let edges = vec![(300, 1), (301, 300), (302, 301), (111, 1)];
    let children = Children::of(&edges);
    let names = |pid: u32| match pid {
        300 => Some(b"zsh".to_vec()),
        301 => Some(b"claude".to_vec()),
        _ => None,
    };
    let (det, unknown) = detect_trees_for_scan_with_names(
        &[300],
        &folder,
        &children,
        |_| Vec::new(),
        names,
        &mut Transcripts::default(),
    )
    .and_then(|mut v| v.pop())
    .unwrap();
    assert_eq!(
        det,
        Detection::Unknown,
        "claude ancestor with unreadable args may be claude attach"
    );
    assert_eq!(
        unknown,
        ScanUnknown::TransientAncestry,
        "unreadable args should retry once before remembering"
    );

    // 2. Once args come back readable as `claude attach aaaa`, the attached job wins.
    let recovered = detect_one_in(
        &folder,
        300,
        edges,
        &[(300, "zsh"), (301, "claude")],
        &[(301, &["/x/bin/claude", "attach", "aaaa"])],
    );
    assert_eq!(found_id(&recovered), "bg-a");

    // 3. Same when `exec claude` replaced shell PID 300 and args are unreadable once.
    let exec_edges = vec![(300, 1), (302, 300), (111, 1)];
    let exec_children = Children::of(&exec_edges);
    let (exec_det, exec_unknown) = detect_trees_for_scan_with_names(
        &[300],
        &folder,
        &exec_children,
        |_| Vec::new(),
        |pid| (pid == 300).then(|| b"claude".to_vec()),
        &mut Transcripts::default(),
    )
    .and_then(|mut v| v.pop())
    .unwrap();
    assert_eq!(
        exec_det,
        Detection::Unknown,
        "exec claude with unreadable args may be exec claude attach"
    );
    assert_eq!(exec_unknown, ScanUnknown::TransientAncestry);

    fs::remove_dir_all(&root).unwrap();
}
