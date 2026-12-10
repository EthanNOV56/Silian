//! Minimal, strict RFC 6455 Reverse WebSocket server implementation over Tokio TCP.
//! Enforces exact HTTP status codes during Upgrade (404 path, 401 token, 403 account/role)
//! and splits cleanly into independent async reader and writer halves.

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use std::{collections::BTreeMap, io};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf},
    net::TcpStream,
    time::{Duration, timeout},
};

const WS_GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const MAX_HTTP_HEADER_BYTES: usize = 16 * 1024;

/// Pure-Rust RFC 3174 SHA-1 used exclusively for RFC 6455 Sec-WebSocket-Accept handshake.
fn sha1(input: &[u8]) -> [u8; 20] {
    let mut h0: u32 = 0x67452301;
    let mut h1: u32 = 0xEFCDAB89;
    let mut h2: u32 = 0x98BADCFE;
    let mut h3: u32 = 0x10325476;
    let mut h4: u32 = 0xC3D2E1F0;

    let bit_len = (input.len() as u64).wrapping_mul(8);
    let mut data = input.to_vec();
    data.push(0x80);
    while (data.len() % 64) != 56 {
        data.push(0);
    }
    data.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in data.as_chunks::<64>().0 {
        let mut w = [0u32; 80];
        for (slot, bytes4) in w.iter_mut().take(16).zip(chunk.as_chunks::<4>().0) {
            *slot = u32::from_be_bytes(*bytes4);
        }
        for i in 16..80 {
            let v = (w.get(i - 3).copied().unwrap_or(0)
                ^ w.get(i - 8).copied().unwrap_or(0)
                ^ w.get(i - 14).copied().unwrap_or(0)
                ^ w.get(i - 16).copied().unwrap_or(0))
            .rotate_left(1);
            if let Some(slot) = w.get_mut(i) {
                *slot = v;
            }
        }
        let (mut a, mut b, mut c, mut d, mut e) = (h0, h1, h2, h3, h4);
        for (i, &wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1u32),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDCu32),
                _ => (b ^ c ^ d, 0xCA62C1D6u32),
            };
            let temp = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = temp;
        }
        h0 = h0.wrapping_add(a);
        h1 = h1.wrapping_add(b);
        h2 = h2.wrapping_add(c);
        h3 = h3.wrapping_add(d);
        h4 = h4.wrapping_add(e);
    }

    let mut out = [0u8; 20];
    for (dst, word) in out
        .as_chunks_mut::<4>()
        .0
        .iter_mut()
        .zip([h0, h1, h2, h3, h4])
    {
        *dst = word.to_be_bytes();
    }
    out
}

fn websocket_accept(key: &str) -> String {
    let mut buf = Vec::with_capacity(key.len() + WS_GUID.len());
    buf.extend_from_slice(key.as_bytes());
    buf.extend_from_slice(WS_GUID.as_bytes());
    BASE64.encode(sha1(&buf))
}

