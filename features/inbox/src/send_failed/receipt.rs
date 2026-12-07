//! Read the inbox BEFORE the exact message: delivery can move it between the two reads.
//! A page can omit old prompts, and a timeout/5xx is never proof of absence.

use opencode_kit::model::{Message, parse_message};
use opencode_kit::wire_error::WireError;
use serde_json::Value;

pub enum Receipt {
    /// Prompt is still in the server's inbox; carries the live inbox list just fetched.
    Admitted(Vec<Value>),
    Delivered(Box<Message>),
    Missing,
}

pub fn read(fetch: &dyn Fn(&str) -> Result<Value, WireError>, session: &str, id: &str) -> Result<Receipt, WireError> {
    let inbox = fetch(&format!("/api/session/{session}/inbox"))?;
    let items = inbox["data"].as_array().or_else(|| inbox.as_array()).ok_or("Invalid inbox response")?;
    if items.iter().any(|item| item["id"] == id) {
        return Ok(Receipt::Admitted(items.clone()));
    }
    match fetch(&format!("/api/session/{session}/message/{id}")) {
        Ok(value) => parse_message(&value["data"]).filter(|m| m.id() == id).map(|m| Receipt::Delivered(Box::new(m))).ok_or_else(|| "Invalid message receipt".into()),
        Err(error) if error.status() == Some(404) => Ok(Receipt::Missing),
        Err(error) => Err(error),
    }
}

/// Each prompt's receipt in turn, stopping at the first the server can't answer.
pub(super) fn read_receipts(fetch: &dyn Fn(&str) -> Result<serde_json::Value, WireError>, ask: Vec<(String, String)>) -> Vec<(String, Result<Receipt, WireError>)> {
    let mut results = Vec::new();
    for (session, id) in ask {
        let result = read(fetch, &session, &id);
        let unavailable = result.is_err();
        results.push((id, result));
        if unavailable {
            break;
        }
    }
    results
}
