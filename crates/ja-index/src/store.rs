//! Thread-safe, two-tier Stub Index (`Workspace` + `Lazy External Bytecode`) with
//! O(1) FQN/simple-name/package lookups, subtype hierarchy, identifier inverted index,
//! and ultra-low RAM footprint (~150 bytes per unvisited external JAR class).

use crate::cache::{load_class_body_from_blob, ExternalClassHeader, IndexedArchiveHeaders};
use crate::mybatis::MyBatisXmlStub;
use crate::source_locator::{extract_external_javadoc, ExternalJavadocBundle};
use ja_syntax::{ClassStub, FileStub, MemberOrigin, Modifiers};
use ja_vfs::TextRange;
use parking_lot::RwLock;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, Default)]
pub struct IndexStats {
    pub workspace_files: usize,
    pub workspace_classes: usize,
    pub external_classes: usize,
    pub loaded_external_bodies: usize,
    pub total_packages: usize,
}

#[derive(Clone)]
struct LazyExternalEntry {
    header: ExternalClassHeader,
    archive_path: Arc<PathBuf>,
    body_blob_path: Arc<PathBuf>,
}

impl LazyExternalEntry {
    /// Materialize a lightweight header-only `ClassStub` (no disk I/O!) for completion/search listings.
    fn to_header_stub(&self) -> ClassStub {
        ClassStub {
            fqn: self.header.fqn.clone(),
            package: self.header.package.clone(),
            simple_name: self.header.simple_name.clone(),
            enclosing_fqn: self.header.enclosing_fqn.clone(),
            kind: self.header.kind,
            modifiers: Modifiers {
                is_public: self.header.is_public,
                ..Default::default()
            },
            annotations: Vec::new(),
            type_params: Vec::new(),
            super_class: None,
            interfaces: Vec::new(),
            fields: Vec::new(),
            methods: Vec::new(),
            javadoc: None,
            name_range: TextRange::default(),
            full_range: TextRange::default(),
            source_path: None,
            archive_path: Some((*self.archive_path).clone()),
            origin: MemberOrigin::Bytecode,
        }
    }
}

#[derive(Default)]
struct InnerIndex {
    /// Workspace source file stubs (hot-updated per edit).
    files: HashMap<PathBuf, Arc<FileStub>>,
    /// Workspace classes by FQN (takes precedence over external bytecode).
    workspace_classes: HashMap<String, Arc<ClassStub>>,
    /// External JDK + Maven/Gradle JAR class headers (tiny, ~150 bytes/class!).
    external_headers: HashMap<String, LazyExternalEntry>,
    /// Eagerly-loaded or on-demand materialized external class bodies (bounded cache).
    external_bodies: HashMap<String, Arc<ClassStub>>,
    /// Simple name -> set of FQNs (workspace + external).
    simple_to_fqns: HashMap<String, Vec<String>>,
    /// Package name -> set of FQNs.
    package_to_fqns: HashMap<String, Vec<String>>,
    /// Known packages (sorted for prefix completion like `import java.util.`).
    packages: BTreeSet<String>,
    /// Direct subtypes: parent FQN -> child FQNs.
    subtypes: HashMap<String, Vec<String>>,
    /// Inverted index: identifier -> workspace files containing it (for fast Find References / Rename).
    ident_to_files: HashMap<String, HashSet<PathBuf>>,
    /// Optional JDK `lib/src.zip` path for Go-to-Definition into JDK sources.
    jdk_src_zip: Option<PathBuf>,
    /// Bounded on-demand cache of Javadoc comments parsed from JDK `src.zip` / `*-sources.jar` (max 256 classes).
    external_javadocs: HashMap<String, Arc<ExternalJavadocBundle>>,
    /// MyBatis Mapper XML index: XML file path -> stub.
    mybatis_by_file: HashMap<PathBuf, Arc<MyBatisXmlStub>>,
    /// MyBatis Mapper XML lookup: mapper FQN (`namespace`) -> XML file paths.
    mybatis_by_namespace: HashMap<String, Vec<PathBuf>>,
}

