const $ = id => document.getElementById(id);
const msg = t => { $("msg").textContent = t; };
const conn = (state, text) => { $("conn").dataset.state = state; $("conn-text").textContent = text; };

// pairing: token arrives in the URL fragment (never sent to the server or logged)
if (location.hash.length > 1) {
  try { localStorage.setItem("pw", location.hash.slice(1)); } catch {}
  history.replaceState(null, "", "/");
}
const tok = () => { try { return localStorage.getItem("pw") || ""; } catch { return ""; } };
const auth = () => ({ Authorization: "Bearer " + tok() });

// square-capped strokes to match the sharp corners
const ICON = {
  copy: '<svg viewBox="0 0 24 24" aria-hidden="true"><rect x="8" y="8" width="12" height="12"/><path d="M4 16V4h12"/></svg>',
  done: '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M4 12l5 5L20 6"/></svg>',
  trash: '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="M4 7h16M9 7V4h6v3M6 7v13h12V7M10 11v6M14 11v6"/></svg>',
};

const copy = async text => {
  try { await navigator.clipboard.writeText(text); return true; } catch { return false; }
};

// disable a button while its action runs, so a double tap cannot fire it twice
const busy = (btn, fn) => async () => {
  btn.disabled = true;
  try { await fn(); } finally { btn.disabled = false; }
};

const netError = e => e instanceof TypeError ? "Laptop unreachable. Check that Tailscale is connected." : e.message;

let sentText = null; // the daemon pushes every send to every page; skip our own echo
async function send(text) {
  if (!text) return msg("Nothing to send");
  sentText = text;
  try {
    const r = await fetch("/send", { method: "POST", headers: auth(), body: text });
    msg(r.ok ? "Sent to laptop clipboard" : `Send failed (${r.status})`);
  } catch (e) { msg(netError(e)); }
}

// ---- history list ----
let all = [], loaded = false, loadError = "";

// fuzzy: query chars must appear in order; consecutive and early matches score higher
function fuzzy(q, s) {
  const l = s.toLowerCase();
  if (l.length !== s.length) return null;
  const pos = [];
  let i = 0, sc = 0, run = 0;
  for (const c of q) {
    const j = l.indexOf(c, i);
    if (j < 0) return null;
    run = j === i ? run + 1 : 0;
    sc += 1 + run * 2 - Math.min(j - i, 10) * 0.1;
    pos.push(j);
    i = j + 1;
  }
  return { sc: sc - s.length * 0.01, pos };
}
const query = () => $("q").value.trim().toLowerCase().replace(/\s+/g, "");

// put text into el with the characters matching the query wrapped in <mark>
function hl(el, text) {
  const m = query() && fuzzy(query(), text);
  if (!m) return void (el.textContent = text);
  const hit = new Set(m.pos), out = [];
  for (let k = 0; k < text.length;) {
    const on = hit.has(k);
    let e = k;
    while (e < text.length && hit.has(e) === on) e++;
    const part = text.slice(k, e);
    if (on) { const mk = document.createElement("mark"); mk.textContent = part; out.push(mk); }
    else out.push(part);
    k = e;
  }
  el.replaceChildren(...out);
}

async function fullText(id) {
  const r = await fetch("/item/" + id, { headers: auth() });
  if (!r.ok) throw new Error(`Could not read the entry (${r.status})`);
  return r.text();
}

function row(t) {
  const li = document.createElement("li");

  const txt = document.createElement("button");
  txt.type = "button";
  txt.className = "txt";
  txt.setAttribute("aria-expanded", "false");
  hl(txt, t.text);
  txt.onclick = async () => { // tap the text to show the full entry, tap again to fold it
    if (txt.getAttribute("aria-expanded") === "true") {
      txt.setAttribute("aria-expanded", "false");
      return hl(txt, t.text);
    }
    try { hl(txt, await fullText(t.id)); txt.setAttribute("aria-expanded", "true"); }
    catch (e) { msg(netError(e)); }
  };

  const cp = document.createElement("button");
  cp.type = "button";
  cp.className = "ic";
  cp.setAttribute("aria-label", "Copy to phone clipboard");
  cp.innerHTML = ICON.copy;
  cp.onclick = busy(cp, async () => {
    try {
      const text = await fullText(t.id);
      $("box").value = text;
      if (!await copy(text)) return msg("Chrome blocked the copy, tap again");
      msg("Copied to phone clipboard");
      cp.innerHTML = ICON.done;
      cp.setAttribute("aria-label", "Copied");
      setTimeout(() => { cp.innerHTML = ICON.copy; cp.setAttribute("aria-label", "Copy to phone clipboard"); }, 1500);
    } catch (e) { msg(netError(e)); }
  });

  // two taps to remove: the first arms the button, the second deletes
  const rm = document.createElement("button");
  rm.type = "button";
  rm.className = "ic del";
  const idle = () => { rm.classList.remove("armed"); rm.innerHTML = ICON.trash; rm.setAttribute("aria-label", "Remove from history"); };
  idle();
  let timer;
  rm.onclick = busy(rm, async () => {
    if (!rm.classList.contains("armed")) {
      rm.classList.add("armed");
      rm.textContent = "Remove?";
      rm.setAttribute("aria-label", "Confirm remove from history");
      timer = setTimeout(idle, 3000);
      return;
    }
    clearTimeout(timer);
    try {
      const r = await fetch("/delete", { method: "POST", headers: auth(), body: t.id });
      if (!r.ok) { idle(); return msg(`Remove failed (${r.status})`); }
      all = all.filter(x => x.id !== t.id);
      render();
      msg("Removed from laptop history");
    } catch (e) { idle(); msg(netError(e)); }
  });

  const acts = document.createElement("div");
  acts.className = "row-actions";
  acts.append(cp, rm);
  li.append(txt, acts);
  return li;
}

