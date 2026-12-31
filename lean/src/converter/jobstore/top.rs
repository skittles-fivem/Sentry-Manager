//! A job's own fields (all but its config and its clips). Every change of the job makes a new
//! manifest and leaves the one before as it was: the fields are shared between them, and a change of
//! clips alone, which most are, copies none of them and does not put them into words again. Only the
//! revision, which every change raises, is kept beside them.

use serde_json::{Map, Value};
use std::sync::{Arc, OnceLock};

const REVISION: &str = "revision";

/// Fields as `normalize_top` reads them.
pub trait Fields {
    fn get(&self, key: &str) -> Option<&Value>;
    fn each<'a>(&'a self, f: &mut dyn FnMut(&'a str, &'a Value));
}

impl Fields for Map<String, Value> {
    fn get(&self, key: &str) -> Option<&Value> {
        Map::get(self, key)
    }
    fn each<'a>(&'a self, f: &mut dyn FnMut(&'a str, &'a Value)) {
        self.iter().for_each(|(k, v)| f(k, v));
    }
}

#[derive(Clone, Debug)]
pub struct Top {
    /// (its revision is the one it was made with)
    fields: Arc<Map<String, Value>>,
    revision: Value,
    /// the fields as JSON, around the revision
    json: Arc<OnceLock<(String, String)>>,
}

impl From<Map<String, Value>> for Top {
    fn from(m: Map<String, Value>) -> Top {
        Top { revision: m.get(REVISION).cloned().unwrap_or(Value::Null), fields: Arc::new(m), json: Default::default() }
    }
}

impl Top {
    pub fn get(&self, key: &str) -> Option<&Value> {
        if key == REVISION { self.fields.contains_key(REVISION).then_some(&self.revision) } else { self.fields.get(key) }
    }
    pub fn iter(&self) -> impl Iterator<Item = (&String, &Value)> {
        self.fields.iter().map(|(k, v)| (k, if k == REVISION { &self.revision } else { v }))
    }
    pub fn len(&self) -> usize {
        self.fields.len()
    }
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty()
    }
    /// A copy as a map.
    pub fn to_map(&self) -> Map<String, Value> {
        self.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
    }
    pub fn insert(&mut self, key: &str, v: Value) {
        if key == REVISION {
            self.revision = v.clone();
        }
        Arc::make_mut(&mut self.fields).insert(key.into(), v);
        self.json = Default::default();
    }
    /// The same fields, one revision on.
    pub fn at(&self, revision: Value) -> Top {
        Top { revision, ..self.clone() }
    }
    /// JSON.stringify of the fields up to and with the revision, and from after it to the closing
    /// brace; `between` is written there (the config, which follows it).
    pub fn json_around(&self, out: &mut Vec<u8>, between: &mut dyn FnMut(&mut Vec<u8>)) {
        let (before, after) = self.json.get_or_init(|| {
            let (mut before, mut after) = (b"{".to_vec(), vec![]);
            let mut seen = false;
            for (n, (k, v)) in self.fields.iter().enumerate() {
                let to = if seen { &mut after } else { &mut before };
                if n > 0 {
                    to.push(b',');
                }
                put(to, k);
                to.push(b':');
                if k == REVISION {
                    seen = true;
                } else {
                    put(to, v);
                }
            }
            after.push(b'}');
            let text = |b: Vec<u8>| String::from_utf8(b).expect("JSON is text");
            (text(before), text(after))
        });
        out.extend_from_slice(before.as_bytes());
        put(out, &self.revision);
        between(out);
        out.extend_from_slice(after.as_bytes());
    }
}

/// JSON.stringify(v), at the end of `out`
pub fn put<T: serde::Serialize + ?Sized>(out: &mut Vec<u8>, v: &T) {
    serde_json::to_writer(out, v).expect("a value is written to memory");
}

/// The fields of a job with a change's over them, and the revision after it (nothing is copied).
pub struct Changed<'a> {
    pub of: &'a Top,
    pub by: &'a Map<String, Value>,
    pub revision: Value,
}

impl Fields for Changed<'_> {
    fn get(&self, key: &str) -> Option<&Value> {
        if key == REVISION {
            return Some(&self.revision);
        }
        self.by.get(key).or_else(|| self.of.get(key))
    }
    fn each<'a>(&'a self, f: &mut dyn FnMut(&'a str, &'a Value)) {
        for (k, v) in self.of.iter() {
            if k != REVISION && !self.by.contains_key(k) {
                f(k, v);
            }
        }
        f(REVISION, &self.revision);
        self.by.iter().filter(|(k, _)| *k != REVISION).for_each(|(k, v)| f(k, v));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map(v: Value) -> Map<String, Value> {
        v.as_object().unwrap().clone()
    }

    fn text(t: &Top) -> String {
        let mut out = vec![];
        t.json_around(&mut out, &mut |out| out.extend_from_slice(b",\"config\":{}"));
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn a_new_revision_shares_the_fields_and_reads_as_a_copy_would() {
        let a = Top::from(map(json!({ "id": "a\"b", "revision": 4, "counters": { "files": 2 }, "summary": null })));
        assert_eq!(text(&a), r#"{"id":"a\"b","revision":4,"config":{},"counters":{"files":2},"summary":null}"#);
        let b = a.at(json!(5));
        assert!(Arc::ptr_eq(&a.fields, &b.fields) && Arc::ptr_eq(&a.json, &b.json));
        assert_eq!((a.get("revision"), b.get("revision")), (Some(&json!(4)), Some(&json!(5))));
        assert_eq!(b.to_map(), map(json!({ "id": "a\"b", "revision": 5, "counters": { "files": 2 }, "summary": null })));
        assert_eq!(text(&b), text(&a).replace(":4,", ":5,"));
        // a field changed in one is not in the other
        let mut c = b.clone();
        c.insert("summary", json!(1));
        c.insert("revision", json!(9));
        assert_eq!(text(&c), r#"{"id":"a\"b","revision":9,"config":{},"counters":{"files":2},"summary":1}"#);
        assert_eq!(b.get("summary"), Some(&Value::Null));
        assert!(text(&b).ends_with(r#""summary":null}"#));
        // a change over it
        let by = map(json!({ "summary": { "x": 1 }, "failure": null, "revision": 77 }));
        let over = Changed { of: &b, by: &by, revision: json!(6) };
        let mut seen = Map::new();
        over.each(&mut |k, v| assert!(seen.insert(k.to_string(), v.clone()).is_none(), "{k} twice"));
        assert_eq!(seen, map(json!({ "id": "a\"b", "counters": { "files": 2 }, "revision": 6, "summary": { "x": 1 }, "failure": null })));
        assert!(seen.iter().all(|(k, v)| Fields::get(&over, k) == Some(v)) && Fields::get(&over, "other").is_none());
    }
}
