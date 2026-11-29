//! Prevents system sleep and display blanking during active video playback.
//!
//! Because mpv runs embedded with `vo=libmpv`, it does not own a native window
//! surface and cannot inhibit idle/screensaver itself. A dedicated worker
//! thread (`playback-inhibitor`) owns, creates, and drops all platform handles
//! (required on Windows for thread-affine `SetThreadExecutionState`), while on
//! Linux a UI-thread Wayland `idle-inhibit-unstable-v1` handle runs alongside
//! session D-Bus and `systemd-logind` inhibitors.

use std::{
    cell::RefCell,
    sync::{Arc, Mutex, Weak, mpsc},
    thread::JoinHandle,
    time::Duration,
};

use slint::ComponentHandle;

use crate::{AppState, AppWindow};

#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicBool;

const RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// Pure playback-to-inhibition transition rule.
///
/// Releases immediately when closed, errored, paused, or ended. While a video
/// is loading, preserves an already-active inhibition across transitions
/// (autoplay next, stream recovery, quality switch) so idle timers do not fire
/// during brief stream handoffs, without inhibiting an initial unplayed load.
pub(super) fn should_inhibit(
    open: bool,
    loading: bool,
    paused: bool,
    ended: bool,
    has_error: bool,
    was_active: bool,
) -> bool {
    if !open || has_error || paused || ended {
        return false;
    }
    !loading || was_active
}

trait WorkerBackend {
    fn acquire(&mut self);
    fn release(&mut self);
    fn needs_retry(&self) -> bool;
}

fn run_worker<B: WorkerBackend>(
    rx: mpsc::Receiver<bool>,
    mut backend: B,
    retry_interval: Duration,
) {
    let mut desired = false;
    loop {
        let first = if desired && backend.needs_retry() {
            match rx.recv_timeout(retry_interval) {
                Ok(next) => Some(next),
                Err(mpsc::RecvTimeoutError::Timeout) => None,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(next) => Some(next),
                Err(mpsc::RecvError) => break,
            }
        };

        if let Some(next) = first {
            // Coalesce rapid pause/unpause toggles to the latest state.
            desired = rx.try_iter().last().unwrap_or(next);
        }

        if desired {
            backend.acquire();
        } else {
            backend.release();
        }
    }

    // Always drop platform handles on this worker thread before exiting.
    backend.release();
}

#[cfg(target_os = "linux")]
mod platform {
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    use super::{
        super::linux_inhibitor::{DisplayInhibitor, IdleInhibitor},
        WorkerBackend,
    };

    pub(super) struct Backend {
        wayland_active: Arc<AtomicBool>,
        display: Option<DisplayInhibitor>,
        idle: Option<IdleInhibitor>,
        display_logged: bool,
        idle_logged: bool,
    }

    impl Backend {
        pub(super) fn new(wayland_active: Arc<AtomicBool>) -> Self {
            Self {
                wayland_active,
                display: None,
                idle: None,
                display_logged: false,
                idle_logged: false,
            }
        }
    }

    impl WorkerBackend for Backend {
        fn acquire(&mut self) {
            let wayland = self.wayland_active.load(Ordering::Acquire);
            if self.display.is_none() && !wayland {
                match DisplayInhibitor::acquire() {
                    Ok(inhibitor) => {
                        self.display = Some(inhibitor);
                        self.display_logged = false;
                    }
                    Err(error) => {
                        let wayland = self.wayland_active.load(Ordering::Acquire);
                        if !wayland && !self.display_logged {
                            eprintln!("Display sleep inhibitor unavailable: {error:#}");
                            self.display_logged = true;
                        }
                    }
                }
            }

            if self.idle.is_none() {
                match IdleInhibitor::acquire() {
                    Ok(inhibitor) => {
                        self.idle = Some(inhibitor);
                        self.idle_logged = false;
                    }
                    Err(error) => {
                        if !self.idle_logged {
                            eprintln!("System idle inhibitor unavailable: {error:#}");
                            self.idle_logged = true;
                        }
                    }
                }
            }
        }

        fn release(&mut self) {
            self.display = None;
            self.idle = None;
            self.display_logged = false;
            self.idle_logged = false;
        }

        fn needs_retry(&self) -> bool {
            let display_missing =
                self.display.is_none() && !self.wayland_active.load(Ordering::Acquire);
            display_missing || self.idle.is_none()
        }
    }
}

#[cfg(not(target_os = "linux"))]
mod platform {
    use super::WorkerBackend;

