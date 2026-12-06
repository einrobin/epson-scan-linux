//! es60w — scan from an Epson ES-60W on Linux, over USB or Wi-Fi.
//!
//! Protocol notes: PROTOCOL.md.

use anyhow::{Result, bail};
use clap::{Parser, Subcommand};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;

use es60w::scanner::{ColorMode, Event, PaperSize, ScanSettings, Transfer};
use es60w::{Connection, crop, output, transport};

#[derive(Parser)]
#[command(
    version,
    about = "Scan with an Epson ES-60W over USB or Wi-Fi (ESC/I-2)"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
    /// Connect over the network to this host/IP instead of USB.
    #[arg(long, global = true, value_name = "HOST")]
    net: Option<String>,
    /// More logging (-v info, -vv debug, -vvv protocol trace).
    #[arg(short, long, global = true, action = clap::ArgAction::Count)]
    verbose: u8,
}

#[derive(Subcommand)]
enum Cmd {
    /// List Epson scanners on USB.
    List,
    /// Find scanners on the local network (probes TCP port 1865 on a /24 subnet).
    Discover {
        /// Subnet prefix, e.g. 192.168.1 (default: derived from this machine's addresses).
        #[arg(long)]
        subnet: Option<String>,
    },
    /// Show what the scanner reports (INFO, CAPA, STAT).
    Info,
    /// Scan document(s).
    Scan(ScanArgs),
    /// Clean the paper path: insert the cleaning sheet, the scanner feeds it through (~30 s).
    /// Diagnostics: print scanner events (button presses) and status changes.
    #[command(hide = true)]
    Watch {
        #[arg(long, default_value_t = 60)]
        secs: u64,
        /// Leave control mode (FIN) after arming the panel, and don't poll STAT.
        #[arg(long)]
        idle: bool,
        /// Only open the connection and listen; send no commands at all.
        #[arg(long)]
        raw: bool,
    },
    Clean {
        /// Seconds to wait for the cleaning sheet to be inserted.
        #[arg(long, default_value_t = 60)]
        wait: u64,
        /// Start the cleaning cycle even if no sheet is detected.
        #[arg(long, hide = true)]
        force: bool,
    },
}

#[derive(clap::Args)]
struct ScanArgs {
    /// Output file (.pdf, .png, .jpg, .tiff). Multiple pages: one PDF, or file-1.png, file-2.png ...
    #[arg(short, long, default_value = "scan.pdf")]
    output: PathBuf,
    /// Output format (default: from the file extension).
    #[arg(long)]
    format: Option<output::OutFormat>,
    /// Resolution in dpi (200, 300, 400, 600). Long paper / receipts: max 300.
    #[arg(short, long, default_value_t = 300)]
    resolution: u32,
    #[arg(short, long, value_enum, default_value_t = ColorMode::Color)]
    mode: ColorMode,
    /// auto (any size: receipts, cards, long paper — cropped to the document),
    /// a4, a5, a6, letter, legal, card, or WIDTHxHEIGHT in mm (e.g. 80x200).
    #[arg(short, long, default_value = "auto")]
    paper: String,
    /// Disable automatic cropping in auto paper mode.
    #[arg(long)]
    no_crop: bool,
    /// Crop sensitivity: luma difference from the background that counts as document.
    #[arg(long, default_value_t = 40)]
    crop_threshold: u8,
    /// How the scanner sends image data (the ES-60W only offers JPEG; raw is used only if supported).
    #[arg(long, value_enum, default_value_t = Transfer::Jpeg)]
    transfer: Transfer,
    /// JPEG quality (for JPEG transfer and JPEG/PDF output).
    #[arg(long, default_value_t = 90)]
    quality: u8,
    /// Threshold for --mode bw.
    #[arg(long, default_value_t = 128)]
    bw_threshold: u8,
    /// Number of sheets to scan; you feed the next sheet after each one.
    #[arg(short = 'n', long, default_value_t = 1)]
    pages: u32,
    /// Keep scanning sheets until no new sheet is inserted within --wait seconds.
    #[arg(long)]
    batch: bool,
    /// Seconds to wait for a document to be inserted.
    #[arg(long, default_value_t = 60)]
    wait: u64,
    /// Start each sheet with the scanner's button instead of right away.
    /// With -n/--batch, finishes when the button is not pressed within --wait seconds.
    #[arg(short, long)]
    button: bool,
    /// Debug: save the raw image stream of each page into this directory.
    #[arg(long, value_name = "DIR", hide = true)]
    dump_raw: Option<PathBuf>,
}

