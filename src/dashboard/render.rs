use super::{PERCENTILES, View};
use inferwhy::Schedule;
use ratatui::{
    Frame,
    layout::{
        Constraint::{Fill, Length, Percentage},
        Layout, Rect,
    },
    style::{Color, Stylize},
    symbols::Marker,
    text::{Line, Span},
    widgets::{Axis, Block, BorderType, Chart, Dataset, GraphType, Paragraph, Sparkline, Wrap},
};

const AQUA: Color = Color::Cyan;
const GOLD: Color = Color::Yellow;
const BLUE: Color = Color::LightBlue;
const MUTED: Color = Color::DarkGray;

fn panel(title: String, color: Color) -> Block<'static> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(MUTED)
        .title(format!(" {title} ").fg(color).bold())
}

fn number(value: Option<f64>, suffix: &str) -> String {
    value.map_or_else(|| "n/a".into(), |n| format!("{n:.1}{suffix}"))
}

const SPAN: f64 = 20.;

// Align the queue with the latency plots. Keep a short spike visible even
// when multiple server samples fall in a single terminal column.
fn queue_bins(view: &View, width: usize) -> Vec<Option<u64>> {
    let left = view.elapsed().max(SPAN) - SPAN;
    let mut bins = vec![None; width];
    for point in &view.points {
        if point.elapsed < left || width == 0 {
            continue;
        }
        let i = (((point.elapsed - left) / SPAN) * width as f64) as usize;
        if let Some(n) = point.waiting {
            let col = &mut bins[i.min(width - 1)];
            *col = Some(n.max(col.unwrap_or_default()));
        }
    }
    bins
}

fn queue_chart(frame: &mut Frame<'_>, area: Rect, view: &View) {
    let data = queue_bins(view, area.width as usize);
    let max = data.iter().flatten().copied().max().unwrap_or(0);
    if max == 0 {
        let label = if data.iter().any(Option::is_some) {
            "No waiting requests sampled"
        } else {
            "Waiting count unavailable"
        };
        let pad = area.height.saturating_sub(1) / 2;
        frame.render_widget(
            Paragraph::new(format!("{}{label}", "\n".repeat(pad as usize)))
                .centered()
                .fg(MUTED),
            area,
        );
        return;
    }
    // Scale before rendering so arbitrary Prometheus values cannot overflow.
    let heights = data
        .into_iter()
        .map(|v| v.map(|n| ((n as f64 / max as f64) * 1000.).round() as u64));
    frame.render_widget(
        Sparkline::default()
            .data(heights)
            .absent_value_symbol(" ")
            .fg(GOLD),
        area,
    );
}

fn latency_chart(
    frame: &mut Frame<'_>,
    area: Rect,
    view: &View,
    index: usize,
    is_first: bool,
    color: Color,
) {
    let right = view.elapsed().max(SPAN);
    let left = right - SPAN;
    let mut line = Vec::new();
    let mut latest = Vec::new();
    for point in view.points.iter().filter(|p| p.elapsed >= left) {
        let values = if is_first { point.first } else { point.end };
        if let Some(value) = values[index] {
            line.push((point.elapsed, value));
        }
        if let Some((first, end)) = point.latest {
            latest.push((point.elapsed, if is_first { first } else { end }));
        }
    }
    if line.is_empty() {
        let pad = area.height.saturating_sub(1) / 2;
        frame.render_widget(
            Paragraph::new(format!("{}Awaiting completions", "\n".repeat(pad as usize)))
                .centered()
                .fg(MUTED),
            area,
        );
        return;
    }
    let max = line
        .iter()
        .chain(&latest)
        .map(|(_, v)| *v)
        .fold(1., f64::max);
    let step = if max < 50. {
        10.
    } else if max < 250. {
        20.
    } else {
        100.
    };
    let top = (max * 1.05 / step).ceil() * step;
    let series = vec![
        Dataset::default()
            .marker(Marker::Dot)
            .fg(MUTED)
            .data(&latest),
        Dataset::default()
            .marker(Marker::Braille)
            .graph_type(GraphType::Line)
            .fg(color)
            .data(&line),
    ];
    let x = Axis::default()
        .bounds([left, right])
        .labels([
            format!("{left:.0}s"),
            format!("{:.0}s", left + SPAN / 2.),
            format!("{right:.0}s"),
        ])
        .fg(MUTED);
    let y = Axis::default()
        .bounds([0., top])
        .labels([
            "0".to_string(),
            format!("{:.0}", top / 2.),
            format!("{top:.0}"),
        ])
        .fg(MUTED);
    frame.render_widget(Chart::new(series).x_axis(x).y_axis(y), area);
}

fn meter(name: &str, value: Option<f64>, color: Color) -> Line<'static> {
    let bars = (value.unwrap_or(0.) / 5.).round().clamp(0., 20.) as usize;
    Line::from(vec![
        Span::raw(format!(" {name:<5} ")),
        "━".repeat(bars).fg(color),
        "─".repeat(20 - bars).fg(MUTED),
        format!("{:>8}", number(value, "%")).fg(color),
    ])
}

