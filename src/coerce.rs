//! Turn `--arg key=value` strings into typed JSON using a tool's `inputSchema`.

use anyhow::{Context, Result, bail};
use serde_json::{Map, Number, Value};
use std::collections::HashSet;

/// Collect the JSON-Schema type names that apply to a (sub)schema.
/// Handles `"type": "x"`, `"type": ["x", "null"]` and `anyOf` / `oneOf`.
fn schema_types(schema: &Value) -> Vec<String> {
    let mut out = Vec::new();
    match schema.get("type") {
        Some(Value::String(t)) => out.push(t.clone()),
        Some(Value::Array(ts)) => {
            out.extend(ts.iter().filter_map(|t| t.as_str().map(String::from)))
        }
        _ => {}
    }
    if out.is_empty() {
        for key in ["anyOf", "oneOf"] {
            if let Some(Value::Array(subs)) = schema.get(key) {
                for s in subs {
                    for t in schema_types(s) {
                        if !out.contains(&t) {
                            out.push(t);
                        }
                    }
                }
            }
        }
    }
    out
}

/// Best-effort conversion when no schema information is available:
/// numbers, booleans, `null` and JSON objects/arrays are decoded, anything else stays a string.
fn guess(raw: &str) -> Value {
    let t = raw.trim();
    if matches!(t, "true" | "false" | "null") || t.starts_with('{') || t.starts_with('[') {
        if let Ok(v) = serde_json::from_str::<Value>(t) {
            return v;
        }
    }
    if let Ok(i) = t.parse::<i64>() {
        return Value::from(i);
    }
    if t.contains(|c: char| c.is_ascii_digit()) {
        if let Ok(f) = t.parse::<f64>() {
            if let Some(n) = Number::from_f64(f) {
                return Value::Number(n);
            }
        }
    }
    Value::String(raw.to_string())
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" | "yes" | "y" | "on" | "1" => Some(true),
        "false" | "no" | "n" | "off" | "0" => Some(false),
        _ => None,
    }
}

/// Coerce one raw string according to `schema`.
pub fn coerce_value(schema: &Value, raw: &str) -> Result<Value> {
    // Enums: match against the allowed values' textual form.
    if let Some(Value::Array(allowed)) = schema.get("enum") {
        for v in allowed {
            let matches = match v {
                Value::String(s) => s == raw,
                other => serde_json::from_str::<Value>(raw.trim()).ok().as_ref() == Some(other),
            };
            if matches {
                return Ok(v.clone());
            }
        }
        let list: Vec<String> = allowed
            .iter()
            .map(|v| {
                v.as_str()
                    .map(String::from)
                    .unwrap_or_else(|| v.to_string())
            })
            .collect();
        bail!("'{raw}' is not one of: {}", list.join(", "));
    }

    let types = schema_types(schema);
    if types.is_empty() {
        return Ok(guess(raw));
    }
    if types.iter().any(|t| t == "null") && raw.trim() == "null" {
        return Ok(Value::Null);
    }
    // Try the most specific types first, string last.
    for wanted in ["integer", "number", "boolean", "array", "object", "string"] {
        if !types.iter().any(|t| t == wanted) {
            continue;
        }
        match wanted {
            "integer" => {
                if let Ok(i) = raw.trim().parse::<i64>() {
                    return Ok(Value::from(i));
                }
                if let Ok(u) = raw.trim().parse::<u64>() {
                    return Ok(Value::from(u));
                }
            }
            "number" => {
                if let Ok(i) = raw.trim().parse::<i64>() {
                    return Ok(Value::from(i));
                }
                if let Ok(f) = raw.trim().parse::<f64>() {
                    if let Some(n) = Number::from_f64(f) {
                        return Ok(Value::Number(n));
                    }
                }
            }
            "boolean" => {
                if let Some(b) = parse_bool(raw) {
                    return Ok(Value::Bool(b));
                }
            }
            "array" => {
                if let Ok(v) = coerce_array(schema, raw) {
                    return Ok(v);
                }
            }
            "object" => {
                if let Ok(v @ Value::Object(_)) = serde_json::from_str::<Value>(raw) {
                    return Ok(v);
                }
            }
            "string" => return Ok(Value::String(raw.to_string())),
            _ => unreachable!(),
        }
    }
    bail!("cannot convert '{raw}' to {}", types.join("|"))
}