const MAX_CACHED_EXTERNAL_BODIES: usize = 4096;
const MAX_CACHED_EXTERNAL_JAVADOCS: usize = 256;

/// Concurrent Stub Index safe to share across all LSP worker tasks via `Arc<WorkspaceIndex>`.
#[derive(Default)]
pub struct WorkspaceIndex {
    inner: RwLock<InnerIndex>,
}

impl WorkspaceIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_jdk_src_zip(&self, path: Option<PathBuf>) {
        self.inner.write().jdk_src_zip = path;
    }

    pub fn jdk_src_zip(&self) -> Option<PathBuf> {
        self.inner.read().jdk_src_zip.clone()
    }

    /// Lazily retrieve (and cache up to 256 classes) Javadoc comments for an external JDK/Maven class.
    pub fn get_external_javadoc(&self, cls: &ClassStub) -> Arc<ExternalJavadocBundle> {
        if let Some(hit) = self.inner.read().external_javadocs.get(&cls.fqn) {
            return hit.clone();
        }
        let jdk_src = self.jdk_src_zip();
        let bundle = Arc::new(extract_external_javadoc(cls, jdk_src.as_deref()));
        let mut g = self.inner.write();
        if g.external_javadocs.len() >= MAX_CACHED_EXTERNAL_JAVADOCS {
            g.external_javadocs.clear();
        }
        g.external_javadocs.insert(cls.fqn.clone(), bundle.clone());
        bundle
    }

    /// Bulk-register lazy external archive headers (JDK jmods / Maven & Gradle JARs) with minimal RAM.
    pub fn add_external_archive_headers(&self, bundles: Vec<IndexedArchiveHeaders>) {
        let mut g = self.inner.write();
        let total_new: usize = bundles.iter().map(|b| b.headers.len()).sum();
        g.external_headers.reserve(total_new);

        for bundle in bundles {
            let archive_path = bundle.archive_path;
            let body_blob_path = bundle.body_blob_path;
            for hdr in bundle.headers {
                let fqn = hdr.fqn.clone();
                if g.external_headers.contains_key(&fqn) {
                    continue;
                }
                push_unique(&mut g.simple_to_fqns, hdr.simple_name.clone(), &fqn);
                if !hdr.package.is_empty() {
                    push_unique(&mut g.package_to_fqns, hdr.package.clone(), &fqn);
                    insert_package_prefixes(&mut g.packages, &hdr.package);
                }
                if let Some(sup) = &hdr.super_class_name {
                    if sup != "java.lang.Object" {
                        push_unique(&mut g.subtypes, sup.clone(), &fqn);
                    }
                }
                for iface in &hdr.interface_names {
                    push_unique(&mut g.subtypes, iface.clone(), &fqn);
                }
                g.external_headers.insert(
                    fqn,
                    LazyExternalEntry {
                        header: hdr,
                        archive_path: archive_path.clone(),
                        body_blob_path: body_blob_path.clone(),
                    },
                );
            }
        }
    }

    /// Bulk-insert full external `ClassStub`s (used for small compiled output dirs like `target/classes`).
    pub fn add_external_classes(&self, classes: Vec<ClassStub>) {
        let mut g = self.inner.write();
        for cls in classes {
            let fqn = cls.fqn.clone();
            let simple = cls.simple_name.clone();
            let pkg = cls.package.clone();
            let arc = Arc::new(cls);

            push_unique(&mut g.simple_to_fqns, simple, &fqn);
            if !pkg.is_empty() {
                push_unique(&mut g.package_to_fqns, pkg.clone(), &fqn);
                insert_package_prefixes(&mut g.packages, &pkg);
            }
            register_supertypes_vec(&mut g.subtypes, &arc);
            g.external_bodies.insert(fqn, arc);
        }
    }

    /// Incrementally update or insert a single workspace source `FileStub` (< 1ms).
    pub fn update_file(&self, stub: FileStub) {
        let mut g = self.inner.write();
        insert_workspace_file(&mut g, stub);
    }

    /// Bulk-insert many workspace `FileStub`s at initial indexing time.
    pub fn update_files_batch(&self, stubs: Vec<FileStub>) {
        let mut g = self.inner.write();
        for stub in stubs {
            insert_workspace_file(&mut g, stub);
        }
    }

    /// Remove a deleted workspace file from the index.
    pub fn remove_file(&self, path: &Path) {
        let mut g = self.inner.write();
        if let Some(old) = g.files.remove(path) {
            remove_file_entries(&mut g, path, &old);
        }
    }

    pub fn get_file(&self, path: &Path) -> Option<Arc<FileStub>> {
        self.inner.read().files.get(path).cloned()
    }

    pub fn all_workspace_files(&self) -> Vec<PathBuf> {
        self.inner.read().files.keys().cloned().collect()
    }

    /// Bulk-insert MyBatis `*Mapper.xml` stubs.
    pub fn update_mybatis_xmls_batch(&self, stubs: Vec<MyBatisXmlStub>) {
        let mut g = self.inner.write();
        for stub in stubs {
            insert_mybatis_xml(&mut g, stub);
        }
    }

    /// Update a single MyBatis `*Mapper.xml` stub.
    pub fn update_mybatis_xml(&self, stub: MyBatisXmlStub) {
        let mut g = self.inner.write();
        insert_mybatis_xml(&mut g, stub);
    }

    /// Remove a deleted MyBatis `*Mapper.xml` file.
    pub fn remove_mybatis_xml(&self, path: &Path) {
        let mut g = self.inner.write();
        if let Some(old) = g.mybatis_by_file.remove(path) {
            if let Some(list) = g.mybatis_by_namespace.get_mut(&old.namespace) {
                list.retain(|p| p != path);
            }
        }
    }

    /// Java -> XML: find `<mapper namespace="...">` location(s) for a Mapper interface FQN.
    pub fn find_mybatis_xml_for_mapper(&self, mapper_fqn: &str) -> Vec<(PathBuf, TextRange)> {
        let g = self.inner.read();
        let Some(paths) = g.mybatis_by_namespace.get(mapper_fqn) else {
            return Vec::new();
        };
        paths
            .iter()
            .filter_map(|p| g.mybatis_by_file.get(p))
            .map(|s| (s.path.clone(), s.namespace_range))
            .collect()
    }

    /// Java -> XML: find `<select|insert|update|delete id="...">` location(s) for a Mapper method.
    pub fn find_mybatis_xml_statement(
        &self,
        mapper_fqn: &str,
        method_name: &str,
    ) -> Vec<(PathBuf, TextRange)> {
        let g = self.inner.read();
        let Some(paths) = g.mybatis_by_namespace.get(mapper_fqn) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for p in paths {
            if let Some(stub) = g.mybatis_by_file.get(p) {
                for st in &stub.statements {
                    if st.id == method_name {
                        out.push((st.path.clone(), st.range));
                    }
                }
            }
        }
        out
    }

    /// XML -> Java: given a `*Mapper.xml` path and 0-based cursor line, return `(namespace_fqn, optional_statement_id)`.
    pub fn find_mybatis_mapper_for_xml(
        &self,
        xml_path: &Path,
        line: u32,
    ) -> Option<(String, Option<String>)> {
        let g = self.inner.read();
        let stub = g.mybatis_by_file.get(xml_path)?;
        let stmt_id = stub
            .statements
            .iter()
            .find(|st| line >= st.range.start.line && line <= st.end_line)
            .map(|st| st.id.clone());
        Some((stub.namespace.clone(), stmt_id))
    }

    /// Look up a full `ClassStub` by FQN (workspace source > RAM body cache > on-demand disk load!).
    pub fn get_class(&self, fqn: &str) -> Option<Arc<ClassStub>> {
        let lazy_info = {
            let g = self.inner.read();
            if let Some(ws) = g.workspace_classes.get(fqn) {
                return Some(ws.clone());
            }
            if let Some(body) = g.external_bodies.get(fqn) {
                return Some(body.clone());
            }
            g.external_headers
                .get(fqn)
                .map(|e| (e.body_blob_path.clone(), e.header.body_offset, e.header.body_len))
        };

        let (blob_path, offset, len) = lazy_info?;
        let stub = load_class_body_from_blob(&blob_path, offset, len)?;
        let arc = Arc::new(stub);

        let mut g = self.inner.write();
        if g.external_bodies.len() >= MAX_CACHED_EXTERNAL_BODIES {
            // Simple bounded eviction when cache exceeds cap
            let keep_keys: Vec<String> = g
                .external_bodies
                .keys()
                .filter(|k| k.starts_with("java.lang.") || k.starts_with("java.util."))
                .cloned()
                .collect();
            let keep_set: HashSet<String> = keep_keys.into_iter().collect();
            g.external_bodies.retain(|k, _| keep_set.contains(k));
        }
        g.external_bodies.insert(fqn.to_string(), arc.clone());
        Some(arc)
    }

    /// Fast existence check without triggering disk body load!
    pub fn has_class(&self, fqn: &str) -> bool {
        let g = self.inner.read();
        g.workspace_classes.contains_key(fqn)
            || g.external_headers.contains_key(fqn)
            || g.external_bodies.contains_key(fqn)
    }

    /// Find all FQNs matching a simple class name, ranked by relevance.
    pub fn find_fqns_by_simple_name(&self, simple_name: &str) -> Vec<String> {
        let g = self.inner.read();
        let Some(list) = g.simple_to_fqns.get(simple_name) else {
            return Vec::new();
        };
        let mut results = list.clone();
        results.sort_by_key(|fqn| {
            let tier = if g.workspace_classes.contains_key(fqn) {
                0
            } else if fqn.starts_with("java.lang.") {
                1
            } else if fqn.starts_with("java.util.") {
                2
            } else if fqn.starts_with("java.") {
                3
            } else if fqn.starts_with("javax.") || fqn.starts_with("jakarta.") {
                4
            } else if fqn.starts_with("org.springframework.") {
                5
            } else {
                6
            };
            (tier, fqn.len(), fqn.clone())
        });
        results
    }

    /// Return header-level classes declared directly in a package (zero disk body I/O!).
    pub fn classes_in_package(&self, pkg: &str) -> Vec<Arc<ClassStub>> {
        let g = self.inner.read();
        let Some(fqns) = g.package_to_fqns.get(pkg) else {
            return Vec::new();
        };
        fqns.iter()
            .filter_map(|f| {
                if let Some(ws) = g.workspace_classes.get(f) {
                    Some(ws.clone())
                } else if let Some(body) = g.external_bodies.get(f) {
                    Some(body.clone())
                } else {
                    g.external_headers.get(f).map(|e| Arc::new(e.to_header_stub()))
                }
            })
            .collect()
    }

    /// Find direct child packages starting with `prefix` (for `import java.util.` completion).
    pub fn subpackages(&self, prefix: &str) -> Vec<String> {
        let g = self.inner.read();
        let mut out = BTreeSet::new();
        let needle = if prefix.is_empty() {
            String::new()
        } else if prefix.ends_with('.') {
            prefix.to_string()
        } else {
            format!("{prefix}.")
        };
        for pkg in &g.packages {
            if needle.is_empty() {
                if let Some(first) = pkg.split('.').next() {
                    out.insert(first.to_string());
                }
            } else if let Some(rest) = pkg.strip_prefix(&needle) {
                if let Some(next_seg) = rest.split('.').next() {
                    if !next_seg.is_empty() {
                        out.insert(next_seg.to_string());
                    }
                }
            }
        }
        out.into_iter().collect()
    }

    /// Find direct subtypes/implementations of a class/interface FQN.
    pub fn direct_subtypes(&self, fqn: &str) -> Vec<Arc<ClassStub>> {
        let fqns: Vec<String> = {
            let g = self.inner.read();
            let mut found = HashSet::new();
            if let Some(list) = g.subtypes.get(fqn) {
                found.extend(list.iter().cloned());
            }
            if let Some(simple) = fqn.rsplit('.').next() {
                if let Some(list) = g.subtypes.get(simple) {
                    found.extend(list.iter().cloned());
                }
            }
            found.into_iter().collect()
        };
        fqns.into_iter().filter_map(|f| self.get_class(&f)).collect()
    }

    /// Return candidate workspace files containing a given identifier (O(1) lookup).
    pub fn candidate_files_for_identifier(&self, ident: &str) -> Vec<PathBuf> {
        let g = self.inner.read();
        g.ident_to_files
            .get(ident)
            .map(|s| s.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Fuzzy / camelCase / substring search across classes (uses lightweight headers, zero disk I/O!).
    pub fn search_classes(&self, query: &str, limit: usize) -> Vec<Arc<ClassStub>> {
        let g = self.inner.read();
        let q_lower = query.to_lowercase();
        let mut scored: Vec<(i32, Arc<ClassStub>)> = Vec::new();

        for cls in g.workspace_classes.values() {
            if let Some(score) = match_score(&cls.simple_name, &cls.fqn, query, &q_lower, true) {
                scored.push((score, cls.clone()));
            }
        }

        if scored.len() < limit && !query.is_empty() {
            for (fqn, entry) in &g.external_headers {
                if g.workspace_classes.contains_key(fqn) || !entry.header.is_public {
                    continue;
                }
                if let Some(score) =
                    match_score(&entry.header.simple_name, fqn, query, &q_lower, false)
                {
                    scored.push((score, Arc::new(entry.to_header_stub())));
                }
            }
            for (fqn, cls) in &g.external_bodies {
                if g.workspace_classes.contains_key(fqn)
                    || g.external_headers.contains_key(fqn)
                    || !cls.modifiers.is_public
                {
                    continue;
                }
                if let Some(score) = match_score(&cls.simple_name, fqn, query, &q_lower, false) {
                    scored.push((score, cls.clone()));
                }
            }
        }

        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.fqn.cmp(&b.1.fqn)));
        scored.truncate(limit);
        scored.into_iter().map(|(_, c)| c).collect()
    }

    pub fn stats(&self) -> IndexStats {
        let g = self.inner.read();
        IndexStats {
            workspace_files: g.files.len(),
            workspace_classes: g.workspace_classes.len(),
            external_classes: g.external_headers.len() + g.external_bodies.len(),
            loaded_external_bodies: g.external_bodies.len(),
            total_packages: g.packages.len(),
        }
    }
}

