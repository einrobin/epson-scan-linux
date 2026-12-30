//! Uploads documents to paperless-ngx and follows them until they are stored there.

use crate::store::{Document, Status, Store, now_ms};
use anyhow::{Context, Result, anyhow};
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};
use ureq::Agent;

/// Give up asking what became of an upload after this time.
const CONFIRM_MS: u64 = 60 * 60 * 1000;

pub struct Paperless {
    pub url: String,
    token: String,
    agent: Agent,
}

enum Upload {
    /// Paperless accepted the file; id of its consume task.
    Accepted(String),
    /// Nothing was sent, so trying again is safe.
    Unreachable(anyhow::Error),
}

#[derive(Debug, PartialEq)]
enum Task {
    Pending,
    Stored(Option<u64>),
    Failed(String),
    /// The token may upload but not see tasks.
    Hidden,
}

impl Paperless {
    pub fn new(url: &str, token: &str) -> Self {
        let agent = Agent::config_builder()
            .timeout_connect(Some(Duration::from_secs(10)))
            .timeout_global(Some(Duration::from_secs(300)))
            .http_status_as_error(false)
            // a redirect would mean a wrong URL, and must not carry the token elsewhere
            .max_redirects(0)
            .build()
            .into();
        Paperless {
            url: url.trim_end_matches('/').to_string(),
            token: token.trim().to_string(),
            agent,
        }
    }

    pub fn configured(&self) -> bool {
        !self.url.is_empty() && !self.token.is_empty()
    }

    fn auth(&self) -> String {
        format!("Token {}", self.token)
    }

    fn upload(&self, title: &str, file: &str, pdf: &[u8]) -> Result<Upload> {
        let boundary = format!("es60w-{:x}-{:x}", now_ms(), pdf.len());
        let mut body = Vec::with_capacity(pdf.len() + 1024);
        // A line break in the title would end the form field early.
        let title: String = title
            .chars()
            .map(|c| if c.is_control() { ' ' } else { c })
            .collect();
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"title\"\r\n\r\n{title}\r\n\
                 --{boundary}\r\nContent-Disposition: form-data; name=\"document\"; filename=\"{file}\"\r\n\
                 Content-Type: application/pdf\r\n\r\n"
            )
            .as_bytes(),
        );
        body.extend_from_slice(pdf);
        body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
        let sent = self
            .agent
            .post(format!("{}/api/documents/post_document/", self.url))
            .header("Authorization", self.auth())
            .header("Accept", "application/json")
            .header(
                "Content-Type",
                format!("multipart/form-data; boundary={boundary}"),
            )
            .send(&body[..]);
        let mut r = match sent {
            Ok(r) => r,
            Err(e) if never_connected(&e) => return Ok(Upload::Unreachable(e.into())),
            Err(e) => {
                return Err(e).context(
                    "The connection broke during the upload. Check in paperless before sending it again",
                );
            }
        };
        let status = r.status().as_u16();
        let text = r.body_mut().read_to_string().unwrap_or_default();
        match status {
            200..=299 => Ok(Upload::Accepted(text.trim().trim_matches('"').to_string())),
            401 | 403 => Err(anyhow!("paperless rejected the API token (HTTP {status})")),
            _ => Err(anyhow!(
                "paperless answered HTTP {status}: {}",
                short(&text)
            )),
        }
    }

    fn task(&self, id: &str) -> Result<Task> {
        let mut r = self
            .agent
            .get(format!("{}/api/tasks/", self.url))
            .query("task_id", id)
            .header("Authorization", self.auth())
            .header("Accept", "application/json")
            .call()?;
        match r.status().as_u16() {
            200 => {}
            401 | 403 | 404 => return Ok(Task::Hidden),
            s => return Err(anyhow!("HTTP {s}")),
        }
        let text = r.body_mut().read_to_string()?;
        Ok(parse_task(&serde_json::from_str(&text)?))
    }
}

fn never_connected(e: &ureq::Error) -> bool {
    use std::io::ErrorKind::*;
    match e {
        ureq::Error::HostNotFound | ureq::Error::ConnectionFailed => true,
        ureq::Error::Timeout(t) => matches!(t, ureq::Timeout::Connect | ureq::Timeout::Resolve),
        ureq::Error::Io(e) => matches!(
            e.kind(),
            ConnectionRefused | HostUnreachable | NetworkUnreachable
        ),
        _ => false,
    }
}

fn parse_task(v: &Value) -> Task {
    let list = v.get("results").unwrap_or(v);
    let Some(t) = list.get(0) else {
        return Task::Pending;
    };
    let text = t["result"].as_str().unwrap_or_default();
    match t["status"].as_str().unwrap_or_default() {
        "SUCCESS" => {
            let id = &t["related_document"];
            Task::Stored(
                id.as_u64()
                    .or_else(|| id.as_str().and_then(|s| s.parse().ok())),
            )
        }
        "FAILURE" | "REVOKED" => Task::Failed(short(text)),
        _ => Task::Pending,
    }
}

fn short(s: &str) -> String {
    let s = s.trim();
    let mut out: String = s.chars().take(300).collect();
    if out.len() < s.len() {
        out.push('…');
    }
    if out.is_empty() {
        out.push_str("no details");
    }
    out
}

/// Title in paperless for documents without one.
fn default_title(doc: &Document) -> String {
    let at = doc.pages.iter().map(|p| p.scanned_at).min().unwrap_or(0);
    let local = jiff::Timestamp::from_millisecond(at as i64)
        .unwrap_or_default()
        .to_zoned(jiff::tz::TimeZone::system());
    format!("Scan {}", local.strftime("%Y-%m-%d %H:%M"))
}

