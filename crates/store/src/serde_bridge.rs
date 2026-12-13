//! Serde at the SurrealDB boundary.
//!
//! The SurrealDB 4 SDK binds and returns its own `SurrealValue` types. Core's
//! rows and bindings are serde types, so every query goes through these two
//! helpers instead (clippy's `disallowed-methods` enforces it), and they keep
//! the SurrealDB 2.x SDK semantics Core was written against:
//! - a JSON `null` or `()` binds as NONE, at any depth (the 2.x SDK did the
//!   same; `option<T>` fields refuse NULL);
//! - bytes stay bytes, `Option::None` is NONE and a `RecordId` stays a record;
//! - rows come back as JSON: datetimes as RFC 3339 text, bytes as number
//!   arrays, decimals as exact text and record ids as `table:key` text.

use serde::{de::DeserializeOwned, Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value as Json;
use surrealdb::{
    method::Query,
    opt::QueryResult,
    types::{SerdeWrapper, SurrealValue, Value},
    Connection, IndexedResults,
};

/// Serialises through `SerdeWrapper` without requiring `Deserialize` of the
/// binding type, which `SerdeWrapper` only needs for decoding.
struct BindOnly<T>(T);

impl<T: Serialize> Serialize for BindOnly<T> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(serializer)
    }
}

impl<'de, T> Deserialize<'de> for BindOnly<T> {
    fn deserialize<D: Deserializer<'de>>(_: D) -> Result<Self, D::Error> {
        Err(serde::de::Error::custom("query bindings are never decoded"))
    }
}

fn none_for_null(value: Value) -> Value {
    match value {
        Value::Null => Value::None,
        Value::Object(mut object) => {
            for field in object.values_mut() {
                *field = none_for_null(std::mem::replace(field, Value::None));
            }
            Value::Object(object)
        }
        Value::Array(array) => Value::Array(array.into_iter().map(none_for_null).collect()),
        other => other,
    }
}

/// The query variables for `bindings`, a serde map or struct.
pub fn vars<T: Serialize + 'static>(bindings: T) -> Value {
    none_for_null(SerdeWrapper(BindOnly(bindings)).into_value())
}

pub trait BindExt: Sized {
    /// `Query::bind` for serde values, with 2.x semantics (see the module).
    fn bind_vars<T: Serialize + 'static>(self, bindings: T) -> Self;
}

impl<C: Connection> BindExt for Query<'_, C> {
    #[allow(clippy::disallowed_methods)]
    fn bind_vars<T: Serialize + 'static>(self, bindings: T) -> Self {
        self.bind(vars(bindings))
    }
}

/// A statement index, optionally with a field: `0` or `(0, "count")`.
pub trait Index: QueryResult<Option<Json>> + QueryResult<Vec<Json>> {}

impl<I: QueryResult<Option<Json>> + QueryResult<Vec<Json>>> Index for I {}

/// What one statement's result can be taken as: `Option<T>` (none or one
/// row; more is an error) or `Vec<T>`, like `IndexedResults::take`.
pub trait FromStatement: Sized {
    fn from_statement(results: &mut IndexedResults, index: impl Index) -> surrealdb::Result<Self>;
}

fn decode<T: DeserializeOwned>(value: Json) -> surrealdb::Result<T> {
    serde_json::from_value(value).map_err(<surrealdb::Error as serde::de::Error>::custom)
}

/// Like the 2.x SDK, a NONE or NULL result (a plain `RETURN`, a `[NULL]` row
/// or a NONE field) is no row, not a row of null.
fn optional<T: DeserializeOwned>(value: Option<Json>) -> surrealdb::Result<Option<T>> {
    value
        .filter(|value| !value.is_null())
        .map(decode)
        .transpose()
}

impl<T: DeserializeOwned> FromStatement for Option<T> {
    #[allow(clippy::disallowed_methods)]
    fn from_statement(results: &mut IndexedResults, index: impl Index) -> surrealdb::Result<Self> {
        optional(results.take::<Option<Json>>(index)?)
    }
}

