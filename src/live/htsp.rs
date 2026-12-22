use std::time::Duration;

use anyhow::{Result, anyhow, ensure};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    time::timeout,
};
use url::{Host, Url};

const HTSP_PORT: u16 = 9982;
const HTTP_PORT: u16 = 9981;
// getTicket was added in HTSP v5 and the HTTP webroot in v8.
const HTSP_VERSION: u32 = 8;
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_FRAME: u32 = 16 * 1024;
const S64: u8 = 2;
const STR: u8 = 3;
const INVALID_REPLY: &str = "Tvheadend sent an invalid HTSP reply";

pub(super) fn channel(url: &Url) -> Result<u32> {
    let path = url.path();
    path.strip_prefix("/channel/")
        .or_else(|| path.strip_prefix("/channelid/"))
        .or_else(|| path.strip_prefix('/'))
        .and_then(numeric_id)
        .ok_or_else(|| anyhow!("An HTSP URL must specify a positive numeric channel ID"))
}

fn numeric_id(id: &str) -> Option<u32> {
    if !id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    id.parse().ok().filter(|&id| id != 0)
}

pub(super) async fn resolve(url: &Url) -> Result<String> {
    let id = channel(url)?;
    let host = url.host_str().ok_or_else(|| anyhow!("Invalid HTSP host"))?;
    let http = Url::parse(&format!("http://{host}/")).map_err(|_| anyhow!("Invalid HTSP host"))?;
    timeout(
        RESOLVE_TIMEOUT,
        stream_url(http, url.port().unwrap_or(HTSP_PORT), id),
    )
    .await
    .map_err(|_| anyhow!("Timed out requesting an HTSP stream from Tvheadend"))?
}

async fn stream_url(mut http: Url, htsp_port: u16, id: u32) -> Result<String> {
    // Use the canonical HTTP host for the HTSP connection too (including IP literals).
    let mut socket = match http.host().ok_or_else(|| anyhow!("Invalid HTSP host"))? {
        Host::Domain(host) => TcpStream::connect((host, htsp_port)).await,
        Host::Ipv4(host) => TcpStream::connect((host, htsp_port)).await,
        Host::Ipv6(host) => TcpStream::connect((host, htsp_port)).await,
    }
    .map_err(|_| anyhow!("Could not connect to Tvheadend over HTSP"))?;

    let mut frame = Vec::new();
    request(&mut frame, b"hello", 1);
    int_field(&mut frame, b"htspversion", HTSP_VERSION);
    field(&mut frame, STR, b"clientname", b"LineUp");
    field(
        &mut frame,
        STR,
        b"clientversion",
        env!("CARGO_PKG_VERSION").as_bytes(),
    );
    let [version, port, lowercase_port, webroot] = reply(
        &mut socket,
        &mut frame,
        1,
        [b"htspversion", b"httpPort", b"httpport", b"webroot"],
    )
    .await?;
    ensure!(
        required(version)?.uint()? >= 5,
        "Tvheadend does not support HTSP stream tickets"
    );
    ensure!(port.is_none() || lowercase_port.is_none(), INVALID_REPLY);
    let port = match port.or(lowercase_port) {
        Some(port) => u16::try_from(port.uint()?)
            .ok()
            .filter(|&port| port != 0)
            .ok_or_else(|| anyhow!(INVALID_REPLY))?,
        None => HTTP_PORT,
    };
    http.set_port(Some(port))
        .map_err(|_| anyhow!(INVALID_REPLY))?;
    if let Some(webroot) = webroot {
        let webroot = webroot.text()?;
        if !matches!(webroot, "" | "/") {
            ensure!(
                webroot.len() <= 512
                    && webroot.strip_prefix('/').is_some_and(|segments| {
                        segments.split('/').all(|segment| {
                            !matches!(segment, "" | "." | "..") && segment.bytes().all(unreserved)
                        })
                    }),
                INVALID_REPLY
            );
            http.set_path(webroot);
        }
    }

    request(&mut frame, b"getTicket", 2);
    int_field(&mut frame, b"channelId", id);
    let [path, ticket] = reply(&mut socket, &mut frame, 2, [b"path", b"ticket"]).await?;
    // Tvheadend issues this ticket for the numeric channel route, before any webroot.
    let channel_segment = required(path)?
        .text()?
        .strip_prefix("/stream/channelid/")
        .filter(|segment| numeric_id(segment) == Some(id))
        .ok_or_else(|| anyhow!(INVALID_REPLY))?;
    let ticket = required(ticket)?.text()?;
    ensure!(
        !ticket.is_empty() && ticket.len() <= 256 && ticket.bytes().all(unreserved),
        INVALID_REPLY
    );

    http.path_segments_mut()
        .map_err(|_| anyhow!(INVALID_REPLY))?
        .pop_if_empty()
        .extend(["stream", "channelid", channel_segment]);
    http.query_pairs_mut().append_pair("ticket", ticket);
    Ok(http.into())
}