fn coerce_array(schema: &Value, raw: &str) -> Result<Value> {
    let t = raw.trim();
    if t.starts_with('[') {
        let v: Value = serde_json::from_str(t).context("invalid JSON array")?;
        return Ok(v);
    }
    if t.is_empty() {
        return Ok(Value::Array(vec![]));
    }
    let items = schema.get("items").cloned().unwrap_or(Value::Null);
    let parts = t
        .split(',')
        .map(|p| coerce_value(&items, p.trim()))
        .collect::<Result<Vec<_>>>()?;
    Ok(Value::Array(parts))
}

fn is_array_schema(schema: &Value) -> bool {
    schema_types(schema).iter().any(|t| t == "array")
}

/// Build the `arguments` object for `tools/call` from `--json-args` and repeated `--arg key=value`.
/// `--arg` wins over `--json-args`. A repeated `--arg` for an array property appends.
pub fn build_arguments(
    input_schema: &Value,
    json_args: Option<&str>,
    kv_args: &[String],
) -> Result<Map<String, Value>> {
    let mut args = match json_args {
        Some(s) => {
            match serde_json::from_str::<Value>(s).context("--json-args is not valid JSON")? {
                Value::Object(m) => m,
                _ => bail!("--json-args must be a JSON object"),
            }
        }
        None => Map::new(),
    };
    let props = input_schema.get("properties").and_then(Value::as_object);
    let mut seen: HashSet<String> = HashSet::new();

    for kv in kv_args {
        let (key, raw) = kv
            .split_once('=')
            .with_context(|| format!("--arg '{kv}' must look like key=value"))?;
        let key = key.trim();
        if key.is_empty() {
            bail!("--arg '{kv}' has an empty key");
        }
        let prop_schema = props.and_then(|p| p.get(key));
        if prop_schema.is_none() {
            if let Some(p) = props {
                if input_schema.get("additionalProperties") == Some(&Value::Bool(false)) {
                    let known: Vec<&str> = p.keys().map(String::as_str).collect();
                    bail!("unknown argument '{key}' (known: {})", known.join(", "));
                }
            }
        }
        let schema = prop_schema.cloned().unwrap_or(Value::Null);
        let value = coerce_value(&schema, raw).with_context(|| format!("argument '{key}'"))?;

        if is_array_schema(&schema) && seen.contains(key) {
            if let Some(Value::Array(existing)) = args.get_mut(key) {
                match value {
                    Value::Array(more) => existing.extend(more),
                    other => existing.push(other),
                }
                continue;
            }
        }
        // A single --arg for an array property replaces any --json-args value.
        seen.insert(key.to_string());
        args.insert(key.to_string(), value);
    }

    if let Some(Value::Array(required)) = input_schema.get("required") {
        let missing: Vec<&str> = required
            .iter()
            .filter_map(Value::as_str)
            .filter(|k| !args.contains_key(*k))
            .collect();
        if !missing.is_empty() {
            bail!("missing required argument(s): {}", missing.join(", "));
        }
    }
    Ok(args)
}

