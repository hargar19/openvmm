// Copyright (c) Microsoft Corporation.
// Licensed under the MIT License.

//! INSTRUMENTATION: VTL2 free memory while staging a kexec.
//!
//! A background thread samples `/proc/meminfo` so that the low point inside
//! `kexec_file_load`, where the kernel holds its own copies of the staged
//! files, is captured as well as the points the staging code reaches.

use crate::servicing::KexecStagingMemory;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::time::Duration;

const SAMPLE_INTERVAL: Duration = Duration::from_micros(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Phase {
    /// Extracting the payload, with the received IGVM still held.
    Extract,
    /// Writing the composite ELF and initrd memfds.
    Stage,
    /// Inside `kexec_file_load`.
    Load,
    /// `kexec_file_load` returned; nothing more is recorded.
    Done,
}

impl Phase {
    fn index(self) -> Option<usize> {
        match self {
            Phase::Extract => Some(0),
            Phase::Stage => Some(1),
            Phase::Load => Some(2),
            Phase::Done => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Sample {
    available_kib: u64,
    non_cma_free_kib: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct Low {
    available_kib: Option<u64>,
    non_cma_free_kib: Option<u64>,
    /// Background samples only, so that a phase the thread never sampled
    /// shows zero.
    background_samples: u32,
}

impl Low {
    fn fold(&mut self, sample: Sample) {
        let min = |low: Option<u64>, value| Some(low.map_or(value, |low: u64| low.min(value)));
        self.available_kib = min(self.available_kib, sample.available_kib);
        self.non_cma_free_kib = min(self.non_cma_free_kib, sample.non_cma_free_kib);
    }
}

struct State {
    phase: Phase,
    lows: [Low; 3],
}

impl State {
    fn fold(&mut self, sample: Sample, background: bool) {
        if let Some(index) = self.phase.index() {
            let low = &mut self.lows[index];
            low.fold(sample);
            if background {
                low.background_samples = low.background_samples.saturating_add(1);
            }
        }
    }
}

struct Shared {
    stop: AtomicBool,
    state: Mutex<State>,
}

pub(super) struct Sampler {
    shared: Arc<Shared>,
    thread: Option<std::thread::JoinHandle<()>>,
    before: Option<Sample>,
    after_load: Option<Sample>,
}

impl Sampler {
    /// Takes the first sample and starts sampling in the background. If the
    /// thread cannot start, only the phase boundaries are sampled.
    pub fn start() -> Self {
        let before = read_sample();
        let mut state = State {
            phase: Phase::Extract,
            lows: [Low::default(); 3],
        };
        if let Some(sample) = before {
            state.fold(sample, false);
        }
        let shared = Arc::new(Shared {
            stop: AtomicBool::new(false),
            state: Mutex::new(state),
        });
        let thread = std::thread::Builder::new()
            .name("kexec-staging-memory".into())
            .spawn({
                let shared = shared.clone();
                move || {
                    while !shared.stop.load(Ordering::Relaxed) {
                        let phase = shared.state.lock().phase;
                        if let Some(sample) = read_sample() {
                            let mut state = shared.state.lock();
                            // A sample read while the phase changed may still
                            // include memory the previous phase freed.
                            if state.phase == phase {
                                state.fold(sample, true);
                            }
                        }
                        std::thread::sleep(SAMPLE_INTERVAL);
                    }
                }
            })
            .ok();
        Self {
            shared,
            thread,
            before,
            after_load: None,
        }
    }

    /// Ends the current phase and starts `phase`, sampling at the boundary.
    pub fn enter(&self, phase: Phase) {
        let sample = read_sample();
        let mut state = self.shared.state.lock();
        if let Some(sample) = sample {
            state.fold(sample, false);
        }
        state.phase = phase;
        if let Some(sample) = sample {
            state.fold(sample, false);
        }
    }

    /// Records that `kexec_file_load` returned successfully, and stops
    /// recording.
    pub fn loaded(&mut self) {
        self.after_load = read_sample();
        let mut state = self.shared.state.lock();
        if let Some(sample) = self.after_load {
            state.fold(sample, false);
        }
        state.phase = Phase::Done;
    }

    /// Stops sampling and reports, after the memfds are closed.
    pub fn finish(mut self, igvm_bytes: u64) -> KexecStagingMemory {
        self.stop();
        let after_close = read_sample();
        let [extract, stage, load] = self.shared.state.lock().lows;
        let available = |sample: Option<Sample>| sample.map_or(0, |s| s.available_kib);
        KexecStagingMemory {
            igvm_bytes,
            before_kib: available(self.before),
            low_extract_kib: extract.available_kib.unwrap_or(0),
            low_stage_kib: stage.available_kib.unwrap_or(0),
            low_load_kib: load.available_kib.unwrap_or(0),
            low_load_non_cma_free_kib: load.non_cma_free_kib.unwrap_or(0),
            after_load_kib: available(self.after_load),
            after_close_kib: available(after_close),
            load_samples: load.background_samples,
        }
    }

    fn stop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Sampler {
    fn drop(&mut self) {
        self.stop();
    }
}

fn read_sample() -> Option<Sample> {
    parse_meminfo(&std::fs::read_to_string("/proc/meminfo").ok()?)
}

fn parse_meminfo(meminfo: &str) -> Option<Sample> {
    let field = |name: &str| {
        meminfo.lines().find_map(|line| {
            line.strip_prefix(name)?
                .strip_prefix(':')?
                .trim()
                .strip_suffix(" kB")?
                .parse::<u64>()
                .ok()
        })
    };
    let available_kib = field("MemAvailable")?;
    let free_kib = field("MemFree")?;
    // Without CONFIG_CMA there is no CmaFree line and no CMA memory.
    let cma_free_kib = field("CmaFree").unwrap_or(0);
    Some(Sample {
        available_kib,
        non_cma_free_kib: free_kib.saturating_sub(cma_free_kib),
    })
}

#[cfg(test)]
mod tests {
    use super::Sample;
    use super::parse_meminfo;
    use test_with_tracing::test;

    #[test]
    fn parses_meminfo() {
        let meminfo = "MemTotal:         965584 kB\n\
                       MemFree:          700000 kB\n\
                       MemAvailable:     718956 kB\n\
                       CmaTotal:              0 kB\n\
                       CmaFree:          240000 kB\n";
        assert_eq!(
            parse_meminfo(meminfo),
            Some(Sample {
                available_kib: 718956,
                non_cma_free_kib: 460000,
            })
        );
        assert_eq!(
            parse_meminfo("MemFree: 10 kB\nMemAvailable: 20 kB\n"),
            Some(Sample {
                available_kib: 20,
                non_cma_free_kib: 10,
            })
        );
        assert_eq!(parse_meminfo("MemFree: 10 kB\n"), None);
        assert_eq!(
            parse_meminfo("MemFreeX: 10 kB\nMemAvailable: 20 kB\n"),
            None
        );
    }
}
