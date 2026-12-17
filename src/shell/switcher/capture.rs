//! One snapshot per visible Alt+Tab card. A private Wayland queue runs off
//! the UI thread. Never substitute an output capture or match by app/title.
use image::RgbaImage;
use rustix::{
    event::{PollFd, PollFlags, poll},
    fs::{MemfdFlags, memfd_create},
};
use std::{
    collections::HashMap,
    fs::File,
    os::{fd::AsFd, unix::fs::FileExt},
    time::{Duration, Instant},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum, delegate_noop, event_created_child,
    protocol::{
        wl_buffer, wl_callback, wl_output, wl_registry,
        wl_shm::{self, Format},
        wl_shm_pool,
    },
};
use wayland_protocols::ext::{
    foreign_toplevel_list::v1::client::{
        ext_foreign_toplevel_handle_v1::{self as handle, ExtForeignToplevelHandleV1 as Handle},
        ext_foreign_toplevel_list_v1::{self as list, ExtForeignToplevelListV1 as List},
    },
    image_capture_source::v1::client::{
        ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1 as Sources,
        ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Source,
    },
    image_copy_capture::v1::client::{
        ext_image_copy_capture_frame_v1::{self as frame, ExtImageCopyCaptureFrameV1 as Frame},
        ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1 as Manager, Options},
        ext_image_copy_capture_session_v1::{
            self as session, ExtImageCopyCaptureSessionV1 as Session,
        },
    },
};

type Results = async_channel::Sender<(String, RgbaImage)>;

#[derive(Default)]
struct State {
    synced: bool,
    manager: Option<Manager>,
    sources: Option<Sources>,
    shm: Option<wl_shm::WlShm>,
    handles: HashMap<String, Handle>,
    shot: Shot,
}

#[derive(Default)]
struct Shot {
    index: usize,
    width: u32,
    height: u32,
    format: Option<Format>,
    configured: bool,
    ready: bool,
    failed: bool,
}

pub(super) fn snapshots(ids: Vec<String>, results: Results) -> Option<()> {
    if results.is_closed() || std::env::var_os("WAYLAND_SOCKET").is_some() {
        return None;
    }
    let conn = Connection::connect_to_env().ok()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    let mut state = State::default();
    let _registry = conn.display().get_registry(&qh, ());
    // First barrier discovers globals, second receives the initial toplevels.
    for _ in 0..2 {
        state.synced = false;
        conn.display().sync(&qh, ());
        wait(&mut queue, &mut state, &results, |s| s.synced)?;
    }
    let manager = state.manager.take()?;
    let sources = state.sources.take()?;
    let shm = state.shm.take()?;
    for (index, id) in ids.into_iter().enumerate() {
        if results.is_closed() {
            break;
        }
        let Some(handle) = state.handles.get(&id) else {
            continue;
        };
        state.shot = Shot {
            index,
            ..Default::default()
        };
        let source = sources.create_source(handle, &qh, ());
        let session = manager.create_session(&source, Options::empty(), &qh, index);
        source.destroy();
        let image = capture(&mut queue, &mut state, &results, &session, &shm);
        session.destroy();
        if let Some(image) = image {
            results.try_send((id, image)).ok()?;
        }
    }
    Some(())
}

fn wait(
    queue: &mut EventQueue<State>,
    state: &mut State,
    results: &Results,
    done: impl Fn(&State) -> bool,
) -> Option<()> {
    let end = Instant::now() + Duration::from_millis(250);
    while !results.is_closed() {
        queue.dispatch_pending(state).ok()?;
        if state.shot.failed {
            return None;
        }
        if done(state) {
            return Some(());
        }
        let remaining = end.checked_duration_since(Instant::now())?;
        queue.flush().ok()?;
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        let mut fds = [PollFd::from_borrowed_fd(
            guard.connection_fd(),
            PollFlags::IN,
        )];
        if poll(&mut fds, Some(&remaining.try_into().ok()?)).ok()? == 0 {
            return None;
        }
        guard.read().ok()?;
    }
    None
}