    pub(super) struct Backend {
        handle: Option<keepawake::KeepAwake>,
        logged: bool,
    }

    impl Backend {
        pub(super) fn new() -> Self {
            Self {
                handle: None,
                logged: false,
            }
        }
    }

    impl WorkerBackend for Backend {
        fn acquire(&mut self) {
            if self.handle.is_some() {
                return;
            }
            match keepawake::Builder::default()
                .display(true)
                .idle(true)
                .reason("Video playback")
                .app_name("SlintYT")
                .app_reverse_domain("io.github.x0ra.slintyt")
                .create()
            {
                Ok(handle) => {
                    self.handle = Some(handle);
                    self.logged = false;
                }
                Err(error) => {
                    if !self.logged {
                        eprintln!("Sleep inhibitor unavailable: {error}");
                        self.logged = true;
                    }
                }
            }
        }

        fn release(&mut self) {
            self.handle = None;
            self.logged = false;
        }

        fn needs_retry(&self) -> bool {
            self.handle.is_none()
        }
    }
}

struct Worker {
    active: bool,
    shutdown: bool,
    sender: Option<mpsc::Sender<bool>>,
    handle: Option<JoinHandle<()>>,
}

pub(crate) struct SleepInhibitor {
    worker: Mutex<Worker>,
    #[cfg(target_os = "linux")]
    wayland: super::wayland_inhibitor::WaylandInhibitor,
}

thread_local! {
    static CURRENT: RefCell<Option<Weak<SleepInhibitor>>> = const { RefCell::new(None) };
}

/// Creates and registers the active window's sleep inhibitor on the UI thread.
pub(crate) fn install(app: &AppWindow) -> Arc<SleepInhibitor> {
    let inhibitor = Arc::new(SleepInhibitor::new(app));
    CURRENT.with(|slot| {
        *slot.borrow_mut() = Some(Arc::downgrade(&inhibitor));
    });
    inhibitor
}

/// Recomputes inhibition from the UI playback state. Must be called on the UI
/// thread.
pub(crate) fn refresh(app: &AppWindow) {
    let current = CURRENT.with(|slot| slot.borrow().as_ref().and_then(Weak::upgrade));
    if let Some(inhibitor) = current {
        inhibitor.refresh_on_ui(app);
    }
}

impl SleepInhibitor {
    fn new(app: &AppWindow) -> Self {
        #[cfg(not(target_os = "linux"))]
        let _ = app;

        let (sender, receiver) = mpsc::channel();
        #[cfg(target_os = "linux")]
        let wayland_active = Arc::new(AtomicBool::new(false));
        #[cfg(target_os = "linux")]
        let wayland = super::wayland_inhibitor::WaylandInhibitor::new(app, wayland_active.clone());

        let spawned = std::thread::Builder::new()
            .name("playback-inhibitor".into())
            .spawn(move || {
                #[cfg(target_os = "linux")]
                let backend = platform::Backend::new(wayland_active);
                #[cfg(not(target_os = "linux"))]
                let backend = platform::Backend::new();
                run_worker(receiver, backend, RETRY_INTERVAL);
            });

        let (sender, handle) = match spawned {
            Ok(handle) => (Some(sender), Some(handle)),
            Err(error) => {
                eprintln!("Could not start playback sleep inhibitor thread: {error}");
                (None, None)
            }
        };

        Self {
            worker: Mutex::new(Worker {
                active: false,
                shutdown: false,
                sender,
                handle,
            }),
            #[cfg(target_os = "linux")]
            wayland,
        }
    }

    fn refresh_on_ui(&self, app: &AppWindow) {
        let state = app.global::<AppState>();
        let mut worker = self.worker.lock().unwrap();
        if worker.shutdown {
            return;
        }
        let next = should_inhibit(
            state.get_player_open(),
            state.get_player_loading(),
            state.get_player_paused(),
            state.get_player_ended(),
            !state.get_player_error().is_empty(),
            worker.active,
        );
        if worker.active == next {
            return;
        }
        worker.active = next;

        // Update Wayland before waking the worker so `wayland_active` is
        // already visible when the worker runs its initial D-Bus attempt.
        #[cfg(target_os = "linux")]
        self.wayland.set_active_on_ui(app, next);

        worker.notify();
    }

    /// Releases any active inhibition from any thread (e.g. session reset).
    pub(crate) fn release(&self) {
        let mut worker = self.worker.lock().unwrap();
        if !worker.active {
            return;
        }
        worker.active = false;
        #[cfg(target_os = "linux")]
        self.wayland.release_async();
        worker.notify();
    }

