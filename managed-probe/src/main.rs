#![forbid(unsafe_code)]

use i2pr_app_proto::{AppId, AppService, Capability, HostToAppMessage};
use i2pr_app_sdk::{AppEvent, Session};
use std::io::Write;
use std::path::{Path, PathBuf};

struct BlockingStdin(std::io::Stdin);

impl tokio::io::AsyncRead for BlockingStdin {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        buffer: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::io::Read;
        let target = buffer.initialize_unfilled();
        match self.0.read(target) {
            Ok(read) => {
                buffer.advance(read);
                std::task::Poll::Ready(Ok(()))
            }
            Err(error) => std::task::Poll::Ready(Err(error)),
        }
    }
}

struct BlockingStdout(std::io::Stdout);

impl tokio::io::AsyncWrite for BlockingStdout {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
        bytes: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        use std::io::Write;
        std::task::Poll::Ready(self.0.write(bytes))
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        use std::io::Write;
        std::task::Poll::Ready(self.0.flush())
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::task::Poll::Ready(Ok(()))
    }
}


fn note(path: &Path, step: &str, detail: serde_json::Value) -> std::io::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    writeln!(file, "{}", serde_json::json!({ "step": step, "detail": detail }))
}

async fn reply(
    session: &mut Session<BlockingStdin, BlockingStdout>,
    stream: u32,
) -> Result<String, Box<dyn std::error::Error>> {
    let mut bytes = Vec::new();
    for _ in 0..128 {
        match session.next_event().await? {
            AppEvent::Data(frame) if frame.stream_id == stream => {
                if bytes.len().saturating_add(frame.payload.len()) > 4096 {
                    return Err("SAM line exceeded probe limit".into());
                }
                bytes.extend_from_slice(&frame.payload);
                if bytes.ends_with(b"\r\n") || bytes.ends_with(b"\n") {
                    let line = String::from_utf8(bytes)?;
                    if line.trim_end().contains(['\r', '\n']) {
                        return Err("multiple SAM replies in one probe operation".into());
                    }
                    return Ok(line);
                }
            }
            AppEvent::Data(_) => return Err("unexpected stream data".into()),
            AppEvent::Control(
                HostToAppMessage::StreamClosed { stream_id }
                | HostToAppMessage::StreamReset { stream_id, .. },
            ) if stream_id == stream => return Err("SAM stream ended early".into()),
            AppEvent::Control(_) => {}
        }
    }
    Err("SAM event ceiling exceeded".into())
}


type ProbeSession = Session<BlockingStdin, BlockingStdout>;
type ProbeError = Box<dyn std::error::Error>;

#[derive(Default)]
struct SamLines(std::collections::BTreeMap<u32, Vec<u8>>);

impl SamLines {
    async fn open(&mut self, session: &mut ProbeSession) -> Result<u32, ProbeError> {
        if self.0.len() >= 4 {
            return Err("SAM stream ceiling".into());
        }
        let stream = session.open(AppService::Sam).await?;
        if self.0.insert(stream, Vec::new()).is_some() {
            return Err("duplicate SAM handle".into());
        }
        session.send(stream, b"HELLO VERSION MIN=3.3 MAX=3.3\n").await?;
        let line = self.line(session, stream).await?;
        if !line.starts_with("HELLO REPLY RESULT=OK") || !line.contains("VERSION=3.3") {
            return Err("SAM greeting refused".into());
        }
        Ok(stream)
    }

    async fn line(&mut self, session: &mut ProbeSession, stream: u32) -> Result<String, ProbeError> {
        for _ in 0..128 {
            let pending = self.0.get_mut(&stream).ok_or("unknown SAM handle")?;
            if let Some(end) = pending.iter().position(|byte| *byte == b'\n') {
                return Ok(String::from_utf8(pending.drain(..=end).collect())?);
            }
            match session.next_event().await? {
                AppEvent::Data(frame) => {
                    let buffer = self.0.get_mut(&frame.stream_id).ok_or("unexpected data handle")?;
                    if buffer.len().saturating_add(frame.payload.len()) > 4096 {
                        return Err("SAM read-ahead limit".into());
                    }
                    buffer.extend_from_slice(&frame.payload);
                }
                AppEvent::Control(HostToAppMessage::StreamClosed { .. }) => {
                    return Err("SAM stream closed before wire proof".into());
                }
                AppEvent::Control(HostToAppMessage::StreamReset { .. }) => {
                    return Err("SAM stream reset before wire proof".into());
                }
                AppEvent::Control(_) => {}
            }
        }
        Err("SAM event ceiling".into())
    }
}

