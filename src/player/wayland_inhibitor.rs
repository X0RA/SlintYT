//! Wayland `idle-inhibit-unstable-v1` (`zwp_idle_inhibit_manager_v1`) support.
//!
//! All Wayland objects are created and destroyed exclusively on the Slint UI
//! thread using a guest `wl_display` connection with its own private
//! `wl_event_queue`. Active inhibitors are synchronously destroyed in
//! `RenderingTeardown` before winit tears down `wl_surface` / `wl_display`.

use std::{
    cell::RefCell,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use anyhow::{Context, Result};
use raw_window_handle::{HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle};
use slint::ComponentHandle;
use wayland_backend::client::{Backend, ObjectId};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    protocol::{wl_registry, wl_surface::WlSurface},
};
use wayland_protocols::wp::idle_inhibit::zv1::client::{
    zwp_idle_inhibit_manager_v1::ZwpIdleInhibitManagerV1, zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1,
};

use crate::AppWindow;

struct RegistryState {
    manager: Option<ZwpIdleInhibitManagerV1>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for RegistryState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
            && interface == ZwpIdleInhibitManagerV1::interface().name
            && state.manager.is_none()
            && version >= 1
        {
            state.manager = Some(registry.bind::<ZwpIdleInhibitManagerV1, _, _>(name, 1, qh, ()));
        }
    }
}

wayland_client::delegate_noop!(RegistryState: ZwpIdleInhibitManagerV1);
wayland_client::delegate_noop!(RegistryState: ZwpIdleInhibitorV1);

struct Surface {
    inhibitor: Option<ZwpIdleInhibitorV1>,
    manager: ZwpIdleInhibitManagerV1,
    surface: WlSurface,
    queue: EventQueue<RegistryState>,
    conn: Connection,
}

impl Surface {
    fn create(app: &AppWindow) -> Result<Option<Self>> {
        let window_handle = app.window().window_handle();
        let Ok(display_handle) = window_handle.display_handle() else {
            return Ok(None);
        };
        let Ok(raw_window_handle) = window_handle.window_handle() else {
            return Ok(None);
        };
        let (RawDisplayHandle::Wayland(display), RawWindowHandle::Wayland(window)) =
            (display_handle.as_raw(), raw_window_handle.as_raw())
        else {
            return Ok(None);
        };

        let display_ptr = display.display.as_ptr().cast();
        // SAFETY: `wl_display` belongs to Slint/winit and remains valid until
        // `RenderingTeardown`, where this `Surface` is synchronously
        // dropped before winit tears down the surface and display. Guest mode
        // does not disconnect `wl_display` on drop.
        let backend = unsafe { Backend::from_foreign_display(display_ptr) };
        let conn = Connection::from_backend(backend);

        // Private event queue keeps our registry roundtrip isolated from winit.
        let mut queue: EventQueue<RegistryState> = conn.new_event_queue();
        let qh = queue.handle();
        let wl_display = conn.display();
        let registry = wl_display.get_registry(&qh, ());
        let mut state = RegistryState { manager: None };
        queue
            .roundtrip(&mut state)
            .context("Wayland idle-inhibit registry roundtrip failed")?;

        // The registry has no protocol destructor on older compositors.
        // Stop receiving globals on our private queue after discovery.
        conn.backend().destroy_object(&registry.id())?;

        let Some(manager) = state.manager else {
            return Ok(None);
        };

        let surface_ptr = window.surface.as_ptr().cast();
        // SAFETY: `wl_surface` belongs to winit and stays valid until
        // `RenderingTeardown`. `ObjectId::from_ptr` is non-owning, so dropping
        // the guest connection never destroys winit's surface.
        let surface_id = unsafe { ObjectId::from_ptr(WlSurface::interface(), surface_ptr) }
            .context("Could not wrap Wayland wl_surface")?;
        let surface = WlSurface::from_id(&conn, surface_id)
            .context("Could not create non-owning WlSurface proxy")?;

        Ok(Some(Self {
            inhibitor: None,
            manager,
            surface,
            queue,
            conn,
        }))
    }

    fn set_active(&mut self, active: bool) {
        if active == self.inhibitor.is_some() {
            return;
        }
        if active {
            self.inhibitor = Some(self.manager.create_inhibitor(
                &self.surface,
                &self.queue.handle(),
                (),
            ));
        } else if let Some(inhibitor) = self.inhibitor.take() {
            inhibitor.destroy();
        }
        // Winit flushes this shared display again if the socket is full.
        let _ = self.conn.flush();
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        self.set_active(false);
        self.manager.destroy();
        let _ = self.conn.flush();
    }
}

#[derive(Default)]
struct UiState {
    surface_ready: bool,
    surface: Option<Surface>,
    probed: bool,
}

thread_local! {
    static UI_STATE: RefCell<UiState> = RefCell::new(UiState::default());
}

#[derive(Clone)]
pub(super) struct WaylandInhibitor {
    weak: slint::Weak<AppWindow>,
    desired: Arc<AtomicBool>,
    active: Arc<AtomicBool>,
}

impl WaylandInhibitor {
    pub(super) fn new(app: &AppWindow, active: Arc<AtomicBool>) -> Self {
        Self {
            weak: app.as_weak(),
            desired: Arc::new(AtomicBool::new(false)),
            active,
        }
    }

    /// Reconciles immediately on the UI thread (outside winit's render borrow)
    /// so `active` is updated before waking the background worker thread.
    pub(super) fn set_active_on_ui(&self, app: &AppWindow, desired: bool) {
        self.desired.store(desired, Ordering::Release);
        self.reconcile(app);
    }

    /// Requests release from any thread (e.g. session reset or shutdown).
    pub(super) fn release_async(&self) {
        self.desired.store(false, Ordering::Release);
        let this = self.clone();
        let _ = self.weak.upgrade_in_event_loop(move |app| {
            this.reconcile(&app);
        });
    }

    /// Called from `RenderingState::RenderingSetup` on the UI thread.
    /// Defers the Wayland roundtrip to the event loop to avoid re-entering
    /// winit's rendering borrow.
    pub(super) fn on_surface_ready(&self) {
        UI_STATE.with(|cell| {
            cell.borrow_mut().surface_ready = true;
        });
        let this = self.clone();
        let _ = self.weak.upgrade_in_event_loop(move |app| {
            this.reconcile(&app);
        });
    }

    /// Called synchronously from `RenderingState::RenderingTeardown` on the UI
    /// thread so the inhibitor, manager, and guest connection are destroyed
    /// before winit destroys `wl_surface` / `wl_display`.
    pub(super) fn on_surface_teardown(&self) {
        UI_STATE.with(|cell| {
            let mut state = cell.borrow_mut();
            *state = UiState::default();
        });
        self.active.store(false, Ordering::Release);
    }

    fn reconcile(&self, app: &AppWindow) {
        let desired = self.desired.load(Ordering::Acquire);
        UI_STATE.with(|cell| {
            let mut state = cell.borrow_mut();
            if desired && state.surface_ready && !state.probed {
                state.probed = true;
                match Surface::create(app) {
                    Ok(surface) => state.surface = surface,
                    Err(error) => eprintln!("Wayland idle inhibitor unavailable: {error:#}"),
                }
            }
            if let Some(surface) = &mut state.surface {
                surface.set_active(desired);
            }
            self.active
                .store(desired && state.surface.is_some(), Ordering::Release);
        });
    }
}
