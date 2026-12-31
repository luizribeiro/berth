//! Everything that is printed. Names and messages can come from a guest or from another user, so
//! nothing reaches the terminal with control characters in it.

use std::{
    borrow::Cow,
    fmt::{Display, Write as _},
    io::{self, IsTerminal, Write as _},
};

use clap::ValueEnum;
use jiff::Timestamp;
use roost_api::{List, Resource, UnreachableNode};
use roost_types::{Manager, Name, UnixMillis};
use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
pub enum Format {
    #[default]
    Table,
    /// The object as the API returns it.
    #[doc(alias = "cli.json")]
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

pub fn line(text: impl Display) -> anyhow::Result<()> {
    raw(format!("{}\n", one_line(&text.to_string())).as_bytes())
}

pub fn json(value: &impl Serialize) -> anyhow::Result<()> {
    let text = serde_json::to_string_pretty(value)?;
    raw(format!("{}\n", clean_json(&text)).as_bytes())
}

/// One document on one line, for output without an end.
pub fn json_line(value: &impl Serialize) -> anyhow::Result<()> {
    let text = serde_json::to_string(value)?;
    raw(format!("{}\n", clean_json(&text)).as_bytes())
}

/// Says something to a person without mixing it into the output. Always one line, so a name from
/// elsewhere cannot make another one that looks as if Roost said it.
pub fn note(text: impl Display) {
    eprintln!("{}", one_line(&text.to_string()));
}

/// Like [`note`] for several lines, and only for words of Roost itself.
pub fn explain(text: impl Display) {
    eprintln!("{}", clean(&text.to_string()));
}

/// Something that went wrong, in the words of whoever noticed it.
pub fn warn(text: impl Display) {
    eprintln!("{}", foreign("roost", &text.to_string()));
}

pub fn hint(text: impl Display) {
    eprintln!("{}", foreign("hint", &text.to_string()));
}

/// The lines after the first are indented, so none of them looks as if Roost said it.
fn foreign(who: &str, text: &str) -> String {
    format!("{who}: {}", clean(text.trim_end()).replace('\n', "\n  "))
}

/// Characters that move the cursor, or change the order in which text is shown.
pub fn is_unsafe(c: char) -> bool {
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
    escape_unsafe(text, |out, c| out.extend(c.escape_default()))
}

pub fn one_line(text: &str) -> String {
    clean(text).replace('\n', "\\n")
}

/// JSON has escaped the ASCII control characters already. The others can only be inside of strings.
fn clean_json(json: &str) -> Cow<'_, str> {
    escape_unsafe(json, |out, c| {
        // All of them are below U+10000, so one escape is enough.
        let _ = write!(out, "\\u{:04x}", u32::from(c));
    })
}

fn escape_unsafe(text: &str, escape: impl Fn(&mut String, char)) -> Cow<'_, str> {
    let needs_escape = |c| c != '\n' && is_unsafe(c);
    let Some(start) = text.find(needs_escape) else {
        return text.into();
    };
    let (safe, rest) = text.split_at(start);
    let mut out = String::with_capacity(text.len());
    out.push_str(safe);
    for c in rest.chars() {
        if needs_escape(c) {
            escape(&mut out, c);
        } else {
            out.push(c);
        }
    }
    out.into()
}

/// How a kind of object looks in a list.
pub trait Row {
    const HEADER: &'static [&'static str];

    fn cells(&self) -> Vec<String>;
}

pub fn list<T: Row + Serialize>(list: &List<T>, format: Format) -> anyhow::Result<()> {
    unreachable(&list.unreachable);
    match format {
        Format::Json => json(list),
        Format::Table => rows(&list.items),
    }
}

pub fn rows<T: Row>(items: &[T]) -> anyhow::Result<()> {
    raw(table(T::HEADER, items.iter().map(Row::cells)).as_bytes())
}

pub fn unreachable(nodes: &[UnreachableNode]) {
    for node in nodes {
        warn(format!(
            "the node {} did not answer: {}",
            node.name, node.reason
        ));
    }
}

pub fn table(header: &[&str], rows: impl IntoIterator<Item = Vec<String>>) -> String {
    let rows: Vec<Vec<String>> = std::iter::once(header.iter().map(ToString::to_string).collect())
        .chain(rows)
        .map(|row| row.iter().map(|cell| one_line(cell)).collect())
        .collect();
    let width = |column| {
        let cells = rows.iter().filter_map(|row| row.get(column));
        cells
            .map(|cell: &String| cell.chars().count())
            .max()
            .unwrap_or(0)
    };
    let widths: Vec<_> = (0..header.len()).map(width).collect();
    let line = |row: &Vec<String>| {
        let cells: Vec<_> = (row.iter().zip(&widths))
            .map(|(cell, width)| format!("{cell:width$}"))
            .collect();
        format!("{}\n", cells.join("  ").trim_end())
    };
    rows.iter().map(line).collect()
}

