//! The pull request line of the Tab Inspector (issue 65, window part). The
//! lookup is `pull_request`; this module asks it for the selected tab only,
//! keeps the answer for that tab, and draws the section at the end of the
//! Overview (`docs/inspector.md` 3.2, `docs/pull-request-lookup.md`).
//!
//! Nothing polls. The answer is asked for when the Inspector is shown and the
//! tab is selected, when the folder or branch changes, and when a request
//! finishes (`PullLines::start`'s `wake`). A cached answer that expires while the
//! tab stays selected is asked again at its expiry time, from a timer thread
//! that sleeps until then.
//!
//! To ask reads the checkout of the folder, and a disk can be late. So the
//! window has a [`PullWorker`], which asks on a thread of its own.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, TryLockError, Weak};
use std::thread;
use std::time::{Duration, Instant};

use surface::{Align, Edges, Length, Node, Role, Style};
use surface_material::MaterialSymbol;

use crate::inspector::{fitted, one_line};
use crate::look::{DONE, ERROR, ON_SURFACE, ON_SURFACE_VARIANT, RUNNING, SURFACE_HIGH};
use crate::new_workspace::Newest;
use crate::process_page::InspectorSection;
use crate::pull_request::{
    ChecksState, Clock, Lookup, Lookups, Provider, PullRequest, Quiet, ReviewState, Settings,
    Status,
};
use crate::view::{group, medium, symbol, text, V};
use crate::{action, Program, Rusterm, Session};

/// The longest link that is opened.
const LINK_LIMIT: usize = 2048;

/// The answer for one tab: its folder and branch, and what the lookup said.
#[derive(Clone, Debug, PartialEq)]
pub struct Line {
    /// The folder that was asked.
    pub folder: PathBuf,
    /// The branch of the tab when it was asked.
    pub branch: Option<String>,
    /// GitHub, GitLab, or `None` when the folder has no known host.
    pub provider: Option<Provider>,
    /// The host of the folder's remote, for the link check. Empty without one.
    pub host: String,
    /// The answer of the lookup.
    pub lookup: Lookup,
}

/// Owns the lookup of the window. `wake` is called on the worker thread when a
/// request finishes and when an answer expires; it must only wake the window.
pub struct PullLines {
    lookups: Lookups,
    ttl: Duration,
    clock: Arc<dyn Clock>,
    /// The clock time at which each cached answer expires.
    expiries: HashMap<Key, Duration>,
    timer: Timer,
}

/// The folder and the branch of a tab.
pub(crate) type Key = (PathBuf, Option<String>);

impl PullLines {
    pub fn start(settings: Settings, wake: Arc<dyn Fn() + Send + Sync>) -> Self {
        let ttl = settings.ttl;
        let clock = settings.clock.clone();
        let timer_wake = wake.clone();
        Self {
            lookups: Lookups::new(settings, wake),
            ttl,
            clock,
            expiries: HashMap::new(),
            timer: Timer::start(move || timer_wake()),
        }
    }

    /// The answer for `folder` on `branch`, when the lookup has one now. `None`
    /// while the request is pending: the window then shows nothing, and `wake`
    /// is called when the answer is in. Never waits for a program, but it reads
    /// the checkout of the folder.
    pub fn ask(&mut self, folder: &Path, branch: Option<&str>) -> Option<Line> {
        self.look(folder, branch).map(|(line, _)| line)
    }

    /// As [`Self::ask`], and whether the disk has the folder on `branch` too.
    /// The window can hear of a new branch a little later than the disk.
    fn look(&mut self, folder: &Path, branch: Option<&str>) -> Option<(Line, bool)> {
        let key: Key = (folder.to_path_buf(), branch.map(str::to_owned));
        let now = self.clock.now();
        self.expiries.retain(|_, at| *at > now);
        let look = self.lookups.look(folder);
        let answer = match look.status {
            Status::Pending => None,
            Status::Ready(lookup) => {
                // The expiry counts from when the answer came in, which can be
                // long before this ask when the answer was cached.
                if let Some(at) = look.stored_at {
                    self.expiries.insert(key.clone(), at + self.ttl);
                }
                let checkout = look.checkout;
                let on_branch = checkout.as_ref().is_none_or(|c| Some(&*c.branch) == branch);
                let line = Line {
                    folder: folder.to_path_buf(),
                    branch: key.1.clone(),
                    provider: checkout.as_ref().and_then(|c| c.provider),
                    host: checkout.map(|c| c.host).unwrap_or_default(),
                    lookup,
                };
                Some((line, on_branch))
            }
        };
        self.rearm();
        answer
    }

