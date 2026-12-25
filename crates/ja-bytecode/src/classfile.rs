//! Binary JVM `.class` file parser (JVMS §4).

use crate::signature::{
    normalize_internal_name, parse_class_signature, parse_field_descriptor, parse_field_signature,
    parse_method_descriptor, parse_method_signature, TypeRef,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ClassParseError {
    #[error("invalid class file magic")]
    InvalidMagic,
    #[error("unexpected end of class file")]
    UnexpectedEof,
    #[error("invalid constant pool tag: {0}")]
    InvalidConstantPoolTag(u8),
    #[error("invalid constant pool index: {0}")]
    InvalidConstantPoolIndex(u16),
}

// JVM Access Flags
pub const ACC_PUBLIC: u16 = 0x0001;
pub const ACC_PRIVATE: u16 = 0x0002;
pub const ACC_PROTECTED: u16 = 0x0004;
pub const ACC_STATIC: u16 = 0x0008;
pub const ACC_FINAL: u16 = 0x0010;
pub const ACC_BRIDGE: u16 = 0x0040;
pub const ACC_VARARGS: u16 = 0x0080;
pub const ACC_INTERFACE: u16 = 0x0200;
pub const ACC_ABSTRACT: u16 = 0x0400;
pub const ACC_SYNTHETIC: u16 = 0x1000;
pub const ACC_ANNOTATION: u16 = 0x2000;
pub const ACC_ENUM: u16 = 0x4000;
pub const ACC_MODULE: u16 = 0x8000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ClassKind {
    Class,
    Interface,
    Enum,
    Annotation,
    Record,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ClassFlags(pub u16);

impl ClassFlags {
    pub fn is_public(self) -> bool {
        self.0 & ACC_PUBLIC != 0
    }
    pub fn is_protected(self) -> bool {
        self.0 & ACC_PROTECTED != 0
    }
    pub fn is_private(self) -> bool {
        self.0 & ACC_PRIVATE != 0
    }
    pub fn is_static(self) -> bool {
        self.0 & ACC_STATIC != 0
    }
    pub fn is_final(self) -> bool {
        self.0 & ACC_FINAL != 0
    }
    pub fn is_abstract(self) -> bool {
        self.0 & ACC_ABSTRACT != 0
    }
    pub fn is_synthetic(self) -> bool {
        self.0 & ACC_SYNTHETIC != 0
    }
    pub fn is_bridge(self) -> bool {
        self.0 & ACC_BRIDGE != 0
    }
    pub fn is_varargs(self) -> bool {
        self.0 & ACC_VARARGS != 0
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeParamModel {
    pub name: String,
    pub bounds: Vec<TypeRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamModel {
    pub name: String,
    pub ty: TypeRef,
    pub is_varargs: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldModel {
    pub name: String,
    pub ty: TypeRef,
    pub flags: ClassFlags,
    pub deprecated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MethodModel {
    pub name: String,
    pub type_params: Vec<TypeParamModel>,
    pub params: Vec<ParamModel>,
    pub return_type: TypeRef,
    pub throws: Vec<TypeRef>,
    pub flags: ClassFlags,
    pub is_constructor: bool,
    pub deprecated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClassModel {
    /// Fully qualified name using dots (e.g. `java.util.ArrayList`, `java.util.Map.Entry`).
    pub fqn: String,
    /// Internal binary name using slashes/dollars (e.g. `java/util/Map$Entry`).
    pub internal_name: String,
    pub package: String,
    pub simple_name: String,
    pub kind: ClassKind,
    pub flags: ClassFlags,
    pub type_params: Vec<TypeParamModel>,
    pub super_class: Option<TypeRef>,
    pub interfaces: Vec<TypeRef>,
    pub fields: Vec<FieldModel>,
    pub methods: Vec<MethodModel>,
    pub deprecated: bool,
    pub source_file: Option<String>,
}

enum CpEntry {
    Empty,
    Utf8(String),
    Class(u16),
    Other,
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn read_u1(&mut self) -> Result<u8, ClassParseError> {
        let b = *self.data.get(self.pos).ok_or(ClassParseError::UnexpectedEof)?;
        self.pos += 1;
        Ok(b)
    }

    fn read_u2(&mut self) -> Result<u16, ClassParseError> {
        if self.pos + 2 > self.data.len() {
            return Err(ClassParseError::UnexpectedEof);
        }
        let v = u16::from_be_bytes([self.data[self.pos], self.data[self.pos + 1]]);
        self.pos += 2;
        Ok(v)
    }

    fn read_u4(&mut self) -> Result<u32, ClassParseError> {
        if self.pos + 4 > self.data.len() {
            return Err(ClassParseError::UnexpectedEof);
        }
        let v = u32::from_be_bytes([
            self.data[self.pos],
            self.data[self.pos + 1],
            self.data[self.pos + 2],
            self.data[self.pos + 3],
        ]);
        self.pos += 4;
        Ok(v)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], ClassParseError> {
        if self.pos + len > self.data.len() {
            return Err(ClassParseError::UnexpectedEof);
        }
        let slice = &self.data[self.pos..self.pos + len];
        self.pos += len;
        Ok(slice)
    }

    fn skip(&mut self, len: usize) -> Result<(), ClassParseError> {
        if self.pos + len > self.data.len() {
            return Err(ClassParseError::UnexpectedEof);
        }
        self.pos += len;
        Ok(())
    }
}

fn decode_mutf8(bytes: &[u8]) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    // Fallback for JVM modified UTF-8 (0xC0 0x80 NUL or surrogate pairs)
    String::from_utf8_lossy(bytes).into_owned()
}

fn cp_utf8(cp: &[CpEntry], idx: u16) -> Option<&str> {
    match cp.get(idx as usize) {
        Some(CpEntry::Utf8(s)) => Some(s.as_str()),
        _ => None,
    }
}

fn cp_class_name(cp: &[CpEntry], idx: u16) -> Option<&str> {
    if idx == 0 {
        return None;
    }
    match cp.get(idx as usize) {
        Some(CpEntry::Class(name_idx)) => cp_utf8(cp, *name_idx),
        _ => None,
    }
}

/// Parse a raw JVM `.class` byte buffer into a `ClassModel`.
/// Returns `Ok(None)` for `module-info`, `package-info`, or synthetic/anonymous classes.
pub fn parse_class_bytes(bytes: &[u8]) -> Result<Option<ClassModel>, ClassParseError> {
    let mut r = Reader::new(bytes);
    let magic = r.read_u4()?;
    if magic != 0xCAFE_BABE {
        return Err(ClassParseError::InvalidMagic);
    }
    let _minor = r.read_u2()?;
    let _major = r.read_u2()?;

    let cp_count = r.read_u2()? as usize;
    let mut cp = Vec::with_capacity(cp_count);
    cp.push(CpEntry::Empty); // 1-indexed

    let mut i = 1;
    while i < cp_count {
        let tag = r.read_u1()?;
        match tag {
            1 => {
                let len = r.read_u2()? as usize;
                let raw = r.read_bytes(len)?;
                cp.push(CpEntry::Utf8(decode_mutf8(raw)));
            }
            3 | 4 => {
                r.skip(4)?;
                cp.push(CpEntry::Other);
            }
            5 | 6 => {
                r.skip(8)?;
                cp.push(CpEntry::Other);
                cp.push(CpEntry::Empty);
                i += 1;
            }
            7 => {
                let name_idx = r.read_u2()?;
                cp.push(CpEntry::Class(name_idx));
            }
            8 | 16 | 19 | 20 => {
                r.skip(2)?;
                cp.push(CpEntry::Other);
            }
            9 | 10 | 11 | 12 | 17 | 18 => {
                r.skip(4)?;
                cp.push(CpEntry::Other);
            }
            15 => {
                r.skip(3)?;
                cp.push(CpEntry::Other);
            }
            other => return Err(ClassParseError::InvalidConstantPoolTag(other)),
        }
        i += 1;
    }

    let access_flags = r.read_u2()?;
    if access_flags & (ACC_MODULE | ACC_SYNTHETIC) != 0 {
        return Ok(None);
    }

    let this_class_idx = r.read_u2()?;
    let super_class_idx = r.read_u2()?;

    let internal_name = match cp_class_name(&cp, this_class_idx) {
        Some(n) => n.to_string(),
        None => return Err(ClassParseError::InvalidConstantPoolIndex(this_class_idx)),
    };

    // Skip module-info, package-info, and anonymous/local classes like Foo$1 or Foo$1Bar
    if internal_name.ends_with("module-info")
        || internal_name.ends_with("package-info")
        || is_anonymous_class(&internal_name)
    {
        return Ok(None);
    }

    let super_raw = cp_class_name(&cp, super_class_idx).map(normalize_internal_name);

    let iface_count = r.read_u2()? as usize;
    let mut interfaces_raw = Vec::with_capacity(iface_count);
    for _ in 0..iface_count {
        let idx = r.read_u2()?;
        if let Some(name) = cp_class_name(&cp, idx) {
            interfaces_raw.push(TypeRef::simple(normalize_internal_name(name)));
        }
    }

    // Fields
    let fields_count = r.read_u2()? as usize;
    let mut fields = Vec::with_capacity(fields_count);
    for _ in 0..fields_count {
        let f_flags = r.read_u2()?;
        let name_idx = r.read_u2()?;
        let desc_idx = r.read_u2()?;
        let attr_count = r.read_u2()? as usize;

        let mut sig: Option<String> = None;
        let mut deprecated = false;
        for _ in 0..attr_count {
            let attr_name_idx = r.read_u2()?;
            let attr_len = r.read_u4()? as usize;
            let attr_data = r.read_bytes(attr_len)?;
            if let Some(aname) = cp_utf8(&cp, attr_name_idx) {
                match aname {
                    "Signature" if attr_data.len() == 2 => {
                        let sidx = u16::from_be_bytes([attr_data[0], attr_data[1]]);
                        sig = cp_utf8(&cp, sidx).map(|s| s.to_string());
                    }
                    "Deprecated" => deprecated = true,
                    _ => {}
                }
            }
        }

        if f_flags & ACC_SYNTHETIC != 0 {
            continue;
        }
        let name = match cp_utf8(&cp, name_idx) {
            Some(s) if !s.starts_with('$') => s.to_string(),
            _ => continue,
        };
        let ty = sig
            .as_deref()
            .and_then(parse_field_signature)
            .or_else(|| cp_utf8(&cp, desc_idx).and_then(parse_field_descriptor))
            .unwrap_or_else(TypeRef::object);

        fields.push(FieldModel {
            name,
            ty,
            flags: ClassFlags(f_flags),
            deprecated,
        });
    }

    // Methods
    let methods_count = r.read_u2()? as usize;
    let mut methods = Vec::with_capacity(methods_count);
    for _ in 0..methods_count {
        let m_flags = r.read_u2()?;
        let name_idx = r.read_u2()?;
        let desc_idx = r.read_u2()?;
        let attr_count = r.read_u2()? as usize;

        let mut sig: Option<String> = None;
        let mut deprecated = false;
        let mut param_names: Vec<String> = Vec::new();
        let mut lvt_param_names: Vec<(u16, String)> = Vec::new();
        let mut throws: Vec<TypeRef> = Vec::new();

        for _ in 0..attr_count {
            let attr_name_idx = r.read_u2()?;
            let attr_len = r.read_u4()? as usize;
            let attr_data = r.read_bytes(attr_len)?;
            if let Some(aname) = cp_utf8(&cp, attr_name_idx) {
                match aname {
                    "Signature" if attr_data.len() == 2 => {
                        let sidx = u16::from_be_bytes([attr_data[0], attr_data[1]]);
                        sig = cp_utf8(&cp, sidx).map(|s| s.to_string());
                    }
                    "Deprecated" => deprecated = true,
                    "MethodParameters" if !attr_data.is_empty() => {
                        let count = attr_data[0] as usize;
                        let mut p = 1;
                        for idx_p in 0..count {
                            if p + 4 > attr_data.len() {
                                break;
                            }
                            let n_idx = u16::from_be_bytes([attr_data[p], attr_data[p + 1]]);
                            p += 4;
                            let pname = cp_utf8(&cp, n_idx)
                                .map(|s| s.to_string())
                                .unwrap_or_else(|| format!("arg{idx_p}"));
                            param_names.push(pname);
                        }
                    }
                    "Exceptions" if attr_data.len() >= 2 => {
                        let count = u16::from_be_bytes([attr_data[0], attr_data[1]]) as usize;
                        let mut p = 2;
                        for _ in 0..count {
                            if p + 2 > attr_data.len() {
                                break;
                            }
                            let cidx = u16::from_be_bytes([attr_data[p], attr_data[p + 1]]);
                            p += 2;
                            if let Some(ex) = cp_class_name(&cp, cidx) {
                                throws.push(TypeRef::simple(normalize_internal_name(ex)));
                            }
                        }
                    }
                    "Code" => {
                        // Extract LocalVariableTable parameter names as fallback
                        if param_names.is_empty() {
                            extract_lvt_param_names(attr_data, &cp, &mut lvt_param_names);
                        }
                    }
                    _ => {}
                }
            }
        }

        if m_flags & (ACC_SYNTHETIC | ACC_BRIDGE) != 0 {
            continue;
        }
        let raw_name = match cp_utf8(&cp, name_idx) {
            Some(s) => s,
            None => continue,
        };
        if raw_name == "<clinit>" {
            continue;
        }
        let is_constructor = raw_name == "<init>";
        let parsed = sig
            .as_deref()
            .and_then(parse_method_signature)
            .or_else(|| cp_utf8(&cp, desc_idx).and_then(parse_method_descriptor));
        let Some(parsed) = parsed else {
            continue;
        };

        let is_static = m_flags & ACC_STATIC != 0;
        let is_varargs = m_flags & ACC_VARARGS != 0;
        let param_len = parsed.params.len();

        // Build parameter names from MethodParameters, else LVT, else arg0..argN
        let mut resolved_names = if param_names.len() == param_len {
            param_names
        } else if !lvt_param_names.is_empty() {
            lvt_param_names.sort_by_key(|(slot, _)| *slot);
            let mut slot = if is_static { 0u16 } else { 1u16 };
            let mut names = Vec::with_capacity(param_len);
            for (idx_p, pty) in parsed.params.iter().enumerate() {
                let found = lvt_param_names
                    .iter()
                    .find(|(s, _)| *s == slot)
                    .map(|(_, n)| n.clone())
                    .unwrap_or_else(|| format!("arg{idx_p}"));
                names.push(found);
                slot += if pty.array_dims == 0 && matches!(pty.name.as_str(), "long" | "double") {
                    2
                } else {
                    1
                };
            }
            names
        } else {
            (0..param_len).map(|idx_p| format!("arg{idx_p}")).collect()
        };

        let params = parsed
            .params
            .into_iter()
            .enumerate()
            .map(|(idx_p, ty)| ParamModel {
                name: std::mem::take(&mut resolved_names[idx_p]),
                ty,
                is_varargs: is_varargs && idx_p + 1 == param_len,
            })
            .collect();

        let type_params = parsed
            .type_params
            .into_iter()
            .map(|tp| TypeParamModel {
                name: tp.name,
                bounds: tp.bounds,
            })
            .collect();

        if throws.is_empty() && !parsed.throws.is_empty() {
            throws = parsed.throws;
        }

        methods.push(MethodModel {
            name: raw_name.to_string(),
            type_params,
            params,
            return_type: parsed.return_type,
            throws,
            flags: ClassFlags(m_flags),
            is_constructor,
            deprecated,
        });
    }

    // Class attributes
    let class_attr_count = r.read_u2()? as usize;
    let mut class_sig: Option<String> = None;
    let mut deprecated = false;
    let mut is_record = false;
    let mut source_file: Option<String> = None;

    for _ in 0..class_attr_count {
        let attr_name_idx = r.read_u2()?;
        let attr_len = r.read_u4()? as usize;
        let attr_data = r.read_bytes(attr_len)?;
        if let Some(aname) = cp_utf8(&cp, attr_name_idx) {
            match aname {
                "Signature" if attr_data.len() == 2 => {
                    let sidx = u16::from_be_bytes([attr_data[0], attr_data[1]]);
                    class_sig = cp_utf8(&cp, sidx).map(|s| s.to_string());
                }
                "Deprecated" => deprecated = true,
                "Record" => is_record = true,
                "SourceFile" if attr_data.len() == 2 => {
                    let sidx = u16::from_be_bytes([attr_data[0], attr_data[1]]);
                    source_file = cp_utf8(&cp, sidx).map(|s| s.to_string());
                }
                _ => {}
            }
        }
    }

    let kind = if access_flags & ACC_ANNOTATION != 0 {
        ClassKind::Annotation
    } else if access_flags & ACC_INTERFACE != 0 {
        ClassKind::Interface
    } else if access_flags & ACC_ENUM != 0 {
        ClassKind::Enum
    } else if is_record || super_raw.as_deref() == Some("java.lang.Record") {
        ClassKind::Record
    } else {
        ClassKind::Class
    };

    let (type_params, super_class, interfaces) = if let Some(sig) = class_sig {
        let parsed = parse_class_signature(&sig);
        (
            parsed
                .type_params
                .into_iter()
                .map(|tp| TypeParamModel {
                    name: tp.name,
                    bounds: tp.bounds,
                })
                .collect(),
            parsed
                .super_class
                .or_else(|| super_raw.map(TypeRef::simple)),
            if parsed.interfaces.is_empty() {
                interfaces_raw
            } else {
                parsed.interfaces
            },
        )
    } else {
        (Vec::new(), super_raw.map(TypeRef::simple), interfaces_raw)
    };

    let (package, simple_name) = split_package_and_simple(&internal_name);
    let fqn = normalize_internal_name(&internal_name);

    // Fix constructor names to simple class name for display convenience while keeping is_constructor=true
    for m in &mut methods {
        if m.is_constructor {
            m.name = simple_name.clone();
            m.return_type = TypeRef::simple(fqn.clone());
        }
    }

    Ok(Some(ClassModel {
        fqn,
        internal_name,
        package,
        simple_name,
        kind,
        flags: ClassFlags(access_flags),
        type_params,
        super_class,
        interfaces,
        fields,
        methods,
        deprecated,
        source_file,
    }))
}

fn is_anonymous_class(internal_name: &str) -> bool {
    for seg in internal_name.split('$').skip(1) {
        if seg.bytes().next().is_some_and(|b| b.is_ascii_digit()) {
            return true;
        }
    }
    false
}

fn split_package_and_simple(internal_name: &str) -> (String, String) {
    let (pkg, class_part) = match internal_name.rsplit_once('/') {
        Some((p, c)) => (p.replace('/', "."), c),
        None => (String::new(), internal_name),
    };
    let simple = class_part
        .rsplit_once('$')
        .map(|(_, inner)| inner)
        .unwrap_or(class_part)
        .to_string();
    (pkg, simple)
}

fn extract_lvt_param_names(code_data: &[u8], cp: &[CpEntry], out: &mut Vec<(u16, String)>) {
    // Code attribute layout: u2 max_stack, u2 max_locals, u4 code_length, code[code_length],
    // u2 exception_table_length, exception_table[8 * len], u2 attributes_count, attributes[]
    if code_data.len() < 8 {
        return;
    }
    let code_len = u32::from_be_bytes([code_data[4], code_data[5], code_data[6], code_data[7]]) as usize;
    let mut pos = 8 + code_len;
    if pos + 2 > code_data.len() {
        return;
    }
    let exc_len = u16::from_be_bytes([code_data[pos], code_data[pos + 1]]) as usize;
    pos += 2 + exc_len * 8;
    if pos + 2 > code_data.len() {
        return;
    }
    let sub_attrs = u16::from_be_bytes([code_data[pos], code_data[pos + 1]]) as usize;
    pos += 2;
    for _ in 0..sub_attrs {
        if pos + 6 > code_data.len() {
            break;
        }
        let name_idx = u16::from_be_bytes([code_data[pos], code_data[pos + 1]]);
        let len = u32::from_be_bytes([
            code_data[pos + 2],
            code_data[pos + 3],
            code_data[pos + 4],
            code_data[pos + 5],
        ]) as usize;
        pos += 6;
        if pos + len > code_data.len() {
            break;
        }
        let body = &code_data[pos..pos + len];
        pos += len;
        if cp_utf8(cp, name_idx) == Some("LocalVariableTable") && body.len() >= 2 {
            let count = u16::from_be_bytes([body[0], body[1]]) as usize;
            let mut p = 2;
            for _ in 0..count {
                if p + 10 > body.len() {
                    break;
                }
                let start_pc = u16::from_be_bytes([body[p], body[p + 1]]);
                let var_name_idx = u16::from_be_bytes([body[p + 4], body[p + 5]]);
                let index = u16::from_be_bytes([body[p + 8], body[p + 9]]);
                p += 10;
                if start_pc == 0 {
                    if let Some(n) = cp_utf8(cp, var_name_idx) {
                        if n != "this" {
                            out.push((index, n.to_string()));
                        }
                    }
                }
            }
            break;
        }
    }
}
