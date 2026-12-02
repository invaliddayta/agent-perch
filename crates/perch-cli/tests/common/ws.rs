//! A minimal blocking WebSocket client (std only), as in perch-web's tests.

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

pub struct Ws {
    s: TcpStream,
    buf: Vec<u8>,
}

pub enum Frame {
    Text(String),
    Binary(Vec<u8>),
    Close(u16),
}

impl Ws {
    /// Upgrade; `Err(response)` when the server did not switch protocols.
    pub fn connect(addr: SocketAddr, path: &str, origin: Option<&str>) -> Result<Ws, String> {
        let mut s = TcpStream::connect(addr).map_err(|e| e.to_string())?;
        s.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
        let origin = origin.map(|o| format!("Origin: {o}\r\n")).unwrap_or_default();
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n{origin}\r\n"
        );
        s.write_all(req.as_bytes()).map_err(|e| e.to_string())?;
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if s.read(&mut b).unwrap_or(0) == 0 {
                break;
            }
            head.push(b[0]);
        }
        let head = String::from_utf8_lossy(&head).into_owned();
        if !head.starts_with("HTTP/1.1 101") {
            s.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
            let mut rest = Vec::new();
            let _ = s.read_to_end(&mut rest);
            return Err(format!("{head}{}", String::from_utf8_lossy(&rest)));
        }
        Ok(Ws { s, buf: Vec::new() })
    }

    pub fn set_timeout(&self, d: Duration) {
        let _ = self.s.set_read_timeout(Some(d));
    }

    fn send(&mut self, op: u8, data: &[u8]) {
        let mut f = vec![0x80 | op];
        let n = data.len();
        if n < 126 {
            f.push(0x80 | n as u8);
        } else if n < 65536 {
            f.push(0x80 | 126);
            f.extend_from_slice(&(n as u16).to_be_bytes());
        } else {
            f.push(0x80 | 127);
            f.extend_from_slice(&(n as u64).to_be_bytes());
        }
        let mask = [1u8, 2, 3, 4];
        f.extend_from_slice(&mask);
        f.extend(data.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        let _ = self.s.write_all(&f);
    }
    pub fn text(&mut self, t: &str) {
        self.send(1, t.as_bytes());
    }
    pub fn binary(&mut self, d: &[u8]) {
        self.send(2, d);
    }
    pub fn close(&mut self) {
        self.send(8, &1000u16.to_be_bytes());
    }

    fn fill(&mut self, n: usize) -> bool {
        let mut b = [0u8; 65536];
        while self.buf.len() < n {
            match self.s.read(&mut b) {
                Ok(0) | Err(_) => return false,
                Ok(k) => self.buf.extend_from_slice(&b[..k]),
            }
        }
        true
    }

    /// The next data or close frame (pings answered); `None` when the connection ended or the
    /// read timed out.
    pub fn next(&mut self) -> Option<Frame> {
        loop {
            if !self.fill(2) {
                return None;
            }
            let op = self.buf[0] & 0x0f;
            let mut len = (self.buf[1] & 0x7f) as usize;
            let mut off = 2;
            if len == 126 {
                if !self.fill(4) {
                    return None;
                }
                len = u16::from_be_bytes([self.buf[2], self.buf[3]]) as usize;
                off = 4;
            } else if len == 127 {
                if !self.fill(10) {
                    return None;
                }
                len = u64::from_be_bytes(self.buf[2..10].try_into().unwrap()) as usize;
                off = 10;
            }
            if !self.fill(off + len) {
                return None;
            }
            let data: Vec<u8> = self.buf[off..off + len].to_vec();
            self.buf.drain(..off + len);
            match op {
                1 => return Some(Frame::Text(String::from_utf8_lossy(&data).into_owned())),
                2 => return Some(Frame::Binary(data)),
                8 => {
                    return Some(Frame::Close(if data.len() >= 2 {
                        u16::from_be_bytes([data[0], data[1]])
                    } else {
                        1005
                    }));
                }
                9 => self.send(10, &data),
                _ => {}
            }
        }
    }
}
