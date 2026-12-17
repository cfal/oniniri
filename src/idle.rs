//! A user idle inhibitor bound to one Wayland surface.
//!
//! The bar creates an [`Inhibitor`] while its eye toggle is enabled and drops it
//! to release the inhibition. It uses the compositor's
//! `zwp_idle_inhibit_manager_v1` global through the existing GPUI Wayland
//! display connection, without taking ownership of GPUI's surface or running
//! its event loop.
//!
//! [`IdleCache`] keeps the guest connection, `wl_registry` and bound idle
//! inhibit manager alive for one display so repeated enable/disable cycles do
//! not create a new registry or perform another registry roundtrip.
//!
//! Locking before suspend is left to swayidle, exactly as with any other
//! Wayland idle inhibitor: this only asks the compositor not to consider the
//! output idle while the bar's surface is visible.

use std::ffi::{c_int, c_short, c_ulong, c_void};
use std::io;
use std::os::fd::{AsFd, AsRawFd, BorrowedFd};
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use raw_window_handle::{
    HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
};
use wayland_backend::client::{Backend, ObjectId, WaylandError};
use wayland_client::protocol::{wl_callback, wl_registry, wl_surface};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::wp::idle_inhibit::zv1::client::zwp_idle_inhibit_manager_v1::{
    self, ZwpIdleInhibitManagerV1,
};
use wayland_protocols::wp::idle_inhibit::zv1::client::zwp_idle_inhibitor_v1::ZwpIdleInhibitorV1;

/// Upper bound for registry discovery and request flushing. A normal local
/// compositor replies in well under a millisecond; a stalled compositor must
/// never freeze the bar's UI thread indefinitely.
const SYNC_TIMEOUT: Duration = Duration::from_millis(500);

/// Upper bound on events handled during one bounded roundtrip, so a chatty or
/// malicious server cannot keep us spinning until the deadline.
const MAX_EVENTS: usize = 4096;

const POLLIN: c_short = 0x0001;
const POLLOUT: c_short = 0x0004;
const POLLNVAL: c_short = 0x0020;

#[repr(C)]
struct PollFd {
    fd: c_int,
    events: c_short,
    revents: c_short,
}

unsafe extern "C" {
    fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
}

/// A Wayland idle inhibitor for the surface of one GPUI window.
///
/// Dropping the value destroys the `zwp_idle_inhibitor_v1` object, which
/// releases the inhibition. If the window's surface is destroyed first, the
/// compositor stops honoring the inhibitor; dropping the value remains safe
/// as long as the Wayland display connection is still alive.
pub struct Inhibitor {
    // Kept alive so destroying the inhibitor can flush its destroy request.
    connection: Connection,
    inhibitor: Option<ZwpIdleInhibitorV1>,
}

impl Inhibitor {
    /// Inhibit idle behavior for the given window's Wayland surface.
    ///
    /// This convenience constructor discovers globals and binds the manager for
    /// a single inhibitor. When toggling repeatedly, hold one [`IdleCache`] for
    /// the display/window and use [`IdleCache::inhibit`] instead.
    ///
    /// Returns an error when the window is not on Wayland, when the compositor
    /// does not advertise `zwp_idle_inhibit_manager_v1`, or when the bounded
    /// Wayland synchronization fails.
    pub fn new(window: &gpui::Window) -> Result<Self> {
        let (window_handle, display_handle) = wayland_handles(window)?;
        let (surface, display) =
            raw_wayland_pointers(window_handle.as_raw(), display_handle.as_raw())?;
        let deadline = Instant::now()
            .checked_add(SYNC_TIMEOUT)
            .ok_or_else(|| anyhow!("idle inhibitor timeout is too large"))?;

        // SAFETY:
        // - `surface` comes from `window.window_handle()`, whose guard stays
        //   alive until this function returns. GPUI's surface therefore
        //   outlives the request that passes it to the compositor. We never
        //   destroy or reparent the surface.
        // - `display` is GPUI's live Wayland display. The returned `Inhibitor`
        //   keeps a guest backend referencing it and must be dropped while
        //   GPUI's display connection is still alive.
        let result = unsafe { Self::from_raw_wayland(surface, display, deadline) };
        let _ = (&window_handle, &display_handle);
        result
    }

