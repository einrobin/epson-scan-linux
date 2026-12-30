//! Scanned pages and how they are arranged into documents.
//!
//! `state.json` holds the arrangement, `pages/` and `thumbs/` the JPEG files. Page files never
//! change after the scan: rotation and order live only in the state.

use anyhow::{Context, Result, bail};
use es60w::output::{JpegPage, Page as ScannedPage, pdf_bytes};
use es60w::scanner::{ColorMode, PaperSize};
use image::GenericImageView;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::watch;

const TRASH_DAYS: u64 = 7;
const HOUR_MS: u64 = 3600 * 1000;
const DAY_MS: u64 = 24 * HOUR_MS;

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Trigger {
    /// The button on the scanner starts the scan.
    Button,
    /// Scan as soon as a sheet is inserted.
    Paper,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Color {
    #[serde(rename = "color")]
    Full,
    Gray,
    Bw,
}

impl From<Color> for ColorMode {
    fn from(c: Color) -> Self {
        match c {
            Color::Full => ColorMode::Color,
            Color::Gray => ColorMode::Gray,
            Color::Bw => ColorMode::Bw,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Settings {
    pub trigger: Trigger,
    pub resolution: u32,
    pub color: Color,
    pub paper: String,
    /// Upload untouched documents by themselves after this many minutes; 0 = never.
    pub auto_upload_minutes: u32,
    /// Keep the scans of uploaded documents this long; 0 = delete them once paperless has them.
    pub keep_sent_days: u32,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            trigger: Trigger::Button,
            resolution: 300,
            color: Color::Full,
            paper: "auto".into(),
            auto_upload_minutes: 0,
            keep_sent_days: 30,
        }
    }
}

impl Settings {
    pub fn check(&self) -> Result<()> {
        if ![200, 300, 400, 600].contains(&self.resolution) {
            bail!("resolution must be 200, 300, 400 or 600 dpi");
        }
        PaperSize::parse(&self.paper)?;
        if self.auto_upload_minutes > 7 * 24 * 60 || self.keep_sent_days > 3650 {
            bail!("time is too long");
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Page {
    pub id: String,
    pub width: u32,
    pub height: u32,
    pub dpi: u32,
    pub gray: bool,
    pub rotation: u16,
    pub scanned_at: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    /// Can be edited.
    Draft,
    /// Waits for the uploader.
    Queued,
    Uploading,
    /// Accepted by paperless, which is still consuming it.
    Processing,
    /// Stored in paperless.
    Sent,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Document {
    pub id: String,
    #[serde(default)]
    pub title: String,
    pub pages: Vec<Page>,
    pub status: Status,
    /// Why the last upload failed, or a note about it.
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub changed_at: u64,
    /// Someone worked on it, so it is not uploaded automatically any more.
    #[serde(default)]
    pub touched: bool,
    #[serde(default)]
    pub task_id: Option<String>,
    /// Id of the document in paperless.
    #[serde(default)]
    pub paperless_id: Option<u64>,
    #[serde(default)]
    pub sent_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Trashed {
    pub page: Page,
    pub document: String,
    pub deleted_at: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Data {
    pub settings: Settings,
    pub paused: bool,
    /// Where the scanner was found last.
    pub last_host: Option<String>,
    /// New sheets go into this document instead of a new one.
    pub collect: Option<String>,
    /// Newest first.
    pub documents: Vec<Document>,
    pub trash: Vec<Trashed>,
    last_id: u64,
}

impl Data {
    /// Sortable by creation time and never reused, so browsers may cache page images forever.
    fn new_id(&mut self, prefix: char) -> String {
        self.last_id = now_ms().max(self.last_id + 1);
        format!("{prefix}{}", self.last_id)
    }

    fn new_document(&mut self, pages: Vec<Page>, at: usize, touched: bool) -> String {
        let id = self.new_id('d');
        let doc = Document {
            id: id.clone(),
            title: String::new(),
            pages,
            status: Status::Draft,
            message: None,
            changed_at: now_ms(),
            touched,
            task_id: None,
            paperless_id: None,
            sent_at: None,
        };
        self.documents.insert(at.min(self.documents.len()), doc);
        id
    }

    pub fn doc(&mut self, id: &str) -> Result<&mut Document> {
        self.documents
            .iter_mut()
            .find(|d| d.id == id)
            .context("this document no longer exists")
    }

    pub fn draft(&mut self, id: &str) -> Result<&mut Document> {
        let d = self.doc(id)?;
        if d.status != Status::Draft {
            bail!("this document is already on its way to paperless");
        }
        Ok(d)
    }

    fn drop_empty(&mut self) {
        self.documents
            .retain(|d| d.status != Status::Draft || !d.pages.is_empty());
        if let Some(c) = &self.collect
            && !self
                .documents
                .iter()
                .any(|d| &d.id == c && d.status == Status::Draft)
        {
            self.collect = None;
        }
    }

    /// Take pages out of their drafts, in the order of `ids`. Fails without changing anything.
    /// Also returns the position of the first document they came from.
    fn take_pages(&mut self, ids: &[String]) -> Result<(Vec<(Page, String)>, usize)> {
        let mut at = Vec::new();
        for id in ids {
            let found = self.documents.iter().enumerate().find_map(|(d, doc)| {
                let p = doc.pages.iter().position(|p| &p.id == id)?;
                (doc.status == Status::Draft).then_some((d, p))
            });
            let pos = found.context("a page was already moved, deleted or uploaded")?;
            if at.contains(&pos) {
                bail!("a page is listed twice");
            }
            at.push(pos);
        }
        let first = at.iter().map(|p| p.0).min().context("no pages selected")?;
        let taken = at
            .iter()
            .map(|&(d, p)| {
                (
                    self.documents[d].pages[p].clone(),
                    self.documents[d].id.clone(),
                )
            })
            .collect();
        for d in &mut self.documents {
            let before = d.pages.len();
            d.pages.retain(|p| !ids.contains(&p.id));
            if d.pages.len() != before {
                d.touched = true;
                d.changed_at = now_ms();
            }
        }
        Ok((taken, first))
    }

    /// Move pages into `to` (before the page `before`, else at the end), or into a new document.
    pub fn move_pages(
        &mut self,
        ids: &[String],
        to: Option<&str>,
        before: Option<&str>,
    ) -> Result<()> {
        if let Some(t) = to {
            self.draft(t)?;
        }
        if before.is_some_and(|b| ids.iter().any(|i| i == b)) {
            bail!("cannot place pages before themselves");
        }
        let (pages, first) = self.take_pages(ids)?;
        let pages: Vec<Page> = pages.into_iter().map(|p| p.0).collect();
        match to {
            Some(t) => {
                let d = self.draft(t)?;
                let i = before
                    .and_then(|b| d.pages.iter().position(|p| p.id == b))
                    .unwrap_or(d.pages.len());
                d.pages.splice(i..i, pages);
                d.touched = true;
                d.changed_at = now_ms();
            }
            None => {
                self.new_document(pages, first + 1, true);
            }
        }
        self.drop_empty();
        Ok(())
    }

    /// Give every page its own document.
    pub fn separate(&mut self, ids: &[String]) -> Result<()> {
        let (pages, first) = self.take_pages(ids)?;
        for (i, (p, _)) in pages.into_iter().enumerate() {
            self.new_document(vec![p], first + 1 + i, true);
        }
        self.drop_empty();
        Ok(())
    }

    pub fn delete_pages(&mut self, ids: &[String]) -> Result<()> {
        let (pages, _) = self.take_pages(ids)?;
        let deleted_at = now_ms();
        self.trash
            .extend(pages.into_iter().map(|(page, document)| Trashed {
                page,
                document,
                deleted_at,
            }));
        self.drop_empty();
        Ok(())
    }

    /// Undo a deletion: back into the old document if it is still a draft, else into a new one.
    pub fn restore_pages(&mut self, ids: &[String]) -> Result<()> {
        let (back, keep): (Vec<_>, Vec<_>) = std::mem::take(&mut self.trash)
            .into_iter()
            .partition(|t| ids.contains(&t.page.id));
        self.trash = keep;
        if back.is_empty() {
            bail!("these pages were already removed for good");
        }
        // Pages of a document that is gone end up together again.
        let mut replaced: Vec<(String, String)> = Vec::new();
        for t in back {
            let id = replaced
                .iter()
                .find(|r| r.0 == t.document)
                .map_or(t.document.clone(), |r| r.1.clone());
            if let Ok(d) = self.draft(&id) {
                let i = d
                    .pages
                    .iter()
                    .position(|p| p.id > t.page.id)
                    .unwrap_or(d.pages.len());
                d.pages.insert(i, t.page);
                d.changed_at = now_ms();
            } else {
                let new = self.new_document(vec![t.page], 0, true);
                replaced.push((t.document, new));
            }
        }
        Ok(())
    }

    pub fn queue(&mut self, id: &str) -> Result<()> {
        let d = self.draft(id)?;
        d.status = Status::Queued;
        d.message = None;
        self.drop_empty();
        Ok(())
    }

    /// Make a sent or still waiting document editable again.
    pub fn reopen(&mut self, id: &str) -> Result<()> {
        let d = self.doc(id)?;
        if !matches!(d.status, Status::Sent | Status::Queued) {
            bail!("this document is being uploaded");
        }
        if d.pages.is_empty() {
            bail!("the scans of this document were already deleted here");
        }
        d.status = Status::Draft;
        d.message = None;
        d.task_id = None;
        d.paperless_id = None;
        d.sent_at = None;
        d.touched = true;
        d.changed_at = now_ms();
        Ok(())
    }

    /// Queue the drafts nobody touched for a while.
    pub fn queue_due(&mut self) -> bool {
        let minutes = self.settings.auto_upload_minutes as u64;
        if minutes == 0 {
            return false;
        }
        let limit = now_ms().saturating_sub(minutes * 60_000);
        let mut any = false;
        for d in &mut self.documents {
            if d.status == Status::Draft
                && !d.touched
                && d.changed_at <= limit
                && self.collect.as_ref() != Some(&d.id)
            {
                d.status = Status::Queued;
                any = true;
            }
        }
        any
    }

    /// Forget old uploads and deleted pages. Returns the pages whose files can go.
    fn expire(&mut self) -> Vec<String> {
        let now = now_ms();
        let days = self.settings.keep_sent_days as u64;
        let mut gone = Vec::new();
        if days == 0 {
            // Only the entry stays for a day. Without a confirmation the pages do as well.
            for d in &mut self.documents {
                if d.status == Status::Sent && d.message.is_none() {
                    gone.extend(d.pages.drain(..).map(|p| p.id));
                }
            }
        }
        let keep = days.max(1) * DAY_MS;
        let trash = if days == 0 {
            HOUR_MS
        } else {
            TRASH_DAYS * DAY_MS
        };
        self.documents.retain(|d| {
            let old = d.status == Status::Sent && d.sent_at.is_some_and(|t| t + keep <= now);
            if old {
                gone.extend(d.pages.iter().map(|p| p.id.clone()));
            }
            !old
        });
        self.trash.retain(|t| {
            let old = t.deleted_at + trash <= now;
            if old {
                gone.push(t.page.id.clone());
            }
            !old
        });
        gone
    }
}

/// What the scanner is doing right now (not saved).
#[derive(Debug, Clone, Default, Serialize)]
pub struct ScannerStatus {
    /// searching, busy (used by another computer), ready, insert, scanning or paused
    pub state: &'static str,
    pub host: Option<String>,
    /// KiB received of the current sheet.
    pub received: usize,
    /// Last problem, until the next successful scan.
    pub error: Option<String>,
}

struct Inner {
    data: Data,
    scanner: ScannerStatus,
}

pub struct Store {
    dir: PathBuf,
    inner: Mutex<Inner>,
    version: watch::Sender<u64>,
}

impl Store {
    /// `defaults` are the settings until they are changed on the page.
    pub fn open(dir: &Path, defaults: Settings) -> Result<Self> {
        for d in ["pages", "thumbs"] {
            std::fs::create_dir_all(dir.join(d))
                .with_context(|| format!("creating {}", dir.join(d).display()))?;
        }
        let file = dir.join("state.json");
        let mut data: Data = match std::fs::read(&file) {
            // Never start over with an empty state when the old one is unreadable.
            Ok(b) => serde_json::from_slice(&b)
                .with_context(|| format!("{} is damaged", file.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Data {
                settings: defaults,
                ..Default::default()
            },
            Err(e) => return Err(e).with_context(|| format!("reading {}", file.display())),
        };
        for d in &mut data.documents {
            if d.status == Status::Uploading {
                d.status = Status::Draft;
                d.touched = true;
                d.message = Some(
                    "The upload was interrupted. Check in paperless before sending it again."
                        .into(),
                );
            }
        }
        let store = Store {
            dir: dir.to_path_buf(),
            inner: Mutex::new(Inner {
                data,
                scanner: ScannerStatus {
                    state: "searching",
                    ..Default::default()
                },
            }),
            version: watch::Sender::new(now_ms()),
        };
        store.save(&store.lock().data)?;
        Ok(store)
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, data: &Data) -> Result<()> {
        write_file(&self.dir.join("state.json"), &serde_json::to_vec(data)?)
    }

    fn bump(&self) {
        self.version.send_modify(|v| *v += 1);
    }

    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.version.subscribe()
    }

    pub fn read<R>(&self, f: impl FnOnce(&Data, &ScannerStatus) -> R) -> R {
        let g = self.lock();
        f(&g.data, &g.scanner)
    }

    /// Change the state; it is only kept if `f` succeeds and it could be written to disk.
    pub fn edit<R>(&self, f: impl FnOnce(&mut Data) -> Result<R>) -> Result<R> {
        let mut g = self.lock();
        let mut data = g.data.clone();
        let r = f(&mut data)?;
        self.save(&data)?;
        g.data = data;
        drop(g);
        self.bump();
        Ok(r)
    }

    pub fn scanner(&self, f: impl FnOnce(&mut ScannerStatus)) {
        f(&mut self.lock().scanner);
        self.bump();
    }

    pub fn page_file(&self, id: &str) -> PathBuf {
        self.dir.join("pages").join(format!("{id}.jpg"))
    }

    pub fn thumb_file(&self, id: &str) -> PathBuf {
        self.dir.join("thumbs").join(format!("{id}.jpg"))
    }

    /// Whether this page exists (ids from requests must be checked before touching files).
    pub fn has_page(&self, id: &str) -> bool {
        self.read(|d, _| {
            d.documents
                .iter()
                .flat_map(|d| &d.pages)
                .chain(d.trash.iter().map(|t| &t.page))
                .any(|p| p.id == id)
        })
    }

    /// Store a freshly scanned page: into the collecting document, else into a new one.
    pub fn add_page(&self, scanned: ScannedPage) -> Result<()> {
        let id = self.edit(|d| Ok(d.new_id('p')))?;
        let (w, h) = scanned.image.dimensions();
        let full = JpegPage::encode(&scanned, 90)?;
        let scale = (560.0 / w.max(h) as f64).min(1.0);
        let size = |v: u32| ((v as f64 * scale) as u32).max(1);
        let thumb = JpegPage::encode(
            &ScannedPage {
                image: scanned.image.thumbnail_exact(size(w), size(h)),
                dpi: scanned.dpi,
            },
            80,
        )?;
        write_file(&self.page_file(&id), &full.jpeg)?;
        write_file(&self.thumb_file(&id), &thumb.jpeg)?;
        self.edit(|d| {
            let page = Page {
                id,
                width: w,
                height: h,
                dpi: scanned.dpi,
                gray: full.gray,
                rotation: 0,
                scanned_at: now_ms(),
            };
            match d.collect.clone() {
                Some(c) if d.draft(&c).is_ok() => {
                    let doc = d.draft(&c)?;
                    doc.pages.push(page);
                    doc.changed_at = now_ms();
                }
                _ => {
                    d.new_document(vec![page], 0, false);
                }
            }
            Ok(())
        })
    }

    pub fn pdf(&self, doc: &Document) -> Result<Vec<u8>> {
        let pages = doc
            .pages
            .iter()
            .map(|p| {
                let f = self.page_file(&p.id);
                Ok(JpegPage {
                    jpeg: std::fs::read(&f).with_context(|| format!("reading {}", f.display()))?,
                    width: p.width,
                    height: p.height,
                    gray: p.gray,
                    dpi: p.dpi,
                    rotation: p.rotation,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(pdf_bytes(&pages))
    }

    /// Remove expired documents and their files.
    pub fn clean_up(&self) -> Result<()> {
        if self.read(|d, _| d.clone().expire().is_empty()) {
            return Ok(());
        }
        for id in self.edit(|d| Ok(d.expire()))? {
            let _ = std::fs::remove_file(self.page_file(&id));
            let _ = std::fs::remove_file(self.thumb_file(&id));
        }
        Ok(())
    }
}

/// Replace a file so that a crash leaves either the old or the new one.
fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let write = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    };
    write().with_context(|| format!("writing {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn data(docs: &[&[&str]]) -> Data {
        let mut d = Data::default();
        for pages in docs.iter().rev() {
            let pages = pages
                .iter()
                .map(|id| Page {
                    id: id.to_string(),
                    width: 10,
                    height: 10,
                    dpi: 300,
                    gray: false,
                    rotation: 0,
                    scanned_at: 0,
                })
                .collect();
            d.new_document(pages, 0, false);
        }
        d
    }

    fn layout(d: &Data) -> Vec<String> {
        d.documents
            .iter()
            .map(|d| {
                let ids: Vec<&str> = d.pages.iter().map(|p| p.id.as_str()).collect();
                ids.join(" ")
            })
            .collect()
    }

    fn ids(s: &str) -> Vec<String> {
        s.split(' ').map(String::from).collect()
    }

    #[test]
    fn combine_and_split() {
        let mut d = data(&[&["c"], &["b"], &["a"]]);
        d.move_pages(&ids("a b c"), None, None).unwrap();
        assert_eq!(layout(&d), ["a b c"]);
        d.move_pages(&ids("b c"), None, None).unwrap();
        assert_eq!(layout(&d), ["a", "b c"]);
        d.separate(&ids("b c")).unwrap();
        assert_eq!(layout(&d), ["a", "b", "c"]);
    }

    #[test]
    fn move_to_position() {
        let mut d = data(&[&["a", "b", "c"], &["x"]]);
        let first = d.documents[0].id.clone();
        d.move_pages(&ids("x"), Some(&first), Some("b")).unwrap();
        assert_eq!(layout(&d), ["a x b c"]);
        d.move_pages(&ids("c"), Some(&first), Some("a")).unwrap();
        assert_eq!(layout(&d), ["c a x b"]);
        assert!(d.move_pages(&ids("a"), Some(&first), Some("a")).is_err());
    }

    #[test]
    fn delete_and_undo() {
        let mut d = data(&[&["a", "b", "c"], &["x", "y"]]);
        d.delete_pages(&ids("b x y")).unwrap();
        assert_eq!(layout(&d), ["a c"]);
        d.restore_pages(&ids("b x y")).unwrap();
        assert_eq!(layout(&d), ["x y", "a b c"]);
        assert!(d.trash.is_empty());
    }

    #[test]
    fn uploaded_pages_are_fixed() {
        let mut d = data(&[&["a"], &["b"]]);
        let id = d.documents[0].id.clone();
        d.collect = Some(id.clone());
        d.queue(&id).unwrap();
        assert_eq!(d.collect, None);
        assert!(d.move_pages(&ids("b a"), None, None).is_err());
        assert!(d.delete_pages(&ids("a")).is_err());
        assert_eq!(layout(&d), ["a", "b"]);
    }

    #[test]
    fn automatic_upload_leaves_touched_documents() {
        let mut d = data(&[&["a"], &["b"], &["c"], &["n"]]);
        assert!(!d.queue_due());
        d.settings.auto_upload_minutes = 5;
        for doc in &mut d.documents[..3] {
            doc.changed_at -= 6 * 60_000;
        }
        d.documents[1].touched = true;
        d.collect = Some(d.documents[2].id.clone());
        assert!(d.queue_due());
        let queued: Vec<bool> = d
            .documents
            .iter()
            .map(|d| d.status == Status::Queued)
            .collect();
        assert_eq!(queued, [true, false, false, false]);
    }

    #[test]
    fn stored_documents_are_deleted_at_once() {
        let mut d = data(&[&["a", "b"], &["c"], &["x"]]);
        d.settings.keep_sent_days = 0;
        for doc in &mut d.documents[..2] {
            doc.status = Status::Sent;
            doc.sent_at = Some(now_ms());
        }
        d.documents[1].message = Some("not confirmed".into());
        assert_eq!(d.expire(), ids("a b"));
        assert_eq!(layout(&d), ["", "c", "x"]);
        let id = d.documents[0].id.clone();
        assert!(d.reopen(&id).is_err());
    }

    #[test]
    fn unreadable_state_is_not_overwritten() {
        let dir = std::env::temp_dir().join(format!("es60w-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("state.json"), "{broken").unwrap();
        assert!(Store::open(&dir, Settings::default()).is_err());
        assert_eq!(
            std::fs::read_to_string(dir.join("state.json")).unwrap(),
            "{broken"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
