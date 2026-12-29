"use strict";

// The Logcat tab. The Rust side streams `adb logcat` from the ticked phones
// into one buffer; this reads it (get_logcat, which waits for new lines), keeps up to LC_MAX lines and
// does all the filtering here, so a filter change shows at once. Only the
// rows on screen are in the DOM.
//
// Lines are numbered from 0 as they arrive; `lc.view` holds the numbers of
// the lines shown, in order. Uses $, esc, put, invoke, state and the phone
// name helpers from app.js.

const LC_MAX = 20000;
const LC_ROW = 20; // px, keep in step with .lc-row in style.css
const LC_TAG = 140; // px, the Tag column until it is resized
const LC_TAG_MIN = 60; // px, as in --lc-grid in style.css
const LC_PACE = 33; // ms between reads while lines keep coming; the first one after a quiet spell shows at once
const LC_PACE_HIDDEN = 250; // the same while the tab or window isn't visible
const LC_LEVELS = ["V", "D", "I", "W", "E", "F"];
const LC_RANK = { V: 0, D: 1, I: 2, W: 3, E: 4, F: 5 };
const LC_COLORS = ["#5b9cff", "#e86bb8", "#2ec4b6", "#ff8c42", "#a78bfa", "#c9b458"];
const LC_STORE = "adbqr.logcat";
const LC_TAB_STORE = "adbqr.tab";
const LC_BUILTIN = [
  { name: "Crashes and ANRs", text: "is:crash", level: "V" },
  { name: "Errors only", text: "", level: "E" },
];

const lc = {
  tab: "devices",
  lines: [],
  base: 0, // number of lines[0]
  seen: 0, // lines read from the Rust side so far
  drainUntil: 0,
  clears: 0, // bumped when a Clear starts and when it's done; a read during one is thrown away
  clearing: 0, // Clears not done yet
  procsVersion: 0,
  procs: new Map(), // stream id -> Map(pid -> process name)
  packages: [],
  view: [],
  matches: [], // Highlight mode: numbers of the lines that match
  matchAt: -1,
  crashes: [],
  unseenCrashes: 0,
  gen: 1, // bumped by every refilter; line.h === gen marks a match
  ctx: new Map(), // stream id -> { before: [line numbers], after: count }
  open: new Map(), // stream id -> the crash whose stack trace is still arriving
  paused: false,
  pausedAt: 0, // first line number not yet filtered while paused
  follow: true, // the Jump to bottom checkbox: whether new lines may move the list
  erase: true, // the Clear on phone too checkbox
  tail: true, // following right now; never while `follow` is off
  top: 0, // scroll position last seen or set, to tell scrolling up from following
  place: null, // { n, off }: line at the top of the list while not following, kept until the next scroll
  sel: null, // { a: anchor, b: focus } line numbers
  filter: { text: "", regex: false, cs: false, level: "V", pkg: "", mode: "filter", ctx: 0 },
  q: null,
  qError: null,
  minRank: 0,
  phones: [],
  watched: new Set(),
  labels: new Map(), // stream id -> { name, short }
  presets: [],
  tagWidth: LC_TAG, // px
  saving: false,
  saved: null, // { ok, text, path }
  repaint: false,
  remark: false,
};

const lcLine = (n) => lc.lines[n - lc.base];
const lcFmt = (n) => n.toLocaleString("en-US");
const lcColor = (id) => LC_COLORS[id % LC_COLORS.length];

function lcLoad() {
  try {
    const saved = JSON.parse(localStorage.getItem(LC_STORE) || "{}");
    if (saved.filter) Object.assign(lc.filter, saved.filter);
    if (Array.isArray(saved.presets)) lc.presets = saved.presets;
    if (saved.tagWidth >= LC_TAG_MIN) lc.tagWidth = Number(saved.tagWidth);
    lc.erase = saved.erase !== false;
    if (saved.follow === false) lc.follow = lc.tail = false;
    const tab = localStorage.getItem(LC_TAB_STORE);
    lc.tab = ["logcat", "remote"].includes(tab) ? tab : "devices";
  } catch (_) {}
}

function lcSave() {
  try {
    localStorage.setItem(LC_STORE, JSON.stringify({ filter: lc.filter, presets: lc.presets, follow: lc.follow, erase: lc.erase, tagWidth: lc.tagWidth }));
  } catch (_) {}
}

// ---------- query ----------

