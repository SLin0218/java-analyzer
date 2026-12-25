//! Core AST Stub data structures shared between source parsing, bytecode import, indexing, and analysis.

use ja_bytecode::{ClassFlags, ClassKind, ClassModel, TypeRef};
use ja_vfs::TextRange;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Modifiers {
    pub is_public: bool,
    pub is_protected: bool,
    pub is_private: bool,
    pub is_static: bool,
    pub is_final: bool,
    pub is_abstract: bool,
    pub is_default: bool,
    pub is_synchronized: bool,
    pub is_sealed: bool,
}

impl From<ClassFlags> for Modifiers {
    fn from(f: ClassFlags) -> Self {
        Self {
            is_public: f.is_public(),
            is_protected: f.is_protected(),
            is_private: f.is_private(),
            is_static: f.is_static(),
            is_final: f.is_final(),
            is_abstract: f.is_abstract(),
            is_default: false,
            is_synchronized: false,
            is_sealed: false,
        }
    }
}

impl Modifiers {
    pub fn display_prefix(&self) -> String {
        let mut parts = Vec::new();
        if self.is_public {
            parts.push("public");
        } else if self.is_protected {
            parts.push("protected");
        } else if self.is_private {
            parts.push("private");
        }
        if self.is_static {
            parts.push("static");
        }
        if self.is_abstract {
            parts.push("abstract");
        }
        if self.is_final {
            parts.push("final");
        }
        if self.is_default {
            parts.push("default");
        }
        parts.join(" ")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MemberOrigin {
    Source,
    Bytecode,
    RecordComponent,
    Lombok(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnnotationStub {
    pub name: String,
    pub simple_name: String,
    pub raw_args: Option<String>,
    pub range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeParamStub {
    pub name: String,
    pub bounds: Vec<TypeRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamStub {
    pub name: String,
    pub ty: TypeRef,
    pub is_varargs: bool,
    pub annotations: Vec<AnnotationStub>,
    pub range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldStub {
    pub name: String,
    pub ty: TypeRef,
    pub modifiers: Modifiers,
    pub annotations: Vec<AnnotationStub>,
    pub javadoc: Option<String>,
    pub name_range: TextRange,
    pub full_range: TextRange,
    pub origin: MemberOrigin,
    pub is_enum_constant: bool,
    pub has_initializer: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MethodStub {
    pub name: String,
    pub type_params: Vec<TypeParamStub>,
    pub params: Vec<ParamStub>,
    pub return_type: TypeRef,
    pub throws: Vec<TypeRef>,
    pub modifiers: Modifiers,
    pub annotations: Vec<AnnotationStub>,
    pub javadoc: Option<String>,
    pub name_range: TextRange,
    pub full_range: TextRange,
    pub is_constructor: bool,
    pub origin: MemberOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassStub {
    pub fqn: String,
    pub package: String,
    pub simple_name: String,
    pub enclosing_fqn: Option<String>,
    pub kind: ClassKind,
    pub modifiers: Modifiers,
    pub annotations: Vec<AnnotationStub>,
    pub type_params: Vec<TypeParamStub>,
    pub super_class: Option<TypeRef>,
    pub interfaces: Vec<TypeRef>,
    pub fields: Vec<FieldStub>,
    pub methods: Vec<MethodStub>,
    pub javadoc: Option<String>,
    pub name_range: TextRange,
    pub full_range: TextRange,
    pub source_path: Option<PathBuf>,
    /// Binary archive path (`.jar` or `.jmod`) if loaded from bytecode.
    pub archive_path: Option<PathBuf>,
    pub origin: MemberOrigin,
}

impl ClassStub {
    /// Convert a bytecode `ClassModel` into a unified `ClassStub`.
    pub fn from_bytecode(model: ClassModel, archive_path: Option<PathBuf>) -> Self {
        let enclosing_fqn = if model.internal_name.contains('$') {
            let enc = model
                .internal_name
                .rsplit_once('$')
                .map(|(prefix, _)| prefix.replace('/', ".").replace('$', "."));
            enc
        } else {
            None
        };

        let type_params = model
            .type_params
            .into_iter()
            .map(|tp| TypeParamStub {
                name: tp.name,
                bounds: tp.bounds,
            })
            .collect();

        let deprecated_ann = || AnnotationStub {
            name: "java.lang.Deprecated".to_string(),
            simple_name: "Deprecated".to_string(),
            raw_args: None,
            range: TextRange::default(),
        };

        let fields = model
            .fields
            .into_iter()
            .map(|f| FieldStub {
                name: f.name,
                ty: f.ty,
                modifiers: Modifiers::from(f.flags),
                annotations: if f.deprecated {
                    vec![deprecated_ann()]
                } else {
                    Vec::new()
                },
                javadoc: None,
                name_range: TextRange::default(),
                full_range: TextRange::default(),
                origin: MemberOrigin::Bytecode,
                is_enum_constant: false,
                has_initializer: false,
            })
            .collect();

        let methods = model
            .methods
            .into_iter()
            .map(|m| MethodStub {
                name: m.name,
                type_params: m
                    .type_params
                    .into_iter()
                    .map(|tp| TypeParamStub {
                        name: tp.name,
                        bounds: tp.bounds,
                    })
                    .collect(),
                params: m
                    .params
                    .into_iter()
                    .map(|p| ParamStub {
                        name: p.name,
                        ty: p.ty,
                        is_varargs: p.is_varargs,
                        annotations: Vec::new(),
                        range: TextRange::default(),
                    })
                    .collect(),
                return_type: m.return_type,
                throws: m.throws,
                modifiers: Modifiers::from(m.flags),
                annotations: if m.deprecated {
                    vec![deprecated_ann()]
                } else {
                    Vec::new()
                },
                javadoc: None,
                name_range: TextRange::default(),
                full_range: TextRange::default(),
                is_constructor: m.is_constructor,
                origin: MemberOrigin::Bytecode,
            })
            .collect();

        Self {
            fqn: model.fqn,
            package: model.package,
            simple_name: model.simple_name,
            enclosing_fqn,
            kind: model.kind,
            modifiers: Modifiers::from(model.flags),
            annotations: if model.deprecated {
                vec![deprecated_ann()]
            } else {
                Vec::new()
            },
            type_params,
            super_class: model.super_class,
            interfaces: model.interfaces,
            fields,
            methods,
            javadoc: None,
            name_range: TextRange::default(),
            full_range: TextRange::default(),
            source_path: None,
            archive_path,
            origin: MemberOrigin::Bytecode,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportStub {
    pub path: String,
    pub is_static: bool,
    pub is_wildcard: bool,
    pub range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyntaxDiagnostic {
    pub message: String,
    pub range: TextRange,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FileStub {
    pub path: PathBuf,
    pub package: Option<String>,
    pub package_range: Option<TextRange>,
    pub imports: Vec<ImportStub>,
    pub classes: Vec<ClassStub>,
    pub syntax_errors: Vec<SyntaxDiagnostic>,
    /// Fast set of all identifiers appearing in this file (for Find References / Rename pre-filtering).
    pub identifiers: HashSet<String>,
}
