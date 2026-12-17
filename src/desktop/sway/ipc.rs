//! Native i3/Sway binary IPC. Requests and events use separate persistent
//! sockets for one connection generation.

use anyhow::{Context, anyhow, bail};
use serde_json::Value;
use std::collections::VecDeque;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time::timeout;

const MAGIC: &[u8] = b"i3-ipc";
const HEADER_LEN: usize = 14;
const MAX_PAYLOAD: usize = 8 * 1024 * 1024;
const MAX_COMMAND_LEN: usize = 64 * 1024;
const EVENT_QUEUE: usize = 256;
const MAX_PENDING_EVENTS: usize = 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(1500);
const REQUEST_TIMEOUT: Duration = Duration::from_millis(1500);
const SUBSCRIBE_TIMEOUT: Duration = Duration::from_millis(1500);

const RUN_COMMAND: u32 = 0;
const SUBSCRIBE: u32 = 2;
const GET_OUTPUTS: u32 = 3;
const GET_TREE: u32 = 4;
const EVENT_WORKSPACE: u32 = 0x8000_0000;
const EVENT_OUTPUT: u32 = 0x8000_0001;
const EVENT_WINDOW: u32 = 0x8000_0003;
const EVENT_BINDING: u32 = 0x8000_0005;
const EVENT_SHUTDOWN: u32 = 0x8000_0006;
const SUBSCRIBED_EVENTS: &str = r#"["workspace","window","output","binding","shutdown"]"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Change {
    Layout,
    New(u64),
    Moved(u64),
    Focus,
    Focused(u64),
    Switch { reverse: bool },
    CancelSwitch,
    Output,
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SocketIdentity {
    dev: u64,
    ino: u64,
}

/// Open one request socket and one subscribed event socket for the same Sway
/// socket identity. The subscription is acknowledged before snapshots are
/// requested by the caller.
pub(super) async fn connect(path: &Path) -> anyhow::Result<(Client, Events)> {
    let identity = socket_identity(path).await?;
    let request_stream = timeout(CONNECT_TIMEOUT, connect_stream(path, identity))
        .await
        .context("Sway IPC connect timed out")??;
    let mut event_stream = timeout(CONNECT_TIMEOUT, connect_stream(path, identity))
        .await
        .context("Sway IPC connect timed out")??;

    timeout(
        SUBSCRIBE_TIMEOUT,
        write_frame(&mut event_stream, SUBSCRIBE, SUBSCRIBED_EVENTS.as_bytes()),
    )
    .await
    .context("Sway IPC subscribe timed out")??;

    let (ack_tx, ack_rx) = oneshot::channel();
    let (event_tx, event_rx) = mpsc::channel(EVENT_QUEUE);
    let task = tokio::spawn(run_event_loop(event_stream, ack_tx, event_tx));
    // Keep the guard alive while awaiting acknowledgement so cancellation of
    // connect(), or any error below, aborts the reader task.
    let events = Events { rx: event_rx, task };
    match timeout(SUBSCRIBE_TIMEOUT, ack_rx).await {
        Ok(Ok(Ok(()))) => {}
        Ok(Ok(Err(err))) => return Err(err),
        Ok(Err(_)) => {
            bail!("Sway event stream ended before subscription was acknowledged");
        }
        Err(_) => bail!("Sway subscribe timed out"),
    }

    let client = Client {
        stream: BufReader::new(request_stream),
        broken: false,
    };
    Ok((client, events))
}

/// Persistent request socket. A transport, framing, protocol or timeout error
/// poisons the connection so later replies cannot be mistaken for a replay.
pub(super) struct Client {
    stream: BufReader<UnixStream>,
    broken: bool,
}

impl Client {
    pub(super) async fn tree(&mut self) -> anyhow::Result<Value> {
        self.request(GET_TREE, &[]).await
    }

    pub(super) async fn outputs(&mut self) -> anyhow::Result<Value> {
        self.request(GET_OUTPUTS, &[]).await
    }

