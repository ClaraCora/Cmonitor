//! Budgets belong to an authenticated node, including across socket replacement.
use std::collections::HashMap;
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(super) enum Kind {
    Connect,
    Wire,
    Hello,
    Report,
    Probe,
    Terminal,
    Other,
}

impl Kind {
    fn budget(self) -> (u32, Duration) {
        let (burst, seconds) = match self {
            Self::Connect => (6, 30),
            Self::Wire => (512, 1),
            Self::Hello => (6, 30),
            Self::Report => (4, 2),
            Self::Probe => (128, 2),
            Self::Terminal => (256, 1),
            Self::Other => (4, 30),
        };
        (burst, Duration::from_secs(seconds))
    }
}

struct Node {
    buckets: [Option<(Instant, f64)>; 7],
    touched: Instant,
    summary: Instant,
    dropped: u64,
}
#[derive(Default)]
pub(crate) struct Limits {
    nodes: HashMap<i64, Node>,
    sweep: Option<Instant>,
}
impl Limits {
    pub(super) fn take(&mut self, id: i64, kind: Kind, cost: u32, now: Instant) -> bool {
        if self.sweep.is_none_or(|last| now.duration_since(last).as_secs() >= 60) {
            self.nodes.retain(|_, n| now.duration_since(n.touched).as_secs() < 300);
            self.sweep = Some(now);
        }
        let n = self.nodes.entry(id).or_insert_with(|| Node {
            buckets: [None; 7],
            touched: now,
            summary: now,
            dropped: 0,
        });
        n.touched = now;
        if n.dropped > 0 && now.duration_since(n.summary).as_secs() >= 60 {
            tracing::warn!(node = id, suppressed = n.dropped, "agent ingress limit");
            n.summary = now;
            n.dropped = 0;
        }
        let (burst, period) = kind.budget();
        let capacity = f64::from(burst);
        let (last, balance) = n.buckets[kind as usize].get_or_insert((now, capacity));
        *balance = (*balance + now.duration_since(*last).as_secs_f64() * capacity / period.as_secs_f64())
            .min(capacity);
        *last = now;
        if *balance >= f64::from(cost) {
            *balance -= f64::from(cost);
            true
        } else {
            n.dropped = n.dropped.saturating_add(1);
            false
        }
    }
}
