//! Bot instance manager for the system tray.
//!
//! Manages multiple bot instances, each running in its own thread with a
//! tokio runtime. Status updates flow back via crossbeam channel.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use parking_lot::Mutex;
use std::thread;

use crate::bot::runner::{BotExit, RunnerEvent};

/// Status of a bot instance, displayed in tray menu and tooltip.
#[derive(Debug, Clone)]
pub enum BotStatus {
    Stopped,
    Starting,
    Connecting,
    Authenticating,
    Connected,
    Playing(String),
    Disconnected,
    Error(String),
}

impl std::fmt::Display for BotStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BotStatus::Stopped => write!(f, "Stopped"),
            BotStatus::Starting => write!(f, "Starting..."),
            BotStatus::Connecting => write!(f, "Connecting to server..."),
            BotStatus::Authenticating => write!(f, "Authenticating Spotify..."),
            BotStatus::Connected => write!(f, "Connected, Idle"),
            BotStatus::Playing(track) => write!(f, "Connected, Playing: {track}"),
            BotStatus::Disconnected => write!(f, "Disconnected"),
            BotStatus::Error(msg) => write!(f, "Error: {msg}"),
        }
    }
}

/// A single bot instance with its thread and status.
struct BotInstance {
    name: String,
    config_path: PathBuf,
    /// Identifies this bot for the audio-key attribution. Allocated once per
    /// instance rather than per run: a restart is the same bot, and allocating
    /// per run would leave a stale entry behind on every restart.
    audio_key_id: u64,
    status: Arc<Mutex<BotStatus>>,
    thread: Option<thread::JoinHandle<()>>,
    shutdown: Option<Arc<AtomicBool>>,
}

impl BotInstance {
    fn new(name: String, config_path: PathBuf) -> Self {
        Self {
            name,
            config_path,
            audio_key_id: crate::bot::identity::next_bot_id(),
            status: Arc::new(Mutex::new(BotStatus::Stopped)),
            thread: None,
            shutdown: None,
        }
    }

    fn is_running(&self) -> bool {
        self.thread.as_ref().is_some_and(|t| !t.is_finished())
    }
}

/// What `start` should do given the instance's current thread state.
#[derive(Debug, PartialEq, Eq)]
enum StartAction {
    /// Thread alive, no stop signalled: a second start is a no-op.
    AlreadyRunning,
    /// No live thread: start normally.
    Fresh,
    /// Thread alive but stop already signalled (Stop clicked a moment ago):
    /// wait for the old thread to exit, then start — otherwise the quick
    /// Stop-then-Start sequence silently does nothing.
    DeferAfterStop,
}

fn start_disposition(running: bool, stop_signalled: bool) -> StartAction {
    match (running, stop_signalled) {
        (false, _) => StartAction::Fresh,
        (true, false) => StartAction::AlreadyRunning,
        (true, true) => StartAction::DeferAfterStop,
    }
}

/// Manages multiple bot instances from config files.
pub struct BotManager {
    instances: HashMap<String, BotInstance>,
    status_tx: crossbeam_channel::Sender<(String, BotStatus)>,
    config_problems: Vec<String>,
}

impl BotManager {
    pub fn new(status_tx: crossbeam_channel::Sender<(String, BotStatus)>) -> Self {
        Self {
            instances: HashMap::new(),
            status_tx,
            config_problems: Vec::new(),
        }
    }

    /// Add every config not already known and return the new names. Files
    /// that look like configs but cannot be used are logged and kept in
    /// `config_problems`, since nothing else in the tray would mention them.
    pub fn load_configs(&mut self) -> Vec<String> {
        let (configs, problems) = crate::config::list_configs_and_problems();
        for problem in &problems {
            tracing::warn!("Config not loaded: {problem}");
        }
        self.config_problems = problems;
        let mut names = Vec::new();
        for (name, path) in configs {
            if !self.instances.contains_key(&name) {
                self.instances
                    .insert(name.clone(), BotInstance::new(name.clone(), path));
                names.push(name);
            }
        }
        names
    }

    /// Why each unusable config file was passed over by the last load.
    pub fn config_problems(&self) -> &[String] {
        &self.config_problems
    }

