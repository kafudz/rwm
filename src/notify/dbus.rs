//! The small part of the D-Bus wire protocol a notification server needs:
//! EXTERNAL authentication on the session bus socket, message framing and the
//! basic types. Written here so rwm needs no D-Bus library.

use std::io::{self, Read, Write};
use std::os::linux::net::SocketAddrExt;
use std::os::unix::net::{SocketAddr, UnixStream};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};

pub const METHOD_CALL: u8 = 1;
pub const METHOD_RETURN: u8 = 2;
pub const ERROR: u8 = 3;
pub const SIGNAL: u8 = 4;
pub const NO_REPLY_EXPECTED: u8 = 1;

/// Largest message accepted. Senders may attach raw images to a
/// notification, but nothing legitimate comes close to this.
const MAX_MESSAGE: usize = 32 * 1024 * 1024;
/// Deepest container nesting the specification allows.
const MAX_DEPTH: u8 = 64;
const IO_TIMEOUT: Duration = Duration::from_secs(5);

/// Marshals values in little-endian order, aligned relative to the start.
#[derive(Default)]
pub struct Writer {
    pub buf: Vec<u8>,
}

impl Writer {
    pub fn pad(&mut self, align: usize) {
        while self.buf.len() % align != 0 {
            self.buf.push(0);
        }
    }

    pub fn u8(&mut self, value: u8) {
        self.buf.push(value);
    }

    pub fn u32(&mut self, value: u32) {
        self.pad(4);
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    pub fn string(&mut self, value: &str) {
        self.u32(value.len() as u32);
        self.buf.extend_from_slice(value.as_bytes());
        self.buf.push(0);
    }

    pub fn signature(&mut self, value: &str) {
        self.buf.push(value.len() as u8);
        self.buf.extend_from_slice(value.as_bytes());
        self.buf.push(0);
    }

    /// Write an array whose elements have the given alignment.
    pub fn array(&mut self, align: usize, fill: impl FnOnce(&mut Self)) {
        self.u32(0);
        let length_at = self.buf.len() - 4;
        self.pad(align);
        let start = self.buf.len();
        fill(self);
        let length = (self.buf.len() - start) as u32;
        self.buf[length_at..length_at + 4].copy_from_slice(&length.to_le_bytes());
    }
}

/// Unmarshals values; every read is bounds checked.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
    big_endian: bool,
}

impl<'a> Reader<'a> {
    pub fn new(buf: &'a [u8], big_endian: bool) -> Self {
        Self {
            buf,
            pos: 0,
            big_endian,
        }
    }

    pub fn pad(&mut self, align: usize) -> Result<()> {
        let next = self.pos.next_multiple_of(align);
        if next > self.buf.len() {
            bail!("truncated D-Bus message");
        }
        self.pos = next;
        Ok(())
    }

    fn take(&mut self, count: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(count)
            .filter(|&end| end <= self.buf.len())
            .ok_or_else(|| anyhow!("truncated D-Bus message"))?;
        let bytes = &self.buf[self.pos..end];
        self.pos = end;
        Ok(bytes)
    }

    pub fn u8(&mut self) -> Result<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn u32(&mut self) -> Result<u32> {
        self.pad(4)?;
        let bytes: [u8; 4] = self.take(4)?.try_into()?;
        Ok(if self.big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        })
    }

    fn text(&mut self, len: usize) -> Result<String> {
        let text = String::from_utf8_lossy(self.take(len)?).into_owned();
        self.take(1)?;
        Ok(text)
    }

    pub fn string(&mut self) -> Result<String> {
        let len = self.u32()? as usize;
        self.text(len)
    }

    pub fn signature(&mut self) -> Result<String> {
        let len = usize::from(self.u8()?);
        self.text(len)
    }

    /// Read an array, calling `item` until its bytes are used up.
    pub fn array(
        &mut self,
        align: usize,
        mut item: impl FnMut(&mut Self) -> Result<()>,
    ) -> Result<()> {
        let len = self.u32()? as usize;
        self.pad(align)?;
        let end = self
            .pos
            .checked_add(len)
            .filter(|&end| end <= self.buf.len())
            .ok_or_else(|| anyhow!("D-Bus array runs past the message"))?;
        while self.pos < end {
            let before = self.pos;
            item(self)?;
            if self.pos <= before {
                bail!("D-Bus array does not advance");
            }
        }
        Ok(())
    }

    /// Step over one value of the complete type at the front of `signature`,
    /// returning the rest of the signature.
    pub fn skip<'s>(&mut self, signature: &'s [u8], depth: u8) -> Result<&'s [u8]> {
        if depth >= MAX_DEPTH {
            bail!("D-Bus value nested too deeply");
        }
        let (&code, rest) = signature
            .split_first()
            .ok_or_else(|| anyhow!("empty D-Bus signature"))?;
        match code {
            b'y' => {
                self.take(1)?;
            }
            b'n' | b'q' => {
                self.pad(2)?;
                self.take(2)?;
            }
            b'b' | b'i' | b'u' | b'h' => {
                self.u32()?;
            }
            b'x' | b't' | b'd' => {
                self.pad(8)?;
                self.take(8)?;
            }
            b's' | b'o' => {
                self.string()?;
            }
            b'g' => {
                self.signature()?;
            }
            b'v' => {
                let inner = self.signature()?;
                self.skip(inner.as_bytes(), depth + 1)?;
            }
            b'a' => {
                let element = &rest[..type_len(rest, depth + 1)?];
                let len = self.u32()? as usize;
                self.pad(alignment(element[0]))?;
                self.take(len)?;
                return Ok(&rest[element.len()..]);
            }
            b'(' | b'{' => {
                self.pad(8)?;
                let mut inner = rest;
                while !matches!(inner.first(), Some(b')' | b'}') | None) {
                    inner = self.skip(inner, depth + 1)?;
                }
                return inner
                    .get(1..)
                    .ok_or_else(|| anyhow!("unclosed D-Bus struct"));
            }
            other => bail!("unknown D-Bus type {other}"),
        }
        Ok(rest)
    }
}

