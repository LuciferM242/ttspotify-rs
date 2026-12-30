//! Logging setup: stdout + per-instance log file with rotation.
//!
//! Log file path is derived from the config path:
//!   config: ~/.config/ttspotify/myserver.json
//!   log:    ~/.config/ttspotify/logs/myserver.log

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::Layer;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::EnvFilter;

/// Directory where the panic hook writes `panics.log`. Set once during logging
/// init so the hook can dump panics synchronously to disk — the non-blocking
/// file writer may not flush on `panic = "abort"`, and the tray has no console
/// for the hook's `eprintln`, so without this a tray panic leaves no trace.
static PANIC_LOG_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Derive the log file path from a config file path.
/// Returns (log_dir, log_filename).
fn log_path_from_config(config_path: &str) -> (PathBuf, String) {
    let stem = Path::new(config_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("bot");
    // Each instance gets its own folder: the rotating appender prunes by
    // counting the files beside it, so sharing one directory made every
    // instance's retention depend on how noisy its neighbours were. Deriving
    // the folder from the config file's parent would also follow configs into
    // config/ and bury the logs there.
    (instance_log_dir(stem), "log".to_string())
}

/// Where one instance's logs live: `logs/<name>/`.
pub fn instance_log_dir(name: &str) -> PathBuf {
    crate::paths::logs_dir().join(name)
}

/// The most recent log file for an instance, for "open my log" menu items.
/// Files are named `<date>.log`, so the newest sorts last.
pub fn newest_log_file(log_dir: &Path) -> Option<PathBuf> {
    let mut newest: Option<PathBuf> = None;
    for entry in std::fs::read_dir(log_dir).ok()?.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        match &newest {
            Some(best) if path.file_name() <= best.file_name() => {}
            _ => newest = Some(path),
        }
    }
    newest
}

/// Where the panic hook writes `panics.log`: one level above the instance's
/// rotating-log directory, i.e. `logs/panics.log`. It must not sit beside the
/// rotated files — the appender prunes by filename suffix and `panics.log`
/// ends with `log`, so inside the instance dir the crash record was counted
/// against the 7-file retention and deleted a week after the crash.
fn panic_log_dir_for(log_dir: &Path) -> PathBuf {
    log_dir
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| log_dir.to_path_buf())
}

/// Create a daily-rotating file appender and non-blocking writer. If the file
/// appender can't be created (e.g. an unwritable log directory), fall back to
/// stderr instead of panicking at startup — a logging problem should never
/// prevent the bot from running.
fn create_file_writer(log_dir: &Path, log_filename: &str) -> (tracing_appender::non_blocking::NonBlocking, WorkerGuard) {
    if let Err(e) = std::fs::create_dir_all(log_dir) {
        eprintln!("Warning: failed to create log directory {}: {e}", log_dir.display());
    }
    // Remember where the panic hook writes crashes synchronously.
    let _ = PANIC_LOG_DIR.set(panic_log_dir_for(log_dir));
    match tracing_appender::rolling::RollingFileAppender::builder()
        .rotation(tracing_appender::rolling::Rotation::DAILY)
        .filename_suffix(log_filename)
        .max_log_files(7)
        .build(log_dir)
    {
        Ok(appender) => tracing_appender::non_blocking(appender),
        Err(e) => {
            eprintln!(
                "Warning: failed to create log file appender in {} ({e}); logging to stderr",
                log_dir.display()
            );
            tracing_appender::non_blocking(std::io::stderr())
        }
    }
}

/// Install a panic hook that records the panic (with a backtrace) via tracing
/// and to stderr before the process aborts. With `panic = "abort"` set in the
/// release profile, a panic in any thread takes down the whole process (in the
/// tray, every bot at once) — without this hook that happens with no trace of
/// where or why. Call once, as early as possible in each entry point.
pub fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "unknown location".to_string());
        let payload = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "<non-string panic payload>".to_string());
        tracing::error!("PANIC at {location}: {payload}\n{backtrace}");
        eprintln!("PANIC at {location}: {payload}\n{backtrace}");
        // Write the panic to a dedicated crash file synchronously — the only
        // path that reliably reaches disk under panic=abort with no console.
        if let Some(dir) = PANIC_LOG_DIR.get() {
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(dir.join("panics.log"))
            {
                let ts = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or(0);
                let _ = writeln!(f, "[unix:{ts}] PANIC at {location}: {payload}\n{backtrace}\n");
                let _ = f.flush();
            }
        }
        crate::audio::contain::hold_after_panic();
        // Preserve any prior hook behavior (e.g. default abort message).
        default_hook(info);
    }));
}

