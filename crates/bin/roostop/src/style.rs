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

pub fn fit(s: &str, width: usize) -> String {
    if s.width() <= width {
        return s.to_owned();
    }
    if width == 0 {
        return String::new();
    }
    let mut used = 0;
    let mut out: String = s
        .chars()
        .take_while(|c| {
            used += c.width().unwrap_or_default();
            used < width
        })
        .collect();
    out.push('…');
    out
}

#[derive(Clone, Default)]
pub struct Line {
    pub parts: Vec<MixedTextContent>,
    pub len: usize,
}

impl Line {
    pub fn add(&mut self, color: Color, text: impl AsRef<str>) -> &mut Self {
        let value = clean(text.as_ref());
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
        self.add(DIM, " ".repeat(n))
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
        let text = fit(&clean(text.as_ref()), width);
        let pad = width.saturating_sub(text.width());
        if right {
            self.pad(pad);
        }
        self.add(color, text);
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
            p.text = fit(&p.text, left);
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
