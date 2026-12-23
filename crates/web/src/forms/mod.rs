//! Reading forms into core types, and writing core types back into forms.
//!
//! A form is held as the strings the browser sent, so a form with errors can
//! be shown again exactly as typed. Parsing collects one message per field
//! in [`FieldErrors`], shown next to the field.

pub(crate) mod channel;
pub(crate) mod labels;
pub(crate) mod monitor;

use std::collections::BTreeMap;

/// Messages for fields that did not parse or validate, by field name. The
/// name `""` is for the form as a whole.
#[derive(Debug, Clone, Default)]
pub(crate) struct FieldErrors(BTreeMap<&'static str, String>);

impl FieldErrors {
    /// Records `message` for `field`, keeping the first message per field.
    pub(crate) fn add(&mut self, field: &'static str, message: impl Into<String>) {
        self.0.entry(field).or_insert_with(|| message.into());
    }

    /// A message for the whole form.
    pub(crate) fn form(message: impl Into<String>) -> Self {
        let mut errors = Self::default();
        errors.add("", message);
        errors
    }

    /// A refusal from the API, beside the field its message is about: the
    /// first of `fields` that it names, or the form as a whole.
    pub(crate) fn beside(message: impl Into<String>, fields: &[&'static str]) -> Self {
        let message = message.into();
        let named = |field: &&&str| {
            message
                .split(|c: char| !c.is_alphanumeric() && c != '_')
                .any(|word| word == **field)
        };
        let field = fields.iter().find(named);
        let mut errors = Self::default();
        errors.add(field.copied().unwrap_or(""), message);
        errors
    }

    /// Adds `other`'s errors, keeping this one's for a field both have.
    pub(crate) fn extend(&mut self, other: Self) {
        for (field, message) in other.0 {
            self.0.entry(field).or_insert(message);
        }
    }

    pub(crate) fn get(&self, field: &str) -> Option<&str> {
        self.0.get(field).map(String::as_str)
    }

    pub(crate) fn has(&self, field: &str) -> bool {
        self.0.contains_key(field)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// One `<option>` of a `<select>`.
#[derive(Debug, Clone)]
pub(crate) struct SelectOption {
    pub value: &'static str,
    pub label: &'static str,
    pub selected: bool,
}

/// Options from `(value, label)` pairs, with `current` selected.
pub(crate) fn options(
    choices: &[(&'static str, &'static str)],
    current: &str,
) -> Vec<SelectOption> {
    choices
        .iter()
        .map(|&(value, label)| SelectOption {
            value,
            label,
            selected: value == current,
        })
        .collect()
}

/// Whether a checkbox was ticked.
pub(crate) fn checked(value: Option<&String>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

/// `Name: value` lines, as typed in a headers textarea.
pub(crate) fn header_lines(text: &str) -> Result<Vec<(String, String)>, &'static str> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(|line| {
            line.split_once(':')
                .map(|(name, value)| (name.trim().to_owned(), value.trim().to_owned()))
                .filter(|(name, _)| !name.is_empty())
                .ok_or("each line needs a name, a colon and a value, such as \"Accept: text/html\"")
        })
        .collect()
}

/// Headers back as `Name: value` lines.
pub(crate) fn header_text(headers: &[(String, String)]) -> String {
    headers
        .iter()
        .map(|(name, value)| format!("{name}: {value}"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Non-empty lines exactly as typed, apart from the line break.
pub(crate) fn exact_lines(text: &str) -> Vec<String> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Non-empty trimmed lines.
pub(crate) fn lines(text: &str) -> Vec<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_round_trip() {
        let parsed = header_lines("Accept: text/html\n\n X-Key : a:b \n").unwrap();
        assert_eq!(
            parsed,
            vec![
                ("Accept".to_owned(), "text/html".to_owned()),
                ("X-Key".to_owned(), "a:b".to_owned())
            ]
        );
        assert_eq!(header_text(&parsed), "Accept: text/html\nX-Key: a:b");
        assert!(header_lines("no colon").is_err());
        assert!(header_lines(": value").is_err());
    }

    #[test]
    fn errors_keep_the_first_message() {
        let mut errors = FieldErrors::default();
        assert!(errors.is_empty());
        errors.add("url", "first");
        errors.add("url", "second");
        assert_eq!(errors.get("url"), Some("first"));
        assert!(errors.has("url") && !errors.has("name"));
    }
}
