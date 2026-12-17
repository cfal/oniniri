//! The UI owns no service lifetimes. Keep one subscription per backend across
//! outputs, aggregate the latest snapshots and wake GPUI only for changes.
use anyhow::Result;
use futures::{StreamExt, future::BoxFuture, stream::FuturesUnordered};
use oniniri::{audio, desktop, model::*, network, session, system, tray};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};

type Server = JoinHandle<Result<()>>;

pub async fn start(config: Config, desktop: desktop::Backend) -> Result<(Frontend, Server)> {
    let initial = Arc::new(config);
    let (configuration, config_rx) = watch::channel(initial.clone());
    let (settings_tx, settings) = watch::channel(Settings {
        panel_epoch: 0,
        config: initial.clone(),
        panel: None,
    });
    let (errors, error_rx) = watch::channel(None);
    let (events, event_rx) = async_channel::bounded(32);
    let (routes, commands) = watch::channel(BTreeMap::new());
    let (visible, visible_rx) = watch::channel(None);
    let (state_tx, state) = watch::channel(Arc::new(Snapshot {
        config: initial,
        ..Default::default()
    }));
    let (ready, ready_rx) = oneshot::channel();

    // Claim the application socket before registering a tray watcher or
    // opening any Wayland surfaces. A duplicate invocation must do neither.
    let quit = events.clone();
    // CLI layout commands and pointer actions use the very same admission queue.
    let (cli, desktop_rx) = mpsc::channel(32);
    let desktop_tx = cli.clone();
    let server = tokio::spawn(async move {
        let result = session::run(configuration, errors, cli, quit.clone(), ready).await;
        let _ = quit.send(UiEvent::Quit).await;
        result
    });
    if ready_rx.await.is_err() {
        server.await??;
        anyhow::bail!("control socket unavailable");
    }

    settings_tx.send_modify(|s| s.config = config_rx.borrow().clone());
    let (wake, resume) = watch::channel(());
    let (dirty, updates) = mpsc::channel(1);
    let mut hub = Hub {
        desktop,
        workers: BTreeMap::new(),
        draining: FuturesUnordered::new(),
        retiring: BTreeSet::new(),
        settings,
        dirty,
        routes,
        resume,
    };
    hub.install(Service::Desktop, desktop_tx, desktop_rx);
    hub.reconcile();
    tokio::spawn(hub.serve(updates, state_tx, error_rx));
    tokio::spawn(track_settings(config_rx, visible_rx, settings_tx));
    tokio::spawn(resumes(wake));
    Ok((
        Frontend {
            fixed_popup_layer: desktop.fixed_popup_layer,
            state,
            events: event_rx,
            commands,
            visible,
        },
        server,
    ))
}

async fn track_settings(
    mut config: watch::Receiver<Arc<Config>>,
    mut panel: watch::Receiver<Option<String>>,
    tx: watch::Sender<Settings>,
) {
    let mut panel_epoch: u64 = 0;
    let mut current = None;
    loop {
        tokio::select! {
            result=config.changed()=> if result.is_err() { break },
            result=panel.changed()=> {
                if result.is_err(){break}
                panel_epoch=panel_epoch.wrapping_add(1);
                current=panel.borrow_and_update().clone();
            },
            _=tx.closed()=>break,
        }
        let next = Settings {
            panel_epoch,
            config: config.borrow_and_update().clone(),
            panel: current.clone(),
        };
        tx.send_if_modified(|s| {
            if *s == next {
                false
            } else {
                *s = next;
                true
            }
        });
    }
}

struct Worker {
    settings: watch::Sender<Settings>,
    commands: mpsc::Sender<Command>,
    view: watch::Receiver<Arc<View>>,
    tasks: WorkerTasks,
}

impl Worker {
    /// Keep the last active settings and receiver alive while draining.
    /// Otherwise panel closure can clear the device state needed by a write.
    async fn drain(self, grace: Duration) {
        let Worker {
            settings,
            commands,
            view,
            mut tasks,
        } = self;
        tasks.wake.abort();
        tasks.forwarder.abort();
        drop(commands);
        let _ = tokio::time::timeout(grace, &mut tasks.service).await;
        drop((settings, view));
    }
}

