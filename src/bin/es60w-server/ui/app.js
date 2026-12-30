"use strict";
const $ = (id) => document.getElementById(id);

let state = null;
let shown = "";              // documents as last drawn
const selected = new Set();  // page ids
let dragged = null;          // page ids being dragged
let view = null;             // page id in the viewer
let allSent = false;

// ---------------------------------------------------------------- helpers

function el(tag, props = {}, ...children) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(props)) {
    if (k.startsWith("on")) e.addEventListener(k.slice(2), v);
    else if (k === "class") e.className = v;
    else if (k in e) e[k] = v;
    else e.setAttribute(k, v);
  }
  e.append(...children.filter((c) => c != null));
  return e;
}

async function api(method, path, body) {
  try {
    const r = await fetch("api/" + path, {
      method,
      headers: body === undefined ? {} : { "Content-Type": "application/json" },
      body: body === undefined ? undefined : JSON.stringify(body),
    });
    if (r.ok) return true;
    const e = await r.json().catch(() => ({}));
    toast(e.error || `Something went wrong (HTTP ${r.status})`);
  } catch {
    toast("No connection to the server, nothing was changed");
  }
  return false;
}

let toastTimer;
function toast(text, undo) {
  $("toast-text").textContent = text;
  $("toast-undo").hidden = !undo;
  $("toast-undo").onclick = () => { $("toast").hidden = true; undo(); };
  $("toast").hidden = false;
  // inside an open dialog, otherwise the toast would be behind it
  (document.querySelector("dialog[open]") || document.body).append($("toast"));
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => { $("toast").hidden = true; }, undo ? 10000 : 6000);
}

const plural = (n, word) => `${n} ${word}${n === 1 ? "" : "s"}`;
const when = (ms) => new Date(ms).toLocaleString([], { day: "numeric", month: "short", hour: "2-digit", minute: "2-digit" });
const name = (d) => d.title || `Scan ${when(Math.min(...d.pages.map((p) => p.scanned_at)))}`;
const drafts = () => state.documents.filter((d) => d.status === "draft");
const draftPages = () => drafts().flatMap((d) => d.pages);

/** Size `box` around the rotated page and turn the image inside it. */
function fit(img, page, maxW, maxH) {
  const turned = page.rotation % 180 !== 0;
  const w = turned ? page.height : page.width, h = turned ? page.width : page.height;
  const k = Math.min(maxW / w, maxH / h);
  img.style.width = page.width * k + "px";
  img.style.height = page.height * k + "px";
  img.style.maxWidth = "none";
  img.style.transform = `translate(-50%, -50%) rotate(${page.rotation}deg)`;
  return [w * k, h * k];
}

// ---------------------------------------------------------------- actions

const move = (pages, to, before) => api("POST", "pages/move", { pages, to: to ?? null, before: before ?? null });
const rotate = (pages, turns) => api("POST", "pages/rotate", { pages, turns });

async function remove(pages) {
  if (await api("POST", "pages/delete", { pages })) {
    pages.forEach((p) => selected.delete(p));
    toast(`${plural(pages.length, "page")} deleted`, () => api("POST", "pages/restore", { pages }));
    return true;
  }
  return false;
}

async function upload(docs) {
  // a title that is still being typed is saved on blur; wait for that
  if (document.activeElement instanceof HTMLInputElement) document.activeElement.blur();
  await saving;
  await api("POST", "upload", { documents: docs.map((d) => d.id) });
}

// ---------------------------------------------------------------- drawing

const SCANNER = {
  searching: ["Scanner is off", "Switch it on, it connects by itself."],
  busy: ["Scanner in use", "Another computer is connected to it."],
  paused: ["Paused", "Other computers can use the scanner."],
  insert: ["Insert a sheet", ""],
  scanning: ["Scanning…", ""],
};

