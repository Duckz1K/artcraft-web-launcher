//! What each installed app does with documents, found without configuration:
//!
//! - whether its web build speaks the `craft-web-host` messages: the apps get the bridge from the
//!   shared `craft-web-host` crate (storytold/craft-libs). Its WebAssembly keeps the names of the
//!   messages as text (`handoff-done`, one only this contract uses) and the crate's source path
//!   in panic locations (`crates/web-host/src/`); a short text compared in code, such as
//!   `host=parent`, does not survive optimization. The active release's `.wasm` modules are
//!   searched for either, on disk, once per release;
//!   The apps whose December 2026 releases had it ([`DEFAULT_DOCUMENT_APPS`]) count as having it
//!   whatever the search finds, so that a change in how a release is built cannot take them off;
//! - the file types it opens: the `MimeType=` line of the Linux desktop entry that its repository
//!   publishes beside the code (`packaging/linux/ai.storyteller.<id>.desktop`, at the release's
//!   tag, from raw.githubusercontent.com), turned into extensions with the globs of the app's own
//!   types (`ai.storyteller.<id>.mime.xml` beside it) and [`MIME_EXTENSIONS`] for common ones.
//!   That list describes the desktop app; the web build may open fewer. Only apps with the bridge
//!   are asked, two small downloads per release (no GitHub API request).
//!
//! The result is kept in `STATE_DIR/documents-support.json`, per app, for the tag of its active
//! release, so restarts cost nothing; a failed download is tried again after [`RETRY_SECS`].
//! `[documents] apps` in config.toml, when set, replaces the bridge detection (see
//! [`crate::documents::hosted`]).

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use parking_lot::Mutex;
use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::config::{AppConfig, Config, DEFAULT_DOCUMENT_APPS, valid_repository};
use crate::fsutil::{atomic_write_json, read_json, walk_tree};
use crate::layout::{MARKER, active_version};
use crate::store::InstalledRelease;
use crate::timeutil::now_epoch;

/// The file below STATE_DIR.
pub const FILE: &str = "documents-support.json";
/// Where the desktop entries are read.
pub const RAW_BASE: &str = "https://raw.githubusercontent.com";
/// How long after a failed download it is tried again.
pub const RETRY_SECS: i64 = 3600;
/// Texts the bridge's WebAssembly carries, any one of which is enough.
const BRIDGE_TEXTS: &[&[u8]] = &[b"handoff-done", b"crates/web-host/src/"];
const MAX_DESKTOP: u64 = 64 << 10;
const MAX_MIME_XML: u64 = 256 << 10;
/// The most extensions kept for one app.
const MAX_EXTENSIONS: usize = 200;

/// What is known about one app's active release.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct Support {
    /// The release tag this was read from.
    pub tag: String,
    /// Its web build has the `craft-web-host` bridge.
    pub bridge: bool,
    /// The extensions it opens, lowercase, without the dot. `None` while they could not be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extensions: Option<Vec<String>>,
    /// When reading them last failed (epoch seconds).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed_at: Option<i64>,
}

pub type SupportMap = BTreeMap<String, Support>;

/// The last map read or written, by STATE_DIR.
type Cached = Option<(PathBuf, Arc<SupportMap>)>;
static CACHE: LazyLock<Mutex<Cached>> = LazyLock::new(|| Mutex::new(None));

/// What is known, from memory once read (this process is the only one that writes it).
pub fn known(state: &Path) -> Arc<SupportMap> {
    let mut cache = CACHE.lock();
    if let Some((dir, map)) = cache.as_ref()
        && dir == state
    {
        return map.clone();
    }
    let map: SupportMap = match read_json(&state.join(FILE)) {
        Ok(m) => m.unwrap_or_default(),
        Err(e) => {
            log::warn!("{e:#}; reading what the apps do with documents again");
            SupportMap::new()
        }
    };
    let map = Arc::new(map);
    *cache = Some((state.to_path_buf(), map.clone()));
    map
}

fn save(state: &Path, map: SupportMap) {
    if let Err(e) = atomic_write_json(&state.join(FILE), &map) {
        log::warn!("cannot save {FILE}: {e:#}");
    }
    *CACHE.lock() = Some((state.to_path_buf(), Arc::new(map)));
}

