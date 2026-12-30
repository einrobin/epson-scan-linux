//! Keeps looking for the scanner, holds the connection while it is on, and scans.

use crate::store::{ScannerStatus, Settings, Store, Trigger};
use anyhow::{Result, bail};
use es60w::crop::CropParams;
use es60w::output::Page;
use es60w::scanner::{Event, PaperSize, ScanSettings, Session, Transfer};
use es60w::{Connection, transport};
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::{Duration, Instant};

/// How long "scan now" and the scanner's button wait for a sheet.
const INSERT_WAIT: Duration = Duration::from_secs(60);

/// Requests from the web page to the scanner thread.
#[derive(Default)]
pub struct Control {
    scan_now: AtomicBool,
    stop: AtomicBool,
    /// Ends waiting for the button or for paper; a running scan is always finished.
    wake: Arc<AtomicBool>,
}

impl Control {
    pub fn wake(&self) {
        self.wake.store(true, SeqCst);
    }
    pub fn scan_now(&self) {
        self.scan_now.store(true, SeqCst);
        self.wake();
    }
    pub fn stop(&self) {
        self.stop.store(true, SeqCst);
        self.wake();
    }
    fn stopped(&self) -> bool {
        self.stop.load(SeqCst)
    }
    /// Sleep that ends early on `stop`.
    fn sleep(&self, d: Duration) {
        let start = Instant::now();
        while start.elapsed() < d && !self.stopped() {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

pub struct Finder {
    /// Plugged in instead of on the network.
    pub usb: bool,
    /// Fixed address; otherwise the subnets are searched.
    pub host: Option<String>,
    /// /24 prefixes like "192.168.1".
    pub subnets: Vec<String>,
    last_search: Option<Instant>,
    /// Other devices with an open scanner port (Epson printers), left alone for a while.
    ignored: HashMap<String, Instant>,
}

impl Finder {
    pub fn usb() -> Self {
        Finder {
            usb: true,
            host: None,
            subnets: Vec::new(),
            last_search: None,
            ignored: HashMap::new(),
        }
    }

    pub fn network(host: Option<String>, subnets: &str) -> Result<Self> {
        let subnets: Vec<String> = subnets
            .split([',', ' '])
            .filter(|s| !s.is_empty())
            .map(|s| s.trim_end_matches('.').to_string())
            .collect();
        for s in &subnets {
            if format!("{s}.1").parse::<Ipv4Addr>().is_err() {
                bail!("SCANNER_SUBNETS: {s:?} must look like 192.168.1");
            }
        }
        if host.is_none() && subnets.is_empty() {
            bail!("set SCANNER_HOST or SCANNER_SUBNETS");
        }
        Ok(Finder {
            usb: false,
            host,
            subnets,
            last_search: None,
            ignored: HashMap::new(),
        })
    }

    /// Try the known address every time and the whole subnet now and then.
    fn connect(&mut self, last: Option<String>) -> Result<Option<(String, Session)>> {
        if self.usb {
            if !usb_present() {
                return Ok(None);
            }
            return Ok(Some(("USB".into(), es60w::open_session(&Connection::Usb)?)));
        }
        if let Some(h) = self.host.clone() {
            return self.open(&h);
        }
        if let Some(h) = &last
            && let Some(found) = self.open(h)?
        {
            return Ok(Some(found));
        }
        let every = Duration::from_secs(if last.is_some() { 180 } else { 20 });
        if self.last_search.is_some_and(|t| t.elapsed() < every) {
            return Ok(None);
        }
        self.ignored
            .retain(|_, t| t.elapsed() < Duration::from_secs(1800));
        let hits: Vec<String> = self
            .subnets
            .iter()
            .flat_map(|n| transport::discover_subnet(n))
            .collect();
        self.last_search = Some(Instant::now());
        for h in hits {
            if self.ignored.contains_key(&h) {
                continue;
            }
            log::info!("scanner port open on {h}");
            if let Some(found) = self.open(&h)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    /// `None`: nothing there, or not an ES-60W.
    fn open(&mut self, host: &str) -> Result<Option<(String, Session)>> {
        let session = match es60w::open_session(&Connection::Network(host.into())) {
            Ok(s) => s,
            Err(e) if is_offline(&e) => {
                log::debug!("{host}: {e:#}");
                return Ok(None);
            }
            Err(e) => return Err(e),
        };
        let info = session.info.to_string();
        if self.host.is_none() && !info.contains("ES-60W") {
            log::info!("{host} is another Epson device, ignoring it");
            self.ignored.insert(host.into(), Instant::now());
            return Ok(None);
        }
        Ok(Some((host.into(), session)))
    }
}

fn usb_present() -> bool {
    transport::list_usb().is_ok_and(|l| l.iter().any(|d| d.product_id == transport::ES60W_PID))
}

/// Switched off, asleep or out of reach, as opposed to a problem worth showing.
fn is_offline(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.is::<std::io::Error>())
        || e.to_string().contains("closed the network connection")
        || (e.to_string().starts_with("USB") && !usb_present())
}

pub fn run(store: Arc<Store>, ctl: Arc<Control>, mut finder: Finder) {
    let set = |state: &'static str, host: Option<String>| {
        store.scanner(|s| {
            s.state = state;
            s.host = host;
        })
    };
    let mut shown = "";
    while !ctl.stopped() {
        ctl.wake.store(false, SeqCst);
        if store.read(|d, _| d.paused) {
            if shown != "paused" {
                shown = "paused";
                set(shown, None);
            }
            ctl.sleep(Duration::from_millis(300));
            continue;
        }
        let last = store.read(|d, _| d.last_host.clone());
        let mut fresh = |state: &'static str| {
            if shown != state {
                shown = state;
                set(state, None);
            }
        };
        match finder.connect(last.clone()) {
            Ok(None) => {
                fresh("searching");
                ctl.scan_now.store(false, SeqCst);
                ctl.sleep(Duration::from_secs(3));
            }
            Err(e) => {
                log::warn!("connecting: {e:#}");
                if format!("{e:#}").contains("in use by another") {
                    fresh("busy");
                } else {
                    fresh("searching");
                    store.scanner(|s| s.error = Some(format!("{e:#}")));
                }
                ctl.sleep(Duration::from_secs(8));
            }
            Ok(Some((host, session))) => {
                log::info!("connected to the scanner at {host}");
                if !finder.usb && last.as_ref() != Some(&host) {
                    let h = host.clone();
                    if let Err(e) = store.edit(|d| {
                        d.last_host = Some(h);
                        Ok(())
                    }) {
                        log::error!("{e:#}");
                    }
                }
                shown = "";
                if let Err(e) = serve(&store, &ctl, &host, finder.usb, session) {
                    if is_offline(&e) {
                        log::info!("scanner is gone: {e:#}");
                    } else {
                        log::warn!("{e:#}");
                        store.scanner(|s| s.error = Some(format!("{e:#}")));
                    }
                    ctl.sleep(Duration::from_secs(2));
                }
            }
        }
    }
}

/// Scan sheets until the scanner disappears or the user pauses.
fn serve(
    store: &Arc<Store>,
    ctl: &Control,
    host: &str,
    usb: bool,
    mut session: Session,
) -> Result<()> {
    session.set_cancel_flag(ctl.wake.clone());
    let sink = store.clone();
    session.set_events(Box::new(move |e| match e {
        Event::Scanning => sink.scanner(|s| {
            s.state = "scanning";
            s.received = 0;
        }),
        Event::Receiving(n) => sink.scanner(|s| s.received = n / 1024),
        Event::DoubleFeed => log::warn!("double feed detected"),
        _ => {}
    }));
    let set = |f: &dyn Fn(&mut ScannerStatus)| {
        store.scanner(|s| {
            s.host = Some(host.to_string());
            f(s)
        })
    };
    loop {
        ctl.wake.store(false, SeqCst);
        let (paused, settings) = store.read(|d, _| (d.paused, d.settings.clone()));
        if paused || ctl.stopped() {
            return Ok(());
        }
        let now = ctl.scan_now.swap(false, SeqCst);
        // Over USB the scanner does not report its button.
        if now || (settings.trigger == Trigger::Button && !usb) {
            if !now {
                set(&|s| s.state = "ready");
                if !session.wait_for_button(None)? {
                    continue;
                }
            }
            if !wait_for_paper(&mut session, ctl, Some(INSERT_WAIT), &|| {
                set(&|s| s.state = "insert")
            })? {
                continue;
            }
        } else {
            set(&|s| s.state = "ready");
            if !wait_for_paper(&mut session, ctl, None, &|| {})? {
                continue;
            }
        }
        let pages = session
            .scan_sheet(&scan_settings(&settings)?)
            .map_err(|e| {
                // Not an "offline" message: the user has to feed this sheet again.
                anyhow::anyhow!(
                    "The last sheet was not scanned completely, insert it again ({e:#})"
                )
            })?;
        for p in pages {
            store.add_page(Page {
                image: p.image,
                dpi: p.dpi,
            })?;
        }
        log::info!("sheet scanned");
        store.scanner(|s| s.error = None);
    }
}

/// `false`: timed out or interrupted. `waiting` is called once if there is no sheet yet.
fn wait_for_paper(
    session: &mut Session,
    ctl: &Control,
    timeout: Option<Duration>,
    waiting: &dyn Fn(),
) -> Result<bool> {
    let start = Instant::now();
    let mut told = false;
    loop {
        match session.status_error()? {
            None => return Ok(true),
            Some(e) if e.contains("PE") => {}
            Some(e) => bail!("The scanner reports: {e}"),
        }
        if !told {
            told = true;
            waiting();
        }
        if ctl.wake.load(SeqCst) || timeout.is_some_and(|t| start.elapsed() > t) {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

fn scan_settings(s: &Settings) -> Result<ScanSettings> {
    Ok(ScanSettings {
        resolution: s.resolution,
        color: s.color.into(),
        transfer: Transfer::Jpeg,
        paper: PaperSize::parse(&s.paper)?,
        jpeg_quality: 90,
        bw_threshold: 128,
        crop: Some(CropParams::default()),
        dump_dir: None,
    })
}
