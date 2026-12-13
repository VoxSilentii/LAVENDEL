"use strict";
// NJ-Wallpaper settings page. State lives in Rust (config.toml); every control sends one "set" and the
// window repaints from the config Rust sends back.
// Thumbnail data URLs are kept in a bounded LRU: scrolling back reuses pictures already loaded,
// while a long session cannot grow the JS heap without limit. Mounted cards and the hero picture
// are pinned, so a visible card never loses its picture to the cap.
//
// Two caches, on purpose, with different jobs and very different sizes:
// - VG_CACHE (12) keeps recently unmounted DOM card nodes, so scrolling back re-attaches the same
//   element instead of building it again. DOM nodes are heavy, and only the rows around the
//   viewport are worth keeping.
// - ThumbCache (120) keeps the thumbnail data itself (a small string). It is deliberately much
//   larger than VG_CACHE: a full screen of cards that scrolled away and came back must paint
//   without asking the worker again, even when their DOM nodes were already recycled.
// Do not merge them or make their limits equal; they solve different problems.
const THUMB_CACHE = 120;
const thumbInUse = p => vg.mounted.has(p) || same(p, currentFile());
const S = { cfg: null, screens: [], files: [], folders: [], folder: "*", q: "", picked: new Set(), last: -1, libmsg: "", autoRu: false, running: false, auto: { mode: "disabled", known: true, task: "Missing", run: "Missing", conflict: false, error: null }, sel: null, sec: "library",
  thumbs: new ThumbCache(THUMB_CACHE, thumbInUse), asked: new Set(), ws: { state: "idle", steam: false, workshop: false, error: null, items: [], imported: {}, busy: new Set(), open: null, msg: {}, scanning: false, timer: 0, sig: "", filter: "all", sort: "order" } };
const $ = (s, r = document) => r.querySelector(s);
const $$ = (s, r = document) => [...r.querySelectorAll(s)];
const send = m => window.ipc.postMessage(JSON.stringify(m));
const isRu = () => S.cfg && (S.cfg.lang === "Ru" || (S.cfg.lang === "Auto" && S.autoRu));
function L(k, v) {
  const e = I18N[k]; let s = e ? (isRu() ? e.ru : e.en) : k;
  for (const x in v || {}) s = s.replace("{" + x + "}", v[x]);
  return s;
}
function h(tag, attrs, ...kids) {
  const e = document.createElement(tag);
  for (const k in attrs || {}) { if (attrs[k] == null || attrs[k] === false) continue; if (k === "class") e.className = attrs[k]; else if (k.startsWith("on")) e.addEventListener(k.slice(2), attrs[k]); else e.setAttribute(k, attrs[k]); }
  for (const c of kids.flat()) if (c != null) e.append(c.nodeType ? c : document.createTextNode(c));
  return e;
}
const same = (a, b) => (a || "").toLowerCase() === (b || "").toLowerCase();
const screen = () => S.screens.find(s => s.id === S.sel) || S.screens[0];
const screenName = s => L("screen", { n: s.n });
const setCfg = (path, value) => send({ cmd: "set", path, value });
const getK = (o, k) => k.split(".").reduce((x, p) => x && x[p], o);

// ---- icons (the sprite lives in index.html) ----
function ic(name, cls) {
  const t = document.createElement("template");
  t.innerHTML = `<svg class="i ${cls == null ? "sm" : cls}" aria-hidden="true"><use href="#i-${name}"/></svg>`;
  return t.content.firstChild;
}
const SECS = ["library", "workshop", "playback", "about"];
const compact = () => matchMedia("(max-width:820px)").matches;
const fmtSize = n => n >= 1048576 ? (n / 1048576).toFixed(1) + " MB" : Math.max(1, Math.round(n / 1024)) + " KB";
const extOf = n => (n.split(".").pop() || "").toUpperCase();
// the filled part of a slider is drawn from --p
function fillRange(i) { i.style.setProperty("--p", ((i.value - i.min) / (i.max - i.min || 1) * 100) + "%"); }

// ---- motion helpers: transform + opacity only; reduced motion keeps a short fade and drops the movement ----
const RMQ = matchMedia("(prefers-reduced-motion: reduce)");
const EASE = "cubic-bezier(.22,1,.36,1)", POP = "cubic-bezier(.34,1.36,.64,1)";
const frame = (o, y) => ({ opacity: o, transform: `translateY(${RMQ.matches ? 0 : y}px)` });
function fx(el, from, to, dur, easing, o) {
  return el.animate([frame(from.o, from.y), frame(to.o, to.y)], Object.assign({ duration: RMQ.matches ? Math.min(dur, 150) : dur, easing: easing || EASE }, o));
}

// ---- segmented controls: one chip slides under the pressed button (the chip is the container's ::before, driven by CSS variables) ----
function place(seg) {
  const b = seg.querySelector("[aria-pressed=true],[aria-selected=true]");
  if (!b || !seg.offsetWidth) { seg.style.setProperty("--to", "0"); seg._p = false; return; }
  const first = !seg._p; seg._p = true;
  if (first) seg.classList.add("nt");
  seg.style.setProperty("--tx", b.offsetLeft + "px"); seg.style.setProperty("--ty", b.offsetTop + "px");
  seg.style.setProperty("--tw", b.offsetWidth + "px"); seg.style.setProperty("--th", b.offsetHeight + "px"); seg.style.setProperty("--to", "1");
  if (first) { void seg.offsetWidth; seg.classList.remove("nt"); }
}
const segRO = new ResizeObserver(es => es.forEach(e => place(e.target)));
let placeQ = 0;
function queuePlace() { if (!placeQ) placeQ = requestAnimationFrame(() => { placeQ = 0; $$(".seg").forEach(place); }); }
if (document.fonts && document.fonts.ready) document.fonts.ready.then(queuePlace);

// ---- thumbnails: the picture fades in over the skeleton; a picture that fails to load leaves the skeleton ----
function thumbImg(src, extra) {
  const i = h("img", Object.assign({ src, alt: "" }, extra || {}));
  i.addEventListener("load", () => i.classList.add("ld"));
  i.addEventListener("error", () => i.remove());
  return i;
}
// One outstanding request per path: `asked` holds what the worker still owes us. A card that
// leaves the grid (or a list that filters it out) is dropped from the queue so a fast scroll does
// not pay for pictures nobody sees; scrolling back simply asks again (the PNG cache on disk keeps
// that cheap) unless the picture already arrived and sits in the LRU.
const thumbGet = p => S.thumbs.get(p);
function requestThumb(p, visible) {
  if (!p || S.thumbs.has(p) || S.asked.has(p)) return;
  S.asked.add(p);
  send({ cmd: "thumb", path: p, pri: visible ? 1 : 0 });
}
function cancelThumbs(paths) {
  const drop = paths.filter(p => S.asked.delete(p));
  if (drop.length) send({ cmd: "thumbCancel", paths: drop });
}

// ---- theme: Auto follows Windows (prefers-color-scheme), Light / Dark are fixed; the page applies it at once, Rust keeps it ----
const MQL = matchMedia("(prefers-color-scheme: light)");
function applyTheme() {
  const t = (S.cfg && S.cfg.theme) || "Auto", light = t === "Light" || (t === "Auto" && MQL.matches);
  document.documentElement.dataset.theme = light ? "light" : "dark";
  $$("#theme button").forEach(b => b.setAttribute("aria-pressed", String(b.dataset.v === t)));
}
MQL.addEventListener("change", () => { if (S.cfg) applyTheme(); });
function setTheme(v) {
  const go = () => { S.cfg.theme = v; applyTheme(); queuePlace(); };
  if (document.startViewTransition && !RMQ.matches) document.startViewTransition(go); else go();
  setCfg(["theme"], v);
}

// ---- static text ----
function applyStatic() {
  const ru = isRu();
  document.documentElement.dir = "ltr";
  document.documentElement.lang = ru ? "ru" : "en";
  $$("[data-i]").forEach(e => { e.textContent = L(e.dataset.i); });
  $$("[data-ph]").forEach(e => { e.placeholder = L(e.dataset.ph); });
  $$("[data-ial]").forEach(e => { e.setAttribute("aria-label", L(e.dataset.ial)); });
  $$("#lang button").forEach(b => b.setAttribute("aria-pressed", b.dataset.v === S.cfg.lang));
  applyTheme();
  $("#pilltxt").textContent = L(S.running ? "pill_run" : "pill_off");
  $("#pill").classList.toggle("off", !S.running);
  $("#ver").textContent = "v" + S.version;
  $("#aboutver").textContent = L("about_version") + " " + S.version;
  $("#h-title").textContent = L("sec_" + S.sec);
  $("#h-sub").textContent = L("hsub_" + S.sec);
  document.title = "LAVENDEL · " + L("sec_" + S.sec);
  $$("#sections button").forEach(b => { const t = L("sec_" + b.dataset.sec); b.title = t; b.setAttribute("aria-label", t); });
}

