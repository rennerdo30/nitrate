//! Linux: login-manager idle/sleep inhibit, and the session inhibit.
//!
//! The login manager's `Inhibit("idle:sleep", ..., "block")` returns a file
//! descriptor. Holding it stops idle dimming, the screensaver on desktops
//! that follow the idle hint, and idle suspend. Closing the descriptor
//! releases it (the system D-Bus connection does not need to stay open).
//!
//! On the session bus, `org.freedesktop.ScreenSaver` (`Inhibit` / `UnInhibit`)
//! is tried first, with `org.gnome.SessionManager` (`Inhibit` / `Uninhibit`)
//! as a fallback for desktops that manage idle inhibition through their
//! session manager. The matching uninhibit runs when the guard drops; closing
//! the connection releases it as well if the call does not get through.
//!
//! Either success is enough. The calls run on the wake worker with a short
//! socket timeout, never on the UI thread.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

const TIMEOUT: Duration = Duration::from_millis(250);
const MAX_MESSAGE: usize = 64 * 1024;
const REASON: &str = "Playing video";
const WHO: &str = "Nitrate";
/// `org.gnome.SessionManager` inhibit flags: suspend (4) | idle (8).
const SESSION_INHIBIT_FLAGS: u32 = 4 | 8;

const CALL: u8 = 1;
const RETURN: u8 = 2;
const ERROR: u8 = 3;

const HDR_PATH: u8 = 1;
const HDR_INTERFACE: u8 = 2;
const HDR_MEMBER: u8 = 3;
const HDR_ERROR: u8 = 4;
const HDR_REPLY_SERIAL: u8 = 5;
const HDR_DESTINATION: u8 = 6;
const HDR_SENDER: u8 = 7;
const HDR_SIGNATURE: u8 = 8;
const HDR_UNIX_FDS: u8 = 9;

#[repr(C)]
struct ControlBuf {
    _align: [libc::cmsghdr; 0],
    bytes: [u8; 512],
}

pub(super) struct Guard {
    _logind: Option<OwnedFd>,
    _saver: Option<Saver>,
}

enum SessionKind {
    ScreenSaver,
    SessionManager,
}

struct Saver {
    bus: Bus,
    kind: SessionKind,
    cookie: u32,
}

impl Drop for Saver {
    fn drop(&mut self) {
        let _ = match self.kind {
            SessionKind::ScreenSaver => self.bus.uninhibit_screensaver(self.cookie),
            SessionKind::SessionManager => self.bus.uninhibit_session_manager(self.cookie),
        };
    }
}

pub(super) fn acquire() -> Result<Guard, String> {
    let mut errors = Vec::new();
    let logind = match inhibit_logind() {
        Ok(held) => Some(held),
        Err(error) => {
            errors.push(format!("login: {error}"));
            None
        }
    };
    let saver = match inhibit_session() {
        Ok(held) => Some(held),
        Err(error) => {
            errors.push(format!("session: {error}"));
            None
        }
    };
    if logind.is_none() && saver.is_none() {
        Err(errors.join("; "))
    } else {
        Ok(Guard { _logind: logind, _saver: saver })
    }
}

fn inhibit_logind() -> Result<OwnedFd, String> {
    let mut bus = Bus::connect_system()?;
    bus.inhibit_logind()
}

fn inhibit_session() -> Result<Saver, String> {
    let bus = Bus::connect_session()?;
    inhibit_session_on(bus)
}

fn inhibit_session_on(mut bus: Bus) -> Result<Saver, String> {
    match bus.inhibit_screensaver() {
        Ok(cookie) => Ok(Saver { bus, kind: SessionKind::ScreenSaver, cookie }),
        Err(saver_err) => match bus.inhibit_session_manager() {
            Ok(cookie) => Ok(Saver { bus, kind: SessionKind::SessionManager, cookie }),
            Err(mgr_err) => Err(format!("{saver_err}; {mgr_err}")),
        },
    }
}

struct Bus {
    conn: Conn,
    serial: u32,
    unix_fds: bool,
}

struct Conn {
    stream: UnixStream,
    pending: Vec<u8>,
    pending_fds: VecDeque<OwnedFd>,
}

#[cfg_attr(not(test), allow(dead_code))]
struct Incoming {
    kind: u8,
    serial: u32,
    path: String,
    interface: String,
    member: String,
    error_name: String,
    destination: String,
    signature: String,
    reply_serial: Option<u32>,
    unix_fds: u32,
    body: Vec<u8>,
    fds: Vec<OwnedFd>,
}

impl Bus {
    fn connect_session() -> Result<Self, String> {
        if let Ok(address) = std::env::var("DBUS_SESSION_BUS_ADDRESS")
            && !address.is_empty()
        {
            return Self::connect_address(&address);
        }
        if let Some(path) = session_runtime_bus_path(std::env::var_os("XDG_RUNTIME_DIR").as_deref())
            && path.exists()
        {
            let stream = UnixStream::connect(&path).map_err(|error| format!("connect {}: {error}", path.display()))?;
            return Self::handshake(stream);
        }
        Err("no session bus".into())
    }