struct WorkerTasks {
    service: JoinHandle<()>,
    forwarder: JoinHandle<()>,
    wake: JoinHandle<()>,
}

impl Drop for WorkerTasks {
    fn drop(&mut self) {
        self.service.abort();
        self.forwarder.abort();
        self.wake.abort();
    }
}

struct Hub {
    desktop: desktop::Backend,
    workers: BTreeMap<Service, Worker>,
    // Only a new worker of the same kind has to wait for admitted writes.
    draining: FuturesUnordered<BoxFuture<'static, Service>>,
    retiring: BTreeSet<Service>,
    settings: watch::Receiver<Settings>,
    dirty: mpsc::Sender<()>,
    routes: watch::Sender<BTreeMap<Service, mpsc::Sender<Command>>>,
    resume: watch::Receiver<()>,
}

fn enabled(key: Service, settings: &Settings) -> bool {
    use Service::*;
    if key == Desktop
        || MODULES.iter().any(|(id, owner)| {
            *owner == key && settings.config.bar.right.iter().any(|module| module == id)
        })
    {
        return true;
    }
    let page = settings.panel.as_deref().unwrap_or("");
    match key {
        System => {
            matches!(page, "main" | "brightness" | "calendar" | "power")
                || page.starts_with("confirm-")
        }
        Network => matches!(page, "main" | "network" | "bluetooth"),
        Audio => matches!(page, "audio" | "main"),
        Desktop | Tray => false,
    }
}

// A stalled worker must not delay wake-up on another device. Coalesce
// consecutive wake signals while retaining one pending notification.
async fn deliver_resume(key: Service, mut wake: watch::Receiver<()>, queue: mpsc::Sender<Command>) {
    while wake.changed().await.is_ok() && key != Service::Tray {
        let Ok(permit) = queue.reserve().await else {
            break;
        };
        wake.borrow_and_update();
        permit.send(Command::new(key, "resume", ""));
    }
}

impl Hub {
    fn reconcile(&mut self) {
        use Service::*;
        for key in [System, Network, Audio, Tray] {
            if !enabled(key, &self.settings.borrow()) {
                if let Some(worker) = self.workers.remove(&key)
                    && matches!(key, Audio | System | Network)
                {
                    self.retiring.insert(key);
                    self.draining.push(Box::pin(async move {
                        let seconds = if key == Network { 6 } else { 3 };
                        worker.drain(Duration::from_secs(seconds)).await;
                        key
                    }));
                }
                continue;
            }
            if self.retiring.contains(&key) {
                continue;
            }
            if !self.workers.contains_key(&key) {
                let (commands, rx) = mpsc::channel(32);
                self.install(key, commands, rx);
            }
        }
        let next = self.settings.borrow();
        for worker in self.workers.values() {
            worker.settings.send_if_modified(|old| {
                if *old == *next {
                    return false;
                }
                old.clone_from(&next);
                true
            });
        }
        self.routes.send_replace(
            self.workers
                .iter()
                .map(|(k, w)| (*k, w.commands.clone()))
                .collect(),
        );
    }

    fn install(
        &mut self,
        key: Service,
        commands: mpsc::Sender<Command>,
        rx: mpsc::Receiver<Command>,
    ) {
        let mut resume = self.resume.clone();
        resume.borrow_and_update();
        let wake = tokio::spawn(deliver_resume(key, resume, commands.clone()));
        let (updates, view) = watch::channel(Arc::new(View::default()));
        let (settings, worker_settings) = watch::channel(self.settings.borrow().clone());
        let ctx = Context {
            settings: worker_settings,
            updates,
            commands: rx,
        };
        let desktop = self.desktop;
        let service = tokio::spawn(async move {
            match key {
                Service::Desktop => (desktop.run)(ctx).await,
                Service::System => system::run(ctx, desktop.logout).await,
                Service::Network => network::run(ctx).await,
                Service::Audio => audio::run(ctx).await,
                Service::Tray => tray::run(ctx).await,
            }
        });
        let mut monitor = view.clone();
        let dirty = self.dirty.clone();
        let forwarder = tokio::spawn(async move {
            loop {
                let ended = monitor.changed().await.is_err();
                // A full channel already guarantees the newest view will be read.
                let _ = dirty.try_send(());
                if ended {
                    break;
                }
            }
        });
        self.workers.insert(
            key,
            Worker {
                settings,
                commands,
                view,
                tasks: WorkerTasks {
                    wake,
                    service,
                    forwarder,
                },
            },
        );
    }

