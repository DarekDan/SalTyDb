//! Request bodies read: whole as a JSON tree, or a long list in one read
//! element by element, without a tree of the whole body.

use super::*;

/// A request's JSON body (an empty one is an empty object).
pub(crate) fn parse_body(body: &[u8]) -> R<Value> {
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Value::Object(Map::new()));
    }
    serde_json::from_slice(body).map_err(invalid_json)
}

/// A body that is not JSON, or not JSON throughout.
pub(crate) fn invalid_json(e: serde_json::Error) -> Reply {
    Reply::error(400, "248", format!("Invalid JSON: {e}"))
}

/// A JSON body read for a list in it that may be long (the cells of a
/// write), without a tree of the whole body: each element of the list is
/// handed over as a tree of its own as it is read (see [`read_list`]).
pub(crate) enum Listed {
    /// The body is an object: the list under the key was there (an array).
    Under,
    /// The body is an array: it was the list.
    Whole,
    /// Anything else, as a tree (an object whose key holds no array has
    /// the key's value in it; one without the key, the whole object).
    Other(Value),
}

/// What [`read_list`] hands over: a list begins (`None`: from here on the
/// elements are of this list, any before it no longer count; a key given
/// twice counts the last time, as a tree of the body did), or its next
/// element.
pub(crate) type ListEvent = Option<Value>;

/// Reads a JSON body for the list under `key` of its top object (or the
/// body itself when it is an array and `whole` allows that; no key: the
/// body as an array only), handing each
/// element to `each` as it is read: a body of a million cells is not held
/// as a tree of 15 to 20 times its bytes. Strict JSON, as [`parse_body`]:
/// a body that is not JSON is refused as such whatever `each` said; the
/// first error `each` gives is returned otherwise, and `each` is not called
/// after it (the rest is still read). Other values are read as trees and
/// let go of.
pub(crate) fn read_list(
    body: &[u8],
    key: Option<&str>,
    whole: bool,
    mut each: impl FnMut(ListEvent) -> R<()>,
) -> R<Listed> {
    use serde::de::{DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};
    use serde::Deserialize;
    if body.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(Listed::Other(Value::Object(Map::new())));
    }
    struct State<'f> {
        each: &'f mut dyn FnMut(ListEvent) -> R<()>,
        failed: Option<Reply>,
    }
    impl State<'_> {
        fn begin(&mut self) {
            self.failed = None;
            self.hand(None);
        }
        fn hand(&mut self, event: ListEvent) {
            if self.failed.is_none() {
                if let Err(e) = (self.each)(event) {
                    self.failed = Some(e);
                }
            }
        }
    }
    /// A list's elements, each read as a tree and handed over.
    struct Elements<'s, 'f>(&'s mut State<'f>);
    impl<'de> Visitor<'de> for Elements<'_, '_> {
        type Value = ();
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a list")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            self.0.begin();
            while let Some(v) = seq.next_element::<Value>()? {
                self.0.hand(Some(v));
            }
            Ok(())
        }
    }
    /// A value under the key: a list, or anything else as a tree.
    struct Under<'s, 'f>(&'s mut State<'f>);
    impl<'de> DeserializeSeed<'de> for Under<'_, '_> {
        type Value = Option<Value>;
        fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Option<Value>, D::Error> {
            d.deserialize_any(Either(self.0))
        }
    }
    struct Either<'s, 'f>(&'s mut State<'f>);
    impl<'de> Visitor<'de> for Either<'_, '_> {
        type Value = Option<Value>;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a value")
        }
        fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Option<Value>, A::Error> {
            Elements(self.0).visit_seq(seq).map(|()| None)
        }
        fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Option<Value>, A::Error> {
            Value::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(Some)
        }
        fn visit_bool<E>(self, v: bool) -> Result<Option<Value>, E> {
            Ok(Some(Value::Bool(v)))
        }
        fn visit_i64<E>(self, v: i64) -> Result<Option<Value>, E> {
            Ok(Some(Value::from(v)))
        }
        fn visit_u64<E>(self, v: u64) -> Result<Option<Value>, E> {
            Ok(Some(Value::from(v)))
        }
        fn visit_f64<E>(self, v: f64) -> Result<Option<Value>, E> {
            Ok(Some(serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number)))
        }
        fn visit_str<E>(self, v: &str) -> Result<Option<Value>, E> {
            Ok(Some(Value::String(v.to_string())))
        }
        fn visit_string<E>(self, v: String) -> Result<Option<Value>, E> {
            Ok(Some(Value::String(v)))
        }
        fn visit_unit<E>(self) -> Result<Option<Value>, E> {
            Ok(Some(Value::Null))
        }
    }
    /// The top of the body.
    struct Top<'s, 'f, 'k>(&'s mut State<'f>, Option<&'k str>, bool);
    impl<'de> Visitor<'de> for Top<'_, '_, '_> {
        type Value = Listed;
        fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
            f.write_str("a JSON value")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Listed, A::Error> {
            let Top(state, key, _) = self;
            let mut rest = Map::new();
            let mut listed = false;
            while let Some(k) = map.next_key::<String>()? {
                if Some(k.as_str()) == key {
                    match map.next_value_seed(Under(state))? {
                        None => {
                            listed = true;
                            rest.shift_remove(&k);
                        }
                        Some(v) => {
                            listed = false;
                            state.failed = None;
                            rest.insert(k, v);
                        }
                    }
                } else {
                    rest.insert(k, map.next_value::<Value>()?);
                }
            }
            Ok(if listed { Listed::Under } else { Listed::Other(Value::Object(rest)) })
        }
        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Listed, A::Error> {
            if self.2 {
                return Elements(self.0).visit_seq(seq).map(|()| Listed::Whole);
            }
            let mut all = Vec::new();
            while let Some(v) = seq.next_element::<Value>()? {
                all.push(v);
            }
            Ok(Listed::Other(Value::Array(all)))
        }
        fn visit_bool<E>(self, v: bool) -> Result<Listed, E> {
            Ok(Listed::Other(Value::Bool(v)))
        }
        fn visit_i64<E>(self, v: i64) -> Result<Listed, E> {
            Ok(Listed::Other(Value::from(v)))
        }
        fn visit_u64<E>(self, v: u64) -> Result<Listed, E> {
            Ok(Listed::Other(Value::from(v)))
        }
        fn visit_f64<E>(self, v: f64) -> Result<Listed, E> {
            Ok(Listed::Other(serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number)))
        }
        fn visit_str<E>(self, v: &str) -> Result<Listed, E> {
            Ok(Listed::Other(Value::String(v.to_string())))
        }
        fn visit_unit<E>(self) -> Result<Listed, E> {
            Ok(Listed::Other(Value::Null))
        }
    }
    let mut state = State { each: &mut each, failed: None };
    let mut de = serde_json::Deserializer::from_slice(body);
    let listed = de.deserialize_any(Top(&mut state, key, whole)).map_err(invalid_json)?;
    de.end().map_err(invalid_json)?;
    match state.failed {
        Some(e) => Err(e),
        None => Ok(listed),
    }
}