fn connection(cli: &Cli) -> Connection {
    match &cli.net {
        Some(h) => Connection::Network(h.clone()),
        None => Connection::Usb,
    }
}

fn open(cli: &Cli) -> Result<es60w::scanner::Session> {
    es60w::open_session(&connection(cli)).map_err(|e| {
        if cli.net.is_none() {
            e.context("USB connection failed; to use Wi-Fi pass --net <scanner-ip> (find it with `es60w discover`)")
        } else {
            e
        }
    })
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let level = match cli.verbose {
        0 => "warn",
        1 => "info",
        2 => "debug",
        _ => "trace",
    };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(level))
        .format_timestamp(None)
        .init();

    match &cli.cmd {
        Cmd::List => {
            let devs = transport::list_usb()?;
            if devs.is_empty() {
                println!("No Epson devices on USB.");
            }
            for d in devs {
                println!(
                    "USB bus {} addr {:3}  04b8:{:04x}  {}  serial {}{}",
                    d.bus,
                    d.address,
                    d.product_id,
                    d.product,
                    d.serial,
                    if d.product_id == transport::ES60W_PID {
                        "  <- ES-60W"
                    } else {
                        ""
                    }
                );
            }
        }
        Cmd::Discover { subnet } => {
            let nets = match subnet {
                Some(s) => vec![s.clone()],
                None => es60w::local_subnets(),
            };
            if nets.is_empty() {
                bail!("could not determine local subnet; pass --subnet 192.168.x");
            }
            for n in nets {
                eprintln!("probing {n}.1-254 port {} ...", transport::NET_PORT);
                let hits = transport::discover_subnet(&n);
                if hits.is_empty() {
                    println!("no scanner found on {n}.0/24");
                }
                for ip in hits {
                    println!(
                        "{ip}  (scanner port {} open) -> es60w --net {ip} scan",
                        transport::NET_PORT
                    );
                }
            }
        }
        Cmd::Info => {
            let mut s = open(&cli)?;
            println!("INFO:\n{}", s.info);
            println!("CAPA:\n{}", s.caps);
            println!("STAT:\n{}", s.status()?);
            println!("Derived geometry: {:?}", s.geometry);
        }
        Cmd::Scan(a) => scan(&cli, a)?,
        Cmd::Watch { secs, idle, raw } => {
            if *raw {
                let mut t = es60w::connect(&connection(&cli))?;
                println!(
                    "listening without a session for {secs} s — press the scanner's button now"
                );
                let start = std::time::Instant::now();
                while start.elapsed() < Duration::from_secs(*secs) {
                    if let Some(ev) = t.poll_event(Duration::from_millis(300))? {
                        println!(
                            "{:6.1}s EVENT {}",
                            start.elapsed().as_secs_f32(),
                            transport::hex_preview(&ev)
                        );
                    }
                }
                return Ok(());
            }
            let mut s = open(&cli)?;
            let srd = s.info.has("#SRD");
            println!("INFO lists #SRD: {srd}");
            if srd {
                match s.cmd.panel_ready(true) {
                    Ok(()) => println!("SRDY #ON accepted"),
                    Err(e) => println!("SRDY #ON failed: {e:#}"),
                }
            }
            if *idle {
                s.cmd.finish()?;
                println!("left control mode (FIN); not polling STAT");
            }
            println!("watching for {secs} s — press the scanner's button now");
            let start = std::time::Instant::now();
            let mut last_stat = String::new();
            let mut last_poll = start;
            while start.elapsed() < Duration::from_secs(*secs) {
                if let Some(ev) = s.cmd.t.poll_event(Duration::from_millis(300))? {
                    println!(
                        "{:6.1}s EVENT {}",
                        start.elapsed().as_secs_f32(),
                        transport::hex_preview(&ev)
                    );
                }
                if !*idle && last_poll.elapsed() > Duration::from_secs(2) {
                    last_poll = std::time::Instant::now();
                    let st = s.status()?.to_string();
                    if st != last_stat {
                        println!("{:6.1}s STAT {}", start.elapsed().as_secs_f32(), st.trim());
                        last_stat = st;
                    }
                }
            }
            if srd && !*idle {
                let _ = s.cmd.panel_ready(false);
            }
        }
        Cmd::Clean { wait, force } => {
            let mut s = open(&cli)?;
            if !s.supports_cleaning() {
                bail!("this scanner does not offer a cleaning cycle");
            }
            s.set_events(Box::new(|e| match e {
                Event::WaitingForPaper => {
                    eprintln!("Insert the cleaning sheet into the scanner...")
                }
                Event::Cleaning => eprintln!("Cleaning (about 30 seconds)..."),
                Event::WaitingForButton => {}
                _ => {}
            }));
            s.clean(Duration::from_secs(*wait), *force)?;
            println!("Cleaning finished. Scan a blank sheet to check for remaining lines.");
        }
    }
    Ok(())
}