impl<T: DeserializeOwned> FromStatement for Vec<T> {
    #[allow(clippy::disallowed_methods)]
    fn from_statement(results: &mut IndexedResults, index: impl Index) -> surrealdb::Result<Self> {
        results
            .take::<Vec<Json>>(index)?
            .into_iter()
            .map(decode)
            .collect()
    }
}

pub trait TakeExt {
    /// `IndexedResults::take` into serde types (see the module).
    fn take_serde<R: FromStatement>(&mut self, index: impl Index) -> surrealdb::Result<R>;
    /// The index of the last statement inside a transaction that ends the
    /// query. SurrealDB 4 answers `BEGIN` and `COMMIT` with a result of
    /// their own, so the statements inside count from 1.
    fn before_commit(&self) -> Option<usize>;
}

impl TakeExt for IndexedResults {
    fn take_serde<R: FromStatement>(&mut self, index: impl Index) -> surrealdb::Result<R> {
        R::from_statement(self, index)
    }

    fn before_commit(&self) -> Option<usize> {
        self.num_statements().checked_sub(2)
    }
}

/// `check` for a multi-statement script such as a migration. SurrealDB 4
/// reports every statement of a failed transaction as "not executed"; the
/// first error by position is often one of those, so report the statement
/// that actually failed.
pub trait CheckCause: Sized {
    fn check_cause(self) -> surrealdb::Result<Self>;
}

impl CheckCause for IndexedResults {
    fn check_cause(mut self) -> surrealdb::Result<Self> {
        let mut errors: Vec<_> = self.take_errors().into_iter().collect();
        errors.sort_by_key(|(index, _)| *index);
        let not_executed = |error: &surrealdb::Error| {
            matches!(
                error.query_details(),
                Some(surrealdb::types::QueryError::NotExecuted)
            )
        };
        match errors.iter().position(|(_, error)| !not_executed(error)) {
            Some(cause) => Err(errors.swap_remove(cause).1),
            None => match errors.into_iter().next() {
                Some((_, error)) => Err(error),
                None => Ok(self),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;
    use surrealdb::types::RecordId;

    use super::*;

    #[derive(Serialize)]
    struct Bindings {
        #[serde(flatten)]
        fields: serde_json::Value,
        #[serde(with = "serde_bytes")]
        key: Vec<u8>,
        record: RecordId,
        absent: Option<String>,
    }

    #[test]
    fn null_results_are_no_row() {
        assert_eq!(optional::<i64>(Some(Json::Null)).unwrap(), None);
        assert_eq!(optional::<i64>(None).unwrap(), None);
        assert_eq!(optional::<i64>(Some(json!(7))).unwrap(), Some(7));
        assert!(optional::<i64>(Some(json!("seven"))).is_err());
    }

    #[test]
    fn bindings_keep_2x_semantics() {
        let value = vars(Bindings {
            fields: json!({"name": "a", "gone": null, "nested": {"gone": null, "list": [1, null]}}),
            key: vec![0, 255],
            record: RecordId::new("t", "a"),
            absent: None,
        });
        let Value::Object(object) = value else {
            panic!("bindings must be an object");
        };
        assert_eq!(object.get("name"), Some(&Value::String("a".into())));
        assert_eq!(object.get("gone"), Some(&Value::None));
        assert_eq!(object.get("absent"), Some(&Value::None));
        assert!(
            matches!(object.get("key"), Some(Value::Bytes(bytes)) if bytes.as_ref() == [0, 255])
        );
        assert!(matches!(object.get("record"), Some(Value::RecordId(_))));
        let Some(Value::Object(nested)) = object.get("nested") else {
            panic!("nested object");
        };
        assert_eq!(nested.get("gone"), Some(&Value::None));
        assert!(
            matches!(nested.get("list"), Some(Value::Array(list)) if list.get(1) == Some(&Value::None))
        );
    }
}
