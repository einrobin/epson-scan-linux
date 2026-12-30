//! Byte transports to the scanner.
//!
//! * USB: the ES-60W exposes a vendor-specific interface with one bulk OUT and
//!   one bulk IN endpoint (plus an interrupt IN for button events). ESC/I-2
//!   bytes are sent as-is (usbfs via `nusb`).
//! * Network: TCP port 1865, ESC/I-2 bytes wrapped in "IS" packets.

use anyhow::{Context, Result, anyhow, bail};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::time::Duration;

pub const EPSON_VID: u16 = 0x04b8;
pub const ES60W_PID: u16 = 0x016e;
pub const NET_PORT: u16 = 1865;

pub trait Transport {
    /// Send `data`. `reply_len` is how many bytes the caller will read back
    /// next (the network protocol transmits this hint; USB ignores it).
    fn write(&mut self, data: &[u8], reply_len: usize) -> Result<()>;
    /// Read exactly `n` bytes.
    fn read(&mut self, n: usize) -> Result<Vec<u8>>;
    fn is_network(&self) -> bool;
    fn close(&mut self) {}
    /// Throw away buffered/stale input after a protocol hiccup.
    fn resync(&mut self) {}
    /// Wait up to `timeout` for an unsolicited event from the scanner (button press,
    /// disconnect, ...). Returns its raw bytes. Only call while no command is in progress.
    fn poll_event(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>> {
        std::thread::sleep(timeout);
        Ok(None)
    }
}

// ---------------------------------------------------------------- USB ----

pub struct UsbTransport {
    _iface: nusb::Interface,
    ep_out: nusb::Endpoint<nusb::transfer::Bulk, nusb::transfer::Out>,
    ep_in: nusb::Endpoint<nusb::transfer::Bulk, nusb::transfer::In>,
    /// Interrupt IN endpoint: the scanner reports button presses and other events here.
    ep_int: Option<nusb::Endpoint<nusb::transfer::Interrupt, nusb::transfer::In>>,
    pending: Vec<u8>,
    timeout: Duration,
}

pub struct UsbDeviceSummary {
    pub bus: String,
    pub address: u8,
    pub product_id: u16,
    pub product: String,
    pub serial: String,
}

pub fn list_usb() -> Result<Vec<UsbDeviceSummary>> {
    use nusb::MaybeFuture;
    Ok(nusb::list_devices()
        .wait()?
        .filter(|d| d.vendor_id() == EPSON_VID)
        .map(|d| UsbDeviceSummary {
            bus: d.bus_id().to_string(),
            address: d.device_address(),
            product_id: d.product_id(),
            product: d.product_string().unwrap_or("").to_string(),
            serial: d.serial_number().unwrap_or("").to_string(),
        })
        .collect())
}

/// Open the first Epson ES-60W (or, if `any_epson`, the first Epson device).
fn open_usb_device(any_epson: bool) -> Result<nusb::Device> {
    use nusb::MaybeFuture;
    let info = nusb::list_devices()
        .wait()?
        .find(|d| d.vendor_id() == EPSON_VID && (any_epson || d.product_id() == ES60W_PID))
        .ok_or_else(|| {
            anyhow!("no Epson ES-60W found on USB (is it switched on and plugged in?)")
        })?;
    log::info!(
        "USB device {:04x}:{:04x} '{}' serial {} at bus {} addr {}",
        info.vendor_id(),
        info.product_id(),
        info.product_string().unwrap_or("?"),
        info.serial_number().unwrap_or("?"),
        info.bus_id(),
        info.device_address()
    );
    info.open().wait().context(
        "opening USB device failed; check permissions on /dev/bus/usb (see README for a udev rule)",
    )
}

impl UsbTransport {
    /// Open the first Epson ES-60W (or, if `any_epson`, the first Epson device).
    pub fn open(any_epson: bool) -> Result<Self> {
        use nusb::MaybeFuture;
        use nusb::descriptors::TransferType;
        use nusb::transfer::Direction;

        let dev = open_usb_device(any_epson)?;
        let cfg = dev.active_configuration()?;
        // Pick the first interface that has a bulk IN + bulk OUT pair.
        let mut found = None;
        for iface in cfg.interfaces() {
            for alt in iface.alt_settings() {
                let mut bin = None;
                let mut bout = None;
                let mut int_in = None;
                for ep in alt.endpoints() {
                    match (ep.transfer_type(), ep.direction()) {
                        (TransferType::Bulk, Direction::In) => bin = bin.or(Some(ep.address())),
                        (TransferType::Bulk, Direction::Out) => bout = bout.or(Some(ep.address())),
                        (TransferType::Interrupt, Direction::In) => {
                            int_in = int_in.or(Some(ep.address()))
                        }
                        _ => {}
                    }
                }
                if let (Some(i), Some(o)) = (bin, bout) {
                    found = Some((iface.interface_number(), i, o, int_in));
                    break;
                }
            }
            if found.is_some() {
                break;
            }
        }
        let (ifnum, ep_in, ep_out, ep_int) =
            found.ok_or_else(|| anyhow!("no bulk endpoints on scanner"))?;
        log::debug!(
            "interface {ifnum}, bulk in {ep_in:#04x}, bulk out {ep_out:#04x}, interrupt in {ep_int:02x?}"
        );
        let iface = dev.detach_and_claim_interface(ifnum).wait().context(
            "claiming the scanner's USB interface failed (is another program using it?)",
        )?;
        let ep_out = iface.endpoint::<nusb::transfer::Bulk, nusb::transfer::Out>(ep_out)?;
        let ep_in = iface.endpoint::<nusb::transfer::Bulk, nusb::transfer::In>(ep_in)?;
        let ep_int = match ep_int {
            Some(a) => iface
                .endpoint::<nusb::transfer::Interrupt, nusb::transfer::In>(a)
                .ok(),
            None => None,
        };
        let mut t = UsbTransport {
            _iface: iface,
            ep_out,
            ep_in,
            ep_int,
            pending: Vec::new(),
            timeout: Duration::from_secs(30),
        };
        t.drain();
        Ok(t)
    }
}

impl UsbTransport {
    /// Discard anything a previous (interrupted) session left in the IN pipe.
    fn drain(&mut self) {
        self.pending.clear();
        let mps = self.ep_in.max_packet_size().max(1);
        for _ in 0..64 {
            let c = self.ep_in.transfer_blocking(
                nusb::transfer::Buffer::new(mps * 64),
                Duration::from_millis(150),
            );
            if c.status.is_err() || c.actual_len == 0 {
                break;
            }
            log::debug!("drained {} stale bytes", c.actual_len);
        }
    }
}

impl Transport for UsbTransport {
    fn resync(&mut self) {
        self.drain();
    }

