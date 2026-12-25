//! Type resolution, generic type argument substitution, and inheritance member collection.

use ja_bytecode::{TypeRef, WildcardBound};
use ja_index::WorkspaceIndex;
use ja_syntax::{ClassStub, FieldStub, FileStub, MethodStub};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

pub type TypeSubst = HashMap<String, TypeRef>;

#[derive(Debug, Clone)]
pub struct ResolvedField {
    pub owner_fqn: String,
    pub field: FieldStub,
    pub resolved_type: TypeRef,
}

#[derive(Debug, Clone)]
pub struct ResolvedMethod {
    pub owner_fqn: String,
    pub method: MethodStub,
    pub resolved_return: TypeRef,
    pub resolved_params: Vec<(String, TypeRef, bool)>,
}

#[derive(Debug, Clone, Default)]
pub struct ResolvedMembers {
    pub fields: Vec<ResolvedField>,
    pub methods: Vec<ResolvedMethod>,
}

/// Recursively substitute generic type variables (e.g. `List<T>` with `{T -> User}` -> `List<User>`).
pub fn substitute_type(ty: &TypeRef, subst: &TypeSubst) -> TypeRef {
    if subst.is_empty() {
        return ty.clone();
    }
    if let Some(wb) = &ty.wildcard {
        return match wb {
            WildcardBound::Unbounded => ty.clone(),
            WildcardBound::Extends(inner) => {
                TypeRef::wildcard(WildcardBound::Extends(Box::new(substitute_type(inner, subst))))
            }
            WildcardBound::Super(inner) => {
                TypeRef::wildcard(WildcardBound::Super(Box::new(substitute_type(inner, subst))))
            }
        };
    }
    if let Some(replacement) = subst.get(&ty.name) {
        let mut r = replacement.clone();
        r.array_dims = r.array_dims.saturating_add(ty.array_dims);
        return r;
    }
    if ty.type_args.is_empty() {
        return ty.clone();
    }
    let new_args = ty
        .type_args
        .iter()
        .map(|a| substitute_type(a, subst))
        .collect();
    TypeRef {
        name: ty.name.clone(),
        type_args: new_args,
        array_dims: ty.array_dims,
        is_type_var: ty.is_type_var,
        wildcard: None,
    }
}

/// Unwrap wildcard bounds to a usable upper bound type for member lookup (`? extends Foo` -> `Foo`).
pub fn unwrap_wildcard(ty: &TypeRef) -> TypeRef {
    match &ty.wildcard {
        Some(WildcardBound::Extends(inner)) => (**inner).clone(),
        Some(WildcardBound::Super(_)) | Some(WildcardBound::Unbounded) => TypeRef::object(),
        None => ty.clone(),
    }
}

/// Resolve an unqualified or partially qualified `TypeRef` into a canonical FQN `TypeRef`
/// within the context of `file` and optional `enclosing_class`.
pub fn resolve_type_ref(
    index: &WorkspaceIndex,
    file: Option<&FileStub>,
    enclosing_class: Option<&ClassStub>,
    ty: &TypeRef,
) -> TypeRef {
    if let Some(wb) = &ty.wildcard {
        return match wb {
            WildcardBound::Unbounded => ty.clone(),
            WildcardBound::Extends(inner) => TypeRef::wildcard(WildcardBound::Extends(Box::new(
                resolve_type_ref(index, file, enclosing_class, inner),
            ))),
            WildcardBound::Super(inner) => TypeRef::wildcard(WildcardBound::Super(Box::new(
                resolve_type_ref(index, file, enclosing_class, inner),
            ))),
        };
    }

    if ty.is_primitive() || ty.name == "var" || ty.name == "?" {
        return ty.clone();
    }

    let resolved_args: Vec<TypeRef> = ty
        .type_args
        .iter()
        .map(|a| resolve_type_ref(index, file, enclosing_class, a))
        .collect();

    // Check if it's a type parameter in enclosing class
    if let Some(cls) = enclosing_class {
        if cls.type_params.iter().any(|tp| tp.name == ty.name) {
            return TypeRef {
                name: ty.name.clone(),
                type_args: resolved_args,
                array_dims: ty.array_dims,
                is_type_var: true,
                wildcard: None,
            };
        }
    }

    let resolved_name = resolve_type_name(index, file, enclosing_class, &ty.name)
        .unwrap_or_else(|| ty.name.clone());

    TypeRef {
        name: resolved_name,
        type_args: resolved_args,
        array_dims: ty.array_dims,
        is_type_var: ty.is_type_var,
        wildcard: None,
    }
}

