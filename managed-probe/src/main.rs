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
