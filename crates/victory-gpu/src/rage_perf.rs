//! Bounded worker-side observation of two qualified engine phase CALL sites.
//! Durations include native wrapper state save/restore overhead. They are
//! instrumented inclusive wall time, not pure engine CPU or a frame budget.

use crate::intercept::{BEGIN, END, Event};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const KIND: u32 = 20;
const SITES: [u64; 2] = [0x021b6cd0, 0x021b6ce9];
const MAX_PENDING: usize = 4096;

#[derive(Debug, Default)]
pub struct Phase {
    pub starts: u64,
    pub completions: u64,
    pub unmatched_ends: u64,
    pub wall_ticks: u128,
    pub max_ticks: u64,
    pub opaque_context: u64,
    pub call_rva: u64,
    pub thread_ids: Vec<u32>,
    pub thread_id_overflow: u64,
}

#[derive(Debug)]
pub struct Report {
    pub instance: u64,
    pub pid: u32,
    pub interval: Duration,
    pub qpc_frequency: u64,
    pub phases: [Phase; 2],
    pub invalid: u64,
    pub tracking_overflow: u64,
    pub pending: usize,
    /// Cumulative native kind-20 loss, supplied by the same module instance.
    pub native_loss: u64,
}

pub struct Reporter {
    instance: u64,
    pid: u32,
    since: Instant,
    frequency: u64,
    contexts: [Option<u64>; 2],
    phases: [Phase; 2],
    pending: BTreeMap<u64, (usize, u64, u32)>,
    invalid: u64,
    overflow: u64,
}

impl Reporter {
    /// Construct a fresh reporter when the native process/module instance changes.
    pub fn new(instance: u64, pid: u32, now: Instant) -> Self {
        Self {
            instance, pid, since: now, frequency: 0, contexts: [None; 2],
            phases: std::array::from_fn(|_| Phase::default()), pending: BTreeMap::new(),
            invalid: 0, overflow: 0,
        }
    }

    /// Called only by the resident consumer worker; never dereferences event data.
    pub fn record(&mut self, event: &Event) {
        if event.kind != KIND {
            return;
        }
        let thread = (event.arg0 >> 32) as u32;
        let phase = match event.arg0 as u32 {
            1 => 0,
            2 => 1,
            _ => { self.invalid += 1; return; }
        };
        let bits = event.flags & (BEGIN | END);
        let begin = bits == BEGIN && event.status == 0;
        let end = bits == END && event.status == 1;
        if event.size != size_of::<Event>() as u32 || (!begin && !end)
            || thread == 0 || event.arg1 == 0 || event.address == 0 || event.context != SITES[phase]
            || (begin && event.length != 0)
            || (self.frequency != 0 && self.frequency != event.arg1)
            || self.contexts[phase].is_some_and(|context| context != event.object)
        {
            self.invalid += 1;
            return;
        }
        self.frequency = event.arg1;
        self.contexts[phase] = Some(event.object);
        if begin {
            if self.pending.contains_key(&event.address) {
                self.invalid += 1;
                return;
            }
            self.phases[phase].starts += 1;
            if self.pending.len() == MAX_PENDING {
                self.overflow += 1;
            } else {
                self.pending.insert(event.address, (phase, event.object, thread));
            }
        } else {
            match self.pending.get(&event.address) {
                Some(&(old_phase, object, old_thread))
                    if old_phase == phase && object == event.object && old_thread == thread => {
                    self.pending.remove(&event.address);
                }
                Some(_) => { self.invalid += 1; return; }
                None => self.phases[phase].unmatched_ends += 1,
            }
            let stats = &mut self.phases[phase];
            stats.completions += 1;
            stats.wall_ticks += u128::from(event.length);
            stats.max_ticks = stats.max_ticks.max(event.length);
        }
        let stats = &mut self.phases[phase];
        if !stats.thread_ids.contains(&thread) {
            if stats.thread_ids.len() < 64 {
                stats.thread_ids.push(thread);
            } else {
                stats.thread_id_overflow += 1;
            }
        }
    }

    /// At most one report per second. Pending spans survive interval boundaries.
    /// Pending/absent ends can reflect in-flight work or loss, never exception counts.
    pub fn poll(&mut self, now: Instant, native_loss: u64) -> Option<Report> {
        let interval = now.checked_duration_since(self.since)?;
        if interval < Duration::from_secs(1) {
            return None;
        }
        self.since = now;
        let mut phases = std::mem::take(&mut self.phases);
        for (index, phase) in phases.iter_mut().enumerate() {
            phase.call_rva = SITES[index];
            phase.opaque_context = self.contexts[index].unwrap_or(0);
        }
        Some(Report {
            instance: self.instance, pid: self.pid, interval,
            qpc_frequency: self.frequency, phases,
            invalid: std::mem::take(&mut self.invalid),
            tracking_overflow: std::mem::take(&mut self.overflow),
            pending: self.pending.len(), native_loss,
        })
    }
}