function drawHeader() {
  const s = state.scanner, on = s.state === "ready", button = state.settings.trigger === "button" && !state.usb;
  let [title, hint] = SCANNER[s.state] || ["Scanner ready",
    button ? "Insert a sheet and press its button." : "Insert a sheet."];
  if (s.state === "scanning" && s.received) hint = `${(s.received / 1024).toFixed(1)} MB`;
  if (s.state === "searching" && state.usb) [title, hint] = ["Scanner not found", "Switch it on and check the USB cable."];
  $("scanner").dataset.state = s.state;
  $("scanner-state").textContent = title;
  $("scanner-hint").textContent = hint;
  $("scan-now").hidden = !on || !button;
  $("pause").textContent = state.paused ? "Resume" : "Pause";
  $("scanner-error").textContent = s.error || "";
  $("scanner-error").hidden = !s.error;
  $("paperless-missing").hidden = state.paperless.configured;
  $("empty-hint").textContent = on ? hint : `${title}. ${hint}`;
}

function drawPage(doc, page, editable) {
  const img = el("img", { src: `thumbs/${page.id}`, alt: "", loading: "lazy", draggable: false });
  const paper = el("span", { class: "paper" }, img);
  const [w, h] = fit(img, page, 240, innerWidth <= 640 ? 160 : 194);
  paper.style.width = w + "px";
  paper.style.height = h + "px";
  const nr = doc.pages.indexOf(page) + 1;
  const sheet = el("button", {
    class: "sheet", disabled: !editable, "aria-label": `Page ${nr} of ${name(doc)}`,
    "aria-pressed": String(selected.has(page.id)),
    onclick: () => { selected.has(page.id) ? selected.delete(page.id) : selected.add(page.id); drawSelection(); },
    ondblclick: () => openViewer(page.id),
  }, paper);
  const e = el("div", { class: "page" }, sheet,
    el("button", { class: "zoom", title: "View large", "aria-label": `View page ${nr} large`, onclick: () => openViewer(page.id) }, "⤢"));
  e.dataset.page = page.id;
  if (editable) {
    e.draggable = true;
    e.addEventListener("dragstart", (ev) => {
      dragged = selected.has(page.id) ? draftPages().map((p) => p.id).filter((id) => selected.has(id)) : [page.id];
      ev.dataTransfer.effectAllowed = "move";
      ev.dataTransfer.setData("text/plain", "");
      // changing the page during dragstart cancels the drag in Chrome
      setTimeout(() => {
        document.body.classList.add("dragging-now");
        document.querySelectorAll(".page").forEach((x) => x.classList.toggle("dragging", !!dragged?.includes(x.dataset.page)));
      });
    });
    e.addEventListener("dragend", endDrag);
  }
  return e;
}

let saving = Promise.resolve();

