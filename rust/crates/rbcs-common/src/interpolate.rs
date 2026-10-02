//! `${env:...}` interpolation in configuration values.
//!
//! String values in TOML configuration files may reference environment
//! variables with:
//!
//! * `${env:NAME}` — replaced with the value of `NAME`; it is an error when
//!   the variable is not set
//! * `${env:NAME:-default}` — replaced with the value of `NAME`, falling back
//!   to `default` when the variable is not set
//!
//! A literal `$` is written as `$$`.

use crate::error::ConfigError;

/// Recursively applies interpolation to every string in a TOML value tree.
pub fn interpolate_value(value: &mut toml::Value) -> Result<(), ConfigError> {
    match value {
        toml::Value::String(string) => {
            *string = render_template(string)?;
        }
        toml::Value::Array(array) => {
            for element in array {
                interpolate_value(element)?;
            }
        }
        toml::Value::Table(table) => {
            for (_, element) in table.iter_mut() {
                interpolate_value(element)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Renders a template string.
pub fn render_template(input: &str) -> Result<String, ConfigError> {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(index) = rest.find('$') {
        output.push_str(&rest[..index]);
        let tail = &rest[index..];
        if let Some(after) = tail.strip_prefix("$$") {
            output.push('$');
            rest = after;
            continue;
        }
        if let Some(after) = tail.strip_prefix("${") {
            let Some(end) = after.find('}') else {
                return Err(ConfigError::Validation(format!(
                    "unterminated interpolation expression in '{input}'"
                )));
            };
            let expression = &after[..end];
            output.push_str(&render_expression(expression)?);
            rest = &after[end + 1..];
            continue;
        }
        // A bare '$' not followed by '$' or '{' is taken literally.
        output.push('$');
        rest = &tail[1..];
    }
    output.push_str(rest);
    Ok(output)
}

/// Applies interpolation to TOML source text, skipping comments.
///
/// Comments are copied verbatim so that documentation such as
/// `# use ${env:NAME} here` cannot break startup.
pub fn render_toml(input: &str) -> Result<String, ConfigError> {
    let mut output = String::with_capacity(input.len());
    for line in input.split_inclusive('\n') {
        let (code, comment) = split_comment(line);
        output.push_str(&render_template(code)?);
        output.push_str(comment);
    }
    Ok(output)
}

/// Splits a TOML line into code and trailing comment, taking single-line
/// strings into account.
fn split_comment(line: &str) -> (&str, &str) {
    let mut in_basic = false;
    let mut in_literal = false;
    let mut escaped = false;
    for (index, character) in line.char_indices() {
        if in_basic {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == '"' {
                in_basic = false;
            }
            continue;
        }
        if in_literal {
            if character == '\'' {
                in_literal = false;
            }
            continue;
        }
        match character {
            '"' => in_basic = true,
            '\'' => in_literal = true,
            '#' => return (&line[..index], &line[index..]),
            _ => {}
        }
    }
    (line, "")
}

fn render_expression(expression: &str) -> Result<String, ConfigError> {
    let (name, default) = match expression.split_once(":-") {
        Some((name, default)) => (name.trim(), Some(default)),
        None => (expression.trim(), None),
    };
    if let Some(variable) = name.strip_prefix("env:") {
        match std::env::var(variable) {
            Ok(value) => Ok(value),
            Err(_) => match default {
                Some(default) => Ok(default.to_string()),
                None => Err(ConfigError::MissingEnv(variable.to_string())),
            },
        }
    } else {
        Err(ConfigError::Validation(format!(
            "unsupported interpolation expression '${{{expression}}}': \
             only ${{env:NAME}} and ${{env:NAME:-default}} are supported"
        )))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::sync::{Mutex, MutexGuard, OnceLock};

    use super::*;

    /// Serializes tests that mutate the process environment.
    pub(crate) fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn plain_strings_are_untouched() {
        assert_eq!(render_template("hello world").unwrap(), "hello world");
    }

    #[test]
    fn escapes_dollar() {
        assert_eq!(render_template("a$$b").unwrap(), "a$b");
        assert_eq!(render_template("$${env:NOPE}").unwrap(), "${env:NOPE}");
    }

    #[test]
    fn supports_lone_dollar() {
        assert_eq!(render_template("price: 10$").unwrap(), "price: 10$");
    }

    #[test]
    fn uses_default() {
        let _guard = env_lock();
        // SAFETY: environment mutation is serialized by the test lock.
        unsafe { std::env::remove_var("RBCS_INTERPOLATION_TEST_MISSING") };
        assert_eq!(
            render_template("${env:RBCS_INTERPOLATION_TEST_MISSING:-fallback}").unwrap(),
            "fallback"
        );
    }

    #[test]
    fn missing_variable_is_an_error() {
        let _guard = env_lock();
        // SAFETY: environment mutation is serialized by the test lock.
        unsafe { std::env::remove_var("RBCS_INTERPOLATION_TEST_MISSING") };
        assert!(matches!(
            render_template("${env:RBCS_INTERPOLATION_TEST_MISSING}"),
            Err(ConfigError::MissingEnv(_))
        ));
    }

    #[test]
    fn rejects_unknown_namespaces() {
        assert!(render_template("${sys:user.home}").is_err());
        assert!(render_template("${env:UNCLOSED").is_err());
    }

    #[test]
    fn comments_are_not_interpolated() {
        let _guard = env_lock();
        // SAFETY: environment mutation is serialized by the test lock.
        unsafe { std::env::remove_var("RBCS_INTERPOLATION_TEST_MISSING") };
        let input = r#"
# use ${env:RBCS_INTERPOLATION_TEST_MISSING} here
path = "/cache" # and ${env:RBCS_INTERPOLATION_TEST_MISSING} too
hash = "$argon2id$v=19$m=1$c2FsdA$aGFzaA"
"#;
        let rendered = render_toml(input).unwrap();
        assert!(rendered.contains("${env:RBCS_INTERPOLATION_TEST_MISSING}"));
        assert!(rendered.contains("$argon2id$v=19"));
    }
}