    fn connect_system() -> Result<Self, String> {
        if let Ok(address) = std::env::var("DBUS_SYSTEM_BUS_ADDRESS")
            && !address.is_empty()
        {
            return Self::connect_address(&address);
        }
        for path in ["/run/dbus/system_bus_socket", "/var/run/dbus/system_bus_socket"] {
            if std::path::Path::new(path).exists() {
                let stream = UnixStream::connect(path).map_err(|error| format!("connect {path}: {error}"))?;
                return Self::handshake(stream);
            }
        }
        Err("no system bus".into())
    }

    fn connect_address(address: &str) -> Result<Self, String> {
        let parsed = parse_addresses(address)?;
        if parsed.is_empty() {
            return Err(format!("unsupported bus address {address}"));
        }
        let mut errors = Vec::new();
        for one in parsed {
            match connect_unix(&one).and_then(Self::handshake) {
                Ok(bus) => return Ok(bus),
                Err(error) => errors.push(error),
            }
        }
        Err(errors.join("; "))
    }

    fn handshake(stream: UnixStream) -> Result<Self, String> {
        stream.set_read_timeout(Some(TIMEOUT)).map_err(|error| format!("dbus timeout: {error}"))?;
        stream.set_write_timeout(Some(TIMEOUT)).map_err(|error| format!("dbus timeout: {error}"))?;
        let mut conn = Conn { stream, pending: Vec::new(), pending_fds: VecDeque::new() };
        conn.stream.write_all(&auth_command()).map_err(|error| format!("dbus auth: {error}"))?;
        let ok = read_line(&conn.stream)?;
        if !ok.starts_with("OK") {
            return Err(format!("dbus auth rejected: {ok}"));
        }
        conn.stream.write_all(b"NEGOTIATE_UNIX_FD\r\n").map_err(|error| format!("dbus auth: {error}"))?;
        let agree = read_line(&conn.stream)?;
        let unix_fds = if agree.starts_with("AGREE_UNIX_FD") {
            true
        } else if agree.starts_with("ERROR") {
            false
        } else {
            return Err(format!("dbus unix fd negotiation failed: {agree}"));
        };
        conn.stream.write_all(b"BEGIN\r\n").map_err(|error| format!("dbus auth: {error}"))?;
        let mut bus = Self { conn, serial: 1, unix_fds };
        let hello =
            bus.call("org.freedesktop.DBus", "/org/freedesktop/DBus", "org.freedesktop.DBus", "Hello", "", &[])?;
        let _name = read_body_string(&hello.body)?;
        Ok(bus)
    }

    fn inhibit_logind(&mut self) -> Result<OwnedFd, String> {
        if !self.unix_fds {
            return Err("the bus refused file descriptor passing".into());
        }
        let mut body = Vec::new();
        for part in ["idle:sleep", WHO, REASON, "block"] {
            write_string(&mut body, part);
        }
        let reply = self.call(
            "org.freedesktop.login1",
            "/org/freedesktop/login1",
            "org.freedesktop.login1.Manager",
            "Inhibit",
            "ssss",
            &body,
        )?;
        let index = read_body_u32(&reply.body)? as usize;
        if index >= reply.fds.len() {
            return Err("login inhibit reply did not include a file descriptor".into());
        }
        let mut fds = reply.fds;
        Ok(fds.remove(index))
    }

    fn inhibit_screensaver(&mut self) -> Result<u32, String> {
        let mut body = Vec::new();
        write_string(&mut body, WHO);
        write_string(&mut body, REASON);
        let reply = self.call(
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
            "org.freedesktop.ScreenSaver",
            "Inhibit",
            "ss",
            &body,
        )?;
        read_body_u32(&reply.body)
    }

    fn uninhibit_screensaver(&mut self, cookie: u32) -> Result<(), String> {
        let mut body = Vec::new();
        write_u32(&mut body, cookie);
        let _reply = self.call(
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
            "org.freedesktop.ScreenSaver",
            "UnInhibit",
            "u",
            &body,
        )?;
        Ok(())
    }

    fn inhibit_session_manager(&mut self) -> Result<u32, String> {
        let mut body = Vec::new();
        write_string(&mut body, WHO);
        write_u32(&mut body, 0);
        write_string(&mut body, REASON);
        write_u32(&mut body, SESSION_INHIBIT_FLAGS);
        let reply = self.call(
            "org.gnome.SessionManager",
            "/org/gnome/SessionManager",
            "org.gnome.SessionManager",
            "Inhibit",
            "susu",
            &body,
        )?;
        read_body_u32(&reply.body)
    }

    fn uninhibit_session_manager(&mut self, cookie: u32) -> Result<(), String> {
        let mut body = Vec::new();
        write_u32(&mut body, cookie);
        let _reply = self.call(
            "org.gnome.SessionManager",
            "/org/gnome/SessionManager",
            "org.gnome.SessionManager",
            "Uninhibit",
            "u",
            &body,
        )?;
        Ok(())
    }

