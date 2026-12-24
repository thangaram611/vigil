//! Test-only utilities shared across the crate's in-crate (`#[cfg(test)]`) unit
//! tests. Compiled ONLY under `cfg(test)`.

use std::cell::RefCell;
use std::sync::Once;

thread_local! {
    static LOG: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// What `f` logs on this thread.
///
/// The subscriber is the whole process's. `tracing` remembers for all threads
/// whether anyone listens to a line, and asks the thread that reaches it first: a
/// subscriber of this thread alone would miss a line another one reached before.
pub(crate) fn logged(f: impl FnOnce()) -> String {
    struct ThisThread;
    impl std::io::Write for ThisThread {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            LOG.with_borrow_mut(|log| log.extend_from_slice(bytes));
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    static SUBSCRIBER: Once = Once::new();
    SUBSCRIBER.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_writer(|| ThisThread)
            .with_ansi(false)
            .finish();
        tracing::subscriber::set_global_default(subscriber).unwrap();
        // For the lines other threads reached while it was being set.
        tracing::callsite::rebuild_interest_cache();
    });
    LOG.take();
    f();
    String::from_utf8(LOG.take()).unwrap()
}

/// Tests run on many threads, and `tracing` remembers for all of them whether
/// anyone listens to a line.
#[test]
fn a_line_another_thread_reached_first_is_captured() {
    let warn = || tracing::warn!("reached");
    let log = logged(|| {
        std::thread::spawn(warn).join().unwrap();
        warn();
    });
    assert_eq!(log.matches("reached").count(), 1, "{log}");
}