    pub(super) async fn command(&mut self, command: &str) -> anyhow::Result<bool> {
        if command.len() > MAX_COMMAND_LEN {
            bail!("Sway command is too long: {} bytes", command.len());
        }
        let reply = self.request(RUN_COMMAND, command.as_bytes()).await?;
        let result = parse_command_reply(&reply);
        if result.is_err() {
            self.broken = true;
        }
        result
    }

    async fn request(&mut self, typ: u32, payload: &[u8]) -> anyhow::Result<Value> {
        if self.broken {
            bail!("Sway IPC connection is no longer usable");
        }
        let stream = &mut self.stream;
        let result = timeout(REQUEST_TIMEOUT, async move {
            write_frame(stream.get_mut(), typ, payload).await?;
            let (reply_type, body) = read_frame(&mut *stream, MAX_PAYLOAD).await?;
            if reply_type != typ {
                bail!("unexpected Sway IPC reply type {reply_type:#x}, expected {typ:#x}");
            }
            parse_json(&body)
        })
        .await;
        let result = match result {
            Ok(result) => result,
            Err(_) => Err(anyhow!("Sway IPC request timed out")),
        };
        if result.is_err() {
            self.broken = true;
        }
        result
    }
}

/// Event stream fed by a dedicated reader task. Waiting for the next event is
/// never timed out; idle Sway sessions do not produce events.
pub(super) struct Events {
    rx: mpsc::Receiver<anyhow::Result<Change>>,
    task: JoinHandle<()>,
}

impl Events {
    pub(super) async fn next(&mut self) -> anyhow::Result<Change> {
        match self.rx.recv().await {
            Some(result) => result,
            None => Err(anyhow!("Sway event stream ended")),
        }
    }
}