    fn poll_event(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>> {
        let Some(ep) = self.ep_int.as_mut() else {
            std::thread::sleep(timeout);
            return Ok(None);
        };
        // Keep one interrupt transfer outstanding at all times and never cancel it on a
        // timeout: cancelling and resubmitting can lose the scanner's event packet.
        if ep.pending() == 0 {
            let len = ep.max_packet_size().max(1);
            ep.submit(nusb::transfer::Buffer::new(len));
        }
        let Some(c) = ep.wait_next_complete(timeout) else {
            return Ok(None);
        };
        match c.status {
            Ok(()) if c.actual_len > 0 => Ok(Some(c.buffer[..c.actual_len].to_vec())),
            Ok(()) | Err(nusb::transfer::TransferError::Cancelled) => Ok(None),
            Err(e) => bail!("USB event read failed: {e}"),
        }
    }

    fn write(&mut self, data: &[u8], _reply_len: usize) -> Result<()> {
        log::trace!("USB >> {}", hex_preview(data));
        let c = self
            .ep_out
            .transfer_blocking(data.to_vec().into(), self.timeout);
        c.status.map_err(|e| anyhow!("USB write failed: {e}"))?;
        if c.actual_len != data.len() {
            bail!("USB short write ({} of {})", c.actual_len, data.len());
        }
        Ok(())
    }

    fn read(&mut self, n: usize) -> Result<Vec<u8>> {
        let mps = self.ep_in.max_packet_size().max(1);
        while self.pending.len() < n {
            let want = n - self.pending.len();
            // Request a multiple of the packet size; cap a single transfer at 1 MiB.
            let req = want.min(1 << 20).div_ceil(mps) * mps;
            let c = self
                .ep_in
                .transfer_blocking(nusb::transfer::Buffer::new(req), self.timeout);
            match c.status {
                Ok(()) => {}
                Err(nusb::transfer::TransferError::Cancelled) => bail!("USB read timed out"),
                Err(e) => bail!("USB read failed: {e}"),
            }
            self.pending.extend_from_slice(&c.buffer[..c.actual_len]);
        }
        let rest = self.pending.split_off(n);
        let out = std::mem::replace(&mut self.pending, rest);
        log::trace!("USB << {}", hex_preview(&out));
        Ok(out)
    }

    fn is_network(&self) -> bool {
        false
    }
}

/// The vendor interface (class FF, subclass AA, protocol 01) that carries [`crate::d4`] packets.
pub struct UsbSetupPipe {
    _iface: nusb::Interface,
    ep_out: nusb::Endpoint<nusb::transfer::Bulk, nusb::transfer::Out>,
    ep_in: nusb::Endpoint<nusb::transfer::Bulk, nusb::transfer::In>,
}

impl UsbSetupPipe {
    pub fn open() -> Result<Self> {
        use nusb::MaybeFuture;
        use nusb::descriptors::TransferType;
        use nusb::transfer::Direction;

        let dev = open_usb_device(false)?;
        let cfg = dev.active_configuration()?;
        let alt = cfg
            .interface_alt_settings()
            .find(|a| (a.class(), a.subclass(), a.protocol()) == (0xff, 0xaa, 0x01))
            .ok_or_else(|| anyhow!("the scanner has no USB setup interface"))?;
        let bulk = |dir| {
            alt.endpoints()
                .find(|e| e.transfer_type() == TransferType::Bulk && e.direction() == dir)
                .map(|e| e.address())
                .ok_or_else(|| anyhow!("the scanner's USB setup interface has no bulk endpoints"))
        };
        let (ep_in, ep_out) = (bulk(Direction::In)?, bulk(Direction::Out)?);
        let iface = dev
            .detach_and_claim_interface(alt.interface_number())
            .wait()
            .context("claiming the USB setup interface failed (is another program using it?)")?;
        Ok(UsbSetupPipe {
            ep_out: iface.endpoint(ep_out)?,
            ep_in: iface.endpoint(ep_in)?,
            _iface: iface,
        })
    }
}

impl crate::d4::Pipe for UsbSetupPipe {
    // No tracing here: the data can contain the Wi-Fi password.
    fn write(&mut self, data: &[u8]) -> Result<()> {
        let c = self
            .ep_out
            .transfer_blocking(data.to_vec().into(), Duration::from_secs(10));
        c.status.map_err(|e| anyhow!("USB write failed: {e}"))?;
        if c.actual_len != data.len() {
            bail!("USB short write ({} of {})", c.actual_len, data.len());
        }
        Ok(())
    }

