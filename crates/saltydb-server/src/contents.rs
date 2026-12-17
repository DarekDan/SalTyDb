//! The file manager (`Contents`): the folders `Applications` (always empty
//! here) and `Blobs`, whose documents are files in the process file folder
//! named `<ID>.blb`, as on the reference server, so processes read them as
//! files (`DatasourceNameForServer = 'prices.csv.blb'`).
//!
//! A document's content goes to and comes from its file as it is sent: an
//! upload is written to a file next to the document while it arrives (see
//! `upload_file`) and put in its place once the request is allowed; a read
//! is sent from the file a piece at a time. Neither is held in memory.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{json, Value};

use saltydb_core::Database;

use crate::odata::Segment;
use crate::rest::{bad_request, principal, Backend, Body, Call, Reply, R};

const FOLDERS: [&str; 2] = ["Applications", "Blobs"];

/// Whether a path is the file manager (handled here).
pub fn handles(segs: &[Segment]) -> bool {
    segs.first().is_some_and(|s| s.name.eq_ignore_ascii_case("Contents"))
}

fn folder_json(name: &str, contents: Option<Vec<Value>>) -> Value {
    let mut v = json!({ "ID": name, "Name": name, "Attributes": {} });
    if let Some(c) = contents {
        v["Contents"] = Value::Array(c);
    }
    v
}

/// A document's file, if its name is a plain file name.
fn blob_path(db: &Database, id: &str) -> R<PathBuf> {
    if id.is_empty() || id.contains(['/', '\\', ':']) || id == "." || id == ".." || id.chars().any(char::is_control) {
        return Err(bad_request(format!("'{id}' is not a valid document name")));
    }
    let cfg = db.config();
    let root = cfg.processes.file_directory.clone().unwrap_or_else(|| cfg.storage.data_directory.clone());
    Ok(root.join(format!("{id}.blb")))
}

/// Where the content of a document upload (`PUT`, `PATCH` or `POST` of
/// `Contents('Blobs')/Contents('<id>')/Content`) is written while it
/// arrives, once the caller's rights and the target document are checked:
/// a file of its own in the documents' folder, so putting it in place is a
/// rename. `None` for any other request (its body is read into memory as
/// usual).
pub fn prepare_upload(
    db: &Database,
    identity: &crate::auth::Identity,
    method: &str,
    resource: &str,
) -> Option<R<PathBuf>> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    if !matches!(method, "PUT" | "PATCH" | "POST") {
        return None;
    }
    let segs = crate::odata::parse_path(resource.trim_matches('/')).ok()?;
    match segs.as_slice() {
        [s, c, x]
            if s.name.eq_ignore_ascii_case("Contents")
                && c.name.eq_ignore_ascii_case("Contents")
                && c.key.is_some()
                && x.key.is_none()
                && x.name.eq_ignore_ascii_case("Content") =>
        {
            let folder_name = s.key_text().unwrap_or_default();
            let Some(f) = FOLDERS.iter().find(|f| f.eq_ignore_ascii_case(folder_name)).copied() else {
                return Some(Err(not_found(folder_name, "Folder")));
            };
            if f != "Blobs" {
                return Some(Err(not_found(c.key_text().unwrap_or_default(), "Entry")));
            }
            if !identity.principal().can_change_model() {
                return Some(Err(Reply::error(403, "63", "ObjectSecurityNoAdminRights")));
            }
            let id = c.key_text().unwrap_or_default();
            let path = match blob_path(db, id) {
                Ok(p) => p,
                Err(e) => return Some(Err(e)),
            };
            if !std::fs::metadata(&path).is_ok_and(|m| m.is_file()) {
                return Some(Err(not_found(id, "Entry")));
            }
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            Some(Ok(blob_root(db).join(format!(".upload-{}-{n}.part", std::process::id()))))
        }
        _ => None,
    }
}

fn blob_root(db: &Database) -> PathBuf {
    let cfg = db.config();
    cfg.processes.file_directory.clone().unwrap_or_else(|| cfg.storage.data_directory.clone())
}

/// An upload received into `received` becomes the document's file (one
/// a reader holds a moment is waited out).
fn put_in_place(received: &Path, path: &Path) -> R<()> {
    saltydb_core::wal::rename_over(received, path).map_err(|e| Reply::error(500, "500", e.to_string()))
}

