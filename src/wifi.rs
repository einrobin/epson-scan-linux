//! Wi-Fi setup over USB: list networks, join one, read the network status.
//!
//! The scanner's `EPSON-XCTRL` service (see [`crate::d4`]) takes SOAP messages that read and
//! write groups of settings. See PROTOCOL.md, section 7.

use crate::d4::{Channel, Pipe};
use anyhow::{Context, Result, anyhow, bail};
use roxmltree::{Document, Node};
use std::time::{Duration, Instant};

const SERVICE: &str = "EPSON-XCTRL";
const REQUEST_LINE: &[u8] = b"WSDConfigReq:Operation\x1b\r\n";
const SCAN_TIMEOUT: Duration = Duration::from_secs(60);

const NS_CONFIG: &str = "http://schemas.epson.net/ws/2008/07/config";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Network {
    pub ssid: String,
    pub channel: u32,
    pub security: Security,
    /// 0 (weak) to 3 (strong), if known.
    pub signal: Option<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Security {
    Open,
    Wep,
    Wpa,
    Other(u32),
}

impl Security {
    fn from_code(c: u32) -> Self {
        match c {
            0 => Security::Open,
            1 | 2 => Security::Wep,
            3 | 4 => Security::Wpa,
            c => Security::Other(c),
        }
    }
}

impl std::fmt::Display for Security {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Security::Open => f.pad("open"),
            Security::Wep => f.pad("WEP"),
            Security::Wpa => f.pad("WPA"),
            Security::Other(c) => f.pad(&format!("secured ({c})")),
        }
    }
}

/// Network settings as the scanner reports them. Fields it leaves out are empty.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Status {
    /// The network the scanner is set up for.
    pub ssid: String,
    /// The network it is connected to right now.
    pub connected_ssid: String,
    pub ip: String,
    pub netmask: String,
    pub gateway: String,
    pub mac: String,
    pub dhcp: Option<bool>,
}

pub struct WifiSetup {
    pipe: Box<dyn Pipe>,
    poll_interval: Duration,
}

impl WifiSetup {
    pub fn new(pipe: Box<dyn Pipe>) -> Self {
        WifiSetup {
            pipe,
            poll_interval: Duration::from_secs(2),
        }
    }

    pub fn status(&mut self) -> Result<Status> {
        let r = self.get(&["NWDataInfo", "WLANDataInfo"])?;
        let doc = r.document()?;
        let nw = |item| value(doc.root(), "NWDataInfo", item).unwrap_or_default();
        let wlan = |item| value(doc.root(), "WLANDataInfo", item).unwrap_or_default();
        Ok(Status {
            ssid: wlan("SSIDEdit"),
            connected_ssid: wlan("SSIDCurrent"),
            ip: nw("IPAddress"),
            netmask: nw("SubnetMask"),
            gateway: nw("DefGateway"),
            mac: nw("MACAddress"),
            dhcp: match nw("IPAddressMode").as_str() {
                "0" => Some(true),
                "1" => Some(false),
                _ => None,
            },
        })
    }

    /// Networks in range of the scanner, strongest first.
    pub fn scan(&mut self) -> Result<Vec<Network>> {
        let started = self.set("SSIDScan", &[("SSIDScan", "1")])?;
        if started.value("SSIDScan", "SSIDScan")?.as_deref() != Some("1") {
            bail!("the scanner did not start searching for networks (is its Wi-Fi switch on?)");
        }
        let end = Instant::now() + SCAN_TIMEOUT;
        loop {
            std::thread::sleep(self.poll_interval);
            let state = self.get(&["SSIDScan"])?;
            match state.value("SSIDScan", "SSIDScan")?.as_deref() {
                Some("2") => break,
                Some("1") if Instant::now() < end => {}
                Some("1") => bail!("the scanner's search for networks takes too long"),
                s => bail!("the scanner's search for networks failed (state {s:?})"),
            }
        }
        let r = self.get(&["SSIDList"])?;
        let mut found = parse_networks(&r.document()?);
        found.sort_by(|a, b| b.signal.cmp(&a.signal).then_with(|| a.ssid.cmp(&b.ssid)));
        Ok(found)
    }