// ---- screens, sections ----
// the screen switcher is a toolbar under the title: on Library and Playback
function renderScreens() {
  const show = S.sec === "library" || S.sec === "playback";
  $("#tools").hidden = !show;
  $("#head").classList.toggle("has-tools", show);
  $("#screens").replaceChildren(...S.screens.map(s => h("button", { type: "button", role: "tab", "aria-selected": String(s.id === S.sel), onclick: () => { S.sel = s.id; render(); } },
    screenName(s), h("small", { class: "ltr mono" }, `${s.w}×${s.h}`), s.primary && S.screens.length > 1 ? h("small", {}, "· " + L("screen_main")) : null)));
}
function renderSections() {
  $$("#sections button").forEach(b => { b.setAttribute("aria-selected", String(b.dataset.sec === S.sec)); b.tabIndex = b.dataset.sec === S.sec ? 0 : -1; });
  for (const n of SECS) $("#s-" + n).hidden = S.sec !== n;
}
// ---- library: folders, sort, search, selection, right-click menu ----
const FITS = ["Fill", "Fit", "Stretch", "Center", "Tile", "Span"];
const ANCHORS = ["TopLeft", "Top", "TopRight", "Left", "Center", "Right", "BottomLeft", "Bottom", "BottomRight"];
const SORTS = ["Name", "Added", "Modified", "Size", "Type", "Random"];
let gridSig = "";
// ---- virtualized library grid ----
// Only the rows around the viewport live in the DOM. The full scroll height is kept by padding the
// grid with the rows above and below the mounted block, so the native auto-fill grid still lays out
// the visible cards exactly as before (same tracks, gaps and card widths).
const VG_OVERSCAN = 1;   // spare rows above and below the viewport
// DOM nodes only: this is the small node cache that pairs with the much larger ThumbCache (120)
// above. Keep it far smaller; see the comment at THUMB_CACHE.
const VG_CACHE = 12;     // recently unmounted cards kept for scroll-back without re-creating them
const vg = { list: [], cur: "", mounted: new Map(), cache: new Map(), start: -1, end: -1, cols: 1, gap: 0, rowH: 0, raf: 0, rebuild: false };
// Workshop cards are virtualized the same way: a large library keeps only the rows around the
// viewport in the DOM, and the scroll height comes from padding above and below the mounted block.
const WSV_OVERSCAN = 1;
const WSV_CACHE = 12;
const wsv = { list: [], sig: "", mounted: new Map(), cache: new Map(), start: -1, end: -1, cols: 1, gap: 0, rowH: 0, raf: 0, rebuild: false };
function currentFile() { const s = screen(); return s && S.cfg.screens[s.id] && S.cfg.screens[s.id].file; }
function visibleFiles() {
  const q = S.q.trim().toLowerCase();
  return S.files.filter(f => (S.folder === "*" || f.folder === S.folder) && (!q || f.name.toLowerCase().includes(q)));
}
function renderLibBar() {
  const counts = {}; S.files.forEach(f => { counts[f.folder] = (counts[f.folder] || 0) + 1; });
  const chip = (v, label, n) => h("button", { type: "button", class: "fchip", "aria-pressed": String(S.folder === v), onclick: () => { S.folder = v; S.picked.clear(); gridSig = ""; $("#main").scrollTo({ top: 0, behavior: "instant" }); render(); } }, label, h("small", {}, String(n)));
  const real = S.folder !== "*" && S.folder !== "", cur = S.folders.find(x => x.name === S.folder);
  $("#folders").replaceChildren(...[chip("*", L("f_all"), S.files.length), chip("", L("f_root"), counts[""] || 0), ...S.folders.map(x => chip(x.name, x.name, x.n)),
    h("button", { type: "button", class: "btn sm", onclick: newFolder }, ic("plus"), L("f_new")),
    real ? h("button", { type: "button", class: "btn sm", onclick: renameFolder }, L("f_rename")) : null,
    real ? h("button", { type: "button", class: "btn sm", disabled: cur && cur.n ? "" : null, onclick: deleteFolder }, L("f_delete")) : null].filter(Boolean));
  const so = S.cfg.lib_sort || { key: "Name", desc: false };
  $("#sortkey").replaceChildren(...SORTS.map(v => h("option", { value: v }, L("sort_" + v))));
  $("#sortkey").value = so.key;
  $("#sortdir").textContent = L(so.key === "Random" ? "sort_shuffle" : so.desc ? "sort_desc" : "sort_asc");
  const n = S.picked.size, bar = $("#selbar");
  bar.hidden = !n;
  if (n) bar.replaceChildren(h("b", {}, L("sel_count", { n })),
    h("button", { type: "button", class: "btn sm", onclick: e => { const r = e.currentTarget.getBoundingClientRect(); moveMenu([...S.picked], r.left, r.bottom); } }, L("sel_move")),
    h("button", { type: "button", class: "btn sm danger", onclick: () => removeFiles([...S.picked]) }, L("sel_remove")),
    h("button", { type: "button", class: "btn sm ghost", onclick: () => { S.picked.clear(); gridSig = ""; render(); } }, L("sel_clear")));
  $("#libmsg").textContent = S.libmsg;
}
function renderGrid() {
  const cur = currentFile() || "", list = visibleFiles();
  S.picked.forEach(p => { if (!S.files.some(f => f.path === p)) S.picked.delete(p); });
  if (S.folder !== "*" && S.folder !== "" && !S.folders.some(x => x.name === S.folder)) S.folder = "*";
  const sig = list.map(f => f.path).join("|") + "#" + cur + "#" + S.cfg.lang + "#" + [...S.picked].join("|");
  $("#libpath").textContent = S.cfg.library;
  $("#empty").hidden = S.files.length > 0;
  $("#libbar").hidden = $("#folders").hidden = S.files.length === 0 && !S.folders.length;
  $("#grid").hidden = list.length === 0;
  $("#nomatch").hidden = !(S.files.length > 0 && list.length === 0);
  if (!list.length) {                      // nothing to show: drop every card, not just hide the grid
    gridSig = sig;
    if (vg.mounted.size || $("#grid").firstElementChild) resetGridDom();
    return;
  }
  if (sig !== gridSig) {                   // list, current wallpaper, language or selection changed
    gridSig = sig;
    vg.list = list; vg.cur = cur; vg.rebuild = true;
  }
  scheduleGrid();
}
// The scroller clips its content, so a root of `null` with a margin never reports cards below the
// fold. Rooting the observer in the pane itself makes the 400 px margin work: the rows just below
// the viewport are prefetched, the ones beyond it are ignored.
const io = new IntersectionObserver(es => {
  const pane = $("#main").getBoundingClientRect();
  es.forEach(e => {
    if (!e.isIntersecting) return;
    const p = e.target.dataset.path, r = e.boundingClientRect;
    io.unobserve(e.target);
    if (!vg.mounted.has(p)) return;          // an entry queued just before the card unmounted
    // inside the scroll pane right now = visible priority; the margin is prefetch
    requestThumb(p, r.bottom > pane.top && r.top < pane.bottom);
  });
}, { root: $("#main"), rootMargin: "400px" });

