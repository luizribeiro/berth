use iocraft::prelude::Color;

use crate::{
    metrics::{History, Metric, Summary},
    style::*,
};

struct Chart {
    title: &'static str,
    color: Color,
    metric: fn(&Summary) -> Metric,
    value: String,
    legend: String,
    scale: Option<f64>,
}

fn throughput(n: Option<f64>) -> String {
    n.map(|v| format!("{}/s", size(Some(v))))
        .unwrap_or_else(|| "—".into())
}

fn charts(s: &Summary) -> [Chart; 4] {
    let pair = |caption: &str, total: Option<f64>, first: f64| {
        total
            .map(|t| {
                format!(
                    "{caption} {}  ↑ {}",
                    size(Some(first)),
                    size(Some(t - first))
                )
            })
            .unwrap_or_else(|| "No samples".into())
    };
    [
        Chart {
            title: "CPU",
            color: CPU,
            metric: |s| s.cpu,
            value: pct(s.cpu.value),
            legend: if s.threads == 0 {
                "Waiting for samples".into()
            } else {
                format!("{} threads", s.threads)
            },
            scale: Some(100.),
        },
        Chart {
            title: "MEMORY",
            color: BLUE,
            metric: |s| s.memory,
            value: pct(s.memory.value),
            legend: if s.capacity > 0. {
                format!("{} / {}", size(Some(s.used)), size(Some(s.capacity)))
            } else {
                "No samples".into()
            },
            scale: Some(100.),
        },
        Chart {
            title: "DISK",
            color: LILAC,
            metric: |s| s.disk,
            value: throughput(s.disk.value),
            legend: s
                .disk
                .value
                .map(|total| format!("R {}  W {}", size(Some(s.read)), size(Some(total - s.read))))
                .unwrap_or_else(|| "No samples".into()),
            scale: None,
        },
        Chart {
            title: "NET",
            color: GOLD,
            metric: |s| s.network,
            value: throughput(s.network.value),
            legend: pair("↓", s.network.value, s.rx),
            scale: None,
        },
    ]
}

pub fn render(history: &History, total: usize, width: usize, height: usize) -> Vec<Line> {
    let Some(s) = history.0.back() else {
        return Vec::new();
    };
    let mut lines = vec![Line::default(); height + 2];
    for (i, chart) in charts(s).iter().enumerate() {
        let end = width * (i + 1) / 4;
        let span = end - width * i / 4;
        let w = span - 3;
        let usage = (chart.metric)(s);
        let samples: Vec<_> = history
            .0
            .iter()
            .rev()
            .take(w)
            .map(|p| (chart.metric)(p).value)
            .collect();
        let max = chart
            .scale
            .unwrap_or_else(|| samples.iter().flatten().copied().fold(1.0, f64::max) * 1.08);
        for (y, line) in lines.iter_mut().enumerate() {
            if i > 0 {
                line.add(EDGE, "│");
            } else {
                line.pad(1);
            }
            line.pad(1);
            if y == 0 {
                line.bold(chart.color, chart.title);
                line.to(end - 1 - chart.value.len())
                    .bold(TEXT, &chart.value);
            } else if y <= height {
                let gap = w - samples.len();
                if y == height {
                    line.add(EDGE, "·".repeat(gap));
                } else {
                    line.pad(gap);
                }
                let tint = chart.color;
                let blocks: String = samples
                    .iter()
                    .rev()
                    .map(|value| {
                        let Some(n) = value else { return ' ' };
                        let level = (n / max * height as f64 - (height - y) as f64) * 8.;
                        let level = if y == height { level.max(1.) } else { level };
                        [
                            ' ',
                            '▁',
                            '▂',
                            '▃',
                            '▄',
                            '▅',
                            '▆',
                            '▇',
                            if y == height && height > 1 && level > 9. {
                                '▒'
                            } else {
                                '█'
                            },
                        ][level.round().clamp(0., 8.) as usize]
                    })
                    .collect();
                line.add(tint, blocks);
            } else {
                let coverage = if usage.count < total || w >= 25 {
                    format!("{}/{total}", usage.count)
                } else {
                    String::new()
                };
                let room = w.saturating_sub(coverage.len() + usize::from(!coverage.is_empty()));
                let compact = chart
                    .legend
                    .replace("  ", " ")
                    .replace("R ", "R")
                    .replace("W ", "W")
                    .replace("↓ ", "↓")
                    .replace("↑ ", "↑");
                let legend = if chart.legend.chars().count() > room {
                    &compact
                } else {
                    &chart.legend
                };
                line.field(room, DIM, legend, false)
                    .to(end - 1 - coverage.len());
                line.add(if usage.count < total { GOLD } else { DIM }, coverage);
            }
            line.to(end);
        }
    }
    lines
}
