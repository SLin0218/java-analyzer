//! Error-tolerant Java syntax parser (`tree-sitter-java`), Stub extractor,
//! instant syntax diagnostics, and zero-JVM Lombok synthetic member generator.

pub mod lombok;
pub mod model;
pub mod parser;
pub mod stub;

pub use model::{
    AnnotationStub, ClassStub, FieldStub, FileStub, ImportStub, MemberOrigin, MethodStub,
    Modifiers, ParamStub, SyntaxDiagnostic, TypeParamStub,
};
pub use parser::{parse_java, parse_java_with_old};
pub use stub::{extract_file_stub, parse_type_ref_from_node, parse_type_ref_str};