    fn call(
        &mut self,
        destination: &str,
        path: &str,
        interface: &str,
        member: &str,
        signature: &str,
        body: &[u8],
    ) -> Result<Incoming, String> {
        let serial = self.next_serial();
        let bytes = encode_call(serial, destination, path, interface, member, signature, body);
        self.conn.stream.write_all(&bytes).map_err(|error| format!("dbus write: {error}"))?;
        for _ in 0..64 {
            let incoming = self.conn.read_message()?;
            if incoming.reply_serial == Some(serial) {
                if incoming.kind == ERROR {
                    let detail = read_body_string(&incoming.body).unwrap_or_default();
                    return Err(format!("{} {detail}", incoming.error_name));
                }
                if incoming.kind != RETURN {
                    return Err(format!("dbus reply type {}", incoming.kind));
                }
                return Ok(incoming);
            }
        }
        Err("no dbus reply".into())
    }

    fn next_serial(&mut self) -> u32 {
        let serial = self.serial;
        self.serial = self.serial.wrapping_add(1).max(1);
        serial
    }
}

impl Conn {
    fn read_message(&mut self) -> Result<Incoming, String> {
        loop {
            if let Some(incoming) = self.try_parse()? {
                return Ok(incoming);
            }
            self.recv_more()?;
        }
    }

    fn try_parse(&mut self) -> Result<Option<Incoming>, String> {
        if self.pending.len() < 16 {
            return Ok(None);
        }
        let endian = self.pending[0];
        if endian != b'l' {
            return Err("dbus reply was not little-endian".into());
        }
        if self.pending[3] != 1 {
            return Err("unsupported dbus protocol version".into());
        }
        let body_len = read_u32_at(&self.pending, 4)? as usize;
        let fields_len = read_u32_at(&self.pending, 12)? as usize;
        if body_len > MAX_MESSAGE || fields_len > MAX_MESSAGE {
            return Err("dbus message is too large".into());
        }
        let header_len = 16usize.checked_add(fields_len).ok_or("dbus message is too large")?;
        let header_padded = align_up(header_len, 8);
        let total = header_padded.checked_add(body_len).ok_or("dbus message is too large")?;
        if total > MAX_MESSAGE {
            return Err("dbus message is too large".into());
        }
        if self.pending.len() < total {
            return Ok(None);
        }
        let serial = read_u32_at(&self.pending, 8)?;
        let kind = self.pending[1];
        let mut parsed = parse_fields(&self.pending[..header_len])?;
        parsed.kind = kind;
        parsed.serial = serial;
        parsed.body = self.pending[header_padded..total].to_vec();
        let count = parsed.unix_fds as usize;
        if self.pending_fds.len() < count {
            return Err("dbus reply is missing file descriptors".into());
        }
        for _ in 0..count {
            if let Some(fd) = self.pending_fds.pop_front() {
                parsed.fds.push(fd);
            }
        }
        self.pending.drain(..total);
        Ok(Some(parsed))
    }

    #[allow(clippy::useless_conversion)]
    fn recv_more(&mut self) -> Result<(), String> {
        let mut data = [0u8; 4096];
        let mut control = ControlBuf { _align: [], bytes: [0u8; 512] };
        let mut iov = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
        // SAFETY: `msghdr` is a plain C struct whose zeroed form has null pointers and zero lengths.
        let mut hdr: libc::msghdr = unsafe { std::mem::zeroed() };
        hdr.msg_iov = &mut iov;
        hdr.msg_iovlen = 1;
        hdr.msg_control = control.bytes.as_mut_ptr().cast();
        hdr.msg_controllen = control.bytes.len().try_into().unwrap_or(0);
        let fd = self.stream.as_raw_fd();
        let n = loop {
            // SAFETY: `hdr` points at `iov` and `control`, which outlive the call.
            // MSG_CMSG_CLOEXEC makes any received descriptor close on exec.
            let n = unsafe { libc::recvmsg(fd, &mut hdr, libc::MSG_CMSG_CLOEXEC) };
            if n >= 0 {
                break n;
            }
            let error = std::io::Error::last_os_error();
            if error.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("dbus read: {error}"));
        };
        // Always wrap received descriptors in OwnedFd before checking MSG_CTRUNC
        // so truncated control buffers cannot leak descriptors already delivered.
        let received_fds = take_rights(&hdr);
        if n == 0 {
            drop(received_fds);
            return Err("dbus closed the connection".into());
        }
        if hdr.msg_flags & libc::MSG_CTRUNC != 0 {
            drop(received_fds);
            return Err("dbus control message was truncated".into());
        }
        let got = usize::try_from(n).map_err(|_| "dbus read length")?;
        self.pending.extend_from_slice(&data[..got]);
        self.pending_fds.extend(received_fds);
        Ok(())
    }
}