function scheduleGrid() {
  if (vg.raf) return;
  vg.raf = requestAnimationFrame(() => { vg.raf = 0; updateGrid(); });
}
function measureRow(grid) { const el = grid.firstElementChild; return el ? el.getBoundingClientRect().height : 0; }
function cacheCard(p, el) {
  if (vg.cache.size >= VG_CACHE) vg.cache.delete(vg.cache.keys().next().value);
  vg.cache.set(p, el);
}
function resetGridDom() {
  vg.mounted.forEach(el => io.unobserve(el));
  vg.mounted.clear(); vg.cache.clear();
  const cur = currentFile();
  cancelThumbs([...S.asked].filter(p => !same(p, cur)));
  const grid = $("#grid");
  grid.replaceChildren(); grid.style.paddingTop = ""; grid.style.paddingBottom = "";
  vg.start = vg.end = -1;
}
function gridCard(f, cur, list) {
  const thumb = thumbGet(f.path);
  const th = h("div", { class: "th" }, thumb ? thumbImg(thumb) : ic(f.kind === "video" ? "play" : "img", ""),
    h("span", { class: "badge-ok" }, ic("check", "")), S.picked.has(f.path) ? h("span", { class: "badge-sel" }, ic("check", "")) : null,
    f.kind === "video" ? h("span", { class: "badge-v" }, ic("play-fill", ""), extOf(f.name)) : null);
  return h("button", { type: "button", class: "item" + (S.picked.has(f.path) ? " sel" : ""), "data-path": f.path, "aria-pressed": String(same(f.path, cur)), title: f.name, onclick: e => clickItem(e, f, list) },
    th, h("div", { class: "cap" }, h("span", { class: "ltr" }, f.name), h("span", { class: "ltr mono" }, f.size != null ? fmtSize(f.size) : "")));
}
// replace the placeholder icon in a card that is already in the DOM with its picture
function paintCard(card, url) {
  const t = card.querySelector(".th");
  if (!t || !url) return;
  t.querySelectorAll("svg.i:not(.sm)").forEach(x => { if (x.parentNode === t) x.remove(); });
  if (!t.querySelector("img")) t.prepend(thumbImg(url));
  card._thumb = url;
}
// Mount [start, end) as a contiguous block: grid auto-placement then starts at grid-column 1.
function mountBlock(start, end) {
  const keep = new Set(), watch = [], frag = document.createDocumentFragment();
  for (let i = start; i < end; i++) {
    const f = vg.list[i], p = f.path;
    keep.add(p);
    let el = vg.mounted.get(p);
    if (!el) {
      el = vg.cache.get(p);
      if (el) { vg.cache.delete(p); if (el._thumb !== (thumbGet(p) || "")) el = null; }
    }
    if (!el) { el = gridCard(f, vg.cur, vg.list); el._thumb = thumbGet(p) || ""; }
    vg.mounted.set(p, el);
    frag.append(el);
    if (!thumbGet(p)) watch.push(el);
  }
  for (const [p, el] of vg.mounted) {
    if (!keep.has(p)) { io.unobserve(el); vg.mounted.delete(p); cacheCard(p, el); }
  }
  $("#grid").replaceChildren(frag);
  // observe only after the cards are in the document: an entry observed while detached is not
  // reported until the next geometry change, which a fresh list does not have
  watch.forEach(el => io.observe(el));
  vg.start = start; vg.end = end;
}
function applyPlan(grid, plan) {
  grid.style.paddingTop = plan.padTop + "px";
  grid.style.paddingBottom = plan.padBottom + "px";
  if (plan.start !== vg.start || plan.end !== vg.end) mountBlock(plan.start, plan.end);
}
// A card that left the mounted window (including one dropped by a rebuild) no longer needs its
// picture: drop it from the worker queue instead of letting a fast scroll pay for it.
function cancelStaleThumbs() {
  const cur = currentFile(), stale = [];
  for (const p of S.asked) if (!vg.mounted.has(p) && !same(p, cur)) stale.push(p);
  if (stale.length) cancelThumbs(stale);
}
// One layout read + one write per frame; no per-card measurement.
function updateGrid() {
  const grid = $("#grid"), pane = $("#main");
  if (!S.cfg || S.sec !== "library" || grid.hidden || !vg.list.length) return;
  const cs = getComputedStyle(grid);
  const cols = Math.max(1, cs.gridTemplateColumns.split(" ").filter(Boolean).length);
  const gap = parseFloat(cs.rowGap) || 0;
  const paneRect = pane.getBoundingClientRect(), gridRect = grid.getBoundingClientRect();
  const gridTop = gridRect.top - paneRect.top + pane.scrollTop;
  if (vg.rebuild) {
    vg.rebuild = false;
    vg.mounted.forEach(el => io.unobserve(el));
    vg.mounted.clear(); vg.cache.clear();
    vg.start = vg.end = -1;
    // a search, folder change or new sort: stop waiting for cards that are no longer in the list
    const keep = new Set(vg.list.map(f => f.path)), cur = currentFile();
    cancelThumbs([...S.asked].filter(p => !keep.has(p) && !same(p, cur)));
  }
  if (!vg.rowH || vg.cols !== cols) {      // first paint or the column width changed: measure one row
    grid.style.paddingTop = "0px"; grid.style.paddingBottom = "0px";
    mountBlock(0, Math.min(vg.list.length, cols * 3));
    const h = measureRow(grid);
    if (!h) return;
    vg.rowH = h;
  }
  vg.cols = cols; vg.gap = gap;
  const calc = rowH => VGrid.range({ total: vg.list.length, cols, rowH, gap, viewTop: Math.max(0, pane.scrollTop - gridTop), viewH: pane.clientHeight, overscan: VG_OVERSCAN });
  let plan = calc(vg.rowH);
  applyPlan(grid, plan);
  const actual = measureRow(grid);
  if (actual && Math.abs(actual - vg.rowH) > 0.5) {   // corrected row height after the first mount
    vg.rowH = actual;
    plan = calc(vg.rowH);
    applyPlan(grid, plan);
  }
  cancelStaleThumbs();
}
// Move keyboard focus to a list index, scrolling and mounting that row first if it is outside the window.
function focusGridIndex(i) {
  const f = vg.list[i], pane = $("#main"), grid = $("#grid");
  if (!f) return;
  const cols = vg.cols || 1, pitch = vg.rowH + vg.gap;
  const row = Math.floor(i / cols);
  const gridTop = grid.getBoundingClientRect().top - pane.getBoundingClientRect().top + pane.scrollTop;
  const top = gridTop + row * pitch, bottom = top + pitch;
  if (top < pane.scrollTop) pane.scrollTo({ top, behavior: "instant" });
  else if (bottom > pane.scrollTop + pane.clientHeight) pane.scrollTo({ top: bottom - pane.clientHeight, behavior: "instant" });
  updateGrid();
  const el = vg.mounted.get(f.path);
  if (el) el.focus();
}
// a screen in Span mode shares one picture with the other Span screens
function useOn(id, path) {
  const fitOf = x => (S.cfg.screens[x] || {}).fit;
  if (fitOf(id) === "Span") S.screens.filter(x => fitOf(x.id) === "Span").forEach(x => setCfg(["screens", x.id, "file"], path));
  else setCfg(["screens", id, "file"], path);
}
function applyFile(f) { const s = screen(); if (s) useOn(s.id, f.path); }
// plain click uses the wallpaper; ctrl toggles, shift selects a range; a click while something is selected clears the selection
function clickItem(e, f, list) {
  const i = list.indexOf(f);
  if (e.shiftKey && S.last >= 0 && list[S.last]) {
    if (!(e.ctrlKey || e.metaKey)) S.picked.clear();
    list.slice(Math.min(S.last, i), Math.max(S.last, i) + 1).forEach(x => S.picked.add(x.path));
  } else if (e.ctrlKey || e.metaKey || e.shiftKey) {
    if (S.picked.has(f.path)) S.picked.delete(f.path); else S.picked.add(f.path);
    S.last = i;
  } else if (S.picked.size) { S.picked.clear(); }
  else { applyFile(f); return; }
  gridSig = ""; render();
}
function removeFiles(paths) { hideMenu(); S.picked.clear(); gridSig = ""; send({ cmd: "remove", paths }); }

// our own right-click menu (the browser's "Save image as…" menu is suppressed everywhere but in text boxes)
const ctx = $("#ctx");
// The same click that opens a menu (the selection bar's Move, or a submenu inside an open
// context menu) also reaches the document listener below. Hold that one click so it cannot
// close the menu it just opened.
let menuHold = false;
function hideMenu() { ctx.hidden = true; ctx.replaceChildren(); }
function showMenu(items, x, y) {
  ctx.replaceChildren(...items.map(it => it === "-" ? h("hr") : h("button", { type: "button", role: "menuitem", class: "btn ghost" + (it.danger ? " danger" : ""), onclick: it.run }, it.label)));
  ctx.hidden = false;
  const r = ctx.getBoundingClientRect();
  ctx.style.left = Math.max(4, Math.min(x, innerWidth - r.width - 4)) + "px";
  ctx.style.top = Math.max(4, Math.min(y, innerHeight - r.height - 4)) + "px";
  const b = ctx.querySelector("button"); if (b) b.focus();
  menuHold = true;
  setTimeout(() => { menuHold = false; }, 0);
}
function itemMenu(f, targets, x, y) {
  const one = targets.length === 1, items = [];
  if (one) S.screens.forEach(s => items.push({ label: L("m_use", { screen: screenName(s) }), run: () => { hideMenu(); useOn(s.id, f.path); } }));
  if (one) items.push({ label: L("m_rename"), run: () => { hideMenu(); renameFile(f); } });
  items.push({ label: L("m_move"), run: () => moveMenu(targets, x, y) });
  if (one) items.push({ label: L("m_reveal"), run: () => { hideMenu(); send({ cmd: "reveal", path: f.path }); } });
  items.push("-", { label: L("m_remove") + (one ? "" : " (" + targets.length + ")"), danger: true, run: () => removeFiles(targets) });
  showMenu(items, x, y);
}
function moveMenu(targets, x, y) {
  const first = S.files.find(f => f.path === targets[0]), here = targets.length === 1 && first ? first.folder : null;
  const to = folder => () => { hideMenu(); S.picked.clear(); gridSig = ""; send({ cmd: "move", paths: targets, folder }); };
  const items = [];
  if (here !== "") items.push({ label: L("m_root"), run: to("") });
  S.folders.filter(d => d.name !== here).forEach(d => items.push({ label: d.name, run: to(d.name) }));
  items.push("-", { label: L("m_newfolder"), run: async () => { hideMenu(); const n = await ask(L("dlg_newfolder"), ""); if (n) { S.picked.clear(); gridSig = ""; send({ cmd: "move", paths: targets, folder: n, create: true }); } } });
  showMenu(items, x, y);
}
document.addEventListener("contextmenu", e => {
  if (e.target.closest("input[type=text],input[type=search],textarea")) return;
  e.preventDefault();
  const it = e.target.closest("#grid .item"), f = it && S.files.find(x => x.path === it.dataset.path);
  if (!f) { hideMenu(); return; }
  const r = it.getBoundingClientRect(), x = e.clientX || r.left + 12, y = e.clientY || r.top + 12;
  itemMenu(f, S.picked.has(f.path) ? [...S.picked] : [f.path], x, y);
});
document.addEventListener("click", e => { if (!menuHold && !ctx.hidden && !ctx.contains(e.target)) hideMenu(); });
addEventListener("blur", hideMenu); addEventListener("resize", hideMenu);
$("#main").addEventListener("scroll", () => { hideMenu(); scheduleGrid(); scheduleWorkshop(); });
// pane width drives the auto-fill column count; it changes with the window and when a scrollbar appears
new ResizeObserver(() => { scheduleGrid(); scheduleWorkshop(); }).observe($("#main"));

