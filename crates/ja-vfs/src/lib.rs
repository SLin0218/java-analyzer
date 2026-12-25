//! Virtual File System (VFS) for `java-analyzer`.
//!
//! Manages in-memory open documents, on-disk fallback reads, UTF-8 <-> UTF-16 LSP position
//! conversion, and atomic workspace revision tracking for cooperative cancellation.

use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use url::Url;

/// A zero-based line and UTF-16 character position (LSP convention).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
pub struct LineCol {
    pub line: u32,
    pub col: u32,
}

/// A half-open range of UTF-16 line/column positions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct TextRange {
    pub start: LineCol,
    pub end: LineCol,
}

impl TextRange {
    pub fn new(start: LineCol, end: LineCol) -> Self {
        Self { start, end }
    }

    pub fn contains(&self, pos: LineCol) -> bool {
        pos >= self.start && pos <= self.end
    }
}

/// Precomputed line start byte offsets for O(log N) byte <-> LineCol conversions.
#[derive(Debug, Clone)]
pub struct LineIndex {
    line_starts: Vec<usize>,
    len: usize,
}

impl LineIndex {
    pub fn new(text: &str) -> Self {
        let mut line_starts = vec![0];
        for (idx, b) in text.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self {
            line_starts,
            len: text.len(),
        }
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    /// Convert a UTF-8 byte offset into an LSP UTF-16 `(line, col)`.
    pub fn byte_to_line_col(&self, text: &str, byte_offset: usize) -> LineCol {
        let offset = byte_offset.min(self.len);
        let line_idx = match self.line_starts.binary_search(&offset) {
            Ok(i) => i,
            Err(i) => i.saturating_sub(1),
        };
        let line_start = self.line_starts[line_idx];
        let slice = &text[line_start..offset];
        let col_utf16: usize = slice.chars().map(|c| c.len_utf16()).sum();
        LineCol {
            line: line_idx as u32,
            col: col_utf16 as u32,
        }
    }

    /// Convert an LSP UTF-16 `(line, col)` into a UTF-8 byte offset.
    pub fn line_col_to_byte(&self, text: &str, pos: LineCol) -> usize {
        let line_idx = pos.line as usize;
        if line_idx >= self.line_starts.len() {
            return self.len;
        }
        let line_start = self.line_starts[line_idx];
        let line_end = if line_idx + 1 < self.line_starts.len() {
            self.line_starts[line_idx + 1]
        } else {
            self.len
        };
        let line_text = &text[line_start..line_end];
        let mut utf16_acc = 0u32;
        for (byte_i, ch) in line_text.char_indices() {
            if utf16_acc >= pos.col {
                return line_start + byte_i;
            }
            if ch == '\n' || ch == '\r' {
                return line_start + byte_i;
            }
            utf16_acc += ch.len_utf16() as u32;
        }
        // Strip trailing newline if we reached end of line
        let trimmed = line_text.trim_end_matches(['\r', '\n']);
        line_start + trimmed.len()
    }

    /// Extract the text of a single line (without line terminator).
    pub fn line_text<'a>(&self, text: &'a str, line: u32) -> &'a str {
        let idx = line as usize;
        if idx >= self.line_starts.len() {
            return "";
        }
        let start = self.line_starts[idx];
        let end = if idx + 1 < self.line_starts.len() {
            self.line_starts[idx + 1]
        } else {
            self.len
        };
        text[start..end].trim_end_matches(['\r', '\n'])
    }
}

/// An immutable snapshot of a document stored in the VFS.
#[derive(Debug, Clone)]
pub struct Document {
    pub path: PathBuf,
    pub text: Arc<String>,
    pub line_index: Arc<LineIndex>,
    pub version: i32,
    pub is_open: bool,
}

impl Document {
    pub fn new(path: PathBuf, text: String, version: i32, is_open: bool) -> Self {
        let line_index = Arc::new(LineIndex::new(&text));
        Self {
            path,
            text: Arc::new(text),
            line_index,
            version,
            is_open,
        }
    }

    pub fn byte_to_line_col(&self, byte_offset: usize) -> LineCol {
        self.line_index.byte_to_line_col(&self.text, byte_offset)
    }

    pub fn line_col_to_byte(&self, pos: LineCol) -> usize {
        self.line_index.line_col_to_byte(&self.text, pos)
    }

    pub fn byte_range_to_text_range(&self, start: usize, end: usize) -> TextRange {
        TextRange {
            start: self.byte_to_line_col(start),
            end: self.byte_to_line_col(end),
        }
    }
}

/// Thread-safe Virtual File System supporting incremental edits and revision tracking.
#[derive(Debug, Default)]
pub struct Vfs {
    files: DashMap<PathBuf, Arc<Document>>,
    revision: AtomicU64,
}

impl Vfs {
    pub fn new() -> Self {
        Self {
            files: DashMap::new(),
            revision: AtomicU64::new(1),
        }
    }

