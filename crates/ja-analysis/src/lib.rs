//! Semantic analysis, type inference, generic substitution, and IDE feature engine
//! for `java-analyzer`.

pub mod code_actions;
pub mod completion;
pub mod extras;
pub mod format;
pub mod hover;
pub mod navigation;
pub mod references;
pub mod scope;
pub mod types;

pub use code_actions::{compute_code_actions, ActionEdit, CodeActionResult};
pub use completion::{compute_completions, CompletionItemKindSimple, CompletionResult};
pub use extras::{
    call_hierarchy_incoming, call_hierarchy_outgoing, compute_inlay_hints,
    compute_native_diagnostics, compute_native_diagnostics_with_index, compute_semantic_tokens,
    type_hierarchy_subtypes, type_hierarchy_supertypes, CallHierarchyEdge, InlayHintItem,
    InlayHintKindSimple, NativeDiagnostic, NativeDiagnosticTag, NativeSeverity, SemanticTokenRaw,
    TypeHierarchyNode,
};
pub use format::{format_java_document, format_java_range, FormatOptions};
pub use hover::{compute_hover, compute_signature_help, HoverResult, SignatureHelpResult};
pub use navigation::{
    goto_declaration, goto_definition, goto_implementation, goto_mybatis_java_from_xml,
    goto_type_definition, NavLocation,
};
pub use references::{find_references, prepare_rename, rename_symbol, WorkspaceEditMap};
pub use scope::{infer_expr_type, LocalVar, ScopeContext};
pub use types::{
    collect_class_members, resolve_type_ref, substitute_type, ResolvedField, ResolvedMembers,
    ResolvedMethod, TypeSubst,
};
