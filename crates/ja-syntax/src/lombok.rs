//! Zero-JVM Lombok synthetic member generator.
//!
//! Synthesizes getters, setters, constructors, `builder()` + `*Builder` inner classes,
//! logger fields (`@Slf4j`, `@Log4j2`, etc.), `@With`, `equals`/`hashCode`/`toString`
//! directly from parsed annotations so Go-to-Definition, Hover, and Completion work
//! identically to IntelliJ's Lombok plugin without running a JVM annotation processor.

use crate::model::{
    AnnotationStub, ClassStub, FieldStub, MemberOrigin, MethodStub, Modifiers, ParamStub,
};
use ja_bytecode::{ClassKind, TypeRef};
use ja_vfs::TextRange;

fn find_annotation<'a>(anns: &'a [AnnotationStub], names: &[&str]) -> Option<&'a AnnotationStub> {
    anns.iter()
        .find(|a| names.iter().any(|n| a.simple_name == *n))
}

fn access_level_from_args(raw: Option<&str>) -> Option<Modifiers> {
    let args = raw?;
    if args.contains("NONE") {
        return None;
    }
    let mut m = Modifiers::default();
    if args.contains("PRIVATE") {
        m.is_private = true;
    } else if args.contains("PROTECTED") {
        m.is_protected = true;
    } else if args.contains("PACKAGE") {
        // package-private: no visibility flag
    } else {
        m.is_public = true;
    }
    Some(m)
}

fn default_public() -> Modifiers {
    Modifiers {
        is_public: true,
        ..Default::default()
    }
}