impl Drop for Events {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn run_event_loop(
    stream: UnixStream,
    ack_tx: oneshot::Sender<anyhow::Result<()>>,
    tx: mpsc::Sender<anyhow::Result<Change>>,
) {
    let mut stream = BufReader::new(stream);
    let mut ack_tx = Some(ack_tx);
    let mut pending = VecDeque::new();
    let mut subscribed = false;

    loop {
        let (typ, payload) = match read_frame(&mut stream, MAX_PAYLOAD).await {
            Ok(frame) => frame,
            Err(err) => {
                if subscribed {
                    let _ = tx.send(Err(err)).await;
                } else if let Some(ack) = ack_tx.take() {
                    let _ = ack.send(Err(err));
                }
                return;
            }
        };

        if !subscribed && typ == SUBSCRIBE {
            match parse_success_reply(&payload) {
                Ok(true) => {
                    subscribed = true;
                    if let Some(ack) = ack_tx.take() {
                        let _ = ack.send(Ok(()));
                    }
                    let mut shutdown = false;
                    for change in pending.drain(..) {
                        if tx.send(Ok(change)).await.is_err() {
                            return;
                        }
                        if change == Change::Shutdown {
                            shutdown = true;
                            break;
                        }
                    }
                    if shutdown {
                        return;
                    }
                }
                Ok(false) => {
                    if let Some(ack) = ack_tx.take() {
                        let _ = ack.send(Err(anyhow!("Sway subscription was rejected")));
                    }
                    return;
                }
                Err(err) => {
                    if let Some(ack) = ack_tx.take() {
                        let _ = ack.send(Err(err));
                    }
                    return;
                }
            }
            continue;
        }

        let change = match map_event(typ, &payload) {
            Ok(change) => change,
            Err(err) => {
                if subscribed {
                    let _ = tx.send(Err(err)).await;
                } else if let Some(ack) = ack_tx.take() {
                    let _ = ack.send(Err(err));
                }
                return;
            }
        };

        if !subscribed {
            if pending.len() >= MAX_PENDING_EVENTS {
                if let Some(ack) = ack_tx.take() {
                    let _ = ack.send(Err(anyhow!(
                        "too many Sway events before subscription acknowledgement"
                    )));
                }
                return;
            }
            pending.push_back(change);
            continue;
        }

        let shutdown = change == Change::Shutdown;
        if tx.send(Ok(change)).await.is_err() {
            return;
        }
        if shutdown {
            return;
        }
    }
}

fn map_event(typ: u32, payload: &[u8]) -> anyhow::Result<Change> {
    let value = parse_json(payload)?;
    if !value.is_object() {
        bail!("Sway IPC event payload is not an object");
    }
    match typ {
        // Every focus event is reported, even when a burst returns to the
        // same window or workspace ID.
        EVENT_WORKSPACE | EVENT_WINDOW => {
            let change = value
                .get("change")
                .and_then(Value::as_str)
                .context("Sway workspace/window event is missing string change")?;
            if typ == EVENT_WINDOW
                && let Some(id) = value["container"]["id"].as_u64()
            {
                match change {
                    "focus" => return Ok(Change::Focused(id)),
                    "new" => return Ok(Change::New(id)),
                    "move" | "close" => return Ok(Change::Moved(id)),
                    _ => {}
                }
            }
            if change == "focus" {
                Ok(Change::Focus)
            } else {
                Ok(Change::Layout)
            }
        }
        // A binding such as focus parent or resize can change selection or
        // geometry without a corresponding window event.
        // In-process binding events preserve order even for rapid chords.
        EVENT_BINDING => Ok(match value["binding"]["command"].as_str() {
            Some("nop oniniri-next") => Change::Switch { reverse: false },
            Some("nop oniniri-previous") => Change::Switch { reverse: true },
            Some("nop oniniri-cancel") => Change::CancelSwitch,
            _ => Change::Layout,
        }),
        EVENT_OUTPUT => Ok(Change::Output),
        EVENT_SHUTDOWN => Ok(Change::Shutdown),
        _ => bail!("unexpected Sway IPC event type {typ:#x}"),
    }
}

async fn socket_identity(path: &Path) -> anyhow::Result<SocketIdentity> {
    let metadata = tokio::fs::metadata(path)
        .await
        .with_context(|| format!("Sway socket {} is unavailable", path.display()))?;
    if !metadata.file_type().is_socket() {
        bail!("Sway path {} is not a Unix socket", path.display());
    }
    Ok(SocketIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}

async fn connect_stream(path: &Path, expected: SocketIdentity) -> anyhow::Result<UnixStream> {
    if socket_identity(path).await? != expected {
        bail!("Sway socket was replaced while connecting");
    }
    let stream = UnixStream::connect(path)
        .await
        .with_context(|| format!("connect to Sway socket {}", path.display()))?;
    if socket_identity(path).await? != expected {
        bail!("Sway socket was replaced while connecting");
    }
    Ok(stream)
}

async fn write_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    typ: u32,
    payload: &[u8],
) -> anyhow::Result<()> {
    if payload.len() > MAX_PAYLOAD {
        bail!("Sway IPC payload is too large: {} bytes", payload.len());
    }
    let len = u32::try_from(payload.len()).context("Sway IPC payload length overflow")?;
    let mut header = [0u8; HEADER_LEN];
    header[..MAGIC.len()].copy_from_slice(MAGIC);
    header[6..10].copy_from_slice(&len.to_ne_bytes());
    header[10..14].copy_from_slice(&typ.to_ne_bytes());
    writer
        .write_all(&header)
        .await
        .context("Sway IPC write header failed")?;
    writer
        .write_all(payload)
        .await
        .context("Sway IPC write payload failed")?;
    writer.flush().await.context("Sway IPC flush failed")?;
    Ok(())
}

async fn read_frame<R: AsyncRead + Unpin>(
    reader: &mut R,
    max_payload: usize,
) -> anyhow::Result<(u32, Vec<u8>)> {
    let mut header = [0u8; HEADER_LEN];
    reader
        .read_exact(&mut header)
        .await
        .context("Sway IPC connection closed or header read failed")?;
    if &header[..MAGIC.len()] != MAGIC {
        bail!("invalid Sway IPC magic");
    }
    let len = u32::from_ne_bytes([header[6], header[7], header[8], header[9]]) as usize;
    let typ = u32::from_ne_bytes([header[10], header[11], header[12], header[13]]);
    if len > max_payload {
        bail!("Sway IPC payload is too large: {len} bytes");
    }
    let mut payload = vec![0u8; len];
    if len > 0 {
        reader
            .read_exact(&mut payload)
            .await
            .context("Sway IPC connection closed or payload read failed")?;
    }
    Ok((typ, payload))
}

fn parse_json(payload: &[u8]) -> anyhow::Result<Value> {
    serde_json::from_slice(payload).context("invalid Sway IPC JSON payload")
}

fn parse_success_reply(payload: &[u8]) -> anyhow::Result<bool> {
    let value = parse_json(payload)?;
    value
        .get("success")
        .and_then(Value::as_bool)
        .context("Sway IPC reply is missing boolean success")
}

fn parse_command_reply(value: &Value) -> anyhow::Result<bool> {
    let replies = value
        .as_array()
        .context("Sway command reply is not an array")?;
    let mut accepted = true;
    for reply in replies {
        let success = reply
            .get("success")
            .and_then(Value::as_bool)
            .context("Sway command reply is missing boolean success")?;
        if !success {
            accepted = false;
        }
    }
    Ok(accepted)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use tempfile::TempDir;
    use tokio::io::AsyncWriteExt;
    use tokio::net::UnixListener;

    fn bind_temp() -> (TempDir, PathBuf, UnixListener) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sway.sock");
        let listener = UnixListener::bind(&path).unwrap();
        (dir, path, listener)
    }

