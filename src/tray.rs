//! StatusNotifierItem watcher/host and local DBusMenu renderer.
//!
//! One host serves the whole session. It claims `org.kde.StatusNotifierWatcher`
//! only after its object is installed, never displaces an existing watcher, and
//! publishes a complete `View` containing only tray state.

mod wire;

use crate::model::{
    Action, Command, Config, Context, Icon, Indicator, Item, Panel, Row, Service, Settings, View,
};
use futures::StreamExt;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Semaphore, mpsc, watch};
use tokio::task::AbortHandle;
use tokio::time::timeout;
use zbus::fdo::{RequestNameFlags, RequestNameReply};
use zbus::message::{Header, Type as MessageType};
use zbus::object_server::SignalEmitter;
use zbus::zvariant::Endian;
use zbus::{Connection, MatchRule, MessageStream};

const WATCHER_NAME: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const SNI_KDE: &str = "org.kde.StatusNotifierItem";
const SNI_FDO: &str = "org.freedesktop.StatusNotifierItem";
const DBUSMENU: &str = "com.canonical.dbusmenu";

const MAX_ITEMS: usize = 64;
const MAX_EVENTS: usize = 512;
const MAX_COMMANDS: usize = 256;
const MAX_INFLIGHT: usize = 8;
const MAX_ACTIONS: usize = 8;
const MAX_ACTION_QUEUE: usize = MAX_ACTIONS;
const MIN_ACTION_REMAINING: Duration = Duration::from_millis(50);
const MAX_SUBMENU_RECOVERY_ATTEMPTS: u32 = 1;
const MAX_BODY_PROPS: usize = 8 * 1024 * 1024;
const MAX_BODY_MENU: usize = 4 * 1024 * 1024;
const MAX_PROBE_NAMES: usize = 48;
const MAX_PROBE_SERVICES: usize = 256;

const PROPS_TIMEOUT: Duration = Duration::from_millis(900);
const ABOUT_TIMEOUT: Duration = Duration::from_millis(450);
const LAYOUT_TIMEOUT: Duration = Duration::from_millis(800);
const ACTION_TIMEOUT: Duration = Duration::from_millis(800);
const PROBE_TIMEOUT: Duration = Duration::from_millis(150);

const CONFLICT_ERROR: &str =
    "Tray: org.kde.StatusNotifierWatcher is already owned by another process";
const BUS_ERROR: &str = "Tray: session bus unavailable";

/// Run the tray service until the command channel closes.
pub async fn run(mut ctx: Context) {
    let initial = ctx.settings.borrow_and_update().clone();
    let (cfg_tx, cfg_rx) = watch::channel(initial);
    let (cmd_tx, cmd_rx) = mpsc::channel::<Command>(MAX_COMMANDS);
    let updates = ctx.updates.clone();
    let supervisor = tokio::spawn(async move {
        supervise(updates, cfg_rx, cmd_rx).await;
    });
    // If this future is dropped (for example when the hub aborts the service),
    // the supervisor and every child it owns must be cancelled too.
    let _supervisor_abort = AbortOnDrop(Some(supervisor.abort_handle()));

    let mut settings_open = true;
    loop {
        tokio::select! {
            changed = ctx.settings.changed(), if settings_open => {
                if changed.is_err() {
                    settings_open = false;
                } else {
                    let settings = ctx.settings.borrow_and_update().clone();
                    let _ = cfg_tx.send(settings);
                }
            }
            cmd = ctx.commands.recv() => {
                match cmd {
                    Some(cmd) => {
                        if cmd.service == Service::Tray {
                            let _ = cmd_tx.try_send(cmd);
                        }
                    }
                    None => break,
                }
            }
        }
    }
    supervisor.abort();
    let _ = supervisor.await;
}

fn publish_view(updates: &watch::Sender<Arc<View>>, view: View) {
    updates.send_if_modified(move |old| {
        if **old == view {
            return false;
        }
        *old = Arc::new(view);
        true
    });
}

struct AbortOnDrop(Option<tokio::task::AbortHandle>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(abort) = self.0.take() {
            abort.abort();
        }
    }
}

#[derive(Default)]
struct TaskTrackerState {
    closed: bool,
    handles: Vec<AbortHandle>,
}

#[derive(Clone, Default)]
struct TaskTracker {
    state: Arc<Mutex<TaskTrackerState>>,
}

impl TaskTracker {
    fn lock(&self) -> std::sync::MutexGuard<'_, TaskTrackerState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn spawn<F>(&self, fut: F) -> AbortHandle
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let handle = tokio::spawn(fut);
        let abort = handle.abort_handle();
        let mut state = self.lock();
        if state.closed {
            abort.abort();
            return abort;
        }
        state.handles.retain(|h| !h.is_finished());
        state.handles.push(abort.clone());
        abort
    }

    fn abort_all(&self) {
        let mut state = self.lock();
        state.closed = true;
        for abort in state.handles.drain(..) {
            abort.abort();
        }
    }

    fn prune(&self) {
        let mut state = self.lock();
        state.handles.retain(|h| !h.is_finished());
    }
}

async fn supervise(
    updates: watch::Sender<Arc<View>>,
    mut cfg_rx: watch::Receiver<Settings>,
    mut cmd_rx: mpsc::Receiver<Command>,
) {
    let mut backoff_ms = 500u64;
    loop {
        match connect_watcher().await {
            ConnectResult::Conflict => {
                publish_view(
                    &updates,
                    View {
                        error: Some(CONFLICT_ERROR.to_string()),
                        ..View::default()
                    },
                );
                if wait_retry(&mut cfg_rx, &mut cmd_rx, Duration::from_millis(1000)).await
                    == WaitResult::Stop
                {
                    return;
                }
            }
            ConnectResult::Failed => {
                publish_view(
                    &updates,
                    View {
                        error: Some(BUS_ERROR.to_string()),
                        ..View::default()
                    },
                );
                if wait_retry(&mut cfg_rx, &mut cmd_rx, Duration::from_millis(backoff_ms)).await
                    == WaitResult::Stop
                {
                    return;
                }
                backoff_ms = (backoff_ms * 2).min(5000);
            }
            ConnectResult::Ready(parts) => {
                backoff_ms = 500;
                let outcome = run_session(parts, &updates, &mut cfg_rx, &mut cmd_rx).await;
                publish_view(&updates, View::default());
                if outcome == SessionOutcome::Shutdown {
                    return;
                }
                if wait_retry(&mut cfg_rx, &mut cmd_rx, Duration::from_millis(backoff_ms)).await
                    == WaitResult::Stop
                {
                    return;
                }
                backoff_ms = (backoff_ms * 2).min(5000);
            }
        }
    }
}

#[derive(PartialEq, Eq)]
enum WaitResult {
    Continue,
    Stop,
}

async fn wait_retry(
    cfg_rx: &mut watch::Receiver<Settings>,
    cmd_rx: &mut mpsc::Receiver<Command>,
    delay: Duration,
) -> WaitResult {
    let mut cfg_open = true;
    let deadline = tokio::time::Instant::now() + delay;
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return WaitResult::Continue,
            changed = cfg_rx.changed(), if cfg_open => {
                if changed.is_err() {
                    cfg_open = false;
                } else {
                    let _ = cfg_rx.borrow_and_update();
                }
            }
            cmd = cmd_rx.recv() => {
                if cmd.is_none() {
                    return WaitResult::Stop;
                }
                // No session: drop commands rather than queueing them indefinitely.
            }
        }
    }
}

enum ConnectResult {
    Ready(SessionParts),
    Conflict,
    Failed,
}

struct SessionParts {
    conn: Connection,
    shared: Arc<Mutex<WatcherShared>>,
    event_tx: mpsc::Sender<SessEvent>,
    event_rx: mpsc::Receiver<SessEvent>,
}

async fn connect_watcher() -> ConnectResult {
    let conn = match timeout(Duration::from_secs(2), Connection::session()).await {
        Ok(Ok(conn)) => conn,
        _ => return ConnectResult::Failed,
    };
    let shared = Arc::new(Mutex::new(WatcherShared::default()));
    let (event_tx, event_rx) = mpsc::channel(MAX_EVENTS);
    let iface = WatcherIface {
        shared: shared.clone(),
        tx: event_tx.clone(),
    };
    // Install the object before claiming the name so no registration can arrive
    // at an unpopulated object path.
    let served = matches!(
        timeout(
            Duration::from_secs(1),
            conn.object_server().at(WATCHER_PATH, iface),
        )
        .await,
        Ok(Ok(true))
    );
    if !served {
        return ConnectResult::Failed;
    }
    let reply = match timeout(
        Duration::from_secs(1),
        conn.request_name_with_flags(WATCHER_NAME, RequestNameFlags::DoNotQueue.into()),
    )
    .await
    {
        Ok(Ok(reply)) => reply,
        Ok(Err(zbus::Error::NameTaken)) => return ConnectResult::Conflict,
        _ => return ConnectResult::Failed,
    };
    match reply {
        RequestNameReply::PrimaryOwner | RequestNameReply::AlreadyOwner => {
            ConnectResult::Ready(SessionParts {
                conn,
                shared,
                event_tx,
                event_rx,
            })
        }
        RequestNameReply::Exists | RequestNameReply::InQueue => ConnectResult::Conflict,
    }
}

#[derive(Default)]
struct WatcherShared {
    registered: Vec<String>,
}

fn lock_shared(shared: &Arc<Mutex<WatcherShared>>) -> std::sync::MutexGuard<'_, WatcherShared> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

struct WatcherIface {
    shared: Arc<Mutex<WatcherShared>>,
    tx: mpsc::Sender<SessEvent>,
}

#[zbus::interface(name = "org.kde.StatusNotifierWatcher")]
impl WatcherIface {
    async fn register_status_notifier_item(
        &self,
        service: &str,
        #[zbus(header)] header: Header<'_>,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let sender = header.sender().map(|s| s.to_string()).unwrap_or_default();
        let Some((_bus, _path, display)) = parse_registration(service, &sender) else {
            return Err(zbus::fdo::Error::InvalidArgs(
                "invalid StatusNotifierItem service".into(),
            ));
        };
        let added = {
            let mut shared = lock_shared(&self.shared);
            if shared.registered.iter().any(|d| d == &display) {
                false
            } else {
                shared.registered.push(display.clone());
                true
            }
        };
        if added {
            let _ = Self::status_notifier_item_registered(&emitter, &display).await;
            let _ = Self::registered_status_notifier_items_changed(self, &emitter).await;
        }
        self.tx
            .send(SessEvent::Register {
                sender,
                service: service.to_string(),
                discovered: false,
            })
            .await
            .map_err(|_| zbus::fdo::Error::Failed("tray is shutting down".into()))
    }

    async fn register_status_notifier_host(
        &self,
        _service: &str,
        #[zbus(signal_emitter)] emitter: SignalEmitter<'_>,
    ) -> zbus::fdo::Result<()> {
        let _ = Self::status_notifier_host_registered(&emitter).await;
        let _ = Self::is_status_notifier_host_registered_changed(self, &emitter).await;
        Ok(())
    }

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        lock_shared(&self.shared).registered.clone()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

fn parse_registration(service: &str, sender: &str) -> Option<(String, String, String)> {
    let s = service.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(path) = s.strip_prefix('/') {
        if sender.is_empty() || path.is_empty() {
            return None;
        }
        let path = format!("/{path}");
        return Some((sender.to_string(), path.clone(), format!("{sender}{path}")));
    }
    if let Some((bus, rest)) = s.split_once('/') {
        if bus.is_empty() || rest.is_empty() {
            return None;
        }
        let path = if rest.starts_with('/') {
            rest.to_string()
        } else {
            format!("/{rest}")
        };
        return Some((bus.to_string(), path.clone(), format!("{bus}{path}")));
    }
    let path = "/StatusNotifierItem".to_string();
    let display = format!("{s}{path}");
    Some((s.to_string(), path, display))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuFetchError {
    Timeout,
    Failed,
}

enum SessEvent {
    Register {
        sender: String,
        service: String,
        discovered: bool,
    },
    InitialLoaded {
        request_key: u64,
        owner: String,
        dest: String,
        service_name: Option<String>,
        path: String,
        display: String,
        discovered: bool,
        result: Result<FetchedProps, ()>,
    },
    ItemSignal {
        slot: u64,
        force_menu: bool,
    },
    MenuSignal {
        slot: u64,
        parent: Option<i32>,
        revision: Option<u32>,
    },
    NameOwnerChanged {
        name: String,
        old_owner: String,
        new_owner: String,
    },
    PropsLoaded {
        slot: u64,
        seq: u64,
        result: Result<FetchedProps, ()>,
    },
    MenuLoaded {
        slot: u64,
        parent_id: i32,
        seq: u64,
        open_refresh: bool,
        panel_epoch: u64,
        result: Result<wire::MenuTree, MenuFetchError>,
    },
    ActionDone {
        scroll_task: Option<(u64, u64)>,
        timed_out: bool,
    },
}

struct FetchedProps {
    iface: String,
    props: wire::SniProps,
}

#[derive(PartialEq, Eq)]
enum SessionOutcome {
    Shutdown,
    Lost,
}

async fn run_session(
    parts: SessionParts,
    updates: &watch::Sender<Arc<View>>,
    cfg_rx: &mut watch::Receiver<Settings>,
    cmd_rx: &mut mpsc::Receiver<Command>,
) -> SessionOutcome {
    let SessionParts {
        conn,
        shared,
        event_tx,
        mut event_rx,
    } = parts;
    let (stop_tx, stop_rx) = watch::channel(false);
    let settings = cfg_rx.borrow_and_update().clone();
    let mut coord = Coordinator::new(
        conn.clone(),
        shared,
        event_tx,
        stop_rx,
        updates.clone(),
        settings,
    );
    coord.start_background_tasks();
    coord.publish();

    let mut cfg_open = true;
    let outcome = loop {
        tokio::select! {
            _ = conn.closed() => break SessionOutcome::Lost,
            changed = cfg_rx.changed(), if cfg_open => {
                if changed.is_err() {
                    cfg_open = false;
                } else {
                    let settings = cfg_rx.borrow_and_update().clone();
                    coord.apply_settings(settings);
                    coord.publish();
                }
            }
            cmd = cmd_rx.recv() => {
                match cmd {
                    Some(cmd) => coord.handle_command(cmd),
                    None => break SessionOutcome::Shutdown,
                }
            }
            ev = event_rx.recv() => {
                match ev {
                    Some(ev) => coord.handle_event(ev).await,
                    None => break SessionOutcome::Lost,
                }
            }
        }
    };
    let _ = stop_tx.send(true);
    drop(coord);
    outcome
}

#[derive(Clone, Copy)]
enum SniAction {
    Activate,
    Secondary,
    Context,
    Scroll(i32),
}

struct PendingRegistration {
    abort: AbortHandle,
    sender: String,
    bus: String,
    display: String,
    discovered: Arc<AtomicBool>,
}

#[derive(Clone)]
enum QueuedAction {
    Activate,
    Secondary,
    Context,
    MenuEvent {
        id: i32,
        menu_path: String,
        generation: u64,
    },
}

struct PendingAction {
    slot: u64,
    action: QueuedAction,
    deadline: tokio::time::Instant,
}

struct ActionTaskGuard {
    tx: mpsc::Sender<SessEvent>,
    scroll_task: Option<(u64, u64)>,
    timed_out: bool,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
    sent: bool,
}

impl ActionTaskGuard {
    fn new(
        permit: tokio::sync::OwnedSemaphorePermit,
        tx: mpsc::Sender<SessEvent>,
        scroll_task: Option<(u64, u64)>,
    ) -> Self {
        Self {
            tx,
            scroll_task,
            timed_out: false,
            permit: Some(permit),
            sent: false,
        }
    }

    fn suppress(&mut self) {
        self.sent = true;
    }

    async fn finish(mut self, stop: &mut watch::Receiver<bool>, timed_out: bool) {
        self.timed_out = timed_out;
        // Release the permit before announcing completion so the coordinator
        // can immediately admit queued work.
        drop(self.permit.take());
        if *stop.borrow() {
            self.sent = true;
            return;
        }
        let ev = SessEvent::ActionDone {
            scroll_task: self.scroll_task,
            timed_out,
        };
        tokio::select! {
            _ = stop.changed() => {}
            _ = self.tx.send(ev) => {}
        }
        self.sent = true;
    }
}

impl Drop for ActionTaskGuard {
    fn drop(&mut self) {
        drop(self.permit.take());
        if !self.sent {
            self.sent = true;
            let _ = self.tx.try_send(SessEvent::ActionDone {
                scroll_task: self.scroll_task,
                timed_out: self.timed_out,
            });
        }
    }
}

#[derive(Clone, Debug)]
struct ActiveMenuStep {
    /// Stable component used for local panel keys across DBusMenu id churn.
    key: MenuPanelKey,
    /// Current numeric id reported by the remote DBusMenu tree.
    id: i32,
    /// Last nonempty label, used only to relocate a replaced submenu under the
    /// same parent while its numeric id changes.
    label: Option<String>,
    /// False when the old id now belongs to a mismatched node or the ancestor
    /// has not produced children yet; prevents using a reused id.
    resolved: bool,
    /// True when the latest loaded layout no longer lists this submenu.
    missing: bool,
    /// Terminal rejection state for this logical step across id changes.
    terminal: Option<bool>,
    /// Presentation failure state (`timed_out`) for this logical step.
    failed: Option<bool>,
    /// Automatic reload attempts spent while this step is open.
    attempts: u32,
}

fn menu_node_label(node: &wire::MenuNode) -> Option<String> {
    node.label
        .as_deref()
        .map(str::trim)
        .filter(|label| !label.is_empty())
        .map(str::to_string)
}

fn build_active_steps_with_keys(
    root: &wire::MenuNode,
    path: &[i32],
    keys: &[MenuPanelKey],
    previous: Option<&[ActiveMenuStep]>,
) -> Vec<ActiveMenuStep> {
    let previous = previous.unwrap_or(&[]);
    let mut steps = Vec::with_capacity(path.len());
    for (index, (id, key)) in path.iter().copied().zip(keys.iter().copied()).enumerate() {
        let previous_step = previous.get(index).filter(|step| step.id == id);
        let label = find_menu_node(root, id)
            .and_then(menu_node_label)
            .or_else(|| previous_step.and_then(|step| step.label.clone()));
        steps.push(ActiveMenuStep {
            key,
            id,
            label,
            resolved: true,
            missing: false,
            terminal: None,
            failed: None,
            attempts: 0,
        });
    }
    steps
}

fn build_active_steps(
    root: &wire::MenuNode,
    path: &[i32],
    previous: Option<&[ActiveMenuStep]>,
) -> Vec<ActiveMenuStep> {
    let keys = menu_key_path_from(previous.unwrap_or(&[]), path);
    build_active_steps_with_keys(root, path, &keys, previous)
}

fn valid_menu_open_keys(rec: &ItemRecord, path: &[i32], keys: &[MenuPanelKey]) -> bool {
    if keys.len() != path.len() || path.is_empty() {
        return false;
    }
    let parent_len = keys.len() - 1;
    if parent_len == 0 {
        return true;
    }
    let Some(steps) = rec.active_path.as_deref() else {
        return false;
    };
    if steps.len() < parent_len {
        return false;
    }
    steps
        .iter()
        .take(parent_len)
        .enumerate()
        .all(|(index, step)| step.resolved && step.id == path[index] && step.key == keys[index])
}

enum MenuRelocation<'a> {
    Matched(&'a wire::MenuNode),
    Ambiguous,
    Missing,
}

fn select_replacement_menu_node<'a>(
    parent: &'a wire::MenuNode,
    old_id: i32,
    label: Option<&str>,
) -> MenuRelocation<'a> {
    let wanted = label.map(str::trim).filter(|label| !label.is_empty());
    let mut label_match = None;
    let mut label_matches = 0usize;
    for child in &parent.children {
        if !child.visible || !child.enabled || !is_submenu_node(child) {
            continue;
        }
        if wanted.is_none() {
            if child.id == old_id {
                return MenuRelocation::Matched(child);
            }
            continue;
        }
        let label_matches_wanted = wanted.is_some_and(|wanted| {
            child
                .label
                .as_deref()
                .map(str::trim)
                .is_some_and(|child_label| child_label == wanted)
        });
        if child.id == old_id && label_matches_wanted {
            return MenuRelocation::Matched(child);
        }
        if label_matches_wanted {
            label_matches += 1;
            label_match = Some(child);
        }
    }
    if label_matches == 1 {
        label_match
            .map(MenuRelocation::Matched)
            .unwrap_or(MenuRelocation::Missing)
    } else if label_matches > 1 {
        MenuRelocation::Ambiguous
    } else {
        MenuRelocation::Missing
    }
}

fn cancel_submenu_fetch(rec: &mut ItemRecord, id: i32) {
    let seq = rec.menu_versions.remove(&id);
    if let Some(abort) = rec.menu_aborts.remove(&id) {
        abort.abort();
    }
    if seq.is_some() && rec.open_seq == seq {
        rec.open_seq = None;
        rec.open_abort = None;
    }
}

fn sync_active_menu_state(rec: &mut ItemRecord) {
    let projected = rec
        .active_path
        .as_ref()
        .into_iter()
        .flatten()
        .map(|step| {
            (
                step.id,
                step.resolved,
                step.failed,
                step.terminal,
                step.attempts,
            )
        })
        .collect::<Vec<_>>();
    let resolved_ids = projected
        .iter()
        .filter(|(_, resolved, _, _, _)| *resolved)
        .map(|(id, _, _, _, _)| *id)
        .collect::<HashSet<_>>();
    for (id, resolved, failed, terminal, attempts) in projected {
        if !resolved && resolved_ids.contains(&id) {
            continue;
        }
        if let Some(timed_out) = failed {
            rec.failed_submenus.insert(id, timed_out);
        } else {
            rec.failed_submenus.remove(&id);
        }
        if let Some(timed_out) = terminal {
            rec.terminal_submenus.insert(id, timed_out);
        } else {
            rec.terminal_submenus.remove(&id);
        }
        if attempts > 0 {
            rec.recovery_attempts.insert(id, attempts);
        } else {
            rec.recovery_attempts.remove(&id);
        }
    }
}

struct ItemRecord {
    slot: u64,
    key: String,
    owner: String,
    dest: String,
    service_name: Option<String>,
    discovered: bool,
    path: String,
    watcher_display: String,
    sni_iface: String,
    props: wire::SniProps,
    menu_tree: Option<wire::MenuTree>,
    menu_revision: u32,
    menu_failed: bool,
    menu_generation: u64,
    loaded_submenus: HashSet<i32>,
    active_path: Option<Vec<ActiveMenuStep>>,
    failed_submenus: HashMap<i32, bool>,
    terminal_submenus: HashMap<i32, bool>,
    recovery_attempts: HashMap<i32, u32>,
    menu_versions: HashMap<i32, u64>,
    menu_seq: u64,
    menu_aborts: HashMap<i32, AbortHandle>,
    unknown_parent_refresh_rev: Option<u32>,
    open_seq: Option<u64>,
    open_abort: Option<AbortHandle>,
    props_seq: u64,
    props_fetching: bool,
    props_dirty: bool,
    props_abort: Option<AbortHandle>,
    item_sig_abort: Option<AbortHandle>,
    menu_sig_abort: Option<AbortHandle>,
    menu_sig_path: Option<String>,
    request_aborts: Vec<AbortHandle>,
    pending_scroll: i32,
    pending_scroll_since: Option<tokio::time::Instant>,
    scroll_seq: u64,
    scroll_inflight_seq: Option<u64>,
}

impl ItemRecord {
    fn new(
        slot: u64,
        key: String,
        owner: String,
        dest: String,
        service_name: Option<String>,
        path: String,
        watcher_display: String,
    ) -> Self {
        Self {
            slot,
            key,
            owner,
            dest,
            service_name,
            discovered: false,
            path,
            watcher_display,
            sni_iface: SNI_KDE.to_string(),
            props: wire::SniProps::default(),
            menu_tree: None,
            menu_revision: 0,
            menu_failed: false,
            menu_generation: 0,
            loaded_submenus: HashSet::new(),
            active_path: None,
            failed_submenus: HashMap::new(),
            terminal_submenus: HashMap::new(),
            recovery_attempts: HashMap::new(),
            menu_versions: HashMap::new(),
            menu_seq: 0,
            menu_aborts: HashMap::new(),
            unknown_parent_refresh_rev: None,
            open_seq: None,
            open_abort: None,
            props_seq: 0,
            props_fetching: false,
            props_dirty: false,
            props_abort: None,
            item_sig_abort: None,
            menu_sig_abort: None,
            menu_sig_path: None,
            request_aborts: Vec::new(),
            pending_scroll: 0,
            pending_scroll_since: None,
            scroll_seq: 0,
            scroll_inflight_seq: None,
        }
    }
}

struct Coordinator {
    conn: Connection,
    shared: Arc<Mutex<WatcherShared>>,
    event_tx: mpsc::Sender<SessEvent>,
    stop: watch::Receiver<bool>,
    sem: Arc<Semaphore>,
    action_sem: Arc<Semaphore>,
    updates: watch::Sender<Arc<View>>,
    config: Arc<Config>,
    open_panel: Option<String>,
    panel_epoch: u64,
    items: BTreeMap<u64, ItemRecord>,
    by_key: HashMap<String, u64>,
    next_slot: u64,
    departed_owners: HashSet<String>,
    tasks: TaskTracker,
    pending_registrations: HashMap<u64, PendingRegistration>,
    next_pending_id: u64,
    queued_actions: VecDeque<PendingAction>,
}

impl Drop for Coordinator {
    fn drop(&mut self) {
        self.tasks.abort_all();
    }
}

impl Coordinator {
    fn new(
        conn: Connection,
        shared: Arc<Mutex<WatcherShared>>,
        event_tx: mpsc::Sender<SessEvent>,
        stop: watch::Receiver<bool>,
        updates: watch::Sender<Arc<View>>,
        settings: Settings,
    ) -> Self {
        Self {
            conn,
            shared,
            event_tx,
            stop,
            sem: Arc::new(Semaphore::new(MAX_INFLIGHT)),
            action_sem: Arc::new(Semaphore::new(MAX_ACTIONS)),
            updates,
            config: settings.config.clone(),
            open_panel: settings.panel,
            panel_epoch: 0,
            items: BTreeMap::new(),
            by_key: HashMap::new(),
            next_slot: 1,
            departed_owners: HashSet::new(),
            tasks: TaskTracker::default(),
            pending_registrations: HashMap::new(),
            next_pending_id: 1,
            queued_actions: VecDeque::new(),
        }
    }

    fn publish(&self) {
        publish_view(&self.updates, self.render_view());
    }

    fn apply_settings(&mut self, settings: Settings) {
        let old_panel = std::mem::replace(&mut self.open_panel, settings.panel);
        self.config = settings.config;
        let was_tray = old_panel.as_deref().is_some_and(|p| p.starts_with("tray-"));
        let is_tray = self
            .open_panel
            .as_deref()
            .is_some_and(|p| p.starts_with("tray-"));
        if was_tray && !is_tray {
            // The popup controller closed a tray menu: cancel in-flight open
            // refreshes and make late replies harmless.
            self.panel_epoch = self.panel_epoch.wrapping_add(1);
            for rec in self.items.values_mut() {
                if let Some(abort) = rec.open_abort.take() {
                    abort.abort();
                }
                rec.open_seq = None;
                rec.active_path = None;
            }
        }
    }

    fn start_background_tasks(&mut self) {
        self.tasks.spawn(name_owner_task(
            self.conn.clone(),
            self.event_tx.clone(),
            self.stop.clone(),
        ));
        let our_unique = self.conn.unique_name().map(|u| u.to_string());
        self.tasks.spawn(startup_discovery(
            self.conn.clone(),
            self.event_tx.clone(),
            self.stop.clone(),
            self.sem.clone(),
            our_unique,
            self.tasks.clone(),
        ));
    }

    async fn handle_event(&mut self, ev: SessEvent) {
        match ev {
            SessEvent::Register {
                sender,
                service,
                discovered,
            } => {
                self.start_registration(sender, service, discovered).await;
            }
            SessEvent::InitialLoaded {
                request_key,
                owner,
                dest,
                service_name,
                path,
                display,
                discovered,
                result,
            } => {
                self.on_initial_loaded(
                    request_key,
                    owner,
                    dest,
                    service_name,
                    path,
                    display,
                    discovered,
                    result,
                )
                .await;
            }
            SessEvent::ItemSignal { slot, force_menu } => self.on_item_signal(slot, force_menu),
            SessEvent::MenuSignal {
                slot,
                parent,
                revision,
            } => self.on_menu_signal(slot, parent, revision),
            SessEvent::NameOwnerChanged {
                name,
                old_owner,
                new_owner,
            } => self.on_owner_changed(name, old_owner, new_owner).await,
            SessEvent::PropsLoaded { slot, seq, result } => {
                self.on_props_loaded(slot, seq, result).await;
            }
            SessEvent::MenuLoaded {
                slot,
                parent_id,
                seq,
                open_refresh,
                panel_epoch,
                result,
            } => {
                self.on_menu_loaded(slot, parent_id, seq, open_refresh, panel_epoch, result);
            }
            SessEvent::ActionDone {
                scroll_task,
                timed_out,
            } => self.on_action_done(scroll_task, timed_out),
        }
        self.tasks.prune();
    }

    fn registration_existing(&self, sender: &str, bus: &str, path: &str) -> bool {
        self.items.values().any(|rec| {
            rec.path == path
                && ((!sender.is_empty() && rec.owner == sender)
                    || rec.owner == bus
                    || rec.dest == bus
                    || (!bus.starts_with(':') && rec.service_name.as_deref() == Some(bus)))
        })
    }

    async fn start_registration(&mut self, sender: String, service: String, discovered: bool) {
        let Some((bus, path, display)) = parse_registration(&service, &sender) else {
            return;
        };
        if let Some(pending_id) = self
            .pending_registrations
            .iter()
            .find_map(|(id, pending)| (pending.display == display).then_some(*id))
        {
            if discovered {
                return;
            }
            let finished = self
                .pending_registrations
                .get(&pending_id)
                .is_some_and(|pending| pending.abort.is_finished());
            if !finished {
                if let Some(pending) = self.pending_registrations.get(&pending_id) {
                    pending.discovered.store(false, Ordering::Release);
                }
                return;
            }
            self.pending_registrations.remove(&pending_id);
        }
        let existing = self.registration_existing(&sender, &bus, &path);
        let limit = if existing {
            MAX_ITEMS
        } else {
            MAX_ITEMS.saturating_sub(self.items.len())
        };
        if self.pending_registrations.len() >= limit {
            self.remove_display_if_unused(&display).await;
            return;
        }
        let conn = self.conn.clone();
        let tx = self.event_tx.clone();
        let stop = self.stop.clone();
        let sem = self.sem.clone();
        let task_sender = sender.clone();
        let task_bus = bus.clone();
        let task_path = path.clone();
        let task_display = display.clone();
        let pending_id = self.next_pending_id;
        self.next_pending_id = self.next_pending_id.wrapping_add(1);
        let discovered_flag = Arc::new(AtomicBool::new(discovered));
        let task_discovered = discovered_flag.clone();
        let handle = self.tasks.spawn(async move {
            if *stop.borrow() {
                return;
            }
            let mut stop = stop;
            let permit = tokio::select! {
                _ = stop.changed() => return,
                p = sem.acquire_owned() => match p {
                    Ok(p) => p,
                    Err(_) => return,
                },
            };
            if *stop.borrow() {
                drop(permit);
                return;
            }
            let resolved = if task_bus.starts_with(':') {
                Some(task_bus.clone())
            } else {
                tokio::select! {
                    _ = stop.changed() => {
                        drop(permit);
                        return;
                    }
                    r = resolve_owner(&conn, &task_bus) => r,
                }
            };
            let owner = resolved.unwrap_or_else(|| {
                if !task_sender.is_empty() {
                    task_sender.clone()
                } else {
                    task_bus.clone()
                }
            });
            let dest = owner.clone();
            let service_name = if task_bus.starts_with(':') {
                None
            } else {
                Some(task_bus.clone())
            };
            let result = tokio::select! {
                _ = stop.changed() => Err(()),
                r = fetch_props(&conn, &dest, &task_path) => r,
            };
            drop(permit);
            if !*stop.borrow() {
                emit_event(
                    &tx,
                    &mut stop,
                    SessEvent::InitialLoaded {
                        request_key: pending_id,
                        owner,
                        dest,
                        service_name,
                        path: task_path,
                        display: task_display,
                        discovered: task_discovered.load(Ordering::Acquire),
                        result,
                    },
                )
                .await;
            }
        });
        self.pending_registrations.insert(
            pending_id,
            PendingRegistration {
                abort: handle,
                sender,
                bus,
                display,
                discovered: discovered_flag,
            },
        );
    }

