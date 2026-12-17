// The page that hosts an app for the account's document folder: it frames the app with
// ?host=parent and speaks the apps' craft-web-host messages (storytold/craft-libs, contract
// version 1). Files the page opens come from /documents/api; every file the app saves or
// exports is written back there.
//
// Where a save goes, in the folder of the opened document (for a new one, the folder the documents
// page showed, or the app's own folder):
// - Save As (saveAs: true), the first Save of a document that has no file yet, and a Save under a
//   name this page does not know ask for a name in a dialog, the app's extension kept; an existing
//   file other than the document's own is replaced only once the person confirms it.
// - A Save under a name the page already wrote (or opened) during the visit writes that file again.
// - An export (export: true) gets its own file; a name that is taken gets a number.
// A save that is not an export makes that file the document. A save that is cancelled or fails
// stays in the page, to be saved again or downloaded, and leaving the page warns about it.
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
    pending: "Document non enregistré : enregistrez-le ou téléchargez-le avant de quitter.",
    saveTitle: "Enregistrer sous", nameLabel: "Nom", save: "Enregistrer", cancel: "Annuler",
    exists: (n) => `« ${n} » existe déjà. Le remplacer ?`, replace: "Remplacer", otherName: "Choisir un autre nom",
    notSaved: (n) => `« ${n} » n'est pas enregistré.`, notSavedDoc: (n) => `Les dernières modifications de « ${n} » ne sont pas enregistrées.`, saveAgain: "Enregistrer…", emptyName: "Indiquez un nom.",
  } : {
    untitled: "New document", saved: "Saved", unsaved: "Unsaved changes",
    saving: "Saving…", opening: "Opening…", failedSave: "Could not save",
    retry: "Retry", download: "Download", renamed: (a, b) => `"${a}" already existed: saved as "${b}".`,
    exported: (n) => `Exported: ${n}`, openFailed: "Could not open", noBridge: "The app does not answer the documents page.",
    direct: "Open the app directly", appError: "The app reports:", handoff: (n) => `"${n}" belongs to another app.`,
    pending: "Unsaved document: save or download it before leaving.",
    saveTitle: "Save as", nameLabel: "Name", save: "Save", cancel: "Cancel",
    exists: (n) => `"${n}" already exists. Replace it?`, replace: "Replace", otherName: "Choose another name",
    notSaved: (n) => `"${n}" is not saved.`, notSavedDoc: (n) => `The latest changes to "${n}" are not saved.`, saveAgain: "Save…", emptyName: "Enter a name.",
  };
  document.documentElement.lang = fr ? "fr" : "en";
  document.getElementById("back").textContent = "Documents";

  const params = new URLSearchParams(location.search);
  let current = params.get("file"); // path in the account's folder, or null for a new document
  // A new document goes in the folder the documents page showed (?dir=…), else the app's own.
  const startDir = (params.get("dir") || "").split("/").filter((p) => p && p !== "." && p !== "..").join("/");
  const folder = current ? folderOf(current) : (params.has("dir") ? startDir : app);
  const back = document.getElementById("back");
  const backDir = current ? folderOf(current) : startDir;
  if (backDir) back.href = "../#" + backDir.split("/").map(encodeURIComponent).join("/");
  const written = new Map(); // name the app saved under -> path this page wrote (or opened)
  if (current) written.set(baseName(current), current);
  let dirty = false, ready = false, busy = 0, lastState = "";
  const failures = new Set(); // names of saves still to do; DOC for the opened document's own
  const DOC = "\u0000document";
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
  function splitExt(name) {
    const dot = name.lastIndexOf(".");
    return dot > 0 ? [name.slice(0, dot), name.slice(dot)] : [name, ""];
  }
  function numbered(name, i) {
    const [stem, ext] = splitExt(name);
    return `${stem} (${i})${ext}`;
  }
  function folderOf(path) { return path && path.includes("/") ? path.slice(0, path.lastIndexOf("/")) : ""; }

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

  // Write a file; throws with the server's reason.
  async function write(path, blob, createOnly) {
    const r = await put(path, blob, createOnly);
    if (!r.ok) {
      const e = new Error(await reason(r));
      e.status = r.status;
      throw e;
    }
    return path;
  }

  // An export: a file of its own, numbered when the name is taken; resolves to the path.
  async function storeExport(name, blob) {
    if (written.has(name)) return write(written.get(name), blob, false);
    for (let i = 1; i < 100; i++) {
      try {
        return await write(join(folder, i === 1 ? name : numbered(name, i)), blob, true);
      } catch (e) {
        if (e.status !== 409) throw e;
      }
    }
    throw new Error("409");
  }

  // Ask for a name (the extension kept) and write there; resolves to the path, or null when the
  // person cancels. An existing file other than the document's own is replaced only on request.
  async function saveAsDialog(suggested, blob) {
    const [stem, ext] = splitExt(suggested);
    const dir = current ? folderOf(current) : folder;
    let value = stem, message = "";
    for (;;) {
      const chosen = await askName(value, ext, message);
      if (chosen === null) return null;
      value = chosen;
      const name = cleanName(chosen.trim() + ext);
      if (!chosen.trim()) { message = T.emptyName; continue; }
      const path = join(dir, name);
      if (path === current) return write(path, blob, false);
      try {
        return await write(path, blob, true);
      } catch (e) {
        if (e.status !== 409) throw e;
      }
      if (await confirmReplace(name)) return write(path, blob, false);
      message = "";
    }
  }

  const dialog = document.getElementById("save-dialog");
  const dialogForm = dialog.querySelector("form");
  const dialogInput = dialog.querySelector("input");
  const dialogExt = document.getElementById("save-ext");
  const dialogMsg = document.getElementById("save-message");
  const dialogOk = document.getElementById("save-ok");
  const dialogCancel = document.getElementById("save-cancel");
  document.getElementById("save-title").textContent = T.saveTitle;
  document.getElementById("save-label").textContent = T.nameLabel;

  function showDialog(setup) {
    return new Promise((resolve) => {
      setup();
      const done = (v) => {
        dialogForm.onsubmit = null; dialogCancel.onclick = null; dialog.oncancel = null;
        dialog.close();
        frame.focus();
        resolve(v);
      };
      dialogForm.onsubmit = (ev) => { ev.preventDefault(); done(true); };
      dialogCancel.onclick = () => done(false);
      dialog.oncancel = (ev) => { ev.preventDefault(); done(false); };
      dialog.showModal();
    });
  }
  async function askName(value, ext, message) {
    const ok = await showDialog(() => {
      dialogInput.hidden = false; dialogExt.hidden = !ext;
      document.getElementById("save-label").hidden = false;
      dialogInput.value = value; dialogExt.textContent = ext;
      dialogMsg.textContent = message; dialogMsg.className = message ? "warn" : "";
      dialogOk.textContent = T.save; dialogCancel.textContent = T.cancel;
      setTimeout(() => { dialogInput.focus(); dialogInput.select(); }, 0);
    });
    return ok ? dialogInput.value : null;
  }
  async function confirmReplace(name) {
    return showDialog(() => {
      dialogInput.hidden = true; dialogExt.hidden = true;
      document.getElementById("save-label").hidden = true;
      dialogMsg.textContent = T.exists(name); dialogMsg.className = "warn";
      dialogOk.textContent = T.replace; dialogCancel.textContent = T.otherName;
      setTimeout(() => dialogOk.focus(), 0);
    });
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
    // The app keeps its own name for the document (Untitled.pdf) after the page saved it as
    // another (test.pdf): speak of the file the person knows.
    const ofDoc = !isExport && !!current && written.get(name) === current;
    const key = ofDoc ? DOC : name;
    const shown = ofDoc ? baseName(current) : name;
    busy++; render();
    try {
      let path;
      if (isExport) path = await storeExport(name, blob);
      else if (m.saveAs !== true && written.has(name)) path = await write(written.get(name), blob, false);
      else {
        // Save As, a document with no file yet, or a name this page does not know: ask. Suggest
        // the document's own name when it has a file the app's name stands for (or the name is
        // unknown), with the extension the app gave; otherwise the app's name.
        const own = current && (m.saveAs !== true || written.get(name) === current);
        const suggested = own ? splitExt(baseName(current))[0] + splitExt(name)[1] : name;
        busy--; render();
        try {
          path = await saveAsDialog(suggested, blob);
        } finally {
          busy++; render();
        }
        if (path === null) {
          failures.add(key);
          notice(ofDoc ? T.notSavedDoc(shown) : T.notSaved(shown), [
            button(T.saveAgain, () => { notice(""); queue(() => save(Object.assign({}, m, { saveAs: true }))); }),
            downloadLink(blob, shown),
          ], true);
          return;
        }
      }
      written.set(name, path);
      failures.delete(key);
      failures.delete(name);
      // Any later save of the document supersedes a version that was not saved.
      if (!isExport) failures.delete(DOC);
      if (!isExport) {
        current = path;
        const q = new URLSearchParams(location.search);
        q.set("file", path);
        history.replaceState(null, "", "?" + q.toString());
      }
      if (m.id !== undefined && m.id !== null) post("saved", { id: m.id });
      lastState = isExport ? T.exported(baseName(path)) : T.saved;
      if (isExport && baseName(path) !== name) notice(T.renamed(name, baseName(path)), [], false);
      else if (!failures.size) notice("");
    } catch (e) {
      failures.add(key);
      notice(`${T.failedSave} « ${shown} » (${e.message}).`, [
        button(T.retry, () => { notice(""); queue(() => save(m)); }),
        downloadLink(blob, shown),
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
