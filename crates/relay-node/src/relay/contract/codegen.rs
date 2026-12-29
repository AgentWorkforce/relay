//! Generates the Swift client's contract types from the registry: Codable
//! types for the macOS app. The Linux app reads the registry's own types.
//!
//! The registry's types are read as JSON Schema (`schemars`, which follows
//! every serde attribute): results and events as the core serializes them,
//! parameters as it deserializes them. The generator understands exactly
//! the shapes the contract uses: objects, string enums, internally tagged
//! enums, arrays, string-keyed maps, nullable values and free JSON. Anything
//! else is a defect in the contract, and generation panics naming it.
//!
//! Output is deterministic: definitions sort by name and fields by wire name.

use super::{Availability, MethodSpec, CONNECTION_METHODS, EVENTS, METHODS};
use crate::relay::protocol::{ErrorKind, RpcError, Topic, BRIDGE_VERSION, EVENT_METHOD};
use schemars::generate::{SchemaGenerator, SchemaSettings};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

/// The command that regenerates the checked-in files.
pub const REGENERATE: &str = "crates/relay-node/scripts/generate-contract.sh";
/// The checked-in generated contract, relative to this crate's directory.
/// CI regenerates it and fails on drift; the desktop apps consume it.
pub const CONTRACT_PATH: &str = "contract/CoreContract.swift";
/// Where the macOS app keeps its copy, relative to the desktop app
/// repository's root (`relay-contract-codegen --app-root DIR` writes it).
pub const SWIFT_PATH: &str = "macos/Sources/RelayDesktopCore/CoreContract.swift";

/// A value's type on the wire.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Ty {
    String,
    Bool,
    /// `wide` for `i64`, which carries timestamps; every other integer is a
    /// count or an id that fits a platform integer.
    Int {
        wide: bool,
    },
    Double,
    /// Free JSON.
    Any,
    Array(Box<Ty>),
    Map(Box<Ty>),
    Named(String),
    Nullable(Box<Ty>),
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Field {
    pub(super) wire: String,
    pub(super) ty: Ty,
    /// Always present on the wire (results) or demanded (parameters).
    pub(super) required: bool,
    default: Option<Value>,
    /// A field's `x-fallback`, always equal to its `default`: besides a
    /// missing value, one a client cannot read (`null` or of another type, as
    /// a core of another version can send for a field added within a bridge
    /// version) reads as `default` too.
    lenient: bool,
    doc: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Variant {
    pub(super) value: String,
    doc: Option<String>,
    pub(super) fields: Vec<Field>,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Def {
    Struct {
        doc: Option<String>,
        fields: Vec<Field>,
    },
    Enum {
        doc: Option<String>,
        cases: Vec<(String, Option<String>)>,
        fallback: Option<String>,
    },
    Tagged {
        doc: Option<String>,
        tag: String,
        variants: Vec<Variant>,
        fallback: Option<String>,
    },
}

pub(super) struct MethodRef {
    pub(super) name: &'static str,
    availability: Availability,
    params: Ty,
    pub(super) result: Ty,
}

/// The whole contract, as the generators read it.
pub struct Contract {
    pub(super) defs: BTreeMap<String, Def>,
    /// The types a client decodes: everything results and events reach.
    decoded: BTreeSet<String>,
    pub(super) methods: Vec<MethodRef>,
    pub(super) events: Vec<(String, Ty)>,
}

fn generator(serialize: bool) -> SchemaGenerator {
    let settings = SchemaSettings::draft2020_12();
    let settings = if serialize {
        settings.for_serialize()
    } else {
        settings.for_deserialize()
    };
    settings.into_generator()
}

fn ensure(ok: bool, message: impl FnOnce() -> String) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(message())
    }
}

fn topic_name(topic: Topic) -> String {
    match topic {
        Topic::Status => "status",
        Topic::Activity => "activity",
        Topic::Shutdown => "shutdown",
        Topic::Invalidated => "invalidated",
        Topic::Notify => "notify",
        Topic::SignIn => "sign_in",
    }
    .to_string()
}

impl Contract {
    /// Reads every registered method and event, and a build's extensions.
    pub fn collect(extensions: &[MethodSpec]) -> Contract {
        let collected: Result<Contract, String> = (|| {
            let mut results = generator(true);
            let mut params = generator(false);
            let mut methods = Vec::new();
            for spec in METHODS.iter().chain(extensions) {
                let params_schema = (spec.params)(&mut params);
                let result_schema = (spec.result)(&mut results);
                methods.push(MethodRef {
                    name: spec.name,
                    availability: spec.availability,
                    params: ty(params_schema.as_value())?,
                    result: ty(result_schema.as_value())?,
                });
            }
            let events = EVENTS
                .iter()
                .map(|spec| {
                    Ok((
                        topic_name(spec.topic),
                        ty((spec.data)(&mut results).as_value())?,
                    ))
                })
                .collect::<Result<Vec<_>, String>>()?;
            // Named for clients even where no result carries them.
            results.subschema_for::<ErrorKind>();
            results.subschema_for::<RpcError>();
            results.subschema_for::<Topic>();

            let decoded = results.definitions().keys().cloned().collect();
            let mut defs = BTreeMap::new();
            for (generator, mode) in [(&results, "result"), (&params, "parameter")] {
                for (name, schema) in generator.definitions() {
                    ensure(!name.ends_with(|c: char| c.is_ascii_digit()), || {
                        format!(
                            "two contract types are named {}; rename one",
                            name.trim_end_matches(|c: char| c.is_ascii_digit())
                        )
                    })?;
                    let def = def(name, schema)?;
                    if let Some(existing) = defs.get(name) {
                        ensure(existing == &def, || {
                            format!(
                                "{name} reads differently as a {mode} than as a result"
                            )
                        })?;
                    }
                    defs.insert(name.clone(), def);
                }
            }
            Ok(Contract {
                defs,
                decoded,
                methods,
                events,
            })
        })();
        match collected {
            Ok(contract) => contract,
            Err(error) => panic!("{error}"),
        }
    }
}