fn document_json(id: &str, meta: &std::fs::Metadata) -> Value {
    let updated = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| crate::rest::iso_ms(d.as_millis() as u64))
        .unwrap_or_default();
    json!({
        "@odata.type": format!("#{}", crate::compat::type_name("Document")),
        "ID": id,
        "Name": id,
        "Attributes": {},
        "Size": meta.len(),
        "LastUpdated": updated,
        "Content@odata.mediaContentType": "application/octet-stream",
    })
}

fn documents(db: &Database) -> Vec<Value> {
    let mut out: Vec<(String, Value)> = Vec::new();
    if let Ok(dir) = std::fs::read_dir(blob_root(db)) {
        for e in dir.flatten().filter(|e| !e.file_name().to_string_lossy().starts_with(".upload-")) {
            let name = e.file_name().to_string_lossy().to_string();
            if let (Some(id), Ok(meta)) = (name.strip_suffix(".blb"), e.metadata()) {
                if meta.is_file() {
                    out.push((id.to_string(), document_json(id, &meta)));
                }
            }
        }
    }
    out.sort_by_key(|a| a.0.to_lowercase());
    out.into_iter().map(|(_, v)| v).collect()
}

fn not_found(name: &str, of: &str) -> Reply {
    Reply::error(404, "278", format!("{of} '{name}' does not exist."))
}

fn may_write() -> R<()> {
    if principal().can_change_model() {
        Ok(())
    } else {
        Err(Reply::error(403, "63", "ObjectSecurityNoAdminRights"))
    }
}