/// Default log filter.
///
/// symphonia is held at `error` because a track that fails to decrypt reaches
/// it as noise, and it reports every byte of that: one failed track produced
/// 8,626 "skipping junk at N bytes" and 1,430 "invalid mpeg audio header"
/// lines, 781 KB of log for three tracks. The failure itself is still reported
/// by librespot at error level, which is the line worth keeping.
///
/// `RUST_LOG` overrides this wholesale, so debugging a decode problem is still
/// possible with `RUST_LOG=symphonia_core=debug`.
const DEFAULT_FILTER: &str = "info,\
    symphonia_core=error,\
    symphonia_bundle_mp3=error,\
    symphonia_format_isomp4=error,\
    symphonia_metadata=error";

fn default_env_filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER))
}

#[cfg(test)]
mod filter_tests {
    use super::*;

    #[test]
    fn the_default_filter_parses() {
        // EnvFilter::new panics on a malformed directive, and this one is only
        // built when RUST_LOG is unset, so a typo would crash every ordinary
        // startup while a developer with RUST_LOG set saw nothing wrong.
        let filter = EnvFilter::new(DEFAULT_FILTER);
        let rendered = filter.to_string();
        assert!(rendered.contains("symphonia_core"), "got: {rendered}");
    }

    #[test]
    fn symphonia_is_quieter_than_everything_else() {
        // The point of the filter: the decode spam is suppressed while normal
        // logging stays at info.
        assert!(DEFAULT_FILTER.starts_with("info"));
        for target in [
            "symphonia_core",
            "symphonia_bundle_mp3",
            "symphonia_format_isomp4",
            "symphonia_metadata",
        ] {
            assert!(
                DEFAULT_FILTER.contains(&format!("{target}=error")),
                "{target} is not held at error, so its decode spam returns"
            );
        }
    }
}

#[cfg(test)]
mod audio_key_watch_tests {
    use super::*;
    use tracing_subscriber::layer::SubscriberExt;

    /// Run `body` with only the watch layer installed, from a clean state and
    /// with no other test touching the shared failure record. The lock is the
    /// one beside that state, not a local one: these tests and the audio_key
    /// tests share it, so a lock per module would not exclude them from each
    /// other.
    fn with_watch(body: impl FnOnce()) -> parking_lot::MutexGuard<'static, ()> {
        let guard = crate::spotify::audio_key::test_guard();
        let subscriber = tracing_subscriber::registry().with(AudioKeyWatch);
        tracing::subscriber::with_default(subscriber, body);
        guard
    }

    #[test]
    fn a_librespot_key_failure_is_seen_through_the_layer() {
        // The whole mechanism end to end: the layer must actually extract the
        // message text from an event. If tracing ever changes how the message
        // field is recorded, this fails rather than silently never matching.
        let _guard = with_watch(|| {
            tracing::error!("error audio key 0 1");
        });
        assert!(
            crate::spotify::audio_key::failed_recently(),
            "the layer did not recognise librespot's key failure"
        );
    }

    #[test]
    fn the_warning_form_is_seen_too() {
        let _guard = with_watch(|| {
            tracing::warn!(
                "Unable to load key, continuing without decryption: Service unavailable {{ audio key error }}"
            );
        });
        assert!(crate::spotify::audio_key::failed_recently());
    }

    #[test]
    fn a_key_failure_logged_through_the_log_crate_is_seen() {
        // The path that actually matters in production: librespot uses the
        // `log` crate, not tracing, so its records reach the layer through
        // tracing-log's bridge. Testing only native tracing events would leave
        // the real path unverified, and a bridge that named the message field
        // differently would make this fix silently do nothing.
        // The real subscribers are built with `.init()`, which installs this
        // bridge; `with_default` alone does not, so the test must install it.
        let _ = tracing_log::LogTracer::init();
        let _guard = with_watch(|| {
            log::error!("error audio key 0 1");
        });
        assert!(
            crate::spotify::audio_key::failed_recently(),
            "a librespot log record did not reach the watcher"
        );
    }

    #[test]
    fn ordinary_logging_does_not_arm_the_blame() {
        let _guard = with_watch(|| {
            tracing::warn!("skipping junk at 4096 bytes");
            tracing::error!("Unable to read audio file: end of stream");
            tracing::info!("error audio key 0 1"); // below warn: ignored
        });
        assert!(
            !crate::spotify::audio_key::failed_recently(),
            "a skip was blamed on the audio key with no key failure"
        );
    }
}

