"use strict";

// The Remote tab: debugging a phone on another network through a relay.
// Share a phone (its owner), Connect to a shared phone (the developer) and the
// relay settings; plus the Allow / Deny prompt and the "being debugged" banner,
// which show on every tab. Uses $, esc, put, icons, invoke, state, pull and the
// phone name helpers from app.js.

const rm = {
  dirty: false, // the Server fields were edited and not saved
  showKey: false,
  testing: false,
  result: null, // { ok, field, text } from Save or Test connection
  error: null, // a failed action, shown in the card it came from: { card, text }
};

/** `482913` -> `482 913`. */
function rmCode(code) {
  return code && code.length === 6 ? `${code.slice(0, 3)} ${code.slice(3)}` : code || "";
}

function rmBytes(n) {
  if (n >= 1 << 30) return `${(n / (1 << 30)).toFixed(1)} GB`;
  if (n >= 1 << 20) return `${(n / (1 << 20)).toFixed(1)} MB`;
  if (n >= 1 << 10) return `${Math.round(n / 1024)} KB`;
  return `${n} B`;
}

function rmSince(unixSecs) {
  const s = Math.max(0, Math.floor(Date.now() / 1000 - unixSecs));
  if (s < 60) return `${s} s`;
  if (s < 3600) return `${Math.floor(s / 60)} min`;
  return `${Math.floor(s / 3600)} h ${Math.floor((s % 3600) / 60)} min`;
}

function rmError(card) {
  return rm.error && rm.error.card === card
    ? `<div class="callout error">${icons.alert}<span>${esc(rm.error.text)}</span></div>`
    : "";
}

/** Runs a command; a failure is shown in `card`. */
async function rmRun(card, cmd, args) {
  rm.error = null;
  try {
    await invoke(cmd, args);
  } catch (err) {
    rm.error = { card, text: String(err) };
  }
  pull();
}

// ---------- relay server ----------

function rmServerFields() {
  return { server: $("rm-server-addr").value, key: $("rm-key").value, name: $("rm-name").value };
}

function rmRenderServer() {
  const r = state.remote;
  const pill = $("rm-server-pill");
  pill.textContent = r.configured ? "Saved" : "Not set";
  pill.className = `pill ${r.configured ? "ok" : "warn"}`;

  const res = rm.result;
  const bad = (f) => (res && !res.ok && res.field === f ? "bad" : "");
  let result = "";
  if (rm.testing) {
    result = `<div class="status"><span class="spinner"></span><span>Connecting to the relay...</span></div>`;
  } else if (res) {
    result = `<div class="callout ${res.ok ? "ok" : "error"}">${res.ok ? icons.check : icons.alert}<span>${esc(res.text)}</span></div>`;
  }
  // A re-render replaces the inputs; keep what was typed.
  const typed = $("rm-server-addr") && rm.dirty ? rmServerFields() : null;
  put($("rm-server"), `
    <p class="sub">Both PCs connect out to the same relay, so neither needs port forwarding.
      Enter your relay's address and access key; the other person enters the same ones.</p>
    <label class="rm-field">Address
      <input id="rm-server-addr" type="text" spellcheck="false" autocomplete="off" placeholder="wss://relay.example.com" class="${bad("server")}">
    </label>
    <label class="rm-field">Access key
      <span class="rm-key">
        <input id="rm-key" type="${rm.showKey ? "text" : "password"}" spellcheck="false" autocomplete="off" class="${bad("key")}">
        <button class="icon-btn" data-rm="toggle-key" title="${rm.showKey ? "Hide" : "Show"} the key">${rm.showKey ? icons.eyeOff : icons.eye}</button>
      </span>
      <small>From <code>adbqr-relay gen-key</code>, or whatever the relay's owner gave you.</small>
    </label>
    <label class="rm-field">Your name
      <input id="rm-name" type="text" spellcheck="false" autocomplete="off" placeholder="${esc(r.defaultName)}">
      <small>Shown to the other person when you connect.</small>
    </label>
    <div class="actions">
      <button class="btn primary" data-rm="save" ${rm.dirty ? "" : "disabled"}>Save</button>
      <button class="btn" data-rm="test" ${rm.testing ? "disabled" : ""}>Test connection</button>
    </div>
    ${result}
    ${rmError("server")}
    <label class="field check rm-direct" title="${esc(rmDirectPathTip)}">
      <input type="checkbox" data-rm-change="direct-connections" ${r.direct ? "checked" : ""}>
      Connect directly when possible</label>`);
  // Filled in here rather than in the HTML, so a re-render doesn't undo typing.
  const values = typed || r;
  for (const [id, value] of [["rm-server-addr", values.server], ["rm-key", values.key], ["rm-name", values.name]]) {
    const input = $(id);
    if (input.value !== value && (typed || document.activeElement !== input)) input.value = value;
  }
}

