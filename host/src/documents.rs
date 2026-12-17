//! Per-account document folders: plain files below `[documents] dir`, one folder per account,
//! that a page hosting an app opens files from and saves into (the apps' `craft-web-host`
//! messages). Every request is limited to the signed-in account's own folder.
//!
//! Paths are relative to that folder, `/`-separated. Every part is a name a person could give a
//! file on the NAS: no empty part, no `.` or `..`, nothing hidden (a leading `.` is how the
//! server names its temporary files), no control characters and none of `\ : * ? " < > |`,
//! which file sharing with Windows refuses.

use std::fs;
use std::io;
use std::net::SocketAddr;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

use axum::Json;
use axum::body::Body;
use axum::extract::{ConnectInfo, Path as UrlPath, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use http_body_util::BodyExt;
use serde::{Deserialize, Serialize};
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::auth::{CSRF_COOKIE, cookie, cookie_secure, csrf_cookie_at, csrf_ok};
use crate::fsutil::{DIR_MODE, FILE_MODE, fsync_dir, random_hex};
use crate::login::{Denied, authenticate, ctx, denied_page};
use crate::serve::{redirect, set_common_headers, simple};
use crate::server::Shared;

/// The most parts a path may have, and bytes a part or a whole path may take.
const MAX_DEPTH: usize = 16;
const MAX_PART_BYTES: usize = 255;
const MAX_PATH_BYTES: usize = 1024;
/// The most files a listing returns.
pub const MAX_LISTED: usize = 10_000;
/// The most files and folders a search returns, and entries it looks at.
pub const MAX_FOUND: usize = 500;
const MAX_SEARCHED: usize = 200_000;
const REFUSED_CHARS: &[char] = &['\\', ':', '*', '?', '"', '<', '>', '|'];

/// The parts of a relative document path, or `None` when it is not one a person could name.
pub fn clean_path(raw: &str) -> Option<Vec<String>> {
    if raw.is_empty() || raw.len() > MAX_PATH_BYTES {
        return None;
    }
    let parts: Vec<&str> = raw.split('/').collect();
    if parts.len() > MAX_DEPTH {
        return None;
    }
    parts
        .into_iter()
        .map(|p| clean_part(p).map(str::to_string))
        .collect()
}

fn clean_part(p: &str) -> Option<&str> {
    let ok = !p.is_empty()
        && p.len() <= MAX_PART_BYTES
        && !p.starts_with('.')
        && p.trim() == p
        && !p.ends_with('.')
        && !p
            .chars()
            .any(|c| c.is_control() || REFUSED_CHARS.contains(&c));
    ok.then_some(p)
}

/// The folder name of an account: its name in lowercase, as names are unique regardless of case.
/// `None` for a name that is not a safe folder name (only a proxy's names are not checked
/// when the account is created).
pub fn account_folder(user: &str) -> Option<String> {
    crate::users::valid_username(user)
        .then(|| user.to_ascii_lowercase())
        .filter(|n| clean_part(n).is_some())
}

/// Where the folders of deleted accounts are kept, below the documents directory. No account
/// can be named after it: user names start with a letter or digit.
pub const DELETED: &str = ".deleted";

/// Move the folder of an account being deleted to `DIR/.deleted/<account>-<UTC time>`, so that
/// an account created later under the same name starts empty while the files stay on disk.
/// Returns the new place, or `None` when the account has no folder (or there is no directory).
pub fn retire_account_folder(dir: &Path, user: &str) -> Result<Option<PathBuf>, String> {
    let Some(name) = account_folder(user) else {
        return Ok(None);
    };
    let src = dir.join(&name);
    match fs::symlink_metadata(&src) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", src.display())),
    }
    let aside = dir.join(DELETED);
    fs::DirBuilder::new()
        .recursive(true)
        .mode(DIR_MODE)
        .create(&aside)
        .map_err(|e| format!("{}: {e}", aside.display()))?;
    let stamp: String = crate::timeutil::now_iso()
        .chars()
        .filter(|c| !matches!(c, '-' | ':'))
        .collect();
    let mut dest = aside.join(format!("{name}-{stamp}"));
    if fs::symlink_metadata(&dest).is_ok() {
        dest = aside.join(format!("{name}-{stamp}-{}", random_hex(3)));
    }
    fs::rename(&src, &dest).map_err(|e| format!("moving {} aside: {e}", src.display()))?;
    let _ = fsync_dir(dir);
    let _ = fsync_dir(&aside);
    Ok(Some(dest))
}

/// Undo [`retire_account_folder`] when the account could not be deleted after all.
pub fn restore_account_folder(dir: &Path, user: &str, from: &Path) -> Result<(), String> {
    let name = account_folder(user).ok_or("not an account name")?;
    let dest = dir.join(name);
    if fs::symlink_metadata(&dest).is_ok() {
        return Err(format!("{} exists again", dest.display()));
    }
    fs::rename(from, &dest).map_err(|e| format!("moving {} back: {e}", from.display()))?;
    let _ = fsync_dir(dir);
    Ok(())
}

#[derive(Debug, PartialEq, Eq)]
pub enum DocError {
    /// The path is not one a person could name.
    BadPath,
    NotFound,
    /// A folder is in the way of a file, or a file of a folder, or the file exists and the
    /// caller asked to create it.
    Conflict,
    /// Over `[documents] max_file`.
    TooLarge,
    Io(String),
}