fn insert_mybatis_xml(g: &mut InnerIndex, stub: MyBatisXmlStub) {
    let path = stub.path.clone();
    if let Some(old) = g.mybatis_by_file.remove(&path) {
        if let Some(list) = g.mybatis_by_namespace.get_mut(&old.namespace) {
            list.retain(|p| p != &path);
        }
    }
    let ns = stub.namespace.clone();
    let list = g.mybatis_by_namespace.entry(ns).or_default();
    if !list.iter().any(|p| p == &path) {
        list.push(path.clone());
    }
    g.mybatis_by_file.insert(path, Arc::new(stub));
}

fn push_unique(map: &mut HashMap<String, Vec<String>>, key: String, val: &str) {
    let vec = map.entry(key).or_default();
    if !vec.iter().any(|existing| existing == val) {
        vec.push(val.to_string());
    }
}

fn insert_workspace_file(g: &mut InnerIndex, stub: FileStub) {
    let path = stub.path.clone();
    if let Some(old) = g.files.remove(&path) {
        remove_file_entries(g, &path, &old);
    }

    let arc_file = Arc::new(stub);
    for ident in &arc_file.identifiers {
        g.ident_to_files
            .entry(ident.clone())
            .or_default()
            .insert(path.clone());
    }

    for cls in &arc_file.classes {
        let fqn = cls.fqn.clone();
        let simple = cls.simple_name.clone();
        let pkg = cls.package.clone();
        let arc_cls = Arc::new(cls.clone());

        push_unique(&mut g.simple_to_fqns, simple, &fqn);
        if !pkg.is_empty() {
            push_unique(&mut g.package_to_fqns, pkg.clone(), &fqn);
            insert_package_prefixes(&mut g.packages, &pkg);
        }
        register_supertypes_vec(&mut g.subtypes, &arc_cls);
        g.workspace_classes.insert(fqn, arc_cls);
    }

    g.files.insert(path, arc_file);
}

