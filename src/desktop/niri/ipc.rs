//! Async Niri IPC. The event stream and requests use separate sockets.

use niri_ipc::{Action, ConfiguredMode, Event, ModeToSet, Output, Reply, Request, Response};
use std::collections::HashMap;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::mpsc;
use tokio::time::{Instant, timeout};

pub const MAX_IPC_LINE: usize = 8 * 1024 * 1024;
pub const REQUEST_TIMEOUT: Duration = Duration::from_millis(1500);
const CONNECT_BACKOFF_MIN: Duration = Duration::from_millis(200);
const CONNECT_BACKOFF_MAX: Duration = Duration::from_secs(30);
const HEALTHY_CONNECTION: Duration = Duration::from_secs(10);
const REPLACED_SOCKET_ERROR: &str = "Niri socket was replaced";

#[derive(Clone, Debug)]
pub enum SocketSource {
    Env,
    #[allow(dead_code)]
    Fixed(PathBuf),
}

impl SocketSource {
    pub fn path(&self) -> Option<PathBuf> {
        match self {
            SocketSource::Env => std::env::var_os("NIRI_SOCKET").map(PathBuf::from),
            SocketSource::Fixed(path) => Some(path.clone()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SocketIdentity {
    pub dev: u64,
    pub ino: u64,
}

pub async fn socket_identity(path: &Path) -> Option<SocketIdentity> {
    let metadata = tokio::fs::metadata(path).await.ok()?;
    Some(SocketIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}

/// Request client bound to the peer socket identity observed by the event
/// stream. If the socket path is replaced by a new Niri instance, requests are
/// rejected instead of reaching the replacement.
#[derive(Clone)]
pub struct Client {
    path: PathBuf,
    expected_identity: Option<SocketIdentity>,
}

impl Client {
    pub fn new(path: &Path, expected_identity: Option<SocketIdentity>) -> Self {
        Self {
            path: path.to_path_buf(),
            expected_identity,
        }
    }

    async fn request(&self, request: &Request) -> Result<Response, String> {
        send_request(&self.path, request, self.expected_identity).await
    }

    pub async fn action(&self, action: Action) -> Result<(), String> {
        match self.request(&Request::Action(action)).await? {
            Response::Handled => Ok(()),
            _ => Err("Unexpected Niri action response".to_string()),
        }
    }

    pub async fn windows(&self) -> Result<Vec<niri_ipc::Window>, String> {
        match self.request(&Request::Windows).await? {
            Response::Windows(windows) => Ok(windows),
            _ => Err("Unexpected Niri windows response".to_string()),
        }
    }

    pub async fn workspaces(&self) -> Result<Vec<niri_ipc::Workspace>, String> {
        match self.request(&Request::Workspaces).await? {
            Response::Workspaces(workspaces) => Ok(workspaces),
            _ => Err("Unexpected Niri workspaces response".to_string()),
        }
    }

    pub async fn outputs(&self) -> Result<HashMap<String, Output>, String> {
        match self.request(&Request::Outputs).await? {
            Response::Outputs(outputs) => Ok(outputs),
            _ => Err("Unexpected Niri outputs response".to_string()),
        }
    }

    pub async fn set_output_mode(&self, output: &str, mode: ConfiguredMode) -> Result<(), String> {
        let request = Request::Output {
            output: output.to_string(),
            action: niri_ipc::OutputAction::Mode {
                mode: ModeToSet::Specific(mode),
            },
        };
        match self.request(&request).await? {
            Response::OutputConfigChanged(_) | Response::Handled => Ok(()),
            _ => Err("Unexpected Niri output response".to_string()),
        }
    }
}

pub async fn read_line_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max: usize,
) -> io::Result<String> {
    let mut out = Vec::new();
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            if out.is_empty() {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "stream ended"));
            }
            break;
        }
        let (take, done) = match buf.iter().position(|&b| b == b'\n') {
            Some(index) => (index + 1, true),
            None => (buf.len(), false),
        };
        if out.len() + take > max {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "niri IPC line limit exceeded",
            ));
        }
        out.extend_from_slice(&buf[..take]);
        reader.consume(take);
        if done {
            break;
        }
    }
    String::from_utf8(out)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "niri IPC line is not UTF-8"))
}

fn short_error(message: impl Into<String>) -> String {
    let message: String = message.into();
    let mut clipped: String = message.chars().take(200).collect();
    if clipped.contains('\n') {
        clipped = clipped.replace('\n', " ");
    }
    clipped
}

fn io_error(err: io::Error) -> String {
    short_error(format!("Niri IPC: {err}"))
}