    /// Store the network to join. `password` is `None` for an open network.
    pub fn join(&mut self, ssid: &str, password: Option<&str>) -> Result<()> {
        check_ssid(ssid)?;
        if let Some(p) = password {
            check_password(p)?;
        }
        match self.get(&["AUTHENTICATIONDataInfo"]) {
            Ok(r) => {
                if r.value("AUTHENTICATIONDataInfo", "AdminLock")?.as_deref() == Some("1") {
                    bail!("the scanner's settings are locked with an administrator password");
                }
            }
            Err(e) => log::debug!("no administrator lock information: {e:#}"),
        }

        // The same values Epson's setup program sends. Security type 9 lets the scanner find
        // out the kind of WPA itself; the channel is irrelevant for joining an access point.
        let mut wlan = vec![
            ("WlanType", "0"),
            ("SSIDEdit", ssid),
            ("AssociationMode", "0"),
        ];
        match password {
            Some(p) => wlan.extend([("SecurityType", "9"), ("SecurityKey", p)]),
            None => wlan.push(("SecurityType", "0")),
        }
        wlan.push(("Channel", "11"));
        let groups = group("NWDataInfo", &[("LanMode", "1")]) + &group("WLANDataInfo", &wlan);
        self.request(&set_message(&groups))
            .context("the scanner did not accept the Wi-Fi settings")?;
        Ok(())
    }

    fn get(&mut self, groups: &[&str]) -> Result<Reply> {
        self.request(&get_message(groups))
    }

    fn set(&mut self, name: &str, items: &[(&str, &str)]) -> Result<Reply> {
        self.request(&set_message(&group(name, items)))
    }

    /// One exchange. Like Epson's software, each uses a channel of its own.
    fn request(&mut self, xml: &str) -> Result<Reply> {
        log::debug!("setup request: {}", redact(xml));
        let mut channel = Channel::open(self.pipe.as_mut(), SERVICE)?;
        let r = channel
            .send(&[REQUEST_LINE, xml.as_bytes()])
            .and_then(|()| channel.receive());
        channel.close();
        let reply = Reply::parse(&r?)?;
        log::debug!("setup reply: {}", redact(&reply.xml));
        reply.check()?;
        Ok(reply)
    }
}

pub fn check_ssid(ssid: &str) -> Result<()> {
    if ssid.is_empty() || ssid.len() > 32 {
        bail!("a network name has 1 to 32 bytes");
    }
    if ssid.chars().any(char::is_control) {
        bail!("the network name contains control characters");
    }
    Ok(())
}

pub fn check_password(p: &str) -> Result<()> {
    let printable = p.bytes().all(|b| (0x20..0x7f).contains(&b));
    let hex_key = p.len() == 64 && p.bytes().all(|b| b.is_ascii_hexdigit());
    if !printable || !((8..=63).contains(&p.len()) || hex_key) {
        bail!("a Wi-Fi password has 8 to 63 ASCII characters (or 64 hex digits)");
    }
    Ok(())
}

// --------------------------------------------------------------- messages --

fn envelope(body: &str) -> String {
    format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?>\
         <soap:Envelope xmlns:soap=\"http://www.w3.org/2003/05/soap-envelope\" \
         xmlns:wec=\"{NS_CONFIG}\" xmlns:ijcp=\"{NS_CONFIG}-data/ijcp\">\
         <soap:Body>{body}</soap:Body></soap:Envelope>"
    )
}

fn get_message(groups: &[&str]) -> String {
    let names: String = groups
        .iter()
        .map(|g| format!("<wec:Name>ijcp:{g}</wec:Name>"))
        .collect();
    envelope(&format!(
        "<wec:GetDataRequest><wec:RequestedDataSet>{names}</wec:RequestedDataSet></wec:GetDataRequest>"
    ))
}

fn set_message(groups: &str) -> String {
    envelope(&format!(
        "<wec:SetDataRequest><Data xmlns=\"{NS_CONFIG}-data\" xmlns:wec=\"{NS_CONFIG}\" \
         xmlns:ijcp=\"{NS_CONFIG}-data/ijcp\">{groups}</Data></wec:SetDataRequest>"
    ))
}