fn session_runtime_bus_path(runtime_dir: Option<&OsStr>) -> Option<PathBuf> {
    let dir = runtime_dir.filter(|value| !value.is_empty())?;
    Some(PathBuf::from(dir).join("bus"))
}

fn auth_command() -> Vec<u8> {
    // SAFETY: getuid has no preconditions and cannot fail.
    let uid = unsafe { libc::getuid() };
    let text = uid.to_string();
    let hex: String = text.bytes().map(|byte| format!("{byte:02x}")).collect();
    let mut out = vec![0];
    out.extend(format!("AUTH EXTERNAL {hex}\r\n").into_bytes());
    out
}

fn read_line(mut stream: &UnixStream) -> Result<String, String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        if buf.len() > 512 {
            return Err("dbus greeting is too long".into());
        }
        let n = stream.read(&mut byte).map_err(|error| format!("dbus read: {error}"))?;
        if n == 0 {
            return Err("dbus closed the connection".into());
        }
        if byte[0] == b'\n' {
            break;
        }
        buf.push(byte[0]);
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf).map_err(|_| "dbus greeting is not utf-8".into())
}

fn encode_call(
    serial: u32,
    destination: &str,
    path: &str,
    interface: &str,
    member: &str,
    signature: &str,
    body: &[u8],
) -> Vec<u8> {
    let mut fields = vec![0u8; 16];
    write_header_string(&mut fields, HDR_PATH, "o", path);
    write_header_string(&mut fields, HDR_DESTINATION, "s", destination);
    write_header_string(&mut fields, HDR_INTERFACE, "s", interface);
    write_header_string(&mut fields, HDR_MEMBER, "s", member);
    if !signature.is_empty() {
        write_header_signature(&mut fields, signature);
    }
    finish_message(CALL, serial, fields, body)
}

#[cfg_attr(not(test), allow(dead_code))]
fn encode_return(reply_serial: u32, signature: &str, body: &[u8]) -> Vec<u8> {
    let mut fields = vec![0u8; 16];
    write_header_u32(&mut fields, HDR_REPLY_SERIAL, reply_serial);
    if !signature.is_empty() {
        write_header_signature(&mut fields, signature);
    }
    finish_message(RETURN, reply_serial.wrapping_add(1).max(1), fields, body)
}

fn finish_message(kind: u8, serial: u32, mut header: Vec<u8>, body: &[u8]) -> Vec<u8> {
    let fields_len = (header.len() - 16) as u32;
    header[0] = b'l';
    header[1] = kind;
    header[2] = 0;
    header[3] = 1;
    header[4..8].copy_from_slice(&(body.len() as u32).to_le_bytes());
    header[8..12].copy_from_slice(&serial.to_le_bytes());
    header[12..16].copy_from_slice(&fields_len.to_le_bytes());
    pad_to(&mut header, 8);
    header.extend_from_slice(body);
    header
}

fn write_header_string(buf: &mut Vec<u8>, code: u8, sig: &str, value: &str) {
    pad_to(buf, 8);
    buf.push(code);
    write_signature_bytes(buf, sig);
    write_string(buf, value);
}

fn write_header_signature(buf: &mut Vec<u8>, signature: &str) {
    pad_to(buf, 8);
    buf.push(HDR_SIGNATURE);
    write_signature_bytes(buf, "g");
    write_signature_bytes(buf, signature);
}

fn write_header_u32(buf: &mut Vec<u8>, code: u8, value: u32) {
    pad_to(buf, 8);
    buf.push(code);
    write_signature_bytes(buf, "u");
    write_u32(buf, value);
}

fn write_signature_bytes(buf: &mut Vec<u8>, sig: &str) {
    buf.push(u8::try_from(sig.len()).unwrap_or(0));
    buf.extend_from_slice(sig.as_bytes());
    buf.push(0);
}

fn write_string(buf: &mut Vec<u8>, value: &str) {
    pad_to(buf, 4);
    let bytes = value.as_bytes();
    buf.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
    buf.extend_from_slice(bytes);
    buf.push(0);
}

fn write_u32(buf: &mut Vec<u8>, value: u32) {
    pad_to(buf, 4);
    buf.extend_from_slice(&value.to_le_bytes());
}

fn pad_to(buf: &mut Vec<u8>, align: usize) {
    let extra = (align - (buf.len() % align)) % align;
    buf.extend(std::iter::repeat_n(0u8, extra));
}

fn align_up(value: usize, align: usize) -> usize {
    (value + align - 1) & !(align - 1)
}