fn alignment(code: u8) -> usize {
    match code {
        b'y' | b'g' | b'v' => 1,
        b'n' | b'q' => 2,
        b'x' | b't' | b'd' | b'(' | b'{' => 8,
        _ => 4,
    }
}

/// Length of the complete type at the front of `signature`.
fn type_len(signature: &[u8], depth: u8) -> Result<usize> {
    if depth >= MAX_DEPTH {
        bail!("D-Bus signature nested too deeply");
    }
    match signature.first() {
        None => bail!("empty D-Bus signature"),
        Some(b'a') => Ok(1 + type_len(&signature[1..], depth + 1)?),
        Some(b'(' | b'{') => {
            let mut at = 1;
            while !matches!(signature.get(at), Some(b')' | b'}') | None) {
                at += type_len(&signature[at..], depth + 1)?;
            }
            if signature.get(at).is_none() {
                bail!("unclosed D-Bus struct");
            }
            Ok(at + 1)
        }
        Some(_) => Ok(1),
    }
}

/// One D-Bus message: the header fields rwm uses and the raw body.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Message {
    pub kind: u8,
    pub flags: u8,
    pub serial: u32,
    pub reply_serial: u32,
    pub path: String,
    pub interface: String,
    pub member: String,
    pub error: String,
    pub destination: String,
    pub sender: String,
    pub signature: String,
    pub big_endian: bool,
    pub body: Vec<u8>,
}

impl Message {
    pub fn method_call(destination: &str, path: &str, interface: &str, member: &str) -> Self {
        Self {
            kind: METHOD_CALL,
            destination: destination.into(),
            path: path.into(),
            interface: interface.into(),
            member: member.into(),
            ..Self::default()
        }
    }

    pub fn signal(path: &str, interface: &str, member: &str) -> Self {
        Self {
            kind: SIGNAL,
            flags: NO_REPLY_EXPECTED,
            path: path.into(),
            interface: interface.into(),
            member: member.into(),
            ..Self::default()
        }
    }

    pub fn reply_to(call: &Message) -> Self {
        Self {
            kind: METHOD_RETURN,
            flags: NO_REPLY_EXPECTED,
            reply_serial: call.serial,
            destination: call.sender.clone(),
            ..Self::default()
        }
    }

    pub fn error_reply(call: &Message, name: &str, text: &str) -> Self {
        let mut body = Writer::default();
        body.string(text);
        let mut reply = Self::reply_to(call).with_body("s", body);
        reply.kind = ERROR;
        reply.error = name.into();
        reply
    }

    pub fn with_body(mut self, signature: &str, body: Writer) -> Self {
        self.signature = signature.into();
        self.body = body.buf;
        self
    }

