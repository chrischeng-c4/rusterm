//! The fast way to look for conversations finds what the simple way finds: one
//! question for each process, a map of the processes for each tab, and every
//! session file read each time.

use super::*;
use std::os::fd::FromRawFd;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

/// Numbers that are the same in every run.
struct Dice(u64);

impl Dice {
    fn below(&mut self, end: u32) -> u32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        u32::try_from((self.0 >> 20) % u64::from(end)).unwrap()
    }
}

fn scratch(label: &str) -> PathBuf {
    let name = format!("rusterm-claude-same-{label}-{}", std::process::id());
    let dir = std::env::temp_dir().join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(dir.join("sessions")).unwrap();
    fs::create_dir_all(dir.join("projects/-p")).unwrap();
    dir
}

/// How the processes under a shell were found before.
fn under_before(root: u32, edges: &[(u32, u32)]) -> Vec<u32> {
    if root == 0 {
        return Vec::new();
    }
    let mut order = vec![root];
    let mut at = 0;
    while at < order.len() {
        let parent = order[at];
        let mut kids: Vec<u32> = edges
            .iter()
            .filter(|(pid, ppid)| *pid > 0 && *ppid == parent && pid != ppid)
            .map(|(pid, _)| *pid)
            .collect();
        kids.sort_unstable();
        for kid in kids {
            if !order.contains(&kid) {
                order.push(kid);
            }
        }
        at += 1;
    }
    order
}

/// What a look found before, with nothing kept from an earlier one.
fn found_before(
    shells: &[u32],
    dir: &Path,
    edges: &[(u32, u32)],
    args: &dyn Fn(u32) -> Vec<String>,
) -> Option<Vec<Detection>> {
    let folder = Folder::load(dir);
    let nothing = folder.files.is_empty();
    if !nothing && edges.is_empty() {
        return None;
    }
    let look = |&shell: &u32| {
        if shell == 0 || folder.unreadable {
            Detection::Unknown
        } else if nothing {
            Detection::Gone
        } else {
            let tree = under_before(shell, edges);
            detect(&folder, &tree, args, &mut Transcripts::default())
        }
    };
    Some(shells.iter().map(look).collect())
}

/// No process of a Mac has an id as high as these.
const FIRST: u32 = 300_000;
const MANY: u32 = 40;

fn some_pid(dice: &mut Dice) -> u32 {
    FIRST + dice.below(MANY)
}

/// A process without a parent among the others, under one of them, or in a
/// circle with them.
fn some_edge(dice: &mut Dice) -> (u32, u32) {
    match dice.below(12) {
        0 => (0, some_pid(dice)),
        1 => (some_pid(dice), 0),
        2 => (some_pid(dice), 1),
        _ => (some_pid(dice), some_pid(dice)),
    }
}

