use anyhow::{Context, Result};
use oniniri::{session, shell};
use std::time::Duration;

mod runtime;

fn main() -> Result<()> {
    let Some(config) = session::prepare()? else {
        return Ok(());
    };
    anyhow::ensure!(
        std::env::var_os("WAYLAND_DISPLAY").is_some(),
        "Oniniri requires a Wayland session"
    );
    anyhow::ensure!(
        std::env::var_os("NIRI_SOCKET").is_some(),
        "Start Oniniri from a Niri session"
    );
    let workers = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .worker_threads(2)
        .thread_name("oniniri-io")
        .build()?;
    let (frontend, server) = workers
        .block_on(runtime::start(config))
        .context("starting Oniniri")?;
    let result = shell::run(frontend);
    let server_result = if server.is_finished() {
        workers.block_on(server)?
    } else {
        server.abort();
        let _ = workers.block_on(server);
        Ok(())
    };
    workers.shutdown_timeout(Duration::from_secs(2));
    result.and(server_result)
}
