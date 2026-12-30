//! The web page and its JSON API.

use crate::paperless::Paperless;
use crate::store::{Settings, Status, Store};
use crate::worker::Control;
use axum::extract::{Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{Next, from_fn};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, patch, post, put};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
pub struct App {
    pub store: Arc<Store>,
    pub control: Arc<Control>,
    pub paperless: Arc<Paperless>,
    /// The scanner is connected over USB, where its button does not work.
    pub usb: bool,
}

struct Error(StatusCode, anyhow::Error);

impl From<anyhow::Error> for Error {
    fn from(e: anyhow::Error) -> Self {
        // Mostly actions that don't fit the current state any more (another tab, an upload).
        Error(StatusCode::CONFLICT, e)
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": format!("{:#}", self.1) }))).into_response()
    }
}

type Done = Result<StatusCode, Error>;
const OK: Done = Ok(StatusCode::NO_CONTENT);

pub fn router(app: App) -> Router {
    let asset = |kind: &'static str, body: &'static str| {
        get(move || async move {
            (
                [
                    (header::CONTENT_TYPE, kind),
                    (header::CACHE_CONTROL, "no-cache"),
                ],
                body,
            )
        })
    };
    Router::new()
        .route(
            "/",
            asset("text/html; charset=utf-8", include_str!("ui/index.html")),
        )
        .route(
            "/app.js",
            asset("text/javascript; charset=utf-8", include_str!("ui/app.js")),
        )
        .route(
            "/style.css",
            asset("text/css; charset=utf-8", include_str!("ui/style.css")),
        )
        .route(
            "/icon.svg",
            asset(
                "image/svg+xml",
                include_str!("../../../packaging/icons/es60w.svg"),
            ),
        )
        .route("/healthz", get(|| async { "ok" }))
        .route("/pages/{id}", get(page))
        .route("/thumbs/{id}", get(thumb))
        .route("/api/state", get(state))
        .route("/api/pages/move", post(move_pages))
        .route("/api/pages/separate", post(separate))
        .route("/api/pages/delete", post(delete))
        .route("/api/pages/restore", post(restore))
        .route("/api/pages/rotate", post(rotate))
        .route("/api/upload", post(upload))
        .route("/api/documents/{id}", patch(rename))
        .route("/api/documents/{id}/reopen", post(reopen))
        .route("/api/documents/{id}/pdf", get(pdf))
        .route("/api/collect", put(collect))
        .route("/api/settings", put(settings))
        .route("/api/scanner/pause", put(pause))
        .route("/api/scanner/scan", post(scan))
        .layer(from_fn(guard))
        .with_state(app)
}

/// There is no login, so at least keep other web sites from sending changes through the browser.
async fn guard(req: Request, next: Next) -> Response {
    let site = req.headers().get("sec-fetch-site");
    let foreign = site.is_some_and(|s| s != "same-origin" && s != "none");
    if foreign && req.method() != Method::GET && req.method() != Method::HEAD {
        return StatusCode::FORBIDDEN.into_response();
    }
    let mut r = next.run(req).await;
    let h = r.headers_mut();
    let mut add = |k: &'static str, v: &'static str| h.insert(k, HeaderValue::from_static(v));
    add(
        "content-security-policy",
        "default-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'",
    );
    add("x-content-type-options", "nosniff");
    add("referrer-policy", "no-referrer");
    add("cross-origin-resource-policy", "same-origin");
    r
}

#[derive(Deserialize)]
struct Since {
    since: Option<u64>,
}

/// The whole state. With `since`, answers when something changed (or after 25 s).
async fn state(State(app): State<App>, Query(q): Query<Since>) -> Json<Value> {
    let mut rx = app.store.subscribe();
    if let Some(since) = q.since {
        let changed = rx.wait_for(|v| *v != since);
        let _ = tokio::time::timeout(Duration::from_secs(25), changed).await;
    }
    let version = *rx.borrow();
    app.store.read(|d, scanner| {
        Json(json!({
            "version": version,
            "scanner": scanner,
            "usb": app.usb,
            "paused": d.paused,
            "collect": d.collect,
            "settings": d.settings,
            "documents": d.documents,
            "paperless": {
                "configured": app.paperless.configured(),
                "url": app.paperless.url,
            },
        }))
    })
}

#[derive(Deserialize)]
struct Move {
    pages: Vec<String>,
    to: Option<String>,
    before: Option<String>,
}

async fn move_pages(State(app): State<App>, Json(m): Json<Move>) -> Done {
    app.store
        .edit(|d| d.move_pages(&m.pages, m.to.as_deref(), m.before.as_deref()))?;
    OK
}

#[derive(Deserialize)]
struct Pages {
    pages: Vec<String>,
}

async fn separate(State(app): State<App>, Json(p): Json<Pages>) -> Done {
    app.store.edit(|d| d.separate(&p.pages))?;
    OK
}

async fn delete(State(app): State<App>, Json(p): Json<Pages>) -> Done {
    app.store.edit(|d| d.delete_pages(&p.pages))?;
    OK
}

async fn restore(State(app): State<App>, Json(p): Json<Pages>) -> Done {
    app.store.edit(|d| d.restore_pages(&p.pages))?;
    OK
}

#[derive(Deserialize)]
struct Rotate {
    pages: Vec<String>,
    /// Quarter turns clockwise, may be negative.
    turns: i32,
}

async fn rotate(State(app): State<App>, Json(r): Json<Rotate>) -> Done {
    app.store.edit(|d| {
        for doc in &mut d.documents {
            for p in &mut doc.pages {
                if doc.status == Status::Draft && r.pages.contains(&p.id) {
                    p.rotation = (p.rotation as i32 + r.turns.rem_euclid(4) * 90) as u16 % 360;
                    doc.touched = true;
                }
            }
        }
        Ok(())
    })?;
    OK
}

#[derive(Deserialize)]
struct Upload {
    documents: Vec<String>,
}

async fn upload(State(app): State<App>, Json(u): Json<Upload>) -> Done {
    if !app.paperless.configured() {
        return Err(
            anyhow::anyhow!("paperless is not set up (PAPERLESS_URL, PAPERLESS_TOKEN)").into(),
        );
    }
    app.store
        .edit(|d| u.documents.iter().try_for_each(|id| d.queue(id)))?;
    OK
}

#[derive(Deserialize)]
struct Rename {
    title: String,
}

async fn rename(State(app): State<App>, Path(id): Path<String>, Json(r): Json<Rename>) -> Done {
    app.store.edit(|d| {
        let doc = d.draft(&id)?;
        // paperless allows 128 characters
        doc.title = r.title.trim().chars().take(128).collect();
        doc.touched = true;
        Ok(())
    })?;
    OK
}

async fn reopen(State(app): State<App>, Path(id): Path<String>) -> Done {
    app.store.edit(|d| d.reopen(&id))?;
    OK
}

#[derive(Deserialize)]
struct Collect {
    document: Option<String>,
}

async fn collect(State(app): State<App>, Json(c): Json<Collect>) -> Done {
    app.store.edit(|d| {
        if let Some(id) = &c.document {
            d.draft(id)?;
        }
        d.collect = c.document;
        Ok(())
    })?;
    OK
}

async fn settings(State(app): State<App>, Json(s): Json<Settings>) -> Done {
    s.check().map_err(|e| Error(StatusCode::BAD_REQUEST, e))?;
    app.store.edit(|d| {
        d.settings = s;
        Ok(())
    })?;
    app.control.wake();
    OK
}

#[derive(Deserialize)]
struct Pause {
    paused: bool,
}

async fn pause(State(app): State<App>, Json(p): Json<Pause>) -> Done {
    app.store.edit(|d| {
        d.paused = p.paused;
        Ok(())
    })?;
    app.control.wake();
    OK
}

async fn scan(State(app): State<App>) -> Done {
    if app.store.read(|_, s| s.state != "ready") {
        return Err(anyhow::anyhow!("the scanner is not ready").into());
    }
    app.control.scan_now();
    OK
}

async fn pdf(State(app): State<App>, Path(id): Path<String>) -> Result<Response, Error> {
    let doc = app
        .store
        .read(|d, _| d.documents.iter().find(|d| d.id == id).cloned())
        .ok_or_else(|| Error(StatusCode::NOT_FOUND, anyhow::anyhow!("no such document")))?;
    let bytes = app.store.pdf(&doc)?;
    let head = [
        (header::CONTENT_TYPE, "application/pdf".to_string()),
        (
            header::CONTENT_DISPOSITION,
            format!("inline; filename=\"{}.pdf\"", doc.id),
        ),
        (header::CACHE_CONTROL, "no-store".to_string()),
    ];
    Ok((head, bytes).into_response())
}

async fn page(State(app): State<App>, Path(id): Path<String>) -> Response {
    let file = app.store.page_file(&id);
    image(&app, &id, file)
}

async fn thumb(State(app): State<App>, Path(id): Path<String>) -> Response {
    let file = app.store.thumb_file(&id);
    image(&app, &id, file)
}

fn image(app: &App, id: &str, file: std::path::PathBuf) -> Response {
    if !app.store.has_page(id) {
        return StatusCode::NOT_FOUND.into_response();
    }
    match std::fs::read(file) {
        Ok(b) => {
            let mut h = HeaderMap::new();
            h.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/jpeg"));
            h.insert(
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, max-age=31536000, immutable"),
            );
            (h, b).into_response()
        }
        Err(e) => {
            log::error!("page {id}: {e}");
            StatusCode::NOT_FOUND.into_response()
        }
    }
}
