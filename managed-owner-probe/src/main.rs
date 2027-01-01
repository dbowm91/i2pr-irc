#![forbid(unsafe_code)]

use i2pr_app_proto::{AppId, AppService, Capability, HostToAppMessage};
use i2pr_app_sdk::{AppEvent, Error, Session};
use i2pr_irc_core::NetworkId;
use nix::errno::Errno;
use nix::fcntl::{FcntlArg, OFlag, fcntl};
use nix::poll::{PollFd, PollFlags, poll};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::io::{self, Write};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

type ProbeError = Box<dyn std::error::Error>;

#[derive(Clone, Copy)]
enum Direction {
    Read,
    Write,
}

struct State {
    pending: Cell<Option<Direction>>,
    deadline: Instant,
}

struct Reader {
    fd: io::Stdin,
    state: Rc<State>,
}
struct Writer {
    fd: io::Stdout,
    state: Rc<State>,
}

impl AsyncRead for Reader {
    fn poll_read(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if buffer.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let output = buffer.initialize_unfilled();
        match nix::unistd::read(&this.fd, output) {
            Ok(n) => {
                buffer.advance(n);
                Poll::Ready(Ok(()))
            }
            Err(Errno::EAGAIN | Errno::EINTR) => {
                this.state.pending.set(Some(Direction::Read));
                Poll::Pending
            }
            Err(e) => Poll::Ready(Err(io::Error::from_raw_os_error(e as i32))),
        }
    }
}

impl AsyncWrite for Writer {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if bytes.is_empty() {
            return Poll::Ready(Ok(0));
        }
        match nix::unistd::write(&this.fd, bytes) {
            Ok(n) => Poll::Ready(Ok(n)),
            Err(Errno::EAGAIN | Errno::EINTR) => {
                this.state.pending.set(Some(Direction::Write));
                Poll::Pending
            }
            Err(e) => Poll::Ready(Err(io::Error::from_raw_os_error(e as i32))),
        }
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

fn nonblocking(fd: impl AsFd) -> Result<(), ProbeError> {
    let old = OFlag::from_bits_retain(fcntl(&fd, FcntlArg::F_GETFL)?);
    fcntl(&fd, FcntlArg::F_SETFL(old | OFlag::O_NONBLOCK))?;
    let current = OFlag::from_bits_retain(fcntl(&fd, FcntlArg::F_GETFL)?);
    if !current.contains(OFlag::O_NONBLOCK) {
        return Err("inherited descriptor is not nonblocking".into());
    }
    Ok(())
}

fn bounded<T>(
    state: &State,
    future: impl Future<Output = Result<T, Error>>,
) -> Result<T, ProbeError> {
    let mut future = std::pin::pin!(future);
    let deadline = state.deadline.min(Instant::now() + Duration::from_secs(20));
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut cx = Context::from_waker(Waker::noop());
    loop {
        if Instant::now() >= deadline {
            return Err("bounded inherited operation deadline".into());
        }
        state.pending.set(None);
        match future.as_mut().poll(&mut cx) {
            Poll::Ready(value) => return Ok(value?),
            Poll::Pending => {}
        }
        let direction = state.pending.get().ok_or("missing readiness direction")?;
        let millis = u16::try_from(
            deadline
                .saturating_duration_since(Instant::now())
                .as_millis()
                .clamp(1, 20),
        )?;
        let (fd, flags) = match direction {
            Direction::Read => (stdin.as_fd(), PollFlags::POLLIN),
            Direction::Write => (stdout.as_fd(), PollFlags::POLLOUT),
        };
        let mut fds = [PollFd::new(fd, flags)];
        match poll(&mut fds, millis) {
            Ok(_) | Err(Errno::EINTR) => {}
            Err(e) => return Err(e.into()),
        }
    }
}

fn note(path: &Path, step: &str, detail: serde_json::Value) -> io::Result<()> {
    let mut f = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(f, "{}", serde_json::json!({"step":step,"detail":detail}))
}

type App = Session<Reader, Writer>;

const MAX_LINE: usize = 4096;
const MAX_EVENTS: usize = 128;

#[derive(Default)]
struct Events {
    buffers: BTreeMap<u32, Vec<u8>>,
    retired: BTreeSet<u32>,
    service: Option<u32>,
    incoming: Option<u32>,
}

impl Events {
    fn add(&mut self, stream: u32) -> Result<(), ProbeError> {
        if self.buffers.len() >= 3
            || self.retired.contains(&stream)
            || self.buffers.insert(stream, Vec::new()).is_some()
        {
            return Err("duplicate or excess logical handle".into());
        }
        Ok(())
    }

    fn next(&mut self, state: &State, session: &mut App) -> Result<(), ProbeError> {
        match bounded(state, session.next_event())? {
            AppEvent::Data(frame) => {
                let buffer = self
                    .buffers
                    .get_mut(&frame.stream_id)
                    .ok_or("unexpected data handle")?;
                if buffer.len().saturating_add(frame.payload.len()) > MAX_LINE {
                    return Err("logical line bound".into());
                }
                buffer.extend_from_slice(&frame.payload);
            }
            AppEvent::Control(HostToAppMessage::LocalServiceIncoming {
                service_id,
                stream_id,
            }) if self.service == Some(service_id) && self.incoming.is_none() => {
                self.add(stream_id)?;
                self.incoming = Some(stream_id);
            }
            AppEvent::Control(HostToAppMessage::StreamClosed { stream_id })
                if self.retired.contains(&stream_id) => {}
            AppEvent::Control(HostToAppMessage::Health { .. }) => {}
            _ => return Err("unexpected application event".into()),
        }
        Ok(())
    }