fn remove_file_entries(g: &mut InnerIndex, path: &Path, old: &FileStub) {
    for ident in &old.identifiers {
        if let Some(set) = g.ident_to_files.get_mut(ident) {
            set.remove(path);
            if set.is_empty() {
                g.ident_to_files.remove(ident);
            }
        }
    }
    for cls in &old.classes {
        g.workspace_classes.remove(&cls.fqn);
        if !g.external_headers.contains_key(&cls.fqn) && !g.external_bodies.contains_key(&cls.fqn) {
            if let Some(list) = g.simple_to_fqns.get_mut(&cls.simple_name) {
                list.retain(|x| x != &cls.fqn);
            }
            if let Some(list) = g.package_to_fqns.get_mut(&cls.package) {
                list.retain(|x| x != &cls.fqn);
            }
        }
    }
}

fn insert_package_prefixes(packages: &mut BTreeSet<String>, pkg: &str) {
    let mut acc = String::new();
    for (i, part) in pkg.split('.').enumerate() {
        if i > 0 {
            acc.push('.');
        }
        acc.push_str(part);
        packages.insert(acc.clone());
    }
}

fn register_supertypes_vec(subtypes: &mut HashMap<String, Vec<String>>, cls: &ClassStub) {
    if let Some(sup) = &cls.super_class {
        if sup.name != "java.lang.Object" {
            push_unique(subtypes, sup.name.clone(), &cls.fqn);
        }
    }
    for iface in &cls.interfaces {
        push_unique(subtypes, iface.name.clone(), &cls.fqn);
    }
}

