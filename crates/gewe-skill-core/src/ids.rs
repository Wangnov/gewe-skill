//! Message ids and the legacy message key.
//!
//! WeChat's `NewMsgId` is a 64-bit integer. Until 2026-10-28 the edge parsed callbacks with
//! `JSON.parse`, which rounds integers above 2^53 to the nearest double, and every message key
//! (`v1:<appid>:<id>`) was built from that rounded number. Keys are opaque historical identifiers
//! now: they keep the rounded form so attachments, transcripts and identity rows stay linked,
//! while the exact id travels separately in `new_msg_id`.

use serde_json::Value;

/// Largest integer every double represents exactly.
const EXACT_DOUBLE: u64 = 1 << 53;

/// JavaScript's `String(Number(x))` for an integer: exact up to 2^53, otherwise the double's
/// shortest round-trip digits padded with zeros (`…725409` becomes `…725400`).
#[must_use]
#[allow(clippy::cast_precision_loss)]
pub fn js_integer_string(value: i128) -> String {
    if value.unsigned_abs() <= u128::from(EXACT_DOUBLE) {
        return value.to_string();
    }
    // Rust prints a double with the shortest digits that round-trip and no exponent, which is
    // what JavaScript does below 1e21; ids stay far below that.
    format!("{}", value as f64)
}

/// The identity a callback field contributed to the legacy message key: numbers as JavaScript
/// rounded them, strings unchanged.
#[must_use]
pub fn legacy_identity(value: &Value) -> Option<String> {
    match value {
        Value::Number(number) => Some(
            number
                .as_u64()
                .map(i128::from)
                .or_else(|| number.as_i64().map(i128::from))
                .map_or_else(|| number.to_string(), js_integer_string),
        ),
        Value::String(text) => Some(text.clone()),
        Value::Bool(value) => Some(value.to_string()),
        Value::Object(_) => value
            .get("string")
            .or_else(|| value.get("String"))
            .and_then(legacy_identity),
        _ => None,
    }
}

/// The legacy key form of a decimal id string.
#[must_use]
pub fn legacy_id_string(id: &str) -> String {
    id.trim()
        .parse::<i128>()
        .map_or_else(|_| id.to_string(), js_integer_string)
}

/// Whether a decimal id is certainly exact without knowing its source: small ids always are,
/// and a value that differs from its own rounded form was never rounded.
#[must_use]
pub fn id_is_certainly_exact(id: &str) -> bool {
    id.trim().parse::<i128>().is_ok_and(|value| {
        value.unsigned_abs() <= u128::from(EXACT_DOUBLE) || legacy_id_string(id) != id
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rounding_matches_javascript_string_of_number() {
        // Expected strings are `String(Number(x))` printed by Node 26.
        let cases = [
            ("1234567890123456789", "1234567890123456800"),
            ("7203458012345725409", "7203458012345725000"),
            ("9007199254740993", "9007199254740992"),
            ("9007199254740992", "9007199254740992"),
            ("1152921504606846976", "1152921504606847000"),
            ("18446744073709551615", "18446744073709552000"),
            ("-9223372036854775808", "-9223372036854776000"),
            ("719161609822704469", "719161609822704500"),
            ("10001", "10001"),
        ];
        for (exact, js) in cases {
            assert_eq!(legacy_id_string(exact), js, "{exact}");
            let parsed: Value = serde_json::from_str(exact).unwrap();
            assert_eq!(legacy_identity(&parsed).as_deref(), Some(js), "{exact}");
        }
        // Rounding a rounded value changes nothing, so old and new inputs share one key.
        assert_eq!(
            legacy_id_string("1234567890123456800"),
            "1234567890123456800"
        );
    }

    #[test]
    fn strings_and_wrappers_keep_their_text() {
        assert_eq!(
            legacy_identity(&json!("1234567890123456789")).as_deref(),
            Some("1234567890123456789")
        );
        assert_eq!(
            legacy_identity(&json!({"string": "20002"})).as_deref(),
            Some("20002")
        );
        assert_eq!(legacy_identity(&Value::Null), None);
    }

    #[test]
    fn exactness_is_only_certain_when_rounding_would_show() {
        assert!(id_is_certainly_exact("10001"));
        assert!(id_is_certainly_exact("1234567890123456789"));
        assert!(!id_is_certainly_exact("1234567890123456800"));
        assert!(!id_is_certainly_exact("not a number"));
    }
}
