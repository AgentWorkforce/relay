//! Swift Codable rendering helpers for `CoreContract.swift`.

mod enums;
mod json_value;
pub(super) use enums::{swift_enum, swift_tagged, UNKNOWN};
pub(super) use json_value::SWIFT_JSON_VALUE;

use super::{Field, Ty};
use serde_json::Value;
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
pub(super) fn swift_field(field: &Field) -> Result<(String, Option<String>), String> {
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

pub(super) fn swift_doc(out: &mut String, indent: &str, doc: &Option<String>) {
    for line in doc.iter().flat_map(|d| d.lines()) {
        let line = line.trim_end();
        if line.is_empty() {
            let _ = writeln!(out, "{indent}///");
        } else {
            let _ = writeln!(out, "{indent}/// {line}");
        }
    }
}

pub(super) fn swift_coding_keys(out: &mut String, wires: &[&str]) {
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

pub(super) fn swift_decode_expr(field: &Field) -> Result<String, String> {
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

pub(super) fn swift_encode_stmt(field: &Field, value: &str) -> Result<String, String> {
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
    let _ = writeln!(
        out,
        "public struct {name}: Codable, Equatable, Hashable, Sendable {{"
    );
    for field in fields {
        swift_doc(out, "    ", &field.doc);
        let _ = writeln!(
            out,
            "    public let {}: {}",
            swift_name(&field.wire),
            swift_field(field)?.0
        );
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
        let _ = writeln!(
            out,
            "        self.{} = {}",
            swift_member(&field.wire),
            swift_name(&field.wire)
        );
    }
    let _ = writeln!(out, "    }}");
    if !fields.is_empty() {
        let _ = writeln!(out);
        let wires: Vec<&str> = fields.iter().map(|f| f.wire.as_str()).collect();
        swift_coding_keys(out, &wires);
        let _ = writeln!(out);
        let _ = writeln!(out, "    public init(from decoder: Decoder) throws {{");
        let _ = writeln!(
            out,
            "        let c = try decoder.container(keyedBy: CodingKeys.self)"
        );
        for field in fields {
            let _ = writeln!(
                out,
                "        self.{} = {}",
                swift_member(&field.wire),
                swift_decode_expr(field)?
            );
        }
        let _ = writeln!(out, "    }}\n");
        let _ = writeln!(out, "    public func encode(to encoder: Encoder) throws {{");
        let _ = writeln!(
            out,
            "        var c = encoder.container(keyedBy: CodingKeys.self)"
        );
        for field in fields {
            let value = format!("self.{}", swift_member(&field.wire));
            let _ = writeln!(out, "        {}", swift_encode_stmt(field, &value)?);
        }
        let _ = writeln!(out, "    }}");
    }
    let _ = writeln!(out, "}}\n");
    Ok(())
}