fn match_score(
    simple: &str,
    fqn: &str,
    query: &str,
    q_lower: &str,
    is_workspace: bool,
) -> Option<i32> {
    if query.is_empty() {
        return Some(if is_workspace { 100 } else { 10 });
    }
    let s_lower = simple.to_lowercase();
    let base_bonus = if is_workspace { 200 } else { 0 };
    if simple == query {
        return Some(base_bonus + 1000);
    }
    if s_lower.starts_with(q_lower) {
        return Some(base_bonus + 700 - (simple.len() as i32));
    }
    if camel_case_match(simple, query) {
        return Some(base_bonus + 550 - (simple.len() as i32));
    }
    if s_lower.contains(q_lower) {
        return Some(base_bonus + 400 - (simple.len() as i32));
    }
    if fqn.to_lowercase().contains(q_lower) {
        return Some(base_bonus + 150 - (fqn.len() as i32));
    }
    None
}

fn camel_case_match(candidate: &str, query: &str) -> bool {
    let q_chars: Vec<char> = query.chars().collect();
    if q_chars.is_empty() {
        return true;
    }
    let mut qi = 0;
    for ch in candidate.chars() {
        if qi >= q_chars.len() {
            return true;
        }
        let target = q_chars[qi];
        if ch == target || (target.is_lowercase() && ch.to_ascii_lowercase() == target) {
            qi += 1;
        }
    }
    qi >= q_chars.len()
}
