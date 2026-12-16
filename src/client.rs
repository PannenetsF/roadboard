//! Thin synchronous unix-socket client used by the CLI and TUI. One JSON
//! request → one JSON response frame; broadcast events are readable separately.

use std::io::{BufRead, BufReader, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::error::{RoadError, RoadResult};
use crate::protocol::{
    COORDINATOR_CAPABILITY, Frame, PROTOCOL_VERSION, Request, TARGETED_HANDOFF_CAPABILITY,
};

const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const HELLO_TIMEOUT: Duration = Duration::from_secs(2);

pub struct Client {
    stream: UnixStream,
    reader: BufReader<UnixStream>,
    socket: PathBuf,
    capabilities: Option<Vec<String>>,
}

impl Client {
    /// Connect, waiting briefly for a freshly spawned daemon to bind.
    pub fn connect(socket: &std::path::Path) -> RoadResult<Client> {
        let mut last = None;
        for _ in 0..50 {
            match UnixStream::connect(socket) {
                Ok(stream) => {
                    stream.set_read_timeout(Some(CALL_TIMEOUT))?;
                    let reader = stream.try_clone().map(BufReader::new)?;
                    return Ok(Client {
                        stream,
                        reader,
                        socket: socket.to_path_buf(),
                        capabilities: None,
                    });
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
        if matches!(
            req,
            Request::HandoffToCoordinator { .. }
                | Request::ListCoordinatorHandoffs { .. }
                | Request::FocusCoordinator { .. }
        ) {
            self.require_capability(COORDINATOR_CAPABILITY)?;
        }
        if matches!(
            req,
            Request::ListProjects { machine: Some(_) }
                | Request::HandoffToCoordinator {
                    machine: Some(_),
                    ..
                }
        ) {
            self.require_capability(TARGETED_HANDOFF_CAPABILITY)?;
        }
        let with_files = matches!(req, Request::HandoffToCoordinator { attachments, .. } if !attachments.is_empty());
        if with_files || matches!(req, Request::Attachments { .. }) {
            self.require_capability(crate::protocol::ATTACHMENTS_CAPABILITY)?;
        }
        if with_files {
            self.require_capability(crate::protocol::IMAGE_PASTE_CAPABILITY)?;
        }
        let timeout = if with_files {
            Duration::from_secs(360)
        } else if matches!(
            req,
            Request::HandoffToCoordinator { .. } | Request::Attachments { .. }
        ) {
            Duration::from_secs(120)
        } else {
            CALL_TIMEOUT
        };
        self.exchange(req, timeout)
    }

    fn require_capability(&mut self, required: &str) -> RoadResult<()> {
        if self.capabilities.is_none() {
            let hello = self
                .exchange(
                    &Request::Hello {
                        client: Some("roadboard".into()),
                        client_version: Some(env!("CARGO_PKG_VERSION").into()),
                    },
                    HELLO_TIMEOUT,
                )
                .map_err(|error| {
                    self.upgrade_error(&format!("capability handshake failed: {error}"))
                })?;
            if hello["server"].as_str() != Some("roadboard")
                || hello["protocol"].as_u64() != Some(PROTOCOL_VERSION)
            {
                return Err(self.upgrade_error("incompatible daemon handshake"));
            }
            self.capabilities = Some(
                hello["capabilities"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|capability| capability.as_str().map(str::to_owned))
                    .collect(),
            );
        }
        if !self
            .capabilities
            .as_ref()
            .is_some_and(|capabilities| capabilities.iter().any(|name| name == required))
        {
            return Err(self.upgrade_error(&format!("missing capability {required}")));
        }
        Ok(())
    }

    fn upgrade_error(&self, reason: &str) -> RoadError {
        RoadError::Protocol(format!(
            "daemon at {} cannot safely handle coordinator commands ({reason}); update Roadboard, then run `roadboard daemon stop` and `roadboard daemon kick` with this daemon's XDG_DATA_HOME after active runs finish; no coordinator action was sent",
            self.socket.display()
        ))
    }

    fn exchange(&mut self, req: &Request, timeout: Duration) -> RoadResult<serde_json::Value> {
        let previous_timeout = self.stream.write_timeout()?;
        self.stream.set_write_timeout(Some(timeout))?;
        let result = self.exchange_until(req, Instant::now() + timeout);
        let _ = self.stream.set_nonblocking(false);
        let _ = self.stream.set_write_timeout(previous_timeout);
        result
    }

    fn exchange_until(
        &mut self,
        req: &Request,
        deadline: Instant,
    ) -> RoadResult<serde_json::Value> {
        let id = request_id(req);
        let mut line = serde_json::to_string(req)?;
        line.push('\n');
        self.stream.write_all(line.as_bytes())?;
        self.stream.flush()?;
        self.stream.set_nonblocking(true)?;

        loop {
            let frame = self.read_frame_until(deadline)?;
            if frame.is_event() {
                continue;
            }
            if frame.id != Some(id) && !(frame.id == Some(0) && !frame.ok) {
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

    fn read_frame_until(&mut self, deadline: Instant) -> RoadResult<Frame> {
        let mut line = Vec::new();
        loop {
            if Instant::now() >= deadline {
                return Err(RoadError::Protocol("daemon response timed out".into()));
            }
            match self.reader.fill_buf() {
                Ok([]) if line.is_empty() => {
                    return Err(RoadError::Protocol("daemon closed connection".into()));
                }
                Ok([]) => break,
                Ok(bytes) => {
                    let newline = bytes.iter().position(|byte| *byte == b'\n');
                    let count = newline.map_or(bytes.len(), |position| position + 1);
                    line.extend_from_slice(&bytes[..count]);
                    self.reader.consume(count);
                    if newline.is_some() {
                        break;
                    }
                }
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    self.wait_readable(deadline)?;
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
        serde_json::from_slice(&line)
            .map_err(|error| RoadError::Protocol(format!("bad frame: {error}")))
    }

    fn wait_readable(&self, deadline: Instant) -> RoadResult<()> {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RoadError::Protocol("daemon response timed out".into()));
            }
            let milliseconds = remaining
                .as_millis()
                .saturating_add(1)
                .min(i32::MAX as u128);
            let mut descriptor = libc::pollfd {
                fd: self.stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ready = unsafe { libc::poll(&mut descriptor, 1, milliseconds as i32) };
            if ready > 0 {
                return Ok(());
            }
            if ready == 0 {
                return Err(RoadError::Protocol("daemon response timed out".into()));
            }
            let error = std::io::Error::last_os_error();
            if error.kind() != std::io::ErrorKind::Interrupted {
                return Err(error.into());
            }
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
        Request::GetBoardSnapshot => 33,
        Request::GetNodeBundle { .. } => 34,
        Request::SetMark { .. } => 3,
        Request::OpenDetail { .. } => 4,
        Request::GetDetail { .. } => 11,
        Request::Attachments { .. } => 38,
        Request::SaveDetail { .. } => 37,
        Request::ResolveBinding { .. } => 12,
        Request::BindCwd { .. } => 13,
        Request::AddTask { .. } => 14,
        Request::AddUnder { .. } => 35,
        Request::AddAfter { .. } => 36,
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
