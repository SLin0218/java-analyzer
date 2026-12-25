//! Pure-Rust JVM `.class`, `.jar`, and `.jmod` binary bytecode parser.
//!
//! Zero JVM processes required: extracts full class/interface/enum/record/annotation
//! metadata, generic signatures, parameter names, thrown exceptions, and annotations
//! directly from compiled bytecode, plus readable Java stub rendering for Go-to-Definition.

pub mod classfile;
pub mod signature;
pub mod archive;
pub mod stub_render;

pub use archive::{
    extract_source_from_archive, parse_class_dir, parse_jar, parse_jmod, parse_jmods_dir,
};
pub use classfile::{
    parse_class_bytes, ClassFlags, ClassKind, ClassModel, FieldModel, MethodModel, ParamModel,
    TypeParamModel,
};
pub use signature::{
    parse_class_signature, parse_field_descriptor, parse_field_signature, parse_method_descriptor,
    parse_method_signature, TypeRef, WildcardBound,
};
pub use stub_render::{render_class_stub, RenderedStub};
