//! IntelliJ IDEA-inspired Stub Index with two-level persistent disk caching for JDK & JAR bytecode,
//! sub-millisecond incremental workspace updates, subtype hierarchy, and source/stub materialization.

pub mod cache;
pub mod mybatis;
pub mod source_locator;
pub mod store;

pub use cache::{
    cache_root_dir, load_class_body_from_blob, load_or_index_archive,
    load_or_index_archive_headers, load_or_index_jmods, load_or_index_jmods_headers,
    ExternalClassHeader, IndexedArchiveHeaders,
};
pub use mybatis::{parse_mybatis_xml, MyBatisStatement, MyBatisXmlStub};
pub use source_locator::{
    extract_external_javadoc, materialize_external_source, ExternalJavadocBundle,
    ExternalSourceTarget,
};
pub use store::{IndexStats, WorkspaceIndex};
