use roost_api::{LogQuery, NoBody, ops};

use super::Which;
use crate::{
    app::App,
    output::{self, Format},
};

#[derive(Debug, clap::Args)]
pub struct Log {
    #[command(flatten)]
    which: Which,
    /// Show the run before the last one, such as one that ended when the VM crashed.
    #[arg(long)]
    previous: bool,
}

pub async fn log(app: &App, options: Log) -> anyhow::Result<()> {
    let which = &options.which;
    let query = LogQuery {
        project: which.project.clone(),
        previous: options.previous,
    };
    let client = app.client().await?;
    let log = client.call(&ops::VM_LOG, which.path(), query, NoBody);
    let log = log.await?;
    match app.format() {
        Format::Json => output::json(&log),
        Format::Table => output::raw(plain(&log.text).as_bytes()),
    }
}

/// The text without what is meant for a terminal, which a guest could use to deceive the reader.
/// Firmware and boot menus draw with the cursor instead of ending their lines.
fn plain(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut rest = text.chars().peekable();
    while let Some(c) = rest.next() {
        match c {
            '\u{1b}' => match rest.next() {
                Some('[') => {
                    let end = rest.find(|c| !matches!(c, ' '..='?'));
                    if matches!(end, Some('H' | 'f')) && !plain.is_empty() && !plain.ends_with('\n')
                    {
                        plain.push('\n');
                    }
                }
                // A title or something like it. One that never ends takes only its line.
                Some(']' | 'P' | 'X' | '^' | '_') => {
                    while let Some(c) = rest.next_if(|c| *c != '\n') {
                        if c == '\u{7}' || c == '\u{1b}' && rest.next_if_eq(&'\\').is_some() {
                            break;
                        }
                    }
                }
                Some(' '..='/') => drop(rest.next()),
                _ => {}
            },
            '\n' | '\t' => plain.push(c),
            c if output::is_unsafe(c) => {}
            c => plain.push(c),
        }
    }
    if !plain.is_empty() && !plain.ends_with('\n') {
        plain.push('\n');
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_guest_says_to_the_terminal_is_left_out() {
        for (text, expected) in [
            ("", ""),
            ("login: ", "login: \n"),
            ("[  0.1]\tup\r\nnext\r\n", "[  0.1]\tup\nnext\n"),
            (
                "[\x1b[0;32m  OK  \x1b[0m] Started\r\n",
                "[  OK  ] Started\n",
            ),
            (
                "\x1b[2J\x1b[1;1HBdsDxe\x1b[5;1Hstarting",
                "BdsDxe\nstarting\n",
            ),
            ("a\x1b]0;title\x07b\x1b]52;c;aGk=\x1b\\c", "abc\n"),
            ("a\x1b]0;never ends\npanic\n", "a\npanic\n"),
            ("a\x1b(Bb\x1b=c\x1b7d\x08\x7f\u{202e}e\u{9b}", "abcde\n"),
            ("end\x1b", "end\n"),
            ("end\x1b[1;", "end\n"),
        ] {
            assert_eq!(plain(text), expected, "{text:?}");
        }
    }
}
