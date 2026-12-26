//! Async client for the Source 2 `VConsole2` protocol (`-vconsole -vconport <port>`).
//!
//! Packets are `type[4] | version u32 BE | length u16 BE (incl. header) | handle u16 | payload`.
//! The game streams console output as `PRNT` packets and executes `CMND` packets.
//!
//! The engine first replays its whole buffered console history to a new client and only then
//! starts reading commands. Under Wine this replay is slow, so the connection has to be opened
//! right after the game starts and kept for the whole session.

use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::sync::{Mutex, broadcast};
use tokio::time::Instant;

const VERSION: [u8; 4] = [0x00, 0xd4, 0x00, 0x00];
const HEADER_LEN: usize = 12;
/// `PRNT` payload: channel id (4) + 20 unknown bytes + RGBA (4), then the text.
const PRNT_TEXT_OFFSET: usize = 28;
static SYNC_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Sent through the line channel when the game closes the connection.
const CLOSED_MARKER: &str = "\u{0}dlr:vconsole-closed";

#[derive(Debug, thiserror::Error)]
pub enum VConsoleError {
    #[error("cannot connect to the game console on port {port}")]
    Connect { port: u16, source: std::io::Error },
    #[error("sending a console command failed")]
    Send(#[source] std::io::Error),
    #[error("invalid console command {0:?}")]
    InvalidCommand(String),
    #[error("timed out after {0:?} waiting for console output")]
    Timeout(Duration),
    #[error("the game closed its console connection (game exited?)")]
    Closed,
}

#[derive(Debug)]
pub struct VConsole {
    writer: Mutex<OwnedWriteHalf>,
    lines: broadcast::Sender<String>,
}

impl VConsole {
    /// Connects to the game's console port, retrying until `deadline` passed.
    pub async fn connect(port: u16, deadline: Duration) -> Result<Self, VConsoleError> {
        let until = Instant::now() + deadline;
        let stream = loop {
            match TcpStream::connect(("127.0.0.1", port)).await {
                Ok(s) => break s,
                Err(_) if Instant::now() < until => tokio::time::sleep(Duration::from_millis(100)).await,
                Err(source) => return Err(VConsoleError::Connect { port, source }),
            }
        };
        stream.set_nodelay(true).map_err(|source| VConsoleError::Connect { port, source })?;
        let (reader, writer) = stream.into_split();
        let (lines, _) = broadcast::channel(16_384);
        tokio::spawn(read_loop(reader, lines.clone()));
        Ok(Self { writer: Mutex::new(writer), lines })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.lines.subscribe()
    }

    pub async fn send(&self, command: &str) -> Result<(), VConsoleError> {
        let packet = encode_command(command)?;
        tracing::debug!("> {command}");
        self.writer.lock().await.write_all(&packet).await.map_err(VConsoleError::Send)
    }

    /// Sends `command` and waits for a console line for which `matcher` returns `Some`.
    pub async fn request<T>(&self, command: &str, timeout: Duration, matcher: impl FnMut(&str) -> Option<T>) -> Result<T, VConsoleError> {
        let rx = self.subscribe();
        self.send(command).await?;
        wait_for(rx, timeout, matcher).await
    }