/// One-line summary of a schema type for display, e.g. `integer`, `string[]`, `a|b`.
pub fn type_label(schema: &Value) -> String {
    if let Some(Value::Array(e)) = schema.get("enum") {
        let vals: Vec<String> = e
            .iter()
            .map(|v| {
                v.as_str()
                    .map(String::from)
                    .unwrap_or_else(|| v.to_string())
            })
            .collect();
        return vals.join("|");
    }
    let types = schema_types(schema);
    if types.is_empty() {
        return "any".into();
    }
    types
        .iter()
        .map(|t| {
            if t == "array" {
                let inner = schema
                    .get("items")
                    .map(type_label)
                    .unwrap_or_else(|| "any".into());
                format!("{inner}[]")
            } else {
                t.clone()
            }
        })
        .collect::<Vec<_>>()
        .join("|")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": {"type": "string"},
                "count": {"type": "integer"},
                "ratio": {"type": "number"},
                "flag": {"type": "boolean"},
                "tags": {"type": "array", "items": {"type": "string"}},
                "nums": {"type": "array", "items": {"type": "integer"}},
                "opts": {"type": "object"},
                "mode": {"enum": ["fast", "slow", 3]},
                "maybe": {"type": ["integer", "null"]},
                "either": {"anyOf": [{"type": "boolean"}, {"type": "string"}]}
            },
            "required": ["name"]
        })
    }

    fn kv(v: &[&str]) -> Vec<String> {
        v.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn coerces_scalars() {
        let a = build_arguments(
            &schema(),
            None,
            &kv(&["name=007", "count=42", "ratio=2.5", "flag=yes"]),
        )
        .unwrap();
        assert_eq!(a["name"], json!("007")); // stays a string
        assert_eq!(a["count"], json!(42));
        assert_eq!(a["ratio"], json!(2.5));
        assert_eq!(a["flag"], json!(true));
    }

    #[test]
    fn rejects_bad_numbers_and_bools() {
        assert!(build_arguments(&schema(), None, &kv(&["name=x", "count=abc"])).is_err());
        assert!(build_arguments(&schema(), None, &kv(&["name=x", "count=1.5"])).is_err());
        assert!(build_arguments(&schema(), None, &kv(&["name=x", "flag=maybe"])).is_err());
    }

    #[test]
    fn arrays_comma_json_and_repeat() {
        let a = build_arguments(
            &schema(),
            None,
            &kv(&["name=x", "tags=a, b,c", "nums=1,2,3"]),
        )
        .unwrap();
        assert_eq!(a["tags"], json!(["a", "b", "c"]));
        assert_eq!(a["nums"], json!([1, 2, 3]));

        let a = build_arguments(&schema(), None, &kv(&["name=x", "tags=a", "tags=b"])).unwrap();
        assert_eq!(a["tags"], json!(["a", "b"]));

        let a = build_arguments(&schema(), None, &kv(&["name=x", r#"tags=["a,b","c"]"#])).unwrap();
        assert_eq!(a["tags"], json!(["a,b", "c"]));

        assert!(build_arguments(&schema(), None, &kv(&["name=x", "nums=1,two"])).is_err());
    }

    #[test]
    fn objects_enums_and_unions() {
        let a = build_arguments(
            &schema(),
            None,
            &kv(&[
                "name=x",
                r#"opts={"a":1}"#,
                "mode=3",
                "maybe=null",
                "either=true",
            ]),
        )
        .unwrap();
        assert_eq!(a["opts"], json!({"a": 1}));
        assert_eq!(a["mode"], json!(3));
        assert_eq!(a["maybe"], Value::Null);
        assert_eq!(a["either"], json!(true));
        let a = build_arguments(
            &schema(),
            None,
            &kv(&["name=x", "mode=fast", "maybe=7", "either=hello"]),
        )
        .unwrap();
        assert_eq!(a["mode"], json!("fast"));
        assert_eq!(a["maybe"], json!(7));
        assert_eq!(a["either"], json!("hello"));
        assert!(build_arguments(&schema(), None, &kv(&["name=x", "mode=medium"])).is_err());
    }

    #[test]
    fn json_args_merge_and_override() {
        let a = build_arguments(
            &schema(),
            Some(r#"{"name":"from-json","count":1}"#),
            &kv(&["count=2"]),
        )
        .unwrap();
        assert_eq!(a["name"], json!("from-json"));
        assert_eq!(a["count"], json!(2));
        assert!(build_arguments(&schema(), Some("[1]"), &[]).is_err());
        assert!(build_arguments(&schema(), Some("{nope"), &[]).is_err());
    }

    #[test]
    fn required_and_unknown_keys() {
        let err = build_arguments(&schema(), None, &kv(&["count=1"])).unwrap_err();
        assert!(err.to_string().contains("name"));
        assert!(build_arguments(&schema(), None, &kv(&["novalue"])).is_err());

        let strict = json!({"type":"object","properties":{"a":{"type":"string"}},"additionalProperties":false});
        assert!(build_arguments(&strict, None, &kv(&["b=1"])).is_err());
        // Without additionalProperties:false unknown keys are passed through with a guess.
        let a = build_arguments(&schema(), None, &kv(&["name=x", "extra=5"])).unwrap();
        assert_eq!(a["extra"], json!(5));
    }

    #[test]
    fn value_may_contain_equals() {
        let a = build_arguments(&schema(), None, &kv(&["name=a=b=c"])).unwrap();
        assert_eq!(a["name"], json!("a=b=c"));
    }

    #[test]
    fn labels() {
        let s = schema();
        assert_eq!(type_label(&s["properties"]["tags"]), "string[]");
        assert_eq!(type_label(&s["properties"]["mode"]), "fast|slow|3");
        assert_eq!(type_label(&s["properties"]["maybe"]), "integer|null");
        assert_eq!(type_label(&json!({})), "any");
    }
}