/// One document at a time, so paperless never gets the same file twice.
pub fn run(store: Arc<Store>, paperless: Arc<Paperless>) {
    let mut cleaned: Option<Instant> = None;
    let mut retry_at = Instant::now();
    loop {
        if cleaned.is_none_or(|t| t.elapsed() > Duration::from_secs(3600)) {
            cleaned = Some(Instant::now());
            if let Err(e) = store.clean_up() {
                log::error!("cleaning up: {e:#}");
            }
        }
        if paperless.configured()
            && let Err(e) = step(&store, &paperless, &mut retry_at)
        {
            log::error!("{e:#}");
            std::thread::sleep(Duration::from_secs(10));
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

fn step(store: &Store, paperless: &Paperless, retry_at: &mut Instant) -> Result<()> {
    if store.read(|d, _| d.clone().queue_due()) {
        store.edit(|d| Ok(d.queue_due()))?;
    }
    if Instant::now() >= *retry_at {
        let next = store.read(|d, _| {
            // oldest first
            let mut it = d.documents.iter().rev();
            it.find(|d| d.status == Status::Queued)
                .map(|d| d.id.clone())
        });
        if let Some(id) = next {
            send(store, paperless, &id, retry_at)?;
        }
    }
    let waiting: Vec<Document> = store.read(|d, _| {
        d.documents
            .iter()
            .filter(|d| d.status == Status::Processing)
            .cloned()
            .collect()
    });
    for doc in &waiting {
        follow(store, paperless, doc)?;
    }
    if !waiting.is_empty() {
        std::thread::sleep(Duration::from_secs(2));
    }
    Ok(())
}

fn send(store: &Store, paperless: &Paperless, id: &str, retry_at: &mut Instant) -> Result<()> {
    // Nothing to do if the user took it back in the meantime.
    let doc = store.edit(|d| {
        let doc = d.doc(id)?;
        if doc.status != Status::Queued {
            return Ok(None);
        }
        doc.status = Status::Uploading;
        Ok(Some(doc.clone()))
    })?;
    let Some(doc) = doc else { return Ok(()) };
    let title = match doc.title.trim() {
        "" => default_title(&doc),
        t => t.to_string(),
    };
    let result = store
        .pdf(&doc)
        .and_then(|pdf| paperless.upload(&title, &format!("{id}.pdf"), &pdf));
    store.edit(|d| {
        let doc = d.doc(id)?;
        doc.changed_at = now_ms();
        match &result {
            Ok(Upload::Accepted(task)) => {
                log::info!("{id} uploaded, task {task}");
                doc.status = Status::Processing;
                doc.task_id = Some(task.clone());
                doc.message = None;
            }
            Ok(Upload::Unreachable(e)) => {
                log::warn!("paperless is unreachable: {e:#}");
                doc.status = Status::Queued;
                doc.message = Some(format!("paperless is unreachable, trying again ({e:#})"));
            }
            Err(e) => {
                log::warn!("uploading {id}: {e:#}");
                doc.status = Status::Draft;
                doc.touched = true;
                doc.message = Some(format!("{e:#}"));
            }
        }
        Ok(())
    })?;
    if matches!(result, Ok(Upload::Unreachable(_))) {
        *retry_at = Instant::now() + Duration::from_secs(30);
    }
    Ok(())
}

fn follow(store: &Store, paperless: &Paperless, doc: &Document) -> Result<()> {
    let state = match paperless.task(doc.task_id.as_deref().unwrap_or_default()) {
        Ok(s) => s,
        Err(e) => {
            log::warn!("asking paperless about {}: {e:#}", doc.id);
            Task::Pending
        }
    };
    let (status, message, paperless_id) = match state {
        Task::Pending if now_ms() < doc.changed_at + CONFIRM_MS => return Ok(()),
        Task::Pending | Task::Hidden => (
            Status::Sent,
            Some("Uploaded, but paperless did not say whether it was stored.".to_string()),
            None,
        ),
        Task::Stored(id) => (Status::Sent, None, id),
        Task::Failed(e) => (
            Status::Draft,
            Some(format!("paperless did not store it: {e}")),
            None,
        ),
    };
    store.edit(|d| {
        let doc = d.doc(&doc.id)?;
        doc.status = status;
        doc.message = message;
        doc.paperless_id = paperless_id;
        doc.task_id = None;
        doc.touched = true;
        doc.sent_at = (status == Status::Sent).then(now_ms);
        if status == Status::Sent && doc.title.trim().is_empty() {
            // the pages, and with them the date, may be deleted before the entry
            doc.title = default_title(doc);
        }
        Ok(())
    })?;
    store.clean_up()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn task_states() {
        assert_eq!(parse_task(&json!([])), Task::Pending);
        assert_eq!(parse_task(&json!([{"status": "STARTED"}])), Task::Pending);
        assert_eq!(
            parse_task(&json!([{"status": "SUCCESS", "related_document": "42"}])),
            Task::Stored(Some(42))
        );
        assert_eq!(
            parse_task(&json!({"results": [{"status": "SUCCESS", "related_document": 7}]})),
            Task::Stored(Some(7))
        );
        assert_eq!(
            parse_task(&json!([{"status": "FAILURE", "result": "It is a duplicate"}])),
            Task::Failed("It is a duplicate".into())
        );
    }
}