impl From<io::Error> for DocError {
    fn from(e: io::Error) -> Self {
        match e.kind() {
            io::ErrorKind::NotFound => DocError::NotFound,
            io::ErrorKind::AlreadyExists
            | io::ErrorKind::NotADirectory
            | io::ErrorKind::IsADirectory
            | io::ErrorKind::DirectoryNotEmpty => DocError::Conflict,
            _ => DocError::Io(e.to_string()),
        }
    }
}

/// An I/O failure on `path`, named in the message so that the log says where it happened.
fn at(path: &Path) -> impl FnOnce(io::Error) -> DocError + '_ {
    move |e| match DocError::from(e) {
        DocError::Io(m) => DocError::Io(format!("{}: {m}", path.display())),
        other => other,
    }
}

/// Whether the server can use the documents directory: an existing directory that it can list
/// and write into. Checked at startup, so that a missing volume or permission shows in the log
/// before anyone opens a document.
pub fn check_dir(dir: &Path) -> Result<(), String> {
    let meta = fs::metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    if !meta.is_dir() {
        return Err(format!("{} is not a directory", dir.display()));
    }
    fs::read_dir(dir).map_err(|e| format!("{} cannot be listed: {e}", dir.display()))?;
    let probe = dir.join(format!(".craft-probe-{}", random_hex(4)));
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(FILE_MODE)
        .open(&probe)
        .map_err(|e| format!("{} is not writable: {e}", dir.display()))?;
    fs::remove_file(&probe).map_err(|e| format!("{}: {e}", probe.display()))
}

/// One account's folder.
pub struct Folder {
    root: PathBuf,
}

#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct Entry {
    pub path: String,
    pub size: u64,
    /// Seconds since 1970.
    pub modified: u64,
}

fn entry(path: String, meta: &fs::Metadata) -> Entry {
    Entry {
        path,
        size: meta.len(),
        modified: meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map_or(0, |d| d.as_secs()),
    }
}

/// A folder in a listing, with the number of files and folders it holds (`None` when it could
/// not be read).
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct SubFolder {
    pub path: String,
    pub items: Option<usize>,
}

/// The folders and files of one folder, or those a search found.
#[derive(Debug, Serialize, Default)]
pub struct Listing {
    pub folders: Vec<SubFolder>,
    pub files: Vec<Entry>,
    pub truncated: bool,
}

/// Sort by name the way a person reads a listing: case aside, then as written.
fn by_name(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase()
        .cmp(&b.to_lowercase())
        .then_with(|| a.cmp(b))
}

/// The visible files and folders of a directory: names a person could give, no symbolic links.
fn visible(dir: &Path) -> io::Result<impl Iterator<Item = (String, PathBuf, fs::Metadata)>> {
    Ok(fs::read_dir(dir)?.filter_map(|item| {
        let item = item.ok()?;
        let name = item.file_name().to_string_lossy().into_owned();
        clean_part(&name)?;
        let meta = item.metadata().ok()?;
        (meta.is_dir() || meta.is_file()).then(|| (name, item.path(), meta))
    }))
}

fn sub_folder(path: String, dir: &Path) -> SubFolder {
    SubFolder {
        path,
        items: visible(dir).ok().map(Iterator::count),
    }
}

impl Folder {
    pub fn new(base: &Path, account: &str) -> Self {
        Self {
            root: base.join(account),
        }
    }

    /// The file a relative path names. Every existing part below the account's folder must be a
    /// real directory (or, last, a regular file): a symbolic link placed in the folder is never
    /// followed out of it.
    fn resolve(&self, rel: &str) -> Result<(PathBuf, Vec<String>), DocError> {
        let parts = clean_path(rel).ok_or(DocError::BadPath)?;
        let mut p = self.root.clone();
        for (i, part) in parts.iter().enumerate() {
            p.push(part);
            match fs::symlink_metadata(&p) {
                Ok(m) if m.file_type().is_symlink() => return Err(DocError::Conflict),
                Ok(m) if i + 1 < parts.len() && !m.is_dir() => return Err(DocError::Conflict),
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::NotFound => break,
                Err(e) => return Err(at(&p)(e)),
            }
        }
        Ok((self.root.join(parts.join("/")), parts))
    }

    /// Every file of the account, by path, at most [`MAX_LISTED`]. Hidden names and symbolic
    /// links are left out. A missing folder is an empty one.
    pub fn list(&self) -> Result<Vec<Entry>, DocError> {
        let mut out = Vec::new();
        let mut stack = vec![(self.root.clone(), String::new(), 0usize)];
        while let Some((dir, prefix, depth)) = stack.pop() {
            let rd = match fs::read_dir(&dir) {
                Ok(rd) => rd,
                Err(e) if e.kind() == io::ErrorKind::NotFound && depth == 0 => break,
                Err(e) => return Err(at(&dir)(e)),
            };
            for item in rd {
                let item = item.map_err(at(&dir))?;
                let name = item.file_name().to_string_lossy().into_owned();
                if clean_part(&name).is_none() {
                    continue;
                }
                let rel = format!("{prefix}{name}");
                let meta = item.metadata().map_err(at(&item.path()))?;
                if meta.is_dir() && depth + 1 < MAX_DEPTH {
                    stack.push((item.path(), format!("{rel}/"), depth + 1));
                } else if meta.is_file() {
                    out.push(entry(rel, &meta));
                    if out.len() >= MAX_LISTED {
                        out.sort_by(|a, b| a.path.cmp(&b.path));
                        return Ok(out);
                    }
                }
            }
        }
        out.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(out)
    }

