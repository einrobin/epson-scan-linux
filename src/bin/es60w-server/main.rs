//! es60w-server — waits for the scanner on the network, collects its scans, lets you arrange
//! them into PDFs on a web page and uploads those to paperless-ngx.
//!
//! Configuration (environment):
//!   LISTEN            address of the web page                     (0.0.0.0:8080)
//!   DATA_DIR          scans and their arrangement                 (./data)
//!   SCANNER_CONNECTION  wifi or usb                                (wifi)
//!   SCANNER_HOST      fixed address of the scanner, or
//!   SCANNER_SUBNETS   /24 prefixes to search, e.g. 192.168.1      (this machine's network)
//!   DEFAULT_SETTINGS  JSON, settings of the page until changed there, e.g. {"trigger":"paper"}
//!   PAPERLESS_URL     e.g. https://paperless.example.org
//!   PAPERLESS_TOKEN   API token of the paperless user

mod paperless;
mod store;
mod web;
mod worker;

use anyhow::{Context, Result};
use std::sync::Arc;
use std::time::{Duration, Instant};

fn env(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|v| !v.trim().is_empty())
}

fn main() -> Result<()> {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info"))
        .target(env_logger::Target::Stdout)
        .init();
    // A dead worker thread would go unnoticed; end the process so that it gets restarted.
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        hook(info);
        std::process::exit(101);
    }));

    let dir = env("DATA_DIR").unwrap_or_else(|| "data".into());
    let defaults: store::Settings = match env("DEFAULT_SETTINGS") {
        Some(s) => serde_json::from_str(&s).context("DEFAULT_SETTINGS")?,
        None => Default::default(),
    };
    defaults.check().context("DEFAULT_SETTINGS")?;
    let store = Arc::new(store::Store::open(dir.as_ref(), defaults)?);
    let control = Arc::new(worker::Control::default());
    let finder = match env("SCANNER_CONNECTION").as_deref() {
        Some("usb") => worker::Finder::usb(),
        None | Some("wifi") => {
            let subnets =
                env("SCANNER_SUBNETS").unwrap_or_else(|| es60w::local_subnets().join(","));
            worker::Finder::network(env("SCANNER_HOST"), &subnets)?
        }
        Some(other) => anyhow::bail!("SCANNER_CONNECTION must be wifi or usb, not {other:?}"),
    };
    let usb = finder.usb;
    let url = env("PAPERLESS_URL").unwrap_or_default();
    let paperless = Arc::new(paperless::Paperless::new(
        &url,
        &env("PAPERLESS_TOKEN").unwrap_or_default(),
    ));
    if !paperless.configured() {
        log::warn!("PAPERLESS_URL or PAPERLESS_TOKEN is not set: scans are only collected");
    }

    let scanner = std::thread::spawn({
        let (store, control) = (store.clone(), control.clone());
        move || worker::run(store, control, finder)
    });
    std::thread::spawn({
        let (store, paperless) = (store.clone(), paperless.clone());
        move || paperless::run(store, paperless)
    });

    let app = web::router(web::App {
        store,
        control: control.clone(),
        usb,
        paperless,
    });
    let listen = env("LISTEN").unwrap_or_else(|| "0.0.0.0:8080".into());
    tokio::runtime::Runtime::new()?.block_on(async move {
        use tokio::signal::unix::{SignalKind, signal};
        let mut term = signal(SignalKind::terminate())?;
        let socket = tokio::net::TcpListener::bind(&listen)
            .await
            .with_context(|| format!("listening on {listen}"))?;
        log::info!("web page on http://{listen}");
        tokio::select! {
            r = axum::serve(socket, app) => r?,
            _ = term.recv() => {}
            _ = tokio::signal::ctrl_c() => {}
        }
        anyhow::Ok(())
    })?;

    // Close the scanner session properly, otherwise the scanner stays reserved for minutes.
    log::info!("stopping");
    control.stop();
    let start = Instant::now();
    while !scanner.is_finished() && start.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(50));
    }
    Ok(())
}
