//! The window of a start. It has a picture at once, and asks `rustermd` on
//! another thread (#352). See `docs/window-and-rustermd.md`.

use std::cell::Cell;
use std::io;
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

use surface::CellGridFit;
use surface_app::{
    AnimationFrame, AnimationUpdate, Appearance, Application, CloseDecision, DisplayContrast, Key,
    LayoutReport, Modifiers, Queue, Shortcut, View,
};
use weave_desktop::{action, Action, WeaveApp};

use crate::daemon_client::{self, DaemonClient};
use crate::names::{CLI, DAEMON};
use crate::{daemon_upgrade, peer, restart_window, with_status, Found};

/// A start that takes no longer shows no text, only the empty window.
pub(crate) const QUIET: Duration = Duration::from_millis(300);

/// What `rustermd` said before there are tabs.
pub(crate) enum Asked {
    /// Its tabs.
    Found(Found),
    /// There is none and none can be started: the window runs its own shells.
    Alone,
    /// The old one, or a program of its tabs, is still ending.
    Stopping,
    /// It has another protocol, and it may have these tabs.
    Old(daemon_upgrade::Counts),
    /// The socket is not one of this user.
    Refused(String),
    /// It listens and does not answer.
    Silent(io::Error),
}

/// Asks for `rustermd` and its tabs, and starts one when there is none. This
/// can take many seconds: `docs/window-and-rustermd.md` has the limits.
pub(crate) fn ask(socket: &Path, file: Option<&Path>) -> Asked {
    // An old rustermd may still be ending its tabs; a short stop is waited out.
    if daemon_client::still_ending_after(socket, Duration::from_secs(1)) {
        return Asked::Stopping;
    }
    let other_version = |err: &io::Error| err.to_string().contains("protocol version mismatch");
    let mut connected = DaemonClient::connect_or_spawn(socket);
    // A busy rustermd may answer the second time.
    if connected.as_ref().is_err_and(|err| !other_version(err)) {
        std::thread::sleep(Duration::from_millis(500));
        connected = DaemonClient::connect_or_spawn(socket);
    }
    let err = match connected.and_then(|client| with_status(client, file)) {
        Ok(found) => return Asked::Found(found),
        Err(err) => err,
    };
    // The stop was sent while this window was asking.
    if daemon_client::still_ending(socket) {
        return Asked::Stopping;
    }
    if other_version(&err) {
        eprintln!("{CLI}: {err}. The old {DAEMON} keeps its tabs until you stop it.");
        return Asked::Old(daemon_upgrade::Counts::look(socket, file));
    }
    // A socket that is not this user's: nothing is sent to it, and no local
    // shell runs beside tabs that may still be running.
    if peer::refused(&err) {
        eprintln!("{CLI}: {err}");
        return Asked::Refused(err.to_string());
    }
    // Something listens there and may hold the tabs. Local shells beside it
    // would resume each Claude conversation a second time.
    if std::os::unix::net::UnixStream::connect(socket).is_ok() {
        return Asked::Silent(err);
    }
    eprintln!(
        "{CLI}: cannot connect or spawn {DAEMON} at {}: {err}; using in-process sessions",
        socket.display()
    );
    Asked::Alone
}

/// One window that is two apps, one after the other: the page of the wait, and
/// the window that the answers of `rustermd` lead to.
pub struct StartWindow {
    app: WeaveApp,
    wait: Option<Wait>,
    /// The page of the wait, for one more run: the runtime may hold its view.
    before: Option<WeaveApp>,
    host: Host,
}

struct Wait {
    asked: Receiver<Asked>,
    then: Box<dyn FnOnce(Asked) -> WeaveApp>,
    settings: Rc<Cell<bool>>,
}

/// What the host has told the window. It says each only once, so the app that
/// follows hears it from here.
#[derive(Default)]
struct Host {
    queue: Option<Queue<Action>>,
    viewport: Option<(f32, f32)>,
    appearance: Option<Appearance>,
    contrast: Option<DisplayContrast>,
}

impl From<WeaveApp> for StartWindow {
    /// A window that has nothing to wait for.
    fn from(app: WeaveApp) -> Self {
        Self {
            app,
            wait: None,
            before: None,
            host: Host::default(),
        }
    }
}

impl StartWindow {
    /// `ask` runs on another thread, `then` on the thread of the window.
    pub(crate) fn asking(
        wake: Arc<dyn Fn() + Send + Sync>,
        ask: impl Fn() -> Asked + Send + Sync + 'static,
        then: impl FnOnce(Asked) -> WeaveApp + 'static,
    ) -> Self {
        let (answer, asked) = mpsc::channel();
        let ask = Arc::new(ask);
        let (asks, told) = (Arc::clone(&ask), Arc::clone(&wake));
        let thread = std::thread::Builder::new()
            .name("start".to_owned())
            .spawn(move || {
                let asks = std::panic::AssertUnwindSafe(|| asks());
                if let Ok(said) = std::panic::catch_unwind(asks) {
                    let _ = answer.send(said);
                }
                // The window is woken after a panic too, or it would wait for ever.
                drop(answer);
                told();
            });
        if let Err(err) = thread {
            eprintln!("{CLI}: cannot start a thread: {err}");
            return then(ask()).into();
        }
        let settings = Rc::new(Cell::new(false));
        Self {
            app: page(move || wake(), Rc::clone(&settings)),
            wait: Some(Wait {
                asked,
                then: Box::new(then),
                settings,
            }),
            before: None,
            host: Host::default(),
        }
    }