/// Watches librespot's own log for a refused audio key.
///
/// librespot reports this only as a log line: it warns, then streams the
/// undecryptable bytes anyway, so the reason never reaches us as a player
/// event. Catching it here lets the skip message name the real cause instead
/// of blaming the track.
struct AudioKeyWatch;

impl<S: tracing::Subscriber> Layer<S> for AudioKeyWatch {
    fn on_event(&self, event: &tracing::Event<'_>, _ctx: tracing_subscriber::layer::Context<'_, S>) {
        use tracing::field::{Field, Visit};

        // Key failures are logged at warn or error; skip the rest cheaply.
        if !matches!(
            *event.metadata().level(),
            tracing::Level::WARN | tracing::Level::ERROR
        ) {
            return;
        }

        struct MessageVisitor(String);
        impl Visit for MessageVisitor {
            fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }

        let mut visitor = MessageVisitor(String::new());
        event.record(&mut visitor);
        if crate::spotify::audio_key::is_audio_key_failure(&visitor.0) {
            crate::spotify::audio_key::note_failure();
        }
    }
}

/// Per-bot log files, keyed by the id their threads carry.
///
/// The tray runs every bot in one process. A thread-local subscriber only
/// covers the thread that set it, and a bot does its work on a tokio runtime
/// and its own threads, so routing per line - on the thread that emitted it -
/// is what actually keeps one bot's log to itself.
static BOT_LOGS: parking_lot::Mutex<Vec<(u64, tracing_appender::non_blocking::NonBlocking)>> =
    parking_lot::Mutex::new(Vec::new());

/// A bot's claim on its own log file. Dropping it flushes what is buffered and
/// gives the bot's threads back to the tray log.
#[cfg_attr(not(windows), allow(dead_code))]
pub struct BotLog {
    id: u64,
    _guard: WorkerGuard,
}

impl Drop for BotLog {
    fn drop(&mut self) {
        BOT_LOGS.lock().retain(|(id, _)| *id != self.id);
    }
}

/// Send what `id`'s threads log to `<log_dir>/<name>/<date>.log`.
#[cfg_attr(not(windows), allow(dead_code))]
pub fn register_bot_log(id: u64, log_dir: &Path, name: &str) -> BotLog {
    let (writer, guard) = create_file_writer(&log_dir.join(name), "log");
    BOT_LOGS.lock().push((id, writer));
    BotLog { id, _guard: guard }
}

/// Writes each line to the log of the bot whose thread produced it, or to the
/// tray's own log when the thread belongs to no bot.
///
/// A library that spawns threads of its own is the exception: librespot's
/// player thread carries no tag, so what it logs lands in the tray's log. The
/// bot's own threads - its runtime, including the blocking pool, and the audio
/// pipeline - are all tagged.
#[derive(Clone)]
pub struct BotRouter {
    tray: tracing_appender::non_blocking::NonBlocking,
}