fn text(schema: &Value, key: &str) -> Option<String> {
    schema.get(key).and_then(Value::as_str).map(str::to_string)
}

fn description(schema: &Value) -> Option<String> {
    text(schema, "description").filter(|d| !d.trim().is_empty())
}

fn nullable_member<'a>(
    items: &'a [Value],
    is_null: impl Fn(&Value) -> bool,
    error: impl FnOnce() -> String,
) -> Result<&'a Value, String> {
    let non_null: Vec<&Value> = items.iter().filter(|item| !is_null(item)).collect();
    match (items.len(), non_null.as_slice()) {
        (2, [inner]) => Ok(inner),
        _ => Err(error()),
    }
}

fn ty(schema: &Value) -> Result<Ty, String> {
    let unconstrained = |schema: &Map<String, Value>| {
        schema
            .keys()
            .all(|key| matches!(key.as_str(), "description" | "default" | "title"))
    };
    if schema == &Value::Bool(true) || schema.as_object().is_some_and(unconstrained) {
        return Ok(Ty::Any);
    }
    if let Some(reference) = text(schema, "$ref") {
        let name = reference
            .strip_prefix("#/$defs/")
            .ok_or_else(|| format!("unexpected reference {reference}"))?;
        return Ok(Ty::Named(name.into()));
    }
    if let Some(any_of) = schema.get("anyOf").and_then(Value::as_array) {
        let inner = nullable_member(
            any_of,
            |s| s.get("type") == Some(&Value::String("null".into())),
            || format!("only `T or null` unions are supported: {schema}"),
        )?;
        return Ok(Ty::Nullable(Box::new(ty(inner)?)));
    }
    match schema.get("type") {
        Some(Value::Array(types)) => {
            let inner_type = nullable_member(
                types,
                |t| t == "null",
                || format!("unsupported type list: {schema}"),
            )?;
            let mut inner = schema.clone();
            inner["type"] = inner_type.clone();
            Ok(Ty::Nullable(Box::new(ty(&inner)?)))
        }
        Some(Value::String(kind)) => typed_schema(kind, schema),
        _ => Err(format!("unsupported schema: {schema}")),
    }
}

fn typed_schema(kind: &str, schema: &Value) -> Result<Ty, String> {
    match kind {
        "string" => Ok(Ty::String),
        "boolean" => Ok(Ty::Bool),
        "number" => Ok(Ty::Double),
        "integer" => Ok(Ty::Int {
            wide: text(schema, "format").as_deref() == Some("int64"),
        }),
        "array" => {
            let items = schema
                .get("items")
                .ok_or_else(|| format!("an array without items: {schema}"))?;
            Ok(Ty::Array(Box::new(ty(items)?)))
        }
        "object" => {
            ensure(schema.get("properties").is_none(), || {
                format!("an inline object is not supported; name its type: {schema}")
            })?;
            match schema.get("additionalProperties") {
                Some(Value::Bool(false)) | None => Ok(Ty::Map(Box::new(Ty::Any))),
                Some(values) => Ok(Ty::Map(Box::new(ty(values)?))),
            }
        }
        other => Err(format!("unsupported type {other}: {schema}")),
    }
}

fn fields(schema: &Value) -> Result<Vec<Field>, String> {
    let required: Vec<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let Some(properties) = schema.get("properties").and_then(Value::as_object) else {
        return Ok(Vec::new());
    };
    // Sorted by wire name, so the output does not depend on the map's order
    // (serde_json's `preserve_order` feature, enabled anywhere in a build,
    // changes it).
    let mut properties: Vec<(&String, &Value)> = properties.iter().collect();
    properties.sort_by(|a, b| a.0.cmp(b.0));
    properties
        .into_iter()
        .map(|(wire, property)| {
            let field = Field {
                wire: wire.clone(),
                ty: ty(property)?,
                required: required.contains(&wire.as_str()),
                default: property.get("default").cloned(),
                lenient: property.get("x-fallback").is_some(),
                doc: description(property),
            };
            if field.lenient {
                // The schema's `default` reads a missing value; `x-fallback`
                // only adds that an unreadable one reads as it too.
                ensure(
                    field.default.is_some() && field.default.as_ref() == property.get("x-fallback"),
                    || format!("{wire}: an x-fallback needs an equal default"),
                )?;
                ensure(!matches!(field.ty, Ty::Nullable(_)), || {
                    format!("{wire}: a nullable field already reads a missing value as nil")
                })?;
            }
            Ok(field)
        })
        .collect()
}