    /// Create a one-shot cache and inhibitor from raw Wayland pointers.
    ///
    /// # Safety
    ///
    /// `surface` must be a live `wl_surface` on `display` until this function
    /// returns. `display` must stay live until the returned [`Inhibitor`] is
    /// dropped.
    unsafe fn from_raw_wayland(
        surface: NonNull<c_void>,
        display: NonNull<c_void>,
        deadline: Instant,
    ) -> Result<Self> {
        // SAFETY: Guarantees are forwarded from this function's caller.
        let cache = unsafe { IdleCache::from_raw_wayland(display, deadline) }?;
        // SAFETY: Guarantees are forwarded from this function's caller.
        unsafe { cache.inhibit_raw(surface, deadline) }
    }
}

impl Drop for Inhibitor {
    fn drop(&mut self) {
        if let Some(inhibitor) = self.inhibitor.take() {
            inhibitor.destroy();
            // A non-blocking best-effort flush makes disabling immediate.
            // Any remainder stays in libwayland's shared output buffer and is
            // flushed by GPUI's normal loop, or discarded when the surface or
            // connection goes away.
            let _ = self.connection.flush();
        }
    }
}

/// Cached Wayland idle-inhibit discovery and manager for one live display.
///
/// Creating a cache performs one registry roundtrip and binds
/// `zwp_idle_inhibit_manager_v1` once. Each call to [`IdleCache::inhibit`]
/// reuses that registry and manager, so repeated enable/disable cycles neither
/// create another server-side `wl_registry` nor perform another roundtrip.
///
/// Keep one cache alongside the bar's window/display and drop it before GPUI
/// tears down the Wayland display connection; it owns a guest backend
/// referencing that display. Windows passed to [`IdleCache::inhibit`] must
/// belong to the cache's display.
pub struct IdleCache {
    connection: Connection,
    _registry: wl_registry::WlRegistry,
    manager: Option<ZwpIdleInhibitManagerV1>,
    queue_handle: QueueHandle<Discovery>,
}

impl IdleCache {
    /// Discover and bind the idle inhibit manager for `window`'s display.
    pub fn new(window: &gpui::Window) -> Result<Self> {
        let (window_handle, display_handle) = wayland_handles(window)?;
        let (_surface, display) =
            raw_wayland_pointers(window_handle.as_raw(), display_handle.as_raw())?;
        let deadline = Instant::now()
            .checked_add(SYNC_TIMEOUT)
            .ok_or_else(|| anyhow!("idle inhibitor timeout is too large"))?;

        // SAFETY: `display` is GPUI's live display; the cache is returned to
        // the caller and must be dropped while that display is alive.
        let result = unsafe { Self::from_raw_wayland(display, deadline) };
        let _ = (&window_handle, &display_handle);
        result
    }

    /// Inhibit idle behavior for a window on this cache's display.
    ///
    /// Returns an error if the window is on another display, is not Wayland,
    /// its surface is gone, or the bounded Wayland flush fails.
    pub fn inhibit(&self, window: &gpui::Window) -> Result<Inhibitor> {
        let (window_handle, display_handle) = wayland_handles(window)?;
        let (surface, display) =
            raw_wayland_pointers(window_handle.as_raw(), display_handle.as_raw())?;
        if self.connection.backend().display_ptr().cast::<c_void>() != display.as_ptr() {
            bail!("idle cache belongs to a different Wayland display");
        }
        let deadline = Instant::now()
            .checked_add(SYNC_TIMEOUT)
            .ok_or_else(|| anyhow!("idle inhibitor timeout is too large"))?;

        // SAFETY: The display identity check above confirms `surface` belongs
        // to the same live display as this cache; the window handle guard stays
        // alive across the call.
        let result = unsafe { self.inhibit_raw(surface, deadline) };
        let _ = (&window_handle, &display_handle);
        result
    }

    /// Build the cached guest connection, registry and manager.
    ///
    /// # Safety
    ///
    /// `display` must be a live `wl_display` until the returned cache is
    /// dropped.
    unsafe fn from_raw_wayland(display: NonNull<c_void>, deadline: Instant) -> Result<Self> {
        // SAFETY: The caller guarantees `display` is live for at least as long
        // as the returned cache holds this backend. `from_foreign_display`
        // runs in guest mode, creates its own event queue, and does not take
        // ownership of or close GPUI's connection.
        let backend = unsafe { Backend::from_foreign_display(display.as_ptr().cast()) };
        let connection = Connection::from_backend(backend);
        let mut queue = connection.new_event_queue::<Discovery>();
        let qh = queue.handle();

        let display_proxy = connection.display();
        let registry = display_proxy.get_registry(&qh, ());
        if !registry.is_alive() {
            bail!("failed to create Wayland registry object");
        }

        let mut discovery = Discovery::default();
        roundtrip_bounded(&connection, &mut queue, &mut discovery, deadline)
            .context("failed to discover Wayland globals")?;

        let Some(manager_global) = discovery.manager else {
            bail!("compositor does not advertise zwp_idle_inhibit_manager_v1");
        };

        let manager: ZwpIdleInhibitManagerV1 =
            registry.bind(manager_global.name, manager_global.version.min(1), &qh, ());
        if !manager.is_alive() {
            bail!("failed to bind zwp_idle_inhibit_manager_v1");
        }

        // Construct the cache before the fallible final flush so a failure
        // still queues manager destruction through Drop.
        let cache = Self {
            connection,
            _registry: registry,
            manager: Some(manager),
            queue_handle: qh,
        };
        flush_until(&cache.connection, deadline)
            .context("failed to bind Wayland idle inhibitor manager")?;
        Ok(cache)
    }

