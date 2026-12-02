//! Server-Sent Events, parsed the way `PushService.listen` did: lines end at \n, \r or \r\n
//! (`BufferedReader.readLine`); `event:`/`id:`/`data:` fields; an empty line dispatches when
//! there is data; a `:` comment is the server's heartbeat; `retry:` is ignored.

use std::io::{self, Read};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Item {
    Event {
        event: String,
        id: Option<String>,
        data: String,
    },
    Heartbeat,
}

/// The longest line accepted (the server's events are small; this bounds memory).
pub const MAX_LINE: usize = 1 << 20;

pub struct Parser {
    event: String,
    id: Option<String>,
    data: String,
    has_data: bool,
}

impl Default for Parser {
    fn default() -> Self {
        Parser {
            event: "message".into(),
            id: None,
            data: String::new(),
            has_data: false,
        }
    }
}

impl Parser {
    /// One line (without its terminator).
    pub fn line(&mut self, line: &str) -> Option<Item> {
        if line.is_empty() {
            let out = self.has_data.then(|| Item::Event {
                event: std::mem::replace(&mut self.event, "message".into()),
                id: self.id.take(),
                data: std::mem::take(&mut self.data),
            });
            self.event = "message".into();
            self.id = None;
            self.data.clear();
            self.has_data = false;
            return out;
        }
        if let Some(d) = line.strip_prefix("data:") {
            if self.has_data {
                self.data.push('\n');
            }
            self.data.push_str(d.strip_prefix(' ').unwrap_or(d));
            // Java appended only when data was non-empty; an empty first data line adds nothing.
            self.has_data = !self.data.is_empty();
        } else if let Some(e) = line.strip_prefix("event:") {
            self.event = e.trim().to_string();
        } else if let Some(i) = line.strip_prefix("id:") {
            self.id = Some(i.trim().to_string());
        } else if line.starts_with(':') {
            return Some(Item::Heartbeat);
        }
        None
    }
}

/// Splits a byte stream into lines like `BufferedReader.readLine` (UTF-8, lossy).
pub struct Lines<R> {
    r: R,
    buf: Vec<u8>,
    pos: usize,
    len: usize,
    skip_lf: bool,
}

impl<R: Read> Lines<R> {
    pub fn new(r: R) -> Self {
        Lines {
            r,
            buf: vec![0; 8192],
            pos: 0,
            len: 0,
            skip_lf: false,
        }
    }

    /// The next line, or None at the end of the stream.
    pub fn next_line(&mut self) -> io::Result<Option<String>> {
        let mut line = Vec::new();
        loop {
            if self.pos == self.len {
                self.len = self.r.read(&mut self.buf)?;
                self.pos = 0;
                if self.len == 0 {
                    return Ok(
                        (!line.is_empty()).then(|| String::from_utf8_lossy(&line).into_owned())
                    );
                }
            }
            let c = self.buf[self.pos];
            self.pos += 1;
            if self.skip_lf {
                self.skip_lf = false;
                if c == b'\n' {
                    continue;
                }
            }
            match c {
                b'\n' => return Ok(Some(String::from_utf8_lossy(&line).into_owned())),
                b'\r' => {
                    self.skip_lf = true;
                    return Ok(Some(String::from_utf8_lossy(&line).into_owned()));
                }
                c => {
                    if line.len() >= MAX_LINE {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "event line too long",
                        ));
                    }
                    line.push(c);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Vec<Item> {
        let mut l = Lines::new(s.as_bytes());
        let mut p = Parser::default();
        let mut out = Vec::new();
        while let Some(line) = l.next_line().unwrap() {
            if let Some(i) = p.line(&line) {
                out.push(i);
            }
        }
        out
    }

    #[test]
    fn perch_push_stream() {
        let s = "retry: 5000\nevent: hello\ndata: {\"last\":7}\n\n: hb\n\nid: 8\nevent: notify\ndata: {\"kind\":\"boss\"}\n\n";
        assert_eq!(
            parse(s),
            vec![
                Item::Event {
                    event: "hello".into(),
                    id: None,
                    data: "{\"last\":7}".into()
                },
                Item::Heartbeat,
                Item::Event {
                    event: "notify".into(),
                    id: Some("8".into()),
                    data: "{\"kind\":\"boss\"}".into()
                },
            ]
        );
    }

    #[test]
    fn line_endings_multiline_data_and_defaults() {
        let s = "data:a\r\ndata: b\rdata:  c\n\nevent: x\n\ndata:\n\n";
        assert_eq!(
            parse(s),
            vec![Item::Event {
                event: "message".into(),
                id: None,
                data: "a\nb\n c".into()
            }]
        );
        // an event without data is dropped and its fields reset
        assert_eq!(
            parse("event: x\nid: 3\n\ndata: d\n\n"),
            vec![Item::Event {
                event: "message".into(),
                id: None,
                data: "d".into()
            }]
        );
        // CRLF split across reads
        struct Two(Vec<&'static [u8]>);
        impl Read for Two {
            fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
                if self.0.is_empty() {
                    return Ok(0);
                }
                let c = self.0.remove(0);
                b[..c.len()].copy_from_slice(c);
                Ok(c.len())
            }
        }
        let mut l = Lines::new(Two(vec![b"a\r", b"\nb\n"]));
        assert_eq!(l.next_line().unwrap().as_deref(), Some("a"));
        assert_eq!(l.next_line().unwrap().as_deref(), Some("b"));
        assert_eq!(l.next_line().unwrap(), None);
    }
}