// Keep just one full-sized buffer in flight, even on large displays.
fn capture(
    queue: &mut EventQueue<State>,
    state: &mut State,
    results: &Results,
    session: &Session,
    shm: &wl_shm::WlShm,
) -> Option<RgbaImage> {
    wait(queue, state, results, |s| s.shot.configured)?;
    let shot = &state.shot;
    let (width, height, format) = (shot.width, shot.height, shot.format?);
    let bytes = buffer_size(width, height)?;
    let file = File::from(memfd_create("oniniri-preview", MemfdFlags::CLOEXEC).ok()?);
    file.set_len(bytes as u64).ok()?;
    let qh = queue.handle();
    let pool = shm.create_pool(file.as_fd(), bytes as i32, &qh, ());
    let buffer = pool.create_buffer(
        0,
        width as i32,
        height as i32,
        (width * 4) as i32,
        format,
        &qh,
        (),
    );
    pool.destroy();
    let frame = session.create_frame(&qh, shot.index);
    frame.attach_buffer(&buffer);
    frame.damage_buffer(0, 0, width as i32, height as i32);
    frame.capture();
    let ready = wait(queue, state, results, |s| s.shot.ready);
    frame.destroy();
    buffer.destroy();
    ready?;
    if results.is_closed() {
        return None;
    }
    thumbnail(&file, width, height, format)
}

fn buffer_size(width: u32, height: u32) -> Option<u32> {
    if width == 0 || height == 0 || width.max(height) > 16384 {
        return None;
    }
    width
        .checked_mul(height)?
        .checked_mul(4)
        .filter(|&n| n <= 64 * 1024 * 1024)
}

// Sample two rows and columns per output pixel. Avoid copying a second
// full-resolution image or mapping compositor-written memory into Rust.
fn thumbnail(file: &File, w: u32, h: u32, format: Format) -> Option<RgbaImage> {
    let scale = (720.0 / w as f32).min(448.0 / h as f32).min(1.);
    let width = (w as f32 * scale).round().max(1.) as u32;
    let height = (h as f32 * scale).round().max(1.) as u32;
    let mut image = RgbaImage::new(width, height);
    let stride = w as usize * 4;
    let mut rows = [vec![0u8; stride], vec![0u8; stride]];
    let samples = |i, src, dst| [1u32, 3].map(|q| ((4 * i + q) * src / (4 * dst)) as usize);
    let columns: Vec<_> = (0..width).map(|x| samples(x, w, width)).collect();
    for (y, out) in image.rows_mut().enumerate() {
        for (row, src) in rows.iter_mut().zip(samples(y as u32, h, height)) {
            file.read_exact_at(row, (src * stride) as u64).ok()?;
        }
        for (pixel, &[a, b]) in out.zip(&columns) {
            let color = |i: usize| {
                let p = a * 4 + i;
                let q = b * 4 + i;
                ((rows[0][p] as u16
                    + rows[0][q] as u16
                    + rows[1][p] as u16
                    + rows[1][q] as u16
                    + 2)
                    / 4) as u8
            };
            // GPUI consumes straight BGRA, Wayland supplies native-endian
            // premultiplied words. X formats have an unused high byte.
            let mut bgra = [color(0), color(1), color(2), color(3)];
            if cfg!(target_endian = "big") {
                bgra.reverse();
            }
            if matches!(format, Format::Xbgr8888 | Format::Abgr8888) {
                bgra.swap(0, 2);
            }
            if matches!(format, Format::Xrgb8888 | Format::Xbgr8888) {
                bgra[3] = 255;
            } else if let alpha @ 1..=254 = bgra[3] {
                for c in &mut bgra[..3] {
                    *c = (u16::from(*c) * 255 / u16::from(alpha)).min(255) as u8;
                }
            }
            pixel.0 = bgra;
        }
    }
    Some(image)
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global {
            name, interface, ..
        } = event
        else {
            return;
        };
        match interface.as_str() {
            "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
            "ext_image_copy_capture_manager_v1" => {
                state.manager = Some(registry.bind(name, 1, qh, ()))
            }
            "ext_foreign_toplevel_image_capture_source_manager_v1" => {
                state.sources = Some(registry.bind(name, 1, qh, ()))
            }
            "ext_foreign_toplevel_list_v1" => {
                registry.bind::<List, _, _>(name, 1, qh, ());
            }
            _ => {}
        }
    }
}
impl Dispatch<wl_callback::WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.synced = true;
    }
}
impl Dispatch<List, ()> for State {
    fn event(
        _: &mut Self,
        _: &List,
        _: list::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
    event_created_child!(State, List, [list::EVT_TOPLEVEL_OPCODE => (Handle, ())]);
}
impl Dispatch<Handle, ()> for State {
    fn event(
        state: &mut Self,
        proxy: &Handle,
        event: handle::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            handle::Event::Identifier { identifier } => {
                state.handles.insert(identifier, proxy.clone());
            }
            handle::Event::Closed => {
                state.handles.retain(|_, h| h != proxy);
            }
            _ => {}
        }
    }
}

