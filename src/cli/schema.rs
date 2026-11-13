//! Minimal JSON Schema validation for `run --json-schema`.
//!
//! Supports the subset commonly used for agent output contracts: type,
//! properties, required, additionalProperties, items, enum, const, numeric
//! bounds, and string/array length.

use anyhow::{Context, Result};
use serde_json::Value;
use std::path::Path;

pub fn load(spec: &str) -> Result<Value> {
    let path = Path::new(spec);
    let text = if path.is_file() {
        std::fs::read_to_string(path)
            .with_context(|| format!("cannot read schema {}", path.display()))?
    } else {
        spec.to_string()
    };
    serde_json::from_str(&text).context("invalid JSON schema")
}

pub fn validate(instance: &Value, schema: &Value) -> Vec<String> {
    let mut errors = Vec::new();
    validate_at(instance, schema, "$", &mut errors);
    errors
}

fn validate_at(instance: &Value, schema: &Value, path: &str, errors: &mut Vec<String>) {
    if schema.get("const").is_some_and(|value| value != instance) {
        errors.push(format!("{path}: value does not equal const"));
    }
    if let Some(values) = schema.get("enum").and_then(Value::as_array)
        && !values.contains(instance)
    {
        errors.push(format!(
            "{path}: value is not one of the allowed enum values"
        ));
    }
    if let Some(kind) = schema.get("type") {
        let kinds: Vec<&str> = match kind {
            Value::String(kind) => vec![kind.as_str()],
            Value::Array(kinds) => kinds.iter().filter_map(Value::as_str).collect(),
            _ => Vec::new(),
        };
        if !kinds.is_empty() && !kinds.iter().any(|kind| type_matches(instance, kind)) {
            errors.push(format!(
                "{path}: expected type {}, got {}",
                kinds.join("|"),
                type_name(instance)
            ));
            return;
        }
    }
    if let Some(object) = instance.as_object() {
        if let Some(required) = schema.get("required").and_then(Value::as_array) {
            for key in required.iter().filter_map(Value::as_str) {
                if !object.contains_key(key) {
                    errors.push(format!("{path}: missing required property '{key}'"));
                }
            }
        }
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (key, subschema) in properties {
                if let Some(value) = object.get(key) {
                    validate_at(value, subschema, &format!("{path}.{key}"), errors);
                }
            }
            if schema.get("additionalProperties").and_then(Value::as_bool) == Some(false) {
                for key in object.keys() {
                    if !properties.contains_key(key) {
                        errors.push(format!("{path}: unexpected property '{key}'"));
                    }
                }
            }
        }
    }
    if let Some(array) = instance.as_array() {
        if let Some(items) = schema.get("items") {
            for (index, item) in array.iter().enumerate() {
                validate_at(item, items, &format!("{path}[{index}]"), errors);
            }
        }
        if let Some(min) = schema.get("minItems").and_then(Value::as_u64)
            && (array.len() as u64) < min
        {
            errors.push(format!("{path}: expected at least {min} items"));
        }
        if let Some(max) = schema.get("maxItems").and_then(Value::as_u64)
            && (array.len() as u64) > max
        {
            errors.push(format!("{path}: expected at most {max} items"));
        }
    }
    if let Some(text) = instance.as_str() {
        if let Some(min) = schema.get("minLength").and_then(Value::as_u64)
            && (text.chars().count() as u64) < min
        {
            errors.push(format!("{path}: expected at least {min} characters"));
        }
        if let Some(max) = schema.get("maxLength").and_then(Value::as_u64)
            && (text.chars().count() as u64) > max
        {
            errors.push(format!("{path}: expected at most {max} characters"));
        }
    }
    if let Some(number) = instance.as_f64() {
        if let Some(min) = schema.get("minimum").and_then(Value::as_f64)
            && number < min
        {
            errors.push(format!("{path}: value is below minimum {min}"));
        }
        if let Some(max) = schema.get("maximum").and_then(Value::as_f64)
            && number > max
        {
            errors.push(format!("{path}: value is above maximum {max}"));
        }
    }
}

fn type_matches(instance: &Value, kind: &str) -> bool {
    match kind {
        "object" => instance.is_object(),
        "array" => instance.is_array(),
        "string" => instance.is_string(),
        "number" => instance.is_number(),
        "integer" => instance.as_i64().is_some() || instance.as_u64().is_some(),
        "boolean" => instance.is_boolean(),
        "null" => instance.is_null(),
        _ => true,
    }
}

fn type_name(instance: &Value) -> &'static str {
    match instance {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

/// Extract a JSON object from a possibly fenced model answer.
pub fn extract_json(text: &str) -> Result<Value> {
    if let Ok(value) = serde_json::from_str(text) {
        return Ok(value);
    }
    if let Some(start) = text.find("```")
        && let Some(end) = text[start + 3..].find("```")
    {
        let block = &text[start + 3..start + 3 + end];
        let block = block
            .strip_prefix("json")
            .or_else(|| block.strip_prefix("JSON"))
            .unwrap_or(block)
            .trim();
        if let Ok(value) = serde_json::from_str(block) {
            return Ok(value);
        }
    }
    let start = text.find('{');
    let end = text.rfind('}');
    if let (Some(start), Some(end)) = (start, end)
        && start < end
        && let Ok(value) = serde_json::from_str(&text[start..=end])
    {
        return Ok(value);
    }
    anyhow::bail!("final answer is not valid JSON")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_types_required_and_enums() {
        let schema = json!({
            "type": "object",
            "required": ["status", "count"],
            "properties": {
                "status": {"type": "string", "enum": ["ok", "fail"]},
                "count": {"type": "integer", "minimum": 1}
            },
            "additionalProperties": false
        });
        assert!(validate(&json!({"status":"ok","count":2}), &schema).is_empty());
        let errors = validate(&json!({"status":"maybe","count":0,"extra":true}), &schema);
        assert!(errors.iter().any(|error| error.contains("enum")));
        assert!(errors.iter().any(|error| error.contains("minimum")));
        assert!(
            errors
                .iter()
                .any(|error| error.contains("unexpected property"))
        );
    }

    #[test]
    fn extracts_fenced_json() {
        let value = extract_json("Here:\n```json\n{\"ok\":true}\n```").unwrap();
        assert_eq!(value["ok"], true);
    }
}