fn unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

fn request(frame: &mut Vec<u8>, method: &[u8], seq: u32) {
    frame.clear();
    frame.extend_from_slice(&[0; 4]); // Frame length, filled in before sending.
    field(frame, STR, b"method", method);
    int_field(frame, b"seq", seq);
}

fn field(frame: &mut Vec<u8>, kind: u8, name: &[u8], data: &[u8]) {
    frame.extend_from_slice(&[kind, name.len() as u8]);
    frame.extend_from_slice(&(data.len() as u32).to_be_bytes());
    frame.extend_from_slice(name);
    frame.extend_from_slice(data);
}

fn int_field(frame: &mut Vec<u8>, name: &[u8], value: u32) {
    // Unlike the frame and field lengths, integer payloads are little endian and unpadded.
    let bytes = value.to_le_bytes();
    let len = (u32::BITS - value.leading_zeros()).div_ceil(8) as usize;
    field(frame, S64, name, &bytes[..len]);
}

#[derive(Clone, Copy)]
struct Field<'a> {
    kind: u8,
    data: &'a [u8],
}

impl<'a> Field<'a> {
    fn uint(self) -> Result<u32> {
        ensure!(self.kind == S64 && self.data.len() <= 8, INVALID_REPLY);
        let value = self
            .data
            .iter()
            .rev()
            .fold(0u64, |n, &b| (n << 8) | u64::from(b));
        u32::try_from(value).map_err(|_| anyhow!(INVALID_REPLY))
    }

    fn text(self) -> Result<&'a str> {
        ensure!(self.kind == STR, INVALID_REPLY);
        std::str::from_utf8(self.data).map_err(|_| anyhow!(INVALID_REPLY))
    }
}