/// The strings a variant schema stands for: `{"const": v}` or `{"enum": [v…]}`.
fn constants(schema: &Value) -> Result<Vec<String>, String> {
    if let Some(value) = text(schema, "const") {
        return Ok(vec![value]);
    }
    schema
        .get("enum")
        .and_then(Value::as_array)
        .map(|values| {
            values
                .iter()
                .map(|v| {
                    v.as_str()
                        .map(str::to_string)
                        .ok_or_else(|| format!("a non-string enum: {schema}"))
                })
                .collect::<Result<Vec<_>, String>>()
        })
        .transpose()
        .map(Option::unwrap_or_default)
}

fn def(name: &str, schema: &Value) -> Result<Def, String> {
    let doc = description(schema);
    let fallback = text(schema, "x-fallback");
    if schema.get("enum").is_some() {
        return Ok(Def::Enum {
            doc,
            cases: constants(schema)?.into_iter().map(|c| (c, None)).collect(),
            fallback,
        });
    }
    if let Some(one_of) = schema.get("oneOf").and_then(Value::as_array) {
        if one_of
            .iter()
            .all(|s| s.get("type") == Some(&Value::String("string".into())))
        {
            let mut cases = Vec::new();
            for variant in one_of {
                let variant_doc = description(variant);
                for value in constants(variant)? {
                    cases.push((value, variant_doc.clone()));
                }
            }
            return Ok(Def::Enum {
                doc,
                cases,
                fallback,
            });
        }
        let tags: Vec<(String, String)> = one_of
            .iter()
            .map(|variant| {
                variant["properties"]
                    .as_object()
                    .and_then(|properties| {
                        // The first tag by wire name, whatever the map's order.
                        let mut tags: Vec<(&String, &Value)> = properties.iter().collect();
                        tags.sort_by(|a, b| a.0.cmp(b.0));
                        tags.into_iter()
                            .find_map(|(key, p)| text(p, "const").map(|c| (key.clone(), c)))
                    })
                    .ok_or_else(|| format!("{name}: a variant without a tag: {variant}"))
            })
            .collect::<Result<Vec<_>, String>>()?;
        let Some((tag, _)) = tags.first().cloned() else {
            return Err(format!("{name}: empty tagged enum"));
        };
        ensure(tags.iter().all(|(t, _)| *t == tag), || {
            format!("{name}: variants disagree on the tag")
        })?;
        let variants = one_of
            .iter()
            .zip(tags)
            .map(|(variant, (_, value))| {
                Ok(Variant {
                    value,
                    doc: description(variant),
                    fields: fields(variant)?
                        .into_iter()
                        .filter(|f| f.wire != tag)
                        .collect(),
                })
            })
            .collect::<Result<Vec<_>, String>>()?;
        return Ok(Def::Tagged {
            doc,
            tag,
            variants,
            fallback,
        });
    }
    ensure(
        schema.get("type") == Some(&Value::String("object".into())),
        || format!("{name}: unsupported definition {schema}"),
    )?;
    Ok(Def::Struct {
        doc,
        fields: fields(schema)?,
    })
}

