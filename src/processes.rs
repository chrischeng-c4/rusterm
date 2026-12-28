//! The processes of each tab, for the Processes page of the Inspector
//! (`docs/inspector.md`, section 3.1).
//!
//! The process tree walk belongs to the sampler (`sys_metrics`). This module
//! takes the walk's result and turns it into one [`TabProcesses`] per tab.
//! Command text and listening ports are read from the kernel only for the one
//! tab on the Processes page, through [`Probe`]. A process is identified by its
//! pid and its start time, because a pid can be used again.

use std::collections::{HashMap, HashSet};
use std::ffi::c_int;
use std::mem::size_of;

use crate::sys_metrics::{ProcSample, ProcTree};

/// What hides a secret in a command text.
pub(crate) const MASK: &str = "••••••";
/// The most characters of one command text, the ellipsis included.
pub(crate) const COMMAND_LIMIT: usize = 512;

/// Where a row comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowOrigin {
    /// In the process tree of the tab now.
    InTree,
    /// Left the tree of the tab, and has not ended yet.
    Detached,
    /// A command that rush runs for the tab.
    RushRun,
}

/// One process of a tab.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ProcessRow {
    pub pid: u32,
    pub ppid: u32,
    /// Empty while the tab is not on the page, or when the arguments cannot be
    /// read. Secrets are hidden here, before the text is stored.
    pub command: String,
    /// Kernel start time in Unix microseconds. With the pid, it identifies the process.
    pub started_us: u64,
    pub cpu_pct: f32,
    pub rss_bytes: u64,
    /// TCP ports in LISTEN state. Empty while the tab is not on the page.
    pub ports: Vec<u16>,
    pub origin: RowOrigin,
}

/// The rows of one tab.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct TabProcesses {
    /// `RUSTERM_TAB_ID`, not the session number.
    pub tab_id: String,
    /// Whether command text and ports were read in this refresh.
    pub detailed: bool,
    pub rows: Vec<ProcessRow>,
}

/// The shell process of a tab, the root of its tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TabRoot {
    pub tab_id: String,
    pub pid: u32,
}

/// A process that rush runs for a tab, marked by pid and start time. Rush does
/// not report its text (rush issue 93 may add the mark later). Nothing creates
/// these yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RushMark {
    pub pid: u32,
    pub started_us: u64,
}

/// What the sampler is asked to track: the tabs, the one tab whose command
/// text and ports are read (the Processes page), and the rush marks.
#[derive(Clone, Debug, Default)]
pub(crate) struct ProcessRequest {
    pub roots: Vec<TabRoot>,
    pub detail_tab: Option<String>,
    pub marks: Vec<RushMark>,
}

/// What the kernel gives for one process: the arguments, and the listening
/// TCP ports. Behind a trait, so the tests can count the calls.
pub(crate) trait Probe {
    /// The arguments of `pid` (`argv`), without the environment. `None` when
    /// the process cannot be read (another user, or it has ended).
    fn arguments(&mut self, pid: u32) -> Option<Vec<Vec<u8>>>;
    /// The TCP ports of `pid` in LISTEN state. Empty when it cannot be read.
    fn listen_ports(&mut self, pid: u32) -> Vec<u16>;
}

/// The input of one tick of the sampler.
pub(crate) struct Input<'a> {
    pub roots: &'a [TabRoot],
    pub procs: &'a [ProcSample],
    /// Cumulative CPU time of each pid at the previous tick, in nanoseconds.
    pub prev_cpu: &'a HashMap<u32, u64>,
    pub elapsed_ns: u64,
    /// The one tab whose command text and ports are read this tick.
    pub detail_tab: Option<&'a str>,
    pub marks: &'a [RushMark],
}

/// Keeps, for each tab, the processes seen in its tree until they end.
#[derive(Default)]
pub(crate) struct Tracker {
    /// Per tab: the (pid, start time) of each process seen in its tree or in a
    /// tree started by a detached process, and not yet ended.
    seen: HashMap<String, HashSet<(u32, u64)>>,
    /// Per tab: the shell pid and its start time, as first seen. A shell pid used
    /// again with another start time is another process, and its tree is not the
    /// tab's. A new shell pid replaces the old one.
    shell: HashMap<String, (u32, u64)>,
}

impl Tracker {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// The processes that the next [`Self::update`] with these can show: the
    /// trees of the shells, of what left them, and what those started.
    pub(crate) fn wanted(&self, tree: &ProcTree<'_>, roots: &[TabRoot]) -> HashSet<u32> {
        let mut wanted = HashSet::new();
        for root in roots {
            wanted.extend(tree.descendants(root.pid));
            for &(pid, started) in self.seen.get(&root.tab_id).into_iter().flatten() {
                let alive = tree.get(pid).is_some_and(|s| s.started_us == started);
                if alive && !wanted.contains(&pid) {
                    wanted.extend(tree.descendants(pid));
                }
            }
        }
        wanted
    }

    /// Notes what is in the tree of each tab now, without the rows. Only a
    /// look that sees a process below the shell makes it part of the tab, so
    /// this is done also at a tick at which no numbers are wanted.
    pub(crate) fn follow(&mut self, procs: &[ProcSample], roots: &[TabRoot]) {
        let tree = ProcTree::new(procs);
        self.forget_closed(roots);
        for root in roots {
            self.follow_tab(&tree, root);
        }
    }

    fn forget_closed(&mut self, roots: &[TabRoot]) {
        self.seen
            .retain(|tab, _| roots.iter().any(|root| &root.tab_id == tab));
        self.shell
            .retain(|tab, _| roots.iter().any(|root| &root.tab_id == tab));
    }

    /// Returns what is below the shell of the tab now.
    fn follow_tab(&mut self, tree: &ProcTree<'_>, root: &TabRoot) -> HashSet<(u32, u64)> {
        let alive = |pid: u32, started: u64| tree.get(pid).is_some_and(|s| s.started_us == started);
        let seen = self.seen.entry(root.tab_id.clone()).or_default();
        // Dead keys go first: a pid that ended and was used again must not be
        // walked as the old process.
        seen.retain(|&(pid, started)| alive(pid, started));
        let shell = tree.get(root.pid).and_then(|sample| {
            let known = self
                .shell
                .entry(root.tab_id.clone())
                .or_insert((root.pid, sample.started_us));
            if known.0 != root.pid {
                *known = (root.pid, sample.started_us);
            }
            (known.1 == sample.started_us).then_some(root.pid)
        });
        let mut in_tree = HashSet::new();
        if let Some(shell) = shell {
            for pid in tree.descendants(shell) {
                if let Some(sample) = tree.get(pid) {
                    in_tree.insert((sample.pid, sample.started_us));
                }
            }
        }
        seen.extend(in_tree.iter().copied());
        // Walk again from the processes that left the tree: what they start
        // later is part of the tab too.
        let detached: Vec<(u32, u64)> = seen.iter().copied().collect();
        for (pid, _) in detached {
            for below in tree.descendants(pid) {
                if let Some(sample) = tree.get(below) {
                    seen.insert((sample.pid, sample.started_us));
                }
            }
        }
        in_tree
    }

    /// One refresh: the rows of every tab in `input.roots`.
    pub(crate) fn update(&mut self, input: Input<'_>, probe: &mut dyn Probe) -> Vec<TabProcesses> {
        let tree = ProcTree::new(input.procs);
        self.forget_closed(input.roots);
        let mut out = Vec::with_capacity(input.roots.len());
        for root in input.roots {
            let in_tree = self.follow_tab(&tree, root);
            let seen = &self.seen[&root.tab_id];

            let on_page = input.detail_tab == Some(root.tab_id.as_str());
            let mut rows: Vec<ProcessRow> = seen
                .iter()
                .filter_map(|&(pid, started)| {
                    let sample = tree.get(pid)?;
                    let key = (pid, started);
                    let mut origin = if in_tree.contains(&key) {
                        RowOrigin::InTree
                    } else {
                        RowOrigin::Detached
                    };
                    if input
                        .marks
                        .iter()
                        .any(|m| m.pid == pid && m.started_us == started)
                        && origin == RowOrigin::InTree
                    {
                        origin = RowOrigin::RushRun;
                    }
                    let (mut command, mut ports) = (String::new(), Vec::new());
                    if on_page {
                        if let Some(argv) = probe.arguments(pid) {
                            let words = lossy_words(&argv);
                            match rush_arguments(&words) {
                                Some(rest) => {
                                    // One that left the tree stays detached.
                                    if origin == RowOrigin::InTree {
                                        origin = RowOrigin::RushRun;
                                    }
                                    let mut rest = rest;
                                    if is_rush_script(&words) {
                                        if let Some(script) = rest.first_mut() {
                                            *script = file_name(script).to_owned();
                                        }
                                    }
                                    command = masked_command(&rest);
                                }
                                None => command = command_text(&argv),
                            }
                        }
                        ports = probe.listen_ports(pid);
                    }
                    let cpu_pct = match input.prev_cpu.get(&pid) {
                        Some(&prev) if input.elapsed_ns > 0 => {
                            let delta = sample.cpu_time_ns.saturating_sub(prev);
                            (delta as f64 / input.elapsed_ns as f64 * 100.0) as f32
                        }
                        _ => 0.0,
                    };
                    Some(ProcessRow {
                        pid,
                        ppid: sample.ppid,
                        command,
                        started_us: started,
                        cpu_pct,
                        rss_bytes: sample.rss_bytes,
                        ports,
                        origin,
                    })
                })
                .collect();
            rows.sort_by_key(|row| row.pid);
            out.push(TabProcesses {
                tab_id: root.tab_id.clone(),
                detailed: input.detail_tab == Some(root.tab_id.as_str()),
                rows,
            });
        }
        out
    }
}

