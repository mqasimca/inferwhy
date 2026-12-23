//! An interactive observer of the regular load engine. No payloads or identifiers.
mod render;

use crate::{BenchOptions, Target, engine};
use inferwhy::{Failure, Report, Schedule, stream::Sample, telemetry::Telemetry};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use std::{
    collections::VecDeque,
    io::{self, IsTerminal},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

const WINDOW: usize = 100;
const HISTORY: usize = 160;
const REFRESH: Duration = Duration::from_millis(250);
const PERCENTILES: [usize; 3] = [50, 95, 99];

#[derive(Default, Clone)]
pub struct Live(Arc<Mutex<Counters>>);

#[derive(Default, Clone)]
struct Counters {
    start: Option<Instant>,
    active: u32,
    successes: u32,
    errors: u32,
    skipped: u32,
    missed: u32,
    tokens: u64,
    missing_usage: bool,
    recent: VecDeque<(f64, f64)>,
    telemetry: Telemetry,
    sampled: Option<Instant>,
    last_skip: Option<Instant>,
    last_miss: Option<Instant>,
    last_error: Option<Instant>,
}

impl Live {
    fn lock(&self) -> MutexGuard<'_, Counters> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
    pub fn start(&self, at: Instant) {
        self.lock().start = Some(at);
    }
    pub fn dispatched(&self) {
        self.lock().active += 1;
    }
    pub fn skipped(&self, reason: Failure) {
        let mut c = self.lock();
        if reason == Failure::SchedulerMiss {
            c.missed += 1;
            c.last_miss = Some(Instant::now());
        } else {
            c.skipped += 1;
            c.last_skip = Some(Instant::now());
        }
    }
    pub fn finished(&self, result: &Result<Sample, Failure>) {
        let mut c = self.lock();
        c.active -= 1;
        match result {
            Err(_) => {
                c.errors += 1;
                c.last_error = Some(Instant::now());
            }
            Ok(s) => {
                c.successes += 1;
                if let Some(n) = s.completion_tokens {
                    c.tokens += u64::from(n);
                } else {
                    c.missing_usage = true;
                }
                if c.recent.len() == WINDOW {
                    c.recent.pop_front();
                }
                c.recent.push_back((s.first_ms, s.elapsed_ms));
            }
        }
    }
    pub fn sample(&self, sample: Telemetry) {
        let mut c = self.lock();
        c.telemetry = sample;
        c.sampled = Some(Instant::now());
    }
}

#[derive(Clone, Default)]
struct Point {
    first: [Option<f64>; 3],
    end: [Option<f64>; 3],
    waiting: Option<u64>,
    elapsed: f64,
    latest: Option<(f64, f64)>,
}

fn percentiles(mut samples: Vec<f64>) -> [Option<f64>; 3] {
    if samples.is_empty() {
        return [None; 3];
    }
    samples.sort_by(f64::total_cmp);
    PERCENTILES.map(|p| Some(samples[(samples.len() * p).div_ceil(100) - 1]))
}

#[derive(Default, Clone)]
struct View {
    now: Option<Instant>,
    counts: Counters,
    points: VecDeque<Point>,
}

impl View {
    fn refresh(&mut self, live: &Live) {
        // Clone a bounded window before sorting so rendering never holds the lock.
        let previous = self.counts.successes;
        self.counts = live.lock().clone();
        self.now = Some(Instant::now());
        let c = &mut self.counts;
        if c.start.is_none() {
            return;
        }
        if c.sampled
            .is_none_or(|at| at.elapsed() > Duration::from_secs(1))
        {
            c.telemetry = Telemetry::default();
        }
        if self.points.len() == HISTORY {
            self.points.pop_front();
        }
        self.points.push_back(Point {
            first: percentiles(c.recent.iter().map(|s| s.0).collect()),
            end: percentiles(c.recent.iter().map(|s| s.1).collect()),
            waiting: c.telemetry.peak_waiting,
            elapsed: self
                .now
                .zip(c.start)
                .map_or(0., |(n, s)| n.saturating_duration_since(s).as_secs_f64()),
            latest: if c.successes > previous {
                c.recent.back().copied()
            } else {
                None
            },
        });
    }
    fn elapsed(&self) -> f64 {
        self.now
            .zip(self.counts.start)
            .map_or(0., |(n, s)| n.saturating_duration_since(s).as_secs_f64())
    }
    fn signal(&self) -> (&'static str, bool) {
        let c = &self.counts;
        let t = &c.telemetry;
        let recent = |stamp: Option<Instant>| {
            self.now.zip(stamp).is_some_and(|(now, time)| {
                now.saturating_duration_since(time) < Duration::from_secs(3)
            })
        };
        if c.start.is_none() {
            return (
                "Preparing server and warmups. No measured requests yet.",
                false,
            );
        }
        if recent(c.last_error) {
            return (
                "Request errors. Inspect the final failure counts before tuning.",
                true,
            );
        }
        if recent(c.last_miss) {
            return (
                "Missed deadlines. Check client load or reduce the arrival rate.",
                true,
            );
        }
        let queue = t.peak_waiting.is_some_and(|n| n > 0);
        if queue && recent(c.last_skip) {
            return (
                "Server queue + client cap reached. Retest at a lower request rate.",
                true,
            );
        }
        if recent(c.last_skip) {
            return (
                "Client cap reached. Check server headroom before raising the cap.",
                true,
            );
        }
        if t.peak_kv_percent.is_some_and(|n| n >= 90.) {
            return (
                "KV cache ≥90%. Try shorter prompts and check for preemptions.",
                true,
            );
        }
        if queue {
            return (
                "Server queue detected. Reduce offered load and compare latency.",
                true,
            );
        }
        if t.peak_vram_percent.is_some_and(|n| n >= 95.) {
            return (
                "VRAM ≥95%. Check reservations and competing workloads.",
                true,
            );
        }
        if t.peak_waiting.is_none() {
            return (
                "Queue unavailable. Check server metrics or the polling settings.",
                false,
            );
        }
        (
            "No queue in the latest sample. Watch for rising tail latency.",
            false,
        )
    }
}

struct Restore;
impl Drop for Restore {
    fn drop(&mut self) {
        ratatui::restore();
    }
}

pub async fn run(
    target: Target,
    options: BenchOptions,
    plan: Schedule,
    cap: u32,
) -> Result<Option<Report>, &'static str> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err("dashboard needs an interactive terminal. Use load for redirected output");
    }
    let count = plan.planned().ok_or("invalid schedule")?;
    let _guard = Restore;
    let mut terminal = ratatui::try_init().map_err(|_| "cannot initialize terminal")?;
    let live = Live::default();
    let observer = live.clone();
    let mut job = tokio::spawn(async move {
        engine::execute(&target, &options, count, cap, Some(plan), Some(observer)).await
    });
    let mut view = View::default();
    let mut frozen = None;
    let mut percentile = 1;
    let mut tick = tokio::time::interval(REFRESH);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let result = loop {
        tokio::select! {
            result=&mut job=>return result.map_err(|_|"load worker stopped")?.map(Some),
            _=tick.tick()=>{}
        }
        view.refresh(&live);
        if terminal
            .draw(|frame| {
                render::draw(
                    frame,
                    frozen.as_ref().unwrap_or(&view),
                    plan,
                    cap,
                    percentile,
                    frozen.is_some(),
                )
            })
            .is_err()
        {
            break Err("cannot draw dashboard");
        }
        let input = event::poll(Duration::ZERO).and_then(|ready| {
            if ready {
                event::read().map(Some)
            } else {
                Ok(None)
            }
        });
        match input {
            Ok(Some(Event::Key(key))) if key.kind == KeyEventKind::Press => match key.code {
                KeyCode::Char('q') | KeyCode::Esc => break Ok(None),
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    break Ok(None);
                }
                KeyCode::Char(' ') => {
                    frozen = if frozen.is_some() {
                        None
                    } else {
                        Some(view.clone())
                    };
                }
                KeyCode::Char('p') | KeyCode::Tab => {
                    percentile = (percentile + 1) % PERCENTILES.len()
                }
                _ => {}
            },
            Err(_) => break Err("cannot read dashboard input"),
            _ => {}
        }
    };
    job.abort();
    let _ = job.await;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn live() -> Live {
        let live = Live::default();
        live.start(Instant::now());
        live
    }

    #[test]
    fn rolling_percentiles_and_counters_are_independent() {
        let live = live();
        for n in 1..=120 {
            live.dispatched();
            live.finished(&Ok(Sample {
                first_ms: n as f64,
                elapsed_ms: 2. * n as f64,
                completion_tokens: Some(2),
                decode_ms_per_token: None,
            }));
        }
        live.skipped(Failure::AtCapacity);
        live.skipped(Failure::SchedulerMiss);
        live.dispatched();
        live.finished(&Err(Failure::Timeout));
        let mut view = View::default();
        view.refresh(&live);
        assert_eq!(view.points[0].first, [Some(70.), Some(115.), Some(119.)]);
        assert_eq!(view.points[0].end, [Some(140.), Some(230.), Some(238.)]);
        assert_eq!(view.counts.successes, 120);
        assert_eq!(view.counts.tokens, 240);
        assert_eq!(
            (view.counts.skipped, view.counts.missed, view.counts.errors),
            (1, 1, 1)
        );
        assert_eq!(view.counts.active, 0);
        assert!(view.signal().0.contains("errors"));
        view.refresh(&live);
        assert_eq!(view.points[1].latest, None);
    }

    #[test]
    fn unavailable_telemetry_expires_and_history_is_bounded() {
        let live = live();
        let mut view = View::default();
        live.sample(Telemetry {
            peak_waiting: Some(3),
            ..Telemetry::default()
        });
        view.refresh(&live);
        assert!(view.signal().0.contains("Server queue"));
        live.lock().sampled = Instant::now().checked_sub(Duration::from_secs(2));
        for _ in 0..=HISTORY {
            view.refresh(&live);
        }
        assert_eq!(view.points.len(), HISTORY);
        assert_eq!(view.points[0].waiting, None);
        assert!(view.signal().0.contains("unavailable"));
    }

    #[test]
    fn terminal_sizes_and_frozen_view() -> Result<(), std::convert::Infallible> {
        let live = live();
        live.sample(Telemetry {
            peak_waiting: Some(u64::MAX),
            ..Telemetry::default()
        });
        live.dispatched();
        live.finished(&Ok(Sample {
            first_ms: 5.,
            elapsed_ms: 10.,
            completion_tokens: None,
            decode_ms_per_token: None,
        }));
        let mut view = View::default();
        view.refresh(&live);
        assert!(view.counts.missing_usage);
        let frozen = view.clone();
        live.skipped(Failure::AtCapacity);
        view.refresh(&live);
        assert_eq!(frozen.counts.skipped, 0);
        assert!(view.signal().0.contains("client cap"));
        for (width, height) in [(1, 1), (64, 14), (76, 22), (98, 27), (180, 55)] {
            let mut term = Terminal::new(TestBackend::new(width, height))?;
            let plan = Schedule {
                duration_seconds: 10,
                requests_per_second: 4,
                timeout_seconds: 10,
            };
            term.draw(|f| render::draw(f, &frozen, plan, 2, 2, true))?;
            let text = term
                .backend()
                .buffer()
                .content()
                .iter()
                .map(|c| c.symbol())
                .collect::<String>();
            if width >= 76 {
                assert!(text.contains("p99") && text.contains("FROZEN") && text.contains("n/a"));
            } else if width == 64 {
                assert!(text.contains("Resize"));
            }
        }
        Ok(())
    }
}
