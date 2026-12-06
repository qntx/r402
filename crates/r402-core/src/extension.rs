//! The extension model and its merge rule.
//!
//! Servers declare extensions in `PaymentRequired.extensions`; clients echo
//! them in `PaymentPayload.extensions` and must keep at least the info they
//! received, adding but never deleting or overwriting (core specification
//! §5.1.2). [`merge`] implements that rule: the server wins at every leaf,
//! the client may add keys, and arrays are combined only where the
//! extension declares the field additive. Core knows no extension by name.

use serde_json::{Map, Value};

use crate::wire::Extensions;

/// A protocol extension as core sees it: a key and its merge rule.
pub trait Extension: Send + Sync {
    /// The extension identifier, the key under `extensions`.
    fn key(&self) -> &str;

    /// Fields of the extension's `info` object (top level) whose arrays a
    /// client may extend: the merged value is the server's entries followed
    /// by the client's entries not already present.
    fn additive_fields(&self) -> &[&str] {
        &[]
    }
}

/// Merges a client's extension data into the server's declarations.
///
/// Every server leaf is kept unchanged; client keys absent on the server
/// are added at any depth; an array under `info.<field>` is extended with
/// the client's new entries only when the extension registered in
/// `registry` lists `<field>` as additive. Client entries for extensions
/// the server did not declare are added as they are.
#[must_use]
pub fn merge(server: &Extensions, client: &Extensions, registry: &[&dyn Extension]) -> Extensions {
    let mut merged = server.0.clone();
    for (key, client_value) in &client.0 {
        let additive = registry
            .iter()
            .find(|extension| extension.key() == key)
            .map_or(&[][..], |extension| extension.additive_fields());
        match merged.get_mut(key) {
            Some(Value::Object(server_value)) => {
                if let Value::Object(client_value) = client_value {
                    merge_object(server_value, client_value, additive, Level::Declaration);
                }
            }
            Some(_) => {}
            None => {
                merged.insert(key.clone(), client_value.clone());
            }
        }
    }
    Extensions(merged)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Level {
    Declaration,
    Info,
    Nested,
}

fn merge_object(
    server: &mut Map<String, Value>,
    client: &Map<String, Value>,
    additive: &[&str],
    level: Level,
) {
    for (field, client_value) in client {
        match (server.get_mut(field), client_value) {
            (None, _) => {
                server.insert(field.clone(), client_value.clone());
            }
            (Some(Value::Array(server_items)), Value::Array(client_items))
                if level == Level::Info && additive.contains(&field.as_str()) =>
            {
                append_new(server_items, client_items);
            }
            (Some(Value::Object(server_value)), Value::Object(client_value)) => {
                let next = if level == Level::Declaration && field == "info" {
                    Level::Info
                } else {
                    Level::Nested
                };
                merge_object(server_value, client_value, additive, next);
            }
            (Some(_), _) => {}
        }
    }
}

fn append_new(server: &mut Vec<Value>, client: &[Value]) {
    for item in client {
        if !server.contains(item) {
            server.push(item.clone());
        }
    }
}
