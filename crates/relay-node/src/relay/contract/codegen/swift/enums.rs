//! Swift enum and tagged-enum rendering helpers for `CoreContract.swift`.

use super::super::schema::ensure;
use super::super::Variant;
use super::{
    camel, swift_coding_keys, swift_decode_expr, swift_doc, swift_encode_stmt, swift_field,
    swift_member, swift_name,
};
use std::collections::BTreeSet;
use std::fmt::Write;

/// The case a decoded enum without a named fallback reads an unknown value
/// as, keeping the value: a core of another version than the app (normal
/// mid-update) can send one, and the rest of its answer must still decode.
pub(in crate::relay::contract::codegen) const UNKNOWN: &str = "unknown";

pub(in crate::relay::contract::codegen) fn swift_enum(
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
    let _ = writeln!(
        out,
        "public enum {name}: String, Codable, CaseIterable, Hashable, Sendable {{"
    );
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
        let _ = writeln!(
            out,
            "    /// A value this build does not know reads as `{fallback}`."
        );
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
        cases
            .iter()
            .all(|(value, _)| swift_member(value) != UNKNOWN),
        || format!("{name}: a case named {UNKNOWN} must be its x-fallback"),
    )?;
    swift_doc(out, "", doc);
    let _ = writeln!(
        out,
        "public enum {name}: RawRepresentable, Codable, CaseIterable, Hashable, Sendable {{"
    );
    for (value, case_doc) in cases {
        swift_doc(out, "    ", case_doc);
        let _ = writeln!(out, "    case {}", swift_name(value));
    }
    let _ = writeln!(
        out,
        "    /// A value this build does not know, as the core sent it."
    );
    let _ = writeln!(out, "    case {UNKNOWN}(String)\n");
    let all: Vec<String> = cases
        .iter()
        .map(|(value, _)| format!(".{}", swift_member(value)))
        .collect();
    let _ = writeln!(
        out,
        "    public static let allCases: [{name}] = [{}]\n",
        all.join(", ")
    );
    let _ = writeln!(out, "    public init(rawValue: String) {{");
    let _ = writeln!(out, "        switch rawValue {{");
    for (value, _) in cases {
        let _ = writeln!(
            out,
            "        case \"{value}\": self = .{}",
            swift_member(value)
        );
    }
    let _ = writeln!(out, "        default: self = .{UNKNOWN}(rawValue)");
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "    }}\n");
    let _ = writeln!(out, "    public var rawValue: String {{");
    let _ = writeln!(out, "        switch self {{");
    for (value, _) in cases {
        let _ = writeln!(
            out,
            "        case .{}: return \"{value}\"",
            swift_member(value)
        );
    }
    let _ = writeln!(out, "        case .{UNKNOWN}(let value): return value");
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "    }}\n");
    let _ = writeln!(out, "    public init(from decoder: Decoder) throws {{");
    let _ = writeln!(
        out,
        "        self.init(rawValue: try decoder.singleValueContainer().decode(String.self))"
    );
    let _ = writeln!(out, "    }}\n");
    let _ = writeln!(out, "    public func encode(to encoder: Encoder) throws {{");
    let _ = writeln!(out, "        var c = encoder.singleValueContainer()");
    let _ = writeln!(out, "        try c.encode(rawValue)");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "}}\n");
    Ok(())
}

pub(in crate::relay::contract::codegen) fn swift_tagged(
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
        let _ = writeln!(
            out,
            "    /// A variant this build does not know, by the `{tag}` the core sent."
        );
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
    let _ = writeln!(
        out,
        "        let c = try decoder.container(keyedBy: CodingKeys.self)"
    );
    let _ = writeln!(
        out,
        "        switch try c.decode(String.self, forKey: .{tag_key}) {{"
    );
    for variant in variants {
        let case = swift_member(&variant.value);
        if variant.fields.is_empty() {
            let _ = writeln!(out, "        case \"{}\": self = .{case}", variant.value);
        } else {
            let values: Vec<String> = variant
                .fields
                .iter()
                .map(|f| {
                    Ok(format!(
                        "{}: {}",
                        swift_member(&f.wire),
                        swift_decode_expr(f)?
                    ))
                })
                .collect::<Result<Vec<_>, String>>()?;
            let _ = writeln!(
                out,
                "        case \"{}\": self = .{case}({})",
                variant.value,
                values.join(", ")
            );
        }
    }
    match fallback {
        Some(fallback) => {
            ensure(
                variants
                    .iter()
                    .any(|v| v.value == *fallback && v.fields.is_empty()),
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
    let _ = writeln!(
        out,
        "        var c = encoder.container(keyedBy: CodingKeys.self)"
    );
    let _ = writeln!(out, "        switch self {{");
    for variant in variants {
        let case = swift_member(&variant.value);
        if variant.fields.is_empty() {
            let _ = writeln!(
                out,
                "        case .{case}: try c.encode(\"{}\", forKey: .{tag_key})",
                variant.value
            );
        } else {
            let names: Vec<String> = variant
                .fields
                .iter()
                .map(|f| format!("let {}", swift_name(&f.wire)))
                .collect();
            let _ = writeln!(out, "        case .{case}({}):", names.join(", "));
            let _ = writeln!(
                out,
                "            try c.encode(\"{}\", forKey: .{tag_key})",
                variant.value
            );
            for field in &variant.fields {
                let _ = writeln!(
                    out,
                    "            {}",
                    swift_encode_stmt(field, &swift_name(&field.wire))?
                );
            }
        }
    }
    if open {
        let _ = writeln!(
            out,
            "        case .{UNKNOWN}(let value): try c.encode(value, forKey: .{tag_key})"
        );
    }
    let _ = writeln!(out, "        }}");
    let _ = writeln!(out, "    }}");
    let _ = writeln!(out, "}}\n");
    Ok(())
}
