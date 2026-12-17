// The account's documents (/documents/): one section per app that opens documents, the files in
// that app's folder, and the other files. Opening a file goes to the page hosting the app
// (/documents/<app>/?file=…); importing puts a file from the computer into the app's folder
// without replacing an existing one.
(function () {
  "use strict";

  const fr = (navigator.language || "").toLowerCase().startsWith("fr");
  const T = fr ? {
    launcher: "Lanceur", newDoc: "Nouveau", import: "Importer…", open: "Ouvrir", download: "Télécharger",
    rename: "Renommer", renamePrompt: "Nouveau nom :", exists: (n) => `« ${n} » existe déjà.`,
    remove: "Supprimer", openWith: "Ouvrir avec…", others: "Autres fichiers", empty: "Aucun document.",
    confirmDelete: (n) => `Supprimer définitivement « ${n} » ?`, failed: "L'opération a échoué :",
    imported: (n) => `Importé : ${n}`, truncated: "La liste est tronquée : trop de fichiers.",
    dropHint: "Déposez des fichiers ici pour les importer.",
  } : {
    launcher: "Launcher", newDoc: "New", import: "Import…", open: "Open", download: "Download",
    rename: "Rename", renamePrompt: "New name:", exists: (n) => `"${n}" already exists.`,
    remove: "Delete", openWith: "Open with…", others: "Other files", empty: "No documents.",
    confirmDelete: (n) => `Delete "${n}" for good?`, failed: "The operation failed:",
    imported: (n) => `Imported: ${n}`, truncated: "The list is cut short: too many files.",
    dropHint: "Drop files here to import them.",
  };
  document.documentElement.lang = fr ? "fr" : "en";
  document.getElementById("launcher").textContent = "← " + T.launcher;
  const sectionsEl = document.getElementById("sections");
  const noticeEl = document.getElementById("notice");

  const fmtDate = new Intl.DateTimeFormat(fr ? "fr-FR" : undefined, { dateStyle: "medium", timeStyle: "short" });
  function size(n) {
    const units = fr ? ["o", "Ko", "Mo", "Go"] : ["B", "KB", "MB", "GB"];
    let i = 0;
    while (n >= 1024 && i < units.length - 1) { n /= 1024; i++; }
    return (i ? n.toFixed(1) : String(n)) + " " + units[i];
  }
  function el(tag, attrs, ...children) {
    const n = document.createElement(tag);
    for (const [k, v] of Object.entries(attrs || {})) {
      if (k.startsWith("on")) n.addEventListener(k.slice(2), v);
      else n.setAttribute(k, v);
    }
    for (const c of children) if (c != null) n.append(c);
    return n;
  }
  function apiPath(p) { return "api/file/" + p.split("/").map(encodeURIComponent).join("/"); }
  function hostURL(app, path) { return `${encodeURIComponent(app)}/` + (path ? "?file=" + encodeURIComponent(path) : ""); }
  function csrf() {
    const m = document.cookie.match(/(?:^|;\s*)craft_csrf=([^;]+)/);
    return m ? decodeURIComponent(m[1]) : "";
  }
  function notice(text) { noticeEl.textContent = text || ""; noticeEl.hidden = !text; }
  async function reason(r) {
    try { return (await r.json()).error || String(r.status); } catch (_) { return String(r.status); }
  }
  function numbered(name, i) {
    const dot = name.lastIndexOf(".");
    return dot > 0 ? `${name.slice(0, dot)} (${i})${name.slice(dot)}` : `${name} (${i})`;
  }
  function cleanName(raw) {
    let n = String(raw || "").replace(/[\u0000-\u001f\u007f]/g, "").trim();
    n = n.replace(/[\\/:*?"<>|]/g, "_").replace(/^\.+/, "").replace(/[. ]+$/, "");
    return n || "document";
  }

  async function importFiles(folder, files) {
    for (const file of files) {
      const name = cleanName(file.name);
      let done = false;
      for (let i = 1; i < 100 && !done; i++) {
        const path = folder + "/" + (i === 1 ? name : numbered(name, i));
        const r = await fetch(apiPath(path), {
          method: "PUT", body: file, credentials: "same-origin",
          headers: { "X-Craft-CSRF": csrf(), "If-None-Match": "*", "Content-Type": "application/octet-stream" },
        });
        if (r.ok) { done = true; notice(""); }
        else if (r.status !== 409) { notice(`${T.failed} ${name} (${await reason(r)})`); return load(); }
      }
    }
    load();
  }

  async function remove(path) {
    if (!confirm(T.confirmDelete(path))) return;
    const r = await fetch(apiPath(path), { method: "DELETE", credentials: "same-origin", headers: { "X-Craft-CSRF": csrf() } });
    if (!r.ok) notice(`${T.failed} ${path} (${await reason(r)})`);
    load();
  }

  async function rename(path) {
    const slash = path.lastIndexOf("/");
    const dir = path.slice(0, slash + 1), old = path.slice(slash + 1);
    const answer = prompt(T.renamePrompt, old);
    if (answer === null) return;
    const name = cleanName(answer);
    if (name === old) return;
    const r = await fetch(apiPath(path), {
      method: "POST", credentials: "same-origin",
      headers: { "X-Craft-CSRF": csrf(), "Content-Type": "application/json" },
      body: JSON.stringify({ to: dir + name }),
    });
    if (r.status === 409) notice(T.exists(name));
    else if (!r.ok) notice(`${T.failed} ${path} (${await reason(r)})`);
    else notice("");
    load();
  }

  function row(file, shown, apps, app) {
    const name = app
      ? el("a", { href: hostURL(app, file.path) }, shown)
      : document.createTextNode(shown);
    const actions = el("td", { class: "act" });
    if (!app && apps.length) {
      const select = el("select", { "aria-label": T.openWith, onchange: (e) => { if (e.target.value) location.href = hostURL(e.target.value, file.path); } },
        el("option", { value: "" }, T.openWith),
        ...apps.map((a) => el("option", { value: a.id }, a.name)));
      actions.append(select);
    }
    actions.append(
      el("a", { href: apiPath(file.path), download: file.path.slice(file.path.lastIndexOf("/") + 1) }, T.download),
      el("button", { type: "button", onclick: () => rename(file.path) }, T.rename),
      el("button", { type: "button", class: "danger", onclick: () => remove(file.path) }, T.remove),
    );
    return el("tr", {},
      el("td", { class: "name" }, name),
      el("td", { class: "num" }, size(file.size)),
      el("td", { class: "num" }, file.modified ? fmtDate.format(new Date(file.modified * 1000)) : ""),
      actions);
  }

  function section(app, files, apps) {
    const tools = el("span", { class: "tools" });
    let h2;
    if (app) {
      const input = el("input", { type: "file", multiple: "", onchange: (e) => importFiles(app.id, e.target.files) });
      tools.append(
        el("a", { class: "primary", href: hostURL(app.id) }, T.newDoc),
        el("label", { title: T.dropHint }, T.import, input),
      );
      h2 = el("h2", {}, app.icon ? el("img", { src: "../" + app.icon, alt: "" }) : null, app.name, tools);
    } else {
      h2 = el("h2", {}, T.others);
    }
    const table = el("table", {});
    for (const f of files) table.append(row(f, app ? f.path.slice(app.id.length + 1) : f.path, apps, app && app.id));
    const node = el("section", {}, h2, files.length ? table : el("div", { class: "empty" }, T.empty));
    if (app) {
      node.addEventListener("dragover", (e) => { e.preventDefault(); node.classList.add("drop"); });
      node.addEventListener("dragleave", () => node.classList.remove("drop"));
      node.addEventListener("drop", (e) => { e.preventDefault(); node.classList.remove("drop"); importFiles(app.id, e.dataTransfer.files); });
    }
    return node;
  }

  async function load() {
    try {
      const [appsR, filesR] = await Promise.all([
        fetch("api/apps", { cache: "no-store", credentials: "same-origin" }),
        fetch("api/files", { cache: "no-store", credentials: "same-origin" }),
      ]);
      if (appsR.status === 401 || filesR.status === 401) return location.reload();
      if (!appsR.ok) throw new Error(await reason(appsR));
      if (!filesR.ok) throw new Error(await reason(filesR));
      const apps = (await appsR.json()).apps;
      const listing = await filesR.json();
      const byApp = new Map(apps.map((a) => [a.id, []]));
      const others = [];
      for (const f of listing.files) {
        const top = f.path.split("/")[0];
        if (f.path.includes("/") && byApp.has(top)) byApp.get(top).push(f);
        else others.push(f);
      }
      sectionsEl.replaceChildren(
        ...apps.map((a) => section(a, byApp.get(a.id), apps)),
        ...(others.length ? [section(null, others, apps)] : []),
      );
      if (listing.truncated) notice(T.truncated);
    } catch (e) {
      notice(`${T.failed} ${e.message}`);
    }
  }

  fetch("../auth/me", { cache: "no-store" }).then((r) => r.ok ? r.json() : null).then((me) => {
    if (me) document.getElementById("account").textContent = me.user;
  }).catch(() => {});
  load();
})();