    fn line(
        &mut self,
        state: &State,
        session: &mut App,
        stream: u32,
    ) -> Result<Vec<u8>, ProbeError> {
        for _ in 0..MAX_EVENTS {
            let pending = self
                .buffers
                .get_mut(&stream)
                .ok_or("unknown logical handle")?;
            if let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
                return Ok(pending.drain(..=end).collect());
            }
            self.next(state, session)?;
        }
        Err("logical event bound".into())
    }

    fn incoming(&mut self, state: &State, session: &mut App) -> Result<u32, ProbeError> {
        for _ in 0..MAX_EVENTS {
            if let Some(stream) = self.incoming {
                return Ok(stream);
            }
            self.next(state, session)?;
        }
        Err("local-service event bound".into())
    }

    fn close(&mut self, state: &State, session: &mut App, stream: u32) -> Result<(), ProbeError> {
        if !self.buffers.get(&stream).is_some_and(Vec::is_empty) {
            return Err("unknown or unread logical handle".into());
        }
        bounded(state, session.close_stream(stream))?;
        self.buffers.remove(&stream);
        self.retired.insert(stream);
        Ok(())
    }
}

fn token<'a>(line: &'a str, name: &str) -> Result<&'a str, ProbeError> {
    let mut fields = line.split_ascii_whitespace().filter_map(|field| {
        let (key, value) = field.split_once('=')?;
        (key == name).then_some(value)
    });
    let result = fields.next().ok_or("missing SAM field")?;
    if fields.next().is_some() {
        return Err("duplicate SAM field".into());
    }
    Ok(result)
}

fn status(bytes: &[u8], verb: &str, response: &str) -> Result<String, ProbeError> {
    let line = std::str::from_utf8(bytes)?.trim_end_matches(['\r', '\n']);
    if line.contains(['\r', '\n']) {
        return Err("unexpected multi-line SAM response".into());
    }
    let mut words = line.split_ascii_whitespace();
    if words.next() != Some(verb)
        || words.next() != Some(response)
        || token(line, "RESULT")? != "OK"
    {
        return Err("private SAM response refused".into());
    }
    Ok(line.to_owned())
}

fn destination(
    state: &State,
    session: &mut App,
    events: &mut Events,
    stream: u32,
) -> Result<String, ProbeError> {
    bounded(state, session.send(stream, b"NAMING LOOKUP NAME=ME\n"))?;
    let line = status(&events.line(state, session, stream)?, "NAMING", "REPLY")?;
    let value = token(&line, "VALUE")?.trim_matches('"');
    if !(516..=MAX_LINE).contains(&value.len())
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'~' | b'='))
    {
        return Err("invalid private destination shape".into());
    }
    Ok(value.to_owned())
}

struct Scope {
    stream: u32,
    destination: String,
}

fn new_scope(
    state: &State,
    session: &mut App,
    events: &mut Events,
    network: NetworkId,
) -> Result<Scope, ProbeError> {
    let stream = bounded(state, session.open(AppService::Sam))?;
    events.add(stream)?;
    bounded(
        state,
        session.send(stream, b"HELLO VERSION MIN=3.3 MAX=3.3\n"),
    )?;
    let hello = status(&events.line(state, session, stream)?, "HELLO", "REPLY")?;
    if token(&hello, "VERSION")? != "3.3" {
        return Err("unexpected private SAM version".into());
    }
    let command = format!(
        "SESSION CREATE STYLE=PRIMARY ID=irc-net-{} DESTINATION=TRANSIENT\n",
        network.0
    );
    bounded(state, session.send(stream, command.as_bytes()))?;
    status(&events.line(state, session, stream)?, "SESSION", "STATUS")?;
    let command = format!(
        "SESSION ADD STYLE=STREAM ID=irc-stream-{} FROM_PORT=6667\n",
        network.0
    );
    bounded(state, session.send(stream, command.as_bytes()))?;
    status(&events.line(state, session, stream)?, "SESSION", "STATUS")?;
    Ok(Scope {
        stream,
        destination: destination(state, session, events, stream)?,
    })
}