function drawDoc(doc, previous) {
  const editable = doc.status === "draft";
  const collecting = state.collect === doc.id;
  const title = el("input", {
    value: doc.title, placeholder: name({ ...doc, title: "" }), maxLength: 128, disabled: !editable, "aria-label": "Title",
    onkeydown: (e) => { if (e.key === "Enter") e.target.blur(); },
    onblur: (e) => {
      const v = e.target.value.trim();
      if (v !== doc.title) saving = api("PATCH", `documents/${doc.id}`, { title: v });
      saving.then(() => draw());
    },
  });
  const pages = el("div", { class: "pages" });
  doc.pages.forEach((p, i) => {
    if (i && editable) {
      pages.append(el("button", {
        class: "cut", title: "Split here", "aria-label": `Split before page ${i + 1}`,
        onclick: () => move(doc.pages.slice(i).map((x) => x.id)),
      }, el("span", {}, "✂")));
    }
    pages.append(drawPage(doc, p, editable));
  });
  const footer = el("footer", {});
  if (editable) {
    footer.append(
      el("a", { href: `api/documents/${doc.id}/pdf`, target: "_blank", rel: "noopener" }, "Preview PDF"),
      el("button", {
        class: "quiet", "aria-pressed": String(collecting), title: "The next sheets go into this PDF instead of new ones",
        onclick: () => api("PUT", "collect", { document: collecting ? null : doc.id }),
      }, collecting ? "Stop adding scans" : "Add next scans here"));
    if (previous) {
      footer.append(el("button", {
        class: "quiet", title: `Append to “${name(previous)}”`,
        onclick: () => move(doc.pages.map((p) => p.id), previous.id),
      }, "Append to older"));
    }
    footer.append(el("button", { class: "primary", disabled: !state.paperless.configured, onclick: () => upload([doc]) }, "Upload"));
  } else {
    if (doc.status === "queued") {
      footer.append(el("button", { class: "quiet", onclick: () => api("POST", `documents/${doc.id}/reopen`) }, "Take back"));
    }
    footer.append(el("span", { class: "progress" },
      { queued: "Waiting for upload…", uploading: "Uploading…", processing: "Paperless is processing…" }[doc.status]));
  }
  const e = el("article", { class: "doc" + (collecting ? " collect" : "") },
    el("header", {}, title, el("span", { class: "count" }, plural(doc.pages.length, "page"))),
    pages, doc.message ? el("p", { class: "message" }, doc.message) : null, footer);
  e.dataset.doc = doc.id;
  if (editable) dropTarget(e, doc);
  return e;
}

function drawSent() {
  const sent = state.documents.filter((d) => d.status === "sent").sort((a, b) => b.sent_at - a.sent_at);
  $("sent").hidden = !sent.length;
  $("sent-more").hidden = allSent || sent.length <= 8;
  $("sent-more").textContent = `Show all ${sent.length}`;
  $("sent-list").replaceChildren(...(allSent ? sent : sent.slice(0, 8)).map((d) => {
    // without pages: they are deleted here as soon as paperless has them
    const first = d.pages[0];
    const thumb = first && el("img", { src: `thumbs/${first.id}`, alt: "", loading: "lazy" });
    if (thumb) thumb.style.transform = `rotate(${first.rotation}deg)`;
    return el("li", {}, thumb ?? null,
      el("span", { class: "name" }, name(d), el("small", {}, `${first ? plural(d.pages.length, "page") + ", u" : "U"}ploaded ${when(d.sent_at)}`),
        d.message ? el("small", {}, d.message) : null),
      d.paperless_id ? el("a", { href: `${state.paperless.url}/documents/${d.paperless_id}/details`, target: "_blank", rel: "noopener" }, "Open in paperless") : null,
      !first ? null : el("button", { class: "quiet", title: "Edit it here and upload it as another document", onclick: () => api("POST", `documents/${d.id}/reopen`) }, "Edit again"));
  }));
}

/** Draw the documents, unless that would interrupt typing or dragging. */
function draw() {
  drawHeader();
  const now = JSON.stringify([state.documents, state.collect, state.paperless]);
  const typing = $("board").contains(document.activeElement) && document.activeElement.tagName === "INPUT";
  if (now !== shown && !dragged && !typing) {
    shown = now;
    const known = new Set(draftPages().map((p) => p.id));
    selected.forEach((id) => known.has(id) || selected.delete(id));
    const active = state.documents.filter((d) => d.status !== "sent");
    $("board").replaceChildren(...active.map((d, i) => drawDoc(d, active.slice(i + 1).find((x) => x.status === "draft"))));
    $("empty").hidden = active.length > 0;
    const n = drafts().length;
    $("upload-all").hidden = n < 2 || !state.paperless.configured;
    $("upload-all").textContent = `Upload all ${n}`;
    drawSent();
    drawSelection();
  }
  if (view) drawViewer();
}

