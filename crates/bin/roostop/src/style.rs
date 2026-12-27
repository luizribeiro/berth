use iocraft::prelude::*;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

pub const EDGE: Color = Color::DarkGrey;
pub const DIM: Color = Color::DarkGrey;
pub const TEXT: Color = Color::Reset;
pub const CPU: Color = Color::DarkCyan;
pub const BLUE: Color = Color::DarkBlue;
pub const LILAC: Color = Color::DarkMagenta;
pub const GOLD: Color = Color::DarkYellow;
pub const RED: Color = Color::DarkRed;

pub fn clean(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_control() || matches!(c,'\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                '�'
            } else {
                c
            }
        })
        .collect()
}

fn fit(s: &mut String, width: usize) {
    if s.width() <= width {
        return;
    }
    if width == 0 {
        s.clear();
        return;
    }
    let mut used = 0;
    for (at, c) in s.char_indices() {
        used += c.width().unwrap_or_default();
        if used >= width {
            s.truncate(at);
            break;
        }
    }
    s.push('…');
}

#[derive(Clone, Default)]
pub struct Line {
    pub parts: Vec<MixedTextContent>,
    pub len: usize,
}

impl Line {
    pub fn add(&mut self, color: Color, text: impl AsRef<str>) -> &mut Self {
        self.push_clean(color, clean(text.as_ref()))
    }
    fn push_clean(&mut self, color: Color, value: String) -> &mut Self {
        self.len += value.width();
        self.parts.push(MixedTextContent::new(value).color(color));
        self
    }
    pub fn bold(&mut self, color: Color, text: impl AsRef<str>) -> &mut Self {
        self.add(color, text);
        if let Some(last) = self.parts.last_mut() {
            last.weight = Weight::Bold;
        }
        self
    }
    pub fn pad(&mut self, n: usize) -> &mut Self {
        self.push_clean(DIM, " ".repeat(n))
    }
    pub fn to(&mut self, end: usize) -> &mut Self {
        self.pad(end.saturating_sub(self.len))
    }
    pub fn field(
        &mut self,
        width: usize,
        color: Color,
        text: impl AsRef<str>,
        right: bool,
    ) -> &mut Self {
        let mut text = clean(text.as_ref());
        fit(&mut text, width);
        let pad = width.saturating_sub(text.width());
        if right {
            self.pad(pad);
        }
        self.push_clean(color, text);
        if !right {
            self.pad(pad);
        }
        self
    }
    pub fn clip(&mut self, width: usize) {
        if self.len <= width {
            return;
        }
        let mut left = width;
        self.parts.retain_mut(|p| {
            if left == 0 {
                return false;
            }
            fit(&mut p.text, left);
            left = left.saturating_sub(p.text.width());
            true
        });
        self.len = width - left;
    }
}

pub fn pct(value: Option<f64>) -> String {
    value
        .map(|v| {
            if v >= 100.0 {
                format!("{v:.0}%")
            } else {
                format!("{v:.1}%")
            }
        })
        .unwrap_or_else(|| "—".into())
}

pub fn size(v: Option<f64>) -> String {
    let Some(mut n) = v else { return "—".into() };
    let mut unit = "B";
    for u in ["K", "M", "G", "T", "P", "E"] {
        if n < 1024. {
            break;
        }
        n /= 1024.;
        unit = u;
    }
    if n < 100. && unit != "B" {
        format!("{n:.1}{unit}")
    } else {
        format!("{n:.0}{unit}")
    }
}

pub fn spark(values: &std::collections::VecDeque<Option<f64>>, width: usize, max: f64) -> String {
    let mut out = " ".repeat(width.saturating_sub(values.len()));
    for v in values.iter().skip(values.len().saturating_sub(width)) {
        out.push(
            v.map(|v| {
                ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█']
                    [(v / max * 7.).round().clamp(0., 7.) as usize]
            })
            .unwrap_or('·'),
        );
    }
    out
}

pub fn meter(line: &mut Line, width: usize, value: Option<f64>, color: Color) {
    let Some(n) = value else {
        line.add(EDGE, "─".repeat(width));
        return;
    };
    let count = (n.clamp(0., 100.) * width as f64 / 100.).round() as usize;
    line.add(
        if n >= 95. {
            RED
        } else if n >= 85. {
            GOLD
        } else {
            color
        },
        "━".repeat(count),
    );
    line.add(EDGE, "┄".repeat(width - count));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn field_and_line_clipping_respect_display_width_after_cleaning() {
        let mut line = Line::default();
        line.field(5, CPU, "\x1b中\nxyz", false);
        assert_eq!(line.parts[0].text, "�中�…");
        line.clip(3);
        assert_eq!(line.parts[0].text, "�…");
        assert_eq!(line.len, 2);
    }
}
