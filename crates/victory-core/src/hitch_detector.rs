const CAPACITY: usize = 120;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Config {
    pub qpc_frequency: u64,
    pub absolute_ms: u64,
    pub relative_per_mille: u32,
    pub baseline_window: usize,
    pub baseline_min_samples: usize,
    pub cooldown_ms: u64,
    pub max_captures: u32,
}

impl Config {
    pub(crate) fn new(qpc_frequency: u64) -> Self {
        Self { qpc_frequency, absolute_ms: 100, relative_per_mille: 2000,
            baseline_window: CAPACITY, baseline_min_samples: 30,
            cooldown_ms: 60_000, max_captures: 3 }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ConfigError { Frequency, AbsoluteThreshold, RelativeThreshold, Baseline }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Process {
    pub pid: u32,
    pub birth_filetime: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Sample {
    pub frame: u64,
    pub last_qpc: Option<u64>,
    pub current_qpc: Option<u64>,
    pub thread_id: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind { Open, End, Censored }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CensorReason { None, StreamReset, ProcessBoundary, SampleLoss, GapReplaced }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Event {
    pub process: Process,
    pub kind: Kind,
    pub request_capture: bool,
    pub frame: u64,
    pub last_qpc: u64,
    pub current_qpc: u64,
    pub thread_id: u32,
    pub elapsed_ticks: u64,
    pub prior_sum_ticks: u128,
    pub prior_samples: usize,
    pub qpc_frequency: u64,
    pub censor_reason: CensorReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Invalid { MissingQpc, ZeroQpc, NonIncreasingQpc, MissingThread, RegressedFrame, InconsistentGap }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome { Observed, Duplicate, NeedBaseline, BelowThreshold, Cooldown, CaptureLimit, Invalid(Invalid) }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Observation {
    pub outcome: Outcome,
    pub event: Option<Event>,
    pub censored: Option<Event>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Stats {
    pub completed_samples: u64,
    pub invalid_samples: u64,
    pub lost_samples: u64,
    pub stream_resets: u64,
    pub captures: u32,
    pub baseline_samples: usize,
}

pub(crate) struct Detector {
    config: Config,
    process: Process,
    ring: [u64; CAPACITY],
    next: usize,
    sum: u128,
    stats: Stats,
    last_completed: Option<Sample>,
    open: Option<Event>,
    last_capture_qpc: Option<u64>,
}

impl Detector {
    pub(crate) fn new(config: Config, process: Process) -> Result<Self, ConfigError> {
        if config.qpc_frequency == 0 { return Err(ConfigError::Frequency); }
        if config.absolute_ms < 100 { return Err(ConfigError::AbsoluteThreshold); }
        if config.relative_per_mille == 0 { return Err(ConfigError::RelativeThreshold); }
        if !(30..=CAPACITY).contains(&config.baseline_window)
            || !(30..=config.baseline_window).contains(&config.baseline_min_samples) {
            return Err(ConfigError::Baseline);
        }
        Ok(Self { config, process, ring: [0; CAPACITY], next: 0, sum: 0,
            stats: Stats::default(), last_completed: None, open: None, last_capture_qpc: None })
    }

    pub(crate) fn stats(&self) -> Stats { self.stats }

    pub(crate) fn observe(&mut self, sample: Sample, completed: bool) -> Observation {
        let (start, now) = match self.validate(sample) {
            Ok(pair) => pair,
            Err(reason) => {
                self.stats.invalid_samples = self.stats.invalid_samples.saturating_add(1);
                return Observation { outcome: Outcome::Invalid(reason), event: None, censored: None };
            }
        };
        if self.last_completed.is_some_and(|last| same_gap(last, sample)) {
            return Observation { outcome: Outcome::Duplicate, event: None, censored: None };
        }
        let same_open = self.open.is_some_and(|open| event_matches(open, sample));
        let censored = if !same_open { self.censor(CensorReason::GapReplaced) } else { None };
        let (outcome, event) = if same_open {
            let open = self.open.as_mut().unwrap();
            open.current_qpc = now;
            open.elapsed_ticks = now - start;
            if completed {
                let mut end = self.open.take().unwrap();
                end.kind = Kind::End;
                end.request_capture = false;
                (Outcome::Observed, Some(end))
            } else { (Outcome::Duplicate, None) }
        } else {
            let outcome = self.admission(now - start, now);
            let event = if outcome == Outcome::Observed {
                let event = Event { process: self.process, kind: if completed { Kind::End } else { Kind::Open },
                    request_capture: true, frame: sample.frame, last_qpc: start, current_qpc: now,
                    thread_id: sample.thread_id, elapsed_ticks: now - start,
                    prior_sum_ticks: self.sum, prior_samples: self.stats.baseline_samples,
                    qpc_frequency: self.config.qpc_frequency, censor_reason: CensorReason::None };
                self.stats.captures += 1;
                self.last_capture_qpc = Some(now);
                if !completed { self.open = Some(event); }
                Some(event)
            } else { None };
            (outcome, event)
        };
        if completed {
            self.push(now - start);
            self.last_completed = Some(sample);
        }
        Observation { outcome, event, censored }
    }

    fn validate(&self, sample: Sample) -> Result<(u64, u64), Invalid> {
        let (Some(start), Some(now)) = (sample.last_qpc, sample.current_qpc) else { return Err(Invalid::MissingQpc); };
        if start == 0 || now == 0 { return Err(Invalid::ZeroQpc); }
        if now <= start { return Err(Invalid::NonIncreasingQpc); }
        if sample.thread_id == 0 { return Err(Invalid::MissingThread); }
        if let Some(last) = self.last_completed {
            if sample.frame < last.frame { return Err(Invalid::RegressedFrame); }
            if sample.frame == last.frame && !same_gap(last, sample) { return Err(Invalid::InconsistentGap); }
            if same_gap(last, sample) && now < last.current_qpc.unwrap() { return Err(Invalid::NonIncreasingQpc); }
            if sample.frame > last.frame && start < last.current_qpc.unwrap() { return Err(Invalid::NonIncreasingQpc); }
        }
        if let Some(open) = self.open {
            if sample.frame < open.frame { return Err(Invalid::RegressedFrame); }
            if sample.frame == open.frame && !event_matches(open, sample) { return Err(Invalid::InconsistentGap); }
            if now < open.current_qpc { return Err(Invalid::NonIncreasingQpc); }
            if sample.frame > open.frame && start < open.current_qpc { return Err(Invalid::NonIncreasingQpc); }
        }
        Ok((start, now))
    }

    fn admission(&self, ticks: u64, now: u64) -> Outcome {
        if self.stats.baseline_samples < self.config.baseline_min_samples { return Outcome::NeedBaseline; }
        if u128::from(ticks) * 1000 < u128::from(self.config.qpc_frequency) * u128::from(self.config.absolute_ms)
            || u128::from(ticks) * self.stats.baseline_samples as u128 * 1000
                < self.sum * u128::from(self.config.relative_per_mille) {
            return Outcome::BelowThreshold;
        }
        if self.stats.captures >= self.config.max_captures { return Outcome::CaptureLimit; }
        if self.last_capture_qpc.is_some_and(|last| now < last
            || u128::from(now - last) * 1000 < u128::from(self.config.qpc_frequency) * u128::from(self.config.cooldown_ms)) {
            return Outcome::Cooldown;
        }
        Outcome::Observed
    }

    fn push(&mut self, ticks: u64) {
        if self.stats.baseline_samples == self.config.baseline_window {
            self.sum -= u128::from(self.ring[self.next]);
        } else { self.stats.baseline_samples += 1; }
        self.ring[self.next] = ticks;
        self.sum += u128::from(ticks);
        self.next = (self.next + 1) % self.config.baseline_window;
        self.stats.completed_samples = self.stats.completed_samples.saturating_add(1);
    }

    fn censor(&mut self, reason: CensorReason) -> Option<Event> {
        self.open.take().map(|mut event| {
            event.kind = Kind::Censored;
            event.request_capture = false;
            event.censor_reason = reason;
            event
        })
    }

    pub(crate) fn reset(&mut self, process: Process) -> Option<Event> {
        let changed = process != self.process;
        let event = self.censor(if changed { CensorReason::ProcessBoundary } else { CensorReason::StreamReset });
        if changed {
            self.process = process;
            self.stats = Stats::default();
            self.last_capture_qpc = None;
        } else { self.stats.stream_resets = self.stats.stream_resets.saturating_add(1); }
        self.clear_baseline();
        event
    }

    pub(crate) fn note_loss(&mut self, count: u64) -> Option<Event> {
        if count == 0 { return None; }
        self.stats.lost_samples = self.stats.lost_samples.saturating_add(count);
        let event = self.censor(CensorReason::SampleLoss);
        self.clear_baseline();
        event
    }

    fn clear_baseline(&mut self) {
        self.next = 0;
        self.sum = 0;
        self.stats.baseline_samples = 0;
        self.last_completed = None;
    }
}

fn same_gap(a: Sample, b: Sample) -> bool {
    a.frame == b.frame && a.last_qpc == b.last_qpc && a.thread_id == b.thread_id
}

fn event_matches(event: Event, sample: Sample) -> bool {
    event.frame == sample.frame && Some(event.last_qpc) == sample.last_qpc && event.thread_id == sample.thread_id
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROCESS: Process = Process { pid: 4, birth_filetime: 123 };

    fn sample(frame: u64, start: u64, end: u64) -> Sample {
        Sample { frame, last_qpc: Some(start), current_qpc: Some(end), thread_id: 7 }
    }

    fn seeded(ms: u64) -> Detector {
        let mut detector = Detector::new(Config::new(1000), PROCESS).unwrap();
        for frame in 0..30 {
            assert_eq!(detector.observe(sample(frame, 1 + frame * ms, 1 + (frame + 1) * ms), true).outcome, Outcome::NeedBaseline);
        }
        detector
    }

    #[test]
    fn absolute_and_relative_edges_use_prior_baseline() {
        let mut low = seeded(50);
        assert_eq!(low.observe(sample(30, 1501, 1600), true).outcome, Outcome::BelowThreshold);
        let mut edge = seeded(50);
        let event = edge.observe(sample(30, 1501, 1601), true).event.unwrap();
        assert_eq!((event.prior_sum_ticks, event.prior_samples, event.elapsed_ticks), (1500, 30, 100));
        assert!(event.request_capture);
        let mut slow = seeded(60);
        assert_eq!(slow.observe(sample(30, 1801, 1920), true).outcome, Outcome::BelowThreshold);
        assert!(seeded(60).observe(sample(30, 1801, 1921), true).event.is_some());
    }

    #[test]
    fn heartbeat_then_end_admits_only_once() {
        let mut d = seeded(10);
        let start = d.observe(sample(30, 301, 401), false).event.unwrap();
        assert_eq!(start.kind, Kind::Open);
        assert_eq!(d.stats().baseline_samples, 30);
        assert_eq!(d.observe(sample(30, 301, 450), false).outcome, Outcome::Duplicate);
        let end = d.observe(sample(30, 301, 501), true).event.unwrap();
        assert_eq!((end.kind, end.elapsed_ticks, end.request_capture), (Kind::End, 200, false));
        assert_eq!(end.prior_sum_ticks, start.prior_sum_ticks);
        assert_eq!(d.observe(sample(30, 301, 501), true).outcome, Outcome::Duplicate);
        assert_eq!(d.observe(sample(30, 301, 600), false).outcome, Outcome::Duplicate);
        assert_eq!((d.stats().captures, d.stats().completed_samples), (1, 31));
    }

    #[test]
    fn cooldown_edge_and_process_budget() {
        let mut d = seeded(10);
        d.config.max_captures = 2;
        assert!(d.observe(sample(30, 301, 401), true).event.is_some());
        assert_eq!(d.observe(sample(31, 401, 60400), true).outcome, Outcome::Cooldown);
        assert!(d.observe(sample(32, 60400, 120401), true).event.is_some());
        assert_eq!(d.observe(sample(33, 120401, 240401), true).outcome, Outcome::CaptureLimit);
        let mut exact = seeded(10);
        exact.observe(sample(30, 301, 401), true);
        assert!(exact.observe(sample(31, 401, 60401), true).event.is_some());
    }

    #[test]
    fn reset_loss_and_birth_identity_are_explicit() {
        let mut d = seeded(10);
        d.observe(sample(30, 301, 401), false);
        assert_eq!(d.note_loss(2).unwrap().censor_reason, CensorReason::SampleLoss);
        assert_eq!((d.stats().lost_samples, d.stats().baseline_samples, d.stats().captures), (2, 0, 1));
        assert!(d.note_loss(0).is_none());
        d.reset(PROCESS);
        assert_eq!((d.stats().stream_resets, d.stats().captures), (1, 1));
        d.reset(Process { birth_filetime: 124, ..PROCESS });
        assert_eq!(d.stats(), Stats::default());
        assert_eq!(d.observe(sample(0, 1, 201), true).outcome, Outcome::NeedBaseline);
    }

    #[test]
    fn open_gap_censor_retains_last_observed_lower_bound() {
        let mut d = seeded(10);
        d.observe(sample(30, 301, 401), false);
        let result = d.observe(sample(31, 500, 700), false);
        let old = result.censored.unwrap();
        assert_eq!((old.kind, old.current_qpc, old.censor_reason), (Kind::Censored, 401, CensorReason::GapReplaced));
        assert!(!old.request_capture);
        assert_eq!(result.outcome, Outcome::Cooldown);
        d.config.cooldown_ms = 0;
        d.observe(sample(32, 700, 900), false);
        assert_eq!(d.reset(PROCESS).unwrap().censor_reason, CensorReason::StreamReset);
    }

    #[test]
    fn missing_invalid_and_regressed_qpc_never_enter_baseline() {
        let mut d = seeded(10);
        let cases = [
            (Sample { last_qpc: None, ..sample(30, 301, 401) }, Invalid::MissingQpc),
            (sample(30, 0, 401), Invalid::ZeroQpc),
            (sample(30, 301, 301), Invalid::NonIncreasingQpc),
            (sample(30, 301, 300), Invalid::NonIncreasingQpc),
            (Sample { thread_id: 0, ..sample(30, 301, 401) }, Invalid::MissingThread),
            (sample(28, 301, 401), Invalid::RegressedFrame),
            (sample(30, 300, 401), Invalid::NonIncreasingQpc),
            (sample(29, 300, 401), Invalid::InconsistentGap),
        ];
        for (s, reason) in cases { assert_eq!(d.observe(s, true).outcome, Outcome::Invalid(reason)); }
        assert_eq!((d.stats().invalid_samples, d.stats().completed_samples, d.stats().baseline_samples), (8, 30, 30));
        d.observe(sample(30, 301, 450), false);
        assert_eq!(d.observe(sample(30, 301, 449), true).outcome, Outcome::Invalid(Invalid::NonIncreasingQpc));
    }

    #[test]
    fn ring_replaces_exact_raw_values_in_constant_space() {
        let mut config = Config::new(1000);
        config.baseline_window = 30;
        let mut d = Detector::new(config, PROCESS).unwrap();
        for frame in 0..30 { d.observe(sample(frame, 1 + frame * 10, 11 + frame * 10), true); }
        for frame in 30..60 { d.observe(sample(frame, 301 + (frame - 30) * 20, 321 + (frame - 30) * 20), true); }
        assert_eq!((d.sum, d.stats().baseline_samples, d.stats().completed_samples), (600, 30, 60));
    }

    #[test]
    fn config_and_large_tick_arithmetic() {
        let mut c = Config::new(0);
        assert!(matches!(Detector::new(c, PROCESS), Err(ConfigError::Frequency)));
        c = Config::new(1000); c.absolute_ms = 99;
        assert!(matches!(Detector::new(c, PROCESS), Err(ConfigError::AbsoluteThreshold)));
        c = Config::new(1000); c.baseline_min_samples = 29;
        assert!(matches!(Detector::new(c, PROCESS), Err(ConfigError::Baseline)));
        c = Config::new(u64::MAX); c.absolute_ms = u64::MAX;
        let mut d = Detector::new(c, PROCESS).unwrap();
        for _ in 0..30 { d.push(u64::MAX); }
        assert_eq!(d.admission(u64::MAX, u64::MAX), Outcome::BelowThreshold);
    }

    #[test]
    fn fractional_millisecond_edges_and_configured_thresholds() {
        let mut c = Config::new(1001);
        c.relative_per_mille = 2000;
        let mut d = Detector::new(c, PROCESS).unwrap();
        for _ in 0..30 { d.push(50); }
        assert_eq!(d.admission(100, 1000), Outcome::BelowThreshold);
        assert_eq!(d.admission(101, 1000), Outcome::Observed);
        d.config.absolute_ms = 200;
        d.config.relative_per_mille = 3000;
        assert_eq!(d.admission(200, 1000), Outcome::BelowThreshold);
        assert_eq!(d.admission(201, 1000), Outcome::Observed);
        assert_eq!(Config::new(1000).max_captures, 3);
    }
}
