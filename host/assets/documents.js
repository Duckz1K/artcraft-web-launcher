// The account's documents (/documents/): a folder at a time, as on the disk. The folder shown is
// in the address (#Folder/Sub), so links and the browser's Back button work. A file opens in the
// app for its type (/documents/<app>/?file=…), or in another app that reads it; "New" opens an
// app on a new document saved in the folder shown (?dir=…). A search finds files and folders by
// name in the folder shown and below. Importing puts files from the computer in the folder shown
// without replacing an existing one.
(function () {
  "use strict";

  const fr = (navigator.language || "").toLowerCase().startsWith("fr");
  const T = fr ? {
    launcher: "Lanceur", root: "Documents", newIn: (d) => `Nouveau document dans « ${d} »`,
    import: "Importer…", download: "Télécharger", rename: "Renommer", renamePrompt: "Nouveau nom :",
    exists: (n) => `« ${n} » existe déjà.`, remove: "Supprimer", openWith: "Ouvrir avec…",
    empty: "Ce dossier est vide.", nothingOpens: "Aucun fichier de ce dossier ne s'ouvre dans une app.",
    confirmDelete: (n) => `Supprimer définitivement « ${n} » ?`, failed: "L'opération a échoué :",
    truncated: "La liste est tronquée : trop d'éléments.", dropHint: "Déposez des fichiers ici pour les importer.",
    items: (n) => n <= 1 ? `${n} élément` : `${n} éléments`, onlyOpenable: "Seulement les fichiers qu'une app ouvre",
    search: "Rechercher", results: (q, d) => `Résultats pour « ${q} » dans « ${d} »`, noResult: "Aucun résultat.",
    moreResults: "Seuls les 500 premiers résultats sont affichés : précisez la recherche.", clear: "Effacer",
  } : {
    launcher: "Launcher", root: "Documents", newIn: (d) => `New document in "${d}"`,
    import: "Import…", download: "Download", rename: "Rename", renamePrompt: "New name:",
    exists: (n) => `"${n}" already exists.`, remove: "Delete", openWith: "Open with…",
    empty: "This folder is empty.", nothingOpens: "No file in this folder opens in an app.",
    confirmDelete: (n) => `Delete "${n}" for good?`, failed: "The operation failed:",
    truncated: "The list is cut short: too many items.", dropHint: "Drop files here to import them.",
    items: (n) => n === 1 ? "1 item" : `${n} items`, onlyOpenable: "Only files an app opens",
    search: "Search", results: (q, d) => `Results for "${q}" in "${d}"`, noResult: "No results.",
    moreResults: "Only the first 500 results are shown: narrow the search.", clear: "Clear",
  };
  document.documentElement.lang = fr ? "fr" : "en";
  document.getElementById("launcher").textContent = "← " + T.launcher;
  const newEl = document.getElementById("new");
  const browserEl = document.getElementById("browser");
  const noticeEl = document.getElementById("notice");

  // The apps that read a type of file, by extension: the first opens it on a click, the others
  // are offered in "Open with…". A list that starts with null has no app for a click (FilmCraft
  // imports pictures, sound and video into a new project rather than editing them). The types an
  // app's release says it opens (api/apps, `opens`) are added by addOpens: after the apps listed
  // here, or as the only apps of a type this table does not name.
  const MEDIA = [null, "filmcraft"];
  const PICTURE = [null, "figcraft", "vectorcraft", "filmcraft"];
  const OPENS = {
    docx: ["wordcraft"], doc: ["wordcraft"], odt: ["wordcraft"], rtf: ["wordcraft", "deckcraft"],
    md: ["wordcraft", "deckcraft"], txt: ["wordcraft", "deckcraft"], html: ["wordcraft"], htm: ["wordcraft"],
    tex: ["wordcraft"],
    xlsx: ["gridcraft"], csv: ["gridcraft"], ods: ["gridcraft"],
    pptx: ["deckcraft"], potx: ["deckcraft"], ppsx: ["deckcraft"], ppt: ["deckcraft"], pot: ["deckcraft"],
    pps: ["deckcraft"], deckcraft: ["deckcraft"],
    pdf: ["pdfcraft", "vectorcraft", "figcraft", "cadcraft"],
    vectorcraft: ["vectorcraft"], svg: ["vectorcraft", "figcraft", "cadcraft"], svgz: ["vectorcraft"],
    ai: ["vectorcraft"], eps: ["vectorcraft"],
    figcraft: ["figcraft"], fig: ["figcraft"],
    fcproj: ["filmcraft"],
    dxf: ["cadcraft", "vectorcraft"], dwg: ["cadcraft"],
    png: PICTURE, jpg: PICTURE, jpeg: PICTURE, webp: PICTURE, gif: MEDIA, tif: MEDIA, tiff: MEDIA, bmp: MEDIA,
    mp4: MEDIA, mov: MEDIA, webm: MEDIA, mkv: MEDIA, wav: MEDIA, mp3: MEDIA, m4a: MEDIA, flac: MEDIA, ogg: MEDIA,
  };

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
      else if (v !== false && v != null) n.setAttribute(k, v === true ? "" : v);
    }
    for (const c of children) if (c != null) n.append(c);
    return n;
  }
  const baseName = (p) => p.slice(p.lastIndexOf("/") + 1);
  const join = (dir, name) => dir ? dir + "/" + name : name;
  function apiPath(p) { return "api/file/" + p.split("/").map(encodeURIComponent).join("/"); }
  function hostURL(app, query) { return `${encodeURIComponent(app)}/` + (query ? "?" + new URLSearchParams(query) : ""); }
  function folderHash(dir) { return "#" + dir.split("/").map(encodeURIComponent).join("/"); }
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

  let apps = [];             // the apps that open documents here
  let byId = new Map();
  let dir = "";              // the folder shown
  let query = "";            // the search, when there is one
  let onlyOpenable = localStorage.getItem("craft-docs-openable") === "1";
  let generation = 0;        // the latest load, so that a slow answer does not replace a newer one

  function readHash() {
    const raw = location.hash.slice(1);
    let d = "";
    try { d = raw.split("/").map(decodeURIComponent).filter(Boolean).join("/"); } catch (_) {}
    return d;
  }
  function go(d) { location.hash = d ? folderHash(d) : ""; }

  // Add the types the apps' releases say they open (in the launcher's order) to OPENS.
  function addOpens() {
    for (const a of apps) {
      for (const ext of a.opens || []) {
        if (!/^[a-z0-9_+-]{1,16}$/.test(ext)) continue;
        const list = Object.hasOwn(OPENS, ext) ? OPENS[ext] : [];
        if (!list.includes(a.id)) OPENS[ext] = list.concat(a.id);
      }
    }
  }

  // The hosted apps that read a file, the one a click opens first (null when none does).
  function readers(path) {
    const name = baseName(path);
    const dot = name.lastIndexOf(".");
    const ext = dot > 0 ? name.slice(dot + 1).toLowerCase() : "";
    const list = ext && Object.hasOwn(OPENS, ext) ? OPENS[ext] : null;
    if (!list) return { main: null, all: [] };
    const all = list.filter((id) => id && byId.has(id));
    return { main: list[0] && byId.has(list[0]) ? list[0] : null, all };
  }

  async function importFiles(files) {
    const into = dir;
    for (const file of files) {
      const name = cleanName(file.name);
      let done = false;
      for (let i = 1; i < 100 && !done; i++) {
        const path = join(into, i === 1 ? name : numbered(name, i));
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
    if (!confirm(T.confirmDelete(baseName(path)))) return;
    const r = await fetch(apiPath(path), { method: "DELETE", credentials: "same-origin", headers: { "X-Craft-CSRF": csrf() } });
    if (!r.ok) notice(`${T.failed} ${path} (${await reason(r)})`);
    load();
  }

  async function rename(path) {
    const slash = path.lastIndexOf("/");
    const folder = path.slice(0, slash + 1), old = path.slice(slash + 1);
    const answer = prompt(T.renamePrompt, old);
    if (answer === null) return;
    const name = cleanName(answer);
    if (name === old) return;
    const r = await fetch(apiPath(path), {
      method: "POST", credentials: "same-origin",
      headers: { "X-Craft-CSRF": csrf(), "Content-Type": "application/json" },
      body: JSON.stringify({ to: folder + name }),
    });
    if (r.status === 409) notice(T.exists(name));
    else if (!r.ok) notice(`${T.failed} ${path} (${await reason(r)})`);
    else notice("");
    load();
  }

  function icon(id) {
    const a = byId.get(id);
    return a && a.icon ? el("img", { class: "ico", src: "../" + a.icon, alt: "" }) : el("span", { class: "ico" });
  }

  // Shown is the path below the folder shown (a search finds files in subfolders).
  function folderRow(f, shown) {
    return el("tr", { class: "folder" },
      el("td", { class: "name" }, el("span", { class: "ico folder-ico", "aria-hidden": "true" }, "📁"),
        el("a", { href: folderHash(f.path) }, shown)),
      el("td", { class: "num" }, f.items == null ? "" : T.items(f.items)),
      el("td", { class: "num" }),
      el("td", { class: "act" }));
  }

  function fileRow(file, shown) {
    const { main, all } = readers(file.path);
    const name = main
      ? el("a", { href: hostURL(main, { file: file.path }) }, shown)
      : el("span", { class: all.length ? "" : "none" }, shown);
    const actions = el("td", { class: "act" });
    const others = all.filter((id) => id !== main);
    if (others.length) {
      actions.append(el("select", {
        "aria-label": T.openWith,
        onchange: (e) => { if (e.target.value) location.href = hostURL(e.target.value, { file: file.path }); },
      }, el("option", { value: "" }, T.openWith), ...all.map((id) => el("option", { value: id }, byId.get(id).name))));
    }
    actions.append(
      el("a", { class: "dl", href: apiPath(file.path), download: baseName(file.path) }, T.download),
      el("button", { type: "button", onclick: () => rename(file.path) }, T.rename),
      el("button", { type: "button", class: "danger", onclick: () => remove(file.path) }, T.remove),
    );
    return el("tr", {},
      el("td", { class: "name" }, main ? icon(main) : el("span", { class: "ico" }), name),
      el("td", { class: "num" }, size(file.size)),
      el("td", { class: "num" }, file.modified ? fmtDate.format(new Date(file.modified * 1000)) : ""),
      actions);
  }

  function crumbs() {
    const parts = dir ? dir.split("/") : [];
    // A link to the folder shown ends the search.
    const link = (to, text) => el("a", { href: to ? folderHash(to) : "#", onclick: (e) => {
      e.preventDefault();
      if (to === dir) { query = ""; searchInput.value = ""; load(); } else go(to);
    } }, text);
    const nodes = [parts.length || query ? link("", T.root) : el("span", {}, T.root)];
    parts.forEach((p, i) => {
      const to = parts.slice(0, i + 1).join("/");
      nodes.push(el("span", { class: "sep" }, "›"),
        i + 1 < parts.length || query ? link(to, p) : el("span", {}, p));
    });
    return el("div", { class: "crumbs" }, ...nodes);
  }

  const searchInput = el("input", { type: "search", placeholder: T.search, "aria-label": T.search });
  let searchTimer = 0;
  searchInput.addEventListener("input", () => {
    clearTimeout(searchTimer);
    searchTimer = setTimeout(() => { query = searchInput.value.trim(); load(); }, 300);
  });
  searchInput.addEventListener("keydown", (e) => {
    if (e.key === "Escape" && searchInput.value) { searchInput.value = ""; query = ""; load(); }
  });
  const openableBox = el("input", { type: "checkbox", checked: onlyOpenable, onchange: (e) => {
    onlyOpenable = e.target.checked;
    localStorage.setItem("craft-docs-openable", onlyOpenable ? "1" : "0");
    load();
  } });
  const importInput = el("input", { type: "file", multiple: true, onchange: (e) => importFiles(e.target.files) });

  function renderNew() {
    const here = dir ? baseName(dir) : T.root;
    newEl.replaceChildren(
      el("div", { class: "label" }, T.newIn(here)),
      el("div", { class: "new" }, ...apps.map((a) =>
        el("a", { href: hostURL(a.id, dir ? { dir } : null) }, a.icon ? el("img", { src: "../" + a.icon, alt: "" }) : null, a.name))),
    );
    newEl.hidden = !apps.length;
  }

  function renderListing(listing) {
    const below = dir ? dir + "/" : "";
    const shown = (p) => p.startsWith(below) ? p.slice(below.length) : p;
    let files = listing.files;
    if (onlyOpenable) files = files.filter((f) => readers(f.path).all.length);
    const rows = [
      ...listing.folders.map((f) => folderRow(f, shown(f.path))),
      ...files.map((f) => fileRow(f, shown(f.path))),
    ];
    const bar = el("div", { class: "bar" }, crumbs(), el("div", { class: "tools" },
      searchInput,
      el("label", { class: "toggle" }, openableBox, T.onlyOpenable),
      el("label", { class: "btn", title: T.dropHint }, T.import, importInput)));
    const parts = [bar];
    if (query) parts.push(el("div", { class: "label" }, T.results(query, dir ? baseName(dir) : T.root)));
    if (rows.length) parts.push(el("table", {}, ...rows));
    else parts.push(el("div", { class: "empty" },
      query ? T.noResult : listing.files.length ? T.nothingOpens : T.empty));
    browserEl.replaceChildren(...parts);
    if (listing.truncated) notice(query ? T.moreResults : T.truncated);
  }

  async function load() {
    const mine = ++generation;
    notice("");
    try {
      const params = new URLSearchParams({ dir });
      if (query) params.set("q", query);
      const [appsR, filesR] = await Promise.all([
        apps.length ? null : fetch("api/apps", { cache: "no-store", credentials: "same-origin" }),
        fetch("api/files?" + params, { cache: "no-store", credentials: "same-origin" }),
      ]);
      if ((appsR && appsR.status === 401) || filesR.status === 401) return location.reload();
      if (appsR) {
        if (!appsR.ok) throw new Error(await reason(appsR));
        apps = (await appsR.json()).apps;
        byId = new Map(apps.map((a) => [a.id, a]));
        addOpens();
      }
      if (filesR.status === 404 && dir) return go(dir.includes("/") ? dir.slice(0, dir.lastIndexOf("/")) : "");
      if (!filesR.ok) throw new Error(await reason(filesR));
      const listing = await filesR.json();
      if (mine !== generation) return;
      renderNew();
      renderListing(listing);
    } catch (e) {
      if (mine === generation) notice(`${T.failed} ${e.message}`);
    }
  }

  browserEl.addEventListener("dragover", (e) => { e.preventDefault(); browserEl.classList.add("drop"); });
  browserEl.addEventListener("dragleave", () => browserEl.classList.remove("drop"));
  browserEl.addEventListener("drop", (e) => { e.preventDefault(); browserEl.classList.remove("drop"); importFiles(e.dataTransfer.files); });
  window.addEventListener("hashchange", () => {
    dir = readHash();
    query = ""; searchInput.value = "";
    load();
  });

  fetch("../auth/me", { cache: "no-store" }).then((r) => r.ok ? r.json() : null).then((me) => {
    if (me) document.getElementById("account").textContent = me.user;
  }).catch(() => {});
  dir = readHash();
  load();
})();
