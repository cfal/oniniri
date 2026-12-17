use super::*;

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::Mutex;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread::{self, JoinHandle};

use raw_window_handle::{
    DisplayHandle, HandleError, HasDisplayHandle, HasWindowHandle, RawDisplayHandle,
    RawWindowHandle, WaylandDisplayHandle, WaylandWindowHandle, WindowHandle,
};
use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_compositor;
use wayland_client::protocol::wl_surface;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Seen {
    Sync {
        callback: u32,
    },
    GetRegistry {
        id: u32,
    },
    Bind {
        registry: u32,
        name: u32,
        interface: String,
        version: u32,
        id: u32,
    },
    CreateSurface {
        compositor: u32,
        id: u32,
    },
    CreateInhibitor {
        manager: u32,
        id: u32,
        surface: u32,
    },
    Destroy {
        object: u32,
        interface: String,
    },
    Other {
        object: u32,
        opcode: u16,
        interface: String,
    },
}

#[derive(Debug, Clone, Copy)]
struct ServerConfig {
    advertise_compositor: bool,
    advertise_idle_inhibit: bool,
    answer_syncs: usize,
}

impl ServerConfig {
    fn both() -> Self {
        Self {
            advertise_compositor: true,
            advertise_idle_inhibit: true,
            answer_syncs: usize::MAX,
        }
    }
}