// a small name dialog (window.prompt is not styled and not translated)
function ask(title, value) {
  return new Promise(res => {
    const d = $("#dlg"), i = $("#dlgin");
    $("#dlgt").textContent = title; i.value = value || ""; d.returnValue = "";
    d.onclose = () => res(d.returnValue === "ok" ? i.value.trim() : null);
    d.showModal(); i.focus(); i.select();
  });
}
$("#dlgno").onclick = () => $("#dlg").close("cancel");
async function renameFile(f) {
  const stem = f.name.replace(/\.[^.]*$/, ""), n = await ask(L("dlg_rename"), stem);
  if (n && n !== stem) send({ cmd: "rename", path: f.path, name: n });
}
async function newFolder() { const n = await ask(L("dlg_newfolder"), ""); if (n) send({ cmd: "mkdir", name: n }); }
async function renameFolder() {
  const n = await ask(L("dlg_renamefolder"), S.folder);
  if (n && n !== S.folder) { send({ cmd: "mvdir", from: S.folder, to: n }); S.folder = n; }
}
function deleteFolder() { send({ cmd: "rmdir", name: S.folder }); S.folder = "*"; }

function renderControls() {
  const s = screen(), cfg = S.cfg, f = currentFile();
  renderHero();
  const fit = $("#fit"), sc = (s && cfg.screens[s.id]) || {}, cur = sc.fit || "Fill";
  fit.replaceChildren(...FITS.map(v => h("option", { value: v }, L("fit_" + v))));
  fit.value = cur;
  // the options that mean something for this mode
  $("#f-anchor").hidden = cur === "Stretch" || cur === "Span";
  $("#f-zoom").hidden = cur !== "Fill";
  $("#f-bg").hidden = cur !== "Fit" && cur !== "Center";
  $("#spannote").hidden = cur !== "Span";
  const anc = sc.anchor || "Center";
  $("#anchor").replaceChildren(...ANCHORS.map(v => h("button", { type: "button", title: L("anc_" + v), "aria-label": L("anc_" + v), "aria-pressed": String(v === anc), onclick: () => s && setCfg(["screens", s.id, "anchor"], v) })));
  const z = sc.zoom || 100;
  if (document.activeElement !== $("#zoom")) $("#zoom").value = z;
  $("#zoomv").textContent = z + "%";
  $("#bgc").value = /^#[0-9a-f]{6}$/i.test(sc.bg || "") ? sc.bg : "#000000";
  $("#blur").checked = !!sc.blur;
  $("#bgc").disabled = !!sc.blur;
  const q = $("#quality");
  q.replaceChildren(...["Low", "Balanced", "High"].map(v => h("button", { type: "button", "aria-pressed": String(cfg.quality === v), onclick: () => setCfg(["quality"], v) }, L("q_" + v))));
  $$("input[data-k]").forEach(i => { i.checked = !!getK(cfg, i.dataset.k); });
  const auto = $("#autostart");
  if (auto) {
    const lang = isRu() ? "ru" : "en";
    if (auto.dataset.lang !== lang) {
      auto.dataset.lang = lang;
      auto.replaceChildren(...["disabled", "standard", "fast"].map(v => h("option", { value: v }, L("auto_" + v))));
    }
    if (!auto.disabled) auto.value = S.auto.mode || "disabled";
  }
  const an = $("#autostart-note");
  if (an) {
    an.hidden = !!S.auto.known && !S.auto.conflict && !S.auto.needsAdmin;
    an.textContent = S.auto.conflict ? L("autostart_conflict")
      : !S.auto.known ? L("autostart_unknown")
      : S.auto.needsAdmin ? L(S.auto.adminMember ? "autostart_needs_admin_note" : "autostart_admin_required") : "";
  }
  $$("select[data-act]").forEach(sel => {
    sel.replaceChildren(...["Keep", "Mute", "Pause", "Stop"].map(v => h("option", { value: v }, L("act_" + v))));
    sel.value = getK(cfg, sel.dataset.act);
  });
  const vol = $("#vol"), sv = $("#svol");
  if (document.activeElement !== vol) vol.value = cfg.audio.volume;
  $("#volv").textContent = vol.value + "%";
  $("#scrname").textContent = L("au_screen", { screen: s ? screenName(s) : "" });
  $("#smute").checked = !!sc.muted;
  if (document.activeElement !== sv) sv.value = sc.volume == null ? cfg.audio.volume : sc.volume;
  $("#svolv").textContent = sc.volume == null ? L("au_follow") : sv.value + "%";
  $$("input[type=range]").forEach(fillRange);
}
// the "now on screen" hero: picture, name, state, size, pause
function renderHero() {
  const s = screen(), cfg = S.cfg, f = currentFile(), file = f && S.files.find(x => same(x.path, f));
  $("#nowon").textContent = L("now_on", { screen: s ? screenName(s) : "" });
  $("#nowname").textContent = f ? f.split(/[\\/]/).pop() : L("now_none");
  $("#nowname").classList.toggle("ltr", !!f);
  const thumb = f && thumbGet(f);
  $("#herothumb").replaceChildren(thumb ? thumbImg(thumb) : ic(file && file.kind === "video" ? "play" : "img", ""));
  if (f && !thumb) requestThumb(f, true);
  $("#nowchips").replaceChildren(...(f ? [
    h("span", { class: "chip" + (cfg.paused ? "" : " live") }, cfg.paused ? L("paused") : L("playing")),
    file ? h("span", { class: "chip ltr mono" }, extOf(file.name)) : null,
    file && file.size != null ? h("span", { class: "chip ltr mono" }, fmtSize(file.size)) : null] : []).filter(Boolean));
  $("#b-pause").replaceChildren(ic(cfg.paused ? "play" : "pause"), L(cfg.paused ? "resume" : "pause"));
}

function wsItem(id) { return S.ws.items.find(x => x.id === id); }

const WS_TICK = 10000;

function wsBusy(on) {
  const b = $("#wsrefresh");
  if (!b) return;
  b.disabled = on;
  b.setAttribute("aria-busy", on ? "true" : "false");
}

function wsStop() {
  if (S.ws.timer) { clearInterval(S.ws.timer); S.ws.timer = 0; }
}

function wsStart() {
  wsStop();
  S.ws.timer = setInterval(() => {
    if (S.sec !== "workshop" || document.hidden) return;
    loadWorkshop(false);
  }, WS_TICK);
}

function syncWorkshopImports() {
  const m = {};
  for (const w of (S.cfg && S.cfg.workshop_imports) || []) {
    const path = w.file || "";
    m[w.id] = { path, name: String(path).split(/[\\/]/).pop() };
  }
  S.ws.imported = m;
}

function wsCard(it) {
  const supported = !!it.supported;
  const imp = supported ? S.ws.imported[it.id] : null;
  const busy = supported && S.ws.busy.has(it.id);
  const type = L("ws_type_" + (it.kind || "unknown"));
  const reason = it.reason ? L(it.reason) : (supported ? "" : L("ws_reason_unsupported"));
  const meta = supported ? [it.size != null ? fmtSize(it.size) : null, it.format || null].filter(Boolean).join(" · ") : "";
  // one state chip, not a row of them: "Видео" is redundant on an imported card (only videos can be
  // imported), and two chips overflow the 176 px grid track in Russian and get clipped by .item.
  const state = busy ? L("ws_importing") : imp ? L("ws_imported_chip") : type;
  // supported and unsupported cards share one fixed-height footer, so every row is exactly the
  // same height and the virtualized grid can use one measured pitch (see WSV_* below)
  const foot = supported
    ? [h("div", { class: "credit ltr mono" }, meta),
       h("div", { class: "credit ltr mono", title: it.file || "" }, it.file || "")]
    : h("div", { class: "reason" }, reason);
  return h("button", {
    type: "button",
    class: "item ws" + (supported ? "" : " unsupported"),
    title: supported ? it.title : it.title + " — " + reason,
    disabled: !supported,
    "aria-disabled": String(!supported),
    onclick: supported ? () => openWs(it) : null
  },
    h("div", { class: "th" },
      it.preview_data ? thumbImg(it.preview_data, { alt: it.title, loading: "lazy", decoding: "async" }) : ic("play", ""),
      supported && it.format ? h("span", { class: "badge-v" }, ic("play-fill", ""), it.format) : null,
      imp ? h("span", { class: "badge-ok" }, ic("check", "")) : null),
    h("div", { class: "cap" }, h("span", { class: "ltr" }, it.title),
      h("span", { class: "row tight" },
        h("span", { class: "chip" }, state))),
    h("div", { class: "wsfoot" }, foot));
}