fn words(raw: &str) -> Vec<String> {
    raw.split(['_', '-', '.', ' '])
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn camel(raw: &str) -> String {
    let mut out = String::new();
    for (i, word) in words(raw).iter().enumerate() {
        if i == 0 {
            out.push_str(word);
        } else {
            let mut chars = word.chars();
            if let Some(first) = chars.next() {
                out.extend(first.to_uppercase());
                out.push_str(chars.as_str());
            }
        }
    }
    out
}

const SWIFT_KEYWORDS: &[&str] = &[
    "associatedtype",
    "class",
    "deinit",
    "enum",
    "extension",
    "func",
    "import",
    "init",
    "inout",
    "internal",
    "let",
    "operator",
    "private",
    "protocol",
    "public",
    "static",
    "struct",
    "subscript",
    "typealias",
    "var",
    "break",
    "case",
    "continue",
    "default",
    "defer",
    "do",
    "else",
    "fallthrough",
    "for",
    "guard",
    "if",
    "in",
    "repeat",
    "return",
    "switch",
    "where",
    "while",
    "as",
    "catch",
    "false",
    "is",
    "nil",
    "rethrows",
    "super",
    "self",
    "throw",
    "throws",
    "true",
    "try",
];

/// A Swift declaration's name, escaped where it is a keyword.
fn swift_name(raw: &str) -> String {
    let name = camel(raw);
    if SWIFT_KEYWORDS.contains(&name.as_str()) {
        format!("`{name}`")
    } else {
        name
    }
}

/// A Swift member as written after `.` or `self.`, where no keyword needs
/// escaping.
fn swift_member(raw: &str) -> String {
    camel(raw)
}

fn swift_type(ty: &Ty) -> String {
    match ty {
        Ty::String => "String".into(),
        Ty::Bool => "Bool".into(),
        Ty::Int { wide: true } => "Int64".into(),
        Ty::Int { wide: false } => "Int".into(),
        Ty::Double => "Double".into(),
        Ty::Any => "JSONValue".into(),
        Ty::Array(item) => format!("[{}]", swift_type(item)),
        Ty::Map(value) => format!("[String: {}]", swift_type(value)),
        Ty::Named(name) => name.clone(),
        Ty::Nullable(inner) => format!("{}?", swift_type(inner)),
    }
}

/// A field's Swift type, and the default it reads as when absent.
fn swift_field(field: &Field) -> Result<(String, Option<String>), String> {
    match (&field.ty, field.required, &field.default) {
        (Ty::Nullable(_), _, _) => Ok((swift_type(&field.ty), None)),
        (_, _, Some(default)) => Ok((swift_type(&field.ty), Some(swift_literal(default)?))),
        (_, true, None) => Ok((swift_type(&field.ty), None)),
        (_, false, None) => Ok((format!("{}?", swift_type(&field.ty)), None)),
    }
}

fn swift_literal(value: &Value) -> Result<String, String> {
    match value {
        Value::Bool(b) => Ok(b.to_string()),
        Value::Number(n) => Ok(n.to_string()),
        Value::String(s) => Ok(format!("{s:?}")),
        Value::Array(a) if a.is_empty() => Ok("[]".into()),
        Value::Object(o) if o.is_empty() => Ok("[:]".into()),
        other => Err(format!("unsupported default {other}")),
    }
}

fn swift_doc(out: &mut String, indent: &str, doc: &Option<String>) {
    for line in doc.iter().flat_map(|d| d.lines()) {
        let line = line.trim_end();
        if line.is_empty() {
            let _ = writeln!(out, "{indent}///");
        } else {
            let _ = writeln!(out, "{indent}/// {line}");
        }
    }
}

fn swift_coding_keys(out: &mut String, wires: &[&str]) {
    let _ = writeln!(out, "    enum CodingKeys: String, CodingKey {{");
    for wire in wires {
        let name = swift_name(wire);
        if camel(wire) == *wire {
            let _ = writeln!(out, "        case {name}");
        } else {
            let _ = writeln!(out, "        case {name} = \"{wire}\"");
        }
    }
    let _ = writeln!(out, "    }}");
}

fn swift_decode_expr(field: &Field) -> Result<String, String> {
    let (ty, default) = swift_field(field)?;
    let key = swift_member(&field.wire);
    Ok(match (ty.strip_suffix('?'), default) {
        (Some(base), _) => format!("try c.decodeIfPresent({base}.self, forKey: .{key})"),
        (None, Some(default)) if field.lenient => {
            format!("(try? c.decodeIfPresent({ty}.self, forKey: .{key})) ?? {default}")
        }
        (None, Some(default)) => {
            format!("try c.decodeIfPresent({ty}.self, forKey: .{key}) ?? {default}")
        }
        (None, None) => format!("try c.decode({ty}.self, forKey: .{key})"),
    })
}

fn swift_encode_stmt(field: &Field, value: &str) -> Result<String, String> {
    let key = swift_member(&field.wire);
    let (ty, _) = swift_field(field)?;
    Ok(if !field.required && ty.ends_with('?') {
        format!("try c.encodeIfPresent({value}, forKey: .{key})")
    } else {
        format!("try c.encode({value}, forKey: .{key})")
    })
}

fn swift_struct(
    out: &mut String,
    name: &str,
    doc: &Option<String>,
    fields: &[Field],
) -> Result<(), String> {
    swift_doc(out, "", doc);
    let _ = writeln!(out, "public struct {name}: Codable, Equatable, Hashable, Sendable {{");
    for field in fields {
        swift_doc(out, "    ", &field.doc);
        let _ = writeln!(out, "    public let {}: {}", swift_name(&field.wire), swift_field(field)?.0);
    }
    if !fields.is_empty() {
        let _ = writeln!(out);
    }
    let arguments: Vec<String> = fields
        .iter()
        .map(|field| {
            let (ty, default) = swift_field(field)?;
            let default = match default {
                Some(default) => format!(" = {default}"),
                None if ty.ends_with('?') => " = nil".into(),
                None => String::new(),
            };
            Ok(format!("{}: {ty}{default}", swift_name(&field.wire)))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let _ = writeln!(out, "    public init({}) {{", arguments.join(", "));
    for field in fields {
        let _ = writeln!(out, "        self.{} = {}", swift_member(&field.wire), swift_name(&field.wire));
    }
    let _ = writeln!(out, "    }}");
    if !fields.is_empty() {
        let _ = writeln!(out);
        let wires: Vec<&str> = fields.iter().map(|f| f.wire.as_str()).collect();
        swift_coding_keys(out, &wires);
        let _ = writeln!(out);
        let _ = writeln!(out, "    public init(from decoder: Decoder) throws {{");
        let _ = writeln!(out, "        let c = try decoder.container(keyedBy: CodingKeys.self)");
        for field in fields {
            let _ = writeln!(out, "        self.{} = {}", swift_member(&field.wire), swift_decode_expr(field)?);
        }
        let _ = writeln!(out, "    }}\n");
        let _ = writeln!(out, "    public func encode(to encoder: Encoder) throws {{");
        let _ = writeln!(out, "        var c = encoder.container(keyedBy: CodingKeys.self)");
        for field in fields {
            let value = format!("self.{}", swift_member(&field.wire));
            let _ = writeln!(out, "        {}", swift_encode_stmt(field, &value)?);
        }
        let _ = writeln!(out, "    }}");
    }
    let _ = writeln!(out, "}}\n");
    Ok(())
}

/// The case a decoded enum without a named fallback reads an unknown value
/// as, keeping the value: a core of another version than the app (normal
/// mid-update) can send one, and the rest of its answer must still decode.
const UNKNOWN: &str = "unknown";

fn swift_enum(
    out: &mut String,
    name: &str,
    doc: &Option<String>,
    cases: &[(String, Option<String>)],
    fallback: &Option<String>,
    open: bool,
) -> Result<(), String> {
    if open {
        return swift_open_enum(out, name, doc, cases);
    }
    swift_doc(out, "", doc);
    let _ = writeln!(out, "public enum {name}: String, Codable, CaseIterable, Hashable, Sendable {{");
    for (value, case_doc) in cases {
        swift_doc(out, "    ", case_doc);
        let case = swift_name(value);
        if camel(value) == *value {
            let _ = writeln!(out, "    case {case}");
        } else {
            let _ = writeln!(out, "    case {case} = \"{value}\"");
        }
    }
    if let Some(fallback) = fallback {
        ensure(cases.iter().any(|(value, _)| value == fallback), || {
            format!("{name}: the fallback {fallback} is not a case")
        })?;
        let _ = writeln!(out);
        let _ = writeln!(out, "    /// A value this build does not know reads as `{fallback}`.");
        let _ = writeln!(out, "    public init(from decoder: Decoder) throws {{");
        let _ = writeln!(
            out,
            "        self = {name}(rawValue: try decoder.singleValueContainer().decode(String.self)) ?? .{}",
            swift_member(fallback)
        );
        let _ = writeln!(out, "    }}");
    }
    let _ = writeln!(out, "}}\n");
    Ok(())
}

/// A string enum whose unknown values read as `unknown(value)`.
fn swift_open_enum(
    out: &mut String,
    name: &str,
    doc: &Option<String>,
    cases: &[(String, Option<String>)],
) -> Result<(), String> {
    ensure(
        cases.iter().all(|(value, _)| swift_member(value) != UNKNOWN),
        || format!("{name}: a case named {UNKNOWN} must be its x-fallback"),
    )?;
    swift_doc(out, "", doc);
    let _ = writeln!(out, "public enum {name}: RawRepresentable, Codable, CaseIterable, Hashable, Sendable {{");
    for (value, case_doc) in cases {
        swift_doc(out, "    ", case_doc);
        let _ = writeln!(out, "    case {}", swift_name(value));
    }
    let _ = writeln!(out, "    /// A value this build does not know, as the core sent it.");
    let _ = writeln!(out, "    case {UNKNOWN}(String)\n");
    let all: Vec<String> = cases
        .iter()
        .map(|(value, _)| format!(".{}", swift_member(value)))
        .collect();
    let _ = writeln!(out, "    public static let allCases: [{name}] = [{}]\n", all.join(", "));
    let _ = writeln!(out, "    public init(rawValue: String) {{");
    let _ = writeln!(out, "        switch rawValue {{");
    for (value, _) in cases {
        let _ = writeln!(out, "        case \"{value}\": self = .{}", swift_member(value));
    }
    let _ = writeln!(out, "        default: self = .{UNKNOWN}(rawValue)");
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "    }}\n");
    let _ = writeln!(out, "    public var rawValue: String {{");
    let _ = writeln!(out, "        switch self {{");
    for (value, _) in cases {
        let _ = writeln!(out, "        case .{}: return \"{value}\"", swift_member(value));
    }
    let _ = writeln!(out, "        case .{UNKNOWN}(let value): return value");
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "    }}\n");
    let _ = writeln!(out, "    public init(from decoder: Decoder) throws {{");
    let _ = writeln!(out, "        self.init(rawValue: try decoder.singleValueContainer().decode(String.self))");
    let _ = writeln!(out, "    }}\n");
    let _ = writeln!(out, "    public func encode(to encoder: Encoder) throws {{");
    let _ = writeln!(out, "        var c = encoder.singleValueContainer()");
    let _ = writeln!(out, "        try c.encode(rawValue)");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "}}\n");
    Ok(())
}