    pub fn statuses(&self) -> Vec<(String, BotStatus)> {
        let mut result: Vec<_> = self
            .instances
            .iter()
            .map(|(name, inst)| {
                let status = inst.status.lock().clone();
                (name.clone(), status)
            })
            .collect();
        result.sort_by(|a, b| a.0.cmp(&b.0));
        result
    }

    pub fn start(&mut self, name: &str) -> bool {
        let (running, stop_signalled) = match self.instances.get(name) {
            Some(inst) => (
                inst.is_running(),
                inst.shutdown
                    .as_ref()
                    .is_some_and(|f| f.load(std::sync::atomic::Ordering::Relaxed)),
            ),
            None => return false,
        };
        match start_disposition(running, stop_signalled) {
            StartAction::AlreadyRunning => return false,
            StartAction::DeferAfterStop => {
                // The old thread is still winding down from stop_nonblocking;
                // hand off to the restart machinery, which waits for it to
                // exit before starting fresh.
                self.restart_nonblocking(name);
                return true;
            }
            StartAction::Fresh => {}
        }
        let inst = match self.instances.get_mut(name) {
            Some(i) => i,
            None => return false,
        };

        let config_path = inst.config_path.clone();
        let status = inst.status.clone();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_flag = shutdown.clone();
        let status_tx = self.status_tx.clone();
        let bot_name = name.to_string();
        let bot_id = inst.audio_key_id;

        *status.lock() = BotStatus::Starting;
        let _ = status_tx.send((bot_name.clone(), BotStatus::Starting));

        let handle = match thread::Builder::new()
            .name(format!("bot-{name}"))
            .spawn(move || {
                run_bot_instance(config_path, status, shutdown_flag, status_tx, bot_name, bot_id);
            }) {
            Ok(h) => Some(h),
            Err(e) => {
                tracing::error!("[{}] Failed to spawn bot thread: {e}", inst.name);
                *inst.status.lock() = BotStatus::Error(format!("Thread spawn failed: {e}"));
                let _ = self.status_tx.send((name.to_string(), BotStatus::Error(format!("Thread spawn failed: {e}"))));
                return false;
            }
        };

        inst.thread = handle;
        inst.shutdown = Some(shutdown);
        true
    }

