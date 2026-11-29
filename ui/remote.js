"use strict";

// The Remote tab: debugging a phone on another network through a relay.
// Uses $, esc, put, icons, invoke, state and pull from app.js.

const rm = {
  dirty: false, // the Server fields were edited and not saved
  showKey: false,
  testing: false,
  result: null, // { ok, field, text } from Save or Test connection
};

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
    ${result}`);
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

// ---------- events ----------

/** Called by app.js whenever the state from the Rust side changes. */
function rmRender() {
  if (!state || !state.remote) return;
  rmRenderServer();
}

document.addEventListener("input", (e) => {
  if (!["rm-server-addr", "rm-key", "rm-name"].includes(e.target.id)) return;
  if (!rm.dirty) {
    rm.dirty = true;
    rm.result = null;
    rmRender();
  }
});

document.addEventListener("keydown", (e) => {
  if (e.key === "Enter" && ["rm-server-addr", "rm-key", "rm-name"].includes(e.target.id) && rm.dirty) rmSave();
});

document.addEventListener("click", async (e) => {
  const el = e.target.closest("[data-rm]");
  if (!el || el.disabled) return;
  switch (el.dataset.rm) {
    case "toggle-key": {
      e.preventDefault(); // it sits inside a label
      rm.showKey = !rm.showKey;
      rmRender();
      break;
    }
    case "save":
      rmSave();
      break;
    case "test":
      rmTest();
      break;
  }
});
