//! Type conversions between internal `ja-*` types and `tower_lsp::lsp_types`.

use ja_analysis::{
    ActionEdit, CompletionItemKindSimple, CompletionResult, InlayHintItem, InlayHintKindSimple,
    NativeDiagnostic, NativeDiagnosticTag, NativeSeverity, NavLocation, SemanticTokenRaw,
};
use ja_bytecode::ClassKind;
use ja_javac::{JavacDiagnostic, JavacSeverity};
use ja_syntax::{ClassStub, FileStub, MemberOrigin};
use ja_vfs::{path_to_uri, LineCol, TextRange};
use tower_lsp::lsp_types::*;

pub fn to_lsp_pos(lc: LineCol) -> Position {
    Position {
        line: lc.line,
        character: lc.col,
    }
}

pub fn from_lsp_pos(p: Position) -> LineCol {
    LineCol {
        line: p.line,
        col: p.character,
    }
}

pub fn to_lsp_range(r: TextRange) -> Range {
    Range {
        start: to_lsp_pos(r.start),
        end: to_lsp_pos(r.end),
    }
}

pub fn from_lsp_range(r: Range) -> TextRange {
    TextRange {
        start: from_lsp_pos(r.start),
        end: from_lsp_pos(r.end),
    }
}

pub fn to_lsp_location(loc: &NavLocation) -> Option<Location> {
    let uri = path_to_uri(&loc.path)?;
    Some(Location {
        uri,
        range: to_lsp_range(loc.range),
    })
}

pub fn to_lsp_completion(item: CompletionResult) -> CompletionItem {
    let kind = match item.kind {
        CompletionItemKindSimple::Method => CompletionItemKind::METHOD,
        CompletionItemKindSimple::Constructor => CompletionItemKind::CONSTRUCTOR,
        CompletionItemKindSimple::Field => CompletionItemKind::FIELD,
        CompletionItemKindSimple::Variable => CompletionItemKind::VARIABLE,
        CompletionItemKindSimple::Class => CompletionItemKind::CLASS,
        CompletionItemKindSimple::Interface => CompletionItemKind::INTERFACE,
        CompletionItemKindSimple::Enum => CompletionItemKind::ENUM,
        CompletionItemKindSimple::Module => CompletionItemKind::MODULE,
        CompletionItemKindSimple::Keyword => CompletionItemKind::KEYWORD,
        CompletionItemKindSimple::Snippet => CompletionItemKind::SNIPPET,
    };

    let additional_text_edits = if item.additional_edits.is_empty() {
        None
    } else {
        Some(
            item.additional_edits
                .into_iter()
                .map(|e| TextEdit {
                    range: to_lsp_range(e.range),
                    new_text: e.new_text,
                })
                .collect(),
        )
    };

    CompletionItem {
        label: item.label,
        kind: Some(kind),
        detail: item.detail,
        documentation: item.documentation.map(|d| {
            Documentation::MarkupContent(MarkupContent {
                kind: MarkupKind::Markdown,
                value: d,
            })
        }),
        insert_text: Some(item.insert_text),
        insert_text_format: Some(if item.is_snippet {
            InsertTextFormat::SNIPPET
        } else {
            InsertTextFormat::PLAIN_TEXT
        }),
        sort_text: Some(item.sort_text),
        filter_text: item.filter_text,
        additional_text_edits,
        ..Default::default()
    }
}

pub fn to_lsp_native_diag(d: NativeDiagnostic) -> Diagnostic {
    let tags = if d.tags.is_empty() {
        None
    } else {
        Some(
            d.tags
                .into_iter()
                .map(|t| match t {
                    NativeDiagnosticTag::Unnecessary => DiagnosticTag::UNNECESSARY,
                    NativeDiagnosticTag::Deprecated => DiagnosticTag::DEPRECATED,
                })
                .collect(),
        )
    };
    Diagnostic {
        range: to_lsp_range(d.range),
        severity: Some(match d.severity {
            NativeSeverity::Error => DiagnosticSeverity::ERROR,
            NativeSeverity::Warning => DiagnosticSeverity::WARNING,
            NativeSeverity::Hint => DiagnosticSeverity::HINT,
        }),
        source: Some(d.source.to_string()),
        message: d.message,
        tags,
        ..Default::default()
    }
}

pub fn to_lsp_javac_diag(d: JavacDiagnostic) -> Diagnostic {
    let is_deprecated = d.code.contains("deprecated")
        || d.message.contains("has been deprecated")
        || d.message.contains("[deprecation]");
    let tags = if is_deprecated {
        Some(vec![DiagnosticTag::DEPRECATED])
    } else {
        None
    };
    Diagnostic {
        range: to_lsp_range(d.range),
        severity: Some(match d.severity {
            JavacSeverity::Error => DiagnosticSeverity::ERROR,
            JavacSeverity::Warning => DiagnosticSeverity::WARNING,
            JavacSeverity::Note => DiagnosticSeverity::INFORMATION,
        }),
        code: if d.code.is_empty() {
            None
        } else {
            Some(NumberOrString::String(d.code))
        },
        source: Some("javac".to_string()),
        message: d.message,
        tags,
        ..Default::default()
    }
}