async function rmSave() {
  const f = rmServerFields();
  try {
    await invoke("remote_save", f);
    rm.dirty = false;
    rm.result = { ok: true, field: null, text: "Saved." };
  } catch (err) {
    const text = String(err);
    rm.result = { ok: false, field: /key/i.test(text) ? "key" : "server", text };
  }
  pull();
}

async function rmTest() {
  rm.testing = true;
  rm.result = null;
  rmRender();
  try {
    rm.result = await invoke("remote_test", rmServerFields());
  } catch (err) {
    rm.result = { ok: false, field: null, text: String(err) };
  }
  rm.testing = false;
  rmRender();
}

const rmNeedsRelay = `<div class="callout info">${icons.info}<span>Set up the <b>Relay server</b> first.</span></div>`;

// ---------- share a phone ----------

function rmRelayPill(relay, sharing) {
  if (!sharing) return { text: "Not sharing", cls: "" };
  switch (relay.state) {
    case "online": return { text: "Online", cls: "ok" };
    case "error": return { text: "Offline", cls: "warn" };
    default: return { text: "Connecting...", cls: "" };
  }
}

function rmRenderShare() {
  const r = state.remote;
  const sharing = r.shares.some((s) => s.sharing);
  const pill = $("rm-share-pill");
  const p = rmRelayPill(r.relay, sharing);
  pill.textContent = p.text;
  pill.className = `pill ${p.cls}`;

  let html = "";
  if (!r.configured) {
    html += rmNeedsRelay;
  } else {
    // Phones adb sees here, over USB or Wi-Fi, that aren't shared yet.
    const shared = new Set(r.shares.filter((s) => s.sharing).map((s) => s.phone.serialno));
    const phones = (state.logcat || []).filter((ph) => (ph.via === "usb" || ph.via === "wifi") && !shared.has(ph.serialno));
    const options = phones.map((ph) => `<option value="${esc(ph.serialno)}">${esc(deviceTitle(ph, ph.serialno))}${ph.via === "usb" ? " (USB)" : " (Wi-Fi)"}</option>`);
    const picked = $("rm-pick")?.value;
    html += `<div class="rm-row">
        <select id="rm-pick" ${phones.length ? "" : "disabled"}>${options.join("") || "<option>No phones connected</option>"}</select>
        <button class="btn primary" data-rm="share" ${phones.length ? "" : "disabled"}>Share</button>
      </div>
      <p class="sub">The other person enters the phone's code in adbqr on their PC. You're asked to allow them the
        first time; after that they reconnect on their own until you revoke them.</p>`;
    if (sharing && r.relay.state === "error") {
      html += `<div class="callout warn">${icons.alert}<span>${esc(r.relay.text)}</span></div>`;
    }
    html += rmError("share");
    for (const s of r.shares) html += rmShareItem(s);
    rm.picked = picked;
  }
  put($("rm-share"), html);
  const pick = $("rm-pick");
  if (pick && rm.picked && [...pick.options].some((o) => o.value === rm.picked)) pick.value = rm.picked;
}

