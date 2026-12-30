//! es60w-gui — desktop application for the Epson ES-60W.

use eframe::egui;
use es60w::output::{self, OutFormat};
use es60w::scanner::{ColorMode, Event, PaperSize, ScanSettings, Transfer};
use es60w::wifi::{Network, Security, WifiSetup};
use es60w::{Connection, crop};
use image::DynamicImage;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

const APP_ID: &str = "es60w";
const ICON_PNG: &[u8] = include_bytes!("../../packaging/icons/es60w-256.png");

fn main() -> eframe::Result {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let icon = eframe::icon_data::from_png_bytes(ICON_PNG).unwrap_or_default();
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("ES-60W Scanner")
            .with_app_id(APP_ID)
            .with_icon(icon)
            .with_inner_size([1000.0, 720.0])
            .with_min_inner_size([640.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native(APP_ID, options, Box::new(|cc| Ok(Box::new(App::new(cc)))))
}

// ------------------------------------------------------------------ state --

#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Color,
    Gray,
    Bw,
}

#[derive(serde::Serialize, serde::Deserialize, Clone)]
#[serde(default)]
struct Settings {
    use_wifi: bool,
    host: String,
    resolution: u32,
    mode: Mode,
    paper: String,
    auto_crop: bool,
    continuous: bool,
    use_button: bool,
    wait_secs: u64,
    last_dir: Option<PathBuf>,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            use_wifi: false,
            host: String::new(),
            resolution: 300,
            mode: Mode::Color,
            paper: "auto".into(),
            auto_crop: true,
            continuous: false,
            use_button: false,
            wait_secs: 30,
            last_dir: None,
        }
    }
}

struct PageItem {
    image: DynamicImage,
    dpi: u32,
    texture: Option<egui::TextureHandle>,
}

enum Msg {
    Status(String),
    Progress(usize),
    Page(DynamicImage, u32),
    Done(Result<usize, String>),
    Found(Vec<String>),
    Saved(Result<Vec<PathBuf>, String>),
    CleanDone(Result<(), String>),
    Networks(Result<Vec<Network>, String>),
    Joined(Result<(), String>),
}

/// The Wi-Fi setup window. The password is never stored.
#[derive(Default)]
struct WifiWindow {
    open: bool,
    busy: bool,
    networks: Vec<Network>,
    ssid: String,
    password: String,
    show_password: bool,
    no_password: bool,
    status: String,
    error: Option<String>,
    joined: bool,
}

struct App {
    s: Settings,
    pages: Vec<PageItem>,
    selected: usize,
    fit_width: bool,
    status: String,
    error: Option<String>,
    busy: bool,
    discovering: bool,
    cancel: Arc<AtomicBool>,
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    found: Vec<String>,
    wifi: WifiWindow,
}

impl App {
    fn new(cc: &eframe::CreationContext<'_>) -> Self {
        cc.egui_ctx.set_fonts(fonts());
        let s = cc
            .storage
            .and_then(|st| eframe::get_value(st, eframe::APP_KEY))
            .unwrap_or_default();
        let (tx, rx) = channel();
        App {
            s,
            pages: Vec::new(),
            selected: 0,
            fit_width: true,
            status: "Ready. Press Scan, then insert a document.".into(),
            error: None,
            busy: false,
            discovering: false,
            cancel: Arc::new(AtomicBool::new(false)),
            tx,
            rx,
            found: Vec::new(),
            wifi: WifiWindow::default(),
        }
    }

    fn connection(&self) -> Connection {
        if self.s.use_wifi {
            Connection::Network(self.s.host.trim().to_string())
        } else {
            Connection::Usb
        }
    }