fn swift_tagged(
    out: &mut String,
    name: &str,
    doc: &Option<String>,
    tag: &str,
    variants: &[Variant],
    fallback: &Option<String>,
    open: bool,
) -> Result<(), String> {
    ensure(
        !open || variants.iter().all(|v| swift_member(&v.value) != UNKNOWN),
        || format!("{name}: a variant named {UNKNOWN} must be its x-fallback"),
    )?;
    swift_doc(out, "", doc);
    let _ = writeln!(out, "public enum {name}: Codable, Hashable, Sendable {{");
    for variant in variants {
        swift_doc(out, "    ", &variant.doc);
        let case = swift_name(&variant.value);
        if variant.fields.is_empty() {
            let _ = writeln!(out, "    case {case}");
        } else {
            let values: Vec<String> = variant
                .fields
                .iter()
                .map(|f| Ok(format!("{}: {}", swift_member(&f.wire), swift_field(f)?.0)))
                .collect::<Result<Vec<_>, String>>()?;
            let _ = writeln!(out, "    case {case}({})", values.join(", "));
        }
    }
    if open {
        let _ = writeln!(out, "    /// A variant this build does not know, by the `{tag}` the core sent.");
        let _ = writeln!(out, "    case {UNKNOWN}(String)");
    }
    let _ = writeln!(out);
    let wires: Vec<&str> = std::iter::once(tag)
        .chain(
            variants
                .iter()
                .flat_map(|v| v.fields.iter().map(|f| f.wire.as_str())),
        )
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    swift_coding_keys(out, &wires);
    let _ = writeln!(out);
    let tag_key = swift_member(tag);
    let _ = writeln!(out, "    public init(from decoder: Decoder) throws {{");
    let _ = writeln!(out, "        let c = try decoder.container(keyedBy: CodingKeys.self)");
    let _ = writeln!(out, "        switch try c.decode(String.self, forKey: .{tag_key}) {{");
    for variant in variants {
        let case = swift_member(&variant.value);
        if variant.fields.is_empty() {
            let _ = writeln!(out, "        case \"{}\": self = .{case}", variant.value);
        } else {
            let values: Vec<String> = variant
                .fields
                .iter()
                .map(|f| Ok(format!("{}: {}", swift_member(&f.wire), swift_decode_expr(f)?)))
                .collect::<Result<Vec<_>, String>>()?;
            let _ = writeln!(out, "        case \"{}\": self = .{case}({})", variant.value, values.join(", "));
        }
    }
    match fallback {
        Some(fallback) => {
            ensure(
                variants.iter().any(|v| v.value == *fallback && v.fields.is_empty()),
                || format!("{name}: the fallback {fallback} is not a variant without fields"),
            )?;
            let _ = writeln!(out, "        default: self = .{}", swift_member(fallback));
        }
        None if open => {
            let _ = writeln!(out, "        case let other: self = .{UNKNOWN}(other)");
        }
        None => {
            let _ = writeln!(
                out,
                "        case let other: throw DecodingError.dataCorruptedError(forKey: .{tag_key}, in: c, debugDescription: \"Unknown {name} \\(other).\")"
            );
        }
    }
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "    }}\n");
    let _ = writeln!(out, "    public func encode(to encoder: Encoder) throws {{");
    let _ = writeln!(out, "        var c = encoder.container(keyedBy: CodingKeys.self)");
    let _ = writeln!(out, "        switch self {{");
    for variant in variants {
        let case = swift_member(&variant.value);
        if variant.fields.is_empty() {
            let _ = writeln!(out, "        case .{case}: try c.encode(\"{}\", forKey: .{tag_key})", variant.value);
        } else {
            let names: Vec<String> = variant
                .fields
                .iter()
                .map(|f| format!("let {}", swift_name(&f.wire)))
                .collect();
            let _ = writeln!(out, "        case .{case}({}):", names.join(", "));
            let _ = writeln!(out, "            try c.encode(\"{}\", forKey: .{tag_key})", variant.value);
            for field in &variant.fields {
                let _ = writeln!(out, "            {}", swift_encode_stmt(field, &swift_name(&field.wire))?);
            }
        }
    }
    if open {
        let _ = writeln!(out, "        case .{UNKNOWN}(let value): try c.encode(value, forKey: .{tag_key})");
    }
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "}}\n");
    Ok(())
}