fn parse_fields(buf: &[u8]) -> Result<Incoming, String> {
    let fields_len = read_u32_at(buf, 12)? as usize;
    let end = 16 + fields_len;
    let mut incoming = Incoming {
        kind: 0,
        serial: 0,
        path: String::new(),
        interface: String::new(),
        member: String::new(),
        error_name: String::new(),
        destination: String::new(),
        signature: String::new(),
        reply_serial: None,
        unix_fds: 0,
        body: Vec::new(),
        fds: Vec::new(),
    };
    let mut i = 16usize;
    while i < end {
        i = align_up(i, 8);
        if i >= end {
            break;
        }
        let code = *buf.get(i).ok_or("truncated dbus header")?;
        i += 1;
        let (sig, next) = read_signature_at(buf, i, end)?;
        i = next;
        match (code, sig.as_str()) {
            (HDR_PATH, "o") => {
                let (value, next) = read_string_at(buf, i, end)?;
                incoming.path = value;
                i = next;
            }
            (HDR_INTERFACE, "s") => {
                let (value, next) = read_string_at(buf, i, end)?;
                incoming.interface = value;
                i = next;
            }
            (HDR_MEMBER, "s") => {
                let (value, next) = read_string_at(buf, i, end)?;
                incoming.member = value;
                i = next;
            }
            (HDR_ERROR, "s") => {
                let (value, next) = read_string_at(buf, i, end)?;
                incoming.error_name = value;
                i = next;
            }
            (HDR_DESTINATION, "s") => {
                let (value, next) = read_string_at(buf, i, end)?;
                incoming.destination = value;
                i = next;
            }
            (HDR_SENDER, "s") => {
                let (_value, next) = read_string_at(buf, i, end)?;
                i = next;
            }
            (HDR_SIGNATURE, "g") => {
                let (value, next) = read_signature_at(buf, i, end)?;
                incoming.signature = value;
                i = next;
            }
            (HDR_REPLY_SERIAL, "u") => {
                let (value, next) = read_u32_limited(buf, i, end)?;
                incoming.reply_serial = Some(value);
                i = next;
            }
            (HDR_UNIX_FDS, "u") => {
                let (value, next) = read_u32_limited(buf, i, end)?;
                incoming.unix_fds = value;
                i = next;
            }
            _ => return Err(format!("unsupported dbus header field {code} ({sig})")),
        }
    }
    Ok(incoming)
}

fn read_body_string(body: &[u8]) -> Result<String, String> {
    let (value, _) = read_string_at(body, 0, body.len())?;
    Ok(value)
}

fn read_body_u32(body: &[u8]) -> Result<u32, String> {
    let (value, _) = read_u32_limited(body, 0, body.len())?;
    Ok(value)
}

fn read_string_at(buf: &[u8], mut i: usize, limit: usize) -> Result<(String, usize), String> {
    i = align_up(i, 4);
    let (len, next) = read_u32_limited(buf, i, limit)?;
    i = next;
    let len = len as usize;
    if len > MAX_MESSAGE || i + len + 1 > limit {
        return Err("truncated dbus string".into());
    }
    let bytes = buf.get(i..i + len).ok_or("truncated dbus string")?;
    if buf.get(i + len) != Some(&0) {
        return Err("dbus string is not NUL-terminated".into());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "dbus string is not utf-8")?;
    Ok((text.to_owned(), i + len + 1))
}

fn read_signature_at(buf: &[u8], i: usize, limit: usize) -> Result<(String, usize), String> {
    let len = *buf.get(i).ok_or("truncated dbus signature")? as usize;
    if i + 1 + len + 1 > limit {
        return Err("truncated dbus signature".into());
    }
    let bytes = buf.get(i + 1..i + 1 + len).ok_or("truncated dbus signature")?;
    if buf.get(i + 1 + len) != Some(&0) {
        return Err("dbus signature is not NUL-terminated".into());
    }
    let text = std::str::from_utf8(bytes).map_err(|_| "dbus signature is not utf-8")?;
    Ok((text.to_owned(), i + 1 + len + 1))
}

fn read_u32_limited(buf: &[u8], mut i: usize, limit: usize) -> Result<(u32, usize), String> {
    i = align_up(i, 4);
    if i + 4 > limit {
        return Err("truncated dbus message".into());
    }
    Ok((read_u32_at(buf, i)?, i + 4))
}

fn read_u32_at(buf: &[u8], i: usize) -> Result<u32, String> {
    let src = buf.get(i..i + 4).ok_or("truncated dbus message")?;
    let mut bytes = [0u8; 4];
    bytes.copy_from_slice(src);
    Ok(u32::from_le_bytes(bytes))
}