function rmShareItem(s) {
  const title = deviceTitle(s.phone, s.phone.serialno);
  let status;
  if (!s.sharing) status = `<span class="tag">Stopped</span>`;
  else if (s.sessions.length) status = `<span class="tag live">In use</span>`;
  else if (!s.connected) status = `<span class="tag" title="Connect it to this PC with USB, or over Wi-Fi.">Not connected</span>`;
  else status = `<span class="tag ok">Sharing</span>`;

  const sessions = s.sessions.map((x) => `<div class="rm-session">${icons.plug}
      <span><b>${esc(x.who)}</b> is connected ${x.direct ? "directly" : "through the relay"} · ${rmSince(x.since)} · ${rmBytes(x.received)} to the phone, ${rmBytes(x.sent)} back</span></div>`).join("");
  const agreed = s.agreed.length
    ? s.agreed.map((a) => `<div class="rm-agreed">
        <div class="rm-agreed-info"><span class="name">${esc(a.name)}</span>
          <span class="sub" title="Key fingerprint">${esc(a.fingerprint)} · ${a.last ? `last connected ${ago(a.last)}` : "never connected"}</span></div>
        <button class="btn small danger" data-rm="revoke-device" data-id="${esc(s.id)}" data-key="${esc(a.key)}"
          title="Ends their session and stops them from reconnecting. They'd need the code and your Allow again.">Revoke</button>
      </div>`).join("")
    : `<div class="sub rm-none">Nobody yet. Allowed PCs are listed here.</div>`;

  return `<div class="rm-item ${s.sharing ? "" : "off"}">
    <div class="rm-item-head">
      <div class="device-icon">${icons.phone}<span class="dot ${s.sharing && s.connected ? "" : "off"}"></span></div>
      <div class="device-info">
        <div class="device-name" title="${esc(nameTip(s.phone, s.phone.serialno))}">${esc(title)}${status}</div>
        <div class="device-serial">${esc(detail(specs(s.phone), s.phone.serialno))}</div>
      </div>
      <button class="icon-btn" data-rm="remove-share" data-id="${esc(s.id)}" title="Stop sharing and forget this phone's code and allowed PCs">${icons.x}</button>
    </div>
    ${s.sharing ? `<div class="rm-code-row">
        <span class="rm-code" title="Read this to the person who'll debug the phone">${esc(rmCode(s.code))}</span>
        <button class="btn small ghost" data-action="copy" data-copy="${esc(s.code)}">Copy</button>
        <span class="spacer"></span>
        <button class="btn small" data-rm="revoke-code" data-id="${esc(s.id)}" title="Make a new code. The old one stops working; allowed PCs keep working.">New code</button>
        <button class="btn small danger" data-rm="stop-share" data-id="${esc(s.id)}" title="Ends sessions, takes the phone off the relay and turns adb tcpip off again if adbqr turned it on.">Stop sharing</button>
      </div>` : `<div class="actions"><button class="btn small primary" data-rm="resume-share" data-id="${esc(s.id)}">Share again</button>
        <span class="sub">Same code and allowed PCs as before.</span></div>`}
    ${sessions}
    <label class="field check rm-direct" title="${esc(rmDirectTip)}">
      <input type="checkbox" data-rm-change="direct" data-id="${esc(s.id)}" ${s.direct ? "checked" : ""}>
      Use adb tcpip; the phone also confirms each new PC</label>
    <div class="section-label">Allowed PCs</div>
    ${agreed}
  </div>`;
}

const rmDirectPathTip =
  "The two PCs try to reach each other directly over UDP (QUIC), so data skips the relay: faster, and no relay " +
  "bandwidth. Works on the same network and behind most home routers; when it doesn't, the relay carries it as " +
  "before. Either way it's end-to-end encrypted. Both PCs need this on.";

const rmDirectTip =
  "Off (recommended): adbqr answers the other PC's adb itself and passes everything to this PC's adb, so nothing " +
  "changes on the phone and it works over USB, Wi-Fi or Wireless debugging. " +
  "On: adbqr turns on adb tcpip and connects them to the phone's own adbd. The phone then asks to allow their PC " +
  "too, but port 5555 is open on the phone's network while sharing, and Wireless debugging connections can't be used.";

document.addEventListener("change", (e) => {
  if (e.target.dataset.rmChange === "direct-connections") {
    rmRun("server", "remote_set_direct_connections", { on: e.target.checked });
  }
  if (e.target.dataset.rmChange === "direct") {
    rmRun("share", "remote_set_direct", { id: e.target.dataset.id, on: e.target.checked });
  }
});

// ---------- connect to a shared phone ----------

/** A remote phone's short status, and the longer explanation shown under it. */
function rmSavedStatus(x) {
  switch (x.state) {
    case "connected": return { text: x.path === "direct" ? "Connected directly" : "Connected through the relay", cls: "ok", dot: "" };
    case "unauthorized": return { text: "Waiting for the phone", cls: "warn", dot: "warn", note: x.text, noteCls: "warn" };
    case "error": return { text: "Can't connect", cls: "bad", dot: "warn", note: x.text, noteCls: "error" };
    case "off": return { text: "Disconnected", cls: "", dot: "off" };
    default: return { text: "Connecting...", cls: "", dot: "off" };
  }
}