pub fn class_kind_to_symbol_kind(k: ClassKind) -> SymbolKind {
    match k {
        ClassKind::Class | ClassKind::Record => SymbolKind::CLASS,
        ClassKind::Interface | ClassKind::Annotation => SymbolKind::INTERFACE,
        ClassKind::Enum => SymbolKind::ENUM,
    }
}

#[allow(deprecated)]
pub fn file_to_document_symbols(file: &FileStub) -> Vec<DocumentSymbol> {
    file.classes
        .iter()
        .filter(|c| matches!(c.origin, MemberOrigin::Source))
        .map(class_to_document_symbol)
        .collect()
}

#[allow(deprecated)]
fn class_to_document_symbol(cls: &ClassStub) -> DocumentSymbol {
    let mut children = Vec::new();
    for f in &cls.fields {
        if !matches!(f.origin, MemberOrigin::Source | MemberOrigin::RecordComponent) {
            continue;
        }
        children.push(DocumentSymbol {
            name: f.name.clone(),
            detail: Some(f.ty.simple_display_name()),
            kind: if f.is_enum_constant {
                SymbolKind::ENUM_MEMBER
            } else {
                SymbolKind::FIELD
            },
            tags: None,
            deprecated: None,
            range: to_lsp_range(f.full_range),
            selection_range: to_lsp_range(f.name_range),
            children: None,
        });
    }
    for m in &cls.methods {
        if !matches!(m.origin, MemberOrigin::Source | MemberOrigin::RecordComponent) {
            continue;
        }
        let params: Vec<String> = m
            .params
            .iter()
            .map(|p| p.ty.simple_display_name())
            .collect();
        children.push(DocumentSymbol {
            name: format!("{}({})", m.name, params.join(", ")),
            detail: if m.is_constructor {
                None
            } else {
                Some(m.return_type.simple_display_name())
            },
            kind: if m.is_constructor {
                SymbolKind::CONSTRUCTOR
            } else {
                SymbolKind::METHOD
            },
            tags: None,
            deprecated: None,
            range: to_lsp_range(m.full_range),
            selection_range: to_lsp_range(m.name_range),
            children: None,
        });
    }

    DocumentSymbol {
        name: cls.simple_name.clone(),
        detail: if cls.package.is_empty() {
            None
        } else {
            Some(cls.package.clone())
        },
        kind: class_kind_to_symbol_kind(cls.kind),
        tags: None,
        deprecated: None,
        range: to_lsp_range(cls.full_range),
        selection_range: to_lsp_range(cls.name_range),
        children: Some(children),
    }
}

pub fn to_lsp_inlay_hint(h: InlayHintItem) -> InlayHint {
    InlayHint {
        position: to_lsp_pos(h.position),
        label: InlayHintLabel::String(h.label),
        kind: Some(match h.kind {
            InlayHintKindSimple::Type => InlayHintKind::TYPE,
            InlayHintKindSimple::Parameter => InlayHintKind::PARAMETER,
        }),
        text_edits: None,
        tooltip: None,
        padding_left: Some(h.kind == InlayHintKindSimple::Type),
        padding_right: Some(h.kind == InlayHintKindSimple::Parameter),
        data: None,
    }
}

pub fn encode_semantic_tokens(raw: &[SemanticTokenRaw]) -> Vec<SemanticToken> {
    let mut out = Vec::with_capacity(raw.len());
    let mut prev_line = 0u32;
    let mut prev_col = 0u32;
    for t in raw {
        let delta_line = t.line.saturating_sub(prev_line);
        let delta_start = if delta_line == 0 {
            t.col.saturating_sub(prev_col)
        } else {
            t.col
        };
        out.push(SemanticToken {
            delta_line,
            delta_start,
            length: t.length,
            token_type: t.token_type,
            token_modifiers_bitset: t.modifiers_bitset,
        });
        prev_line = t.line;
        prev_col = t.col;
    }
    out
}

pub fn semantic_tokens_legend() -> SemanticTokensLegend {
    SemanticTokensLegend {
        token_types: vec![
            SemanticTokenType::NAMESPACE,
            SemanticTokenType::TYPE,
            SemanticTokenType::CLASS,
            SemanticTokenType::INTERFACE,
            SemanticTokenType::ENUM,
            SemanticTokenType::TYPE_PARAMETER,
            SemanticTokenType::PARAMETER,
            SemanticTokenType::VARIABLE,
            SemanticTokenType::PROPERTY,
            SemanticTokenType::ENUM_MEMBER,
            SemanticTokenType::METHOD,
            SemanticTokenType::DECORATOR,
        ],
        token_modifiers: vec![
            SemanticTokenModifier::DECLARATION,
            SemanticTokenModifier::STATIC,
            SemanticTokenModifier::READONLY,
        ],
    }
}

pub fn action_edits_to_workspace_edit(uri: Url, edits: Vec<ActionEdit>) -> WorkspaceEdit {
    let lsp_edits: Vec<TextEdit> = edits
        .into_iter()
        .map(|e| TextEdit {
            range: to_lsp_range(e.range),
            new_text: e.new_text,
        })
        .collect();
    let mut changes = std::collections::HashMap::new();
    changes.insert(uri, lsp_edits);
    WorkspaceEdit {
        changes: Some(changes),
        ..Default::default()
    }
}