    /// Waits until the started requests have finished. For tests.
    pub fn settle(&self) {
        self.lookups.settle();
    }

    /// The clock time at which the next cached answer expires.
    pub fn next_expiry(&self) -> Option<Duration> {
        self.expiries.values().min().copied()
    }

    /// The timer wakes the window at the earliest expiry, and no other time.
    fn rearm(&self) {
        let next = self
            .next_expiry()
            .map(|at| Instant::now() + at.saturating_sub(self.clock.now()));
        self.timer.at(next);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// An answer that the window can show without the disk.
struct Known {
    line: Line,
    /// The clock time at which it expires. `None` for a folder without a
    /// request, which is read again each time it is wanted.
    until: Option<Duration>,
    /// It is of the branch that the window named. Another one is not shown
    /// again before the folder is read again.
    on_branch: bool,
}

impl Known {
    fn is_fresh(&self, now: Duration) -> bool {
        self.until.is_none_or(|until| until > now)
    }
}

/// What the window and the thread that reads for it share.
struct Reads {
    /// Locked while a folder is read, so the window never waits for it. `None`
    /// after the end of the window.
    pulls: Mutex<Option<PullLines>>,
    /// What the window shows now.
    wanted: Mutex<Option<Key>>,
    known: Mutex<HashMap<Key, Known>>,
    ended: AtomicBool,
    clock: Arc<dyn Clock>,
    /// Wakes the window: there is another line to show.
    wake: Box<dyn Fn() + Send + Sync>,
}

impl Reads {
    /// Asks for what the window shows, on the thread that reads.
    fn read(&self) {
        let Some(key) = lock(&self.wanted).clone() else {
            return;
        };
        let answer = lock(&self.pulls).as_mut().and_then(|pulls| {
            let (line, on_branch) = pulls.look(&key.0, key.1.as_deref())?;
            let until = pulls.expiries.get(&key).copied();
            Some(Known {
                line,
                until,
                on_branch,
            })
        });
        // The window ended while the folder was read, and left this to do.
        if self.ended.load(Ordering::SeqCst) {
            let pulls = lock(&self.pulls).take();
            drop(pulls);
            return;
        }
        if answer.is_some_and(|answer| self.keep(key, answer)) {
            (self.wake)();
        }
    }

    /// Whether the window has another line to show now.
    fn keep(&self, key: Key, answer: Known) -> bool {
        let now = self.clock.now();
        let mut known = lock(&self.known);
        let before = known
            .remove(&key)
            .filter(|before| before.is_fresh(now) && before.on_branch);
        let is_new = before.is_none_or(|before| before.line != answer.line);
        known.retain(|_, other| other.until.is_some() && other.is_fresh(now));
        known.insert(key, answer);
        is_new
    }
}

/// The lookup of the window, on a thread of its own: the window names what it
/// shows and never waits for the disk.
pub(crate) struct PullWorker {
    reads: Arc<Reads>,
    thread: Arc<Newest<()>>,
}

impl PullWorker {
    /// `wake` is called on another thread when there is another line to show.
    pub(crate) fn start(settings: Settings, wake: impl Fn() + Send + Sync + 'static) -> Self {
        // A request that finished and an answer that expired go to the thread.
        // It is weak: what the thread holds must not keep the thread.
        let again = Arc::<OnceLock<Weak<Newest<()>>>>::default();
        let ask = Arc::clone(&again);
        let clock = Arc::clone(&settings.clock);
        let pulls = PullLines::start(
            settings,
            Arc::new(move || {
                if let Some(thread) = ask.get().and_then(Weak::upgrade) {
                    thread.ask(());
                }
            }),
        );
        let reads = Arc::new(Reads {
            pulls: Mutex::new(Some(pulls)),
            wanted: Mutex::default(),
            known: Mutex::default(),
            ended: AtomicBool::new(false),
            clock,
            wake: Box::new(wake),
        });
        let reading = Arc::clone(&reads);
        let thread = Arc::new(Newest::new(move |()| reading.read()));
        let _ = again.set(Arc::downgrade(&thread));
        Self { reads, thread }
    }

    /// The window shows this tab from now on, or none. Returns what is known of
    /// it; what is not comes later.
    pub(crate) fn want(&self, key: Option<Key>) -> Option<Line> {
        lock(&self.reads.wanted).clone_from(&key);
        let line = self.find(key.as_ref()?, |known| known.on_branch);
        self.thread.ask(());
        line
    }

    /// The answer that came last for a tab, without the disk.
    pub(crate) fn known(&self, key: &Key) -> Option<Line> {
        self.find(key, |_| true)
    }

    fn find(&self, key: &Key, wanted: impl Fn(&Known) -> bool) -> Option<Line> {
        let now = self.reads.clock.now();
        let known = lock(&self.reads.known);
        let fresh = known
            .get(key)
            .filter(|known| known.is_fresh(now) && wanted(known));
        fresh.map(|known| known.line.clone())
    }
}

impl Drop for PullWorker {
    /// Ends the lookup, and running programs with it. When the disk holds the
    /// thread, the thread does it later.
    fn drop(&mut self) {
        self.reads.ended.store(true, Ordering::SeqCst);
        let pulls = match self.reads.pulls.try_lock() {
            Ok(mut pulls) => pulls.take(),
            Err(TryLockError::Poisoned(pulls)) => pulls.into_inner().take(),
            Err(TryLockError::WouldBlock) => None,
        };
        // Not under the lock: it waits for the threads of the lookup.
        drop(pulls);
    }
}

/// A thread that calls `tick` when the time it was given has come. Setting a
/// new time replaces the old one; no time means no call.
struct Timer {
    ask: mpsc::Sender<Option<Instant>>,
}

impl Timer {
    fn start(tick: impl Fn() + Send + 'static) -> Self {
        let (ask, asked) = mpsc::channel::<Option<Instant>>();
        let _ = thread::Builder::new()
            .name("pull request expiry".to_owned())
            .spawn(move || {
                let mut due: Option<Instant> = None;
                loop {
                    let next = match due {
                        None => asked.recv().map_err(|_| RecvTimeoutError::Disconnected),
                        Some(at) => {
                            asked.recv_timeout(at.saturating_duration_since(Instant::now()))
                        }
                    };
                    match next {
                        Ok(at) => due = at,
                        Err(RecvTimeoutError::Timeout) => {
                            due = None;
                            tick();
                        }
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            });
        Self { ask }
    }

    fn at(&self, due: Option<Instant>) {
        let _ = self.ask.send(due);
    }
}

// ---- Words -----------------------------------------------------------------

/// The words of a found pull request. Every state has words, so the state is
/// never shown by color alone.
#[derive(Debug, PartialEq)]
pub struct FoundWords {
    /// `#<number> <title>`, one line, without control characters.
    pub heading: String,
    /// The checks and the review state in words, separated by a dot.
    pub state: String,
}

pub fn found_words(pr: &PullRequest) -> FoundWords {
    let title = one_line(&pr.title, usize::MAX);
    let checks = match pr.checks {
        ChecksState::Passing => "Checks passing",
        ChecksState::Failing => "Checks failing",
        ChecksState::Pending => "Checks running",
        ChecksState::None => "No checks",
        ChecksState::Unknown => "Checks unknown",
    };
    let review = match pr.review {
        ReviewState::Approved => "Approved",
        ReviewState::ChangesRequested => "Changes requested",
        ReviewState::ReviewRequired => "Review required",
        ReviewState::None => "No review",
        ReviewState::Unknown => "Review unknown",
    };
    FoundWords {
        heading: format!("#{} {title}", pr.number),
        state: format!("{checks} · {review}"),
    }
}

/// The one quiet line for a problem. Plain words, not an error.
pub fn quiet_words(kind: Quiet, provider: Provider) -> String {
    let tool = match provider {
        Provider::GitHub => "gh",
        Provider::GitLab => "glab",
    };
    match kind {
        Quiet::ToolMissing => {
            format!("{tool} is not installed. Pull request status is unavailable.")
        }
        Quiet::SignedOut => format!("Not signed in to {tool}. Pull request status is unavailable."),
        Quiet::Offline => {
            "No connection to the host. Pull request status is unavailable.".to_owned()
        }
        Quiet::Timeout => "Pull request status timed out. It is asked again later.".to_owned(),
        Quiet::Unavailable => "Pull request status is unavailable.".to_owned(),
    }
}

/// The width of the quiet line's text, beside its icon, in the panel.
pub const QUIET_WIDTH: f32 = 264.;

/// The line that the window shows after an ask: the new answer when it is in;
/// otherwise the shown line, but only while it is for the same folder and
/// branch (a refresh keeps it); otherwise nothing.
pub fn replace_line(
    current: Option<Line>,
    folder: Option<&Path>,
    branch: Option<&str>,
    answer: Option<Line>,
) -> Option<Line> {
    answer.or_else(|| line_for(current.as_ref(), folder, branch).cloned())
}

/// `title` as one line that is at most `width` pixels wide at `size`.
pub fn title_line(title: &str, width: f32, size: f32) -> String {
    fitted(title, width, size)
}

/// `link` when it is an `https` link on `host`, without user information,
/// whitespace or control characters. The lookup already checks this; the
/// window checks it again before a line becomes a button.
pub fn safe_link(link: Option<&str>, host: &str) -> Option<String> {
    let url = link?;
    if host.is_empty()
        || url.len() > LINK_LIMIT
        || url.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return None;
    }
    let rest = url.strip_prefix("https://")?;
    let authority = rest.split('/').next()?;
    if authority.contains('@') {
        return None;
    }
    let link_host = authority.split(':').next()?;
    link_host.eq_ignore_ascii_case(host).then(|| url.to_owned())
}

// ---- The window ------------------------------------------------------------

/// The settings of the window: the programs and the search folders of
/// `Settings::default`, which uses the `PATH` of the app and the usual folders
/// of Homebrew and of `~/.local/bin`. No login shell is started.
pub(crate) fn settings() -> Settings {
    Settings::default()
}

impl Rusterm {
    /// The folder and branch of the agent tab whose Overview section the
    /// Inspector shows. The window asks the lookup for this key only. A shell
    /// tab has none, so the lookup starts only when an agent starts in the tab.
    /// A folded Overview section asks for nothing either.
    pub(crate) fn pull_key(&self) -> Option<Key> {
        let session = self.inspected()?;
        if session.program == Program::Shell
            || !self.section_open(session, InspectorSection::Overview)
        {
            return None;
        }
        Some((session.path.clone()?, session.branch.clone()))
    }
}

/// The answer that belongs to the selected folder and branch. An answer for
/// another tab, or for another branch of the same tab, is not shown.
pub fn line_for<'a>(
    line: Option<&'a Line>,
    folder: Option<&Path>,
    branch: Option<&str>,
) -> Option<&'a Line> {
    let line = line?;
    (Some(line.folder.as_path()) == folder && line.branch.as_deref() == branch).then_some(line)
}

/// The section of the Overview. Agent tabs only (`docs/inspector.md` 1.1).
pub(crate) fn section(app: &Rusterm, session: &Session) -> Option<V> {
    if session.program == Program::Shell {
        return None;
    }
    let line = line_for(
        app.pull_line.as_ref(),
        session.path.as_deref(),
        session.branch.as_deref(),
    )?;
    let row = match &line.lookup {
        Lookup::Found(pr) => found(pr, &line.host),
        Lookup::Quiet(kind) => {
            let provider = line.provider.unwrap_or(Provider::GitHub);
            let words = quiet_words(*kind, provider);
            Some(quiet(&words))
        }
        Lookup::None => None,
    }?;
    Some(group(
        "",
        Style::column().gap(6.),
        [medium("PULL REQUEST", 11., ON_SURFACE_VARIANT), row],
    ))
}

/// Width of the text inside the button: the panel less its padding, the
/// button's padding and the icon.
const TEXT_WIDTH: f32 = 320. - 2. * 16. - 2. * 12. - 16. - 8.;

fn found(pr: &PullRequest, host: &str) -> Option<V> {
    let words = found_words(pr);
    let (art, color) = match pr.checks {
        ChecksState::Passing => (MaterialSymbol::CheckCircle, DONE),
        ChecksState::Failing => (MaterialSymbol::Error, ERROR),
        ChecksState::Pending => (MaterialSymbol::Sync, RUNNING),
        ChecksState::None => (MaterialSymbol::Remove, ON_SURFACE_VARIANT),
        ChecksState::Unknown => (MaterialSymbol::Help, ON_SURFACE_VARIANT),
    };
    let title = fitted(&words.heading, TEXT_WIDTH, 13.);
    let head = group(
        "",
        Style::row().gap(8.).align(Align::Center).shrink(0.),
        [
            symbol("inspector-pr-icon", art, color),
            medium(&title, 13., ON_SURFACE),
        ],
    );
    let body = group(
        "",
        Style::column().gap(6.),
        [head, text(&words.state, 11., ON_SURFACE_VARIANT)],
    );
    let style = Style::column()
        .gap(6.)
        .width(Length::Px(320. - 2. * 16.))
        .padding_edges(Edges {
            left: 12.,
            right: 12.,
            top: 10.,
            bottom: 10.,
        })
        .radius(12.)
        .background(SURFACE_HIGH);
    let name = format!("Pull request #{}", pr.number);
    Some(match safe_link(pr.link.as_deref(), host) {
        Some(url) => V::new(
            crate::look::focusable(Role::Button, format!("{name}, open in the browser"), style)
                .id("inspector-pr-line"),
        )
        .children([body])
        .cursor(surface_app::CursorStyle::Pointer)
        .on_press(action(move || {
            crate::links::open_target(&crate::links::LinkTarget::Url(url.clone()));
        })),
        None => V::new(
            Node::new(Role::Group, &name)
                .id("inspector-pr-line")
                .styled(style),
        )
        .children([body]),
    })
}

fn quiet(words: &str) -> V {
    let row = Style::row().gap(8.).align(Align::Center);
    V::new(
        Node::new(Role::Group, words)
            .id("inspector-pr-line")
            .styled(row),
    )
    .children([
        symbol(
            "inspector-pr-icon",
            MaterialSymbol::Info,
            ON_SURFACE_VARIANT,
        ),
        group(
            "",
            Style::column().width(Length::Px(QUIET_WIDTH)),
            [text(words, 11., ON_SURFACE_VARIANT)],
        ),
    ])
}

/// Sets the shown line of the window after an ask for `key`.
pub(crate) fn show_answer(app: &mut Rusterm, key: Option<Key>, answer: Option<Line>) {
    let (folder, branch) = match &key {
        Some((folder, branch)) => (Some(folder.as_path()), branch.as_deref()),
        None => (None, None),
    };
    app.pull_line = replace_line(app.pull_line.take(), folder, branch, answer);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    /// The window can hear of a new branch after the disk has it. What was read
    /// between is not the answer for the branch that the window named.
    #[test]
    fn an_answer_of_another_branch_is_not_shown_again_without_the_disk() {
        let root = std::env::temp_dir().join(format!("rt-pull-branch-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let git = root.join(".git");
        std::fs::create_dir_all(&git).unwrap();
        std::fs::write(git.join("HEAD"), "ref: refs/heads/new\n").unwrap();
        let config = "[remote \"origin\"]\n\turl = https://github.com/owner/repo.git\n";
        std::fs::write(git.join("config"), config).unwrap();
        let gh = root.join("gh");
        std::fs::write(&gh, "#!/bin/sh\necho '[]'\n").unwrap();
        std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (woke, wakes) = mpsc::channel();
        let settings = Settings {
            gh,
            ..Settings::default()
        };
        let worker = PullWorker::start(settings, move || {
            let _ = woke.send(());
        });
        let patience = Duration::from_secs(20);
        let of = |branch: &str| Some((root.clone(), Some(branch.to_owned())));

        assert_eq!(worker.want(of("new")), None);
        wakes.recv_timeout(patience).expect("an answer");
        assert_eq!(worker.want(None), None);
        assert!(worker.want(of("new")).is_some(), "it is known");

        assert_eq!(worker.want(of("old")), None);
        wakes.recv_timeout(patience).expect("an answer");
        assert_eq!(worker.want(None), None);
        assert_eq!(worker.want(of("old")), None, "it is of another branch");

        drop(worker);
        let _ = std::fs::remove_dir_all(&root);
    }
}