struct FakeServer {
    history: Arc<Mutex<Vec<Seen>>>,
    notify: Receiver<()>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl FakeServer {
    fn start(config: ServerConfig) -> (UnixStream, Self) {
        let (client, server) = UnixStream::pair().expect("socket pair");
        let history = Arc::new(Mutex::new(Vec::new()));
        let (notify, notifications) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let thread = {
            let history = history.clone();
            let stop = stop.clone();
            thread::spawn(move || {
                run_server(server, config, history, notify, stop);
            })
        };
        (
            client,
            Self {
                history,
                notify: notifications,
                stop,
                thread: Some(thread),
            },
        )
    }

    fn snapshot(&self) -> Vec<Seen> {
        self.history.lock().unwrap().clone()
    }

    fn wait_for(&self, predicate: impl Fn(&[Seen]) -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            if predicate(&self.history.lock().unwrap()) {
                return;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            assert!(
                !remaining.is_zero(),
                "timed out; seen: {:?}",
                self.snapshot()
            );
            match self.notify.recv_timeout(remaining) {
                Ok(()) => {}
                Err(err) => panic!("timed out ({err}); seen: {:?}", self.snapshot()),
            }
        }
    }
}

impl Drop for FakeServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn record(history: &Mutex<Vec<Seen>>, notify: &Sender<()>, event: Seen) {
    history.lock().unwrap().push(event);
    let _ = notify.send(());
}

fn run_server(
    mut stream: UnixStream,
    config: ServerConfig,
    history: Arc<Mutex<Vec<Seen>>>,
    notify: Sender<()>,
    stop: Arc<AtomicBool>,
) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(20)));
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 512];
    let mut interfaces: HashMap<u32, String> = HashMap::new();
    interfaces.insert(1, "wl_display".to_string());
    let mut answer_syncs = config.answer_syncs;

    while !stop.load(Ordering::Acquire) {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(count) => {
                buffer.extend_from_slice(&chunk[..count]);
                loop {
                    if buffer.len() < 8 {
                        break;
                    }
                    let object = read_u32(&buffer, 0).unwrap();
                    let word = read_u32(&buffer, 4).unwrap();
                    let size = (word >> 16) as usize;
                    let opcode = (word & 0xffff) as u16;
                    if size < 8 || !size.is_multiple_of(4) || size > 1 << 20 {
                        return;
                    }
                    if buffer.len() < size {
                        break;
                    }
                    let payload = buffer[8..size].to_vec();
                    buffer.drain(..size);
                    handle_client_message(
                        &mut stream,
                        &mut interfaces,
                        &mut answer_syncs,
                        &config,
                        &history,
                        &notify,
                        object,
                        opcode,
                        &payload,
                    );
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn handle_client_message(
    stream: &mut UnixStream,
    interfaces: &mut HashMap<u32, String>,
    answer_syncs: &mut usize,
    config: &ServerConfig,
    history: &Mutex<Vec<Seen>>,
    notify: &Sender<()>,
    object: u32,
    opcode: u16,
    payload: &[u8],
) {
    let interface = interfaces.get(&object).cloned().unwrap_or_default();
    match (interface.as_str(), opcode) {
        ("wl_display", 0) => {
            let Some(callback) = read_u32(payload, 0) else {
                return;
            };
            record(history, notify, Seen::Sync { callback });
            interfaces.insert(callback, "wl_callback".to_string());
            if *answer_syncs > 0 {
                *answer_syncs -= 1;
                send_sync_done(stream, callback);
            }
        }
        ("wl_display", 1) => {
            let Some(registry) = read_u32(payload, 0) else {
                return;
            };
            record(history, notify, Seen::GetRegistry { id: registry });
            interfaces.insert(registry, "wl_registry".to_string());
            let mut name = 1;
            if config.advertise_compositor {
                send_global(stream, registry, name, "wl_compositor", 4);
                name += 1;
            }
            if config.advertise_idle_inhibit {
                send_global(stream, registry, name, "zwp_idle_inhibit_manager_v1", 1);
            }
        }
        ("wl_registry", 0) => {
            let Some(name) = read_u32(payload, 0) else {
                return;
            };
            let Some((bound_interface, next)) = read_string(payload, 4) else {
                return;
            };
            let Some(version) = read_u32(payload, next) else {
                return;
            };
            let Some(id) = read_u32(payload, next + 4) else {
                return;
            };
            record(
                history,
                notify,
                Seen::Bind {
                    registry: object,
                    name,
                    interface: bound_interface.clone(),
                    version,
                    id,
                },
            );
            interfaces.insert(id, bound_interface);
        }
        ("wl_compositor", 0) => {
            let Some(id) = read_u32(payload, 0) else {
                return;
            };
            record(
                history,
                notify,
                Seen::CreateSurface {
                    compositor: object,
                    id,
                },
            );
            interfaces.insert(id, "wl_surface".to_string());
        }
        ("wl_compositor", 1) => {
            if let Some(id) = read_u32(payload, 0) {
                interfaces.insert(id, "wl_region".to_string());
            }
        }
        ("zwp_idle_inhibit_manager_v1", 0) => {
            record(
                history,
                notify,
                Seen::Destroy {
                    object,
                    interface: interface.clone(),
                },
            );
            interfaces.remove(&object);
        }
        ("zwp_idle_inhibit_manager_v1", 1) => {
            let Some(id) = read_u32(payload, 0) else {
                return;
            };
            let Some(surface) = read_u32(payload, 4) else {
                return;
            };
            record(
                history,
                notify,
                Seen::CreateInhibitor {
                    manager: object,
                    id,
                    surface,
                },
            );
            interfaces.insert(id, "zwp_idle_inhibitor_v1".to_string());
        }
        ("zwp_idle_inhibitor_v1", 0) => {
            record(
                history,
                notify,
                Seen::Destroy {
                    object,
                    interface: interface.clone(),
                },
            );
            interfaces.remove(&object);
        }
        _ => {
            record(
                history,
                notify,
                Seen::Other {
                    object,
                    opcode,
                    interface: interface.clone(),
                },
            );
        }
    }
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    bytes
        .get(offset..offset + 4)
        .map(|slice| u32::from_ne_bytes(slice.try_into().unwrap()))
}

fn read_string(bytes: &[u8], offset: usize) -> Option<(String, usize)> {
    let len = read_u32(bytes, offset)? as usize;
    if len == 0 {
        return Some((String::new(), offset + 4));
    }
    let padded = len.next_multiple_of(4);
    let raw = bytes.get(offset + 4..offset + 4 + len)?;
    let text = raw
        .iter()
        .position(|&byte| byte == 0)
        .map(|end| &raw[..end])
        .unwrap_or(raw);
    let text = String::from_utf8_lossy(text).into_owned();
    Some((text, offset + 4 + padded))
}

fn push_u32(buffer: &mut Vec<u8>, value: u32) {
    buffer.extend_from_slice(&value.to_ne_bytes());
}

fn push_string(buffer: &mut Vec<u8>, text: &str) {
    let bytes = text.as_bytes();
    push_u32(buffer, (bytes.len() + 1) as u32);
    buffer.extend_from_slice(bytes);
    buffer.push(0);
    while !buffer.len().is_multiple_of(4) {
        buffer.push(0);
    }
}

fn write_message(stream: &mut UnixStream, object: u32, opcode: u16, payload: &[u8]) {
    let size = (8 + payload.len()) as u32;
    let mut message = Vec::with_capacity(size as usize);
    push_u32(&mut message, object);
    push_u32(&mut message, (size << 16) | u32::from(opcode));
    message.extend_from_slice(payload);
    stream.write_all(&message).expect("write server message");
}

fn send_global(stream: &mut UnixStream, registry: u32, name: u32, interface: &str, version: u32) {
    let mut payload = Vec::new();
    push_u32(&mut payload, name);
    push_string(&mut payload, interface);
    push_u32(&mut payload, version);
    write_message(stream, registry, 0, &payload);
}

fn send_sync_done(stream: &mut UnixStream, callback: u32) {
    let mut payload = Vec::new();
    push_u32(&mut payload, 0);
    write_message(stream, callback, 0, &payload);
}

struct ClientState;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for ClientState {
    fn event(
        _state: &mut Self,
        _registry: &wl_registry::WlRegistry,
        _event: wl_registry::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_compositor::WlCompositor, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _compositor: &wl_compositor::WlCompositor,
        _event: wl_compositor::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_surface::WlSurface, ()> for ClientState {
    fn event(
        _state: &mut Self,
        _surface: &wl_surface::WlSurface,
        _event: wl_surface::Event,
        _data: &(),
        _conn: &Connection,
        _qhandle: &QueueHandle<Self>,
    ) {
    }
}

struct ParentClient {
    conn: Connection,
    compositor: wl_compositor::WlCompositor,
    _globals: GlobalList,
    queue: EventQueue<ClientState>,
    surface: wl_surface::WlSurface,
    surface_ptr: NonNull<c_void>,
    display_ptr: NonNull<c_void>,
}

impl ParentClient {
    fn connect(client: UnixStream, server: &FakeServer) -> Self {
        let conn = Connection::from_socket(client).expect("connect test client");
        let (globals, queue) = registry_queue_init::<ClientState>(&conn).expect("globals");
        let qh = queue.handle();
        let compositor: wl_compositor::WlCompositor =
            globals.bind(&qh, 4..=4, ()).expect("bind compositor");
        let surface = compositor.create_surface(&qh, ());
        let surface_ptr = NonNull::new(surface.id().as_ptr().cast::<c_void>()).expect("surface");
        let display_ptr =
            NonNull::new(conn.backend().display_ptr().cast::<c_void>()).expect("display pointer");
        conn.flush().expect("flush parent");
        let surface_id = surface.id().protocol_id();
        server.wait_for(|events| {
            events
                .iter()
                .any(|event| matches!(event, Seen::CreateSurface { id, .. } if *id == surface_id))
        });
        Self {
            conn,
            compositor,
            _globals: globals,
            queue,
            surface,
            surface_ptr,
            display_ptr,
        }
    }

    fn new_surface(&self, server: &FakeServer) -> wl_surface::WlSurface {
        let surface = self.compositor.create_surface(&self.queue.handle(), ());
        self.conn.flush().expect("flush new surface");
        let surface_id = surface.id().protocol_id();
        server.wait_for(|events| {
            events
                .iter()
                .any(|event| matches!(event, Seen::CreateSurface { id, .. } if *id == surface_id))
        });
        surface
    }
}

fn deadline() -> Instant {
    Instant::now() + Duration::from_millis(500)
}

#[test]
fn creates_inhibitor_for_surface_and_drop_destroys_it() {
    let (client, server) = FakeServer::start(ServerConfig::both());
    let parent = ParentClient::connect(client, &server);

    let inhibitor =
        unsafe { Inhibitor::from_raw_wayland(parent.surface_ptr, parent.display_ptr, deadline()) }
            .expect("create inhibitor");

    let surface_id = parent.surface.id().protocol_id();
    server.wait_for(|events| {
        let created = events
            .iter()
            .any(|event| matches!(event, Seen::CreateInhibitor { surface, .. } if *surface == surface_id));
        let manager_destroyed = events.iter().any(|event| matches!(
            event,
            Seen::Destroy { interface, .. } if interface == "zwp_idle_inhibit_manager_v1"
        ));
        created && manager_destroyed
    });
    let events = server.snapshot();

    let manager_bind = events
        .iter()
        .find_map(|event| match event {
            Seen::Bind {
                interface,
                version,
                id,
                ..
            } if interface == "zwp_idle_inhibit_manager_v1" => Some((*version, *id)),
            _ => None,
        })
        .expect("bound idle inhibitor manager");
    assert_eq!(manager_bind.0, 1);

    let created = events
        .iter()
        .find_map(|event| match event {
            Seen::CreateInhibitor {
                manager,
                id,
                surface,
            } => Some((*manager, *id, *surface)),
            _ => None,
        })
        .expect("created idle inhibitor");
    assert_eq!(created.0, manager_bind.1);
    assert_eq!(created.2, surface_id);
    assert_ne!(created.1, 0);

    assert!(events.iter().any(|event| matches!(
        event,
        Seen::Destroy { object, interface }
            if *object == manager_bind.1 && interface == "zwp_idle_inhibit_manager_v1"
    )));

    let inhibitor_id = created.1;
    drop(inhibitor);
    server.wait_for(|events| {
        events.iter().any(|event| {
            matches!(
                event,
                Seen::Destroy { object, interface }
                    if *object == inhibitor_id && interface == "zwp_idle_inhibitor_v1"
            )
        })
    });

    // The parent connection is unaffected by the guest backend's reads.
    parent
        .conn
        .roundtrip()
        .expect("parent connection still works");
}

#[test]
fn unsupported_compositor_reports_error_without_binding() {
    let (client, server) = FakeServer::start(ServerConfig {
        advertise_compositor: true,
        advertise_idle_inhibit: false,
        answer_syncs: usize::MAX,
    });
    let parent = ParentClient::connect(client, &server);
    let before = server.snapshot().len();

    let error =
        unsafe { Inhibitor::from_raw_wayland(parent.surface_ptr, parent.display_ptr, deadline()) }
            .err()
            .expect("missing global must fail");
    assert!(
        format!("{error:#}").contains("zwp_idle_inhibit_manager_v1"),
        "unexpected error: {error:#}"
    );

    // Flush everything sent before the error and wait for the server to
    // process it in order.
    parent.conn.roundtrip().expect("parent roundtrip barrier");
    let events = server.snapshot();
    let after = &events[before..];
    assert!(after.iter().any(|event| matches!(event, Seen::Sync { .. })));
    assert!(!after.iter().any(|event| matches!(
        event,
        Seen::Bind { interface, .. } if interface == "zwp_idle_inhibit_manager_v1"
    )));
    assert!(
        !after
            .iter()
            .any(|event| matches!(event, Seen::CreateInhibitor { .. }))
    );
}

#[test]
fn stalled_compositor_times_out_bounded() {
    let (client, server) = FakeServer::start(ServerConfig {
        advertise_compositor: true,
        advertise_idle_inhibit: true,
        // Answer the parent's setup roundtrip, but not the inhibitor's.
        answer_syncs: 1,
    });
    let parent = ParentClient::connect(client, &server);

    let start = Instant::now();
    let error = unsafe {
        Inhibitor::from_raw_wayland(
            parent.surface_ptr,
            parent.display_ptr,
            start + Duration::from_millis(120),
        )
    }
    .err()
    .expect("stalled sync must time out");
    let elapsed = start.elapsed();
    assert!(
        format!("{error:#}").contains("timed out"),
        "unexpected error: {error:#}"
    );
    assert!(
        elapsed >= Duration::from_millis(100),
        "returned before deadline: {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(2),
        "timeout was not bounded: {elapsed:?}"
    );
    server.wait_for(|events| {
        events
            .iter()
            .filter(|event| matches!(event, Seen::Sync { .. }))
            .count()
            >= 2
    });
    let events = server.snapshot();
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, Seen::CreateInhibitor { .. }))
    );
}

#[test]
fn inhibitors_are_per_surface() {
    let (client, server) = FakeServer::start(ServerConfig::both());
    let parent = ParentClient::connect(client, &server);
    let second_surface = parent.new_surface(&server);
    let first_id = parent.surface.id().protocol_id();
    let second_id = second_surface.id().protocol_id();
    assert_ne!(first_id, second_id);
    let second_ptr = NonNull::new(second_surface.id().as_ptr().cast::<c_void>()).expect("surface2");

    let first =
        unsafe { Inhibitor::from_raw_wayland(parent.surface_ptr, parent.display_ptr, deadline()) }
            .expect("first inhibitor");
    let second = unsafe { Inhibitor::from_raw_wayland(second_ptr, parent.display_ptr, deadline()) }
        .expect("second inhibitor");

    server.wait_for(|events| {
        let count = events
            .iter()
            .filter(|event| matches!(event, Seen::CreateInhibitor { .. }))
            .count();
        count >= 2
    });
    let events = server.snapshot();
    let mut created = events.iter().filter_map(|event| match event {
        Seen::CreateInhibitor { id, surface, .. } => Some((*id, *surface)),
        _ => None,
    });
    let first_created = created
        .find(|(_, surface)| *surface == first_id)
        .expect("first surface inhibitor");
    let second_created = created
        .find(|(_, surface)| *surface == second_id)
        .expect("second surface inhibitor");
    assert_ne!(first_created.0, second_created.0);

    drop(first);
    server.wait_for(|events| {
        events.iter().any(|event| {
            matches!(
                event,
                Seen::Destroy { object, interface }
                    if *object == first_created.0 && interface == "zwp_idle_inhibitor_v1"
            )
        })
    });
    assert!(!server.snapshot().iter().any(|event| matches!(
        event,
        Seen::Destroy { object, .. } if *object == second_created.0
    )));

    drop(second);
    server.wait_for(|events| {
        events.iter().any(|event| {
            matches!(
                event,
                Seen::Destroy { object, interface }
                    if *object == second_created.0 && interface == "zwp_idle_inhibitor_v1"
            )
        })
    });
}

#[test]
fn dropping_inhibitor_after_surface_destroy_is_safe() {
    let (client, server) = FakeServer::start(ServerConfig::both());
    let parent = ParentClient::connect(client, &server);
    let inhibitor =
        unsafe { Inhibitor::from_raw_wayland(parent.surface_ptr, parent.display_ptr, deadline()) }
            .expect("create inhibitor");
    server.wait_for(|events| {
        events
            .iter()
            .any(|event| matches!(event, Seen::CreateInhibitor { .. }))
    });
    let inhibitor_id = server
        .snapshot()
        .iter()
        .find_map(|event| match event {
            Seen::CreateInhibitor { id, .. } => Some(*id),
            _ => None,
        })
        .expect("created inhibitor");

    parent.surface.destroy();
    parent.conn.flush().expect("flush surface destroy");
    drop(inhibitor);
    server.wait_for(|events| {
        events.iter().any(|event| {
            matches!(
                event,
                Seen::Destroy { object, interface }
                    if *object == inhibitor_id && interface == "zwp_idle_inhibitor_v1"
            )
        })
    });
}

#[test]
fn cache_reuses_one_registry_across_repeated_enables() {
    let (client, server) = FakeServer::start(ServerConfig::both());
    let parent = ParentClient::connect(client, &server);
    let baseline = server.snapshot().len();

    let cache = unsafe { IdleCache::from_raw_wayland(parent.display_ptr, deadline()) }
        .expect("create idle cache");
    server.wait_for(|events| {
        events[baseline..].iter().any(|event| {
            matches!(
                event,
                Seen::Bind { interface, .. } if interface == "zwp_idle_inhibit_manager_v1"
            )
        })
    });

    let surface_id = parent.surface.id().protocol_id();
    for cycle in 1..=3usize {
        let inhibitor =
            unsafe { cache.inhibit_raw(parent.surface_ptr, deadline()) }.expect("enable inhibitor");
        server.wait_for(|events| {
            events[baseline..]
                .iter()
                .filter(|event| matches!(event, Seen::CreateInhibitor { .. }))
                .count()
                >= cycle
        });
        drop(inhibitor);
        server.wait_for(|events| {
            events[baseline..]
                .iter()
                .filter(|event| {
                    matches!(
                        event,
                        Seen::Destroy { interface, .. } if interface == "zwp_idle_inhibitor_v1"
                    )
                })
                .count()
                >= cycle
        });
    }

    let events = server.snapshot();
    let guest = &events[baseline..];
    assert_eq!(
        guest
            .iter()
            .filter(|event| matches!(event, Seen::GetRegistry { .. }))
            .count(),
        1,
        "repeated enables must share one registry: {guest:?}"
    );
    assert_eq!(
        guest
            .iter()
            .filter(|event| matches!(event, Seen::Sync { .. }))
            .count(),
        1,
        "repeated enables must not repeat the discovery roundtrip: {guest:?}"
    );
    let binds: Vec<(u32, u32)> = guest
        .iter()
        .filter_map(|event| match event {
            Seen::Bind {
                interface,
                version,
                id,
                ..
            } if interface == "zwp_idle_inhibit_manager_v1" => Some((*id, *version)),
            _ => None,
        })
        .collect();
    assert_eq!(binds.len(), 1, "manager must be bound once: {guest:?}");
    assert_eq!(binds[0].1, 1);

    let creates: Vec<(u32, u32, u32)> = guest
        .iter()
        .filter_map(|event| match event {
            Seen::CreateInhibitor {
                manager,
                id,
                surface,
            } => Some((*manager, *id, *surface)),
            _ => None,
        })
        .collect();
    assert_eq!(creates.len(), 3);
    assert!(
        creates
            .iter()
            .all(|(manager, _, surface)| *manager == binds[0].0 && *surface == surface_id)
    );
    assert!(
        guest
            .iter()
            .filter(|event| {
                matches!(
                    event,
                    Seen::Destroy { interface, .. } if interface == "zwp_idle_inhibitor_v1"
                )
            })
            .count()
            == 3
    );

    let manager_id = binds[0].0;
    drop(cache);
    server.wait_for(|events| {
        events.iter().any(|event| {
            matches!(
                event,
                Seen::Destroy { object, interface }
                    if *object == manager_id && interface == "zwp_idle_inhibit_manager_v1"
            )
        })
    });
    let events = server.snapshot();
    let guest = &events[baseline..];
    assert_eq!(
        guest
            .iter()
            .filter(|event| matches!(event, Seen::GetRegistry { .. }))
            .count(),
        1
    );
    assert_eq!(
        guest
            .iter()
            .filter(|event| matches!(event, Seen::Sync { .. }))
            .count(),
        1
    );
}

#[test]
fn flush_timeout_after_create_queues_destroy() {
    let (client, server) = FakeServer::start(ServerConfig::both());
    let parent = ParentClient::connect(client, &server);
    let baseline = server.snapshot().len();

    let cache = unsafe { IdleCache::from_raw_wayland(parent.display_ptr, deadline()) }
        .expect("create idle cache");
    server.wait_for(|events| {
        events[baseline..].iter().any(|event| {
            matches!(
                event,
                Seen::Bind { interface, .. } if interface == "zwp_idle_inhibit_manager_v1"
            )
        })
    });

    let expired = Instant::now() - Duration::from_millis(1);
    let error = unsafe { cache.inhibit_raw(parent.surface_ptr, expired) }
        .err()
        .expect("expired flush deadline must fail");
    assert!(
        format!("{error:#}").contains("timed out"),
        "unexpected error: {error:#}"
    );

    // A later flush on the shared display (as GPUI's loop would perform) must
    // deliver the queued create request followed by its destroy request.
    parent.conn.roundtrip().expect("parent roundtrip barrier");
    let events = server.snapshot();
    let guest = &events[baseline..];
    let create_index = guest
        .iter()
        .position(|event| matches!(event, Seen::CreateInhibitor { .. }))
        .expect("create_inhibitor request was queued");
    let inhibitor_id = match &guest[create_index] {
        Seen::CreateInhibitor { id, .. } => *id,
        _ => unreachable!(),
    };
    let destroy_index = guest
        .iter()
        .position(|event| {
            matches!(
                event,
                Seen::Destroy { object, interface }
                    if *object == inhibitor_id && interface == "zwp_idle_inhibitor_v1"
            )
        })
        .expect("inhibitor destroy must be queued after failed flush");
    assert!(destroy_index > create_index);
}

struct FakeWindow {
    surface: Option<NonNull<c_void>>,
    display: Option<NonNull<c_void>>,
}

impl HasWindowHandle for FakeWindow {
    fn window_handle(&self) -> Result<WindowHandle<'_>, HandleError> {
        let surface = self.surface.ok_or(HandleError::NotSupported)?;
        let handle = WaylandWindowHandle::new(surface);
        Ok(unsafe { WindowHandle::borrow_raw(RawWindowHandle::Wayland(handle)) })
    }
}

impl HasDisplayHandle for FakeWindow {
    fn display_handle(&self) -> Result<DisplayHandle<'_>, HandleError> {
        let display = self.display.ok_or(HandleError::NotSupported)?;
        let handle = WaylandDisplayHandle::new(display);
        Ok(unsafe { DisplayHandle::borrow_raw(RawDisplayHandle::Wayland(handle)) })
    }
}

#[test]
fn extracts_wayland_pointers_from_raw_handles() {
    let surface = NonNull::<c_void>::dangling();
    let display = NonNull::<c_void>::dangling();
    let window = FakeWindow {
        surface: Some(surface),
        display: Some(display),
    };
    let (window_handle, display_handle) = wayland_handles(&window).expect("handles");
    let (extracted_surface, extracted_display) =
        raw_wayland_pointers(window_handle.as_raw(), display_handle.as_raw()).expect("pointers");
    assert_eq!(extracted_surface, surface);
    assert_eq!(extracted_display, display);
}

#[test]
fn missing_raw_handles_report_error() {
    let window = FakeWindow {
        surface: None,
        display: Some(NonNull::<c_void>::dangling()),
    };
    let error = wayland_handles(&window).expect_err("missing handle");
    assert!(format!("{error:#}").contains("raw window handle"));
}