    /// A folder by its relative path, `""` for the account's own.
    fn dir(&self, rel: &str) -> Result<PathBuf, DocError> {
        if rel.is_empty() {
            return Ok(self.root.clone());
        }
        let (p, _) = self.resolve(rel)?;
        match fs::symlink_metadata(&p) {
            Ok(m) if m.is_dir() => Ok(p),
            Ok(_) => Err(DocError::NotFound),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Err(DocError::NotFound),
            Err(e) => Err(at(&p)(e)),
        }
    }

    /// The folders and files directly in a folder, each sorted by name, at most [`MAX_LISTED`]
    /// in all. The account's own folder, missing, is an empty one.
    pub fn list_dir(&self, rel: &str) -> Result<Listing, DocError> {
        let dir = self.dir(rel)?;
        let items = match visible(&dir) {
            Ok(items) => items,
            Err(e) if e.kind() == io::ErrorKind::NotFound && rel.is_empty() => {
                return Ok(Listing::default());
            }
            Err(e) => return Err(at(&dir)(e)),
        };
        let prefix = if rel.is_empty() {
            String::new()
        } else {
            format!("{rel}/")
        };
        let mut out = Listing::default();
        for (name, path, meta) in items {
            if out.folders.len() + out.files.len() >= MAX_LISTED {
                out.truncated = true;
                break;
            }
            if meta.is_dir() {
                out.folders
                    .push(sub_folder(format!("{prefix}{name}"), &path));
            } else {
                out.files.push(entry(format!("{prefix}{name}"), &meta));
            }
        }
        out.folders.sort_by(|a, b| by_name(&a.path, &b.path));
        out.files.sort_by(|a, b| by_name(&a.path, &b.path));
        Ok(out)
    }

    /// The folders and files in a folder and below whose name holds `query`, case aside, at most
    /// [`MAX_FOUND`], sorted by path. A search that stops early says so.
    pub fn search(&self, rel: &str, query: &str) -> Result<Listing, DocError> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() || needle.len() > MAX_PART_BYTES {
            return Err(DocError::BadPath);
        }
        let start = self.dir(rel)?;
        let mut out = Listing::default();
        let mut seen = 0usize;
        let base = if rel.is_empty() {
            String::new()
        } else {
            format!("{rel}/")
        };
        let mut stack = vec![(start, base, 0usize)];
        'walk: while let Some((dir, prefix, depth)) = stack.pop() {
            let Ok(items) = visible(&dir) else { continue };
            for (name, path, meta) in items {
                seen += 1;
                if seen > MAX_SEARCHED || out.folders.len() + out.files.len() >= MAX_FOUND {
                    out.truncated = true;
                    break 'walk;
                }
                let rel = format!("{prefix}{name}");
                let hit = name.to_lowercase().contains(&needle);
                if meta.is_dir() {
                    if hit {
                        out.folders.push(sub_folder(rel.clone(), &path));
                    }
                    if depth + 1 < MAX_DEPTH {
                        stack.push((path, format!("{rel}/"), depth + 1));
                    }
                } else if hit {
                    out.files.push(entry(rel, &meta));
                }
            }
        }
        out.folders.sort_by(|a, b| by_name(&a.path, &b.path));
        out.files.sort_by(|a, b| by_name(&a.path, &b.path));
        Ok(out)
    }

    /// The regular file a path names.
    pub fn file(&self, rel: &str) -> Result<PathBuf, DocError> {
        let (p, _) = self.resolve(rel)?;
        let meta = fs::symlink_metadata(&p).map_err(at(&p))?;
        if !meta.is_file() {
            return Err(DocError::NotFound);
        }
        Ok(p)
    }

    /// A new file in the folder of `rel` to write a document into before [`Folder::commit`]
    /// moves it in place. Creates the folders on the way.
    pub fn temp_for(&self, rel: &str) -> Result<(PathBuf, fs::File), DocError> {
        let (p, parts) = self.resolve(rel)?;
        let dir = p.parent().expect("a resolved path has a parent");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(DIR_MODE)
            .create(dir)
            .map_err(at(dir))?;
        // A part made a folder above may have raced with a link; check again.
        self.resolve(&parts.join("/"))?;
        let tmp = dir.join(format!(".{}.{}.tmp", parts.last().unwrap(), random_hex(6)));
        let f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(FILE_MODE)
            .open(&tmp)
            .map_err(at(&tmp))?;
        Ok((tmp, f))
    }

    /// Move a written temporary file to `rel`, replacing a file there unless `create_only`.
    pub fn commit(&self, tmp: &Path, rel: &str, create_only: bool) -> Result<Entry, DocError> {
        let result = (|| {
            let (p, parts) = self.resolve(rel)?;
            match fs::symlink_metadata(&p) {
                Ok(m) if !m.is_file() => return Err(DocError::Conflict),
                Ok(_) if create_only => return Err(DocError::Conflict),
                _ => {}
            }
            if create_only {
                // No replacing a file created meanwhile: link fails if the name exists.
                fs::hard_link(tmp, &p).map_err(at(&p))?;
                fs::remove_file(tmp).map_err(at(tmp))?;
            } else {
                fs::rename(tmp, &p).map_err(at(&p))?;
            }
            let dir = p.parent().unwrap();
            fsync_dir(dir).map_err(at(dir))?;
            Ok(entry(parts.join("/"), &fs::metadata(&p).map_err(at(&p))?))
        })();
        if result.is_err() {
            let _ = fs::remove_file(tmp);
        }
        result
    }

    /// Give a file another path in the folder, never replacing a file that is there.
    pub fn rename(&self, from: &str, to: &str) -> Result<Entry, DocError> {
        let src = self.file(from)?;
        let (dest, parts) = self.resolve(to)?;
        if dest == src {
            return Ok(entry(
                parts.join("/"),
                &fs::metadata(&dest).map_err(at(&dest))?,
            ));
        }
        if fs::symlink_metadata(&dest).is_ok() {
            return Err(DocError::Conflict);
        }
        let dir = dest.parent().expect("a resolved path has a parent");
        fs::DirBuilder::new()
            .recursive(true)
            .mode(DIR_MODE)
            .create(dir)
            .map_err(at(dir))?;
        // A part made a folder above may have raced with a link; check again.
        self.resolve(&parts.join("/"))?;
        // A link fails if the name exists meanwhile, so nothing is ever replaced.
        fs::hard_link(&src, &dest).map_err(at(&dest))?;
        fs::remove_file(&src).map_err(at(&src))?;
        fsync_dir(dir).map_err(at(dir))?;
        let from_dir = src.parent().unwrap();
        if from_dir != dir {
            fsync_dir(from_dir).map_err(at(from_dir))?;
        }
        Ok(entry(
            parts.join("/"),
            &fs::metadata(&dest).map_err(at(&dest))?,
        ))
    }

    pub fn delete(&self, rel: &str) -> Result<(), DocError> {
        let p = self.file(rel)?;
        fs::remove_file(&p).map_err(at(&p))?;
        let dir = p.parent().unwrap();
        fsync_dir(dir).map_err(at(dir))?;
        Ok(())
    }
}