fn exercise(app: AppId, instance: u128, transcript: &Path) -> Result<(), ProbeError> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    nonblocking(&stdin)?;
    nonblocking(&stdout)?;
    let state = Rc::new(State {
        pending: Cell::new(None),
        deadline: Instant::now() + Duration::from_secs(90),
    });
    let mut session = bounded(
        &state,
        Session::connect_with_minor(
            Reader {
                fd: stdin,
                state: Rc::clone(&state),
            },
            Writer {
                fd: stdout,
                state: Rc::clone(&state),
            },
            app,
            instance.to_string(),
            2,
        ),
    )?;
    if session.capabilities().collect::<Vec<_>>() != [Capability::Sam, Capability::LocalService] {
        return Err("unexpected effective capabilities".into());
    }
    for service in [
        AppService::I2cp,
        AppService::SamDatagram,
        AppService::ControlScoped,
    ] {
        if !matches!(
            bounded(&state, session.open(service))
                .err()
                .and_then(|e| e.downcast::<Error>().ok())
                .as_deref(),
            Some(Error::CapabilityDenied)
        ) {
            return Err("ungranted service opened".into());
        }
    }
    note(
        transcript,
        "capabilities",
        serde_json::json!(["Sam", "LocalService"]),
    )?;
    let mut events = Events::default();
    let mut scopes = BTreeMap::new();
    for network in [NetworkId(1), NetworkId(2)] {
        scopes.insert(
            network,
            new_scope(&state, &mut session, &mut events, network)?,
        );
    }
    let first = scopes
        .remove(&NetworkId(1))
        .ok_or("first identity absent")?;
    let second = scopes.get(&NetworkId(2)).ok_or("second identity absent")?;
    if first.stream == second.stream || first.destination == second.destination {
        return Err("transient identity isolation failed".into());
    }
    note(transcript, "identities-distinct", serde_json::json!(true))?;

    let (service, port) = bounded(
        &state,
        session.publish_local_service("irc-owner-probe".to_owned(), None),
    )?;
    events.service = Some(service);
    note(
        transcript,
        "irc-listening",
        serde_json::json!({"port":port}),
    )?;

    events.close(&state, &mut session, first.stream)?;
    if !matches!(
        bounded(
            &state,
            session.send(first.stream, b"NAMING LOOKUP NAME=ME\n")
        )
        .err()
        .and_then(|e| e.downcast::<Error>().ok())
        .as_deref(),
        Some(Error::Closed)
    ) {
        return Err("released logical identity remained writable".into());
    }
    if destination(&state, &mut session, &mut events, second.stream)? != second.destination {
        return Err("surviving identity changed after sibling close".into());
    }
    note(transcript, "sibling-survived", serde_json::json!(true))?;

    let incoming = events.incoming(&state, &mut session)?;
    let line = events.line(&state, &mut session, incoming)?;
    let ping = i2pr_irc_wire::Message::parse(&line).map_err(|_| "invalid local IRC PING")?;
    if ping.command != b"PING"
        || ping.params.as_slice() != [b"managed-owner-fixture".to_vec()]
        || ping.prefix.is_some()
        || !ping.tags.is_empty()
    {
        return Err("unexpected local IRC request".into());
    }
    bounded(
        &state,
        session.send(
            incoming,
            b":bouncer PONG bouncer :managed-owner-fixture\r\n",
        ),
    )?;
    events.close(&state, &mut session, incoming)?;
    if destination(&state, &mut session, &mut events, second.stream)? != second.destination {
        return Err("surviving identity changed after local detach".into());
    }
    events.close(&state, &mut session, second.stream)?;
    bounded(&state, session.unpublish_local_service(service))?;
    if !events.buffers.is_empty() || events.retired.len() != 3 {
        return Err("logical teardown incomplete".into());
    }
    note(
        transcript,
        "owner-lifecycle",
        serde_json::json!({"local_pong":true,"closed":3,"unpublished":true,"sibling_after_detach":true}),
    )?;
    Ok(())
}

fn run() -> Result<(), ProbeError> {
    let mut app = None;
    let mut instance = None;
    for arg in std::env::args().skip(1) {
        if let Some(v) = arg.strip_prefix("--i2pr-app-id=") {
            if app.replace(AppId::parse(v.to_owned())?).is_some() {
                return Err("duplicate app".into());
            }
        } else if let Some(v) = arg.strip_prefix("--i2pr-app-instance=") {
            if instance.replace(v.parse::<u128>()?).is_some() {
                return Err("duplicate instance".into());
            }
        } else {
            return Err("unknown argument".into());
        }
    }
    let app = app.ok_or("missing app")?;
    if app.as_str() != "catalog.irc.owner.samwirev12" {
        return Err("unexpected app".into());
    }
    let instance = instance.filter(|id| *id != 0).ok_or("missing instance")?;
    let data =
        PathBuf::from(std::env::var_os("I2PR_APP_DATA_DIR").ok_or("missing app data directory")?);
    let transcript = data.join(format!("transcript-{}-{instance}.jsonl", app.as_str()));
    note(
        &transcript,
        "start",
        serde_json::json!({"instance":instance.to_string()}),
    )?;
    let result = exercise(app, instance, &transcript);
    if result.is_ok() {
        note(&transcript, "complete", serde_json::json!({}))?;
    } else if let Err(error) = &result {
        note(
            &transcript,
            "fixture-error",
            serde_json::json!(error.to_string()),
        )?;
    }
    result
}
fn main() -> std::process::ExitCode {
    if run().is_ok() {
        std::process::ExitCode::SUCCESS
    } else {
        eprintln!("managed IRC owner fixture failed");
        std::process::ExitCode::FAILURE
    }
}
