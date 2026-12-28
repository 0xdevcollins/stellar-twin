//! Passes Twin's warnings to the page, as the server prints them: an entry
//! that is not in the recording is served as absent, and nobody should have to
//! guess that.

use std::fmt::{Debug, Write};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Level, Metadata, Subscriber};

#[link(wasm_import_module = "page")]
extern "C" {
    /// Shows `len` bytes of text at `text`.
    fn warn(text: *const u8, len: usize);
}

pub fn start() {
    // It fails only if it was done before, which is as good.
    let _ = tracing::subscriber::set_global_default(Warnings);
}

struct Warnings;

impl Subscriber for Warnings {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() <= Level::WARN
    }

    fn event(&self, event: &Event<'_>) {
        let mut text = Message(String::new());
        event.record(&mut text);
        // SAFETY: the page copies the text and keeps no pointer.
        unsafe { warn(text.0.as_ptr(), text.0.len()) };
    }

    // Twin opens no spans.
    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

struct Message(String);

impl Visit for Message {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        if field.name() == "message" {
            let _ = write!(self.0, "{value:?}");
        }
    }
}