    fn read(&mut self, timeout: Duration) -> Result<Vec<u8>> {
        let len = self.ep_in.max_packet_size().max(1) * 32;
        let c = self
            .ep_in
            .transfer_blocking(nusb::transfer::Buffer::new(len), timeout);
        match c.status {
            // A transfer cancelled on timeout can still have received something.
            Ok(()) | Err(nusb::transfer::TransferError::Cancelled) => {
                Ok(c.buffer[..c.actual_len].to_vec())
            }
            Err(e) => bail!("USB read failed: {e}"),
        }
    }
}

// ------------------------------------------------------------ Network ----

/// IS packet header (12 bytes):
///   0..2  "IS"
///   2     packet type (high byte)    e.g. 0x20 data, 0x21 session, 0x10 keep-alive
///   3     packet type (low byte)     0x2100 = open/lock, 0x2101 = close
///   4     0x00 (scanner -> host: flags byte)
///   5     0x0C header length
///   6..10 payload length, big endian
///   10..12 0
/// Replies from the scanner use type 0x80 (connection greeting), 0xA0 (data), 0xA1 (session).
pub struct NetTransport {
    sock: TcpStream,
    /// Bytes the scanner already knows we want to read (sent in the last data packet).
    announced: usize,
    pending: Vec<u8>,
    open: bool,
    /// Event packets (type 0x90) that arrived while reading a reply.
    events: std::collections::VecDeque<Vec<u8>>,
    last_sent: std::time::Instant,
}

/// Idle sessions are kept alive with an empty 0x1000 packet.
const KEEPALIVE: Duration = Duration::from_secs(240);

struct IsPacket {
    kind: u8,
    flags: u8,
    payload: Vec<u8>,
}

impl NetTransport {
    pub fn connect(host: &str) -> Result<Self> {
        let addr: SocketAddr = if host.contains(':') && host.parse::<SocketAddr>().is_ok() {
            host.parse()?
        } else {
            (host, NET_PORT)
                .to_socket_addrs()?
                .next()
                .ok_or_else(|| anyhow!("cannot resolve {host}"))?
        };
        log::info!("connecting to {addr}");
        let sock =
            TcpStream::connect_timeout(&addr, Duration::from_secs(5)).with_context(|| {
                format!("cannot connect to scanner at {addr} (is Wi-Fi on and the IP right?)")
            })?;
        sock.set_nodelay(true)?;
        // Notice within ~25 s that the scanner was switched off: an idle session (waiting for
        // the button) would otherwise look alive until the next keep-alive packet times out.
        let ka = socket2::TcpKeepalive::new()
            .with_time(Duration::from_secs(10))
            .with_interval(Duration::from_secs(5))
            .with_retries(3);
        socket2::SockRef::from(&sock).set_tcp_keepalive(&ka)?;
        sock.set_read_timeout(Some(Duration::from_secs(60)))?;
        let mut t = NetTransport {
            sock,
            announced: 0,
            pending: Vec::new(),
            open: false,
            events: Default::default(),
            last_sent: std::time::Instant::now(),
        };

        // 1. Greeting from the scanner.
        let hello = t.recv_packet()?;
        if hello.kind != 0x80 || hello.payload.len() < 2 {
            bail!(
                "unexpected greeting from scanner (type {:#04x})",
                hello.kind
            );
        }
        let status = hello.payload.get(2).copied().unwrap_or(0);
        match status {
            0 => {}
            0x80 | 0x81 => bail!("scanner is in use by another computer"),
            0x82 => bail!("scanner is busy"),
            s => bail!("scanner refused the connection (status {s:#04x})"),
        }
        // 2. Open the session (lock). With flag 0x10 the scanner expects a timeout block.
        let payload = if hello.flags & 0x10 != 0 {
            let timeout: u32 = 300; // seconds
            let mut p = vec![0x01, 0xA0, 0x04];
            p.extend_from_slice(&timeout.to_be_bytes());
            p
        } else {
            Vec::new()
        };
        t.send_packet(0x21, 0x00, &payload)?;
        let r = t.recv_packet()?;
        if r.kind != 0xA1 || r.payload.first() != Some(&0x06) {
            bail!(
                "scanner did not accept the session (type {:#04x}, {:02x?})",
                r.kind,
                r.payload
            );
        }
        t.open = true;
        Ok(t)
    }