    async fn abort_pending_where(&mut self, sender: Option<&str>, bus: Option<&str>) {
        let keys: Vec<u64> = self
            .pending_registrations
            .iter()
            .filter(|(_, p)| {
                sender.is_some_and(|s| p.sender == s) || bus.is_some_and(|b| p.bus == b)
            })
            .map(|(k, _)| *k)
            .collect();
        let mut displays = Vec::new();
        for key in keys {
            if let Some(pending) = self.pending_registrations.remove(&key) {
                pending.abort.abort();
                displays.push(pending.display);
            }
        }
        for display in displays {
            self.remove_display_if_unused(&display).await;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn on_initial_loaded(
        &mut self,
        request_key: u64,
        owner: String,
        dest: String,
        service_name: Option<String>,
        path: String,
        display: String,
        _event_discovered: bool,
        result: Result<FetchedProps, ()>,
    ) {
        let Some(pending) = self.pending_registrations.remove(&request_key) else {
            // The pending request was cancelled (owner/service disappeared) or
            // already superseded before this reply arrived.
            return;
        };
        let discovered = pending.discovered.load(Ordering::Acquire);
        let key = format!("{owner}{path}");
        if self.departed_owners.contains(&owner) {
            self.remove_display_if_unused(&display).await;
            return;
        }
        let fetched = match result {
            Ok(fetched) => fetched,
            Err(()) => {
                self.remove_display_if_unused(&display).await;
                return;
            }
        };
        let slot = match self.by_key.get(&key).copied() {
            Some(slot) => slot,
            None => {
                if self.items.len() >= MAX_ITEMS {
                    self.remove_display_if_unused(&display).await;
                    return;
                }
                let slot = self.next_slot;
                self.next_slot = self.next_slot.wrapping_add(1);
                let mut rec = ItemRecord::new(
                    slot,
                    key.clone(),
                    owner.clone(),
                    dest.clone(),
                    service_name.clone(),
                    path.clone(),
                    display.clone(),
                );
                rec.discovered = discovered;
                let abort = self.tasks.spawn(item_signal_loop(
                    self.conn.clone(),
                    owner.clone(),
                    path.clone(),
                    slot,
                    self.event_tx.clone(),
                    self.stop.clone(),
                ));
                rec.item_sig_abort = Some(abort);
                self.items.insert(slot, rec);
                self.by_key.insert(key, slot);
                slot
            }
        };

        let (old_menu, old_display, effective_display) = {
            let Some(rec) = self.items.get_mut(&slot) else {
                return;
            };
            let old_menu = rec.props.menu_path.clone();
            let existing_discovered = rec.discovered;
            let existing_explicit_service = !existing_discovered && rec.service_name.is_some();
            let ignore_metadata = (!existing_discovered && discovered)
                || (existing_explicit_service && service_name.is_none());
            let (old_display, effective_display) = if ignore_metadata {
                // Discovery probes and path-only aliases must never override an
                // explicit registration; releasing an alias would otherwise
                // remove an item that is still explicitly registered.
                let keep = rec.watcher_display.clone();
                (keep.clone(), keep)
            } else {
                rec.owner = owner;
                rec.dest = dest;
                rec.path = path;
                rec.service_name = service_name;
                rec.discovered = discovered;
                let old_display = std::mem::replace(&mut rec.watcher_display, display.clone());
                (old_display, display.clone())
            };
            if !ignore_metadata {
                rec.sni_iface = fetched.iface;
                rec.props = fetched.props;
            }
            (old_menu, old_display, effective_display)
        };
        if display != effective_display {
            self.remove_display_if_unused(&display).await;
        }
        if old_display != effective_display {
            self.remove_display_if_unused(&old_display).await;
        }
        self.ensure_display_registered(&effective_display).await;
        self.on_props_updated(slot, old_menu);
        self.publish();
    }

    fn on_props_updated(&mut self, slot: u64, old_menu: Option<String>) {
        let Some(rec) = self.items.get(&slot) else {
            return;
        };
        let new_menu = rec.props.menu_path.clone();
        if old_menu != new_menu {
            self.reset_menu_state(slot);
            if let Some(menu_path) = new_menu {
                let owner = match self.items.get(&slot) {
                    Some(rec) => rec.owner.clone(),
                    None => return,
                };
                let abort = self.tasks.spawn(menu_signal_loop(
                    self.conn.clone(),
                    owner,
                    menu_path.clone(),
                    slot,
                    self.event_tx.clone(),
                    self.stop.clone(),
                ));
                if let Some(rec) = self.items.get_mut(&slot) {
                    rec.menu_sig_abort = Some(abort);
                    rec.menu_sig_path = Some(menu_path);
                }
                self.schedule_menu_fetch(slot, 0, false, true);
            }
        } else if new_menu.is_some() {
            let need = self.items.get(&slot).is_some_and(|rec| {
                rec.menu_tree.is_none() && !rec.menu_failed && !rec.menu_versions.contains_key(&0)
            });
            if need {
                self.schedule_menu_fetch(slot, 0, false, true);
            }
        }
    }

    fn reset_menu_state(&mut self, slot: u64) {
        let Some(rec) = self.items.get_mut(&slot) else {
            return;
        };
        if let Some(abort) = rec.menu_sig_abort.take() {
            abort.abort();
        }
        rec.menu_sig_path = None;
        for (_, abort) in rec.menu_aborts.drain() {
            abort.abort();
        }
        if let Some(abort) = rec.open_abort.take() {
            abort.abort();
        }
        rec.open_seq = None;
        rec.unknown_parent_refresh_rev = None;
        rec.menu_versions.clear();
        rec.menu_tree = None;
        rec.menu_revision = 0;
        rec.menu_failed = false;
        rec.menu_generation = rec.menu_generation.wrapping_add(1);
        rec.loaded_submenus.clear();
        rec.active_path = None;
        rec.failed_submenus.clear();
        rec.terminal_submenus.clear();
        rec.recovery_attempts.clear();
    }

    fn schedule_props_fetch(&mut self, slot: u64, force: bool) {
        let (seq, dest, path) = {
            let Some(rec) = self.items.get_mut(&slot) else {
                return;
            };
            if rec.props_fetching {
                if force {
                    rec.props_dirty = true;
                }
                return;
            }
            rec.props_fetching = true;
            rec.props_dirty = false;
            rec.props_seq = rec.props_seq.wrapping_add(1);
            (rec.props_seq, rec.dest.clone(), rec.path.clone())
        };
        let conn = self.conn.clone();
        let tx = self.event_tx.clone();
        let stop = self.stop.clone();
        let sem = self.sem.clone();
        let abort = self.tasks.spawn(async move {
            if *stop.borrow() {
                return;
            }
            let mut stop = stop;
            let permit = tokio::select! {
                _ = stop.changed() => return,
                p = sem.acquire_owned() => match p {
                    Ok(p) => p,
                    Err(_) => return,
                },
            };
            if *stop.borrow() {
                drop(permit);
                return;
            }
            let result = tokio::select! {
                _ = stop.changed() => Err(()),
                r = fetch_props(&conn, &dest, &path) => r,
            };
            drop(permit);
            if !*stop.borrow() {
                emit_event(&tx, &mut stop, SessEvent::PropsLoaded { slot, seq, result }).await;
            }
        });
        if let Some(rec) = self.items.get_mut(&slot) {
            rec.props_abort = Some(abort);
        }
    }

    async fn on_props_loaded(&mut self, slot: u64, seq: u64, result: Result<FetchedProps, ()>) {
        let Some(rec) = self.items.get_mut(&slot) else {
            return;
        };
        if rec.props_seq != seq {
            return;
        }
        rec.props_fetching = false;
        rec.props_abort = None;
        let dirty = std::mem::take(&mut rec.props_dirty);
        let old_menu = rec.props.menu_path.clone();
        if let Ok(fetched) = result {
            rec.sni_iface = fetched.iface;
            rec.props = fetched.props;
        }
        self.on_props_updated(slot, old_menu);
        if dirty {
            self.schedule_props_fetch(slot, false);
        }
        self.publish();
    }

    fn schedule_menu_fetch(
        &mut self,
        slot: u64,
        parent_id: i32,
        open_refresh: bool,
        about_to_show: bool,
    ) {
        let epoch = self.panel_epoch;
        let (seq, dest, menu_path) = {
            let Some(rec) = self.items.get_mut(&slot) else {
                return;
            };
            let Some(menu_path) = rec.props.menu_path.clone() else {
                return;
            };
            if parent_id == 0 {
                rec.menu_failed = false;
            }
            rec.menu_seq = rec.menu_seq.wrapping_add(1);
            let seq = rec.menu_seq;
            rec.menu_versions.insert(parent_id, seq);
            if let Some(old) = rec.menu_aborts.remove(&parent_id) {
                old.abort();
            }
            if open_refresh {
                if let Some(old) = rec.open_abort.take() {
                    old.abort();
                }
                rec.open_seq = Some(seq);
            }
            (seq, rec.dest.clone(), menu_path)
        };
        let conn = self.conn.clone();
        let tx = self.event_tx.clone();
        let stop = self.stop.clone();
        let sem = if open_refresh {
            self.action_sem.clone()
        } else {
            self.sem.clone()
        };
        let abort = self.tasks.spawn(async move {
            if *stop.borrow() {
                return;
            }
            let mut stop = stop;
            let permit = tokio::select! {
                _ = stop.changed() => return,
                p = sem.acquire_owned() => match p {
                    Ok(p) => p,
                    Err(_) => return,
                },
            };
            if *stop.borrow() {
                drop(permit);
                return;
            }
            let result = tokio::select! {
                _ = stop.changed() => Err(MenuFetchError::Failed),
                r = fetch_menu(&conn, &dest, &menu_path, parent_id, about_to_show) => r,
            };
            drop(permit);
            if !*stop.borrow() {
                emit_event(
                    &tx,
                    &mut stop,
                    SessEvent::MenuLoaded {
                        slot,
                        parent_id,
                        seq,
                        open_refresh,
                        panel_epoch: epoch,
                        result,
                    },
                )
                .await;
            }
        });
        if let Some(rec) = self.items.get_mut(&slot) {
            rec.menu_aborts.insert(parent_id, abort.clone());
            if open_refresh {
                rec.open_abort = Some(abort);
            }
        }
    }

    fn on_menu_loaded(
        &mut self,
        slot: u64,
        parent_id: i32,
        seq: u64,
        open_refresh: bool,
        panel_epoch: u64,
        result: Result<wire::MenuTree, MenuFetchError>,
    ) {
        let current_epoch = self.panel_epoch;
        let mut changed = false;
        let mut refresh_root = false;
        let mut applied = false;
        {
            let Some(rec) = self.items.get_mut(&slot) else {
                return;
            };
            if rec.menu_versions.get(&parent_id) != Some(&seq) {
                return;
            }
            rec.menu_versions.remove(&parent_id);
            if parent_id == 0 {
                rec.unknown_parent_refresh_rev = None;
            }
            if open_refresh && panel_epoch != current_epoch {
                if rec.open_seq == Some(seq) {
                    rec.open_seq = None;
                    rec.open_abort = None;
                }
                return;
            }
            if open_refresh && rec.open_seq != Some(seq) {
                return;
            }
            if open_refresh {
                rec.open_seq = None;
                rec.open_abort = None;
            }
            rec.menu_aborts.remove(&parent_id);
            match result {
                Ok(tree) => match apply_menu_tree(
                    &mut rec.menu_tree,
                    &mut rec.menu_revision,
                    &mut rec.loaded_submenus,
                    parent_id,
                    tree,
                ) {
                    MenuApply::Applied => {
                        rec.menu_failed = false;
                        if parent_id == 0 {
                            rec.failed_submenus.clear();
                        } else {
                            if let Some(step) = rec.active_path.as_mut().and_then(|steps| {
                                steps
                                    .iter_mut()
                                    .find(|step| step.resolved && step.id == parent_id)
                            }) {
                                step.terminal = None;
                                step.failed = None;
                                step.attempts = 0;
                            }
                            rec.failed_submenus.remove(&parent_id);
                            rec.terminal_submenus.remove(&parent_id);
                            rec.recovery_attempts.remove(&parent_id);
                        }
                        changed = true;
                        applied = true;
                    }
                    MenuApply::RefreshRoot => {
                        if parent_id != 0 {
                            if let Some(step) = rec.active_path.as_mut().and_then(|steps| {
                                steps
                                    .iter_mut()
                                    .find(|step| step.resolved && step.id == parent_id)
                            }) {
                                step.terminal = Some(false);
                                step.failed = Some(false);
                            }
                            rec.terminal_submenus.insert(parent_id, false);
                            rec.failed_submenus.insert(parent_id, false);
                            changed = true;
                        }
                        refresh_root = true;
                    }
                    MenuApply::Stale => {}
                },
                Err(err) => {
                    if parent_id == 0 {
                        if rec.menu_tree.is_none() {
                            rec.menu_failed = true;
                            changed = true;
                        }
                    } else {
                        let timed_out = err == MenuFetchError::Timeout;
                        if let Some(step) = rec.active_path.as_mut().and_then(|steps| {
                            steps
                                .iter_mut()
                                .find(|step| step.resolved && step.id == parent_id)
                        }) {
                            step.terminal = Some(timed_out);
                            step.failed = Some(timed_out);
                        }
                        rec.loaded_submenus.remove(&parent_id);
                        rec.terminal_submenus.insert(parent_id, timed_out);
                        rec.failed_submenus.insert(parent_id, timed_out);
                        changed = true;
                    }
                }
            }
            sync_active_menu_state(rec);
        }
        if refresh_root {
            self.schedule_menu_fetch(slot, 0, false, false);
        }
        if applied {
            self.reconcile_active_path(slot, parent_id);
            self.cancel_orphaned_menu_fetches(slot);
            self.schedule_active_path_reloads(slot);
        }
        if changed {
            self.publish();
        }
    }

    fn reconcile_active_path(&mut self, slot: u64, applied_parent: i32) {
        let (plan, missing_from) = {
            let Some(rec) = self.items.get(&slot) else {
                return;
            };
            let Some(steps) = rec.active_path.as_ref() else {
                return;
            };
            let Some(tree) = rec.menu_tree.as_ref() else {
                return;
            };
            let mut parent = &tree.root;
            let mut plan = Vec::new();
            let mut missing_from = None;
            let mut supplied = applied_parent == 0;
            for (index, step) in steps.iter().enumerate() {
                let node =
                    match select_replacement_menu_node(parent, step.id, step.label.as_deref()) {
                        MenuRelocation::Matched(node) => node,
                        MenuRelocation::Ambiguous => break,
                        MenuRelocation::Missing => {
                            missing_from = Some(index);
                            break;
                        }
                    };
                if applied_parent != 0 && node.id == applied_parent {
                    supplied = true;
                }
                plan.push((
                    index,
                    node.id,
                    menu_node_label(node),
                    node.children.is_empty(),
                    supplied,
                ));
                parent = node;
                if index + 1 < steps.len() && node.children.is_empty() {
                    let pending = !rec.loaded_submenus.contains(&node.id)
                        && step.terminal.is_none()
                        && step.attempts < MAX_SUBMENU_RECOVERY_ATTEMPTS;
                    if !pending {
                        missing_from = Some(index + 1);
                    }
                    break;
                }
            }
            (plan, missing_from)
        };
        let Some(rec) = self.items.get_mut(&slot) else {
            return;
        };
        let mut resolution_changed = false;
        let (replacements, active_ids, resolved_ids, unresolved_ids, active_id_counts) = {
            let Some(steps) = rec.active_path.as_mut() else {
                return;
            };
            let matched_steps = plan.len();
            let mut replacements = Vec::new();
            for (index, new_id, new_label, new_is_empty, supplied) in plan {
                let Some(step) = steps.get_mut(index) else {
                    continue;
                };
                if !step.resolved {
                    step.resolved = true;
                    resolution_changed = true;
                }
                step.missing = false;
                if supplied && !new_is_empty {
                    step.terminal = None;
                    step.failed = None;
                    step.attempts = 0;
                }
                if let Some(label) = new_label {
                    step.label = Some(label);
                }
                if step.id != new_id {
                    replacements.push((step.id, new_id));
                    step.id = new_id;
                    if step.terminal.is_none() {
                        step.failed = None;
                        step.attempts = 0;
                    }
                }
            }
            for (offset, step) in steps.iter_mut().skip(matched_steps).enumerate() {
                let index = matched_steps + offset;
                if step.resolved {
                    step.resolved = false;
                    resolution_changed = true;
                }
                step.missing = missing_from.is_some_and(|from| index >= from);
                if step.terminal.is_none() {
                    step.failed = None;
                    step.attempts = 0;
                }
            }
            let active_ids = steps.iter().map(|step| step.id).collect::<HashSet<_>>();
            let resolved_ids = steps
                .iter()
                .filter(|step| step.resolved)
                .map(|step| step.id)
                .collect::<HashSet<_>>();
            let unresolved_ids = steps
                .iter()
                .filter(|step| !step.resolved)
                .map(|step| step.id)
                .collect::<Vec<_>>();
            let mut active_id_counts = HashMap::new();
            for step in steps.iter() {
                *active_id_counts.entry(step.id).or_insert(0usize) += 1;
            }
            (
                replacements,
                active_ids,
                resolved_ids,
                unresolved_ids,
                active_id_counts,
            )
        };
        let renamed = !replacements.is_empty();
        for &(old_id, new_id) in &replacements {
            if !active_ids.contains(&old_id) {
                rec.failed_submenus.remove(&old_id);
                rec.terminal_submenus.remove(&old_id);
                rec.recovery_attempts.remove(&old_id);
                rec.loaded_submenus.remove(&old_id);
                cancel_submenu_fetch(rec, old_id);
            }
            if new_id != applied_parent && active_id_counts.get(&new_id) == Some(&1) {
                rec.loaded_submenus.remove(&new_id);
                cancel_submenu_fetch(rec, new_id);
            }
        }
        for id in unresolved_ids {
            if !resolved_ids.contains(&id) {
                rec.loaded_submenus.remove(&id);
                cancel_submenu_fetch(rec, id);
            }
        }
        sync_active_menu_state(rec);
        if renamed || resolution_changed {
            rec.menu_generation = rec.menu_generation.wrapping_add(1);
        }
    }

    fn cancel_orphaned_menu_fetches(&mut self, slot: u64) {
        let stale = {
            let Some(rec) = self.items.get(&slot) else {
                return;
            };
            let Some(tree) = rec.menu_tree.as_ref() else {
                return;
            };
            rec.menu_versions
                .keys()
                .copied()
                .filter(|id| *id != 0 && find_menu_node(&tree.root, *id).is_none())
                .collect::<Vec<_>>()
        };
        let Some(rec) = self.items.get_mut(&slot) else {
            return;
        };
        for id in stale {
            let seq = rec.menu_versions.remove(&id);
            if let Some(abort) = rec.menu_aborts.remove(&id) {
                abort.abort();
            }
            if seq.is_some() && rec.open_seq == seq {
                rec.open_seq = None;
                rec.open_abort = None;
            }
        }
    }

    fn schedule_active_path_reloads(&mut self, slot: u64) {
        enum ReloadPlan {
            Fetch {
                index: usize,
                id: i32,
                attempts: u32,
            },
            Fail {
                index: usize,
                id: i32,
            },
            None,
        }
        let plan = {
            let Some(rec) = self.items.get(&slot) else {
                return;
            };
            let Some(path) = rec.active_path.as_ref() else {
                return;
            };
            let Some(tree) = rec.menu_tree.as_ref() else {
                return;
            };
            let mut current = &tree.root;
            let mut plan = ReloadPlan::None;
            for (index, step) in path.iter().enumerate() {
                let id = step.id;
                if !step.resolved {
                    plan = ReloadPlan::Fail { index, id };
                    break;
                }
                let Some(node) = current.children.iter().find(|node| node.id == id) else {
                    plan = ReloadPlan::Fail { index, id };
                    break;
                };
                if !node.visible || !is_submenu_node(node) {
                    plan = ReloadPlan::Fail { index, id };
                    break;
                }
                if node.children.is_empty() && !rec.loaded_submenus.contains(&id) {
                    if step.terminal.is_some() || step.attempts >= MAX_SUBMENU_RECOVERY_ATTEMPTS {
                        plan = ReloadPlan::Fail { index, id };
                    } else {
                        plan = ReloadPlan::Fetch {
                            index,
                            id,
                            attempts: step.attempts + 1,
                        };
                    }
                    break;
                }
                current = node;
            }
            plan
        };
        match plan {
            ReloadPlan::Fetch {
                index,
                id,
                attempts,
            } => {
                if let Some(rec) = self.items.get_mut(&slot) {
                    if let Some(step) = rec
                        .active_path
                        .as_mut()
                        .and_then(|steps| steps.get_mut(index))
                    {
                        step.attempts = attempts;
                        step.failed = None;
                    }
                    sync_active_menu_state(rec);
                }
                self.schedule_menu_fetch(slot, id, false, true);
            }
            ReloadPlan::Fail { index, id } => {
                if let Some(rec) = self.items.get_mut(&slot) {
                    if let Some(step) = rec
                        .active_path
                        .as_mut()
                        .and_then(|steps| steps.get_mut(index))
                    {
                        let timed_out = step.terminal.or(step.failed).unwrap_or(false);
                        step.failed = Some(timed_out);
                    } else {
                        let timed_out = rec
                            .terminal_submenus
                            .get(&id)
                            .copied()
                            .or_else(|| rec.failed_submenus.get(&id).copied())
                            .unwrap_or(false);
                        rec.failed_submenus.insert(id, timed_out);
                    }
                    sync_active_menu_state(rec);
                }
                self.publish();
            }
            ReloadPlan::None => {}
        }
    }

    fn on_item_signal(&mut self, slot: u64, force_menu: bool) {
        if !self.items.contains_key(&slot) {
            return;
        }
        if force_menu {
            if let Some(rec) = self.items.get_mut(&slot) {
                rec.menu_failed = false;
            }
            self.schedule_menu_fetch(slot, 0, false, true);
        }
        self.schedule_props_fetch(slot, true);
    }

    fn on_menu_signal(&mut self, slot: u64, parent: Option<i32>, revision: Option<u32>) {
        let panel_menu_active = self.open_panel.as_deref().is_some_and(|panel| {
            panel
                .strip_prefix("tray-menu-")
                .and_then(|rest| rest.split('-').next())
                .and_then(|slot_text| slot_text.parse::<u64>().ok())
                == Some(slot)
        });
        let (has_menu, menu_revision, loaded, active_submenu) = match self.items.get(&slot) {
            Some(rec) => (
                rec.props.menu_path.is_some(),
                rec.menu_revision,
                rec.loaded_submenus.iter().copied().collect::<Vec<_>>(),
                rec.active_path.is_some(),
            ),
            None => return,
        };
        if !has_menu {
            return;
        }
        if let Some(parent) = parent {
            if revision.is_some_and(|rev| rev < menu_revision) {
                return;
            }
            if parent != 0
                && !self.items.get(&slot).is_some_and(|rec| {
                    rec.menu_tree
                        .as_ref()
                        .is_some_and(|tree| find_menu_node(&tree.root, parent).is_some())
                })
            {
                let Some(rev) = revision else {
                    return;
                };
                if rev <= menu_revision || !(active_submenu || panel_menu_active) {
                    return;
                }
                let coalesced = self.items.get(&slot).is_some_and(|rec| {
                    rec.menu_versions.contains_key(&0)
                        && rec
                            .unknown_parent_refresh_rev
                            .is_some_and(|pending| pending >= rev)
                });
                if coalesced {
                    return;
                }
                if let Some(rec) = self.items.get_mut(&slot) {
                    rec.unknown_parent_refresh_rev = Some(rev);
                }
                self.schedule_menu_fetch(slot, 0, false, false);
                return;
            }
            self.schedule_menu_fetch(slot, parent, false, false);
        } else {
            let mut parents = vec![0i32];
            for id in loaded {
                if id != 0 && parents.len() < 32 {
                    parents.push(id);
                }
            }
            for p in parents {
                self.schedule_menu_fetch(slot, p, false, false);
            }
        }
    }

    async fn on_owner_changed(&mut self, name: String, old_owner: String, new_owner: String) {
        if old_owner.is_empty() {
            if !new_owner.is_empty() && !name.starts_with(':') && is_probe_candidate(&name) {
                let conn = self.conn.clone();
                let tx = self.event_tx.clone();
                let stop = self.stop.clone();
                let sem = self.sem.clone();
                self.tasks
                    .spawn(probe_service(conn, tx, stop, sem, name, Some(new_owner)));
            }
            return;
        }
        let unique_lost = name.starts_with(':') && name == old_owner && new_owner.is_empty();
        if unique_lost {
            if self.departed_owners.len() > 2048 {
                self.departed_owners.clear();
            }
            self.departed_owners.insert(old_owner.clone());
            self.abort_pending_where(Some(old_owner.as_str()), None)
                .await;
        } else if !name.starts_with(':') {
            // Only the service-name registration is gone; the connection may
            // still host other names and path-registered items.
            self.abort_pending_where(None, Some(name.as_str())).await;
        }
        let mut remove = Vec::new();
        for (slot, rec) in &self.items {
            let owner_matches = unique_lost && (rec.owner == old_owner || rec.dest == old_owner);
            let name_matches = !name.starts_with(':')
                && rec.service_name.as_deref() == Some(name.as_str())
                && rec.owner != new_owner;
            if owner_matches || name_matches {
                remove.push(*slot);
            }
        }
        if !remove.is_empty() {
            for slot in remove {
                self.remove_item(slot).await;
            }
            self.publish();
        }
    }

    async fn remove_item(&mut self, slot: u64) {
        let Some(mut rec) = self.items.remove(&slot) else {
            return;
        };
        if self.by_key.get(&rec.key) == Some(&slot) {
            self.by_key.remove(&rec.key);
        }
        if let Some(abort) = rec.item_sig_abort.take() {
            abort.abort();
        }
        if let Some(abort) = rec.menu_sig_abort.take() {
            abort.abort();
        }
        if let Some(abort) = rec.props_abort.take() {
            abort.abort();
        }
        if let Some(abort) = rec.open_abort.take() {
            abort.abort();
        }
        for (_, abort) in rec.menu_aborts.drain() {
            abort.abort();
        }
        for abort in rec.request_aborts.drain(..) {
            abort.abort();
        }
        let display = rec.watcher_display;
        self.remove_display_if_unused(&display).await;
    }

    async fn ensure_display_registered(&self, display: &str) {
        let added = {
            let mut shared = lock_shared(&self.shared);
            if shared.registered.iter().any(|d| d == display) {
                false
            } else {
                shared.registered.push(display.to_string());
                true
            }
        };
        if added {
            if let Ok(emitter) = SignalEmitter::new(&self.conn, WATCHER_PATH) {
                let _ = WatcherIface::status_notifier_item_registered(&emitter, display).await;
            }
            emit_registered_items_changed(&self.conn).await;
        }
    }

    async fn remove_display_if_unused(&self, display: &str) {
        if self.items.values().any(|r| r.watcher_display == display)
            || self
                .pending_registrations
                .values()
                .any(|p| p.display == display)
        {
            return;
        }
        let removed = {
            let mut shared = lock_shared(&self.shared);
            match shared.registered.iter().position(|d| d == display) {
                Some(pos) => {
                    shared.registered.remove(pos);
                    true
                }
                None => false,
            }
        };
        if removed {
            if let Ok(emitter) = SignalEmitter::new(&self.conn, WATCHER_PATH) {
                let _ = WatcherIface::status_notifier_item_unregistered(&emitter, display).await;
            }
            emit_registered_items_changed(&self.conn).await;
        }
    }

    fn handle_command(&mut self, cmd: Command) {
        if cmd.service != Service::Tray {
            return;
        }
        let Some(slot) = slot_from_item_id(&cmd.target) else {
            return;
        };
        if !self.items.contains_key(&slot) {
            return;
        }
        match cmd.verb.as_str() {
            "activate" => self.submit_action(slot, QueuedAction::Activate),
            "secondary" => self.submit_action(slot, QueuedAction::Secondary),
            "context" => self.submit_action(slot, QueuedAction::Context),
            "scroll" => {
                let delta = cmd.value.clamp(-10, 10);
                if delta != 0 {
                    self.queue_scroll(slot, delta);
                }
            }
            "menu-open" => {
                let parent_id = cmd.value;
                let stamp = parse_menu_stamp(&cmd.input);
                let allowed = stamp.and_then(|(generation, path, key_path)| {
                    let key_path = match key_path {
                        Some(encoded) => Some(parse_panel_key_path(encoded)?),
                        None => None,
                    };
                    self.items.get(&slot).and_then(|rec| {
                        if rec.menu_generation != generation
                            || rec.props.menu_path.as_deref() != Some(path)
                        {
                            return None;
                        }
                        if parent_id == 0 {
                            return Some(None);
                        }
                        let tree = rec.menu_tree.as_ref()?;
                        let node = find_visible_menu_node(&tree.root, parent_id)?;
                        if !node.enabled || !is_submenu_node(node) {
                            return None;
                        }
                        let path = find_menu_path(&tree.root, parent_id)
                            .unwrap_or_else(|| vec![parent_id]);
                        let steps = match key_path {
                            Some(keys) => {
                                if !valid_menu_open_keys(rec, &path, &keys) {
                                    return None;
                                }
                                build_active_steps_with_keys(
                                    &tree.root,
                                    &path,
                                    &keys,
                                    rec.active_path.as_deref(),
                                )
                            }
                            None => {
                                build_active_steps(&tree.root, &path, rec.active_path.as_deref())
                            }
                        };
                        Some(Some(steps))
                    })
                });
                if let Some(target) = allowed {
                    if let Some(rec) = self.items.get_mut(&slot) {
                        match target {
                            None => rec.active_path = None,
                            Some(steps) => {
                                rec.active_path = Some(steps);
                                sync_active_menu_state(rec);
                            }
                        }
                    }
                    self.schedule_menu_fetch(slot, parent_id, true, true);
                }
            }
            "menu-click" => {
                let id = cmd.value;
                let admitted = parse_menu_stamp(&cmd.input).and_then(|(generation, path, _)| {
                    self.items.get(&slot).and_then(|rec| {
                        if rec.menu_generation != generation
                            || rec.props.menu_path.as_deref() != Some(path)
                        {
                            return None;
                        }
                        let tree = rec.menu_tree.as_ref()?;
                        let node = find_visible_menu_node(&tree.root, id)?;
                        if node.enabled
                            && node.visible
                            && !node.is_separator
                            && !is_submenu_node(node)
                        {
                            Some((path.to_string(), generation))
                        } else {
                            None
                        }
                    })
                });
                if let Some((menu_path, generation)) = admitted {
                    self.submit_action(
                        slot,
                        QueuedAction::MenuEvent {
                            id,
                            menu_path,
                            generation,
                        },
                    );
                }
            }
            _ => {}
        }
    }

    fn submit_action(&mut self, slot: u64, action: QueuedAction) {
        if !self.items.contains_key(&slot) {
            return;
        }
        let now = tokio::time::Instant::now();
        while self
            .queued_actions
            .front()
            .is_some_and(|pending| pending.deadline <= now)
        {
            self.queued_actions.pop_front();
        }
        if self.queued_actions.len() >= MAX_ACTION_QUEUE {
            return;
        }
        self.queued_actions.push_back(PendingAction {
            slot,
            action,
            deadline: now + ACTION_TIMEOUT,
        });
        self.pump_actions();
    }

    fn pump_actions(&mut self) {
        loop {
            let now = tokio::time::Instant::now();
            while self.queued_actions.front().is_some_and(|pending| {
                pending.deadline.saturating_duration_since(now) < MIN_ACTION_REMAINING
            }) {
                self.queued_actions.pop_front();
            }
            let Some(front) = self.queued_actions.front() else {
                break;
            };
            if !self.items.contains_key(&front.slot) {
                self.queued_actions.pop_front();
                continue;
            }
            let Ok(permit) = self.action_sem.clone().try_acquire_owned() else {
                break;
            };
            let Some(pending) = self.queued_actions.pop_front() else {
                break;
            };
            self.spawn_queued_action(pending, permit);
        }
    }

    fn spawn_queued_action(
        &mut self,
        pending: PendingAction,
        permit: tokio::sync::OwnedSemaphorePermit,
    ) {
        let now = tokio::time::Instant::now();
        if pending.deadline.saturating_duration_since(now) < MIN_ACTION_REMAINING {
            return;
        }
        let (conn, dest, path, iface, stop, tx) = {
            let Some(rec) = self.items.get(&pending.slot) else {
                return;
            };
            if let QueuedAction::MenuEvent {
                id,
                menu_path,
                generation,
            } = &pending.action
            {
                if rec.props.menu_path.as_deref() != Some(menu_path.as_str())
                    || rec.menu_generation != *generation
                {
                    return;
                }
                let Some(tree) = rec.menu_tree.as_ref() else {
                    return;
                };
                let Some(node) = find_visible_menu_node(&tree.root, *id) else {
                    return;
                };
                if !(node.enabled && node.visible && !node.is_separator && !is_submenu_node(node)) {
                    return;
                }
            }
            (
                self.conn.clone(),
                rec.dest.clone(),
                rec.path.clone(),
                rec.sni_iface.clone(),
                self.stop.clone(),
                self.event_tx.clone(),
            )
        };
        let slot = pending.slot;
        let action = pending.action;
        let deadline = pending.deadline;
        let guard = ActionTaskGuard::new(permit, tx, None);
        let abort = self.tasks.spawn(async move {
            let mut guard = guard;
            if *stop.borrow() {
                guard.suppress();
                return;
            }
            let mut stop = stop;
            if tokio::time::Instant::now() >= deadline {
                guard.finish(&mut stop, true).await;
                return;
            }
            let timed_out = tokio::select! {
                _ = stop.changed() => {
                    guard.suppress();
                    return;
                }
                res = tokio::time::timeout_at(
                    deadline,
                    execute_action(&conn, &dest, &path, &iface, action),
                ) => res.is_err(),
            };
            guard.finish(&mut stop, timed_out).await;
        });
        if let Some(rec) = self.items.get_mut(&slot) {
            rec.request_aborts.retain(|h| !h.is_finished());
            rec.request_aborts.push(abort);
        }
    }

    fn queue_scroll(&mut self, slot: u64, delta: i32) {
        if delta == 0 {
            return;
        }
        let Some(rec) = self.items.get_mut(&slot) else {
            return;
        };
        rec.pending_scroll = rec.pending_scroll.saturating_add(delta);
        if rec.pending_scroll_since.is_none() {
            rec.pending_scroll_since = Some(tokio::time::Instant::now());
        }
        self.pump_pending_scroll();
    }

    fn pump_pending_scroll(&mut self) {
        let slots: Vec<u64> = self
            .items
            .iter()
            .filter(|(_, rec)| rec.pending_scroll != 0 && rec.scroll_inflight_seq.is_none())
            .map(|(slot, _)| *slot)
            .collect();
        for slot in slots {
            self.schedule_scroll(slot);
        }
    }

    fn schedule_scroll(&mut self, slot: u64) {
        let now = tokio::time::Instant::now();
        let deadline = {
            let Some(rec) = self.items.get(&slot) else {
                return;
            };
            if rec.scroll_inflight_seq.is_some() || rec.pending_scroll == 0 {
                return;
            }
            let since = rec.pending_scroll_since.unwrap_or(now);
            let deadline = since + ACTION_TIMEOUT;
            if deadline.saturating_duration_since(now) < MIN_ACTION_REMAINING {
                if let Some(rec) = self.items.get_mut(&slot) {
                    rec.pending_scroll = 0;
                    rec.pending_scroll_since = None;
                }
                return;
            }
            deadline
        };
        let Ok(permit) = self.action_sem.clone().try_acquire_owned() else {
            return;
        };
        let (delta, dest, path, iface, seq, conn, stop, tx) = {
            let Some(rec) = self.items.get_mut(&slot) else {
                return;
            };
            if rec.scroll_inflight_seq.is_some() || rec.pending_scroll == 0 {
                return;
            }
            let delta = std::mem::take(&mut rec.pending_scroll);
            rec.pending_scroll_since = None;
            rec.scroll_seq = rec.scroll_seq.wrapping_add(1);
            let seq = rec.scroll_seq;
            rec.scroll_inflight_seq = Some(seq);
            (
                delta,
                rec.dest.clone(),
                rec.path.clone(),
                rec.sni_iface.clone(),
                seq,
                self.conn.clone(),
                self.stop.clone(),
                self.event_tx.clone(),
            )
        };
        let guard = ActionTaskGuard::new(permit, tx, Some((slot, seq)));
        let abort = self.tasks.spawn(async move {
            let mut guard = guard;
            if *stop.borrow() {
                guard.suppress();
                return;
            }
            let mut stop = stop;
            if tokio::time::Instant::now() >= deadline {
                guard.finish(&mut stop, true).await;
                return;
            }
            let timed_out = tokio::select! {
                _ = stop.changed() => {
                    guard.suppress();
                    return;
                }
                res = tokio::time::timeout_at(
                    deadline,
                    sni_call(&conn, &dest, &path, &iface, SniAction::Scroll(delta)),
                ) => res.is_err(),
            };
            guard.finish(&mut stop, timed_out).await;
        });
        if let Some(rec) = self.items.get_mut(&slot) {
            rec.request_aborts.retain(|h| !h.is_finished());
            rec.request_aborts.push(abort);
        }
    }

    fn on_action_done(&mut self, scroll_task: Option<(u64, u64)>, timed_out: bool) {
        if let Some((slot, seq)) = scroll_task
            && let Some(rec) = self.items.get_mut(&slot)
            && rec.scroll_inflight_seq == Some(seq)
        {
            rec.scroll_inflight_seq = None;
            if timed_out {
                rec.pending_scroll = 0;
                rec.pending_scroll_since = None;
            }
        }
        self.pump_pending_scroll();
        self.pump_actions();
    }

    fn render_view(&self) -> View {
        let mut view = View::default();
        let mut items = Vec::new();
        let mut panels = BTreeMap::new();
        for (slot, rec) in &self.items {
            if is_hidden_tray_item(rec) {
                continue;
            }
            let item_id = format!("tray-{slot}");
            let item_text = rec
                .props
                .title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    rec.props
                        .id
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or("Tray item")
                .to_string();
            let tooltip = build_tooltip(rec, &item_text);
            let icon = Some(pick_icon(rec, &self.config, &item_id));
            let root_panel = rec
                .props
                .menu_path
                .as_ref()
                .map(|_| menu_panel_id(*slot, &[]));
            let mk = |verb: &str| Command::new(Service::Tray, verb, item_id.clone());
            let menu_open = |verb: &str| {
                stamp_menu_command_with_key(
                    rec,
                    Command::new(Service::Tray, verb, item_id.clone()).value(0),
                    &[],
                )
            };
            let left = if rec.props.item_is_menu {
                match &root_panel {
                    Some(pid) => Action::Open(pid.clone(), menu_open("menu-open")),
                    None => Action::Send(mk("context")),
                }
            } else {
                Action::Send(mk("activate"))
            };
            let right = match &root_panel {
                Some(pid) => Action::Open(pid.clone(), menu_open("menu-open")),
                None => Action::Send(mk("context")),
            };
            let middle = Action::Send(mk("secondary"));
            let up = Action::Send(Command::new(Service::Tray, "scroll", item_id.clone()).value(1));
            let down =
                Action::Send(Command::new(Service::Tray, "scroll", item_id.clone()).value(-1));
            let offers_menu_action = matches!(&right, Action::Open(_, _));
            items.push(Item {
                id: item_id.clone(),
                text: item_text.clone(),
                tooltip,
                icon,
                left,
                right,
                middle,
                up,
                down,
                ..Item::default()
            });
            if root_panel.is_some() {
                build_menu_panels(rec, &item_text, &mut panels);
            }
            if view.network_applet_id.is_none()
                && is_network_applet_item(rec)
                && offers_menu_action
                && !(rec.menu_failed && rec.menu_tree.is_none())
                && root_panel
                    .as_ref()
                    .is_some_and(|panel_id| panels.contains_key(panel_id))
            {
                view.network_applet_id = Some(item_id);
            }
        }
        if !items.is_empty() {
            view.items.insert("tray".to_string(), items);
        }
        view.panels = panels;
        view
    }
}

async fn emit_registered_items_changed(conn: &Connection) {
    if let Ok(iface_ref) = conn
        .object_server()
        .interface::<_, WatcherIface>(WATCHER_PATH)
        .await
    {
        let iface = iface_ref.get().await;
        let _ = WatcherIface::registered_status_notifier_items_changed(
            &iface,
            iface_ref.signal_emitter(),
        )
        .await;
    }
}

/// NetworkManager's applet identity for reuse by the signal button. Match only
/// its exact SNI Id; fall back to its exact object path when Id is missing/empty.
fn is_network_applet_item(rec: &ItemRecord) -> bool {
    match rec.props.id.as_deref() {
        Some(id) if !id.trim().is_empty() => id == "nm-applet",
        _ => rec.path == "/org/ayatana/NotificationItem/nm_applet",
    }
}

/// Blueman's background applet stays registered with the watcher, but is
/// hidden from the rendered tray and its menu panels. Match only its exact
/// stable SNI Id; fall back to its exact object path when Id is missing/empty.
fn is_hidden_tray_item(rec: &ItemRecord) -> bool {
    match rec.props.id.as_deref() {
        Some(id) if !id.trim().is_empty() => id == "blueman",
        _ => rec.path == "/org/blueman/sni",
    }
}

const MENU_STAMP_SEP: char = '\u{1f}';

fn stamp_menu_command(rec: &ItemRecord, mut cmd: Command) -> Command {
    cmd.input = format!(
        "{}{}{}",
        rec.menu_generation,
        MENU_STAMP_SEP,
        rec.props.menu_path.as_deref().unwrap_or("")
    );
    cmd
}

fn stamp_menu_command_with_key(
    rec: &ItemRecord,
    mut cmd: Command,
    key_path: &[MenuPanelKey],
) -> Command {
    cmd.input = format!(
        "{}{}{}{}{}",
        rec.menu_generation,
        MENU_STAMP_SEP,
        rec.props.menu_path.as_deref().unwrap_or(""),
        MENU_STAMP_SEP,
        encode_panel_path(key_path)
    );
    cmd
}

fn parse_menu_stamp(input: &str) -> Option<(u64, &str, Option<&str>)> {
    let (generation, rest) = input.split_once(MENU_STAMP_SEP)?;
    let generation = generation.parse::<u64>().ok()?;
    let (path, key_path) = match rest.split_once(MENU_STAMP_SEP) {
        Some((path, key_path)) => (path, Some(key_path)),
        None => (rest, None),
    };
    Some((generation, path, key_path))
}

fn parse_panel_key_path(encoded: &str) -> Option<Vec<MenuPanelKey>> {
    if encoded.is_empty() || encoded == "root" {
        return Some(Vec::new());
    }
    let mut keys = Vec::new();
    for part in encoded.split('_') {
        if part.is_empty() {
            return None;
        }
        if let Some(rest) = part.strip_prefix('x') {
            keys.push(MenuPanelKey {
                id: rest.parse::<i32>().ok()?,
                escaped: true,
            });
        } else if let Some(rest) = part.strip_prefix('n') {
            let magnitude = rest.parse::<u32>().ok()?;
            let id = i32::try_from(-i64::from(magnitude)).ok()?;
            keys.push(MenuPanelKey::plain(id));
        } else {
            keys.push(MenuPanelKey::plain(part.parse::<i32>().ok()?));
        }
    }
    Some(keys)
}

fn slot_from_item_id(id: &str) -> Option<u64> {
    let rest = id.strip_prefix("tray-")?;
    if rest.is_empty() || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    rest.parse::<u64>().ok()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct MenuPanelKey {
    id: i32,
    escaped: bool,
}

impl MenuPanelKey {
    fn plain(id: i32) -> Self {
        Self { id, escaped: false }
    }
}

fn encode_panel_path(path: &[MenuPanelKey]) -> String {
    let mut out = String::new();
    for (index, key) in path.iter().enumerate() {
        if index > 0 {
            out.push('_');
        }
        if key.escaped {
            out.push('x');
            out.push_str(&key.id.to_string());
        } else if key.id < 0 {
            out.push('n');
            out.push_str(&key.id.unsigned_abs().to_string());
        } else {
            out.push_str(&key.id.to_string());
        }
    }
    if out.is_empty() {
        out.push_str("root");
    }
    out
}

fn menu_panel_id(slot: u64, path: &[MenuPanelKey]) -> String {
    if path.is_empty() {
        format!("tray-menu-{slot}")
    } else {
        format!("tray-menu-{slot}-{}", encode_panel_path(path))
    }
}

fn menu_key_path_from(steps: &[ActiveMenuStep], numeric_path: &[i32]) -> Vec<MenuPanelKey> {
    let mut keys = Vec::with_capacity(numeric_path.len());
    let mut active_prefix = true;
    for (index, id) in numeric_path.iter().copied().enumerate() {
        if active_prefix {
            if let Some(step) = steps.get(index) {
                if step.resolved && step.id == id {
                    keys.push(step.key);
                    continue;
                }
                active_prefix = false;
                keys.push(MenuPanelKey {
                    id,
                    escaped: !step.key.escaped && step.key.id == id,
                });
                continue;
            }
            active_prefix = false;
        }
        keys.push(MenuPanelKey::plain(id));
    }
    keys
}

fn menu_key_path(rec: &ItemRecord, numeric_path: &[i32]) -> Vec<MenuPanelKey> {
    menu_key_path_from(rec.active_path.as_deref().unwrap_or(&[]), numeric_path)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum MenuApply {
    Applied,
    RefreshRoot,
    Stale,
}

fn menu_tree_stats(node: &wire::MenuNode, depth: u8) -> (usize, u8) {
    let mut count = 1usize;
    let mut max_depth = depth;
    for child in &node.children {
        let (child_count, child_depth) = menu_tree_stats(child, depth.saturating_add(1));
        count = count.saturating_add(child_count);
        max_depth = max_depth.max(child_depth);
    }
    (count, max_depth)
}

fn find_menu_budget(node: &wire::MenuNode, id: i32, depth: u8) -> Option<(u8, usize)> {
    if node.id == id {
        let (count, _) = menu_tree_stats(node, depth);
        return Some((depth, count));
    }
    for child in &node.children {
        if let Some(found) = find_menu_budget(child, id, depth.saturating_add(1)) {
            return Some(found);
        }
    }
    None
}

/// Apply a GetLayout response. Root responses replace the tree; non-root
/// responses are grafted only onto the matching parent and only when the
/// resulting tree still fits the global depth and node budgets. Anything else
/// asks the caller to refresh the root instead of installing a subtree as root.
fn collect_menu_ids(node: &wire::MenuNode, out: &mut Vec<i32>) {
    out.push(node.id);
    for child in &node.children {
        collect_menu_ids(child, out);
    }
}

fn apply_menu_tree(
    current: &mut Option<wire::MenuTree>,
    revision: &mut u32,
    loaded: &mut HashSet<i32>,
    parent_id: i32,
    tree: wire::MenuTree,
) -> MenuApply {
    if tree.revision < *revision {
        return MenuApply::Stale;
    }
    if parent_id == 0 {
        *revision = tree.revision;
        *current = Some(tree);
        loaded.clear();
        return MenuApply::Applied;
    }
    if tree.root.id != parent_id {
        return MenuApply::RefreshRoot;
    }
    let Some(root) = current.as_mut() else {
        return MenuApply::RefreshRoot;
    };
    let (total_nodes, _) = menu_tree_stats(&root.root, 0);
    let Some((target_depth, old_count)) = find_menu_budget(&root.root, parent_id, 0) else {
        return MenuApply::RefreshRoot;
    };
    let (incoming_nodes, incoming_depth) = menu_tree_stats(&tree.root, 0);
    if total_nodes
        .saturating_sub(old_count)
        .saturating_add(incoming_nodes)
        > wire::MAX_MENU_NODES
        || target_depth.saturating_add(incoming_depth) > wire::MAX_MENU_DEPTH
    {
        return MenuApply::RefreshRoot;
    }
    let Some(existing) = find_menu_node(&root.root, parent_id) else {
        return MenuApply::RefreshRoot;
    };
    let mut old_ids = Vec::new();
    collect_menu_ids(existing, &mut old_ids);
    let Some(node) = find_menu_node_mut(&mut root.root, parent_id) else {
        return MenuApply::RefreshRoot;
    };
    *node = tree.root;
    for id in old_ids {
        loaded.remove(&id);
    }
    *revision = tree.revision;
    loaded.insert(parent_id);
    MenuApply::Applied
}

fn find_menu_node(node: &wire::MenuNode, id: i32) -> Option<&wire::MenuNode> {
    if node.id == id {
        return Some(node);
    }
    node.children
        .iter()
        .find_map(|child| find_menu_node(child, id))
}

fn find_visible_menu_node(node: &wire::MenuNode, id: i32) -> Option<&wire::MenuNode> {
    for child in &node.children {
        if !child.visible {
            continue;
        }
        if child.id == id {
            return Some(child);
        }
        if let Some(found) = find_visible_menu_node(child, id) {
            return Some(found);
        }
    }
    None
}

fn find_menu_path(node: &wire::MenuNode, id: i32) -> Option<Vec<i32>> {
    for child in &node.children {
        if child.id == id {
            return Some(vec![id]);
        }
        if let Some(mut path) = find_menu_path(child, id) {
            path.insert(0, child.id);
            return Some(path);
        }
    }
    None
}

fn find_menu_node_mut(node: &mut wire::MenuNode, id: i32) -> Option<&mut wire::MenuNode> {
    if node.id == id {
        return Some(node);
    }
    for child in &mut node.children {
        if let Some(found) = find_menu_node_mut(child, id) {
            return Some(found);
        }
    }
    None
}

fn is_submenu_node(node: &wire::MenuNode) -> bool {
    node.has_submenu || !node.children.is_empty()
}

fn render_label(node: &wire::MenuNode) -> String {
    let base = node.label.clone().unwrap_or_default();
    let prefix = match (node.toggle_type, node.toggle_state) {
        (Some(wire::ToggleType::Checkmark), 1) => "\u{2713} ",
        (Some(wire::ToggleType::Checkmark), 0) => "\u{25a1} ",
        (Some(wire::ToggleType::Checkmark), _) => "\u{2212} ",
        (Some(wire::ToggleType::Radio), 1) => "\u{25cf} ",
        (Some(wire::ToggleType::Radio), 0) => "\u{25cb} ",
        (Some(wire::ToggleType::Radio), _) => "\u{2212} ",
        _ => "",
    };
    let mut label = format!("{prefix}{base}");
    if is_submenu_node(node) {
        label.push_str(" \u{203a}");
    }
    label
}

fn toggle_indicator(node: &wire::MenuNode) -> Option<Indicator> {
    node.toggle_type.map(|_| match node.toggle_state {
        1 => Indicator::On,
        0 => Indicator::Off,
        _ => Indicator::Unknown,
    })
}

fn back_row_to(
    rec: &ItemRecord,
    item_id: &str,
    row_key_path: &[MenuPanelKey],
    parent_key_path: &[MenuPanelKey],
    parent_node_id: i32,
) -> Row {
    let parent_panel = menu_panel_id(rec.slot, parent_key_path);
    Row::Buttons(vec![Item {
        id: format!("tray-{}-back-{}", rec.slot, encode_panel_path(row_key_path)),
        text: "\u{2190} Back".to_string(),
        left: Action::Open(
            parent_panel,
            stamp_menu_command_with_key(
                rec,
                Command::new(Service::Tray, "menu-open", item_id).value(parent_node_id),
                parent_key_path,
            ),
        ),
        ..Item::default()
    }])
}

fn back_row(
    rec: &ItemRecord,
    item_id: &str,
    panel_key_path: &[MenuPanelKey],
    parent_node_id: i32,
) -> Row {
    let parent_path = &panel_key_path[..panel_key_path.len().saturating_sub(1)];
    back_row_to(rec, item_id, panel_key_path, parent_path, parent_node_id)
}

fn nearest_resolved_parent(
    steps: &[ActiveMenuStep],
    before_index: usize,
) -> (Vec<MenuPanelKey>, i32) {
    let mut key_path = Vec::new();
    let mut parent_node_id = 0;
    for step in &steps[..before_index] {
        if !step.resolved {
            break;
        }
        key_path.push(step.key);
        parent_node_id = step.id;
    }
    (key_path, parent_node_id)
}

fn render_menu_rows(
    rec: &ItemRecord,
    item_id: &str,
    children: &[wire::MenuNode],
    parent_path: &[i32],
    out: &mut Vec<Row>,
) {
    let mut pending_separator = false;
    let mut any = false;
    for node in children {
        if !node.visible {
            continue;
        }
        if node.is_separator {
            if any {
                pending_separator = true;
            }
            continue;
        }
        if pending_separator {
            out.push(Row::Separator);
            pending_separator = false;
        }
        any = true;
        let mut path = parent_path.to_vec();
        path.push(node.id);
        let key_path = menu_key_path(rec, &path);
        let submenu = is_submenu_node(node);
        let action = if !node.enabled {
            Action::None
        } else if submenu {
            let child_panel = menu_panel_id(rec.slot, &key_path);
            Action::Open(
                child_panel,
                stamp_menu_command_with_key(
                    rec,
                    Command::new(Service::Tray, "menu-open", item_id).value(node.id),
                    &key_path,
                ),
            )
        } else {
            Action::Send(stamp_menu_command(
                rec,
                Command::new(Service::Tray, "menu-click", item_id).value(node.id),
            ))
        };
        out.push(Row::Buttons(vec![Item {
            id: format!("tray-{}-m-{}", rec.slot, encode_panel_path(&key_path)),
            text: render_label(node),
            indicator: toggle_indicator(node),
            left: action,
            ..Item::default()
        }]));
    }
}

fn walk_menu_node(
    rec: &ItemRecord,
    item_id: &str,
    node: &wire::MenuNode,
    parent_path: &[i32],
    panels: &mut BTreeMap<String, Panel>,
) {
    if !node.visible {
        return;
    }
    let mut path = parent_path.to_vec();
    path.push(node.id);
    let key_path = menu_key_path(rec, &path);
    if is_submenu_node(node) {
        let pid = menu_panel_id(rec.slot, &key_path);
        let active_failure = rec
            .active_path
            .as_deref()
            .and_then(|steps| {
                let step = steps.get(path.len().checked_sub(1)?)?;
                (step.resolved && step.id == node.id).then_some(step.failed)
            })
            .flatten();
        let failure = active_failure.or_else(|| rec.failed_submenus.get(&node.id).copied());
        let mut rows = if let Some(timed_out) = failure {
            vec![Row::Text(
                if timed_out {
                    "Submenu timed out"
                } else {
                    "Menu unavailable"
                }
                .to_string(),
            )]
        } else if node.children.is_empty() && !rec.loaded_submenus.contains(&node.id) {
            vec![Row::Text("Loading menu\u{2026}".to_string())]
        } else {
            let mut rows = Vec::new();
            render_menu_rows(rec, item_id, &node.children, &path, &mut rows);
            if rows.is_empty() {
                rows.push(Row::Text("No menu items".to_string()));
            }
            rows
        };
        rows.insert(
            0,
            back_row(
                rec,
                item_id,
                &key_path,
                parent_path.last().copied().unwrap_or(0),
            ),
        );
        let title = node
            .label
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "Menu".to_string());
        panels.insert(
            pid,
            Panel {
                title,
                radio: None,
                rows,
            },
        );
        for child in &node.children {
            walk_menu_node(rec, item_id, child, &path, panels);
        }
    }
}

fn build_menu_panels(rec: &ItemRecord, item_text: &str, panels: &mut BTreeMap<String, Panel>) {
    let item_id = format!("tray-{}", rec.slot);
    let root_panel = menu_panel_id(rec.slot, &[]);
    let Some(tree) = &rec.menu_tree else {
        let placeholder = if rec.menu_failed {
            "Menu unavailable"
        } else {
            "Loading menu\u{2026}"
        };
        panels.insert(
            root_panel,
            Panel {
                title: item_text.to_string(),
                radio: None,
                rows: vec![Row::Text(placeholder.to_string())],
            },
        );
        return;
    };
    let mut rows = Vec::new();
    render_menu_rows(rec, &item_id, &tree.root.children, &[], &mut rows);
    if rows.is_empty() {
        rows.push(Row::Text("No menu items".to_string()));
    }
    panels.insert(
        root_panel,
        Panel {
            title: item_text.to_string(),
            radio: None,
            rows,
        },
    );
    for child in &tree.root.children {
        walk_menu_node(rec, &item_id, child, &[], panels);
    }
    if let Some(steps) = &rec.active_path {
        let mut key_prefix = Vec::new();
        for (i, step) in steps.iter().enumerate() {
            key_prefix.push(step.key);
            let pid = menu_panel_id(rec.slot, &key_prefix);
            let failure = steps[..=i]
                .iter()
                .enumerate()
                .find_map(|(index, step)| step.failed.map(|timed_out| (index, timed_out)));
            let (parent_key_path, parent_node_id) = nearest_resolved_parent(steps, i);
            if let Some((failure_index, timed_out)) = failure {
                if !timed_out && is_network_applet_item(rec) && steps[failure_index].missing {
                    let mut rows = vec![back_row_to(
                        rec,
                        &item_id,
                        &key_prefix,
                        &parent_key_path,
                        parent_node_id,
                    )];
                    rows.push(Row::Text("Submenu no longer listed".to_string()));
                    rows.push(Row::Buttons(vec![Item {
                        id: format!(
                            "tray-{}-open-network-{}",
                            rec.slot,
                            encode_panel_path(&key_prefix)
                        ),
                        text: "Open Network".to_string(),
                        left: Action::Panel("network".to_string()),
                        ..Item::default()
                    }]));
                    panels.insert(
                        pid,
                        Panel {
                            title: "Menu".to_string(),
                            radio: None,
                            rows,
                        },
                    );
                    continue;
                }
                let title = panels
                    .get(&pid)
                    .map(|panel| panel.title.clone())
                    .or_else(|| step.label.clone())
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| "Menu".to_string());
                let mut rows = vec![back_row_to(
                    rec,
                    &item_id,
                    &key_prefix,
                    &parent_key_path,
                    parent_node_id,
                )];
                rows.push(Row::Text(
                    if timed_out {
                        "Submenu timed out"
                    } else {
                        "Menu unavailable"
                    }
                    .to_string(),
                ));
                panels.insert(
                    pid,
                    Panel {
                        title,
                        radio: None,
                        rows,
                    },
                );
                continue;
            }
            if panels.contains_key(&pid) {
                continue;
            }
            let title = step
                .label
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "Menu".to_string());
            panels.insert(
                pid,
                Panel {
                    title,
                    radio: None,
                    rows: vec![
                        back_row_to(rec, &item_id, &key_prefix, &parent_key_path, parent_node_id),
                        Row::Text("Loading menu\u{2026}".to_string()),
                    ],
                },
            );
        }
    }
}

fn pick_icon(rec: &ItemRecord, config: &Config, item_id: &str) -> Icon {
    let override_name = rec
        .props
        .id
        .as_deref()
        .and_then(|id| config.icons.get(id))
        .or_else(|| {
            rec.service_name
                .as_deref()
                .and_then(|name| config.icons.get(name))
        })
        .or_else(|| config.icons.get(item_id));
    if let Some(name) = override_name
        && !name.trim().is_empty()
    {
        return Icon::Name(name.clone());
    }
    let needs_attention = rec
        .props
        .status
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("NeedsAttention"));
    if needs_attention {
        if let Some(p) = &rec.props.attention_icon_pixmap {
            return Icon::Rgba {
                width: p.width,
                height: p.height,
                pixels: p.pixels.clone(),
            };
        }
        if let Some(name) = &rec.props.attention_icon_name
            && !name.trim().is_empty()
        {
            return Icon::Name(name.clone());
        }
    }
    if let Some(p) = &rec.props.icon_pixmap {
        return Icon::Rgba {
            width: p.width,
            height: p.height,
            pixels: p.pixels.clone(),
        };
    }
    if let Some(name) = &rec.props.icon_name
        && !name.trim().is_empty()
    {
        return Icon::Name(name.clone());
    }
    Icon::Name("application-x-executable".to_string())
}