    pub fn reader(&self) -> Reader<'_> {
        Reader::new(&self.body, self.big_endian)
    }

    pub fn encode(&self, serial: u32) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(b'l');
        w.u8(self.kind);
        w.u8(self.flags);
        w.u8(1);
        w.u32(self.body.len() as u32);
        w.u32(serial);
        w.array(8, |w| {
            let mut field = |code: u8, kind: &str, value: &str| {
                if value.is_empty() {
                    return;
                }
                w.pad(8);
                w.u8(code);
                w.signature(kind);
                if kind == "g" {
                    w.signature(value);
                } else {
                    w.string(value);
                }
            };
            field(1, "o", &self.path);
            field(2, "s", &self.interface);
            field(3, "s", &self.member);
            field(4, "s", &self.error);
            field(6, "s", &self.destination);
            field(7, "s", &self.sender);
            field(8, "g", &self.signature);
            if self.reply_serial != 0 {
                w.pad(8);
                w.u8(5);
                w.signature("u");
                w.u32(self.reply_serial);
            }
        });
        w.pad(8);
        w.buf.extend_from_slice(&self.body);
        w.buf
    }

    /// Decode the message at the front of `buf`. `Ok(None)` means more bytes
    /// are needed; otherwise the message and the number of bytes it used.
    pub fn decode(buf: &[u8]) -> Result<Option<(Self, usize)>> {
        if buf.len() < 16 {
            return Ok(None);
        }
        let big_endian = match buf[0] {
            b'l' => false,
            b'B' => true,
            other => bail!("bad D-Bus byte order {other}"),
        };
        let mut r = Reader::new(buf, big_endian);
        r.pos = 4;
        let body_len = r.u32()? as usize;
        let serial = r.u32()?;
        let fields_len = r.u32()? as usize;
        if body_len > MAX_MESSAGE || fields_len > MAX_MESSAGE {
            bail!("D-Bus message too large");
        }
        let header_len = (16 + fields_len).next_multiple_of(8);
        let total = header_len + body_len;
        if total > MAX_MESSAGE {
            bail!("D-Bus message too large");
        }
        if buf.len() < total {
            return Ok(None);
        }
        let mut message = Self {
            kind: buf[1],
            flags: buf[2],
            serial,
            big_endian,
            body: buf[header_len..total].to_vec(),
            ..Self::default()
        };
        let mut r = Reader::new(&buf[..16 + fields_len], big_endian);
        r.pos = 12;
        r.array(8, |r| {
            r.pad(8)?;
            let code = r.u8()?;
            let kind = r.signature()?;
            let target = match (code, kind.as_str()) {
                (1, "o") => &mut message.path,
                (2, "s") => &mut message.interface,
                (3, "s") => &mut message.member,
                (4, "s") => &mut message.error,
                (6, "s") => &mut message.destination,
                (7, "s") => &mut message.sender,
                (8, "g") => {
                    message.signature = r.signature()?;
                    return Ok(());
                }
                (5, "u") => {
                    message.reply_serial = r.u32()?;
                    return Ok(());
                }
                _ => {
                    r.skip(kind.as_bytes(), 0)?;
                    return Ok(());
                }
            };
            *target = r.string()?;
            Ok(())
        })?;
        Ok(Some((message, total)))
    }
}

/// Where a `unix:` bus address points.
#[derive(Debug, PartialEq, Eq)]
pub enum BusSocket {
    Path(String),
    Abstract(String),
}

/// The usable sockets in a `DBUS_SESSION_BUS_ADDRESS` value, in order.
pub fn parse_address(address: &str) -> Vec<BusSocket> {
    address
        .split(';')
        .filter_map(|entry| entry.strip_prefix("unix:"))
        .filter_map(|pairs| {
            pairs
                .split(',')
                .find_map(|pair| match pair.split_once('=')? {
                    ("path", value) => Some(BusSocket::Path(unescape(value))),
                    ("abstract", value) => Some(BusSocket::Abstract(unescape(value))),
                    _ => None,
                })
        })
        .collect()
}