    fn send_packet(&mut self, hi: u8, lo: u8, payload: &[u8]) -> Result<()> {
        let mut p = Vec::with_capacity(12 + payload.len());
        p.extend_from_slice(b"IS");
        p.push(hi);
        p.push(lo);
        p.push(0x00);
        p.push(0x0C);
        p.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        p.extend_from_slice(&[0, 0]);
        p.extend_from_slice(payload);
        log::trace!("NET >> {}", hex_preview(&p));
        self.sock.write_all(&p)?;
        self.last_sent = std::time::Instant::now();
        Ok(())
    }

    fn recv_packet(&mut self) -> Result<IsPacket> {
        let mut h = [0u8; 12];
        self.sock
            .read_exact(&mut h)
            .context("network read failed")?;
        if &h[0..2] != b"IS" {
            bail!("bad IS packet header {:02x?}", h);
        }
        let len = u32::from_be_bytes([h[6], h[7], h[8], h[9]]) as usize;
        let mut payload = vec![0u8; len];
        self.sock.read_exact(&mut payload)?;
        log::trace!("NET << {} {}", hex_preview(&h), hex_preview(&payload));
        Ok(IsPacket {
            kind: h[2],
            flags: h[4],
            payload,
        })
    }

    /// Data packet (0x2000): [BE32 send length][BE32 expected reply length] + data.
    fn send_data(&mut self, data: &[u8], reply_len: usize) -> Result<()> {
        let mut p = Vec::with_capacity(8 + data.len());
        p.extend_from_slice(&(data.len() as u32).to_be_bytes());
        p.extend_from_slice(&(reply_len as u32).to_be_bytes());
        p.extend_from_slice(data);
        self.send_packet(0x20, 0x00, &p)
    }
}

impl Transport for NetTransport {
    fn write(&mut self, data: &[u8], reply_len: usize) -> Result<()> {
        self.send_data(data, reply_len)?;
        if reply_len != 0 {
            self.announced = reply_len;
        }
        Ok(())
    }