fn build_tooltip(rec: &ItemRecord, item_text: &str) -> String {
    let title = rec
        .props
        .tooltip
        .as_ref()
        .map(|t| t.title.trim())
        .filter(|s| !s.is_empty());
    let desc = rec
        .props
        .tooltip
        .as_ref()
        .map(|t| t.description.trim())
        .filter(|s| !s.is_empty());
    let mut text = match (title, desc) {
        (Some(t), Some(d)) if t != d => format!("{t}\n{d}"),
        (Some(t), _) => t.to_string(),
        (_, Some(d)) => d.to_string(),
        _ => String::new(),
    };
    if text.is_empty() {
        text = item_text.to_string();
    }
    if text.chars().count() > 1024 {
        text = text.chars().take(1024).collect();
    }
    text
}

async fn fetch_props(conn: &Connection, dest: &str, path: &str) -> Result<FetchedProps, ()> {
    for iface in [SNI_KDE, SNI_FDO] {
        let args = (iface,);
        let call = conn.call_method(
            Some(dest),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "GetAll",
            &args,
        );
        let msg = match timeout(PROPS_TIMEOUT, call).await {
            Ok(Ok(msg)) => msg,
            _ => continue,
        };
        let body = msg.body();
        let bytes = body.data().bytes();
        if bytes.len() > MAX_BODY_PROPS {
            continue;
        }
        let big = body.data().context().endian() == Endian::Big;
        if let Some(props) = wire::parse_sni_properties_all(bytes, big)
            && props.has_data()
        {
            return Ok(FetchedProps {
                iface: iface.to_string(),
                props,
            });
        }
    }
    Err(())
}

async fn fetch_menu(
    conn: &Connection,
    dest: &str,
    menu_path: &str,
    parent_id: i32,
    about_to_show: bool,
) -> Result<wire::MenuTree, MenuFetchError> {
    if about_to_show {
        let args = (parent_id,);
        let call = conn.call_method(Some(dest), menu_path, Some(DBUSMENU), "AboutToShow", &args);
        let _ = timeout(ABOUT_TIMEOUT, call).await;
    }
    let property_names = vec![
        "label",
        "type",
        "enabled",
        "visible",
        "toggle-type",
        "toggle-state",
        "children-display",
    ];
    let args = (parent_id, -1i32, property_names);
    let call = conn.call_method(Some(dest), menu_path, Some(DBUSMENU), "GetLayout", &args);
    let msg = match timeout(LAYOUT_TIMEOUT, call).await {
        Ok(Ok(msg)) => msg,
        Ok(Err(_)) => return Err(MenuFetchError::Failed),
        Err(_) => return Err(MenuFetchError::Timeout),
    };
    let body = msg.body();
    let bytes = body.data().bytes();
    if bytes.len() > MAX_BODY_MENU {
        return Err(MenuFetchError::Failed);
    }
    let big = body.data().context().endian() == Endian::Big;
    wire::parse_menu_layout(bytes, big).ok_or(MenuFetchError::Failed)
}

async fn execute_action(
    conn: &Connection,
    dest: &str,
    path: &str,
    iface: &str,
    action: QueuedAction,
) {
    match action {
        QueuedAction::Activate => {
            sni_call(conn, dest, path, iface, SniAction::Activate).await;
        }
        QueuedAction::Secondary => {
            sni_call(conn, dest, path, iface, SniAction::Secondary).await;
        }
        QueuedAction::Context => {
            sni_call(conn, dest, path, iface, SniAction::Context).await;
        }
        QueuedAction::MenuEvent { id, menu_path, .. } => {
            send_menu_event(conn, dest, &menu_path, id).await;
        }
    }
}

async fn sni_call(conn: &Connection, dest: &str, path: &str, iface: &str, action: SniAction) {
    match action {
        SniAction::Activate => {
            let _ = conn
                .call_method(Some(dest), path, Some(iface), "Activate", &(0i32, 0i32))
                .await;
        }
        SniAction::Secondary => {
            let _ = conn
                .call_method(
                    Some(dest),
                    path,
                    Some(iface),
                    "SecondaryActivate",
                    &(0i32, 0i32),
                )
                .await;
        }
        SniAction::Context => {
            let _ = conn
                .call_method(Some(dest), path, Some(iface), "ContextMenu", &(0i32, 0i32))
                .await;
        }
        SniAction::Scroll(delta) => {
            let _ = conn
                .call_method(
                    Some(dest),
                    path,
                    Some(iface),
                    "Scroll",
                    &(delta, "vertical"),
                )
                .await;
        }
    }
}

async fn send_menu_event(conn: &Connection, dest: &str, menu_path: &str, id: i32) {
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as u32)
        .unwrap_or(0);
    let data = zbus::zvariant::Value::I32(0);
    let _ = conn
        .call_method(
            Some(dest),
            menu_path,
            Some(DBUSMENU),
            "Event",
            &(id, "clicked", data, timestamp),
        )
        .await;
}

async fn resolve_owner(conn: &Connection, bus: &str) -> Option<String> {
    if bus.starts_with(':') {
        return Some(bus.to_string());
    }
    let args = (bus,);
    let call = conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "GetNameOwner",
        &args,
    );
    let msg = match timeout(Duration::from_millis(400), call).await {
        Ok(Ok(msg)) => msg,
        _ => return None,
    };
    let body = msg.body();
    if body.data().bytes().len() > 4096 {
        return None;
    }
    let big = body.data().context().endian() == Endian::Big;
    wire::parse_single_string(body.data().bytes(), big)
}

async fn list_names(conn: &Connection) -> Option<Vec<String>> {
    let call = conn.call_method(
        Some("org.freedesktop.DBus"),
        "/org/freedesktop/DBus",
        Some("org.freedesktop.DBus"),
        "ListNames",
        &(),
    );
    let msg = match timeout(Duration::from_millis(500), call).await {
        Ok(Ok(msg)) => msg,
        _ => return None,
    };
    let body = msg.body();
    let bytes = body.data().bytes();
    if bytes.len() > 512 * 1024 {
        return None;
    }
    let big = body.data().context().endian() == Endian::Big;
    wire::parse_string_array(bytes, big, MAX_PROBE_SERVICES)
}

fn is_probe_candidate(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with(':')
        && !(name.starts_with("org.freedesktop.")
            || name.starts_with("org.kde.")
            || name.starts_with("org.gnome.")
            || name.starts_with("org.gtk.")
            || name.starts_with("org.a11y.")
            || name.starts_with("ca.desrt."))
}

async fn probe_prop(conn: &Connection, dest: &str, path: &str, iface: &str, prop: &str) -> bool {
    let args = (iface, prop);
    let call = conn.call_method(
        Some(dest),
        path,
        Some("org.freedesktop.DBus.Properties"),
        "Get",
        &args,
    );
    let msg = match timeout(PROBE_TIMEOUT, call).await {
        Ok(Ok(msg)) => msg,
        _ => return false,
    };
    let body = msg.body();
    if body.data().bytes().len() > 64 * 1024 {
        return false;
    }
    let big = body.data().context().endian() == Endian::Big;
    wire::parse_variant_string(body.data().bytes(), big).is_some()
}

async fn probe_service(
    conn: Connection,
    tx: mpsc::Sender<SessEvent>,
    stop: watch::Receiver<bool>,
    sem: Arc<Semaphore>,
    service: String,
    owner_hint: Option<String>,
) {
    if *stop.borrow() {
        return;
    }
    let mut stop = stop;
    let permit = tokio::select! {
        _ = stop.changed() => return,
        p = sem.acquire_owned() => match p {
            Ok(p) => p,
            Err(_) => return,
        },
    };
    if *stop.borrow() {
        drop(permit);
        return;
    }
    let sender_hint = owner_hint.clone().unwrap_or_default();
    let dest = owner_hint.unwrap_or_else(|| service.clone());
    let mut paths: Vec<String> = vec![
        "/StatusNotifierItem".to_string(),
        "/org/ayatana/NotificationItem/steam".to_string(),
        "/MenuBar".to_string(),
    ];
    for child in ayatana_child_paths(&conn, &dest).await {
        if paths.len() >= 20 {
            break;
        }
        if !paths.contains(&child) {
            paths.push(child);
        }
    }
    for path in paths {
        let is_sni = probe_prop(&conn, &dest, &path, SNI_KDE, "Id").await
            || probe_prop(&conn, &dest, &path, SNI_FDO, "Id").await
            || probe_prop(&conn, &dest, &path, SNI_KDE, "Status").await;
        if *stop.borrow() {
            drop(permit);
            return;
        }
        if is_sni {
            let (sender, reg_service) = if service.starts_with(':') {
                (service.clone(), path)
            } else {
                (sender_hint.clone(), format!("{service}{path}"))
            };
            drop(permit);
            emit_event(
                &tx,
                &mut stop,
                SessEvent::Register {
                    sender,
                    service: reg_service,
                    discovered: true,
                },
            )
            .await;
            return;
        }
    }
    drop(permit);
}

async fn ayatana_child_paths(conn: &Connection, dest: &str) -> Vec<String> {
    let call = conn.call_method(
        Some(dest),
        "/org/ayatana/NotificationItem",
        Some("org.freedesktop.DBus.Introspectable"),
        "Introspect",
        &(),
    );
    let msg = match timeout(PROBE_TIMEOUT, call).await {
        Ok(Ok(msg)) => msg,
        _ => return Vec::new(),
    };
    let body = msg.body();
    if body.data().bytes().len() > 64 * 1024 {
        return Vec::new();
    }
    let big = body.data().context().endian() == Endian::Big;
    let Some(xml) = wire::parse_single_string(body.data().bytes(), big) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for line in xml.lines() {
        let Some(pos) = line.find("<node name=\"") else {
            continue;
        };
        let rest = &line[pos + 12..];
        let Some(end) = rest.find('"') else {
            continue;
        };
        let name = &rest[..end];
        if !name.is_empty() && !name.contains('/') {
            out.push(format!("/org/ayatana/NotificationItem/{name}"));
        }
    }
    out
}