fn json_error(status: StatusCode, message: &str) -> Response<Body> {
    let mut res = (status, Json(serde_json::json!({ "error": message }))).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn doc_error(e: DocError) -> Response<Body> {
    match e {
        DocError::BadPath => json_error(StatusCode::BAD_REQUEST, "not a valid document path"),
        DocError::NotFound => json_error(StatusCode::NOT_FOUND, "no such document"),
        DocError::Conflict => json_error(StatusCode::CONFLICT, "a file or folder is in the way"),
        DocError::TooLarge => json_error(
            StatusCode::PAYLOAD_TOO_LARGE,
            "the document is larger than [documents] max_file",
        ),
        DocError::Io(m) => {
            log::error!("documents: {m}");
            json_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "the document store failed",
            )
        }
    }
}

/// The signed-in account's folder, or the response refusing the request.
#[allow(clippy::result_large_err)]
fn folder(
    s: &Shared,
    headers: &HeaderMap,
    peer: SocketAddr,
    writes: bool,
) -> Result<Folder, Response<Body>> {
    let cfg = s.cfg();
    if !cfg.documents.enabled {
        return Err(json_error(
            StatusCode::NOT_FOUND,
            "documents are not enabled",
        ));
    }
    let c = ctx(s, headers, peer);
    let principal = authenticate(s, headers, &c).map_err(|d| match d {
        Denied::Forbidden(m) => json_error(StatusCode::FORBIDDEN, m),
        Denied::Login | Denied::Challenge => {
            json_error(StatusCode::UNAUTHORIZED, "sign-in required")
        }
    })?;
    let name = account_folder(&principal.user).ok_or_else(|| {
        json_error(
            StatusCode::FORBIDDEN,
            "this account's name cannot be a folder name",
        )
    })?;
    if writes && !csrf_ok(headers, c.host.as_deref()) {
        return Err(json_error(
            StatusCode::FORBIDDEN,
            "missing or invalid CSRF token",
        ));
    }
    Ok(Folder::new(&cfg.documents.dir, &name))
}

#[derive(Deserialize)]
pub struct ListQuery {
    dir: Option<String>,
    q: Option<String>,
}

/// `GET /documents/api/files`: every file of the account; with `dir` (`""` for the account's
/// own folder), the folders and files directly in that folder; with `q`, those in it and below
/// whose name holds `q`.
pub async fn list(
    State(s): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(query): Query<ListQuery>,
    headers: HeaderMap,
) -> Response<Body> {
    let f = match folder(&s, &headers, peer, false) {
        Ok(f) => f,
        Err(r) => return r,
    };
    let result = tokio::task::spawn_blocking(move || {
        let listed = query.dir.is_some();
        let dir = query.dir.unwrap_or_default();
        let dir = dir.trim_matches('/');
        match (query.q, listed) {
            (Some(q), _) => f.search(dir, &q).map(|l| serde_json::json!(l)),
            (None, true) => f.list_dir(dir).map(|l| serde_json::json!(l)),
            (None, false) => f.list().map(|entries| {
                serde_json::json!({
                    "files": entries,
                    "truncated": entries.len() >= MAX_LISTED,
                })
            }),
        }
    })
    .await;
    match result {
        Ok(Ok(body)) => {
            let mut res = Json(body).into_response();
            res.headers_mut()
                .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
            res
        }
        Ok(Err(e)) => doc_error(e),
        Err(e) => doc_error(DocError::Io(e.to_string())),
    }
}