fn required(field: Option<Field<'_>>) -> Result<Field<'_>> {
    field.ok_or_else(|| anyhow!(INVALID_REPLY))
}

async fn reply<'a, const N: usize>(
    socket: &mut TcpStream,
    frame: &'a mut Vec<u8>,
    seq: u32,
    names: [&[u8]; N],
) -> Result<[Option<Field<'a>>; N]> {
    let len = (frame.len() - 4) as u32;
    frame[..4].copy_from_slice(&len.to_be_bytes());
    socket
        .write_all(frame)
        .await
        .map_err(|_| anyhow!("Could not send an HTSP request to Tvheadend"))?;

    let read_error = |_| anyhow!("Could not read the HTSP reply from Tvheadend");
    let len = socket.read_u32().await.map_err(read_error)?;
    ensure!((1..=MAX_FRAME).contains(&len), INVALID_REPLY);
    frame.resize(len as usize, 0);
    socket.read_exact(frame).await.map_err(read_error)?;

    let mut body = frame.as_slice();
    let mut fields = [None; N];
    let mut sequence = None;
    let mut denied = false;
    let mut rejected = false;
    while !body.is_empty() {
        let (&[kind, namelen, a, b, c, d], rest) = body
            .split_first_chunk()
            .ok_or_else(|| anyhow!(INVALID_REPLY))?;
        let (name, rest) = rest
            .split_at_checked(namelen as usize)
            .ok_or_else(|| anyhow!(INVALID_REPLY))?;
        let len = u32::from_be_bytes([a, b, c, d]) as usize;
        let (data, rest) = rest
            .split_at_checked(len)
            .ok_or_else(|| anyhow!(INVALID_REPLY))?;
        body = rest;
        let field = Field { kind, data };
        match name {
            b"seq" => ensure!(sequence.replace(field.uint()?).is_none(), INVALID_REPLY),
            b"noaccess" => denied |= field.uint()? != 0,
            b"error" => rejected = true,
            _ => {
                if let Some(index) = names.iter().position(|&n| n == name) {
                    ensure!(fields[index].replace(field).is_none(), INVALID_REPLY);
                }
            }
        }
    }
    ensure!(sequence == Some(seq), INVALID_REPLY);
    ensure!(!denied, "Tvheadend denied access to the HTSP stream");
    ensure!(!rejected, "Tvheadend rejected the HTSP request");
    Ok(fields)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[test]
    fn parses_only_positive_numeric_channel_paths() {
        for (path, id) in [
            ("/42", 42),
            ("/channel/00042", 42),
            ("/channelid/4294967295", u32::MAX),
        ] {
            let url = Url::parse(&format!("htsp://camera.local{path}")).unwrap();
            assert_eq!(channel(&url).unwrap(), id);
        }
        for path in [
            "/",
            "/0",
            "/-1",
            "/+1",
            "/%31",
            "/4294967296",
            "/channel/42/",
            "/stream/42",
        ] {
            let url = Url::parse(&format!("htsp://camera.local{path}")).unwrap();
            assert!(channel(&url).is_err(), "{path}");
        }
    }

    async fn read_frame(socket: &mut TcpStream) -> Vec<u8> {
        let len = socket.read_u32().await.unwrap();
        assert!(len <= MAX_FRAME);
        let mut frame = vec![0; len as usize];
        socket.read_exact(&mut frame).await.unwrap();
        frame
    }

    async fn send_frame(socket: &mut TcpStream, prefix: &[u8], body: &[u8]) {
        socket
            .write_u32((prefix.len() + body.len()) as u32)
            .await
            .unwrap();
        socket.write_all(prefix).await.unwrap();
        socket.write_all(body).await.unwrap();
    }

    async fn ticket_exchange(hello_fields: &[u8], ticket_fields: &[u8]) -> Result<String> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = Url::parse(&format!("htsp://{addr}/channel/1337")).unwrap();
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let hello = read_frame(&mut socket).await;
            assert!(hello.starts_with(
                b"\
                \x03\x06\0\0\0\x05methodhello\
                \x02\x03\0\0\0\x01seq\x01\
                \x02\x0b\0\0\0\x01htspversion\x08"
            ));
            send_frame(
                &mut socket,
                b"\x02\x03\0\0\0\x01seq\x01\x02\x0b\0\0\0\x01htspversion\x2e",
                hello_fields,
            )
            .await;
            assert_eq!(
                read_frame(&mut socket).await,
                b"\x03\x06\0\0\0\x09methodgetTicket\
                  \x02\x03\0\0\0\x01seq\x02\
                  \x02\x09\0\0\0\x02channelId\x39\x05"
            );
            send_frame(&mut socket, b"\x02\x03\0\0\0\x01seq\x02", ticket_fields).await;
        };
        let (result, ()) = timeout(RESOLVE_TIMEOUT, async {
            tokio::join!(resolve(&url), server)
        })
        .await
        .unwrap();
        result
    }

    #[tokio::test]
    async fn resolves_native_ticket_with_http_default_or_advertised_authority() {
        let ticket = b"\x03\x04\0\0\0\x16path/stream/channelid/1337\x03\x06\0\0\0\x03ticketabc";
        assert_eq!(
            ticket_exchange(b"", ticket).await.unwrap(),
            "http://127.0.0.1:9981/stream/channelid/1337?ticket=abc"
        );
        let hello = b"\x02\x08\0\0\0\x02httpPort\x11\x27\x03\x07\0\0\0\x08webroot/tvh/net";
        assert_eq!(
            ticket_exchange(hello, ticket).await.unwrap(),
            "http://127.0.0.1:10001/tvh/net/stream/channelid/1337?ticket=abc"
        );
    }

    #[tokio::test]
    async fn rejects_external_paths_and_query_injection() {
        for ticket in [
            b"\x03\x04\0\0\0\x0epath//another.host\x03\x06\0\0\0\x03ticketabc".as_slice(),
            b"\x03\x04\0\0\0\x16path/stream/channelid/1338\x03\x06\0\0\0\x03ticketabc",
            b"\x03\x04\0\0\0\x16path/stream/channelid/1337\x03\x06\0\0\0\x07ticketabc&x=1",
        ] {
            assert_eq!(
                ticket_exchange(b"", ticket).await.unwrap_err().to_string(),
                INVALID_REPLY
            );
        }
    }

    #[tokio::test]
    async fn does_not_echo_tvheadend_error_details() {
        let error = ticket_exchange(b"", b"\x03\x05\0\0\0\x06errorsecret")
            .await
            .unwrap_err();
        assert_eq!(error.to_string(), "Tvheadend rejected the HTSP request");
    }

    #[tokio::test]
    async fn rejects_oversized_reply_before_waiting_for_payload() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = Url::parse(&format!("htsp://{addr}/1")).unwrap();
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            read_frame(&mut socket).await;
            socket.write_u32(MAX_FRAME + 1).await.unwrap();
            assert_eq!(
                socket.read_u8().await.unwrap_err().kind(),
                std::io::ErrorKind::UnexpectedEof
            );
        };
        let (result, ()) = timeout(RESOLVE_TIMEOUT, async {
            tokio::join!(resolve(&url), server)
        })
        .await
        .unwrap();
        assert_eq!(result.unwrap_err().to_string(), INVALID_REPLY);
    }
}
