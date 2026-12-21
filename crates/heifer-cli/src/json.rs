//! A small JSON writer for `heifer info --json`.
//!
//! The command prints a handful of strings and numbers, so the CLI does not take a JSON crate.

/// One JSON value.
pub(crate) enum Value {
    Bool(bool),
    Uint(u64),
    Number(f64),
    Str(String),
    Array(Vec<Value>),
    Object(Vec<(&'static str, Value)>),
}

impl Value {
    pub(crate) fn string(text: impl Into<String>) -> Self {
        Self::Str(text.into())
    }

    pub(crate) fn from_u32(value: u32) -> Self {
        Self::Uint(u64::from(value))
    }

    pub(crate) fn from_usize(value: usize) -> Self {
        Self::Uint(u64::try_from(value).unwrap_or(u64::MAX))
    }

    /// A finite number. `None` when `value` is NaN or infinite, which JSON cannot represent.
    pub(crate) fn finite(value: f64) -> Option<Self> {
        value.is_finite().then_some(Self::Number(value))
    }

    pub(crate) fn object<const N: usize>(fields: [(&'static str, Value); N]) -> Self {
        Self::Object(fields.into_iter().collect())
    }

    /// Compact JSON, with object keys in the order they were added.
    pub(crate) fn render(&self) -> String {
        match self {
            Self::Bool(true) => "true".to_string(),
            Self::Bool(false) => "false".to_string(),
            Self::Uint(value) => value.to_string(),
            Self::Number(value) => format!("{value}"),
            Self::Str(text) => format!("\"{}\"", escape(text)),
            Self::Array(items) => {
                let body = items.iter().map(Self::render).collect::<Vec<_>>().join(",");
                format!("[{body}]")
            }
            Self::Object(fields) => {
                let body = fields
                    .iter()
                    .map(|(key, value)| format!("\"{}\":{}", escape(key), value.render()))
                    .collect::<Vec<_>>()
                    .join(",");
                format!("{{{body}}}")
            }
        }
    }
}

/// Escapes a string for a JSON string literal. UTF-8 is left as UTF-8.
pub(crate) fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escape_quotes_slashes_and_controls() {
        assert_eq!(escape("a\"b\\c"), "a\\\"b\\\\c");
        assert_eq!(escape("line\n\t"), "line\\n\\t");
        assert_eq!(escape("\u{0001}"), "\\u0001");
        assert_eq!(escape("café"), "café");
    }

    #[test]
    fn renders_objects_without_trailing_commas() {
        let value = Value::object([
            ("ok", Value::Bool(true)),
            ("n", Value::Uint(2)),
            ("name", Value::string("a\"b")),
            (
                "items",
                Value::Array(vec![Value::finite(1.5).expect("finite")]),
            ),
        ]);
        assert_eq!(
            value.render(),
            r#"{"ok":true,"n":2,"name":"a\"b","items":[1.5]}"#
        );
        assert!(Value::finite(f64::NAN).is_none());
        assert!(Value::finite(f64::INFINITY).is_none());
    }
}