/// The arguments as text. Bytes that are not UTF-8 become U+FFFD.
fn lossy_words(argv: &[Vec<u8>]) -> Vec<String> {
    argv.iter()
        .map(|arg| String::from_utf8_lossy(arg).into_owned())
        .collect()
}

/// The text of a command: each argument masked in turn, joined by spaces, and
/// cut to [`COMMAND_LIMIT`] characters.
fn masked_command<S: AsRef<str>>(args: &[S]) -> String {
    let mut masker = Masker::default();
    let joined: Vec<String> = args.iter().map(|arg| masker.arg(arg.as_ref())).collect();
    let text = joined.join(" ");
    if text.chars().count() > COMMAND_LIMIT {
        let mut cut: String = text.chars().take(COMMAND_LIMIT - 1).collect();
        cut.push('…');
        cut
    } else {
        text
    }
}

/// The text of a command from its raw arguments, with the program shown by its
/// file name. See [`masked_command`].
pub(crate) fn command_text(argv: &[Vec<u8>]) -> String {
    let mut words = lossy_words(argv);
    if let Some(program) = words.first_mut() {
        *program = file_name(program).to_owned();
    }
    masked_command(&words)
}

/// The file name of `program` when it is a path to a program, otherwise all of
/// it. A process can write a title over its own name (`nginx: master …`), so a
/// relative path with spaces or `=` and a text with `://` stay as they are.
fn file_name(program: &str) -> &str {
    let path = program.starts_with(['/', '.'])
        || !program.contains(|c: char| c.is_whitespace() || c == '=');
    if !path || program.contains("://") {
        return program;
    }
    match program.rsplit_once('/') {
        Some((_, name)) if !matches!(name, "" | "." | "..") => name,
        _ => program,
    }
}

/// Hides secrets in one command line, best effort (`docs/inspector.md`, 3.1.3).
#[cfg(test)]
pub(crate) fn mask_secrets(text: &str) -> String {
    Masker::default().arg(text)
}

/// A name that holds a secret: a word of it is a secret word, or its last part
/// is `key`, `pwd` or `pat`.
fn is_secret_name(name: &str) -> bool {
    const WORDS: [&str; 9] = [
        "token",
        "password",
        "passwd",
        "secret",
        "apikey",
        "api-key",
        "api_key",
        "credential",
        "auth",
    ];
    let lower = name.trim_start_matches('-').to_ascii_lowercase();
    if WORDS.iter().any(|word| lower.contains(word)) {
        return true;
    }
    lower
        .rsplit(['_', '-', '.'])
        .next()
        .is_some_and(|last| matches!(last, "key" | "pwd" | "pat"))
}

/// A value that is a key by its form, whatever its name.
fn is_key_like(core: &str) -> bool {
    const PREFIXES: [&str; 9] = [
        "ghp_",
        "gho_",
        "ghs_",
        "ghu_",
        "github_pat_",
        "glpat-",
        "sk-",
        "xoxb-",
        "xoxp-",
    ];
    PREFIXES.iter().any(|prefix| core.starts_with(prefix))
        || (core.starts_with("AKIA")
            && core.len() >= 16
            && core
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
        || (core.starts_with("eyJ") && core.matches('.').count() >= 2)
}

/// `scheme://user:password@host` becomes `scheme://user:••••••@host`, and a user
/// part without a colon is hidden whole: `scheme://token@host`.
fn mask_url_credentials(word: &str) -> String {
    let Some(at_scheme) = word.find("://") else {
        return word.to_owned();
    };
    let start = at_scheme + 3;
    let rest = &word[start..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let Some(at) = authority.rfind('@') else {
        return word.to_owned();
    };
    let userinfo = &authority[..at];
    let keep = userinfo.find(':').map_or(0, |colon| colon + 1);
    format!(
        "{}{}{}{}",
        &word[..start],
        &userinfo[..keep],
        MASK,
        &word[start + at..]
    )
}

fn is_name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-' | b'.')
}

/// Where the value that starts at `start` ends. A quoted value runs to its
/// closing quote; any other value ends at white space or a separator.
fn value_end(word: &str, start: usize) -> usize {
    let rest = &word[start..];
    if let Some(quote) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') {
        return match rest[1..].find(quote) {
            Some(at) => start + 1 + at + 1,
            None => word.len(),
        };
    }
    let end = rest
        .find(|c: char| {
            c.is_whitespace() || matches!(c, ';' | '&' | '|' | ')' | '"' | '\'' | ',' | '}' | ']')
        })
        .unwrap_or(rest.len());
    start + end
}

/// The end of a word's content: a word that is quoted at both ends keeps its
/// closing quote outside the scope.
fn quoted_scope_end(word: &str) -> usize {
    match word.chars().next() {
        Some(q) if (q == '"' || q == '\'') && word.len() > 1 && word.ends_with(q) => word.len() - 1,
        _ => word.len(),
    }
}

/// Hides the value of every `=` whose name is a secret name, and every value
/// that is a key by its form. Each `=` counts, not only the first one:
/// `--env=TOKEN=x` and `A=1;TOKEN=x` both hide `x`.
fn mask_assignments(word: &str) -> String {
    let scope = &word[..quoted_scope_end(word)];
    let bytes = scope.as_bytes();
    let mut out = String::with_capacity(word.len());
    let mut copied = 0;
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'=' {
            let mut begin = at;
            while begin > 0 && is_name_byte(bytes[begin - 1]) {
                begin -= 1;
            }
            let name = &scope[begin..at];
            let value = at + 1;
            let end = value_end(scope, value);
            let value_text = scope[value..end].trim_start_matches(['"', '\'']);
            let secret = (!name.is_empty() && is_secret_name(name)) || is_key_like(value_text);
            if secret && end > value {
                out.push_str(&word[copied..value]);
                out.push_str(MASK);
                copied = end;
                at = end;
                continue;
            }
        }
        at += 1;
    }
    out.push_str(&word[copied..]);
    out
}

/// Hides the value of each `"name":` in JSON whose name is a secret name.
fn mask_json_values(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let len = chars.len();
    let mut out = String::with_capacity(text.len());
    let mut at = 0;
    while at < len {
        if chars[at] == '"' {
            if let Some(close) = chars[at + 1..]
                .iter()
                .position(|&c| c == '"')
                .map(|p| at + 1 + p)
            {
                let name: String = chars[at + 1..close].iter().collect();
                let mut colon = close + 1;
                while colon < len && chars[colon] == ' ' {
                    colon += 1;
                }
                if colon < len
                    && chars[colon] == ':'
                    && !name.contains(char::is_whitespace)
                    && is_secret_name(&name)
                {
                    out.extend(&chars[at..=colon]);
                    let mut value = colon + 1;
                    while value < len && chars[value] == ' ' {
                        value += 1;
                    }
                    let end = match chars.get(value) {
                        Some(&q) if q == '"' || q == '\'' => chars[value + 1..]
                            .iter()
                            .position(|&c| c == q)
                            .map_or(len, |p| value + 1 + p + 1),
                        _ => chars[value..]
                            .iter()
                            .position(|&c| matches!(c, ',' | '}' | ']' | ' '))
                            .map_or(len, |p| value + p),
                    };
                    if end > value {
                        out.push_str(MASK);
                    }
                    at = end;
                    continue;
                }
            }
        }
        out.push(chars[at]);
        at += 1;
    }
    out
}