    fn scan_settings(&self) -> Result<ScanSettings, String> {
        let paper = PaperSize::parse(&self.s.paper).map_err(|e| e.to_string())?;
        Ok(ScanSettings {
            resolution: self.s.resolution,
            color: match self.s.mode {
                Mode::Color => ColorMode::Color,
                Mode::Gray => ColorMode::Gray,
                Mode::Bw => ColorMode::Bw,
            },
            transfer: Transfer::Jpeg,
            paper,
            jpeg_quality: 90,
            bw_threshold: 128,
            crop: self.s.auto_crop.then(crop::CropParams::default),
            dump_dir: None,
        })
    }

    fn start_scan(&mut self, ctx: &egui::Context) {
        if self.s.use_wifi && self.s.host.trim().is_empty() {
            self.error = Some("Enter the scanner's IP address or press Find.".into());
            return;
        }
        let settings = match self.scan_settings() {
            Ok(s) => s,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        self.error = None;
        self.busy = true;
        self.cancel = Arc::new(AtomicBool::new(false));
        let (conn, cancel, tx, ctx) = (
            self.connection(),
            self.cancel.clone(),
            self.tx.clone(),
            ctx.clone(),
        );
        let (continuous, button, wait) = (
            self.s.continuous,
            self.s.use_button,
            Duration::from_secs(self.s.wait_secs.max(5)),
        );
        std::thread::spawn(move || {
            let result = if button {
                button_worker(&conn, &settings, &cancel, &tx, &ctx)
            } else {
                scan_worker(&conn, &settings, continuous, wait, &cancel, &tx, &ctx)
            };
            let _ = tx.send(Msg::Done(result.map_err(|e| format!("{e:#}"))));
            ctx.request_repaint();
        });
    }

    fn start_clean(&mut self, ctx: &egui::Context) {
        if self.s.use_wifi && self.s.host.trim().is_empty() {
            self.error = Some("Enter the scanner's IP address or press Find.".into());
            return;
        }
        self.error = None;
        self.busy = true;
        self.cancel = Arc::new(AtomicBool::new(false));
        let (conn, cancel, tx, ctx) = (
            self.connection(),
            self.cancel.clone(),
            self.tx.clone(),
            ctx.clone(),
        );
        std::thread::spawn(move || {
            let result = (|| -> anyhow::Result<()> {
                let send = |m: Msg| {
                    let _ = tx.send(m);
                    ctx.request_repaint();
                };
                send(Msg::Status("Connecting to the scanner…".into()));
                let mut session = es60w::open_session(&conn)?;
                session.set_cancel_flag(cancel.clone());
                let (tx2, ctx2) = (tx.clone(), ctx.clone());
                session.set_events(Box::new(move |e| {
                    let text = match e {
                        Event::WaitingForPaper => "Insert the cleaning sheet into the scanner…",
                        Event::Cleaning => "Cleaning… (about 30 seconds)",
                        Event::WaitingForButton => return,
                        _ => return,
                    };
                    let _ = tx2.send(Msg::Status(text.into()));
                    ctx2.request_repaint();
                }));
                session.clean(Duration::from_secs(120), false)
            })();
            let _ = tx.send(Msg::CleanDone(result.map_err(|e| format!("{e:#}"))));
            ctx.request_repaint();
        });
    }

    fn start_discover(&mut self, ctx: &egui::Context) {
        self.discovering = true;
        self.status = "Searching the network for scanners…".into();
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let mut found = Vec::new();
            for net in es60w::local_subnets() {
                found.extend(es60w::transport::discover_subnet(&net));
            }
            let _ = tx.send(Msg::Found(found));
            ctx.request_repaint();
        });
    }

    /// Run one Wi-Fi setup step over USB in the background.
    fn start_wifi<T: 'static>(
        &mut self,
        ctx: &egui::Context,
        status: &str,
        step: impl FnOnce(&mut WifiSetup) -> anyhow::Result<T> + Send + 'static,
        done: fn(Result<T, String>) -> Msg,
    ) {
        self.wifi.busy = true;
        self.wifi.joined = false;
        self.wifi.error = None;
        self.wifi.status = status.into();
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        std::thread::spawn(move || {
            let result = es60w::transport::UsbSetupPipe::open()
                .and_then(|p| step(&mut WifiSetup::new(Box::new(p))));
            let _ = tx.send(done(result.map_err(|e| format!("{e:#}"))));
            ctx.request_repaint();
        });
    }

    fn start_network_search(&mut self, ctx: &egui::Context) {
        self.start_wifi(
            ctx,
            "The scanner is searching (up to a minute)…",
            WifiSetup::scan,
            Msg::Networks,
        );
    }

    fn start_join(&mut self, ctx: &egui::Context) {
        let ssid = self.wifi.ssid.clone();
        let password = (!self.wifi.no_password).then(|| self.wifi.password.clone());
        self.start_wifi(
            ctx,
            "Saving the settings on the scanner…",
            move |w| w.join(&ssid, password.as_deref()),
            Msg::Joined,
        );
    }

    fn wifi_window(&mut self, ctx: &egui::Context) {
        let mut open = self.wifi.open;
        egui::Window::new("Set up the scanner's Wi-Fi")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_pos([280.0, 40.0])
            .default_width(340.0)
            .show(ctx, |ui| self.wifi_ui(ui));
        self.wifi.open = open;
    }

    fn wifi_ui(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx().clone();
        let mut search = false;
        let mut join = false;
        ui.label("Connect the scanner by USB and switch it on. It only supports 2.4 GHz networks.");
        ui.add_space(6.0);
        let w = &mut self.wifi;
        ui.add_enabled_ui(!w.busy && !self.busy, |ui| {
            search = ui.button("Search for networks").clicked();
            if !w.networks.is_empty() {
                egui::ScrollArea::vertical()
                    .max_height(150.0)
                    .show(ui, |ui| {
                        for n in &w.networks {
                            let signal = n
                                .signal
                                .map_or(String::new(), |s| format!(", signal {s}/3"));
                            let text = format!("{}  ({}{signal})", n.ssid, n.security);
                            if ui.selectable_label(w.ssid == n.ssid, text).clicked() {
                                w.ssid = n.ssid.clone();
                                w.no_password = n.security == Security::Open;
                            }
                        }
                    });
            }
            ui.add_space(6.0);
            egui::Grid::new("wifi")
                .num_columns(2)
                .spacing([8.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Network");
                    ui.add(egui::TextEdit::singleline(&mut w.ssid).desired_width(220.0));
                    ui.end_row();
                    if !w.no_password {
                        ui.label("Password");
                        ui.add(
                            egui::TextEdit::singleline(&mut w.password)
                                .password(!w.show_password)
                                .desired_width(220.0),
                        );
                        ui.end_row();
                    }
                });
            ui.horizontal(|ui| {
                ui.checkbox(&mut w.no_password, "No password");
                ui.add_enabled(
                    !w.no_password,
                    egui::Checkbox::new(&mut w.show_password, "Show password"),
                );
            });
            ui.add_space(6.0);
            let problem = es60w::wifi::check_ssid(&w.ssid).and_then(|()| match w.no_password {
                true => Ok(()),
                false => es60w::wifi::check_password(&w.password),
            });
            let button = ui.add_enabled(problem.is_ok(), egui::Button::new("Join"));
            join = button.clicked();
            if let Err(e) = problem {
                button.on_disabled_hover_text(e.to_string());
            }
        });
        if !w.status.is_empty() {
            ui.add_space(6.0);
            ui.horizontal_wrapped(|ui| {
                if w.busy {
                    ui.spinner();
                }
                ui.label(&w.status);
            });
        }
        if let Some(e) = &w.error {
            ui.colored_label(ui.visuals().error_fg_color, e);
        }
        let find = w.joined
            && ui
                .add_enabled(!self.discovering, egui::Button::new("Find scanner"))
                .clicked();
        if find {
            self.start_discover(&ctx);
        }
        if search {
            self.start_network_search(&ctx);
        }
        if join {
            self.start_join(&ctx);
        }
    }

    fn save(&mut self, ctx: &egui::Context) {
        let mut dialog = rfd::FileDialog::new()
            .set_title("Save scan")
            .set_file_name("scan.pdf")
            .add_filter("PDF (all pages)", &["pdf"])
            .add_filter("PNG", &["png"])
            .add_filter("JPEG", &["jpg", "jpeg"])
            .add_filter("TIFF", &["tif", "tiff"]);
        if let Some(dir) = &self.s.last_dir {
            dialog = dialog.set_directory(dir);
        }
        let pages: Vec<output::Page> = self
            .pages
            .iter()
            .map(|p| output::Page {
                image: p.image.clone(),
                dpi: p.dpi,
            })
            .collect();
        let (tx, ctx) = (self.tx.clone(), ctx.clone());
        // The portal dialog blocks; keep the window responsive.
        std::thread::spawn(move || {
            if let Some(path) = dialog.save_file() {
                let fmt = OutFormat::from_path(&path).unwrap_or(OutFormat::Pdf);
                let r = output::save(&path, fmt, &pages, 90).map_err(|e| format!("{e:#}"));
                let _ = tx.send(Msg::Saved(r));
                ctx.request_repaint();
            }
        });
    }

    fn handle_messages(&mut self) {
        while let Ok(m) = self.rx.try_recv() {
            match m {
                Msg::Status(s) => self.status = s,
                Msg::Progress(n) => self.status = format!("Scanning… {} KiB received", n / 1024),
                Msg::Page(image, dpi) => {
                    self.pages.push(PageItem {
                        image,
                        dpi,
                        texture: None,
                    });
                    self.selected = self.pages.len() - 1;
                }
                Msg::Done(r) => {
                    self.busy = false;
                    match r {
                        Ok(n) => {
                            self.status =
                                format!("Done: {n} page(s) scanned. {} in total.", self.pages.len())
                        }
                        Err(e) if e.contains("cancelled") => self.status = "Stopped.".into(),
                        Err(e) => {
                            self.status = "Scan failed.".into();
                            self.error = Some(e);
                        }
                    }
                }
                Msg::Found(list) => {
                    self.discovering = false;
                    self.status = match list.len() {
                        0 => "No scanner found on the network. Is its Wi-Fi on?".into(),
                        n => format!("Found {n} scanner(s)."),
                    };
                    if let Some(first) = list.first() {
                        self.s.host = first.clone();
                        self.s.use_wifi = true;
                    }
                    self.found = list;
                }
                Msg::CleanDone(r) => {
                    self.busy = false;
                    match r {
                        Ok(()) => {
                            self.status =
                                "Cleaning finished. Scan a blank sheet to check for lines.".into()
                        }
                        Err(e) if e.contains("cancelled") => self.status = "Stopped.".into(),
                        Err(e) => {
                            self.status = "Cleaning failed.".into();
                            self.error = Some(e);
                        }
                    }
                }
                Msg::Networks(r) => {
                    self.wifi.busy = false;
                    self.wifi.status.clear();
                    match r {
                        Ok(list) => {
                            if list.is_empty() {
                                self.wifi.status = "The scanner sees no networks.".into();
                            }
                            self.wifi.networks = list;
                        }
                        Err(e) => self.wifi.error = Some(e),
                    }
                }
                Msg::Joined(r) => {
                    self.wifi.busy = false;
                    self.wifi.status.clear();
                    match r {
                        Ok(()) => {
                            self.wifi.password.clear();
                            self.wifi.joined = true;
                            self.wifi.status =
                                "Saved. Now unplug the USB cable (it takes priority \
                                                over Wi-Fi), make sure the scanner's Wi-Fi switch \
                                                is on, wait a moment and press Find scanner."
                                    .into();
                        }
                        Err(e) => self.wifi.error = Some(e),
                    }
                }
                Msg::Saved(r) => match r {
                    Ok(files) => {
                        if let Some(dir) = files.first().and_then(|f| f.parent()) {
                            self.s.last_dir = Some(dir.to_path_buf());
                        }
                        self.status = format!(
                            "Saved {}",
                            files
                                .iter()
                                .map(|f| f.display().to_string())
                                .collect::<Vec<_>>()
                                .join(", ")
                        );
                    }
                    Err(e) => self.error = Some(format!("Saving failed: {e}")),
                },
            }
        }
    }
}