/// Whether the app speaks the `craft-web-host` messages, as far as is known without
/// `[documents] apps`: one of the surveyed apps, or its active release has the bridge.
pub fn speaks_bridge(cfg: &Config, id: &str) -> bool {
    DEFAULT_DOCUMENT_APPS.contains(&id) || known(&cfg.paths.state).get(id).is_some_and(|s| s.bridge)
}

/// Bring the map up to date with the enabled apps' active releases. Cheap when nothing changed:
/// one marker read per app. Returns whether anything changed.
pub fn refresh(cfg: &Config) -> bool {
    refresh_from(cfg, RAW_BASE)
}

pub(crate) fn refresh_from(cfg: &Config, base: &str) -> bool {
    if !cfg.documents.enabled {
        return false;
    }
    let state = &cfg.paths.state;
    let mut map = (*known(state)).clone();
    let now = now_epoch();
    let mut changed = false;
    for app in cfg.enabled_apps() {
        let Some(version) = active_version(cfg, app) else {
            continue;
        };
        let site = cfg.release_root(app).join(&version);
        let tag = read_json::<InstalledRelease>(&site.join(MARKER))
            .ok()
            .flatten()
            .map(|r| r.tag)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| version.clone());
        let old = map.get(&app.id).filter(|s| s.tag == tag);
        let bridge = match old {
            Some(s) => s.bridge,
            None => match has_bridge(&site) {
                Ok(b) => b,
                Err(e) => {
                    log::warn!(
                        "{}: cannot search {} for the documents bridge: {e}",
                        app.id,
                        site.display()
                    );
                    continue;
                }
            },
        };
        let opens = bridge || DEFAULT_DOCUMENT_APPS.contains(&app.id.as_str());
        let wants_formats = opens
            && old.is_none_or(|s| {
                s.extensions.is_none() && s.failed_at.is_none_or(|t| now - t >= RETRY_SECS)
            });
        if old.is_some() && !wants_formats {
            continue;
        }
        let mut next = Support {
            tag: tag.clone(),
            bridge,
            extensions: (!opens).then(Vec::new),
            failed_at: None,
        };
        if wants_formats {
            match formats(base, app, &tag, cfg.updater.http_timeout_secs) {
                Ok(exts) => {
                    log::info!(
                        "{} {tag}: opens documents ({})",
                        app.id,
                        if exts.is_empty() {
                            "no file type listed".into()
                        } else {
                            exts.join(", ")
                        }
                    );
                    next.extensions = Some(exts);
                }
                Err(e) => {
                    log::warn!("{} {tag}: cannot read the file types it opens: {e}", app.id);
                    next.failed_at = Some(now);
                }
            }
        } else if old.is_none() {
            log::info!("{} {tag}: no documents bridge", app.id);
        }
        if map.get(&app.id) != Some(&next) {
            map.insert(app.id.clone(), next);
            changed = true;
        }
    }
    if changed {
        save(state, map);
    }
    changed
}