fn unescape(value: &str) -> String {
    let mut out = Vec::with_capacity(value.len());
    let mut rest = value.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        let hex = tail
            .get(..2)
            .and_then(|h| std::str::from_utf8(h).ok())
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        match (byte, hex) {
            (b'%', Some(decoded)) => {
                out.push(decoded);
                rest = &tail[2..];
            }
            _ => {
                out.push(byte);
                rest = tail;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn session_address() -> Option<String> {
    std::env::var("DBUS_SESSION_BUS_ADDRESS")
        .ok()
        .filter(|a| !a.is_empty())
        .or_else(|| {
            let dir = std::env::var("XDG_RUNTIME_DIR").ok()?;
            Some(format!("unix:path={dir}/bus"))
        })
}

/// An authenticated connection to the session bus.
pub struct Connection {
    pub stream: UnixStream,
    pending: Vec<u8>,
    serial: u32,
}

impl Connection {
    pub fn session() -> Result<Self> {
        let address = session_address().context("no D-Bus session bus address")?;
        let stream = parse_address(&address)
            .into_iter()
            .find_map(|socket| match socket {
                BusSocket::Path(path) => UnixStream::connect(path).ok(),
                BusSocket::Abstract(name) => SocketAddr::from_abstract_name(name)
                    .and_then(|addr| UnixStream::connect_addr(&addr))
                    .ok(),
            })
            .with_context(|| format!("cannot connect to the session bus at {address}"))?;
        stream.set_read_timeout(Some(IO_TIMEOUT))?;
        stream.set_write_timeout(Some(IO_TIMEOUT))?;
        let mut connection = Self {
            stream,
            pending: Vec::new(),
            serial: 0,
        };
        connection.authenticate()?;
        connection.call(&Message::method_call(
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
            "Hello",
        ))?;
        Ok(connection)
    }

    fn authenticate(&mut self) -> Result<()> {
        let uid = rustix::process::getuid().as_raw().to_string();
        let hex: String = uid.bytes().map(|b| format!("{b:02x}")).collect();
        self.stream
            .write_all(format!("\0AUTH EXTERNAL {hex}\r\n").as_bytes())?;
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        while !line.ends_with(b"\r\n") {
            if line.len() > 512 || self.stream.read(&mut byte)? == 0 {
                bail!("session bus closed during authentication");
            }
            line.push(byte[0]);
        }
        if !line.starts_with(b"OK ") {
            bail!("session bus refused authentication");
        }
        self.stream.write_all(b"BEGIN\r\n")?;
        Ok(())
    }

    pub fn send(&mut self, message: &Message) -> Result<u32> {
        self.serial = self.serial.checked_add(1).unwrap_or(1);
        self.stream.write_all(&message.encode(self.serial))?;
        Ok(self.serial)
    }

    /// Send a method call and wait for its reply. Calls from other clients
    /// that arrive first stay queued for [`Self::next_message`].
    pub fn call(&mut self, message: &Message) -> Result<Message> {
        let serial = self.send(message)?;
        let mut offset = 0;
        loop {
            while let Some((reply, used)) = Message::decode(&self.pending[offset..])? {
                if reply.reply_serial == serial && matches!(reply.kind, METHOD_RETURN | ERROR) {
                    self.pending.drain(offset..offset + used);
                    if reply.kind == ERROR {
                        bail!("D-Bus call failed: {}", reply.error);
                    }
                    return Ok(reply);
                }
                offset += used;
            }
            self.fill()?;
        }
    }

    /// Read once from the socket. Call when it is readable.
    pub fn fill(&mut self) -> Result<()> {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            match self.stream.read(&mut chunk) {
                Ok(0) => bail!("session bus closed the connection"),
                Ok(count) => {
                    self.pending.extend_from_slice(&chunk[..count]);
                    return Ok(());
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error.into()),
            }
        }
    }

    pub fn next_message(&mut self) -> Result<Option<Message>> {
        let Some((message, used)) = Message::decode(&self.pending)? else {
            return Ok(None);
        };
        self.pending.drain(..used);
        Ok(Some(message))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn messages_round_trip_and_wait_for_all_bytes() {
        let mut body = Writer::default();
        body.string("hello");
        body.u32(7);
        let mut call = Message::method_call("a.b", "/a/b", "a.b.C", "D").with_body("su", body);
        call.sender = ":1.9".into();
        let bytes = call.encode(42);
        for cut in 0..bytes.len() {
            assert!(Message::decode(&bytes[..cut]).unwrap().is_none());
        }
        let (decoded, used) = Message::decode(&bytes).unwrap().unwrap();
        assert_eq!(used, bytes.len());
        assert_eq!(decoded.serial, 42);
        assert_eq!(decoded.sender, ":1.9");
        assert_eq!(decoded.member, "D");
        let mut r = decoded.reader();
        assert_eq!(r.string().unwrap(), "hello");
        assert_eq!(r.u32().unwrap(), 7);
    }

    #[test]
    fn nested_values_can_be_skipped() {
        let mut w = Writer::default();
        // The shape of the image-data hint: (iiibiiay).
        w.pad(8);
        for value in [2u32, 2, 8, 1, 8, 4] {
            w.u32(value);
        }
        w.array(1, |w| w.buf.extend_from_slice(&[1; 16]));
        w.u32(99);
        let mut r = Reader::new(&w.buf, false);
        assert_eq!(r.skip(b"(iiibiiay)u", 0).unwrap(), b"u");
        assert_eq!(r.u32().unwrap(), 99);
    }

    #[test]
    fn hostile_input_is_rejected_without_panicking() {
        let mut huge = Message::method_call("a.b", "/", "a.b", "C").encode(1);
        huge[4..8].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(Message::decode(&huge).is_err());
        assert!(Reader::new(&[0xff; 8], false).string().is_err());
        assert!(Reader::new(&[0; 512], false).skip(&[b'a'; 300], 0).is_err());
        assert!(Reader::new(&[0; 8], false).skip(b"(u", 0).is_err());
    }

    #[test]
    fn bus_addresses_are_parsed() {
        assert_eq!(
            parse_address("tcp:host=x;unix:abstract=/tmp/dbus-a,guid=1;unix:path=/run/a%20b"),
            [
                BusSocket::Abstract("/tmp/dbus-a".into()),
                BusSocket::Path("/run/a b".into()),
            ]
        );
    }
}