const SWIFT_JSON_VALUE: &str = r#"/// Free JSON, where the contract carries a value it does not shape.
public enum JSONValue: Codable, Hashable, Sendable {
    case null
    case bool(Bool)
    /// A number written without a fraction or exponent, kept exact.
    case integer(Int64)
    /// An integer above `Int64.max`, kept exact.
    case unsigned(UInt64)
    case number(Double)
    case string(String)
    case array([JSONValue])
    case object([String: JSONValue])

    public init(from decoder: Decoder) throws {
        let c = try decoder.singleValueContainer()
        if c.decodeNil() {
            self = .null
        } else if let value = try? c.decode(Bool.self) {
            self = .bool(value)
        } else if let value = try? c.decode(Int64.self) {
            self = .integer(value)
        } else if let value = try? c.decode(UInt64.self) {
            self = .unsigned(value)
        } else if let value = try? c.decode(Double.self) {
            self = .number(value)
        } else if let value = try? c.decode(String.self) {
            self = .string(value)
        } else if let value = try? c.decode([JSONValue].self) {
            self = .array(value)
        } else {
            self = .object(try c.decode([String: JSONValue].self))
        }
    }

    public func encode(to encoder: Encoder) throws {
        var c = encoder.singleValueContainer()
        switch self {
        case .null: try c.encodeNil()
        case .bool(let value): try c.encode(value)
        case .integer(let value): try c.encode(value)
        case .unsigned(let value): try c.encode(value)
        case .number(let value): try c.encode(value)
        case .string(let value): try c.encode(value)
        case .array(let value): try c.encode(value)
        case .object(let value): try c.encode(value)
        }
    }
}
"#;

impl Contract {
    /// Whether `name` is an enum the client decodes without a named
    /// fallback, so an unknown value reads as `unknown(value)`.
    fn open(&self, name: &str) -> bool {
        self.decoded.contains(name)
            && match self.defs.get(name) {
                Some(Def::Enum { fallback, .. } | Def::Tagged { fallback, .. }) => {
                    fallback.is_none()
                }
                _ => false,
            }
    }

