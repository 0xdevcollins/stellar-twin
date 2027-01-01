//! Twin for a web page. The module holds one offline Twin, continued from the
//! bytes of a `--cache` file, and answers the JSON-RPC methods the server
//! answers, with the same code (`stellar_twin_rpc::answer`).
//!
//! The page gives it three functions: the time and random bytes (twin-core's
//! `platform.rs`), and a place for warnings. It has no way to reach a network.
//! It lists a few more imports, of wasm-bindgen: the host depends on that for
//! random bytes it never asks for, and the loader makes those throw.
//! `js/twin-engine.mjs` loads it; nothing else should call these exports.
//!
//! Each call takes a buffer from [`twin_alloc`], which it frees, and leaves a
//! reply for [`twin_reply`] and [`twin_reply_len`]. If the module traps, its
//! state is no longer sound: the loader then stops using it, and finds the
//! panic's message in place of the reply.

#![cfg(target_family = "wasm")]

mod warnings;

use anyhow::Result;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::task::{Context, Poll, Wake};
use stellar_twin_core::bundle::Bundle;
use stellar_twin_core::state::SEQUENCE_OFFSET;
use stellar_twin_core::{Twin, TwinConfig};

thread_local! {
    static TWIN: RefCell<Option<Arc<Twin>>> = const { RefCell::new(None) };
    static REPLY: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Room for `len` bytes, for the page to fill and pass to one of the calls.
/// Drops the last reply.
#[no_mangle]
pub extern "C" fn twin_alloc(len: usize) -> *mut u8 {
    reply(String::new());
    Box::into_raw(vec![0u8; len].into_boxed_slice()).cast()
}

/// Where the last reply is.
#[no_mangle]
pub extern "C" fn twin_reply() -> *const u8 {
    REPLY.with_borrow(|reply| reply.as_ptr())
}

/// How long the last reply is.
#[no_mangle]
pub extern "C" fn twin_reply_len() -> usize {
    REPLY.with_borrow(Vec::len)
}

/// Starts a Twin from a cache file. Replies with an error, or with nothing.
///
/// # Safety
/// `file` must come from [`twin_alloc`] with this `len`, and is freed.
#[no_mangle]
pub unsafe extern "C" fn twin_start(file: *mut u8, len: usize) {
    report_problems();
    let file = take(file, len);
    let config = TwinConfig {
        upstream_url: String::new(),
        strict: false,
        allow_real_keys: false,
        sequence_offset: SEQUENCE_OFFSET,
        follow: false,
        cache: None,
        state: None,
        horizon: None,
        offline: true,
    };
    match Twin::from_cache(config, &file) {
        Ok(twin) => TWIN.set(Some(Arc::new(twin))),
        Err(e) => reply(format!("{e:#}")),
    }
}

/// Answers one JSON-RPC message. Replies with nothing to a notification.
///
/// # Safety
/// `message` must come from [`twin_alloc`] with this `len`, and is freed.
#[no_mangle]
pub unsafe extern "C" fn twin_rpc(message: *mut u8, len: usize) {
    let message = take(message, len);
    let twin = TWIN.with_borrow(Clone::clone).expect("no Twin was started");
    let answer = finish(stellar_twin_rpc::answer(&twin, None, &message));
    reply(answer.map(|a| a.to_string()).unwrap_or_default())
}

/// Replays a bundle on the state it holds, apart from the Twin here. Replies
/// with how the results compare to the recorded ones.
///
/// # Safety
/// `bundle` must come from [`twin_alloc`] with this `len`, and is freed.
#[no_mangle]
pub unsafe extern "C" fn twin_replay(bundle: *mut u8, len: usize) {
    report_problems();
    let bundle = take(bundle, len);
    let outcome = replay(&bundle).unwrap_or_else(|e| json!({"error": format!("{e:#}")}));
    reply(outcome.to_string())
}

fn replay(bundle: &[u8]) -> Result<Value> {
    let bundle: Bundle = serde_json::from_slice(bundle)?;
    let replay = bundle.replay()?;
    Ok(json!({
        "forkLedger": bundle.state.fork_ledger,
        "transactions": replay.outcomes.len(),
        "same": replay.outcomes == bundle.results,
        "hashes": bundle.hashes()?,
    }))
}

/// Without this a warning would be lost, and so would the reason for a trap.
fn report_problems() {
    std::panic::set_hook(Box::new(|panic| reply(panic.to_string())));
    warnings::start();
}

unsafe fn take(bytes: *mut u8, len: usize) -> Box<[u8]> {
    Box::from_raw(std::ptr::slice_from_raw_parts_mut(bytes, len))
}

fn reply(text: String) {
    REPLY.set(text.into_bytes());
}

/// Runs a call to its end. With one thread there is nothing to wait for, so
/// it never stops halfway.
fn finish<T>(call: impl Future<Output = T>) -> T {
    struct NoOne;
    impl Wake for NoOne {
        fn wake(self: Arc<Self>) {}
    }
    let waker = Arc::new(NoOne).into();
    match pin!(call).poll(&mut Context::from_waker(&waker)) {
        Poll::Ready(value) => value,
        Poll::Pending => unreachable!("a call waited, and a page has no other thread"),
    }
}
