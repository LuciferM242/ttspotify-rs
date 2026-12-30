//! Keeps a broken file from taking the process down.
//!
//! Symphonia can panic, or believe a length in a damaged file and ask for
//! gigabytes. Either one ends the process, and in the tray that is every bot.
//! Files people send are therefore decoded on a guarded thread: when one of
//! those happens there, the thread reports it and sleeps for good. That leaks
//! the thread, which is the point: neither a panic hook nor an allocator may
//! fail any other way.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::{Cell, RefCell};

use tokio::sync::oneshot;

/// No real file needs this much in one piece.
const LARGEST: usize = 256 << 20;

thread_local! {
    static GUARDED: Cell<bool> = const { Cell::new(false) };
    static REPORT: RefCell<Option<oneshot::Sender<&'static str>>> = const { RefCell::new(None) };
}

/// Run `work` on a guarded thread. Must not be used for work holding a lock
/// anyone else needs.
pub(crate) async fn run<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
) -> Result<T, String> {
    let (result_tx, result) = oneshot::channel();
    let (report_tx, report) = oneshot::channel();
    std::thread::Builder::new()
        .name("file-decoder".into())
        .spawn(move || {
            REPORT.set(Some(report_tx));
            GUARDED.set(true);
            let result = work();
            GUARDED.set(false);
            let _ = result_tx.send(result);
        })
        .map_err(|e| format!("could not start the decoder: {e}"))?;
    tokio::select! {
        biased;
        Ok(result) = result => result,
        Ok(why) = report => Err(format!("the file broke the decoder: {why}")),
        else => Err("the file broke the decoder".to_string()),
    }
}

/// Called by the panic hook once it has logged. Does not return on a guarded thread.
pub(crate) fn hold_after_panic() {
    if GUARDED.try_with(Cell::get).unwrap_or(false) {
        hold("it panicked");
    }
}

fn hold(why: &'static str) -> ! {
    GUARDED.set(false);
    if let Some(report) = REPORT.take() {
        let _ = report.send(why);
    }
    loop {
        std::thread::park();
    }
}

struct Guarding;

fn check(size: usize) {
    if size > LARGEST && GUARDED.try_with(Cell::get).unwrap_or(false) {
        hold("it asked for too much memory");
    }
}

// SAFETY: every call goes to the system allocator unchanged. `check` either
// returns or never does; it cannot unwind.
unsafe impl GlobalAlloc for Guarding {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        check(layout.size());
        System.alloc(layout)
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        check(layout.size());
        System.alloc_zeroed(layout)
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        check(new_size);
        System.realloc(ptr, layout, new_size)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
    }
}

#[global_allocator]
static ALLOCATOR: Guarding = Guarding;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn work_that_ends_gives_its_result() {
        assert_eq!(run(|| Ok(5)).await, Ok(5));
        assert_eq!(run(|| Err::<(), _>("no".into())).await, Err("no".into()));
    }

    #[tokio::test]
    async fn a_huge_allocation_fails_the_work_not_the_process() {
        let got = run(|| Ok(std::hint::black_box(vec![0u8; 8 << 30]).len())).await;
        assert!(got.unwrap_err().contains("too much memory"));
        assert_eq!(vec![0u8; LARGEST + 1].len(), LARGEST + 1, "other threads are not limited");
    }

    #[tokio::test]
    async fn a_panic_fails_the_work_not_the_process() {
        // Release builds abort after the hook, so the hook has to hold the thread.
        let got = run(|| -> Result<(), String> {
            hold_after_panic();
            unreachable!()
        });
        assert!(got.await.unwrap_err().contains("panicked"));
        // Test builds unwind.
        assert!(run(|| -> Result<(), String> { panic!("broken file") }).await.is_err());
    }
}