/// `GET`, `PUT` and `DELETE /documents/api/file/<path>`.
pub async fn file(
    State(s): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    UrlPath(rel): UrlPath<String>,
    req: Request,
) -> Response<Body> {
    let method = req.method().clone();
    let writes = method != Method::GET && method != Method::HEAD;
    let f = match folder(&s, req.headers(), peer, writes) {
        Ok(f) => f,
        Err(r) => return r,
    };
    match method {
        Method::GET | Method::HEAD => read(f, &rel, req).await,
        Method::PUT => {
            let create_only = req
                .headers()
                .get(header::IF_NONE_MATCH)
                .is_some_and(|v| v.as_bytes() == b"*");
            write(
                f,
                rel,
                req.into_body(),
                s.cfg().documents.max_file_bytes,
                create_only,
            )
            .await
        }
        // POST {"to": "<path>"}: rename, never over an existing file.
        Method::POST => {
            let to = match axum::body::to_bytes(req.into_body(), 4096)
                .await
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .and_then(|v| v.get("to").and_then(|t| t.as_str()).map(str::to_owned))
            {
                Some(to) => to,
                None => {
                    return json_error(StatusCode::BAD_REQUEST, "expected {\"to\": \"<path>\"}");
                }
            };
            match tokio::task::spawn_blocking(move || f.rename(&rel, &to)).await {
                Ok(Ok(entry)) => (StatusCode::OK, Json(entry)).into_response(),
                Ok(Err(e)) => doc_error(e),
                Err(e) => doc_error(DocError::Io(e.to_string())),
            }
        }
        Method::DELETE => match tokio::task::spawn_blocking(move || f.delete(&rel)).await {
            Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
            Ok(Err(e)) => doc_error(e),
            Err(e) => doc_error(DocError::Io(e.to_string())),
        },
        _ => json_error(StatusCode::METHOD_NOT_ALLOWED, "method not allowed"),
    }
}

async fn read(f: Folder, rel: &str, req: Request) -> Response<Body> {
    let path = match f.file(rel) {
        Ok(p) => p,
        Err(e) => return doc_error(e),
    };
    let (parts, _) = req.into_parts();
    let req = Request::from_parts(parts, Body::empty());
    let mut res = match ServeFile::new(path).oneshot(req).await {
        Ok(r) => r.map(Body::new),
        Err(never) => match never {},
    };
    // A document is data for the page, never a page of this origin: no type guessing, no
    // scripts, and a download when opened directly.
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    h.insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static("attachment"),
    );
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("sandbox; default-src 'none'"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    set_common_headers(&mut res);
    res
}

async fn write(f: Folder, rel: String, body: Body, max: u64, create_only: bool) -> Response<Body> {
    let f = Arc::new(f);
    let (tmp, file) = {
        let (f, rel) = (f.clone(), rel.clone());
        match tokio::task::spawn_blocking(move || f.temp_for(&rel)).await {
            Ok(Ok(t)) => t,
            Ok(Err(e)) => return doc_error(e),
            Err(e) => return doc_error(DocError::Io(e.to_string())),
        }
    };
    let written = copy_body(body, tokio::fs::File::from_std(file), max).await;
    let result = match written {
        Ok(()) => {
            let (f, tmp) = (f.clone(), tmp.clone());
            tokio::task::spawn_blocking(move || f.commit(&tmp, &rel, create_only))
                .await
                .unwrap_or_else(|e| Err(DocError::Io(e.to_string())))
        }
        Err(e) => Err(e),
    };
    match result {
        Ok(entry) => (StatusCode::OK, Json(entry)).into_response(),
        Err(e) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            doc_error(e)
        }
    }
}

async fn copy_body(body: Body, mut out: tokio::fs::File, max: u64) -> Result<(), DocError> {
    use tokio::io::AsyncWriteExt;
    let mut body = body;
    let mut total = 0u64;
    while let Some(frame) = body.frame().await {
        let frame = frame.map_err(|e| DocError::Io(format!("request body: {e}")))?;
        if let Ok(data) = frame.into_data() {
            total += data.len() as u64;
            if total > max {
                return Err(DocError::TooLarge);
            }
            out.write_all(&data)
                .await
                .map_err(|e| DocError::Io(format!("writing a document: {e}")))?;
        }
    }
    out.sync_all()
        .await
        .map_err(|e| DocError::Io(format!("writing a document: {e}")))?;
    Ok(())
}

const HOST_HTML: &str = include_str!("../assets/documents-host.html");
const HOST_JS: &str = include_str!("../assets/documents-host.js");
const LIST_HTML: &str = include_str!("../assets/documents.html");
const LIST_JS: &str = include_str!("../assets/documents.js");

/// Whether the launcher opens `app` on the account's documents: documents are on, the app is
/// enabled, served on this origin (an app on its own origin keeps its own browser storage and is
/// opened there) and speaks the `craft-web-host` messages. That is `[documents] apps` when set;
/// otherwise one of [`crate::config::DEFAULT_DOCUMENT_APPS`] or an app whose active release was
/// found to have the bridge (see [`crate::doc_support`]).
pub fn hosted(cfg: &crate::config::Config, app: &crate::config::AppConfig) -> bool {
    cfg.documents.enabled
        && cfg.is_enabled(app)
        && app.origin.is_none()
        && match &cfg.documents.apps {
            Some(list) => list.contains(&app.id),
            None => crate::doc_support::speaks_bridge(cfg, &app.id),
        }
}

#[derive(Serialize)]
struct HostedApp {
    id: String,
    name: String,
    /// Site-relative.
    icon: Option<String>,
    color: String,
    /// The extensions its release says it opens (lowercase, no dot), found in its repository's
    /// desktop entry; empty when unknown. The documents page adds them to its own table.
    opens: Vec<String>,
}

