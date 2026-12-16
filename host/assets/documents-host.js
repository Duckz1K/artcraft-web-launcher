// The page that hosts an app for the account's document folder: it frames the app with
// ?host=parent and speaks the apps' craft-web-host messages (storytold/craft-libs, contract
// version 1). Files the page opens come from /documents/api; every file the app saves or
// exports is written back there.
//
// Where a save goes: the folder of the opened document (or the app's own folder for a new one),
// under the name the app gives. A name this page wrote during the visit is written again in
// place; any other existing file is never replaced: the save gets a numbered name instead and
// the page says so. A save that is not an export (Save, Save As) makes that file the document.
(function () {
  "use strict";

  const body = document.body;
  const app = body.dataset.app;
  const appName = body.dataset.name;
  const frame = document.getElementById("app");
  const fileEl = document.getElementById("file");
  const stateEl = document.getElementById("state");
  const noticeEl = document.getElementById("notice");
  const READY_TIMEOUT_MS = 60000;

  const fr = (navigator.language || "").toLowerCase().startsWith("fr");
  const T = fr ? {
    untitled: "Nouveau document", saved: "Enregistré", unsaved: "Modifications non enregistrées",
    saving: "Enregistrement…", opening: "Ouverture…", failedSave: "Échec de l'enregistrement de",
    retry: "Réessayer", download: "Télécharger", renamed: (a, b) => `« ${a} » existait déjà : enregistré sous « ${b} ».`,
    exported: (n) => `Exporté : ${n}`, openFailed: "Impossible d'ouvrir", noBridge: "L'application ne répond pas à la page des documents.",
    direct: "Ouvrir l'application directement", appError: "L'application signale :", handoff: (n) => `« ${n} » est destiné à une autre application.`,
    pending: "Un enregistrement a échoué : téléchargez-le avant de quitter.",
  } : {
    untitled: "New document", saved: "Saved", unsaved: "Unsaved changes",
    saving: "Saving…", opening: "Opening…", failedSave: "Could not save",
    retry: "Retry", download: "Download", renamed: (a, b) => `"${a}" already existed: saved as "${b}".`,
    exported: (n) => `Exported: ${n}`, openFailed: "Could not open", noBridge: "The app does not answer the documents page.",
    direct: "Open the app directly", appError: "The app reports:", handoff: (n) => `"${n}" belongs to another app.`,
    pending: "A save failed: download it before leaving.",
  };
  document.documentElement.lang = fr ? "fr" : "en";
  document.getElementById("back").textContent = "Documents";

  const params = new URLSearchParams(location.search);
  let current = params.get("file"); // path in the account's folder, or null for a new document
  const folder = current && current.includes("/") ? current.slice(0, current.lastIndexOf("/")) : (current ? "" : app);
  const written = new Map(); // name the app saved under -> path this page wrote
  if (current) written.set(baseName(current), current);
  let dirty = false, ready = false, busy = 0, lastState = "";
  const failures = new Set();
  let chain = Promise.resolve();

  function baseName(p) { return p.slice(p.lastIndexOf("/") + 1); }
  function join(dir, name) { return dir ? dir + "/" + name : name; }
  function apiPath(p) { return "../api/file/" + p.split("/").map(encodeURIComponent).join("/"); }
  function csrf() {
    const m = document.cookie.match(/(?:^|;\s*)craft_csrf=([^;]+)/);
    return m ? decodeURIComponent(m[1]) : "";
  }
  function post(kind, fields, transfer) {
    frame.contentWindow.postMessage(Object.assign({ type: app + ":" + kind }, fields), location.origin, transfer || []);
  }

  // The name an app gives, as the contract cleans it, made a name the server accepts.
  function cleanName(raw) {
    let n = String(raw == null ? "" : raw);
    n = n.slice(Math.max(n.lastIndexOf("/"), n.lastIndexOf("\\")) + 1);
    n = n.replace(/[\u0000-\u001f\u007f]/g, "").trim();
    n = n.replace(/[\\:*?"<>|]/g, "_").replace(/^\.+/, "").replace(/[. ]+$/, "");
    if (!n) n = "document";
    while (new TextEncoder().encode(n).length > 255) n = n.slice(0, -1);
    return n;
  }
  function numbered(name, i) {
    const dot = name.lastIndexOf(".");
    return dot > 0 ? `${name.slice(0, dot)} (${i})${name.slice(dot)}` : `${name} (${i})`;
  }

  function render() {
    const name = current ? baseName(current) : T.untitled;
    fileEl.textContent = name;
    document.title = (dirty ? "• " : "") + name + " — " + appName;
    stateEl.className = "";
    if (failures.size) { stateEl.textContent = T.pending; stateEl.className = "warn"; }
    else if (busy) stateEl.textContent = T.saving;
    else if (dirty) stateEl.textContent = T.unsaved;
    else if (lastState) { stateEl.textContent = lastState; stateEl.className = "ok"; }
    else stateEl.textContent = "";
  }

  function notice(text, actions, warn) {
    noticeEl.replaceChildren();
    if (!text) { noticeEl.hidden = true; return; }
    const span = document.createElement("span");
    span.textContent = text;
    noticeEl.append(span);
    for (const a of actions || []) noticeEl.append(a);
    noticeEl.className = warn ? "warn" : "";
    noticeEl.hidden = false;
  }
  function button(label, onclick) {
    const b = document.createElement("button");
    b.type = "button"; b.textContent = label; b.onclick = onclick;
    return b;
  }
  function downloadLink(blob, name) {
    const a = document.createElement("a");
    a.textContent = T.download; a.download = name; a.href = URL.createObjectURL(blob);
    return a;
  }

  async function put(path, blob, createOnly) {
    const headers = { "X-Craft-CSRF": csrf(), "Content-Type": "application/octet-stream" };
    if (createOnly) headers["If-None-Match"] = "*";
    return fetch(apiPath(path), { method: "PUT", headers, body: blob, credentials: "same-origin" });
  }

  // Store one file the app saved; resolves to the path written or throws.
  async function store(name, blob) {
    if (written.has(name)) {
      const path = written.get(name);
      const r = await put(path, blob, false);
      if (!r.ok) throw new Error(await reason(r));
      return path;
    }
    for (let i = 1; i < 100; i++) {
      const path = join(folder, i === 1 ? name : numbered(name, i));
      const r = await put(path, blob, true);
      if (r.ok) return path;
      if (r.status !== 409) throw new Error(await reason(r));
    }
    throw new Error("409");
  }
  async function reason(r) {
    try { return (await r.json()).error || String(r.status); } catch (_) { return String(r.status); }
  }

  function toBlob(m) {
    if (m.bytes instanceof ArrayBuffer || ArrayBuffer.isView(m.bytes)) return new Blob([m.bytes]);
    if (m.file instanceof Blob) return m.file;
    return null;
  }

  async function save(m) {
    const blob = toBlob(m);
    if (!blob) return;
    const name = cleanName(m.name);
    const isExport = m.export === true;
    busy++; render();
    try {
      const path = await store(name, blob);
      written.set(name, path);
      failures.delete(name);
      if (!isExport) {
        current = path;
        const q = new URLSearchParams(location.search);
        q.set("file", path);
        history.replaceState(null, "", "?" + q.toString());
      }
      if (m.id !== undefined && m.id !== null) post("saved", { id: m.id });
      lastState = isExport ? T.exported(baseName(path)) : T.saved;
      if (baseName(path) !== name) notice(T.renamed(name, baseName(path)), [], false);
      else if (!failures.size) notice("");
    } catch (e) {
      failures.add(name);
      notice(`${T.failedSave} « ${name} » (${e.message}).`, [
        button(T.retry, () => { notice(""); queue(() => save(m)); }),
        downloadLink(blob, name),
      ], true);
    } finally {
      busy--; render();
    }
  }
  function queue(task) { chain = chain.then(task, task); }

  async function openCurrent() {
    stateEl.textContent = T.opening;
    try {
      const r = await fetch(apiPath(current), { credentials: "same-origin" });
      if (!r.ok) throw new Error(await reason(r));
      const bytes = await r.arrayBuffer();
      post("open", { name: baseName(current), bytes }, [bytes]);
      lastState = "";
    } catch (e) {
      notice(`${T.openFailed} « ${baseName(current)} » (${e.message}).`, [], true);
    }
    render();
  }

  window.addEventListener("message", (ev) => {
    if (ev.source !== frame.contentWindow || ev.origin !== location.origin) return;
    const m = ev.data;
    if (!m || typeof m.type !== "string" || !m.type.startsWith(app + ":")) return;
    switch (m.type.slice(app.length + 1)) {
      case "ready":
        ready = true;
        post("host", { version: "1", export: true });
        if (current) openCurrent();
        break;
      case "save":
        queue(() => save(m));
        break;
      case "dirty":
        dirty = m.dirty === true;
        render();
        break;
      case "failed":
        notice(`${T.appError} ${String(m.error || "")}`, [], true);
        break;
      case "handoff": {
        const blob = toBlob(m);
        const name = cleanName(m.name);
        notice(T.handoff(name), blob ? [downloadLink(blob, name)] : [], false);
        break;
      }
    }
  });

  window.addEventListener("beforeunload", (ev) => {
    if (dirty || busy || failures.size) { ev.preventDefault(); ev.returnValue = ""; }
  });

  frame.addEventListener("load", () => {
    setTimeout(() => {
      if (ready) return;
      const a = document.createElement("a");
      a.href = "../../" + body.dataset.entry + "/";
      a.textContent = T.direct;
      notice(T.noBridge, [a], true);
    }, READY_TIMEOUT_MS);
  }, { once: true });

  render();
  frame.src = "../../" + body.dataset.entry + "/?host=parent";
})();