    fn snapshot(&self, error: Option<String>) -> Snapshot {
        let mut state = Snapshot {
            config: self.settings.borrow().config.clone(),
            ..Default::default()
        };
        state.errors.extend(error);
        for (key, worker) in &self.workers {
            if worker.view.has_changed().is_err() {
                state.errors.push(format!("{key:?} service stopped"));
                continue;
            }
            let view = worker.view.borrow().clone();
            state.errors.extend(view.error.clone());
            state.views.insert(*key, view);
        }
        state
    }

    async fn serve(
        mut self,
        mut updates: mpsc::Receiver<()>,
        state: watch::Sender<Arc<Snapshot>>,
        mut errors: watch::Receiver<Option<String>>,
    ) {
        loop {
            let next = self.snapshot(errors.borrow_and_update().clone());
            state.send_replace(Arc::new(next));
            tokio::select! {
                    _=state.closed()=>return,
                    _=updates.recv()=>{},
                    Some(key)=self.draining.next(), if !self.draining.is_empty() => {
                        self.retiring.remove(&key);
                        self.reconcile();
                    }
                    change=self.settings.changed()=>{
                        if change.is_err(){return;}
                        self.reconcile();
                    }
                    change=errors.changed()=>{
                        if change.is_err(){return;}
                    }
            }
        }
    }
}