/// Whether a WebAssembly module of the release at `site` carries the bridge's text.
pub fn has_bridge(site: &Path) -> io::Result<bool> {
    for p in walk_tree(site)? {
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let reader: Box<dyn Read> = if name.ends_with(".wasm") {
            if !p.is_file() {
                continue;
            }
            if crate::precompress::is_gzipped(&p)? {
                Box::new(flate2::read::MultiGzDecoder::new(File::open(&p)?))
            } else {
                Box::new(File::open(&p)?)
            }
        } else if let Some(plain) = name.strip_suffix(".gz").filter(|n| n.ends_with(".wasm")) {
            // A module shipped only gzipped; the copies written beside a `.wasm` are skipped.
            if p.with_file_name(plain).exists() || !p.is_file() {
                continue;
            }
            Box::new(flate2::read::MultiGzDecoder::new(File::open(&p)?))
        } else {
            continue;
        };
        if contains_any(reader, BRIDGE_TEXTS)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn contains_any(mut r: impl Read, needles: &[&[u8]]) -> io::Result<bool> {
    let mut buf = vec![0u8; 1 << 16];
    let mut carry: Vec<u8> = Vec::new();
    let keep = needles.iter().map(|n| n.len()).max().unwrap_or(1) - 1;
    loop {
        let n = r.read(&mut buf)?;
        if n == 0 {
            return Ok(false);
        }
        carry.extend_from_slice(&buf[..n]);
        if needles
            .iter()
            .any(|needle| carry.windows(needle.len()).any(|w| w == *needle))
        {
            return Ok(true);
        }
        if carry.len() > keep {
            carry.drain(..carry.len() - keep);
        }
    }
}

fn path_part(s: &str) -> String {
    s.bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"._-+".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect()
}

/// The extensions an app's release opens, from its repository's desktop entry. A release whose
/// repository has no desktop entry opens nothing found this way (an empty list, not an error).
fn formats(base: &str, app: &AppConfig, tag: &str, timeout: u64) -> Result<Vec<String>, String> {
    if !valid_repository(&app.repository) {
        return Ok(Vec::new());
    }
    let origin = crate::github::origin_of(base);
    let dir = format!(
        "{base}/{}/{}/packaging/linux/ai.storyteller.{}",
        app.repository,
        path_part(tag),
        path_part(&app.id)
    );
    let fetch =
        |url: String, max| crate::github::fetch_public(&url, max, timeout, origin.as_deref());
    let Some(desktop) = fetch(format!("{dir}.desktop"), MAX_DESKTOP)? else {
        return Ok(Vec::new());
    };
    let mimes = desktop_mime_types(&String::from_utf8_lossy(&desktop));
    if mimes.is_empty() {
        return Ok(Vec::new());
    }
    let globs = match fetch(format!("{dir}.mime.xml"), MAX_MIME_XML)? {
        Some(xml) => mime_globs(&String::from_utf8_lossy(&xml)),
        None => Vec::new(),
    };
    Ok(extensions(&mimes, &globs))
}

/// The MIME types of a desktop entry's `MimeType=` key, in the `[Desktop Entry]` group.
pub fn desktop_mime_types(text: &str) -> Vec<String> {
    let mut group = "";
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            group = line;
            continue;
        }
        if group != "[Desktop Entry]" {
            continue;
        }
        if let Some(v) = line.strip_prefix("MimeType") {
            let Some(v) = v.trim_start().strip_prefix('=') else {
                continue;
            };
            return v
                .split(';')
                .map(|m| m.trim().to_ascii_lowercase())
                .filter(|m| !m.is_empty() && m.contains('/') && !m.starts_with("x-scheme-handler/"))
                .collect();
        }
    }
    Vec::new()
}

/// `(MIME type, extension)` for each `*.ext` glob of a shared-mime-info file.
pub fn mime_globs(xml: &str) -> Vec<(String, String)> {
    static TYPE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?s)<mime-type\s+type="([^"]+)"(.*?)</mime-type>"#).unwrap()
    });
    static GLOB: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#"<glob\s+pattern="\*\.([A-Za-z0-9_+-]{1,16})""#).unwrap());
    let mut out = Vec::new();
    for t in TYPE.captures_iter(xml) {
        let mime = t[1].to_ascii_lowercase();
        for g in GLOB.captures_iter(&t[2]) {
            out.push((mime.clone(), g[1].to_ascii_lowercase()));
        }
    }
    out
}

/// The extensions of `mimes`, in their order, without repeats: the app's own globs first, then
/// [`MIME_EXTENSIONS`]. Types neither knows are left out.
pub fn extensions(mimes: &[String], globs: &[(String, String)]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push = |e: &str| {
        if out.len() < MAX_EXTENSIONS && !out.iter().any(|x| x == e) {
            out.push(e.to_string());
        }
    };
    for m in mimes {
        let own: Vec<_> = globs.iter().filter(|(t, _)| t == m).collect();
        if !own.is_empty() {
            own.iter().for_each(|(_, e)| push(e));
        } else if let Some((_, exts)) = MIME_EXTENSIONS.iter().find(|(t, _)| t == m) {
            exts.iter().for_each(|e| push(e));
        }
    }
    out
}

