//! The Agent and Hub opt in per WebSocket handshake. Full reports define an
//! immutable baseline; any delta in its epoch can be decoded independently.
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::time::{Duration, Instant};

pub(super) const HEADER: &str = "x-cmonitor-report-codec";
pub(super) const CODEC: &str = "delta-v1";

#[derive(Default)]
pub(super) struct Decoder {
    base: Option<(u64, Value)>,
}

const GAUGES: [&str; 16] = [
    "cpu",
    "load",
    "mem_total",
    "mem_used",
    "swap_total",
    "swap_used",
    "disk_total",
    "disk_used",
    "disk_sample_age",
    "disk_sample_complete",
    "disk_failed_mounts",
    "net_rx",
    "net_tx",
    "tcp",
    "udp",
    "procs",
];

fn valid_gauge(key: &str, value: &Value) -> bool {
    let number = |n: &Value| n.as_f64().is_some_and(|n| n.is_finite() && n >= 0.);
    match key {
        "cpu" => number(value),
        "load" => value.as_array().is_some_and(|a| a.len() == 3 && a.iter().all(number)),
        "disk_sample_complete" => value.is_boolean(),
        "disk_sample_age" => value.is_null() || value.is_u64(),
        _ => GAUGES.contains(&key) && value.is_u64(),
    }
}

impl Decoder {
    pub(super) fn full(&mut self, params: Value) -> Result<Value> {
        let (epoch, metrics): (u64, Value) = serde_json::from_value(params)?;
        ensure!(
            epoch > 0 && self.base.as_ref().is_none_or(|(previous, _)| epoch > *previous),
            "stale report baseline"
        );
        let fields = metrics.as_object().context("missing baseline metrics")?;
        ensure!(
            metrics["boot_id"]
                .as_str()
                .is_some_and(|s| s.len() <= 128 && s.bytes().all(|b| b.is_ascii_graphic())),
            "invalid baseline scope"
        );
        ensure!(metrics["uptime"].is_u64(), "missing baseline uptime");
        for k in GAUGES {
            ensure!(fields.get(k).is_some_and(|v| valid_gauge(k, v)), "invalid baseline {k}");
        }
        let counters = match (fields.get("net_rx_total"), fields.get("net_tx_total")) {
            (Some(rx), Some(tx)) if rx.is_u64() && tx.is_u64() => 2,
            (None, None) => 0,
            _ => anyhow::bail!("incomplete baseline counters"),
        };
        ensure!(fields.len() == GAUGES.len() + 2 + counters, "unexpected baseline fields");
        self.base = Some((epoch, metrics.clone()));
        Ok(metrics)
    }

    pub(super) fn delta(&self, params: Value) -> Result<Value> {
        let (epoch, uptime, rx, tx, changes): (
            u64,
            u64,
            Option<u64>,
            Option<u64>,
            serde_json::Map<String, Value>,
        ) = serde_json::from_value(params)?;
        let (_, base) =
            self.base.as_ref().filter(|(id, _)| *id == epoch).context("unknown report baseline")?;
        ensure!(rx.is_some() == tx.is_some(), "incomplete network sample");
        ensure!(changes.len() <= GAUGES.len(), "too many changed gauges");
        let mut result = base.as_object().unwrap().clone();
        for (key, value) in changes {
            ensure!(valid_gauge(&key, &value), "invalid delta gauge");
            result.insert(key, value);
        }
        result.insert("uptime".into(), uptime.into());
        for (key, counter) in [("net_rx_total", rx), ("net_tx_total", tx)] {
            if let Some(n) = counter {
                result.insert(key.into(), n.into());
            } else {
                result.remove(key);
            }
        }
        Ok(Value::Object(result))
    }
}

/// Measure accepted application frame payloads once per connection. The same
/// sampling point measures both Agent formats, without logging node data.
pub(super) struct Sample {
    start: Instant,
    frames: u64,
    bytes: u64,
    deltas: u64,
}

impl Default for Sample {
    fn default() -> Self {
        Self { start: Instant::now(), frames: 0, bytes: 0, deltas: 0 }
    }
}

impl Sample {
    pub(super) fn observe(&mut self, node: i64, bytes: usize, delta: bool) -> bool {
        if self.frames == 0 {
            self.start = Instant::now();
        }
        self.frames += 1;
        self.bytes += bytes as u64;
        self.deltas += u64::from(delta);
        let elapsed = self.start.elapsed();
        if elapsed < Duration::from_secs(45) {
            return false;
        }
        tracing::info!(
            node,
            report_frames = self.frames,
            report_bytes = self.bytes,
            elapsed_ms = elapsed.as_millis() as u64,
            delta_frames = self.deltas,
            "agent report sample"
        );
        true
    }
}