/// Splits a command line into words. White space outside quotes separates them;
/// each piece says whether it is white space. A quote that never closes is an
/// ordinary character, so `echo don't; cmd --token x` keeps its words apart.
fn words(text: &str) -> Vec<(bool, &str)> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut quote: Option<char> = None;
    let mut run: Option<bool> = None;
    for (at, c) in text.char_indices() {
        let space = quote.is_none() && c.is_whitespace();
        match run {
            None => run = Some(space),
            Some(prev) if prev != space => {
                out.push((prev, &text[start..at]));
                start = at;
                run = Some(space);
            }
            Some(_) => {}
        }
        match quote {
            None if (c == '"' || c == '\'') && text[at + 1..].contains(c) => quote = Some(c),
            Some(q) if c == q => quote = None,
            _ => {}
        }
    }
    if let Some(prev) = run {
        out.push((prev, &text[start..]));
    }
    out
}

/// How deep a quoted word is masked by its own words. Deeper, the whole word is
/// hidden.
const MAX_QUOTE_DEPTH: usize = 4;

/// Masks a command as its arguments come. The state carries from one argument to
/// the next: a secret option hides the argument after it, and `Authorization:`
/// or `Cookie:` hides the rest of the command (best effort, more than needed).
#[derive(Default)]
struct Masker {
    /// The next word, or the next argument, is a secret value.
    expect_value: bool,
    /// Everything from here on is hidden.
    rest: bool,
    /// How many quoted words the current word is inside.
    depth: usize,
}

impl Masker {
    /// One argument. Control characters become spaces, so a line break separates
    /// words and does not join them.
    fn arg(&mut self, arg: &str) -> String {
        let text: String = arg
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        if self.rest {
            return MASK.to_owned();
        }
        if self.expect_value {
            self.expect_value = false;
            return MASK.to_owned();
        }
        self.line(&text)
    }

    fn line(&mut self, text: &str) -> String {
        let text = mask_json_values(text);
        let mut out = String::with_capacity(text.len());
        for (is_space, piece) in words(&text) {
            if is_space {
                out.push_str(piece);
            } else {
                out.push_str(&self.word(piece));
            }
        }
        out
    }

    fn word(&mut self, word: &str) -> String {
        if self.rest {
            return MASK.to_owned();
        }
        if self.expect_value {
            self.expect_value = false;
            return MASK.to_owned();
        }
        let quoted = word.starts_with(['"', '\'']);
        let core = word.trim_start_matches(['"', '\'', '(']);
        let lead = &word[..word.len() - core.len()];
        let lower = core.to_ascii_lowercase();
        if is_key_like(core) {
            return MASK.to_owned();
        }
        if !quoted {
            if lower == "authorization:" || lower == "cookie:" {
                self.rest = true;
                return word.to_owned();
            }
            if lower == "bearer" || lower == "basic" || lower == "-u" || lower == "--user" {
                self.expect_value = true;
                return word.to_owned();
            }
            if let Some(name) = lower.strip_suffix(':') {
                if is_secret_name(name) {
                    self.expect_value = true;
                    return word.to_owned();
                }
            }
            if core.starts_with("-u") && !core.starts_with("--") {
                // `-uuser:x`: curl takes the value attached to -u.
                return format!("{lead}-u{MASK}");
            }
            if core.starts_with('-') && !core.contains('=') && is_secret_name(core) {
                self.expect_value = true;
                return word.to_owned();
            }
        }
        for header in ["authorization:", "cookie:"] {
            if let Some(at) = lower.find(header) {
                // A header inside a word: only the rest of this word is hidden.
                let end = at + header.len();
                let tail = &word[end..];
                let closing = if tail.ends_with(['"', '\'']) {
                    &tail[tail.len() - 1..]
                } else {
                    ""
                };
                return format!("{}{MASK}{closing}", &word[..end]);
            }
        }
        if quoted {
            // The content of a quoted word is masked by its own words.
            if self.depth >= MAX_QUOTE_DEPTH {
                return MASK.to_owned();
            }
            let q = word.chars().next().unwrap_or('"');
            let assigned = mask_assignments(word);
            let closed =
                assigned.len() > 1 && assigned.ends_with(q) && word.len() > 1 && word.ends_with(q);
            let inner_end = if closed {
                assigned.len() - 1
            } else {
                assigned.len()
            };
            let inner = &assigned[1..inner_end];
            self.depth += 1;
            let body = self.line(inner);
            self.depth -= 1;
            let close = if closed { q.to_string() } else { String::new() };
            return format!("{q}{body}{close}");
        }
        mask_assignments(&mask_url_credentials(word))
    }
}

/// The arguments of a rush command: the words after the program name and the
/// mode flag. `None` for a process that is not rush, and for an interactive rush.
pub(crate) fn rush_arguments(argv: &[String]) -> Option<Vec<String>> {
    let first = argv.first()?;
    let name = first.rsplit('/').next().unwrap_or(first);
    match name {
        "rush-agent" => {
            let rest = &argv[1..];
            let rest = match rest.first().map(String::as_str) {
                Some("-c" | "--agent-prefix") => &rest[1..],
                _ => rest,
            };
            Some(rest.to_vec())
        }
        "rush" => match argv.get(1).map(String::as_str) {
            None => None,
            Some("-c" | "--agent-prefix") => Some(argv[2..].to_vec()),
            Some(flag) if flag.starts_with('-') => None,
            Some(_) => Some(argv[1..].to_vec()),
        },
        _ => None,
    }
}

/// Whether rush runs a script file, so that its first argument after the name
/// is a path and not a shell line.
fn is_rush_script(argv: &[String]) -> bool {
    let name = argv.first().map(|first| file_name(first));
    name == Some("rush") && argv.get(1).is_some_and(|arg| !arg.starts_with('-'))
}

/// Most arguments that a process may have. More than this is not a real command.
const MAX_ARGS: usize = 4096;

/// The arguments of a `KERN_PROCARGS2` buffer: the argument count, the exec
/// path, the NUL padding, then the arguments, then the environment. Only the
/// arguments are read.
///
/// The arguments start at `4 + round_up(exec_end - 4, 8)`, where `exec_end` is
/// the offset after the exec path's NUL. That was measured on macOS (2026-12-19)
/// for four exec path lengths, including an empty argv[0]. Only NUL bytes may lie
/// between the exec path and the arguments; anything else returns `None`, so an
/// empty argv[0] can never shift the arguments into the environment.
pub(crate) fn parse_procargs(buf: &[u8]) -> Option<Vec<Vec<u8>>> {
    let count = i32::from_ne_bytes(buf.get(0..4)?.try_into().ok()?);
    let count = usize::try_from(count).ok()?;
    if count > MAX_ARGS {
        return None;
    }
    if count == 0 {
        return Some(Vec::new());
    }
    let exec_end = 4 + buf.get(4..)?.iter().position(|&b| b == 0)? + 1;
    let argv_start = 4 + (exec_end - 4).next_multiple_of(8);
    if buf.get(exec_end..argv_start)?.iter().any(|&b| b != 0) {
        return None;
    }
    let mut at = argv_start;
    let mut out = Vec::with_capacity(count);
    for _ in 0..count {
        let len = buf.get(at..)?.iter().position(|&b| b == 0)?;
        out.push(buf[at..at + len].to_vec());
        at += len + 1;
    }
    Some(out)
}

// Offsets in `struct socket_fdinfo` (sys/proc_info.h, macOS): the file info
// of 24 bytes comes first, then `socket_info`. The TCP fields are in
// `soi_proto`, which starts at 240 in `socket_info`; the TCP state comes after
// the 80-byte `in_sockinfo` in `tcp_sockinfo`.
const SOCKET_INFO_AT: usize = 24;
const SOI_PROTOCOL_AT: usize = SOCKET_INFO_AT + 156;
const SOI_KIND_AT: usize = SOCKET_INFO_AT + 232;
const TCP_LPORT_AT: usize = SOCKET_INFO_AT + 240 + 4;
const TCP_STATE_AT: usize = SOCKET_INFO_AT + 240 + 80;
const SOCKINFO_TCP: i32 = 2;
const IPPROTO_TCP: i32 = 6;
const TCPS_LISTEN: i32 = 1;

