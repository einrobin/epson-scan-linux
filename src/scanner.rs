//! High-level scanning on top of ESC/I-2: geometry, parameters, image transfer, page assembly.

use crate::esci2::{Dict, Esci2, Params, Token, describe_error};
use anyhow::{Context, Result, bail};
use image::{DynamicImage, GrayImage, RgbImage};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Progress notifications for front ends.
#[derive(Debug, Clone)]
pub enum Event {
    /// The feeder is empty; the user should insert a document.
    WaitingForPaper,
    /// A sheet is being fed and read.
    Scanning,
    /// Image bytes received so far for the current sheet.
    Receiving(usize),
    /// The scanner detected two sheets fed at once.
    DoubleFeed,
    /// A page was completed (width, height in pixels, dpi).
    PageDone(u32, u32, u32),
    /// The cleaning cycle is running (the cleaning sheet is being fed through).
    Cleaning,
    /// Waiting for the scanner's button to be pressed.
    WaitingForButton,
}

pub type EventSink = Box<dyn FnMut(Event) + Send>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ColorMode {
    Color,
    Gray,
    /// Black & white (scanned as gray, thresholded on the host).
    Bw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Transfer {
    /// Uncompressed lines (best quality, more data).
    Raw,
    /// JPEG compressed by the scanner (faster over Wi-Fi).
    Jpeg,
}

#[derive(Debug, Clone, Copy)]
pub enum PaperSize {
    /// Full width, scanner stops at the end of the paper; host crops to the content.
    Auto,
    /// Fixed size in inches (width, height).
    Fixed(f64, f64),
}

impl PaperSize {
    /// Names accepted by [`PaperSize::parse`] besides "WxH" in millimetres.
    pub const PRESETS: &'static [&'static str] =
        &["auto", "a4", "a5", "a6", "letter", "legal", "card"];

    pub fn parse(s: &str) -> Result<Self> {
        let mm = |w: f64, h: f64| PaperSize::Fixed(w / 25.4, h / 25.4);
        Ok(match s.trim().to_ascii_lowercase().as_str() {
            "auto" => PaperSize::Auto,
            "a4" => mm(210.0, 297.0),
            "a5" => mm(148.0, 210.0),
            "a6" => mm(105.0, 148.0),
            "letter" => PaperSize::Fixed(8.5, 11.0),
            "legal" => PaperSize::Fixed(8.5, 14.0),
            "card" => mm(85.6, 54.0),
            other => {
                let (w, h) = other.split_once('x').with_context(|| {
                    format!("unknown paper size '{other}' (use auto, a4, letter, ... or WxH in mm)")
                })?;
                mm(w.trim().parse()?, h.trim().parse()?)
            }
        })
    }
}

#[derive(Debug, Clone)]
pub struct ScanSettings {
    pub resolution: u32,
    pub color: ColorMode,
    pub transfer: Transfer,
    pub paper: PaperSize,
    pub jpeg_quality: u8,
    pub bw_threshold: u8,
    /// Crop to the document in auto paper mode (`None` keeps the full width).
    pub crop: Option<crate::crop::CropParams>,
    /// Debug: write each page's raw data stream here.
    pub dump_dir: Option<std::path::PathBuf>,
}

/// Geometry reported by INFO (#ADF AREA/AMIN/AMAX/RESO), in inches.
#[derive(Debug, Clone, Copy)]
pub struct Geometry {
    pub max_w: f64,
    pub max_h: f64,
    pub long_max_h: f64,
    pub min_w: f64,
    pub min_h: f64,
    pub optical: u32,
    pub centered: bool,
}

impl Default for Geometry {
    /// ES-60W values, used if INFO does not report them.
    fn default() -> Self {
        Geometry {
            max_w: 8.5,
            max_h: 14.0,
            long_max_h: 72.0,
            min_w: 2.0,
            min_h: 2.0,
            optical: 600,
            centered: true,
        }
    }
}