async fn watch_resume(wake: &watch::Sender<()>) -> Result<()> {
    let conn = zbus::Connection::system().await?;
    let proxy = zbus::Proxy::new(
        &conn,
        "org.freedesktop.login1",
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await?;
    let mut stream = proxy.receive_signal("PrepareForSleep").await?;
    while let Some(message) = stream.next().await {
        if matches!(message.body().deserialize::<bool>(), Ok(false)) {
            wake.send(())?;
        }
    }
    Ok(())
}

async fn resumes(wake: watch::Sender<()>) {
    let mut delay = 1;
    loop {
        let at = tokio::time::Instant::now();
        let _ = watch_resume(&wake).await;
        if at.elapsed() > Duration::from_secs(30) {
            delay = 1;
        }
        tokio::time::sleep(Duration::from_secs(delay)).await;
        delay = (2 * delay).min(60);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // An adapter with no columns, display modes or optional gestures. Exercise
    // the real hub without a compositor socket, session bus or hardware.
    const TEST_DESKTOP: desktop::Backend = desktop::Backend {
        fixed_popup_layer: false,
        logout: desktop::LogoutCommand {
            program: "test-session",
            args: &["quit"],
        },
        run: |mut ctx| {
            Box::pin(async move {
                let mut screen = Screen {
                    name: "Virtual".into(),
                    epoch: 7,
                    tasks: [42, 11]
                        .map(|id| Task {
                            id,
                            ..Default::default()
                        })
                        .into(),
                    ..Default::default()
                };
                loop {
                    ctx.publish(View {
                        screens: vec![screen.clone()],
                        ..Default::default()
                    });
                    let Some(cmd) = ctx.commands.recv().await else {
                        break;
                    };
                    assert_eq!(cmd.service, Service::Desktop);
                    assert_eq!(cmd.verb, "focus");
                    for task in &mut screen.tasks {
                        task.focused = cmd.target == task.id.to_string();
                    }
                }
            })
        },
    };

    #[tokio::test]
    async fn injected_desktop_publishes_ordered_tasks_and_receives_shared_commands() {
        async fn updated(view: &mut watch::Receiver<Arc<View>>) {
            tokio::time::timeout(Duration::from_secs(2), view.changed())
                .await
                .unwrap()
                .unwrap();
        }

        let mut settings = Settings::default();
        Arc::make_mut(&mut settings.config).bar.right.clear();
        let (commands, rx) = mpsc::channel(4);
        let (routes, public) = watch::channel(BTreeMap::new());
        let mut hub = Hub {
            desktop: TEST_DESKTOP,
            workers: BTreeMap::new(),
            draining: FuturesUnordered::new(),
            retiring: BTreeSet::new(),
            settings: watch::channel(settings).1,
            dirty: mpsc::channel(1).0,
            routes,
            resume: watch::channel(()).1,
        };
        hub.install(Service::Desktop, commands.clone(), rx);
        hub.reconcile();
        let mut view = hub.workers[&Service::Desktop].view.clone();
        updated(&mut view).await;
        let snapshot = hub.snapshot(None);
        let screen = &snapshot.screens()[0];
        assert_eq!(screen.name, "Virtual");
        assert_eq!(
            screen.tasks.iter().map(|t| t.id).collect::<Vec<_>>(),
            [42, 11]
        );
        assert!(
            screen
                .tasks
                .iter()
                .all(|t| t.actions == TaskActions::default())
        );
        assert!(screen.rates.is_empty());
        let mut click = Command::new(Service::Desktop, "focus", "11");
        click.epoch = screen.epoch;
        public.borrow()[&Service::Desktop].try_send(click).unwrap();
        updated(&mut view).await;
        assert!(hub.snapshot(None).screens()[0].tasks[1].focused);
        commands
            .try_send(Command::new(Service::Desktop, "focus", "42"))
            .unwrap();
        updated(&mut view).await;
        assert!(hub.snapshot(None).screens()[0].tasks[0].focused);
    }

    #[test]
    fn panels_never_request_tray_ownership() {
        let mut settings = Settings {
            panel_epoch: 0,
            config: Arc::new(Config::default()),
            panel: Some("main".into()),
        };
        Arc::make_mut(&mut settings.config).bar.right.clear();
        assert!(!enabled(Service::Tray, &settings));
        assert!(enabled(Service::Network, &settings));
        assert!(enabled(Service::Audio, &settings));
        assert!(enabled(Service::System, &settings));
        settings.panel = Some("audio".into());
        assert!(!enabled(Service::System, &settings));
        assert!(enabled(Service::Audio, &settings));
        settings.panel = None;
        assert!(!enabled(Service::Audio, &settings));
        assert!(enabled(Service::Desktop, &settings));
    }

    #[test]
    fn power_confirmation_keeps_worker_alive_until_dismissal() {
        let mut settings = Settings::default();
        Arc::make_mut(&mut settings.config).bar.right = vec!["sound".into()];
        for panel in [
            "power",
            "confirm-logout",
            "confirm-suspend",
            "confirm-shutdown",
            "confirm-reboot",
        ] {
            settings.panel = Some(panel.into());
            assert!(enabled(Service::System, &settings));
        }
        settings.panel = None;
        assert!(!enabled(Service::System, &settings));
    }

    #[tokio::test]
    async fn full_device_queue_preserves_resume_without_blocking_other_devices() {
        let (wake, rx) = watch::channel(());
        let (slow, mut slow_rx) = mpsc::channel(1);
        let (fast, mut fast_rx) = mpsc::channel(1);
        slow.try_send(Command::new(Service::Desktop, "focus", "12"))
            .unwrap();
        let a = tokio::spawn(deliver_resume(Service::Desktop, rx.clone(), slow));
        let b = tokio::spawn(deliver_resume(Service::System, rx, fast));
        wake.send(()).unwrap();
        assert_eq!(fast_rx.recv().await.unwrap().verb, "resume");
        wake.send(()).unwrap();
        assert_eq!(fast_rx.recv().await.unwrap().verb, "resume");
        assert_eq!(slow_rx.recv().await.unwrap().verb, "focus");
        assert_eq!(slow_rx.recv().await.unwrap().verb, "resume");
        drop(wake);
        a.await.unwrap();
        b.await.unwrap();
        assert!(slow_rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn rapid_reopen_of_same_radio_page_invalidates_previous_request() {
        let (config, config_rx) = watch::channel(Arc::new(Config::default()));
        let (visible, visible_rx) = watch::channel(None);
        let (tx, mut rx) = watch::channel(Settings::default());
        let handle = tokio::spawn(track_settings(config_rx, visible_rx, tx));
        visible.send(Some("network".into())).unwrap();
        rx.changed().await.unwrap();
        let epoch = rx.borrow().panel_epoch;
        visible.send(None).unwrap();
        visible.send(Some("network".into())).unwrap();
        rx.changed().await.unwrap();
        assert_eq!(rx.borrow().panel.as_deref(), Some("network"));
        assert_ne!(rx.borrow().panel_epoch, epoch);
        drop(config);
        handle.await.unwrap();
    }

    #[tokio::test]
    async fn closing_panel_only_workers_drains_accepted_writes_before_replacement() {
        for (key, page) in [
            (Service::System, "brightness"),
            (Service::Network, "network"),
            (Service::Audio, "audio"),
        ] {
            let mut active = Settings::default();
            Arc::make_mut(&mut active.config).bar.right.clear();
            let (_, settings) = watch::channel(active.clone());
            active.panel = Some(page.into());
            let (local, observed) = watch::channel(active);
            let (commands, mut rx) = mpsc::channel::<Command>(1);
            let (updates, view) = watch::channel(Arc::new(View::default()));
            let (routes, public) = watch::channel(BTreeMap::from([(key, commands.clone())]));
            let (completed, done) = oneshot::channel();
            let service = tokio::spawn(async move {
                let command = rx.recv().await.unwrap();
                assert!(rx.recv().await.is_none());
                assert_eq!(observed.borrow().panel.as_deref(), Some(page));
                assert!(!updates.is_closed());
                completed.send(command.service).unwrap();
            });
            let worker = Worker {
                settings: local,
                commands,
                view,
                tasks: WorkerTasks {
                    service,
                    forwarder: tokio::spawn(std::future::pending()),
                    wake: tokio::spawn(std::future::pending()),
                },
            };
            let mut hub = Hub {
                desktop: TEST_DESKTOP,
                workers: BTreeMap::from([(key, worker)]),
                draining: FuturesUnordered::new(),
                retiring: BTreeSet::new(),
                settings,
                dirty: mpsc::channel(1).0,
                routes,
                resume: watch::channel(()).1,
            };
            public.borrow()[&key]
                .try_send(Command::new(key, "write", ""))
                .unwrap();
            hub.reconcile();
            assert!(public.borrow().is_empty());
            assert!(hub.retiring.contains(&key));
            hub.reconcile();
            assert_eq!(hub.draining.len(), 1);
            assert_eq!(hub.draining.next().await, Some(key));
            assert_eq!(done.await.unwrap(), key);
        }
    }

    #[tokio::test]
    async fn closing_audio_releases_senders_and_allows_an_accepted_write_to_finish() {
        let (commands, mut rx) = mpsc::channel::<Command>(1);
        let (updates, view) = watch::channel(Arc::new(View::default()));
        let (complete, done) = oneshot::channel();
        commands
            .try_send(Command::new(Service::Audio, "set-volume", "sink").value(65))
            .unwrap();
        let service = tokio::spawn(async move {
            let pending = rx.recv().await.unwrap();
            assert!(rx.recv().await.is_none());
            tokio::task::yield_now().await;
            assert!(!updates.is_closed());
            complete.send(pending.value).unwrap();
        });
        let (_wake, resume) = watch::channel(());
        let wake = tokio::spawn(deliver_resume(Service::Audio, resume, commands.clone()));
        let forwarder = tokio::spawn(std::future::pending());
        let worker = Worker {
            settings: watch::channel(Settings::default()).0,
            commands,
            view,
            tasks: WorkerTasks {
                wake,
                service,
                forwarder,
            },
        };
        worker.drain(Duration::from_secs(1)).await;
        assert_eq!(done.await.unwrap(), 65);
    }
}
