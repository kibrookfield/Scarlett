const N: usize = 2048;
const B: usize = 1024;
const TRAILER: u32 = 0xFFFF_ACE1;

struct Observation { id:u64, ir_floats:u64, calls:u64 }
impl Observation {
    fn new(ir_floats:usize)->Self {
        use std::sync::{OnceLock,atomic::{AtomicU64,Ordering}};
        static ON:OnceLock<bool>=OnceLock::new();
        static NEXT:AtomicU64=AtomicU64::new(1);
        let on=*ON.get_or_init(||std::env::var_os("VICTORY_HITCH_TRACE").is_some_and(|v|v=="1"));
        let id=if on { NEXT.fetch_update(Ordering::Relaxed,Ordering::Relaxed,|n|n.checked_add(1)).unwrap_or(0) }else{0};
        Self{id,ir_floats:ir_floats as u64,calls:0}
    }
    fn clock(&self)->Option<u64> {
        if self.id==0 { return None; }
        #[cfg(windows)] {
            #[link(name="kernel32")] unsafe extern "system" { fn QueryPerformanceCounter(value:*mut i64)->i32; }
            let mut value=0;
            if unsafe{QueryPerformanceCounter(&mut value)}!=0 && value>0 { return Some(value as u64); }
        }
        None
    }
    #[inline]
    fn record(&self,stage:u16,parts:usize,started:Option<u64>,quiet_fast:bool,input_samples:usize,status:i32) {
        if self.id==0 { return; }
        let ended=self.clock();
        let valid=started.zip(ended).filter(|(a,b)|b>=a);
        let (begin,end,elapsed)=valid.map_or((0,0,0),|(a,b)|(a,b,b-a));
        let _=victory_core::hitch_history::record(victory_core::hitch_history::Event {
            domain:2,stage,request_id:self.id,file_id:0,
            known:2|4|if valid.is_some(){1}else{0}|if stage!=1 || status==0 {8}else{0}|if stage==2{16|32}else{0},
            values:[parts as u64,self.ir_floats,self.calls,begin,end,elapsed,u64::from(quiet_fast),input_samples as u64],status,
        });
    }
}

struct Fft {
    cos: Vec<f32>,
    sin: Vec<f32>,
    rev: Vec<u16>,
}

fn fft() -> &'static Fft {
    static FFT: std::sync::OnceLock<Fft> = std::sync::OnceLock::new();
    FFT.get_or_init(|| {
        let bits = N.trailing_zeros();
        let rev = (0..N).map(|i| (i.reverse_bits() >> (usize::BITS - bits)) as u16).collect();
        let (cos, sin) = (0..N / 2)
            .map(|k| {
                let a = -2.0 * std::f64::consts::PI * k as f64 / N as f64;
                (a.cos() as f32, a.sin() as f32)
            })
            .unzip();
        Fft { cos, sin, rev }
    })
}

impl Fft {
    fn run(&self, re: &mut [f32; N], im: &mut [f32; N], inverse: bool) {
        for i in 0..N {
            let j = self.rev[i] as usize;
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let sign = if inverse { -1.0 } else { 1.0 };
        let mut len = 2;
        while len <= N {
            let half = len / 2;
            let step = N / len;
            for start in (0..N).step_by(len) {
                for k in 0..half {
                    let (wr, wi) = (self.cos[k * step], sign * self.sin[k * step]);
                    let (a, b) = (start + k, start + k + half);
                    let (br, bi) = (re[b] * wr - im[b] * wi, re[b] * wi + im[b] * wr);
                    re[b] = re[a] - br;
                    im[b] = im[a] - bi;
                    re[a] += br;
                    im[a] += bi;
                }
            }
            len *= 2;
        }
    }
}

pub(super) struct Convolver {
    h_re: Vec<f32>,
    h_im: Vec<f32>,
    parts: usize,
    x_re: Vec<f32>,
    x_im: Vec<f32>,
    head: usize,
    quiet: usize,
    observation: Observation,
}

impl Convolver {
    pub(super) fn new(ir: &[f32]) -> Option<Self> {
        let observation=Observation::new(ir.len());
        let started=observation.clock();
        let mut result=Self::make(ir);
        observation.record(1,result.as_ref().map_or(0,|c|c.parts),started,false,0,i32::from(result.is_none()));
        if let Some(convolver)=result.as_mut() { convolver.observation=observation; }
        result
    }