    /// Create an inhibitor using the cached manager.
    ///
    /// # Safety
    ///
    /// `surface` must be a live `wl_surface` on this cache's display until this
    /// function returns.
    unsafe fn inhibit_raw(&self, surface: NonNull<c_void>, deadline: Instant) -> Result<Inhibitor> {
        let Some(manager) = self.manager.as_ref() else {
            bail!("Wayland idle inhibitor manager is not available");
        };

        // SAFETY: The caller guarantees `surface` is a valid `wl_proxy` for a
        // `wl_surface` on this cache's display and remains valid for this call.
        // The returned `ObjectId` checks liveness through the proxy's shared
        // owner flag when the surface is managed by wayland-rs.
        let surface_id = unsafe {
            ObjectId::from_ptr(wl_surface::WlSurface::interface(), surface.as_ptr().cast())
        }
        .map_err(|_| anyhow!("window handle is not a valid Wayland surface"))?;
        let surface_proxy = wl_surface::WlSurface::from_id(&self.connection, surface_id)
            .map_err(|_| anyhow!("failed to wrap window's Wayland surface"))?;

        if !surface_proxy.is_alive() {
            bail!("window's Wayland surface is no longer alive");
        }

        let inhibitor = manager.create_inhibitor(&surface_proxy, &self.queue_handle, ());
        // Construct the Drop guard before the fallible flush: if flushing the
        // create request fails, Drop still queues the inhibitor destroy request
        // after it, so a later GPUI flush cannot leave an inhibitor behind.
        let guard = Inhibitor {
            connection: self.connection.clone(),
            inhibitor: Some(inhibitor),
        };
        // `surface_proxy` is only a borrowed view of GPUI's proxy. Dropping it
        // does not destroy the surface or touch its event queue.
        drop(surface_proxy);

        if !guard
            .inhibitor
            .as_ref()
            .is_some_and(|inhibitor| inhibitor.is_alive())
        {
            bail!("failed to create Wayland idle inhibitor");
        }

        flush_until(&guard.connection, deadline)
            .context("failed to send Wayland idle inhibitor")?;
        Ok(guard)
    }
}

impl Drop for IdleCache {
    fn drop(&mut self) {
        if let Some(manager) = self.manager.take() {
            manager.destroy();
            let _ = self.connection.flush();
        }
    }
}

/// Acquire both raw handle guards from a window.
fn wayland_handles(
    window: &(impl HasWindowHandle + HasDisplayHandle),
) -> Result<(
    raw_window_handle::WindowHandle<'_>,
    raw_window_handle::DisplayHandle<'_>,
)> {
    let window_handle = window
        .window_handle()
        .map_err(handle_error)
        .context("window has no raw window handle")?;
    let display_handle = window
        .display_handle()
        .map_err(handle_error)
        .context("window has no raw display handle")?;
    Ok((window_handle, display_handle))
}

/// Extract the `wl_surface` and `wl_display` pointers from raw handles.
fn raw_wayland_pointers(
    window_handle: RawWindowHandle,
    display_handle: RawDisplayHandle,
) -> Result<(NonNull<c_void>, NonNull<c_void>)> {
    let surface = match window_handle {
        RawWindowHandle::Wayland(handle) => handle.surface,
        _ => bail!("idle inhibitor requires a Wayland window"),
    };
    let display = match display_handle {
        RawDisplayHandle::Wayland(handle) => handle.display,
        _ => bail!("idle inhibitor requires a Wayland display"),
    };
    Ok((surface, display))
}

fn handle_error(err: HandleError) -> anyhow::Error {
    anyhow!("raw handle unavailable: {err}")
}

#[derive(Debug, Clone, Copy)]
struct ManagerGlobal {
    name: u32,
    version: u32,
}