    /// Round-trips an `echo` so that all previously sent commands have been executed.
    pub async fn sync(&self, timeout: Duration) -> Result<(), VConsoleError> {
        let token = format!("dlr_sync_{}", SYNC_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
        self.request(&format!("echo {token}"), timeout, |line| (line == token).then_some(())).await
    }
}

/// Waits for a console line for which `matcher` returns `Some`.
pub async fn wait_for<T>(mut rx: broadcast::Receiver<String>, timeout: Duration, mut matcher: impl FnMut(&str) -> Option<T>) -> Result<T, VConsoleError> {
    let until = Instant::now() + timeout;
    loop {
        let line = match tokio::time::timeout_at(until, rx.recv()).await {
            Err(_) => return Err(VConsoleError::Timeout(timeout)),
            Ok(Ok(line)) => line,
            Ok(Err(broadcast::error::RecvError::Lagged(n))) => {
                tracing::warn!("console reader lagged, {n} lines dropped");
                continue;
            }
            Ok(Err(broadcast::error::RecvError::Closed)) => return Err(VConsoleError::Closed),
        };
        if line == CLOSED_MARKER {
            return Err(VConsoleError::Closed);
        }
        if let Some(v) = matcher(&line) {
            return Ok(v);
        }
    }
}

async fn read_loop(mut reader: OwnedReadHalf, lines: broadcast::Sender<String>) {
    let mut decoder = Decoder::default();
    let mut chunk = vec![0u8; 1 << 16];
    loop {
        let n = match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let Some(data) = chunk.get(..n) else { break };
        match decoder.feed(data) {
            Ok(texts) => {
                for text in texts {
                    for line in text.lines().map(str::trim_end).filter(|l| !l.is_empty()) {
                        tracing::trace!(target: "game", "{line}");
                        // no receivers is fine
                        let _ = lines.send(line.to_owned());
                    }
                }
            }
            Err(e) => {
                tracing::warn!("{e}");
                break;
            }
        }
    }
    tracing::info!("vconsole connection closed");
    let _ = lines.send(CLOSED_MARKER.to_owned());
}

fn encode_command(command: &str) -> Result<Vec<u8>, VConsoleError> {
    if command.contains(['\n', '\r', '\0']) {
        return Err(VConsoleError::InvalidCommand(command.to_owned()));
    }
    let len = u16::try_from(HEADER_LEN + command.len() + 1).map_err(|_| VConsoleError::InvalidCommand(command.to_owned()))?;
    let mut packet = Vec::with_capacity(usize::from(len));
    packet.extend_from_slice(b"CMND");
    packet.extend_from_slice(&VERSION);
    packet.extend_from_slice(&len.to_be_bytes());
    packet.extend_from_slice(&[0, 0]);
    packet.extend_from_slice(command.as_bytes());
    packet.push(0);
    Ok(packet)
}

#[derive(Debug, thiserror::Error)]
#[error("invalid vconsole packet length {0}")]
struct InvalidPacket(usize);

/// Incremental decoder for the console stream; returns the text of complete `PRNT` packets.
#[derive(Default)]
struct Decoder {
    buf: Vec<u8>,
}

impl Decoder {
    fn feed(&mut self, data: &[u8]) -> Result<Vec<String>, InvalidPacket> {
        self.buf.extend_from_slice(data);
        let mut texts = Vec::new();
        let mut off = 0;
        while let Some(header) = self.buf.get(off..off + HEADER_LEN) {
            let (kind, rest) = header.split_at(4);
            let len = match rest {
                [_, _, _, _, hi, lo, ..] => usize::from(u16::from_be_bytes([*hi, *lo])),
                _ => return Err(InvalidPacket(0)),
            };
            if len < HEADER_LEN {
                return Err(InvalidPacket(len));
            }
            let Some(body) = self.buf.get(off + HEADER_LEN..off + len) else { break };
            if kind == b"PRNT"
                && let Some(text) = body.get(PRNT_TEXT_OFFSET..)
            {
                let end = text.iter().position(|&b| b == 0).unwrap_or(text.len());
                texts.push(String::from_utf8_lossy(text.get(..end).unwrap_or_default()).into_owned());
            }
            off += len;
        }
        self.buf.drain(..off);
        Ok(texts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prnt(text: &str) -> Vec<u8> {
        let mut body = vec![0u8; PRNT_TEXT_OFFSET];
        body.extend_from_slice(text.as_bytes());
        body.push(0);
        let mut p = b"PRNT".to_vec();
        p.extend_from_slice(&VERSION);
        p.extend_from_slice(&u16::try_from(HEADER_LEN + body.len()).unwrap().to_be_bytes());
        p.extend_from_slice(&[0, 0]);
        p.extend_from_slice(&body);
        p
    }

    #[test]
    fn encodes_commands() {
        let p = encode_command("echo hi").unwrap();
        assert_eq!(&p[..8], b"CMND\x00\xd4\x00\x00");
        assert_eq!(u16::from_be_bytes([p[8], p[9]]) as usize, p.len());
        assert!(p.ends_with(b"echo hi\0"));
        assert!(encode_command("echo a\nquit").is_err());
    }

    #[test]
    fn decodes_split_and_coalesced_packets() {
        let mut data = prnt("hello");
        data.extend(prnt("world\n"));
        let mut d = Decoder::default();
        let mut out = Vec::new();
        for b in &data {
            out.extend(d.feed(std::slice::from_ref(b)).unwrap());
        }
        assert_eq!(out, ["hello", "world\n"]);
        assert_eq!(Decoder::default().feed(&data).unwrap(), out);
    }

    #[test]
    fn rejects_bad_length() {
        let mut p = prnt("x");
        p[8] = 0;
        p[9] = 4;
        assert!(Decoder::default().feed(&p).is_err());
    }
}