/// Resolve a Java type name string (e.g. `List`, `Map.Entry`, `java.util.List`) to a known FQN.
pub fn resolve_type_name(
    index: &WorkspaceIndex,
    file: Option<&FileStub>,
    enclosing_class: Option<&ClassStub>,
    name: &str,
) -> Option<String> {
    if name.is_empty() {
        return None;
    }

    // 1. Already a full FQN in the index (zero disk I/O via has_class!)
    if index.has_class(name) {
        return Some(name.to_string());
    }

    // 2. Nested type relative to enclosing class (or its enclosing parents)
    if let Some(cls) = enclosing_class {
        let cand = format!("{}.{name}", cls.fqn);
        if index.has_class(&cand) {
            return Some(cand);
        }
        if let Some(enc) = &cls.enclosing_fqn {
            let cand2 = format!("{enc}.{name}");
            if index.has_class(&cand2) {
                return Some(cand2);
            }
        }
    }

    // Handle qualified nested names like `Map.Entry` -> resolve `Map` first then append `.Entry`
    if let Some((head, tail)) = name.split_once('.') {
        if head.chars().next().is_some_and(|c| c.is_uppercase()) {
            if let Some(head_fqn) = resolve_type_name(index, file, enclosing_class, head) {
                let nested = format!("{head_fqn}.{tail}");
                if index.has_class(&nested) {
                    return Some(nested);
                }
            }
        }
    }

    if let Some(f) = file {
        // 3. Classes declared in the same file
        for c in &f.classes {
            if c.simple_name == name {
                return Some(c.fqn.clone());
            }
        }

        // 4. Explicit imports
        for imp in &f.imports {
            if !imp.is_wildcard && !imp.is_static {
                if imp.path.rsplit('.').next() == Some(name) {
                    return Some(imp.path.clone());
                }
            }
        }

        // 5. Same package
        if let Some(pkg) = &f.package {
            let same_pkg = format!("{pkg}.{name}");
            if index.has_class(&same_pkg) {
                return Some(same_pkg);
            }
        }

        // 6. Wildcard imports (`import java.util.*;`)
        for imp in &f.imports {
            if imp.is_wildcard && !imp.is_static {
                let cand = format!("{}.{name}", imp.path);
                if index.has_class(&cand) {
                    return Some(cand);
                }
            }
        }
    }

    // 7. Implicit `java.lang.*`
    let jlang = format!("java.lang.{name}");
    if index.has_class(&jlang) {
        return Some(jlang);
    }

    None
}

/// Collect all fields and methods of `class_fqn` (including superclasses, interfaces, and
/// `java.lang.Object`), applying generic type parameter substitution down the hierarchy.
pub fn collect_class_members(
    index: &WorkspaceIndex,
    class_fqn: &str,
    type_args: &[TypeRef],
) -> ResolvedMembers {
    let mut result = ResolvedMembers::default();
    let mut visited = HashSet::new();
    let mut seen_fields = HashSet::new();
    let mut seen_methods = HashSet::new();

    collect_recursive(
        index,
        class_fqn,
        type_args,
        true,
        &mut visited,
        &mut seen_fields,
        &mut seen_methods,
        &mut result,
    );

    // Ensure `java.lang.Object` methods are always available on every reference type
    if !visited.contains("java.lang.Object") {
        collect_recursive(
            index,
            "java.lang.Object",
            &[],
            false,
            &mut visited,
            &mut seen_fields,
            &mut seen_methods,
            &mut result,
        );
    }

    result
}