    pub fn stop(&mut self, name: &str) -> bool {
        let inst = match self.instances.get_mut(name) {
            Some(i) => i,
            None => return false,
        };
        if !inst.is_running() {
            return false;
        }
        if let Some(flag) = &inst.shutdown {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        if let Some(handle) = inst.thread.take() {
            let _ = handle.join();
        }
        *inst.status.lock() = BotStatus::Stopped;
        let _ = self.status_tx.send((name.to_string(), BotStatus::Stopped));
        inst.shutdown = None;
        true
    }

    /// Signal a bot to stop without blocking. The bot thread will exit on its
    /// own and send a status update through the channel. Use this from the GUI
    /// thread to avoid freezing the UI.
    pub fn stop_nonblocking(&mut self, name: &str) -> bool {
        let inst = match self.instances.get_mut(name) {
            Some(i) => i,
            None => return false,
        };
        if !inst.is_running() {
            return false;
        }
        if let Some(flag) = &inst.shutdown {
            flag.store(true, std::sync::atomic::Ordering::Relaxed);
        }
        true
    }

    /// Signal a bot to stop, then start it again once the old thread finishes.
    /// Runs in a background thread to avoid blocking the GUI.
    pub fn restart_nonblocking(&mut self, name: &str) {
        // Signal stop first
        if !self.stop_nonblocking(name) {
            // Not running, just start
            self.start(name);
            return;
        }
        // Spawn a thread that waits for the old bot to exit, then restarts
        let inst = match self.instances.get_mut(name) {
            Some(i) => i,
            None => return,
        };
        let old_handle = inst.thread.take();
        let config_path = inst.config_path.clone();
        let status = inst.status.clone();
        let status_tx = self.status_tx.clone();
        let bot_name = name.to_string();
        let bot_id = inst.audio_key_id;
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_flag = shutdown.clone();

        *status.lock() = BotStatus::Starting;
        let _ = status_tx.send((bot_name.clone(), BotStatus::Starting));

        let handle = match thread::Builder::new()
            .name(format!("bot-{name}"))
            .spawn(move || {
                // Wait for old thread to finish
                if let Some(h) = old_handle {
                    let _ = h.join();
                }
                thread::sleep(std::time::Duration::from_millis(500));
                run_bot_instance(config_path, status, shutdown_flag, status_tx, bot_name, bot_id);
            }) {
            Ok(h) => Some(h),
            Err(e) => {
                tracing::error!("[{}] Failed to spawn restart thread: {e}", inst.name);
                *inst.status.lock() = BotStatus::Error(format!("Restart failed: {e}"));
                let _ = self.status_tx.send((name.to_string(), BotStatus::Error(format!("Restart failed: {e}"))));
                return;
            }
        };

        inst.thread = handle;
        inst.shutdown = Some(shutdown);
    }

    /// Signal all bots to stop without blocking. Use this from the GUI
    /// thread (e.g. on_destroy) to avoid freezing the event loop.
    pub fn stop_all_nonblocking(&mut self) {
        let names: Vec<String> = self.instances.keys().cloned().collect();
        for name in names {
            self.stop_nonblocking(&name);
        }
    }

    /// Signal all bots to stop, then wait up to `timeout` (total, across all
    /// instances) for their threads to finish so they can disconnect cleanly
    /// from the TeamTalk server and persist config. Use on app exit: a bounded
    /// wait avoids both an ungraceful drop and a frozen-forever GUI.
    pub fn stop_all_with_timeout(&mut self, timeout: std::time::Duration) {
        // Signal everyone first so they shut down in parallel.
        self.stop_all_nonblocking();
        let deadline = std::time::Instant::now() + timeout;
        let names: Vec<String> = self.instances.keys().cloned().collect();
        for name in names {
            let inst = match self.instances.get_mut(&name) {
                Some(i) => i,
                None => continue,
            };
            if let Some(handle) = inst.thread.take() {
                // Only wait for bots with a live session: they see the shutdown
                // flag within one 100ms poll and disconnect cleanly. A bot still
                // starting/connecting is blocked inside a connect/login wait and
                // can't respond until it times out — waiting for it just delays
                // exit (the process is going away and the half-open connection
                // gets dropped either way), so abandon it immediately.
                let live = matches!(
                    *inst.status.lock(),
                    BotStatus::Connected | BotStatus::Playing(_)
                );
                if live {
                    // Poll for completion until the shared deadline. If the
                    // thread finishes, join it; if the deadline passes first,
                    // abandon it (dropping the handle detaches it) rather than
                    // blocking on join() forever — the process is exiting anyway.
                    loop {
                        if handle.is_finished() {
                            let _ = handle.join();
                            break;
                        }
                        if std::time::Instant::now() >= deadline {
                            tracing::warn!("[{name}] did not shut down within timeout; abandoning thread");
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                } else {
                    tracing::info!("[{name}] no live session; not waiting on exit");
                }
            }
            *inst.status.lock() = BotStatus::Stopped;
            inst.shutdown = None;
        }
    }

    /// Stop a bot and forget it, for when its config is being deleted.
    ///
    /// The wait is bounded the way exit's is: a connected bot answers the
    /// shutdown flag within one poll and leaves the server cleanly, while one
    /// stuck in a connect/login wait cannot answer until the SDK's own timeout
    /// and is not worth freezing the menu for. Either way the instance is
    /// dropped, so nothing tries to start it again from a config that is about
    /// to go.
    pub fn forget(&mut self, name: &str, timeout: std::time::Duration) -> bool {
        self.stop_nonblocking(name);
        let deadline = std::time::Instant::now() + timeout;
        if let Some(inst) = self.instances.get_mut(name) {
            // Only a bot with a live session can answer: it sees the flag
            // within one poll and disconnects. One still connecting is stuck
            // inside the SDK's login wait and cannot respond until that times
            // out — and this runs on the message-loop thread, so waiting for
            // it would freeze the tray for the full timeout to no purpose.
            let live = matches!(
                *inst.status.lock(),
                BotStatus::Connected | BotStatus::Playing(_)
            );
            if let Some(handle) = inst.thread.take() {
                if live {
                    while !handle.is_finished() {
                        if std::time::Instant::now() >= deadline {
                            tracing::warn!("[{name}] did not stop in time; removing it anyway");
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(20));
                    }
                    if handle.is_finished() {
                        let _ = handle.join();
                    }
                } else {
                    tracing::info!("[{name}] no live session; not waiting while removing it");
                }
            }
        }
        let removed = self.instances.remove(name).is_some();
        if removed {
            let _ = self.status_tx.send((name.to_string(), BotStatus::Stopped));
        }
        removed
    }

    pub fn config_path(&self, name: &str) -> Option<PathBuf> {
        self.instances.get(name).map(|i| i.config_path.clone())
    }

    pub fn is_running(&self, name: &str) -> bool {
        self.instances.get(name).is_some_and(|i| i.is_running())
    }
}

/// A failed run that had been up at least this long counts as a fresh outage
/// (retry count restarts at 1) rather than another strike in a losing streak.
const FRESH_OUTAGE_AFTER: std::time::Duration = std::time::Duration::from_secs(120);

/// Next value of the error-retry counter after a failed run that lasted
/// `run_duration`. The counter exists to stop a bot that cannot start at all
/// from restarting forever — but it never reset on recovery, so it counted
/// every outage of the bot thread's lifetime: six transient server outages
/// spread over months (each individually recovered) permanently stopped the
/// bot. A run that stayed up a while before failing is a new outage, not a
/// continuation of the last one.
fn next_error_retries(previous: u32, run_duration: std::time::Duration) -> u32 {
    if run_duration >= FRESH_OUTAGE_AFTER {
        1
    } else {
        previous + 1
    }
}

/// Run a single bot instance in its own tokio runtime.
fn run_bot_instance(
    config_path: PathBuf,
    status: Arc<Mutex<BotStatus>>,
    shutdown: Arc<AtomicBool>,
    status_tx: crossbeam_channel::Sender<(String, BotStatus)>,
    name: String,
    bot_id: u64,
) {
    // Tag every thread this bot runs on. Its log lines are routed by that tag,
    // and so is a Spotify audio-key failure, which must be attributed to this
    // bot and not to a sibling in the same tray process.
    crate::bot::identity::set_current_bot(bot_id);
    let _bot_log = crate::logging::register_bot_log(bot_id, &crate::paths::logs_dir(), &name);

    let update_status = |new_status: BotStatus| {
        *status.lock() = new_status.clone();
        let _ = status_tx.send((name.clone(), new_status));
    };

    let rt = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        // Everything the bot does happens on these threads: its log lines,
        // and librespot's key failure, which is logged from a runtime worker.
        .on_thread_start(move || crate::bot::identity::set_current_bot(bot_id))
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            update_status(BotStatus::Error(format!("Runtime: {e}")));
            return;
        }
    };

    // Bridge runner events to tray BotStatus
    let (event_tx, event_rx) = crossbeam_channel::unbounded::<RunnerEvent>();
    let bridge_status = status.clone();
    let bridge_tx = status_tx.clone();
    let bridge_name = name.clone();
    std::thread::spawn(move || {
        while let Ok(evt) = event_rx.recv() {
            let new_status = match evt {
                RunnerEvent::Connecting => BotStatus::Connecting,
                RunnerEvent::Authenticating => BotStatus::Authenticating,
                RunnerEvent::Connected | RunnerEvent::Idle => BotStatus::Connected,
                RunnerEvent::Playing(track) => BotStatus::Playing(track),
                RunnerEvent::Disconnected => BotStatus::Disconnected,
                RunnerEvent::Error(msg) => BotStatus::Error(msg),
            };
            *bridge_status.lock() = new_status.clone();
            let _ = bridge_tx.send((bridge_name.clone(), new_status));
        }
    });

    let config_path_str = config_path.to_str().unwrap_or("").to_string();
    // Auto-recover from run_bot errors (e.g. reconnect exhausted, server down
    // at startup) with capped exponential backoff before giving up.
    const MAX_ERROR_RETRIES: u32 = 5;
    let mut error_retries: u32 = 0;
    // Carries the current channel across restarts (in memory); config default
    // is used on a fresh start.
    let last_channel = Arc::new(Mutex::new(None));
    rt.block_on(async {
        loop {
            // Reload config each iteration so edits take effect on restart
            let cfg = match crate::config::BotConfig::load(&config_path_str) {
                Ok(c) => c,
                Err(e) => {
                    update_status(BotStatus::Error(format!("Config: {e}")));
                    return;
                }
            };

            let shutdown_clone = shutdown.clone();
            let event_tx_clone = event_tx.clone();
            let run_started = std::time::Instant::now();
            match crate::bot::runner::run_bot(
                cfg,
                config_path_str.clone(),
                shutdown_clone,
                Some(event_tx_clone),
                last_channel.clone(),
            )
            .await
            {
                Ok(BotExit::Restart) => {
                    // Bot requested restart (user sent "rs" command)
                    tracing::info!("[{name}] Restart requested, restarting...");
                    update_status(BotStatus::Starting);
                    shutdown.store(false, std::sync::atomic::Ordering::Relaxed);
                    // Verify event bridge is still alive before restarting
                    if event_tx.send(RunnerEvent::Idle).is_err() {
                        tracing::warn!("[{name}] Event bridge dead, cannot restart");
                        update_status(BotStatus::Stopped);
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(500));
                    continue;
                }
                Ok(_) => {
                    update_status(BotStatus::Stopped);
                }
                Err(e) => {
                    // Don't retry if the user asked the bot to stop. The stop
                    // itself is what usually surfaces as the error here (a
                    // reconnect wait aborted mid-flight returns Err before the
                    // runner's shutdown check), so the status is Stopped — the
                    // user got what they asked for — and the error text goes
                    // to the log. Showing Error left the tray permanently
                    // reading "Error: Lost connection..." for a deliberate stop.
                    if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                        tracing::info!("[{name}] Stopped while handling: {e}");
                        update_status(BotStatus::Stopped);
                        break;
                    }
                    error_retries = next_error_retries(error_retries, run_started.elapsed());
                    if error_retries > MAX_ERROR_RETRIES {
                        tracing::error!("[{name}] Giving up after {MAX_ERROR_RETRIES} restart attempts: {e}");
                        update_status(BotStatus::Error(e.to_string()));
                        break;
                    }
                    let backoff = std::cmp::min(60, 5u64 * (1 << (error_retries - 1)));
                    tracing::warn!("[{name}] Bot error: {e}; retry {error_retries}/{MAX_ERROR_RETRIES} in {backoff}s");
                    update_status(BotStatus::Error(format!("{e} (retrying in {backoff}s)")));
                    // Wait, but wake early if the user requests shutdown.
                    for _ in 0..(backoff * 10) {
                        if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                            break;
                        }
                        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                    }
                    if shutdown.load(std::sync::atomic::Ordering::Relaxed) {
                        update_status(BotStatus::Stopped);
                        break;
                    }
                    update_status(BotStatus::Starting);
                    continue;
                }
            }
            // Reset the error counter after any clean (Ok) outcome.
            error_retries = 0;
            break;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{start_disposition, StartAction};

    #[test]
    fn fresh_start_when_no_live_thread() {
        assert_eq!(start_disposition(false, false), StartAction::Fresh);
        // Stale stop flag from a finished thread doesn't matter.
        assert_eq!(start_disposition(false, true), StartAction::Fresh);
    }

    #[test]
    fn running_without_stop_is_a_noop() {
        assert_eq!(start_disposition(true, false), StartAction::AlreadyRunning);
    }

    #[test]
    fn start_after_stop_signal_defers_instead_of_noop() {
        // Quick Stop-then-Start from the tray: thread alive but already told
        // to stop. Must queue the start, not silently drop it.
        assert_eq!(start_disposition(true, true), StartAction::DeferAfterStop);
    }

    use super::{next_error_retries, FRESH_OUTAGE_AFTER};
    use std::time::Duration;

    #[test]
    fn rapid_failures_count_up() {
        // Bot cannot start at all: each quick failure is another strike.
        assert_eq!(next_error_retries(0, Duration::from_secs(2)), 1);
        assert_eq!(next_error_retries(1, Duration::from_secs(2)), 2);
        assert_eq!(next_error_retries(4, Duration::from_secs(30)), 5);
    }

    #[test]
    fn a_long_healthy_run_makes_the_next_failure_a_fresh_outage() {
        // The bug: strikes accumulated across the thread's whole lifetime, so
        // six transient outages months apart permanently stopped the bot.
        assert_eq!(next_error_retries(4, FRESH_OUTAGE_AFTER), 1);
        assert_eq!(next_error_retries(5, Duration::from_secs(3600)), 1);
    }
}