async fn write_http_error(stream: &mut TcpStream, code: u16, reason: &str, body: &str) {
    let resp = format!(
        "HTTP/1.1 {code} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.write_all(resp.as_bytes()).await;
    let _ = stream.shutdown().await;
}

pub enum HandshakeReject {
    Http(u16, String),
    Io(io::Error),
}

pub async fn accept_upgrade(
    mut stream: TcpStream,
    expected_path: &str,
    expected_token: &str,
    expected_self_id: &str,
    expected_role: &str,
) -> Result<(WsReader, WsWriter), HandshakeReject> {
    let mut buf = Vec::with_capacity(1024);
    let header_end = loop {
        if buf.len() >= MAX_HTTP_HEADER_BYTES {
            write_http_error(&mut stream, 400, "Bad Request", "headers too large").await;
            return Err(HandshakeReject::Http(400, "headers_too_large".into()));
        }
        let mut tmp = [0u8; 1024];
        let n = match timeout(Duration::from_secs(5), stream.read(&mut tmp)).await {
            Ok(Ok(0)) => {
                return Err(HandshakeReject::Io(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "eof during handshake",
                )));
            }
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(HandshakeReject::Io(e)),
            Err(_) => {
                write_http_error(&mut stream, 408, "Request Timeout", "handshake timeout").await;
                return Err(HandshakeReject::Http(408, "handshake_timeout".into()));
            }
        };
        if let Some(chunk) = tmp.get(..n) {
            buf.extend_from_slice(chunk);
        }
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos;
        }
    };

    let head_bytes = buf.get(..header_end).unwrap_or_default();
    let leftover = buf.get(header_end + 4..).unwrap_or_default().to_vec();
    let head = match std::str::from_utf8(head_bytes) {
        Ok(s) => s,
        Err(_) => {
            write_http_error(&mut stream, 400, "Bad Request", "invalid utf8").await;
            return Err(HandshakeReject::Http(400, "invalid_utf8".into()));
        }
    };
    let mut lines = head.split("\r\n");
    let req_line = lines.next().unwrap_or("");
    let mut parts = req_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("");
    let req_path = raw_target.split('?').next().unwrap_or("");
    if method != "GET" {
        write_http_error(&mut stream, 400, "Bad Request", "method not allowed").await;
        return Err(HandshakeReject::Http(400, "bad_method".into()));
    }
    if req_path != expected_path {
        write_http_error(&mut stream, 404, "Not Found", "unknown path").await;
        return Err(HandshakeReject::Http(404, format!("wrong_path:{req_path}")));
    }

    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_owned());
        }
    }

    let auth_ok = headers
        .get("authorization")
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|tok| {
            silian_protocol::constant_time_eq(tok.as_bytes(), expected_token.as_bytes())
        });
    if !auth_ok {
        write_http_error(&mut stream, 401, "Unauthorized", "invalid bearer token").await;
        return Err(HandshakeReject::Http(401, "invalid_token".into()));
    }

    let self_id = headers.get("x-self-id").map(String::as_str).unwrap_or("");
    if self_id != expected_self_id {
        write_http_error(&mut stream, 403, "Forbidden", "mismatched X-Self-ID").await;
        return Err(HandshakeReject::Http(
            403,
            format!("wrong_self_id:{self_id}"),
        ));
    }

    let role = headers
        .get("x-client-role")
        .map(String::as_str)
        .unwrap_or("");
    if role != expected_role {
        write_http_error(&mut stream, 403, "Forbidden", "unsupported X-Client-Role").await;
        return Err(HandshakeReject::Http(403, format!("wrong_role:{role}")));
    }

    let upgrade_ok = headers
        .get("upgrade")
        .is_some_and(|v| v.eq_ignore_ascii_case("websocket"));
    let ws_key = headers
        .get("sec-websocket-key")
        .filter(|k| !k.trim().is_empty());
    let (true, Some(key)) = (upgrade_ok, ws_key) else {
        write_http_error(&mut stream, 400, "Bad Request", "missing websocket upgrade").await;
        return Err(HandshakeReject::Http(400, "missing_upgrade".into()));
    };

    let accept = websocket_accept(key);
    let resp = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream
        .write_all(resp.as_bytes())
        .await
        .map_err(HandshakeReject::Io)?;

    let (read_half, write_half) = tokio::io::split(stream);
    Ok((
        WsReader {
            read: read_half,
            buf: leftover,
            pos: 0,
        },
        WsWriter { write: write_half },
    ))
}

#[derive(Debug)]
pub enum WsMessage {
    Text(String),
    Ping(Vec<u8>),
    Pong(Vec<u8>),
    Close,
}

pub struct WsReader {
    read: ReadHalf<TcpStream>,
    buf: Vec<u8>,
    pos: usize,
}