#[allow(clippy::useless_conversion)]
fn take_rights(hdr: &libc::msghdr) -> Vec<OwnedFd> {
    let mut fds = Vec::new();
    // SAFETY: `hdr` was populated by `recvmsg` with a valid, aligned control buffer.
    let mut cmsg = unsafe { libc::CMSG_FIRSTHDR(hdr) };
    while !cmsg.is_null() {
        // SAFETY: `cmsg` is non-null and points within `hdr.msg_control`.
        let (level, kind, cmsg_len) = unsafe { ((*cmsg).cmsg_level, (*cmsg).cmsg_type, (*cmsg).cmsg_len) };
        if level == libc::SOL_SOCKET && kind == libc::SCM_RIGHTS {
            // SAFETY: `CMSG_LEN(0)` is the header size preceding `CMSG_DATA`.
            let header = usize::try_from(unsafe { libc::CMSG_LEN(0) }).unwrap_or(0);
            let total = usize::try_from(cmsg_len).unwrap_or(0);
            if total > header {
                let count = (total - header) / std::mem::size_of::<RawFd>();
                // SAFETY: `CMSG_DATA` points to `count` contiguous `RawFd` values.
                let data = unsafe { libc::CMSG_DATA(cmsg) };
                for idx in 0..count {
                    let mut raw: RawFd = -1;
                    // SAFETY: `copy_nonoverlapping` handles arbitrary alignment of `CMSG_DATA`.
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            data.add(idx * std::mem::size_of::<RawFd>()),
                            (&mut raw as *mut RawFd).cast::<u8>(),
                            std::mem::size_of::<RawFd>(),
                        );
                    }
                    if raw >= 0 {
                        // SAFETY: the descriptor was just received and is not owned elsewhere.
                        fds.push(unsafe { OwnedFd::from_raw_fd(raw) });
                    }
                }
            }
        }
        // SAFETY: `cmsg` is a valid control header inside `hdr`.
        cmsg = unsafe { libc::CMSG_NXTHDR(hdr, cmsg) };
    }
    fds
}

enum UnixAddr {
    Path(PathBuf),
    Abstract(Vec<u8>),
}

fn connect_unix(addr: &UnixAddr) -> Result<UnixStream, String> {
    match addr {
        UnixAddr::Path(path) => {
            UnixStream::connect(path).map_err(|error| format!("connect {}: {error}", path.display()))
        }
        UnixAddr::Abstract(name) => {
            use std::os::linux::net::SocketAddrExt;
            let socket = std::os::unix::net::SocketAddr::from_abstract_name(name)
                .map_err(|error| format!("abstract bus name: {error}"))?;
            UnixStream::connect_addr(&socket).map_err(|error| format!("connect abstract bus: {error}"))
        }
    }
}

fn parse_addresses(list: &str) -> Result<Vec<UnixAddr>, String> {
    let mut out = Vec::new();
    for entry in split_unescaped(list, ';') {
        if entry.is_empty() {
            continue;
        }
        if let Some(addr) = parse_unix(entry) {
            out.push(addr);
        }
    }
    Ok(out)
}

fn parse_unix(entry: &str) -> Option<UnixAddr> {
    let rest = entry.strip_prefix("unix:")?;
    let mut path = None;
    let mut abstract_name = None;
    for part in split_unescaped(rest, ',') {
        let (key, value) = part.split_once('=')?;
        let value = unescape(value);
        match key {
            "path" => path = Some(value),
            "abstract" => abstract_name = Some(value),
            _ => {}
        }
    }
    if let Some(path) = path {
        Some(UnixAddr::Path(PathBuf::from(path)))
    } else {
        abstract_name.map(|name| UnixAddr::Abstract(name.into_bytes()))
    }
}

fn split_unescaped(input: &str, separator: char) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            i += 3;
            continue;
        }
        if bytes[i] == separator as u8 {
            out.push(&input[start..i]);
            start = i + 1;
        }
        i += 1;
    }
    out.push(&input[start..]);
    out
}

