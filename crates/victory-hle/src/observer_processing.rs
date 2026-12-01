use std::collections::HashSet;
use std::sync::{LazyLock, Mutex, OnceLock};

use victory_gpu::intercept::{self, Event, ProcessEvents, ProcessingReceipt};
use victory_loader::reload;

const DLL: &str = "vd-observer-processing.dll";
const SYMBOL: &str = "ProcessEvents";

#[derive(Clone, Copy)]
struct Selection {
    address: usize,
    publication: u64,
    image_id: [u8; 32],
}

impl Selection {
    fn baseline() -> Self {
        Self {
            address: intercept::baseline_address(),
            publication: 0,
            image_id: [0; 32],
        }
    }

    fn identity(self) -> (usize, [u8; 32]) {
        (self.address, self.image_id)
    }
}

#[derive(Default)]
struct State {
    generation: u64,
    last_identity: Option<(usize, [u8; 32])>,
    healthy: Option<Selection>,
    rejected: HashSet<[u8; 32]>,
}

impl State {
    fn select(&mut self, candidate: Selection, baseline: Selection) -> Selection {
        let chosen = if candidate.address != baseline.address
            && self.rejected.contains(&candidate.image_id)
        {
            self.healthy.unwrap_or(baseline)
        } else {
            candidate
        };
        if self
            .last_identity
            .is_some_and(|previous| previous != chosen.identity())
            || (self.last_identity.is_none() && chosen.identity() != baseline.identity())
        {
            self.generation += 1;
        }
        self.last_identity = Some(chosen.identity());
        chosen
    }

    fn completed(&mut self, selected: Selection, baseline: Selection, status: i32) {
        if status == 0 {
            self.healthy = Some(selected);
        } else if selected.address != baseline.address {
            self.rejected.insert(selected.image_id);
            if self
                .healthy
                .is_some_and(|previous| previous.image_id == selected.image_id)
            {
                self.healthy = None;
            }
        }
    }
}

static STATE: LazyLock<Mutex<State>> = LazyLock::new(|| Mutex::new(State::default()));
static SETUP: OnceLock<Result<(), String>> = OnceLock::new();

pub(crate) fn api() -> reload::Api {
    reload::Api {
        dlls: &[DLL],
        symbol: SYMBOL,
        aliases: &[],
        original: intercept::baseline_address(),
    }
}

pub(crate) fn install_and_start() -> Result<(), String> {
    SETUP
        .get_or_init(|| {
            intercept::install_processor(process)?;
            intercept::start_consumer()
        })
        .clone()
}

fn process(events: &[Event], batch: u64) -> ProcessingReceipt {
    let count = u32::try_from(events.len()).expect("bounded resident event batch");
    let baseline = Selection::baseline();
    let target = reload::selected(DLL, SYMBOL, baseline.address);
    let candidate = Selection {
        address: target.address,
        publication: target.publication,
        image_id: target.image_id,
    };
    let mut state = STATE.lock().unwrap_or_else(|error| error.into_inner());
    let prior = state.last_identity;
    let selected = state.select(candidate, baseline);
    let trace_transition = prior != Some(selected.identity()) && comparison_receipts_enabled();
    let started = if trace_transition {
        comparison_stamp()
    } else {
        None
    };
    let callback: ProcessEvents = unsafe { std::mem::transmute(selected.address) };
    let status = unsafe { callback(events.as_ptr(), count, batch) };
    if let Some((qpc_start, frame_start)) = started
        && let Some((qpc_end, frame_end)) = comparison_stamp()
    {
        tracing::info!(
            batch, count, generation = state.generation, publication = selected.publication,
            image_id = ?selected.image_id, status, qpc_start, qpc_end,
            frame_start, frame_end, pid = std::process::id(),
            "observer comparison transition"
        );
    }
    state.completed(selected, baseline, status);
    if status != 0 {
        tracing::warn!(batch, generation = state.generation, publication = selected.publication,
            image_id = ?selected.image_id, status,
            "native metadata processing failed; image quarantined for later batches");
    }
    ProcessingReceipt {
        generation: state.generation,
        image_id: selected.image_id,
        status,
    }
}

fn comparison_receipts_enabled() -> bool {
    static ENABLED: LazyLock<bool> = LazyLock::new(|| {
        std::env::var_os("VICTORY_OBSERVER_COMPARE").is_some_and(|value| value == "1")
    });
    *ENABLED
}

fn comparison_stamp() -> Option<(i64, u64)> {
    use windows_sys::Win32::System::Performance::QueryPerformanceCounter;
    let mut ticks = 0;
    (unsafe { QueryPerformanceCounter(&mut ticks) } != 0)
        .then(|| (ticks, victory_gpu::frames_begun()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn selection(address: usize, byte: u8, publication: u64) -> Selection {
        Selection {
            address,
            publication,
            image_id: [byte; 32],
        }
    }

    #[test]
    fn generation_tracks_selected_code_and_baseline_restoration() {
        let baseline = selection(1, 0, 0);
        let mut state = State::default();
        state.select(baseline, baseline);
        assert_eq!(state.generation, 0);
        state.select(selection(2, 1, 8), baseline);
        assert_eq!(state.generation, 1);
        state.select(selection(2, 1, 99), baseline);
        assert_eq!(
            state.generation, 1,
            "unrelated publication is not code adoption"
        );
        state.select(selection(3, 2, 100), baseline);
        assert_eq!(state.generation, 2);
        state.select(baseline, baseline);
        assert_eq!(
            state.generation, 3,
            "baseline restoration is a selection transition"
        );
    }

    #[test]
    fn failed_hash_is_not_retried_and_fallback_waits_for_next_batch() {
        let baseline = selection(1, 0, 0);
        let healthy = selection(2, 1, 1);
        let failed = selection(3, 2, 2);
        let mut state = State::default();
        let first = state.select(healthy, baseline);
        state.completed(first, baseline, 0);
        let attempted = state.select(failed, baseline);
        state.completed(attempted, baseline, -7);
        assert_eq!(
            state.last_identity,
            Some(failed.identity()),
            "failed batch retains actual attempted identity"
        );
        let retained = state.select(failed, baseline);
        assert_eq!(retained.identity(), healthy.identity());
        assert_eq!(state.generation, 3);
        assert_eq!(
            state.select(selection(4, 2, 3), baseline).identity(),
            healthy.identity(),
            "same rejected bytes in another module are quarantined"
        );
        state.completed(retained, baseline, -8);
        assert_eq!(
            state.select(failed, baseline).identity(),
            baseline.identity()
        );
        let fresh = selection(5, 3, 4);
        assert_eq!(state.select(fresh, baseline).identity(), fresh.identity());
    }
}
