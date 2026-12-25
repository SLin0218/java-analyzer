//! JVM Type Descriptor and Generic Signature parser (JVMS §4.3 & §4.7.9.1).

use serde::{Deserialize, Serialize};
use std::fmt;

/// Wildcard bound for generic type arguments (`?`, `? extends Foo`, `? super Bar`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum WildcardBound {
    Unbounded,
    Extends(Box<TypeRef>),
    Super(Box<TypeRef>),
}

/// Structured Java type reference used across bytecode, syntax stubs, and type inference.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct TypeRef {
    /// Fully-qualified or unresolved type name (e.g. `"java.util.List"`, `"int"`, `"T"`, `"?"`).
    pub name: String,
    /// Generic type arguments (`<String, Integer>`).
    pub type_args: Vec<TypeRef>,
    /// Array dimensions (`0` for non-array, `1` for `T[]`, `2` for `T[][]`).
    pub array_dims: u8,
    /// True if this refers to a generic type variable (e.g. `T`, `E`, `K`, `V`).
    pub is_type_var: bool,
    /// Wildcard information if this is a wildcard type argument.
    pub wildcard: Option<WildcardBound>,
}

impl TypeRef {
    pub fn simple(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            type_args: Vec::new(),
            array_dims: 0,
            is_type_var: false,
            wildcard: None,
        }
    }

    pub fn with_args(name: impl Into<String>, type_args: Vec<TypeRef>) -> Self {
        Self {
            name: name.into(),
            type_args,
            array_dims: 0,
            is_type_var: false,
            wildcard: None,
        }
    }

    pub fn type_var(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            type_args: Vec::new(),
            array_dims: 0,
            is_type_var: true,
            wildcard: None,
        }
    }

    pub fn wildcard(bound: WildcardBound) -> Self {
        Self {
            name: "?".to_string(),
            type_args: Vec::new(),
            array_dims: 0,
            is_type_var: false,
            wildcard: Some(bound),
        }
    }

    pub fn void() -> Self {
        Self::simple("void")
    }

    pub fn object() -> Self {
        Self::simple("java.lang.Object")
    }

    pub fn with_array_dims(mut self, dims: u8) -> Self {
        self.array_dims = dims;
        self
    }

    pub fn is_primitive(&self) -> bool {
        self.array_dims == 0
            && matches!(
                self.name.as_str(),
                "boolean" | "byte" | "char" | "short" | "int" | "long" | "float" | "double" | "void"
            )
    }

    pub fn simple_display_name(&self) -> String {
        if let Some(wb) = &self.wildcard {
            return match wb {
                WildcardBound::Unbounded => "?".to_string(),
                WildcardBound::Extends(inner) => format!("? extends {}", inner.simple_display_name()),
                WildcardBound::Super(inner) => format!("? super {}", inner.simple_display_name()),
            };
        }
        let base = self
            .name
            .rsplit('.')
            .next()
            .unwrap_or(&self.name)
            .replace('$', ".");
        let mut out = base;
        if !self.type_args.is_empty() {
            out.push('<');
            for (i, arg) in self.type_args.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                out.push_str(&arg.simple_display_name());
            }
            out.push('>');
        }
        for _ in 0..self.array_dims {
            out.push_str("[]");
        }
        out
    }
}

