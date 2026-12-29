// SPDX-License-Identifier: AGPL-3.0-only
//! Reading a job store this build did not write, or one that is damaged.
//!
//! The store is read as JSON first and then part by part, so one thing this
//! build cannot understand — a state a newer VoltGet added, a setting from a
//! later version, a record damaged on disk — costs that one thing and never
//! the rest. Nothing is dropped quietly: whatever could not be read is named
//! in the report, and the file as it was is kept beside the store before
//! VoltGet writes over it.

use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;

/// A field this build may put right when it cannot read it, and what it puts
/// there. Only fields where the replacement is safe: an unknown state read as
/// Paused is a download the user can resume or remove, never one that starts
/// by itself or claims to be finished.
pub type Repair = (&'static str, fn() -> Value);

/// Read `value` as a `T`, repairing or dropping what cannot be read.
///
/// Each failure is located (`serde_path_to_error`); a field listed in
/// `repairs` is replaced, any other is removed — which succeeds only when
/// the field is optional, so a record missing something it cannot do
/// without still fails. `Err` carries why, for the report.
pub fn record<T: DeserializeOwned>(mut value: Value, repairs: &[Repair], notes: &mut Vec<String>) -> Result<T, String> {
    // Every attempt either fixes one field or gives up; a record has far
    // fewer fields than this.
    for _ in 0..32 {
        let err = match serde_path_to_error::deserialize::<_, T>(value.clone()) {
            Ok(t) => return Ok(t),
            Err(e) => e,
        };
        let path: Vec<String> = err.path().iter().map(|s| s.to_string()).collect();
        let dotted = path.join(".");
        let why = err.into_inner().to_string();
        if path.is_empty() {
            return Err(why);
        }
        if let Some((_, fix)) = repairs.iter().find(|(p, _)| *p == dotted) {
            if set(&mut value, &path, fix()) {
                notes.push(format!("`{dotted}` could not be read ({why}); it was reset"));
                continue;
            }
        }
        if remove(&mut value, &path) {
            notes.push(format!("`{dotted}` could not be read ({why}); it was left out"));
            continue;
        }
        return Err(format!("`{dotted}`: {why}"));
    }
    Err("too many fields could not be read".into())
}

/// The field names `T` reads, as its `Deserialize` declares them.
///
/// Asked of the type itself rather than listed by hand, so a field added
/// later is never mistaken for one this build does not know.
pub fn field_names<T: DeserializeOwned>() -> &'static [&'static str] {
    use serde::de::{self, Visitor};

    struct Probe<'a>(&'a mut &'static [&'static str]);
    impl<'de> de::Deserializer<'de> for Probe<'_> {
        type Error = de::value::Error;
        fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Self::Error> {
            Err(de::Error::custom("not a struct"))
        }
        fn deserialize_struct<V: Visitor<'de>>(
            self,
            _: &'static str,
            fields: &'static [&'static str],
            _: V,
        ) -> Result<V::Value, Self::Error> {
            *self.0 = fields;
            Err(de::Error::custom("probed"))
        }
        serde::forward_to_deserialize_any! {
            bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
            bytes byte_buf option unit unit_struct newtype_struct seq tuple
            tuple_struct map enum identifier ignored_any
        }
    }
    let mut fields: &'static [&'static str] = &[];
    let _ = T::deserialize(Probe(&mut fields));
    fields
}

/// The members of `raw` that `T` does not read: what a newer VoltGet wrote
/// and this build does not understand. They are written back unchanged, so
/// running an older build in between does not erase them.
pub fn unknown_fields<T: DeserializeOwned>(raw: Option<&Value>) -> serde_json::Map<String, Value> {
    let known = field_names::<T>();
    raw.and_then(Value::as_object)
        .map(|o| o.iter().filter(|(k, _)| !known.contains(&k.as_str())).map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default()
}

/// Put `extra` back into `into`, never over a member this build wrote.
pub fn restore_unknown(into: &mut Value, extra: &serde_json::Map<String, Value>) {
    if let Some(o) = into.as_object_mut() {
        for (k, v) in extra {
            o.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
}

/// Read `value` onto `T`'s defaults one top-level field at a time, keeping
/// every field that reads and the default for every one that does not. For
/// settings, where a default is always a valid answer.
pub fn lenient<T: DeserializeOwned + Serialize + Default>(value: Option<&Value>, what: &str, notes: &mut Vec<String>) -> T {
    let Some(value) = value else { return T::default() };
    if let Ok(t) = serde_json::from_value::<T>(value.clone()) {
        return t;
    }
    let Ok(mut base) = serde_json::to_value(T::default()) else { return T::default() };
    match (value.as_object(), base.is_object()) {
        (Some(fields), true) => {
            for (key, v) in fields {
                let mut trial = base.clone();
                trial[key] = v.clone();
                if serde_json::from_value::<T>(trial.clone()).is_ok() {
                    base = trial;
                } else {
                    notes.push(format!("{what}: `{key}` could not be read; the default is used"));
                }
            }
        }
        _ => notes.push(format!("{what} could not be read; the defaults are used")),
    }
    serde_json::from_value(base).unwrap_or_default()
}

/// A list position as `serde_path_to_error` writes it: `[3]`.
fn index(seg: &str) -> Option<usize> {
    seg.trim_start_matches('[').trim_end_matches(']').parse().ok()
}

fn step<'a>(value: &'a mut Value, seg: &str) -> Option<&'a mut Value> {
    match value {
        Value::Object(map) => map.get_mut(seg),
        Value::Array(items) => index(seg).and_then(|i| items.get_mut(i)),
        _ => None,
    }
}

fn parent<'a>(value: &'a mut Value, path: &[String]) -> Option<&'a mut Value> {
    let mut at = value;
    for seg in &path[..path.len() - 1] {
        at = step(at, seg)?;
    }
    Some(at)
}