function wsVisible() {
  const w = S.ws;
  const list = w.filter === "available" ? w.items.filter(x => x.supported) : w.items;
  return w.sort === "added" ? [...list].sort((a, b) => (b.added || 0) - (a.added || 0)) : list;
}

// Everything a mounted card shows; a change rebuilds the mounted cards, an unchanged 10 s scan
// leaves the DOM (and the scroll position) alone.
function wsCardSig(it) {
  return [it.id, it.sig || "", it.preview_data ? 1 : 0, S.ws.imported[it.id] ? 1 : 0,
    S.ws.busy.has(it.id) ? 1 : 0].join("|");
}

function resetWorkshopDom(grid) {
  wsv.mounted.clear(); wsv.cache.clear(); wsv.start = wsv.end = -1;
  const g = grid || $("#wsgrid");
  if (g) { g.replaceChildren(); g.style.paddingTop = ""; g.style.paddingBottom = ""; }
}

function scheduleWorkshop() {
  if (wsv.raf) return;
  wsv.raf = requestAnimationFrame(() => { wsv.raf = 0; updateWorkshop(); });
}
function measureWsRow(grid) { const el = grid.firstElementChild; return el ? el.getBoundingClientRect().height : 0; }
function cacheWsCard(id, el) {
  if (wsv.cache.size >= WSV_CACHE) wsv.cache.delete(wsv.cache.keys().next().value);
  wsv.cache.set(id, el);
}
function mountWorkshop(start, end) {
  const keep = new Set(), frag = document.createDocumentFragment();
  for (let i = start; i < end; i++) {
    const it = wsv.list[i], id = it.id;
    keep.add(id);
    let el = wsv.mounted.get(id) || wsv.cache.get(id);
    if (el) wsv.cache.delete(id);
    if (!el) el = wsCard(it);
    wsv.mounted.set(id, el);
    frag.append(el);
  }
  for (const [id, el] of wsv.mounted) {
    if (!keep.has(id)) { wsv.mounted.delete(id); cacheWsCard(id, el); }
  }
  $("#wsgrid").replaceChildren(frag);
  wsv.start = start; wsv.end = end;
}
function applyWsPlan(grid, plan) {
  grid.style.paddingTop = plan.padTop + "px";
  grid.style.paddingBottom = plan.padBottom + "px";
  if (plan.start !== wsv.start || plan.end !== wsv.end) mountWorkshop(plan.start, plan.end);
}
// Same one-read/one-write frame as the library grid; the row height is uniform by construction.
function updateWorkshop() {
  const grid = $("#wsgrid"), pane = $("#main");
  if (!S.cfg || S.sec !== "workshop" || !grid || grid.hidden || !wsv.list.length) return;
  const cs = getComputedStyle(grid);
  const cols = Math.max(1, cs.gridTemplateColumns.split(" ").filter(Boolean).length);
  const gap = parseFloat(cs.rowGap) || 0;
  const paneRect = pane.getBoundingClientRect(), gridRect = grid.getBoundingClientRect();
  const gridTop = gridRect.top - paneRect.top + pane.scrollTop;
  if (wsv.rebuild) {
    wsv.rebuild = false;
    wsv.mounted.clear(); wsv.cache.clear();
    wsv.start = wsv.end = -1;
  }
  if (!wsv.rowH || wsv.cols !== cols) {    // first paint, a new list or a new column width
    grid.style.paddingTop = "0px"; grid.style.paddingBottom = "0px";
    mountWorkshop(0, Math.min(wsv.list.length, cols * 3));
    const h = measureWsRow(grid);
    if (!h) return;
    wsv.rowH = h;
  }
  wsv.cols = cols; wsv.gap = gap;
  const calc = rowH => VGrid.range({ total: wsv.list.length, cols, rowH, gap, viewTop: Math.max(0, pane.scrollTop - gridTop), viewH: pane.clientHeight, overscan: WSV_OVERSCAN });
  let plan = calc(wsv.rowH);
  applyWsPlan(grid, plan);
  const actual = measureWsRow(grid);
  if (actual && Math.abs(actual - wsv.rowH) > 0.5) {   // corrected row height after the first mount
    wsv.rowH = actual;
    plan = calc(wsv.rowH);
    applyWsPlan(grid, plan);
  }
}

function renderWorkshop() {
  const w = S.ws, grid = $("#wsgrid"), msg = $("#wsmsg"), bar = $("#wsbar");
  if (!grid || !msg) return;
  const show = (text, bad) => { msg.hidden = false; msg.textContent = text; msg.classList.toggle("bad", !!bad); resetWorkshopDom(grid); };
  const clear = () => { msg.hidden = true; msg.classList.remove("bad"); resetWorkshopDom(grid); };
  if (w.state === "loading") { if (bar) bar.hidden = true; return show(L("ws_loading"), false); }
  if (w.state !== "ok") {
    if (bar) bar.hidden = true;
    return clear();
  }
  if (!w.steam) { if (bar) bar.hidden = true; return show(L("ws_no_steam"), false); }
  if (w.error && !w.items.length) { if (bar) bar.hidden = true; return show(L(w.error), true); }
  if (!w.workshop) { if (bar) bar.hidden = true; return show(L("ws_no_folder"), false); }
  if (bar) {
    bar.hidden = false;
    $$("#wsfilter button").forEach(b => b.setAttribute("aria-pressed", String(b.dataset.wsf === w.filter)));
    $$("#wssort button").forEach(b => b.setAttribute("aria-pressed", String(b.dataset.wss === w.sort)));
    queuePlace();
  }
  if (!w.items.length) return show(L("ws_empty"), false);
  const list = wsVisible();
  if (!list.length) return show(L("ws_none_available"), false);
  msg.hidden = true;
  msg.classList.remove("bad");
  const sig = list.map(wsCardSig).join("~");
  if (sig !== wsv.sig) {
    wsv.sig = sig; wsv.list = list;
    wsv.rebuild = true; wsv.rowH = 0;   // a fresh list starts from a fresh measurement
  }
  scheduleWorkshop();
}

// the details dialog: the card click only opens it, import and use are separate actions
function renderWsDialog() {
  const d = $("#wsdlg"), it = S.ws.open == null ? null : wsItem(S.ws.open);
  if (!d || !it || !it.supported) {
    if (d && d.open) d.close();
    return;
  }
  const imp = S.ws.imported[it.id], busy = S.ws.busy.has(it.id), s = screen();
  const available = !!(imp && S.files.some(f => same(f.path, imp.path)));
  $("#wsdtitle").textContent = it.title;
  // the card picture is the dialog picture: a scaled JPEG, or the animated GIF itself.
  // Reuse the <img> while the source is unchanged, so a periodic scan does not restart a GIF.
  const pic = it.preview_data || "", th = $("#wsdthumb");
  if (th.dataset.src !== pic) {
    th.dataset.src = pic;
    th.replaceChildren(pic ? thumbImg(pic, { alt: it.title, decoding: "async" }) : ic("play", ""));
  }
  $("#wsdmeta").replaceChildren(
    h("span", { class: "chip ltr mono" }, L("ws_size") + ": " + (it.size != null ? fmtSize(it.size) : "")),
    h("span", { class: "chip ltr mono" }, L("ws_format") + ": " + (it.format || L("ws_video"))),
    h("span", { class: "chip" }, L("ws_video")));
  $("#wsdsrc").textContent = L("ws_file") + ": " + (it.file || "");
  $("#wsdsrc").title = it.file || "";
  $("#wsdprev").textContent = L("ws_preview") + ": " + (it.preview || L("ws_no_preview"));
  $("#wsdprev").title = it.preview || "";
  const b = $("#wsdimport");
  b.disabled = busy || !!imp;
  b.textContent = busy ? L("ws_importing") : imp ? L("ws_imported_chip") : L("ws_import");
  const use = $("#wsduse");
  use.hidden = !imp;
  use.disabled = !imp || !available;
  use.textContent = imp ? L("ws_use") + (s ? " · " + screenName(s) : "") : L("ws_use");
  const note = imp && !available ? { text: L("ws_err_missing"), err: true } : S.ws.msg[it.id];
  const m = $("#wsdmsg");
  m.textContent = note ? note.text : "";
  m.classList.toggle("err", !!(note && note.err));
}

