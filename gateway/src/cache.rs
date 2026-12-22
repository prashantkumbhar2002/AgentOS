//! The result cache: answers a repeated tool call without asking the server.
//!
//! Only tools that the config gives a `cache_ttl_ms` are cached, and only
//! successful results.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde_json::Value;

/// The most results the cache holds. A proxy runs for a long time, so the
/// cache must not grow without limit.
pub const MAX_ENTRIES: usize = 1024;

/// The cache key for one call: the tool name and its arguments.
///
/// `serde_json` keeps object keys sorted, so `{"a":1,"b":2}` and `{"b":2,"a":1}`
/// give the same text and share one entry.
pub fn cache_key(tool: &str, arguments: &Value) -> String {
    // A tool name cannot hold a newline, so the two parts cannot run together.
    format!("{tool}\n{arguments}")
}

#[derive(Default)]
pub struct Cache {
    /// Each result with the time it stops being valid.
    entries: HashMap<String, (Instant, Value)>,
}

impl Cache {
    /// The cached result, if there is one that has not expired.
    pub fn get(&mut self, key: &str, now: Instant) -> Option<Value> {
        let (expires, result) = self.entries.get(key)?;
        if now < *expires {
            return Some(result.clone());
        }
        self.entries.remove(key);
        None
    }

    pub fn put(&mut self, key: String, result: Value, ttl: Duration, now: Instant) {
        if self.entries.len() >= MAX_ENTRIES && !self.entries.contains_key(&key) {
            self.entries.retain(|_, (expires, _)| now < *expires);
            if self.entries.len() >= MAX_ENTRIES {
                // Every entry is still live. Starting over is simpler than
                // tracking which entry is the oldest, and it only costs misses.
                self.entries.clear();
            }
        }
        self.entries.insert(key, (now + ttl, result));
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    #[test]
    fn key_ignores_argument_order() {
        let one: Value = serde_json::from_str(r#"{"a":1,"b":{"x":1,"y":2}}"#).unwrap();
        let two: Value = serde_json::from_str(r#"{"b":{"y":2,"x":1},"a":1}"#).unwrap();
        assert_eq!(cache_key("t", &one), cache_key("t", &two));
    }

    #[test]
    fn key_differs_by_tool_and_arguments() {
        let arguments = json!({"a": 1});
        assert_ne!(cache_key("t", &arguments), cache_key("u", &arguments));
        assert_ne!(cache_key("t", &arguments), cache_key("t", &json!({"a": 2})));
        assert_ne!(
            cache_key("t", &json!({"a": 1})),
            cache_key("t", &json!({"a": "1"}))
        );
    }

    #[test]
    fn returns_what_was_put() {
        let mut cache = Cache::default();
        let t0 = Instant::now();
        assert_eq!(cache.get("k", t0), None);
        cache.put("k".into(), json!({"content": []}), ms(100), t0);
        assert_eq!(cache.get("k", t0), Some(json!({"content": []})));
        assert_eq!(cache.get("other", t0), None);
    }

    #[test]
    fn entry_expires_at_ttl() {
        let mut cache = Cache::default();
        let t0 = Instant::now();
        cache.put("k".into(), json!(1), ms(100), t0);
        assert_eq!(cache.get("k", t0 + ms(99)), Some(json!(1)));
        assert_eq!(cache.get("k", t0 + ms(100)), None);
        // The expired entry is gone, not only hidden.
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn put_replaces_an_entry() {
        let mut cache = Cache::default();
        let t0 = Instant::now();
        cache.put("k".into(), json!(1), ms(100), t0);
        cache.put("k".into(), json!(2), ms(100), t0 + ms(50));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get("k", t0 + ms(120)), Some(json!(2)));
    }

    #[test]
    fn clears_when_full_of_live_entries() {
        let mut cache = Cache::default();
        let t0 = Instant::now();
        for index in 0..MAX_ENTRIES {
            cache.put(format!("k{index}"), json!(index), ms(1000), t0);
        }
        assert_eq!(cache.len(), MAX_ENTRIES);
        cache.put("new".into(), json!("x"), ms(1000), t0);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get("new", t0), Some(json!("x")));
    }

    #[test]
    fn drops_only_expired_entries_when_full() {
        let mut cache = Cache::default();
        let t0 = Instant::now();
        cache.put("live".into(), json!("keep"), ms(10_000), t0);
        for index in 1..MAX_ENTRIES {
            cache.put(format!("k{index}"), json!(index), ms(10), t0);
        }
        assert_eq!(cache.len(), MAX_ENTRIES);
        cache.put("new".into(), json!("x"), ms(1000), t0 + ms(20));
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.get("live", t0 + ms(20)), Some(json!("keep")));
    }
}