impl Geometry {
    pub fn from_info(info: &Dict) -> Self {
        let mut g = Geometry::default();
        let pair = |sub: &str| -> Option<(f64, f64)> {
            let v = info.sub("#ADF", sub)?;
            Some((
                v.first()?.int()? as f64 / 100.0,
                v.get(1)?.int()? as f64 / 100.0,
            ))
        };
        if let Some((w, h)) = pair("AREA") {
            g.max_w = w;
            g.max_h = h;
            g.long_max_h = g.long_max_h.max(h);
        }
        if let Some((_, h)) = pair("AMAX") {
            g.long_max_h = h;
        }
        if let Some((w, h)) = pair("AMIN") {
            g.min_w = w;
            g.min_h = h;
        }
        if let Some(r) = info
            .sub("#ADF", "RESO")
            .and_then(|v| v.first().and_then(Token::int))
        {
            g.optical = r as u32;
        }
        if let Some(v) = info.get("#ADF")
            && let Some(i) = v.iter().position(|t| t.code() == Some("ALGN"))
        {
            g.centered = v.get(i + 1).and_then(Token::code).map(str::trim) != Some("LEFT");
        }
        g
    }
}

pub struct Page {
    pub image: DynamicImage,
    pub dpi: u32,
    pub side: String,
}

struct PageBuf {
    width: usize,
    height: usize,
    dummy: usize,
    side: String,
    data: Vec<u8>,
}

pub struct Session {
    pub cmd: Esci2,
    pub info: Dict,
    pub caps: Dict,
    pub geometry: Geometry,
    events: Option<EventSink>,
    cancel: Arc<AtomicBool>,
}

