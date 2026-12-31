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
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

mod schema;
mod swift;

use schema::{def, ensure, generator, topic_name, ty};
#[cfg(test)]
use swift::camel;
use swift::{
    swift_enum, swift_member, swift_name, swift_struct, swift_tagged, swift_type, SWIFT_JSON_VALUE,
    UNKNOWN,
};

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
                            format!("{name} reads differently as a {mode} than as a result")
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
        let _ = writeln!(
            out,
            "    /// The JSON-RPC notification every event travels under."
        );
        let _ = writeln!(out, "    public static let event = \"{EVENT_METHOD}\"");
        for method in &self.methods {
            let _ = writeln!(
                out,
                "    public static let {} = \"{}\"",
                swift_name(method.name),
                method.name
            );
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
        let _ = writeln!(
            out,
            "    public static func decode(topic: String, data: Data) -> CoreEvent? {{"
        );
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
        let _ = writeln!(
            out,
            "/// One typed call per method a pooled connection answers."
        );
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
                } => swift_enum(&mut out, name, doc, cases, fallback, contract.open(name)).unwrap(),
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