/// `GET /documents/api/apps`: the apps that open documents, in the launcher's order.
pub async fn apps(
    State(s): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response<Body> {
    if let Err(r) = folder(&s, &headers, peer, false) {
        return r;
    }
    let cfg = s.cfg();
    let known = crate::doc_support::known(&cfg.paths.state);
    let list: Vec<HostedApp> = cfg
        .apps
        .iter()
        .filter(|a| hosted(&cfg, a))
        .map(|a| HostedApp {
            id: a.id.clone(),
            name: a.name.clone(),
            icon: crate::assets::logo(&a.id),
            color: a.color.clone(),
            opens: known
                .get(&a.id)
                .and_then(|f| f.extensions.clone())
                .unwrap_or_default(),
        })
        .collect();
    let mut res = Json(serde_json::json!({ "apps": list })).into_response();
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

fn script(body: &'static str) -> Response<Body> {
    let mut res = Response::new(Body::from(body));
    res.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/javascript; charset=utf-8"),
    );
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    set_common_headers(&mut res);
    res
}

/// A page of the documents for a signed-in account that may keep them, with the CSRF cookie
/// of `/documents`.
fn account_page(
    s: &Shared,
    headers: &HeaderMap,
    peer: SocketAddr,
    path: &str,
    query: Option<&str>,
    html: String,
) -> Response<Body> {
    let c = ctx(s, headers, peer);
    match authenticate(s, headers, &c) {
        Ok(p) if account_folder(&p.user).is_some() => {}
        Ok(_) => {
            return simple(
                StatusCode::FORBIDDEN,
                "this account cannot keep documents\n",
            );
        }
        Err(d) => return denied_page(s, d, path, query),
    }
    let mut res = Response::new(Body::from(html));
    let h = res.headers_mut();
    h.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/html; charset=utf-8"),
    );
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    // Only this site may frame the page; an app it frames is on the same origin.
    h.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static("frame-ancestors 'self'"),
    );
    if cookie(headers, CSRF_COOKIE).is_none_or(|v| v.len() < 32) {
        let secure = cookie_secure(&s.cfg().auth, c.https);
        if let Ok(v) = HeaderValue::from_str(&csrf_cookie_at("/documents", &random_hex(32), secure))
        {
            h.append(header::SET_COOKIE, v);
        }
    }
    set_common_headers(&mut res);
    res
}