fn group(name: &str, items: &[(&str, &str)]) -> String {
    let items: String = items
        .iter()
        .map(|(id, v)| format!("<d id=\"ijcp:{id}\">{}</d>", escape(v)))
        .collect();
    format!("<Group id=\"ijcp:{name}\">{items}</Group>")
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// Hide the Wi-Fi password in log output.
fn redact(xml: &str) -> String {
    const KEY: &str = ":SecurityKey\">";
    match xml.split_once(KEY) {
        Some((head, tail)) => {
            let rest = tail.find('<').map_or("", |i| &tail[i..]);
            format!("{head}{KEY}***{rest}")
        }
        None => xml.to_string(),
    }
}

struct Reply {
    /// The status line reported a problem; the XML then holds a SOAP fault.
    failed: bool,
    xml: String,
}

impl Reply {
    /// `WSDRes:000` ESC CR LF, then XML.
    fn parse(data: &[u8]) -> Result<Self> {
        let end = data
            .windows(3)
            .position(|w| w == b"\x1b\r\n")
            .ok_or_else(|| anyhow!("unexpected reply from the scanner"))?;
        let code = data[..end]
            .strip_prefix(b"WSDRes:")
            .ok_or_else(|| anyhow!("unexpected reply from the scanner"))?;
        Ok(Reply {
            failed: code != b"000",
            xml: String::from_utf8_lossy(&data[end + 3..])
                .trim_matches(['\0', ' ', '\r', '\n', '\u{feff}'])
                .to_string(),
        })
    }

    fn document(&self) -> Result<Document<'_>> {
        Document::parse(&self.xml).context("the scanner's reply is not valid XML")
    }

    fn value(&self, group: &str, item: &str) -> Result<Option<String>> {
        Ok(value(self.document()?.root(), group, item))
    }

    fn check(&self) -> Result<()> {
        let doc = self.document()?;
        let fault = doc.descendants().find(|n| n.tag_name().name() == "Fault");
        if self.failed || fault.is_some() {
            let text: Vec<&str> = fault
                .iter()
                .flat_map(|f| f.descendants())
                .filter(|n| n.is_text())
                .filter_map(|n| n.text())
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .collect();
            bail!("the scanner reported an error: {}", text.join(", "));
        }
        let refused = doc
            .descendants()
            .filter(|n| matches!(n.tag_name().name(), "Group" | "List"))
            .find(|n| matches!(n.attribute("return"), Some("false" | "0")));
        if let Some(n) = refused {
            bail!(
                "the scanner refused {}",
                n.attribute("id").unwrap_or("a setting")
            );
        }
        Ok(())
    }
}

/// Compare an `id` attribute without its namespace prefix.
fn has_id(n: &Node, id: &str) -> bool {
    n.attribute("id")
        .is_some_and(|v| v.rsplit(':').next() == Some(id))
}

fn item(group: Node, id: &str) -> Option<String> {
    group
        .children()
        .find(|n| n.tag_name().name() == "d" && has_id(n, id))
        .map(|n| n.text().unwrap_or_default().to_string())
}

fn value(root: Node, group: &str, id: &str) -> Option<String> {
    root.descendants()
        .find(|n| n.tag_name().name() == "Group" && has_id(n, group))
        .and_then(|g| item(g, id))
}