    /// Puts the window that follows in the place of the page, once it is known.
    fn go_on(&mut self) {
        let Some(wait) = self.wait.take() else {
            return;
        };
        let asked = match wait.asked.try_recv() {
            Ok(asked) => asked,
            Err(TryRecvError::Empty) => {
                self.wait = Some(wait);
                return;
            }
            Err(TryRecvError::Disconnected) => {
                Asked::Silent(io::Error::other("the question ended with an error"))
            }
        };
        // The record begins inside, so the turn is measured from here (#435).
        let opening = crate::slow_record::opening();
        let mut app = (wait.then)(asked);
        if let Some(queue) = &self.host.queue {
            app.attach_queue(queue.clone());
        }
        if let Some((width, height)) = self.host.viewport {
            app.viewport_changed(width, height);
        }
        if let Some(appearance) = self.host.appearance {
            app.appearance_changed(appearance);
        }
        if let Some(contrast) = self.host.contrast {
            app.display_contrast_changed(contrast);
        }
        if wait.settings.get() {
            let (key, modifiers) = settings_key();
            let mut table = app.shortcuts().into_iter();
            // A page without the shortcut has no settings either.
            if let Some(open) = table.find(|s| s.key == key && s.modifiers == modifiers) {
                app.update(open.message);
            }
        }
        self.before = Some(std::mem::replace(&mut self.app, app));
        drop(opening);
    }
}

impl Drop for StartWindow {
    /// Closed on the page of the wait, or on one that says why there are no tabs.
    fn drop(&mut self) {
        restart_window::window_is_gone();
    }
}

impl Application for StartWindow {
    type Message = Action;

    fn title(&self) -> &str {
        self.app.title()
    }

    fn update(&mut self, action: Action) {
        self.app.update(action);
    }

    fn attach_queue(&mut self, queue: Queue<Action>) {
        self.host.queue = Some(queue.clone());
        self.app.attach_queue(queue);
    }

    fn wake(&mut self) {
        self.before = None;
        self.go_on();
        self.app.wake();
    }

    fn wake_on_redraw(&self) -> bool {
        self.app.wake_on_redraw()
    }

    fn wake_is_urgent(&self) -> bool {
        self.app.wake_is_urgent()
    }

    fn close_requested(&mut self) -> CloseDecision {
        self.app.close_requested()
    }

    fn text_scale(&self) -> f32 {
        self.app.text_scale()
    }

    fn viewport_changed(&mut self, width: f32, height: f32) -> bool {
        self.host.viewport = Some((width, height));
        self.app.viewport_changed(width, height)
    }

    fn cell_grid_fit_changed(&mut self, id: &str, fit: CellGridFit) -> bool {
        self.app.cell_grid_fit_changed(id, fit)
    }

    fn layout_changed(&mut self, layout: LayoutReport<'_>) -> bool {
        self.app.layout_changed(layout)
    }

    fn display_contrast_changed(&mut self, contrast: DisplayContrast) -> bool {
        self.host.contrast = Some(contrast);
        self.app.display_contrast_changed(contrast)
    }

    fn appearance_changed(&mut self, appearance: Appearance) -> bool {
        self.host.appearance = Some(appearance);
        self.app.appearance_changed(appearance)
    }

    fn animation_frame(&mut self, frame: AnimationFrame<'_>) -> AnimationUpdate {
        self.app.animation_frame(frame)
    }

    fn cancel_transient(&mut self) -> bool {
        self.app.cancel_transient()
    }

    fn shortcuts(&self) -> Vec<Shortcut<Action>> {
        self.app.shortcuts()
    }

    fn view(&self) -> View<Action> {
        self.app.view()
    }
}

/// ⌘, as the window with the tabs has it.
fn settings_key() -> (Key, Modifiers) {
    let command = Modifiers {
        meta: true,
        ..Modifiers::default()
    };
    (Key::Character(",".to_owned()), command)
}