fn set(value: &mut Value, path: &[String], to: Value) -> bool {
    let Some(last) = path.last() else { return false };
    match parent(value, path) {
        Some(Value::Object(map)) if map.contains_key(last) => {
            map.insert(last.clone(), to);
            true
        }
        _ => false,
    }
}

/// Remove a field, or an entry of a list. An entry that cannot be read goes
/// on its own: one bad retry record costs that record, not the download.
fn remove(value: &mut Value, path: &[String]) -> bool {
    let Some(last) = path.last() else { return false };
    match parent(value, path) {
        Some(Value::Object(map)) => map.remove(last).is_some(),
        Some(Value::Array(items)) => match index(last) {
            Some(i) if i < items.len() => {
                items.remove(i);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Debug, Deserialize, Serialize, Default, PartialEq)]
    #[serde(rename_all = "snake_case")]
    enum Colour {
        #[default]
        Red,
        Blue,
    }

    #[derive(Debug, Deserialize, Serialize, Default, PartialEq)]
    struct Thing {
        id: u64,
        colour: Colour,
        #[serde(default)]
        extra: Option<Colour>,
        #[serde(default)]
        size: u32,
    }

    const PAINT: &[Repair] = &[("colour", || json!("red"))];

    #[test]
    fn an_unknown_value_in_a_field_with_a_repair_is_repaired() {
        let mut notes = Vec::new();
        let t: Thing = record(json!({"id": 1, "colour": "ultraviolet"}), PAINT, &mut notes).unwrap();
        assert_eq!(t.colour, Colour::Red);
        assert_eq!(notes.len(), 1, "{notes:?}");
    }

    #[test]
    fn an_unknown_value_in_an_optional_field_is_left_out() {
        let mut notes = Vec::new();
        let t: Thing = record(json!({"id": 1, "colour": "blue", "extra": "ultraviolet"}), &[], &mut notes).unwrap();
        assert_eq!((t.colour, t.extra), (Colour::Blue, None));
        assert!(notes[0].contains("extra"));
    }

    #[test]
    fn a_field_that_cannot_be_done_without_fails_the_record() {
        let mut notes = Vec::new();
        let r: Result<Thing, _> = record(json!({"id": "not a number", "colour": "blue"}), PAINT, &mut notes);
        assert!(r.unwrap_err().contains("id"));
    }

    #[derive(Debug, Deserialize, Serialize, Default, PartialEq)]
    struct Shelf {
        id: u64,
        #[serde(default)]
        things: Vec<Thing>,
    }

    /// Found by the B18 migration test: one unreadable entry in a list used
    /// to set the whole record aside.
    #[test]
    fn an_unreadable_entry_in_a_list_costs_only_that_entry() {
        let mut notes = Vec::new();
        let s: Shelf = record(
            json!({"id": 9, "things": [{"id": 1, "colour": "red"}, {"id": "two", "colour": "blue"}, {"id": 3, "colour": "blue"}]}),
            &[],
            &mut notes,
        )
        .unwrap();
        assert_eq!(s.things.iter().map(|t| t.id).collect::<Vec<_>>(), vec![1, 3]);
        assert!(notes.iter().any(|n| n.contains("things")), "{notes:?}");
    }

    #[test]
    fn settings_keep_what_reads_and_default_the_rest() {
        let mut notes = Vec::new();
        let t: Thing = lenient(Some(&json!({"id": 7, "colour": "ultraviolet", "size": 3})), "settings", &mut notes);
        assert_eq!(t, Thing { id: 7, colour: Colour::Red, extra: None, size: 3 });
        assert_eq!(notes.len(), 1);
        assert_eq!(lenient::<Thing>(Some(&json!("garbage")), "settings", &mut notes), Thing::default());
    }

    #[test]
    fn fields_a_newer_build_wrote_are_found_and_put_back() {
        assert_eq!(field_names::<Thing>(), &["id", "colour", "extra", "size"]);
        let raw = json!({"id": 1, "colour": "blue", "size": 2, "tags": ["a"], "vault": {"v": 2}});
        let unknown = unknown_fields::<Thing>(Some(&raw));
        assert_eq!(unknown.keys().collect::<Vec<_>>(), ["tags", "vault"]);

        let mut written = serde_json::to_value(Thing { id: 1, colour: Colour::Red, extra: None, size: 9 }).unwrap();
        restore_unknown(&mut written, &unknown);
        assert_eq!(written["tags"], json!(["a"]));
        assert_eq!(written["vault"], json!({"v": 2}));
        // What this build wrote wins.
        let mut clash = serde_json::Map::new();
        clash.insert("size".into(), json!(1));
        restore_unknown(&mut written, &clash);
        assert_eq!(written["size"], json!(9));
    }
}
