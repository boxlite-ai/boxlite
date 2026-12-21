use super::{ApiError, BAD_REQUEST};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

// Match the existing JS replay policy's UTF-16 key order and JSON number spelling.
fn stable(value: &Value, output: &mut String) -> Result<(), ApiError> {
    match value {
        Value::Array(items) => {
            output.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    output.push(',');
                }
                stable(item, output)?;
            }
            output.push(']');
        }
        Value::Object(object) => {
            let mut entries = object.iter().collect::<Vec<_>>();
            entries.sort_by(|a, b| a.0.encode_utf16().cmp(b.0.encode_utf16()));
            output.push('{');
            for (i, (key, value)) in entries.into_iter().enumerate() {
                if i > 0 {
                    output.push(',');
                }
                output.push_str(&serde_json::to_string(key).map_err(|_| BAD_REQUEST)?);
                output.push(':');
                stable(value, output)?;
            }
            output.push('}');
        }
        Value::Number(n) => {
            let number = n.as_f64().ok_or(BAD_REQUEST)?;
            if number == 0.0 {
                output.push('0');
            } else if (1e-6..1e21).contains(&number.abs()) {
                output.push_str(&number.to_string());
            } else {
                let mut text = format!("{number:e}");
                if number.abs() >= 1e21 {
                    text = text.replace('e', "e+");
                }
                output.push_str(&text);
            }
        }
        _ => output.push_str(&value.to_string()),
    }
    Ok(())
}

pub(super) fn fingerprint(query: &str, body: &Value) -> Result<String, ApiError> {
    let mut params = Map::new();
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        let next = Value::String(value.into_owned());
        let existing = params.entry(key.into_owned()).or_insert(Value::Null);
        match existing {
            Value::Null => *existing = next,
            Value::Array(items) => items.push(next),
            _ => *existing = Value::Array(vec![existing.take(), next]),
        }
    }
    let mut text = String::from("[\"POST\",{},");
    stable(&Value::Object(params), &mut text)?;
    text.push(',');
    stable(body, &mut text)?;
    text.push(']');
    Ok(format!("v2:{:x}", Sha256::digest(text)))
}
