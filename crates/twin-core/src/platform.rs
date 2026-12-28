//! What Twin needs from the machine it runs on: the time, random bytes, and a
//! deep stack for the host.
//!
//! In a web page (wasm32-unknown-unknown) there is no operating system to ask.
//! The page supplies the time and the random bytes, as functions the module
//! imports, and there is one thread with the stack the browser gives.

#[cfg(not(target_family = "wasm"))]
pub use native::*;
#[cfg(target_family = "wasm")]
pub use page::*;

#[cfg(not(target_family = "wasm"))]
mod native {
    use anyhow::{anyhow, Result};
    pub use std::time::Instant;

    /// Simulation runs deep host recursion; Stellar RPC gives it 100 MiB.
    const DEEP_STACK: usize = 100 * 1024 * 1024;

    /// The computer's clock, in Unix seconds.
    pub fn real_time() -> Result<i64> {
        Ok(std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs() as i64)
    }

    /// Fills `bytes` from the operating system's generator.
    pub fn fill_random(bytes: &mut [u8]) -> Result<()> {
        getrandom::getrandom(bytes).map_err(|e| anyhow!("no random bytes: {e}"))
    }

    /// Runs `work`, which `what` names in errors, on its own thread with a
    /// large stack.
    pub fn on_deep_stack<T: Send>(
        thread: &str,
        what: &str,
        work: impl FnOnce() -> Result<T> + Send,
    ) -> Result<T> {
        std::thread::scope(|scope| {
            let handle = std::thread::Builder::new()
                .name(thread.into())
                .stack_size(DEEP_STACK)
                .spawn_scoped(scope, work);
            match handle {
                Ok(h) => h.join().unwrap_or_else(|_| Err(anyhow!("{what} panicked"))),
                Err(e) => Err(anyhow!("could not start a thread for {what}: {e}")),
            }
        })
    }
}

#[cfg(target_family = "wasm")]
mod page {
    use anyhow::Result;
    use std::time::Duration;

    #[link(wasm_import_module = "page")]
    extern "C" {
        /// Milliseconds since 1970, as `Date.now()` gives them.
        fn now() -> f64;
        /// Fills `len` bytes at `bytes`, as `crypto.getRandomValues()` does.
        fn random(bytes: *mut u8, len: usize);
    }

    fn milliseconds() -> f64 {
        // SAFETY: it takes nothing and returns a number.
        unsafe { now() }
    }

    /// The page's clock, in Unix seconds.
    pub fn real_time() -> Result<i64> {
        Ok((milliseconds() / 1000.0) as i64)
    }

    /// Fills `bytes` from the page's generator.
    pub fn fill_random(bytes: &mut [u8]) -> Result<()> {
        // SAFETY: the page writes `len` bytes there and keeps no pointer.
        unsafe { random(bytes.as_mut_ptr(), bytes.len()) };
        Ok(())
    }

    /// `std::time::Instant` on the page's clock: the standard one panics in a
    /// page.
    pub struct Instant(f64);

    impl Instant {
        pub fn now() -> Self {
            Self(milliseconds())
        }

        pub fn elapsed(&self) -> Duration {
            // Never negative, though the page's clock can be set back.
            Duration::from_millis((milliseconds() - self.0) as u64)
        }
    }

    /// Runs `work` where it is: a page has no other thread to give it.
    pub fn on_deep_stack<T: Send>(
        _thread: &str,
        _what: &str,
        work: impl FnOnce() -> Result<T> + Send,
    ) -> Result<T> {
        work()
    }
}