    fn read(&mut self, n: usize) -> Result<Vec<u8>> {
        if self.pending.len() < n {
            if self.announced == 0 {
                // Ask the scanner for the bytes we want next.
                self.send_data(&[], n - self.pending.len())?;
            }
            self.announced = 0;
        }
        while self.pending.len() < n {
            let p = self.recv_packet()?;
            match p.kind {
                0xA0 => self.pending.extend_from_slice(&p.payload),
                0x90 => self.events.push_back(p.payload),
                k => log::debug!("ignoring IS packet type {k:#04x}"),
            }
        }
        let rest = self.pending.split_off(n);
        Ok(std::mem::replace(&mut self.pending, rest))
    }

    fn is_network(&self) -> bool {
        true
    }

    fn poll_event(&mut self, timeout: Duration) -> Result<Option<Vec<u8>>> {
        if let Some(e) = self.events.pop_front() {
            return Ok(Some(e));
        }
        if self.last_sent.elapsed() > KEEPALIVE {
            self.send_packet(0x10, 0x00, &[])?;
        }
        // Wait for the start of a packet without consuming it, then read it whole.
        self.sock
            .set_read_timeout(Some(timeout.max(Duration::from_millis(1))))?;
        let mut b = [0u8; 1];
        let peeked = self.sock.peek(&mut b);
        self.sock.set_read_timeout(Some(Duration::from_secs(60)))?;
        match peeked {
            Ok(0) => bail!("the scanner closed the network connection"),
            Ok(_) => {}
            // An elapsed read timeout is EAGAIN on Linux; ETIMEDOUT means the connection is dead.
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => return Ok(None),
            Err(e) => return Err(e.into()),
        }
        let p = self.recv_packet()?;
        if p.kind == 0x90 {
            Ok(Some(p.payload))
        } else {
            log::debug!("unexpected IS packet type {:#04x} while idle", p.kind);
            Ok(None)
        }
    }

    fn close(&mut self) {
        if self.open {
            self.open = false;
            if self.send_packet(0x21, 0x01, &[]).is_ok() {
                let _ = self.sock.set_read_timeout(Some(Duration::from_secs(3)));
                let _ = self.recv_packet();
            }
        }
    }
}

impl Drop for NetTransport {
    fn drop(&mut self) {
        self.close();
    }
}

/// Probe a /24 subnet for something listening on the scanner port.
pub fn discover_subnet(prefix: &str) -> Vec<String> {
    use std::sync::mpsc;
    let (tx, rx) = mpsc::channel();
    let mut handles = Vec::new();
    for chunk in (1u8..=254).collect::<Vec<_>>().chunks(32) {
        let chunk = chunk.to_vec();
        let tx = tx.clone();
        let prefix = prefix.to_string();
        handles.push(std::thread::spawn(move || {
            for i in chunk {
                let ip = format!("{prefix}.{i}");
                if let Ok(a) = format!("{ip}:{NET_PORT}").parse::<SocketAddr>()
                    && TcpStream::connect_timeout(&a, Duration::from_millis(400)).is_ok()
                {
                    let _ = tx.send(ip);
                }
            }
        }));
    }
    drop(tx);
    for h in handles {
        let _ = h.join();
    }
    let mut v: Vec<String> = rx.into_iter().collect();
    v.sort();
    v
}

pub fn hex_preview(b: &[u8]) -> String {
    let n = b.len().min(80);
    let printable: String = b[..n]
        .iter()
        .map(|&c| {
            if (32..127).contains(&c) {
                c as char
            } else {
                '.'
            }
        })
        .collect();
    format!(
        "[{}] {:02x?}{} \"{}\"",
        b.len(),
        &b[..n.min(24)],
        if b.len() > 24 { "…" } else { "" },
        printable
    )
}