/// `GET /documents/`: the account's documents by app.
pub async fn list_page(
    State(s): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response<Body> {
    if !s.cfg().documents.enabled {
        return simple(StatusCode::NOT_FOUND, "not found\n");
    }
    account_page(
        &s,
        &headers,
        peer,
        "/documents/",
        None,
        LIST_HTML.to_string(),
    )
}

/// `GET /documents/list.js`.
pub async fn list_js(State(s): State<Arc<Shared>>) -> Response<Body> {
    if !s.cfg().documents.enabled {
        return simple(StatusCode::NOT_FOUND, "not found\n");
    }
    script(LIST_JS)
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

/// `GET /documents/host.js`: the script of the page hosting an app.
pub async fn host_js(State(s): State<Arc<Shared>>) -> Response<Body> {
    if !s.cfg().documents.enabled {
        return simple(StatusCode::NOT_FOUND, "not found\n");
    }
    script(HOST_JS)
}

/// `GET /documents/<app>`: to the page with a slash, so its relative links work.
pub async fn host_page_redirect(UrlPath(app): UrlPath<String>) -> Response<Body> {
    redirect(StatusCode::MOVED_PERMANENTLY, &format!("{app}/"))
}

/// `GET /documents/<app>/?file=<path>`: the page that frames the app with `?host=parent`, opens
/// the file in it and stores what it saves (see `assets/documents-host.js`).
pub async fn host_page(
    State(s): State<Arc<Shared>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    UrlPath(app_id): UrlPath<String>,
    req: Request,
) -> Response<Body> {
    let cfg = s.cfg();
    let Some(app) = cfg
        .apps
        .iter()
        .find(|a| a.id == app_id)
        .filter(|a| hosted(&cfg, a))
    else {
        return simple(StatusCode::NOT_FOUND, "not found\n");
    };
    let html = HOST_HTML
        .replace("{{APP}}", &html_escape(&app.id))
        .replace("{{ENTRY}}", &html_escape(&app.entry))
        .replace("{{NAME}}", &html_escape(&app.name));
    account_page(
        &s,
        req.headers(),
        peer,
        &format!("/documents/{app_id}/"),
        req.uri().query(),
        html,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_deleted_accounts_folder_is_moved_aside_not_reused() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(retire_account_folder(dir.path(), "Bob").unwrap(), None);
        fs::create_dir_all(dir.path().join("bob/gridcraft")).unwrap();
        fs::write(dir.path().join("bob/gridcraft/a.csv"), b"1").unwrap();
        let first = retire_account_folder(dir.path(), "Bob").unwrap().unwrap();
        assert!(!dir.path().join("bob").exists());
        assert_eq!(first.parent().unwrap(), dir.path().join(DELETED));
        let leaf = first.file_name().unwrap().to_str().unwrap();
        assert!(leaf.starts_with("bob-") && leaf.ends_with('Z'), "{leaf}");
        assert_eq!(fs::read(first.join("gridcraft/a.csv")).unwrap(), b"1");
        assert!(Folder::new(dir.path(), "bob").list().unwrap().is_empty());
        // The same name again, in the same second, keeps both.
        fs::create_dir(dir.path().join("bob")).unwrap();
        let second = retire_account_folder(dir.path(), "bob").unwrap().unwrap();
        assert_ne!(first, second);
        assert!(first.exists() && second.exists());
        restore_account_folder(dir.path(), "bob", &second).unwrap();
        assert!(dir.path().join("bob").is_dir());
        assert!(restore_account_folder(dir.path(), "bob", &first).is_err());
        // No documents directory at all: nothing to do.
        assert_eq!(
            retire_account_folder(&dir.path().join("none"), "bob").unwrap(),
            None
        );
    }

    #[test]
    fn a_folder_lists_its_own_folders_and_files_and_a_search_looks_below() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("ana");
        for p in ["Duck/Musique/Pochettes", "Duck/Vide", "Vince"] {
            fs::create_dir_all(root.join(p)).unwrap();
        }
        for (p, data) in [
            ("Duck/Musique/Paroles.docx", "a"),
            ("Duck/Musique/budget.xlsx", "bb"),
            ("Duck/Musique/Pochettes/Recto.png", "c"),
            ("Duck/Musique/.cache", "hidden"),
            ("Duck/notes musique.txt", "d"),
            ("Vince/Lettre.docx", "e"),
        ] {
            fs::write(root.join(p), data).unwrap();
        }
        std::os::unix::fs::symlink(dir.path(), root.join("Duck/out")).unwrap();
        let f = Folder::new(dir.path(), "ana");

        let top = f.list_dir("").unwrap();
        let folders: Vec<_> = top
            .folders
            .iter()
            .map(|d| (d.path.as_str(), d.items))
            .collect();
        assert_eq!(folders, [("Duck", Some(3)), ("Vince", Some(1))]);
        assert!(top.files.is_empty() && !top.truncated);

        let music = f.list_dir("Duck/Musique").unwrap();
        let folders: Vec<_> = music.folders.iter().map(|d| d.path.as_str()).collect();
        let files: Vec<_> = music
            .files
            .iter()
            .map(|e| (e.path.as_str(), e.size))
            .collect();
        assert_eq!(folders, ["Duck/Musique/Pochettes"]);
        assert_eq!(
            files,
            [
                ("Duck/Musique/budget.xlsx", 2),
                ("Duck/Musique/Paroles.docx", 1)
            ]
        );

        assert_eq!(f.list_dir("Duck/out").unwrap_err(), DocError::Conflict);
        assert_eq!(f.list_dir("Duck/Missing").unwrap_err(), DocError::NotFound);
        assert_eq!(
            f.list_dir("Vince/Lettre.docx").unwrap_err(),
            DocError::NotFound
        );
        assert_eq!(f.list_dir("../ana").unwrap_err(), DocError::BadPath);
        assert!(
            Folder::new(dir.path(), "nobody")
                .list_dir("")
                .unwrap()
                .files
                .is_empty()
        );

        let found = f.search("", "MUSIQUE").unwrap();
        let folders: Vec<_> = found.folders.iter().map(|d| d.path.as_str()).collect();
        let files: Vec<_> = found.files.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(folders, ["Duck/Musique"]);
        assert_eq!(files, ["Duck/notes musique.txt"]);
        let found = f.search("Duck/Musique", "o").unwrap();
        let files: Vec<_> = found.files.iter().map(|e| e.path.as_str()).collect();
        assert_eq!(
            files,
            [
                "Duck/Musique/Paroles.docx",
                "Duck/Musique/Pochettes/Recto.png"
            ]
        );
        assert_eq!(found.folders.len(), 1);
        assert!(f.search("", "out").unwrap().files.is_empty());
        assert_eq!(f.search("", "  ").unwrap_err(), DocError::BadPath);
    }

    #[test]
    fn renaming_moves_a_file_and_never_replaces_one() {
        let dir = tempfile::tempdir().unwrap();
        let f = Folder::new(dir.path(), "ana");
        for (rel, data) in [
            ("wordcraft/Your Name.docx", "a"),
            ("wordcraft/Lettre.docx", "b"),
        ] {
            let (tmp, _) = f.temp_for(rel).unwrap();
            fs::write(&tmp, data).unwrap();
            f.commit(&tmp, rel, true).unwrap();
        }
        assert_eq!(
            f.rename("wordcraft/Your Name.docx", "wordcraft/Lettre.docx"),
            Err(DocError::Conflict)
        );
        assert_eq!(
            f.rename("wordcraft/missing.docx", "wordcraft/x.docx"),
            Err(DocError::NotFound)
        );
        assert_eq!(
            f.rename("wordcraft/Your Name.docx", "../escape.docx"),
            Err(DocError::BadPath)
        );
        let e = f
            .rename("wordcraft/Your Name.docx", "wordcraft/Candidature.docx")
            .unwrap();
        assert_eq!(e.path, "wordcraft/Candidature.docx");
        let names: Vec<_> = f.list().unwrap().into_iter().map(|e| e.path).collect();
        assert_eq!(
            names,
            ["wordcraft/Candidature.docx", "wordcraft/Lettre.docx"]
        );
        assert_eq!(
            fs::read(dir.path().join("ana/wordcraft/Lettre.docx")).unwrap(),
            b"b"
        );
        // Into a new folder, and onto itself.
        f.rename("wordcraft/Candidature.docx", "archives/Candidature.docx")
            .unwrap();
        f.rename("archives/Candidature.docx", "archives/Candidature.docx")
            .unwrap();
        assert!(dir.path().join("ana/archives/Candidature.docx").is_file());
    }

    #[test]
    fn the_documents_directory_must_be_a_writable_directory() {
        let dir = tempfile::tempdir().unwrap();
        check_dir(dir.path()).unwrap();
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            0,
            "probe removed"
        );
        let missing = dir.path().join("missing");
        assert!(check_dir(&missing).unwrap_err().contains("missing"));
        let file = dir.path().join("file");
        fs::write(&file, b"x").unwrap();
        assert!(check_dir(&file).unwrap_err().contains("not a directory"));
    }

    #[test]
    fn io_failures_name_the_path() {
        let p = Path::new("/srv/documents/ana");
        let e = io::Error::from(io::ErrorKind::PermissionDenied);
        match at(p)(e) {
            DocError::Io(m) => assert!(m.starts_with("/srv/documents/ana: "), "{m}"),
            other => panic!("{other:?}"),
        }
        assert!(matches!(
            at(p)(io::Error::from(io::ErrorKind::NotFound)),
            DocError::NotFound
        ));
    }

    #[test]
    fn paths_a_person_could_name_are_accepted() {
        assert_eq!(
            clean_path("vectorcraft/Logo final (v2).svg").unwrap(),
            ["vectorcraft", "Logo final (v2).svg"]
        );
        assert_eq!(clean_path("été/naïve.txt").unwrap(), ["été", "naïve.txt"]);
        for bad in [
            "",
            "/a",
            "a/",
            "a//b",
            ".",
            "..",
            "a/../b",
            ".hidden",
            "a/.tmp",
            "a\\b",
            "a:b",
            "a*",
            "q?",
            "x\"y",
            "<a>",
            "p|q",
            "tab\there",
            " lead",
            "trail ",
            "dot.",
        ] {
            assert!(clean_path(bad).is_none(), "{bad:?}");
        }
        assert!(clean_path(&"a".repeat(MAX_PART_BYTES)).is_some());
        assert!(clean_path(&"a".repeat(MAX_PART_BYTES + 1)).is_none());
        assert!(clean_path(&vec!["a"; MAX_DEPTH].join("/")).is_some());
        assert!(clean_path(&vec!["a"; MAX_DEPTH + 1].join("/")).is_none());
    }

    #[test]
    fn account_folders_are_lowercase_names() {
        assert_eq!(account_folder("Alice").as_deref(), Some("alice"));
        assert_eq!(
            account_folder("bob.smith@example.org").as_deref(),
            Some("bob.smith@example.org")
        );
        for bad in ["", "../x", ".x", "a/b", "a b", "anonymous\u{0}"] {
            assert_eq!(account_folder(bad), None, "{bad:?}");
        }
    }

    fn put(f: &Folder, rel: &str, data: &[u8], create_only: bool) -> Result<Entry, DocError> {
        use std::io::Write;
        let (tmp, mut file) = f.temp_for(rel)?;
        file.write_all(data).unwrap();
        f.commit(&tmp, rel, create_only)
    }

    #[test]
    fn files_are_written_atomically_listed_read_and_deleted() {
        let base = tempfile::tempdir().unwrap();
        let f = Folder::new(base.path(), "alice");
        assert_eq!(f.list().unwrap(), [], "a missing folder is empty");
        let e = put(&f, "vectorcraft/logo.svg", b"<svg/>", false).unwrap();
        assert_eq!((e.path.as_str(), e.size), ("vectorcraft/logo.svg", 6));
        put(&f, "vectorcraft/logo.svg", b"<svg></svg>", false).unwrap();
        put(&f, "wordcraft/notes/a.docx", b"PK", false).unwrap();
        assert_eq!(
            put(&f, "wordcraft/notes/a.docx", b"PK2", true),
            Err(DocError::Conflict),
            "create-only does not replace"
        );
        assert_eq!(
            put(&f, "wordcraft/notes", b"x", false),
            Err(DocError::Conflict)
        );
        assert_eq!(
            put(&f, "vectorcraft/logo.svg/x", b"x", false),
            Err(DocError::Conflict)
        );
        fs::write(base.path().join("alice/vectorcraft/.hidden"), b"h").unwrap();
        let paths: Vec<_> = f.list().unwrap().into_iter().map(|e| e.path).collect();
        assert_eq!(paths, ["vectorcraft/logo.svg", "wordcraft/notes/a.docx"]);
        assert_eq!(
            fs::read(f.file("vectorcraft/logo.svg").unwrap()).unwrap(),
            b"<svg></svg>"
        );
        let leftovers: Vec<_> = fs::read_dir(base.path().join("alice/vectorcraft"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        f.delete("vectorcraft/logo.svg").unwrap();
        assert_eq!(f.delete("vectorcraft/logo.svg"), Err(DocError::NotFound));
        assert_eq!(f.file("wordcraft/notes"), Err(DocError::NotFound));
    }

    #[test]
    fn links_never_lead_out_of_the_account_folder() {
        let base = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret"), b"s").unwrap();
        let f = Folder::new(base.path(), "alice");
        put(&f, "a/x", b"x", false).unwrap();
        std::os::unix::fs::symlink(outside.path(), base.path().join("alice/out")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret"),
            base.path().join("alice/a/link"),
        )
        .unwrap();
        assert_eq!(f.file("out/secret"), Err(DocError::Conflict));
        assert_eq!(f.file("a/link"), Err(DocError::Conflict));
        assert_eq!(put(&f, "out/new", b"n", false), Err(DocError::Conflict));
        assert_eq!(put(&f, "a/link", b"n", false), Err(DocError::Conflict));
        assert_eq!(f.delete("a/link"), Err(DocError::Conflict));
        assert!(!outside.path().join("new").exists());
        assert_eq!(fs::read(outside.path().join("secret")).unwrap(), b"s");
        let paths: Vec<_> = f.list().unwrap().into_iter().map(|e| e.path).collect();
        assert_eq!(paths, ["a/x"]);
    }
}