    fn make(ir:&[f32])->Option<Self> {
        if ir.is_empty() || ir.len() % N != 0 {
            return None;
        }
        let mut blocks = ir.len() / N;
        if ir[(blocks - 1) * N].to_bits() == TRAILER {
            blocks -= 1;
        }
        while blocks > 0 && ir[(blocks - 1) * N..blocks * N].iter().all(|&v| v == 0.0) {
            blocks -= 1;
        }
        let parts = blocks.max(1);
        let mut h_re = vec![0f32; parts * B];
        let mut h_im = vec![0f32; parts * B];
        for k in 0..blocks {
            let block = &ir[k * N..(k + 1) * N];
            for bin in 0..B {
                let (r, i) = (block[2 * bin], block[2 * bin + 1]);
                h_re[k * B + bin] = if r.is_finite() { r } else { 0.0 };
                h_im[k * B + bin] = if i.is_finite() { i } else { 0.0 };
            }
        }
        Some(Self {
            h_re,
            h_im,
            parts,
            x_re: vec![0f32; parts * B],
            x_im: vec![0f32; parts * B],
            head: 0,
            quiet: usize::MAX,
            observation: Observation{id:0,ir_floats:0,calls:0},
        })
    }

    pub(super) fn process(&mut self, input: &[f32], output: &mut [f32], gain: f32) {
        let started=self.observation.clock();
        if self.observation.id!=0 { self.observation.calls=self.observation.calls.saturating_add(1); }
        let silent = input.iter().all(|&v| v == 0.0 || !v.is_finite());
        self.quiet = if silent { self.quiet.saturating_add(1) } else { 0 };
        self.head = (self.head + 1) % self.parts;
        let slot = self.head * B;
        if silent {
            self.x_re[slot..slot + B].fill(0.0);
            self.x_im[slot..slot + B].fill(0.0);
            if self.quiet >= self.parts {
                output.fill(0.0);
                self.observation.record(2,self.parts,started,true,input.len(),0);
                return;
            }
        } else {
            let mut re = [0f32; N];
            let mut im = [0f32; N];
            for (r, &v) in re.iter_mut().zip(input) {
                *r = if v.is_finite() { v } else { 0.0 };
            }
            fft().run(&mut re, &mut im, false);
            self.x_re[slot..slot + B].copy_from_slice(&re[..B]);
            self.x_im[slot..slot + B].copy_from_slice(&im[..B]);
        }
        let mut yr = [0f32; N];
        let mut yi = [0f32; N];
        for k in 0..self.parts {
            let x = ((self.head + self.parts - k) % self.parts) * B;
            let h = k * B;
            let (xr, xi) = (&self.x_re[x..x + B], &self.x_im[x..x + B]);
            let (hr, hi) = (&self.h_re[h..h + B], &self.h_im[h..h + B]);
            for bin in 0..B {
                yr[bin] += xr[bin] * hr[bin] - xi[bin] * hi[bin];
                yi[bin] += xr[bin] * hi[bin] + xi[bin] * hr[bin];
            }
        }
        for bin in 1..B {
            yr[N - bin] = yr[bin];
            yi[N - bin] = -yi[bin];
        }
        yi[0] = 0.0;
        fft().run(&mut yr, &mut yi, true);
        let scale = gain / N as f32;
        for (o, &v) in output.iter_mut().zip(&yr[B..]) {
            *o = v * scale;
        }
        self.observation.record(2,self.parts,started,false,input.len(),0);
    }
}

impl Drop for Convolver {
    fn drop(&mut self) { self.observation.record(3,self.parts,None,false,0,0); }
}

#[cfg(test)]
pub(super) fn layout(ir: &[f32]) -> Vec<f32> {
    let blocks = ir.len().div_ceil(B) + 1;
    let mut out = vec![0f32; (blocks + 1) * N];
    for k in 0..blocks {
        let mut re = [0f32; N];
        let mut im = [0f32; N];
        for (i, r) in re.iter_mut().enumerate() {
            let t = (k * B + i) as isize - B as isize;
            if t >= 0 && (t as usize) < ir.len() {
                *r = ir[t as usize];
            }
        }
        fft().run(&mut re, &mut im, false);
        for bin in 0..B {
            out[k * N + 2 * bin] = re[bin];
            out[k * N + 2 * bin + 1] = if bin == 0 { 0.0 } else { im[bin] };
        }
    }
    out[blocks * N] = f32::from_bits(TRAILER);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_a_direct_convolution_across_blocks() {
        let ir: Vec<f32> = (0..2500).map(|i| ((i * 37 % 101) as f32 - 50.0) / 400.0 * (-(i as f32) / 900.0).exp()).collect();
        let mut c = Convolver::new(&layout(&ir)).unwrap();
        let input: Vec<f32> = (0..B * 5).map(|i| ((i * 13 % 29) as f32 - 14.0) / 20.0).collect();
        let mut got = vec![0f32; B * 5];
        for (i, o) in input.chunks(B).zip(got.chunks_mut(B)) {
            c.process(i, o, 1.0);
        }
        for n in 0..B * 5 {
            let want: f32 = (0..=n).filter(|&m| n - m < ir.len()).map(|m| input[m] * ir[n - m]).sum();
            assert!((got[n] - want).abs() < 2e-3, "sample {n}: {} vs {want}", got[n]);
        }
    }

    #[test]
    fn a_silent_ring_gives_silence() {
        let mut c = Convolver::new(&layout(&[1.0, 0.5])).unwrap();
        let mut out = vec![1f32; B];
        for _ in 0..4 {
            c.process(&[0.0; B], &mut out, 1.0);
        }
        assert!(out.iter().all(|&v| v == 0.0));
    }

    #[test]
    fn process_keeps_spectral_storage_and_optional_history_is_scalar() {
        let mut c=Convolver::new(&layout(&[1.0,0.5])).unwrap();
        let pointers=(c.h_re.as_ptr(),c.h_im.as_ptr(),c.x_re.as_ptr(),c.x_im.as_ptr());
        let capacities=(c.h_re.capacity(),c.h_im.capacity(),c.x_re.capacity(),c.x_im.capacity());
        let parts=c.parts;let ir_floats=c.observation.ir_floats;let id=c.observation.id;
        let mut out=[0.0;B];
        for n in 0..4 { let mut input=[0.0;B];if n==0{input[0]=1.0};c.process(&input,&mut out,1.0); }
        assert_eq!(pointers,(c.h_re.as_ptr(),c.h_im.as_ptr(),c.x_re.as_ptr(),c.x_im.as_ptr()));
        assert_eq!(capacities,(c.h_re.capacity(),c.h_im.capacity(),c.x_re.capacity(),c.x_im.capacity()));
        drop(c);
        if id!=0 {
            let snapshot=victory_core::hitch_history::snapshot(None,32768);
            let rows:Vec<_>=snapshot.records.iter().filter(|r|r.event.domain==2 && r.event.request_id==id).collect();
            assert!(rows.iter().any(|r|r.event.stage==1 && r.event.status==0));
            let calls:Vec<_>=rows.iter().filter(|r|r.event.stage==2).collect();
            assert_eq!(calls.len(),4);assert_eq!(calls.last().unwrap().event.values[2],4);
            assert!(calls.iter().all(|r|r.event.values[0]==parts as u64 && r.event.values[1]==ir_floats && r.event.values[7]==B as u64));
            assert!(calls.iter().all(|r|r.event.known&16!=0 && r.event.known&32!=0));
            #[cfg(windows)]
            assert!(calls.iter().all(|r|r.qpc_valid && r.tid_valid && r.event.known&1!=0 && r.event.values[4]>=r.event.values[3] && r.event.values[5]==r.event.values[4]-r.event.values[3] && r.qpc>=r.event.values[4]));
            assert!(calls.iter().any(|r|r.event.values[6]==1));
            assert!(rows.iter().any(|r|r.event.stage==3));
        }
    }
}