async fn startup_discovery(
    conn: Connection,
    tx: mpsc::Sender<SessEvent>,
    stop: watch::Receiver<bool>,
    sem: Arc<Semaphore>,
    our_unique: Option<String>,
    tasks: TaskTracker,
) {
    if *stop.borrow() {
        return;
    }
    let mut stop = stop;
    tokio::select! {
        _ = stop.changed() => return,
        _ = tokio::time::sleep(Duration::from_millis(120)) => {}
    }
    if *stop.borrow() {
        return;
    }
    let names = tokio::select! {
        _ = stop.changed() => return,
        names = list_names(&conn) => names,
    };
    let Some(names) = names else {
        return;
    };
    let mut spawned = 0usize;
    for name in names.into_iter().take(MAX_PROBE_SERVICES) {
        if Some(&name) == our_unique.as_ref() {
            continue;
        }
        // Only probe unique connections on startup: they cannot be
        // auto-started and every running tray app has one.
        if !name.starts_with(':') {
            continue;
        }
        if spawned >= MAX_PROBE_NAMES {
            break;
        }
        spawned += 1;
        let conn = conn.clone();
        let tx = tx.clone();
        let stop = stop.clone();
        let sem = sem.clone();
        let service = name.clone();
        tasks.spawn(probe_service(conn, tx, stop, sem, service, None));
    }
}

async fn emit_event(tx: &mpsc::Sender<SessEvent>, stop: &mut watch::Receiver<bool>, ev: SessEvent) {
    if *stop.borrow() {
        return;
    }
    tokio::select! {
        _ = stop.changed() => {}
        _ = tx.send(ev) => {}
    }
}

async fn name_owner_task(
    conn: Connection,
    tx: mpsc::Sender<SessEvent>,
    stop: watch::Receiver<bool>,
) {
    let rule = {
        let b = MatchRule::builder().msg_type(MessageType::Signal);
        let Ok(b) = b.sender("org.freedesktop.DBus") else {
            return;
        };
        let Ok(b) = b.path("/org/freedesktop/DBus") else {
            return;
        };
        let Ok(b) = b.interface("org.freedesktop.DBus") else {
            return;
        };
        let Ok(b) = b.member("NameOwnerChanged") else {
            return;
        };
        b.build().to_owned()
    };
    let mut stream = match MessageStream::for_match_rule(rule, &conn, Some(128)).await {
        Ok(stream) => stream,
        Err(_) => return,
    };
    let mut stop = stop;
    loop {
        if *stop.borrow() {
            break;
        }
        tokio::select! {
            _ = stop.changed() => break,
            item = stream.next() => {
                let Some(Ok(msg)) = item else { break; };
                let body = msg.body();
                if body.data().bytes().len() > 8192 {
                    continue;
                }
                let big = body.data().context().endian() == Endian::Big;
                if let Some((name, old_owner, new_owner)) =
                    wire::parse_three_strings(body.data().bytes(), big)
                {
                    emit_event(
                        &tx,
                        &mut stop,
                        SessEvent::NameOwnerChanged {
                            name,
                            old_owner,
                            new_owner,
                        },
                    )
                    .await;
                }
            }
        }
    }
}

async fn item_signal_loop(
    conn: Connection,
    owner: String,
    path: String,
    slot: u64,
    tx: mpsc::Sender<SessEvent>,
    stop: watch::Receiver<bool>,
) {
    let rule = {
        let b = MatchRule::builder().msg_type(MessageType::Signal);
        let Ok(b) = b.sender(owner.as_str()) else {
            return;
        };
        let Ok(b) = b.path(path.as_str()) else {
            return;
        };
        b.build().to_owned()
    };
    let mut stream = match MessageStream::for_match_rule(rule, &conn, Some(64)).await {
        Ok(stream) => stream,
        Err(_) => return,
    };
    let mut stop = stop;
    loop {
        if *stop.borrow() {
            break;
        }
        tokio::select! {
            _ = stop.changed() => break,
            item = stream.next() => {
                let Some(Ok(msg)) = item else { break; };
                let member = msg
                    .header()
                    .member()
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_default();
                let relevant = matches!(
                    member.as_str(),
                    "NewTitle"
                        | "NewIcon"
                        | "NewAttentionIcon"
                        | "NewOverlayIcon"
                        | "NewToolTip"
                        | "NewStatus"
                        | "NewMenu"
                        | "PropertiesChanged"
                );
                if relevant {
                    emit_event(
                        &tx,
                        &mut stop,
                        SessEvent::ItemSignal {
                            slot,
                            force_menu: member == "NewMenu",
                        },
                    )
                    .await;
                }
            }
        }
    }
}