fn scan(cli: &Cli, a: &ScanArgs) -> Result<()> {
    let fmt = a
        .format
        .or_else(|| output::OutFormat::from_path(&a.output))
        .unwrap_or(output::OutFormat::Pdf);
    let paper = PaperSize::parse(&a.paper)?;
    let res = a.resolution.max(50);
    if matches!(paper, PaperSize::Auto) && res > 300 {
        eprintln!(
            "note: long documents need <= 300 dpi; at {res} dpi documents longer than 14\" are cut"
        );
    }
    if ![200, 300, 400, 600].contains(&res) {
        eprintln!("note: {res} dpi is not a native ES-60W resolution; using it anyway");
    }
    let settings = ScanSettings {
        resolution: res,
        color: a.mode,
        transfer: a.transfer,
        paper,
        jpeg_quality: a.quality.clamp(1, 100),
        bw_threshold: a.bw_threshold,
        crop: (!a.no_crop).then(|| crop::CropParams {
            threshold: a.crop_threshold,
            ..Default::default()
        }),
        dump_dir: a.dump_raw.clone(),
    };

    let mut session = open(cli)?;
    session.set_events(Box::new(|e| match e {
        Event::WaitingForPaper => eprintln!("Insert a document into the scanner..."),
        Event::Scanning => {}
        Event::Receiving(n) => {
            eprint!("\rreceiving... {:>8} KiB", n / 1024);
            let _ = std::io::stderr().flush();
        }
        Event::DoubleFeed => eprintln!("\nwarning: double feed detected"),
        Event::Cleaning => {}
        Event::WaitingForButton => eprintln!("Press the scanner's button to scan..."),
        Event::PageDone(w, h, dpi) => eprintln!(
            "\r  page: {w}x{h} px = {:.0}x{:.0} mm          ",
            w as f64 / dpi as f64 * 25.4,
            h as f64 / dpi as f64 * 25.4
        ),
    }));

    let mut pages: Vec<output::Page> = Vec::new();
    let max_sheets = if a.batch { u32::MAX } else { a.pages.max(1) };
    if a.button && !session.supports_button() {
        bail!("this scanner's button cannot start scans from a computer");
    }
    for sheet in 0..max_sheets {
        if a.button {
            // The first sheet waits as long as it takes; later ones end the batch on timeout.
            let timeout = (sheet > 0).then(|| Duration::from_secs(a.wait));
            if !session.wait_for_button(timeout)? {
                eprintln!("button not pressed within {}s; finishing.", a.wait);
                break;
            }
        }
        if let Err(e) = session.wait_for_paper(Duration::from_secs(a.wait)) {
            if sheet > 0 {
                eprintln!("{e}; finishing.");
                break;
            }
            return Err(e);
        }
        eprintln!("scanning sheet {} ...", sheet + 1);
        for p in session.scan_sheet(&settings)? {
            pages.push(output::Page {
                image: p.image,
                dpi: p.dpi,
            });
        }
        if sheet + 1 < max_sheets && !a.button {
            eprintln!("insert the next sheet (or wait {}s to finish)", a.wait);
        }
    }
    drop(session);
    for p in output::save(&a.output, fmt, &pages, a.quality)? {
        println!("{}", p.display());
    }
    Ok(())
}