fn sam_status_code(line: &str) -> &'static str {
    match line.split_whitespace().find_map(|field| field.strip_prefix("RESULT=")) {
        Some("OK") => "OK",
        Some("TIMEOUT") => "TIMEOUT",
        Some("CANT_REACH_PEER") => "CANT_REACH_PEER",
        Some("I2P_ERROR") => "I2P_ERROR",
        Some("INVALID_ID") => "INVALID_ID",
        Some("INVALID_KEY") => "INVALID_KEY",
        Some("DUPLICATED_ID") => "DUPLICATED_ID",
        Some("DUPLICATED_DEST") => "DUPLICATED_DEST",
        _ => "OTHER",
    }
}

async fn private_sam_irc(session: &mut ProbeSession, transcript: &Path) -> Result<(), ProbeError> {
    let mut lines = SamLines::default();
    note(transcript, "sam-wire-phase", serde_json::json!("open-peer"))?;
    let peer = lines.open(session).await?;
    note(transcript, "sam-wire-phase", serde_json::json!("create-peer"))?;
    session.send(peer, b"SESSION CREATE STYLE=PRIMARY ID=irc-peer DESTINATION=TRANSIENT\n").await?;
    if !lines.line(session, peer).await?.starts_with("SESSION STATUS RESULT=OK") {
        return Err("private peer primary refused".into());
    }
    note(transcript, "sam-wire-phase", serde_json::json!("child-peer"))?;
    session.send(peer, b"SESSION ADD STYLE=STREAM ID=irc-listener FROM_PORT=6667\n").await?;
    if !lines.line(session, peer).await?.starts_with("SESSION STATUS RESULT=OK") {
        return Err("private peer child refused".into());
    }
    note(transcript, "sam-wire-phase", serde_json::json!("lookup-peer"))?;
    session.send(peer, b"NAMING LOOKUP NAME=ME\n").await?;
    let naming = lines.line(session, peer).await?;
    if !naming.starts_with("NAMING REPLY RESULT=OK") {
        return Err("private destination lookup refused".into());
    }
    let destination = naming.split_whitespace()
        .find_map(|field| field.strip_prefix("VALUE="))
        .ok_or("private destination absent")?
        .trim_matches('"');
    if destination.is_empty() || destination.len() > 2048 ||
        !destination.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'~' | b'='))
    {
        return Err("invalid private destination".into());
    }

    note(transcript, "sam-wire-phase", serde_json::json!("open-client"))?;
    let client = lines.open(session).await?;
    note(transcript, "sam-wire-phase", serde_json::json!("create-client"))?;
    session.send(client, b"SESSION CREATE STYLE=PRIMARY ID=irc-client DESTINATION=TRANSIENT\n").await?;
    if !lines.line(session, client).await?.starts_with("SESSION STATUS RESULT=OK") {
        return Err("private client primary refused".into());
    }
    note(transcript, "sam-wire-phase", serde_json::json!("child-client"))?;
    session.send(client, b"SESSION ADD STYLE=STREAM ID=irc-origin FROM_PORT=6668\n").await?;
    if !lines.line(session, client).await?.starts_with("SESSION STATUS RESULT=OK") {
        return Err("private client child refused".into());
    }
    note(transcript, "sam-wire-phase", serde_json::json!("open-accept"))?;
    let accept = lines.open(session).await?;
    note(transcript, "sam-wire-phase", serde_json::json!("accept"))?;
    session.send(accept, b"STREAM ACCEPT ID=irc-listener\n").await?;
    note(transcript, "sam-wire-phase", serde_json::json!("open-connect"))?;
    let connect = lines.open(session).await?;
    note(transcript, "sam-wire-phase", serde_json::json!("connect"))?;
    let command = format!("STREAM CONNECT ID=irc-origin DESTINATION={destination} TO_PORT=6667\n");
    session.send(connect, command.as_bytes()).await?;
    note(transcript, "sam-wire-phase", serde_json::json!("connect-status"))?;
    let connected = lines.line(session, connect).await?;
    note(transcript, "sam-wire-status", serde_json::json!(sam_status_code(&connected)))?;
    if !connected.starts_with("STREAM STATUS RESULT=OK") {
        return Err("private connect refused".into());
    }
    note(transcript, "sam-wire-phase", serde_json::json!("accept-status"))?;
    let accepted = lines.line(session, accept).await?;
    note(transcript, "sam-wire-status", serde_json::json!(sam_status_code(&accepted)))?;
    if !accepted.starts_with("STREAM STATUS RESULT=OK") {
        return Err("private accept refused".into());
    }
    note(transcript, "sam-wire-phase", serde_json::json!("accept-destination"))?;
    let remote = lines.line(session, accept).await?;
    if !remote.starts_with("DESTINATION=") {
        return Err("private accept destination absent".into());
    }
    note(transcript, "sam-wire-phase", serde_json::json!("send-ping"))?;
    session.send(connect, b"PING :private-irc-fixture\r\n").await?;
    note(transcript, "sam-wire-phase", serde_json::json!("receive-ping"))?;
    let line = lines.line(session, accept).await?;
    let ping = i2pr_irc_wire::Message::parse(line.as_bytes()).map_err(|_| "invalid private PING")?;
    if ping.command != b"PING" || ping.params.as_slice() != [b"private-irc-fixture".to_vec()]
        || ping.prefix.is_some() || !ping.tags.is_empty()
    {
        return Err("unexpected private PING".into());
    }
    let expected = b":bouncer PONG bouncer :private-irc-fixture\r\n";
    note(transcript, "sam-wire-phase", serde_json::json!("send-pong"))?;
    session.send(accept, expected).await?;
    note(transcript, "sam-wire-phase", serde_json::json!("receive-pong"))?;
    let pong = lines.line(session, connect).await?;
    if pong.as_bytes() != expected {
        return Err("private PONG mismatch".into());
    }
    let parsed = i2pr_irc_wire::Message::parse(pong.as_bytes()).map_err(|_| "invalid private PONG")?;
    if parsed.command != b"PONG" {
        return Err("private PONG command mismatch".into());
    }
    if lines.0.values().any(|pending| !pending.is_empty()) {
        return Err("unexpected trailing private data".into());
    }
    note(transcript, "sam-wire-phase", serde_json::json!("close-handles"))?;
    for stream in [connect, accept, client, peer] {
        session.close_stream(stream).await?;
    }
    Ok(())
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    let mut app = None;
    let mut instance = None;
    for arg in std::env::args().skip(1) {
        if let Some(value) = arg.strip_prefix("--i2pr-app-id=") {
            if app.replace(AppId::parse(value.to_owned())?).is_some() {
                return Err("duplicate app identity".into());
            }
        } else if let Some(value) = arg.strip_prefix("--i2pr-app-instance=") {
            if instance.replace(value.parse::<u128>()?).is_some() {
                return Err("duplicate launch identity".into());
            }
        } else {
            return Err("unknown launch argument".into());
        }
    }
    let app = app.ok_or("missing app identity")?;
    let wire_mode = app.as_str().ends_with(".wire");
    let sam_wire_mode = app.as_str().ends_with(".samwire");
    let instance = instance.filter(|id| *id != 0).ok_or("missing launch identity")?;
    let data = PathBuf::from(std::env::var_os("I2PR_APP_DATA_DIR").ok_or("missing app data directory")?);
    let transcript = data.join(format!("transcript-{}-{instance}.jsonl", app.as_str()));
    note(&transcript, "start", serde_json::json!({"instance": instance.to_string()}))?;

    futures_executor::block_on(async {
        let mut session = Session::connect(
            BlockingStdin(std::io::stdin()),
            BlockingStdout(std::io::stdout()),
            app,
            instance.to_string(),
        ).await?;
        let capabilities = session.capabilities().collect::<Vec<_>>();
        if wire_mode {
            if capabilities != [Capability::LocalService] {
                return Err("unexpected wire capability set".into());
            }
            note(&transcript, "capabilities", serde_json::json!(["LocalService"]))?;
            let (service, port) = session.publish_local_service("irc-probe".to_owned(), None).await?;
            note(&transcript, "irc-listening", serde_json::json!({"port":port}))?;
            let mut incoming = None;
            for _ in 0..128 {
                match session.next_event().await? {
                    AppEvent::Control(HostToAppMessage::LocalServiceIncoming { service_id, stream_id })
                        if service_id == service => {
                        incoming = Some(stream_id);
                        break;
                    }
                    AppEvent::Control(_) => {}
                    AppEvent::Data(_) => return Err("unexpected unsolicited data".into()),
                }
            }
            let incoming = incoming.ok_or("wire connection not offered")?;
            let line = reply(&mut session, incoming).await?;
            let request = i2pr_irc_wire::Message::parse(line.as_bytes())
                .map_err(|_| "invalid local IRC wire frame")?;
            if request.command != b"PING" || request.params.as_slice() != [b"managed-irc-fixture".to_vec()]
                || request.prefix.is_some() || !request.tags.is_empty() {
                return Err("unexpected local IRC fixture frame".into());
            }
            session.send(incoming, b":bouncer PONG bouncer :managed-irc-fixture\r\n").await?;
            session.close_stream(incoming).await?;
            session.unpublish_local_service(service).await?;
            note(&transcript, "irc-wire", serde_json::json!({"pong":true}))?;
            note(&transcript, "complete", serde_json::json!({}))?;
            return Ok(());
        }
        if capabilities != [Capability::Sam] {
            return Err("unexpected effective capability set".into());
        }
        note(&transcript, "capabilities", serde_json::json!(["Sam"]))?;
        if sam_wire_mode {
            if let Err(error) = private_sam_irc(&mut session, &transcript).await {
                let reason = match error.to_string().as_str() {
                    "SAM stream closed before wire proof" => "stream-closed",
                    "SAM stream reset before wire proof" => "stream-reset",
                    "SAM read-ahead limit" => "read-ahead-limit",
                    "SAM event ceiling" => "event-ceiling",
                    "private connect refused" => "connect-refused",
                    "private accept refused" => "accept-refused",
                    "private accept destination absent" => "accept-destination-absent",
                    _ => "other",
                };
                note(&transcript, "sam-wire-failed", serde_json::json!({"reason":reason}))?;
                return Err("private SAM wire qualification failed".into());
            }
            note(&transcript, "sam-irc-wire", serde_json::json!({"pong":true,"closed":4}))?;
            note(&transcript, "complete", serde_json::json!({}))?;
            return Ok(());
        }
        let stream = session.open(AppService::Sam).await?;
        session.send(stream, b"HELLO VERSION MIN=3.1 MAX=3.1\r\n").await?;
        let hello = reply(&mut session, stream).await?;
        if !hello.contains("RESULT=OK") || !hello.contains("VERSION=3.1") {
            return Err("SAM greeting refused".into());
        }
        note(&transcript, "sam-version", serde_json::json!({"version":"3.1"}))?;
        let command = format!("SESSION CREATE STYLE=STREAM ID=irc-probe-{instance:x} DESTINATION=TRANSIENT\r\n");
        session.send(stream, command.as_bytes()).await?;
        let result = reply(&mut session, stream).await?;
        if !result.contains("RESULT=OK") {
            return Err("SAM session refused".into());
        }
        note(&transcript, "sam-session", serde_json::json!({"accepted":true}))?;
        session.close_stream(stream).await?;
        note(&transcript, "closed-sam", serde_json::json!({}))?;
        note(&transcript, "complete", serde_json::json!({}))?;
        Ok::<(),Box<dyn std::error::Error>>(())
    })
}

fn main() -> std::process::ExitCode {
    if run().is_err() {
        eprintln!("managed IRC probe failed");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