function openWs(it) {
  if (!it || !it.supported) return;
  S.ws.open = it.id;
  renderWsDialog();
  const d = $("#wsdlg");
  if (d && !d.open) d.showModal();
}

// one import at a time per item; a second click while the copy runs is ignored
function importWs() {
  const it = S.ws.open == null ? null : wsItem(S.ws.open);
  if (!it || !it.supported || S.ws.busy.has(it.id) || S.ws.imported[it.id]) return;
  S.ws.busy.add(it.id);
  S.ws.msg[it.id] = { text: L("ws_importing"), err: false };
  renderWorkshop(); renderWsDialog();
  send({ cmd: "wsImport", id: it.id });
}

// assignment is explicit and goes through the existing library mechanism (`useOn` -> setCfg)
function useWs() {
  const it = S.ws.open == null ? null : wsItem(S.ws.open);
  const imp = it && it.supported && S.ws.imported[it.id], s = screen();
  if (!it || !it.supported || !imp || !s) return;
  if (!S.files.some(f => same(f.path, imp.path))) {
    S.ws.msg[it.id] = { text: L("ws_err_missing"), err: true };
    renderWsDialog();
    return;
  }
  useOn(s.id, imp.path);
  S.ws.msg[it.id] = { text: L("ws_used", { screen: screenName(s) }), err: false };
  renderWsDialog();
}

// `manual` shows the loading state; the first scan of a page also needs the full preview set.
function loadWorkshop(manual) {
  if (S.ws.scanning) return;
  const first = S.ws.state === "idle";
  S.ws.scanning = true;
  wsBusy(true);
  if (manual || first) {
    S.ws.state = "loading";
    renderWorkshop();
  }
  send({ cmd: "workshop", full: first });
}

function render() {
  if (!S.cfg) return;
  if (!S.screens.some(s => s.id === S.sel)) S.sel = (S.screens[0] || {}).id;
  applyStatic(); renderSections(); renderScreens(); renderLibBar(); renderGrid(); renderControls(); renderWorkshop(); renderWsDialog(); queuePlace();
}

// ---- messages from Rust ----
window.njw = {
  recv(m) {
    switch (m.type) {
      case "init": Object.assign(S, { cfg: m.cfg, screens: m.screens, files: m.files, folders: m.folders || [], autoRu: m.autoRu, running: m.running, version: m.version, auto: m.autostart || { mode: (m.cfg && m.cfg.autostart) || "disabled", known: true, task: "Unknown", run: "Unknown", conflict: false, needsAdmin: false, adminMember: false, error: null } }); syncWorkshopImports(); render(); send({ cmd: "ready" }); break;
      case "cfg": {
        const before = S.cfg && S.cfg.lib_sort ? S.cfg.lib_sort.key + "|" + S.cfg.lib_sort.desc : "";
        S.cfg = m.cfg; S.files = m.files; S.folders = m.folders || []; syncWorkshopImports();
        const after = S.cfg && S.cfg.lib_sort ? S.cfg.lib_sort.key + "|" + S.cfg.lib_sort.desc : "";
        if (before && after && before !== after) $("#main").scrollTo({ top: 0, behavior: "instant" });  // a new order starts at the top
        gridSig = ""; render(); break;
      }
      case "autostart": {
        const prev = S.auto && S.auto.mode;
        S.auto = { mode: m.mode || prev || "disabled", known: m.known !== false, task: m.task || "Unknown", run: m.run || "Unknown", conflict: !!m.conflict, needsAdmin: !!m.needsAdmin, adminMember: !!m.adminMember, error: m.error || null };
        const sel = $("#autostart");
        if (sel) { sel.disabled = false; sel.value = S.auto.mode; }
        const note = $("#autostart-note");
        if (note) {
          note.hidden = S.auto.known && !S.auto.conflict && !S.auto.needsAdmin;
          note.textContent = S.auto.conflict ? L("autostart_conflict")
            : !S.auto.known ? L("autostart_unknown")
            : S.auto.needsAdmin ? L(S.auto.adminMember ? "autostart_needs_admin_note" : "autostart_admin_required") : "";
        }
        if (!m.ok) alert(L(m.key || "autostart_failed") + (m.detail ? "\n\n" + m.detail : ""));
        break;
      }
      case "screens": S.screens = m.screens; render(); break;
      case "libop": {
        S.libmsg = m.ok ? L(m.key, { n: m.n }) + (m.renamed ? " · " + L("lib_msg_renamed", { n: m.renamed }) : "") + (m.failed ? " · " + L("lib_msg_failed", { n: m.failed }) : "") : L(m.key);
        $("#libmsg").textContent = S.libmsg; $("#libmsg").classList.toggle("err", !m.ok);
        clearTimeout(S.libmsgT); S.libmsgT = setTimeout(() => { S.libmsg = ""; $("#libmsg").textContent = ""; }, 8000); break;
      }
      case "thumb": {
        S.asked.delete(m.path);            // arrived (or there is no thumbnail): stop waiting
        if (!m.url) break;
        S.thumbs.set(m.path, m.url);
        const card = vg.mounted.get(m.path);
        if (card) paintCard(card, m.url);
        if (same(m.path, currentFile())) renderHero();   // the hero picture, not every card
        break;
      }
      case "workshop": {
        const w = S.ws, was = w.state;
        w.scanning = false; wsBusy(false);
        const prev = new Map(w.items.map(x => [x.id, x]));
        const items = (m.items || []).map(x => {
          const old = prev.get(x.id);
          return Object.assign({}, x, { preview_data: x.preview_sent ? (x.preview_data || null) : (old ? old.preview_data : null) });
        });
        const sig = items.map(x => x.sig || [x.id, x.title, x.file, x.size, x.format, x.preview_data ? "p" : "-"].join("|")).join("~") + "|" + !!m.steam + "|" + !!m.workshop + "|" + (m.error || "");
        w.steam = !!m.steam; w.workshop = !!m.workshop; w.error = m.error || null; w.items = items; w.state = "ok";
        const open = w.open == null ? null : wsItem(w.open);
        if (w.open != null && (!open || !open.supported)) { w.open = null; const d = $("#wsdlg"); if (d && d.open) d.close(); }
        if (sig === w.sig && was === "ok") { renderWsDialog(); break; }
        w.sig = sig;
        renderWorkshop(); renderWsDialog(); break;
      }
      case "wsimport": {        const w = S.ws, id = m.id;
        w.busy.delete(id);
        if (m.ok) {
          const name = m.name || String(m.path || "").split(/[\\/]/).pop();
          w.imported[id] = { path: m.path, name };
          w.msg[id] = { text: m.existing ? L("ws_already") : L("ws_imported", { name }), err: false };
        } else {
          w.msg[id] = { text: L(m.key), err: true };
        }
        renderWorkshop(); renderWsDialog(); break;
      }
    }
  },
  state: S, send, L,
};