impl Session {
    pub fn open(mut cmd: Esci2) -> Result<Self> {
        cmd.enter_control()?;
        let info = cmd.info().context("INFO failed")?;
        let caps = cmd.capabilities().context("CAPA failed")?;
        let geometry = Geometry::from_info(&info);
        log::debug!("INFO:\n{info}CAPA:\n{caps}geometry: {geometry:?}");
        Ok(Session {
            cmd,
            info,
            caps,
            geometry,
            events: None,
            cancel: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Receive progress events.
    pub fn set_events(&mut self, sink: EventSink) {
        self.events = Some(sink);
    }

    /// A flag that, when set, aborts waiting for paper.
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }

    pub fn set_cancel_flag(&mut self, flag: Arc<AtomicBool>) {
        self.cancel = flag;
    }

    fn emit(&mut self, e: Event) {
        if let Some(sink) = self.events.as_mut() {
            sink(e);
        }
    }

    pub fn status(&mut self) -> Result<Dict> {
        self.cmd.status()
    }

    /// Returns a human-readable error if the scanner reports one (e.g. no paper).
    pub fn status_error(&mut self) -> Result<Option<String>> {
        self.cmd.enter_control()?;
        let st = self.cmd.status()?;
        Ok(st.get("#ERR").map(|e| describe_error(&e)))
    }

    /// Whether the scanner's button can trigger scans (`#SRD` in INFO).
    pub fn supports_button(&self) -> bool {
        self.info.has("#SRD")
    }

    /// Arm the scanner's button and wait until it is pressed.
    ///
    /// Returns `Ok(true)` on a press, `Ok(false)` on timeout or when the cancel flag is set.
    /// The press arrives as an IS event packet (code 1 = start scan), so this needs a
    /// network connection: the ES-60W does not report its button over USB.
    pub fn wait_for_button(&mut self, timeout: Option<Duration>) -> Result<bool> {
        if !self.supports_button() {
            bail!("this scanner's button cannot start scans from a computer");
        }
        if !self.cmd.t.is_network() {
            bail!(
                "the ES-60W reports its button only over Wi-Fi: connect over the network \
                 (USB can stay plugged in for charging)"
            );
        }
        self.cmd.panel_ready(true)?;
        self.emit(Event::WaitingForButton);
        let start = Instant::now();
        loop {
            if self.cancel.load(Ordering::Relaxed) || timeout.is_some_and(|t| start.elapsed() > t) {
                let _ = self.cmd.panel_ready(false);
                return Ok(false);
            }
            let Some(ev) = self.cmd.t.poll_event(Duration::from_millis(300))? else {
                continue;
            };
            log::info!("scanner event {ev:02x?}");
            match ev.first().copied() {
                Some(1) => return Ok(true),
                Some(2) => bail!("the scanner closed the connection"),
                _ => {}
            }
        }
    }

    /// Whether the scanner offers a cleaning cycle (`#ADF CLEN` in CAPA).
    pub fn supports_cleaning(&self) -> bool {
        self.cap_has("#ADF", "CLEN")
    }

    /// Run the scanner's cleaning cycle: it feeds the inserted cleaning sheet through the
    /// paper path (about 30 seconds). Waits for the sheet unless `force` is set.
    pub fn clean(&mut self, wait: Duration, force: bool) -> Result<()> {
        if !self.supports_cleaning() {
            bail!("this scanner does not offer a cleaning cycle");
        }
        if !force {
            self.wait_for_paper(wait)?;
        }
        self.emit(Event::Cleaning);
        self.cmd.mechanical(b"#ADFCLEN")?;
        // The scanner is busy while the sheet runs through; wait until it answers STAT again.
        let start = Instant::now();
        let st = loop {
            match self.cmd.status() {
                Ok(st) => break st,
                Err(e) if start.elapsed() < Duration::from_secs(120) && is_busy(&e) => {
                    std::thread::sleep(Duration::from_millis(500));
                }
                Err(e) => return Err(e),
            }
        };
        self.cmd.finish()?;
        // The ejected sheet leaves the feeder empty ("PE"); anything else is a real problem.
        match st.get("#ERR").map(|e| describe_error(&e)) {
            Some(e) if !e.contains("PE") => bail!("scanner reports after cleaning: {e}"),
            _ => Ok(()),
        }
    }

    /// Wait until a document is inserted (no "#ERR ... PE" in STAT).
    pub fn wait_for_paper(&mut self, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        let mut told = false;
        loop {
            match self.status_error()? {
                None => return Ok(()),
                Some(e) if e.contains("PE") => {
                    if !told {
                        self.emit(Event::WaitingForPaper);
                        told = true;
                    }
                }
                Some(e) => bail!("scanner reports: {e}"),
            }
            if self.cancel.load(Ordering::Relaxed) {
                bail!("cancelled");
            }
            if start.elapsed() > timeout {
                bail!("no document inserted within {}s", timeout.as_secs());
            }
            std::thread::sleep(Duration::from_millis(400));
        }
    }

    fn cap_has(&self, key: &str, code: &str) -> bool {
        self.caps.has_code(key, code)
    }

    pub fn build_params(&self, s: &ScanSettings) -> Params {
        let g = self.geometry;
        let res = s.resolution as f64;
        let (w_in, h_in, x_in) = match s.paper {
            PaperSize::Auto => {
                // Long paper (> 14") is only possible up to 300 dpi on the ES-60W.
                let h = if s.resolution <= 300 {
                    g.long_max_h
                } else {
                    g.max_h
                };
                (g.max_w, h, 0.0)
            }
            PaperSize::Fixed(w, h) => {
                let w = w.clamp(g.min_w, g.max_w);
                let x = if g.centered { (g.max_w - w) / 2.0 } else { 0.0 };
                (w, h.clamp(g.min_h, g.long_max_h), x)
            }
        };
        let px = |v: f64| (v * res).round() as i64;

        let mut p = Params::default();
        p.key("#ADF");
        if matches!(s.paper, PaperSize::Auto) && self.cap_has("#ADF", "PEDT") {
            // Paper end detection: stop at the trailing edge (receipts, long paper).
            p.code("PEDT");
        }
        p.key("#RSM").int(s.resolution as i64);
        p.key("#RSS").int(s.resolution as i64);
        p.key("#COL").code(match s.color {
            ColorMode::Color => "C024",
            ColorMode::Gray | ColorMode::Bw => "M008",
        });
        let raw_ok = self.cap_has("#FMT", "RAW ");
        match if raw_ok { s.transfer } else { Transfer::Jpeg } {
            Transfer::Raw => {
                p.key("#FMT").code("RAW");
            }
            Transfer::Jpeg => {
                p.key("#FMT").code("JPG");
                if self.caps.has("#JPG") {
                    p.key("#JPG").int(s.jpeg_quality as i64);
                }
            }
        }
        if self.cap_has("#GMM", "UG22") {
            p.key("#GMM").code("UG22");
        } else if self.cap_has("#GMM", "UG18") {
            p.key("#GMM").code("UG18");
        }
        p.key("#ACQ")
            .int(px(x_in))
            .int(0)
            .int(px(w_in))
            .int(px(h_in));
        if self.caps.has("#BSZ") {
            p.key("#BSZ").int(262_144); // transfer block size
        }
        p
    }

    /// Scan one sheet. Returns the pages (front, and back if the device sends one).
    pub fn scan_sheet(&mut self, s: &ScanSettings) -> Result<Vec<Page>> {
        let params = self.build_params(s);
        self.cmd.enter_control()?;
        log::info!("PARA {}", String::from_utf8_lossy(params.bytes()));
        self.cmd.set_parameters(&params)?;
        self.cmd.start()?;
        self.emit(Event::Scanning);

        let mut pages = Vec::new();
        let mut cur: Option<PageBuf> = None;
        let mut total = 0usize;
        loop {
            let r = match self.cmd.image() {
                Ok(r) => r,
                Err(e) => {
                    let _ = self.cmd.cancel();
                    return Err(e);
                }
            };
            let h = &r.header;
            if h.first_code("#atn").as_deref().map(str::trim) == Some("CAN") {
                let _ = self.cmd.cancel();
                bail!("scan cancelled on the scanner");
            }
            if h.first_code("#dfi").as_deref().map(str::trim) == Some("DFED") {
                self.emit(Event::DoubleFeed);
            }
            let side = h
                .first_code("#typ")
                .unwrap_or_else(|| "IMGA".into())
                .trim()
                .to_string();
            if let Some(v) = h.get("#pst") {
                let ints: Vec<i64> = v.iter().filter_map(Token::int).collect();
                let (width, dummy, height) = (
                    *ints.first().unwrap_or(&0),
                    *ints.get(1).unwrap_or(&0),
                    *ints.get(2).unwrap_or(&0),
                );
                log::info!("page start {side}: width={width} height={height} dummy/line={dummy}");
                cur = Some(PageBuf {
                    width: width as usize,
                    height: height as usize,
                    dummy: dummy as usize,
                    side: side.clone(),
                    data: Vec::new(),
                });
            }
            if !r.data.is_empty() {
                total += r.data.len();
                self.emit(Event::Receiving(total));
                match cur.as_mut() {
                    Some(pb) => pb.data.extend_from_slice(&r.data),
                    None => log::warn!(
                        "image data without page start, dropped {} bytes",
                        r.data.len()
                    ),
                }
            }
            if let Some(v) = h.get("#pen") {
                let ints: Vec<i64> = v.iter().filter_map(Token::int).collect();
                if let Some(mut pb) = cur.take() {
                    if let Some(&w) = ints.first()
                        && w > 0
                    {
                        pb.width = w as usize;
                    }
                    if let Some(&hh) = ints.get(1)
                        && hh > 0
                    {
                        pb.height = hh as usize;
                    }
                    log::info!(
                        "page end {}: {}x{} ({} bytes)",
                        pb.side,
                        pb.width,
                        pb.height,
                        pb.data.len()
                    );
                    if let Some(dir) = &s.dump_dir {
                        let f = dir.join(format!("page-{}-{}.raw", pages.len() + 1, pb.side));
                        std::fs::write(&f, &pb.data)?;
                        log::info!("dumped {} bytes to {}", pb.data.len(), f.display());
                    }
                    let mut image = decode_page(&pb, s)?;
                    if let (PaperSize::Auto, Some(c)) = (s.paper, s.crop) {
                        image = crate::crop::auto_crop(image, c);
                    }
                    self.emit(Event::PageDone(image.width(), image.height(), s.resolution));
                    pages.push(Page {
                        image,
                        dpi: s.resolution,
                        side: pb.side,
                    });
                }
                // Simplex sheet-feeder: one page per transfer unless more images are announced.
                if h.first_int("#lft").unwrap_or(0) == 0 {
                    break;
                }
            }
            if h.get("#lft").is_some() && h.first_int("#lft") == Some(0) && cur.is_none() {
                break;
            }
            if h.first_code("#sus").is_some() {
                break;
            }
            if r.data.is_empty() && h.get("#pst").is_none() {
                // Scanner is still feeding/reading; don't hammer it.
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        // The scanner keeps the job open after the page end and rejects other commands
        // ("INVD") until the session is finished with "FIN ".
        self.cmd.finish()?;
        if s.color == ColorMode::Bw {
            for p in &mut pages {
                let t = s.bw_threshold;
                let mut g = p.image.to_luma8();
                g.pixels_mut()
                    .for_each(|px| px[0] = if px[0] >= t { 255 } else { 0 });
                p.image = DynamicImage::ImageLuma8(g);
            }
        }
        Ok(pages)
    }
}

fn decode_page(pb: &PageBuf, s: &ScanSettings) -> Result<DynamicImage> {
    if s.transfer == Transfer::Jpeg || pb.data.starts_with(&[0xFF, 0xD8]) {
        let mut data = pb.data.clone();
        if pb.height > 0 {
            patch_jpeg_height(&mut data, pb.height as u16);
        }
        let img = image::load_from_memory_with_format(&data, image::ImageFormat::Jpeg)
            .context("decoding JPEG page from scanner")?;
        // The JPEG header announces the requested height; the scanner stops at the
        // paper end and reports the real size in "#pen".
        let (w, h) = (img.width(), img.height());
        let (pw, ph) = (pb.width as u32, pb.height as u32);
        if (ph > 0 && ph < h) || (pw > 0 && pw < w) {
            let (nw, nh) = (
                if pw > 0 { pw.min(w) } else { w },
                if ph > 0 { ph.min(h) } else { h },
            );
            log::info!("trimming JPEG {w}x{h} to reported page size {nw}x{nh}");
            return Ok(img.crop_imm(0, 0, nw, nh));
        }
        return Ok(img);
    }
    let ch = if s.color == ColorMode::Color { 3 } else { 1 };
    let line = pb.width * ch;
    let stride = line + pb.dummy;
    if stride == 0 {
        bail!("page has zero width");
    }
    let rows = pb.data.len() / stride;
    if pb.height != 0 && rows != pb.height {
        log::warn!(
            "expected {} rows, got {} (using what was received)",
            pb.height,
            rows
        );
    }
    let mut buf = Vec::with_capacity(rows * line);
    for r in 0..rows {
        buf.extend_from_slice(&pb.data[r * stride..r * stride + line]);
    }
    let (w, h) = (pb.width as u32, rows as u32);
    Ok(if ch == 3 {
        DynamicImage::ImageRgb8(RgbImage::from_raw(w, h, buf).context("raw RGB size mismatch")?)
    } else {
        DynamicImage::ImageLuma8(GrayImage::from_raw(w, h, buf).context("raw gray size mismatch")?)
    })
}

/// The scanner writes the JPEG frame header (SOF) with the *requested* height before it
/// knows where the paper ends. Rewrite it to the real height so the stream is well-formed.
pub fn patch_jpeg_height(data: &mut [u8], height: u16) {
    let mut i = 2;
    while i + 9 < data.len() {
        if data[i] != 0xFF {
            return;
        }
        let marker = data[i + 1];
        let len = u16::from_be_bytes([data[i + 2], data[i + 3]]) as usize;
        if matches!(marker, 0xC0..=0xC3 | 0xC5..=0xC7 | 0xC9..=0xCB | 0xCD..=0xCF) {
            let old = u16::from_be_bytes([data[i + 5], data[i + 6]]);
            if height < old {
                data[i + 5..i + 7].copy_from_slice(&height.to_be_bytes());
                log::debug!("patched JPEG height {old} -> {height}");
            }
            return;
        }
        if marker == 0xDA {
            return;
        }
        i += 2 + len;
    }
}

fn is_busy(e: &anyhow::Error) -> bool {
    let m = e.to_string();
    m.contains("current state") || m.contains("busy")
}
