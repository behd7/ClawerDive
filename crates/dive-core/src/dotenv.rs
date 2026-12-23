//! Minimal, dependency-free `.env` file parser.
//!
//! Parsing is pure: values are returned in a map and never written to the
//! process environment. Supported syntax is `KEY=VALUE`, optional `export `
//! prefix, single or double quoted values, `#` comment lines, blank lines and
//! LF/CRLF line endings.

use std::collections::BTreeMap;

/// Parse `.env` text into a key/value map.
pub fn parse_dotenv(content: &str) -> BTreeMap<String, String> {
    let mut values = BTreeMap::new();
    for raw_line in content.lines() {
        let line = raw_line.trim_end_matches('\r').trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = match line.strip_prefix("export") {
            Some(rest) if rest.chars().next().is_some_and(|ch| ch.is_whitespace()) => {
                rest.trim_start()
            }
            _ => line,
        };
        let Some((raw_key, raw_value)) = line.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        if key.is_empty() {
            continue;
        }
        let value = raw_value.trim();
        let value = if value.len() >= 2
            && ((value.starts_with('"') && value.ends_with('"'))
                || (value.starts_with('\'') && value.ends_with('\'')))
        {
            &value[1..value.len() - 1]
        } else {
            value
        };
        values.insert(key.to_owned(), value.to_owned());
    }
    values
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_dotenv_syntax() {
        let parsed = parse_dotenv(
            "# comment\r\n\
             KEY=value\r\n\
             export EXPORTED=from-export\n\
             SINGLE='quoted value'\n\
             DOUBLE=\"double quoted\"\n\
             \n\
             NO_EQUALS_LINE\n",
        );
        assert_eq!(parsed.get("KEY").map(String::as_str), Some("value"));
        assert_eq!(
            parsed.get("EXPORTED").map(String::as_str),
            Some("from-export")
        );
        assert_eq!(
            parsed.get("SINGLE").map(String::as_str),
            Some("quoted value")
        );
        assert_eq!(
            parsed.get("DOUBLE").map(String::as_str),
            Some("double quoted")
        );
        assert!(!parsed.contains_key("NO_EQUALS_LINE"));
    }
}