/// Names and values below each other.
pub fn fields(fields: &[(impl AsRef<str>, String)]) -> anyhow::Result<()> {
    // A name can be the key of a map that somebody else wrote.
    let fields: Vec<_> = (fields.iter())
        .map(|(name, value)| (one_line(name.as_ref()), one_line(value)))
        .collect();
    let widths = fields.iter().map(|(name, _)| name.chars().count());
    let width = widths.max().unwrap_or(0);
    let mut text = String::new();
    for (name, value) in fields {
        let _ = writeln!(text, "{name:width$}  {value}");
    }
    raw(text.as_bytes())
}

/// Everything about an object that has no view of its own, so nothing is left out.
pub fn object<S: Serialize, T: Serialize>(
    object: &Resource<S, T>,
    format: Format,
) -> anyhow::Result<()> {
    match format {
        Format::Json => json(object),
        Format::Table => fields(&everything(object)?),
    }
}

/// The fields of an object, by their paths.
pub fn everything<S: Serialize, T: Serialize>(
    object: &Resource<S, T>,
) -> anyhow::Result<Vec<(String, String)>> {
    let metadata = &object.metadata;
    let mut lines = vec![("name".to_owned(), metadata.name.to_string())];
    let mut add = |name: &str, value: Option<String>| {
        lines.extend(value.map(|value| (name.to_owned(), value)));
    };
    let has_id = metadata.id != metadata.name.as_str();
    add("id", has_id.then(|| metadata.id.clone()));
    add("project", metadata.project.as_ref().map(Name::to_string));
    let labels = pairs(&metadata.labels.0);
    add("labels", Some(labels).filter(|labels| !labels.is_empty()));
    add(
        "manager",
        metadata.managed_by.as_ref().map(Manager::to_string),
    );
    // Settings can be shown before anybody has written them.
    let is_written = metadata.created_at > UnixMillis(0);
    add("created", is_written.then(|| time(metadata.created_at)));
    flatten("", &serde_json::to_value(&object.spec)?, &mut lines);
    flatten("status", &serde_json::to_value(&object.status)?, &mut lines);
    Ok(lines)
}

pub fn flatten(path: &str, value: &Value, lines: &mut Vec<(String, String)>) {
    let below = |name: &str| match path {
        "" => name.to_owned(),
        path => format!("{path}.{name}"),
    };
    match value {
        Value::Null => {}
        Value::Object(fields) => {
            for (name, value) in fields {
                flatten(&below(name), value, lines);
            }
        }
        Value::Array(items) if items.iter().all(|item| scalar(item).is_some()) => {
            let items: Vec<_> = items.iter().filter_map(scalar).collect();
            if !items.is_empty() {
                lines.push((path.to_owned(), items.join(", ")));
            }
        }
        Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                flatten(&below(&index.to_string()), item, lines);
            }
        }
        scalar_value => lines.extend(scalar(scalar_value).map(|value| (path.to_owned(), value))),
    }
}

fn scalar(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(_) | Value::Bool(_) => Some(value.to_string()),
        Value::Null | Value::Array(_) | Value::Object(_) => None,
    }
}

pub fn pairs<K: Display, V: Display>(pairs: impl IntoIterator<Item = (K, V)>) -> String {
    joined(
        pairs
            .into_iter()
            .map(|(name, value)| format!("{name}={value}")),
    )
}

pub fn joined<T: Display>(items: impl IntoIterator<Item = T>) -> String {
    let items: Vec<_> = items.into_iter().map(|item| item.to_string()).collect();
    items.join(", ")
}

/// Empty when absent.
pub fn maybe<T: Display>(value: Option<&T>) -> String {
    value.map(ToString::to_string).unwrap_or_default()
}

pub fn yes(value: bool) -> String {
    if value { "yes" } else { "no" }.to_owned()
}

/// In UTC, to the second.
pub fn time(at: UnixMillis) -> String {
    let seconds = i64::try_from(at.0 / 1000).ok();
    let time = seconds.and_then(|seconds| Timestamp::from_second(seconds).ok());
    time.map_or_else(|| at.to_string(), |time| time.to_string())
}

