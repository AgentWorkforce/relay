//! Swift Codable rendering helpers for `CoreContract.swift`.

use super::schema::ensure;
use super::{Field, Ty, Variant};
use serde_json::Value;
use std::collections::BTreeSet;
use std::fmt::Write;

fn words(raw: &str) -> Vec<String> {
    raw.split(['_', '-', '.', ' '])
        .filter(|w| !w.is_empty())
        .map(str::to_lowercase)
        .collect()
}

pub(super) fn camel(raw: &str) -> String {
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
pub(super) fn swift_name(raw: &str) -> String {
    let name = camel(raw);
    if SWIFT_KEYWORDS.contains(&name.as_str()) {
        format!("`{name}`")
    } else {
        name
    }
}

/// A Swift member as written after `.` or `self.`, where no keyword needs
/// escaping.
pub(super) fn swift_member(raw: &str) -> String {
    camel(raw)
}

pub(super) fn swift_type(ty: &Ty) -> String {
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

pub(super) fn swift_struct(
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
pub(super) const UNKNOWN: &str = "unknown";

pub(super) fn swift_enum(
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

pub(super) fn swift_tagged(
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

pub(super) const SWIFT_JSON_VALUE: &str = r#"/// Free JSON, where the contract carries a value it does not shape.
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