/// The local port of a `socket_fdinfo` buffer, when it is a TCP socket in
/// LISTEN state. `None` otherwise, and for a short buffer.
pub(crate) fn parse_listen_port(buf: &[u8]) -> Option<u16> {
    let int_at = |at: usize| -> Option<i32> {
        Some(i32::from_ne_bytes(buf.get(at..at + 4)?.try_into().ok()?))
    };
    if int_at(SOI_KIND_AT)? != SOCKINFO_TCP || int_at(SOI_PROTOCOL_AT)? != IPPROTO_TCP {
        return None;
    }
    if int_at(TCP_STATE_AT)? != TCPS_LISTEN {
        return None;
    }
    // The port is in network byte order, in the low 16 bits of an int.
    let raw = u32::from_ne_bytes(buf.get(TCP_LPORT_AT..TCP_LPORT_AT + 4)?.try_into().ok()?);
    let port = u16::from_be((raw & 0xffff) as u16);
    (port != 0).then_some(port)
}

/// Reads of the macOS kernel for other processes: `sysctl` for the arguments,
/// `proc_pidinfo` and `proc_pidfdinfo` for the sockets.
#[derive(Default)]
pub(crate) struct MacProbe;

/// The largest argument buffer read. The kernel's `ARG_MAX` is far below this.
const MAX_PROCARGS: usize = 1024 * 1024;
const PROC_PIDLISTFDS: c_int = 1;
const PROC_PIDFDSOCKETINFO: c_int = 3;
const PROXY_FDTYPE_SOCKET: u32 = 2;
/// Room for one `socket_fdinfo`, which is about 800 bytes.
const SOCKET_FDINFO_ROOM: usize = 1024;

#[repr(C)]
#[derive(Clone, Copy)]
struct ProcFdInfo {
    proc_fd: i32,
    proc_fdtype: u32,
}

