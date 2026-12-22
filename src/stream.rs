//! Bounded SSE decoding. Only durations and usage counters survive the stream.
use crate::Failure;
use serde_json::Value;
use std::time::Duration;

#[derive(Debug, Default)]
pub struct Stream {
    pending: Vec<u8>,
    event: Vec<u8>,
    first: Option<Duration>,
    last: Option<Duration>,
    usage: Option<u32>,
    done: bool,
}

#[derive(Debug)]
pub struct Sample {
    pub first_ms: f64,
    pub elapsed_ms: f64,
    pub completion_tokens: Option<u32>,
    pub decode_ms_per_token: Option<f64>,
}

impl Stream {
    pub fn push(&mut self, mut chunk: &[u8], at: Duration) -> Result<bool, Failure> {
        const LIMIT: usize = 1024 * 1024;
        while !chunk.is_empty() && !self.done {
            let n = chunk
                .iter()
                .position(|b| *b == b'\n')
                .map_or(chunk.len(), |p| p + 1);
            if self.pending.len() + self.event.len() + n > LIMIT {
                return Err(Failure::Protocol);
            }
            self.pending.extend_from_slice(&chunk[..n]);
            chunk = &chunk[n..];
            if self.pending.last() != Some(&b'\n') {
                break;
            }
            self.pending.pop();
            if self.pending.last() == Some(&b'\r') {
                self.pending.pop();
            }
            if self.pending.is_empty() && !self.event.is_empty() {
                self.process(at)?;
                self.event.clear();
            } else if let Some(data) = self.pending.strip_prefix(b"data:") {
                if !self.event.is_empty() {
                    self.event.push(b'\n');
                }
                self.event.extend_from_slice(data.trim_ascii_start());
            }
            self.pending.clear();
        }
        Ok(self.done)
    }

    fn process(&mut self, at: Duration) -> Result<(), Failure> {
        if self.event.trim_ascii() == b"[DONE]" {
            self.done = true;
            return Ok(());
        }
        let v: Value = serde_json::from_slice(&self.event).map_err(|_| Failure::Protocol)?;
        if !v["error"].is_null() {
            return Err(Failure::Server);
        }
        if let Some(n) = v["usage"]["completion_tokens"].as_u64() {
            self.usage = Some(u32::try_from(n).map_err(|_| Failure::Protocol)?);
        }
        let delta = &v["choices"][0]["delta"];
        if ["content", "reasoning", "reasoning_content"]
            .iter()
            .any(|key| delta[*key].as_str().is_some_and(|s| !s.is_empty()))
        {
            self.first.get_or_insert(at);
            self.last = Some(at);
        }
        Ok(())
    }

    pub fn finish(self, elapsed: Duration) -> Result<Sample, Failure> {
        if !self.done {
            return Err(Failure::Incomplete);
        }
        let first = self.first.ok_or(Failure::Empty)?;
        let decode_ms_per_token = match (self.usage, self.last) {
            (Some(n), Some(last)) if n > 1 && last > first => {
                Some((last - first).as_secs_f64() * 1000.0 / f64::from(n - 1))
            }
            _ => None,
        };
        Ok(Sample {
            first_ms: first.as_secs_f64() * 1000.,
            elapsed_ms: elapsed.as_secs_f64() * 1000.,
            completion_tokens: self.usage.filter(|n| *n > 0),
            decode_ms_per_token,
        })
    }
}