function drawSelection() {
  document.querySelectorAll(".page").forEach((e) => {
    e.classList.toggle("selected", selected.has(e.dataset.page));
    e.firstChild.setAttribute("aria-pressed", String(selected.has(e.dataset.page)));
  });
  $("selection").hidden = !selected.size;
  if (!selected.size) return;
  $("selection-count").textContent = `${plural(selected.size, "page")} selected`;
  $("sel-combine").textContent = selected.size === 1 ? "Move to a new PDF" : "Combine into one PDF";
  $("sel-separate").hidden = selected.size < 2;
  const targets = drafts().filter((d) => !d.pages.every((p) => selected.has(p.id)));
  $("sel-move").hidden = !targets.length;
  $("sel-move").replaceChildren(el("option", { value: "" }, "Move to…"), ...targets.map((d) => el("option", { value: d.id }, name(d))));
}

/** Selected pages in the order they were scanned, whatever order the documents are in. */
function selection() {
  return draftPages().filter((p) => selected.has(p.id)).sort((a, b) => a.scanned_at - b.scanned_at);
}
/** Selected pages in the order they have on screen, for pages of a single document. */
function selectedIds() {
  const from = drafts().filter((d) => d.pages.some((p) => selected.has(p.id)));
  const pages = from.length === 1 ? from[0].pages.filter((p) => selected.has(p.id)) : selection();
  return pages.map((p) => p.id);
}
async function withSelection(f) {
  if (await f(selectedIds())) { selected.clear(); drawSelection(); }
}

// ---------------------------------------------------------------- drag and drop

function clearMarks() {
  document.querySelectorAll(".before, .after, .drop").forEach((x) => x.classList.remove("before", "after", "drop"));
}
function endDrag() {
  dragged = null;
  clearMarks();
  document.body.classList.remove("dragging-now");
  document.querySelectorAll(".dragging").forEach((x) => x.classList.remove("dragging"));
  if (state) draw();
}
function dropTarget(e, doc) {
  /** Page before which a drop at this position lands (null: at the end). */
  const place = (ev) => {
    const over = ev.target.closest(".page");
    if (!over) return { before: null };
    const r = over.getBoundingClientRect();
    const left = ev.clientX < r.left + r.width / 2;
    const i = doc.pages.findIndex((p) => p.id === over.dataset.page);
    const next = doc.pages.slice(left ? i : i + 1).find((p) => !dragged.includes(p.id));
    return { over, left, before: next ? next.id : null };
  };
  e.addEventListener("dragover", (ev) => {
    if (!dragged) return;
    ev.preventDefault();
    clearMarks();
    const { over, left } = place(ev);
    over ? over.classList.add(left ? "before" : "after") : e.classList.add("drop");
  });
  e.addEventListener("dragleave", (ev) => { if (!e.contains(ev.relatedTarget)) clearMarks(); });
  e.addEventListener("drop", (ev) => {
    if (!dragged) return;
    ev.preventDefault();
    const pages = dragged, { before } = place(ev);
    endDrag();
    selected.clear();
    drawSelection();
    move(pages, doc.id, before);
  });
}

// ---------------------------------------------------------------- viewer

