//! Reads the contract registry's JSON Schemas into normalized [`Def`] and [`Ty`] values.

use super::{Def, Field, Ty, Variant};
use crate::relay::protocol::Topic;
use schemars::generate::{SchemaGenerator, SchemaSettings};
use serde_json::{Map, Value};

pub(super) fn generator(serialize: bool) -> SchemaGenerator {
    let settings = SchemaSettings::draft2020_12();
    let settings = if serialize {
        settings.for_serialize()
    } else {
        settings.for_deserialize()
    };
    settings.into_generator()
}

pub(super) fn ensure(ok: bool, message: impl FnOnce() -> String) -> Result<(), String> {
    if ok {
        Ok(())
    } else {
        Err(message())
    }
}

pub(super) fn topic_name(topic: Topic) -> String {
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

pub(super) fn ty(schema: &Value) -> Result<Ty, String> {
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

pub(super) fn def(name: &str, schema: &Value) -> Result<Def, String> {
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
