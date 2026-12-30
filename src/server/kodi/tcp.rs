use std::{io, net::SocketAddr, time::Duration};

use axum::{Extension, Router};
use bytes::{Buf, Bytes, BytesMut};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::{Semaphore, mpsc},
    task::JoinSet,
    time::{self, Instant},
};
use tokio_util::sync::CancellationToken;

use super::{
    Frame, IO_TIMEOUT, MAX_MESSAGE, Observation, Peer, STREAMS, ScopedListener, WebState, stream,
};

const TCP_PREFACE_WAIT: Duration = Duration::from_millis(300);
static TCP_SOCKETS: Semaphore = Semaphore::const_new(24);

/// The optional Kodi TCP port accepts raw JSON, plus WS via the same HTTP boundary
/// as the main listener. A permit stays with the socket, including across upgrades.
struct Accepted {
    io: TcpStream,
    _permit: tokio::sync::SemaphorePermit<'static>,
}

impl AsyncRead for Accepted {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_read(cx, buf)
    }
}

impl AsyncWrite for Accepted {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<io::Result<usize>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_write(cx, buf)
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_flush(cx)
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        std::pin::Pin::new(&mut self.get_mut().io).poll_shutdown(cx)
    }
}

struct Upgrades {
    incoming: mpsc::Receiver<(Accepted, SocketAddr)>,
    address: SocketAddr,
}

impl axum::serve::Listener for Upgrades {
    type Io = Accepted;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        match self.incoming.recv().await {
            Some(accepted) => accepted,
            None => std::future::pending().await,
        }
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        Ok(self.address)
    }
}

pub(crate) async fn serve_tcp(
    listener: TcpListener,
    web: WebState,
    ws_router: Router,
) -> io::Result<()> {
    let (upgrades, incoming) = mpsc::channel(8);
    let address = listener.local_addr()?;
    let stop = CancellationToken::new();
    let _close = stop.clone().drop_guard();
    let accept = async move {
        let mut clients = JoinSet::new();
        loop {
            let (io, peer) = tokio::select! {
                result = listener.accept() => result?,
                _ = clients.join_next(), if !clients.is_empty() => continue,
            };
            let Ok(permit) = TCP_SOCKETS.try_acquire() else {
                continue;
            };
            let upgrades = upgrades.clone();
            let web = web.clone();
            let observation = Observation::new(&web);
            clients.spawn(async move {
                let socket = Accepted {
                    io,
                    _permit: permit,
                };
                let mut first = [0];
                let before = time::timeout(TCP_PREFACE_WAIT, socket.io.peek(&mut first)).await;
                if matches!(before, Ok(Ok(1))) && first[0] == b'G' {
                    let _ = upgrades.try_send((socket, peer));
                // No initial bytes also permits passive announcement subscribers.
                } else if (before.is_err()
                    || matches!(before, Ok(Ok(1))) && framing_start(first[0]))
                    && let Ok(_permit) = STREAMS.try_acquire()
                {
                    stream(web, Raw::new(socket), observation).await;
                }
            });
        }
    };
    let upgrades = ScopedListener::new(Upgrades { incoming, address }, stop.clone());
    let app = ws_router.layer(Extension(stop));
    tokio::select! {
        result = accept => result,
        result = axum::serve(upgrades, app) => result,
    }
}

fn json_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

fn framing_start(byte: u8) -> bool {
    matches!(byte, b'{' | b'[') || json_space(byte)
}

#[derive(Default)]
struct Framing {
    data: BytesMut,
    scanned: usize,
    depth: usize,
    quoted: bool,
    escaped: bool,
}

impl Framing {
    // Kodi sends adjacent objects (or batches) without a delimiter. Scan each byte
    // once, including when a string/escape or a multibyte character crosses reads.
    fn next(&mut self) -> io::Result<Option<Bytes>> {
        if self.scanned == 0 {
            let blanks = self.data.iter().take_while(|&&ch| json_space(ch)).count();
            self.data.advance(blanks);
            match self.data.first() {
                None => return Ok(None),
                Some(b'{' | b'[') => {}
                Some(_) => return Err(io::ErrorKind::InvalidData.into()),
            }
        }
        while self.scanned < self.data.len().min(MAX_MESSAGE) {
            let byte = self.data[self.scanned];
            self.scanned += 1;
            if self.quoted {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.quoted = false;
                }
            } else {
                match byte {
                    b'"' => self.quoted = true,
                    b'{' | b'[' => self.depth += 1,
                    b'}' | b']' => {
                        self.depth -= 1;
                        if self.depth == 0 {
                            let message = self.data.split_to(self.scanned).freeze();
                            self.scanned = 0;
                            return Ok(Some(message));
                        }
                    }
                    _ => {}
                }
            }
        }
        if self.scanned == MAX_MESSAGE {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(None)
    }
}

struct Raw {
    socket: Accepted,
    framing: Framing,
    deadline: Option<Instant>,
}

impl Raw {
    fn new(socket: Accepted) -> Self {
        Self {
            socket,
            framing: Framing::default(),
            deadline: None,
        }
    }

    async fn read(&mut self) -> Option<Bytes> {
        loop {
            if let Some(message) = self.framing.next().ok()? {
                self.deadline = None;
                return Some(message);
            }
            if self.framing.scanned != 0 && self.deadline.is_none() {
                self.deadline = Some(Instant::now() + IO_TIMEOUT);
            }
            let mut chunk = [0; 8192];
            let read = self.socket.read(&mut chunk);
            let n = match self.deadline {
                Some(deadline) => time::timeout_at(deadline, read).await.ok()?.ok()?,
                None => read.await.ok()?,
            };
            if n == 0 {
                return None;
            }
            self.framing.data.extend_from_slice(&chunk[..n]);
        }
    }
}

impl Peer for Raw {
    async fn recv(&mut self) -> Option<Frame> {
        self.read().await.map(Frame::Request)
    }

    async fn send(&mut self, data: Vec<u8>) -> bool {
        matches!(
            time::timeout(IO_TIMEOUT, self.socket.write_all(&data)).await,
            Ok(Ok(()))
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn raw_tcp_frames_a_fragmented_string_and_concatenated_batch() {
        let request = br#"{"jsonrpc":"2.0","id":"escaped \"[}]\"","method":"JSONRPC.Ping"}"#;
        let batch = br#"[{"jsonrpc":"2.0","id":9,"method":"JSONRPC.Ping"}]"#;
        let mut framing = Framing::default();
        for &byte in &request[..request.len() - 1] {
            framing.data.extend_from_slice(&[byte]);
            assert!(framing.next().unwrap().is_none());
        }
        framing
            .data
            .extend_from_slice(&request[request.len() - 1..]);
        framing.data.extend_from_slice(b"\r\n");
        framing.data.extend_from_slice(batch);
        assert_eq!(framing.next().unwrap().unwrap().as_ref(), request);
        assert_eq!(framing.next().unwrap().unwrap().as_ref(), batch);
    }

    #[test]
    fn raw_tcp_rejects_non_kodi_prefaces_and_unfinished_oversize_frames() {
        let mut framing = Framing::default();
        framing.data.extend_from_slice(b"  POST /jsonrpc HTTP/1.1");
        assert_eq!(
            framing.next().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let mut framing = Framing::default();
        framing.data.resize(MAX_MESSAGE, b' ');
        framing.data[0] = b'{';
        assert_eq!(
            framing.next().unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