function viewed() {
  for (const d of state.documents) {
    const i = d.pages.findIndex((p) => p.id === view);
    if (i >= 0) return { doc: d, i, page: d.pages[i] };
  }
  return null;
}
function openViewer(id) {
  view = id;
  if (!$("viewer").open) $("viewer").showModal();
  drawViewer();
}
function drawViewer() {
  const v = viewed();
  if (!v) return $("viewer").close();
  const img = $("viewer-img"), src = `pages/${v.page.id}`;
  if (img.getAttribute("src") !== src) img.src = src;
  const stage = $("viewer-stage");
  fit(img, v.page, stage.clientWidth - 32, stage.clientHeight - 32);
  $("viewer-title").textContent = `${name(v.doc)}, page ${v.i + 1} of ${v.doc.pages.length}`;
  const locked = v.doc.status !== "draft";
  for (const b of ["view-left", "view-right", "view-delete"]) $(b).disabled = locked;
  $("view-prev").hidden = v.i === 0;
  $("view-next").hidden = v.i === v.doc.pages.length - 1;
}
function step(n) {
  const v = viewed(), p = v?.doc.pages[v.i + n];
  if (p) openViewer(p.id);
}
$("viewer").addEventListener("close", () => { view = null; $("viewer-img").removeAttribute("src"); });
$("viewer").addEventListener("keydown", (e) => {
  if (e.key === "ArrowLeft") step(-1);
  if (e.key === "ArrowRight") step(1);
});
$("view-prev").onclick = () => step(-1);
$("view-next").onclick = () => step(1);
$("view-left").onclick = () => rotate([view], -1);
$("view-right").onclick = () => rotate([view], 1);
$("view-close").onclick = () => $("viewer").close();
$("view-delete").onclick = async () => {
  const v = viewed(), next = v.doc.pages[v.i + 1] || v.doc.pages[v.i - 1], id = view;
  if (next) view = next.id; else $("viewer").close();
  if (await remove([id]) || !next) return;
  view = id;
  drawViewer();
};
addEventListener("resize", () => { if (view) drawViewer(); });

// ---------------------------------------------------------------- buttons

$("scan-now").onclick = () => api("POST", "scanner/scan");
$("pause").onclick = () => api("PUT", "scanner/pause", { paused: !state.paused });
$("upload-all").onclick = () => upload(drafts());
$("sent-more").onclick = () => { allSent = true; drawSent(); };
$("sel-combine").onclick = () => withSelection((ids) => move(ids));
$("sel-separate").onclick = () => withSelection((pages) => api("POST", "pages/separate", { pages }));
$("sel-move").onchange = (e) => { const to = e.target.value; if (to) withSelection((ids) => move(ids, to)); };
$("sel-rotate").onclick = () => rotate(selectedIds(), 1);
$("sel-delete").onclick = () => withSelection(remove);
$("sel-clear").onclick = () => { selected.clear(); drawSelection(); };
addEventListener("keydown", (e) => {
  if (e.key === "Escape" && !document.querySelector("dialog[open]")) { selected.clear(); drawSelection(); }
});

const drop = $("new-drop");
drop.addEventListener("dragover", (e) => { if (dragged) { e.preventDefault(); clearMarks(); drop.classList.add("drop"); } });
drop.addEventListener("dragleave", clearMarks);
drop.addEventListener("drop", (e) => {
  e.preventDefault();
  const pages = dragged;
  endDrag();
  selected.clear();
  drawSelection();
  move(pages);
});

$("open-settings").onclick = () => {
  const form = $("settings-form");
  for (const [k, v] of Object.entries(state.settings)) {
    const field = form.elements[k];
    // keep values that were set through the API and are not in the list
    if (![...field.options].some((o) => o.value === String(v))) field.append(el("option", { value: String(v) }, String(v)));
    field.value = String(v);
  }
  $("trigger-row").hidden = state.usb;
  $("trigger-usb").hidden = !state.usb;
  $("settings").returnValue = "";
  $("settings").showModal();
};
$("settings").addEventListener("close", () => {
  if ($("settings").returnValue !== "save") return;
  const s = Object.fromEntries(new FormData($("settings-form")));
  for (const k of ["resolution", "auto_upload_minutes", "keep_sent_days"]) s[k] = Number(s[k]);
  api("PUT", "settings", s);
});

// ---------------------------------------------------------------- live updates

(async function follow() {
  for (;;) {
    try {
      const r = await fetch("api/state" + (state ? `?since=${state.version}` : ""));
      if (!r.ok) throw new Error(r.status);
      state = await r.json();
      $("offline").hidden = true;
      draw();
    } catch (e) {
      console.error(e);
      $("offline").hidden = false;
      await new Promise((done) => setTimeout(done, 2000));
    }
  }
})();