#[derive(Default)]
struct Discovery {
    manager: Option<ManagerGlobal>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Discovery {
    fn event(
        state: &mut Self,
        _registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                if interface == "zwp_idle_inhibit_manager_v1"
                    && version >= 1
                    && state.manager.is_none()
                {
                    state.manager = Some(ManagerGlobal { name, version });
                }
            }
            wl_registry::Event::GlobalRemove { name }
                if state.manager.is_some_and(|manager| manager.name == name) =>
            {
                state.manager = None;
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, Arc<AtomicBool>> for Discovery {
    fn event(
        _state: &mut Self,
        _callback: &wl_callback::WlCallback,
        event: wl_callback::Event,
        done: &Arc<AtomicBool>,
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
        if let wl_callback::Event::Done { .. } = event {
            done.store(true, Ordering::Release);
        }
    }
}

impl Dispatch<ZwpIdleInhibitManagerV1, ()> for Discovery {
    fn event(
        _state: &mut Self,
        _manager: &ZwpIdleInhibitManagerV1,
        _event: zwp_idle_inhibit_manager_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpIdleInhibitorV1, ()> for Discovery {
    fn event(
        _state: &mut Self,
        _inhibitor: &ZwpIdleInhibitorV1,
        _event: wayland_protocols::wp::idle_inhibit::zv1::client::zwp_idle_inhibitor_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

/// Perform a Wayland roundtrip on `queue` with a hard deadline.
fn roundtrip_bounded(
    connection: &Connection,
    queue: &mut EventQueue<Discovery>,
    state: &mut Discovery,
    deadline: Instant,
) -> Result<()> {
    let done = Arc::new(AtomicBool::new(false));
    let display = connection.display();
    let callback = display.sync(&queue.handle(), done.clone());
    if !callback.is_alive() {
        bail!("failed to send Wayland sync request");
    }
    flush_until(connection, deadline)?;

    let mut dispatched = 0usize;
    loop {
        let count = queue
            .dispatch_pending(state)
            .map_err(|err| anyhow!("Wayland dispatch failed: {err}"))?;
        dispatched = dispatched.saturating_add(count);
        if dispatched > MAX_EVENTS {
            bail!("Wayland sync received too many events");
        }
        if done.load(Ordering::Acquire) {
            return Ok(());
        }
        if Instant::now() >= deadline {
            bail!("Wayland sync timed out");
        }

        let Some(guard) = queue.prepare_read() else {
            // Another thread read events or an inner queue item is pending.
            // `dispatch_pending` above drains our queue; yield briefly instead
            // of spinning at full speed until the deadline.
            std::thread::yield_now();
            continue;
        };

        let Some(revents) = poll_fd_until(guard.connection_fd(), POLLIN, deadline)? else {
            bail!("Wayland sync timed out");
        };
        if revents & POLLNVAL != 0 {
            bail!("Wayland display fd is invalid");
        }

        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) => bail!("Wayland read failed: {err}"),
        }
    }
}

/// Flush outgoing requests without blocking past `deadline`.
fn flush_until(connection: &Connection, deadline: Instant) -> Result<()> {
    loop {
        if Instant::now() >= deadline {
            bail!("Wayland flush timed out");
        }
        match connection.flush() {
            Ok(()) => return Ok(()),
            Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {
                let Some(revents) = poll_fd_until(connection.as_fd(), POLLOUT, deadline)? else {
                    bail!("Wayland flush timed out");
                };
                if revents & POLLNVAL != 0 {
                    bail!("Wayland display fd is invalid");
                }
            }
            Err(err) => bail!("Wayland flush failed: {err}"),
        }
    }
}

/// Poll one fd until `events` is ready or `deadline` passes.
///
/// Returns `Ok(None)` on timeout and `Ok(Some(revents))` when poll reported
/// readiness. Retries on `EINTR` using the remaining deadline.
fn poll_fd_until(
    fd: BorrowedFd<'_>,
    events: c_short,
    deadline: Instant,
) -> io::Result<Option<c_short>> {
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        let millis = remaining.as_millis().clamp(1, c_int::MAX as u128) as c_int;
        let mut poll_fd = PollFd {
            fd: fd.as_raw_fd(),
            events,
            revents: 0,
        };
        // SAFETY: `poll_fd` is a valid pointer to one initialized `pollfd`
        // for the duration of the call.
        let ready = unsafe { poll(&mut poll_fd, 1, millis) };
        if ready > 0 {
            return Ok(Some(poll_fd.revents));
        }
        if ready == 0 {
            return Ok(None);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(err);
    }
}

#[cfg(test)]
mod tests;