// ---- wiring ----
// compact rail: only the current language shows, so a press moves on to the next one
$("#lang").addEventListener("click", e => {
  const b = e.target.closest("button"); if (!b) return;
  const order = ["Auto", "Ru", "En"];
  setCfg(["lang"], compact() ? order[(order.indexOf(S.cfg.lang) + 1) % order.length] : b.dataset.v);
});
let navTok = 0, navAnims = [], navPending = false;
$("#theme").addEventListener("click", e => {
  const b = e.target.closest("button"); if (!b) return;
  const order = ["Auto", "Light", "Dark"];
  setTheme(compact() ? order[(order.indexOf(S.cfg.theme || "Auto") + 1) % order.length] : b.dataset.v);
});
function openSection(sec) {
  if (sec === S.sec && !navPending) return;
  if (sec !== "workshop") wsStop();
  navAnims.forEach(a => a.cancel()); navAnims = [];
  const tok = ++navTok, dir = Math.sign(SECS.indexOf(sec) - SECS.indexOf(S.sec)) || 1, old = $("#s-" + S.sec), head = $("#head .head-row > div");
  $$("#sections button").forEach(b => { b.setAttribute("aria-selected", String(b.dataset.sec === sec)); b.tabIndex = b.dataset.sec === sec ? 0 : -1; });
  const out = [old, head].map(e => fx(e, { o: 1, y: 0 }, { o: 0, y: -6 * dir }, 90, "ease-in", { fill: "forwards" }));
  navAnims = out; navPending = true;
  Promise.all(out.map(a => a.finished)).then(() => {
    if (tok !== navTok) return;
    navPending = false;
    out.forEach(a => a.cancel());
    S.sec = sec; render();
    if (sec === "workshop") { wsStart(); loadWorkshop(false); }
    else { wsStop(); }
    $("#main").scrollTo({ top: 0, behavior: "instant" });
    navAnims = [fx($("#s-" + sec), { o: 0, y: 10 * dir }, { o: 1, y: 0 }, 260, EASE), fx(head, { o: 0, y: 6 * dir }, { o: 1, y: 0 }, 260, EASE)];
  }, () => {});
}
$("#sections").addEventListener("click", e => { const b = e.target.closest("[data-sec]"); if (b) openSection(b.dataset.sec); });
// rail keys: Up / Down move and select, Home / End jump
$("#sections").addEventListener("keydown", e => {
  const d = { ArrowDown: 1, ArrowUp: -1 }[e.key], i = SECS.indexOf(S.sec);
  const n = d ? (i + d + SECS.length) % SECS.length : e.key === "Home" ? 0 : e.key === "End" ? SECS.length - 1 : -1;
  if (n < 0) return;
  e.preventDefault(); openSection(SECS[n]); $("#sections [data-sec=" + SECS[n] + "]").focus();
});
for (const id of ["b-folder", "b-folder2"]) $("#" + id).onclick = () => send({ cmd: "pickFolder", ru: isRu() });
$("#b-default").onclick = () => send({ cmd: "defaultFolder" });
for (const id of ["b-add", "b-add2"]) $("#" + id).onclick = () => send({ cmd: "addFiles", ru: isRu() });
$("#wsopen").onclick = () => send({ cmd: "openWorkshop" });
$("#wsrefresh").onclick = () => loadWorkshop(true);
$("#wsfilter").addEventListener("click", e => {
  const b = e.target.closest("[data-wsf]"); if (!b) return;
  S.ws.filter = b.dataset.wsf; renderWorkshop();
});
$("#wssort").addEventListener("click", e => {
  const b = e.target.closest("[data-wss]"); if (!b) return;
  S.ws.sort = b.dataset.wss; renderWorkshop();
});
$("#wsdclose").onclick = () => $("#wsdlg").close();
$("#wsdimport").onclick = importWs;
$("#wsduse").onclick = useWs;
$("#wsdlg").addEventListener("close", () => {
  S.ws.open = null;
  // drop the dialog's <img> and its data URL: nothing else needs the picture after closing
  const th = $("#wsdthumb");
  delete th.dataset.src;
  th.replaceChildren();
});
document.addEventListener("visibilitychange", () => {
  if (!document.hidden && S.sec === "workshop") loadWorkshop(false);
});
addEventListener("beforeunload", wsStop);
$("#wsdlg").addEventListener("click", e => { if (e.target === $("#wsdlg")) $("#wsdlg").close(); });
$("#b-pause").onclick = () => setCfg(["paused"], !S.cfg.paused);
$("#libq").oninput = e => { S.q = e.target.value; $("#main").scrollTo({ top: 0, behavior: "instant" }); renderGrid(); };
$("#sortkey").onchange = e => setCfg(["lib_sort", "key"], e.target.value);
$("#sortdir").onclick = () => { const so = S.cfg.lib_sort; if (so.key === "Random") { $("#main").scrollTo({ top: 0, behavior: "instant" }); setCfg(["lib_sort", "key"], "Random"); } else setCfg(["lib_sort", "desc"], !so.desc); };
$("#fit").onchange = e => {
  const s = screen(), v = e.target.value; if (!s) return;
  if (v === "Span") { const f = currentFile(); S.screens.forEach(x => { setCfg(["screens", x.id, "fit"], "Span"); if (f) setCfg(["screens", x.id, "file"], f); }); }
  else setCfg(["screens", s.id, "fit"], v);
};
$("#zoom").oninput = e => { $("#zoomv").textContent = e.target.value + "%"; };
document.addEventListener("input", e => { if (e.target.matches("input[type=range]")) fillRange(e.target); });
$("#zoom").onchange = e => { const s = screen(); if (s) setCfg(["screens", s.id, "zoom"], Number(e.target.value)); };
$("#bgc").onchange = e => { const s = screen(); if (s) setCfg(["screens", s.id, "bg"], e.target.value); };
$("#blur").onchange = e => { const s = screen(); if (s) setCfg(["screens", s.id, "blur"], e.target.checked); };
$$("select[data-act]").forEach(sel => { sel.onchange = () => setCfg(sel.dataset.act.split("."), sel.value); });
$("#vol").oninput = e => { $("#volv").textContent = e.target.value + "%"; };
$("#vol").onchange = e => setCfg(["audio", "volume"], +e.target.value);
$("#smute").onchange = e => { const s = screen(); if (s) setCfg(["screens", s.id, "muted"], e.target.checked); };
$("#svol").oninput = e => { $("#svolv").textContent = e.target.value + "%"; };
$("#svol").onchange = e => { const s = screen(); if (s) setCfg(["screens", s.id, "volume"], +e.target.value); };
$("#svolf").onclick = () => { const s = screen(); if (s) setCfg(["screens", s.id, "volume"], null); };
$$("input[data-k]").forEach(i => i.addEventListener("change", () => setCfg(i.dataset.k.split("."), i.checked)));
const autoSel = $("#autostart");
if (autoSel) autoSel.addEventListener("change", () => {
  const want = autoSel.value;
  if (!["disabled", "standard", "fast"].includes(want)) return;
  autoSel.disabled = true;  // wait for Rust to verify both Windows mechanisms
  send({ cmd: "set", path: ["autostart"], value: want });
});
$("#b-quit").onclick = () => send({ cmd: "quit" });
$("#b-close").onclick = () => send({ cmd: "close" });

// keyboard: Esc closes; arrows move through the grid (Enter/Space press the focused card)
document.addEventListener("keydown", e => {
  if (e.key === "Escape") { if ($("#wsdlg").open) return; if (!ctx.hidden) hideMenu(); else if (!$("#dlg").open) send({ cmd: "close" }); return; }
  if (e.key === "Delete" && !e.target.closest("input,select,textarea,dialog")) {
    const it = document.activeElement && document.activeElement.closest && document.activeElement.closest("#grid .item");
    const paths = S.picked.size ? [...S.picked] : it ? [it.dataset.path] : [];
    if (paths.length) { removeFiles(paths); e.preventDefault(); }
    return;
  }
  const it = document.activeElement && document.activeElement.closest && document.activeElement.closest(".item:not(.biz)");
  if (!it || !e.key.startsWith("Arrow") || !it.closest("#grid")) return;
  const i = vg.list.findIndex(f => f.path === it.dataset.path);
  if (i < 0) return;
  const cols = vg.cols || 1;
  const d = { ArrowRight: 1, ArrowLeft: -1, ArrowDown: cols, ArrowUp: -cols }[e.key];
  const j = i + d;
  if (j < 0 || j >= vg.list.length) return;
  e.preventDefault(); focusGridIndex(j);
});
["dragenter", "dragover"].forEach(t => document.addEventListener(t, () => document.body.classList.add("dragover")));
["dragleave", "drop"].forEach(t => document.addEventListener(t, () => document.body.classList.remove("dragover")));