#[allow(clippy::too_many_arguments)]
fn collect_recursive(
    index: &WorkspaceIndex,
    class_fqn: &str,
    type_args: &[TypeRef],
    include_constructors: bool,
    visited: &mut HashSet<String>,
    seen_fields: &mut HashSet<String>,
    seen_methods: &mut HashSet<(String, usize)>,
    out: &mut ResolvedMembers,
) {
    if !visited.insert(class_fqn.to_string()) {
        return;
    }
    let Some(cls) = index.get_class(class_fqn) else {
        return;
    };

    // Build substitution map: class type param -> concrete type arg (or upper bound if raw type)
    let mut subst: TypeSubst = HashMap::new();
    for (i, tp) in cls.type_params.iter().enumerate() {
        if let Some(arg) = type_args.get(i) {
            subst.insert(tp.name.clone(), unwrap_wildcard(arg));
        } else if let Some(bound) = tp.bounds.first() {
            subst.insert(tp.name.clone(), bound.clone());
        } else {
            subst.insert(tp.name.clone(), TypeRef::object());
        }
    }

    let owner_file = cls
        .source_path
        .as_deref()
        .and_then(|p| index.get_file(p));

    // Fields (plus Lombok `@Delegate` method forwarding)
    let mut delegated_types = Vec::new();
    for f in &cls.fields {
        if seen_fields.insert(f.name.clone()) {
            let resolved_raw = resolve_type_ref(index, owner_file.as_deref(), Some(&cls), &f.ty);
            let resolved_type = substitute_type(&resolved_raw, &subst);
            if f.annotations.iter().any(|a| a.simple_name == "Delegate") {
                delegated_types.push(resolved_type.clone());
            }
            out.fields.push(ResolvedField {
                owner_fqn: cls.fqn.clone(),
                field: f.clone(),
                resolved_type,
            });
        }
    }

    for dt in delegated_types {
        if dt.name != class_fqn && !visited.contains(&dt.name) {
            collect_recursive(
                index,
                &dt.name,
                &dt.type_args,
                false,
                visited,
                seen_fields,
                seen_methods,
                out,
            );
        }
    }

    // Methods
    for m in &cls.methods {
        if m.is_constructor && !include_constructors {
            continue;
        }
        let key = (m.name.clone(), m.params.len());
        // Keep overloads with distinct arity or distinct param types; deduplicate overrides from superclasses
        if include_constructors || seen_methods.insert(key) {
            // Per JLS: static methods cannot reference enclosing class type parameters,
            // and method-level type parameters shadow enclosing class type parameters of the same name!
            let effective_subst: TypeSubst = if m.modifiers.is_static {
                HashMap::new()
            } else if m.type_params.is_empty() {
                subst.clone()
            } else {
                let shadowed: HashSet<&str> = m.type_params.iter().map(|tp| tp.name.as_str()).collect();
                subst
                    .iter()
                    .filter(|(k, _)| !shadowed.contains(k.as_str()))
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect()
            };

            let ret_raw = resolve_type_ref(index, owner_file.as_deref(), Some(&cls), &m.return_type);
            let resolved_return = substitute_type(&ret_raw, &effective_subst);
            let resolved_params = m
                .params
                .iter()
                .map(|p| {
                    let p_raw = resolve_type_ref(index, owner_file.as_deref(), Some(&cls), &p.ty);
                    (
                        p.name.clone(),
                        substitute_type(&p_raw, &effective_subst),
                        p.is_varargs,
                    )
                })
                .collect();
            out.methods.push(ResolvedMethod {
                owner_fqn: cls.fqn.clone(),
                method: m.clone(),
                resolved_return,
                resolved_params,
            });
        }
    }

    // Recurse into superclass
    if let Some(sup) = &cls.super_class {
        let sup_resolved = resolve_type_ref(index, owner_file.as_deref(), Some(&cls), sup);
        let sup_subst = substitute_type(&sup_resolved, &subst);
        collect_recursive(
            index,
            &sup_subst.name,
            &sup_subst.type_args,
            false,
            visited,
            seen_fields,
            seen_methods,
            out,
        );
    }

    // Recurse into interfaces
    for iface in &cls.interfaces {
        let iface_resolved = resolve_type_ref(index, owner_file.as_deref(), Some(&cls), iface);
        let iface_subst = substitute_type(&iface_resolved, &subst);
        collect_recursive(
            index,
            &iface_subst.name,
            &iface_subst.type_args,
            false,
            visited,
            seen_fields,
            seen_methods,
            out,
        );
    }
}

/// Find the enclosing `ClassStub` containing `pos` (deepest nested class first).
pub fn find_enclosing_class<'a>(file: &'a FileStub, pos: ja_vfs::LineCol) -> Option<&'a ClassStub> {
    file.classes
        .iter()
        .filter(|c| c.full_range.contains(pos))
        .min_by_key(|c| {
            let lines = c.full_range.end.line.saturating_sub(c.full_range.start.line);
            (lines, c.fqn.len())
        })
        .or_else(|| file.classes.first())
}

/// Format a method signature for Hover / Completion display.
pub fn format_method_signature(m: &ResolvedMethod) -> String {
    let mut s = String::new();
    let mods = m.method.modifiers.display_prefix();
    if !mods.is_empty() {
        s.push_str(&mods);
        s.push(' ');
    }
    if !m.method.type_params.is_empty() {
        s.push('<');
        for (i, tp) in m.method.type_params.iter().enumerate() {
            if i > 0 {
                s.push_str(", ");
            }
            s.push_str(&tp.name);
        }
        s.push_str("> ");
    }
    if !m.method.is_constructor {
        s.push_str(&m.resolved_return.simple_display_name());
        s.push(' ');
    }
    s.push_str(&m.method.name);
    s.push('(');
    for (i, (pname, pty, is_varargs)) in m.resolved_params.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        if *is_varargs && pty.array_dims > 0 {
            let mut elem = pty.clone();
            elem.array_dims -= 1;
            s.push_str(&elem.simple_display_name());
            s.push_str("... ");
        } else {
            s.push_str(&pty.simple_display_name());
            s.push(' ');
        }
        s.push_str(pname);
    }
    s.push(')');
    s
}

/// Look up a `ClassStub` cleanly, wrapping primitives/arrays into synthetic types if needed.
pub fn box_primitive_name(name: &str) -> Option<&'static str> {
    match name {
        "boolean" => Some("java.lang.Boolean"),
        "byte" => Some("java.lang.Byte"),
        "char" => Some("java.lang.Character"),
        "short" => Some("java.lang.Short"),
        "int" => Some("java.lang.Integer"),
        "long" => Some("java.lang.Long"),
        "float" => Some("java.lang.Float"),
        "double" => Some("java.lang.Double"),
        _ => None,
    }
}

pub fn get_class_arc(index: &WorkspaceIndex, fqn: &str) -> Option<Arc<ClassStub>> {
    index.get_class(fqn)
}
