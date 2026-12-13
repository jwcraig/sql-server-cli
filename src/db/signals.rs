use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

static IDLE: LazyLock<Arc<AtomicBool>> = LazyLock::new(|| Arc::new(AtomicBool::new(true)));
static ACTIVE_REQUESTS: Mutex<usize> = Mutex::new(0);
static HANDLERS: OnceLock<io::Result<()>> = OnceLock::new();

// Keep the handler's idle check lock-free. A mutex serializes changes to the
// count because compare can have two requests in flight on different sessions.
pub(super) struct ActiveRequest;

impl ActiveRequest {
    pub(super) fn new() -> Self {
        let mut count = ACTIVE_REQUESTS.lock().expect("active request count");
        IDLE.store(false, Ordering::SeqCst);
        *count += 1;
        Self
    }
}

impl Drop for ActiveRequest {
    fn drop(&mut self) {
        let mut count = ACTIVE_REQUESTS.lock().expect("active request count");
        *count -= 1;
        if *count == 0 {
            IDLE.store(true, Ordering::SeqCst);
        }
    }
}

fn install_handlers() -> io::Result<()> {
    HANDLERS
        .get_or_init(install)
        .as_ref()
        .copied()
        .map_err(io::Error::other)
}

#[cfg(unix)]
fn install() -> io::Result<()> {
    use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGTERM};

    for signal in [SIGINT, SIGTERM, SIGHUP] {
        signal_hook::flag::register_conditional_default(signal, Arc::clone(&IDLE))?;
    }
    Ok(())
}

#[cfg(unix)]
pub(super) struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Signals {
    pub(super) fn new() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};

        install_handlers()?;
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    pub(super) async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.hangup.recv() => "SIGHUP",
        }
    }
}

#[cfg(windows)]
use tokio::sync::watch;

#[cfg(windows)]
static INTERRUPTS: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::Sender::new(()));

#[cfg(windows)]
fn install() -> io::Result<()> {
    use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

    // Initialize both shared values before Windows can call the handler.
    LazyLock::force(&IDLE);
    LazyLock::force(&INTERRUPTS);
    // SAFETY: handle_console_interrupt has the required calling convention,
    // stays available for the process lifetime, and uses thread-safe state.
    if unsafe { SetConsoleCtrlHandler(Some(handle_console_interrupt), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(windows)]
unsafe extern "system" fn handle_console_interrupt(event: u32) -> windows_sys::core::BOOL {
    use windows_sys::Win32::System::Console::CTRL_C_EVENT;

    if event != CTRL_C_EVENT || IDLE.load(Ordering::SeqCst) {
        return 0;
    }
    INTERRUPTS.send_replace(());
    1
}

#[cfg(windows)]
pub(super) struct Signals(watch::Receiver<()>);

#[cfg(windows)]
impl Signals {
    pub(super) fn new() -> io::Result<Self> {
        install_handlers()?;
        Ok(Self(INTERRUPTS.subscribe()))
    }

    pub(super) async fn recv(&mut self) -> &'static str {
        let _ = self.0.changed().await;
        "Ctrl-C"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_becomes_idle_after_all_requests_end() {
        assert!(IDLE.load(Ordering::SeqCst));
        let first = ActiveRequest::new();
        let second = ActiveRequest::new();
        assert!(!IDLE.load(Ordering::SeqCst));
        drop(first);
        assert!(!IDLE.load(Ordering::SeqCst));
        drop(second);
        assert!(IDLE.load(Ordering::SeqCst));
    }
}
