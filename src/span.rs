// A finished span, and its two encodings: a readable JSONL line, and an OTLP/JSON span.
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::{Map, Value, json};

#[derive(Debug, Clone)]
pub struct Span {
    /// `service.name`: the agent, as it names itself in `initialize`.
    pub service: String,
    pub trace_id: String,
    pub span_id: String,
    pub parent_id: Option<String>,
    pub name: &'static str,
    /// Unix time, nanoseconds.
    pub start: u64,
    pub end: u64,
    pub attributes: Map<String, Value>,
    pub events: Vec<(&'static str, u64)>,
    pub error: bool,
}

impl Span {
    pub fn to_jsonl(&self) -> Value {
        json!({
            "service": self.service,
            "traceId": self.trace_id,
            "spanId": self.span_id,
            "parentSpanId": self.parent_id,
            "name": self.name,
            "startTimeUnixNano": self.start.to_string(),
            "durationMs": self.end.saturating_sub(self.start) as f64 / 1e6,
            "attributes": self.attributes,
            "events": self.events.iter().map(|(name, t)| json!({ "name": name, "timeUnixNano": t.to_string() })).collect::<Vec<_>>(),
            "error": self.error,
        })
    }

    pub fn to_otlp(&self) -> Value {
        let mut span = json!({
            "traceId": self.trace_id,
            "spanId": self.span_id,
            "name": self.name,
            "kind": 1, // internal
            "startTimeUnixNano": self.start.to_string(),
            "endTimeUnixNano": self.end.to_string(),
            "attributes": key_values(&self.attributes),
            "events": self.events.iter().map(|(name, t)| json!({ "name": name, "timeUnixNano": t.to_string() })).collect::<Vec<_>>(),
            "status": { "code": if self.error { 2 } else { 0 } },
        });
        if let Some(parent) = &self.parent_id {
            span["parentSpanId"] = json!(parent);
        }
        span
    }
}

/// OTLP attributes: a list of typed key-values.
pub fn key_values(attributes: &Map<String, Value>) -> Vec<Value> {
    attributes
        .iter()
        .filter_map(|(key, value)| {
            let value = match value {
                Value::String(s) => json!({ "stringValue": s }),
                Value::Bool(b) => json!({ "boolValue": b }),
                Value::Number(n) if n.is_i64() || n.is_u64() => {
                    json!({ "intValue": n.to_string() })
                }
                Value::Number(n) => json!({ "doubleValue": n.as_f64() }),
                _ => return None,
            };
            Some(json!({ "key": key, "value": value }))
        })
        .collect()
}

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64)
}

/// A random id of `bytes` bytes, in hex. Not cryptographic: unique enough for trace ids.
pub fn random_id(bytes: usize) -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut out = String::with_capacity(bytes * 2);
    while out.len() < bytes * 2 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        hasher.write_u64(now());
        out.push_str(&format!("{:016x}", hasher.finish()));
    }
    out.truncate(bytes * 2);
    out
}