impl fmt::Display for TypeRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(wb) = &self.wildcard {
            return match wb {
                WildcardBound::Unbounded => write!(f, "?"),
                WildcardBound::Extends(inner) => write!(f, "? extends {inner}"),
                WildcardBound::Super(inner) => write!(f, "? super {inner}"),
            };
        }
        write!(f, "{}", self.name)?;
        if !self.type_args.is_empty() {
            write!(f, "<")?;
            for (i, arg) in self.type_args.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "{arg}")?;
            }
            write!(f, ">")?;
        }
        for _ in 0..self.array_dims {
            write!(f, "[]")?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedTypeParam {
    pub name: String,
    pub bounds: Vec<TypeRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedClassSignature {
    pub type_params: Vec<ParsedTypeParam>,
    pub super_class: Option<TypeRef>,
    pub interfaces: Vec<TypeRef>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedMethodSignature {
    pub type_params: Vec<ParsedTypeParam>,
    pub params: Vec<TypeRef>,
    pub return_type: TypeRef,
    pub throws: Vec<TypeRef>,
}

struct SigCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> SigCursor<'a> {
    fn new(s: &'a str) -> Self {
        Self {
            bytes: s.as_bytes(),
            pos: 0,
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn next(&mut self) -> Option<u8> {
        let b = self.peek()?;
        self.pos += 1;
        Some(b)
    }

    fn eat(&mut self, expected: u8) -> bool {
        if self.peek() == Some(expected) {
            self.pos += 1;
            true
        } else {
            false
        }
    }

    fn read_until(&mut self, stop: &[u8]) -> &'a str {
        let start = self.pos;
        while let Some(b) = self.peek() {
            if stop.contains(&b) {
                break;
            }
            self.pos += 1;
        }
        std::str::from_utf8(&self.bytes[start..self.pos]).unwrap_or("")
    }

    fn parse_type_params(&mut self) -> Vec<ParsedTypeParam> {
        let mut params = Vec::new();
        if !self.eat(b'<') {
            return params;
        }
        while let Some(b) = self.peek() {
            if b == b'>' {
                self.pos += 1;
                break;
            }
            let name = self.read_until(b":").to_string();
            let mut bounds = Vec::new();
            // ClassBound (optional after first ':')
            if self.eat(b':') {
                if !matches!(self.peek(), Some(b':') | Some(b'>') | None) {
                    if let Some(t) = self.parse_type() {
                        bounds.push(t);
                    }
                }
            }
            // InterfaceBounds (each starts with ':')
            while self.eat(b':') {
                if let Some(t) = self.parse_type() {
                    bounds.push(t);
                }
            }
            if !name.is_empty() {
                params.push(ParsedTypeParam { name, bounds });
            } else {
                // Guard against malformed input infinite loop
                self.pos += 1;
            }
        }
        params
    }

    fn parse_type(&mut self) -> Option<TypeRef> {
        let mut array_dims = 0u8;
        while self.eat(b'[') {
            array_dims = array_dims.saturating_add(1);
        }
        let b = self.next()?;
        let mut ty = match b {
            b'B' => TypeRef::simple("byte"),
            b'C' => TypeRef::simple("char"),
            b'D' => TypeRef::simple("double"),
            b'F' => TypeRef::simple("float"),
            b'I' => TypeRef::simple("int"),
            b'J' => TypeRef::simple("long"),
            b'S' => TypeRef::simple("short"),
            b'Z' => TypeRef::simple("boolean"),
            b'V' => TypeRef::void(),
            b'T' => {
                let name = self.read_until(b";").to_string();
                self.eat(b';');
                TypeRef::type_var(name)
            }
            b'L' => self.parse_class_type_after_l()?,
            _ => return None,
        };
        ty.array_dims = array_dims;
        Some(ty)
    }

    fn parse_class_type_after_l(&mut self) -> Option<TypeRef> {
        let mut full_name = self.read_until(b";<.").replace('/', ".");
        let mut type_args = Vec::new();
        if self.peek() == Some(b'<') {
            type_args = self.parse_type_arguments();
        }
        // Handle inner class segments like `Ljava/util/Map<TK;TV;>.Entry<TK;TV;>;`
        while self.eat(b'.') {
            let inner = self.read_until(b";<.");
            full_name.push('.');
            full_name.push_str(inner);
            if self.peek() == Some(b'<') {
                type_args = self.parse_type_arguments();
            }
        }
        self.eat(b';');
        // Normalize `$` in nested bytecode class names to `.`
        let normalized = normalize_internal_name(&full_name);
        Some(TypeRef::with_args(normalized, type_args))
    }

    fn parse_type_arguments(&mut self) -> Vec<TypeRef> {
        let mut args = Vec::new();
        if !self.eat(b'<') {
            return args;
        }
        while let Some(b) = self.peek() {
            if b == b'>' {
                self.pos += 1;
                break;
            }
            match b {
                b'*' => {
                    self.pos += 1;
                    args.push(TypeRef::wildcard(WildcardBound::Unbounded));
                }
                b'+' => {
                    self.pos += 1;
                    if let Some(inner) = self.parse_type() {
                        args.push(TypeRef::wildcard(WildcardBound::Extends(Box::new(inner))));
                    }
                }
                b'-' => {
                    self.pos += 1;
                    if let Some(inner) = self.parse_type() {
                        args.push(TypeRef::wildcard(WildcardBound::Super(Box::new(inner))));
                    }
                }
                _ => {
                    if let Some(t) = self.parse_type() {
                        args.push(t);
                    } else {
                        self.pos += 1;
                    }
                }
            }
        }
        args
    }
}

/// Convert JVM internal class name (`java/util/Map$Entry`) into dotted Java FQN (`java.util.Map.Entry`).
pub fn normalize_internal_name(internal: &str) -> String {
    internal.replace('/', ".").replace('$', ".")
}

pub fn parse_field_descriptor(desc: &str) -> Option<TypeRef> {
    let mut c = SigCursor::new(desc);
    c.parse_type()
}

pub fn parse_field_signature(sig: &str) -> Option<TypeRef> {
    let mut c = SigCursor::new(sig);
    c.parse_type()
}

pub fn parse_method_descriptor(desc: &str) -> Option<ParsedMethodSignature> {
    let mut c = SigCursor::new(desc);
    if !c.eat(b'(') {
        return None;
    }
    let mut params = Vec::new();
    while let Some(b) = c.peek() {
        if b == b')' {
            c.pos += 1;
            break;
        }
        params.push(c.parse_type()?);
    }
    let return_type = c.parse_type()?;
    Some(ParsedMethodSignature {
        type_params: Vec::new(),
        params,
        return_type,
        throws: Vec::new(),
    })
}

pub fn parse_method_signature(sig: &str) -> Option<ParsedMethodSignature> {
    let mut c = SigCursor::new(sig);
    let type_params = c.parse_type_params();
    if !c.eat(b'(') {
        return None;
    }
    let mut params = Vec::new();
    while let Some(b) = c.peek() {
        if b == b')' {
            c.pos += 1;
            break;
        }
        params.push(c.parse_type()?);
    }
    let return_type = c.parse_type()?;
    let mut throws = Vec::new();
    while c.eat(b'^') {
        if let Some(t) = c.parse_type() {
            throws.push(t);
        }
    }
    Some(ParsedMethodSignature {
        type_params,
        params,
        return_type,
        throws,
    })
}

pub fn parse_class_signature(sig: &str) -> ParsedClassSignature {
    let mut c = SigCursor::new(sig);
    let type_params = c.parse_type_params();
    let super_class = c.parse_type();
    let mut interfaces = Vec::new();
    while c.peek().is_some() {
        if let Some(iface) = c.parse_type() {
            interfaces.push(iface);
        } else {
            break;
        }
    }
    ParsedClassSignature {
        type_params,
        super_class,
        interfaces,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_complex_method_signature() {
        let sig = "<T:Ljava/lang/Comparable<-TT;>;>(Ljava/util/List<+TT;>;[I)Ljava/util/Map<Ljava/lang/String;TT;>;^Ljava/io/IOException;";
        let parsed = parse_method_signature(sig).unwrap();
        assert_eq!(parsed.type_params.len(), 1);
        assert_eq!(parsed.type_params[0].name, "T");
        assert_eq!(parsed.params.len(), 2);
        assert_eq!(parsed.params[0].name, "java.util.List");
        assert_eq!(parsed.params[1].name, "int");
        assert_eq!(parsed.params[1].array_dims, 1);
        assert_eq!(parsed.return_type.name, "java.util.Map");
        assert_eq!(parsed.return_type.type_args.len(), 2);
        assert_eq!(parsed.throws.len(), 1);
        assert_eq!(parsed.throws[0].name, "java.io.IOException");
    }

    #[test]
    fn test_parse_class_signature() {
        let sig = "<E:Ljava/lang/Object;>Ljava/util/AbstractList<TE;>;Ljava/util/List<TE;>;Ljava/util/RandomAccess;";
        let parsed = parse_class_signature(sig);
        assert_eq!(parsed.type_params.len(), 1);
        assert_eq!(parsed.type_params[0].name, "E");
        assert_eq!(parsed.super_class.unwrap().name, "java.util.AbstractList");
        assert_eq!(parsed.interfaces.len(), 2);
    }
}