pub(super) fn draw(
    frame: &mut Frame<'_>,
    view: &View,
    plan: Schedule,
    cap: u32,
    index: usize,
    frozen: bool,
) {
    let area = frame.area();
    let c = &view.counts;
    let t = &c.telemetry;
    let elapsed = view.elapsed();
    let duration = plan.duration_seconds;
    let rate = plan.requests_per_second;
    let state = if frozen {
        "FROZEN · load continues"
    } else if c.start.is_none() {
        "WARMUP"
    } else if elapsed >= f64::from(duration) {
        "DRAINING"
    } else {
        "LIVE"
    };
    let point = view.points.back();
    let first = number(point.and_then(|p| p.first[index]), " ms");
    let end = number(point.and_then(|p| p.end[index]), " ms");
    let waiting = t.peak_waiting.map_or("n/a".to_owned(), |n| n.to_string());
    let busy = t.peak_gpu_busy_percent.map(f64::from);
    let p = PERCENTILES[index];
    let (message, warning) = view.signal();
    let skipped = c.skipped + c.missed;
    let signal_color = if warning { GOLD } else { AQUA };
    if area.width < 76 || area.height < 22 {
        let lines = vec![
            Line::from("inferwhy  ·  q quit".fg(AQUA).bold()),
            Line::from(format!("{state}  {elapsed:.1}/{duration}s")),
            Line::from(format!(
                "Done {}   Skipped {skipped}   Errors {}",
                c.successes, c.errors
            )),
            Line::from(format!("p{p}   First {first}   End {end}")),
            Line::from(format!("GPU {}   Queue {waiting}", number(busy, "%"))),
            Line::from(message.fg(signal_color)),
            Line::from("Resize to 76 × 22 for charts."),
        ];
        frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }), area);
        return;
    }

    let [header, status, tiles, latency, device, signal, keys] = Layout::vertical([
        Length(1),
        Length(1),
        Length(3),
        Fill(1),
        Length(7),
        Length(2),
        Length(1),
    ])
    .areas(area);
    frame.render_widget(
        Line::from(vec![
            " inferwhy ".black().on_cyan().bold(),
            format!("  {state}  ")
                .fg(if frozen { GOLD } else { AQUA })
                .bold(),
            format!("{elapsed:.1} / {duration}s   {rate} req/s   cap {cap}").into(),
        ]),
        header,
    );
    let ratio = (elapsed / f64::from(duration)).clamp(0., 1.);
    let done = (ratio * f64::from(status.width)) as usize;
    frame.render_widget(
        Line::from(vec![
            "━".repeat(done).fg(AQUA),
            "─".repeat(usize::from(status.width) - done).fg(MUTED),
        ]),
        status,
    );

    let token_rate =
        (!c.missing_usage && c.successes > 0 && elapsed > 0.).then(|| c.tokens as f64 / elapsed);
    let values = [
        (
            "Completed",
            format!("{} / {}", c.successes, rate * duration),
            AQUA,
        ),
        ("Avg tok/s", number(token_rate, ""), BLUE),
        ("In flight", format!("{} / {cap}", c.active), Color::White),
        (
            "Skipped",
            skipped.to_string(),
            if skipped > 0 { GOLD } else { Color::White },
        ),
        (
            "Errors",
            c.errors.to_string(),
            if c.errors > 0 {
                Color::LightRed
            } else {
                Color::White
            },
        ),
    ];
    for (rect, (name, value, color)) in Layout::horizontal([Fill(1); 5])
        .split(tiles)
        .iter()
        .zip(values)
    {
        frame.render_widget(
            Paragraph::new(value.bold())
                .centered()
                .block(panel(name.into(), color)),
            *rect,
        );
    }

    let [l, r] = Layout::horizontal([Percentage(50), Percentage(50)]).areas(latency);
    for (rect, title, val, color, is_first) in [
        (l, "First output", first, AQUA, true),
        (r, "End to end", end, BLUE, false),
    ] {
        let block = panel(format!("{title}  p{p}  {val}"), color);
        let inner = block.inner(rect);
        frame.render_widget(block, rect);
        latency_chart(frame, inner, view, index, is_first, color);
    }

    let [queue, gpu] = Layout::horizontal([Percentage(50), Percentage(50)]).areas(device);
    let running = t.peak_running.map_or("n/a".to_owned(), |v| v.to_string());
    let block = panel(
        format!("Server  {running} running  {waiting} waiting"),
        GOLD,
    );
    let inside = block.inner(queue);
    frame.render_widget(block, queue);
    let [chart, cache] = Layout::vertical([Fill(1), Length(1)]).areas(inside);
    queue_chart(frame, chart, view);
    frame.render_widget(meter("KV", t.peak_kv_percent, GOLD), cache);

    let info = vec![
        meter("Busy", busy, AQUA),
        meter("VRAM", t.peak_vram_percent, BLUE),
        Line::from(format!(" Power   {}", number(t.peak_power_w, " W"))),
        Line::default(),
        Line::from(format!(" Rolling latency   {} / 100", c.recent.len())),
    ];
    frame.render_widget(
        Paragraph::new(info).block(panel("GPU · whole device".into(), AQUA)),
        gpu,
    );

    frame.render_widget(
        Paragraph::new(Line::from(vec![
            "  › ".fg(signal_color).bold(),
            message.fg(signal_color),
        ]))
        .wrap(Wrap { trim: true }),
        signal,
    );
    frame.render_widget(
        Line::from(vec![
            " p ".black().on_cyan(),
            " percentile   ".into(),
            " space ".black().on_cyan(),
            if frozen {
                " resume view   ".into()
            } else {
                " freeze view   ".into()
            },
            " q ".black().on_cyan(),
            " cancel   ".into(),
            "• latest    ━ percentile".fg(BLUE),
        ]),
        keys,
    );
}