function rmRenderConnect() {
  const r = state.remote;
  let html = "";
  if (!r.configured) {
    html += rmNeedsRelay;
  } else {
    const busy = r.pairing && r.pairing.busy;
    html += `<div class="rm-row">
        <input id="rm-code" type="text" inputmode="numeric" maxlength="7" spellcheck="false" autocomplete="off" placeholder="6-digit code" ${busy ? "disabled" : ""}>
        <button class="btn primary" data-rm="pair" ${busy ? "disabled" : ""}>Connect</button>
      </div>
      <p class="sub">Ask the phone's owner for its code. They're asked to allow this PC; after that it reconnects on its own.</p>`;
    if (r.pairing) {
      const pr = r.pairing;
      html += pr.busy
        ? `<div class="status"><span class="spinner"></span><span>${esc(pr.text)}</span></div>`
        : `<div class="callout ${pr.ok ? "ok" : "error"}">${pr.ok ? icons.check : icons.alert}<span>${esc(pr.text)}</span>
            <button class="icon-btn" data-rm="dismiss-pairing" title="Dismiss">${icons.x}</button></div>`;
    }
    html += rmError("connect");
    if (r.saved.length) html += `<div class="section-label">Remote phones</div>`;
    for (const x of r.saved) html += rmSavedItem(x);
  }
  // Keep a half-typed code across re-renders.
  const typed = $("rm-code")?.value;
  put($("rm-connect"), html);
  if (typed && $("rm-code")) $("rm-code").value = typed;
}

function rmSavedItem(x) {
  const st = rmSavedStatus(x);
  const title = deviceTitle(x.phone, x.phone.serialno);
  const screen = x.state === "connected"
    ? `<button class="btn small" data-rm="screen" data-share="${esc(x.share)}" title="Opens the phone's screen in scrcpy, where you can also use it with the mouse and keyboard">${icons.screen} Control screen</button>`
    : "";
  const actions = x.connect
    ? `<button class="btn small" data-rm="disconnect" data-share="${esc(x.share)}">Disconnect</button>`
    : `<button class="btn small primary" data-rm="connect" data-share="${esc(x.share)}">Connect</button>`;
  return `<div class="rm-item ${x.connect ? "" : "off"}">
    <div class="rm-item-head">
      <div class="device-icon">${icons.phone}<span class="dot ${st.dot}"></span></div>
      <div class="device-info">
        <div class="device-name" title="${esc(nameTip(x.phone, x.phone.serialno))}">${esc(title)}</div>
        <div class="rm-status"><span>${esc(x.owner)}'s</span> · <span class="${st.cls}">${esc(st.text)}</span></div>
      </div>
      ${actions}
      <button class="icon-btn" data-rm="forget" data-share="${esc(x.share)}" title="Disconnect and forget this phone. Connecting again needs its code.">${icons.x}</button>
    </div>
    ${x.connect && st.note ? `<div class="callout ${st.noteCls}">${icons.alert}<span>${esc(st.note)}</span></div>` : ""}
    ${x.connect ? `<div class="sub">adb sees it as <code>${esc(x.addr)}</code>; Logcat lists it too.</div>${codeBox(`adb -s ${x.addr} shell`)}` : ""}
    ${screen ? `<div class="actions">${screen}</div>` : ""}
  </div>`;
}

// ---------- allow / deny, and the banner ----------

function rmRenderApproval() {
  const dialog = $("rm-approve");
  const a = state.remote.approvals[0];
  if (!a) {
    if (dialog.open) dialog.close();
    return;
  }
  put(dialog, `
    <div class="modal-head"><h2 id="rm-approve-title">Allow remote debugging?</h2></div>
    <div class="modal-body">
      <p class="headline">${esc(a.who)} wants to debug ${esc(a.phone)}</p>
      <p class="sub">They entered this phone's code. If you allow it, they can run any adb command on the phone, like
        installing apps and reading its logs, and can reconnect later without asking until you revoke them.</p>
      <p class="sub">Their key fingerprint: <code>${esc(a.fingerprint)}</code>.${a.direct
        ? " The phone will also ask you to allow USB debugging from their PC."
        : ""}</p>
      ${state.remote.approvals.length > 1 ? `<p class="sub">${state.remote.approvals.length - 1} more waiting.</p>` : ""}
    </div>
    <div class="modal-foot">
      <button class="btn" data-rm="deny" data-id="${a.id}">Deny</button>
      <button class="btn primary" data-rm="allow" data-id="${a.id}">Allow</button>
    </div>`);
  if (!dialog.open) dialog.showModal();
}