/// Progress events from the scanner session, turned into status messages for the UI.
fn event_sink(tx: &Sender<Msg>, ctx: &egui::Context) -> es60w::scanner::EventSink {
    let (tx, ctx) = (tx.clone(), ctx.clone());
    Box::new(move |e| {
        let m = match e {
            Event::WaitingForPaper => Msg::Status("Insert a document into the scanner…".into()),
            Event::Scanning => Msg::Status("Scanning…".into()),
            Event::Receiving(n) => Msg::Progress(n),
            Event::DoubleFeed => Msg::Status("Warning: double feed detected.".into()),
            Event::Cleaning => return,
            Event::WaitingForButton => {
                Msg::Status("Ready: insert a document and press the scanner's button.".into())
            }
            Event::PageDone(w, h, dpi) => Msg::Status(format!(
                "Page scanned: {:.0} × {:.0} mm",
                w as f64 / dpi as f64 * 25.4,
                h as f64 / dpi as f64 * 25.4
            )),
        };
        let _ = tx.send(m);
        ctx.request_repaint();
    })
}

/// Stay connected and scan a sheet each time the scanner's button is pressed, until stopped.
fn button_worker(
    conn: &Connection,
    settings: &ScanSettings,
    cancel: &Arc<AtomicBool>,
    tx: &Sender<Msg>,
    ctx: &egui::Context,
) -> anyhow::Result<usize> {
    let send = |m: Msg| {
        let _ = tx.send(m);
        ctx.request_repaint();
    };
    send(Msg::Status("Connecting to the scanner…".into()));
    let mut session = es60w::open_session(conn)?;
    if !session.supports_button() {
        anyhow::bail!("this scanner's button cannot start scans from a computer");
    }
    session.set_cancel_flag(cancel.clone());
    session.set_events(event_sink(tx, ctx));
    let mut count = 0;
    while session.wait_for_button(None)? {
        match session
            .wait_for_paper(Duration::from_secs(15))
            .and_then(|()| session.scan_sheet(settings))
        {
            Ok(pages) => {
                for p in pages {
                    send(Msg::Page(p.image, p.dpi));
                    count += 1;
                }
            }
            // A press without a document is not fatal: keep listening.
            Err(e) if e.to_string().contains("no document") => {
                send(Msg::Status(
                    "No document inserted. Insert one and press the button again.".into(),
                ));
                std::thread::sleep(Duration::from_secs(2));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(count)
}

fn scan_worker(
    conn: &Connection,
    settings: &ScanSettings,
    continuous: bool,
    wait: Duration,
    cancel: &Arc<AtomicBool>,
    tx: &Sender<Msg>,
    ctx: &egui::Context,
) -> anyhow::Result<usize> {
    let send = |m: Msg| {
        let _ = tx.send(m);
        ctx.request_repaint();
    };
    send(Msg::Status("Connecting to the scanner…".into()));
    let mut session = es60w::open_session(conn)?;
    session.set_cancel_flag(cancel.clone());
    session.set_events(event_sink(tx, ctx));
    let mut count = 0;
    loop {
        // First sheet: wait up to two minutes; later sheets: the configured pause.
        let timeout = if count == 0 {
            Duration::from_secs(120)
        } else {
            wait
        };
        if let Err(e) = session.wait_for_paper(timeout) {
            if count > 0 {
                break;
            }
            return Err(e);
        }
        for p in session.scan_sheet(settings)? {
            send(Msg::Page(p.image, p.dpi));
            count += 1;
        }
        if !continuous || cancel.load(Ordering::Relaxed) {
            break;
        }
        send(Msg::Status(format!(
            "Insert the next sheet (stops after {} s without paper)…",
            wait.as_secs()
        )));
    }
    Ok(count)
}

fn texture_for(ctx: &egui::Context, item: &mut PageItem, idx: usize) -> egui::TextureHandle {
    if let Some(t) = &item.texture {
        return t.clone();
    }
    let max_side = ctx.input(|i| i.max_texture_side).min(4096) as u32;
    let img = if item.image.width() > max_side || item.image.height() > max_side {
        item.image
            .resize(max_side, max_side, image::imageops::FilterType::Triangle)
    } else {
        item.image.clone()
    };
    let rgba = img.to_rgba8();
    let color = egui::ColorImage::from_rgba_unmultiplied(
        [rgba.width() as usize, rgba.height() as usize],
        &rgba,
    );
    let tex = ctx.load_texture(
        format!("page-{idx}-{}", rgba.len()),
        color,
        egui::TextureOptions::LINEAR,
    );
    item.texture = Some(tex.clone());
    tex
}

// --------------------------------------------------------------------- ui --

impl eframe::App for App {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, eframe::APP_KEY, &self.s);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.handle_messages();
        let ctx = ui.ctx().clone();
        self.wifi_window(&ctx);

        egui::Panel::left("settings").resizable(false).exact_size(250.0).show(ui, |ui| {
            ui.add_space(8.0);
            ui.heading("ES-60W");
            ui.add_space(6.0);

            ui.add_enabled_ui(!self.busy && !self.wifi.busy, |ui| {
                ui.label(egui::RichText::new("Connection").strong());
                ui.radio_value(&mut self.s.use_wifi, false, "USB");
                ui.radio_value(&mut self.s.use_wifi, true, "Wi-Fi");
                if self.s.use_wifi {
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut self.s.host).hint_text("IP address").desired_width(140.0));
                        if ui.add_enabled(!self.discovering, egui::Button::new("Find")).clicked() {
                            self.start_discover(&ctx);
                        }
                    });
                    if self.found.len() > 1 {
                        egui::ComboBox::from_id_salt("found").selected_text(self.s.host.clone()).show_ui(ui, |ui| {
                            for h in &self.found {
                                ui.selectable_value(&mut self.s.host, h.clone(), h);
                            }
                        });
                    }
                }
                if ui.button("Set up Wi-Fi…").clicked() {
                    self.wifi.open = true;
                }
                ui.separator();

                ui.label(egui::RichText::new("Scan settings").strong());
                egui::Grid::new("opts").num_columns(2).spacing([8.0, 6.0]).show(ui, |ui| {
                    ui.label("Resolution");
                    egui::ComboBox::from_id_salt("res")
                        .selected_text(format!("{} dpi", self.s.resolution))
                        .show_ui(ui, |ui| {
                            for r in [200, 300, 400, 600] {
                                ui.selectable_value(&mut self.s.resolution, r, format!("{r} dpi"));
                            }
                        });
                    ui.end_row();

                    ui.label("Colour");
                    egui::ComboBox::from_id_salt("mode")
                        .selected_text(match self.s.mode {
                            Mode::Color => "Colour",
                            Mode::Gray => "Grayscale",
                            Mode::Bw => "Black & white",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.s.mode, Mode::Color, "Colour");
                            ui.selectable_value(&mut self.s.mode, Mode::Gray, "Grayscale");
                            ui.selectable_value(&mut self.s.mode, Mode::Bw, "Black & white");
                        });
                    ui.end_row();

                    ui.label("Paper");
                    egui::ComboBox::from_id_salt("paper").selected_text(paper_label(&self.s.paper)).show_ui(ui, |ui| {
                        for p in PaperSize::PRESETS {
                            ui.selectable_value(&mut self.s.paper, p.to_string(), paper_label(p));
                        }
                        let custom = !PaperSize::PRESETS.contains(&self.s.paper.as_str());
                        if ui.selectable_label(custom, "Custom (mm)…").clicked() && !custom {
                            self.s.paper = "80x200".into();
                        }
                    });
                    ui.end_row();
                    if !PaperSize::PRESETS.contains(&self.s.paper.as_str()) {
                        ui.label("Size (mm)");
                        ui.add(egui::TextEdit::singleline(&mut self.s.paper).hint_text("80x200").desired_width(90.0));
                        ui.end_row();
                    }
                });
                if self.s.paper == "auto" {
                    ui.checkbox(&mut self.s.auto_crop, "Crop to the document");
                    if self.s.resolution > 300 {
                        ui.label(
                            egui::RichText::new("Documents longer than 14\" need 300 dpi or less.")
                                .small()
                                .weak(),
                        );
                    }
                }
                ui.checkbox(&mut self.s.use_button, "Start with the scanner's button").on_hover_text(
                    "Stay connected and scan each time the button on the scanner is pressed.",
                );
                if self.s.use_button && !self.s.use_wifi {
                    ui.label(
                        egui::RichText::new(
                            "The scanner reports its button only over Wi-Fi. Choose Wi-Fi above \
                             (the USB cable can stay plugged in for charging).",
                        )
                        .small()
                        .color(ui.visuals().warn_fg_color),
                    );
                }
                ui.add_enabled_ui(!self.s.use_button, |ui| {
                    ui.checkbox(&mut self.s.continuous, "Keep scanning sheets")
                    .on_hover_text("After each sheet, wait for the next one until no paper is inserted for a while.");
                    if self.s.continuous {
                        ui.horizontal(|ui| {
                            ui.label("Stop after");
                            ui.add(egui::DragValue::new(&mut self.s.wait_secs).range(5..=600).suffix(" s"));
                        });
                    }
                });
            });

            ui.add_space(10.0);
            let big = egui::vec2(ui.available_width(), 36.0);
            if self.busy {
                if ui.add_sized(big, egui::Button::new("■  Stop")).clicked() {
                    self.cancel.store(true, Ordering::Relaxed);
                    self.status = "Stopping after the current sheet…".into();
                }
            } else if ui
                .add_enabled_ui(!self.wifi.busy, |ui| {
                    let label = if self.s.use_button { "Listen for button" } else { "Scan" };
                    ui.add_sized(big, egui::Button::new(egui::RichText::new(label).heading()))
                })
                .inner
                .clicked()
            {
                self.start_scan(&ctx);
            }
            ui.add_space(4.0);
            ui.add_enabled_ui(!self.pages.is_empty() && !self.busy, |ui| {
                if ui.add_sized(egui::vec2(ui.available_width(), 28.0), egui::Button::new("Save…")).clicked() {
                    self.save(&ctx);
                }
            });

            ui.add_space(6.0);
            egui::CollapsingHeader::new("Maintenance").show(ui, |ui| {
                ui.label(
                    egui::RichText::new(
                        "Lines in scans usually mean dust on the glass. Insert the dry cleaning sheet \
                         that came with the scanner (or one from Epson's maintenance kit B12B819481), \
                         then press Clean.",
                    )
                    .small(),
                );
                if ui
                    .add_enabled(!self.busy && !self.wifi.busy, egui::Button::new("Clean scanner"))
                    .clicked()
                {
                    self.start_clean(&ctx);
                }
            });

            ui.add_space(10.0);
            ui.horizontal_wrapped(|ui| {
                if self.busy || self.discovering {
                    ui.spinner();
                }
                ui.label(&self.status);
            });
            if let Some(e) = &self.error {
                ui.add_space(4.0);
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
        });

        egui::Panel::bottom("pages")
            .resizable(false)
            .exact_size(132.0)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(format!("{} page(s)", self.pages.len())).strong());
                    ui.add_enabled_ui(!self.pages.is_empty(), |ui| {
                        if ui.button("↺ Rotate left").clicked() {
                            let p = &mut self.pages[self.selected];
                            p.image = p.image.rotate270();
                            p.texture = None;
                        }
                        if ui.button("↻ Rotate right").clicked() {
                            let p = &mut self.pages[self.selected];
                            p.image = p.image.rotate90();
                            p.texture = None;
                        }
                        if ui.button("Remove page").clicked() {
                            self.pages.remove(self.selected);
                            self.selected = self.selected.min(self.pages.len().saturating_sub(1));
                        }
                        if ui.button("Clear all").clicked() {
                            self.pages.clear();
                            self.selected = 0;
                        }
                        ui.separator();
                        ui.toggle_value(&mut self.fit_width, "Fit width");
                    });
                });
                egui::ScrollArea::horizontal().show(ui, |ui| {
                    ui.horizontal(|ui| {
                        for i in 0..self.pages.len() {
                            let tex = texture_for(&ctx, &mut self.pages[i], i);
                            let size = tex.resolution_vec2();
                            let scale = 90.0 / size.y.max(1.0);
                            let img = egui::Image::new((tex.id(), size * scale));
                            let resp =
                                ui.add(egui::Button::image(img).selected(i == self.selected));
                            if resp.clicked() {
                                self.selected = i;
                            }
                        }
                    });
                });
            });

        egui::CentralPanel::default().show(ui, |ui| {
            if self.pages.is_empty() {
                ui.centered_and_justified(|ui| {
                    ui.label(
                        egui::RichText::new(
                            "No pages yet.\n\nChoose USB or Wi-Fi, press Scan and insert a receipt, card or page.",
                        )
                        .weak(),
                    );
                });
                return;
            }
            let i = self.selected.min(self.pages.len() - 1);
            let tex = texture_for(&ctx, &mut self.pages[i], i);
            let p = &self.pages[i];
            ui.label(format!(
                "Page {} of {} — {} × {} px, {:.0} × {:.0} mm at {} dpi",
                i + 1,
                self.pages.len(),
                p.image.width(),
                p.image.height(),
                p.image.width() as f64 / p.dpi as f64 * 25.4,
                p.image.height() as f64 / p.dpi as f64 * 25.4,
                p.dpi
            ));
            let avail = ui.available_size();
            let size = tex.resolution_vec2();
            let scale = if self.fit_width {
                (avail.x - 16.0) / size.x
            } else {
                ((avail.x - 16.0) / size.x).min((avail.y - 8.0) / size.y)
            }
            .max(0.01);
            egui::ScrollArea::both().auto_shrink(false).show(ui, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add(egui::Image::new((tex.id(), size * scale)));
                });
            });
        });
    }
}

/// egui's default proportional font (Ubuntu-Light) has no arrow or shape symbols.
/// Use the bundled Hack font as a fallback for them (↺ ↻ ■).
fn fonts() -> egui::FontDefinitions {
    let mut fonts = egui::FontDefinitions::default();
    if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional)
        && !family.iter().any(|f| f == "Hack")
    {
        family.insert(1.min(family.len()), "Hack".to_owned());
    }
    fonts
}

fn paper_label(p: &str) -> String {
    match p {
        "auto" => "Auto (any size)".into(),
        "a4" => "A4".into(),
        "a5" => "A5".into(),
        "a6" => "A6".into(),
        "letter" => "Letter".into(),
        "legal" => "Legal".into(),
        "card" => "Card (85.6 × 54)".into(),
        other => format!("{other} mm"),
    }
}
