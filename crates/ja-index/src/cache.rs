//! Two-level persistent binary disk cache (`headers` + seekable `body` blob) for JDK jmods
//! and Maven/Gradle JARs.
//!
//! Inspired by IntelliJ IDEA's Stub Index:
//! - Startup loads ONLY tiny `ExternalClassHeader` records (FQN, package, kind, supertypes,
//!   and `(body_offset, body_len)` pointer) into RAM (~150 bytes/class instead of ~12 KB/class).
//! - Full method/field `ClassStub` bodies are deserialized on demand in <50µs via `pread`/seek
//!   when a class is actually referenced by user code!

use anyhow::Result;
use ja_bytecode::{parse_jar, parse_jmods_dir, ClassKind};
use ja_syntax::ClassStub;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::UNIX_EPOCH;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

const CACHE_SCHEMA_VERSION: u32 = 2;

/// Tiny in-memory header for an external JDK/JAR class (~150 bytes).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExternalClassHeader {
    pub fqn: String,
    pub package: String,
    pub simple_name: String,
    pub enclosing_fqn: Option<String>,
    pub kind: ClassKind,
    pub is_public: bool,
    pub super_class_name: Option<String>,
    pub interface_names: Vec<String>,
    pub body_offset: u64,
    pub body_len: u32,
}

#[derive(Serialize, Deserialize)]
struct CachedHeaderFile {
    schema_version: u32,
    fingerprint: String,
    headers: Vec<ExternalClassHeader>,
}

/// Loaded header bundle pointing to an on-disk seekable body blob file.
#[derive(Debug, Clone)]
pub struct IndexedArchiveHeaders {
    pub archive_path: Arc<PathBuf>,
    pub body_blob_path: Arc<PathBuf>,
    pub headers: Vec<ExternalClassHeader>,
}

pub fn cache_root_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("java-analyzer")
}

fn index_cache_dir() -> PathBuf {
    cache_root_dir().join("index-v2")
}

fn file_fingerprint(path: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(path.to_string_lossy().as_bytes());
    if let Ok(meta) = std::fs::metadata(path) {
        hasher.update(meta.len().to_le_bytes());
        if let Ok(mtime) = meta.modified() {
            if let Ok(dur) = mtime.duration_since(UNIX_EPOCH) {
                hasher.update(dur.as_secs().to_le_bytes());
            }
        }
    }
    hex_encode(&hasher.finalize())
}

fn dir_fingerprint(dir: &Path) -> String {
    let mut hasher = Sha256::new();
    hasher.update(dir.to_string_lossy().as_bytes());
    if let Ok(entries) = std::fs::read_dir(dir) {
        let mut names: Vec<(String, u64)> = entries
            .filter_map(|e| e.ok())
            .filter_map(|e| {
                let meta = e.metadata().ok()?;
                Some((e.file_name().to_string_lossy().into_owned(), meta.len()))
            })
            .collect();
        names.sort();
        for (n, sz) in names {
            hasher.update(n.as_bytes());
            hasher.update(sz.to_le_bytes());
        }
    }
    hex_encode(&hasher.finalize())
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn read_header_cache(hdr_path: &Path, body_path: &Path, expected_fp: &str) -> Option<Vec<ExternalClassHeader>> {
    if !body_path.exists() {
        return None;
    }
    let bytes = std::fs::read(hdr_path).ok()?;
    let cached: CachedHeaderFile = bincode::deserialize(&bytes).ok()?;
    if cached.schema_version == CACHE_SCHEMA_VERSION && cached.fingerprint == expected_fp {
        Some(cached.headers)
    } else {
        None
    }
}

fn write_two_level_cache(
    hdr_path: &Path,
    body_path: &Path,
    fingerprint: String,
    mut stubs: Vec<ClassStub>,
) -> Vec<ExternalClassHeader> {
    if let Some(parent) = hdr_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }

    // Sort stubs deterministically by FQN so parallel indexing (`rayon`) always produces
    // identical `.body` offsets and `.hdr` payloads even if multiple threads/processes race.
    stubs.sort_by(|a, b| a.fqn.cmp(&b.fqn));

    let unique = format!(
        "{}.{}",
        std::process::id(),
        TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
    );
    let tmp_body = body_path.with_extension(format!("body.{unique}.tmp"));
    let mut body_buf = Vec::with_capacity(stubs.len() * 256);
    let mut headers = Vec::with_capacity(stubs.len());

    for stub in &mut stubs {
        // Strip private external members (never accessible from outside the JAR) to shrink disk & RAM
        stub.fields.retain(|f| !f.modifiers.is_private);
        stub.methods.retain(|m| !m.modifiers.is_private);

        let offset = body_buf.len() as u64;
        if let Ok(encoded) = bincode::serialize(&*stub) {
            let len = encoded.len() as u32;
            body_buf.extend_from_slice(&encoded);

            headers.push(ExternalClassHeader {
                fqn: stub.fqn.clone(),
                package: stub.package.clone(),
                simple_name: stub.simple_name.clone(),
                enclosing_fqn: stub.enclosing_fqn.clone(),
                kind: stub.kind,
                is_public: stub.modifiers.is_public,
                super_class_name: stub.super_class.as_ref().map(|t| t.name.clone()),
                interface_names: stub.interfaces.iter().map(|i| i.name.clone()).collect(),
                body_offset: offset,
                body_len: len,
            });
        }
    }

    if let Ok(mut f) = File::create(&tmp_body) {
        if f.write_all(&body_buf).is_ok() && f.sync_data().is_ok() {
            if std::fs::rename(&tmp_body, body_path).is_err() {
                let _ = std::fs::remove_file(&tmp_body);
            }
        } else {
            let _ = std::fs::remove_file(&tmp_body);
        }
    }

    let hdr_payload = CachedHeaderFile {
        schema_version: CACHE_SCHEMA_VERSION,
        fingerprint,
        headers: headers.clone(),
    };
    if let Ok(hdr_bytes) = bincode::serialize(&hdr_payload) {
        let tmp_hdr = hdr_path.with_extension(format!("hdr.{unique}.tmp"));
        if std::fs::write(&tmp_hdr, &hdr_bytes).is_ok() {
            if std::fs::rename(&tmp_hdr, hdr_path).is_err() {
                let _ = std::fs::remove_file(&tmp_hdr);
            }
        } else {
            let _ = std::fs::remove_file(&tmp_hdr);
        }
    }

    headers
}