fn parse_reply(line: &str) -> Result<Response, String> {
    let reply: Reply = serde_json::from_str(line.trim())
        .map_err(|e| short_error(format!("Invalid Niri reply: {e}")))?;
    match reply {
        Ok(response) => Ok(response),
        Err(message) => Err(short_error(format!("Niri error: {message}"))),
    }
}

async fn send_request(
    path: &Path,
    request: &Request,
    expected_identity: Option<SocketIdentity>,
) -> Result<Response, String> {
    let payload = serde_json::to_string(request).map_err(|e| short_error(e.to_string()))? + "\n";
    let fut = async {
        if let Some(expected) = expected_identity
            && socket_identity(path).await != Some(expected)
        {
            return Err(REPLACED_SOCKET_ERROR.to_string());
        }
        let stream = UnixStream::connect(path).await.map_err(io_error)?;
        if let Some(expected) = expected_identity
            && socket_identity(path).await != Some(expected)
        {
            return Err(REPLACED_SOCKET_ERROR.to_string());
        }
        let (read_half, mut write_half) = stream.into_split();
        write_half
            .write_all(payload.as_bytes())
            .await
            .map_err(io_error)?;
        write_half.flush().await.map_err(io_error)?;
        let mut reader = BufReader::new(read_half);
        let line = read_line_bounded(&mut reader, MAX_IPC_LINE)
            .await
            .map_err(io_error)?;
        drop(write_half);
        parse_reply(&line)
    };
    match timeout(REQUEST_TIMEOUT, fut).await {
        Ok(result) => result,
        Err(_) => Err("Niri IPC request timed out".to_string()),
    }
}

#[derive(Clone, Debug)]
pub enum StreamMsg {
    Connected { identity: SocketIdentity },
    Event(Event),
    Disconnected { connected: bool },
}

enum StreamEnd {
    ChannelClosed,
    Ended { connected: bool },
}