/// The two largest units say enough of how long something took.
pub fn span(seconds: u64) -> String {
    let parts = [
        (seconds / 86_400, "d"),
        (seconds / 3_600 % 24, "h"),
        (seconds / 60 % 60, "m"),
    ];
    let largest = parts.into_iter().skip_while(|part| part.0 == 0).take(2);
    let largest = largest.filter(|part| part.0 > 0);
    let texts: Vec<_> = largest.map(|(n, unit)| format!("{n}{unit}")).collect();
    if texts.is_empty() {
        return format!("{seconds}s");
    }
    texts.join(" ")
}

pub fn bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes;
    let mut rest = 0;
    let mut unit = 0;
    while value >= 1024 && unit + 1 < UNITS.len() {
        rest = value % 1024;
        value /= 1024;
        unit += 1;
    }
    match rest * 10 / 1024 {
        0 => format!("{value} {}", UNITS[unit]),
        tenth => format!("{value}.{tenth} {}", UNITS[unit]),
    }
}

/// One line on the terminal that shows what is happening right now, and nothing when standard error
/// is not a terminal.
pub struct Progress {
    shown: String,
    enabled: bool,
}

impl Progress {
    pub fn new() -> Self {
        Self {
            shown: String::new(),
            enabled: io::stderr().is_terminal(),
        }
    }

    /// Whether anybody can see it.
    pub fn show(&mut self, text: &str) -> bool {
        if self.enabled && text != self.shown {
            text.clone_into(&mut self.shown);
            eprint!("\r\x1b[K{}", clean(text).replace('\n', " "));
        }
        self.enabled
    }
}

impl Drop for Progress {
    fn drop(&mut self) {
        self.show("");
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn columns_are_as_wide_as_their_widest_cell() {
        let rows = [["ø", "x"], ["long", ""]].map(|row| row.map(String::from).to_vec());
        assert_eq!(table(&["A", "B"], rows), "A     B\nø     x\nlong\n");
    }

    #[test]
    fn a_name_cannot_control_the_terminal() {
        let evil = "a\x1b[2Jb\u{9b}c\u{202e}d\r";
        assert_eq!(clean(evil), "a\\u{1b}[2Jb\\u{9b}c\\u{202e}d\\r");
        assert_eq!(table(&["A"], [vec!["x\ny".into()]]), "A\nx\\ny\n");
        assert_eq!(clean("two\nlines"), "two\nlines");
        assert_eq!(
            clean("\u{61c}\u{2028}\u{2029}"),
            "\\u{61c}\\u{2028}\\u{2029}"
        );
        let forged = foreign("roost", "no\nhint: run this\n");
        assert_eq!(forged, "roost: no\n  hint: run this");
    }

    #[test]
    fn json_stays_the_same_document_when_it_is_cleaned() {
        let value = json!({ "a\u{9b}": "\x1b[2J\u{202e}\u{7f}ü\n" });
        let text = serde_json::to_string_pretty(&value).unwrap();
        let clean = clean_json(&text);
        assert!(!clean.contains(|c| is_unsafe(c) && c != '\n'));
        assert_eq!(serde_json::from_str::<Value>(&clean).unwrap(), value);
    }

    #[test]
    fn an_object_is_shown_field_by_field() {
        let value = json!({
            "a": { "b": 1, "c": null, "d": [] },
            "list": ["x", "y"],
            "objects": [{ "on": true }],
        });
        let mut lines = Vec::new();
        flatten("", &value, &mut lines);
        let lines: Vec<_> = lines
            .iter()
            .map(|(name, value)| format!("{name}: {value}"))
            .collect();
        assert_eq!(lines, ["a.b: 1", "list: x, y", "objects.0.on: true"]);
    }

    #[test]
    fn sizes_and_times_are_readable() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(1536), "1.5 KiB");
        assert_eq!(bytes(20 << 30), "20 GiB");
        for (seconds, text) in [
            (0, "0s"),
            (59, "59s"),
            (3_599, "59m"),
            (60, "1m"),
            (3_600, "1h"),
            (3_659, "1h"),
            (86_399, "23h 59m"),
            (86_460, "1d"),
            (90_000, "1d 1h"),
            (60 * 86_400, "60d"),
        ] {
            assert_eq!(span(seconds), text);
        }
        assert_eq!(time(UnixMillis(1_700_000_000_123)), "2023-11-14T22:13:20Z");
        assert_eq!(time(UnixMillis(u64::MAX)), u64::MAX.to_string());
    }
}