    pub(crate) fn on_surface_ready(&self) {
        #[cfg(target_os = "linux")]
        self.wayland.on_surface_ready();
    }

    pub(crate) fn on_surface_teardown(&self) {
        #[cfg(target_os = "linux")]
        {
            self.wayland.on_surface_teardown();
            let worker = self.worker.lock().unwrap();
            if worker.active {
                worker.notify();
            }
        }
    }

    /// Disconnects the worker channel so OS handles drop on the worker thread
    /// and returns the thread handle for joining.
    pub(crate) fn begin_shutdown(&self) -> Option<JoinHandle<()>> {
        let mut worker = self.worker.lock().unwrap();
        if worker.shutdown {
            return None;
        }
        worker.shutdown = true;
        worker.active = false;
        #[cfg(target_os = "linux")]
        self.wayland.release_async();
        worker.sender = None;
        worker.handle.take()
    }
}

impl Worker {
    fn notify(&self) {
        if let Some(sender) = &self.sender {
            let _ = sender.send(self.active);
        }
    }
}

impl Drop for SleepInhibitor {
    fn drop(&mut self) {
        if let Some(handle) = self.begin_shutdown() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    #[test]
    fn inhibition_follows_playback_lifecycle() {
        // Player closed.
        assert!(!should_inhibit(false, false, false, false, false, false));
        // Opening a video stays inactive until loaded.
        assert!(!should_inhibit(true, true, false, false, false, false));
        // Loaded and playing acquires.
        assert!(should_inhibit(true, false, false, false, false, false));
        // Loaded paused stays inactive.
        assert!(!should_inhibit(true, false, true, false, false, false));
        // Pausing releases.
        assert!(!should_inhibit(true, false, true, false, false, true));
        // Unpausing acquires.
        assert!(should_inhibit(true, false, false, false, false, false));
        // Autoplay / quality switch / recovery while playing stays held across load.
        assert!(should_inhibit(true, true, false, false, false, true));
        // Quality switch while paused stays released.
        assert!(!should_inhibit(true, true, true, false, false, false));
        // Reaching EOF without autoplay releases.
        assert!(!should_inhibit(true, false, false, true, false, true));
        // Post-EOF toggle while still ended cannot re-acquire.
        assert!(!should_inhibit(true, false, false, true, false, false));
        // Replay clears ended and re-acquires.
        assert!(should_inhibit(true, false, false, false, false, false));
        // Stream error releases even during transition load.
        assert!(!should_inhibit(true, true, false, false, true, true));
        assert!(!should_inhibit(true, false, false, false, true, true));
        // Closing player releases even while loading or playing.
        assert!(!should_inhibit(false, false, false, false, false, true));
        assert!(!should_inhibit(false, true, false, false, false, true));
    }

    struct FakeBackend {
        events: Arc<Mutex<Vec<&'static str>>>,
        fail_attempts: Arc<AtomicUsize>,
        held: bool,
    }

    impl WorkerBackend for FakeBackend {
        fn acquire(&mut self) {
            if self.held {
                return;
            }
            let remaining = self.fail_attempts.load(Ordering::Acquire);
            if remaining > 0 {
                self.fail_attempts.fetch_sub(1, Ordering::AcqRel);
                self.events.lock().unwrap().push("fail");
                return;
            }
            self.held = true;
            self.events.lock().unwrap().push("acquire");
        }

        fn release(&mut self) {
            self.held = false;
            self.events.lock().unwrap().push("release");
        }

        fn needs_retry(&self) -> bool {
            !self.held
        }
    }

    #[test]
    fn worker_coalesces_toggles_retries_and_releases_on_disconnect() {
        let events = Arc::new(Mutex::new(Vec::new()));
        let fail_attempts = Arc::new(AtomicUsize::new(1));
        let (tx, rx) = mpsc::channel();
        let backend = FakeBackend {
            events: events.clone(),
            fail_attempts: fail_attempts.clone(),
            held: false,
        };

        // Queue rapid toggles before spawning so the worker coalesces them to `true`.
        tx.send(true).unwrap();
        tx.send(false).unwrap();
        tx.send(true).unwrap();

        let worker = std::thread::spawn(move || {
            run_worker(rx, backend, Duration::from_millis(20));
        });

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            if events.lock().unwrap().contains(&"acquire") {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        drop(tx);
        worker.join().unwrap();

        assert_eq!(*events.lock().unwrap(), vec!["fail", "acquire", "release"]);
    }
}