    /// Current monotonically increasing revision number (bumped on every document mutation).
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    /// Bump and return the new revision number.
    pub fn bump_revision(&self) -> u64 {
        self.revision.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Open a document in memory (from LSP `didOpen`).
    pub fn open_document(&self, path: PathBuf, text: String, version: i32) -> Arc<Document> {
        let doc = Arc::new(Document::new(path.clone(), text, version, true));
        self.files.insert(path, doc.clone());
        self.bump_revision();
        doc
    }

    /// Replace full document content (from LSP `didChange` full sync).
    pub fn update_document(&self, path: &Path, text: String, version: i32) -> Arc<Document> {
        let doc = Arc::new(Document::new(path.to_path_buf(), text, version, true));
        self.files.insert(path.to_path_buf(), doc.clone());
        self.bump_revision();
        doc
    }

    /// Apply an incremental text edit range to an open document.
    pub fn apply_incremental_edit(
        &self,
        path: &Path,
        range: TextRange,
        replacement: &str,
        version: i32,
    ) -> Option<Arc<Document>> {
        let existing = self.files.get(path)?.clone();
        let start_byte = existing.line_col_to_byte(range.start);
        let end_byte = existing.line_col_to_byte(range.end);
        if start_byte > end_byte || end_byte > existing.text.len() {
            return None;
        }
        let mut new_text = String::with_capacity(
            existing.text.len() - (end_byte - start_byte) + replacement.len(),
        );
        new_text.push_str(&existing.text[..start_byte]);
        new_text.push_str(replacement);
        new_text.push_str(&existing.text[end_byte..]);
        Some(self.update_document(path, new_text, version))
    }

    /// Close a document (reload from disk if present, otherwise remove).
    pub fn close_document(&self, path: &Path) {
        if let Ok(disk_text) = std::fs::read_to_string(path) {
            let doc = Arc::new(Document::new(path.to_path_buf(), disk_text, 0, false));
            self.files.insert(path.to_path_buf(), doc);
        } else {
            self.files.remove(path);
        }
        self.bump_revision();
    }

    /// Load or refresh a file from disk if it is not currently open in the editor.
    pub fn load_from_disk(&self, path: &Path) -> std::io::Result<Arc<Document>> {
        if let Some(existing) = self.files.get(path) {
            if existing.is_open {
                return Ok(existing.clone());
            }
        }
        let text = std::fs::read_to_string(path)?;
        let doc = Arc::new(Document::new(path.to_path_buf(), text, 0, false));
        self.files.insert(path.to_path_buf(), doc.clone());
        Ok(doc)
    }

    /// Get a document snapshot from memory, falling back to reading from disk.
    pub fn get_or_read(&self, path: &Path) -> Option<Arc<Document>> {
        if let Some(doc) = self.files.get(path) {
            return Some(doc.clone());
        }
        self.load_from_disk(path).ok()
    }

    /// Get a document only if already cached in VFS.
    pub fn get(&self, path: &Path) -> Option<Arc<Document>> {
        self.files.get(path).map(|d| d.clone())
    }

    /// Remove a deleted file from VFS.
    pub fn remove(&self, path: &Path) {
        self.files.remove(path);
        self.bump_revision();
    }

    /// Return all open document paths.
    pub fn open_paths(&self) -> Vec<PathBuf> {
        self.files
            .iter()
            .filter(|e| e.value().is_open)
            .map(|e| e.key().clone())
            .collect()
    }
}

/// Convert an LSP file URL to a normalized `PathBuf`.
pub fn uri_to_path(uri: &Url) -> Option<PathBuf> {
    uri.to_file_path().ok()
}

/// Convert a filesystem path to a `file://` URL.
pub fn path_to_uri(path: &Path) -> Option<Url> {
    Url::from_file_path(path).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_line_index_ascii_and_utf16() {
        let text = "package demo;\n// 你好🚀\nclass Foo {}\n";
        let idx = LineIndex::new(text);
        assert_eq!(idx.line_count(), 4);

        // Start of line 2 ("class Foo {}")
        let byte = text.find("class").unwrap();
        let lc = idx.byte_to_line_col(text, byte);
        assert_eq!(lc, LineCol { line: 2, col: 0 });
        assert_eq!(idx.line_col_to_byte(text, lc), byte);

        // After emoji 🚀 (2 UTF-16 code units)
        let after_rocket = text.find("🚀").unwrap() + "🚀".len();
        let lc_rocket = idx.byte_to_line_col(text, after_rocket);
        // "// " (3) + "你好" (2) + "🚀" (2) = 7
        assert_eq!(lc_rocket, LineCol { line: 1, col: 7 });
        assert_eq!(idx.line_col_to_byte(text, lc_rocket), after_rocket);
    }

    #[test]
    fn test_incremental_edit() {
        let vfs = Vfs::new();
        let p = PathBuf::from("/tmp/Test.java");
        vfs.open_document(p.clone(), "class Foo {\n  int x;\n}\n".to_string(), 1);
        let updated = vfs
            .apply_incremental_edit(
                &p,
                TextRange::new(LineCol { line: 1, col: 6 }, LineCol { line: 1, col: 7 }),
                "count",
                2,
            )
            .unwrap();
        assert_eq!(updated.text.as_str(), "class Foo {\n  int count;\n}\n");
        assert_eq!(updated.version, 2);
    }
}
