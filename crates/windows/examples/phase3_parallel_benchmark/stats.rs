use std::sync::{Arc, Condvar, Mutex};

use serde::Serialize;

#[derive(Debug)]
struct BarrierState {
    generation: usize,
    arrived: usize,
    aborted: bool,
}

#[derive(Debug)]
pub struct CancelableBarrier {
    parties: usize,
    state: Mutex<BarrierState>,
    cv: Condvar,
}

impl CancelableBarrier {
    pub fn new(parties: usize) -> Arc<Self> {
        Arc::new(Self {
            parties: parties.max(1),
            state: Mutex::new(BarrierState {
                generation: 0,
                arrived: 0,
                aborted: false,
            }),
            cv: Condvar::new(),
        })
    }

    pub fn wait(&self) -> Result<(), String> {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if st.aborted {
            return Err("barrier aborted by another participant".to_owned());
        }
        let my_gen = st.generation;
        st.arrived += 1;
        if st.arrived >= self.parties {
            st.arrived = 0;
            st.generation = st.generation.wrapping_add(1);
            self.cv.notify_all();
            return Ok(());
        }
        while st.generation == my_gen && !st.aborted {
            st = self
                .cv
                .wait(st)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if st.aborted {
            Err("barrier aborted by another participant".to_owned())
        } else {
            Ok(())
        }
    }

    pub fn abort(&self) {
        let mut st = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        st.aborted = true;
        self.cv.notify_all();
    }
}

pub struct BarrierGuard {
    barrier: Arc<CancelableBarrier>,
    armed: bool,
}

impl BarrierGuard {
    pub fn new(barrier: Arc<CancelableBarrier>) -> Self {
        Self {
            barrier,
            armed: true,
        }
    }

    pub fn wait(&self) -> Result<(), String> {
        self.barrier.wait()
    }

    pub fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for BarrierGuard {
    fn drop(&mut self) {
        if self.armed {
            self.barrier.abort();
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct MetricSummary {
    pub count: usize,
    pub min: f64,
    pub p50: f64,
    pub p95: f64,
    pub p99: f64,
    pub avg: f64,
    pub max: f64,
}

pub fn round2(v: f64) -> f64 {
    if !v.is_finite() {
        return 0.0;
    }
    (v * 100.0).round() / 100.0
}

pub fn summarize(samples: &[f64]) -> MetricSummary {
    if samples.is_empty() {
        return MetricSummary {
            count: 0,
            min: 0.0,
            p50: 0.0,
            p95: 0.0,
            p99: 0.0,
            avg: 0.0,
            max: 0.0,
        };
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let n = sorted.len();
    let sum: f64 = sorted.iter().sum();
    MetricSummary {
        count: n,
        min: round2(sorted[0]),
        p50: round2(percentile_sorted(&sorted, 0.50)),
        p95: round2(percentile_sorted(&sorted, 0.95)),
        p99: round2(percentile_sorted(&sorted, 0.99)),
        avg: round2(sum / (n as f64)),
        max: round2(sorted[n - 1]),
    }
}

fn percentile_sorted(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let rank = q.clamp(0.0, 1.0) * ((sorted.len() - 1) as f64);
    let lo = rank.floor() as usize;
    let hi = rank.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        let frac = rank - (lo as f64);
        sorted[lo] + (sorted[hi] - sorted[lo]) * frac
    }
}

pub fn ops_per_sec(total_ops: usize, total_wall_secs: f64) -> f64 {
    if total_wall_secs <= 0.0 || !total_wall_secs.is_finite() {
        return 0.0;
    }
    round2((total_ops as f64) / total_wall_secs)
}

pub fn speedup_ratio(current_throughput: f64, baseline_throughput: Option<f64>) -> f64 {
    let Some(base) = baseline_throughput else {
        return 1.0;
    };
    if base <= 0.0 || !base.is_finite() {
        return 1.0;
    }
    round2(current_throughput / base)
}

pub fn reduction_pct(base_bytes: usize, delta_bytes: usize) -> f64 {
    if base_bytes == 0 || delta_bytes >= base_bytes {
        return 0.0;
    }
    round2((1.0 - (delta_bytes as f64 / base_bytes as f64)) * 100.0)
}
