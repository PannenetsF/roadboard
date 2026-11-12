//! Thin synchronous unix-socket client used by the CLI and TUI. One JSON
//! request → one JSON response frame; broadcast events are readable separately.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::time::Duration;

use crate::error::{RoadError, RoadResult};
use crate::protocol::{Frame, Request};

pub struct Client {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
}

impl Client {
    /// Connect, waiting briefly for a freshly spawned daemon to bind.
    pub fn connect(socket: &std::path::Path) -> RoadResult<Client> {
        let mut last = None;
        for _ in 0..50 {
            match UnixStream::connect(socket) {
                Ok(stream) => {
                    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
                    let reader = stream.try_clone().map(BufReader::new)?;
                    return Ok(Client { stream, reader });
                }
                Err(e) => last = Some(e),
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        Err(RoadError::Protocol(format!(
            "daemon not reachable: {}",
            last.unwrap()
        )))
    }

    /// Send a request and read frames until the matching response (skipping
    /// broadcast events).
    pub fn call(&mut self, req: &Request) -> RoadResult<serde_json::Value> {
        let id = request_id(req);
        let mut line = serde_json::to_string(req)?;
        line.push('\n');
        self.stream.write_all(line.as_bytes())?;
        self.stream.flush()?;

        loop {
            let mut buf = String::new();
            let n = self.reader.read_line(&mut buf)?;
            if n == 0 {
                return Err(RoadError::Protocol("daemon closed connection".into()));
            }
            let frame: Frame = serde_json::from_str(buf.trim())
                .map_err(|e| RoadError::Protocol(format!("bad frame: {e}")))?;
            if frame.is_event() {
                continue;
            }
            if frame.id != Some(id) {
                continue;
            }
            if frame.ok {
                return Ok(frame.result.unwrap_or(serde_json::Value::Null));
            }
            let e = frame.error.unwrap_or_else(|| crate::protocol::WireError {
                code: "failed".into(),
                message: "unknown error".into(),
            });
            return Err(RoadError::Other(format!("{}: {}", e.code, e.message)));
        }
    }

    /// Read one line (used by the TUI to consume broadcast events).
    pub fn read_event(&mut self) -> RoadResult<Option<String>> {
        let mut buf = String::new();
        let n = self.reader.read_line(&mut buf)?;
        if n == 0 {
            return Ok(None);
        }
        Ok(Some(buf))
    }

    pub fn underlying(&self) -> &UnixStream {
        &self.stream
    }
}

/// Per-variant correlation id. The daemon echoes the same value (see
/// `daemon::frame_id`); the client is synchronous (one outstanding request at a
/// time) so a per-variant constant is sufficient.
fn request_id(req: &Request) -> u64 {
    match req {
        Request::Ping => 1,
        Request::GetTree => 2,
        Request::SetMark { .. } => 3,
        Request::OpenDetail { .. } => 4,
        Request::GetDetail { .. } => 11,
        Request::ResolveBinding { .. } => 12,
        Request::BindCwd { .. } => 13,
        Request::AddTask { .. } => 14,
        Request::EnsureAllIds => 15,
        Request::RenameTask { .. } => 16,
        Request::RenameTitle { .. } => 30,
        Request::DeleteTask { .. } => 17,
        Request::SetDescription { .. } => 18,
        Request::PreviewPrompt { .. } => 19,
        Request::BindWorkspace { .. } => 20,
        Request::Hello { .. } => 21,
        Request::BindMachine { .. } => 22,
        Request::RemoteStatus => 23,
        Request::RemoteProvision { .. } => 24,
        Request::RemoteReap { .. } => 25,
        Request::ListProjects { .. } => 26,
        Request::BindProject { .. } => 27,
        Request::HandoffToCoordinator { .. } => 28,
        Request::FocusCoordinator { .. } => 31,
        Request::ListCoordinatorHandoffs { .. } => 32,
        Request::AddChain { .. } => 29,
        Request::Dispatch(_) => 5,
        Request::Comment(_) => 6,
        Request::Done(_) => 7,
        Request::ListRuns { .. } => 8,
        Request::ListComments { .. } => 9,
        Request::Shutdown => 10,
    }
}
