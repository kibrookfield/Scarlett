//! Resident-facing types for synchronous physical landing planning.

use std::sync::OnceLock;

pub const VERSION: u32 = 1;
pub const MAX_PIECES: usize = 8192;
pub const MAX_KEYS: usize = 131072;
pub const BAD_OUTPUT: i32 = -1;
pub const ABANDONED: i32 = -2;
pub const UNSUPPORTED: i32 = -3;

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Piece {
    pub guest_start: u64,
    pub byte_count: u64,
    pub key_start: u32,
    pub key_count: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct Key {
    pub section: u64,
    pub offset: u64,
}

#[repr(C)]
struct Request {
    size: u32,
    version: u32,
    piece_count: u32,
    key_count: u32,
    pieces: *const Piece,
    keys: *const Key,
}

#[repr(C)]
struct Output {
    size: u32,
    version: u32,
    offsets_capacity: u32,
    indices_capacity: u32,
    job_count: u32,
    index_count: u32,
    offsets: *mut u32,
    indices: *mut u32,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<Piece>() == 24);
    assert!(size_of::<Key>() == 16);
    assert!(size_of::<Request>() == 32);
    assert!(size_of::<Output>() == 40);
};

type Entry = unsafe extern "system" fn(*const Request, *mut Output) -> i32;

#[derive(Clone, Copy, Debug)]
pub enum LandingPath {
    Relay,
    Card,
}

pub struct Identity {
    pub generation: u64,
    pub publication: u64,
    pub sequence: u64,
    pub image: [u8; 32],
    pub path: LandingPath,
    pub qpc_start: i64,
    pub frame_start: u64,
}

pub struct Outcome {
    /// Positive is a payload status; BAD_OUTPUT is failed resident validation.
    pub status: i32,
    pub pieces: usize,
    /// Total jobs applied across all landing subpaths.
    pub jobs: usize,
    /// Jobs from validated module outputs that the resident actually applied.
    pub module_jobs: usize,
}

pub struct Lease {
    entry: Option<Entry>,
    finish: fn(&Identity, Outcome),
    identity: Identity,
    finished: bool,
}

impl Lease {
    /// # Safety
    /// A nonzero entry implements the V1 ABI and remains callable until this
    /// lease is dropped, including while newer candidates are published.
    pub unsafe fn new(address: usize, identity: Identity, finish: fn(&Identity, Outcome)) -> Self {
        let entry = if address == 0 {
            None
        } else {
            Some(unsafe { std::mem::transmute::<usize, Entry>(address) })
        };
        Self {
            entry,
            finish,
            identity,
            finished: false,
        }
    }

    pub fn has_module(&self) -> bool {
        self.entry.is_some()
    }

    /// Caller retains all backing pins and independently validates the full
    /// partition and alias constraints before applying a successful plan.
    pub fn plan(
        &self,
        pieces: &[Piece],
        keys: &[Key],
        offsets: &mut [u32],
        indices: &mut [u32],
    ) -> Result<usize, i32> {
        let entry = self.entry.ok_or(UNSUPPORTED)?;
        if pieces.is_empty()
            || pieces.len() > MAX_PIECES
            || keys.len() > MAX_KEYS
            || offsets.len() < pieces.len() + 1
            || indices.len() < pieces.len()
        {
            return Err(UNSUPPORTED);
        }
        let request = Request {
            size: size_of::<Request>() as u32,
            version: VERSION,
            piece_count: pieces.len() as u32,
            key_count: keys.len() as u32,
            pieces: pieces.as_ptr(),
            keys: keys.as_ptr(),
        };
        let mut output = Output {
            size: size_of::<Output>() as u32,
            version: VERSION,
            offsets_capacity: request.piece_count + 1,
            indices_capacity: request.piece_count,
            job_count: 0,
            index_count: 0,
            offsets: offsets.as_mut_ptr(),
            indices: indices.as_mut_ptr(),
        };
        // SAFETY: The installed entry is retained and all buffers are borrowed
        // for this synchronous call. Output capacity is bounded independently.
        let status = unsafe { entry(&request, &mut output) };
        if status != 0 {
            return Err(if status > 0 { status } else { BAD_OUTPUT });
        }
        if output.job_count == 0
            || output.job_count > request.piece_count
            || output.index_count != request.piece_count
        {
            return Err(BAD_OUTPUT);
        }
        Ok(output.job_count as usize)
    }

    /// Consume after the resident workers join. For rejected output, supply
    /// the candidate status even when the builtin safely handled the landing.
    pub fn complete(mut self, outcome: Outcome) {
        self.finished = true;
        (self.finish)(&self.identity, outcome);
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        if !self.finished {
            (self.finish)(
                &self.identity,
                Outcome {
                    status: ABANDONED,
                    pieces: 0,
                    jobs: 0,
                    module_jobs: 0,
                },
            );
        }
    }
}

type Selector = fn(LandingPath) -> Lease;
static SELECTOR: OnceLock<Selector> = OnceLock::new();

pub fn install(selector: Selector) -> Result<(), &'static str> {
    SELECTOR
        .set(selector)
        .map_err(|_| "physical planner selector already installed")
}

pub fn select(path: LandingPath) -> Option<Lease> {
    SELECTOR.get().map(|selector| selector(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI32, AtomicU32, Ordering};

    static FINISH_STATUS: AtomicI32 = AtomicI32::new(i32::MAX);
    static FINISH_COUNT: AtomicU32 = AtomicU32::new(0);

    unsafe extern "system" fn module(_: *const Request, output: *mut Output) -> i32 {
        let output = unsafe { &mut *output };
        output.job_count = 2;
        output.index_count = 1;
        0
    }

    fn finish(identity: &Identity, outcome: Outcome) {
        assert_eq!(identity.sequence, 19);
        FINISH_STATUS.store(outcome.status, Ordering::Relaxed);
        FINISH_COUNT.fetch_add(1, Ordering::Relaxed);
    }

    fn lease() -> Lease {
        unsafe {
            Lease::new(
                module as *const () as usize,
                Identity {
                    generation: 1,
                    publication: 1,
                    sequence: 19,
                    image: [1; 32],
                    path: LandingPath::Card,
                    qpc_start: 1,
                    frame_start: 0,
                },
                finish,
            )
        }
    }

    #[test]
    fn rejects_invalid_counts_and_completes_or_abandons_once() {
        let piece = Piece {
            guest_start: 0,
            byte_count: 1,
            key_start: 0,
            key_count: 0,
        };
        let active = lease();
        assert_eq!(active.plan(&[], &[], &mut [], &mut []), Err(UNSUPPORTED));
        assert_eq!(
            active.plan(&[piece], &[], &mut [0; 2], &mut [0]),
            Err(BAD_OUTPUT)
        );
        active.complete(Outcome {
            status: BAD_OUTPUT,
            pieces: 1,
            jobs: 1,
            module_jobs: 0,
        });
        assert_eq!(FINISH_STATUS.load(Ordering::Relaxed), BAD_OUTPUT);
        assert_eq!(FINISH_COUNT.load(Ordering::Relaxed), 1);
        drop(lease());
        assert_eq!(FINISH_STATUS.load(Ordering::Relaxed), ABANDONED);
        assert_eq!(FINISH_COUNT.load(Ordering::Relaxed), 2);
    }
}