pub fn dispatch(db: &mut dyn Backend, call: &Call<'_>) -> R<Reply> {
    let Call { method, segs, opts, body, prefix, upload, .. } = *call;
    let database =
        db.database().cloned().ok_or_else(|| bad_request("Contents cannot be changed inside a change set."))?;
    let expand = opts.expand.iter().any(|e| e.property.eq_ignore_ascii_case("Contents"));
    let folder = |name: &str| FOLDERS.iter().find(|f| f.eq_ignore_ascii_case(name)).copied();
    // (Documents are the process file folder's: listed and read by those
    // who may put them there.)
    let listing = |f: &str| if f == "Blobs" && may_write().is_ok() { documents(&database) } else { Vec::new() };
    match (method, segs) {
        ("GET", [s]) if s.key.is_none() => {
            let value: Vec<Value> = FOLDERS.iter().map(|f| folder_json(f, expand.then(|| listing(f)))).collect();
            Ok(Reply::json(200, json!({ "@odata.context": format!("{prefix}$metadata#Contents"), "value": value })))
        }
        ("GET", [s]) => {
            let f =
                s.key_text().and_then(folder).ok_or_else(|| not_found(s.key_text().unwrap_or_default(), "Folder"))?;
            let mut v = folder_json(f, expand.then(|| listing(f)));
            crate::rest::prepend_context(&mut v, format!("{prefix}$metadata#Contents/$entity"));
            Ok(Reply::json(200, v))
        }
        (_, [s, c, rest @ ..]) if c.name.eq_ignore_ascii_case("Contents") => {
            let f =
                s.key_text().and_then(folder).ok_or_else(|| not_found(s.key_text().unwrap_or_default(), "Folder"))?;
            let ctx = format!("{prefix}$metadata#Contents('{f}')/Contents");
            match (method, rest) {
                ("GET", []) if c.key.is_none() => {
                    Ok(Reply::json(200, json!({ "@odata.context": ctx, "value": listing(f) })))
                }
                ("POST", []) if c.key.is_none() => {
                    may_write()?;
                    let v: Value = serde_json::from_slice(body).map_err(|e| bad_request(e.to_string()))?;
                    let ty = v.get("@odata.type").and_then(Value::as_str).unwrap_or_default();
                    if f != "Blobs" || !ty.to_ascii_lowercase().ends_with(".document") {
                        return Err(bad_request(format!(
                            "Only Document entries may be created in the Contents('{f}')/Contents collection."
                        )));
                    }
                    let id = v
                        .get("ID")
                        .or_else(|| v.get("Name"))
                        .and_then(Value::as_str)
                        .ok_or_else(|| bad_request("'ID' is required"))?;
                    let path = blob_path(&database, id)?;
                    if path.exists() {
                        return Err(Reply::error(400, "278", format!("'{id}' already exists.")));
                    }
                    std::fs::write(&path, b"").map_err(|e| Reply::error(500, "500", e.to_string()))?;
                    let meta = std::fs::metadata(&path).map_err(|e| Reply::error(500, "500", e.to_string()))?;
                    let mut out = document_json(id, &meta);
                    crate::rest::prepend_context(&mut out, format!("{ctx}/$entity"));
                    Ok(Reply::json(201, out))
                }
                (_, rest) if f == "Blobs" && c.key.is_some() => {
                    let id = c.key_text().unwrap_or_default();
                    let path = blob_path(&database, id)?;
                    let meta = std::fs::metadata(&path).ok().filter(|m| m.is_file());
                    match (method, rest) {
                        ("GET", []) => {
                            may_write()?;
                            let meta = meta.ok_or_else(|| not_found(id, "Entry"))?;
                            let mut out = document_json(id, &meta);
                            crate::rest::prepend_context(&mut out, format!("{ctx}/$entity"));
                            Ok(Reply::json(200, out))
                        }
                        ("DELETE", []) => {
                            may_write()?;
                            meta.ok_or_else(|| not_found(id, "Entry"))?;
                            std::fs::remove_file(&path).map_err(|e| Reply::error(500, "500", e.to_string()))?;
                            Ok(Reply::no_content())
                        }
                        ("GET", [x]) if x.name.eq_ignore_ascii_case("Content") => {
                            may_write()?;
                            meta.ok_or_else(|| not_found(id, "Entry"))?;
                            // Sent from the file as it is read: a large document is
                            // never held whole.
                            let file =
                                std::fs::File::open(&path).map_err(|e| Reply::error(500, "500", e.to_string()))?;
                            let file = std::sync::Arc::new(parking_lot::Mutex::new(Some(file)));
                            let send = move |w: &mut dyn std::io::Write| -> std::io::Result<()> {
                                let Some(mut f) = file.lock().take() else { return Ok(()) };
                                std::io::copy(&mut f, w).map(|_| ())
                            };
                            Ok(Reply::new(200, Body::Stream(std::sync::Arc::new(send)))
                                .with_header("Content-Type", "application/octet-stream".to_string()))
                        }
                        ("PUT" | "PATCH" | "POST", [x]) if x.name.eq_ignore_ascii_case("Content") => {
                            may_write()?;
                            meta.ok_or_else(|| not_found(id, "Entry"))?;
                            match upload {
                                // Received into a file of its own: put in place.
                                Some(received) => put_in_place(received, &path)?,
                                None => {
                                    std::fs::write(&path, body).map_err(|e| Reply::error(500, "500", e.to_string()))?
                                }
                            }
                            Ok(Reply::no_content())
                        }
                        _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
                    }
                }
                (_, _) if c.key.is_some() => Err(not_found(c.key_text().unwrap_or_default(), "Entry")),
                _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
            }
        }
        _ => Err(Reply::error(405, "278", format!("This resource does not take {method} requests."))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An upload takes the place of a document another program holds for a
    /// moment (a reader, a scanner) once it is let go, not refused.
    #[test]
    fn an_upload_replaces_a_document_held_for_a_moment() {
        let dir = tempfile::tempdir().unwrap();
        let (received, path) = (dir.path().join(".upload.part"), dir.path().join("report.txt"));
        std::fs::write(&path, b"old").unwrap();
        std::fs::write(&received, b"new").unwrap();
        // (Held a moment without leave to replace it, as a scanner or a
        // backup agent holds a file on Windows; elsewhere a held file is
        // replaced at once.)
        #[cfg(windows)]
        let held = {
            use std::os::windows::fs::OpenOptionsExt;
            std::fs::OpenOptions::new().read(true).share_mode(1).open(&path).unwrap()
        };
        #[cfg(not(windows))]
        let held = std::fs::File::open(&path).unwrap();
        let holder = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(200));
            drop(held);
        });
        assert!(put_in_place(&received, &path).is_ok());
        holder.join().unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"new");
    }
}
