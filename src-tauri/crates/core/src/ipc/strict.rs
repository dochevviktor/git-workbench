//! serde helpers for the kinds of "may be missing" the contract distinguishes.
//!
//! A plain `Option<T>` field accepts both an absent key and `null`. The zod schemas do not:
//! `.nullable()` requires the key and allows `null`; `.optional()` allows an absent key and refuses
//! `null`. Request types use these helpers so the backend refuses exactly what the renderer's
//! schema refuses.
//!
//! ```ignore
//! #[serde(deserialize_with = "strict::nullable")]                      // z.string().nullable()
//! pub remote: Option<String>,
//! #[serde(default, deserialize_with = "strict::optional", skip_serializing_if = "Option::is_none")]
//! pub branch: Option<String>,                                          // z.string().optional()
//! ```

use serde::{Deserialize, Deserializer};

/// `.nullable()`: use without `default`, so that a missing key is an error.
pub fn nullable<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer)
}

/// `.optional()`: use with `default`, so that only an absent key is `None` and `null` is refused.
pub fn optional<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    T::deserialize(deserializer).map(Some)
}

/// `.nullable().optional()`, where absent, `null` and a value mean three things: absent is `None` and
/// `null` is `Some(None)`. Use with `default`.
pub fn nullable_optional<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

#[cfg(test)]
mod tests {
    use serde::Deserialize;
    use serde_json::json;

    #[derive(Debug, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Sample {
        #[serde(deserialize_with = "super::nullable")]
        nullable: Option<String>,
        #[serde(default, deserialize_with = "super::optional")]
        optional: Option<String>,
    }

    #[test]
    fn nullable_requires_the_key_and_optional_refuses_null() {
        let both: Sample = serde_json::from_value(json!({ "nullable": "a", "optional": "b" })).unwrap();
        assert_eq!(
            (both.nullable.as_deref(), both.optional.as_deref()),
            (Some("a"), Some("b"))
        );
        let neither: Sample = serde_json::from_value(json!({ "nullable": null })).unwrap();
        assert_eq!((neither.nullable, neither.optional), (None, None));
        assert!(
            serde_json::from_value::<Sample>(json!({})).is_err(),
            "a nullable key must be present"
        );
        assert!(serde_json::from_value::<Sample>(json!({ "nullable": null, "optional": null })).is_err());
    }
}
