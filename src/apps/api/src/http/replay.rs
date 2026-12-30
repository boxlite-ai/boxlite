use super::{ApiError, BAD_REQUEST};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

pub(crate) fn operation_id(
    who: &crate::Identity,
    name: &str,
    key: Option<&str>,
) -> Result<String, ApiError> {
    if who.org_id.is_empty() || who.caller_id.is_empty() {
        return Err(BAD_REQUEST);
    }
    let Some(key) = key else {
        return Ok(uuid::Uuid::new_v4().to_string());
    };
    let mut hash = Sha256::new();
    for field in [who.org_id.as_str(), &who.caller_id, name, key] {
        hash.update((field.len() as u64).to_be_bytes());
        hash.update(field);
    }
    Ok(format!("{:x}", hash.finalize()))
}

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
    hash(None, query, body)
}

pub(crate) fn hash(box_id: Option<&str>, query: &str, body: &Value) -> Result<String, ApiError> {
    request_hash("POST", box_id, None, query, body)
}

pub(crate) fn request_hash(
    method: &str,
    box_id: Option<&str>,
    exec_id: Option<&str>,
    query: &str,
    body: &Value,
) -> Result<String, ApiError> {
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
    let mut text = format!("[\"{method}\",{{");
    if let Some(id) = box_id {
        text.push_str("\"boxId\":");
        text.push_str(&serde_json::to_string(id).map_err(|_| BAD_REQUEST)?);
        if let Some(exec_id) = exec_id {
            text.push_str(",\"execId\":");
            text.push_str(&serde_json::to_string(exec_id).map_err(|_| BAD_REQUEST)?);
        }
    }
    text.push_str("},");
    stable(&Value::Object(params), &mut text)?;
    text.push(',');
    stable(body, &mut text)?;
    text.push(']');
    Ok(format!("v2:{:x}", Sha256::digest(text)))
}