async fn menu_signal_loop(
    conn: Connection,
    owner: String,
    menu_path: String,
    slot: u64,
    tx: mpsc::Sender<SessEvent>,
    stop: watch::Receiver<bool>,
) {
    let rule = {
        let b = MatchRule::builder().msg_type(MessageType::Signal);
        let Ok(b) = b.sender(owner.as_str()) else {
            return;
        };
        let Ok(b) = b.path(menu_path.as_str()) else {
            return;
        };
        let Ok(b) = b.interface(DBUSMENU) else {
            return;
        };
        b.build().to_owned()
    };
    let mut stream = match MessageStream::for_match_rule(rule, &conn, Some(64)).await {
        Ok(stream) => stream,
        Err(_) => return,
    };
    let mut stop = stop;
    loop {
        if *stop.borrow() {
            break;
        }
        tokio::select! {
            _ = stop.changed() => break,
            item = stream.next() => {
                let Some(Ok(msg)) = item else { break; };
                let member = msg
                    .header()
                    .member()
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_default();
                match member.as_str() {
                    "LayoutUpdated" => {
                        let body = msg.body();
                        if body.data().bytes().len() > 64 {
                            continue;
                        }
                        let big = body.data().context().endian() == Endian::Big;
                        if let Some((revision, parent)) =
                            wire::parse_layout_updated(body.data().bytes(), big)
                        {
                            emit_event(
                                &tx,
                                &mut stop,
                                SessEvent::MenuSignal {
                                    slot,
                                    parent: Some(parent),
                                    revision: Some(revision),
                                },
                            )
                            .await;
                        }
                    }
                    "ItemsPropertiesUpdated" => {
                        emit_event(
                            &tx,
                            &mut stop,
                            SessEvent::MenuSignal {
                                slot,
                                parent: None,
                                revision: None,
                            },
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{Config, Indicator, Settings, View};
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;
    use std::time::Instant;
    use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value as ZValue};

    #[derive(Default)]
    struct FakeCalls {
        activate: Vec<(i32, i32)>,
        secondary: Vec<(i32, i32)>,
        context: Vec<(i32, i32)>,
        scroll: Vec<(i32, String)>,
        about_to_show: Vec<i32>,
        get_layout_parents: Vec<i32>,
        events: Vec<(i32, String)>,
    }

    struct FakeSniState {
        id: String,
        title: String,
        icon_name: String,
        item_is_menu: bool,
        menu: Option<String>,
        pixmap: Vec<(i32, i32, Vec<u8>)>,
        tooltip: (String, String),
        property_delay_ms: u64,
        scroll_delay_ms: u64,
        activate_delay_ms: u64,
        fail_get_all: bool,
    }

    #[derive(Clone)]
    struct FakeSni {
        state: Arc<Mutex<FakeSniState>>,
        calls: Arc<Mutex<FakeCalls>>,
        hang_activate: bool,
    }

    #[zbus::interface(name = "org.kde.StatusNotifierItem")]
    impl FakeSni {
        #[zbus(property)]
        async fn id(&self) -> zbus::fdo::Result<String> {
            let (id, delay, fail) = {
                let state = self.state.lock().unwrap();
                (
                    state.id.clone(),
                    state.property_delay_ms,
                    state.fail_get_all,
                )
            };
            if fail {
                return Err(zbus::fdo::Error::Failed("stub failure".into()));
            }
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
            Ok(id)
        }

        #[zbus(property)]
        fn title(&self) -> String {
            self.state.lock().unwrap().title.clone()
        }

        #[zbus(property)]
        fn status(&self) -> String {
            "Active".to_string()
        }

        #[zbus(property)]
        fn icon_name(&self) -> String {
            self.state.lock().unwrap().icon_name.clone()
        }

        #[zbus(property)]
        fn icon_pixmap(&self) -> Vec<(i32, i32, Vec<u8>)> {
            self.state.lock().unwrap().pixmap.clone()
        }

        #[zbus(property)]
        fn tool_tip(&self) -> ToolTipValue {
            let state = self.state.lock().unwrap();
            (
                String::new(),
                Vec::new(),
                state.tooltip.0.clone(),
                state.tooltip.1.clone(),
            )
        }

        #[zbus(property)]
        fn item_is_menu(&self) -> bool {
            self.state.lock().unwrap().item_is_menu
        }

        #[zbus(property)]
        fn menu(&self) -> OwnedObjectPath {
            let path = self
                .state
                .lock()
                .unwrap()
                .menu
                .clone()
                .unwrap_or_else(|| "/NO_DBUSMENU".to_string());
            OwnedObjectPath::try_from(path.as_str()).unwrap()
        }

        async fn activate(&self, x: i32, y: i32) {
            let delay = if self.hang_activate {
                3000
            } else {
                self.state.lock().unwrap().activate_delay_ms
            };
            self.calls.lock().unwrap().activate.push((x, y));
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
        }

        async fn secondary_activate(&self, x: i32, y: i32) {
            self.calls.lock().unwrap().secondary.push((x, y));
        }

        async fn context_menu(&self, x: i32, y: i32) {
            self.calls.lock().unwrap().context.push((x, y));
        }

        async fn scroll(&self, delta: i32, orientation: String) {
            let delay = self.state.lock().unwrap().scroll_delay_ms;
            self.calls.lock().unwrap().scroll.push((delta, orientation));
            if delay > 0 {
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }
        }
    }

    #[derive(Default)]
    struct FakeMenuState {
        loaded_submenus: HashSet<i32>,
        revision: u32,
        dark_disabled: bool,
        delay_parent3_ms: u64,
        remove_level1: bool,
        hide_level1: bool,
        hide_level2: bool,
    }

    #[derive(Clone)]
    struct FakeMenu {
        state: Arc<Mutex<FakeMenuState>>,
        calls: Arc<Mutex<FakeCalls>>,
        hang_about_submenu: bool,
        hang_submenu_layout: bool,
        layout_delay_ms: u64,
        two_level: bool,
    }

    type LayoutEntry = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);
    type ToolTipValue = (String, Vec<(i32, i32, Vec<u8>)>, String, String);

    fn ov_str(s: &str) -> OwnedValue {
        OwnedValue::try_from(ZValue::from(s)).unwrap()
    }

    fn ov_bool(b: bool) -> OwnedValue {
        OwnedValue::try_from(ZValue::from(b)).unwrap()
    }

    fn ov_i32(i: i32) -> OwnedValue {
        OwnedValue::try_from(ZValue::from(i)).unwrap()
    }

    fn make_entry(id: i32, props: &[(&str, OwnedValue)], children: Vec<OwnedValue>) -> OwnedValue {
        let mut map = HashMap::new();
        for (k, v) in props {
            map.insert((*k).to_string(), v.clone());
        }
        let entry: LayoutEntry = (id, map, children);
        OwnedValue::try_from(ZValue::from(entry)).unwrap()
    }

    fn menu_child(id: i32, label: &str, enabled: bool, extra: &[(&str, OwnedValue)]) -> OwnedValue {
        let mut props: Vec<(&str, OwnedValue)> =
            vec![("label", ov_str(label)), ("enabled", ov_bool(enabled))];
        props.extend(extra.iter().map(|(k, v)| (*k, v.clone())));
        make_entry(id, &props, Vec::new())
    }

    #[zbus::interface(name = "com.canonical.dbusmenu")]
    impl FakeMenu {
        #[zbus(property)]
        fn version(&self) -> u32 {
            3
        }

        #[zbus(property)]
        fn text_direction(&self) -> String {
            "ltr".to_string()
        }

        #[zbus(property)]
        fn status(&self) -> String {
            "normal".to_string()
        }

        async fn about_to_show(&self, id: i32) -> bool {
            self.calls.lock().unwrap().about_to_show.push(id);
            if id == 3 && self.hang_about_submenu {
                tokio::time::sleep(Duration::from_secs(3)).await;
            }
            if id == 3 || (id == 31 && self.two_level) {
                self.state.lock().unwrap().loaded_submenus.insert(id);
            }
            true
        }

        async fn get_layout(
            &self,
            parent_id: i32,
            _recursion_depth: i32,
            _property_names: Vec<String>,
        ) -> (u32, LayoutEntry) {
            self.calls
                .lock()
                .unwrap()
                .get_layout_parents
                .push(parent_id);
            if self.layout_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(self.layout_delay_ms)).await;
            }
            if parent_id == 3 && self.hang_submenu_layout {
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            let (
                revision,
                dark_disabled,
                delay_parent3,
                loaded3,
                loaded31,
                remove_level1,
                hide_level1,
                hide_level2,
            ) = {
                let state = self.state.lock().unwrap();
                (
                    state.revision,
                    state.dark_disabled,
                    state.delay_parent3_ms,
                    state.loaded_submenus.contains(&3),
                    state.loaded_submenus.contains(&31),
                    state.remove_level1,
                    state.hide_level1,
                    state.hide_level2,
                )
            };
            if parent_id == 3 && delay_parent3 > 0 {
                tokio::time::sleep(Duration::from_millis(delay_parent3)).await;
            }
            if parent_id == 0 {
                let mut children = vec![
                    menu_child(1, "_Disabled", false, &[]),
                    make_entry(2, &[("type", ov_str("separator"))], Vec::new()),
                ];
                if !remove_level1 {
                    children.push(menu_child(
                        3,
                        "More",
                        true,
                        &[
                            ("children-display", ov_str("submenu")),
                            ("visible", ov_bool(!hide_level1)),
                        ],
                    ));
                }
                children.push(menu_child(
                    4,
                    "_Dark Mode",
                    !dark_disabled,
                    &[
                        ("toggle-type", ov_str("checkmark")),
                        ("toggle-state", ov_i32(1)),
                    ],
                ));
                (revision, (0, HashMap::new(), children))
            } else if parent_id == 3 {
                let children = if loaded3 {
                    if self.two_level {
                        if hide_level1 {
                            vec![make_entry(
                                31,
                                &[
                                    ("label", ov_str("More Level")),
                                    ("enabled", ov_bool(true)),
                                    ("children-display", ov_str("submenu")),
                                    ("visible", ov_bool(!hide_level2)),
                                ],
                                vec![menu_child(311, "Deep action", true, &[])],
                            )]
                        } else {
                            vec![menu_child(
                                31,
                                "More Level",
                                true,
                                &[
                                    ("children-display", ov_str("submenu")),
                                    ("visible", ov_bool(!hide_level2)),
                                ],
                            )]
                        }
                    } else {
                        vec![menu_child(31, "Lazy action", true, &[])]
                    }
                } else {
                    Vec::new()
                };
                let mut props = HashMap::new();
                props.insert("label".to_string(), ov_str("More"));
                props.insert("children-display".to_string(), ov_str("submenu"));
                props.insert("visible".to_string(), ov_bool(!hide_level1));
                (revision, (3, props, children))
            } else if parent_id == 31 && self.two_level {
                let children = if loaded31 {
                    vec![menu_child(311, "Deep action", true, &[])]
                } else {
                    Vec::new()
                };
                let mut props = HashMap::new();
                props.insert("label".to_string(), ov_str("More Level"));
                props.insert("children-display".to_string(), ov_str("submenu"));
                props.insert("visible".to_string(), ov_bool(!hide_level2));
                (revision, (31, props, children))
            } else {
                (revision, (parent_id, HashMap::new(), Vec::new()))
            }
        }

        async fn event(&self, id: i32, event_id: String, _data: OwnedValue, _timestamp: u32) {
            self.calls.lock().unwrap().events.push((id, event_id));
        }
    }

    #[derive(Default)]
    struct FakeNmMenuState {
        loaded_more: bool,
        revision: u32,
        fail_root_layout: bool,
    }

    #[derive(Clone)]
    struct FakeNmMenu {
        state: Arc<Mutex<FakeNmMenuState>>,
        calls: Arc<Mutex<FakeCalls>>,
    }

    fn nm_applet_root_entries() -> Vec<OwnedValue> {
        let toggle = |kind: &str, state: i32| {
            [
                ("toggle-type", ov_str(kind)),
                ("toggle-state", ov_i32(state)),
            ]
        };
        vec![
            menu_child(1, "Wired", false, &[]),
            menu_child(2, "Wired connection 1", true, &[]),
            make_entry(3, &[("type", ov_str("separator"))], Vec::new()),
            menu_child(4, "_Wi-Fi", false, &[]),
            menu_child(5, "Wi-Fi: Home", true, &toggle("checkmark", 1)),
            menu_child(6, "Home", true, &toggle("radio", 1)),
            menu_child(7, "Cafe", true, &toggle("radio", 0)),
            menu_child(8, "Hidden network", true, &[("visible", ov_bool(false))]),
            menu_child(
                9,
                "More networks",
                true,
                &[("children-display", ov_str("submenu"))],
            ),
            make_entry(10, &[("type", ov_str("separator"))], Vec::new()),
            menu_child(11, "Mobile Broadband", false, &[]),
            menu_child(12, "LTE", true, &toggle("radio", 1)),
            make_entry(13, &[("type", ov_str("separator"))], Vec::new()),
            menu_child(14, "Enable Networking", true, &toggle("checkmark", 1)),
            menu_child(15, "Enable Wi-Fi", true, &toggle("checkmark", 0)),
            make_entry(16, &[("type", ov_str("separator"))], Vec::new()),
            menu_child(17, "VPN", false, &[]),
            menu_child(18, "Connection Information", false, &[]),
            menu_child(19, "Edit Connections...", true, &[]),
            menu_child(20, "Quit", true, &[]),
        ]
    }

    #[zbus::interface(name = "com.canonical.dbusmenu")]
    impl FakeNmMenu {
        #[zbus(property)]
        fn version(&self) -> u32 {
            3
        }

        #[zbus(property)]
        fn text_direction(&self) -> String {
            "ltr".to_string()
        }

        #[zbus(property)]
        fn status(&self) -> String {
            "normal".to_string()
        }

        async fn about_to_show(&self, id: i32) -> bool {
            self.calls.lock().unwrap().about_to_show.push(id);
            if id == 9 {
                self.state.lock().unwrap().loaded_more = true;
            }
            true
        }

        async fn get_layout(
            &self,
            parent_id: i32,
            _recursion_depth: i32,
            _property_names: Vec<String>,
        ) -> zbus::fdo::Result<(u32, LayoutEntry)> {
            self.calls
                .lock()
                .unwrap()
                .get_layout_parents
                .push(parent_id);
            let (revision, loaded_more, fail_root_layout) = {
                let state = self.state.lock().unwrap();
                (state.revision, state.loaded_more, state.fail_root_layout)
            };
            if parent_id == 0 && fail_root_layout {
                return Err(zbus::fdo::Error::Failed("root layout failed".into()));
            }
            if parent_id == 0 {
                Ok((revision, (0, HashMap::new(), nm_applet_root_entries())))
            } else if parent_id == 9 {
                let children = if loaded_more {
                    vec![
                        menu_child(
                            901,
                            "Office",
                            true,
                            &[
                                ("toggle-type", ov_str("radio")),
                                ("toggle-state", ov_i32(1)),
                            ],
                        ),
                        menu_child(
                            902,
                            "Guest",
                            true,
                            &[
                                ("toggle-type", ov_str("radio")),
                                ("toggle-state", ov_i32(0)),
                            ],
                        ),
                        menu_child(
                            903,
                            "More networks",
                            true,
                            &[("children-display", ov_str("submenu"))],
                        ),
                    ]
                } else {
                    Vec::new()
                };
                let mut props = HashMap::new();
                props.insert("label".to_string(), ov_str("More networks"));
                props.insert("children-display".to_string(), ov_str("submenu"));
                Ok((revision, (9, props, children)))
            } else if parent_id == 903 {
                let mut props = HashMap::new();
                props.insert("label".to_string(), ov_str("More networks"));
                props.insert("children-display".to_string(), ov_str("submenu"));
                Ok((
                    revision,
                    (903, props, vec![menu_child(9031, "Last resort", true, &[])]),
                ))
            } else {
                Ok((revision, (parent_id, HashMap::new(), Vec::new())))
            }
        }

        async fn event(&self, id: i32, event_id: String, _data: OwnedValue, _timestamp: u32) {
            self.calls.lock().unwrap().events.push((id, event_id));
        }
    }

    /// Runs two hermetic scenarios against a private D-Bus session bus started
    /// by `dbus-run-session`, without mutating the parent process environment.
    #[test]
    fn private_bus_scenarios() {
        if std::env::var_os("ONINIRI_TRAY_INNER_BUS").is_some() {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();
            rt.block_on(inner_scenarios());
            return;
        }
        let exe = std::env::current_exe().unwrap();
        let output = std::process::Command::new("dbus-run-session")
            .arg("--")
            .arg(&exe)
            .arg("--exact")
            .arg("tray::tests::private_bus_scenarios")
            .arg("--nocapture")
            .env("ONINIRI_TRAY_INNER_BUS", "1")
            .output()
            .expect("spawn dbus-run-session");
        assert!(
            output.status.success(),
            "private bus scenario failed\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
    }

    struct Harness {
        settings_tx: watch::Sender<Settings>,
        updates_rx: watch::Receiver<Arc<View>>,
        cmd_tx: mpsc::Sender<Command>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl Harness {
        fn start() -> Self {
            let settings = Settings {
                panel_epoch: 0,
                config: Arc::new(Config::default()),
                panel: None,
            };
            let (settings_tx, settings_rx) = watch::channel(settings);
            let (updates_tx, updates_rx) = watch::channel(Arc::new(View::default()));
            let (cmd_tx, cmd_rx) = mpsc::channel(128);
            let ctx = Context {
                settings: settings_rx,
                updates: updates_tx,
                commands: cmd_rx,
            };
            let handle = tokio::spawn(run(ctx));
            Self {
                settings_tx,
                updates_rx,
                cmd_tx,
                handle,
            }
        }

        async fn wait_view<F: FnMut(&View) -> bool>(&mut self, mut pred: F) -> View {
            timeout(Duration::from_secs(5), async {
                loop {
                    {
                        let current = self.updates_rx.borrow_and_update().clone();
                        if pred(&current) {
                            return (*current).clone();
                        }
                    }
                    if self.updates_rx.changed().await.is_err() {
                        panic!("updates channel closed");
                    }
                }
            })
            .await
            .expect("timed out waiting for tray view")
        }

        async fn send(&self, cmd: Command) {
            self.cmd_tx.send(cmd).await.unwrap();
        }

        async fn abort_run(self) {
            let Harness {
                settings_tx,
                updates_rx,
                cmd_tx,
                mut handle,
            } = self;
            handle.abort();
            let result = timeout(Duration::from_secs(2), &mut handle)
                .await
                .expect("aborted tray run did not stop");
            assert!(result.is_err(), "tray run task should have been aborted");
            drop(settings_tx);
            drop(updates_rx);
            drop(cmd_tx);
        }

        async fn shutdown(self) {
            let Harness {
                cmd_tx, mut handle, ..
            } = self;
            drop(cmd_tx);
            timeout(Duration::from_secs(3), &mut handle)
                .await
                .expect("tray run did not exit after command channel closed")
                .expect("tray run task panicked");
            if let Ok(check) = Connection::session().await {
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline {
                    if dbus_get_name_owner(&check, WATCHER_NAME).await.is_none() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
    }

    fn tray_items(view: &View) -> Vec<Item> {
        view.items.get("tray").cloned().unwrap_or_default()
    }

    fn find_button<'a>(rows: &'a [Row], text: &str) -> &'a Item {
        for row in rows {
            if let Row::Buttons(items) = row {
                for item in items {
                    if item.text == text {
                        return item;
                    }
                }
            }
        }
        panic!("button {text:?} not found");
    }

    fn find_button_contains<'a>(rows: &'a [Row], needle: &str) -> &'a Item {
        for row in rows {
            if let Row::Buttons(items) = row {
                for item in items {
                    if item.text.contains(needle) {
                        return item;
                    }
                }
            }
        }
        panic!("button containing {needle:?} not found");
    }

    fn send_command_from(item: &Item) -> Command {
        match &item.left {
            Action::Send(cmd) => cmd.clone(),
            _ => panic!("expected Action::Send"),
        }
    }

    async fn register_item(client: &Connection, name: &str) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
        let body = (name,);
        let mut last_error = None;
        loop {
            let now = tokio::time::Instant::now();
            if now >= deadline {
                panic!("watcher never accepted registration: {last_error:?}");
            }
            let attempt_deadline = deadline.min(now + Duration::from_secs(1));
            let call = client.call_method(
                Some(WATCHER_NAME),
                WATCHER_PATH,
                Some(WATCHER_NAME),
                "RegisterStatusNotifierItem",
                &body,
            );
            let result = match tokio::time::timeout_at(attempt_deadline, call).await {
                Ok(result) => result,
                Err(_) => {
                    last_error = Some("registration call timed out".to_string());
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    continue;
                }
            };
            if result.is_ok() {
                return;
            }
            last_error = Some(format!("{result:?}"));
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    }

    async fn wait_until<F: FnMut() -> bool>(mut pred: F, what: &str) {
        timeout(Duration::from_secs(4), async {
            loop {
                if pred() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    async fn build_fake_connection(name: &str, sni: FakeSni, menu: Option<FakeMenu>) -> Connection {
        let mut builder = zbus::connection::Builder::session()
            .unwrap()
            .serve_at("/StatusNotifierItem", sni)
            .unwrap()
            .name(name)
            .unwrap();
        if let Some(menu) = menu {
            builder = builder.serve_at("/MenuBar", menu).unwrap();
        }
        builder.build().await.unwrap()
    }

    fn fake_sni_state(id: &str, title: &str, menu: Option<&str>) -> Arc<Mutex<FakeSniState>> {
        Arc::new(Mutex::new(FakeSniState {
            id: id.to_string(),
            title: title.to_string(),
            icon_name: "bluetooth".to_string(),
            item_is_menu: false,
            menu: menu.map(str::to_string),
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }))
    }

    async fn inner_scenarios() {
        // Scenario 1: late registration, icons, tooltip, menu/about-to-show,
        // nested lazy submenu, activation calls, re-registration, config
        // update, owner exit and clean shutdown.
        let mut harness = Harness::start();
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let sni_state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.TestTray.Id".to_string(),
            title: "Test App".to_string(),
            icon_name: "test-icon".to_string(),
            item_is_menu: false,
            menu: Some("/MenuBar".to_string()),
            pixmap: vec![(2, 1, vec![10, 20, 30, 40, 50, 60, 70, 80])],
            tooltip: ("Tip title".to_string(), "Tip body".to_string()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake_a = build_fake_connection(
            "org.example.TestTray",
            FakeSni {
                state: sni_state.clone(),
                calls: calls.clone(),
                hang_activate: false,
            },
            Some(FakeMenu {
                state: Arc::new(Mutex::new(FakeMenuState::default())),
                calls: calls.clone(),
                hang_about_submenu: false,
                hang_submenu_layout: false,
                layout_delay_ms: 0,
                two_level: false,
            }),
        )
        .await;

        let client = Connection::session().await.unwrap();
        register_item(&client, "org.example.TestTray").await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Test App"))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Test App")
            .unwrap();
        assert!(item.id.starts_with("tray-"));
        let unique_id = item.id.clone();
        assert_eq!(item.tooltip, "Tip title\nTip body");
        match item.icon.as_ref().expect("icon provided") {
            Icon::Rgba {
                width,
                height,
                pixels,
            } => {
                assert_eq!((*width, *height), (2, 1));
                assert_eq!(&**pixels, &[20, 30, 40, 10, 60, 70, 80, 50]);
            }
            _ => panic!("expected RGBA pixmap"),
        }
        let activate_cmd = match &item.left {
            Action::Send(cmd) => cmd.clone(),
            _ => panic!("expected left Send"),
        };
        assert_eq!(activate_cmd.verb, "activate");
        assert_eq!(activate_cmd.target, unique_id);

        let (panel_id, open_cmd) = match &item.right {
            Action::Open(pid, cmd) => (pid.clone(), cmd.clone()),
            _ => panic!("expected right Open"),
        };
        assert!(panel_id.starts_with("tray-"));
        assert!(view.panels.contains_key(&panel_id));
        assert!(view.panels.keys().all(|k| k.starts_with("tray-")));

        harness.send(activate_cmd).await;
        wait_until(
            || !calls.lock().unwrap().activate.is_empty(),
            "Activate call",
        )
        .await;

        // Open the root menu via the published Open action.
        harness.send(open_cmd).await;
        let view = harness
            .wait_view(|v| {
                v.panels
                    .get(&panel_id)
                    .is_some_and(|p| p.rows.iter().any(|r| matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "More \u{203a}"))))
            })
            .await;
        let rows = &view.panels[&panel_id].rows;
        let disabled = find_button(rows, "Disabled");
        assert!(matches!(disabled.left, Action::None));
        assert!(
            rows.iter().any(|r| matches!(r, Row::Separator)),
            "expected separator row"
        );
        let dark = find_button_contains(rows, "Dark Mode");
        assert!(dark.text.starts_with('\u{2713}'));
        let more = find_button(rows, "More \u{203a}");
        let (child_panel, child_cmd) = match &more.left {
            Action::Open(pid, cmd) => (pid.clone(), cmd.clone()),
            _ => panic!("expected submenu Open"),
        };
        assert!(child_panel.starts_with("tray-"));
        assert_ne!(child_panel, panel_id);
        assert!(view.panels.contains_key(&child_panel));
        assert!(calls.lock().unwrap().about_to_show.contains(&0));

        // Open the lazy submenu: AboutToShow(3) then GetLayout(3) yields rows.
        harness.send(child_cmd).await;
        let view = harness
            .wait_view(|v| {
                v.panels.get(&child_panel).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "Lazy action"))
                    })
                })
            })
            .await;
        assert!(calls.lock().unwrap().about_to_show.contains(&3));
        assert!(calls.lock().unwrap().get_layout_parents.contains(&3));
        let lazy = find_button(&view.panels[&child_panel].rows, "Lazy action");
        let leaf_cmd = send_command_from(lazy);
        assert_eq!(leaf_cmd.verb, "menu-click");
        assert_eq!(leaf_cmd.value, 31);
        harness.send(leaf_cmd).await;
        wait_until(
            || {
                calls
                    .lock()
                    .unwrap()
                    .events
                    .contains(&(31, "clicked".to_string()))
            },
            "DBusMenu Event",
        )
        .await;

        // Panel close observation and config change must not disconnect items.
        harness
            .settings_tx
            .send(Settings {
                panel_epoch: 0,
                config: Arc::new(Config::default()),
                panel: Some(child_panel.clone()),
            })
            .unwrap();
        harness
            .settings_tx
            .send(Settings {
                panel_epoch: 0,
                config: Arc::new(Config::default()),
                panel: None,
            })
            .unwrap();

        // Second item: no menu, ItemIsMenu left opens context menu method.
        let calls_b = calls.clone();
        let state_b = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.NoMenu.Id".to_string(),
            title: "Menu Only".to_string(),
            icon_name: "only-icon".to_string(),
            item_is_menu: true,
            menu: None,
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake_b = build_fake_connection(
            "org.example.NoMenu",
            FakeSni {
                state: state_b.clone(),
                calls: calls_b.clone(),
                hang_activate: false,
            },
            None,
        )
        .await;
        register_item(&client, "org.example.NoMenu").await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Menu Only"))
            .await;
        let item_b = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Menu Only")
            .unwrap();
        assert!(item_b.id.starts_with("tray-"));
        assert_eq!(item_b.tooltip, "Menu Only");
        assert!(matches!(item_b.icon.as_ref(), Some(Icon::Name(n)) if n == "only-icon"));
        match &item_b.left {
            Action::Send(cmd) => assert_eq!(cmd.verb, "context"),
            _ => panic!("ItemIsMenu left should call context"),
        }
        match &item_b.right {
            Action::Send(cmd) => assert_eq!(cmd.verb, "context"),
            _ => panic!("no-menu right should call context"),
        }
        let middle = match &item_b.middle {
            Action::Send(cmd) => cmd.clone(),
            _ => panic!("middle should be Send"),
        };
        assert_eq!(middle.verb, "secondary");
        let up = match &item_b.up {
            Action::Send(cmd) => cmd.clone(),
            _ => panic!("up should be Send"),
        };
        let down = match &item_b.down {
            Action::Send(cmd) => cmd.clone(),
            _ => panic!("down should be Send"),
        };
        assert_eq!(up.value, 1);
        assert_eq!(down.value, -1);
        let left_ctx = match &item_b.left {
            Action::Send(cmd) => cmd.clone(),
            _ => unreachable!(),
        };
        harness.send(left_ctx).await;
        harness.send(middle).await;
        wait_until(
            || {
                let c = calls_b.lock().unwrap();
                !c.context.is_empty() && !c.secondary.is_empty()
            },
            "context/secondary calls",
        )
        .await;
        harness.send(up).await;
        wait_until(
            || {
                calls_b
                    .lock()
                    .unwrap()
                    .scroll
                    .iter()
                    .any(|(d, o)| *d == 1 && o == "vertical")
            },
            "scroll up call",
        )
        .await;
        harness.send(down).await;
        wait_until(
            || {
                calls_b
                    .lock()
                    .unwrap()
                    .scroll
                    .iter()
                    .any(|(d, o)| *d == -1 && o == "vertical")
            },
            "scroll down call",
        )
        .await;

        // Re-registration updates properties and actions.
        {
            let mut state = state_b.lock().unwrap();
            state.title = "Menu Only Renamed".to_string();
            state.item_is_menu = false;
        }
        register_item(&client, "org.example.NoMenu").await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Menu Only Renamed"))
            .await;
        assert_eq!(
            tray_items(&view)
                .iter()
                .filter(|i| i.id.starts_with("tray-"))
                .count(),
            2
        );
        let item_b2 = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Menu Only Renamed")
            .unwrap();
        let activate_b = match &item_b2.left {
            Action::Send(cmd) => cmd.clone(),
            _ => panic!("expected activate after re-registration"),
        };
        assert_eq!(activate_b.verb, "activate");
        harness.send(activate_b).await;
        wait_until(
            || !calls_b.lock().unwrap().activate.is_empty(),
            "second item Activate",
        )
        .await;

        // Config icon override updates the rendered item without restarting it.
        let mut cfg = Config::default();
        cfg.icons.insert(
            "org.example.NoMenu.Id".to_string(),
            "override-icon".to_string(),
        );
        harness
            .settings_tx
            .send(Settings {
                panel_epoch: 0,
                config: Arc::new(cfg),
                panel: None,
            })
            .unwrap();
        let view = harness
            .wait_view(|v| {
                tray_items(v)
                    .iter()
                    .find(|i| i.text == "Menu Only Renamed")
                    .and_then(|i| i.icon.as_ref())
                    == Some(&Icon::Name("override-icon".to_string()))
            })
            .await;
        assert!(
            tray_items(&view)
                .iter()
                .find(|i| i.text == "Menu Only Renamed")
                .is_some_and(
                    |i| matches!(i.icon.as_ref(), Some(Icon::Name(n)) if n == "override-icon")
                )
        );

        // Owner exit removes the item and its panels.
        fake_b.close().await.unwrap();
        let view = harness
            .wait_view(|v| {
                !tray_items(v).iter().any(|i| i.text == "Menu Only Renamed")
                    && tray_items(v).iter().any(|i| i.text == "Test App")
            })
            .await;
        assert_eq!(tray_items(&view).len(), 1);

        fake_a.close().await.unwrap();
        let view = harness
            .wait_view(|v| tray_items(v).is_empty() && v.panels.is_empty())
            .await;
        assert!(view.panels.is_empty());

        harness.shutdown().await;

        // Scenario 2: conflicting watcher is never displaced; when it exits we
        // claim the name and clear the conflict error.
        let deadline = Instant::now() + Duration::from_secs(3);
        let comp = loop {
            let conn = Connection::session().await.unwrap();
            match conn
                .request_name_with_flags(WATCHER_NAME, RequestNameFlags::DoNotQueue.into())
                .await
            {
                Ok(RequestNameReply::PrimaryOwner) | Ok(RequestNameReply::AlreadyOwner) => {
                    break conn;
                }
                _ => {
                    if Instant::now() >= deadline {
                        panic!("could not acquire watcher name for conflict test");
                    }
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
            }
        };
        let comp_unique = comp.unique_name().unwrap().to_string();
        let mut harness2 = Harness::start();
        let view = harness2
            .wait_view(|v| v.error.as_deref() == Some(CONFLICT_ERROR))
            .await;
        assert_eq!(view.error.as_deref(), Some(CONFLICT_ERROR));

        let check = Connection::session().await.unwrap();
        let msg = check
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetNameOwner",
                &(WATCHER_NAME,),
            )
            .await
            .unwrap();
        let owner: String = msg.body().deserialize().unwrap();
        assert_eq!(owner, comp_unique);

        comp.close().await.unwrap();
        let view = harness2.wait_view(|v| v.error.is_none()).await;
        assert!(view.error.is_none());
        let msg = check
            .call_method(
                Some("org.freedesktop.DBus"),
                "/org/freedesktop/DBus",
                Some("org.freedesktop.DBus"),
                "GetNameOwner",
                &(WATCHER_NAME,),
            )
            .await
            .unwrap();
        let owner: String = msg.body().deserialize().unwrap();
        assert_ne!(owner, comp_unique);
        harness2.shutdown().await;

        // Scenario 3: an app that was already running before the watcher and
        // failed to re-register is discovered proactively on the private bus.
        let calls3 = Arc::new(Mutex::new(FakeCalls::default()));
        let state3 = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.Discovered.Id".to_string(),
            title: "Discovered App".to_string(),
            icon_name: "discovered-icon".to_string(),
            item_is_menu: false,
            menu: None,
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake3 = build_fake_connection(
            "org.example.Discovered",
            FakeSni {
                state: state3.clone(),
                calls: calls3.clone(),
                hang_activate: false,
            },
            None,
        )
        .await;
        let mut harness3 = Harness::start();
        let view = harness3
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Discovered App"))
            .await;
        let discovered = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Discovered App")
            .unwrap();
        assert!(discovered.id.starts_with("tray-"));
        assert!(matches!(
            discovered.icon.as_ref(),
            Some(Icon::Name(n)) if n == "discovered-icon"
        ));
        harness3.shutdown().await;
        fake3.close().await.unwrap();

        two_names_scenario().await;
        abort_healthy_scenario().await;
        transient_timeout_scenario().await;
        admission_state_scenario().await;
        stalled_admission_scenario().await;
        stale_reply_scenario().await;
        root_refresh_scenario().await;
        two_level_refresh_scenario().await;
        two_level_parent_timeout_scenario().await;
        two_level_parent_removed_scenario().await;
        two_level_parent_update_scenario().await;
        two_level_visibility_scenario().await;
        submenu_timeout_scenario().await;
        alias_release_scenario().await;
        explicit_path_ghost_scenario().await;
        explicit_path_ghost_failed_fetch_scenario().await;
        promotion_scenario().await;
        menu_event_path_change_scenario().await;
        menu_event_rendered_stamp_scenario().await;
        menu_event_disabled_scenario().await;
        menu_refetch_loop_scenario().await;
        sustained_input_scenario().await;
        blueman_visibility_scenario().await;
        nm_applet_menu_scenario().await;
        nm_applet_id_churn_scenario().await;
        network_applet_identity_scenario().await;
        nm_applet_failed_root_recovery_scenario().await;
    }

    async fn dbus_get_name_owner(conn: &Connection, name: &str) -> Option<String> {
        let args = (name,);
        let call = conn.call_method(
            Some("org.freedesktop.DBus"),
            "/org/freedesktop/DBus",
            Some("org.freedesktop.DBus"),
            "GetNameOwner",
            &args,
        );
        let msg = call.await.ok()?;
        let owner: String = msg.body().deserialize().ok()?;
        Some(owner)
    }

    async fn watcher_registered_items(conn: &Connection) -> Vec<String> {
        let args = (
            "org.kde.StatusNotifierWatcher",
            "RegisteredStatusNotifierItems",
        );
        let msg = conn
            .call_method(
                Some(WATCHER_NAME),
                WATCHER_PATH,
                Some("org.freedesktop.DBus.Properties"),
                "Get",
                &args,
            )
            .await
            .unwrap();
        let value: zbus::zvariant::OwnedValue = msg.body().deserialize().unwrap();
        let array = zbus::zvariant::Array::try_from(value).unwrap();
        let mut out = Vec::new();
        for v in array.inner() {
            if let zbus::zvariant::Value::Str(s) = v {
                out.push(s.as_str().to_string());
            }
        }
        out
    }

    fn assert_empty_view(updates: &watch::Receiver<Arc<View>>) {
        let view = updates.borrow();
        assert!(view.items.is_empty(), "stale reply published items");
        assert!(view.panels.is_empty(), "stale reply published panels");
    }

    async fn two_names_scenario() {
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let state_a = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.TwoA.Id".to_string(),
            title: "Two A".to_string(),
            icon_name: "two-a-icon".to_string(),
            item_is_menu: false,
            menu: None,
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let state_path = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.Path.Id".to_string(),
            title: "Path Item".to_string(),
            icon_name: "path-icon".to_string(),
            item_is_menu: false,
            menu: None,
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = zbus::connection::Builder::session()
            .unwrap()
            .serve_at(
                "/StatusNotifierItem",
                FakeSni {
                    state: state_a.clone(),
                    calls: calls.clone(),
                    hang_activate: false,
                },
            )
            .unwrap()
            .serve_at(
                "/OtherItem",
                FakeSni {
                    state: state_path.clone(),
                    calls: calls.clone(),
                    hang_activate: false,
                },
            )
            .unwrap()
            .name("org.example.TwoA")
            .unwrap()
            .name("org.example.TwoB")
            .unwrap()
            .build()
            .await
            .unwrap();
        let mut harness = Harness::start();
        register_item(&fake, "org.example.TwoA").await;
        register_item(&fake, "/OtherItem").await;
        let view = harness
            .wait_view(|v| {
                let items = tray_items(v);
                items.iter().any(|i| i.text == "Two A")
                    && items.iter().any(|i| i.text == "Path Item")
            })
            .await;
        assert_eq!(tray_items(&view).len(), 2);
        // Let startup discovery probe the same unique connection/path after the
        // explicit service-name registration.
        tokio::time::sleep(Duration::from_millis(400)).await;
        {
            let view = harness.updates_rx.borrow().clone();
            assert_eq!(tray_items(&view).len(), 2);
        }

        // Releasing one well-known name must not tombstone the connection or
        // remove path-registered items hosted by it.
        fake.release_name("org.example.TwoA").await.unwrap();
        let view = harness
            .wait_view(|v| {
                let items = tray_items(v);
                !items.iter().any(|i| i.text == "Two A")
                    && items.iter().any(|i| i.text == "Path Item")
            })
            .await;
        assert_eq!(tray_items(&view).len(), 1);

        let check = Connection::session().await.unwrap();
        assert!(
            dbus_get_name_owner(&check, "org.example.TwoB")
                .await
                .is_some()
        );

        // The same connection can re-register the item under its other name.
        register_item(&fake, "org.example.TwoB").await;
        let view = harness
            .wait_view(|v| {
                let items = tray_items(v);
                items.iter().any(|i| i.text == "Two A")
                    && items.iter().any(|i| i.text == "Path Item")
            })
            .await;
        assert_eq!(tray_items(&view).len(), 2);
        harness.shutdown().await;
    }

    async fn abort_healthy_scenario() {
        let mut harness = Harness::start();
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.AbortTray.Id".to_string(),
            title: "Abort Tray".to_string(),
            icon_name: "abort-icon".to_string(),
            item_is_menu: false,
            menu: Some("/MenuBar".to_string()),
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = build_fake_connection(
            "org.example.AbortTray",
            FakeSni {
                state: state.clone(),
                calls: calls.clone(),
                hang_activate: false,
            },
            Some(FakeMenu {
                state: Arc::new(Mutex::new(FakeMenuState::default())),
                calls: calls.clone(),
                hang_about_submenu: true,
                hang_submenu_layout: false,
                layout_delay_ms: 0,
                two_level: false,
            }),
        )
        .await;
        let client = Connection::session().await.unwrap();
        register_item(&client, "org.example.AbortTray").await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Abort Tray"))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Abort Tray")
            .unwrap();
        let panel_id = match &item.right {
            Action::Open(pid, _) => pid.clone(),
            _ => panic!("expected menu Open"),
        };
        let view = harness
            .wait_view(|v| {
                v.panels.get(&panel_id).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "More \u{203a}"))
                    })
                })
            })
            .await;
        let more = find_button(&view.panels[&panel_id].rows, "More \u{203a}");
        let child_cmd = match &more.left {
            Action::Open(_, cmd) => cmd.clone(),
            _ => panic!("expected submenu Open"),
        };
        harness.send(child_cmd).await;
        wait_until(
            || calls.lock().unwrap().about_to_show.contains(&3),
            "hanging submenu AboutToShow",
        )
        .await;

        let check = Connection::session().await.unwrap();
        let old_owner = dbus_get_name_owner(&check, WATCHER_NAME)
            .await
            .expect("watcher should be owned before abort");
        harness.abort_run().await;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let old_gone = dbus_get_name_owner(&check, &old_owner).await.is_none();
            let watcher_gone = dbus_get_name_owner(&check, WATCHER_NAME).await.is_none();
            if old_gone && watcher_gone {
                break;
            }
            if Instant::now() >= deadline {
                panic!(
                    "aborted tray connection was not released: old_gone={old_gone} watcher_gone={watcher_gone}"
                );
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let reclaimer = loop {
            let conn = Connection::session().await.unwrap();
            match conn
                .request_name_with_flags(WATCHER_NAME, RequestNameFlags::DoNotQueue.into())
                .await
            {
                Ok(RequestNameReply::PrimaryOwner) | Ok(RequestNameReply::AlreadyOwner) => {
                    break conn;
                }
                _ => {
                    if Instant::now() >= deadline {
                        panic!("another D-Bus peer could not re-claim watcher name");
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        };
        reclaimer.close().await.unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while dbus_get_name_owner(&check, WATCHER_NAME).await.is_some() {
            if Instant::now() >= deadline {
                panic!("watcher name stayed owned after reclaimer closed");
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        // Another OS process can also claim the released watcher name.
        if let Ok(output) = std::process::Command::new("gdbus")
            .args([
                "call",
                "--session",
                "--dest",
                "org.freedesktop.DBus",
                "--object-path",
                "/org/freedesktop/DBus",
                "--method",
                "org.freedesktop.DBus.RequestName",
                WATCHER_NAME,
                "4",
            ])
            .output()
        {
            assert!(
                output.status.success(),
                "gdbus RequestName failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                stdout.contains('1'),
                "another process did not obtain PrimaryOwner: {stdout}"
            );
            let deadline = Instant::now() + Duration::from_secs(2);
            while dbus_get_name_owner(&check, WATCHER_NAME).await.is_some() {
                if Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }

        // A fresh tray service instance can re-claim and serve items again.
        let mut fresh = Harness::start();
        let calls2 = Arc::new(Mutex::new(FakeCalls::default()));
        let state2 = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.Fresh.Id".to_string(),
            title: "Fresh Tray".to_string(),
            icon_name: "fresh-icon".to_string(),
            item_is_menu: false,
            menu: None,
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake2 = build_fake_connection(
            "org.example.Fresh",
            FakeSni {
                state: state2,
                calls: calls2,
                hang_activate: false,
            },
            None,
        )
        .await;
        register_item(&client, "org.example.Fresh").await;
        let view = fresh
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Fresh Tray"))
            .await;
        assert!(view.error.is_none());
        fresh.shutdown().await;
        fake2.close().await.unwrap();
        fake.close().await.unwrap();
    }

    async fn transient_timeout_scenario() {
        let mut harness = Harness::start();
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.SlowTray.Id".to_string(),
            title: "Slow Tray".to_string(),
            icon_name: "slow-icon".to_string(),
            item_is_menu: false,
            menu: None,
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = build_fake_connection(
            "org.example.SlowTray",
            FakeSni {
                state,
                calls: calls.clone(),
                hang_activate: true,
            },
            None,
        )
        .await;
        let client = Connection::session().await.unwrap();
        register_item(&client, "org.example.SlowTray").await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Slow Tray"))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Slow Tray")
            .unwrap();
        let cmd = match &item.left {
            Action::Send(cmd) => cmd.clone(),
            _ => panic!("expected activate"),
        };
        harness.send(cmd).await;
        wait_until(
            || calls.lock().unwrap().activate.len() == 1,
            "single activation call",
        )
        .await;
        // Wait beyond ACTION_TIMEOUT and make sure the timed-out call is not
        // retried (which could activate an app twice).
        tokio::time::sleep(Duration::from_millis(1100)).await;
        assert_eq!(
            calls.lock().unwrap().activate.len(),
            1,
            "activation was retried after a timeout"
        );
        harness.shutdown().await;
        fake.close().await.unwrap();
    }

    async fn admission_state_scenario() {
        let conn = Connection::session().await.unwrap();
        let shared = Arc::new(Mutex::new(WatcherShared::default()));
        let (event_tx, _event_rx) = mpsc::channel(MAX_EVENTS);
        let (_stop_tx, stop_rx) = watch::channel(false);
        let (updates_tx, _updates_rx) = watch::channel(Arc::new(View::default()));
        let mut coord = Coordinator::new(
            conn,
            shared,
            event_tx,
            stop_rx,
            updates_tx,
            Settings {
                panel_epoch: 0,
                config: Arc::new(Config::default()),
                panel: None,
            },
        );

        for _ in 0..50 {
            coord
                .start_registration(":1.250".into(), "/StatusNotifierItem".into(), false)
                .await;
        }
        assert_eq!(
            coord.pending_registrations.len(),
            1,
            "duplicate pending registrations were not deduplicated"
        );

        for i in 0..200 {
            coord
                .start_registration(":1.251".into(), format!("/p{i}"), false)
                .await;
        }
        assert_eq!(
            coord.pending_registrations.len(),
            MAX_ITEMS,
            "pending registrations were not bounded before spawning"
        );
        let tracked = {
            let state = coord.tasks.state.lock().unwrap();
            state.handles.len()
        };
        assert!(
            tracked <= MAX_ITEMS,
            "spawned more pending tasks than the admission budget: {tracked}"
        );

        let mut rec = ItemRecord::new(
            1,
            "key".into(),
            ":1.99".into(),
            ":1.99".into(),
            None,
            "/StatusNotifierItem".into(),
            ":1.99/StatusNotifierItem".into(),
        );
        rec.props_fetching = true;
        coord.items.insert(1, rec);
        coord.on_item_signal(1, false);
        assert!(
            coord.items.get(&1).unwrap().props_dirty,
            "mid-fetch signal did not schedule a trailing props read"
        );
    }

    async fn stalled_admission_scenario() {
        let mut harness = Harness::start();
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.Healthy.Id".to_string(),
            title: "Healthy Tray".to_string(),
            icon_name: "healthy-icon".to_string(),
            item_is_menu: false,
            menu: None,
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let _healthy = build_fake_connection(
            "org.example.Healthy",
            FakeSni {
                state,
                calls: calls.clone(),
                hang_activate: false,
            },
            None,
        )
        .await;
        let client = Connection::session().await.unwrap();
        register_item(&client, "org.example.Healthy").await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Healthy Tray"))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Healthy Tray")
            .unwrap();
        let activate = match &item.left {
            Action::Send(cmd) => cmd.clone(),
            _ => panic!("expected activate"),
        };

        let mut stalled = Vec::new();
        for i in 0..8 {
            let state = Arc::new(Mutex::new(FakeSniState {
                id: format!("org.example.Stall{i}.Id"),
                title: format!("Stalled {i}"),
                icon_name: "stall-icon".to_string(),
                item_is_menu: false,
                menu: None,
                pixmap: Vec::new(),
                tooltip: (String::new(), String::new()),
                property_delay_ms: 1500,
                scroll_delay_ms: 0,
                activate_delay_ms: 0,
                fail_get_all: false,
            }));
            let calls = Arc::new(Mutex::new(FakeCalls::default()));
            let name = format!("org.example.Stall{i}");
            let conn = build_fake_connection(
                &name,
                FakeSni {
                    state,
                    calls,
                    hang_activate: false,
                },
                None,
            )
            .await;
            for _ in 0..5 {
                register_item(&client, &name).await;
            }
            stalled.push(conn);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        {
            let view = harness.updates_rx.borrow().clone();
            let items = tray_items(&view);
            assert_eq!(
                items.len(),
                1,
                "unexpected tray items on fake bus: {:?}",
                items.iter().map(|i| i.text.as_str()).collect::<Vec<_>>()
            );
            assert_eq!(items[0].text, "Healthy Tray");
        }
        let started = Instant::now();
        harness.send(activate).await;
        timeout(Duration::from_millis(600), async {
            loop {
                if !calls.lock().unwrap().activate.is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("ordered action was starved behind stalled background fetches");
        assert!(started.elapsed() < Duration::from_millis(600));

        tokio::time::sleep(Duration::from_millis(1900)).await;
        {
            let view = harness.updates_rx.borrow().clone();
            let items = tray_items(&view);
            assert_eq!(
                items.len(),
                1,
                "unexpected tray items on fake bus: {:?}",
                items.iter().map(|i| i.text.as_str()).collect::<Vec<_>>()
            );
            assert_eq!(items[0].text, "Healthy Tray");
        }
        drop(stalled);
        harness.shutdown().await;
    }

    async fn stale_reply_scenario() {
        let conn = Connection::session().await.unwrap();
        let shared = Arc::new(Mutex::new(WatcherShared::default()));
        let (event_tx, _event_rx) = mpsc::channel(MAX_EVENTS);
        let (_stop_tx, stop_rx) = watch::channel(false);
        let (updates_tx, updates_rx) = watch::channel(Arc::new(View::default()));
        let mut coord = Coordinator::new(
            conn,
            shared,
            event_tx,
            stop_rx,
            updates_tx,
            Settings {
                panel_epoch: 0,
                config: Arc::new(Config::default()),
                panel: None,
            },
        );

        // Owner disappears before a completed initial fetch is delivered.
        coord
            .handle_event(SessEvent::NameOwnerChanged {
                name: ":1.99".into(),
                old_owner: ":1.99".into(),
                new_owner: String::new(),
            })
            .await;
        let abort = coord.tasks.spawn(async {});
        coord.pending_registrations.insert(
            1,
            PendingRegistration {
                abort,
                sender: ":1.99".into(),
                bus: ":1.99".into(),
                display: ":1.99/StatusNotifierItem".into(),
                discovered: Arc::new(AtomicBool::new(false)),
            },
        );
        coord
            .handle_event(SessEvent::InitialLoaded {
                request_key: 1,
                owner: ":1.99".into(),
                dest: ":1.99".into(),
                service_name: None,
                path: "/StatusNotifierItem".into(),
                display: ":1.99/StatusNotifierItem".into(),
                discovered: false,
                result: Ok(FetchedProps {
                    iface: SNI_KDE.into(),
                    props: wire::SniProps {
                        id: Some("ghost".into()),
                        title: Some("Ghost".into()),
                        menu_path: Some("/MenuBar".into()),
                        ..Default::default()
                    },
                }),
            })
            .await;
        assert!(
            coord.items.is_empty(),
            "stale initial reply resurrected item"
        );
        assert_empty_view(&updates_rx);

        // Owner disappears after admission; delayed props/menu replies are ignored.
        let abort = coord.tasks.spawn(async {});
        coord.pending_registrations.insert(
            2,
            PendingRegistration {
                abort,
                sender: ":1.98".into(),
                bus: ":1.98".into(),
                display: ":1.98/StatusNotifierItem".into(),
                discovered: Arc::new(AtomicBool::new(false)),
            },
        );
        coord
            .handle_event(SessEvent::InitialLoaded {
                request_key: 2,
                owner: ":1.98".into(),
                dest: ":1.98".into(),
                service_name: None,
                path: "/StatusNotifierItem".into(),
                display: ":1.98/StatusNotifierItem".into(),
                discovered: false,
                result: Ok(FetchedProps {
                    iface: SNI_KDE.into(),
                    props: wire::SniProps {
                        id: Some("gone".into()),
                        title: Some("Gone".into()),
                        ..Default::default()
                    },
                }),
            })
            .await;
        assert_eq!(coord.items.len(), 1);
        let slot = *coord.items.keys().next().unwrap();
        coord
            .handle_event(SessEvent::NameOwnerChanged {
                name: ":1.98".into(),
                old_owner: ":1.98".into(),
                new_owner: String::new(),
            })
            .await;
        assert!(coord.items.is_empty());
        coord
            .handle_event(SessEvent::PropsLoaded {
                slot,
                seq: 99,
                result: Ok(FetchedProps {
                    iface: SNI_KDE.into(),
                    props: wire::SniProps {
                        id: Some("zombie".into()),
                        title: Some("Zombie".into()),
                        menu_path: Some("/MenuBar".into()),
                        ..Default::default()
                    },
                }),
            })
            .await;
        coord
            .handle_event(SessEvent::MenuLoaded {
                slot,
                parent_id: 0,
                seq: 99,
                open_refresh: false,
                panel_epoch: 0,
                result: Ok(wire::MenuTree {
                    revision: 1,
                    root: wire::MenuNode {
                        id: 0,
                        children: vec![wire::MenuNode {
                            id: 1,
                            label: Some("Zombie item".into()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                }),
            })
            .await;
        assert!(coord.items.is_empty());
        assert_empty_view(&updates_rx);
    }

    async fn root_refresh_scenario() {
        let mut harness = Harness::start();
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let menu_state = Arc::new(Mutex::new(FakeMenuState::default()));
        let state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.Refresh.Id".to_string(),
            title: "Refresh Tray".to_string(),
            icon_name: "refresh-icon".to_string(),
            item_is_menu: false,
            menu: Some("/MenuBar".to_string()),
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = build_fake_connection(
            "org.example.Refresh",
            FakeSni {
                state,
                calls: calls.clone(),
                hang_activate: false,
            },
            Some(FakeMenu {
                state: menu_state.clone(),
                calls: calls.clone(),
                hang_about_submenu: false,
                hang_submenu_layout: false,
                layout_delay_ms: 0,
                two_level: false,
            }),
        )
        .await;
        let client = Connection::session().await.unwrap();
        register_item(&client, "org.example.Refresh").await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Refresh Tray"))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Refresh Tray")
            .unwrap();
        let panel_id = match &item.right {
            Action::Open(pid, _) => pid.clone(),
            _ => panic!("expected menu Open"),
        };
        let view = harness
            .wait_view(|v| {
                v.panels.get(&panel_id).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "More \u{203a}"))
                    })
                })
            })
            .await;
        let more = find_button(&view.panels[&panel_id].rows, "More \u{203a}");
        let (child_panel, child_cmd) = match &more.left {
            Action::Open(pid, cmd) => (pid.clone(), cmd.clone()),
            _ => panic!("expected submenu Open"),
        };
        harness.send(child_cmd).await;
        harness
            .wait_view(|v| {
                v.panels.get(&child_panel).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "Lazy action"))
                    })
                })
            })
            .await;
        let before = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|p| **p == 3)
            .count();

        // Root LayoutUpdated replaces the tree with a lazy submenu node.
        menu_state.lock().unwrap().revision = 1;
        let emitter = SignalEmitter::new(&fake, "/MenuBar").unwrap();
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(1u32, 0i32))
            .await
            .unwrap();
        let view = harness
            .wait_view(|v| {
                let refreshed = calls
                    .lock()
                    .unwrap()
                    .get_layout_parents
                    .iter()
                    .filter(|p| **p == 3)
                    .count()
                    > before;
                refreshed
                    && v.panels.get(&child_panel).is_some_and(|p| {
                        p.rows.iter().any(|r| {
                            matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "Lazy action"))
                        })
                    })
            })
            .await;
        let rows = &view.panels[&child_panel].rows;
        assert!(
            !rows
                .iter()
                .any(|r| matches!(r, Row::Text(t) if t.contains("Loading"))),
            "open submenu stayed loading after root refresh"
        );
        let _ = fake;
    }

    async fn two_level_visibility_scenario() {
        // Hiding the open leaf submenu while retaining its child must turn the
        // active panel into a terminal unavailable view, not loading forever.
        let (mut harness, fake, calls, menu_state, _panel0, _panel1, panel2) =
            start_two_level("org.example.LevelHidden", "Level Hidden").await;
        let view = harness.updates_rx.borrow().clone();
        let deep = find_button(&view.panels[&panel2].rows, "Deep action");
        let stale_deep_click = send_command_from(deep);
        {
            let mut st = menu_state.lock().unwrap();
            st.revision = 1;
            st.hide_level2 = true;
        }
        let emitter = SignalEmitter::new(&fake, "/MenuBar").unwrap();
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(1u32, 31i32))
            .await
            .unwrap();
        let view = harness
            .wait_view(|v| {
                v.panels.get(&panel2).is_some_and(|panel| {
                    panel
                        .rows
                        .iter()
                        .any(|row| matches!(row, Row::Text(t) if t.contains("unavailable")))
                })
            })
            .await;
        let rows = &view.panels[&panel2].rows;
        assert!(
            !rows
                .iter()
                .any(|row| matches!(row, Row::Text(t) if t.contains("Loading"))),
            "hidden submenu stayed in loading state"
        );
        assert_eq!(view.panels[&panel2].title, "More Level");
        harness.send(stale_deep_click).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            calls.lock().unwrap().events.is_empty(),
            "action for hidden descendant was dispatched"
        );
        harness.shutdown().await;

        // Hiding an open ancestor while retaining populated children must fail
        // both active panels and reject stale descendant actions.
        let (mut harness, fake, calls, menu_state, _panel0, panel1, panel2) =
            start_two_level("org.example.LevelHiddenAncestor", "Level Hidden Ancestor").await;
        let view = harness.updates_rx.borrow().clone();
        let deep = find_button(&view.panels[&panel2].rows, "Deep action");
        let stale_deep_click = send_command_from(deep);
        {
            let mut st = menu_state.lock().unwrap();
            st.revision = 1;
            st.hide_level1 = true;
        }
        let emitter = SignalEmitter::new(&fake, "/MenuBar").unwrap();
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(1u32, 3i32))
            .await
            .unwrap();
        let view = harness
            .wait_view(|v| {
                v.panels.get(&panel2).is_some_and(|panel| {
                    panel
                        .rows
                        .iter()
                        .any(|row| matches!(row, Row::Text(t) if t.contains("unavailable")))
                }) && v.panels.get(&panel1).is_some_and(|panel| {
                    panel
                        .rows
                        .iter()
                        .any(|row| matches!(row, Row::Text(t) if t.contains("unavailable")))
                })
            })
            .await;
        assert!(
            !view.panels[&panel1]
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(t) if t.contains("Loading")))
        );
        assert!(
            !view.panels[&panel2]
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(t) if t.contains("Loading")))
        );
        assert_eq!(view.panels[&panel2].title, "More Level");
        let layouts_before = calls.lock().unwrap().get_layout_parents.len();
        harness.send(stale_deep_click).await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(
            calls.lock().unwrap().events.is_empty(),
            "stale descendant under hidden ancestor was dispatched"
        );
        assert_eq!(
            calls.lock().unwrap().get_layout_parents.len(),
            layouts_before,
            "hidden ancestor triggered menu reload work"
        );
        harness.shutdown().await;
    }

    async fn submenu_timeout_scenario() {
        let mut harness = Harness::start();
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.Timeout.Id".to_string(),
            title: "Timeout Tray".to_string(),
            icon_name: "timeout-icon".to_string(),
            item_is_menu: false,
            menu: Some("/MenuBar".to_string()),
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let _fake = build_fake_connection(
            "org.example.Timeout",
            FakeSni {
                state,
                calls: calls.clone(),
                hang_activate: false,
            },
            Some(FakeMenu {
                state: Arc::new(Mutex::new(FakeMenuState::default())),
                calls: calls.clone(),
                hang_about_submenu: false,
                hang_submenu_layout: true,
                layout_delay_ms: 0,
                two_level: false,
            }),
        )
        .await;
        let client = Connection::session().await.unwrap();
        register_item(&client, "org.example.Timeout").await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Timeout Tray"))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Timeout Tray")
            .unwrap();
        let panel_id = match &item.right {
            Action::Open(pid, _) => pid.clone(),
            _ => panic!("expected menu Open"),
        };
        let view = harness
            .wait_view(|v| {
                v.panels.get(&panel_id).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "More \u{203a}"))
                    })
                })
            })
            .await;
        let more = find_button(&view.panels[&panel_id].rows, "More \u{203a}");
        let (child_panel, child_cmd) = match &more.left {
            Action::Open(pid, cmd) => (pid.clone(), cmd.clone()),
            _ => panic!("expected submenu Open"),
        };
        harness.send(child_cmd).await;
        let view = harness
            .wait_view(|v| {
                v.panels.get(&child_panel).is_some_and(|p| {
                    p.rows
                        .iter()
                        .any(|r| matches!(r, Row::Text(t) if t.contains("timed out")))
                })
            })
            .await;
        let rows = &view.panels[&child_panel].rows;
        assert!(
            !rows
                .iter()
                .any(|r| matches!(r, Row::Text(t) if t.contains("Loading"))),
            "timed out submenu still showed loading"
        );
    }

    async fn alias_release_scenario() {
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.Alias.Id".to_string(),
            title: "Alias Tray".to_string(),
            icon_name: "alias-icon".to_string(),
            item_is_menu: false,
            menu: None,
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = zbus::connection::Builder::session()
            .unwrap()
            .serve_at(
                "/StatusNotifierItem",
                FakeSni {
                    state,
                    calls,
                    hang_activate: false,
                },
            )
            .unwrap()
            .name("org.example.AliasA")
            .unwrap()
            .build()
            .await
            .unwrap();
        let mut harness = Harness::start();
        register_item(&fake, "org.example.AliasA").await;
        harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Alias Tray"))
            .await;
        tokio::time::sleep(Duration::from_millis(300)).await;

        // Acquiring B on the same connection triggers live discovery probing.
        fake.request_name("org.example.AliasB").await.unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        fake.release_name("org.example.AliasB").await.unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        {
            let view = harness.updates_rx.borrow().clone();
            assert!(
                tray_items(&view).iter().any(|i| i.text == "Alias Tray"),
                "releasing discovered alias B removed explicitly registered A"
            );
        }

        fake.release_name("org.example.AliasA").await.unwrap();
        harness
            .wait_view(|v| !tray_items(v).iter().any(|i| i.text == "Alias Tray"))
            .await;
        harness.shutdown().await;
    }

    async fn stall_action_permits(
        harness: &mut Harness,
        client: &Connection,
        name: &str,
        title: &str,
    ) -> (Connection, Arc<Mutex<FakeCalls>>) {
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let state = Arc::new(Mutex::new(FakeSniState {
            id: format!("{name}.Id"),
            title: title.to_string(),
            icon_name: "stall-icon".to_string(),
            item_is_menu: false,
            menu: None,
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 600,
            fail_get_all: false,
        }));
        let fake = build_fake_connection(
            name,
            FakeSni {
                state,
                calls: calls.clone(),
                hang_activate: false,
            },
            None,
        )
        .await;
        register_item(client, name).await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == title))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == title)
            .unwrap();
        let activate = match &item.left {
            Action::Send(cmd) => cmd.clone(),
            _ => panic!("expected activate"),
        };
        for _ in 0..MAX_ACTIONS {
            harness.send(activate.clone()).await;
        }
        wait_until(
            || calls.lock().unwrap().activate.len() >= MAX_ACTIONS,
            "eight stalled activations",
        )
        .await;
        (fake, calls)
    }

    async fn menu_event_path_change_scenario() {
        let mut harness = Harness::start();
        let client = Connection::session().await.unwrap();
        let calls_old = Arc::new(Mutex::new(FakeCalls::default()));
        let calls_new = Arc::new(Mutex::new(FakeCalls::default()));
        let sni_state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.MenuPath.Id".to_string(),
            title: "Menu Path".to_string(),
            icon_name: "menu-icon".to_string(),
            item_is_menu: false,
            menu: Some("/MenuBar".to_string()),
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = zbus::connection::Builder::session()
            .unwrap()
            .serve_at(
                "/StatusNotifierItem",
                FakeSni {
                    state: sni_state.clone(),
                    calls: calls_old.clone(),
                    hang_activate: false,
                },
            )
            .unwrap()
            .serve_at(
                "/MenuBar",
                FakeMenu {
                    state: Arc::new(Mutex::new(FakeMenuState::default())),
                    calls: calls_old.clone(),
                    hang_about_submenu: false,
                    hang_submenu_layout: false,
                    layout_delay_ms: 0,
                    two_level: false,
                },
            )
            .unwrap()
            .serve_at(
                "/MenuBar2",
                FakeMenu {
                    state: Arc::new(Mutex::new(FakeMenuState::default())),
                    calls: calls_new.clone(),
                    hang_about_submenu: false,
                    hang_submenu_layout: false,
                    layout_delay_ms: 0,
                    two_level: false,
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();
        register_item(&client, "org.example.MenuPath").await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Menu Path"))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Menu Path")
            .unwrap();
        let panel_id = match &item.right {
            Action::Open(pid, _) => pid.clone(),
            _ => panic!("expected menu Open"),
        };
        let view = harness
            .wait_view(|v| {
                v.panels.get(&panel_id).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text.contains("Dark Mode")))
                    })
                })
            })
            .await;
        let dark = find_button_contains(&view.panels[&panel_id].rows, "Dark Mode");
        let click_cmd = send_command_from(dark);

        let (_stall_fake, _stall_calls) =
            stall_action_permits(&mut harness, &client, "org.example.StallPath", "Stall Path")
                .await;
        harness.send(click_cmd).await;
        sni_state.lock().unwrap().menu = Some("/MenuBar2".to_string());
        let emitter = SignalEmitter::new(&fake, "/StatusNotifierItem").unwrap();
        emitter.emit(SNI_KDE, "NewMenu", &()).await.unwrap();
        wait_until(
            || calls_new.lock().unwrap().get_layout_parents.contains(&0),
            "replacement menu path layout",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(750)).await;
        assert!(
            calls_old.lock().unwrap().events.is_empty(),
            "stale menu event sent to old path"
        );
        assert!(
            calls_new.lock().unwrap().events.is_empty(),
            "stale menu event sent to replacement path"
        );
        harness.shutdown().await;
    }

    async fn menu_event_disabled_scenario() {
        let mut harness = Harness::start();
        let client = Connection::session().await.unwrap();
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let menu_state = Arc::new(Mutex::new(FakeMenuState::default()));
        let state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.Disable.Id".to_string(),
            title: "Disable Tray".to_string(),
            icon_name: "disable-icon".to_string(),
            item_is_menu: false,
            menu: Some("/MenuBar".to_string()),
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = build_fake_connection(
            "org.example.Disable",
            FakeSni {
                state,
                calls: calls.clone(),
                hang_activate: false,
            },
            Some(FakeMenu {
                state: menu_state.clone(),
                calls: calls.clone(),
                hang_about_submenu: false,
                hang_submenu_layout: false,
                layout_delay_ms: 0,
                two_level: false,
            }),
        )
        .await;
        register_item(&client, "org.example.Disable").await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Disable Tray"))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Disable Tray")
            .unwrap();
        let panel_id = match &item.right {
            Action::Open(pid, _) => pid.clone(),
            _ => panic!("expected menu Open"),
        };
        let view = harness
            .wait_view(|v| {
                v.panels.get(&panel_id).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text.contains("Dark Mode")))
                    })
                })
            })
            .await;
        let dark = find_button_contains(&view.panels[&panel_id].rows, "Dark Mode");
        let click_cmd = send_command_from(dark);

        let (_stall_fake, _stall_calls) = stall_action_permits(
            &mut harness,
            &client,
            "org.example.StallDisable",
            "Stall Disable",
        )
        .await;
        harness.send(click_cmd).await;
        {
            let mut st = menu_state.lock().unwrap();
            st.dark_disabled = true;
            st.revision = 1;
        }
        let emitter = SignalEmitter::new(&fake, "/MenuBar").unwrap();
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(1u32, 0i32))
            .await
            .unwrap();
        harness
            .wait_view(|v| {
                v.panels.get(&panel_id).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| {
                            i.text.contains("Dark Mode") && matches!(i.left, Action::None)
                        }))
                    })
                })
            })
            .await;
        tokio::time::sleep(Duration::from_millis(750)).await;
        assert!(
            calls.lock().unwrap().events.is_empty(),
            "disabled queued menu event executed"
        );
        harness.shutdown().await;
    }

    async fn two_level_refresh_scenario() {
        let mut harness = Harness::start();
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let menu_state = Arc::new(Mutex::new(FakeMenuState::default()));
        let state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.TwoLevel.Id".to_string(),
            title: "Two Level".to_string(),
            icon_name: "level-icon".to_string(),
            item_is_menu: false,
            menu: Some("/MenuBar".to_string()),
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = build_fake_connection(
            "org.example.TwoLevel",
            FakeSni {
                state,
                calls: calls.clone(),
                hang_activate: false,
            },
            Some(FakeMenu {
                state: menu_state.clone(),
                calls: calls.clone(),
                hang_about_submenu: false,
                hang_submenu_layout: false,
                layout_delay_ms: 0,
                two_level: true,
            }),
        )
        .await;
        let client = Connection::session().await.unwrap();
        register_item(&client, "org.example.TwoLevel").await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Two Level"))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Two Level")
            .unwrap();
        let panel_id = match &item.right {
            Action::Open(pid, _) => pid.clone(),
            _ => panic!("expected menu Open"),
        };
        let view = harness
            .wait_view(|v| {
                v.panels.get(&panel_id).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "More \u{203a}"))
                    })
                })
            })
            .await;
        let more = find_button(&view.panels[&panel_id].rows, "More \u{203a}");
        let (level1_panel, cmd1) = match &more.left {
            Action::Open(pid, cmd) => (pid.clone(), cmd.clone()),
            _ => panic!("expected submenu Open"),
        };
        harness.send(cmd1).await;
        let view = harness
            .wait_view(|v| {
                v.panels.get(&level1_panel).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "More Level \u{203a}"))
                    })
                })
            })
            .await;
        let more_level = find_button(&view.panels[&level1_panel].rows, "More Level \u{203a}");
        let (level2_panel, cmd2) = match &more_level.left {
            Action::Open(pid, cmd) => (pid.clone(), cmd.clone()),
            _ => panic!("expected nested submenu Open"),
        };
        harness.send(cmd2).await;
        harness
            .wait_view(|v| {
                v.panels.get(&level2_panel).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "Deep action"))
                    })
                })
            })
            .await;
        let before3 = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|p| **p == 3)
            .count();
        let before31 = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|p| **p == 31)
            .count();

        {
            let mut st = menu_state.lock().unwrap();
            st.revision = 1;
            st.delay_parent3_ms = 300;
        }
        let emitter = SignalEmitter::new(&fake, "/MenuBar").unwrap();
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(1u32, 0i32))
            .await
            .unwrap();
        let view = harness
            .wait_view(|v| {
                let reloading = calls
                    .lock()
                    .unwrap()
                    .get_layout_parents
                    .iter()
                    .filter(|p| **p == 3)
                    .count()
                    > before3;
                reloading && v.panels.contains_key(&level2_panel)
            })
            .await;
        let placeholder = &view.panels[&level2_panel];
        assert_eq!(placeholder.title, "More Level");
        assert!(
            !placeholder.rows.is_empty(),
            "placeholder for current grandchild path was not preserved"
        );
        let view = harness
            .wait_view(|v| {
                let reloaded = calls
                    .lock()
                    .unwrap()
                    .get_layout_parents
                    .iter()
                    .filter(|p| **p == 31)
                    .count()
                    > before31;
                reloaded
                    && v.panels.get(&level2_panel).is_some_and(|p| {
                        p.rows.iter().any(|r| {
                            matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "Deep action"))
                        })
                    })
            })
            .await;
        assert!(
            view.panels.contains_key(&level2_panel),
            "grandchild panel dismissed"
        );
        let parents = calls.lock().unwrap().get_layout_parents.clone();
        let last3 = parents.iter().rposition(|p| *p == 3).unwrap();
        let last31 = parents.iter().rposition(|p| *p == 31).unwrap();
        assert!(
            last3 < last31,
            "ancestors must reload before the deeper submenu: {parents:?}"
        );

        // A subsequent successful reload must still work after recovery budgets
        // were reset by the successful child loads.
        let before3b = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|p| **p == 3)
            .count();
        let before31b = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|p| **p == 31)
            .count();
        {
            let mut st = menu_state.lock().unwrap();
            st.delay_parent3_ms = 0;
            st.revision = 2;
        }
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(2u32, 0i32))
            .await
            .unwrap();
        harness
            .wait_view(|v| {
                let parents = calls.lock().unwrap().get_layout_parents.clone();
                parents.iter().filter(|p| **p == 3).count() > before3b
                    && parents.iter().filter(|p| **p == 31).count() > before31b
                    && v.panels.get(&level2_panel).is_some_and(|p| {
                        p.rows.iter().any(|r| {
                            matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "Deep action"))
                        })
                    })
            })
            .await;
        let _ = fake;
    }

    async fn coordinator_with_active_path(
        tree: wire::MenuTree,
        path: &[i32],
    ) -> (
        Coordinator,
        watch::Receiver<Arc<View>>,
        mpsc::Receiver<SessEvent>,
        watch::Sender<bool>,
    ) {
        let conn = Connection::session().await.unwrap();
        let (event_tx, event_rx) = mpsc::channel(MAX_EVENTS);
        let (stop_tx, stop_rx) = watch::channel(false);
        let (updates_tx, updates_rx) = watch::channel(Arc::new(View::default()));
        let mut coord = Coordinator::new(
            conn,
            Arc::new(Mutex::new(WatcherShared::default())),
            event_tx,
            stop_rx,
            updates_tx,
            Settings::default(),
        );
        let mut rec = ItemRecord::new(
            1,
            "key".into(),
            ":1.900".into(),
            ":1.900".into(),
            None,
            "/StatusNotifierItem".into(),
            ":1.900/StatusNotifierItem".into(),
        );
        rec.props.menu_path = Some("/MenuBar".into());
        rec.menu_tree = Some(tree.clone());
        rec.menu_revision = tree.revision;
        rec.active_path = Some(build_active_steps(&tree.root, path, None));
        coord.items.insert(1, rec);
        coord.by_key.insert("key".into(), 1);
        coord.items.get_mut(&1).unwrap().menu_versions.insert(0, 1);
        coord.on_menu_loaded(1, 0, 1, false, 0, Ok(tree));
        (coord, updates_rx, event_rx, stop_tx)
    }

    async fn menu_refetch_loop_scenario() {
        let conn = Connection::session().await.unwrap();
        let shared = Arc::new(Mutex::new(WatcherShared::default()));
        let (event_tx, _event_rx) = mpsc::channel(MAX_EVENTS);
        let (_stop_tx, stop_rx) = watch::channel(false);
        let (updates_tx, updates_rx) = watch::channel(Arc::new(View::default()));
        let mut coord = Coordinator::new(
            conn,
            shared,
            event_tx,
            stop_rx,
            updates_tx,
            Settings::default(),
        );
        let mut root_children: Vec<wire::MenuNode> = (0..490)
            .map(|i| wire::MenuNode {
                id: 1000 + i,
                label: Some(format!("S{i}")),
                ..Default::default()
            })
            .collect();
        root_children.insert(
            0,
            wire::MenuNode {
                id: 3,
                label: Some("More".into()),
                has_submenu: true,
                ..Default::default()
            },
        );
        let root_tree = wire::MenuTree {
            revision: 1,
            root: wire::MenuNode {
                id: 0,
                children: root_children,
                ..Default::default()
            },
        };
        let child_children: Vec<wire::MenuNode> = (0..20)
            .map(|i| wire::MenuNode {
                id: 2000 + i,
                label: Some(format!("C{i}")),
                ..Default::default()
            })
            .collect();
        let child_tree = wire::MenuTree {
            revision: 1,
            root: wire::MenuNode {
                id: 3,
                label: Some("More".into()),
                has_submenu: true,
                children: child_children,
                ..Default::default()
            },
        };
        let mut rec = ItemRecord::new(
            1,
            "key".into(),
            ":1.999".into(),
            ":1.999".into(),
            None,
            "/StatusNotifierItem".into(),
            ":1.999/StatusNotifierItem".into(),
        );
        rec.props.menu_path = Some("/MenuBar".into());
        rec.menu_tree = Some(root_tree.clone());
        rec.menu_revision = 1;
        rec.active_path = Some(vec![ActiveMenuStep {
            key: MenuPanelKey::plain(3),
            id: 3,
            label: Some("More".into()),
            resolved: true,
            missing: false,
            terminal: None,
            failed: None,
            attempts: 0,
        }]);
        coord.items.insert(1, rec);
        coord.by_key.insert("key".into(), 1);

        coord.items.get_mut(&1).unwrap().menu_versions.insert(0, 1);
        coord.on_menu_loaded(1, 0, 1, false, 0, Ok(root_tree.clone()));
        let seq3 = *coord
            .items
            .get(&1)
            .unwrap()
            .menu_versions
            .get(&3)
            .expect("active lazy submenu should auto-refetch once");
        let mut child_over = child_tree.clone();
        child_over.revision = 2;
        coord.on_menu_loaded(1, 3, seq3, false, 0, Ok(child_over));
        let seq_root2 = *coord
            .items
            .get(&1)
            .unwrap()
            .menu_versions
            .get(&0)
            .expect("over-budget reply should refresh root once");
        let mut root_advancing = root_tree.clone();
        root_advancing.revision = 3;
        root_advancing.root.children[0].id = 4;
        coord.on_menu_loaded(1, 0, seq_root2, false, 0, Ok(root_advancing.clone()));
        {
            let rec = coord.items.get(&1).unwrap();
            assert!(
                rec.menu_versions.is_empty(),
                "automatic lazy refetch looped with advancing revisions: {:?}",
                rec.menu_versions
            );
            assert!(
                rec.failed_submenus.contains_key(&4),
                "over-budget submenu was not marked terminal after renumbering"
            );
            assert!(
                rec.terminal_submenus.contains_key(&4),
                "over-budget submenu rejection was not preserved across renumbering"
            );
            assert_eq!(
                rec.recovery_attempts.get(&4),
                Some(&1),
                "recovery budget was not preserved across renumbering"
            );
            assert_eq!(rec.active_path.as_ref().unwrap()[0].id, 4);
        }
        // Even a later external root revision must not automatically retry a
        // terminal rejection for this open.
        coord.items.get_mut(&1).unwrap().menu_versions.insert(0, 77);
        let mut root_later = root_advancing;
        root_later.revision = 4;
        coord.on_menu_loaded(1, 0, 77, false, 0, Ok(root_later));
        let rec = coord.items.get(&1).unwrap();
        assert!(
            rec.menu_versions.is_empty(),
            "terminal submenu rejection was retried after revision change: {:?}",
            rec.menu_versions
        );
        assert!(rec.failed_submenus.contains_key(&4));
        let view = updates_rx.borrow().clone();
        assert!(view.panels.keys().any(|k| k.starts_with("tray-menu-1")));

        // A replacement root while a lazy fetch is still in flight cancels the
        // old request; that cancellation is not a rejected recovery attempt.
        let more_root = |id: i32, children: Vec<wire::MenuNode>, revision: u32| wire::MenuTree {
            revision,
            root: wire::MenuNode {
                id: 0,
                children: vec![wire::MenuNode {
                    id,
                    label: Some("More".into()),
                    has_submenu: true,
                    children,
                    ..Default::default()
                }],
                ..Default::default()
            },
        };
        let tree4 = more_root(4, Vec::new(), 1);
        let (mut coord2, _updates2, _events2, _stop2) =
            coordinator_with_active_path(tree4, &[4]).await;
        assert!(coord2.items[&1].menu_versions.contains_key(&4));
        assert_eq!(coord2.items[&1].recovery_attempts.get(&4), Some(&1));

        let tree5 = more_root(5, Vec::new(), 2);
        coord2
            .items
            .get_mut(&1)
            .unwrap()
            .menu_versions
            .insert(0, 50);
        coord2.on_menu_loaded(1, 0, 50, false, 0, Ok(tree5));
        {
            let rec = &coord2.items[&1];
            assert_eq!(rec.active_path.as_ref().unwrap()[0].id, 5);
            assert!(!rec.menu_versions.contains_key(&4));
            assert!(
                rec.menu_versions.contains_key(&5),
                "superseding renumbered lazy submenu was not refetched"
            );
            assert_eq!(rec.recovery_attempts.get(&5), Some(&1));
            assert!(!rec.failed_submenus.contains_key(&5));
            assert!(!rec.terminal_submenus.contains_key(&5));
        }

        // Disappearing mid-fetch cancels the attempt without spending budget,
        // and a later unique reappearance can fetch the new id.
        let tree_missing = wire::MenuTree {
            revision: 3,
            root: wire::MenuNode::default(),
        };
        coord2
            .items
            .get_mut(&1)
            .unwrap()
            .menu_versions
            .insert(0, 51);
        coord2.on_menu_loaded(1, 0, 51, false, 0, Ok(tree_missing));
        {
            let rec = &coord2.items[&1];
            assert!(!rec.menu_versions.contains_key(&5));
            assert!(
                !rec.recovery_attempts.contains_key(&5),
                "cancelled in-flight attempt was treated as a rejection"
            );
            assert!(!rec.terminal_submenus.contains_key(&5));
            assert!(!rec.active_path.as_ref().unwrap()[0].resolved);
        }
        let tree6 = more_root(6, Vec::new(), 4);
        coord2
            .items
            .get_mut(&1)
            .unwrap()
            .menu_versions
            .insert(0, 52);
        coord2.on_menu_loaded(1, 0, 52, false, 0, Ok(tree6));
        {
            let rec = &coord2.items[&1];
            assert_eq!(rec.active_path.as_ref().unwrap()[0].id, 6);
            assert!(
                rec.menu_versions.contains_key(&6),
                "reappeared lazy submenu was not fetched after cancelled attempt"
            );
            assert_eq!(rec.recovery_attempts.get(&6), Some(&1));
            assert!(!rec.failed_submenus.contains_key(&6));
            assert!(!rec.terminal_submenus.contains_key(&6));
        }

        // A populated replacement supersedes a failed child fetch and must
        // clear the old presentation error instead of migrating it.
        let tree_fail = more_root(4, Vec::new(), 1);
        let (mut coord3, updates_rx3, _events3, _stop3) =
            coordinator_with_active_path(tree_fail, &[4]).await;
        let seq4 = coord3.items[&1].menu_versions[&4];
        coord3.on_menu_loaded(1, 4, seq4, false, 0, Err(MenuFetchError::Timeout));
        assert_eq!(coord3.items[&1].failed_submenus.get(&4), Some(&true));
        assert_eq!(coord3.items[&1].terminal_submenus.get(&4), Some(&true));

        let populated = more_root(
            5,
            vec![wire::MenuNode {
                id: 50,
                label: Some("Child".into()),
                ..Default::default()
            }],
            2,
        );
        coord3
            .items
            .get_mut(&1)
            .unwrap()
            .menu_versions
            .insert(0, 60);
        coord3.on_menu_loaded(1, 0, 60, false, 0, Ok(populated));
        {
            let rec = &coord3.items[&1];
            assert_eq!(rec.active_path.as_ref().unwrap()[0].id, 5);
            assert!(
                !rec.failed_submenus.contains_key(&5),
                "populated replacement kept stale presentation error"
            );
            assert!(!rec.terminal_submenus.contains_key(&5));
            assert!(!rec.recovery_attempts.contains_key(&5));
        }
        let view = updates_rx3.borrow().clone();
        let panel = view
            .panels
            .get("tray-menu-1-4")
            .expect("active panel for populated replacement");
        assert!(panel.rows.iter().any(|row| {
            matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text == "Child"))
        }));
        assert!(!panel.rows.iter().any(|row| {
            matches!(row, Row::Text(text) if text.contains("timed out") || text.contains("unavailable"))
        }));

        // Non-root parent update: missing child one revision, then the same
        // child id fully populated must clear its obsolete presentation error.
        let parent_root = |children: Vec<wire::MenuNode>, revision: u32| wire::MenuTree {
            revision,
            root: wire::MenuNode {
                id: 100,
                label: Some("Parent".into()),
                has_submenu: true,
                children,
                ..Default::default()
            },
        };
        let child_lazy = wire::MenuNode {
            id: 8413,
            label: Some("Child".into()),
            has_submenu: true,
            ..Default::default()
        };
        let tree_parent = wire::MenuTree {
            revision: 1,
            root: wire::MenuNode {
                id: 0,
                children: vec![wire::MenuNode {
                    id: 100,
                    label: Some("Parent".into()),
                    has_submenu: true,
                    children: vec![child_lazy],
                    ..Default::default()
                }],
                ..Default::default()
            },
        };
        let (mut coord4, updates_rx4, _events4, _stop4) =
            coordinator_with_active_path(tree_parent, &[100, 8413]).await;
        let seq_child = coord4.items[&1].menu_versions[&8413];
        coord4.on_menu_loaded(1, 8413, seq_child, false, 0, Err(MenuFetchError::Timeout));
        assert_eq!(coord4.items[&1].terminal_submenus.get(&8413), Some(&true));

        coord4
            .items
            .get_mut(&1)
            .unwrap()
            .menu_versions
            .insert(100, 70);
        coord4.on_menu_loaded(1, 100, 70, false, 0, Ok(parent_root(Vec::new(), 2)));
        assert_eq!(coord4.items[&1].failed_submenus.get(&8413), Some(&true));
        assert!(!coord4.items[&1].active_path.as_ref().unwrap()[1].resolved);

        let populated_parent = parent_root(
            vec![wire::MenuNode {
                id: 8413,
                label: Some("Child".into()),
                has_submenu: true,
                children: vec![wire::MenuNode {
                    id: 9001,
                    label: Some("Leaf".into()),
                    ..Default::default()
                }],
                ..Default::default()
            }],
            3,
        );
        coord4
            .items
            .get_mut(&1)
            .unwrap()
            .menu_versions
            .insert(100, 71);
        coord4.on_menu_loaded(1, 100, 71, false, 0, Ok(populated_parent));
        {
            let rec = &coord4.items[&1];
            assert!(rec.active_path.as_ref().unwrap()[1].resolved);
            assert!(
                !rec.failed_submenus.contains_key(&8413),
                "same-id populated child kept stale error presentation"
            );
            assert!(!rec.terminal_submenus.contains_key(&8413));
            assert!(!rec.recovery_attempts.contains_key(&8413));
        }
        let view = updates_rx4.borrow().clone();
        let panel = view
            .panels
            .get("tray-menu-1-100_8413")
            .expect("active child panel after populated parent update");
        assert!(panel.rows.iter().any(|row| {
            matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text == "Leaf"))
        }));

        // Overlapping renumber 3/4 -> 4/5 must snapshot child state at id 4
        // before clearing ids for the parent's new id 4.
        let tree_overlap_start = more_root(
            3,
            vec![wire::MenuNode {
                id: 4,
                label: Some("Child".into()),
                has_submenu: true,
                ..Default::default()
            }],
            1,
        );
        let (mut coord5, _updates5, _events5, _stop5) =
            coordinator_with_active_path(tree_overlap_start, &[3, 4]).await;
        let seq4 = coord5.items[&1].menu_versions[&4];
        coord5.on_menu_loaded(1, 4, seq4, false, 0, Err(MenuFetchError::Timeout));
        assert_eq!(coord5.items[&1].terminal_submenus.get(&4), Some(&true));
        assert_eq!(coord5.items[&1].recovery_attempts.get(&4), Some(&1));

        let overlap_tree = more_root(
            4,
            vec![wire::MenuNode {
                id: 5,
                label: Some("Child".into()),
                has_submenu: true,
                ..Default::default()
            }],
            2,
        );
        coord5
            .items
            .get_mut(&1)
            .unwrap()
            .menu_versions
            .insert(0, 80);
        coord5.on_menu_loaded(1, 0, 80, false, 0, Ok(overlap_tree));
        {
            let rec = &coord5.items[&1];
            let ids = rec
                .active_path
                .as_ref()
                .unwrap()
                .iter()
                .map(|step| step.id)
                .collect::<Vec<_>>();
            assert_eq!(ids, vec![4, 5]);
            assert!(
                !rec.menu_versions.contains_key(&5),
                "overlapping renumber lost child rejection and refetched"
            );
            assert_eq!(rec.terminal_submenus.get(&5), Some(&true));
            assert_eq!(rec.failed_submenus.get(&5), Some(&true));
            assert_eq!(rec.recovery_attempts.get(&5), Some(&1));
        }

        // A successful sibling-only subtree graft must not clear failures for
        // a cached active branch outside that update.
        let cached_tree = wire::MenuTree {
            revision: 1,
            root: wire::MenuNode {
                id: 0,
                children: vec![
                    wire::MenuNode {
                        id: 4,
                        label: Some("More".into()),
                        has_submenu: true,
                        children: vec![wire::MenuNode {
                            id: 41,
                            label: Some("Entry".into()),
                            ..Default::default()
                        }],
                        ..Default::default()
                    },
                    wire::MenuNode {
                        id: 9,
                        label: Some("VPN".into()),
                        has_submenu: true,
                        ..Default::default()
                    },
                ],
                ..Default::default()
            },
        };
        let (mut coord6, updates_rx6, _events6, _stop6) =
            coordinator_with_active_path(cached_tree, &[4]).await;
        coord6
            .items
            .get_mut(&1)
            .unwrap()
            .menu_versions
            .insert(4, 90);
        coord6.on_menu_loaded(1, 4, 90, false, 0, Err(MenuFetchError::Timeout));
        assert_eq!(coord6.items[&1].failed_submenus.get(&4), Some(&true));
        assert_eq!(coord6.items[&1].terminal_submenus.get(&4), Some(&true));

        let vpn_update = wire::MenuTree {
            revision: 2,
            root: wire::MenuNode {
                id: 9,
                label: Some("VPN".into()),
                has_submenu: true,
                children: vec![wire::MenuNode {
                    id: 91,
                    label: Some("Sibling".into()),
                    ..Default::default()
                }],
                ..Default::default()
            },
        };
        coord6
            .items
            .get_mut(&1)
            .unwrap()
            .menu_versions
            .insert(9, 91);
        coord6.on_menu_loaded(1, 9, 91, false, 0, Ok(vpn_update));
        {
            let rec = &coord6.items[&1];
            assert_eq!(rec.failed_submenus.get(&4), Some(&true));
            assert_eq!(rec.terminal_submenus.get(&4), Some(&true));
        }
        let view = updates_rx6.borrow().clone();
        let panel = view
            .panels
            .get("tray-menu-1-4")
            .expect("failed active branch panel");
        assert!(!panel.rows.iter().any(|row| {
            matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text == "Entry"))
        }));
        assert!(
            panel
                .rows
                .iter()
                .any(|row| { matches!(row, Row::Text(text) if text.contains("timed out")) })
        );

        // Partial overlap: 3/4 rejected child -> root supplies empty More 4 ->
        // non-root More 4 supplies lazy Child 5; child rejection and budget
        // stay on the logical step and 5 is not fetched.
        let partial_start = more_root(
            3,
            vec![wire::MenuNode {
                id: 4,
                label: Some("Child".into()),
                has_submenu: true,
                ..Default::default()
            }],
            1,
        );
        let (mut coord7, _updates7, _events7, _stop7) =
            coordinator_with_active_path(partial_start, &[3, 4]).await;
        let seq_child4 = coord7.items[&1].menu_versions[&4];
        coord7.on_menu_loaded(1, 4, seq_child4, false, 0, Err(MenuFetchError::Timeout));
        let partial_root = more_root(4, Vec::new(), 2);
        coord7
            .items
            .get_mut(&1)
            .unwrap()
            .menu_versions
            .insert(0, 100);
        coord7.on_menu_loaded(1, 0, 100, false, 0, Ok(partial_root));
        let seq_parent4 = {
            let rec = &coord7.items[&1];
            let steps = rec.active_path.as_ref().unwrap();
            assert_eq!(steps[0].id, 4);
            assert!(steps[0].resolved);
            assert_eq!(steps[1].id, 4);
            assert!(!steps[1].resolved);
            assert_eq!(steps[1].terminal, Some(true));
            assert_eq!(steps[1].failed, Some(true));
            assert_eq!(steps[1].attempts, 1);
            rec.menu_versions[&4]
        };
        let mut partial_child = more_root(
            4,
            vec![wire::MenuNode {
                id: 5,
                label: Some("Child".into()),
                has_submenu: true,
                ..Default::default()
            }],
            3,
        );
        partial_child.root = partial_child.root.children.remove(0);
        coord7.on_menu_loaded(1, 4, seq_parent4, false, 0, Ok(partial_child));
        {
            let rec = &coord7.items[&1];
            let steps = rec.active_path.as_ref().unwrap();
            assert_eq!(
                steps.iter().map(|step| step.id).collect::<Vec<_>>(),
                vec![4, 5]
            );
            assert!(steps[1].resolved);
            assert_eq!(steps[1].terminal, Some(true));
            assert_eq!(steps[1].failed, Some(true));
            assert_eq!(steps[1].attempts, 1);
            assert!(
                !rec.menu_versions.contains_key(&5),
                "rejected child was refetched after partial overlap renumber"
            );
            assert_eq!(rec.terminal_submenus.get(&5), Some(&true));
            assert_eq!(rec.failed_submenus.get(&5), Some(&true));
            assert_eq!(rec.recovery_attempts.get(&5), Some(&1));
        }
    }

    async fn sustained_input_scenario() {
        let mut harness = Harness::start();
        let client = Connection::session().await.unwrap();

        let scroll_calls = Arc::new(Mutex::new(FakeCalls::default()));
        let scroll_state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.ScrollStall.Id".to_string(),
            title: "Scroll Stall".to_string(),
            icon_name: "scroll-icon".to_string(),
            item_is_menu: false,
            menu: None,
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 1500,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let _scroll_fake = build_fake_connection(
            "org.example.ScrollStall",
            FakeSni {
                state: scroll_state,
                calls: scroll_calls.clone(),
                hang_activate: false,
            },
            None,
        )
        .await;
        register_item(&client, "org.example.ScrollStall").await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Scroll Stall"))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Scroll Stall")
            .unwrap();
        let up = match &item.up {
            Action::Send(cmd) => cmd.clone(),
            _ => panic!("expected scroll up command"),
        };
        for _ in 0..60 {
            harness.send(up.clone()).await;
        }
        wait_until(
            || !scroll_calls.lock().unwrap().scroll.is_empty(),
            "stalled scroll call",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(900)).await;
        assert_eq!(
            scroll_calls.lock().unwrap().scroll.len(),
            1,
            "sustained scroll created a task backlog"
        );
        tokio::time::sleep(Duration::from_millis(800)).await;
        assert_eq!(
            scroll_calls.lock().unwrap().scroll.len(),
            1,
            "stale coalesced scroll executed after timeout"
        );

        let click_calls = Arc::new(Mutex::new(FakeCalls::default()));
        let click_state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.ClickStall.Id".to_string(),
            title: "Click Stall".to_string(),
            icon_name: "click-icon".to_string(),
            item_is_menu: false,
            menu: None,
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let _click_fake = build_fake_connection(
            "org.example.ClickStall",
            FakeSni {
                state: click_state,
                calls: click_calls.clone(),
                hang_activate: true,
            },
            None,
        )
        .await;
        register_item(&client, "org.example.ClickStall").await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Click Stall"))
            .await;
        let click_item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Click Stall")
            .unwrap();
        let activate = match &click_item.left {
            Action::Send(cmd) => cmd.clone(),
            _ => panic!("expected activate"),
        };
        for _ in 0..40 {
            harness.send(activate.clone()).await;
        }
        wait_until(
            || !click_calls.lock().unwrap().activate.is_empty(),
            "stalled activation calls",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(900)).await;
        let count = click_calls.lock().unwrap().activate.len();
        assert!(
            count <= MAX_ACTIONS,
            "sustained actions exceeded permit budget: {count}"
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(
            click_calls.lock().unwrap().activate.len(),
            count,
            "queued stale actions executed after timeout"
        );
        harness.shutdown().await;
        _scroll_fake.close().await.unwrap();
        _click_fake.close().await.unwrap();
    }

    async fn start_two_level(
        service: &str,
        title: &str,
    ) -> (
        Harness,
        Connection,
        Arc<Mutex<FakeCalls>>,
        Arc<Mutex<FakeMenuState>>,
        String,
        String,
        String,
    ) {
        let mut harness = Harness::start();
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let menu_state = Arc::new(Mutex::new(FakeMenuState::default()));
        let state = Arc::new(Mutex::new(FakeSniState {
            id: format!("{service}.Id"),
            title: title.to_string(),
            icon_name: "level-icon".to_string(),
            item_is_menu: false,
            menu: Some("/MenuBar".to_string()),
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = build_fake_connection(
            service,
            FakeSni {
                state,
                calls: calls.clone(),
                hang_activate: false,
            },
            Some(FakeMenu {
                state: menu_state.clone(),
                calls: calls.clone(),
                hang_about_submenu: false,
                hang_submenu_layout: false,
                layout_delay_ms: 0,
                two_level: true,
            }),
        )
        .await;
        let client = Connection::session().await.unwrap();
        register_item(&client, service).await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == title))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == title)
            .unwrap();
        let panel0 = match &item.right {
            Action::Open(pid, _) => pid.clone(),
            _ => panic!("expected menu Open"),
        };
        let view = harness
            .wait_view(|v| {
                v.panels.get(&panel0).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "More \u{203a}"))
                    })
                })
            })
            .await;
        let more = find_button(&view.panels[&panel0].rows, "More \u{203a}");
        let (panel1, cmd1) = match &more.left {
            Action::Open(pid, cmd) => (pid.clone(), cmd.clone()),
            _ => panic!("expected submenu Open"),
        };
        harness.send(cmd1).await;
        let view = harness
            .wait_view(|v| {
                v.panels.get(&panel1).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "More Level \u{203a}"))
                    })
                })
            })
            .await;
        let more_level = find_button(&view.panels[&panel1].rows, "More Level \u{203a}");
        let (panel2, cmd2) = match &more_level.left {
            Action::Open(pid, cmd) => (pid.clone(), cmd.clone()),
            _ => panic!("expected nested submenu Open"),
        };
        harness.send(cmd2).await;
        harness
            .wait_view(|v| {
                v.panels.get(&panel2).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "Deep action"))
                    })
                })
            })
            .await;
        (harness, fake, calls, menu_state, panel0, panel1, panel2)
    }

    async fn two_level_parent_timeout_scenario() {
        let (mut harness, fake, calls, menu_state, _panel0, panel1, panel2) =
            start_two_level("org.example.LevelTimeout", "Level Timeout").await;
        {
            let mut st = menu_state.lock().unwrap();
            st.revision = 1;
            st.delay_parent3_ms = 2000;
        }
        let emitter = SignalEmitter::new(&fake, "/MenuBar").unwrap();
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(1u32, 0i32))
            .await
            .unwrap();
        let view = harness
            .wait_view(|v| {
                v.panels.get(&panel2).is_some_and(|p| {
                    p.rows
                        .iter()
                        .any(|r| matches!(r, Row::Text(t) if t.contains("timed out")))
                })
            })
            .await;
        assert!(
            view.panels.get(&panel1).is_some_and(|p| {
                p.rows
                    .iter()
                    .any(|r| matches!(r, Row::Text(t) if t.contains("timed out")))
            }),
            "parent timeout was not propagated to visible descendant"
        );
        assert_eq!(view.panels[&panel2].title, "More Level");
        let before = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|p| **p == 3)
            .count();
        {
            let mut st = menu_state.lock().unwrap();
            st.delay_parent3_ms = 0;
            st.revision = 2;
        }
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(2u32, 0i32))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(350)).await;
        let after = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|p| **p == 3)
            .count();
        assert_eq!(
            after, before,
            "timed-out submenu retried after revision change"
        );
        let view = harness.updates_rx.borrow().clone();
        assert!(view.panels.get(&panel2).is_some_and(|p| {
            p.rows
                .iter()
                .any(|r| matches!(r, Row::Text(t) if t.contains("timed out")))
        }));
        drop(emitter);
        harness.shutdown().await;
        fake.close().await.unwrap();
    }

    async fn two_level_parent_removed_scenario() {
        let (mut harness, fake, _calls, menu_state, _panel0, panel1, panel2) =
            start_two_level("org.example.LevelRemoved", "Level Removed").await;
        {
            let mut st = menu_state.lock().unwrap();
            st.revision = 1;
            st.remove_level1 = true;
        }
        let emitter = SignalEmitter::new(&fake, "/MenuBar").unwrap();
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(1u32, 0i32))
            .await
            .unwrap();
        let view = harness
            .wait_view(|v| {
                v.panels.get(&panel2).is_some_and(|p| {
                    p.rows
                        .iter()
                        .any(|r| matches!(r, Row::Text(t) if t.contains("unavailable")))
                })
            })
            .await;
        assert_eq!(view.panels[&panel2].title, "More Level");
        assert!(
            view.panels.get(&panel1).is_some_and(|p| {
                p.rows
                    .iter()
                    .any(|r| matches!(r, Row::Text(t) if t.contains("unavailable")))
            }),
            "removed parent failure was not propagated to visible descendant"
        );
        harness.shutdown().await;
    }

    async fn explicit_path_ghost_scenario() {
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.Ghost.Id".to_string(),
            title: "Ghost Tray".to_string(),
            icon_name: "ghost-icon".to_string(),
            item_is_menu: false,
            menu: None,
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = zbus::connection::Builder::session()
            .unwrap()
            .serve_at(
                "/StatusNotifierItem",
                FakeSni {
                    state,
                    calls,
                    hang_activate: false,
                },
            )
            .unwrap()
            .name("org.example.GhostA")
            .unwrap()
            .build()
            .await
            .unwrap();
        let mut harness = Harness::start();
        let unique = fake.unique_name().unwrap().to_string();
        let path_display = format!("{unique}/StatusNotifierItem");
        register_item(&fake, "org.example.GhostA").await;
        harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Ghost Tray"))
            .await;
        let client = Connection::session().await.unwrap();
        register_item(&fake, "/StatusNotifierItem").await;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let items = watcher_registered_items(&client).await;
            if !items.iter().any(|d| d == &path_display) {
                assert!(
                    items.iter().any(|d| d.contains("org.example.GhostA")),
                    "explicit service display missing: {items:?}"
                );
                break;
            }
            if Instant::now() >= deadline {
                panic!("redundant explicit path display was not removed: {items:?}");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        fake.release_name("org.example.GhostA").await.unwrap();
        harness
            .wait_view(|v| !tray_items(v).iter().any(|i| i.text == "Ghost Tray"))
            .await;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let items = watcher_registered_items(&client).await;
            if items.is_empty() {
                break;
            }
            if Instant::now() >= deadline {
                panic!("ghost watcher entry remained after exit: {items:?}");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        harness.shutdown().await;
    }

    async fn promotion_scenario() {
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.Promote.Id".to_string(),
            title: "Promote Tray".to_string(),
            icon_name: "promote-icon".to_string(),
            item_is_menu: false,
            menu: None,
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 200,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = build_fake_connection(
            "org.example.Promote",
            FakeSni {
                state,
                calls,
                hang_activate: false,
            },
            None,
        )
        .await;
        let unique = fake.unique_name().unwrap().to_string();
        let conn = Connection::session().await.unwrap();
        let shared = Arc::new(Mutex::new(WatcherShared::default()));
        let (event_tx, mut event_rx) = mpsc::channel(MAX_EVENTS);
        let (_stop_tx, stop_rx) = watch::channel(false);
        let (updates_tx, _updates_rx) = watch::channel(Arc::new(View::default()));
        let mut coord = Coordinator::new(
            conn,
            shared,
            event_tx,
            stop_rx,
            updates_tx,
            Settings::default(),
        );
        coord
            .start_registration(unique.clone(), "/StatusNotifierItem".into(), true)
            .await;
        assert_eq!(coord.pending_registrations.len(), 1);
        let pending_id = *coord.pending_registrations.keys().next().unwrap();
        assert!(
            coord.pending_registrations[&pending_id]
                .discovered
                .load(Ordering::Acquire)
        );
        coord
            .start_registration(unique.clone(), "/StatusNotifierItem".into(), false)
            .await;
        assert_eq!(coord.pending_registrations.len(), 1);
        assert!(
            !coord
                .pending_registrations
                .values()
                .next()
                .unwrap()
                .discovered
                .load(Ordering::Acquire),
            "explicit registration did not promote in-flight discovery"
        );
        let event = timeout(Duration::from_secs(3), event_rx.recv())
            .await
            .expect("initial load event timed out")
            .expect("event channel closed");
        match event {
            SessEvent::InitialLoaded {
                discovered, result, ..
            } => {
                assert!(result.is_ok(), "promoted registration fetch failed");
                assert!(
                    !discovered,
                    "promoted registration completed with discovered status"
                );
            }
            _ => panic!("unexpected event"),
        }
        drop(coord);
        drop(_stop_tx);

        // Hold a completion whose event snapshotted discovered=true, promote the
        // pending flag afterwards, then apply the stale event.
        let conn2 = Connection::session().await.unwrap();
        let shared2 = Arc::new(Mutex::new(WatcherShared::default()));
        let (event_tx2, _event_rx2) = mpsc::channel(MAX_EVENTS);
        let (_stop_tx2, stop_rx2) = watch::channel(false);
        let (updates_tx2, _updates_rx2) = watch::channel(Arc::new(View::default()));
        let mut coord2 = Coordinator::new(
            conn2,
            shared2,
            event_tx2,
            stop_rx2,
            updates_tx2,
            Settings::default(),
        );
        let flag = Arc::new(AtomicBool::new(true));
        let abort = coord2.tasks.spawn(async {});
        let display = format!("{unique}/StatusNotifierItem");
        coord2.pending_registrations.insert(
            99,
            PendingRegistration {
                abort,
                sender: unique.clone(),
                bus: unique.clone(),
                display: display.clone(),
                discovered: flag.clone(),
            },
        );
        let held = SessEvent::InitialLoaded {
            request_key: 99,
            owner: unique.clone(),
            dest: unique,
            service_name: None,
            path: "/StatusNotifierItem".into(),
            display,
            discovered: true,
            result: Ok(FetchedProps {
                iface: SNI_KDE.into(),
                props: wire::SniProps {
                    id: Some("org.example.Promote.Id".into()),
                    title: Some("Promote Tray".into()),
                    ..Default::default()
                },
            }),
        };
        flag.store(false, Ordering::Release);
        coord2.handle_event(held).await;
        let rec = coord2
            .items
            .values()
            .next()
            .expect("held promoted completion was not admitted");
        assert!(
            !rec.discovered,
            "stale discovered snapshot overrode promoted pending status"
        );
    }

    async fn menu_event_rendered_stamp_scenario() {
        let mut harness = Harness::start();
        let client = Connection::session().await.unwrap();
        let calls_old = Arc::new(Mutex::new(FakeCalls::default()));
        let calls_new = Arc::new(Mutex::new(FakeCalls::default()));
        let sni_state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.Stamp.Id".to_string(),
            title: "Stamp Tray".to_string(),
            icon_name: "stamp-icon".to_string(),
            item_is_menu: false,
            menu: Some("/MenuBar".to_string()),
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = zbus::connection::Builder::session()
            .unwrap()
            .serve_at(
                "/StatusNotifierItem",
                FakeSni {
                    state: sni_state.clone(),
                    calls: calls_old.clone(),
                    hang_activate: false,
                },
            )
            .unwrap()
            .serve_at(
                "/MenuBar",
                FakeMenu {
                    state: Arc::new(Mutex::new(FakeMenuState::default())),
                    calls: calls_old.clone(),
                    hang_about_submenu: false,
                    hang_submenu_layout: false,
                    layout_delay_ms: 0,
                    two_level: false,
                },
            )
            .unwrap()
            .serve_at(
                "/MenuBar2",
                FakeMenu {
                    state: Arc::new(Mutex::new(FakeMenuState::default())),
                    calls: calls_new.clone(),
                    hang_about_submenu: false,
                    hang_submenu_layout: false,
                    layout_delay_ms: 0,
                    two_level: false,
                },
            )
            .unwrap()
            .build()
            .await
            .unwrap();
        register_item(&client, "org.example.Stamp").await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Stamp Tray"))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Stamp Tray")
            .unwrap();
        let (panel_id, open_cmd) = match &item.right {
            Action::Open(pid, cmd) => (pid.clone(), cmd.clone()),
            _ => panic!("expected menu Open"),
        };
        let view = harness
            .wait_view(|v| {
                v.panels.get(&panel_id).is_some_and(|p| {
                    p.rows.iter().any(|r| {
                        matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text.contains("Dark Mode")))
                    })
                })
            })
            .await;
        let dark = find_button_contains(&view.panels[&panel_id].rows, "Dark Mode");
        let click_cmd = send_command_from(dark);

        sni_state.lock().unwrap().menu = Some("/MenuBar2".to_string());
        let emitter = SignalEmitter::new(&fake, "/StatusNotifierItem").unwrap();
        emitter.emit(SNI_KDE, "NewMenu", &()).await.unwrap();
        wait_until(
            || calls_new.lock().unwrap().get_layout_parents.contains(&0),
            "replacement menu path layout",
        )
        .await;
        let new_layout_calls = calls_new.lock().unwrap().get_layout_parents.len();
        harness.send(click_cmd).await;
        harness.send(open_cmd).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert!(
            calls_old.lock().unwrap().events.is_empty(),
            "stale stamped click reached old menu"
        );
        assert!(
            calls_new.lock().unwrap().events.is_empty(),
            "stale stamped click reached replacement menu"
        );
        assert_eq!(
            calls_new.lock().unwrap().get_layout_parents.len(),
            new_layout_calls,
            "stale stamped menu-open triggered layout after replacement"
        );
        harness.shutdown().await;
    }

    async fn two_level_parent_update_scenario() {
        let (mut harness, fake, calls, menu_state, _panel0, panel1, panel2) =
            start_two_level("org.example.LevelUpdate", "Level Update").await;
        let before31 = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|p| **p == 31)
            .count();
        menu_state.lock().unwrap().revision = 1;
        let emitter = SignalEmitter::new(&fake, "/MenuBar").unwrap();
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(1u32, 3i32))
            .await
            .unwrap();
        let view = harness
            .wait_view(|v| {
                let reloaded = calls
                    .lock()
                    .unwrap()
                    .get_layout_parents
                    .iter()
                    .filter(|p| **p == 31)
                    .count()
                    > before31;
                reloaded
                    && v.panels.get(&panel2).is_some_and(|p| {
                        p.rows.iter().any(|r| {
                            matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "Deep action"))
                        })
                    })
            })
            .await;
        assert!(view.panels.get(&panel1).is_some_and(|p| {
            p.rows.iter().any(|r| {
                matches!(r, Row::Buttons(items) if items.iter().any(|i| i.text == "More Level \u{203a}"))
            })
        }));
        assert_eq!(view.panels[&panel2].title, "More Level");
        harness.shutdown().await;
    }

    async fn explicit_path_ghost_failed_fetch_scenario() {
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let state = Arc::new(Mutex::new(FakeSniState {
            id: "org.example.GhostFail.Id".to_string(),
            title: "Ghost Fail Tray".to_string(),
            icon_name: "ghost-fail-icon".to_string(),
            item_is_menu: false,
            menu: None,
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = zbus::connection::Builder::session()
            .unwrap()
            .serve_at(
                "/StatusNotifierItem",
                FakeSni {
                    state: state.clone(),
                    calls,
                    hang_activate: false,
                },
            )
            .unwrap()
            .name("org.example.GhostFailA")
            .unwrap()
            .build()
            .await
            .unwrap();
        let mut harness = Harness::start();
        let unique = fake.unique_name().unwrap().to_string();
        let path_display = format!("{unique}/StatusNotifierItem");
        register_item(&fake, "org.example.GhostFailA").await;
        harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Ghost Fail Tray"))
            .await;
        let client = Connection::session().await.unwrap();
        state.lock().unwrap().fail_get_all = true;
        register_item(&fake, "/StatusNotifierItem").await;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let items = watcher_registered_items(&client).await;
            if !items.iter().any(|d| d == &path_display) {
                assert!(
                    items.iter().any(|d| d.contains("org.example.GhostFailA")),
                    "explicit service display missing: {items:?}"
                );
                break;
            }
            if Instant::now() >= deadline {
                panic!("failed duplicate registration left ghost display: {items:?}");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        fake.release_name("org.example.GhostFailA").await.unwrap();
        harness
            .wait_view(|v| !tray_items(v).iter().any(|i| i.text == "Ghost Fail Tray"))
            .await;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let items = watcher_registered_items(&client).await;
            if items.is_empty() {
                break;
            }
            if Instant::now() >= deadline {
                panic!("ghost watcher entry remained after failed fetch exit: {items:?}");
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        harness.shutdown().await;
    }

    #[derive(Clone, Default)]
    struct FakeChurnMenuState {
        revision: u32,
        network_id: i32,
        available_id: i32,
        vpn_id: i32,
        unrelated_id: i32,
        unrelated_action_id: i32,
        entries: Vec<(i32, String)>,
        omit_available: bool,
        ambiguous_available: bool,
        lazy_available: bool,
        layout_delay_ms: u64,
        loaded: HashSet<i32>,
    }

    #[derive(Clone)]
    struct FakeChurnMenu {
        state: Arc<Mutex<FakeChurnMenuState>>,
        calls: Arc<Mutex<FakeCalls>>,
    }

    fn churn_available_children(state: &FakeChurnMenuState) -> Vec<OwnedValue> {
        state
            .entries
            .iter()
            .map(|(id, label)| menu_child(*id, label, true, &[]))
            .collect()
    }

    fn churn_networks_children(state: &FakeChurnMenuState) -> Vec<OwnedValue> {
        let mut children = Vec::new();
        if !state.omit_available {
            let include_children =
                !state.lazy_available || state.loaded.contains(&state.available_id);
            let available_children = if include_children {
                churn_available_children(state)
            } else {
                Vec::new()
            };
            children.push(make_entry(
                state.available_id,
                &[
                    ("label", ov_str("Available networks")),
                    ("enabled", ov_bool(true)),
                    ("children-display", ov_str("submenu")),
                ],
                available_children,
            ));
        }
        if state.ambiguous_available {
            let duplicate_id = state.available_id.saturating_add(500_000);
            children.push(make_entry(
                duplicate_id,
                &[
                    ("label", ov_str("Available networks")),
                    ("enabled", ov_bool(true)),
                    ("children-display", ov_str("submenu")),
                ],
                vec![menu_child(
                    duplicate_id.saturating_add(1),
                    "Duplicate action",
                    true,
                    &[],
                )],
            ));
        }
        if state.unrelated_id != 0 {
            let action_id = if state.unrelated_action_id != 0 {
                state.unrelated_action_id
            } else {
                state.unrelated_id.saturating_add(500_000)
            };
            children.push(make_entry(
                state.unrelated_id,
                &[
                    ("label", ov_str("Reserved networks")),
                    ("enabled", ov_bool(true)),
                    ("children-display", ov_str("submenu")),
                ],
                vec![menu_child(action_id, "Reserved action", true, &[])],
            ));
        }
        children
    }

    fn churn_networks_node(state: &FakeChurnMenuState) -> OwnedValue {
        make_entry(
            state.network_id,
            &[
                ("label", ov_str("Networks")),
                ("enabled", ov_bool(true)),
                ("children-display", ov_str("submenu")),
            ],
            churn_networks_children(state),
        )
    }

    fn churn_root_entries(state: &FakeChurnMenuState) -> Vec<OwnedValue> {
        vec![
            churn_networks_node(state),
            make_entry(
                state.vpn_id,
                &[
                    ("label", ov_str("VPN Connections")),
                    ("enabled", ov_bool(true)),
                    ("children-display", ov_str("submenu")),
                ],
                Vec::new(),
            ),
        ]
    }

    #[zbus::interface(name = "com.canonical.dbusmenu")]
    impl FakeChurnMenu {
        #[zbus(property)]
        fn version(&self) -> u32 {
            3
        }

        #[zbus(property)]
        fn text_direction(&self) -> String {
            "ltr".to_string()
        }

        #[zbus(property)]
        fn status(&self) -> String {
            "normal".to_string()
        }

        async fn about_to_show(&self, id: i32) -> bool {
            self.calls.lock().unwrap().about_to_show.push(id);
            self.state.lock().unwrap().loaded.insert(id);
            false
        }

        async fn get_layout(
            &self,
            parent_id: i32,
            _recursion_depth: i32,
            _property_names: Vec<String>,
        ) -> (u32, LayoutEntry) {
            self.calls
                .lock()
                .unwrap()
                .get_layout_parents
                .push(parent_id);
            let state = self.state.lock().unwrap().clone();
            if state.layout_delay_ms > 0 {
                tokio::time::sleep(Duration::from_millis(state.layout_delay_ms)).await;
            }
            if parent_id == 0 {
                return (
                    state.revision,
                    (0, HashMap::new(), churn_root_entries(&state)),
                );
            }
            if parent_id == state.network_id {
                let mut props = HashMap::new();
                props.insert("label".to_string(), ov_str("Networks"));
                props.insert("enabled".to_string(), ov_bool(true));
                props.insert("children-display".to_string(), ov_str("submenu"));
                return (
                    state.revision,
                    (state.network_id, props, churn_networks_children(&state)),
                );
            }
            if parent_id == state.available_id {
                let mut props = HashMap::new();
                props.insert("label".to_string(), ov_str("Available networks"));
                props.insert("enabled".to_string(), ov_bool(true));
                props.insert("children-display".to_string(), ov_str("submenu"));
                let children = if !state.lazy_available || state.loaded.contains(&parent_id) {
                    churn_available_children(&state)
                } else {
                    Vec::new()
                };
                return (state.revision, (parent_id, props, children));
            }
            if state.ambiguous_available && parent_id == state.available_id.saturating_add(500_000)
            {
                let mut props = HashMap::new();
                props.insert("label".to_string(), ov_str("Available networks"));
                props.insert("enabled".to_string(), ov_bool(true));
                props.insert("children-display".to_string(), ov_str("submenu"));
                return (
                    state.revision,
                    (
                        parent_id,
                        props,
                        vec![menu_child(
                            parent_id.saturating_add(1),
                            "Duplicate action",
                            true,
                            &[],
                        )],
                    ),
                );
            }
            if state.unrelated_id != 0 && parent_id == state.unrelated_id {
                let action_id = if state.unrelated_action_id != 0 {
                    state.unrelated_action_id
                } else {
                    state.unrelated_id.saturating_add(500_000)
                };
                let mut props = HashMap::new();
                props.insert("label".to_string(), ov_str("Reserved networks"));
                props.insert("enabled".to_string(), ov_bool(true));
                props.insert("children-display".to_string(), ov_str("submenu"));
                return (
                    state.revision,
                    (
                        parent_id,
                        props,
                        vec![menu_child(action_id, "Reserved action", true, &[])],
                    ),
                );
            }
            if parent_id == state.vpn_id {
                let mut props = HashMap::new();
                props.insert("label".to_string(), ov_str("VPN Connections"));
                props.insert("enabled".to_string(), ov_bool(true));
                props.insert("children-display".to_string(), ov_str("submenu"));
                return (state.revision, (parent_id, props, Vec::new()));
            }
            (state.revision, (parent_id, HashMap::new(), Vec::new()))
        }

        async fn event(&self, id: i32, event_id: String, _data: OwnedValue, _timestamp: u32) {
            self.calls.lock().unwrap().events.push((id, event_id));
        }
    }

    async fn nm_applet_menu_scenario() {
        let mut harness = Harness::start();
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let menu_state = Arc::new(Mutex::new(FakeNmMenuState::default()));
        let item_path = "/org/ayatana/NotificationItem/nm_applet";
        let menu_path = "/org/ayatana/NotificationItem/nm_applet/Menu";
        let sni_state = Arc::new(Mutex::new(FakeSniState {
            id: "nm-applet".to_string(),
            title: "nm-applet".to_string(),
            icon_name: "network-wireless".to_string(),
            item_is_menu: false,
            menu: Some(menu_path.to_string()),
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = zbus::connection::Builder::session()
            .unwrap()
            .serve_at(
                item_path,
                FakeSni {
                    state: sni_state,
                    calls: calls.clone(),
                    hang_activate: false,
                },
            )
            .unwrap()
            .serve_at(
                menu_path,
                FakeNmMenu {
                    state: menu_state,
                    calls: calls.clone(),
                },
            )
            .unwrap()
            .name("org.example.nm_applet")
            .unwrap()
            .build()
            .await
            .unwrap();
        register_item(&fake, item_path).await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "nm-applet"))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "nm-applet")
            .unwrap();
        assert_eq!(view.network_applet_id.as_deref(), Some(item.id.as_str()));
        assert!(matches!(&item.left, Action::Send(cmd) if cmd.verb == "activate"));
        let (root_panel, open_cmd) = match &item.right {
            Action::Open(panel, cmd) => (panel.clone(), cmd.clone()),
            _ => panic!("nm-applet right click must open the local menu"),
        };
        assert!(root_panel.starts_with("tray-menu-"));
        assert!(view.panels.contains_key(&root_panel));
        let view = harness
            .wait_view(|v| {
                v.panels.get(&root_panel).is_some_and(|panel| {
                    panel.rows.iter().any(|row| {
                        matches!(row, Row::Buttons(items) if items.iter().any(|item| item.text == "Edit Connections..."))
                    })
                })
            })
            .await;
        assert_eq!(view.network_applet_id.as_deref(), Some(item.id.as_str()));
        assert!(
            view.panels
                .get(&root_panel)
                .is_some_and(|panel| panel.title == "nm-applet")
        );
        let root = &view.panels[&root_panel];
        assert_eq!(root.title, "nm-applet");
        for row in &root.rows {
            if let Row::Buttons(items) = row {
                assert_eq!(items.len(), 1, "menu rows must be single-item buttons");
            }
        }
        let wired = find_button(&root.rows, "Wired");
        assert!(matches!(wired.left, Action::None));
        assert!(!root.rows.iter().any(|row| {
            matches!(row, Row::Buttons(items) if items.iter().any(|item| item.text.contains("Hidden network")))
        }));
        assert_eq!(
            root.rows
                .iter()
                .filter(|row| matches!(row, Row::Separator))
                .count(),
            4
        );
        let checked = find_button(&root.rows, "\u{2713} Wi-Fi: Home");
        assert!(matches!(checked.indicator, Some(Indicator::On)));
        let unchecked = find_button(&root.rows, "\u{25a1} Enable Wi-Fi");
        assert!(matches!(unchecked.indicator, Some(Indicator::Off)));
        assert!(matches!(
            find_button(&root.rows, "\u{25cf} Home").indicator,
            Some(Indicator::On)
        ));
        assert!(matches!(
            find_button(&root.rows, "\u{25cb} Cafe").indicator,
            Some(Indicator::Off)
        ));
        let more = find_button(&root.rows, "More networks \u{203a}");
        let (child_panel, child_cmd) = match &more.left {
            Action::Open(panel, cmd) => (panel.clone(), cmd.clone()),
            _ => panic!("More networks must open a submenu panel"),
        };
        assert!(view.panels.get(&child_panel).is_some_and(|panel| {
            matches!(&panel.rows[0], Row::Buttons(items) if items.iter().any(|item| item.text.contains("Back")))
        }));
        let edit = find_button(&root.rows, "Edit Connections...");
        assert!(
            matches!(&edit.left, Action::Send(cmd) if cmd.value == 19 && cmd.verb == "menu-click")
        );

        let (root_layouts_before, root_about_before) = {
            let c = calls.lock().unwrap();
            (
                c.get_layout_parents.iter().filter(|id| **id == 0).count(),
                c.about_to_show.iter().filter(|id| **id == 0).count(),
            )
        };
        harness.send(open_cmd).await;
        wait_until(
            || {
                let c = calls.lock().unwrap();
                c.get_layout_parents.iter().filter(|id| **id == 0).count() > root_layouts_before
                    && c.about_to_show.iter().filter(|id| **id == 0).count() > root_about_before
            },
            "nm-applet root AboutToShow/GetLayout",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        harness.send(child_cmd).await;
        let view = harness
            .wait_view(|v| {
                v.panels.get(&child_panel).is_some_and(|panel| {
                    panel.rows.iter().any(|row| {
                        matches!(row, Row::Buttons(items) if items.iter().any(|item| item.text == "\u{25cb} Guest"))
                    })
                })
            })
            .await;
        {
            let c = calls.lock().unwrap();
            assert!(c.about_to_show.contains(&9));
            assert!(c.get_layout_parents.contains(&9));
        }
        let child = &view.panels[&child_panel];
        let back = find_button_contains(&child.rows, "Back");
        let back_cmd = match &back.left {
            Action::Open(panel, cmd) => {
                assert_eq!(panel, &root_panel);
                assert_eq!(cmd.verb, "menu-open");
                assert_eq!(cmd.value, 0);
                cmd.clone()
            }
            _ => panic!("back row must navigate to the parent menu"),
        };
        assert!(matches!(
            find_button(&child.rows, "\u{25cf} Office").indicator,
            Some(Indicator::On)
        ));
        assert!(view.panels.contains_key(&format!("{root_panel}-9_903")));
        let (back_layouts_before, back_about_before) = {
            let c = calls.lock().unwrap();
            (
                c.get_layout_parents.iter().filter(|id| **id == 0).count(),
                c.about_to_show.iter().filter(|id| **id == 0).count(),
            )
        };
        harness.send(back_cmd).await;
        wait_until(
            || {
                let c = calls.lock().unwrap();
                c.get_layout_parents.iter().filter(|id| **id == 0).count() > back_layouts_before
                    && c.about_to_show.iter().filter(|id| **id == 0).count() > back_about_before
            },
            "nm-applet root AboutToShow/GetLayout after Back",
        )
        .await;
        let view = harness.updates_rx.borrow().clone();
        let edit = find_button(&view.panels[&root_panel].rows, "Edit Connections...");
        let click_cmd = send_command_from(edit);
        assert_eq!(click_cmd.value, 19);
        harness.send(click_cmd).await;
        wait_until(
            || {
                calls
                    .lock()
                    .unwrap()
                    .events
                    .contains(&(19, "clicked".to_string()))
            },
            "nm-applet Edit Connections Event",
        )
        .await;
        let before = {
            let c = calls.lock().unwrap();
            (c.get_layout_parents.len(), c.about_to_show.len())
        };
        tokio::time::sleep(Duration::from_millis(120)).await;
        let after = {
            let c = calls.lock().unwrap();
            (c.get_layout_parents.len(), c.about_to_show.len())
        };
        assert_eq!(
            before, after,
            "tray menu must not poll or refresh endlessly"
        );
        harness.shutdown().await;
        let _ = fake;
    }

    async fn nm_applet_id_churn_scenario() {
        let mut harness = Harness::start();
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let menu_state = Arc::new(Mutex::new(FakeChurnMenuState {
            revision: 1,
            network_id: 100,
            available_id: 8413,
            vpn_id: 8424,
            entries: vec![
                (9001, "HomeNet".to_string()),
                (9002, "CafeNet".to_string()),
                (9003, "GuestNet".to_string()),
            ],
            ..Default::default()
        }));
        let item_path = "/org/ayatana/NotificationItem/nm_churn";
        let menu_path = "/org/ayatana/NotificationItem/nm_churn/Menu";
        let sni_state = Arc::new(Mutex::new(FakeSniState {
            id: "nm-applet".to_string(),
            title: "nm-applet".to_string(),
            icon_name: "network-wireless".to_string(),
            item_is_menu: false,
            menu: Some(menu_path.to_string()),
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = zbus::connection::Builder::session()
            .unwrap()
            .serve_at(
                item_path,
                FakeSni {
                    state: sni_state,
                    calls: calls.clone(),
                    hang_activate: false,
                },
            )
            .unwrap()
            .serve_at(
                menu_path,
                FakeChurnMenu {
                    state: menu_state.clone(),
                    calls: calls.clone(),
                },
            )
            .unwrap()
            .name("org.example.nm_churn")
            .unwrap()
            .build()
            .await
            .unwrap();
        register_item(&fake, item_path).await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "nm-applet"))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "nm-applet")
            .unwrap();
        let (root_panel, open_root_cmd) = match &item.right {
            Action::Open(panel, cmd) => (panel.clone(), cmd.clone()),
            _ => panic!("nm-applet right click must open the local menu"),
        };
        let view = harness
            .wait_view(|v| {
                v.panels.get(&root_panel).is_some_and(|panel| {
                    panel.rows.iter().any(|row| {
                        matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text.contains("Networks")))
                    })
                })
            })
            .await;
        assert!(view.panels[&root_panel].rows.iter().any(|row| {
            matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text.contains("VPN Connections")))
        }));
        let root_layouts_before = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|id| **id == 0)
            .count();
        harness.send(open_root_cmd).await;
        wait_until(
            || {
                calls
                    .lock()
                    .unwrap()
                    .get_layout_parents
                    .iter()
                    .filter(|id| **id == 0)
                    .count()
                    > root_layouts_before
            },
            "nm-applet root refresh",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        let view = harness.updates_rx.borrow().clone();
        let networks_button = find_button_contains(&view.panels[&root_panel].rows, "Networks");
        let (networks_panel, open_networks_cmd) = match &networks_button.left {
            Action::Open(panel, cmd) => (panel.clone(), cmd.clone()),
            _ => panic!("Networks must open a submenu panel"),
        };
        assert_eq!(networks_panel, format!("{root_panel}-100"));
        harness.send(open_networks_cmd).await;
        let view = harness
            .wait_view(|v| {
                v.panels.get(&networks_panel).is_some_and(|panel| {
                    panel.rows.iter().any(|row| {
                        matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text.contains("Available networks")))
                    })
                })
            })
            .await;
        let available_button =
            find_button_contains(&view.panels[&networks_panel].rows, "Available networks");
        let (active_panel, open_available_cmd) = match &available_button.left {
            Action::Open(panel, cmd) => (panel.clone(), cmd.clone()),
            _ => panic!("Available networks must open a submenu panel"),
        };
        assert_eq!(active_panel, format!("{root_panel}-100_8413"));
        harness.send(open_available_cmd.clone()).await;
        let view = harness
            .wait_view(|v| {
                v.panels.get(&active_panel).is_some_and(|panel| {
                    ["HomeNet", "CafeNet", "GuestNet"].iter().all(|label| {
                        panel.rows.iter().any(|row| {
                            matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text == *label))
                        })
                    })
                })
            })
            .await;
        assert_eq!(view.panels[&active_panel].title, "Available networks");
        let old_home_click =
            send_command_from(find_button(&view.panels[&active_panel].rows, "HomeNet"));
        let old_back = match &find_button_contains(&view.panels[&active_panel].rows, "Back").left {
            Action::Open(panel, cmd) => {
                assert_eq!(panel, &networks_panel);
                assert_eq!(cmd.verb, "menu-open");
                assert_eq!(cmd.value, 100);
                cmd.clone()
            }
            _ => panic!("Back must open the parent panel"),
        };

        // Whole-tree numeric id churn with lazy reload, plus an unrelated
        // sibling reusing both the old submenu id and an old leaf id.
        {
            let mut state = menu_state.lock().unwrap();
            state.revision = 2;
            state.network_id = 200;
            state.available_id = 8460;
            state.vpn_id = 8470;
            state.unrelated_id = 8413;
            state.unrelated_action_id = 9001;
            state.entries = vec![(9101, "Office".to_string()), (9102, "GuestNew".to_string())];
            state.lazy_available = true;
            state.layout_delay_ms = 150;
        }
        let emitter = SignalEmitter::new(&fake, menu_path).unwrap();
        let root_layouts_before = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|id| **id == 0)
            .count();
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(2u32, 8460i32))
            .await
            .unwrap();
        wait_until(
            || {
                calls
                    .lock()
                    .unwrap()
                    .get_layout_parents
                    .iter()
                    .filter(|id| **id == 0)
                    .count()
                    > root_layouts_before
            },
            "unknown-parent root refresh",
        )
        .await;
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(2u32, 8460i32))
            .await
            .unwrap();
        let view = harness
            .wait_view(|v| {
                v.panels.get(&active_panel).is_some_and(|panel| {
                    ["Office", "GuestNew"].iter().all(|label| {
                        panel.rows.iter().any(|row| {
                            matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text == *label))
                        })
                    })
                })
            })
            .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .get_layout_parents
                .iter()
                .filter(|id| **id == 0)
                .count(),
            root_layouts_before + 1,
            "identical unknown-parent signals restarted the in-flight root refresh"
        );
        assert_eq!(view.panels[&active_panel].title, "Available networks");
        assert!(!view.panels[&active_panel].rows.iter().any(|row| {
            matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text == "HomeNet"))
        }));
        let reserved =
            find_button_contains(&view.panels[&networks_panel].rows, "Reserved networks");
        let reserved_panel = match &reserved.left {
            Action::Open(panel, _) => panel.clone(),
            _ => panic!("Reserved networks must open its own panel"),
        };
        assert_ne!(reserved_panel, active_panel);
        assert_eq!(reserved_panel, format!("{root_panel}-100_x8413"));
        assert!(view.panels.contains_key(&reserved_panel));

        harness.send(old_home_click).await;
        harness.send(open_available_cmd).await;
        harness.send(old_back).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(
            calls.lock().unwrap().events.is_empty(),
            "stale pre-churn actions were dispatched or retargeted"
        );
        let view = harness.updates_rx.borrow().clone();
        assert_eq!(view.panels[&active_panel].title, "Available networks");
        assert!(view.panels[&active_panel].rows.iter().any(|row| {
            matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text == "Office"))
        }));
        let office_click =
            send_command_from(find_button(&view.panels[&active_panel].rows, "Office"));
        harness.send(office_click).await;
        wait_until(
            || {
                calls
                    .lock()
                    .unwrap()
                    .events
                    .contains(&(9101, "clicked".to_string()))
            },
            "new action after first churn",
        )
        .await;

        // Second replacement must keep the same panel key and reject the
        // previous generation even though its leaf id is reused below.
        let view = harness.updates_rx.borrow().clone();
        let old_office_click =
            send_command_from(find_button(&view.panels[&active_panel].rows, "Office"));
        {
            let mut state = menu_state.lock().unwrap();
            state.revision = 3;
            state.network_id = 300;
            state.available_id = 8461;
            state.vpn_id = 8480;
            state.unrelated_id = 8413;
            state.unrelated_action_id = 9101;
            state.entries = vec![(9201, "Lab".to_string()), (9202, "Campus".to_string())];
            state.lazy_available = true;
            state.layout_delay_ms = 0;
        }
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(3u32, 0i32))
            .await
            .unwrap();
        let view = harness
            .wait_view(|v| {
                v.panels.get(&active_panel).is_some_and(|panel| {
                    ["Lab", "Campus"].iter().all(|label| {
                        panel.rows.iter().any(|row| {
                            matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text == *label))
                        })
                    })
                })
            })
            .await;
        assert_eq!(view.panels[&active_panel].title, "Available networks");
        assert!(view.panels.contains_key(&reserved_panel));
        harness.send(old_office_click).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .events
                .iter()
                .filter(|(id, _)| *id == 9101)
                .count(),
            1,
            "stale action from the previous generation was retargeted"
        );
        let lab_click = send_command_from(find_button(&view.panels[&active_panel].rows, "Lab"));
        harness.send(lab_click).await;
        wait_until(
            || {
                calls
                    .lock()
                    .unwrap()
                    .events
                    .contains(&(9201, "clicked".to_string()))
            },
            "new action after second churn",
        )
        .await;

        // An unrelated root revision must not invalidate actions in the
        // still-open submenu.
        let view = harness.updates_rx.borrow().clone();
        let campus_click =
            send_command_from(find_button(&view.panels[&active_panel].rows, "Campus"));
        let saved_campus_click = campus_click.clone();
        {
            let mut state = menu_state.lock().unwrap();
            state.revision = 4;
            state.vpn_id = 8481;
            state.lazy_available = false;
        }
        let root_layouts_before = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|id| **id == 0)
            .count();
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(4u32, 0i32))
            .await
            .unwrap();
        wait_until(
            || {
                calls
                    .lock()
                    .unwrap()
                    .get_layout_parents
                    .iter()
                    .filter(|id| **id == 0)
                    .count()
                    > root_layouts_before
            },
            "unrelated root refresh",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(80)).await;
        harness.send(campus_click).await;
        wait_until(
            || {
                calls
                    .lock()
                    .unwrap()
                    .events
                    .contains(&(9202, "clicked".to_string()))
            },
            "unchanged active action after unrelated update",
        )
        .await;

        // Brief partial rebuild: the submenu disappears while unrelated
        // visible actions reuse the old submenu and leaf ids, then it comes
        // back ambiguous before resolving to a unique renumbered submenu.
        let view = harness.updates_rx.borrow().clone();
        let old_open_available =
            match &find_button_contains(&view.panels[&networks_panel].rows, "Available networks")
                .left
            {
                Action::Open(_, cmd) => cmd.clone(),
                _ => panic!("Available networks must open a submenu panel"),
            };
        let old_active_back =
            match &find_button_contains(&view.panels[&active_panel].rows, "Back").left {
                Action::Open(_, cmd) => cmd.clone(),
                _ => panic!("Back must open the parent panel"),
            };
        {
            let mut state = menu_state.lock().unwrap();
            state.revision = 5;
            state.omit_available = true;
            state.unrelated_id = 8461;
            state.unrelated_action_id = 9202;
        }
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(5u32, 0i32))
            .await
            .unwrap();
        let view = harness
            .wait_view(|v| {
                v.panels.get(&active_panel).is_some_and(|panel| {
                    panel.rows.iter().any(
                        |row| matches!(row, Row::Text(text) if text == "Submenu no longer listed"),
                    )
                })
            })
            .await;
        {
            let missing_panel = &view.panels[&active_panel];
            assert_eq!(missing_panel.title, "Menu");
            assert!(
                !missing_panel
                    .rows
                    .iter()
                    .any(|row| matches!(row, Row::Text(text) if text.contains("Menu unavailable")))
            );
            assert!(
                !missing_panel
                    .rows
                    .iter()
                    .any(|row| matches!(row, Row::Text(text) if text.contains("Loading")))
            );
            let open_network = find_button(&missing_panel.rows, "Open Network");
            assert!(matches!(&open_network.left, Action::Panel(panel) if panel == "network"));
            assert_eq!(
                missing_panel
                    .rows
                    .iter()
                    .filter(|row| matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text == "Open Network")))
                    .count(),
                1
            );
            for stale in ["Lab", "Campus", "Reserved action"] {
                assert!(!missing_panel.rows.iter().any(|row| {
                    matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text == stale))
                }));
            }
            let special_back = find_button_contains(&missing_panel.rows, "Back");
            match &special_back.left {
                Action::Open(back_panel, cmd) => {
                    assert_eq!(back_panel, &networks_panel);
                    assert_eq!(cmd.verb, "menu-open");
                    assert_eq!(cmd.value, 300);
                }
                _ => panic!("missing submenu Back must open the parent panel"),
            }
        }
        let campus_events_before = calls
            .lock()
            .unwrap()
            .events
            .iter()
            .filter(|(id, _)| *id == 9202)
            .count();
        harness.send(saved_campus_click).await;
        harness.send(old_open_available).await;
        harness.send(old_active_back).await;
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert_eq!(
            calls
                .lock()
                .unwrap()
                .events
                .iter()
                .filter(|(id, _)| *id == 9202)
                .count(),
            campus_events_before,
            "stale action retargeted an unrelated reused leaf id"
        );
        let view = harness.updates_rx.borrow().clone();
        assert_eq!(view.panels[&active_panel].title, "Menu");
        assert!(
            view.panels[&active_panel]
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(text) if text == "Submenu no longer listed"))
        );

        {
            let mut state = menu_state.lock().unwrap();
            state.revision = 6;
            state.omit_available = false;
            state.ambiguous_available = true;
            state.available_id = 8475;
            state.unrelated_id = 0;
            state.unrelated_action_id = 0;
            state.entries = vec![(9401, "ShouldNotAppear".to_string())];
        }
        let root_layouts_before = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|id| **id == 0)
            .count();
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(6u32, 0i32))
            .await
            .unwrap();
        wait_until(
            || {
                calls
                    .lock()
                    .unwrap()
                    .get_layout_parents
                    .iter()
                    .filter(|id| **id == 0)
                    .count()
                    > root_layouts_before
            },
            "ambiguous root refresh",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(120)).await;
        let view = harness.updates_rx.borrow().clone();
        assert!(
            view.panels[&active_panel]
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(text) if text.contains("Menu unavailable"))),
            "ambiguous label match must not retarget the open panel"
        );
        assert!(!view.panels[&active_panel].rows.iter().any(|row| {
            matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text.contains("ShouldNotAppear")))
        }));

        {
            let mut state = menu_state.lock().unwrap();
            state.revision = 7;
            state.vpn_id = 8499;
            state.entries = vec![(9402, "StillHidden".to_string())];
        }
        let root_layouts_before = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|id| **id == 0)
            .count();
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(7u32, 0i32))
            .await
            .unwrap();
        wait_until(
            || {
                calls
                    .lock()
                    .unwrap()
                    .get_layout_parents
                    .iter()
                    .filter(|id| **id == 0)
                    .count()
                    > root_layouts_before
            },
            "unrelated ambiguous root refresh",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(100)).await;
        let view = harness.updates_rx.borrow().clone();
        assert!(
            view.panels[&active_panel]
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(text) if text.contains("Menu unavailable")))
        );
        assert!(!view.panels[&active_panel].rows.iter().any(|row| {
            matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text.contains("StillHidden")))
        }));

        {
            let mut state = menu_state.lock().unwrap();
            state.revision = 8;
            state.network_id = 400;
            state.available_id = 8480;
            state.vpn_id = 8500;
            state.ambiguous_available = false;
            state.lazy_available = true;
            state.entries = vec![(9301, "FinalNet".to_string())];
        }
        emitter
            .emit(DBUSMENU, "LayoutUpdated", &(8u32, 0i32))
            .await
            .unwrap();
        let view = harness
            .wait_view(|v| {
                v.panels.get(&active_panel).is_some_and(|panel| {
                    panel.rows.iter().any(|row| {
                        matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text == "FinalNet"))
                    })
                })
            })
            .await;
        assert_eq!(view.panels[&active_panel].title, "Available networks");
        assert!(
            !view.panels[&active_panel]
                .rows
                .iter()
                .any(|row| matches!(row, Row::Text(text) if text.contains("unavailable")))
        );

        // Back keeps the stable parent key while its command targets the
        // current numeric parent id.
        let reopen_available =
            match &find_button_contains(&view.panels[&networks_panel].rows, "Available networks")
                .left
            {
                Action::Open(panel, cmd) => {
                    assert_eq!(panel, &active_panel);
                    cmd.clone()
                }
                _ => panic!("Available networks must open a submenu panel"),
            };
        let back = find_button_contains(&view.panels[&active_panel].rows, "Back");
        let back_cmd = match &back.left {
            Action::Open(panel, cmd) => {
                assert_eq!(panel, &networks_panel);
                assert_eq!(cmd.verb, "menu-open");
                assert_eq!(cmd.value, 400);
                cmd.clone()
            }
            _ => panic!("Back must open the parent panel"),
        };
        menu_state.lock().unwrap().layout_delay_ms = 200;
        let parent400_layouts_before = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|id| **id == 400)
            .count();
        harness.send(back_cmd.clone()).await;
        wait_until(
            || {
                calls
                    .lock()
                    .unwrap()
                    .get_layout_parents
                    .iter()
                    .filter(|id| **id == 400)
                    .count()
                    > parent400_layouts_before
            },
            "delayed Back parent layout",
        )
        .await;
        let parent8480_layouts_before = calls
            .lock()
            .unwrap()
            .get_layout_parents
            .iter()
            .filter(|id| **id == 8480)
            .count();
        harness.send(reopen_available).await;
        wait_until(
            || {
                calls
                    .lock()
                    .unwrap()
                    .get_layout_parents
                    .iter()
                    .filter(|id| **id == 8480)
                    .count()
                    > parent8480_layouts_before
            },
            "rapid reopen layout",
        )
        .await;
        tokio::time::sleep(Duration::from_millis(320)).await;
        let view = harness.updates_rx.borrow().clone();
        assert!(
            view.panels.contains_key(&active_panel),
            "published logical key disappeared on rapid Back/reopen"
        );
        assert_eq!(view.panels[&active_panel].title, "Available networks");
        assert!(view.panels[&active_panel].rows.iter().any(|row| {
            matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text == "FinalNet"))
        }));
        assert!(!view.panels.contains_key(&format!("{root_panel}-100_8480")));

        menu_state.lock().unwrap().layout_delay_ms = 0;
        harness.send(back_cmd).await;
        let view = harness
            .wait_view(|v| {
                !v.panels.contains_key(&active_panel)
                    && v.panels.get(&networks_panel).is_some_and(|panel| {
                        panel.rows.iter().any(|row| {
                            matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text.contains("Available networks")))
                        })
                    })
            })
            .await;
        let available_after =
            find_button_contains(&view.panels[&networks_panel].rows, "Available networks");
        match &available_after.left {
            Action::Open(panel, cmd) => {
                assert_eq!(panel, &format!("{root_panel}-100_8480"));
                assert_eq!(cmd.verb, "menu-open");
                assert_eq!(cmd.value, 8480);
            }
            _ => panic!("Available networks must open a submenu panel"),
        }
        harness.shutdown().await;
        let _ = fake;
    }

    async fn network_applet_identity_scenario() {
        let mut harness = Harness::start();
        let client = Connection::session().await.unwrap();

        // Exact ID nm-applet without a menu must not expose network_applet_id.
        let _no_menu = build_fake_connection(
            "org.example.NmNoMenu",
            FakeSni {
                state: fake_sni_state("nm-applet", "No Menu NM", None),
                calls: Arc::new(Mutex::new(FakeCalls::default())),
                hang_activate: false,
            },
            None,
        )
        .await;
        // Near miss with a menu and matching title must not be selected.
        let _near = build_fake_connection(
            "org.example.NmNearMiss",
            FakeSni {
                state: fake_sni_state("nm-applet-other", "nm-applet", Some("/MenuBar")),
                calls: Arc::new(Mutex::new(FakeCalls::default())),
                hang_activate: false,
            },
            Some(FakeMenu {
                state: Arc::new(Mutex::new(FakeMenuState::default())),
                calls: Arc::new(Mutex::new(FakeCalls::default())),
                hang_about_submenu: false,
                hang_submenu_layout: false,
                layout_delay_ms: 0,
                two_level: false,
            }),
        )
        .await;
        register_item(&client, "org.example.NmNoMenu").await;
        register_item(&client, "org.example.NmNearMiss").await;
        let view = harness
            .wait_view(|v| {
                let items = tray_items(v);
                items.iter().any(|i| i.text == "No Menu NM")
                    && items.iter().any(|i| i.text == "nm-applet")
            })
            .await;
        assert!(view.network_applet_id.is_none());
        let no_menu = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "No Menu NM")
            .unwrap();
        assert!(matches!(&no_menu.left, Action::Send(cmd) if cmd.verb == "activate"));
        assert!(matches!(&no_menu.right, Action::Send(cmd) if cmd.verb == "context"));
        let near = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "nm-applet")
            .unwrap();
        let near_panel = match &near.right {
            Action::Open(panel, _) => panel.clone(),
            _ => panic!("near-miss item should retain its menu action"),
        };
        assert!(view.panels.contains_key(&near_panel));

        harness.shutdown().await;
    }

    async fn nm_applet_failed_root_recovery_scenario() {
        let mut harness = Harness::start();
        let calls = Arc::new(Mutex::new(FakeCalls::default()));
        let menu_state = Arc::new(Mutex::new(FakeNmMenuState {
            fail_root_layout: true,
            ..Default::default()
        }));
        let item_path = "/org/ayatana/NotificationItem/nm_applet";
        let menu_path = "/org/ayatana/NotificationItem/nm_applet/Menu";
        let sni_state = Arc::new(Mutex::new(FakeSniState {
            id: "nm-applet".to_string(),
            title: "Failed NM".to_string(),
            icon_name: "network-wireless".to_string(),
            item_is_menu: false,
            menu: Some(menu_path.to_string()),
            pixmap: Vec::new(),
            tooltip: (String::new(), String::new()),
            property_delay_ms: 0,
            scroll_delay_ms: 0,
            activate_delay_ms: 0,
            fail_get_all: false,
        }));
        let fake = zbus::connection::Builder::session()
            .unwrap()
            .serve_at(
                item_path,
                FakeSni {
                    state: sni_state,
                    calls: calls.clone(),
                    hang_activate: false,
                },
            )
            .unwrap()
            .serve_at(
                menu_path,
                FakeNmMenu {
                    state: menu_state.clone(),
                    calls: calls.clone(),
                },
            )
            .unwrap()
            .name("org.example.nm_applet_failed")
            .unwrap()
            .build()
            .await
            .unwrap();
        register_item(&fake, item_path).await;
        let view = harness
            .wait_view(|v| tray_items(v).iter().any(|i| i.text == "Failed NM"))
            .await;
        let item = tray_items(&view)
            .into_iter()
            .find(|i| i.text == "Failed NM")
            .unwrap();
        let (root_panel, open_cmd) = match &item.right {
            Action::Open(panel, cmd) => (panel.clone(), cmd.clone()),
            _ => panic!("failed nm-applet should retain its menu action"),
        };
        let view = harness
            .wait_view(|v| {
                v.panels.get(&root_panel).is_some_and(|panel| {
                    panel
                        .rows
                        .iter()
                        .any(|row| matches!(row, Row::Text(t) if t.contains("Menu unavailable")))
                })
            })
            .await;
        assert!(
            view.network_applet_id.is_none(),
            "failed root without a tree must not be selected"
        );
        assert!(
            tray_items(&view).iter().any(|i| i.id == item.id),
            "failed applet tray item must remain for retries"
        );
        assert!(view.panels.contains_key(&root_panel));

        menu_state.lock().unwrap().fail_root_layout = false;
        harness.send(open_cmd).await;
        let view = harness
            .wait_view(|v| {
                v.network_applet_id.as_deref() == Some(item.id.as_str())
                    && v.panels.get(&root_panel).is_some_and(|panel| {
                        panel.rows.iter().any(|row| {
                            matches!(row, Row::Buttons(items) if items.iter().any(|i| i.text == "Edit Connections..."))
                        })
                    })
            })
            .await;
        assert_eq!(view.network_applet_id.as_deref(), Some(item.id.as_str()));
        harness.shutdown().await;
        let _ = fake;
    }

    async fn blueman_visibility_scenario() {
        let mut harness = Harness::start();
        let client = Connection::session().await.unwrap();

        // Hidden exact-ID Blueman applet with a menu (must not render item or panels).
        let hidden_calls = Arc::new(Mutex::new(FakeCalls::default()));
        let _hidden = build_fake_connection(
            "org.example.BluemanHidden",
            FakeSni {
                state: fake_sni_state("blueman", "Server Blueman", Some("/MenuBar")),
                calls: hidden_calls.clone(),
                hang_activate: false,
            },
            Some(FakeMenu {
                state: Arc::new(Mutex::new(FakeMenuState::default())),
                calls: hidden_calls.clone(),
                hang_about_submenu: false,
                hang_submenu_layout: false,
                layout_delay_ms: 0,
                two_level: false,
            }),
        )
        .await;
        register_item(&client, "org.example.BluemanHidden").await;
        wait_until(
            || hidden_calls.lock().unwrap().get_layout_parents.contains(&0),
            "hidden Blueman menu fetch",
        )
        .await;

        // Mixed near misses: ID prefix with menu, and title "blueman" with a
        // different ID and common Bluetooth icon.
        let near_calls = Arc::new(Mutex::new(FakeCalls::default()));
        let _near = build_fake_connection(
            "org.example.NearBlueman",
            FakeSni {
                state: fake_sni_state("blueman-applet", "Near Blueman Applet", Some("/MenuBar")),
                calls: near_calls.clone(),
                hang_activate: false,
            },
            Some(FakeMenu {
                state: Arc::new(Mutex::new(FakeMenuState::default())),
                calls: near_calls.clone(),
                hang_about_submenu: false,
                hang_submenu_layout: false,
                layout_delay_ms: 0,
                two_level: false,
            }),
        )
        .await;
        let _title = build_fake_connection(
            "org.example.TitleBlueman",
            FakeSni {
                state: fake_sni_state("not-blueman", "blueman", None),
                calls: Arc::new(Mutex::new(FakeCalls::default())),
                hang_activate: false,
            },
            None,
        )
        .await;
        register_item(&client, "org.example.NearBlueman").await;
        register_item(&client, "org.example.TitleBlueman").await;

        harness
            .wait_view(|v| {
                let items = tray_items(v);
                items.iter().any(|i| i.text == "Near Blueman Applet")
                    && items.iter().any(|i| i.text == "blueman")
            })
            .await;
        let view = harness.updates_rx.borrow().clone();
        let items = tray_items(&view);
        assert!(!items.iter().any(|i| i.text == "Server Blueman"));
        assert!(items.iter().any(|i| i.text == "Near Blueman Applet"));
        assert!(items.iter().any(|i| i.text == "blueman"));
        let near = items
            .iter()
            .find(|i| i.text == "Near Blueman Applet")
            .unwrap();
        let panel_id = match &near.right {
            Action::Open(pid, _) => pid.clone(),
            _ => panic!("near-miss menu item lost Open action"),
        };
        let activate = match &near.left {
            Action::Send(cmd) => cmd,
            _ => panic!("near-miss item lost activate action"),
        };
        assert_eq!(activate.verb, "activate");
        assert_eq!(activate.target, near.id);
        assert!(view.panels.contains_key(&panel_id));
        assert!(
            view.panels
                .values()
                .all(|panel| panel.title != "Server Blueman")
        );

        let registered = watcher_registered_items(&client).await;
        for display in [
            "org.example.BluemanHidden/StatusNotifierItem",
            "org.example.NearBlueman/StatusNotifierItem",
            "org.example.TitleBlueman/StatusNotifierItem",
        ] {
            assert!(
                registered.iter().any(|d| d == display),
                "watcher registration missing {display}: {registered:?}"
            );
        }
        harness.shutdown().await;
    }

    #[test]
    fn network_applet_identity_matches_only_exact_id_or_missing_id_path() {
        let make = |id: Option<&str>, path: &str, title: &str| {
            let mut rec = ItemRecord::new(
                1,
                format!("owner{path}"),
                ":1.1".into(),
                ":1.1".into(),
                None,
                path.into(),
                format!(":1.1{path}"),
            );
            rec.props.id = id.map(str::to_string);
            rec.props.title = Some(title.to_string());
            rec
        };
        assert!(is_network_applet_item(&make(
            Some("nm-applet"),
            "/StatusNotifierItem",
            "anything"
        )));
        assert!(is_network_applet_item(&make(
            Some("nm-applet"),
            "/org/ayatana/NotificationItem/nm_applet",
            "anything"
        )));
        assert!(is_network_applet_item(&make(
            None,
            "/org/ayatana/NotificationItem/nm_applet",
            "anything"
        )));
        assert!(is_network_applet_item(&make(
            Some(""),
            "/org/ayatana/NotificationItem/nm_applet",
            "anything"
        )));
        for near_miss in [
            make(None, "/StatusNotifierItem", "nm-applet"),
            make(
                Some("nm-applet-other"),
                "/org/ayatana/NotificationItem/nm_applet",
                "nm-applet",
            ),
            make(
                Some("org.nm-applet"),
                "/org/ayatana/NotificationItem/nm_applet",
                "nm-applet",
            ),
            make(
                Some("NM-applet"),
                "/org/ayatana/NotificationItem/nm_applet",
                "nm-applet",
            ),
            make(
                Some(" nm-applet "),
                "/org/ayatana/NotificationItem/nm_applet",
                "nm-applet",
            ),
            make(
                None,
                "/org/ayatana/NotificationItem/nm_applet2",
                "nm-applet",
            ),
            make(Some("network-manager"), "/StatusNotifierItem", "nm-applet"),
        ] {
            assert!(
                !is_network_applet_item(&near_miss),
                "near miss {:?} {:?} selected as nm-applet",
                near_miss.props.id,
                near_miss.path
            );
        }
    }

    #[test]
    fn blueman_visibility_matches_only_exact_id_or_missing_id_path() {
        let make = |id: Option<&str>, path: &str, title: &str| {
            let mut rec = ItemRecord::new(
                1,
                format!("owner{path}"),
                ":1.1".into(),
                ":1.1".into(),
                None,
                path.into(),
                format!(":1.1{path}"),
            );
            rec.props.id = id.map(str::to_string);
            rec.props.title = Some(title.to_string());
            rec.props.menu_path = Some("/MenuBar".into());
            rec
        };
        assert!(is_hidden_tray_item(&make(
            Some("blueman"),
            "/StatusNotifierItem",
            "blueman"
        )));
        assert!(is_hidden_tray_item(&make(
            Some("blueman"),
            "/org/blueman/sni",
            "anything"
        )));
        assert!(is_hidden_tray_item(&make(
            None,
            "/org/blueman/sni",
            "no id"
        )));
        assert!(is_hidden_tray_item(&make(
            Some(""),
            "/org/blueman/sni",
            "empty id"
        )));

        for near_miss in [
            make(None, "/StatusNotifierItem", "blueman"),
            make(Some("blueman-applet"), "/org/blueman/sni", "blueman"),
            make(Some("org.blueman"), "/org/blueman/sni", "blueman"),
            make(Some("Blueman"), "/org/blueman/sni", "blueman"),
            make(Some("blueman "), "/org/blueman/sni", "blueman"),
            make(Some("bluetooth"), "/org/blueman/sni", "blueman"),
            make(None, "/org/blueman/sni2", "blueman"),
            make(Some(""), "/org/blueman/sni2", "blueman"),
        ] {
            assert!(
                !is_hidden_tray_item(&near_miss),
                "near miss {:?} {:?} was hidden",
                near_miss.props.id,
                near_miss.path
            );
        }
    }

    #[test]
    fn pending_menu_placeholder_renders_title_and_loading_row() {
        let rec = ItemRecord::new(
            1,
            "owner/path".into(),
            ":1.1".into(),
            ":1.1".into(),
            None,
            "/StatusNotifierItem".into(),
            ":1.1/StatusNotifierItem".into(),
        );
        let mut panels = BTreeMap::new();
        build_menu_panels(&rec, "Example Tray", &mut panels);
        let panel = panels
            .get(&menu_panel_id(1, &[]))
            .expect("root placeholder panel rendered");
        assert_eq!(panel.title, "Example Tray");
        assert!(
            panel.rows == vec![Row::Text("Loading menu\u{2026}".to_string())],
            "loading row must use the intended ellipsis label"
        );
    }

    #[test]
    fn toggle_markers_distinguish_on_off_and_indeterminate() {
        let toggle = |kind: wire::ToggleType, state: i32| {
            let node = wire::MenuNode {
                id: 1,
                label: Some("Option".into()),
                toggle_type: Some(kind),
                toggle_state: state,
                ..Default::default()
            };
            (render_label(&node), toggle_indicator(&node))
        };
        assert_eq!(
            toggle(wire::ToggleType::Checkmark, 1),
            ("\u{2713} Option".to_string(), Some(Indicator::On))
        );
        assert_eq!(
            toggle(wire::ToggleType::Checkmark, 0),
            ("\u{25a1} Option".to_string(), Some(Indicator::Off))
        );
        assert_eq!(
            toggle(wire::ToggleType::Checkmark, -1),
            ("\u{2212} Option".to_string(), Some(Indicator::Unknown))
        );
        assert_eq!(
            toggle(wire::ToggleType::Radio, 1),
            ("\u{25cf} Option".to_string(), Some(Indicator::On))
        );
        assert_eq!(
            toggle(wire::ToggleType::Radio, 0),
            ("\u{25cb} Option".to_string(), Some(Indicator::Off))
        );
        assert_eq!(
            toggle(wire::ToggleType::Radio, -1),
            ("\u{2212} Option".to_string(), Some(Indicator::Unknown))
        );
    }

    #[test]
    fn loaded_empty_and_all_hidden_menus_show_no_items_placeholder() {
        let make_record = |children: Vec<wire::MenuNode>| {
            let mut rec = ItemRecord::new(
                1,
                "owner/path".into(),
                ":1.1".into(),
                ":1.1".into(),
                None,
                "/StatusNotifierItem".into(),
                ":1.1/StatusNotifierItem".into(),
            );
            rec.props.id = Some("empty-menu".into());
            rec.props.title = Some("Empty Tray".into());
            rec.props.menu_path = Some("/Menu".into());
            rec.menu_tree = Some(wire::MenuTree {
                revision: 1,
                root: wire::MenuNode {
                    id: 0,
                    children,
                    ..Default::default()
                },
            });
            rec.menu_generation = 1;
            rec
        };

        // Successful GetLayout with no root children.
        let rec = make_record(Vec::new());
        let mut panels = BTreeMap::new();
        build_menu_panels(&rec, "Empty Tray", &mut panels);
        let root = panels.get(&menu_panel_id(1, &[])).unwrap();
        assert_eq!(root.title, "Empty Tray");
        assert!(
            root.rows == vec![Row::Text("No menu items".to_string())],
            "empty loaded root must render explicit no-items row"
        );

        // Successful GetLayout whose root children are all hidden.
        let rec = make_record(vec![
            wire::MenuNode {
                id: 1,
                label: Some("Hidden item".into()),
                visible: false,
                ..Default::default()
            },
            wire::MenuNode {
                id: 2,
                is_separator: true,
                visible: false,
                ..Default::default()
            },
        ]);
        let mut panels = BTreeMap::new();
        build_menu_panels(&rec, "Empty Tray", &mut panels);
        let root = panels.get(&menu_panel_id(1, &[])).unwrap();
        assert!(
            root.rows == vec![Row::Text("No menu items".to_string())],
            "all-hidden loaded root must render explicit no-items row"
        );

        // Existing pending and failed placeholders remain distinct.
        let mut rec = make_record(Vec::new());
        rec.menu_tree = None;
        let mut panels = BTreeMap::new();
        build_menu_panels(&rec, "Empty Tray", &mut panels);
        assert!(
            panels[&menu_panel_id(1, &[])].rows
                == vec![Row::Text("Loading menu\u{2026}".to_string())]
        );
        rec.menu_failed = true;
        let mut panels = BTreeMap::new();
        build_menu_panels(&rec, "Empty Tray", &mut panels);
        assert!(
            panels[&menu_panel_id(1, &[])].rows == vec![Row::Text("Menu unavailable".to_string())]
        );
    }

    #[test]
    fn menu_apply_grafts_matching_parent_within_global_budget() {
        let make_node = |id: i32, children: Vec<wire::MenuNode>| wire::MenuNode {
            id,
            has_submenu: !children.is_empty(),
            children,
            ..Default::default()
        };
        let initial = wire::MenuTree {
            revision: 1,
            root: make_node(0, vec![make_node(3, Vec::new())]),
        };
        let mut current = Some(initial);
        let mut revision = 1;
        let mut loaded = HashSet::new();

        // Unknown parent response must not replace the root.
        let unknown = wire::MenuTree {
            revision: 2,
            root: make_node(
                99,
                vec![wire::MenuNode {
                    id: 100,
                    label: Some("Zombie".into()),
                    ..Default::default()
                }],
            ),
        };
        assert_eq!(
            apply_menu_tree(&mut current, &mut revision, &mut loaded, 99, unknown),
            MenuApply::RefreshRoot
        );
        assert_eq!(revision, 1);
        assert!(find_menu_node(&current.as_ref().unwrap().root, 100).is_none());

        // A non-root request answered with the root tree is also rejected.
        let root_reply = wire::MenuTree {
            revision: 2,
            root: make_node(
                0,
                vec![wire::MenuNode {
                    id: 101,
                    label: Some("Root reply".into()),
                    ..Default::default()
                }],
            ),
        };
        assert_eq!(
            apply_menu_tree(&mut current, &mut revision, &mut loaded, 3, root_reply),
            MenuApply::RefreshRoot
        );
        assert!(find_menu_node(&current.as_ref().unwrap().root, 101).is_none());

        // Matching parent within budget grafts and records the loaded submenu.
        let nested = wire::MenuTree {
            revision: 2,
            root: make_node(
                3,
                vec![wire::MenuNode {
                    id: 31,
                    label: Some("Lazy".into()),
                    ..Default::default()
                }],
            ),
        };
        assert_eq!(
            apply_menu_tree(&mut current, &mut revision, &mut loaded, 3, nested),
            MenuApply::Applied
        );
        assert_eq!(revision, 2);
        assert!(loaded.contains(&3));
        assert!(find_menu_node(&current.as_ref().unwrap().root, 31).is_some());

        // Node budget: existing tree 491 nodes, replacing node 3 with 20 more
        // would exceed MAX_MENU_NODES.
        let mut siblings: Vec<wire::MenuNode> =
            (0..490).map(|i| make_node(1000 + i, Vec::new())).collect();
        siblings.insert(0, make_node(3, Vec::new()));
        let many_initial = wire::MenuTree {
            revision: 1,
            root: make_node(0, siblings),
        };
        let mut current_many = Some(many_initial);
        let mut rev_many = 1;
        let mut loaded_many = HashSet::new();
        let too_many_children: Vec<wire::MenuNode> =
            (0..20).map(|i| make_node(2000 + i, Vec::new())).collect();
        let incoming_many = wire::MenuTree {
            revision: 2,
            root: make_node(3, too_many_children),
        };
        assert_eq!(
            apply_menu_tree(
                &mut current_many,
                &mut rev_many,
                &mut loaded_many,
                3,
                incoming_many
            ),
            MenuApply::RefreshRoot
        );
        assert_eq!(rev_many, 1);
        assert!(find_menu_node(&current_many.as_ref().unwrap().root, 2000).is_none());

        // Depth budget: target at depth 4 plus incoming depth 5 exceeds 8.
        let deep_initial = wire::MenuTree {
            revision: 1,
            root: make_node(
                0,
                vec![make_node(
                    10,
                    vec![make_node(
                        11,
                        vec![make_node(12, vec![make_node(3, Vec::new())])],
                    )],
                )],
            ),
        };
        let mut current_deep = Some(deep_initial);
        let mut rev_deep = 1;
        let mut loaded_deep = HashSet::new();
        // Incoming root id 3 with relative depth 5: target depth 4 + 5 > 8.
        let mut child = wire::MenuNode {
            id: 500,
            ..Default::default()
        };
        for id in (401..=404).rev() {
            child = make_node(id, vec![child]);
        }
        let incoming_deep = wire::MenuTree {
            revision: 2,
            root: make_node(3, vec![child]),
        };
        assert_eq!(
            apply_menu_tree(
                &mut current_deep,
                &mut rev_deep,
                &mut loaded_deep,
                3,
                incoming_deep
            ),
            MenuApply::RefreshRoot
        );
        assert_eq!(rev_deep, 1);
    }
}
