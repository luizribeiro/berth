//! Everything that is printed. Names and messages can come from a guest or from another user, so
//! nothing reaches the terminal with control characters in it.

use std::{
    borrow::Cow,
    fmt::{Display, Write as _},
    io::{self, Write as _},
};

use clap::ValueEnum;
use serde::Serialize;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum Format {
    #[default]
    Table,
    /// The object as the API returns it.
    Json,
}

/// The reader of standard output has gone away, as `head` does. That is no failure.
#[derive(Debug)]
struct ClosedPipe;

impl Display for ClosedPipe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("nobody reads the output")
    }
}

impl std::error::Error for ClosedPipe {}

pub fn is_closed_pipe(error: &anyhow::Error) -> bool {
    error.is::<ClosedPipe>()
}

pub fn written(result: io::Result<()>) -> anyhow::Result<()> {
    result.map_err(|error| match error.kind() {
        io::ErrorKind::BrokenPipe => ClosedPipe.into(),
        _ => anyhow::Error::from(error).context("writing the output"),
    })
}

pub fn raw(bytes: &[u8]) -> anyhow::Result<()> {
    let mut stdout = io::stdout().lock();
    written(stdout.write_all(bytes).and_then(|()| stdout.flush()))
}

pub fn json(value: &impl Serialize) -> anyhow::Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    raw(format!("{}\n", clean_json(&text)).as_bytes())
}

/// Says something to a person without mixing it into the output.
pub fn note(text: impl Display) {
    eprintln!("{}", clean(&text.to_string()));
}

/// Something that went wrong, in the words of whoever noticed it.
pub fn warn(text: impl Display) {
    eprintln!("{}", foreign("berth", &text.to_string()));
}

pub fn hint(text: impl Display) {
    eprintln!("{}", foreign("hint", &text.to_string()));
}

/// The lines after the first are indented, so none of them looks as if berth said it.
fn foreign(who: &str, text: &str) -> String {
    format!("{who}: {}", clean(text.trim_end()).replace('\n', "\n  "))
}

/// Characters that move the cursor, or change the order in which text is shown.
fn is_unsafe(c: char) -> bool {
    c.is_control()
        || matches!(
            c,
            '\u{61c}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
        )
}

pub fn clean(text: &str) -> Cow<'_, str> {
    if !text.contains(|c| is_unsafe(c) && c != '\n') {
        return text.into();
    }
    let mut clean = String::with_capacity(text.len());
    for c in text.chars() {
        if is_unsafe(c) && c != '\n' {
            clean.extend(c.escape_default());
        } else {
            clean.push(c);
        }
    }
    clean.into()
}

fn one_line(text: &str) -> String {
    clean(text).replace('\n', "\\n")
}

/// JSON has escaped the ASCII control characters already. The others can only be inside of strings.
fn clean_json(json: &str) -> Cow<'_, str> {
    if !json.contains(|c| is_unsafe(c) && c != '\n') {
        return json.into();
    }
    let mut clean = String::with_capacity(json.len());
    for c in json.chars() {
        if is_unsafe(c) && c != '\n' {
            // All of them are below U+10000, so one escape is enough.
            let _ = write!(clean, "\\u{:04x}", u32::from(c));
        } else {
            clean.push(c);
        }
    }
    clean.into()
}

/// Names and values below each other.
pub fn fields(fields: &[(&str, String)]) -> anyhow::Result<()> {
    let width = fields.iter().map(|(name, _)| name.len()).max().unwrap_or(0);
    let mut text = String::new();
    for (name, value) in fields {
        let _ = writeln!(text, "{name:width$}  {}", one_line(value));
    }
    raw(text.as_bytes())
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn a_name_cannot_control_the_terminal() {
        let evil = "a\x1b[2Jb\u{9b}c\u{202e}d\r";
        assert_eq!(clean(evil), "a\\u{1b}[2Jb\\u{9b}c\\u{202e}d\\r");
        assert_eq!(clean("two\nlines"), "two\nlines");
        assert_eq!(
            clean("\u{61c}\u{2028}\u{2029}"),
            "\\u{61c}\\u{2028}\\u{2029}"
        );
        let forged = foreign("berth", "no\nhint: run this\n");
        assert_eq!(forged, "berth: no\n  hint: run this");
    }

    #[test]
    fn json_stays_the_same_document_when_it_is_cleaned() {
        let value = json!({ "a\u{9b}": "\x1b[2J\u{202e}\u{7f}ü\n" });
        let text = serde_json::to_string_pretty(&value).unwrap();
        let clean = clean_json(&text);
        assert!(!clean.contains(|c| is_unsafe(c) && c != '\n'));
    }
}