impl Probe for MacProbe {
    fn arguments(&mut self, pid: u32) -> Option<Vec<Vec<u8>>> {
        let pid = c_int::try_from(pid).ok()?;
        let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut len = 0usize;
        // SAFETY: `mib` names three ints; a null buffer asks only for the size.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || len == 0 || len > MAX_PROCARGS {
            return None;
        }
        let mut buf = vec![0u8; len];
        let mut got = len;
        // SAFETY: `buf` has `got` writable bytes, and the kernel writes at most that.
        let rc = unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                3,
                buf.as_mut_ptr().cast(),
                &mut got,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 {
            return None;
        }
        buf.truncate(got.min(len));
        parse_procargs(&buf)
    }

    fn listen_ports(&mut self, pid: u32) -> Vec<u16> {
        let Ok(pid) = c_int::try_from(pid) else {
            return Vec::new();
        };
        let fd_size = size_of::<ProcFdInfo>();
        // SAFETY: a null buffer asks only for the byte count of the fd list.
        let need = unsafe { libc::proc_pidinfo(pid, PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
        if need <= 0 {
            return Vec::new();
        }
        let capacity = (need as usize / fd_size).min(MAX_PROCARGS);
        let mut fds = vec![
            ProcFdInfo {
                proc_fd: 0,
                proc_fdtype: 0
            };
            capacity
        ];
        // SAFETY: `fds` holds `capacity` entries, and the size passed is its byte length.
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                PROC_PIDLISTFDS,
                0,
                fds.as_mut_ptr().cast(),
                (capacity * fd_size) as c_int,
            )
        };
        if got <= 0 {
            return Vec::new();
        }
        let count = (got as usize / fd_size).min(capacity);
        let mut ports = Vec::new();
        for fd in fds[..count]
            .iter()
            .filter(|fd| fd.proc_fdtype == PROXY_FDTYPE_SOCKET)
        {
            let mut buf = vec![0u8; SOCKET_FDINFO_ROOM];
            // SAFETY: `buf` has `SOCKET_FDINFO_ROOM` writable bytes, as passed.
            let written = unsafe {
                libc::proc_pidfdinfo(
                    pid,
                    fd.proc_fd,
                    PROC_PIDFDSOCKETINFO,
                    buf.as_mut_ptr().cast(),
                    SOCKET_FDINFO_ROOM as c_int,
                )
            };
            if written <= 0 {
                continue;
            }
            buf.truncate((written as usize).min(SOCKET_FDINFO_ROOM));
            if let Some(port) = parse_listen_port(&buf) {
                ports.push(port);
            }
        }
        ports.sort_unstable();
        ports.dedup();
        ports
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A probe that answers from tables and counts its calls.
    #[derive(Default)]
    struct Fake {
        args: HashMap<u32, Vec<Vec<u8>>>,
        unreadable: Vec<u32>,
        ports: HashMap<u32, Vec<u16>>,
        arg_calls: usize,
        port_calls: usize,
        seen: Vec<u32>,
    }

    impl Probe for Fake {
        fn arguments(&mut self, pid: u32) -> Option<Vec<Vec<u8>>> {
            self.arg_calls += 1;
            self.seen.push(pid);
            if self.unreadable.contains(&pid) {
                return None;
            }
            self.args.get(&pid).cloned()
        }

        fn listen_ports(&mut self, pid: u32) -> Vec<u16> {
            self.port_calls += 1;
            self.seen.push(pid);
            self.ports.get(&pid).cloned().unwrap_or_default()
        }
    }

    fn proc(pid: u32, ppid: u32, started_us: u64) -> ProcSample {
        ProcSample {
            pid,
            ppid,
            rss_bytes: 1024,
            cpu_time_ns: 0,
            started_us,
        }
    }

    fn root(tab: &str, pid: u32) -> TabRoot {
        TabRoot {
            tab_id: tab.to_owned(),
            pid,
        }
    }

    fn tick(
        tracker: &mut Tracker,
        roots: &[TabRoot],
        procs: &[ProcSample],
        detail: bool,
        probe: &mut Fake,
    ) -> Vec<TabProcesses> {
        let prev = HashMap::new();
        tracker.update(
            Input {
                roots,
                procs,
                prev_cpu: &prev,
                elapsed_ns: 0,
                detail_tab: if detail { Some("tab-a") } else { None },
                marks: &[],
            },
            probe,
        )
    }

    fn rows_of<'a>(out: &'a [TabProcesses], tab: &str) -> &'a [ProcessRow] {
        out.iter()
            .find(|t| t.tab_id == tab)
            .map_or(&[], |t| t.rows.as_slice())
    }

    fn pids(rows: &[ProcessRow]) -> Vec<u32> {
        rows.iter().map(|r| r.pid).collect()
    }

    fn argv(parts: &[&str]) -> Vec<Vec<u8>> {
        parts.iter().map(|p| p.as_bytes().to_vec()).collect()
    }

    // Criterion 1: a command of one tab appears in that tab only.
    #[test]
    fn process_list_scoped_to_tab_id() {
        let procs = [
            proc(100, 1, 10),
            proc(101, 100, 11),
            proc(200, 1, 20),
            proc(201, 200, 21),
        ];
        let roots = [root("tab-a", 100), root("tab-b", 200)];
        let mut tracker = Tracker::new();
        let out = tick(&mut tracker, &roots, &procs, false, &mut Fake::default());
        assert_eq!(pids(rows_of(&out, "tab-a")), vec![100, 101]);
        assert_eq!(pids(rows_of(&out, "tab-b")), vec![200, 201]);
    }

    // Criterion 3: a process that leaves the tree stays under its tab, as detached,
    // until it ends. The walk keeps working while the detail flag is off.
    #[test]
    fn detached_process_remembered_until_exit() {
        let roots = [root("tab-a", 100)];
        let mut tracker = Tracker::new();
        let mut probe = Fake::default();

        let out = tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 100, 11)],
            false,
            &mut probe,
        );
        assert!(rows_of(&out, "tab-a")
            .iter()
            .all(|r| r.origin == RowOrigin::InTree));

        // 101 is reparented to launchd (pid 1): it has left the tree.
        let out = tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 1, 11)],
            false,
            &mut probe,
        );
        let rows = rows_of(&out, "tab-a");
        let detached = rows
            .iter()
            .find(|r| r.pid == 101)
            .expect("101 stays listed");
        assert_eq!(detached.origin, RowOrigin::Detached);

        // The tab shell has ended, but 101 still runs: it stays under the tab.
        let out = tick(&mut tracker, &roots, &[proc(101, 1, 11)], false, &mut probe);
        assert_eq!(pids(rows_of(&out, "tab-a")), vec![101]);
        assert_eq!(rows_of(&out, "tab-a")[0].origin, RowOrigin::Detached);

        // Once 101 ends, it leaves the list.
        let out = tick(&mut tracker, &roots, &[], false, &mut probe);
        assert!(rows_of(&out, "tab-a").is_empty());
    }

    // Criterion 6: an ended process leaves the list at the next refresh, not later.
    #[test]
    fn ended_process_removed_at_next_refresh() {
        let roots = [root("tab-a", 100)];
        let mut tracker = Tracker::new();
        let mut probe = Fake::default();
        let out = tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 100, 11)],
            false,
            &mut probe,
        );
        assert_eq!(pids(rows_of(&out, "tab-a")), vec![100, 101]);
        let out = tick(&mut tracker, &roots, &[proc(100, 1, 10)], false, &mut probe);
        assert_eq!(pids(rows_of(&out, "tab-a")), vec![100]);
    }

    // Criterion 6 with pid reuse: a new process with the old pid is not the old one.
    #[test]
    fn reused_pid_with_new_start_time_is_a_new_row() {
        let roots = [root("tab-a", 100)];
        let mut tracker = Tracker::new();
        let mut probe = Fake::default();
        tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(300, 100, 5)],
            false,
            &mut probe,
        );
        let out = tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(300, 100, 9)],
            false,
            &mut probe,
        );
        let rows = rows_of(&out, "tab-a");
        assert_eq!(rows.len(), 2, "{rows:?}");
        let reused = rows.iter().find(|r| r.pid == 300).expect("300");
        assert_eq!(reused.started_us, 9);
        assert_eq!(reused.origin, RowOrigin::InTree);
    }

    // Criterion 7: with the page closed, no command text and no ports are collected.
    #[test]
    fn no_command_text_collected_while_closed() {
        let roots = [root("tab-a", 100)];
        let procs = [proc(100, 1, 10), proc(101, 100, 11)];
        let mut tracker = Tracker::new();
        let mut probe = Fake::default();
        probe.args.insert(101, argv(&["sleep", "8"]));
        probe.ports.insert(101, vec![8080]);
        for _ in 0..3 {
            let out = tick(&mut tracker, &roots, &procs, false, &mut probe);
            assert!(rows_of(&out, "tab-a")
                .iter()
                .all(|r| r.command.is_empty() && r.ports.is_empty()));
        }
        assert_eq!((probe.arg_calls, probe.port_calls), (0, 0));
    }

    // Criterion 4: a process listening on a TCP port shows the port.
    #[test]
    fn listening_port_shown() {
        let roots = [root("tab-a", 100)];
        let mut tracker = Tracker::new();
        let mut probe = Fake::default();
        probe.ports.insert(101, vec![8080]);
        let out = tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 100, 11)],
            true,
            &mut probe,
        );
        let rows = rows_of(&out, "tab-a");
        assert_eq!(
            rows.iter().find(|r| r.pid == 101).unwrap().ports,
            vec![8080]
        );
        assert!(rows.iter().find(|r| r.pid == 100).unwrap().ports.is_empty());
    }

    // Criterion 2 (changed by hangar:console): rush does not report text, so a
    // command that rush runs shows the text of its arguments, marked as rush.
    #[test]
    fn rush_run_command_text_from_arguments() {
        let cases: &[(&[&str], Option<&str>)] = &[
            (
                &["/usr/local/bin/rush-agent", "echo a; sleep 8"],
                Some("echo a; sleep 8"),
            ),
            (&["rush-agent"], Some("")),
            (&["rush", "-c", "echo a; sleep 8"], Some("echo a; sleep 8")),
            (&["rush", "--agent-prefix", "ls -la"], Some("ls -la")),
            (&["rush", "script.sh"], Some("script.sh")),
            (&["rush"], None),
            (&["rush", "-l"], None),
            (&["/bin/sleep", "8"], None),
        ];
        for (args, want) in cases {
            let owned: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            let got = rush_arguments(&owned).map(|words| words.join(" "));
            assert_eq!(got.as_deref(), *want, "{args:?}");
        }
    }

    #[test]
    fn rush_run_row_is_marked_and_interactive_rush_is_not() {
        let roots = [root("tab-a", 100)];
        let procs = [proc(100, 1, 10), proc(101, 100, 11), proc(102, 100, 12)];
        let mut probe = Fake::default();
        probe.args.insert(100, argv(&["/bin/zsh", "-l"]));
        probe
            .args
            .insert(101, argv(&["rush-agent", "echo a; sleep 8"]));
        probe.args.insert(102, argv(&["/bin/sleep", "8"]));
        let mut tracker = Tracker::new();
        let out = tick(&mut tracker, &roots, &procs, true, &mut probe);
        let rows = rows_of(&out, "tab-a");
        let by = |pid| rows.iter().find(|r| r.pid == pid).unwrap();
        assert_eq!(by(101).origin, RowOrigin::RushRun);
        assert_eq!(by(101).command, "echo a; sleep 8");
        assert_eq!(by(100).origin, RowOrigin::InTree);
        assert_eq!(by(102).origin, RowOrigin::InTree);
        assert_eq!(by(102).command, "sleep 8");
    }

    #[test]
    fn rush_mark_by_pid_and_start_time_marks_a_row() {
        let roots = [root("tab-a", 100)];
        let procs = [proc(100, 1, 10), proc(101, 100, 11)];
        let marks = [RushMark {
            pid: 101,
            started_us: 11,
        }];
        let prev = HashMap::new();
        let mut probe = Fake::default();
        probe.args.insert(101, argv(&["sleep", "8"]));
        let out = Tracker::new().update(
            Input {
                roots: &roots,
                procs: &procs,
                prev_cpu: &prev,
                elapsed_ns: 0,
                detail_tab: Some("tab-a"),
                marks: &marks,
            },
            &mut probe,
        );
        assert_eq!(rows_of(&out, "tab-a")[1].origin, RowOrigin::RushRun);
    }

    // Criterion 5: a token or a password is hidden in every form.
    #[test]
    fn secrets_masked_in_args_and_env() {
        let cases = [
            ("--token abc123", "--token ••••••"),
            ("--password=hunter2", "--password=••••••"),
            ("GITHUB_TOKEN=ghp_x cmd", "GITHUB_TOKEN=•••••• cmd"),
            (
                "https://user:pw@example.com/x",
                "https://user:••••••@example.com/x",
            ),
            (
                "curl -H Authorization: Bearer abc123 https://x",
                "curl -H Authorization: •••••• •••••• ••••••",
            ),
            ("sh -c \"TOKEN=abc cmd\"", "sh -c \"TOKEN=•••••• cmd\""),
            ("--port=8080 PATH=/usr/bin", "--port=8080 PATH=/usr/bin"),
            ("--token", "--token"),
        ];
        for (raw, want) in cases {
            assert_eq!(mask_secrets(raw), want, "{raw}");
        }
    }

    #[test]
    fn secret_in_command_text_hidden_before_storage() {
        let roots = [root("tab-a", 100)];
        let mut probe = Fake::default();
        probe.args.insert(101, argv(&["sh", "-c", "TOKEN=abc cmd"]));
        let mut tracker = Tracker::new();
        let out = tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 100, 11)],
            true,
            &mut probe,
        );
        let row = rows_of(&out, "tab-a")
            .iter()
            .find(|r| r.pid == 101)
            .unwrap();
        assert_eq!(row.command, "sh -c TOKEN=•••••• cmd");
        assert!(!format!("{out:?}").contains("abc"));
    }

    #[test]
    fn command_text_sanitized_limited_and_lossy() {
        assert_eq!(command_text(&argv(&["echo", "a\u{7}b\nc"])), "echo a b c");
        assert_eq!(command_text(&[]), "");
        assert_eq!(
            command_text(&[b"cat".to_vec(), vec![0xff, 0xfe]]),
            "cat \u{FFFD}\u{FFFD}"
        );
        let long = command_text(&[vec![b'a'; 600]]);
        assert_eq!(long.chars().count(), COMMAND_LIMIT);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn unreadable_process_gives_row_without_text_or_ports() {
        let roots = [root("tab-a", 100)];
        let mut probe = Fake {
            unreadable: vec![101],
            ..Fake::default()
        };
        let mut tracker = Tracker::new();
        let out = tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 100, 11)],
            true,
            &mut probe,
        );
        let row = rows_of(&out, "tab-a")
            .iter()
            .find(|r| r.pid == 101)
            .unwrap();
        assert!(row.command.is_empty());
        assert!(row.ports.is_empty());
    }

    #[test]
    fn cpu_and_memory_per_row() {
        let roots = [root("tab-a", 100)];
        let procs = [ProcSample {
            pid: 100,
            ppid: 1,
            rss_bytes: 4096,
            cpu_time_ns: 1_000_000_000,
            started_us: 10,
        }];
        let prev = HashMap::from([(100, 0)]);
        let out = Tracker::new().update(
            Input {
                roots: &roots,
                procs: &procs,
                prev_cpu: &prev,
                elapsed_ns: 2_000_000_000,
                detail_tab: None,
                marks: &[],
            },
            &mut Fake::default(),
        );
        let row = &rows_of(&out, "tab-a")[0];
        assert!((row.cpu_pct - 50.0).abs() < 0.01);
        assert_eq!(row.rss_bytes, 4096);
    }

    #[test]
    fn parse_procargs_reads_arguments_not_environment() {
        let mut buf = 2i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/bin/echo\0"); // exec path: 10 bytes, ends at 14
        buf.extend_from_slice(&[0u8; 6]); // padding up to offset 20
        buf.extend_from_slice(b"echo\0hi\0PATH=/SECRETENV\0");
        assert_eq!(parse_procargs(&buf), Some(argv(&["echo", "hi"])));
        let none = parse_procargs(&0i32.to_ne_bytes()).expect("empty list");
        assert!(none.is_empty());
    }

    #[test]
    fn parse_procargs_rejects_bad_buffers() {
        assert_eq!(parse_procargs(&[1, 0]), None, "too short");
        let mut short = 3i32.to_ne_bytes().to_vec();
        short.extend_from_slice(b"/bin/x\0echo\0");
        assert_eq!(parse_procargs(&short), None, "count larger than data");
        let negative = (-1i32).to_ne_bytes();
        assert_eq!(parse_procargs(&negative), None);
        let huge = i32::MAX.to_ne_bytes();
        assert_eq!(parse_procargs(&huge), None);
    }

    fn socket_buffer(kind: i32, proto: i32, port: u16, state: i32) -> Vec<u8> {
        let mut buf = vec![0u8; 400];
        buf[256..260].copy_from_slice(&kind.to_ne_bytes());
        buf[180..184].copy_from_slice(&proto.to_ne_bytes());
        buf[268..272].copy_from_slice(&u32::from(port.swap_bytes()).to_ne_bytes());
        buf[344..348].copy_from_slice(&state.to_ne_bytes());
        buf
    }

    #[test]
    fn parse_listen_port_reads_only_tcp_listen_sockets() {
        assert_eq!(
            parse_listen_port(&socket_buffer(2, 6, 49889, 1)),
            Some(49889)
        );
        assert_eq!(
            parse_listen_port(&socket_buffer(2, 6, 49889, 4)),
            None,
            "established"
        );
        assert_eq!(
            parse_listen_port(&socket_buffer(0, 6, 49889, 1)),
            None,
            "not a tcp socket"
        );
        assert_eq!(parse_listen_port(&socket_buffer(2, 17, 53, 1)), None, "udp");
        assert_eq!(parse_listen_port(&[0u8; 100]), None, "short buffer");
    }

    #[test]
    fn rush_row_debug_output_has_no_raw_secret() {
        let roots = [root("tab-a", 100)];
        let mut probe = Fake::default();
        probe.args.insert(101, argv(&["cmd", "--token", "hunter2"]));
        let mut tracker = Tracker::new();
        let out = tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 100, 11)],
            true,
            &mut probe,
        );
        assert!(!format!("{out:?}").contains("hunter2"));
    }

    /// The sampler's own tick, on this test process: its tree is listed under
    /// its tab, with the command only while the detail flag is on.
    #[cfg(target_os = "macos")]
    #[test]
    fn live_tick_lists_this_process_under_its_tab() {
        use crate::sys_metrics::SamplerState;

        let mut state = SamplerState::new();
        let roots = vec![TabRoot {
            tab_id: "tab-live".to_owned(),
            pid: std::process::id(),
        }];
        let closed = ProcessRequest {
            roots: roots.clone(),
            detail_tab: None,
            marks: Vec::new(),
        };
        state.sample(&[], &closed);
        let rows = &state.processes()[0].rows;
        assert_eq!(state.processes()[0].tab_id, "tab-live");
        let me = rows
            .iter()
            .find(|r| r.pid == std::process::id())
            .expect("self");
        assert!(me.command.is_empty(), "no text while closed");

        let open = ProcessRequest {
            roots,
            detail_tab: Some("tab-live".to_owned()),
            marks: Vec::new(),
        };
        state.sample(&[], &open);
        let me = state.processes()[0]
            .rows
            .iter()
            .find(|r| r.pid == std::process::id())
            .expect("self")
            .clone();
        assert!(!me.command.is_empty(), "the test binary has arguments");
    }

    /// An invented secret value, never a real credential.
    const SECRET: &str = "Zq7Kx2mV9pLr";

    fn join_secret(args: &[String]) -> String {
        args.join(" ")
    }

    fn owned(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|p| (*p).to_owned()).collect()
    }

    // Item 1: a line break separates words; it does not join them.
    #[test]
    fn control_characters_become_spaces_before_masking() {
        assert_eq!(command_text(&argv(&["echo", "a\nls"])), "echo a ls");
        assert_eq!(
            command_text(&argv(&["sh", "-c", "--token\nabc"])),
            "sh -c --token ••••••"
        );
    }

    // Item 2: a secret option hides the whole next argument; quotes keep a
    // value with spaces together.
    #[test]
    fn value_argument_is_hidden_whole_including_spaces() {
        assert_eq!(
            command_text(&argv(&["--password", "my secret pass"])),
            "--password ••••••"
        );
        assert_eq!(
            mask_secrets(r#"PASSWORD="my secret pass" cmd"#),
            "PASSWORD=•••••• cmd"
        );
        assert_eq!(mask_secrets("--password 'a b'"), "--password ••••••");
    }

    // Item 3: after Authorization, the value is hidden, whatever its scheme.
    #[test]
    fn authorization_hides_the_value_with_its_scheme() {
        let plain = command_text(&argv(&["Authorization: token abc"]));
        assert!(
            !plain.contains("abc") && !plain.contains("token"),
            "{plain}"
        );
        let quoted = mask_secrets(r#"curl -H "Authorization: token abc" x"#);
        assert!(
            !quoted.contains("abc") && !quoted.contains("token"),
            "{quoted}"
        );
    }

    // Item 4: other secret headers and JSON keys.
    #[test]
    fn other_headers_and_json_values_hidden() {
        for raw in [
            "X-Api-Key: abc",
            "PRIVATE-TOKEN: abc",
            "Cookie: sid=abc",
            r#"{"password":"abc"}"#,
        ] {
            assert!(!mask_secrets(raw).contains("abc"), "{raw}");
        }
    }

    // Item 5: every '=' is checked, not only the first.
    #[test]
    fn every_assignment_is_checked_not_only_the_first() {
        for raw in [
            "--env=TOKEN=abc",
            "A=1;TOKEN=abc",
            "https://x/?a=1&token=abc",
        ] {
            let out = mask_secrets(raw);
            assert!(!out.contains("abc"), "{raw} -> {out}");
        }
        assert!(mask_secrets("A=1;TOKEN=abc").starts_with("A=1;"));
    }

    // Item 6: a URL user part with no colon is a token in many cases.
    #[test]
    fn url_user_part_without_colon_is_hidden() {
        assert_eq!(mask_secrets("https://abc@host/"), "https://••••••@host/");
    }

    // Items 7 and 4: key-like values, secret names and curl -u, in every place.
    // Each case must hide the value both as separate arguments and inside sh -c.
    #[test]
    fn secret_forms_hidden_as_arguments_and_in_shell_lines() {
        let cases: Vec<(Vec<String>, &str)> = vec![
            (owned(&["--token", SECRET]), SECRET),
            (owned(&["--password=Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["--env=TOKEN=Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["A=1;TOKEN=Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["https://x/?a=1&token=Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["https://Zq7Kx2mV9pLr@host/"]), SECRET),
            (owned(&["https://user:Zq7Kx2mV9pLr@host/"]), SECRET),
            (owned(&["X-Api-Key: Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["PRIVATE-TOKEN: Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["Cookie: sid=Zq7Kx2mV9pLr"]), SECRET),
            (owned(&[r#"{"password":"Zq7Kx2mV9pLr"}"#]), SECRET),
            (owned(&["OPENAI_KEY=Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["DB_PWD=Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["GITHUB_PAT=Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["curl", "-u", "user:Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["curl", "--user", "user:Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["ghp_Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["gho_Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["ghs_Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["github_pat_Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["glpat-Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["sk-Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["xoxb-Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["xoxp-Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["AKIAZQ7KX2MV9PLRTW8A"]), "ZQ7KX2MV9PLRTW8A"),
            (
                owned(&["eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ4In0.Zq7Kx2mV9pLr"]),
                SECRET,
            ),
            (
                owned(&["sh -c 'curl -H \"X-Api-Key: Zq7Kx2mV9pLr\" x'"]),
                SECRET,
            ),
            (
                owned(&["sh -c 'curl -H \"PRIVATE-TOKEN: Zq7Kx2mV9pLr\" x'"]),
                SECRET,
            ),
            (
                owned(&["sh -c \"ssh host 'cmd --token Zq7Kx2mV9pLr'\""]),
                SECRET,
            ),
            (
                owned(&["sh -c \"echo don't; cmd --token Zq7Kx2mV9pLr\""]),
                SECRET,
            ),
            (
                owned(&["sh -c 'echo \"ghp_Zq7Kx2mV9pLr and more\"'"]),
                SECRET,
            ),
            (
                owned(&["sh -c \"cmd --password 'a Zq7Kx2mV9pLr'\""]),
                SECRET,
            ),
            (owned(&["X=ghp_Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["--x=sk-Zq7Kx2mV9pLr"]), SECRET),
            (owned(&["curl", "-uuser:Zq7Kx2mV9pLr"]), SECRET),
        ];
        for (args, secret) in cases {
            let separate = command_text(
                &args
                    .iter()
                    .map(|a| a.as_bytes().to_vec())
                    .collect::<Vec<_>>(),
            );
            assert!(
                !separate.contains(secret),
                "argument form {args:?} -> {separate}"
            );
            let line = join_secret(&args);
            let inside = command_text(&[b"sh".to_vec(), b"-c".to_vec(), line.as_bytes().to_vec()]);
            assert!(!inside.contains(secret), "shell form {line:?} -> {inside}");
        }
    }

    // Review A: a new shell in the same tab, with another pid, is accepted. The
    // same pid with another start time is still refused.
    #[test]
    fn new_shell_in_same_tab_is_accepted() {
        let mut tracker = Tracker::new();
        let mut probe = Fake::default();
        let first = [root("tab-a", 100)];
        tick(
            &mut tracker,
            &first,
            &[proc(100, 1, 10), proc(101, 100, 11)],
            false,
            &mut probe,
        );
        tick(&mut tracker, &first, &[], false, &mut probe);
        let second = [root("tab-a", 200)];
        let out = tick(
            &mut tracker,
            &second,
            &[proc(200, 1, 30), proc(201, 200, 31)],
            false,
            &mut probe,
        );
        assert_eq!(pids(rows_of(&out, "tab-a")), vec![200, 201]);
        let out = tick(
            &mut tracker,
            &second,
            &[proc(200, 1, 33), proc(205, 200, 34)],
            false,
            &mut probe,
        );
        assert!(
            rows_of(&out, "tab-a").is_empty(),
            "{:?}",
            rows_of(&out, "tab-a")
        );
    }

    // Review B: a pid of a process that ended, used again by an unrelated process
    // in the next tick, brings no tree into the tab (detached pid).
    #[test]
    fn reused_pid_of_a_detached_process_brings_no_tree() {
        let roots = [root("tab-a", 100)];
        let mut tracker = Tracker::new();
        let mut probe = Fake::default();
        tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 100, 11)],
            false,
            &mut probe,
        );
        tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 1, 11)],
            false,
            &mut probe,
        );
        let out = tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 1, 99), proc(102, 101, 100)],
            false,
            &mut probe,
        );
        let rows = rows_of(&out, "tab-a");
        assert!(!rows.iter().any(|r| r.pid == 102), "{rows:?}");
        assert!(
            !rows.iter().any(|r| r.pid == 101 && r.started_us == 99),
            "{rows:?}"
        );
    }

    // Review B: the same, for the shell pid, with no empty tick between the two.
    #[test]
    fn reused_shell_pid_in_next_tick_brings_no_tree() {
        let roots = [root("tab-a", 100)];
        let mut tracker = Tracker::new();
        let mut probe = Fake::default();
        tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 100, 11)],
            false,
            &mut probe,
        );
        let out = tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 99), proc(105, 100, 100)],
            false,
            &mut probe,
        );
        assert!(
            !rows_of(&out, "tab-a").iter().any(|r| r.pid == 105),
            "{:?}",
            rows_of(&out, "tab-a")
        );
    }

    // Review C: a quoted word is masked by its own words, to a depth limit; at the
    // limit the whole word is hidden.
    #[test]
    fn quoted_word_at_the_depth_limit_is_hidden_whole() {
        let mut masker = Masker {
            depth: MAX_QUOTE_DEPTH,
            ..Masker::default()
        };
        assert_eq!(masker.word("'harmless words here'"), MASK);
        let line = format!("sh -c 'sh -c \"cmd --token {SECRET}\"'");
        let out = command_text(&[line.as_bytes().to_vec()]);
        assert!(!out.contains(SECRET), "{out}");
    }

    // Item 8: an empty argv[0] must not shift the arguments into the environment.
    #[test]
    fn parse_procargs_empty_argv0_does_not_shift_arguments() {
        let mut buf = 2i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/bin/sleep\0"); // exec path ends at offset 15
        buf.extend_from_slice(&[0u8; 5]); // padding up to offset 20
        buf.extend_from_slice(b"\0"); // argv[0] is empty, at offset 20
        buf.extend_from_slice(b"30\0");
        buf.extend_from_slice(b"RUSTERM_MARK=envmarker\0");
        assert_eq!(parse_procargs(&buf), Some(argv(&["", "30"])));
    }

    // Item 8 with a real child: the marker in its environment never appears.
    #[cfg(target_os = "macos")]
    #[test]
    fn real_child_with_empty_argv0_never_shows_environment() {
        use std::os::unix::process::CommandExt;
        use std::process::Command;

        let mut child = Command::new("/bin/sleep")
            .arg0("")
            .arg("30")
            .env("RUSTERM_TEST_MARK", "envmarker123")
            .spawn()
            .expect("sleep");
        std::thread::sleep(std::time::Duration::from_millis(150));
        let args = MacProbe.arguments(child.id());
        let _ = child.kill();
        let _ = child.wait();
        if let Some(args) = &args {
            assert_eq!(args, &argv(&["", "30"]));
        }
        assert!(!format!("{args:?}").contains("envmarker"));
    }

    // Item 9: a process that a detached process starts later is found.
    #[test]
    fn process_started_by_a_detached_process_is_found() {
        let roots = [root("tab-a", 100)];
        let mut tracker = Tracker::new();
        let mut probe = Fake::default();
        tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 100, 11)],
            false,
            &mut probe,
        );
        let out = tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 1, 11), proc(102, 101, 13)],
            false,
            &mut probe,
        );
        let rows = rows_of(&out, "tab-a");
        let found = rows.iter().find(|r| r.pid == 102).expect("102 found");
        assert_eq!(found.origin, RowOrigin::Detached);
    }

    // Item 10: a shell pid that is used again does not bring its new tree in.
    #[test]
    fn reused_shell_pid_brings_no_tree() {
        let roots = [root("tab-a", 100)];
        let mut tracker = Tracker::new();
        let mut probe = Fake::default();
        tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 100, 11)],
            false,
            &mut probe,
        );
        tick(&mut tracker, &roots, &[], false, &mut probe);
        let out = tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 99), proc(105, 100, 100)],
            false,
            &mut probe,
        );
        assert!(
            rows_of(&out, "tab-a").is_empty(),
            "{:?}",
            rows_of(&out, "tab-a")
        );
    }

    // Item 11: only the tab on the page is read; the other tabs cause no probe call.
    #[test]
    fn detail_read_only_for_the_tab_on_the_page() {
        let roots = [root("tab-a", 100), root("tab-b", 200)];
        let procs = [
            proc(100, 1, 10),
            proc(101, 100, 11),
            proc(200, 1, 20),
            proc(201, 200, 21),
        ];
        let mut probe = Fake::default();
        let prev = HashMap::new();
        Tracker::new().update(
            Input {
                roots: &roots,
                procs: &procs,
                prev_cpu: &prev,
                elapsed_ns: 0,
                detail_tab: Some("tab-a"),
                marks: &[],
            },
            &mut probe,
        );
        assert!(!probe.seen.is_empty());
        assert!(
            probe.seen.iter().all(|pid| [100, 101].contains(pid)),
            "{:?}",
            probe.seen
        );
    }

    // Item 12: turning the detail on wakes the sampler, and each tick notifies the window.
    #[cfg(target_os = "macos")]
    #[test]
    fn detail_on_wakes_the_sampler_and_notifies_each_tick() {
        use crate::sys_metrics::SysMetricsSampler;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        use std::time::{Duration, Instant};

        let limit = Duration::from_secs(30);
        // Without the wake, the detail would come with the next tick, two
        // seconds after the last one. A Mac that is late is not late every
        // time, so a few samplers are tried (#487).
        let mut fastest = Duration::MAX;
        for _ in 0..5 {
            let count = Arc::new(AtomicUsize::new(0));
            let seen = Arc::clone(&count);
            let sampler = SysMetricsSampler::start(move |_| {
                seen.fetch_add(1, Ordering::SeqCst);
            })
            .expect("sampler");
            sampler.set_process_roots(vec![TabRoot {
                tab_id: "tab-live".to_owned(),
                pid: std::process::id(),
            }]);
            let started = Instant::now();
            while count.load(Ordering::SeqCst) == 0 {
                assert!(started.elapsed() < limit, "no first tick");
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(100));
            let before = count.load(Ordering::SeqCst);
            let asked = Instant::now();
            sampler.set_process_detail(Some("tab-live".to_owned()));
            let me = loop {
                let woken = count.load(Ordering::SeqCst) > before;
                let me = sampler
                    .processes()
                    .into_iter()
                    .flat_map(|t| t.rows)
                    .find(|r| r.pid == std::process::id() && !r.command.is_empty());
                if let Some(me) = me.filter(|_| woken) {
                    break me;
                }
                assert!(asked.elapsed() < limit, "no wake on detail");
                std::thread::sleep(Duration::from_millis(5));
            };
            assert!(!me.command.is_empty());
            fastest = fastest.min(asked.elapsed());
            if fastest < Duration::from_millis(1200) {
                break;
            }
        }
        assert!(
            fastest < Duration::from_millis(1200),
            "the detail came with a tick, not at once: {fastest:?}"
        );
    }

    /// Item D: the cost of one tick with the detail on, for a tab with 30 processes.
    /// Run: cargo test --release --lib -- --ignored --nocapture measure_detail_tick
    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "measurement, run in a release build"]
    fn measure_detail_tick_with_30_processes() {
        use crate::sys_metrics::SamplerState;
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};

        let mut shell = Command::new("/bin/sh")
            .args([
                "-c",
                "for i in $(seq 30); do sleep 120 & echo $!; done; wait",
            ])
            .stdout(Stdio::piped())
            .spawn()
            .expect("sh");
        let mut children = Vec::new();
        for line in BufReader::new(shell.stdout.take().unwrap())
            .lines()
            .take(30)
        {
            children.push(line.unwrap().trim().parse::<u32>().unwrap());
        }
        std::thread::sleep(Duration::from_millis(300));
        let request = ProcessRequest {
            roots: vec![TabRoot {
                tab_id: "tab-measure".to_owned(),
                pid: shell.id(),
            }],
            detail_tab: Some("tab-measure".to_owned()),
            marks: Vec::new(),
        };
        let mut state = SamplerState::new();
        for _ in 0..3 {
            state.sample(&[], &request);
        }
        let ticks = 50;
        let (mut total, mut worst) = (Duration::ZERO, Duration::ZERO);
        for _ in 0..ticks {
            let at = Instant::now();
            state.sample(&[], &request);
            let took = at.elapsed();
            total += took;
            worst = worst.max(took);
        }
        let rows = state.processes()[0].rows.len();
        println!(
            "MEASURE detail tick: rows={rows} ticks={ticks} avg={:?} worst={:?}",
            total / ticks,
            worst
        );
        assert!(rows >= 31, "shell and 30 sleeps: {rows}");
        let _ = shell.kill();
        let _ = shell.wait();
        for pid in children {
            let _ = Command::new("/bin/kill").arg(pid.to_string()).status();
        }
    }

    /// A real child process on this Mac: its arguments and its listening port.
    #[cfg(target_os = "macos")]
    #[test]
    fn real_child_arguments_port_and_environment() {
        use std::io::BufRead;
        use std::process::{Command, Stdio};

        let script = "import socket,time; s=socket.socket(); s.bind(('127.0.0.1',0)); \
                      s.listen(); print(s.getsockname()[1], flush=True); time.sleep(20)";
        let mut child = Command::new("/usr/bin/python3")
            .args(["-c", script, "--token", "hunter2", "url=https://u:pw@h/x"])
            .env("RUSTERM_TEST_ENV_SECRET", "envsecret")
            .stdout(Stdio::piped())
            .spawn()
            .expect("python3");
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let port: u16 = line.trim().parse().expect("port");
        let pid = child.id();

        let mut probe = MacProbe;
        let args = probe.arguments(pid).expect("own user may read the child");
        let text = command_text(&args);
        assert!(text.contains("--token ••••••"), "{text}");
        assert!(
            !text.contains("hunter2") && !text.contains("pw@h"),
            "{text}"
        );
        assert!(!format!("{args:?}").contains("envsecret"));
        assert_eq!(probe.listen_ports(pid), vec![port]);

        // A process that cannot be read gives no text and no panic.
        assert_eq!(probe.arguments(1), None);
        let _ = child.kill();
        let _ = child.wait();
    }

    // A rush command that left the tree stays in the background group, and the
    // snapshot says whether the text was read.
    #[test]
    fn a_detached_rush_command_stays_detached_and_detail_is_marked() {
        let roots = [root("tab-a", 100)];
        let mut tracker = Tracker::new();
        let mut probe = Fake::default();
        probe.args.insert(101, argv(&["rush", "-c", "sleep 8"]));
        let out = tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 100, 11)],
            false,
            &mut probe,
        );
        assert!(!out[0].detailed);
        let out = tick(
            &mut tracker,
            &roots,
            &[proc(100, 1, 10), proc(101, 1, 11)],
            true,
            &mut probe,
        );
        assert!(out[0].detailed);
        let row = rows_of(&out, "tab-a")
            .iter()
            .find(|r| r.pid == 101)
            .expect("101");
        assert_eq!(row.origin, RowOrigin::Detached);
        assert_eq!(row.command, "sleep 8");
    }

    // A program with a path is shown by its file name, so that the arguments
    // can be seen. Arguments after it stay, and masking works as before.
    #[test]
    fn a_program_is_shown_by_its_file_name() {
        let cases: &[(&[&str], &str)] = &[
            (
                &["/usr/bin/python3", "-m", "http.server"],
                "python3 -m http.server",
            ),
            (
                &["/Applications/My App.app/Contents/MacOS/My App", "/a/b"],
                "My App /a/b",
            ),
            (
                &["node_modules/.bin/vite", "--port", "5173"],
                "vite --port 5173",
            ),
            (&["./run", "x"], "run x"),
            (
                &["/usr/bin/env", "--token", "Zq7Kx2mV9pLr"],
                "env --token ••••••",
            ),
            (&["/opt/bin/ghp_Zq7Kx2mV9pLr"], "••••••"),
            // No path, or nothing that a file name can be taken from.
            (&["-zsh"], "-zsh"),
            (&["cargo", "test"], "cargo test"),
            (&["/usr/local/", "x"], "/usr/local/ x"),
            (&["", "30"], " 30"),
            (&["/a/.."], "/a/.."),
            // A title that a program wrote over its own name.
            (
                &["nginx: master process /usr/sbin/nginx"],
                "nginx: master process /usr/sbin/nginx",
            ),
            (
                &["/usr/local/bin/puma 5.0 (tcp://0.0.0.0:3000)"],
                "/usr/local/bin/puma 5.0 (tcp://0.0.0.0:3000)",
            ),
            // A whole shell line is not a path.
            (&["sh -c '/bin/x y'"], "sh -c '/bin/x y'"),
        ];
        for (args, want) in cases {
            assert_eq!(command_text(&argv(args)), *want, "{args:?}");
        }
    }

    #[test]
    fn a_rush_script_is_shown_by_its_file_name_and_a_line_stays() {
        let roots = [root("tab-a", 100)];
        let procs = [proc(100, 1, 10), proc(101, 100, 11)];
        for (args, want) in [
            (
                &["/usr/local/bin/rush", "/a b/deploy.sh", "/x"][..],
                "deploy.sh /x",
            ),
            (&["rush", "-c", "/bin/sleep 8"][..], "/bin/sleep 8"),
            (
                &["rush", "--agent-prefix", "/bin/ls /tmp"][..],
                "/bin/ls /tmp",
            ),
            (&["rush-agent", "/bin/sleep 8"][..], "/bin/sleep 8"),
        ] {
            let mut probe = Fake::default();
            probe.args.insert(101, argv(args));
            let out = tick(&mut Tracker::new(), &roots, &procs, true, &mut probe);
            let row = rows_of(&out, "tab-a").iter().find(|r| r.pid == 101);
            assert_eq!(row.expect("101").command, want, "{args:?}");
        }
    }
}
