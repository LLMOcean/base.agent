//! JSON Schema helpers for tools and structured output.

use schemars::JsonSchema;
use serde_json::{Map, Value};

/// Schema of `T` as a plain JSON object schema (no `$schema`/`title` noise), for tool inputs.
pub fn of<T: JsonSchema>() -> Value {
    let mut schema = schemars::schema_for!(T).to_value();
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("$schema");
        obj.remove("title");
    }
    schema
}

/// Keywords structured output rejects (Claude JSON outputs and OpenAI strict mode). Serde still
/// enforces what the Rust type can express when the answer is parsed.
const UNSUPPORTED: &[&str] = &[
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "pattern",
    "maxItems",
    "uniqueItems",
    "minProperties",
    "maxProperties",
    "default",
];

const FORMATS: &[&str] = &[
    "date-time",
    "time",
    "date",
    "duration",
    "email",
    "hostname",
    "uri",
    "ipv4",
    "ipv6",
    "uuid",
];

/// Rewrite `schema` for structured output: every object gets `additionalProperties: false` and
/// all its properties `required` (optional fields stay nullable), `oneOf` becomes `anyOf`, and
/// unsupported keywords and formats are dropped.
pub fn structured(mut schema: Value) -> Value {
    if let Some(obj) = schema.as_object_mut() {
        obj.remove("$schema");
    }
    rewrite(&mut schema);
    schema
}

fn rewrite(v: &mut Value) {
    match v {
        Value::Array(items) => items.iter_mut().for_each(rewrite),
        Value::Object(obj) => {
            for k in UNSUPPORTED {
                obj.remove(*k);
            }
            if obj
                .get("minItems")
                .and_then(Value::as_u64)
                .is_some_and(|n| n > 1)
            {
                obj.remove("minItems");
            }
            if obj
                .get("format")
                .and_then(Value::as_str)
                .is_some_and(|f| !FORMATS.contains(&f))
            {
                obj.remove("format");
            }
            if let Some(one_of) = obj.remove("oneOf") {
                obj.insert("anyOf".into(), one_of);
            }
            let is_object =
                obj.get("type").is_some_and(|t| t == "object") || obj.contains_key("properties");
            if is_object {
                let keys: Vec<Value> = obj
                    .get("properties")
                    .and_then(Value::as_object)
                    .map(|p| p.keys().cloned().map(Value::String).collect())
                    .unwrap_or_default();
                obj.insert("required".into(), Value::Array(keys));
                obj.insert("additionalProperties".into(), Value::Bool(false));
                obj.entry("properties")
                    .or_insert_with(|| Value::Object(Map::new()));
            }
            for (key, child) in obj.iter_mut() {
                match key.as_str() {
                    "required" | "enum" | "const" => {}
                    // Maps of name → schema: the names are data, not keywords.
                    k if SCHEMA_MAPS.contains(&k) => {
                        if let Some(map) = child.as_object_mut() {
                            map.values_mut().for_each(rewrite);
                        }
                    }
                    _ => rewrite(child),
                }
            }
        }
        _ => {}
    }
}

/// Keywords whose value maps names to schemas.
const SCHEMA_MAPS: &[&str] = &["properties", "$defs", "definitions", "patternProperties"];

/// Whether `schema` already meets OpenAI strict-mode rules (every object closed, every
/// property required), so tools can be sent with `strict: true` unchanged.
pub fn is_strict(schema: &Value) -> bool {
    fn check(v: &Value) -> bool {
        match v {
            Value::Array(items) => items.iter().all(check),
            Value::Object(obj) => {
                if let Some(props) = obj.get("properties").and_then(Value::as_object) {
                    let required: Vec<&str> = obj
                        .get("required")
                        .and_then(Value::as_array)
                        .map(|r| r.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();
                    if obj.get("additionalProperties") != Some(&Value::Bool(false))
                        || !props.keys().all(|k| required.contains(&k.as_str()))
                    {
                        return false;
                    }
                }
                obj.iter().all(|(k, child)| match k.as_str() {
                    "required" | "enum" | "const" => true,
                    k if SCHEMA_MAPS.contains(&k) => {
                        child.as_object().is_none_or(|m| m.values().all(check))
                    }
                    _ => check(child),
                })
            }
            _ => true,
        }
    }
    schema.get("properties").is_some() && check(schema)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Deserialize, JsonSchema)]
    #[allow(dead_code)]
    struct Order {
        /// The order ID.
        id: String,
        quantity: u32,
        note: Option<String>,
        lines: Vec<Line>,
    }

    #[derive(Deserialize, JsonSchema)]
    #[allow(dead_code)]
    struct Line {
        sku: String,
    }

    #[test]
    fn tool_schema_is_a_plain_object_schema() {
        let s = of::<Order>();
        assert_eq!(s["type"], "object");
        assert!(s.get("$schema").is_none() && s.get("title").is_none());
        assert_eq!(s["properties"]["id"]["description"], "The order ID.");
        assert!(!is_strict(&s), "schemars output is not closed by default");
    }

    #[test]
    fn structured_closes_objects_and_drops_unsupported_keywords() {
        let s = structured(of::<Order>());
        assert_eq!(s["additionalProperties"], false);
        assert_eq!(s["required"], json!(["id", "quantity", "note", "lines"]));
        let qty = &s["properties"]["quantity"];
        assert!(
            qty.get("minimum").is_none() && qty.get("format").is_none(),
            "{qty}"
        );
        let line = &s["$defs"]["Line"];
        assert_eq!(line["additionalProperties"], false);
        assert!(is_strict(&s));
    }

    #[test]
    fn property_names_are_not_mistaken_for_keywords() {
        let s = structured(json!({
            "type": "object",
            "properties": {"default": {"type": "string"}, "pattern": {"type": "string"}}
        }));
        assert_eq!(s["required"], json!(["default", "pattern"]));
        assert_eq!(s["properties"]["default"], json!({"type": "string"}));
    }

    #[test]
    fn enum_and_required_values_are_not_rewritten() {
        let s = structured(json!({
            "type": "object",
            "properties": {"label": {"type": "string", "enum": ["a", "b"]}},
            "oneOf": [{"type": "object", "properties": {}}]
        }));
        assert_eq!(s["properties"]["label"]["enum"], json!(["a", "b"]));
        assert!(s.get("oneOf").is_none() && s["anyOf"].is_array());
    }
}