    async fn accept_pair(listener: &UnixListener) -> (UnixStream, UnixStream) {
        let (request, _) = listener.accept().await.unwrap();
        let (event, _) = listener.accept().await.unwrap();
        (request, event)
    }

    async fn expect_subscribe(event: &mut UnixStream) {
        let (typ, payload) = read_frame(&mut *event, MAX_PAYLOAD).await.unwrap();
        assert_eq!(typ, SUBSCRIBE);
        let names: Vec<String> = serde_json::from_slice(&payload).unwrap();
        assert_eq!(
            names,
            vec![
                "workspace".to_string(),
                "window".to_string(),
                "output".to_string(),
                "binding".to_string(),
                "shutdown".to_string()
            ]
        );
    }

    async fn acknowledge_subscription(event: &mut UnixStream) {
        expect_subscribe(event).await;
        write_frame(&mut *event, SUBSCRIBE, br#"{"success":true}"#)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn connect_subscribes_preserves_early_events_and_runs_requests() {
        let (_dir, path, listener) = bind_temp();
        let server = tokio::spawn(async move {
            let (mut request, mut event) = accept_pair(&listener).await;
            expect_subscribe(&mut event).await;
            write_frame(&mut event, EVENT_WINDOW, br#"{"change":"focus"}"#)
                .await
                .unwrap();
            write_frame(&mut event, EVENT_WORKSPACE, br#"{"change":"focus"}"#)
                .await
                .unwrap();
            write_frame(&mut event, SUBSCRIBE, br#"{"success":true}"#)
                .await
                .unwrap();
            write_frame(&mut event, EVENT_WINDOW, br#"{"change":"title"}"#)
                .await
                .unwrap();
            write_frame(&mut event, EVENT_WORKSPACE, br#"{"change":"init"}"#)
                .await
                .unwrap();
            write_frame(&mut event, EVENT_OUTPUT, br#"{"change":"unspecified"}"#)
                .await
                .unwrap();
            write_frame(&mut event, EVENT_SHUTDOWN, br#"{"change":"exit"}"#)
                .await
                .unwrap();

            let (typ, payload) = read_frame(&mut request, MAX_PAYLOAD).await.unwrap();
            assert_eq!(typ, GET_TREE);
            assert!(payload.is_empty());
            write_frame(&mut request, GET_TREE, br#"{"id":1,"type":"root"}"#)
                .await
                .unwrap();

            let (typ, payload) = read_frame(&mut request, MAX_PAYLOAD).await.unwrap();
            assert_eq!(typ, GET_OUTPUTS);
            assert!(payload.is_empty());
            write_frame(&mut request, GET_OUTPUTS, br#"[{"name":"eDP-1"}]"#)
                .await
                .unwrap();

            let (typ, payload) = read_frame(&mut request, MAX_PAYLOAD).await.unwrap();
            assert_eq!(typ, RUN_COMMAND);
            assert_eq!(payload.as_slice(), &b"focus left"[..]);
            write_frame(
                &mut request,
                RUN_COMMAND,
                br#"[{"success":true},{"success":true}]"#,
            )
            .await
            .unwrap();

            let (typ, payload) = read_frame(&mut request, MAX_PAYLOAD).await.unwrap();
            assert_eq!(typ, RUN_COMMAND);
            assert_eq!(payload.as_slice(), &b"bogus command"[..]);
            write_frame(
                &mut request,
                RUN_COMMAND,
                br#"[{"success":false,"error":"Invalid/unknown command","parse_error":true}]"#,
            )
            .await
            .unwrap();
        });

        let (mut client, mut events) = connect(&path).await.unwrap();
        assert_eq!(events.next().await.unwrap(), Change::Focus);
        assert_eq!(events.next().await.unwrap(), Change::Focus);
        assert_eq!(events.next().await.unwrap(), Change::Layout);
        assert_eq!(events.next().await.unwrap(), Change::Layout);
        assert_eq!(events.next().await.unwrap(), Change::Output);
        assert_eq!(events.next().await.unwrap(), Change::Shutdown);
        assert!(events.next().await.is_err());

        assert_eq!(
            client.tree().await.unwrap(),
            serde_json::json!({"id": 1, "type": "root"})
        );
        assert_eq!(
            client.outputs().await.unwrap(),
            serde_json::json!([{"name": "eDP-1"}])
        );
        assert!(client.command("focus left").await.unwrap());
        assert!(!client.command("bogus command").await.unwrap());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn connect_rejects_rejected_subscription() {
        let (_dir, path, listener) = bind_temp();
        let server = tokio::spawn(async move {
            let (_request, mut event) = accept_pair(&listener).await;
            expect_subscribe(&mut event).await;
            write_frame(&mut event, SUBSCRIBE, br#"{"success":false}"#)
                .await
                .unwrap();
        });
        let err = match connect(&path).await {
            Ok(_) => panic!("rejected subscription must fail"),
            Err(err) => err,
        };
        assert!(format!("{err:#}").contains("rejected"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn request_rejects_malformed_reply_and_wrong_type() {
        {
            let (_dir, path, listener) = bind_temp();
            let server = tokio::spawn(async move {
                let (mut request, mut event) = accept_pair(&listener).await;
                acknowledge_subscription(&mut event).await;
                let (typ, _) = read_frame(&mut request, MAX_PAYLOAD).await.unwrap();
                assert_eq!(typ, GET_TREE);
                write_frame(&mut request, GET_TREE, b"not json")
                    .await
                    .unwrap();
            });
            let (mut client, _events) = connect(&path).await.unwrap();
            assert!(client.tree().await.is_err());
            server.await.unwrap();
        }
        {
            let (_dir, path, listener) = bind_temp();
            let server = tokio::spawn(async move {
                let (mut request, mut event) = accept_pair(&listener).await;
                acknowledge_subscription(&mut event).await;
                let (typ, _) = read_frame(&mut request, MAX_PAYLOAD).await.unwrap();
                assert_eq!(typ, GET_TREE);
                write_frame(&mut request, GET_OUTPUTS, b"{}").await.unwrap();
            });
            let (mut client, _events) = connect(&path).await.unwrap();
            assert!(client.tree().await.is_err());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn request_rejects_oversized_reply_and_eof() {
        {
            let (_dir, path, listener) = bind_temp();
            let server = tokio::spawn(async move {
                let (mut request, mut event) = accept_pair(&listener).await;
                acknowledge_subscription(&mut event).await;
                let (typ, _) = read_frame(&mut request, MAX_PAYLOAD).await.unwrap();
                assert_eq!(typ, GET_TREE);
                let mut header = [0u8; HEADER_LEN];
                header[..MAGIC.len()].copy_from_slice(MAGIC);
                header[6..10].copy_from_slice(&(MAX_PAYLOAD as u32 + 1).to_ne_bytes());
                header[10..14].copy_from_slice(&GET_TREE.to_ne_bytes());
                request.write_all(&header).await.unwrap();
            });
            let (mut client, _events) = connect(&path).await.unwrap();
            assert!(client.tree().await.is_err());
            server.await.unwrap();
        }
        {
            let (_dir, path, listener) = bind_temp();
            let server = tokio::spawn(async move {
                let (mut request, mut event) = accept_pair(&listener).await;
                acknowledge_subscription(&mut event).await;
                let (typ, _) = read_frame(&mut request, MAX_PAYLOAD).await.unwrap();
                assert_eq!(typ, GET_TREE);
                drop(request);
            });
            let (mut client, _events) = connect(&path).await.unwrap();
            assert!(client.tree().await.is_err());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn command_rejects_malformed_reply() {
        let (_dir, path, listener) = bind_temp();
        let server = tokio::spawn(async move {
            let (mut request, mut event) = accept_pair(&listener).await;
            acknowledge_subscription(&mut event).await;
            let (typ, payload) = read_frame(&mut request, MAX_PAYLOAD).await.unwrap();
            assert_eq!(typ, RUN_COMMAND);
            assert_eq!(payload.as_slice(), &b"focus left"[..]);
            write_frame(&mut request, RUN_COMMAND, br#"{"success":true}"#)
                .await
                .unwrap();
        });
        let (mut client, _events) = connect(&path).await.unwrap();
        assert!(client.command("focus left").await.is_err());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn command_length_bound_does_not_break_connection() {
        let (_dir, path, listener) = bind_temp();
        let server = tokio::spawn(async move {
            let (mut request, mut event) = accept_pair(&listener).await;
            acknowledge_subscription(&mut event).await;
            let (typ, payload) = read_frame(&mut request, MAX_PAYLOAD).await.unwrap();
            assert_eq!(typ, RUN_COMMAND);
            assert_eq!(payload.as_slice(), &b"ok"[..]);
            write_frame(&mut request, RUN_COMMAND, br#"[{"success":true}]"#)
                .await
                .unwrap();
        });
        let (mut client, _events) = connect(&path).await.unwrap();
        let too_long = "x".repeat(MAX_COMMAND_LEN + 1);
        assert!(client.command(&too_long).await.is_err());
        assert!(client.command("ok").await.unwrap());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn event_stream_reports_malformed_oversized_and_eof() {
        {
            let (_dir, path, listener) = bind_temp();
            let server = tokio::spawn(async move {
                let (_request, mut event) = accept_pair(&listener).await;
                acknowledge_subscription(&mut event).await;
                write_frame(&mut event, EVENT_WINDOW, b"{bad")
                    .await
                    .unwrap();
            });
            let (_client, mut events) = connect(&path).await.unwrap();
            assert!(events.next().await.is_err());
            server.await.unwrap();
        }
        {
            let (_dir, path, listener) = bind_temp();
            let server = tokio::spawn(async move {
                let (_request, mut event) = accept_pair(&listener).await;
                acknowledge_subscription(&mut event).await;
                let mut header = [0u8; HEADER_LEN];
                header[..MAGIC.len()].copy_from_slice(MAGIC);
                header[6..10].copy_from_slice(&(MAX_PAYLOAD as u32 + 1).to_ne_bytes());
                header[10..14].copy_from_slice(&EVENT_WINDOW.to_ne_bytes());
                event.write_all(&header).await.unwrap();
            });
            let (_client, mut events) = connect(&path).await.unwrap();
            assert!(events.next().await.is_err());
            server.await.unwrap();
        }
        {
            let (_dir, path, listener) = bind_temp();
            let server = tokio::spawn(async move {
                let (_request, mut event) = accept_pair(&listener).await;
                acknowledge_subscription(&mut event).await;
                drop(event);
            });
            let (_client, mut events) = connect(&path).await.unwrap();
            assert!(events.next().await.is_err());
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn connect_reports_eof_before_acknowledgement() {
        let (_dir, path, listener) = bind_temp();
        let server = tokio::spawn(async move {
            let (_request, mut event) = accept_pair(&listener).await;
            expect_subscribe(&mut event).await;
            drop(event);
        });
        let err = match connect(&path).await {
            Ok(_) => panic!("EOF before subscribe acknowledgement must fail"),
            Err(err) => err,
        };
        assert!(format!("{err:#}").contains("closed"));
        server.await.unwrap();
    }

    #[tokio::test]
    async fn missing_socket_and_hanging_request_time_out() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.sock");
        let err = match connect(&missing).await {
            Ok(_) => panic!("missing socket must fail"),
            Err(err) => err,
        };
        assert!(format!("{err:#}").contains("unavailable"));

        let regular = dir.path().join("regular");
        std::fs::write(&regular, b"").unwrap();
        let err = match connect(&regular).await {
            Ok(_) => panic!("regular file must fail"),
            Err(err) => err,
        };
        assert!(format!("{err:#}").contains("not a Unix socket"));

        let (_dir, path, listener) = bind_temp();
        let server = tokio::spawn(async move {
            let (mut request, mut event) = accept_pair(&listener).await;
            acknowledge_subscription(&mut event).await;
            let (typ, _) = read_frame(&mut request, MAX_PAYLOAD).await.unwrap();
            assert_eq!(typ, GET_TREE);
            std::future::pending::<()>().await;
        });
        let (mut client, _events) = connect(&path).await.unwrap();
        let result = tokio::time::timeout(REQUEST_TIMEOUT * 3, client.tree())
            .await
            .expect("request must time out internally");
        let err = result.unwrap_err();
        assert!(err.to_string().contains("timed out"));
        let err = client.outputs().await.unwrap_err();
        assert!(err.to_string().contains("no longer usable"));
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn hanging_subscribe_times_out() {
        let (_dir, path, listener) = bind_temp();
        let server = tokio::spawn(async move {
            let (_request, mut event) = accept_pair(&listener).await;
            expect_subscribe(&mut event).await;
            std::future::pending::<()>().await;
        });
        let result = tokio::time::timeout(SUBSCRIBE_TIMEOUT * 3, connect(&path))
            .await
            .expect("subscribe must time out internally");
        let err = match result {
            Ok(_) => panic!("hanging subscribe must fail"),
            Err(err) => err,
        };
        assert!(format!("{err:#}").contains("timed out"));
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn idle_event_listening_does_not_time_out() {
        let (_dir, path, listener) = bind_temp();
        let server = tokio::spawn(async move {
            let (_request, mut event) = accept_pair(&listener).await;
            acknowledge_subscription(&mut event).await;
            tokio::time::sleep(REQUEST_TIMEOUT + Duration::from_millis(250)).await;
            write_frame(&mut event, EVENT_WINDOW, br#"{"change":"focus"}"#)
                .await
                .unwrap();
        });
        let (_client, mut events) = connect(&path).await.unwrap();
        let change = tokio::time::timeout(REQUEST_TIMEOUT * 3, events.next())
            .await
            .expect("idle event wait must not time out")
            .unwrap();
        assert_eq!(change, Change::Focus);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn replaced_socket_identity_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sway.sock");
        let listener_a = UnixListener::bind(&path).unwrap();
        let identity_a = socket_identity(&path).await.unwrap();
        std::fs::remove_file(&path).unwrap();
        let _listener_b = UnixListener::bind(&path).unwrap();
        let identity_b = socket_identity(&path).await.unwrap();
        drop(listener_a);
        assert_ne!(identity_a, identity_b);
        let err = match connect_stream(&path, identity_a).await {
            Ok(_) => panic!("replaced socket must be rejected"),
            Err(err) => err,
        };
        assert!(format!("{err:#}").contains("replaced"));
    }

    #[tokio::test]
    async fn frame_reader_rejects_bad_magic_and_short_header() {
        let mut bad_magic = [0u8; HEADER_LEN];
        bad_magic[..MAGIC.len()].copy_from_slice(b"noti3!");
        let mut input: &[u8] = &bad_magic;
        assert!(read_frame(&mut input, MAX_PAYLOAD).await.is_err());

        let mut short: &[u8] = b"i3-ipc";
        assert!(read_frame(&mut short, MAX_PAYLOAD).await.is_err());
    }
}