/// The page of the wait: first nothing, then why there are no tabs yet. It
/// takes no other key: nobody can see which tab would get it.
fn page(wake: impl Fn() + Send + Sync + 'static, settings: Rc<Cell<bool>>) -> WeaveApp {
    daemon_upgrade::no_answer_yet(wake, QUIET, move || {
        let (key, modifiers) = settings_key();
        let settings = Rc::clone(&settings);
        vec![Shortcut::new(
            key,
            modifiers,
            action(move || settings.set(true)),
        )]
    })
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use surface::{Node, Role};
    use surface_app::Runtime;

    use super::*;

    /// A window that says which answer it got.
    fn then(asked: Asked) -> WeaveApp {
        let said = match asked {
            Asked::Silent(err) => err.to_string(),
            _ => "another answer".to_owned(),
        };
        WeaveApp::new(
            || {},
            move |_| move || View::new(Node::new(Role::Text, said.clone()).id("said")),
        )
    }

    fn said(window: &Runtime<StartWindow>) -> Option<String> {
        let id = window.dom().by_id("said")?;
        Some(window.dom().get(id).ok()?.name().to_owned())
    }

    #[test]
    fn a_question_that_panics_is_no_answer() {
        let (wake, wakes) = mpsc::channel();
        let wake = Arc::new(move || {
            let _ = wake.send(());
        });
        let window = StartWindow::asking(wake, || panic!("a mistake"), then);
        let mut window = Runtime::new(window).unwrap();
        assert_eq!(said(&window), None);
        let end = Instant::now() + Duration::from_secs(30);
        while said(&window).is_none() {
            assert!(Instant::now() < end, "the window waits for ever");
            if wakes.recv_timeout(Duration::from_millis(50)).is_ok() {
                window.wake().unwrap();
            }
        }
        let words = said(&window).unwrap();
        assert_eq!(words, "the question ended with an error");
    }

    /// Both channels can be open, and nothing else tells them apart in the wait.
    #[test]
    fn a_preview_is_called_so_from_the_start() {
        use crate::names::{APP, APP_PREVIEW, CLI_PREVIEW};
        assert_eq!(crate::window_title(CLI_PREVIEW), APP_PREVIEW);
        assert_eq!(crate::window_title(CLI), APP);
        let page = page(|| {}, Rc::default());
        assert_eq!(page.title(), crate::window_title(crate::instance_name()));
    }

    /// The record begins while the window is made, so the turn is measured
    /// from before (#435).
    #[test]
    fn the_making_of_the_window_is_in_the_record() {
        let folder = std::env::temp_dir().join(format!("rt-start-record-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let file = folder.join("slow.jsonl");
        let (wake, wakes) = mpsc::channel();
        let wake = Arc::new(move || {
            let _ = wake.send(());
        });
        let kept = file.clone();
        let window = StartWindow::asking(
            wake,
            || Asked::Alone,
            move |asked| {
                std::thread::sleep(Duration::from_millis(200));
                let record = crate::slow_record::Record::with(kept, || false, || false);
                crate::slow_record::watch(&record.unwrap());
                then(asked)
            },
        );
        let mut window = Runtime::new(window).unwrap();
        while said(&window).is_none() {
            wakes.recv_timeout(Duration::from_secs(30)).unwrap();
            window.wake().unwrap();
        }
        crate::slow_record::turn_ends();
        let end = Instant::now() + Duration::from_secs(20);
        let line = loop {
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            if text.ends_with('\n') {
                break text;
            }
            assert!(Instant::now() < end, "no line");
            std::thread::sleep(Duration::from_millis(5));
        };
        let _ = std::fs::remove_dir_all(&folder);
        assert!(line.contains(r#""open window":"#), "{line}");
    }

    /// The next window hears what the host told the first one.
    #[test]
    fn the_window_that_follows_knows_its_host() {
        let heard = Rc::new(Cell::new((None, None, None, false)));
        let told = Rc::clone(&heard);
        let (wake, wakes) = mpsc::channel();
        let wake = Arc::new(move || {
            let _ = wake.send(());
        });
        let (go, held) = mpsc::channel::<()>();
        let held = std::sync::Mutex::new(held);
        let ask = move || {
            let _ = held.lock().unwrap().recv();
            Asked::Alone
        };
        let window = StartWindow::asking(wake, ask, move |_| {
            WeaveApp::new(
                || {},
                move |cx| {
                    let (size, look, contrast) = (told.clone(), told.clone(), told.clone());
                    cx.viewport_changed(move |width, height| {
                        let (_, a, c, q) = size.get();
                        size.set((Some((width, height)), a, c, q));
                        true
                    });
                    cx.on_appearance_changed(move |appearance| {
                        let (s, _, c, q) = look.get();
                        look.set((s, Some(appearance), c, q));
                        true
                    });
                    cx.on_display_contrast_changed(move |to| {
                        let (s, a, _, q) = contrast.get();
                        contrast.set((s, a, Some(to), q));
                        true
                    });
                    cx.attach_queue(move |_| {
                        let (s, a, c, _) = told.get();
                        told.set((s, a, c, true));
                    });
                    || View::new(Node::new(Role::Text, "next").id("said"))
                },
            )
        });
        let mut window = Runtime::new(window).unwrap();
        window.set_viewport(700., 500.).unwrap();
        window.appearance_changed(Appearance::Dark).unwrap();
        window
            .set_display_contrast(DisplayContrast::Increased)
            .unwrap();
        assert_eq!(heard.get(), (None, None, None, false));
        go.send(()).unwrap();
        while said(&window).is_none() {
            wakes.recv_timeout(Duration::from_secs(30)).unwrap();
            window.wake().unwrap();
        }
        let expected = (
            Some((700., 500.)),
            Some(Appearance::Dark),
            Some(DisplayContrast::Increased),
            true,
        );
        assert_eq!(heard.get(), expected);
    }
}