impl BotRouter {
    /// The file this thread's lines belong in, chosen fresh each time: a
    /// thread's bot is fixed, but a bot's log comes and goes with the bot.
    pub fn writer_for_this_thread(&self) -> tracing_appender::non_blocking::NonBlocking {
        let id = crate::bot::identity::current_bot();
        if id != 0 {
            if let Some((_, writer)) = BOT_LOGS.lock().iter().find(|(bot, _)| *bot == id) {
                return writer.clone();
            }
        }
        self.tray.clone()
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for BotRouter {
    type Writer = tracing_appender::non_blocking::NonBlocking;

    fn make_writer(&'a self) -> Self::Writer {
        self.writer_for_this_thread()
    }
}

/// Initialize logging with both stdout and file output.
/// Returns a guard that must be kept alive for the file logger to flush.
pub fn init_logging(config_path: &str) -> WorkerGuard {
    let (log_dir, log_filename) = log_path_from_config(config_path);
    let (file_writer, guard) = create_file_writer(&log_dir, &log_filename);

    let stdout_layer = tracing_subscriber::fmt::layer()
        .with_target(false)
        .with_filter(tracing_subscriber::filter::LevelFilter::WARN);

    let file_layer = tracing_subscriber::fmt::layer()
        .with_target(false)
        .with_ansi(false)
        .with_writer(file_writer);

    tracing_subscriber::registry()
        .with(default_env_filter())
        .with(AudioKeyWatch)
        .with(stdout_layer)
        .with(file_layer)
        .init();

    tracing::debug!("Logging to {}", log_dir.join(&log_filename).display());

    guard
}

/// Logging for the one-shot CLI commands: plain lines on stderr, no file.
///
/// A second call is a no-op rather than a panic. `auth` set up its own
/// subscriber on top of this one with `init()`, which aborts the process when
/// a global subscriber already exists.
#[cfg_attr(windows, allow(dead_code))]
pub fn init_cli_logging(quiet: bool) {
    let _ = tracing_subscriber::fmt()
        .with_target(false)
        .with_writer(std::io::stderr)
        .without_time()
        .with_max_level(if quiet { tracing::Level::ERROR } else { tracing::Level::INFO })
        .try_init();
}

#[cfg_attr(not(windows), allow(dead_code))]
/// Initialize file-only logging (no stdout) as the global subscriber. Used by
/// the tray app. `<log_dir>/<name>/<date>.log` keeps the tray's own doings -
/// bots started and stopped, update checks, config saves. A line from a bot's
/// thread is routed to that bot's log instead (see `BotRouter`).
/// Returns a guard that must be kept alive for the file logger to flush.
pub fn init_file_logging(log_dir: &Path, name: &str) -> WorkerGuard {
    let (tray_writer, guard) = create_file_writer(&log_dir.join(name), "log");

    let file_layer = tracing_subscriber::fmt::layer()
        .with_target(false)
        .with_ansi(false)
        .with_thread_names(true)
        .with_writer(BotRouter { tray: tray_writer });

    tracing_subscriber::registry()
        .with(default_env_filter())
        .with(AudioKeyWatch)
        .with(file_layer)
        .init();

    guard
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A router with nothing registered: everything lands in the tray log.
    /// Drop the guard before reading the file: the writer is a background
    /// thread, and only the guard waits for it to finish writing.
    fn tray_only_router(dir: &Path) -> (BotRouter, WorkerGuard) {
        let (tray, guard) = create_file_writer(&dir.join("tray"), "log");
        (BotRouter { tray }, guard)
    }

    #[test]
    fn a_line_goes_to_the_log_of_the_bot_whose_thread_wrote_it() {
        use std::io::Write as _;

        let dir = scratch("routing");
        let (tray, tray_guard) = tray_only_router(&dir);
        let alpha = crate::bot::identity::next_bot_id();
        let beta = crate::bot::identity::next_bot_id();
        let alpha_log = register_bot_log(alpha, &dir, "alpha");
        let beta_log = register_bot_log(beta, &dir, "beta");

        for (id, line) in [(alpha, "alpha speaking
"), (beta, "beta speaking
")] {
            std::thread::spawn({
                let tray = tray.clone();
                move || {
                    crate::bot::identity::set_current_bot(id);
                    tray.writer_for_this_thread().write_all(line.as_bytes()).unwrap();
                }
            })
            .join()
            .unwrap();
        }
        // Untagged: nobody's bot, so it belongs to the tray.
        tray.writer_for_this_thread().write_all(b"tray speaking
").unwrap();

        drop(alpha_log);
        drop(beta_log);
        drop(tray);
        drop(tray_guard);

        let read = |name: &str| {
            let dir = dir.join(name);
            let file = std::fs::read_dir(&dir).unwrap().next().unwrap().unwrap().path();
            std::fs::read_to_string(file).unwrap()
        };
        assert_eq!(read("alpha"), "alpha speaking
");
        assert_eq!(read("beta"), "beta speaking
");
        assert_eq!(read("tray"), "tray speaking
");
        crate::bot::identity::set_current_bot(0);
    }

    #[test]
    fn a_stopped_bot_stops_claiming_its_lines() {
        use std::io::Write as _;

        let dir = scratch("routing_after_stop");
        let (tray, tray_guard) = tray_only_router(&dir);
        let id = crate::bot::identity::next_bot_id();
        let bot_log = register_bot_log(id, &dir, "gone");
        crate::bot::identity::set_current_bot(id);
        drop(bot_log);

        // The thread keeps its tag after the bot is gone; without the
        // unregister its lines would be written to a file nothing flushes.
        tray.writer_for_this_thread().write_all(b"after the bot stopped
").unwrap();
        drop(tray);
        drop(tray_guard);

        let tray_dir = dir.join("tray");
        let file = std::fs::read_dir(&tray_dir).unwrap().next().unwrap().unwrap().path();
        assert_eq!(std::fs::read_to_string(file).unwrap(), "after the bot stopped
");
        crate::bot::identity::set_current_bot(0);
    }

    #[test]
    fn cli_logging_can_be_set_up_twice() {
        init_cli_logging(false);
        init_cli_logging(true);
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join(format!("ttspotify_logging_{}_{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn retention_keeps_a_week_of_files_and_spares_the_crash_record() {
        let logs = scratch("retention");
        let dir = logs.join("alpha");
        std::fs::create_dir_all(&dir).unwrap();
        for day in 1..=10 {
            std::fs::write(dir.join(format!("2020-01-{day:02}.log")), "old").unwrap();
        }
        std::fs::write(dir.join("notes.txt"), "mine").unwrap();
        std::fs::write(logs.join("panics.log"), "crash").unwrap();

        let (writer, guard) = create_file_writer(&dir, "log");
        drop(writer);
        drop(guard);

        let logs_left = std::fs::read_dir(&dir)
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().ends_with(".log"))
            .count();
        assert_eq!(logs_left, 7, "six old days plus today's file");
        assert!(dir.join("notes.txt").exists());
        assert_eq!(std::fs::read_to_string(logs.join("panics.log")).unwrap(), "crash");
    }

    #[test]
    fn a_panic_is_written_to_the_crash_record() {
        let logs = scratch("panic_record");
        let (_writer, _guard) = create_file_writer(&logs.join("alpha"), "log");
        // Another test in this process may have set the folder first.
        let dir = PANIC_LOG_DIR.get().unwrap().clone();
        install_panic_hook();
        let marker = format!("crash-record-test-{}", std::process::id());
        let caught = std::panic::catch_unwind(|| panic!("{marker}"));
        assert!(caught.is_err());
        let record = std::fs::read_to_string(dir.join("panics.log")).unwrap();
        assert!(record.contains(&marker), "the panic was not recorded");
    }

    #[test]
    fn an_unwritable_log_folder_falls_back_instead_of_failing() {
        // A file where the folder should be: neither the folder nor the
        // appender can be created, and startup must carry on.
        let logs = scratch("unwritable");
        std::fs::write(logs.join("alpha"), "a file, not a folder").unwrap();
        let (mut writer, guard) = create_file_writer(&logs.join("alpha"), "log");
        use std::io::Write as _;
        writer.write_all(b"still logging\n").unwrap();
        drop(writer);
        drop(guard);
        assert!(logs.join("alpha").is_file());
    }

    #[test]
    fn newest_log_file_picks_the_latest_date() {
        let dir = scratch("newest");
        for day in ["2026-08-01.log", "2026-08-09.log", "2026-07-30.log"] {
            std::fs::write(dir.join(day), "x").unwrap();
        }
        let newest = newest_log_file(&dir).expect("a log should be found");
        assert_eq!(newest.file_name().unwrap(), "2026-08-09.log");
    }

    #[test]
    fn newest_log_file_is_none_for_an_empty_or_missing_folder() {
        let dir = scratch("empty");
        assert!(newest_log_file(&dir).is_none());
        assert!(newest_log_file(&dir.join("nope")).is_none());
    }

    #[test]
    fn the_panic_log_lives_outside_the_rotated_folder() {
        // Inside `logs/<name>/` the rotating appender counted panics.log
        // against its 7-file retention (the suffix filter matches anything
        // ending in "log") and deleted the crash record a week later.
        let (instance_dir, _) = log_path_from_config("/anywhere/config/alpha.json");
        let panic_dir = panic_log_dir_for(&instance_dir);
        assert_ne!(panic_dir, instance_dir);
        assert_eq!(Some(panic_dir.as_path()), instance_dir.parent());
    }

    #[test]
    fn each_instance_logs_into_its_own_folder() {
        // Shared directories made one instance's retention depend on how noisy
        // its neighbours were.
        let (dir_a, name_a) = log_path_from_config("/anywhere/config/alpha.json");
        let (dir_b, _) = log_path_from_config("/anywhere/config/beta.json");
        assert_ne!(dir_a, dir_b);
        assert!(dir_a.ends_with("alpha"), "got {}", dir_a.display());
        assert_eq!(name_a, "log");
    }
}