fn unescape(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                out.push(value);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::os::unix::net::UnixListener;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    static TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    fn encode_error(reply_serial: u32, error_name: &str, detail: &str) -> Vec<u8> {
        let mut fields = vec![0u8; 16];
        write_header_string(&mut fields, HDR_ERROR, "s", error_name);
        write_header_u32(&mut fields, HDR_REPLY_SERIAL, reply_serial);
        let mut body = Vec::new();
        write_string(&mut body, detail);
        write_header_signature(&mut fields, "s");
        finish_message(ERROR, reply_serial.wrapping_add(1).max(1), fields, &body)
    }

    #[test]
    fn resolves_runtime_session_bus_fallback() {
        assert_eq!(
            session_runtime_bus_path(Some(OsStr::new("/run/user/1000"))),
            Some(PathBuf::from("/run/user/1000/bus"))
        );
        assert_eq!(session_runtime_bus_path(Some(OsStr::new(""))), None);
        assert_eq!(session_runtime_bus_path(None), None);
    }

    #[test]
    fn parses_bus_addresses() {
        let parsed = parse_addresses("unix:path=/tmp/bus,guid=abc;unix:abstract=/tmp/abs").unwrap();
        assert!(matches!(&parsed[0], UnixAddr::Path(path) if path.ends_with("bus")));
        assert!(matches!(&parsed[1], UnixAddr::Abstract(name) if name == b"/tmp/abs"));
        let escaped = parse_addresses("unix:path=/tmp/foo%2cbar").unwrap();
        assert!(matches!(&escaped[0], UnixAddr::Path(path) if path.ends_with("foo,bar")));
    }

    #[test]
    fn method_call_roundtrip() {
        let mut body = Vec::new();
        write_string(&mut body, WHO);
        write_string(&mut body, REASON);
        let bytes = encode_call(
            3,
            "org.freedesktop.ScreenSaver",
            "/org/freedesktop/ScreenSaver",
            "org.freedesktop.ScreenSaver",
            "Inhibit",
            "ss",
            &body,
        );
        let parsed = parse_fields(&bytes).unwrap();
        assert_eq!(bytes[0], b'l');
        assert_eq!(bytes[1], CALL);
        assert_eq!(bytes[3], 1);
        assert_eq!(parsed.member, "Inhibit");
        assert_eq!(parsed.path, "/org/freedesktop/ScreenSaver");
        assert_eq!(parsed.destination, "org.freedesktop.ScreenSaver");
        assert_eq!(parsed.signature, "ss");
        let header_padded = align_up(16 + read_u32_at(&bytes, 12).unwrap() as usize, 8);
        let (who, next) = read_string_at(&bytes, header_padded, bytes.len()).unwrap();
        let (reason, _) = read_string_at(&bytes, next, bytes.len()).unwrap();
        assert_eq!(who, WHO);
        assert_eq!(reason, REASON);
    }

    #[test]
    fn screensaver_inhibit_is_released() {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("nitrate-awake-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bus");
        let listener = UnixListener::bind(&path).unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let result = serve_screensaver(listener);
            let _ = done_tx.send(result);
        });
        let address = format!("unix:path={}", path.display());
        let bus = Bus::connect_address(&address).expect("connect to test bus");
        let guard = Guard { _logind: None, _saver: Some(inhibit_session_on(bus).expect("inhibit against test bus")) };
        drop(guard);
        let seen = done_rx.recv_timeout(Duration::from_secs(3)).expect("server finished");
        let _ = std::fs::remove_dir_all(&dir);
        let seen = seen.expect("server session");
        assert_eq!(seen, vec!["Hello".to_owned(), "Inhibit".to_owned(), "UnInhibit".to_owned()]);
    }

    #[test]
    fn session_manager_fallback_inhibits_and_releases() {
        let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("nitrate-awake-sm-{}-{seq}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("bus");
        let listener = UnixListener::bind(&path).unwrap();
        let (done_tx, done_rx) = mpsc::channel();
        thread::spawn(move || {
            let result = serve_session_manager(listener);
            let _ = done_tx.send(result);
        });
        let address = format!("unix:path={}", path.display());
        let bus = Bus::connect_address(&address).expect("connect to test bus");
        let guard =
            Guard { _logind: None, _saver: Some(inhibit_session_on(bus).expect("fallback to session manager")) };
        drop(guard);
        let seen = done_rx.recv_timeout(Duration::from_secs(3)).expect("server finished");
        let _ = std::fs::remove_dir_all(&dir);
        let seen = seen.expect("server session");
        assert_eq!(
            seen,
            vec![
                "org.freedesktop.DBus.Hello".to_owned(),
                "org.freedesktop.ScreenSaver.Inhibit".to_owned(),
                "org.gnome.SessionManager.Inhibit".to_owned(),
                "org.gnome.SessionManager.Uninhibit".to_owned(),
            ]
        );
    }

    fn serve_session_manager(listener: UnixListener) -> Result<Vec<String>, String> {
        let mut conn = accept_handshake(listener)?;
        let mut seen = Vec::new();
        for _ in 0..5 {
            let message = conn.read_message()?;
            seen.push(format!("{}.{}", message.interface, message.member));
            match (message.interface.as_str(), message.member.as_str()) {
                ("org.freedesktop.DBus", "Hello") => {
                    let mut body = Vec::new();
                    write_string(&mut body, ":1.9");
                    let reply = encode_return(message.serial, "s", &body);
                    conn.stream.write_all(&reply).map_err(|error| error.to_string())?;
                }
                ("org.freedesktop.ScreenSaver", "Inhibit") => {
                    let reply =
                        encode_error(message.serial, "org.freedesktop.DBus.Error.ServiceUnknown", "not provided");
                    conn.stream.write_all(&reply).map_err(|error| error.to_string())?;
                }
                ("org.gnome.SessionManager", "Inhibit") => {
                    let (app, next) = read_string_at(&message.body, 0, message.body.len())?;
                    let (xid, next) = read_u32_limited(&message.body, next, message.body.len())?;
                    let (reason, next) = read_string_at(&message.body, next, message.body.len())?;
                    let (flags, _) = read_u32_limited(&message.body, next, message.body.len())?;
                    if app != WHO || xid != 0 || reason != REASON || flags != SESSION_INHIBIT_FLAGS {
                        return Err(format!("unexpected Inhibit args: {app}/{xid}/{reason}/{flags}"));
                    }
                    let mut body = Vec::new();
                    write_u32(&mut body, 42);
                    let reply = encode_return(message.serial, "u", &body);
                    conn.stream.write_all(&reply).map_err(|error| error.to_string())?;
                }
                ("org.gnome.SessionManager", "Uninhibit") => {
                    let cookie = read_body_u32(&message.body)?;
                    if cookie != 42 {
                        return Err(format!("Uninhibit cookie {cookie}"));
                    }
                    let reply = encode_return(message.serial, "", &[]);
                    conn.stream.write_all(&reply).map_err(|error| error.to_string())?;
                    break;
                }
                (iface, member) => return Err(format!("unexpected {iface}.{member}")),
            }
        }
        Ok(seen)
    }

    fn accept_handshake(listener: UnixListener) -> Result<Conn, String> {
        let (stream, _) = listener.accept().map_err(|error| error.to_string())?;
        stream.set_read_timeout(Some(Duration::from_secs(2))).map_err(|error| error.to_string())?;
        stream.set_write_timeout(Some(Duration::from_secs(2))).map_err(|error| error.to_string())?;
        let first = read_line(&stream)?;
        if !first.trim_start_matches('\0').starts_with("AUTH") {
            return Err(format!("expected AUTH, got {first}"));
        }
        stream_write(&stream, b"OK 00112233445566778899aabbccddeeff\r\n")?;
        let negotiate = read_line(&stream)?;
        if !negotiate.starts_with("NEGOTIATE_UNIX_FD") {
            return Err(format!("expected NEGOTIATE_UNIX_FD, got {negotiate}"));
        }
        stream_write(&stream, b"AGREE_UNIX_FD\r\n")?;
        let begin = read_line(&stream)?;
        if begin != "BEGIN" {
            return Err(format!("expected BEGIN, got {begin}"));
        }
        Ok(Conn { stream, pending: Vec::new(), pending_fds: VecDeque::new() })
    }

    fn serve_screensaver(listener: UnixListener) -> Result<Vec<String>, String> {
        let mut conn = accept_handshake(listener)?;
        let mut seen = Vec::new();
        for _ in 0..4 {
            let message = conn.read_message()?;
            seen.push(message.member.clone());
            match message.member.as_str() {
                "Hello" => {
                    let mut body = Vec::new();
                    write_string(&mut body, ":1.7");
                    let reply = encode_return(message.serial, "s", &body);
                    conn.stream.write_all(&reply).map_err(|error| error.to_string())?;
                }
                "Inhibit" => {
                    let mut body = Vec::new();
                    write_u32(&mut body, 7);
                    let reply = encode_return(message.serial, "u", &body);
                    conn.stream.write_all(&reply).map_err(|error| error.to_string())?;
                }
                "UnInhibit" => {
                    let cookie = read_body_u32(&message.body)?;
                    if cookie != 7 {
                        return Err(format!("UnInhibit cookie {cookie}"));
                    }
                    let reply = encode_return(message.serial, "", &[]);
                    conn.stream.write_all(&reply).map_err(|error| error.to_string())?;
                    break;
                }
                other => return Err(format!("unexpected member {other}")),
            }
        }
        Ok(seen)
    }

    fn stream_write(stream: &UnixStream, bytes: &[u8]) -> Result<(), String> {
        (&*stream).write_all(bytes).map_err(|error| error.to_string())
    }

    #[test]
    fn real_session_bus_rejects_an_unknown_screensaver() {
        let Some(daemon) = TestDaemon::start() else { return };
        let mut bus = Bus::connect_address(&daemon.address).expect("handshake with dbus-daemon");
        let error = bus.inhibit_screensaver().expect_err("no screensaver service on the private bus");
        assert!(
            error.contains("org.freedesktop.DBus.Error")
                || error.contains("ServiceUnknown")
                || error.contains("not provided"),
            "{error}"
        );
    }

    #[test]
    fn system_bus_inhibit_speaks_dbus_or_is_absent() {
        if std::env::var_os("DBUS_SYSTEM_BUS_ADDRESS").is_none()
            && !std::path::Path::new("/run/dbus/system_bus_socket").exists()
            && !std::path::Path::new("/var/run/dbus/system_bus_socket").exists()
        {
            return;
        }
        match Bus::connect_system().and_then(|mut bus| bus.inhibit_logind()) {
            Ok(fd) => drop(fd),
            Err(error) => {
                let broken = ["not little-endian", "truncated dbus", "unsupported dbus", "no dbus reply"];
                assert!(!broken.iter().any(|part| error.contains(part)), "{error}");
            }
        }
    }

    struct TestDaemon {
        child: std::process::Child,
        address: String,
        dir: PathBuf,
    }

    impl TestDaemon {
        fn start() -> Option<Self> {
            let seq = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("nitrate-dbus-{}-{seq}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).ok()?;
            let socket = dir.join("bus");
            let address = format!("unix:path={}", socket.display());
            let mut child = std::process::Command::new("dbus-daemon")
                .args(["--session", "--nofork", "--nosyslog", "--nopidfile", "--address", &address])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .ok()?;
            for _ in 0..30 {
                if socket.exists() {
                    return Some(Self { child, address, dir });
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = child.kill();
            let _ = child.wait();
            let _ = std::fs::remove_dir_all(&dir);
            None
        }
    }

    impl Drop for TestDaemon {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}