/// Extensions of the common types that the Craft apps' desktop entries list.
pub const MIME_EXTENSIONS: &[(&str, &[&str])] = &[
    ("application/pdf", &["pdf"]),
    ("application/rtf", &["rtf"]),
    ("text/rtf", &["rtf"]),
    ("text/markdown", &["md", "markdown"]),
    ("text/plain", &["txt"]),
    ("text/html", &["html", "htm"]),
    ("text/x-tex", &["tex"]),
    ("text/csv", &["csv"]),
    ("text/tab-separated-values", &["tsv"]),
    ("application/msword", &["doc"]),
    ("application/msword-template", &["dot"]),
    (
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        &["docx"],
    ),
    (
        "application/vnd.openxmlformats-officedocument.wordprocessingml.template",
        &["dotx"],
    ),
    (
        "application/vnd.ms-word.document.macroenabled.12",
        &["docm"],
    ),
    (
        "application/vnd.ms-word.template.macroenabled.12",
        &["dotm"],
    ),
    ("application/vnd.oasis.opendocument.text", &["odt"]),
    ("application/vnd.oasis.opendocument.spreadsheet", &["ods"]),
    ("application/vnd.oasis.opendocument.presentation", &["odp"]),
    ("application/vnd.ms-excel", &["xls"]),
    (
        "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        &["xlsx"],
    ),
    ("application/vnd.ms-excel.sheet.macroenabled.12", &["xlsm"]),
    (
        "application/vnd.ms-excel.sheet.binary.macroenabled.12",
        &["xlsb"],
    ),
    ("application/vnd.ms-powerpoint", &["ppt", "pps", "pot"]),
    (
        "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        &["pptx"],
    ),
    (
        "application/vnd.openxmlformats-officedocument.presentationml.slideshow",
        &["ppsx"],
    ),
    (
        "application/vnd.openxmlformats-officedocument.presentationml.template",
        &["potx"],
    ),
    ("application/vnd.adobe.indesign-idml-package", &["idml"]),
    ("application/illustrator", &["ai"]),
    ("application/postscript", &["eps", "ps"]),
    ("image/x-eps", &["eps"]),
    ("application/acad", &["dwg"]),
    ("image/vnd.dwg", &["dwg"]),
    ("image/vnd.dxf", &["dxf"]),
    ("application/x-dxf", &["dxf"]),
    ("application/vnd.hp-hpgl", &["plt", "hpgl"]),
    ("application/x-krita", &["kra"]),
    ("application/mxf", &["mxf"]),
    ("image/svg+xml", &["svg"]),
    ("image/svg+xml-compressed", &["svgz"]),
    ("image/png", &["png"]),
    ("image/jpeg", &["jpg", "jpeg"]),
    ("image/gif", &["gif"]),
    ("image/webp", &["webp"]),
    ("image/avif", &["avif"]),
    ("image/bmp", &["bmp"]),
    ("image/tiff", &["tif", "tiff"]),
    ("image/heic", &["heic"]),
    ("image/heif", &["heif"]),
    ("image/emf", &["emf"]),
    ("image/wmf", &["wmf"]),
    ("image/openraster", &["ora"]),
    ("image/vnd.adobe.photoshop", &["psd"]),
    ("image/x-psd", &["psd"]),
    ("image/vnd.microsoft.icon", &["ico"]),
    ("image/x-icon", &["ico"]),
    ("image/vnd.radiance", &["hdr"]),
    ("image/x-exr", &["exr"]),
    ("image/x-tga", &["tga"]),
    ("image/x-portable-anymap", &["pnm"]),
    ("image/x-portable-bitmap", &["pbm"]),
    ("image/x-portable-graymap", &["pgm"]),
    ("image/x-portable-pixmap", &["ppm"]),
    ("image/x-adobe-dng", &["dng"]),
    ("image/x-canon-cr2", &["cr2"]),
    ("image/x-canon-cr3", &["cr3"]),
    ("image/x-fuji-raf", &["raf"]),
    ("image/x-nikon-nef", &["nef"]),
    ("image/x-olympus-orf", &["orf"]),
    ("image/x-panasonic-rw", &["rw"]),
    ("image/x-panasonic-rw2", &["rw2"]),
    ("image/x-pentax-pef", &["pef"]),
    ("image/x-sony-arw", &["arw"]),
    ("audio/mpeg", &["mp3"]),
    ("audio/wav", &["wav"]),
    ("audio/x-wav", &["wav"]),
    ("audio/vnd.wave", &["wav"]),
    ("audio/aiff", &["aiff", "aif"]),
    ("audio/x-aiff", &["aiff", "aif"]),
    ("audio/flac", &["flac"]),
    ("audio/x-flac", &["flac"]),
    ("audio/ogg", &["ogg"]),
    ("audio/mp4", &["m4a"]),
    ("audio/midi", &["mid", "midi"]),
    ("audio/x-midi", &["mid", "midi"]),
    ("video/mp4", &["mp4"]),
    ("video/x-m4v", &["m4v"]),
    ("video/quicktime", &["mov"]),
    ("video/webm", &["webm"]),
    ("video/x-matroska", &["mkv"]),
    ("video/vnd.avi", &["avi"]),
    ("video/x-msvideo", &["avi"]),
    ("video/mpeg", &["mpg", "mpeg"]),
    ("video/mp2t", &["ts", "m2ts"]),
    ("video/3gpp", &["3gp"]),
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_desktop_entry() {
        let text = "[Desktop Entry]\nName=WordCraft\nMimeType=application/msword;text/markdown;x-scheme-handler/wordcraft;\n\n[Desktop Action New]\nMimeType=image/png;\n";
        assert_eq!(
            desktop_mime_types(text),
            ["application/msword", "text/markdown"]
        );
        assert!(desktop_mime_types("[Other]\nMimeType=text/csv;").is_empty());
    }

    #[test]
    fn maps_types_to_extensions() {
        let xml = r#"<mime-info><mime-type type="application/x-vectorcraft"><comment>x</comment>
            <glob pattern="*.vectorcraft"/><glob pattern="*.drawcraft"/></mime-type>
            <mime-type type="image/vnd.dxf"><glob pattern="*.DXF"/></mime-type></mime-info>"#;
        let globs = mime_globs(xml);
        assert_eq!(globs.len(), 3);
        let mimes: Vec<String> = [
            "application/x-vectorcraft",
            "image/vnd.dxf",
            "application/pdf",
            "application/x-unknown",
            "image/jpeg",
            "application/x-dxf",
        ]
        .map(String::from)
        .into();
        assert_eq!(
            extensions(&mimes, &globs),
            ["vectorcraft", "drawcraft", "dxf", "pdf", "jpg", "jpeg"]
        );
    }

    #[test]
    fn table_keys_are_lowercase() {
        for (m, _) in MIME_EXTENSIONS {
            assert_eq!(*m, m.to_ascii_lowercase());
        }
    }

    #[test]
    fn finds_the_bridge_in_wasm() {
        let dir = tempfile::tempdir().unwrap();
        let site = dir.path();
        std::fs::write(site.join("index.html"), b"handoff-done").unwrap();
        std::fs::write(site.join("app_bg.wasm"), b"\0asm nothing here").unwrap();
        assert!(!has_bridge(site).unwrap());
        // Across a read boundary.
        let mut big = vec![b'x'; (1 << 16) - 4];
        big.extend_from_slice(b"savedhandoff-done#");
        std::fs::write(site.join("app_bg.wasm"), &big).unwrap();
        assert!(has_bridge(site).unwrap());
        // A module stored gzipped, under its own name.
        std::fs::remove_file(site.join("app_bg.wasm")).unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        io::Write::write_all(&mut gz, &big).unwrap();
        let gz = gz.finish().unwrap();
        std::fs::create_dir(site.join("pkg")).unwrap();
        std::fs::write(site.join("pkg/app.wasm"), &gz).unwrap();
        assert!(has_bridge(site).unwrap());
        std::fs::remove_file(site.join("pkg/app.wasm")).unwrap();
        std::fs::write(site.join("pkg/app.wasm.gz"), &gz).unwrap();
        assert!(has_bridge(site).unwrap());
    }

    /// Answers each request with the body for its path, or 404; counts the requests.
    fn serve(routes: Vec<(String, String)>) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use std::io::{BufRead, BufReader, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = hits.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let path = line.split(' ').nth(1).unwrap_or("").to_string();
                loop {
                    let mut h = String::new();
                    if reader.read_line(&mut h).unwrap() <= 2 {
                        break;
                    }
                }
                let mut stream = stream;
                let reply = match routes.iter().find(|(p, _)| *p == path) {
                    Some((_, body)) => format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    ),
                    None => {
                        "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            .into()
                    }
                };
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (base, hits)
    }

    fn install(cfg: &Config, id: &str, version: &str, tag: &str, wasm: &[u8]) {
        let app = cfg.app(id).unwrap();
        let root = cfg.release_root(app);
        let site = root.join(version);
        std::fs::create_dir_all(&site).unwrap();
        std::fs::write(site.join("app_bg.wasm"), wasm).unwrap();
        crate::layout::write_marker(
            &site,
            &InstalledRelease {
                tag: tag.into(),
                ..Default::default()
            },
        )
        .unwrap();
        crate::layout::activate(cfg, app, version).unwrap();
    }

    #[test]
    fn refresh_reads_each_release_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = crate::config::Paths::from_env();
        p.config_file = dir.path().join("config/config.toml");
        std::fs::create_dir_all(dir.path().join("config")).unwrap();
        p.data = dir.path().join("data");
        p.state = dir.path().join("state");
        p.cache = dir.path().join("cache");
        p.work = dir.path().join("work");
        p.logs = None;
        std::fs::create_dir_all(&p.state).unwrap();
        std::fs::write(
            &p.config_file,
            format!(
                "[auth]\nmethods = [\"local\"]\n[documents]\nenabled = true\ndir = {:?}\n",
                dir.path().join("docs")
            ),
        )
        .unwrap();
        let cfg = crate::config::load_config(p).unwrap();
        let prefix = "/storytold/wordcraft/v1.0.0/packaging/linux/ai.storyteller.wordcraft";
        let (base, hits) = serve(vec![
            (
                format!("{prefix}.desktop"),
                "[Desktop Entry]\nMimeType=application/x-wordcraft;text/markdown;\n".into(),
            ),
            (
                format!("{prefix}.mime.xml"),
                r#"<mime-type type="application/x-wordcraft"><glob pattern="*.wcraft"/></mime-type>"#.into(),
            ),
        ]);
        let wordcraft = cfg.app("wordcraft").unwrap();
        let photocraft = cfg.app("photocraft").unwrap();
        // Before a release is searched, the surveyed apps are opened on documents.
        assert!(crate::documents::hosted(&cfg, wordcraft));
        assert!(!crate::documents::hosted(&cfg, photocraft));

        install(
            &cfg,
            "wordcraft",
            "1.0.0",
            "v1.0.0",
            b"../crates/web-host/src/web.rs..",
        );
        install(&cfg, "photocraft", "2.0.0", "v2.0.0", b"\0asm");
        assert!(refresh_from(&cfg, &base));
        let map = known(&cfg.paths.state);
        assert_eq!(
            map["wordcraft"],
            Support {
                tag: "v1.0.0".into(),
                bridge: true,
                extensions: Some(vec!["wcraft".into(), "md".into(), "markdown".into()]),
                failed_at: None,
            }
        );
        assert!(!map["photocraft"].bridge);
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert!(crate::documents::hosted(&cfg, wordcraft));

        // Nothing new: no request, nothing written.
        assert!(!refresh_from(&cfg, &base));
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 2);

        // A release with the bridge opens on documents; a surveyed app stays even without the
        // texts; a failed read is kept for later.
        install(&cfg, "wordcraft", "1.1.0", "v1.1.0", b"\0asm");
        install(&cfg, "photocraft", "2.1.0", "v2.1.0", b"openhandoff-done");
        assert!(refresh_from(&cfg, "http://127.0.0.1:9"));
        let map = known(&cfg.paths.state);
        assert!(!map["wordcraft"].bridge && map["wordcraft"].failed_at.is_some());
        assert!(crate::documents::hosted(&cfg, wordcraft));
        assert!(crate::documents::hosted(&cfg, photocraft));
        assert!(map["photocraft"].extensions.is_none() && map["photocraft"].failed_at.is_some());
        assert!(
            !refresh_from(&cfg, "http://127.0.0.1:9"),
            "retried too soon"
        );

        // `[documents] apps` replaces the detection.
        let mut manual = cfg.clone();
        manual.documents.apps = Some(vec!["wordcraft".into()]);
        assert!(crate::documents::hosted(&manual, wordcraft));
        assert!(!crate::documents::hosted(&manual, photocraft));
    }
}