fn parse_networks(doc: &Document) -> Vec<Network> {
    let mut found: Vec<Network> = Vec::new();
    for n in doc.descendants().filter(|n| has_id(n, "SSIDInfo")) {
        let number = |id| item(n, id).and_then(|v| v.trim().parse::<u32>().ok());
        let ssid = item(n, "SSID").unwrap_or_default();
        // Type 1 is a computer-to-computer network. Hidden networks have no name.
        if ssid.is_empty() || number("WlanType") == Some(1) {
            continue;
        }
        let network = Network {
            ssid,
            channel: number("Channel").unwrap_or(0),
            security: Security::from_code(number("SecurityType").unwrap_or(9)),
            signal: number("SignalLevel").filter(|s| *s <= 3).map(|s| s as u8),
        };
        // Several access points of one network: keep the strongest.
        match found.iter_mut().find(|f| f.ssid == network.ssid) {
            Some(f) if f.signal < network.signal => *f = network,
            Some(_) => {}
            None => found.push(network),
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;
    use std::rc::Rc;

    const SOCKET: u8 = 0x40;
    /// Small, so that messages span many packets.
    const MAX_PACKET: u16 = 64;

    /// The scanner's side of the channel. Panics on anything the protocol does not allow.
    #[derive(Default)]
    struct FakeScanner {
        out: VecDeque<u8>,
        packet_mode: bool,
        open: bool,
        /// Packets the host may send / we may send.
        host_credit: u16,
        my_credit: u16,
        request: Vec<u8>,
        reply: VecDeque<Vec<u8>>,
        scan_polls: u32,
        requests: Vec<String>,
        locked: bool,
        fault: bool,
        refuse: bool,
    }

    impl FakeScanner {
        fn packet(&mut self, socket: u8, credit: u8, control: u8, payload: &[u8]) {
            let len = (payload.len() as u16 + 6).to_be_bytes();
            self.out
                .extend([socket, socket, len[0], len[1], credit, control]);
            self.out.extend(payload);
        }

        fn command(&mut self, p: &[u8]) {
            assert!(self.packet_mode);
            match *p {
                [0x00, 0x10] => self.packet(0, 1, 0, &[0x80, 0, 0x10]),
                [0x09, ref name @ ..] => {
                    assert_eq!(name, b"EPSON-XCTRL");
                    let mut r = vec![0x89, 0, SOCKET];
                    r.extend(name);
                    self.packet(0, 1, 0, &r);
                }
                [0x01, SOCKET, SOCKET, 0xff, 0xff, 0x40, 0, 0, 0, 0, 0] => {
                    self.open = true;
                    let m = MAX_PACKET.to_be_bytes();
                    let r = [0x81, 0, SOCKET, SOCKET, m[0], m[1], 0x40, 0, 0, 0];
                    self.packet(0, 1, 0, &r);
                }
                [0x04, SOCKET, SOCKET, 0xff, 0xff, 0xff, 0xff] => {
                    self.host_credit += 2;
                    self.packet(0, 1, 0, &[0x84, 0, SOCKET, SOCKET, 0, 2]);
                }
                [0x03, SOCKET, SOCKET, hi, lo] => {
                    self.my_credit += u16::from_be_bytes([hi, lo]);
                    // The data overtakes the reply to the command.
                    self.pump();
                    self.packet(0, 1, 0, &[0x83, 0, SOCKET, SOCKET]);
                }
                [0x02, SOCKET, SOCKET, 0] => {
                    self.open = false;
                    self.packet(0, 1, 0, &[0x82, 0, SOCKET, SOCKET]);
                }
                [0x08] => {
                    self.packet_mode = false;
                    self.packet(0, 1, 0, &[0x88, 0]);
                }
                [0x83, 0, SOCKET, SOCKET] => {} // the reply to our Credit
                _ => panic!("bad D4 command {p:02x?}"),
            }
        }

        fn pump(&mut self) {
            while self.my_credit > 0
                && let Some(chunk) = self.reply.pop_front()
            {
                self.my_credit -= 1;
                let last = self.reply.is_empty();
                self.packet(SOCKET, 0, last.into(), &chunk);
            }
        }

        fn respond(&mut self) {
            let request = std::mem::take(&mut self.request);
            let xml = request
                .strip_prefix(b"WSDConfigReq:Operation\x1b\r\n")
                .expect("request line");
            let xml = String::from_utf8(xml.to_vec()).unwrap();
            let (code, body) = self.answer(&xml);
            self.requests.push(xml);
            let mut r = format!("WSDRes:{code}\x1b\r\n").into_bytes();
            r.extend(envelope(&body).into_bytes());
            self.reply = r
                .chunks(usize::from(MAX_PACKET) - 6)
                .map(<[u8]>::to_vec)
                .collect();
            self.pump();
        }

        fn answer(&mut self, xml: &str) -> (&'static str, String) {
            let doc = Document::parse(xml).expect("well-formed request");
            if self.fault {
                return (
                    "500",
                    "<soap:Fault><soap:Code><soap:Value>soap:Receiver</soap:Value></soap:Code>\
                     <soap:Reason><soap:Text>busy</soap:Text></soap:Reason></soap:Fault>"
                        .into(),
                );
            }
            let data = |groups: String| format!("<Data xmlns=\"{NS_CONFIG}-data\">{groups}</Data>");
            let names: Vec<&str> = doc
                .descendants()
                .filter(|n| n.tag_name().name() == "Name")
                .filter_map(|n| n.text())
                .collect();
            let groups = match names[..] {
                ["ijcp:SSIDScan"] => {
                    self.scan_polls += 1;
                    let state = if self.scan_polls < 3 { "1" } else { "2" };
                    group("SSIDScan", &[("SSIDScan", state)])
                }
                ["ijcp:SSIDList"] => {
                    let info = |i, items: &[(&str, &str)]| {
                        group("SSIDInfo", items).replacen('>', &format!(" index=\"{i}\">"), 1)
                    };
                    let net = |i, t, ssid, ch, sec, sig| {
                        info(
                            i,
                            &[
                                ("WlanType", t),
                                ("SSID", ssid),
                                ("Channel", ch),
                                ("SecurityType", sec),
                                ("SignalLevel", sig),
                            ],
                        )
                    };
                    format!(
                        "<List id=\"ijcp:SSIDList\">{}{}{}{}{}</List>",
                        net(1, "0", "Weak & <far>", "1", "4", "1"),
                        net(2, "0", "Home", "6", "4", "2"),
                        net(3, "0", "Home", "11", "4", "3"),
                        net(4, "1", "adhoc", "6", "0", "3"),
                        net(5, "0", "Cafe", "11", "0", "9"),
                    )
                }
                ["ijcp:AUTHENTICATIONDataInfo"] => {
                    let l = if self.locked { "1" } else { "0" };
                    group("AUTHENTICATIONDataInfo", &[("AdminLock", l)])
                }
                ["ijcp:NWDataInfo", "ijcp:WLANDataInfo"] => {
                    group(
                        "NWDataInfo",
                        &[("IPAddressMode", "0"), ("IPAddress", "192.0.2.7")],
                    ) + &group("WLANDataInfo", &[("SSIDEdit", "Home"), ("SSIDCurrent", "")])
                }
                [] if xml.contains("ijcp:SSIDScan") => group("SSIDScan", &[("SSIDScan", "1")]),
                [] if self.refuse => {
                    group("WLANDataInfo", &[]).replace("<Group ", "<Group return=\"false\" ")
                }
                [] => group("NWDataInfo", &[]) + &group("WLANDataInfo", &[]),
                _ => panic!("unexpected request {xml}"),
            };
            ("000", data(groups))
        }
    }

    struct FakePipe(Rc<RefCell<FakeScanner>>);

    impl Pipe for FakePipe {
        fn write(&mut self, data: &[u8]) -> Result<()> {
            let mut s = self.0.borrow_mut();
            if data == b"\x00\x00\x00\x1b\x01@EJL 1284.4\n@EJL\n@EJL\n" {
                s.packet_mode = true;
                s.packet(0, 1, 0, &[0xc5, 0]);
                return Ok(());
            }
            assert!(data.len() >= 6 && data[0] == data[1]);
            assert_eq!(
                usize::from(u16::from_be_bytes([data[2], data[3]])),
                data.len()
            );
            if data[0] == 0 {
                s.command(&data[6..]);
            } else {
                assert!(s.open && data[0] == SOCKET);
                assert!(data.len() <= MAX_PACKET.into());
                assert!(s.host_credit > 0, "sent without credit");
                s.host_credit -= 1;
                s.request.extend(&data[6..]);
                if data[5] & 1 != 0 {
                    s.respond();
                } else if s.host_credit == 0 && s.requests.is_empty() {
                    // Grant credit unasked, as a scanner may.
                    s.host_credit = 1;
                    s.packet(0, 0, 0, &[0x03, SOCKET, SOCKET, 0, 1]);
                }
            }
            Ok(())
        }

        /// Hand out a few bytes at a time: packets do not align with USB transfers.
        fn read(&mut self, _timeout: Duration) -> Result<Vec<u8>> {
            let mut s = self.0.borrow_mut();
            let n = s.out.len().min(7);
            Ok(s.out.drain(..n).collect())
        }
    }

    fn setup(scanner: FakeScanner) -> (WifiSetup, Rc<RefCell<FakeScanner>>) {
        let s = Rc::new(RefCell::new(scanner));
        let mut w = WifiSetup::new(Box::new(FakePipe(s.clone())));
        w.poll_interval = Duration::ZERO;
        (w, s)
    }

    #[test]
    fn scans_for_networks() {
        let (mut w, s) = setup(FakeScanner::default());
        let found = w.scan().unwrap();
        let names: Vec<&str> = found.iter().map(|n| n.ssid.as_str()).collect();
        assert_eq!(names, ["Home", "Weak & <far>", "Cafe"]);
        assert_eq!((found[0].channel, found[0].signal), (11, Some(3)));
        assert_eq!(found[0].security, Security::Wpa);
        assert_eq!(found[2].security, Security::Open);
        assert_eq!(found[2].signal, None);
        assert!(!s.borrow().open && !s.borrow().packet_mode, "left open");
    }

    #[test]
    fn joins_a_network() {
        let (mut w, s) = setup(FakeScanner::default());
        w.join("Tom & Jerry's", Some("pass<word>\"1")).unwrap();
        let s = s.borrow();
        let doc = Document::parse(s.requests.last().unwrap()).unwrap();
        let sent = |g, i| value(doc.root(), g, i);
        assert_eq!(sent("NWDataInfo", "LanMode").as_deref(), Some("1"));
        let wlan = |i| sent("WLANDataInfo", i);
        assert_eq!(wlan("WlanType").as_deref(), Some("0"));
        assert_eq!(wlan("SSIDEdit").as_deref(), Some("Tom & Jerry's"));
        assert_eq!(wlan("SecurityType").as_deref(), Some("9"));
        assert_eq!(wlan("SecurityKey").as_deref(), Some("pass<word>\"1"));
    }

    #[test]
    fn joins_an_open_network() {
        let (mut w, s) = setup(FakeScanner::default());
        w.join("Cafe", None).unwrap();
        let s = s.borrow();
        let sent = s.requests.last().unwrap();
        assert!(sent.contains("<d id=\"ijcp:SecurityType\">0</d>"));
        assert!(!sent.contains("SecurityKey"));
    }

    #[test]
    fn reads_the_status() {
        let (mut w, _) = setup(FakeScanner::default());
        let s = w.status().unwrap();
        assert_eq!((s.ssid.as_str(), s.ip.as_str()), ("Home", "192.0.2.7"));
        assert_eq!((s.connected_ssid.as_str(), s.dhcp), ("", Some(true)));
    }

    #[test]
    fn reports_refusals() {
        let refuse = FakeScanner {
            refuse: true,
            ..Default::default()
        };
        let e = setup(refuse).0.join("Home", Some("12345678")).unwrap_err();
        assert!(
            format!("{e:#}").contains("refused ijcp:WLANDataInfo"),
            "{e:#}"
        );

        let fault = FakeScanner {
            fault: true,
            ..Default::default()
        };
        let e = setup(fault).0.status().unwrap_err();
        assert!(format!("{e:#}").contains("soap:Receiver, busy"), "{e:#}");
    }

    #[test]
    fn does_not_write_to_a_locked_scanner() {
        let (mut w, s) = setup(FakeScanner {
            locked: true,
            ..Default::default()
        });
        assert!(w.join("Home", Some("12345678")).is_err());
        assert!(!s.borrow().requests.iter().any(|r| r.contains("SetData")));
    }

    #[test]
    fn checks_input_before_talking_to_the_scanner() {
        let (mut w, s) = setup(FakeScanner::default());
        assert!(w.join("", None).is_err());
        assert!(w.join(&"x".repeat(33), None).is_err());
        assert!(w.join("Home", Some("short")).is_err());
        assert!(w.join("Home", Some(&"g".repeat(64))).is_err());
        assert!(s.borrow().requests.is_empty());
        assert!(check_password(&"a".repeat(64)).is_ok());
    }

    #[test]
    fn hides_the_password_in_logs() {
        let xml = group(
            "WLANDataInfo",
            &[("SecurityKey", "secret12"), ("Channel", "11")],
        );
        let r = redact(&xml);
        assert!(!r.contains("secret12") && r.contains("***</d>") && r.contains("Channel"));
    }
}