impl Dispatch<Session, usize> for State {
    fn event(
        state: &mut Self,
        _: &Session,
        event: session::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let s = &mut state.shot;
        if s.index != *index {
            return;
        }
        match event {
            session::Event::BufferSize { width, height } => {
                s.width = width;
                s.height = height;
            }
            session::Event::ShmFormat {
                format: WEnum::Value(f),
            } if matches!(
                f,
                Format::Argb8888 | Format::Xrgb8888 | Format::Abgr8888 | Format::Xbgr8888
            ) =>
            {
                s.format.get_or_insert(f);
            }
            session::Event::Done => s.configured = true,
            session::Event::Stopped => s.failed = true,
            _ => {}
        }
    }
}

impl Dispatch<Frame, usize> for State {
    fn event(
        state: &mut Self,
        _: &Frame,
        event: frame::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if state.shot.index != *index {
            return;
        }
        match event {
            frame::Event::Ready => state.shot.ready = true,
            frame::Event::Failed { .. } => state.shot.failed = true,
            frame::Event::Transform { transform }
                if transform != WEnum::Value(wl_output::Transform::Normal) =>
            {
                state.shot.failed = true
            }
            _ => {}
        }
    }
}
delegate_noop!(State: ignore wl_shm::WlShm);
delegate_noop!(State: ignore wl_shm_pool::WlShmPool);
delegate_noop!(State: ignore wl_buffer::WlBuffer);
delegate_noop!(State: ignore Manager);
delegate_noop!(State: ignore Sources);
delegate_noop!(State: ignore Source);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dimensions_are_bounded_before_allocating_or_reading() {
        assert_eq!(buffer_size(3840, 2160), Some(3840 * 2160 * 4));
        for (width, height) in [(0, 2), (2, 0), (8192, 8192), (u32::MAX, 1)] {
            assert!(buffer_size(width, height).is_none());
        }
    }

    #[test]
    fn preview_samples_bounded_rows_and_converts_to_straight_bgra() {
        let file = File::from(memfd_create("test", MemfdFlags::CLOEXEC).unwrap());
        file.write_all_at(&0x80402010u32.to_ne_bytes(), 0).unwrap();
        for (format, expected) in [
            (Format::Xrgb8888, [16, 32, 64, 255]),
            (Format::Xbgr8888, [64, 32, 16, 255]),
            (Format::Argb8888, [31, 63, 127, 128]),
            (Format::Abgr8888, [127, 63, 31, 128]),
        ] {
            assert_eq!(thumbnail(&file, 1, 1, format).unwrap().as_raw(), &expected);
        }
        assert!(thumbnail(&file, 2, 1, Format::Xrgb8888).is_none());
        file.set_len(1440 * 2 * 4).unwrap();
        let image = thumbnail(&file, 1440, 2, Format::Xrgb8888).unwrap();
        assert_eq!(image.dimensions(), (720, 1));
        assert_eq!(image.get_pixel(0, 0).0, [4, 8, 16, 255]);
    }
}
