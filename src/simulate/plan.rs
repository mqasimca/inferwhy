//! Deterministic offsets and request shapes. No clocks or server inputs.
use clap::ValueEnum;
use serde::Serialize;

#[derive(ValueEnum, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum Profile {
    Mixed,
    Short,
    LongPrompt,
    LongOutput,
}

#[derive(ValueEnum, Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Arrival {
    Poisson,
    Fixed,
    Burst,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Steady,
    Baseline,
    Burst,
    Recovery,
}

#[derive(clap::Args, Serialize)]
pub struct Settings {
    /// Request mix. Mixed draws short, long-prompt and long-output in a 2:1:1 ratio
    #[arg(long, value_enum, default_value = "mixed")]
    pub profile: Profile,
    /// Burst triples the base rate in the middle third
    #[arg(long, value_enum, default_value = "poisson")]
    pub arrival: Arrival,
    /// Base or mean arrival rate in requests per second
    #[arg(long,default_value_t=5,value_parser=clap::value_parser!(u32).range(1..=200))]
    pub rps: u32,
    /// Seconds of scheduled traffic
    #[arg(long,default_value_t=30,value_parser=clap::value_parser!(u32).range(1..=3600))]
    pub duration: u32,
    /// Seed for the timing and workload streams
    #[arg(long, default_value_t = 42)]
    pub seed: u32,
    /// In-flight client cap
    #[arg(short='c',long,default_value_t=4,value_parser=clap::value_parser!(u32).range(1..=128))]
    pub concurrency: u32,
}

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub offset_us: u64,
    pub phase: Phase,
    pub class: &'static str,
    pub prompt_repeats: u32,
    pub max_tokens: u32,
}

// SplitMix64. Independent sequences keep arrival timing stable across profiles.
struct Random(u64);
impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e3779b97f4a7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58476d1ce4e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d049bb133111eb);
        z ^ (z >> 31)
    }
    fn exponential(&mut self) -> f64 {
        let u = ((self.next() >> 12) as f64 + 0.5) / (1u64 << 52) as f64;
        -u.ln()
    }
}

pub fn generate(p: &Settings) -> Result<Vec<Event>, &'static str> {
    let burst = p.arrival == Arrival::Burst;
    if burst && p.duration < 3 {
        return Err("burst needs at least 3 seconds");
    }
    let third = p.duration / 3;
    let count = p.rps * (p.duration + if burst { 2 * third } else { 0 });
    const LIMIT: &str = "limit the simulation to 100000 arrivals";
    if count > 100_000 {
        return Err(LIMIT);
    }
    let mut timing = Random(p.seed.into());
    let mut mix = Random(u64::from(p.seed) ^ 0xd1b54a32d192ed03);
    let mut events = Vec::with_capacity(count as usize);
    let mut add = |offset_us, phase| {
        let (class, prompt_repeats, max_tokens) = match p.profile {
            Profile::Mixed => match mix.next() >> 62 {
                2 => ("long-prompt", 32, 16),
                3 => ("long-output", 1, 64),
                _ => ("short", 1, 16),
            },
            Profile::Short => ("short", 1, 16),
            Profile::LongPrompt => ("long-prompt", 32, 16),
            Profile::LongOutput => ("long-output", 1, 64),
        };
        events.push(Event {
            offset_us,
            phase,
            class,
            prompt_repeats,
            max_tokens,
        });
    };
    if p.arrival == Arrival::Poisson {
        let mut seconds = 0.;
        for n in 0..=100_000 {
            seconds += timing.exponential() / f64::from(p.rps);
            if seconds >= f64::from(p.duration) {
                break;
            }
            if n == 100_000 {
                return Err(LIMIT);
            }
            add((seconds * 1e6) as u64, Phase::Steady);
        }
    } else {
        for sec in 0..p.duration {
            let (phase, rate) = if !burst {
                (Phase::Steady, p.rps)
            } else if sec < third {
                (Phase::Baseline, p.rps)
            } else if sec < 2 * third {
                (Phase::Burst, 3 * p.rps)
            } else {
                (Phase::Recovery, p.rps)
            };
            for i in 0..rate {
                add(
                    u64::from(sec) * 1_000_000 + u64::from(i) * 1_000_000 / u64::from(rate),
                    phase,
                );
            }
        }
    }
    if events.is_empty() {
        return Err("no arrivals for this seed, increase duration or rate");
    }
    Ok(events)
}