function lcEscape(s) {
  return s.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

/** Splits the filter text into words, keeping quoted parts together: tag:"My Tag". */
function lcWords(text) {
  return text.match(/(?:[^\s"]+|"[^"]*"?)+/g) || [];
}

function lcUnquote(s) {
  return s.replace(/^"|"$/g, "");
}

const LC_KEYS = {
  tag: "tag", msg: "msg", message: "msg", package: "pkg", pkg: "pkg", app: "pkg",
  pid: "pid", tid: "tid", dev: "dev", device: "dev", phone: "dev", level: "level", is: "is", age: "age",
};

/**
 * Compiles the filter text into { test(line), mark: RegExp|null, usesPkg, usesAge },
 * or throws an Error with a message for the user.
 */
function lcCompile(text, regex, cs) {
  const flags = cs ? "" : "i";
  if (!text.trim()) return null;
  if (regex) {
    const re = new RegExp(text, flags);
    return { test: (l) => re.test(l.m) || re.test(l.g), mark: new RegExp(text, flags + "g"), usesPkg: false, usesAge: false };
  }
  const groups = [[]];
  const marks = [];
  let usesPkg = false;
  let usesAge = false;
  for (let word of lcWords(text)) {
    if (word === "|") {
      groups.push([]);
      continue;
    }
    let neg = false;
    if (word.length > 1 && word[0] === "-") {
      neg = true;
      word = word.slice(1);
    }
    const m = /^([a-z]+)([=~]?):(.*)$/i.exec(word);
    const key = m && LC_KEYS[m[1].toLowerCase()];
    const op = key ? m[2] : "";
    const value = lcUnquote(key ? m[3] : word);
    if (!value) continue;
    let test;
    const matcher = () => {
      const src = op === "~" ? value : op === "=" ? `^${lcEscape(value)}$` : lcEscape(value);
      const re = new RegExp(src, flags);
      if (!neg && (!key || key === "tag" || key === "msg")) marks.push(op === "~" ? value : lcEscape(value));
      return re;
    };
    switch (key || "text") {
      case "text": {
        const re = matcher();
        test = (l) => re.test(l.m) || re.test(l.g);
        break;
      }
      case "tag": {
        const re = matcher();
        test = (l) => re.test(l.g);
        break;
      }
      case "msg": {
        const re = matcher();
        test = (l) => re.test(l.m);
        break;
      }
      case "pkg": {
        const re = matcher();
        usesPkg = true;
        test = (l) => {
          const name = lcProc(l);
          return name != null && re.test(name);
        };
        break;
      }
      case "dev": {
        const re = matcher();
        test = (l) => {
          const label = lc.labels.get(l.d);
          return !!label && (re.test(label.name) || re.test(label.serialno));
        };
        break;
      }
      case "pid":
      case "tid": {
        const num = Number(value);
        if (!Number.isInteger(num)) throw new Error(`${m[1]}: needs a number, not "${value}"`);
        test = key === "pid" ? (l) => l.p === num : (l) => l.t === num;
        break;
      }
      case "level": {
        const rank = LC_RANK[value[0].toUpperCase()];
        if (rank == null) throw new Error(`level: is one of V, D, I, W, E, F, not "${value}"`);
        test = (l) => (LC_RANK[l.l] ?? 2) >= rank;
        break;
      }
      case "is": {
        const what = value.toLowerCase();
        if (what === "crash") test = (l) => !!l.cr;
        else if (what === "stacktrace") test = (l) => /^\s*(at |Caused by: |\.\.\. \d+ more|#\d+ pc )/.test(l.m);
        else throw new Error(`is: is crash or stacktrace, not "${value}"`);
        break;
      }
      case "age": {
        const a = /^(\d+(?:\.\d+)?)(s|m|h|d)$/i.exec(value);
        if (!a) throw new Error(`age: looks like 30s, 5m, 2h or 1d, not "${value}"`);
        const ms = Number(a[1]) * { s: 1e3, m: 6e4, h: 36e5, d: 864e5 }[a[2].toLowerCase()];
        usesAge = true;
        test = (l) => l.at >= Date.now() - ms;
        break;
      }
    }
    groups[groups.length - 1].push(neg ? (l) => !test(l) : test);
  }
  const used = groups.filter((g) => g.length);
  if (!used.length) return null;
  return {
    test: (l) => used.some((g) => g.every((t) => t(l))),
    mark: marks.length ? new RegExp(marks.join("|"), flags + "g") : null,
    usesPkg,
    usesAge,
  };
}

// ---------- filtering ----------

function lcProc(l) {
  return lc.procs.get(l.d)?.get(l.p);
}

/** The app a process belongs to: com.example.app:remote -> com.example.app. */
function lcPackageOf(name) {
  return name ? name.split(":")[0] : null;
}

// Answers by process name, worked out once per name: a refilter asks for every line.
let lcPkgCache = { want: null, pkgs: null, names: new Map() };

function lcPkgMatch(l) {
  const want = lc.filter.pkg.trim();
  if (!want) return true;
  const name = lcProc(l);
  if (!name) return false;
  let c = lcPkgCache;
  if (c.want !== want || c.pkgs !== lc.packages) {
    const exact = lc.packages.includes(want);
    c = lcPkgCache = { want, pkgs: lc.packages, exact, lower: want.toLowerCase(), names: new Map() };
  }
  let ok = c.names.get(name);
  if (ok === undefined) {
    ok = name === want || name.startsWith(want + ":") || (!c.exact && name.toLowerCase().includes(c.lower));
    c.names.set(name, ok);
  }
  return ok;
}

/** Whether a line's app is known differently in `procs` than in lc.procs. */
function lcProcsChanged(procs) {
  const changed = new Map(); // stream id -> Set of pids
  for (const p of procs) {
    const before = lc.procs.get(p.id);
    const pids = new Set();
    for (const [pid, name] of p.list) if (before?.get(pid) !== name) pids.add(pid);
    if (before) {
      const now = new Set(p.list.map(([pid]) => pid));
      for (const pid of before.keys()) if (!now.has(pid)) pids.add(pid);
    }
    if (pids.size) changed.set(p.id, pids);
  }
  return changed.size ? (l) => !!changed.get(l.d)?.has(l.p) : null;
}

/** Phone, level and app: lines failing these are never shown, in either mode. */
function lcPasses(l) {
  return lc.watched.has(l.d) && (LC_RANK[l.l] ?? 2) >= lc.minRank && lcPkgMatch(l);
}

function lowerBound(arr, n) {
  let lo = 0;
  let hi = arr.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (arr[mid] < n) lo = mid + 1;
    else hi = mid;
  }
  return lo;
}

/** Adds line `n` to the view if it should be shown. Lines arrive in order. */
function lcConsider(n) {
  const l = lcLine(n);
  if (!lcPasses(l)) return;
  const q = lc.q;
  if (!q) {
    lc.view.push(n);
    return;
  }
  const hit = q.test(l);
  if (hit) l.h = lc.gen;
  if (lc.filter.mode === "highlight") {
    lc.view.push(n);
    if (hit) lc.matches.push(n);
    return;
  }
  const around = lc.filter.ctx;
  let c = lc.ctx.get(l.d);
  if (!c) lc.ctx.set(l.d, (c = { before: [], after: 0 }));
  if (hit) {
    // Lines before it from the same phone; other phones' lines may have come in between.
    for (const b of c.before) lc.view.splice(lowerBound(lc.view, b), 0, b);
    c.before = [];
    lc.view.push(n);
    c.after = around;
  } else if (c.after > 0) {
    c.after--;
    lc.view.push(n);
  } else if (around > 0) {
    c.before.push(n);
    if (c.before.length > around) c.before.shift();
  }
}

/** Rebuilds the view after the filter changed, keeping the same lines on screen. */
function lcRefilter() {
  lcNoteScroll();
  lcKeepPlace();
  const match = lc.matches[lc.matchAt];
  lc.gen++;
  lc.view = [];
  lc.matches = [];
  lc.matchAt = -1;
  lc.ctx.clear();
  const end = lc.paused ? lc.pausedAt : lc.base + lc.lines.length;
  for (let n = lc.base; n < end; n++) lcConsider(n);
  if (match != null) {
    const m = lowerBound(lc.matches, match);
    if (lc.matches[m] === match) lc.matchAt = m;
  }
  lcSizeList();
  lcRestoreScroll();
  lcPaintSoon(true);
}

function lcSetQuery() {
  const input = $("lc-query");
  try {
    lc.q = lcCompile(lc.filter.text, lc.filter.regex, lc.filter.cs);
    lc.qError = null;
  } catch (err) {
    lc.qError = err.message.replace(/^Invalid regular expression: /, "");
  }
  input.classList.toggle("bad", !!lc.qError);
  input.title = lc.qError || "";
  lcRefilter();
  lcRenderControls();
}

// ---------- crashes ----------

const LC_CRASH_LABEL = { crash: "Crash", native: "Native crash", anr: "ANR" };

/** Notices crashes, native crashes and ANRs, and marks their lines for is:crash. */
function lcDetect(l, n) {
  if (lcCrashStart(l, n)) return;
  const o = lc.open.get(l.d);
  if (!o) return;
  // The block ends after this many more lines from the phone.
  if (--o.left <= 0) lc.open.delete(l.d);
  if ((o.anyPid || l.p === o.pid) && o.tags.includes(l.g)) {
    l.cr = true;
    const r = o.rec;
    if (r.kind === "crash") {
      if (l.m.startsWith("Process: ")) r.pkg = l.m.slice(9).split(",")[0];
      else if (!r.detail) r.detail = l.m;
    } else if (r.kind === "anr" && l.m.startsWith("Reason: ")) {
      r.detail = l.m.slice(8);
    }
  }
}

/** Starts a crash record if `l` is the first line of one. */
function lcCrashStart(l, n) {
  let rec = null;
  let open = null;
  if (l.g === "AndroidRuntime" && l.m.startsWith("FATAL EXCEPTION")) {
    rec = { kind: "crash", pkg: lcProc(l) || "", detail: "" };
    open = { pid: l.p, tags: ["AndroidRuntime"], left: 300 };
  } else if ((l.g === "libc" || l.g === "DEBUG") && /Fatal signal \d+/.test(l.m)) {
    const proc = /pid \d+ \(([^)]+)\)/.exec(l.m);
    const sig = /\((SIG\w+)\)/.exec(l.m);
    rec = { kind: "native", pkg: proc ? proc[1] : lcProc(l) || "", detail: sig ? sig[1] : "" };
    open = { anyPid: true, tags: ["DEBUG", "crash_dump32", "crash_dump64", "tombstoned", "libc"], left: 600 };
  } else if (l.g === "ActivityManager" && l.m.startsWith("ANR in ")) {
    rec = { kind: "anr", pkg: l.m.slice(7).split(/[\s(]/)[0], detail: "" };
    open = { pid: l.p, tags: ["ActivityManager"], left: 40 };
  }
  if (!rec) return false;
  l.cr = true;
  Object.assign(rec, { n, d: l.d, w: l.w });
  lc.crashes.push(rec);
  if (lc.tab !== "logcat") lc.unseenCrashes++;
  open.rec = rec;
  lc.open.set(l.d, open);
  lc.remark = true;
  return true;
}

// ---------- reading lines ----------

let lcPolling = false;
let lcPollTimer = 0;

async function lcPoll() {
  if (lcPolling) return;
  clearTimeout(lcPollTimer);
  const live = lc.phones.some((p) => p.watched);
  if (!live && Date.now() > lc.drainUntil) return;
  lcPolling = true;
  const start = performance.now();
  const clears = lc.clears;
  let more = false;
  let failed = false;
  try {
    const chunk = await invoke("get_logcat", { from: lc.seen, procsVersion: lc.procsVersion });
    // Lines already filtered whose app just became known (or changed) are
    // filtered again; the process lists change every few seconds, mostly for
    // processes with no lines here, and refiltering every line isn't free.
    let refilter = false;
    if (chunk.procs) {
      const changed = (lc.filter.pkg || lc.q?.usesPkg) && lcProcsChanged(chunk.procs);
      refilter = !!changed && lc.lines.some(changed);
      const exact = lc.packages.includes(lc.filter.pkg);
      lc.procsVersion = chunk.procsVersion;
      for (const p of chunk.procs) lc.procs.set(p.id, new Map(p.list));
      lcUpdatePackages();
      // A partly typed app name that became a whole one matches differently.
      if (lc.filter.pkg && exact !== lc.packages.includes(lc.filter.pkg)) refilter = true;
    }
    // Read around a Clear, it may hold cleared lines; new ones are read again next time.
    if (!lc.clearing && clears === lc.clears) {
      lc.seen = chunk.first + chunk.lines.length;
      more = lc.seen < chunk.total;
      if (chunk.lines.length) lcAdd(chunk.lines);
    }
    if (refilter) lcRefilter();
  } catch (err) {
    failed = true; // the interval below tries again
    console.error(err);
  } finally {
    lcPolling = false;
  }
  if (failed) return;
  const pace = lc.tab === "logcat" && !document.hidden ? LC_PACE : LC_PACE_HIDDEN;
  lcPollTimer = setTimeout(lcPoll, more ? 0 : Math.max(0, pace - (performance.now() - start)));
}

/** Forgets the lines on the Rust side too, including those not read yet or still on their way. */
async function lcClear() {
  lc.clears++;
  lc.clearing++;
  try {
    lc.seen = Math.max(lc.seen, await invoke("clear_logcat"));
  } catch (err) {
    console.error(err);
  } finally {
    lc.clears++;
    lc.clearing--;
  }
  if (!lc.erase) return;
  try {
    await invoke("erase_logcat");
  } catch (err) {
    lc.saved = { ok: false, text: String(err) };
    lcRenderStatus();
  }
}

function lcAdd(lines) {
  lcNoteScroll(); // before the list grows: a scroll event may still be on its way
  const now = Date.now();
  const start = lc.base + lc.lines.length;
  for (let i = 0; i < lines.length; i++) {
    const l = lines[i];
    l.at = now;
    lc.lines.push(l);
    lcDetect(l, start + i);
  }
  if (!lc.paused) {
    for (let n = start; n < start + lines.length; n++) lcConsider(n);
  }
  lcTrim();
  lcSizeList();
  if (lc.tail && !lc.paused) lcToBottom();
  lcPaintSoon(true);
  lcRenderCrashes();
}

/** Drops the oldest lines past LC_MAX, a thousand or more at a time. */
function lcTrim() {
  const extra = lc.lines.length - LC_MAX;
  if (extra < 1000) return;
  lc.lines.splice(0, extra);
  lc.base += extra;
  const cut = lowerBound(lc.view, lc.base);
  lc.view.splice(0, cut);
  const list = $("lc-list");
  if (!lc.tail) lcScrollTo(Math.max(0, list.scrollTop - cut * LC_ROW));
  const mcut = lowerBound(lc.matches, lc.base);
  lc.matches.splice(0, mcut);
  if (lc.matchAt >= 0) lc.matchAt = Math.max(-1, lc.matchAt - mcut);
  lc.crashes = lc.crashes.filter((c) => c.n >= lc.base);
  for (const c of lc.ctx.values()) c.before = c.before.filter((b) => b >= lc.base);
  if (lc.sel && Math.min(lc.sel.a, lc.sel.b) < lc.base) lc.sel = null;
  if (lc.pausedAt < lc.base) lc.pausedAt = lc.base;
}

function lcUpdatePackages() {
  const names = new Set();
  for (const [id, procs] of lc.procs) {
    if (!lc.watched.has(id)) continue;
    for (const name of procs.values()) {
      const pkg = lcPackageOf(name);
      if (/^[a-zA-Z]\w*(\.\w+)+$/.test(pkg)) names.add(pkg);
    }
  }
  lc.packages = [...names].sort();
  put($("lc-pkgs"), lc.packages.map((p) => `<option value="${esc(p)}"></option>`).join(""));
}

// ---------- drawing ----------

function lcSizeList() {
  $("lc-spacer").style.height = `${lc.view.length * LC_ROW}px`;
}

/** Scrolls the list; noted in lc.top, so it isn't taken for the user scrolling. */
function lcScrollTo(top) {
  const list = $("lc-list");
  list.scrollTop = top;
  lc.top = list.scrollTop;
}

function lcToBottom() {
  lc.place = null;
  lcScrollTo($("lc-list").scrollHeight);
}

/**
 * Remembers the line at the top of the list. A filter can hide it, or leave too
 * few lines to scroll to it, so it's kept until the user scrolls: clearing the
 * filter comes back to it.
 */
function lcKeepPlace() {
  if (lc.tail || lc.place || !$("lc-list").clientHeight) return;
  const n = lc.view[Math.floor(lc.top / LC_ROW)];
  if (n != null) lc.place = { n, off: lc.top % LC_ROW };
}

/** After the view changed: to the end when following, else back to the same line. */
function lcRestoreScroll() {
  if (lc.tail) lcToBottom();
  else if (lc.place) lcScrollTo(lowerBound(lc.view, lc.place.n) * LC_ROW + lc.place.off);
}

/** Stops following new lines when scrolled up, and follows again at the end. */
function lcNoteScroll() {
  const list = $("lc-list");
  if (!list.clientHeight) return; // on another tab
  const top = list.scrollTop;
  const below = list.scrollHeight - top - list.clientHeight;
  // Any scroll up counts, however small: new lines come too often to scroll a
  // whole row between two of them.
  // Only a scroll down to the end follows again: the browser also moves the
  // list up by itself, when it gets shorter or the space for it taller.
  if (top < lc.top && below > 1) lc.tail = false;
  else if (top > lc.top && below < LC_ROW) lc.tail = lc.follow;
  if (top !== lc.top) lc.place = null;
  lc.top = top;
}

function lcPaintSoon(remark) {
  if (remark) lc.remark = true;
  if (lc.repaint) return;
  lc.repaint = true;
  requestAnimationFrame(() => {
    lc.repaint = false;
    lcPaint();
  });
}

/** Wraps what `re` matches in <mark>, escaping the rest. */
function lcMark(text, re) {
  if (!re || !text) return esc(text);
  re.lastIndex = 0;
  let out = "";
  let last = 0;
  let m;
  let count = 0;
  while ((m = re.exec(text)) && count++ < 50) {
    if (!m[0].length) {
      re.lastIndex++;
      continue;
    }
    out += esc(text.slice(last, m.index)) + `<mark>${esc(m[0])}</mark>`;
    last = m.index + m[0].length;
  }
  return out + esc(text.slice(last));
}

function lcSelected(n) {
  if (!lc.sel) return false;
  const { a, b } = lc.sel;
  return n >= Math.min(a, b) && n <= Math.max(a, b);
}

function lcPaint() {
  if (lc.tab !== "logcat") return;
  const list = $("lc-list");
  const multi = lc.watched.size > 1 || new Set(lc.view.slice(-200).map((n) => lcLine(n).d)).size > 1;
  list.closest(".lc-main").classList.toggle("multi", multi);
  const first = Math.max(0, Math.floor(list.scrollTop / LC_ROW) - 4);
  const last = Math.min(lc.view.length, Math.ceil((list.scrollTop + list.clientHeight) / LC_ROW) + 4);
  const mark = lc.q?.mark;
  const filtering = lc.q && lc.filter.mode === "filter";
  let html = "";
  for (let i = first; i < last; i++) {
    const n = lc.view[i];
    const l = lcLine(n);
    const hit = lc.q && l.h === lc.gen;
    const label = lc.labels.get(l.d);
    let cls = `lc-row lv-${l.l === "?" ? "U" : l.l}`;
    if (lcSelected(n)) cls += " sel";
    if (hit && !filtering) cls += " hit";
    if (filtering && !hit) cls += " ctx";
    if (l.cr) cls += " cr";
    html += `<div class="${cls}" data-n="${n}" style="--dev:${lcColor(l.d)}">` +
      `<span class="c-dev" title="${esc(label?.name ?? "")}">${esc(label?.short ?? "")}</span>` +
      `<span class="c-time" title="${l.w}">${l.w.slice(6)}</span>` +
      `<span class="c-pid">${l.p || ""}</span><span class="c-tid">${l.t || ""}</span>` +
      `<span class="c-lv">${l.l === "?" ? "" : l.l}</span>` +
      `<span class="c-tag" title="${esc(l.g)}">${lcMark(l.g, mark)}</span>` +
      `<span class="c-msg">${lcMark(l.m, mark)}</span></div>`;
  }
  const rows = $("lc-rows");
  rows.style.transform = `translateY(${first * LC_ROW}px)`;
  put(rows, html); // following new lines paints again on the scroll event, with the same rows
  $("lc-jump").hidden = lc.tail || !lc.view.length || list.scrollHeight - list.scrollTop - list.clientHeight < LC_ROW;
  if (lc.remark) {
    lc.remark = false;
    lcPaintMarks();
  }
  lcRenderStatus();
  lcRenderEmpty();
  lcRenderNav();
  lcRenderDetail();
}

/** Crashes and Highlight matches as ticks beside the scrollbar. */
function lcPaintMarks() {
  const canvas = $("lc-marks");
  const h = canvas.clientHeight;
  const w = canvas.clientWidth;
  const dpr = window.devicePixelRatio || 1;
  if (canvas.width !== Math.round(w * dpr) || canvas.height !== Math.round(h * dpr)) {
    canvas.width = Math.round(w * dpr);
    canvas.height = Math.round(h * dpr);
  }
  const g = canvas.getContext("2d");
  g.setTransform(dpr, 0, 0, dpr, 0, 0);
  g.clearRect(0, 0, w, h);
  const total = lc.view.length;
  if (!total || !h) return;
  const css = getComputedStyle(document.documentElement);
  const y = (i) => Math.min(h - 2, Math.floor((i / total) * h));
  if (lc.matches.length) {
    g.fillStyle = css.getPropertyValue("--mark-hit").trim();
    // By pixel, not by match: there can be thousands of matches.
    let from = 0; // first match at or after this pixel's first line
    for (let py = 0; py < h && from < lc.matches.length; py++) {
      const next = Math.ceil(((py + 1) / h) * total);
      const to = next < total ? lowerBound(lc.matches, lc.view[next]) : lc.matches.length;
      if (to > from) g.fillRect(1, Math.min(h - 2, py), w - 2, 2);
      from = to;
    }
  }
  g.fillStyle = css.getPropertyValue("--danger").trim();
  for (const c of lc.crashes) {
    const i = lowerBound(lc.view, c.n);
    if (lc.view[i] === c.n) g.fillRect(0, y(i) - 1, w, 3);
  }
}

function lcRenderEmpty() {
  const el = $("lc-empty");
  let text = "";
  if (!state?.adbPath) text = "adb wasn't found. Set its path at the top.";
  else if (!lc.phones.length) text = "No phones connected. Pair one on the Devices tab, or plug one in with USB debugging on.";
  else if (!lc.watched.size) text = "Tick a phone on the left to stream its logcat. Tick more than one to see them together.";
  else if (!lc.view.length && lc.lines.length) text = lc.qError ? `The filter has an error: ${lc.qError}` : "No lines match the filter.";
  else if (!lc.view.length) text = "Waiting for log lines...";
  el.hidden = !text;
  if (text) put(el, `<span>${esc(text)}</span>`);
}

function lcRenderStatus() {
  const streaming = lc.phones.filter((p) => p.watched && p.status?.kind === "streaming").length;
  let left = `${lcFmt(lc.lines.length)} lines`;
  if (lc.view.length !== lc.lines.length) left += ` · ${lcFmt(lc.view.length)} shown`;
  if (lc.q && lc.filter.mode === "highlight") left += ` · ${lcFmt(lc.matches.length)} matches`;
  if (lc.paused) {
    const waiting = lc.base + lc.lines.length - lc.pausedAt;
    left += ` · <b class="warn">Paused</b>${waiting ? `, ${lcFmt(waiting)} new` : ""}`;
  }
  let right = streaming ? `${streaming} phone${streaming === 1 ? "" : "s"} streaming` : "";
  let saved = "";
  if (lc.saved) {
    saved = lc.saved.ok
      ? `<span class="ok">Saved to ${esc(lc.saved.path)}</span> <button class="inline-link" data-lc="reveal">Show in folder</button>`
      : `<span class="bad">${esc(lc.saved.text)}</span>`;
    saved += ` <button class="inline-link" data-lc="dismiss-saved">Dismiss</button>`;
  }
  put($("lc-status"), `<span>${left}</span><span class="lc-saved">${saved}</span><span class="spacer"></span><span>${right}</span>`);
}

function lcRenderNav() {
  const on = lc.filter.mode === "highlight" && !!lc.q;
  $("lc-nav").hidden = !on;
  if (on) {
    $("lc-match-count").textContent = lc.matches.length
      ? `${lc.matchAt >= 0 ? lcFmt(lc.matchAt + 1) : "–"} / ${lcFmt(lc.matches.length)}`
      : "0";
  }
}

function lcRenderDetail() {
  const el = $("lc-detail");
  const l = lc.sel && lcLine(lc.sel.b);
  if (!l) {
    el.hidden = true;
    return;
  }
  el.hidden = false;
  const count = lc.sel ? lcSelection().length : 0;
  const label = lc.labels.get(l.d);
  const proc = lcProc(l);
  const facts = [
    label ? `<span class="lc-dot" style="--dev:${lcColor(l.d)}"></span>${esc(label.name)}` : "",
    esc(l.w),
    l.p ? `PID ${l.p}` : "",
    l.t ? `TID ${l.t}` : "",
    proc ? esc(proc) : "",
    l.l !== "?" ? `<span class="lc-lv-badge lv-${l.l}">${l.l}</span>` : "",
    l.g ? `<b>${esc(l.g)}</b>` : "",
  ].filter(Boolean).join('<span class="sep">·</span>');
  put(el, `<div class="lc-detail-head"><span class="facts">${facts}</span>
      ${count > 1 ? `<span class="pill">${lcFmt(count)} lines selected</span>` : ""}
      <button class="btn small ghost" data-lc="copy-msg">Copy message</button>
      <button class="icon-btn" data-lc="unselect" title="Close (Esc)">${icons.x}</button></div>
    <pre class="lc-detail-msg">${esc(l.m)}</pre>`);
}

// ---------- sidebar and controls ----------

function lcPhoneStatus(p) {
  const s = p.status;
  if (!p.watched || !s) {
    const parts = specs(p);
    if (p.via === "usb") parts.push("USB");
    if (p.via === "emulator") parts.push("Emulator");
    // First, so it isn't cut off.
    if (p.via === "remote") parts.unshift(p.owner ? `Remote, ${p.owner}'s` : "Remote");
    return { text: detail(parts, p.serialno), cls: "" };
  }
  switch (s.kind) {
    case "streaming": return { text: "Streaming", cls: "ok" };
    case "starting": return { text: "Starting...", cls: "" };
    case "waiting": return { text: "Not connected; picks up again when it is", cls: "warn" };
    case "error": return { text: s.text, cls: "bad" };
    default: return { text: "Stopped", cls: "" };
  }
}

function lcRenderPhones() {
  let html = "";
  if (!lc.phones.length) {
    html = `<div class="lc-none">No phones connected.</div>`;
  }
  for (const p of lc.phones) {
    const st = lcPhoneStatus(p);
    const color = p.id != null ? lcColor(p.id) : "var(--faint)";
    html += `<label class="lc-phone ${p.watched ? "on" : ""}" title="${esc(nameTip(p, p.serialno))}">
      <input type="checkbox" data-lc-phone="${esc(p.serialno)}" ${p.watched ? "checked" : ""}>
      <span class="lc-dot" style="--dev:${color}"></span>
      <span class="lc-phone-info">
        <span class="lc-phone-name">${esc(deviceTitle(p, p.serialno))}</span>
        <span class="lc-phone-status ${st.cls}" title="${esc(st.text)}">${esc(st.text)}</span>
      </span>
    </label>`;
  }
  put($("lc-phones"), html);
}

function lcRenderCrashes() {
  const count = $("lc-crash-count");
  count.hidden = !lc.crashes.length;
  count.textContent = lc.crashes.length;
  $("lc-clear-crashes").hidden = !lc.crashes.length;
  const badge = $("lc-badge");
  badge.hidden = !lc.unseenCrashes;
  badge.textContent = lc.unseenCrashes;
  if (lc.tab !== "logcat") return;
  let html = "";
  if (!lc.crashes.length) html = `<div class="lc-none">None yet. Crashes, native crashes and ANRs show up here.</div>`;
  for (const c of lc.crashes.slice(-50).reverse()) {
    const label = lc.labels.get(c.d);
    html += `<button class="lc-crash" data-lc="jump" data-n="${c.n}" title="${esc(`${label?.name ?? ""} ${c.w}\n${c.pkg}\n${c.detail}`)}">
      <span class="lc-crash-top"><span class="lc-dot" style="--dev:${lcColor(c.d)}"></span>
        <b class="${c.kind}">${LC_CRASH_LABEL[c.kind]}</b><span class="lc-crash-time">${esc(c.w.slice(6, 14))}</span></span>
      <span class="lc-crash-pkg">${esc(c.pkg || "unknown process")}</span>
      ${c.detail ? `<span class="lc-crash-detail">${esc(c.detail)}</span>` : ""}
    </button>`;
  }
  put($("lc-crashes"), html);
}

function lcSameFilter(p) {
  const f = lc.filter;
  return p.text === f.text && (p.level || "V") === f.level && !!p.regex === f.regex && (p.pkg || "") === f.pkg;
}

function lcRenderPresets() {
  let html = "";
  const all = [...LC_BUILTIN.map((p) => ({ ...p, builtin: true })), ...lc.presets];
  all.forEach((p, i) => {
    const sub = [p.pkg, p.text, p.level && p.level !== "V" ? `level ${p.level}+` : ""].filter(Boolean).join(" · ");
    html += `<div class="lc-preset ${lcSameFilter(p) ? "on" : ""}">
      <button class="lc-preset-btn" data-lc="preset" data-i="${i}" title="${esc(sub)}">
        <span>${esc(p.name)}</span><small>${esc(sub)}</small></button>
      ${p.builtin ? "" : `<button class="icon-btn" data-lc="del-preset" data-i="${i - LC_BUILTIN.length}" title="Delete">${icons.x}</button>`}
    </div>`;
  });
  html += lc.naming
    ? `<div class="lc-preset-new"><input id="lc-preset-name" type="text" placeholder="Name" spellcheck="false">
        <button class="btn small primary" data-lc="save-preset">Save</button></div>`
    : `<button class="link-btn" data-lc="name-preset">+ Save current filter</button>`;
  if ($("lc-presets").__html !== html) {
    put($("lc-presets"), html);
    if (lc.naming) $("lc-preset-name").focus();
  }
}

function lcRenderControls() {
  const f = lc.filter;
  const query = $("lc-query");
  if (document.activeElement !== query && query.value !== f.text) query.value = f.text;
  const pkg = $("lc-pkg");
  if (document.activeElement !== pkg && pkg.value !== f.pkg) pkg.value = f.pkg;
  document.querySelector('[data-lc="regex"]').classList.toggle("on", f.regex);
  document.querySelector('[data-lc="case"]').classList.toggle("on", f.cs);
  put($("lc-levels"), LC_LEVELS.map((v) =>
    `<button class="lv-${v} ${LC_RANK[v] >= lc.minRank ? "on" : ""} ${v === f.level ? "min" : ""}" data-lc="level" data-level="${v}"
      title="${{ V: "Verbose", D: "Debug", I: "Info", W: "Warning", E: "Error", F: "Fatal" }[v]} and up">${v}</button>`).join(""));
  for (const b of document.querySelectorAll('#lc-mode button')) b.classList.toggle("on", b.dataset.mode === f.mode);
  const ctx = $("lc-ctx");
  ctx.value = String(f.ctx);
  ctx.disabled = f.mode === "highlight";
  $("lc-pause").textContent = lc.paused ? "Resume" : "Pause";
  $("lc-pause").classList.toggle("on", lc.paused);
  lcRenderPresets();
}

/** Called by app.js whenever the state from the Rust side changes. */
function lcRender() {
  lc.phones = state.logcat || [];
  const watched = new Set();
  for (const p of lc.phones) {
    if (p.id == null) continue;
    const name = deviceTitle(p, p.serialno);
    lc.labels.set(p.id, { name, short: name.length > 12 ? name.slice(0, 11) + "…" : name, serialno: p.serialno });
    if (p.watched) watched.add(p.id);
  }
  const changed = watched.size !== lc.watched.size || [...watched].some((id) => !lc.watched.has(id));
  lc.watched = watched;
  if (changed) {
    lcUpdatePackages();
    lcRefilter();
  }
  lcRenderPhones();
  lcRenderCrashes();
  if (lc.tab === "logcat") lcPaintSoon();
}

function lcShowTab(tab) {
  if (tab !== lc.tab) {
    lcNoteScroll();
    lcKeepPlace(); // a hidden list forgets how far it was scrolled
  }
  lc.tab = tab;
  try {
    localStorage.setItem(LC_TAB_STORE, tab);
  } catch (_) {}
  for (const b of document.querySelectorAll("[data-tab]")) {
    b.classList.toggle("on", b.dataset.tab === tab);
    b.setAttribute("aria-selected", b.dataset.tab === tab);
  }
  for (const name of ["devices", "logcat", "remote"]) $(`tab-${name}`).hidden = tab !== name;
  if (tab === "logcat") {
    lc.unseenCrashes = 0;
    lcRenderCrashes();
    lcSizeList();
    lcRestoreScroll();
    lcPaintSoon(true);
  }
}

// ---------- selection, copying, jumping ----------

/** Selected line numbers that are shown, in order. */
function lcSelection() {
  if (!lc.sel) return [];
  const lo = Math.min(lc.sel.a, lc.sel.b);
  const hi = Math.max(lc.sel.a, lc.sel.b);
  const from = lowerBound(lc.view, lo);
  const to = lowerBound(lc.view, hi + 1);
  const out = lc.view.slice(from, to);
  // A crash jumped to can be hidden by the filter; still copy it.
  if (!out.length && lcLine(lc.sel.b)) out.push(lc.sel.b);
  return out;
}

function lcText(ns) {
  const multi = new Set(ns.map((n) => lcLine(n).d)).size > 1;
  return ns.map((n) => {
    const l = lcLine(n);
    const who = multi ? `[${lc.labels.get(l.d)?.name ?? l.d}] ` : "";
    if (l.l === "?") return who + l.m;
    return `${who}${l.w} ${String(l.p).padStart(5)} ${String(l.t).padStart(5)} ${l.l} ${l.g}: ${l.m}`;
  }).join("\n");
}

async function lcCopy(text, button) {
  try {
    await navigator.clipboard.writeText(text);
    if (button) {
      const was = button.textContent;
      button.textContent = "Copied";
      setTimeout(() => (button.textContent = was), 1200);
    }
  } catch (_) {}
}

/** Scrolls line `n` into the middle of the list and selects it. */
function lcJump(n, select = true) {
  const list = $("lc-list");
  const i = lowerBound(lc.view, n);
  lc.tail = false;
  lc.place = null;
  if (select) lc.sel = { a: n, b: n };
  const m = lowerBound(lc.matches, n);
  if (lc.matches[m] === n) lc.matchAt = m;
  lcScrollTo(Math.max(0, i * LC_ROW - list.clientHeight / 2 + LC_ROW));
  lcPaintSoon();
}

function lcNextMatch(step) {
  if (!lc.matches.length) return;
  if (lc.matchAt < 0) {
    // Start from what's on screen.
    const top = lc.view[Math.floor($("lc-list").scrollTop / LC_ROW)] ?? 0;
    lc.matchAt = lowerBound(lc.matches, top) - (step > 0 ? 1 : 0);
  }
  lc.matchAt = (lc.matchAt + step + lc.matches.length) % lc.matches.length;
  lcJump(lc.matches[lc.matchAt]);
}

/** Adds a term to the filter text, as the context menu does. */
function lcAddTerm(term) {
  const f = lc.filter;
  if (f.regex) {
    f.regex = false;
    f.text = "";
  }
  // Each side of an "or" gets the term, so it narrows everything shown.
  const groups = [[]];
  for (const w of lcWords(f.text)) {
    if (w === "|") groups.push([]);
    else groups[groups.length - 1].push(w);
  }
  f.text = groups
    .filter((g, i) => g.length || i === 0)
    .map((g) => [...g, term].join(" "))
    .join(" | ");
  f.mode = "filter";
  lcSave();
  lcSetQuery();
}

function lcQuoteValue(v) {
  return /[\s"]/.test(v) ? `"${v.replace(/"/g, "")}"` : v;
}

function lcShowMenu(x, y, n) {
  const l = lcLine(n);
  if (!l) return;
  const proc = lcProc(l);
  const pkg = lcPackageOf(proc);
  const items = [];
  if (l.g) {
    items.push([`Show only tag <b>${esc(l.g)}</b>`, `tag=:${lcQuoteValue(l.g)}`]);
    items.push([`Hide tag <b>${esc(l.g)}</b>`, `-tag=:${lcQuoteValue(l.g)}`]);
  }
  if (pkg && /\./.test(pkg)) items.push([`Show only app <b>${esc(pkg)}</b>`, "pkg:" + pkg]);
  if (l.p) items.push([`Show only PID <b>${l.p}</b>${proc ? ` (${esc(proc)})` : ""}`, `pid:${l.p}`]);
  let html = items.map(([text, term]) => `<button data-lc="menu-term" data-term="${esc(term)}">${text}</button>`).join("");
  html += `<hr><button data-lc="menu-copy">Copy line${lcSelection().length > 1 ? "s" : ""}</button>
    <button data-lc="copy-msg">Copy message</button>`;
  const menu = $("lc-menu");
  menu.innerHTML = html;
  menu.hidden = false;
  const w = menu.offsetWidth;
  const h = menu.offsetHeight;
  menu.style.left = `${Math.min(x, innerWidth - w - 8)}px`;
  menu.style.top = `${Math.min(y, innerHeight - h - 8)}px`;
}

function lcHideMenu() {
  $("lc-menu").hidden = true;
}

async function lcSaveFile() {
  if (lc.saving || !lc.view.length) return;
  lc.saving = true;
  const d = new Date();
  const p = (v) => String(v).padStart(2, "0");
  const name = `logcat-${d.getFullYear()}${p(d.getMonth() + 1)}${p(d.getDate())}-${p(d.getHours())}${p(d.getMinutes())}${p(d.getSeconds())}.txt`;
  try {
    const path = await invoke("save_logcat", { name, text: lcText(lc.view) + "\n" });
    lc.saved = { ok: true, path };
  } catch (err) {
    lc.saved = { ok: false, text: String(err) };
  }
  lc.saving = false;
  lcRenderStatus();
}

// ---------- events ----------

let lcQueryTimer = 0;
let lcPkgTimer = 0;

$("lc-query").addEventListener("input", (e) => {
  clearTimeout(lcQueryTimer);
  lcQueryTimer = setTimeout(() => {
    lc.filter.text = e.target.value;
    lcSave();
    lcSetQuery();
  }, 50);
});

$("lc-query").addEventListener("keydown", (e) => {
  if (e.key === "Enter" && lc.filter.mode === "highlight") {
    e.preventDefault();
    lcNextMatch(e.shiftKey ? -1 : 1);
  } else if (e.key === "Escape") {
    e.target.blur();
  }
});

$("lc-pkg").addEventListener("input", (e) => {
  clearTimeout(lcPkgTimer);
  lcPkgTimer = setTimeout(() => {
    lc.filter.pkg = e.target.value.trim();
    lcSave();
    lcRefilter();
    lcRenderPresets();
  }, 50);
});

$("lc-ctx").addEventListener("change", (e) => {
  lc.filter.ctx = Number(e.target.value) || 0;
  lcSave();
  lcRefilter();
});

$("lc-follow").addEventListener("change", (e) => {
  lc.follow = lc.tail = e.target.checked;
  lcSave();
  if (lc.follow) lcToBottom();
  lcPaintSoon();
});

$("lc-erase").addEventListener("change", (e) => {
  lc.erase = e.target.checked;
  lcSave();
});

$("lc-list").addEventListener("scroll", () => {
  lcNoteScroll();
  lcPaintSoon();
});

// Before the scroll itself, so new lines arriving meanwhile don't undo it.
$("lc-list").addEventListener("wheel", (e) => {
  const list = $("lc-list");
  if (e.deltaY < 0 && list.scrollHeight > list.clientHeight) lc.tail = false;
}, { passive: true });

let lcHeight = 0; // of the list, before it was resized
new ResizeObserver(() => {
  const list = $("lc-list");
  const h = list.clientHeight;
  if (lc.tail) {
    lcToBottom();
  } else if (h) {
    lc.top = list.scrollTop; // moved by the resize, not the user
    // Selecting a line opens the details below the list: don't let them cover it.
    if (lc.sel && h < lcHeight) {
      const end = (lowerBound(lc.view, lc.sel.b) + 1) * LC_ROW;
      if (end > lc.top + h && end <= lc.top + lcHeight) {
        lc.place = null;
        lcScrollTo(end - h);
      }
    }
  }
  if (h) lcHeight = h;
  lcPaintSoon(true);
}).observe($("lc-list"));

$("lc-rows").addEventListener("mousedown", (e) => {
  const row = e.target.closest(".lc-row");
  if (!row || e.button !== 0) return;
  const n = Number(row.dataset.n);
  if (e.shiftKey && lc.sel) lc.sel = { a: lc.sel.a, b: n };
  else if (lc.sel && lc.sel.a === n && lc.sel.b === n) lc.sel = null;
  else lc.sel = { a: n, b: n };
  $("lc-list").focus({ preventScroll: true });
  lcPaintSoon();
});

$("lc-rows").addEventListener("contextmenu", (e) => {
  const row = e.target.closest(".lc-row");
  if (!row) return;
  e.preventDefault();
  const n = Number(row.dataset.n);
  if (!lcSelected(n)) lc.sel = { a: n, b: n };
  lcPaintSoon();
  lcShowMenu(e.clientX, e.clientY, n);
});

// ---------- Tag column width ----------

/** Sets the width asked for; --lc-grid in style.css narrows it while the window is too small. */
function lcSetTagWidth(px) {
  lc.tagWidth = Math.max(LC_TAG_MIN, Math.round(px));
  $("lc-cols").closest(".lc-main").style.setProperty("--lc-tag", `${lc.tagWidth}px`);
}

/** The width on screen, which can be less than lc.tagWidth. */
const lcTagShown = () => $("lc-grip").parentElement.getBoundingClientRect().width;

$("lc-grip").addEventListener("pointerdown", (e) => {
  if (e.button !== 0) return;
  const grip = e.currentTarget;
  const from = lcTagShown() - e.clientX;
  let moved = false;
  const move = (ev) => {
    if (!moved && ev.clientX === e.clientX) return;
    moved = true;
    lcSetTagWidth(from + ev.clientX);
  };
  const end = () => {
    grip.removeEventListener("pointermove", move);
    grip.classList.remove("on");
    if (!moved) return;
    lcSetTagWidth(lcTagShown()); // dragged past the limit: keep what it came to
    lcSave();
  };
  e.preventDefault();
  grip.setPointerCapture(e.pointerId);
  grip.classList.add("on");
  grip.addEventListener("pointermove", move);
  grip.addEventListener("lostpointercapture", end, { once: true }); // also after a cancel
});

$("lc-grip").addEventListener("dblclick", () => {
  const view = $("lc-list").getBoundingClientRect();
  const range = document.createRange();
  let widest = 0;
  for (const tag of $("lc-rows").querySelectorAll(".c-tag")) {
    const row = tag.parentElement.getBoundingClientRect();
    if (row.bottom <= view.top || row.top >= view.bottom) continue;
    range.selectNodeContents(tag);
    widest = Math.max(widest, range.getBoundingClientRect().width);
  }
  if (!widest) return;
  lcSetTagWidth(Math.ceil(widest) + 1);
  lcSave();
});

$("lc-grip").addEventListener("keydown", (e) => {
  const step = { ArrowLeft: -10, ArrowRight: 10 }[e.key];
  if (!step) return;
  e.preventDefault();
  lcSetTagWidth(lcTagShown() + step);
  lcSetTagWidth(lcTagShown());
  lcSave();
});

$("lc-marks").addEventListener("click", (e) => {
  if (!lc.view.length) return;
  const frac = e.offsetY / $("lc-marks").clientHeight;
  const i = Math.floor(frac * lc.view.length);
  // Snap to a crash or match within a few pixels.
  const near = 4 / $("lc-marks").clientHeight;
  const targets = [...lc.crashes.map((c) => c.n), ...lc.matches];
  let best = null;
  for (const n of targets) {
    const f = lowerBound(lc.view, n) / lc.view.length;
    if (Math.abs(f - frac) <= near && (best == null || Math.abs(f - frac) < best.d)) best = { n, d: Math.abs(f - frac) };
  }
  if (best) lcJump(best.n);
  else lcJump(lc.view[Math.min(i, lc.view.length - 1)], false);
});

document.addEventListener("change", async (e) => {
  const serialno = e.target.dataset?.lcPhone;
  if (serialno == null) return;
  if (!e.target.checked) lc.drainUntil = Date.now() + 2000;
  await invoke("logcat_watch", { serialno, on: e.target.checked });
  pull();
});

document.addEventListener("click", async (e) => {
  if (!e.target.closest("#lc-menu")) lcHideMenu();
  const tab = e.target.closest("[data-tab]");
  if (tab) {
    lcShowTab(tab.dataset.tab);
    return;
  }
  const el = e.target.closest("[data-lc]");
  if (!el || el.disabled) return;
  const f = lc.filter;
  switch (el.dataset.lc) {
    case "regex":
      f.regex = !f.regex;
      lcSave();
      lcSetQuery();
      break;
    case "case":
      f.cs = !f.cs;
      lcSave();
      lcSetQuery();
      break;
    case "help":
      $("lc-help").showModal();
      break;
    case "close-help":
      $("lc-help").close();
      break;
    case "level":
      f.level = el.dataset.level;
      lc.minRank = LC_RANK[f.level];
      lcSave();
      lcRefilter();
      lcRenderControls();
      break;
    case "mode":
      f.mode = el.dataset.mode;
      lcSave();
      lcRefilter();
      lcRenderControls();
      break;
    case "pause":
      lc.paused = !lc.paused;
      if (lc.paused) {
        lc.pausedAt = lc.base + lc.lines.length;
      } else {
        for (let n = lc.pausedAt; n < lc.base + lc.lines.length; n++) lcConsider(n);
        lcSizeList();
        if (lc.tail) lcToBottom();
      }
      lcRenderControls();
      lcPaintSoon(true);
      break;
    case "clear":
      lcClear();
      lc.base += lc.lines.length;
      lc.lines = [];
      lc.view = [];
      lc.matches = [];
      lc.matchAt = -1;
      lc.crashes = [];
      lc.ctx.clear();
      lc.open.clear();
      lc.sel = null;
      lc.tail = lc.follow;
      lc.place = null;
      lc.pausedAt = lc.base;
      lcSizeList();
      lcScrollTo(0);
      lcRenderCrashes();
      lcPaintSoon(true);
      break;
    case "copy": {
      const sel = lcSelection();
      lcCopy(lcText(sel.length ? sel : lc.view), el);
      break;
    }
    case "copy-msg": {
      const l = lc.sel && lcLine(lc.sel.b);
      if (l) lcCopy(lcSelection().map((n) => lcLine(n).m).join("\n") || l.m, el.closest("#lc-menu") ? null : el);
      lcHideMenu();
      break;
    }
    case "menu-copy":
      lcCopy(lcText(lcSelection()));
      lcHideMenu();
      break;
    case "menu-term":
      lcHideMenu();
      if (el.dataset.term.startsWith("pkg:")) {
        f.pkg = el.dataset.term.slice(4);
        lcSave();
        lcRefilter();
        lcRenderControls();
      } else {
        lcAddTerm(el.dataset.term);
      }
      break;
    case "save":
      lcSaveFile();
      break;
    case "reveal":
      if (lc.saved?.path) invoke("reveal_file", { path: lc.saved.path }).catch(console.error);
      break;
    case "dismiss-saved":
      lc.saved = null;
      lcRenderStatus();
      break;
    case "tail":
      lc.tail = lc.follow;
      lcToBottom();
      lcPaintSoon();
      break;
    case "unselect":
      lc.sel = null;
      lcPaintSoon();
      break;
    case "jump":
      lcJump(Number(el.dataset.n));
      break;
    case "next-match":
      lcNextMatch(1);
      break;
    case "prev-match":
      lcNextMatch(-1);
      break;
    case "clear-crashes":
      lc.crashes = [];
      lc.unseenCrashes = 0;
      lcRenderCrashes();
      lcPaintSoon(true);
      break;
    case "preset": {
      const i = Number(el.dataset.i);
      const p = i < LC_BUILTIN.length ? LC_BUILTIN[i] : lc.presets[i - LC_BUILTIN.length];
      if (!p) break;
      Object.assign(f, { text: p.text || "", regex: !!p.regex, cs: !!p.cs, level: p.level || "V", pkg: p.pkg || "" });
      lc.minRank = LC_RANK[f.level];
      lcSave();
      $("lc-query").value = f.text;
      $("lc-pkg").value = f.pkg;
      lcSetQuery();
      break;
    }
    case "del-preset":
      lc.presets.splice(Number(el.dataset.i), 1);
      lcSave();
      lcRenderPresets();
      break;
    case "name-preset":
      lc.naming = true;
      lcRenderPresets();
      break;
    case "save-preset":
      lcSavePreset();
      break;
  }
});

function lcSavePreset() {
  const input = $("lc-preset-name");
  const name = input?.value.trim();
  lc.naming = false;
  if (name) {
    const f = lc.filter;
    lc.presets = lc.presets.filter((p) => p.name !== name);
    lc.presets.push({ name, text: f.text, regex: f.regex, cs: f.cs, level: f.level, pkg: f.pkg });
    lcSave();
  }
  lcRenderPresets();
}

document.addEventListener("keydown", (e) => {
  if (e.target.id === "lc-preset-name") {
    if (e.key === "Enter") lcSavePreset();
    if (e.key === "Escape") {
      lc.naming = false;
      lcRenderPresets();
    }
    return;
  }
  if (lc.tab !== "logcat" || document.querySelector("dialog[open]")) return;
  const typing = /^(INPUT|SELECT|TEXTAREA)$/.test(e.target.tagName) && e.target.type !== "checkbox";
  const mod = e.ctrlKey || e.metaKey;
  if (mod && e.key.toLowerCase() === "f") {
    e.preventDefault();
    $("lc-query").focus();
    $("lc-query").select();
  } else if (typing) {
    return;
  } else if (mod && e.key.toLowerCase() === "c" && lc.sel && !String(getSelection())) {
    e.preventDefault();
    lcCopy(lcText(lcSelection()));
  } else if (mod && e.key.toLowerCase() === "a") {
    e.preventDefault();
    if (lc.view.length) lc.sel = { a: lc.view[0], b: lc.view[lc.view.length - 1] };
    lcPaintSoon();
  } else if (e.key === "Escape") {
    lcHideMenu();
    lc.sel = null;
    lcPaintSoon();
  } else if (e.key === "End") {
    e.preventDefault();
    lc.tail = lc.follow;
    lcToBottom();
  } else if (e.key === "Home") {
    e.preventDefault();
    lc.tail = false;
    lc.place = null;
    lcScrollTo(0);
    lcPaintSoon();
  } else if (e.key === "F3") {
    e.preventDefault();
    lcNextMatch(e.shiftKey ? -1 : 1);
  }
});

window.addEventListener("blur", lcHideMenu);

// ---------- start ----------

lcLoad();
lcSetTagWidth(lc.tagWidth);
lc.minRank = LC_RANK[lc.filter.level] ?? 0;
try {
  lc.q = lcCompile(lc.filter.text, lc.filter.regex, lc.filter.cs);
} catch (err) {
  lc.qError = err.message;
}
$("lc-follow").checked = lc.follow;
$("lc-erase").checked = lc.erase;
lcRenderControls();
lcShowTab(lc.tab);
setInterval(lcPoll, 250); // starts reading when a phone is ticked; lcPoll keeps itself going after that
// age: filters move with the clock.
setInterval(() => {
  if (lc.q?.usesAge && lc.tab === "logcat") lcRefilter();
}, 5000);