function rmRenderBanner() {
  let html = "";
  for (const s of state.remote.shares) {
    for (const x of s.sessions) {
      html += `<div class="banner live">${icons.plug}
        <span class="text"><b>${esc(x.who)}</b> is debugging ${esc(deviceTitle(s.phone, s.phone.serialno))} remotely
          (${x.direct ? "direct" : "through the relay"}) · ${rmSince(x.since)}
          · ${rmBytes(x.received)} to the phone, ${rmBytes(x.sent)} back</span>
        <button class="btn small danger" data-rm="stop-share" data-id="${esc(s.id)}" title="Ends the session and stops sharing this phone">Stop</button>
      </div>`;
    }
  }
  put($("rm-banner"), html);
}

// ---------- events ----------

/** Called by app.js whenever the state from the Rust side changes. */
function rmRender() {
  if (!state || !state.remote) return;
  rmRenderServer();
  rmRenderShare();
  rmRenderConnect();
  rmRenderApproval();
  rmRenderBanner();
}

document.addEventListener("input", (e) => {
  if (!["rm-server-addr", "rm-key", "rm-name"].includes(e.target.id)) return;
  if (!rm.dirty) {
    rm.dirty = true;
    rm.result = null;
    rmRender();
  }
});

function rmPair() {
  const input = $("rm-code");
  if (!input) return;
  rmRun("connect", "remote_pair", { code: input.value }).then(() => {
    if (!rm.error && $("rm-code")) $("rm-code").value = "";
  });
}

document.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && ["rm-server-addr", "rm-key", "rm-name"].includes(e.target.id) && rm.dirty) rmSave();
  if (e.key === "Enter" && e.target.id === "rm-code") rmPair();
});

// Escape would close the Allow dialog without an answer; make it Deny.
$("rm-approve").addEventListener("cancel", (e) => {
  e.preventDefault();
  const a = state && state.remote.approvals[0];
  if (a) rmRun("share", "remote_approve", { id: a.id, allow: false });
});

document.addEventListener("click", async (e) => {
  const el = e.target.closest("[data-rm]");
  if (!el || el.disabled) return;
  const { id, key, share } = el.dataset;
  switch (el.dataset.rm) {
    case "toggle-key":
      e.preventDefault(); // it sits inside a label
      rm.showKey = !rm.showKey;
      rmRender();
      break;
    case "save":
      rmSave();
      break;
    case "test":
      rmTest();
      break;
    case "share":
      rmRun("share", "remote_share", { serialno: $("rm-pick").value });
      break;
    case "stop-share":
      rmRun("share", "remote_set_sharing", { id, on: false });
      break;
    case "resume-share":
      rmRun("share", "remote_set_sharing", { id, on: true });
      break;
    case "remove-share":
      if (confirm("Stop sharing this phone and forget its code and allowed PCs?")) rmRun("share", "remote_remove_share", { id });
      break;
    case "revoke-code":
      rmRun("share", "remote_revoke_code", { id });
      break;
    case "revoke-device":
      rmRun("share", "remote_revoke_device", { id, key });
      break;
    case "allow":
    case "deny":
      rmRun("share", "remote_approve", { id: Number(id), allow: el.dataset.rm === "allow" });
      break;
    case "pair":
      rmPair();
      break;
    case "dismiss-pairing":
      rmRun("connect", "remote_dismiss_pairing");
      break;
    case "connect":
    case "disconnect":
      rmRun("connect", "remote_set_connect", { share, on: el.dataset.rm === "connect" });
      break;
    case "screen":
      el.disabled = true;
      await rmRun("connect", "remote_control_screen", { share });
      break;
    case "forget":
      if (confirm("Forget this remote phone? Connecting again needs its code and the owner's Allow.")) rmRun("connect", "remote_forget", { share });
      break;
  }
});