impl WsReader {
    async fn read_exact_bytes(&mut self, dst: &mut [u8]) -> io::Result<()> {
        let mut filled = 0;
        while filled < dst.len() {
            if self.pos < self.buf.len() {
                let avail = self.buf.len() - self.pos;
                let take = avail.min(dst.len() - filled);
                let Some(dst_slice) = dst.get_mut(filled..filled + take) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ws buffer dst slice bounds",
                    ));
                };
                let Some(src_slice) = self.buf.get(self.pos..self.pos + take) else {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ws buffer src slice bounds",
                    ));
                };
                dst_slice.copy_from_slice(src_slice);
                self.pos += take;
                filled += take;
                if self.pos == self.buf.len() {
                    self.buf.clear();
                    self.pos = 0;
                }
            } else {
                let Some(rem) = dst.get_mut(filled..) else {
                    break;
                };
                let n = self.read.read(rem).await?;
                if n == 0 {
                    return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "ws eof"));
                }
                filled += n;
            }
        }
        Ok(())
    }

    pub async fn read_message(&mut self, max_bytes: usize) -> io::Result<WsMessage> {
        let mut assembled: Vec<u8> = Vec::new();
        let mut in_fragment = false;
        loop {
            let mut hdr = [0u8; 2];
            self.read_exact_bytes(&mut hdr).await?;
            let fin = (hdr[0] & 0x80) != 0;
            let opcode = hdr[0] & 0x0F;
            let masked = (hdr[1] & 0x80) != 0;
            let len7 = (hdr[1] & 0x7F) as u64;
            let payload_len: usize = match len7 {
                0..=125 => len7 as usize,
                126 => {
                    let mut b = [0u8; 2];
                    self.read_exact_bytes(&mut b).await?;
                    u16::from_be_bytes(b) as usize
                }
                127 => {
                    let mut b = [0u8; 8];
                    self.read_exact_bytes(&mut b).await?;
                    let v = u64::from_be_bytes(b);
                    usize::try_from(v).map_err(|_| {
                        io::Error::new(io::ErrorKind::InvalidData, "frame length overflow")
                    })?
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "invalid websocket length code",
                    ));
                }
            };
            if payload_len > max_bytes || assembled.len().saturating_add(payload_len) > max_bytes {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "frame exceeds max_frame_bytes",
                ));
            }
            let mask = if masked {
                let mut m = [0u8; 4];
                self.read_exact_bytes(&mut m).await?;
                Some(m)
            } else {
                None
            };
            let mut payload = vec![0u8; payload_len];
            if payload_len > 0 {
                self.read_exact_bytes(&mut payload).await?;
            }
            if let Some(m) = mask {
                for (b, mask_byte) in payload.iter_mut().zip(m.into_iter().cycle()) {
                    *b ^= mask_byte;
                }
            }
            match opcode {
                0x8 => return Ok(WsMessage::Close),
                0x9 => return Ok(WsMessage::Ping(payload)),
                0xA => return Ok(WsMessage::Pong(payload)),
                0x1 => {
                    if in_fragment {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unexpected new text frame during fragment",
                        ));
                    }
                    assembled = payload;
                    if fin {
                        let text = String::from_utf8(assembled).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidData, "invalid utf8 in text frame")
                        })?;
                        return Ok(WsMessage::Text(text));
                    }
                    in_fragment = true;
                }
                0x0 => {
                    if !in_fragment {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unexpected continuation frame",
                        ));
                    }
                    assembled.extend_from_slice(&payload);
                    if fin {
                        let text = String::from_utf8(assembled).map_err(|_| {
                            io::Error::new(io::ErrorKind::InvalidData, "invalid utf8 in text frame")
                        })?;
                        return Ok(WsMessage::Text(text));
                    }
                }
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("unsupported ws opcode {opcode}"),
                    ));
                }
            }
        }
    }
}

pub struct WsWriter {
    write: WriteHalf<TcpStream>,
}

impl WsWriter {
    async fn send_frame(&mut self, opcode: u8, payload: &[u8]) -> io::Result<()> {
        let mut header = Vec::with_capacity(10);
        header.push(0x80 | (opcode & 0x0F));
        let len = payload.len();
        if len <= 125 {
            header.push(len as u8);
        } else if len <= 65535 {
            header.push(126);
            header.extend_from_slice(&(len as u16).to_be_bytes());
        } else {
            header.push(127);
            header.extend_from_slice(&(len as u64).to_be_bytes());
        }
        self.write.write_all(&header).await?;
        if !payload.is_empty() {
            self.write.write_all(payload).await?;
        }
        self.write.flush().await
    }

    pub async fn send_text(&mut self, text: &str) -> io::Result<()> {
        self.send_frame(0x1, text.as_bytes()).await
    }

    pub async fn send_pong(&mut self, payload: &[u8]) -> io::Result<()> {
        self.send_frame(0xA, payload).await
    }

    pub async fn send_close(&mut self) -> io::Result<()> {
        let _ = self.send_frame(0x8, &[]).await;
        self.write.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rfc6455_accept_vector() {
        // Official RFC 6455 Section 1.3 test vector.
        assert_eq!(
            websocket_accept("dGhlIHNhbXBsZSBub25jZQ=="),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );
    }
}