function render() {
  const q = query();
  const items = !q ? all
    : all.map(t => [fuzzy(q, t.text), t]).filter(x => x[0]).sort((a, b) => b[0].sc - a[0].sc).map(x => x[1]);
  $("count").textContent = !loaded ? "" : q ? `${items.length} of ${all.length}` : `${all.length} items`;
  $("list").replaceChildren(...items.map(row));
  const empty = $("empty");
  empty.textContent = !loaded ? (loadError || "Loading history")
    : !all.length ? "The laptop history is empty. Copy something there, then tap Pull."
    : !items.length ? `No entry matches "${$("q").value.trim()}".`
    : "";
  empty.hidden = !empty.textContent;
}
$("q").oninput = render;

async function refresh() {
  try {
    const r = await fetch("/latest", { headers: auth() });
    if (!r.ok) throw new Error(r.status === 401
      ? "Not paired. Open the pairing URL printed by `pasteway url`."
      : `Could not load history (${r.status}).`);
    const d = await r.json();
    all = d.items; loaded = true; loadError = "";
    render();
    return d;
  } catch (e) {
    if (!loaded) loadError = netError(e);
    render();
    msg(netError(e));
    return null;
  }
}

// pull: refresh the list and copy the newest entry; a tap always allows the clipboard write
async function pull() {
  const d = await refresh();
  if (!d || !d.items.length) return;
  try {
    const text = await fullText(d.items[0].id);
    $("box").value = text;
    msg(await copy(text) ? "Pulled and copied to phone clipboard" : "Pulled. Tap a copy icon to copy.");
  } catch (e) { msg(netError(e)); }
}

$("pull").onclick = busy($("pull"), pull);
$("send").onclick = busy($("send"), () => send($("box").value));
$("paste").onclick = busy($("paste"), async () => {
  try { const t = await navigator.clipboard.readText(); $("box").value = t; await send(t); }
  catch { msg("Chrome blocked reading the clipboard"); }
});
document.addEventListener("visibilitychange", () => {
  if (!document.hidden && tok()) pull().catch(() => {});
});

// install as an app: Chrome fires beforeinstallprompt once the page qualifies
let installEvent = null;
if (matchMedia("(display-mode: standalone)").matches) $("install").hidden = true;
window.addEventListener("beforeinstallprompt", e => { e.preventDefault(); installEvent = e; });
window.addEventListener("appinstalled", () => { $("install").hidden = true; msg("Installed"); });
$("install").onclick = async () => {
  if (!installEvent) return msg("Open the Chrome menu, then tap Install app or Add to Home screen.");
  installEvent.prompt();
  const { outcome } = await installEvent.userChoice;
  installEvent = null;
  if (outcome === "accepted") $("install").hidden = true;
};
if ("serviceWorker" in navigator) navigator.serviceWorker.register("/sw.js").catch(() => {});

// auto-push from Linux: long poll, each answer arrives when the sequence moves on
async function listen() {
  let seq = null;
  for (;;) {
    try {
      const r = await fetch("/wait" + (seq === null ? "" : "?seq=" + seq), { headers: auth() });
      if (!r.ok) return conn("err", `Not paired (${r.status})`);
      const d = await r.json();
      conn("ok", "Connected");
      // the first answer only learns the current sequence; later ones are new copies
      if (seq !== null && d.seq !== seq && d.text === sentText) sentText = null;
      else if (seq !== null && d.seq !== seq) {
        $("box").value = d.text;
        msg(await copy(d.text) ? "Received and copied to phone clipboard" : "Received. Tap Pull to copy.");
        refresh();
      }
      seq = d.seq;
    } catch {
      conn("warn", "Reconnecting");
      await new Promise(r => setTimeout(r, 2000));
    }
  }
}

// share target: Android's Share menu opens /?text=...&url=...; fill the box and wait for a tap,
// because any page could open that link and an automatic send would write to the laptop clipboard
{
  const q = new URLSearchParams(location.search);
  const shared = ["text", "url"].map(k => (q.get(k) || "").trim()).filter(Boolean);
  if (!shared.length && q.get("title")) shared.push(q.get("title").trim());
  if (shared.length) {
    $("box").value = [...new Set(shared)].join("\n");
    history.replaceState(null, "", "/");
    msg("Shared text is in the box. Tap Send text to put it on the laptop.");
  }
}

if (tok()) { refresh(); listen(); }
else { conn("err", "Not paired"); loadError = "Not paired. Open the pairing URL printed by `pasteway url`."; render(); }