// ---- logo intro: once per window open, skippable; state loading (below) never waits for it ----
let intro = null, introPending = false, introBoot = 0;
function endIntro(fast) {
  if (!intro) return;
  const root = document.documentElement, { anims, retarget } = intro; intro = null;
  clearTimeout(retarget);
  anims.forEach(a => a.cancel());
  root.classList.remove("intro-on", "rm");
  if (fast) $(".app").animate({ opacity: [0, 1] }, { duration: 150, easing: "ease-out" });
}
function startIntro(paused) {
  introPending = false;
  introBoot++;
  const root = document.documentElement, app = $(".app");
  if (intro) endIntro(false);
  if (RMQ.matches) { root.classList.add("rm"); root.classList.add("intro-on"); app.animate({ opacity: [0, 1] }, { duration: 150, easing: "ease-out" }).finished.finally(() => root.classList.remove("intro-on", "rm")); return; }
  root.classList.remove("rm"); root.classList.add("intro-on");
  const g = id => document.getElementById(id), anims = [];
  const add = (el, kf, o) => { const a = el.animate(kf, Object.assign({ fill: "both", easing: EASE }, o)); anims.push(a); return a; };
  // 1. the tile settles in
  add(g("il-body"), [{ opacity: 0, transform: "scale(.88)" }, { opacity: 1, transform: "scale(1)" }], { duration: 300 });
  // 2. the inner glow swells while the drop gathers, then clears
  add(g("il-glow"), [{ opacity: 0 }, { opacity: .9 }], { duration: 260, delay: 120 });
  add(g("il-glow"), [{ opacity: .9 }, { opacity: 0 }], { duration: 360, delay: 560, fill: "forwards" });
  // 3. the drop gathers on the underside of the right leaf, stretches under its own weight,
  //    breaks off, falls and is gone before it reaches the bottom edge of the tile
  add(g("il-drop"), [
    { offset: 0.00, transform: "translate(0px,0px) scale(.26,.32)", opacity: 0, easing: "cubic-bezier(.3,.7,.4,1)" },
    { offset: 0.12, transform: "translate(0px,0px) scale(.68,.76)", opacity: 1, easing: "cubic-bezier(.3,.72,.4,1)" },
    { offset: 0.34, transform: "translate(0px,0px) scale(1,1)", opacity: 1, easing: "cubic-bezier(.42,0,.6,1)" },
    { offset: 0.44, transform: "translate(0px,2px) scale(.9,1.16)", opacity: 1, easing: "cubic-bezier(.36,0,.62,1)" },
    { offset: 0.52, transform: "translate(0px,4px) scale(.84,1.34)", opacity: 1, easing: "cubic-bezier(.4,0,.85,.62)" },
    { offset: 0.57, transform: "translate(0px,6px) scale(.9,1.42)", opacity: 1, easing: "cubic-bezier(.42,0,.95,.6)" },
    { offset: 0.61, transform: "translate(0px,15px) scale(1.06,.9)", opacity: 1, easing: "cubic-bezier(.2,.7,.6,1)" },
    { offset: 0.72, transform: "translate(0px,52px) scale(1,1.1)", opacity: 1, easing: "cubic-bezier(.32,0,.84,.92)" },
    { offset: 0.86, transform: "translate(0px,104px) scale(1.02,1.12)", opacity: 1, easing: "cubic-bezier(.4,0,.8,1)" },
    { offset: 0.94, transform: "translate(0px,128px) scale(1.02,1.1)", opacity: .55, easing: "linear" },
    { offset: 1.00, transform: "translate(0px,146px) scale(1.02,1.08)", opacity: 0 }
  ], { duration: 640, delay: 120, easing: "linear" });
  // 4. the right leaf carrying the drop bends under its weight, then springs back when it breaks off
  add(g("il-leaf-r"), [
    { offset: 0.00, transform: "rotate(0deg)", easing: "linear" },
    { offset: 0.16, transform: "rotate(0deg)", easing: "cubic-bezier(.4,0,.6,1)" },
    { offset: 0.44, transform: "rotate(1.7deg)", easing: "cubic-bezier(.4,0,.6,1)" },
    { offset: 0.56, transform: "rotate(2.6deg)", easing: "cubic-bezier(.4,0,.6,1)" },
    { offset: 0.66, transform: "rotate(-1.1deg)", easing: "cubic-bezier(.2,.7,.3,1)" },
    { offset: 0.76, transform: "rotate(.7deg)", easing: "cubic-bezier(.36,0,.42,1)" },
    { offset: 0.88, transform: "rotate(-.3deg)", easing: "cubic-bezier(.4,0,.4,1)" },
    { offset: 1.00, transform: "rotate(0deg)" }
  ], { duration: 640, delay: 120, easing: "linear" });
  // 5. the other leaf barely answers so the pair does not look glued together
  add(g("il-leaf-l"), [
    { offset: 0.00, transform: "rotate(0deg)", easing: "linear" },
    { offset: 0.30, transform: "rotate(0deg)", easing: "cubic-bezier(.4,0,.6,1)" },
    { offset: 0.56, transform: "rotate(-.9deg)", easing: "cubic-bezier(.4,0,.6,1)" },
    { offset: 0.72, transform: "rotate(.4deg)", easing: "cubic-bezier(.36,0,.42,1)" },
    { offset: 0.90, transform: "rotate(-.15deg)", easing: "cubic-bezier(.4,0,.4,1)" },
    { offset: 1.00, transform: "rotate(0deg)" }
  ], { duration: 640, delay: 120, easing: "linear" });
  // 6. stem and bloom give a little so the junction does not tear
  add(g("il-stem"), [
    { offset: 0.00, transform: "rotate(0deg)", easing: "linear" },
    { offset: 0.20, transform: "rotate(0deg)", easing: "cubic-bezier(.4,0,.6,1)" },
    { offset: 0.56, transform: "rotate(.8deg)", easing: "cubic-bezier(.4,0,.55,1)" },
    { offset: 0.70, transform: "rotate(-.35deg)", easing: "cubic-bezier(.3,0,.45,1)" },
    { offset: 1.00, transform: "rotate(0deg)" }
  ], { duration: 640, delay: 120, easing: "linear" });
  add(g("il-petals"), [
    { offset: 0.00, transform: "rotate(0deg)", easing: "linear" },
    { offset: 0.32, transform: "rotate(0deg)", easing: "cubic-bezier(.4,0,.55,1)" },
    { offset: 0.62, transform: "rotate(-1deg)", easing: "cubic-bezier(.4,0,.55,1)" },
    { offset: 0.78, transform: "rotate(.4deg)", easing: "cubic-bezier(.34,0,.42,1)" },
    { offset: 0.92, transform: "rotate(-.15deg)", easing: "cubic-bezier(.4,0,.4,1)" },
    { offset: 1.00, transform: "rotate(0deg)" }
  ], { duration: 640, delay: 120, easing: "linear" });
  // 7. the whole sprig settles a hair after the drop is gone
  add(g("il-sprig"), [
    { offset: 0.00, transform: "translateY(0px)", easing: "linear" },
    { offset: 0.55, transform: "translateY(0px)", easing: "cubic-bezier(.4,0,.5,1)" },
    { offset: 0.68, transform: "translateY(1.4px)", easing: "cubic-bezier(.4,0,.45,1)" },
    { offset: 0.84, transform: "translateY(-.5px)", easing: "cubic-bezier(.4,0,.4,1)" },
    { offset: 1.00, transform: "translateY(0px)" }
  ], { duration: 640, delay: 120, easing: "linear" });
  // 8. the logo glides onto the rail's logo (shared element), the backdrop clears and the UI rises in.
  //    A plain HTML wrapper carries the glide so the animated element is a simple box; the target is
  //    measured just before the glide is due, since the rail subtitle can settle after first paint.
  const fly = g("intro-fly");
  const a0 = fly.getBoundingClientRect();
  const aCx = a0.left + a0.width / 2, aCy = a0.top + a0.height / 2, aw = a0.width || 176;
  const glideKf = () => {
    // The rail logo is measured while .app still holds its pre-rise offset (frame(0,8)), so remove
    // the app's current translation to aim at the logo's final, settled place.
    let ox = 0, oy = 0;
    const mt = getComputedStyle(app).transform;
    if (mt && mt !== "none" && typeof DOMMatrixReadOnly === "function") {
      const m = new DOMMatrixReadOnly(mt); ox = m.m41; oy = m.m42;
    }
    const t = $(".brand svg").getBoundingClientRect();
    const dx = t.left - ox + t.width / 2 - aCx, dy = t.top - oy + t.height / 2 - aCy, sc = t.width / aw;
    return [{ transform: "translate(0,0) scale(1)" }, { transform: `translate(${dx}px,${dy}px) scale(${sc})` }];
  };
  const glide = add(fly, glideKf(), { duration: 320, delay: 760, fill: "forwards" });
  const retarget = setTimeout(() => { if (glide.effect) glide.effect.setKeyframes(glideKf()); }, 720);
  add(g("intro-bg"), [{ opacity: 1 }, { opacity: 0 }], { duration: 320, delay: 760, fill: "forwards" });
  add(app, [frame(0, 8), frame(1, 0)], { duration: 300, delay: 830 });
  intro = { anims, retarget };
  if (paused) anims.forEach(x => x.pause());
  else Promise.allSettled(anims.map(x => x.finished)).then(() => { if (intro && intro.anims === anims) endIntro(false); });
}
// The first settings window can be created before WebView2 presents its first frame. Starting the
// intro at parse time then lets the whole timeline run with nothing on screen, which looks like a
// skipped intro on the very first open. Wait for a visible, presented frame instead; an explicit
// replay through the test API always wins over this pending start.
function bootIntro() {
  const token = ++introBoot;
  introPending = true;
  const tryStart = () => {
    if (!introPending || token !== introBoot || intro) return;
    if (document.visibilityState !== "visible") return;
    requestAnimationFrame(() => requestAnimationFrame(() => {
      if (introPending && token === introBoot && !intro && document.visibilityState === "visible") startIntro();
    }));
  };
  document.addEventListener("visibilitychange", tryStart);
  tryStart();
}
// any click or key skips it; Esc / keys must not reach the window while it plays
const skipIntro = e => {
  if (!intro && !introPending) return;
  if (e.type === "keydown" && ["Shift", "Control", "Alt", "Meta"].includes(e.key)) return;
  e.preventDefault(); e.stopImmediatePropagation();
  if (!intro) { introPending = false; introBoot++; document.documentElement.classList.remove("intro-on", "rm"); return; }
  endIntro(true);
};
addEventListener("pointerdown", skipIntro, true); addEventListener("keydown", skipIntro, true);
// dev / test: replay paused, then seek to a time (ms) to take a deterministic frame
window.njw.introPlay = startIntro;
window.njw.introSeek = ms => { if (intro) intro.anims.forEach(x => { x.pause(); x.currentTime = ms; }); };
$$(".seg").forEach(x => segRO.observe(x));
window.__introOwned = true;
bootIntro();
send({ cmd: "get" });