/// Ids and jobs belong to one process each: of two with the same, no way says
/// which one is taken.
fn some_file(dice: &mut Dice, pid: u32) -> String {
    let id = format!("s{pid}-{}", dice.below(3));
    let at = dice.below(5);
    let other = some_pid(dice);
    match dice.below(10) {
        0 => format!(r#"{{"sessionId":"{id}","kind":"b"#),
        1 => r#"{"sessionId":7}"#.to_owned(),
        2 => format!(r#"{{"sessionId":"{id}","entrypoint":"sdk-cli"}}"#),
        3 | 4 => format!(
            r#"{{"sessionId":"{id}","kind":"bg","jobId":"j{pid}","startedAt":{at},"name":"job"}}"#
        ),
        5 => format!(r#"{{"sessionId":"{id}","kind":"bg","spare":true}}"#),
        6 | 7 => {
            format!(r#"{{"sessionId":"{id}","parkedJobId":"j{other}","startedAt":{at}}}"#)
        }
        _ => format!(r#"{{"sessionId":"{id}","name":"n{at}","startedAt":{at}}}"#),
    }
}

fn some_talk(dice: &mut Dice) -> (String, String) {
    let id = format!("s{}-{}", some_pid(dice), dice.below(3));
    let next = format!("s{}-{}", some_pid(dice), dice.below(3));
    let moved = format!(r#"{{"type":"continued-in","continuedInSessionId":"{next}"}}"#);
    let said = r#"{"type":"user"}"#;
    let lines = match dice.below(3) {
        0 => format!("{said}\n"),
        1 => format!("{said}\n{moved}\n"),
        _ => format!("{moved}\n{said}\n"),
    };
    (id, lines)
}

/// What a few processes were started with: always the same for a process.
fn args_of(pid: u32) -> Vec<String> {
    let other = FIRST + (pid * 7) % MANY;
    let args: &[String] = match pid % 5 {
        0 => &["claude".into(), "attach".into(), format!("j{other}")],
        1 => &["claude".into(), "--resume".into(), format!("s{other}-1")],
        _ => &[],
    };
    args.to_vec()
}

/// Changes one session file in one of the ways in which a file changes.
fn change_file(dice: &mut Dice, dir: &Path) {
    let pid = some_pid(dice);
    let path = dir.join(format!("{pid}.json"));
    if dice.below(4) == 0 {
        let _ = fs::remove_file(&path);
        return;
    }
    let body = some_file(dice, pid);
    let written = if dice.below(2) == 0 {
        fs::write(&path, body).unwrap();
        path.clone()
    } else {
        let new = dir.join("new.tmp");
        fs::write(&new, body).unwrap();
        new
    };
    // Mostly one of a few old times, so that a file with other text often has
    // the length and the time of the one before it.
    if dice.below(5) > 0 {
        let then = UNIX_EPOCH + Duration::from_secs(1_700_000_000 + u64::from(dice.below(2)));
        let file = File::options().write(true).open(&written).unwrap();
        file.set_modified(then).unwrap();
    }
    if written != path {
        fs::rename(&written, &path).unwrap();
    }
}

#[test]
fn a_look_finds_what_it_found_before_over_many_changes() {
    const LOOKS: usize = 600;
    let root = scratch("looks");
    let dir = root.join("sessions");
    let mut dice = Dice(0x5eed_0303);
    let mut edges: Vec<(u32, u32)> = (0..60).map(|_| some_edge(&mut dice)).collect();
    let mut files = Files::default();
    let mut transcripts = Transcripts::default();
    let mut seen = [0usize; 6];
    let mut there = 0;
    let reads = || counted::READS.with(std::cell::Cell::get);
    let mut read = 0;
    for look in 0..LOOKS {
        // The first ones are without any file.
        for _ in 0..if look < 2 { 0 } else { dice.below(4) } {
            match dice.below(3) {
                0 => change_file(&mut dice, &dir),
                1 => {
                    let (id, lines) = some_talk(&mut dice);
                    let path = root.join(format!("projects/-p/{id}.jsonl"));
                    fs::write(path, lines).unwrap();
                }
                _ => {
                    let at = dice.below(u32::try_from(edges.len()).unwrap());
                    edges[at as usize] = some_edge(&mut dice);
                }
            }
        }
        let mut shells: Vec<u32> = (0..6).map(|_| some_pid(&mut dice)).collect();
        shells.extend([0, FIRST + MANY]);
        // Now and then the table cannot be read.
        let table = if look % 50 == 49 { &[][..] } else { &edges };

        let before = found_before(&shells, &dir, table, &args_of);
        let start = reads();
        let folder = Folder::load_with(&dir, &mut files);
        read += reads() - start;
        there += folder.files.len();
        transcripts.start_pass();
        let children = Children::of(table);
        let now = detect_trees(&shells, &folder, &children, args_of, &mut transcripts);
        // `found_before` calls `detect`, which has no process table or ancestry
        // check, so compare conversation choice without the `inner` name flag.
        let without_inner = |found: &Option<Vec<Detection>>| {
            found.as_ref().map(|list| {
                list.iter()
                    .map(|det| match det {
                        Detection::Found(info) => Detection::Found(ClaudeSessionInfo {
                            inner: false,
                            ..info.clone()
                        }),
                        other => other.clone(),
                    })
                    .collect::<Vec<_>>()
            })
        };
        assert_eq!(without_inner(&now), before, "look {look}");
        for found in now.iter().flatten() {
            seen[match found {
                Detection::Found(info) if info.resumed.is_some() => 0,
                Detection::Found(_) => 1,
                Detection::Gone => 2,
                Detection::Unknown => 3,
                Detection::Unsure(_) => 4,
                Detection::Helpers(_) => 5,
            }] += 1;
        }
    }
    assert!(
        seen.iter().all(|n| *n > 10),
        "too little was tried: {seen:?}"
    );
    assert!(read * 2 < there, "read {read} times of {there}");
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn one_map_gives_the_processes_under_every_shell_in_the_order_of_before() {
    let mut dice = Dice(0x303);
    for _ in 0..200 {
        let edges: Vec<(u32, u32)> = (0..50).map(|_| some_edge(&mut dice)).collect();
        let children = Children::of(&edges);
        for root in [0, 1, FIRST + MANY].into_iter().chain(FIRST..FIRST + MANY) {
            assert_eq!(
                children.under(root),
                under_before(root, &edges),
                "{edges:?}"
            );
        }
    }
}

/// A child that is ended and waited for when the test is over.
struct Ended(Child);

impl Drop for Ended {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn child(program: &str, args: &[&str]) -> Ended {
    let mut command = Command::new(program);
    let command = command.args(args).stdin(Stdio::null());
    Ended(command.stdout(Stdio::null()).spawn().unwrap())
}

#[test]
fn a_kept_file_of_an_earlier_process_counts_once_that_process_is_gone() {
    let root = scratch("earlier");
    let dir = root.join("sessions");
    let mut other = child("/bin/sleep", &["60"]);
    let pid = other.0.id();
    let path = dir.join(format!("{pid}.json"));
    let body = r#"{"sessionId":"sess-a","procStart":"Thu Jan  1 10:00:00 2026"}"#;
    fs::write(&path, body).unwrap();
    let then = SystemTime::now() - Duration::from_secs(60);
    let file = File::options().write(true).open(&path).unwrap();
    file.set_modified(then).unwrap();
    let mut files = Files::default();
    let mut look = || {
        let folder = Folder::load_with(&dir, &mut files);
        let children = Children::of(&[(pid, 1)]);
        let mut transcripts = Transcripts::default();
        let found = detect_trees(&[pid], &folder, &children, |_| Vec::new(), &mut transcripts);
        (
            found,
            found_before(&[pid], &dir, &[(pid, 1)], &|_| Vec::new()),
        )
    };
    let (now, before) = look();
    assert_eq!(
        before,
        Some(vec![Detection::Gone]),
        "it was left by another"
    );
    assert_eq!(now, before);
    other.0.kill().unwrap();
    other.0.wait().unwrap();
    let (now, before) = look();
    assert!(matches!(before.as_deref(), Some([Detection::Found(_)])));
    assert_eq!(now, before);
    fs::remove_dir_all(&root).unwrap();
}

#[test]
fn one_call_gives_the_processes_that_single_questions_give() {
    // Ended and not waited for: neither way gives it.
    let ended = child("/usr/bin/true", &[]);
    let runs = child("/bin/sleep", &["60"]);
    let me = std::process::id();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while one_by_one().contains(&(ended.0.id(), me)) {
        assert!(std::time::Instant::now() < deadline, "it does not end");
        std::thread::sleep(Duration::from_millis(10));
    }
    let first = one_by_one();
    let table = process_table().expect("the call gives nothing");
    let last: HashSet<_> = one_by_one().into_iter().collect();
    let all: HashSet<_> = table.iter().copied().collect();
    assert_eq!(all.len(), table.len(), "a process is there twice");
    assert!(all.contains(&(runs.0.id(), me)));
    assert!(!table.iter().any(|(pid, _)| *pid == ended.0.id()));
    // What was there before and after was there in between.
    let stayed: Vec<_> = first.iter().filter(|pair| last.contains(pair)).collect();
    assert!(stayed.len() > 2);
    for pair in &stayed {
        assert!(all.contains(pair), "{pair:?} is missing");
    }
    // And nothing more: what only the call has came or went meanwhile. One that
    // did both in so short a time is in neither list, so there are some tries.
    let same = (0..50).any(|_| {
        let mut asked: HashSet<_> = one_by_one().into_iter().collect();
        let table = process_table().unwrap();
        asked.extend(one_by_one());
        table.iter().all(|pair| asked.contains(pair))
    });
    assert!(same, "the call always gives more");
}

/// A child whose exit waits until somebody reads what it wrote, and the
/// terminal that nobody reads.
fn exits_slowly() -> (Ended, File) {
    let (mut master, mut slave) = (0, 0);
    let none = std::ptr::null_mut::<libc::c_void>();
    // SAFETY: the pointers are to two locals, and null asks for no name.
    let made = unsafe {
        libc::openpty(
            &mut master,
            &mut slave,
            none.cast(),
            none.cast(),
            none.cast(),
        )
    };
    assert_eq!(made, 0);
    // The child must be the only one that has the terminal, also when another
    // test starts a program now.
    for end in [master, slave] {
        // SAFETY: the descriptor was just opened.
        assert_eq!(
            unsafe { libc::fcntl(end, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
    }
    // SAFETY: both were just opened and have no other owner.
    let (master, slave) = unsafe { (File::from_raw_fd(master), File::from_raw_fd(slave)) };
    let mut command = Command::new("/bin/echo");
    command.arg("x".repeat(500)).stdin(Stdio::null());
    let child = Ended(command.stdout(slave).spawn().unwrap());
    (child, master)
}

/// A process that has begun to exit does not answer a question any more. Its
/// id can be that of an old session file.
#[test]
fn a_process_that_is_exiting_is_not_in_the_table() {
    let me = std::process::id();
    // A program that another test starts can get the terminal all the same.
    let tried = (0..20).any(|_| {
        let (mut child, _unread) = exits_slowly();
        let pid = child.0.id();
        let mut tried = false;
        loop {
            let answers = process_start(pid).is_some();
            let table = process_table().unwrap();
            if child.0.try_wait().unwrap().is_some() {
                return tried;
            }
            if !answers {
                tried = true;
                assert!(!table.contains(&(pid, me)), "it is exiting");
            }
        }
    });
    assert!(tried, "its exit was always too quick");
}

#[test]
fn without_the_table_the_processes_are_asked_one_by_one() {
    let me = std::process::id();
    let is_me = |(pid, _): &(u32, u32)| *pid == me;
    assert!(list_from(None).iter().any(is_me));
    assert_eq!(list_from(Some(vec![(7, 1)])), [(7, 1)]);
}

/// An answer of the kernel with these processes: id, parent, user, state.
fn answer(of: &[(i32, i32, u32, u8)]) -> Vec<u8> {
    let mut bytes = vec![0; of.len() * 648];
    for (one, (pid, ppid, uid, state)) in bytes.as_chunks_mut::<648>().0.iter_mut().zip(of) {
        one[36] = *state;
        one[40..44].copy_from_slice(&pid.to_ne_bytes());
        one[420..424].copy_from_slice(&uid.to_ne_bytes());
        one[560..564].copy_from_slice(&ppid.to_ne_bytes());
    }
    bytes
}

#[test]
fn an_answer_that_does_not_look_right_is_not_used() {
    let not_asked = |pid: u32| -> bool { panic!("{pid} has no mark") };
    const RUNS: u8 = 2;
    const ENDED: u8 = 5;
    let me = Asker {
        pid: 70,
        ppid: 60,
        uid: 501,
    };
    let own = (70, 60, 501, RUNS);
    let good = answer(&[(0, 0, 0, RUNS), (60, 1, 501, RUNS), own]);
    assert_eq!(pairs(&good, &me, not_asked), Some(vec![(60, 1), (70, 60)]));
    let some = [
        (60, 1, 0, RUNS),
        (61, 60, 501, ENDED),
        (62, 1, 502, RUNS),
        own,
    ];
    let only_own = Some(vec![(70, 60)]);
    assert_eq!(
        pairs(&answer(&some), &me, not_asked),
        only_own,
        "others and ended ones"
    );
    let root = Asker { uid: 0, ..me };
    let all = pairs(
        &answer(&[(60, 1, 501, RUNS), (70, 60, 0, RUNS)]),
        &root,
        not_asked,
    );
    assert_eq!(all, Some(vec![(60, 1), (70, 60)]), "root sees all users");

    // The other flag says that it has a terminal.
    let mut exits = answer(&[(61, 60, 501, RUNS), own]);
    exits[32..36].copy_from_slice(&0x2004_u32.to_ne_bytes());
    assert_eq!(pairs(&exits, &me, |_| false), only_own, "it is exiting");
    // The mark comes a little before a question finds it no more.
    let both = Some(vec![(61, 60), (70, 60)]);
    assert_eq!(
        pairs(&exits, &me, |pid| pid == 61),
        both,
        "it still answers"
    );
    exits[32..36].copy_from_slice(&0x0004_u32.to_ne_bytes());
    assert_eq!(pairs(&exits, &me, not_asked), both, "it only runs");

    assert_eq!(pairs(&[], &me, not_asked), None);
    assert_eq!(
        pairs(&good[..good.len() - 4], &me, not_asked),
        None,
        "another size"
    );
    assert_eq!(
        pairs(&answer(&[(60, 1, 501, RUNS)]), &me, not_asked),
        None,
        "without me"
    );
    assert_eq!(
        pairs(&answer(&[(70, 61, 501, RUNS)]), &me, not_asked),
        None,
        "parent"
    );
    assert_eq!(
        pairs(&answer(&[(70, 60, 502, RUNS)]), &me, not_asked),
        None,
        "user"
    );
}

/// Run it by name, with `--ignored --nocapture`. With the processes of this Mac
/// and 130 of them as the shells of tabs, each with a session file.
#[test]
#[ignore = "prints numbers, checks nothing"]
fn the_cost_of_a_look() {
    let root = scratch("cost");
    let dir = root.join("sessions");
    let shells: Vec<u32> = one_by_one().iter().map(|(pid, _)| *pid).take(130).collect();
    let then = SystemTime::now() - Duration::from_secs(60);
    for pid in &shells {
        let path = dir.join(format!("{pid}.json"));
        fs::write(&path, some_file(&mut Dice(u64::from(*pid)), *pid)).unwrap();
        let file = File::options().write(true).open(&path).unwrap();
        file.set_modified(then).unwrap();
    }
    let no_args = |_: u32| Vec::new();
    let mut files = Files::default();
    let (mut transcripts, mut old_transcripts) = (Transcripts::default(), Transcripts::default());
    let mut before = || {
        let folder = Folder::load(&dir);
        let edges = one_by_one();
        old_transcripts.start_pass();
        for shell in &shells {
            detect(
                &folder,
                &descendants_bfs(*shell, &edges),
                &no_args,
                &mut old_transcripts,
            );
        }
    };
    let mut now = || {
        let folder = Folder::load_with(&dir, &mut files);
        let children = Children::of(&list_pid_ppid());
        transcripts.start_pass();
        detect_trees(&shells, &folder, &children, no_args, &mut transcripts);
    };
    let took = |look: &mut dyn FnMut()| {
        let start = std::time::Instant::now();
        look();
        start.elapsed()
    };
    let (mut old, mut new) = (Vec::new(), Vec::new());
    for _ in 0..40 {
        old.push(took(&mut before));
        new.push(took(&mut now));
    }
    for (name, times) in [("before", &mut old), ("now", &mut new)] {
        times.sort_unstable();
        println!("{name}: median {:?}, most {:?}", times[20], times[39]);
    }
    println!("{} processes", list_pid_ppid().len());
    fs::remove_dir_all(&root).unwrap();
}