/// Load a single `ClassStub` body on demand from an indexed body blob file (< 50µs).
pub fn load_class_body_from_blob(
    body_blob_path: &Path,
    offset: u64,
    len: u32,
) -> Option<ClassStub> {
    let mut f = File::open(body_blob_path).ok()?;
    f.seek(SeekFrom::Start(offset)).ok()?;
    let mut buf = vec![0u8; len as usize];
    f.read_exact(&mut buf).ok()?;
    bincode::deserialize(&buf).ok()
}

/// Load a JAR's lightweight `ExternalClassHeader`s from disk cache, or parse & build the two-level cache.
pub fn load_or_index_archive_headers(jar_path: &Path) -> Result<IndexedArchiveHeaders> {
    let fp = file_fingerprint(jar_path);
    let hdr_path = index_cache_dir().join(format!("jar-{}.hdr", &fp[..24]));
    let body_path = index_cache_dir().join(format!("jar-{}.body", &fp[..24]));

    let headers = if let Some(hit) = read_header_cache(&hdr_path, &body_path, &fp) {
        hit
    } else {
        let models = parse_jar(jar_path)?;
        let stubs: Vec<ClassStub> = models
            .into_iter()
            .map(|m| ClassStub::from_bytecode(m, Some(jar_path.to_path_buf())))
            .collect();
        write_two_level_cache(&hdr_path, &body_path, fp, stubs)
    };

    Ok(IndexedArchiveHeaders {
        archive_path: Arc::new(jar_path.to_path_buf()),
        body_blob_path: Arc::new(body_path),
        headers,
    })
}

/// Load a JDK `jmods/` directory's lightweight headers from disk cache, or parse in parallel.
pub fn load_or_index_jmods_headers(jmods_dir: &Path) -> Result<IndexedArchiveHeaders> {
    let fp = dir_fingerprint(jmods_dir);
    let hdr_path = index_cache_dir().join(format!("jmods-{}.hdr", &fp[..24]));
    let body_path = index_cache_dir().join(format!("jmods-{}.body", &fp[..24]));

    let headers = if let Some(hit) = read_header_cache(&hdr_path, &body_path, &fp) {
        hit
    } else {
        let models = parse_jmods_dir(jmods_dir)?;
        let stubs: Vec<ClassStub> = models
            .into_iter()
            .map(|m| ClassStub::from_bytecode(m, Some(jmods_dir.to_path_buf())))
            .collect();
        write_two_level_cache(&hdr_path, &body_path, fp, stubs)
    };

    Ok(IndexedArchiveHeaders {
        archive_path: Arc::new(jmods_dir.to_path_buf()),
        body_blob_path: Arc::new(body_path),
        headers,
    })
}

/// Backwards-compatible helper returning headers directly (alias used by tests/callers).
pub fn load_or_index_archive(jar_path: &Path) -> Result<IndexedArchiveHeaders> {
    load_or_index_archive_headers(jar_path)
}

/// Backwards-compatible helper returning JDK headers directly.
pub fn load_or_index_jmods(jmods_dir: &Path) -> Result<IndexedArchiveHeaders> {
    load_or_index_jmods_headers(jmods_dir)
}