pub async fn event_stream_loop<F>(mut path_source: F, tx: mpsc::Sender<StreamMsg>)
where
    F: FnMut() -> Option<PathBuf>,
{
    let mut backoff = CONNECT_BACKOFF_MIN;
    loop {
        let Some(path) = path_source() else {
            if tx
                .send(StreamMsg::Disconnected { connected: false })
                .await
                .is_err()
            {
                return;
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(CONNECT_BACKOFF_MAX);
            continue;
        };
        let started = Instant::now();
        match run_event_stream(&path, &tx).await {
            StreamEnd::ChannelClosed => return,
            StreamEnd::Ended { connected } => {
                if tx
                    .send(StreamMsg::Disconnected { connected })
                    .await
                    .is_err()
                {
                    return;
                }
                if started.elapsed() >= HEALTHY_CONNECTION {
                    backoff = CONNECT_BACKOFF_MIN;
                }
                tokio::time::sleep(backoff).await;
                backoff = (backoff * 2).min(CONNECT_BACKOFF_MAX);
            }
        }
    }
}

async fn run_event_stream(path: &Path, tx: &mpsc::Sender<StreamMsg>) -> StreamEnd {
    let handshake = async {
        let identity = socket_identity(path)
            .await
            .ok_or_else(|| "Niri socket unavailable".to_string())?;
        let stream = UnixStream::connect(path).await.map_err(io_error)?;
        if socket_identity(path).await != Some(identity) {
            return Err(REPLACED_SOCKET_ERROR.to_string());
        }
        let (read_half, mut write_half) = stream.into_split();
        let request = serde_json::to_string(&Request::EventStream)
            .map_err(|e| short_error(e.to_string()))?
            + "\n";
        write_half
            .write_all(request.as_bytes())
            .await
            .map_err(io_error)?;
        write_half.flush().await.map_err(io_error)?;
        let mut reader = BufReader::new(read_half);
        let line = read_line_bounded(&mut reader, MAX_IPC_LINE)
            .await
            .map_err(io_error)?;
        let response = parse_reply(&line)?;
        if !matches!(response, Response::Handled) {
            return Err("Unexpected Niri event stream response".to_string());
        }
        Ok((reader, identity))
    };
    let (mut reader, identity) = match timeout(REQUEST_TIMEOUT, handshake).await {
        Ok(Ok(result)) => result,
        _ => {
            return StreamEnd::Ended { connected: false };
        }
    };
    if tx.send(StreamMsg::Connected { identity }).await.is_err() {
        return StreamEnd::ChannelClosed;
    }
    loop {
        match read_line_bounded(&mut reader, MAX_IPC_LINE).await {
            Ok(line) => {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                // Unknown event kinds fail deserialization; the whole line has already
                // been consumed, so skip it and stay connected.
                if let Ok(event) = serde_json::from_str::<Event>(line)
                    && tx.send(StreamMsg::Event(event)).await.is_err()
                {
                    return StreamEnd::ChannelClosed;
                }
            }
            Err(_) => return StreamEnd::Ended { connected: true },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use niri_ipc::Event;
    use tokio::net::UnixListener;

    #[test]
    fn parses_ok_and_err_replies() {
        assert!(matches!(
            parse_reply("{\"Ok\":\"Handled\"}").unwrap(),
            Response::Handled
        ));
        assert!(parse_reply("{\"Err\":\"nope\"}").is_err());
        assert!(parse_reply("not json").is_err());
    }

    #[test]
    fn bounded_reader_limits_and_reads_lines() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let data = b"one\ntwo\n";
            let mut reader = BufReader::new(&data[..]);
            assert_eq!(read_line_bounded(&mut reader, 16).await.unwrap(), "one\n");
            assert_eq!(read_line_bounded(&mut reader, 16).await.unwrap(), "two\n");
            assert!(read_line_bounded(&mut reader, 16).await.is_err());

            let data = b"abcdefgh\n";
            let mut reader = BufReader::new(&data[..]);
            assert!(read_line_bounded(&mut reader, 4).await.is_err());
        });
    }

    #[tokio::test]
    async fn request_uses_socket_and_parses_response() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut reader = BufReader::new(&mut stream);
            let line = read_line_bounded(&mut reader, MAX_IPC_LINE).await.unwrap();
            let request: Request = serde_json::from_str(line.trim()).unwrap();
            assert!(matches!(request, Request::Action(_)));
            stream.write_all(b"{\"Ok\":\"Handled\"}\n").await.unwrap();
        });
        let client = Client::new(&path, None);
        client.action(Action::ToggleOverview {}).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn stale_socket_identity_rejects_replaced_peer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("niri.sock");
        let listener_a = UnixListener::bind(&path).unwrap();
        let identity_a = socket_identity(&path).await.unwrap();
        drop(listener_a);
        std::fs::remove_file(&path).unwrap();
        let listener_b = UnixListener::bind(&path).unwrap();
        let identity_b = socket_identity(&path).await.unwrap();
        assert_ne!(identity_a, identity_b);

        let stale = Client::new(&path, Some(identity_a));
        assert_eq!(
            stale.action(Action::ToggleOverview {}).await,
            Err(REPLACED_SOCKET_ERROR.to_string())
        );

        let fresh = Client::new(&path, Some(identity_b));
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener_b.accept().await.unwrap();
            let mut reader = BufReader::new(&mut stream);
            let line = read_line_bounded(&mut reader, MAX_IPC_LINE).await.unwrap();
            let request: Request = serde_json::from_str(line.trim()).unwrap();
            assert!(matches!(request, Request::Action(_)));
            stream.write_all(b"{\"Ok\":\"Handled\"}\n").await.unwrap();
        });
        fresh.action(Action::ToggleOverview {}).await.unwrap();
        server.await.unwrap();
    }

    #[tokio::test]
    async fn event_stream_skips_unknown_events_and_reports_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("niri.sock");
        let listener = UnixListener::bind(&path).unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let (read_half, mut write_half) = stream.split();
            let mut reader = BufReader::new(read_half);
            let line = read_line_bounded(&mut reader, MAX_IPC_LINE).await.unwrap();
            let request: Request = serde_json::from_str(line.trim()).unwrap();
            assert!(matches!(request, Request::EventStream));
            write_half
                .write_all(b"{\"Ok\":\"Handled\"}\n")
                .await
                .unwrap();
            write_half
                .write_all(b"{\"TouchpadToggled\":{}}\n")
                .await
                .unwrap();
            let event = Event::OverviewOpenedOrClosed { is_open: true };
            let line = serde_json::to_string(&event).unwrap() + "\n";
            write_half.write_all(line.as_bytes()).await.unwrap();
            write_half.shutdown().await.unwrap();
            drop(stream);
        });
        let (tx, mut rx) = mpsc::channel(16);
        let path_for_loop = path.clone();
        let loop_task = tokio::spawn(event_stream_loop(move || Some(path_for_loop.clone()), tx));
        let first = rx.recv().await.unwrap();
        assert!(matches!(first, StreamMsg::Connected { .. }));
        let second = rx.recv().await.unwrap();
        assert!(matches!(
            second,
            StreamMsg::Event(Event::OverviewOpenedOrClosed { is_open: true })
        ));
        let third = timeout(Duration::from_secs(2), rx.recv()).await.unwrap();
        assert!(matches!(
            third,
            Some(StreamMsg::Disconnected { connected: true })
        ));
        loop_task.abort();
        server.await.unwrap();
    }
}
