use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use tracing::{Event as TraceEvent, Metadata, Subscriber, field::{Field, Visit}, span::{Attributes, Id, Record}};
use victory_gpu::intercept::{self, Event};

pub static REJECTIONS: AtomicU64 = AtomicU64::new(0);

pub fn sample(sequence: u64) -> Event {
    Event { kind: intercept::RESOURCE_MAP, object: sequence + 10, address: sequence + 20,
        length: sequence + 30, arg0: sequence, arg1: sequence + 40,
        context: sequence + 50, status: -7, flags: 5, ..Default::default() }
}

pub fn digest(e: &Event) -> u64 {
    u64::from(e.size) + u64::from(e.kind) + e.object + e.address + e.length
        + e.arg0 + e.arg1 + e.context + u64::from(e.status as u32) + u64::from(e.flags)
}

pub struct Capture;
struct Fields(String);
impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        self.0.push_str(&format!(" {}={value:?}", field.name()));
    }
}
impl Subscriber for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool { true }
    fn new_span(&self, _: &Attributes<'_>) -> Id { Id::from_u64(1) }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, event: &TraceEvent<'_>) {
        let mut fields = Fields(String::new());
        event.record(&mut fields);
        if fields.0.contains("API payload rejected; active generation retained")
            && fields.0.contains("unsupported payload descriptor size/version/count")
            && fields.0.contains("batch.reload.dll") {
            let n = REJECTIONS.fetch_add(1, Ordering::SeqCst) + 1;
            println!("REJECTION pid={} count={n} reason=unsupported-descriptor path=batch.reload.dll", std::process::id());
        }
    }
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

pub fn install_capture() { tracing::subscriber::set_global_default(Capture).unwrap(); }