    /// `CoreContract.swift`.
    pub fn swift(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "// The relay core's bridge contract for the macOS app.\n//\n\
             // Generated from the Rust contract registry (crates/relay-node/src/relay/contract).\n\
             // Do not edit; regenerate with `{REGENERATE}`.\n"
        );
        out.push_str("import Foundation\n\n");
        let _ = writeln!(out, "/// The bridge contract version this app speaks.");
        let _ = writeln!(out, "public enum CoreBridgeVersion {{");
        let _ = writeln!(out, "    public static let current = {BRIDGE_VERSION}");
        let _ = writeln!(out, "}}\n");
        let _ = writeln!(out, "/// Every bridge method's wire name.");
        let _ = writeln!(out, "public enum CoreMethod {{");
        let _ = writeln!(out, "    /// The JSON-RPC notification every event travels under.");
        let _ = writeln!(out, "    public static let event = \"{EVENT_METHOD}\"");
        for method in &self.methods {
            let _ = writeln!(out, "    public static let {} = \"{}\"", swift_name(method.name), method.name);
        }
        let _ = writeln!(out, "}}\n");
        out.push_str(SWIFT_JSON_VALUE);
        out.push('\n');
        for (name, def) in &self.defs {
            let result = match def {
                Def::Struct { doc, fields } => swift_struct(&mut out, name, doc, fields),
                Def::Enum {
                    doc,
                    cases,
                    fallback,
                } => swift_enum(&mut out, name, doc, cases, fallback, self.open(name)),
                Def::Tagged {
                    doc,
                    tag,
                    variants,
                    fallback,
                } => swift_tagged(
                    &mut out,
                    name,
                    doc,
                    tag,
                    variants,
                    fallback,
                    self.open(name),
                ),
            };
            if let Err(error) = result {
                panic!("{error}");
            }
        }
        let _ = writeln!(out, "/// One event the core published, by topic.");
        let _ = writeln!(out, "public enum CoreEvent: Sendable {{");
        for (topic, data) in &self.events {
            let _ = writeln!(out, "    case {}({})", swift_name(topic), swift_type(data));
        }
        let _ = writeln!(out);
        let _ = writeln!(
            out,
            "    /// The event `topic` carries, or nil for a topic or payload this build\n    /// does not read."
        );
        let _ = writeln!(out, "    public static func decode(topic: String, data: Data) -> CoreEvent? {{");
        let _ = writeln!(out, "        let decoder = JSONDecoder()");
        let _ = writeln!(out, "        switch Topic(rawValue: topic) {{");
        for (topic, data) in &self.events {
            let case = swift_member(topic);
            let _ = writeln!(
                out,
                "        case .{case}: return (try? decoder.decode({}.self, from: data)).map(CoreEvent.{case})",
                swift_type(data)
            );
        }
        let unread = if self.open("Topic") {
            format!("case .{UNKNOWN}")
        } else {
            "case nil".to_string()
        };
        let _ = writeln!(out, "        {unread}: return nil");
        let _ = writeln!(out, "        }}");
        let _ = writeln!(out, "    }}");
        let _ = writeln!(out, "}}\n");
        let _ = writeln!(out, "/// One typed call per method a pooled connection answers.");
        let _ = writeln!(out, "extension CoreClient {{");
        let calls: Vec<String> = self
            .methods
            .iter()
            .filter(|method| !CONNECTION_METHODS.contains(&method.name))
            .map(|method| {
                let availability = match method.availability {
                    Availability::Always => "",
                    Availability::Account => "; only a core built with an account answers it",
                };
                let name = swift_name(method.name);
                let result = swift_type(&method.result);
                let (signature, params) = match &method.params {
                    Ty::Named(n) if n == "NoParams" => (String::new(), "NoParams()".to_string()),
                    params => (
                        format!("_ params: {}", swift_type(params)),
                        "params".to_string(),
                    ),
                };
                format!(
                    "    /// `{}`{availability}.\n    \
                     @discardableResult\n    \
                     public func {name}({signature}) async throws -> {result} {{\n        \
                     try await call(CoreMethod.{name}, {params})\n    }}\n",
                    method.name
                )
            })
            .collect();
        out.push_str(&calls.join("\n"));
        let _ = writeln!(out, "}}");
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn crate_dir() -> &'static Path {
        Path::new(env!("CARGO_MANIFEST_DIR"))
    }

    #[test]
    fn the_checked_in_client_matches_the_registry() {
        let generated = Contract::collect(&[]).swift();
        // A Windows checkout may hold the file with CRLF line endings.
        let checked_in = std::fs::read_to_string(crate_dir().join(CONTRACT_PATH))
            .unwrap()
            .replace("\r\n", "\n");
        assert!(
            checked_in == generated,
            "{CONTRACT_PATH} is stale; run {REGENERATE}"
        );
    }

    /// A core of another version than the app can send a value the app's
    /// build does not know; every enum a client decodes must still read it.
    #[test]
    fn every_enum_a_client_decodes_reads_unknown_values() {
        let contract = Contract::collect(&[]);
        for name in &contract.decoded {
            let mut out = String::new();
            match &contract.defs[name] {
                Def::Enum {
                    doc,
                    cases,
                    fallback,
                } => swift_enum(&mut out, name, doc, cases, fallback, contract.open(name))
                    .unwrap(),
                Def::Tagged {
                    doc,
                    tag,
                    variants,
                    fallback,
                } => swift_tagged(
                    &mut out,
                    name,
                    doc,
                    tag,
                    variants,
                    fallback,
                    contract.open(name),
                )
                .unwrap(),
                Def::Struct { .. } => continue,
            }
            assert!(
                out.contains("public init(from decoder: Decoder)") && !out.contains("throw "),
                "{name} rejects a value it does not know:\n{out}"
            );
        }
        assert!(contract.open("Topic") && contract.open("AccountAction"));
    }

    /// Properties arrive in the schema's map order, which serde_json's
    /// `preserve_order` feature changes; the output lists them by wire name.
    #[test]
    fn fields_and_init_parameters_are_sorted_by_wire_name() {
        let schema = serde_json::json!({
            "type": "object",
            "properties": {
                "zeta": {"type": "string"},
                "alpha": {"type": "integer", "format": "int64"},
                "mid": {"type": "boolean"}
            },
            "required": ["zeta", "alpha", "mid"]
        });
        let Def::Struct { fields, .. } = def("Sample", &schema).unwrap() else {
            panic!("Sample is a struct");
        };
        let wires: Vec<&str> = fields.iter().map(|f| f.wire.as_str()).collect();
        assert_eq!(wires, ["alpha", "mid", "zeta"]);
        let mut out = String::new();
        swift_struct(&mut out, "Sample", &None, &fields).unwrap();
        assert!(
            out.contains("public init(alpha: Int64, mid: Bool, zeta: String)"),
            "{out}"
        );
        let lets: Vec<usize> = ["alpha", "mid", "zeta"]
            .iter()
            .map(|n| out.find(&format!("public let {n}:")).unwrap())
            .collect();
        assert!(lets.windows(2).all(|w| w[0] < w[1]), "{out}");
        let keys = out.find("enum CodingKeys").map(|_| {
            ["alpha", "mid", "zeta"]
                .iter()
                .map(|n| out.find(&format!("case {n}")).unwrap())
                .collect::<Vec<_>>()
        });
        if let Some(keys) = keys {
            assert!(keys.windows(2).all(|w| w[0] < w[1]), "{out}");
        }
    }

    #[test]
    fn generation_is_deterministic() {
        let (a, b) = (Contract::collect(&[]), Contract::collect(&[]));
        assert_eq!(a.swift(), b.swift());
    }

    /// `released` was added within bridge version 2: an older core's reply
    /// omits it, so a client reads a missing, `null` or mistyped value as
    /// `false` instead of rejecting the whole reply, and always writes it.
    #[test]
    fn a_field_with_a_fallback_reads_what_it_cannot_read_as_the_fallback() {
        let contract = Contract::collect(&[]);
        let Def::Struct { fields, .. } = &contract.defs["SpawnControlInvocation"] else {
            panic!("SpawnControlInvocation is a struct");
        };
        let released = fields.iter().find(|f| f.wire == "released").unwrap();
        // The schema's default reads a missing value; x-fallback adds the rest.
        assert!(released.lenient);
        assert_eq!(released.default, Some(Value::Bool(false)));
        let swift = contract.swift();
        let start = swift.find("public struct SpawnControlInvocation:").unwrap();
        let end = start + swift[start..].find("\n}\n").unwrap();
        let generated = &swift[start..end];
        assert!(
            generated.contains("    public let released: Bool\n"),
            "{generated}"
        );
        assert!(
            generated.contains(
                "public init(agentId: String? = nil, errorCode: String? = nil, id: String, name: String? = nil, nodeId: String? = nil, ready: Bool, released: Bool = false, spawned: Bool, status: String, taskUnconfirmed: Bool)"
            ),
            "{generated}"
        );
        assert!(
            generated.contains(
                "self.released = (try? c.decodeIfPresent(Bool.self, forKey: .released)) ?? false\n"
            ),
            "{generated}"
        );
        assert!(
            generated.contains("try c.encode(self.released, forKey: .released)\n"),
            "{generated}"
        );
        // The other fields stay strict.
        assert!(
            generated.contains("self.ready = try c.decode(Bool.self, forKey: .ready)\n"),
            "{generated}"
        );
        // Only fields marked with an x-fallback read leniently.
        let lenient = swift.matches("(try? c.decodeIfPresent(").count();
        let marked = contract
            .defs
            .values()
            .flat_map(|def| match def {
                Def::Struct { fields, .. } => fields.iter().collect::<Vec<_>>(),
                Def::Tagged { variants, .. } => {
                    variants.iter().flat_map(|v| v.fields.iter()).collect()
                }
                Def::Enum { .. } => Vec::new(),
            })
            .filter(|field| field.lenient)
            .count();
        assert_eq!(lenient, marked);
        assert!(marked >= 1);
    }

    #[test]
    fn names_map_to_swift() {
        assert_eq!(camel("account.sign_in.cancel"), "accountSignInCancel");
        assert_eq!(camel("claude-terminal"), "claudeTerminal");
        assert_eq!(swift_name("where"), "`where`");
    }
}