fn capitalize_field(name: &str) -> String {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn is_non_null(field: &FieldStub) -> bool {
    field
        .annotations
        .iter()
        .any(|a| matches!(a.simple_name.as_str(), "NonNull" | "NotNull" | "Nonnull"))
}

fn method_exists(cls: &ClassStub, name: &str, param_count: usize) -> bool {
    cls.methods
        .iter()
        .any(|m| m.name == name && m.params.len() == param_count)
}

fn field_exists(cls: &ClassStub, name: &str) -> bool {
    cls.fields.iter().any(|f| f.name == name)
}

/// Apply Lombok transformations to a `ClassStub`, returning any newly synthesized nested classes
/// (such as `*Builder` for `@Builder` / `@SuperBuilder`).
pub fn apply_lombok(cls: &mut ClassStub) -> Vec<ClassStub> {
    let mut extra_classes = Vec::new();
    if !matches!(cls.kind, ClassKind::Class | ClassKind::Enum) {
        return extra_classes;
    }

    let anns = cls.annotations.clone();
    let has_data = find_annotation(&anns, &["Data"]).cloned();
    let has_value = find_annotation(&anns, &["Value"]).cloned();
    let class_getter = find_annotation(&anns, &["Getter"]).cloned();
    let class_setter = find_annotation(&anns, &["Setter"]).cloned();
    let has_no_args = find_annotation(&anns, &["NoArgsConstructor"]).cloned();
    let has_all_args = find_annotation(&anns, &["AllArgsConstructor"]).cloned();
    let has_req_args = find_annotation(&anns, &["RequiredArgsConstructor"]).cloned();
    let has_builder = find_annotation(&anns, &["Builder", "SuperBuilder"]).cloned();
    let has_with = find_annotation(&anns, &["With"]).cloned();
    let has_to_string = find_annotation(&anns, &["ToString"]).cloned();
    let has_eq_hash = find_annotation(&anns, &["EqualsAndHashCode"]).cloned();
    let has_accessors = find_annotation(&anns, &["Accessors"]).cloned();

    let fluent_accessors = has_accessors
        .as_ref()
        .and_then(|a| a.raw_args.as_deref())
        .is_some_and(|s| s.contains("fluent") && s.contains("true"));
    let chain_accessors = has_accessors
        .as_ref()
        .and_then(|a| a.raw_args.as_deref())
        .is_some_and(|s| (s.contains("chain") && s.contains("true")) || fluent_accessors);

    // 1. Loggers (@Slf4j, @Log4j2, @Log, @CommonsLog, @Log4j)
    let logger_spec: Option<(&AnnotationStub, &str)> =
        if let Some(a) = find_annotation(&anns, &["Slf4j"]) {
            Some((a, "org.slf4j.Logger"))
        } else if let Some(a) = find_annotation(&anns, &["Log4j2"]) {
            Some((a, "org.apache.logging.log4j.Logger"))
        } else if let Some(a) = find_annotation(&anns, &["Log"]) {
            Some((a, "java.util.logging.Logger"))
        } else if let Some(a) = find_annotation(&anns, &["CommonsLog"]) {
            Some((a, "org.apache.commons.logging.Log"))
        } else if let Some(a) = find_annotation(&anns, &["Log4j"]) {
            Some((a, "org.apache.log4j.Logger"))
        } else {
            None
        };

    if let Some((ann, logger_fqn)) = logger_spec {
        if !field_exists(cls, "log") {
            cls.fields.push(FieldStub {
                name: "log".to_string(),
                ty: TypeRef::simple(logger_fqn),
                modifiers: Modifiers {
                    is_private: true,
                    is_static: true,
                    is_final: true,
                    ..Default::default()
                },
                annotations: Vec::new(),
                javadoc: Some(format!(
                    "Logger field synthesized by Lombok `@{}`.",
                    ann.simple_name
                )),
                name_range: ann.range,
                full_range: ann.range,
                origin: MemberOrigin::Lombok(format!("@{}", ann.simple_name)),
                is_enum_constant: false,
                has_initializer: true,
            });
        }
    }

    let instance_fields: Vec<FieldStub> = cls
        .fields
        .iter()
        .filter(|f| !f.modifiers.is_static && !f.is_enum_constant)
        .cloned()
        .collect();

    let self_type = TypeRef::with_args(
        cls.fqn.clone(),
        cls.type_params
            .iter()
            .map(|tp| TypeRef::type_var(tp.name.clone()))
            .collect(),
    );

    // 2. Getters & Setters & @With
    for field in &instance_fields {
        // Getter
        let field_getter = find_annotation(&field.annotations, &["Getter"]);
        let getter_source: Option<(Modifiers, String)> = if let Some(fg) = field_getter {
            access_level_from_args(fg.raw_args.as_deref())
                .map(|m| (m, "@Getter".to_string()))
                .or_else(|| {
                    if fg.raw_args.is_none() {
                        Some((default_public(), "@Getter".to_string()))
                    } else {
                        None
                    }
                })
        } else if let Some(cg) = &class_getter {
            access_level_from_args(cg.raw_args.as_deref())
                .map(|m| (m, "@Getter".to_string()))
                .or_else(|| {
                    if cg.raw_args.is_none() {
                        Some((default_public(), "@Getter".to_string()))
                    } else {
                        None
                    }
                })
        } else if has_data.is_some() {
            Some((default_public(), "@Data".to_string()))
        } else if has_value.is_some() {
            Some((default_public(), "@Value".to_string()))
        } else {
            None
        };

        if let Some((mods, origin_ann)) = getter_source {
            let is_prim_bool = field.ty.name == "boolean" && field.ty.array_dims == 0;
            let getter_name = if fluent_accessors {
                field.name.clone()
            } else if is_prim_bool {
                format!("is{}", capitalize_field(&field.name))
            } else {
                format!("get{}", capitalize_field(&field.name))
            };
            if !method_exists(cls, &getter_name, 0) {
                cls.methods.push(MethodStub {
                    name: getter_name,
                    type_params: Vec::new(),
                    params: Vec::new(),
                    return_type: field.ty.clone(),
                    throws: Vec::new(),
                    modifiers: mods,
                    annotations: Vec::new(),
                    javadoc: field.javadoc.clone(),
                    name_range: field.name_range,
                    full_range: field.full_range,
                    is_constructor: false,
                    origin: MemberOrigin::Lombok(origin_ann),
                });
            }
        }

        // Setter (skipped for final fields and @Value)
        if !field.modifiers.is_final && has_value.is_none() {
            let field_setter = find_annotation(&field.annotations, &["Setter"]);
            let setter_source: Option<(Modifiers, String)> = if let Some(fs) = field_setter {
                access_level_from_args(fs.raw_args.as_deref())
                    .map(|m| (m, "@Setter".to_string()))
                    .or_else(|| {
                        if fs.raw_args.is_none() {
                            Some((default_public(), "@Setter".to_string()))
                        } else {
                            None
                        }
                    })
            } else if let Some(cs) = &class_setter {
                access_level_from_args(cs.raw_args.as_deref())
                    .map(|m| (m, "@Setter".to_string()))
                    .or_else(|| {
                        if cs.raw_args.is_none() {
                            Some((default_public(), "@Setter".to_string()))
                        } else {
                            None
                        }
                    })
            } else if has_data.is_some() {
                Some((default_public(), "@Data".to_string()))
            } else {
                None
            };

            if let Some((mods, origin_ann)) = setter_source {
                let setter_name = if fluent_accessors {
                    field.name.clone()
                } else {
                    format!("set{}", capitalize_field(&field.name))
                };
                if !method_exists(cls, &setter_name, 1) {
                    cls.methods.push(MethodStub {
                        name: setter_name,
                        type_params: Vec::new(),
                        params: vec![ParamStub {
                            name: field.name.clone(),
                            ty: field.ty.clone(),
                            is_varargs: false,
                            annotations: Vec::new(),
                            range: field.name_range,
                        }],
                        return_type: if chain_accessors {
                            self_type.clone()
                        } else {
                            TypeRef::void()
                        },
                        throws: Vec::new(),
                        modifiers: mods,
                        annotations: Vec::new(),
                        javadoc: field.javadoc.clone(),
                        name_range: field.name_range,
                        full_range: field.full_range,
                        is_constructor: false,
                        origin: MemberOrigin::Lombok(origin_ann),
                    });
                }
            }
        }

        // @With
        let field_with = find_annotation(&field.annotations, &["With"]);
        if field_with.is_some() || has_with.is_some() {
            let with_name = format!("with{}", capitalize_field(&field.name));
            if !method_exists(cls, &with_name, 1) {
                cls.methods.push(MethodStub {
                    name: with_name,
                    type_params: Vec::new(),
                    params: vec![ParamStub {
                        name: field.name.clone(),
                        ty: field.ty.clone(),
                        is_varargs: false,
                        annotations: Vec::new(),
                        range: field.name_range,
                    }],
                    return_type: self_type.clone(),
                    throws: Vec::new(),
                    modifiers: default_public(),
                    annotations: Vec::new(),
                    javadoc: field.javadoc.clone(),
                    name_range: field.name_range,
                    full_range: field.full_range,
                    is_constructor: false,
                    origin: MemberOrigin::Lombok("@With".to_string()),
                });
            }
        }
    }

    // 3. Constructors
    if let Some(ann) = &has_no_args {
        if !method_exists(cls, &cls.simple_name, 0) {
            cls.methods.push(make_constructor(
                cls,
                &[],
                ann.range,
                "@NoArgsConstructor",
                &self_type,
            ));
        }
    }

    if let Some(ann) = has_all_args.as_ref().or(has_value.as_ref()) {
        let origin = if has_all_args.is_some() {
            "@AllArgsConstructor"
        } else {
            "@Value"
        };
        let params: Vec<ParamStub> = instance_fields
            .iter()
            .filter(|f| !(f.modifiers.is_final && f.has_initializer))
            .map(|f| ParamStub {
                name: f.name.clone(),
                ty: f.ty.clone(),
                is_varargs: false,
                annotations: Vec::new(),
                range: f.name_range,
            })
            .collect();
        if !method_exists(cls, &cls.simple_name, params.len()) {
            cls.methods
                .push(make_constructor(cls, &params, ann.range, origin, &self_type));
        }
    }

    if let Some(ann) = has_req_args.as_ref().or(has_data.as_ref()) {
        let origin = if has_req_args.is_some() {
            "@RequiredArgsConstructor"
        } else {
            "@Data"
        };
        let params: Vec<ParamStub> = instance_fields
            .iter()
            .filter(|f| (f.modifiers.is_final && !f.has_initializer) || is_non_null(f))
            .map(|f| ParamStub {
                name: f.name.clone(),
                ty: f.ty.clone(),
                is_varargs: false,
                annotations: Vec::new(),
                range: f.name_range,
            })
            .collect();
        if !method_exists(cls, &cls.simple_name, params.len()) {
            cls.methods
                .push(make_constructor(cls, &params, ann.range, origin, &self_type));
        }
    }

    // 4. @Builder / @SuperBuilder
    if let Some(ann) = &has_builder {
        let builder_simple = format!("{}Builder", cls.simple_name);
        let builder_fqn = format!("{}.{}", cls.fqn, builder_simple);
        let builder_type = TypeRef::with_args(
            builder_fqn.clone(),
            cls.type_params
                .iter()
                .map(|tp| TypeRef::type_var(tp.name.clone()))
                .collect(),
        );

        if !method_exists(cls, "builder", 0) {
            cls.methods.push(MethodStub {
                name: "builder".to_string(),
                type_params: cls.type_params.clone(),
                params: Vec::new(),
                return_type: builder_type.clone(),
                throws: Vec::new(),
                modifiers: Modifiers {
                    is_public: true,
                    is_static: true,
                    ..Default::default()
                },
                annotations: Vec::new(),
                javadoc: Some(format!(
                    "Creates a new `{}` synthesized by Lombok `@{}`.",
                    builder_simple, ann.simple_name
                )),
                name_range: ann.range,
                full_range: ann.range,
                is_constructor: false,
                origin: MemberOrigin::Lombok(format!("@{}", ann.simple_name)),
            });
        }

        // Synthesize nested *Builder class
        let mut builder_methods = Vec::new();
        for f in &instance_fields {
            let singular_ann = find_annotation(&f.annotations, &["Singular"]);
            if let Some(sann) = singular_ann {
                let singular_name = extract_singular_name(&f.name, sann.raw_args.as_deref());
                let elem_ty = f
                    .ty
                    .type_args
                    .first()
                    .cloned()
                    .unwrap_or_else(TypeRef::object);
                // Singular add method: e.g. `tag(String tag)`
                builder_methods.push(MethodStub {
                    name: singular_name.clone(),
                    type_params: Vec::new(),
                    params: vec![ParamStub {
                        name: singular_name,
                        ty: elem_ty,
                        is_varargs: false,
                        annotations: Vec::new(),
                        range: f.name_range,
                    }],
                    return_type: builder_type.clone(),
                    throws: Vec::new(),
                    modifiers: default_public(),
                    annotations: Vec::new(),
                    javadoc: f.javadoc.clone(),
                    name_range: f.name_range,
                    full_range: f.full_range,
                    is_constructor: false,
                    origin: MemberOrigin::Lombok("@Singular".to_string()),
                });
                // Clear method: e.g. `clearTags()`
                builder_methods.push(MethodStub {
                    name: format!("clear{}", capitalize_field(&f.name)),
                    type_params: Vec::new(),
                    params: Vec::new(),
                    return_type: builder_type.clone(),
                    throws: Vec::new(),
                    modifiers: default_public(),
                    annotations: Vec::new(),
                    javadoc: None,
                    name_range: f.name_range,
                    full_range: f.full_range,
                    is_constructor: false,
                    origin: MemberOrigin::Lombok("@Singular".to_string()),
                });
            }

            builder_methods.push(MethodStub {
                name: f.name.clone(),
                type_params: Vec::new(),
                params: vec![ParamStub {
                    name: f.name.clone(),
                    ty: f.ty.clone(),
                    is_varargs: false,
                    annotations: Vec::new(),
                    range: f.name_range,
                }],
                return_type: builder_type.clone(),
                throws: Vec::new(),
                modifiers: default_public(),
                annotations: Vec::new(),
                javadoc: f.javadoc.clone(),
                name_range: f.name_range,
                full_range: f.full_range,
                is_constructor: false,
                origin: MemberOrigin::Lombok(format!("@{}", ann.simple_name)),
            });
        }
        builder_methods.push(MethodStub {
            name: "build".to_string(),
            type_params: Vec::new(),
            params: Vec::new(),
            return_type: self_type.clone(),
            throws: Vec::new(),
            modifiers: default_public(),
            annotations: Vec::new(),
            javadoc: Some(format!("Builds a new `{}` instance.", cls.simple_name)),
            name_range: ann.range,
            full_range: ann.range,
            is_constructor: false,
            origin: MemberOrigin::Lombok(format!("@{}", ann.simple_name)),
        });

        extra_classes.push(ClassStub {
            fqn: builder_fqn,
            package: cls.package.clone(),
            simple_name: builder_simple,
            enclosing_fqn: Some(cls.fqn.clone()),
            kind: ClassKind::Class,
            modifiers: Modifiers {
                is_public: true,
                is_static: true,
                ..Default::default()
            },
            annotations: Vec::new(),
            type_params: cls.type_params.clone(),
            super_class: Some(TypeRef::object()),
            interfaces: Vec::new(),
            fields: Vec::new(),
            methods: builder_methods,
            javadoc: Some(format!("Builder synthesized by Lombok `@{}`.", ann.simple_name)),
            name_range: ann.range,
            full_range: cls.full_range,
            source_path: cls.source_path.clone(),
            archive_path: None,
            origin: MemberOrigin::Lombok(format!("@{}", ann.simple_name)),
        });
    }

    // 4b. @FieldNameConstants -> nested `public static final class Fields`
    if let Some(ann) = find_annotation(&anns, &["FieldNameConstants"]) {
        let fields_fqn = format!("{}.Fields", cls.fqn);
        let const_fields: Vec<FieldStub> = instance_fields
            .iter()
            .map(|f| FieldStub {
                name: f.name.clone(),
                ty: TypeRef::simple("java.lang.String"),
                modifiers: Modifiers {
                    is_public: true,
                    is_static: true,
                    is_final: true,
                    ..Default::default()
                },
                annotations: Vec::new(),
                javadoc: f.javadoc.clone(),
                name_range: f.name_range,
                full_range: f.full_range,
                origin: MemberOrigin::Lombok("@FieldNameConstants".to_string()),
                is_enum_constant: false,
                has_initializer: true,
            })
            .collect();
        extra_classes.push(ClassStub {
            fqn: fields_fqn,
            package: cls.package.clone(),
            simple_name: "Fields".to_string(),
            enclosing_fqn: Some(cls.fqn.clone()),
            kind: ClassKind::Class,
            modifiers: Modifiers {
                is_public: true,
                is_static: true,
                is_final: true,
                ..Default::default()
            },
            annotations: Vec::new(),
            type_params: Vec::new(),
            super_class: Some(TypeRef::object()),
            interfaces: Vec::new(),
            fields: const_fields,
            methods: Vec::new(),
            javadoc: Some("Field name constants synthesized by Lombok `@FieldNameConstants`.".to_string()),
            name_range: ann.range,
            full_range: cls.full_range,
            source_path: cls.source_path.clone(),
            archive_path: None,
            origin: MemberOrigin::Lombok("@FieldNameConstants".to_string()),
        });
    }

    // 5. toString / equals / hashCode (when @Data, @Value, @ToString, @EqualsAndHashCode present)
    if let Some(ann) = has_to_string
        .as_ref()
        .or(has_data.as_ref())
        .or(has_value.as_ref())
    {
        if !method_exists(cls, "toString", 0) {
            cls.methods.push(MethodStub {
                name: "toString".to_string(),
                type_params: Vec::new(),
                params: Vec::new(),
                return_type: TypeRef::simple("java.lang.String"),
                throws: Vec::new(),
                modifiers: default_public(),
                annotations: Vec::new(),
                javadoc: None,
                name_range: ann.range,
                full_range: ann.range,
                is_constructor: false,
                origin: MemberOrigin::Lombok(format!("@{}", ann.simple_name)),
            });
        }
    }

    if let Some(ann) = has_eq_hash
        .as_ref()
        .or(has_data.as_ref())
        .or(has_value.as_ref())
    {
        if !method_exists(cls, "equals", 1) {
            cls.methods.push(MethodStub {
                name: "equals".to_string(),
                type_params: Vec::new(),
                params: vec![ParamStub {
                    name: "o".to_string(),
                    ty: TypeRef::object(),
                    is_varargs: false,
                    annotations: Vec::new(),
                    range: ann.range,
                }],
                return_type: TypeRef::simple("boolean"),
                throws: Vec::new(),
                modifiers: default_public(),
                annotations: Vec::new(),
                javadoc: None,
                name_range: ann.range,
                full_range: ann.range,
                is_constructor: false,
                origin: MemberOrigin::Lombok(format!("@{}", ann.simple_name)),
            });
        }
        if !method_exists(cls, "hashCode", 0) {
            cls.methods.push(MethodStub {
                name: "hashCode".to_string(),
                type_params: Vec::new(),
                params: Vec::new(),
                return_type: TypeRef::simple("int"),
                throws: Vec::new(),
                modifiers: default_public(),
                annotations: Vec::new(),
                javadoc: None,
                name_range: ann.range,
                full_range: ann.range,
                is_constructor: false,
                origin: MemberOrigin::Lombok(format!("@{}", ann.simple_name)),
            });
        }
    }

    extra_classes
}

fn extract_singular_name(field_name: &str, raw_args: Option<&str>) -> String {
    if let Some(args) = raw_args {
        if let Some(first_q) = args.find('"') {
            if let Some(rest) = args.get(first_q + 1..) {
                if let Some(end_q) = rest.find('"') {
                    let custom = &rest[..end_q];
                    if !custom.is_empty() {
                        return custom.to_string();
                    }
                }
            }
        }
    }
    if let Some(stem) = field_name.strip_suffix("ies") {
        format!("{stem}y")
    } else if let Some(stem) = field_name.strip_suffix("es") {
        if stem.ends_with('s') || stem.ends_with('x') || stem.ends_with("ch") || stem.ends_with("sh") {
            stem.to_string()
        } else {
            field_name.strip_suffix('s').unwrap_or(field_name).to_string()
        }
    } else if let Some(stem) = field_name.strip_suffix('s') {
        if !stem.is_empty() {
            stem.to_string()
        } else {
            field_name.to_string()
        }
    } else {
        field_name.to_string()
    }
}

fn make_constructor(
    cls: &ClassStub,
    params: &[ParamStub],
    range: TextRange,
    origin: &str,
    self_type: &TypeRef,
) -> MethodStub {
    MethodStub {
        name: cls.simple_name.clone(),
        type_params: Vec::new(),
        params: params.to_vec(),
        return_type: self_type.clone(),
        throws: Vec::new(),
        modifiers: default_public(),
        annotations: Vec::new(),
        javadoc: None,
        name_range: range,
        full_range: range,
        is_constructor: true,
        origin: MemberOrigin::Lombok(origin.to_string()),
    }
}
