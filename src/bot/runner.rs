//! Reusable bot runner.
//!
//! Contains the full bot lifecycle: TeamTalk setup, Spotify auth,
//! audio pipeline, command processor, and event loop.
//! Used by both the standalone binary and the Windows tray manager.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use librespot_core::spotify_uri::SpotifyUri;
use librespot_playback::player::PlayerEvent;

use crate::bot::commands::{BotCommand, PlaybackMode};
use crate::bot::state::{PlaybackStatus, PlayerState, SharedState};
use crate::config::BotConfig;
use crate::error::BotError;
use crate::i18n::Key;
use crate::spotify::metadata::SpotifyMetadata;
use crate::spotify::player::SpotifyPlayer;

/// How the bot exited.
#[derive(Debug, Clone, PartialEq)]
pub enum BotExit {
    /// Clean quit (user sent quit command).
    Quit,
    /// Restart requested (user sent restart command).
    Restart,
    /// External shutdown signal (tray stop button, systemd stop).
    Shutdown,
    /// Kicked off the server and configured not to come back.
    Kicked,
}

/// Status events sent to the tray (or any observer).
#[derive(Debug, Clone)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum RunnerEvent {
    Connecting,
    Authenticating,
    Connected,
    Playing(String),
    Idle,
    Disconnected,
    Error(String),
}

/// How the runner should handle Spotify auth at startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupAuthPlan {
    /// Connect eagerly; a failure aborts startup (interactive contexts, where
    /// the user is present to complete or fix the OAuth flow).
    ConnectFatal,
    /// Connect eagerly with cached credentials; on failure log, disable
    /// Spotify, and keep running. Used when OAuth is infeasible (systemd):
    /// dying here would loop TeamTalk login/logout via Restart=on-failure.
    ConnectBestEffort,
    /// Don't touch Spotify at startup (YouTube-only user, no cached creds);
    /// the connection happens lazily on the first Spotify command.
    Skip,
}

/// Decide the startup auth plan from what's cached, what the default service
/// is, and whether an interactive OAuth flow could succeed in this process.
fn startup_auth_plan(
    has_cached_credentials: bool,
    spotify_is_default: bool,
    oauth_feasible: bool,
) -> StartupAuthPlan {
    if !has_cached_credentials && !spotify_is_default {
        StartupAuthPlan::Skip
    } else if oauth_feasible {
        StartupAuthPlan::ConnectFatal
    } else {
        StartupAuthPlan::ConnectBestEffort
    }
}

/// Counts consecutive track-start failures so a queue of broken tracks (or a
/// broken repeat-mode track) stops instead of auto-skipping forever. Spotify
/// failures surface synchronously from start_track; YouTube loads are
/// fire-and-forget and report back later via TrackEnded { error }, so YouTube
/// starts must NOT reset the streak — only a clean track end (or a successful
/// Spotify start) does.
struct StartFailureBrake {
    consec: u32,
    cap: u32,
}

impl StartFailureBrake {
    fn new(cap: u32) -> Self {
        Self { consec: 0, cap }
    }

    /// A track started (Spotify) or finished (any service) cleanly.
    fn on_success(&mut self) {
        self.consec = 0;
    }

    /// A track failed to start or errored out. Returns true when the streak
    /// hit the cap: caller must stop playback and go idle (streak resets).
    fn on_failure(&mut self) -> bool {
        self.consec += 1;
        if self.consec >= self.cap {
            self.consec = 0;
            true
        } else {
            false
        }
    }
}

/// Settles when the audio pipeline has reported "nothing left to play" twice
/// in a row. A single empty poll isn't proof — a PCM chunk can be in flight
/// between the channel and the framer; a busy poll restarts the count.
struct DrainWait {
    consecutive: u32,
}

impl DrainWait {
    fn new() -> Self {
        Self { consecutive: 0 }
    }

    /// Feed one drained-or-not observation; returns true once settled.
    fn observe(&mut self, drained: bool) -> bool {
        if drained {
            self.consecutive += 1;
        } else {
            self.consecutive = 0;
        }
        self.consecutive >= 2
    }
}

/// A natural end-of-track fires when the decoder finished writing the song
/// into the buffer — several seconds before listeners hear the end. Advancing
/// right away wipes that tail (users heard every song cut short). Wait for
/// the pipeline to actually run dry, then advance; the after_track stale
/// guard cancels this if the user skipped or stopped in the meantime.
fn spawn_drained_advance(
    cmd_tx: tokio::sync::mpsc::UnboundedSender<BotCommand>,
    state: SharedState,
    pipeline_drained: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    after_track: Option<String>,
) {
    // A replay or seek during the wait reloads the same track, so the uri
    // check in Next cannot tell; the epoch can.
    let epoch = state.lock().advance_epoch();
    tokio::spawn(async move {
        // Hard cap so a wedged pipeline can't stall the queue forever:
        // the buffer is seconds deep, 30s is far beyond any real drain.
        // Paused time doesn't count — a pause during the tail holds the
        // buffer indefinitely on purpose, and the cap firing then would
        // yank a paused bot onto the next track.
        const MAX_WAIT: std::time::Duration = std::time::Duration::from_secs(30);
        let mut started = std::time::Instant::now();
        let mut wait = DrainWait::new();
        loop {
            if pause_flag.load(Ordering::Relaxed) {
                started = std::time::Instant::now();
            } else {
                if wait.observe(pipeline_drained.load(Ordering::Relaxed)) {
                    break;
                }
                if started.elapsed() > MAX_WAIT {
                    tracing::warn!("Track-end drain wait timed out; advancing anyway");
                    break;
                }
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        if state.lock().advance_epoch() != epoch {
            tracing::debug!("Dropping drained advance: the track was played again");
            return;
        }
        let _ = cmd_tx.send(BotCommand::Next { user_id: 0, after_track, failed: false });
    });
}

/// Whether reaching this point in the queue should pull in more radio
/// recommendations.
///
/// Why radio is staying out of it, or `None` when it should extend the queue.
///
/// Radio extends the queue when playback reaches the last entry. Repeat means
/// "keep playing what is already here", and the two used to fight: repeat-track
/// never moved on, so the queue always looked exhausted and seeded a fetch on
/// every loop, and repeat-queue never got to wrap because radio kept extending
/// past the end - which silently turned repeat-queue into a no-op and grew the
/// queue for as long as the bot played.
///
/// The reason is returned rather than a bare bool because "radio did nothing"
/// is as confusing to diagnose as "radio fired when I did not expect it", and
/// neither used to leave a trace in the log.
fn radio_skip_reason(
    radio_on: bool,
    allow_recommend: bool,
    at_end: bool,
    repeat_active: bool,
) -> Option<&'static str> {
    if !radio_on {
        return Some("radio is off");
    }
    if !allow_recommend {
        return Some("the current track came from a YouTube playlist");
    }
    if repeat_active {
        return Some("a repeat mode is on");
    }
    if !at_end {
        return Some("there are still tracks queued");
    }
    None
}

/// Whether an auto-advance (sent when a track ended or failed) is stale: the
/// queue has already moved past the track it was advancing from — usually a
/// manual `n` processed in the same instant the track ended. Firing it anyway
/// would advance twice and skip a track. Manual skips (`after_track` None) are
/// never stale.
fn auto_advance_is_stale(after_track: Option<&str>, current: Option<&str>) -> bool {
    match after_track {
        None => false,
        Some(expected) => current != Some(expected),
    }
}

/// New playback position after a relative seek, floored at 0. Widened to i64
/// so no input can overflow: `(current as i32 + offset)` used to wrap for
/// `sf2147483`-class offsets and turn a forward seek into a random one.
/// `replay` relies on the floor (it seeks by -86_400_000 to reach 0).
fn apply_seek_offset(current_ms: u32, offset_ms: i32) -> u32 {
    (i64::from(current_ms) + i64::from(offset_ms)).clamp(0, i64::from(u32::MAX)) as u32
}

/// Whether a self channel-change requires flushing the injected audio stream.
/// Moving to a different channel restarts the SDK's voice stream for the new
/// channel's codec; audio blocks straddling that transition leave the encoder
/// in a garbled state until the stream is ended and restarted (the same thing
/// a manual pause/play does). The initial join (no previous channel) and
/// same-channel rejoins don't need it.
fn channel_move_needs_flush(
    prev: ::teamtalk::types::ChannelId,
    new: ::teamtalk::types::ChannelId,
) -> bool {
    prev != ::teamtalk::types::ChannelId(0) && prev != new
}

/// Whether a `MySelfKicked` event removed the bot from the server. `source` is
/// `TTMessage.nSource`: greater than zero is a kick from that channel.
fn kicked_off_server(source: i32) -> bool {
    source <= 0
}

/// What to do about a `MySelfKicked` event.
fn kick_action(source: i32, rejoin_after: Option<u32>) -> KickAction {
    if !kicked_off_server(source) {
        return KickAction::Ignore;
    }
    match rejoin_after {
        None => KickAction::Stop,
        Some(secs) => KickAction::Rejoin(secs),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KickAction {
    Ignore,
    Stop,
    Rejoin(u32),
}

/// Sleep for `total`, returning false if `shutdown` was set before it elapsed.
fn wait_or_shutdown(shutdown: &Arc<AtomicBool>, total: Duration) -> bool {
    let deadline = Instant::now() + total;
    loop {
        if shutdown.load(Ordering::Relaxed) {
            return false;
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(Duration::from_millis(100)));
    }
}

/// Run a single bot instance. Returns when the bot exits.
///
/// - `config`: Bot configuration.
/// - `config_path`: Path to config file (for saving runtime changes).
/// - `shutdown`: External shutdown signal. Set to true to stop the bot.
/// - `event_tx`: Optional channel for status updates (used by tray).
/// - `last_channel`: In-memory carry of the current channel across a restart.
///   Applied only to the TT-connection config copy (never to `config` itself,
///   so ConfigStore/the config file keep the configured default). On a `rs`
///   restart it holds the channel the bot was in, so it rejoins there; `None`
///   (fresh process start) joins the configured default.
pub async fn run_bot(
    config: BotConfig,
    config_path: String,
    shutdown: Arc<AtomicBool>,
    event_tx: Option<crossbeam_channel::Sender<RunnerEvent>>,
    last_channel: Arc<parking_lot::Mutex<Option<String>>>,
) -> Result<BotExit, BotError> {
    let send_event = {
        let tx = event_tx.clone();
        move |evt: RunnerEvent| {
            if let Some(ref tx) = tx {
                let _ = tx.send(evt);
            }
        }
    };

    tracing::info!("TeamTalk Spotify Bot starting...");
    tracing::info!("Config loaded from {}", config_path);
    // On a background worker, not inline: probing the runtime RUNS it to ask
    // its version, which costs ~0.9 s warm and several seconds cold — and that
    // was sitting between launch and the TeamTalk login. The log line arriving
    // a moment later is fine; delaying the connect for it is not.
    tokio::task::spawn_blocking(log_startup_versions);

    let mut initial_state = PlayerState::new();
    initial_state.radio_enabled = config.radio_enabled;
    initial_state.repeat = crate::bot::state::RepeatMode::from_flags(config.repeat_track, config.repeat_queue);
    initial_state.shuffle = config.shuffle;
    initial_state.active_service = config.default_service;
    initial_state.enabled_services = config.enabled_services;
    let state: SharedState = Arc::new(parking_lot::Mutex::new(initial_state));
    let volume = Arc::new(AtomicU8::new(config.volume.min(config.max_volume)));

    let (audio_tx, audio_rx) = crossbeam_channel::bounded::<Vec<i16>>(256);
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel::<BotCommand>();

    send_event(RunnerEvent::Connecting);
    // Only the TT connection copy gets the restart channel override; the real
    // `config` (and thus ConfigStore) keeps the configured default channel, so
    // the config file's channel_name is never rewritten.
    let tt_config = {
        let mut c = config.clone();
        if let Some(ch) = last_channel.lock().clone() {
            if ch != c.channel_name {
                tracing::info!("Restart: rejoining last channel {ch} (default is {})", c.channel_name);
                c.channel_name = ch;
            }
        }
        c
    };
    let client = tokio::task::spawn_blocking(move || {
        crate::tt::connection::setup_teamtalk(&tt_config)
    }).await.map_err(|e| BotError::TeamTalk(format!("TT setup task failed: {e}")))??;
    let client = Arc::new(client);
    // The SDK sends a new login inside the poll that reports a server kick,
    // before the event loop sees the kick. Hooks run ahead of that login.
    client.set_hooks(::teamtalk::ClientHooks::default().on_myself_kicked(|client, message| {
        if kicked_off_server(message.source()) {
            client.disable_auto_reconnect();
        }
    }));

    send_event(RunnerEvent::Connected);

    // Spawn audio pipeline thread
    let pipeline_client = client.clone();
    let pipeline_volume = volume.clone();
    let pipeline_config = config.clone();
    let audio_reset = Arc::new(AtomicBool::new(false));
    let timing_reset = Arc::new(AtomicBool::new(false));
    let pause_flag = Arc::new(AtomicBool::new(false));
    // Set on a self channel-move: the pipeline ends and restarts the injected
    // stream (like a manual pause/play) without touching position counters.
    let stream_flush = Arc::new(AtomicBool::new(false));
    // True while the pipeline has nothing left to play; end-of-track advances
    // wait on this so the buffered tail of a song reaches listeners first.
    let pipeline_drained = Arc::new(AtomicBool::new(true));
    // Set only for the duration of a Spotify session recovery: the paused
    // pipeline discards incoming PCM instead of holding it, so the dying
    // librespot player's blocking sink send can never park its thread forever
    // (whose join in Player::drop would deadlock the recovery task).
    let recovery_drain = Arc::new(AtomicBool::new(false));
    // Realtime playback position (ms injected since last reset), written by the
    // pipeline and read by the YouTube player for accurate `c`/seek positions.
    let pipeline_pos_ms = Arc::new(AtomicU32::new(0));
    let pipeline_reset = audio_reset.clone();
    let pipeline_timing_reset = timing_reset.clone();
    let pipeline_pause = pause_flag.clone();
    let pipeline_stream_flush = stream_flush.clone();
    let pipeline_drained_flag = pipeline_drained.clone();
    // Internal teardown signal set on EVERY run_bot exit (including the
    // reconnect-exhausted Err path, which must not touch the shared `shutdown`
    // — that would stop the supervisor from retrying). Keeps the pipeline
    // thread from leaking across tray restart-retries.
    let local_shutdown = Arc::new(AtomicBool::new(false));
    let pipeline_shutdown = local_shutdown.clone();
    let pipeline_pos = pipeline_pos_ms.clone();
    let pipeline_recovery_drain = recovery_drain.clone();
    // The pipeline is the one bot thread the runtime does not start, so it
    // carries the tag over itself; without it every line it logs would land in
    // the tray's log instead of this bot's.
    let pipeline_bot = crate::bot::identity::current_bot();
    let sdk_watch = Arc::new(crate::tt::sdk_watch::SdkWatch::new());
    let pipeline_watch = sdk_watch.clone();
    std::thread::spawn(move || {
        crate::bot::identity::set_current_bot(pipeline_bot);
        let mut pipeline = crate::audio::pipeline::AudioPipeline::new(
            audio_rx,
            pipeline_client,
            pipeline_volume,
            pipeline_reset,
            pipeline_timing_reset,
            pipeline_pause,
            pipeline_stream_flush,
            pipeline_drained_flag,
            pipeline_recovery_drain,
            pipeline_shutdown,
            pipeline_pos,
            pipeline_watch,
            &pipeline_config,
        );
        pipeline.run();
    });

    let auth = crate::spotify::auth::SpotifyAuth::new();
    let session = auth.new_session();

    // Connect Spotify eagerly only if credentials are already cached or Spotify
    // is the default service. A YouTube-only user with no cached credentials is
    // never sent to the browser at startup; the connection happens lazily on
    // their first Spotify command instead (see `ensure_spotify!`). When OAuth
    // is infeasible (systemd: no browser, no stdin) a failure must NOT abort —
    // we've already logged into TeamTalk, so exiting turns Restart=on-failure
    // into a nonstop login/logout loop on the server.
    let spotify_connected = if !config.enabled_services.spotify {
        // Spotify is disabled in this config: never touch the cached login,
        // even though one may exist install-wide. This is the whole point of
        // the switch — a bot on someone else's server must not be able to
        // reach the owner's account.
        tracing::info!("Spotify is disabled in this config; skipping auth entirely");
        false
    } else { match startup_auth_plan(
        auth.has_cached_credentials(),
        config.default_service == crate::services::Service::Spotify,
        auth.oauth_feasible(),
    ) {
        StartupAuthPlan::ConnectFatal => {
            send_event(RunnerEvent::Authenticating);
            auth.connect_existing(&session).await?;
            true
        }
        StartupAuthPlan::ConnectBestEffort => {
            send_event(RunnerEvent::Authenticating);
            match auth.connect_existing(&session).await {
                Ok(()) => true,
                Err(e) => {
                    tracing::error!(
                        "Spotify is unavailable and interactive login is impossible here: {e}. \
                         Continuing without Spotify; {}, then restart.",
                        crate::hints::sign_in_spotify()
                    );
                    false
                }
            }
        }
        StartupAuthPlan::Skip => {
            tracing::info!("Skipping Spotify auth at startup; no cached credentials and default service is YouTube");
            false
        }
    } };

    // Wrap the (possibly-connected) session in a shared holder so the recovery
    // routine can swap in a freshly-rebuilt session after a session death. The
    // player is rebuilt on recovery; the metadata client reads the holder live.
    let session_holder = Arc::new(parking_lot::Mutex::new(session));
    let (player, event_rx) = {
        let s = session_holder.lock().clone();
        SpotifyPlayer::new(s, &config, audio_tx.clone())
    };
    let metadata = SpotifyMetadata::new(session_holder.clone());
    // Apply the cache policy once on the way up, so an install that has been
    // over the limit or sitting on stale tracks is tidied even if nothing is
    // played this run. Off the startup path: it walks the cache directories.
    tokio::spawn(async {
        tokio::task::spawn_blocking(crate::audio_cache::sweep_to_settings).await.ok();
    });
    // Shared with the recovery supervisor for rebuilding a dead session.
    let auth = Arc::new(auth);
    let youtube_metadata = Arc::new(crate::youtube::metadata::YouTubeMetadata::new(&config)?);
    // Warm rustypipe's visitor-data cache in the background. The first YouTube
    // request otherwise pays a cold-cache scrape of music.youtube.com, which is
    // exactly the step that fails intermittently (consent wall / changed page /
    // bot-flagged IP). Doing one throwaway search at startup fills the cache
    // (reused for ~50 requests, persisted to rustypipe_cache.json) so a user's
    // first real search skips that fragile path. Fire-and-forget: the result is
    // ignored and a failure here is harmless (retry_once handles it later).
    if config.enabled_services.youtube {
        let warm = youtube_metadata.clone();
        tokio::spawn(async move {
            match warm.search_tracks("music", 1).await {
                Ok(_) => tracing::debug!("YouTube visitor-data cache warmed"),
                Err(e) => tracing::debug!("YouTube cache warm-up skipped: {e}"),
            }
        });
    }
    let youtube_player = crate::youtube::player::YouTubePlayer::new(
        audio_tx.clone(),
        youtube_metadata.clone(),
        cmd_tx.clone(),
        state.clone(),
        pipeline_pos_ms.clone(),
    );

    let web = crate::files::web::WebClient::new()
        .map_err(|e| BotError::Playback(format!("could not set up the web client: {e}")))?;
    let channel_files = crate::files::channel::ChannelFiles::new(client.clone());
    let file_player = crate::files::player::FilePlayer::new(
        web.clone(),
        channel_files.clone(),
        config.local_files,
        cmd_tx.clone(),
        audio_tx.clone(),
        state.clone(),
        pipeline_pos_ms.clone(),
    );

    // Session-recovery coordination (see `spotify_supervisor`). `recovery_notify`
    // wakes the supervisor immediately; `recovery_suspended` latches after a
    // give-up so it stops auto-retrying until a Spotify command clears it.
    let recovery_notify = Arc::new(tokio::sync::Notify::new());
    let recovery_suspended = Arc::new(AtomicBool::new(false));
    let recovery_guard = Arc::new(crate::spotify::recovery::RecoveryGuard::new());

    // Exit signal: command_processor sets this instead of process::exit
    let exit_reason: Arc<parking_lot::Mutex<Option<BotExit>>> =
        Arc::new(parking_lot::Mutex::new(None));

    // Single writer for all runtime config persistence.
    let config_store = Arc::new(crate::config::ConfigStore::new(
        config_path.clone(),
        config.clone(),
    ));

    // Shared i18n runtime: embedded English + any <config_dir>/lang/*.lang
    // files, and per-user language prefs. Shared by the dispatcher (which
    // seeds the per-user language at dispatch) and the command processor.
    let i18n = std::sync::Arc::new(crate::i18n::I18n::load(
        &crate::config::config_dir(),
        &config.default_language,
    ));

    // Session-recovery supervisor: rebuilds a dead Spotify session and resumes
    // playback with no user action. Uses cheap clones of the shared handles.
    let recovery = SpotifyRecovery {
        session_holder: session_holder.clone(),
        auth: auth.clone(),
        config: config.clone(),
        audio_tx: audio_tx.clone(),
        player: player.clone(),
        state: state.clone(),
        cmd_tx: cmd_tx.clone(),
        pause_flag: pause_flag.clone(),
        audio_reset: audio_reset.clone(),
        recovery_drain: recovery_drain.clone(),
        guard: recovery_guard.clone(),
        recovery_notify: recovery_notify.clone(),
        local_shutdown: local_shutdown.clone(),
        event_tx: event_tx.clone(),
        pipeline_drained: pipeline_drained.clone(),
    };
    tokio::spawn(spotify_supervisor(recovery, recovery_suspended.clone()));

    // Spawn command processor
    let identity = Arc::new(parking_lot::Mutex::new(BotIdentity {
        nickname: config.bot_name.clone(),
        gender: crate::config::parse_gender(&config.bot_gender),
        status_text: "Idle".to_string(),
    }));
    let cmd_ctx = CmdContext {
        player,
        metadata,
        youtube_metadata,
        youtube_player,
        file_player,
        web,
        local_files: config.local_files,
        session: session_holder.clone(),
        auth,
        spotify_connected,
        recovery_notify: recovery_notify.clone(),
        recovery_suspended: recovery_suspended.clone(),
        state: state.clone(),
        client: client.clone(),
        search_limit: config.search_limit,
        radio_batch_size: config.radio_batch_size,
        radio_delay: config.radio_delay,
        radio_cmd_tx: cmd_tx.clone(),
        identity: identity.clone(),
        config_store: config_store.clone(),
        audio_reset: audio_reset.clone(),
        timing_reset: timing_reset.clone(),
        pause_flag: pause_flag.clone(),
        pipeline_drained: pipeline_drained.clone(),
        volume_for_save: volume.clone(),
        exit_reason: exit_reason.clone(),
        shutdown: shutdown.clone(),
        event_tx: event_tx.clone(),
        i18n: i18n.clone(),
        search_cache: crate::bot::cache::SearchCache::new(),
    };
    let processor_handle = tokio::spawn(async move {
        command_processor(cmd_rx, cmd_ctx).await;
    });

    // Spawn player event loop
    let event_state = state.clone();
    let event_cmd_tx = cmd_tx.clone();
    let event_session = session_holder.clone();
    let event_notify = recovery_notify.clone();
    let event_drained = pipeline_drained.clone();
    let event_pause = pause_flag.clone();
    let event_loop_handle = tokio::spawn(async move {
        player_event_loop(event_rx, event_state, event_cmd_tx, event_session, event_notify, event_drained, event_pause).await;
    });

    let dispatcher = crate::bot::commands::CommandDispatcher {
        state: state.clone(),
        volume: volume.clone(),
        cmd_tx,
        max_volume: config.max_volume,
        start_time: std::time::Instant::now(),
        auth: crate::bot::auth::AdminAuth::from_config(&config),
        i18n: i18n.clone(),
        favorites: Arc::new(parking_lot::Mutex::new(crate::bot::favorites::Favorites::load(
            crate::bot::favorites::Favorites::path_for(&config_path),
        ))),
    };

    tracing::info!("Bot is ready! Listening for commands...");

    // One-shot, non-blocking update check. Logs a breadcrumb if a newer release
    // exists; never blocks startup and never self-updates a running service.
    #[cfg(not(windows))]
    if crate::settings::load().check_updates_on_startup {
        tokio::spawn(async {
            if let Ok(Some(info)) = crate::update::check().await {
                tracing::info!("Update {} available - {}", info.tag, crate::hints::update_bot());
            }
        });
    }

    {
        let id = identity.lock();
        let _ = client.set_status(id.status(), &id.status_text);
    }
    send_event(RunnerEvent::Idle);

    // Track current channel for manual rejoin after reconnects.
    // SDK auto-join is disabled so admin moves are respected.
    let last_channel_id = Arc::new(parking_lot::Mutex::new(client.my_channel_id()));
    let last_channel_pw = Arc::new(parking_lot::Mutex::new(config.channel_password.clone()));

    // Event loop runs on a blocking thread.
    // Connection + login reconnect is handled by the SDK; channel rejoin is manual.
    let event_client = client.clone();
    let event_shutdown = shutdown.clone();
    let event_exit = exit_reason.clone();
    let event_event_tx = event_tx.clone();
    let event_last_channel = last_channel.clone();
    let event_stream_flush = stream_flush.clone();
    let event_identity = identity.clone();
    let kick_rejoin = config.rejoin_after_kick_seconds;
    // If the SDK's auto-reconnect can't restore the session within this window,
    // stop spinning and return an error so the supervisor (tray restart /
    // systemd Restart=) can recover with a fresh client instead of the bot
    // becoming a silent zombie polling a dead connection forever.
    const RECONNECT_DEADLINE: Duration = Duration::from_secs(360);
    let event_loop = tokio::task::spawn_blocking(move || -> bool {
        // `Some(instant)` while disconnected, cleared on successful re-login.
        let mut disconnected_since: Option<Instant> = None;
        loop {
            if event_shutdown.load(Ordering::Relaxed) {
                break false;
            }
            if event_exit.lock().is_some() {
                break false;
            }
            // Give up if we've been disconnected past the deadline.
            if let Some(since) = disconnected_since {
                // The SDK permanently disables its auto-reconnect once its own
                // retry budget is exhausted (and only signals that through a
                // hook we don't subscribe to). Polling past that point can
                // never recover — even if the server comes back — so bail as
                // soon as it happens instead of idling out the rest of the
                // deadline. The deadline stays as the backstop for the cases
                // where the SDK keeps trying (e.g. connect works but login
                // fails, which never disables auto-reconnect).
                if !event_client.auto_reconnect_enabled() {
                    tracing::error!(
                        "SDK auto-reconnect exhausted its attempts; giving up so the supervisor can restart"
                    );
                    break true;
                }
                if since.elapsed() > RECONNECT_DEADLINE {
                    tracing::error!(
                        "Auto-reconnect exhausted after {}s, giving up so the supervisor can restart",
                        RECONNECT_DEADLINE.as_secs()
                    );
                    break true;
                }
            }

            if let Some((event, message)) = event_client.poll(100) {
                match event {
                    ::teamtalk::Event::ConnectionLost => {
                        tracing::warn!("Connection lost, SDK auto-reconnect will handle recovery");
                        if disconnected_since.is_none() {
                            disconnected_since = Some(Instant::now());
                        }
                        if let Some(ref tx) = event_event_tx {
                            let _ = tx.send(RunnerEvent::Disconnected);
                        }
                    }
                    ::teamtalk::Event::ConnectSuccess => {
                        tracing::info!("Reconnected to server");
                    }
                    ::teamtalk::Event::MySelfLoggedIn => {
                        tracing::info!("Re-logged in after reconnect");
                        // Session restored: reset the disconnect watchdog.
                        disconnected_since = None;
                        // The SDK logs back in with the startup nickname and no status.
                        let (nickname, status, status_text) = {
                            let id = event_identity.lock();
                            (id.nickname.clone(), id.status(), id.status_text.clone())
                        };
                        let _ = event_client.change_nickname(&nickname);
                        let _ = event_client.set_status(status, &status_text);
                        // Rejoin our last channel whenever the reconnect didn't
                        // land us back in it (root, a different channel, or 0).
                        // Admin moves during a live session are still respected
                        // because UserJoined keeps last_channel_id current.
                        let ch = event_client.my_channel_id();
                        let rejoin_ch = *last_channel_id.lock();
                        if rejoin_ch != ::teamtalk::types::ChannelId(0) && ch != rejoin_ch {
                            let pw = last_channel_pw.lock().clone();
                            match event_client.join_channel_and_wait(rejoin_ch, &pw, 5_000) {
                                Ok(_) => tracing::info!("Rejoined channel {} after reconnect", rejoin_ch.0),
                                Err(e) => tracing::warn!("Failed to rejoin channel after reconnect: {e}"),
                            }
                        }
                        if let Some(ref tx) = event_event_tx {
                            let _ = tx.send(RunnerEvent::Connected);
                        }
                    }
                    ::teamtalk::Event::MySelfKicked => {
                        match kick_action(message.source(), kick_rejoin) {
                            KickAction::Ignore => {}
                            // Turn off the SDK's login recovery before leaving:
                            // it is what logs straight back in, and it would
                            // race the teardown.
                            KickAction::Stop => {
                                event_client.disable_auto_reconnect();
                                tracing::info!(
                                    "Kicked from the server; staying out (rejoinAfterKickSeconds is not set)"
                                );
                                *event_exit.lock() = Some(BotExit::Kicked);
                                break false;
                            }
                            KickAction::Rejoin(secs) => {
                                event_client.disable_auto_reconnect();
                                tracing::info!("Kicked from the server; reconnecting in {secs}s");
                                if wait_or_shutdown(&event_shutdown, Duration::from_secs(u64::from(secs))) {
                                    *event_exit.lock() = Some(BotExit::Restart);
                                }
                                break false;
                            }
                        }
                    }
                    ::teamtalk::Event::UserJoined => {
                        if let Some(user) = message.user() {
                            if user.id == event_client.my_id() && user.channel_id != ::teamtalk::types::ChannelId(0) {
                                let prev = {
                                    let mut ch = last_channel_id.lock();
                                    let prev = *ch;
                                    *ch = user.channel_id;
                                    prev
                                };
                                tracing::info!("Now in channel {}", user.channel_id.0);
                                if channel_move_needs_flush(prev, user.channel_id) {
                                    // The SDK restarted the voice stream for the
                                    // new channel; restart injection cleanly or
                                    // the audio comes out garbled until a manual
                                    // pause/play.
                                    event_stream_flush.store(true, Ordering::Relaxed);
                                }
                                // Remember the current channel (in memory only) so a
                                // restart rejoins here instead of the configured
                                // default. The config file is never modified.
                                if let Some(path) = event_client.get_channel_path(user.channel_id) {
                                    *event_last_channel.lock() = Some(path);
                                }
                            }
                        }
                    }
                    ::teamtalk::Event::TextMessage => {
                        if let Some(text_msg) = message.text() {
                            if (text_msg.msg_type as i32) != 1 {
                                continue;
                            }
                            let sender_id = text_msg.from_id.0;
                            let my_id = event_client.my_id().0;
                            if sender_id != my_id && !text_msg.text.is_empty()
                                && !dispatcher.dispatch(
                                    &event_client,
                                    &text_msg.text,
                                    sender_id,
                                    &text_msg.from_username,
                                ) {
                                    break false;
                                }
                        }
                    }
                    ::teamtalk::Event::FileTransfer => {
                        if let Some(transfer) = message.file_transfer() {
                            channel_files.on_transfer(&transfer);
                        }
                    }
                    ::teamtalk::Event::CmdError => {
                        if let Some(error) = message.error_message() {
                            channel_files.on_command_error(message.command_id(), &error.message);
                        }
                    }
                    _ => {}
                }
            }
        }
    });
    let reconnect_exhausted = tokio::select! {
        done = event_loop => done.map_err(|e| BotError::TeamTalk(format!("Event loop failed: {e}")))?,
        () = sdk_watch.stall() => {
            tracing::error!(
                "TeamTalk SDK audio insert stuck for {}s; abandoning the frozen client",
                crate::tt::sdk_watch::STALL_LIMIT.as_secs()
            );
            local_shutdown.store(true, Ordering::Relaxed);
            // Lets the event loop thread leave if it is still polling.
            *exit_reason.lock() = Some(BotExit::Restart);
            processor_handle.abort();
            event_loop_handle.abort();
            // No disconnect: every call on the frozen client blocks for good.
            // The stuck pipeline thread keeps the client alive, so it is never
            // closed either. Let the log writer catch up before a CLI exit.
            tokio::time::sleep(Duration::from_millis(300)).await;
            return Err(BotError::TeamTalk("the client stopped responding".into()));
        }
    };

    // Tear down the pipeline thread on every exit path (the shared `shutdown`
    // may be untouched — e.g. reconnect-exhausted, where the supervisor still
    // needs it clear to retry).
    local_shutdown.store(true, Ordering::Relaxed);

    if reconnect_exhausted {
        processor_handle.abort();
        event_loop_handle.abort();
        let _ = client.disconnect();
        return Err(BotError::TeamTalk(
            "Lost connection to the TeamTalk server and auto-reconnect was exhausted".into(),
        ));
    }

    // Give the command processor a moment to finish do_exit() if it's
    // still running (event loop may break before the async command handler
    // has set exit_reason).
    for _ in 0..20 {
        if exit_reason.lock().is_some()
            || shutdown.load(Ordering::Relaxed)
        {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // Determine exit reason: check explicit exit_reason first (quit/restart
    // command), then fall back to external shutdown signal (tray/systemd).
    // do_exit() sets both exit_reason AND shutdown=true, so we must check
    // exit_reason first to avoid masking quit/restart as Shutdown.
    let exit = exit_reason.lock().take();
    let reason = match exit {
        Some(reason) => reason,
        None if shutdown.load(Ordering::Relaxed) => BotExit::Shutdown,
        None => BotExit::Quit,
    };
    // do_exit() has run by now (we waited for exit_reason), so config is saved;
    // abort the spawned tasks so they don't linger across a restart.
    processor_handle.abort();
    event_loop_handle.abort();
    let _ = client.disconnect();
    Ok(reason)
}

/// Log the app version plus the versions of the tools we depend on (TeamTalk
/// SDK, JavaScript runtime). Written to each instance's log at startup so a bug
/// report's log self-identifies exactly what was running.
fn log_startup_versions() {
    let app = env!("CARGO_PKG_VERSION");
    let sdk = std::fs::read_to_string(
        crate::tt::sdk::pinned_sdk_dir().join("TEAMTALK_SDK_VERSION.txt"),
    )
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".to_string());
    let tools = crate::youtube::setup::installed_tool_versions();
    // The sidecar is a Deno program, so without a runtime YouTube playback
    // cannot start at all - worth seeing in any log that comes with a bug
    // report.
    let js = tools.js_runtime.as_deref().unwrap_or("none (YouTube playback unavailable)");
    tracing::info!("Versions — app: v{app}, TeamTalk SDK: {sdk}, JS runtime: {js}");
}

/// Fetch the autoplay continuation for a seed, whichever service it came from.
///
/// Both radio paths - the background pre-fetch and the interactive "the queue
/// ran out" branch - go through here, so the two can never drift apart on
/// which services support radio.
async fn fetch_radio_for_seed(
    service: crate::services::Service,
    seed_uri: &str,
    batch: usize,
    played_ids: &[String],
    metadata: &crate::spotify::metadata::SpotifyMetadata,
    youtube_metadata: &Arc<crate::youtube::metadata::YouTubeMetadata>,
    station: &mut Option<crate::youtube::metadata::YtRadioStation>,
) -> Result<Vec<crate::track::Track>, String> {
    match service {
        crate::services::Service::Spotify => {
            let parsed = SpotifyUri::from_uri(seed_uri)
                .map_err(|e| format!("unparseable Spotify seed: {e}"))?;
            metadata
                .get_radio_tracks(&parsed, batch, played_ids)
                .await
                .map(|v| v.into_iter().map(Into::into).collect())
                .map_err(|e| e.to_string())
        }
        crate::services::Service::YouTube => {
            // Keep paging the station we are already inside. Starting a fresh
            // one from whatever is playing drifts away from what the user
            // asked for, because by the second batch the seed is itself a
            // radio pick.
            let still_ours = station.as_ref().is_some_and(|st| st.covers(seed_uri));
            if !still_ours {
                *station = Some(open_station(youtube_metadata, seed_uri).await?);
            }

            let st = station.as_mut().expect("station was just set");
            let mut tracks = youtube_metadata
                .next_radio_tracks(st, batch, played_ids)
                .await
                .map_err(|e| e.to_string())?;

            // The station ran dry. Reseed once from the current track so
            // autoplay keeps going rather than stopping without explanation
            // after a few dozen songs.
            if tracks.is_empty() {
                tracing::info!("Radio: station exhausted, reseeding from {seed_uri}");
                let mut fresh = open_station(youtube_metadata, seed_uri).await?;
                tracks = youtube_metadata
                    .next_radio_tracks(&mut fresh, batch, played_ids)
                    .await
                    .map_err(|e| e.to_string())?;
                *station = Some(fresh);
            }

            Ok(tracks.into_iter().map(Into::into).collect())
        }
        crate::services::Service::File => Ok(Vec::new()),
    }
}

/// Open the station a YouTube seed names.
///
/// A seed is either a station id a radio link left behind, which is asked for
/// as it stands - `RDEM...` and `RDAMVM<video>` are different stations - or a
/// video id, which opens that video's autoplay.
async fn open_station(
    youtube_metadata: &Arc<crate::youtube::metadata::YouTubeMetadata>,
    seed: &str,
) -> Result<crate::youtube::metadata::YtRadioStation, String> {
    let station = if crate::youtube::types::is_radio_id(seed) {
        youtube_metadata.start_radio_id(seed).await
    } else {
        youtube_metadata.start_radio(seed).await
    };
    station.map_err(|e| e.to_string())
}

/// The service of the track in hand, or the one bare commands go to when
/// there is none.
fn current_service(state: &Arc<parking_lot::Mutex<PlayerState>>) -> crate::services::Service {
    let s = state.lock();
    s.current().map(|e| e.track.service()).unwrap_or(s.active_service)
}

fn schedule_radio_prefetch(
    tx: &tokio::sync::mpsc::UnboundedSender<BotCommand>,
    track_uri: String,
    seed_service: crate::services::Service,
    delay_secs: f32,
    slot: &Arc<parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>>,
) {
    let tx = tx.clone();
    let handle = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_secs_f32(delay_secs)).await;
        let _ = tx.send(BotCommand::RadioPreFetch { track_uri, seed_service });
    });
    // Replace (and cancel) any previously-scheduled prefetch so stale timers
    // for tracks the user has already moved past don't pile up.
    if let Some(old) = slot.lock().replace(handle) {
        old.abort();
    }
}

/// How many tracks each background batch fetches, and the pause between
/// batches. One batch is one metadata request.
const BULK_BG_BATCH: usize = crate::spotify::batch::BATCH_SIZE;
const BULK_BG_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

/// The not-yet-loaded remainder of a bulk source, per service: Spotify tracks
/// resolve from a URI list, YouTube playlists from a page continuation.
enum BulkRest {
    Spotify(Vec<librespot_core::spotify_uri::SpotifyUri>),
    YouTube(crate::youtube::metadata::YtPlaylistRest),
}

/// Fetch the rest of a bulk load (playlist / liked songs) in paced batches,
/// appending each batch to the queue. Dies silently the moment the state's
/// bulk_load_generation no longer matches `generation` (stop, queue clear, or
/// a newer bulk load).
#[allow(clippy::too_many_arguments)]
fn spawn_bulk_loader(
    metadata: crate::spotify::metadata::SpotifyMetadata,
    youtube_metadata: std::sync::Arc<crate::youtube::metadata::YouTubeMetadata>,
    state: crate::bot::state::SharedState,
    mut rest: BulkRest,
    context: Option<String>,
    requester: String,
    generation: u64,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<BotCommand>,
) {
    // Tracks out of a YouTube playlist seed no recommendations; a Spotify
    // album or playlist does. `radio_skip_reason` reads this back.
    let allow_recommend = matches!(rest, BulkRest::Spotify(_));
    tokio::spawn(async move {
        loop {
            if state.lock().bulk_load_generation != generation {
                return;
            }
            let batch: Vec<crate::track::Track> = match &mut rest {
                BulkRest::Spotify(uris) => {
                    if uris.is_empty() {
                        break;
                    }
                    let take = uris.len().min(BULK_BG_BATCH);
                    let chunk: Vec<librespot_core::spotify_uri::SpotifyUri> =
                        uris.drain(..take).collect();
                    metadata
                        .fetch_tracks_meta(&chunk)
                        .await
                        .into_iter()
                        .map(Into::into)
                        .collect()
                }
                BulkRest::YouTube(rest) => {
                    match youtube_metadata.fetch_more_playlist(rest).await {
                        Ok(Some(tracks)) => tracks.into_iter().map(Into::into).collect(),
                        Ok(None) => break,
                        Err(e) => {
                            tracing::warn!("Background playlist load stopped early: {e}");
                            break;
                        }
                    }
                }
            };
            {
                let mut s = state.lock();
                if s.bulk_load_generation != generation {
                    return;
                }
                let was_idle = s.current().is_none();
                // A repeated bulk source may overlap what's queued already.
                let fresh = s.filter_unqueued(batch);
                if !fresh.is_empty() {
                    s.enqueue_source_from(fresh, requester.clone(), allow_recommend, context.clone());
                }
                // The queue revived itself; ask the command loop for audio.
                if was_idle && s.current().is_some() {
                    let _ = cmd_tx.send(BotCommand::StartCurrent);
                }
            }
            tokio::time::sleep(BULK_BG_DELAY).await;
        }
        tracing::info!("Background bulk load complete");
    });
}

/// Format queue position and estimated wait time for a newly queued track.
/// Returns a string like " (3rd up, ~8 min)" or empty if not applicable.
///
/// `new_track_pos` is the 1-based slot the new arrival actually occupies among
/// the upcoming tracks. It must come from the caller: an explicit pick lands at
/// the back of the next-up tier (AHEAD of any playlist/radio source), so
/// assuming "last in line" reported the whole queue's length and wait for the
/// track that will actually play next — contradicting the numbering the
/// `queue` command shows.
pub(crate) fn queue_wait_info(
    state: &crate::bot::state::PlayerState,
    new_track_pos: usize,
) -> String {
    let Some(current) = state.current() else {
        return String::new();
    };
    let upcoming_pos = new_track_pos.min(state.upcoming_len());
    if upcoming_pos == 0 {
        return String::new();
    }
    // Wait = what is left of the current track, plus everything queued ahead
    // of the new arrival.
    let mut wait_ms: u64 = current.track.duration_ms().saturating_sub(state.position_ms) as u64;
    for entry in state.upcoming().take(upcoming_pos - 1) {
        wait_ms += entry.track.duration_ms() as u64;
    }
    let wait_min = (wait_ms + 30_000) / 60_000; // round to nearest minute
    let pos_str = match upcoming_pos {
        1 => "next".to_string(),
        _ => format!("{upcoming_pos} ahead"),
    };
    if wait_min > 0 {
        format!(" ({pos_str}, ~{wait_min} min)")
    } else {
        format!(" ({pos_str})")
    }
}

/// Which reply a failed search or resolve deserves.
///
/// "Nothing matched" is an ordinary outcome, not a failure — but both providers
/// report it as `Err(NoResults)` rather than an empty `Ok`, so the single
/// failure arm dressed it up as one and every fruitless search came back as
/// "Search failed: No results found". Callers pass the `{error}` slot either
/// way; the no-results template has no slot to fill, so it is simply ignored.
fn search_error_key(error: &BotError) -> Key {
    match error {
        BotError::NoResults => Key::NoResults,
        BotError::YouTubeSignInMissing => Key::LikedNeedsCookies,
        BotError::YouTubeSignInRejected(_) => Key::LikedSignInRejected,
        _ => Key::SearchFailed,
    }
}

/// The nickname, gender and status message the bot shows, reapplied after a
/// reconnect because the SDK logs back in without them.
struct BotIdentity {
    nickname: String,
    gender: ::teamtalk::types::UserGender,
    status_text: String,
}

impl BotIdentity {
    fn status(&self) -> ::teamtalk::types::UserStatus {
        let mut status = ::teamtalk::types::UserStatus::default();
        status.gender = self.gender;
        status
    }
}

/// All shared context needed by the command processor, bundled to avoid parameter explosion.
struct CmdContext {
    player: SpotifyPlayer,
    metadata: SpotifyMetadata,
    youtube_metadata: Arc<crate::youtube::metadata::YouTubeMetadata>,
    youtube_player: crate::youtube::player::YouTubePlayer,
    file_player: crate::files::player::FilePlayer,
    web: crate::files::web::WebClient,
    local_files: bool,
    session: Arc<parking_lot::Mutex<librespot_core::session::Session>>,
    auth: Arc<crate::spotify::auth::SpotifyAuth>,
    spotify_connected: bool,
    /// Wakes the recovery supervisor when a command detects a dead session.
    recovery_notify: Arc<tokio::sync::Notify>,
    /// Cleared by a Spotify command to un-latch auto-recovery after a give-up.
    recovery_suspended: Arc<AtomicBool>,
    state: SharedState,
    client: Arc<::teamtalk::Client>,
    search_limit: u8,
    radio_batch_size: u8,
    radio_delay: f32,
    radio_cmd_tx: tokio::sync::mpsc::UnboundedSender<BotCommand>,
    identity: Arc<parking_lot::Mutex<BotIdentity>>,
    config_store: Arc<crate::config::ConfigStore>,
    audio_reset: Arc<AtomicBool>,
    timing_reset: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
    /// True while the audio pipeline has nothing buffered; natural track ends
    /// wait on this before advancing so the song's tail plays out.
    pipeline_drained: Arc<AtomicBool>,
    volume_for_save: Arc<AtomicU8>,
    exit_reason: Arc<parking_lot::Mutex<Option<BotExit>>>,
    shutdown: Arc<AtomicBool>,
    event_tx: Option<crossbeam_channel::Sender<RunnerEvent>>,
    i18n: Arc<crate::i18n::I18n>,
    /// Short-lived cache so a repeated search skips the network.
    search_cache: crate::bot::cache::SearchCache,
}

/// Everything the session-recovery supervisor needs to rebuild a dead Spotify
/// session and resume playback. All fields are cheap handles/clones.
struct SpotifyRecovery {
    session_holder: Arc<parking_lot::Mutex<librespot_core::session::Session>>,
    auth: Arc<crate::spotify::auth::SpotifyAuth>,
    config: BotConfig,
    audio_tx: crossbeam_channel::Sender<Vec<i16>>,
    player: SpotifyPlayer,
    state: SharedState,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<BotCommand>,
    pause_flag: Arc<AtomicBool>,
    audio_reset: Arc<AtomicBool>,
    /// See the pipeline's recovery_drain_flag: set while this recovery cycle
    /// runs so the paused pipeline discards the dying player's output.
    recovery_drain: Arc<AtomicBool>,
    guard: Arc<crate::spotify::recovery::RecoveryGuard>,
    recovery_notify: Arc<tokio::sync::Notify>,
    local_shutdown: Arc<AtomicBool>,
    event_tx: Option<crossbeam_channel::Sender<RunnerEvent>>,
    pipeline_drained: Arc<AtomicBool>,
}

/// Build a brand-new Spotify session (cached credentials only — never opens a
/// browser) and rebuild the player from it, swapping both into the shared
/// holders. Returns the new player event channel for the caller to restart the
/// event loop on. librespot Sessions are single-use, so this is the only way to
/// recover a session whose connection has died.
async fn rebuild_spotify_engine(
    rec: &SpotifyRecovery,
) -> Result<librespot_playback::player::PlayerEventChannel, BotError> {
    if !rec.auth.has_cached_credentials() {
        return Err(BotError::Playback(
            "no cached Spotify credentials to rebuild the session".into(),
        ));
    }
    let session = rec.auth.new_session();
    // Cached credentials only. connect_existing's rejected-credentials arm
    // falls back to an interactive OAuth flow, which from this background task
    // would open a browser tab out of nowhere and then block the recovery
    // supervisor forever on the OAuth listener.
    rec.auth.connect_cached_only(&session).await?;
    // Publish the new session to metadata (shared holder) and rebuild the player.
    *rec.session_holder.lock() = session.clone();
    let event_rx = rec
        .player
        .rebuild(session, &rec.config, rec.audio_tx.clone());
    Ok(event_rx)
}

/// Recover a dead Spotify session: pause, rebuild with bounded backoff, restart
/// the player event loop, and resume the interrupted track where it left off.
/// Single-flight via `rec.guard`.
async fn recover_spotify(rec: &SpotifyRecovery) -> crate::spotify::recovery::RecoveryOutcome {
    use crate::spotify::recovery::{delay_before_attempt, resume_seek_ms, RecoveryOutcome, MAX_ATTEMPTS};

    if !rec.guard.try_begin() {
        // Another recovery cycle is already running.
        return RecoveryOutcome::Recovered;
    }
    tracing::warn!("Spotify session died; starting bounded recovery");

    // Capture the resume point: only a currently-playing Spotify track. When a
    // Spotify track was playing we pause the pipeline so its decrypt-garbage
    // stops; if YouTube is playing (or nothing), leave the pipeline alone so an
    // idle Spotify session death never interrupts YouTube audio.
    let resume = {
        let s = rec.state.lock();
        let was_paused = s.status == PlaybackStatus::Paused;
        s.current().and_then(|e| {
            if e.track.service() == crate::services::Service::Spotify {
                Some((e.track.uri().to_string(), s.position_ms, was_paused))
            } else {
                None
            }
        })
    };
    let pause_pipeline = resume.is_some();
    // If the user had the track paused when the session died, resume it paused
    // rather than suddenly playing.
    let resume_paused = resume.as_ref().map(|(_, _, p)| *p).unwrap_or(false);
    if pause_pipeline {
        // Drain-while-paused must be armed before the pause: the dying player
        // keeps decoding, and a full channel parks its thread in the blocking
        // sink send — a park the rebuild's Player::drop would then join
        // forever (audio silent, commands wedged, do_exit stuck).
        rec.recovery_drain.store(true, Ordering::Relaxed);
        rec.pause_flag.store(true, Ordering::Relaxed);
    }

    let mut attempt = 0usize;
    let outcome = loop {
        let Some(delay) = delay_before_attempt(attempt) else {
            break RecoveryOutcome::GaveUp;
        };
        tokio::time::sleep(delay).await;
        if rec.local_shutdown.load(Ordering::Relaxed) {
            break RecoveryOutcome::GaveUp;
        }
        match rebuild_spotify_engine(rec).await {
            Ok(event_rx) => {
                tracing::info!("Spotify session rebuilt on attempt {}", attempt + 1);
                // The old player is gone (rebuild dropped it); stop discarding
                // before the new one produces anything.
                rec.recovery_drain.store(false, Ordering::Relaxed);
                // Restart the player event loop on the new channel; the old loop
                // ends when the old player (and its channel) drops.
                let st = rec.state.clone();
                let tx = rec.cmd_tx.clone();
                let sh = rec.session_holder.clone();
                let notify = rec.recovery_notify.clone();
                let drained = rec.pipeline_drained.clone();
                let paused = rec.pause_flag.clone();
                tokio::spawn(async move {
                    player_event_loop(event_rx, st, tx, sh, notify, drained, paused).await;
                });
                // Resume the interrupted track slightly before where it died —
                // but only if it is still what the queue says should be
                // playing. The backoff can take ~104s, and a stop / skip /
                // new play processed meanwhile must win: blindly replaying the
                // captured URI restarted stopped playback, played track A over
                // a queue showing B, and pushed Spotify PCM into a live
                // YouTube song.
                let (still_current, user_paused_now) = {
                    let s = rec.state.lock();
                    let cur = resume.as_ref().is_some_and(|(uri, _, _)| {
                        s.current().is_some_and(|e| e.track.uri() == uri.as_str())
                            && s.status != PlaybackStatus::Idle
                    });
                    (cur, s.status == PlaybackStatus::Paused)
                };
                if still_current {
                    if let Some((uri, pos_ms, _)) = &resume {
                        if let Ok(parsed) = librespot_core::spotify_uri::SpotifyUri::from_uri(uri) {
                            rec.audio_reset.store(true, Ordering::Relaxed);
                            let seek = resume_seek_ms(*pos_ms);
                            rec.player.load_track_at(&parsed, seek);
                            if resume_paused {
                                // Keep it paused: pause the freshly-loaded track and
                                // leave the pipeline paused (don't unpause below).
                                rec.player.pause();
                            }
                            tracing::info!(
                                "Resumed {uri} at {seek}ms after recovery (paused={resume_paused})"
                            );
                        }
                    }
                    // Unpause the pipeline only when actually resuming playback.
                    if pause_pipeline && !resume_paused {
                        rec.pause_flag.store(false, Ordering::Relaxed);
                    }
                } else {
                    if resume.is_some() {
                        tracing::info!(
                            "Recovery: playback moved on during the rebuild; not resuming the old track"
                        );
                    }
                    // Whatever command moved the queue cleared pause_flag
                    // itself; clear it here too unless the user is currently
                    // paused (their pause must survive the recovery).
                    if pause_pipeline && !user_paused_now {
                        rec.pause_flag.store(false, Ordering::Relaxed);
                    }
                }
                if let Some(tx) = &rec.event_tx {
                    let _ = tx.send(RunnerEvent::Connected);
                }
                break RecoveryOutcome::Recovered;
            }
            Err(e) => {
                tracing::error!("Spotify rebuild attempt {} failed: {e}", attempt + 1);
                attempt += 1;
            }
        }
    };

    if outcome == RecoveryOutcome::GaveUp {
        tracing::error!(
            "Spotify recovery gave up after {MAX_ATTEMPTS} attempts; playback stopped. \
             A Spotify command will retry."
        );
        if pause_pipeline {
            // Reset before unpausing: whatever PCM was frozen in the framer
            // when the session died is decrypt-garbage, and without the reset
            // it played out the instant the pause lifted — seconds of noise,
            // ~104s late. The reset also flushes TeamTalk's queued audio.
            rec.audio_reset.store(true, Ordering::Relaxed);
            // A pause the user asked for survives the give-up; only the pause
            // this recovery itself imposed is lifted.
            let user_paused = rec.state.lock().status == PlaybackStatus::Paused;
            if !user_paused {
                rec.pause_flag.store(false, Ordering::Relaxed);
            }
        }
        if let Some(tx) = &rec.event_tx {
            let _ = tx.send(RunnerEvent::Error(
                "Spotify unreachable; playback stopped".to_string(),
            ));
        }
    }
    rec.recovery_drain.store(false, Ordering::Relaxed);
    rec.guard.finish();
    outcome
}

/// Supervisor task: watch for a dead session and drive recovery. Polls the local
/// `session.is_invalid()` signal (free — no network) on a 1s tick, or wakes
/// immediately when notified by the event loop / a command. After a give-up it
/// stays suspended until a Spotify command clears the latch and re-notifies.
async fn spotify_supervisor(rec: SpotifyRecovery, recovery_suspended: Arc<AtomicBool>) {
    loop {
        tokio::select! {
            _ = rec.recovery_notify.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
        }
        if rec.local_shutdown.load(Ordering::Relaxed) {
            break;
        }
        let dead = rec.session_holder.lock().is_invalid();
        if dead
            && !recovery_suspended.load(Ordering::Relaxed)
            && recover_spotify(&rec).await == crate::spotify::recovery::RecoveryOutcome::GaveUp
        {
            recovery_suspended.store(true, Ordering::Relaxed);
        }
    }
}

fn url_error_key(error: crate::files::resolve::ResolveError) -> Key {
    use crate::files::resolve::ResolveError;
    match error {
        ResolveError::LocalOff => Key::UrlLocalOff,
        ResolveError::NotPlayable => Key::UrlNotPlayable,
        ResolveError::LinkFailed => Key::UrlLinkFailed,
        ResolveError::LinkNotAudio => Key::UrlNotAudio,
        ResolveError::WebPage => Key::UrlWebPage,
        ResolveError::Hls => Key::UrlHls,
        ResolveError::EmptyPlaylist => Key::UrlEmptyPlaylist,
    }
}

async fn command_processor(
    mut cmd_rx: tokio::sync::mpsc::UnboundedReceiver<BotCommand>,
    ctx: CmdContext,
) {
    // Destructure context for ergonomic access
    let CmdContext {
        player, metadata, youtube_metadata, youtube_player, file_player, web, local_files, session, auth,
        spotify_connected, recovery_notify, recovery_suspended, state, client,
        search_limit, radio_batch_size, radio_delay, radio_cmd_tx,
        identity, config_store, audio_reset, timing_reset, pause_flag,
        pipeline_drained, volume_for_save, exit_reason, shutdown, event_tx, i18n,
        search_cache,
    } = ctx;

    // Tracks whether the Spotify session has been connected yet. Starts false
    // for YouTube-only users; flipped true on first successful `ensure_spotify!`.
    let mut spotify_connected = spotify_connected;

    // On a metadata failure, if the session has died, wake the recovery
    // supervisor to rebuild it (clearing any give-up latch first). The dead
    // session can't be reconnected in place — only rebuilt — so we surface the
    // error now; recovery happens asynchronously.
    macro_rules! with_reconnect {
        ($expr:expr) => {{
            let result = $expr.await;
            if result.is_err() && session.lock().is_invalid() {
                recovery_suspended.store(false, Ordering::Relaxed);
                recovery_notify.notify_one();
            }
            result
        }};
    }

    // Links being opened at once, so a flood of them cannot pile up.
    let opening = Arc::new(tokio::sync::Semaphore::new(4));
    let pending_volume_save = Arc::new(AtomicBool::new(false));
    // Holds the most-recently-scheduled radio prefetch timer so a new schedule
    // cancels the previous one instead of leaking sleeping tasks.
    // The YouTube radio station currently being paged, if any. Lives for as
    // long as the bot keeps playing tracks that came out of it.
    let mut youtube_radio: Option<crate::youtube::metadata::YtRadioStation> = None;
    let radio_prefetch_slot: Arc<parking_lot::Mutex<Option<tokio::task::JoinHandle<()>>>> =
        Arc::new(parking_lot::Mutex::new(None));

    let send_event = {
        let tx = event_tx;
        move |evt: RunnerEvent| {
            if let Some(ref tx) = tx {
                let _ = tx.send(evt);
            }
        }
    };

    // Connect the Spotify session on first use. No-op once connected. For a
    // YouTube-only user this is where the OAuth browser finally opens — on their
    // first Spotify command, not at startup.
    macro_rules! ensure_spotify {
        () => {{
            if session.lock().is_invalid() {
                // Session died mid-session. It cannot be reconnected in place;
                // wake the supervisor to rebuild it (clearing a give-up latch)
                // and tell the user to try again shortly.
                recovery_suspended.store(false, Ordering::Relaxed);
                recovery_notify.notify_one();
                Err(BotError::Playback(
                    "Spotify is reconnecting; try again in a moment".into(),
                ))
            } else if spotify_connected {
                Ok(())
            } else {
                send_event(RunnerEvent::Authenticating);
                // Snapshot the session out of the holder (drop the lock before
                // awaiting; never hold a parking_lot guard across an await).
                let s = session.lock().clone();
                let r = auth.connect_existing(&s).await;
                if r.is_ok() {
                    spotify_connected = true;
                }
                r
            }
        }};
    }

    let reply = |user_id: i32, text: &str| {
        if user_id > 0 {
            crate::bot::commands::send_reply(&client, user_id, text);
        }
    };

    // Translated reply: resolves the target user's language (seeded at
    // dispatch; falls back to the server default for internally-generated
    // events like radio auto-advance where user_id is 0-or-unseeded).
    let reply_t = |user_id: i32, key: crate::i18n::Key, args: &[(&str, String)]| {
        crate::bot::commands::send_reply_t(&client, &i18n, user_id, key, args);
    };

    let set_status = |text: &str| {
        let mut id = identity.lock();
        id.status_text = text.to_string();
        let _ = client.set_status(id.status(), text);
    };

    let now_playing_status = |track_name: &str, st: &SharedState| -> String {
        let s = st.lock();
        let (pos, total) = s.queue.position();
        if total > 1 {
            format!("{track_name} [{pos}/{total}]")
        } else {
            track_name.to_string()
        }
    };

    // Update the TT status line and emit a Playing event for a now-playing
    // track. Callers send their own (varied) "Now playing"/"Radio" reply text.
    let announce_playing_status = |name: &str| {
        let status_text = now_playing_status(name, &state);
        set_status(&status_text);
        send_event(RunnerEvent::Playing(name.to_string()));
    };

    let stop_playback = |player: &SpotifyPlayer, youtube_player: &crate::youtube::player::YouTubePlayer, client: &::teamtalk::Client, state: &SharedState, audio_reset: &AtomicBool, pause_flag: &AtomicBool| {
        use crate::player::MediaPlayer as _;
        pause_flag.store(false, Ordering::Relaxed);
        player.stop();
        youtube_player.stop();
        file_player.stop();
        let _ = client.enable_voice_transmission(false);
        audio_reset.store(true, Ordering::Relaxed);
        let mut s = state.lock();
        s.status = PlaybackStatus::Idle;
    };

    let cache_marker = metadata.clone();
    let sweep_cache = || {
        tokio::spawn(async {
            tokio::task::spawn_blocking(crate::audio_cache::sweep_to_settings).await.ok();
        });
    };
    let start_track = |service: crate::services::Service, uri_str: &str, player: &SpotifyPlayer, youtube_player: &crate::youtube::player::YouTubePlayer, client: &::teamtalk::Client, state: &SharedState, audio_reset: &AtomicBool, pause_flag: &AtomicBool| -> bool {
        use crate::player::MediaPlayer;
        sweep_cache();
        let started = match service {
            crate::services::Service::Spotify => {
                if let Ok(uri) = SpotifyUri::from_uri(uri_str) {
                    pause_flag.store(false, Ordering::Relaxed);
                    player.stop();
                    youtube_player.stop();
                    file_player.stop();
                    let _ = client.enable_voice_transmission(false);
                    audio_reset.store(true, Ordering::Relaxed);
                    player.load_track(&uri);
                    // Off the critical path: the track is already loading, and
                    // a slow or failed lookup must not delay it.
                    {
                        let meta = cache_marker.clone();
                        let uri = uri.clone();
                        tokio::spawn(async move { meta.mark_played(&uri).await });
                    }
                    {
                        let mut s = state.lock();
                        s.status = PlaybackStatus::Loading;
                        s.tracks_played += 1;
                    }
                    true
                } else {
                    false
                }
            }
            crate::services::Service::YouTube => {
                pause_flag.store(false, Ordering::Relaxed);
                player.stop();
                youtube_player.stop();
                file_player.stop();
                let _ = client.enable_voice_transmission(false);
                audio_reset.store(true, Ordering::Relaxed);
                youtube_player.load(uri_str);
                {
                    let mut s = state.lock();
                    s.status = PlaybackStatus::Loading;
                    s.tracks_played += 1;
                }
                true
            }
            crate::services::Service::File => {
                pause_flag.store(false, Ordering::Relaxed);
                player.stop();
                youtube_player.stop();
                file_player.stop();
                let _ = client.enable_voice_transmission(false);
                audio_reset.store(true, Ordering::Relaxed);
                file_player.load(uri_str);
                let mut s = state.lock();
                s.status = PlaybackStatus::Loading;
                s.tracks_played += 1;
                true
            }
        };
        // A link that named a time starts there. Done here rather than where
        // the link was read, so it holds for one queued behind other tracks
        // too. The control is in place as soon as the load is dispatched and
        // the decoder reads the seek flag on its first pass, so nothing of the
        // opening is heard first.
        // Read the offset out before acting on it: an `if let` holds the lock
        // it took for the whole body, and the seek below takes it again.
        let start_at = started.then(|| state.lock().current().and_then(|e| e.start_ms)).flatten();
        if let Some(position_ms) = start_at {
            tracing::info!("Starting at {position_ms}ms, as the link asked");
            if crate::player::player_for(service, player, youtube_player, &file_player).seek(position_ms) {
                state.lock().position_ms = position_ms;
                audio_reset.store(true, Ordering::Relaxed);
            }
        }
        started
    };

    let do_exit = |reason: BotExit| {
        use crate::player::MediaPlayer as _;
        player.stop();
        youtube_player.stop();
        file_player.stop();
        set_status("Idle");
        send_event(RunnerEvent::Idle);
        {
            let s = state.lock();
            let vol = volume_for_save.load(Ordering::Relaxed);
            let radio = s.radio_enabled;
            let (repeat_track, repeat_queue) = s.repeat.to_flags();
            let shuffle = s.shuffle;
            drop(s);
            config_store.update(|cfg| {
                cfg.radio_enabled = radio;
                cfg.volume = vol;
                cfg.repeat_track = repeat_track;
                cfg.repeat_queue = repeat_queue;
                cfg.shuffle = shuffle;
            });
        }
        let _ = client.disconnect();
        *exit_reason.lock() = Some(reason);
        shutdown.store(true, Ordering::Relaxed);
    };

    // Count consecutive track-start failures so a queue full of dead entries
    // (e.g. unresolvable URIs) doesn't loop forever auto-skipping.
    const MAX_CONSECUTIVE_START_FAILURES: u32 = 3;
    let mut start_brake = StartFailureBrake::new(MAX_CONSECUTIVE_START_FAILURES);

    // Shared "too many failures in a row" bail-out: stop everything, clear the
    // queue and go idle so a broken queue (or broken repeat-mode track) can't
    // auto-skip forever.
    macro_rules! brake_stop {
        () => {{
            stop_playback(&player, &youtube_player, &client, &state, &audio_reset, &pause_flag);
            {
                let mut s = state.lock();
                s.clear();
                s.position_ms = 0;
            }
            set_status("Idle");
            send_event(RunnerEvent::Idle);
        }};
    }

    // Start a track; on failure report to the requester and auto-skip to the
    // next entry, unless too many have failed in a row (then stop and go idle).
    // Expands to a bool: true = now playing, false = failed (caller skips its
    // "Now playing" replies).
    // NOTE: a YouTube start_track returning true only means the load was
    // dispatched; failures come back later as TrackEnded { error }. The brake
    // must NOT be reset on a dispatched YouTube load or a failing repeat-mode
    // track would reset it every cycle and skip-storm forever.
    macro_rules! start_or_skip {
        ($service:expr, $uri:expr, $user_id:expr, $name:expr) => {{
            if $service == crate::services::Service::YouTube && !crate::youtube::setup::runtime_available() {
                // Without Deno a YouTube load dispatches, "Now playing" goes out,
                // and the failure only reaches the log. Say what is missing, and
                // stop rather than skip through a queue none of which can play.
                tracing::warn!("Not starting {}: the YouTube tools are not installed", $name);
                reply_t($user_id, Key::YoutubeNotSetUp, &[("fix", crate::hints::install_youtube_tools())]);
                brake_stop!();
                false
            } else if start_track($service, $uri, &player, &youtube_player, &client, &state, &audio_reset, &pause_flag) {
                // NOTE: a successful *dispatch* no longer resets the brake.
                // For an unavailable track the load dispatches fine and the
                // failure only comes back later as PlayerEvent::Unavailable,
                // so resetting here let one dead track on repeat re-arm the
                // brake every lap and loop forever. The reset now happens on
                // PlaybackStarted (audio really flowing) or a clean track end.
                true
            } else {
                reply_t($user_id, Key::FailedToStart, &[("track", $name.to_string())]);
                if start_brake.on_failure() {
                    brake_stop!();
                } else {
                    let _ = radio_cmd_tx.send(BotCommand::Next {
                        user_id: 0,
                        after_track: Some($uri.to_string()),
                        // The on_failure above already counted this failure.
                        failed: false,
                    });
                }
                false
            }
        }};
    }

    // A seek or replay after the current track's end was signalled: its
    // decoder is done, so a seek goes nowhere and the drained advance would
    // move on. Reload it at the position instead. Expands to whether it did.
    macro_rules! replay_ended_track {
        ($pos:expr, $user_id:expr) => {{
            let ended = {
                let mut s = state.lock();
                if s.cancel_pending_advance() {
                    s.current().map(|e| (e.track.service(), e.track.uri().to_string(), e.track.display_name()))
                } else {
                    None
                }
            };
            match ended {
                Some((service, uri_str, name)) => {
                    if start_or_skip!(service, &uri_str, $user_id, &name) {
                        crate::player::player_for(service, &player, &youtube_player, &file_player).seek($pos);
                        state.lock().position_ms = $pos;
                    }
                    true
                }
                None => false,
            }
        }};
    }

    while let Some(cmd) = cmd_rx.recv().await {
        match cmd {
            BotCommand::SearchAndPlay { request, user_id, user_name } => {
                use crate::bot::commands::PlayRequest;
                let service = request.service(state.lock().active_service);
                // `t=`/`start=`/`#t=` on the link: where in the track to begin.
                // Kept on the queue entry, so it applies whenever the track starts.
                let start_at = match &request {
                    PlayRequest::Query(query) | PlayRequest::ServiceLink { link: query, .. } => {
                        crate::youtube::types::parse_start_seconds(query)
                    }
                    _ => None,
                };
                type ResolveOk = (Vec<crate::track::Track>, Option<BulkRest>, bool, Option<String>);
                let result: Result<ResolveOk, BotError> = if let PlayRequest::Tracks { tracks: picked, whole_list } = &request {
                    let mut tracks = picked.clone();
                    // A bot that has only played YouTube has not opened its
                    // Spotify session yet, and a Spotify track cannot start
                    // without one.
                    let is_spotify = |t: &crate::track::Track| t.service() == crate::services::Service::Spotify;
                    if tracks.iter().any(is_spotify) {
                        if let Err(e) = ensure_spotify!() {
                            // Said even when YouTube favorites remain to
                            // play, or the Spotify ones vanish unexplained.
                            reply_t(user_id, Key::SpotifyUnavailable, &[
                                ("error", crate::bot::commands::user_error(&e)),
                            ]);
                            tracks.retain(|t| !is_spotify(t));
                            if tracks.is_empty() {
                                continue;
                            }
                        }
                    }
                    Ok((tracks, None, *whole_list, None))
                } else { match service {
                    crate::services::Service::Spotify => {
                        if let Err(e) = ensure_spotify!() {
                            reply_t(user_id, Key::SpotifyUnavailable, &[
                                ("error", crate::bot::commands::user_error(&e)),
                            ]);
                            continue;
                        }
                        with_reconnect!(async {
                            match &request {
                                PlayRequest::Query(query)
                                | PlayRequest::ServiceLink { link: query, .. }
                                | PlayRequest::SpotifyPlaylist(query) => {
                                    metadata.resolve(query, search_limit).await
                                }
                                PlayRequest::Liked => metadata.liked().await,
                                PlayRequest::Tracks { .. } => unreachable!("handled above"),
                            }
                        })
                            .map(|r| {
                                let rest = (!r.remaining.is_empty()).then_some(BulkRest::Spotify(r.remaining));
                                (r.tracks.into_iter().map(Into::into).collect(), rest, r.bulk, r.context)
                            })
                    }
                    crate::services::Service::YouTube => {
                        use crate::youtube::metadata::YtResolved;
                        let resolved = match &request {
                            PlayRequest::Query(query) | PlayRequest::ServiceLink { link: query, .. } => {
                                youtube_metadata.resolve_paged(query, search_limit).await
                            }
                            PlayRequest::Liked => youtube_metadata.liked().await,
                            PlayRequest::SpotifyPlaylist(_) => unreachable!("resolved on Spotify"),
                            PlayRequest::Tracks { .. } => unreachable!("handled above"),
                        };
                        resolved
                            .map(|resolved| match resolved {
                                YtResolved::Tracks(v) => {
                                    (v.into_iter().map(Into::into).collect(), None, false, None)
                                }
                                YtResolved::PlaylistFirstPage { tracks, rest } => (
                                    tracks.into_iter().map(Into::into).collect(),
                                    rest.map(BulkRest::YouTube),
                                    true,
                                    None,
                                ),
                                // The station id rides along as the context,
                                // which is what radio grows from.
                                YtResolved::Radio { track, radio_id } => {
                                    (vec![track.into()], None, false, Some(radio_id))
                                }
                            })
                    }
                    // Never the active service, and its requests carry their tracks.
                    crate::services::Service::File => Err(BotError::NoResults),
                } };
                match result {
                    Ok((tracks, bulk_rest, is_bulk, context)) => {
                        if tracks.is_empty() {
                            reply_t(user_id, Key::NoResults, &[]);
                            continue;
                        }

                        // Multi entries and bulk sources (playlist/liked, even
                        // with a single track) get collection semantics:
                        // dedup against the queue. Radio continues Spotify
                        // sources from their album or playlist.
                        let is_multi = !request.is_explicit_picks() && (tracks.len() > 1 || is_bulk);
                        // Favorites are single tracks, each its own radio seed.
                        let favorites = matches!(request, PlayRequest::Tracks { .. });
                        let source_radio = service == crate::services::Service::Spotify || favorites;
                        let tracks_to_add = tracks;

                        // Hold lock across idle check + enqueue to prevent race.
                        // A generation is claimed only for loads that continue in
                        // the background, so single/album plays don't kill an
                        // in-flight bulk loader.
                        let (is_idle, loader_gen, count, added_name, playing, new_pos) = {
                            let mut s = state.lock();
                            let idle = s.status == PlaybackStatus::Idle;
                            if idle {
                                s.clear();
                            }
                            // Repeating a bulk source (liked, same playlist)
                            // must not duplicate what's already queued.
                            let fresh = if is_multi && favorites {
                                // A list played earlier may be played again.
                                s.filter_not_waiting(tracks_to_add)
                            } else if is_multi {
                                s.filter_unqueued(tracks_to_add)
                            } else {
                                tracks_to_add
                            };
                            let count = fresh.len();
                            let added_name = fresh.first().map(|t| t.display_name());
                            if is_multi {
                                s.enqueue_source_from(fresh, user_name.clone(), source_radio, context.clone());
                            } else {
                                // An explicit request plays before whatever
                                // playlist or radio is being worked through.
                                for track in fresh {
                                    s.enqueue_next(crate::bot::queue::QueueEntry {
                                        track,
                                        requester: user_name.clone(),
                                        allow_recommend: true,
                                        context: context.clone(),
                                        start_ms: start_at.map(|secs| secs.saturating_mul(1000)),
                                    });
                                }
                            }
                            let generation = if bulk_rest.is_some() {
                                Some(s.begin_bulk_load())
                            } else {
                                None
                            };
                            // What the queue actually made current: the first
                            // entry of `tracks_to_add` may have been dropped as
                            // a duplicate, so it cannot be trusted as the track
                            // to start.
                            let playing = s.current().map(|e| {
                                (e.track.service(), e.track.uri().to_string(), e.track.display_name())
                            });
                            // Where the new arrival sits: an explicit single
                            // lands at the back of the next-up tier (ahead of
                            // any source); a bulk batch appends to the end.
                            let new_pos = if is_multi {
                                s.upcoming_len()
                            } else {
                                s.queue.next_up_len()
                            };
                            (idle, generation, count, added_name, playing, new_pos)
                        };

                        if let Some(generation) = loader_gen {
                            spawn_bulk_loader(
                                metadata.clone(),
                                youtube_metadata.clone(),
                                state.clone(),
                                bulk_rest.expect("loader_gen is only claimed for a bulk rest"),
                                context,
                                user_name.clone(),
                                generation,
                                radio_cmd_tx.clone(),
                            );
                        }
                        // Translated "more loading" note, or empty when the
                        // whole request is already queued. Fed into the
                        // {more} slot of the queued/now-playing messages.
                        let more = if loader_gen.is_some() {
                            i18n.tr(user_id, Key::MoreLoading, &[])
                        } else {
                            String::new()
                        };

                        if let (true, Some((first_service, first_uri, first_name))) = (is_idle, playing) {
                            if start_or_skip!(first_service, &first_uri, user_id, &first_name) {
                                if count > 1 {
                                    reply_t(user_id, Key::NowPlayingQueued, &[
                                        ("track", first_name.clone()),
                                        ("count", (count - 1).to_string()),
                                        ("more", more.clone()),
                                    ]);
                                } else {
                                    reply_t(user_id, Key::NowPlaying, &[
                                        ("track", first_name.clone()),
                                    ]);
                                }
                                announce_playing_status(&first_name);

                                let radio_on = state.lock().radio_enabled;
                                if radio_on {
                                    schedule_radio_prefetch(&radio_cmd_tx, first_uri.clone(), first_service, radio_delay, &radio_prefetch_slot);
                                }
                            }
                        } else {
                            let upcoming = queue_wait_info(&state.lock(), new_pos);
                            let msg = if count == 0 {
                                // Whole first batch was already queued
                                // (repeat of the same bulk source).
                                if loader_gen.is_some() {
                                    i18n.tr(user_id, Key::AlreadyQueuedLoadingRest, &[])
                                } else {
                                    i18n.tr(user_id, Key::AlreadyInQueue, &[])
                                }
                            } else if count > 1 {
                                i18n.tr(user_id, Key::QueuedMany, &[
                                    ("count", count.to_string()),
                                    ("upcoming", upcoming),
                                    ("more", more.clone()),
                                ])
                            } else {
                                // `count` is 1 here, so a track was added and
                                // `added_name` is its name.
                                let name = added_name.as_deref().unwrap_or_default();
                                i18n.tr(user_id, Key::QueuedOne, &[
                                    ("track", name.to_string()),
                                    ("upcoming", upcoming),
                                    ("more", more.clone()),
                                ])
                            };
                            reply(user_id, &msg);
                        }
                    }
                    Err(e) => {
                        reply_t(user_id, search_error_key(&e), &[
                            ("error", crate::bot::commands::user_error(&e)),
                        ]);
                    }
                }
            }

            BotCommand::Play { user_id: _ } => {
                pause_flag.store(false, Ordering::Relaxed);
                timing_reset.store(true, Ordering::Relaxed);
                // Only the player holding the track: the idle one answers a
                // resume it has no track for with an error, which is what put
                // librespot's on every pause of a YouTube bot.
                crate::player::player_for(current_service(&state), &player, &youtube_player, &file_player).play();
                let mut s = state.lock();
                s.status = PlaybackStatus::Playing;
                if let Some(entry) = s.current() {
                    send_event(RunnerEvent::Playing(entry.track.display_name()));
                }
            }

            BotCommand::Pause { user_id: _ } => {
                pause_flag.store(true, Ordering::Relaxed);
                crate::player::player_for(current_service(&state), &player, &youtube_player, &file_player).pause();
                let mut s = state.lock();
                s.status = PlaybackStatus::Paused;
                send_event(RunnerEvent::Idle);
            }

            BotCommand::Stop { user_id: _ } => {
                stop_playback(&player, &youtube_player, &client, &state, &audio_reset, &pause_flag);
                {
                    let mut s = state.lock();
                    s.clear();
                }
                set_status("Idle");
                send_event(RunnerEvent::Idle);
            }

            BotCommand::Next { user_id, after_track, failed } => {
                // An auto-advance whose source track is no longer current lost
                // the race against a manual `n`; executing it too would skip a
                // track the user never heard.
                //
                // Checked BEFORE the gate is released, because a stale advance
                // does not own the gate: whatever moved the queue past its
                // track released it already, and the track playing now may have
                // armed it since. Releasing here cleared a claim belonging to a
                // newer track, letting one of its duplicate end-of-track
                // signals through and skipping a track unheard.
                {
                    let mut s = state.lock();
                    let current = s.current().map(|e| e.track.uri().to_string());
                    if auto_advance_is_stale(after_track.as_deref(), current.as_deref()) {
                        tracing::debug!(
                            "Dropping stale auto-advance (after {:?}, current {:?})",
                            after_track, current
                        );
                        continue;
                    }
                    // This advance is going ahead, so it consumes the gate: the
                    // next track is free to raise its own end-of-track signal.
                    s.release_auto_advance();
                }

                // A failure-driven advance (Spotify Unavailable) counts toward
                // the consecutive-failure brake. Counted after the stale check
                // so a signal the user already skipped past doesn't tick it.
                // Under repeat-track this is the only thing standing between
                // one dead track and an endless silent re-load loop.
                if failed && start_brake.on_failure() {
                    tracing::warn!(
                        "{MAX_CONSECUTIVE_START_FAILURES} consecutive track failures, stopping playback"
                    );
                    brake_stop!();
                    continue;
                }

                // Capture current track info before advance() clears current_index
                let (pre_seed, pre_context, pre_allow_rec, pre_played_ids) = {
                    let s = state.lock();
                    // The service comes along with the uri: radio is no longer
                    // Spotify-only, so "which service does this seed belong to"
                    // can no longer be inferred by trying to parse it.
                    let seed = s.current().map(|e| (e.track.service(), e.radio_seed()));
                    let context = s.current().and_then(|e| e.context.clone());
                    let allow = s.current().map(|e| e.allow_recommend).unwrap_or(false);
                    let played: Vec<String> = s.queue.all_entries().map(|e| e.track.id().to_string()).collect();
                    (seed, context, allow, played)
                };

                let next = {
                    let mut s = state.lock();
                    // A user-typed `n` (no after_track tag) must move even under
                    // repeat-track; an end-of-track advance keeps repeating.
                    let entry = if after_track.is_some() { s.advance() } else { s.advance_manual() };
                    let next = entry.map(|e| (e.track.service(), e.track.uri().to_string(), e.track.display_name()));
                    tracing::debug!(
                        "Advance: upcoming={} playing={:?} modes=[{}] radio={}",
                        s.upcoming_len(),
                        s.current().map(|e| e.track.display_name()),
                        s.mode_display(),
                        s.radio_enabled
                    );
                    next
                };
                if let Some((service, uri_str, name)) = next {
                    if start_or_skip!(service, &uri_str, user_id, &name) {
                        reply_t(user_id, Key::NowPlaying, &[("track", name.clone())]);
                        announce_playing_status(&name);

                        let seed_radio = {
                            let s = state.lock();
                            let at_end = s.upcoming_len() == 0;
                            let allow = s.current().map(|e| e.allow_recommend).unwrap_or(false);
                            match radio_skip_reason(s.radio_enabled, allow, at_end, s.repeat_active()) {
                                Some(reason) => {
                                    tracing::debug!("Radio: not extending the queue - {reason}");
                                    false
                                }
                                None => true,
                            }
                        };
                        if seed_radio {
                            tracing::info!(
                                "Radio: nothing queued after this track; recommendations in {radio_delay}s"
                            );
                            schedule_radio_prefetch(&radio_cmd_tx, uri_str.clone(), service, radio_delay, &radio_prefetch_slot);
                        }
                    }
                } else {
                    let radio_on = state.lock().radio_enabled;

                    // Radio works on both services now, so the seed carries
                    // its own service rather than being probed by trying to
                    // parse it as a Spotify URI. A YouTube seed used to enter
                    // this branch, fail that parse silently, and skip BOTH the
                    // fetch and the message - leaving `n` at the end of a
                    // YouTube queue with radio on answering nothing at all.
                    let mut resumed = false;
                    if radio_on && pre_allow_rec && pre_seed.is_some() {
                        if let Some((seed_service, seed)) = pre_seed {
                            tracing::info!("Radio: queue ran out, fetching recommendations from seed {seed}");
                            let fetched = fetch_radio_for_seed(
                                seed_service,
                                &seed,
                                radio_batch_size as usize,
                                &pre_played_ids,
                                &metadata,
                                &youtube_metadata,
                                &mut youtube_radio,
                            )
                            .await;
                            match fetched {
                                Ok(tracks) if !tracks.is_empty() => {
                                    // A station reseeded from the same song
                                    // hands back re-releases of it under
                                    // fresh ids; drop those before playing.
                                    let (added, started) = {
                                        let mut s = state.lock();
                                        let fresh = s.filter_unqueued_similar(tracks);
                                        let added = fresh.len();
                                        s.enqueue_source_from(fresh, "Radio".to_string(), true, pre_context);
                                        // Adding to an idle queue starts the
                                        // first track, so this is what is
                                        // now playing.
                                        (
                                            added,
                                            s.current().map(|e| {
                                                (e.track.service(), e.track.uri().to_string(), e.track.display_name())
                                            }),
                                        )
                                    };
                                    match started {
                                        Some((first_service, first_uri, first_name)) => {
                                            tracing::info!(
                                                "Radio: added {} track(s), now playing {first_name}",
                                                added
                                            );
                                            if start_or_skip!(first_service, &first_uri, user_id, &first_name) {
                                                resumed = true;
                                                reply_t(user_id, Key::RadioPlaying, &[
                                                    ("track", first_name.clone()),
                                                ]);
                                                announce_playing_status(&first_name);
                                            }
                                        }
                                        // Every recommendation was a song
                                        // already played this session.
                                        None => {
                                            tracing::info!(
                                                "Radio: every recommendation was already played this session"
                                            );
                                            reply_t(user_id, Key::RadioNoRecs, &[]);
                                        }
                                    }
                                }
                                Ok(_) => {
                                    tracing::info!("Radio: no recommendations came back for this seed");
                                    reply_t(user_id, Key::RadioNoRecs, &[]);
                                }
                                Err(e) => {
                                    tracing::warn!("Radio: recommendation fetch failed: {e}");
                                    reply_t(user_id, Key::RadioFailed, &[("error", e)]);
                                }
                            }
                        }
                    } else if user_id > 0 {
                        reply_t(user_id, Key::EndOfQueue, &[]);
                    }

                    if !resumed {
                        let was_playing = {
                            let s = state.lock();
                            s.status == PlaybackStatus::Playing || s.status == PlaybackStatus::Paused
                        };
                        if user_id > 0 && was_playing {
                            // Manual skip with nowhere to go: tell the user
                            // (done above) but leave the current track alone —
                            // "there is no next" shouldn't silence the room.
                            // Stepping back puts the track the skip retired
                            // back in place, still playing.
                            state.lock().go_prev(0);
                        } else {
                            // Natural end (or nothing was playing): reset to a
                            // clean idle state so the status line and
                            // PlaybackStatus don't stay stuck on "Playing".
                            stop_playback(&player, &youtube_player, &client, &state, &audio_reset, &pause_flag);
                            {
                                let mut s = state.lock();
                                s.position_ms = 0;
                            }
                            set_status("Idle");
                            send_event(RunnerEvent::Idle);
                        }
                    }
                }
            }

            BotCommand::Prev { user_id } => {
                use crate::bot::queue::PrevAction;
                let (action, track) = {
                    let mut s = state.lock();
                    let position_ms = s.position_ms;
                    let action = s.go_prev(position_ms);
                    let track = s.current()
                        .map(|e| (e.track.service(), e.track.uri().to_string(), e.track.display_name()));
                    (action, track)
                };
                match action {
                    // Far enough in that "previous" means this track again,
                    // like the Previous button in Spotify.
                    PrevAction::RestartCurrent => {
                        if let Some((service, _, name)) = track {
                            state.lock().position_ms = 0;
                            // Only flush the buffered tail if a live track took
                            // the seek; in the end-of-track drain window the
                            // seek goes nowhere and the flush would cut the
                            // last seconds of the song.
                            if !replay_ended_track!(0, user_id)
                                && crate::player::player_for(service, &player, &youtube_player, &file_player).seek(0)
                            {
                                audio_reset.store(true, Ordering::Relaxed);
                            }
                            reply_t(user_id, Key::NowPlaying, &[("track", name.clone())]);
                            announce_playing_status(&name);
                        }
                    }
                    PrevAction::MovedBack => {
                        if let Some((service, uri_str, name)) = track {
                            if start_or_skip!(service, &uri_str, user_id, &name) {
                                reply_t(user_id, Key::NowPlaying, &[("track", name.clone())]);
                                announce_playing_status(&name);
                            }
                        }
                    }
                    PrevAction::NothingBehind => reply_t(user_id, Key::NothingBehind, &[]),
                }
            }

            BotCommand::Seek { offset_ms, user_id } => {
                let (new_pos, service) = {
                    let mut s = state.lock();
                    let pos = apply_seek_offset(s.position_ms, offset_ms);
                    let svc = s.current().map(|e| e.track.service()).unwrap_or(s.active_service);
                    // Optimistically reflect the new position immediately so a
                    // rapid second seek computes from the intended target.
                    s.position_ms = pos;
                    (pos, svc)
                };
                // Flush the buffered tail only when a live track accepted the
                // seek. A seek during the end-of-track drain (YouTube keeps a
                // dead control in its slot until the next load) repositions
                // nothing — flushing there discarded the last seconds of the
                // song and fired the advance early.
                if !replay_ended_track!(new_pos, user_id)
                    && crate::player::player_for(service, &player, &youtube_player, &file_player).seek(new_pos)
                {
                    audio_reset.store(true, Ordering::Relaxed);
                }
            }

            BotCommand::SeekTo { position_ms, user_id } => {
                let service = {
                    let mut s = state.lock();
                    let svc = s.current().map(|e| e.track.service()).unwrap_or(s.active_service);
                    s.position_ms = position_ms;
                    svc
                };
                if !replay_ended_track!(position_ms, user_id)
                    && crate::player::player_for(service, &player, &youtube_player, &file_player).seek(position_ms)
                {
                    audio_reset.store(true, Ordering::Relaxed);
                }
            }

            BotCommand::SetVolume { .. } => {
                // Debounce: only save if no further volume change within 3 seconds.
                if !pending_volume_save.load(Ordering::Relaxed) {
                    pending_volume_save.store(true, Ordering::Relaxed);
                    let save_flag = pending_volume_save.clone();
                    let vol_ref = volume_for_save.clone();
                    let store = config_store.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                        let vol = vol_ref.load(Ordering::Relaxed);
                        store.update(|cfg| {
                            cfg.volume = vol;
                        });
                        save_flag.store(false, Ordering::Relaxed);
                    });
                }
            }

            BotCommand::SetMode { mode, user_id: _ } => {
                use crate::bot::state::RepeatMode;
                let repeat = match mode {
                    PlaybackMode::RepeatTrack => RepeatMode::Track,
                    PlaybackMode::RepeatQueue => RepeatMode::Queue,
                    PlaybackMode::Off => RepeatMode::Off,
                };
                // Repeat only: shuffle is its own toggle and is left alone.
                state.lock().repeat = repeat;
                // Persist like shuffle and radio do: repeat previously only
                // reached the config through do_exit, so a tray stop or
                // systemd stop (which never run do_exit) lost the setting.
                let (repeat_track, repeat_queue) = repeat.to_flags();
                config_store.update(|cfg| {
                    cfg.repeat_track = repeat_track;
                    cfg.repeat_queue = repeat_queue;
                });
            }

            BotCommand::SetShuffle { enable, user_id: _ } => {
                {
                    let mut s = state.lock();
                    s.shuffle = enable;
                    if enable {
                        // Reorder what is already queued, rather than only
                        // affecting tracks added from here on.
                        s.shuffle_now();
                    }
                }
                config_store.update(|cfg| {
                    cfg.shuffle = enable;
                });
            }

            BotCommand::RadioToggle { enable, user_id: _ } => {
                let mut s = state.lock();
                s.radio_enabled = enable;
                drop(s);
                config_store.update(|cfg| {
                    cfg.radio_enabled = enable;
                });
            }

            BotCommand::QueueClear { user_id: _ } => {
                state.lock().clear_upcoming();
            }

            BotCommand::QueueRemove { index, expected_uri, user_id: _ } => {
                let mut s = state.lock();
                s.remove_upcoming_expected(index, &expected_uri);
            }

            BotCommand::SearchOnly { query, user_id } => {
                let active = state.lock().active_service;
                // The same search often arrives twice - a retry after a typo,
                // or two people asking for the same song - and each one was a
                // fresh round trip.
                let cached = search_cache.get(active, &query, search_limit);
                let result: Result<Vec<crate::track::Track>, BotError> = match cached {
                    Some(hit) => {
                        tracing::debug!("Search cache hit for {active:?} {query:?}");
                        Ok(hit)
                    }
                    None => match active {
                        crate::services::Service::Spotify => {
                            if let Err(e) = ensure_spotify!() {
                                reply_t(user_id, Key::SpotifyUnavailable, &[
                                    ("error", crate::bot::commands::user_error(&e)),
                                ]);
                                continue;
                            }
                            with_reconnect!(metadata.search_tracks(&query, search_limit))
                                .map(|v| v.into_iter().map(Into::into).collect())
                        }
                        crate::services::Service::YouTube => {
                            youtube_metadata.search_tracks(&query, search_limit).await
                                .map(|v| v.into_iter().map(Into::into).collect())
                        }
                        crate::services::Service::File => Err(BotError::NoResults),
                    },
                };
                match result {
                    Ok(tracks) => {
                        reply(user_id, &crate::bot::commands::format_search_results(
                            &tracks,
                            &i18n.tr(user_id, Key::SearchResultsHeader, &[]),
                            &i18n.tr(user_id, Key::SearchResultsFooter, &[]),
                        ));
                        search_cache.insert(active, &query, search_limit, tracks.clone());
                        state.lock().insert_search_results(user_id, tracks);
                    }
                    Err(e) => {
                        reply_t(user_id, search_error_key(&e), &[
                            ("error", crate::bot::commands::user_error(&e)),
                        ]);
                    }
                }
            }

            BotCommand::Library { query, user_id, user_name } => {
                if let Err(e) = ensure_spotify!() {
                    reply_t(user_id, Key::SpotifyUnavailable, &[
                        ("error", crate::bot::commands::user_error(&e)),
                    ]);
                    continue;
                }
                let fetched = with_reconnect!(metadata.get_user_playlists()).map(|all| {
                    if query.trim().is_empty() {
                        all
                    } else {
                        crate::bot::fuzzy::rank(&query, &all, |p| p.name.as_str())
                            .into_iter()
                            .cloned()
                            .collect()
                    }
                });
                match fetched {
                    Ok(playlists) if playlists.is_empty() && !query.trim().is_empty() => {
                        reply_t(user_id, Key::LibraryNoMatch, &[("query", query.trim().to_string())]);
                    }
                    Ok(playlists) if playlists.is_empty() => {
                        reply_t(user_id, Key::LibraryEmpty, &[]);
                    }
                    Ok(playlists) if playlists.len() == 1 && !query.trim().is_empty() => {
                        state.lock().remove_library_results(user_id);
                        let _ = radio_cmd_tx.send(BotCommand::SearchAndPlay {
                            request: crate::bot::commands::PlayRequest::SpotifyPlaylist(playlists[0].uri.clone()),
                            user_id,
                            user_name,
                        });
                    }
                    Ok(playlists) => {
                        reply(user_id, &crate::bot::commands::format_library(
                            &playlists,
                            &i18n.tr(user_id, Key::LibraryHeader, &[]),
                            |p| i18n.tr(user_id, Key::LibraryEntry, &[
                                ("name", p.name.clone()),
                                ("count", p.tracks.to_string()),
                            ]),
                            &i18n.tr(user_id, Key::SearchResultsFooter, &[]),
                        ));
                        state.lock().insert_library_results(user_id, playlists);
                    }
                    Err(e) => {
                        reply_t(user_id, Key::LibraryFailed, &[
                            ("error", crate::bot::commands::user_error(&e)),
                        ]);
                    }
                }
            }

            BotCommand::SearchPick { user_id, pick, user_name } => {
                let picked = {
                    let mut s = state.lock();
                    let track = s.pick_search_result(user_id, pick);
                    track.map(|track| {
                        s.remove_search_results(user_id);
                        let idle = s.status == PlaybackStatus::Idle;
                        if idle { s.clear(); }
                        let service = track.service();
                        let uri_str = track.uri().to_string();
                        let track_name = track.display_name();
                        s.enqueue_next(crate::bot::queue::QueueEntry {
                            track,
                            requester: user_name,
                            allow_recommend: true,
                            context: None,
                            start_ms: None,
                        });
                        // A pick sits at the back of the next-up tier, ahead
                        // of any source — its position is NOT the queue length.
                        (service, uri_str, track_name, idle, s.queue.next_up_len())
                    })
                };
                if let Some((service, uri_str, track_name, is_idle, new_pos)) = picked {
                    if is_idle {
                        if start_or_skip!(service, &uri_str, user_id, &track_name) {
                            reply_t(user_id, Key::NowPlaying, &[("track", track_name.clone())]);
                            announce_playing_status(&track_name);

                            let radio_on = state.lock().radio_enabled;
                            if radio_on {
                                schedule_radio_prefetch(&radio_cmd_tx, uri_str.clone(), service, radio_delay, &radio_prefetch_slot);
                            }
                        }
                    } else {
                        let upcoming = queue_wait_info(&state.lock(), new_pos);
                        reply_t(user_id, Key::QueuedOne, &[
                            ("track", track_name),
                            ("upcoming", upcoming),
                            ("more", String::new()),
                        ]);
                    }
                } else {
                    reply_t(user_id, Key::InvalidPick, &[]);
                }
            }

            BotCommand::JoinChannel { path, user_id } => {
                let channel_id = client.get_channel_id_from_path(&path);
                if channel_id == ::teamtalk::types::ChannelId(0) {
                    reply_t(user_id, Key::ChannelNotFound, &[("path", path)]);
                } else {
                    let _ = client.join_channel(channel_id, "");
                }
            }

            BotCommand::ChangeNick { name, user_id: _ } => {
                let _ = client.change_nickname(&name);
                identity.lock().nickname = name.clone();
                config_store.update(|cfg| {
                    cfg.bot_name = name;
                });
            }

            BotCommand::SetGender { gender, user_id: _ } => {
                let current_name = state.lock().current().map(|e| e.track.display_name());
                let status_text = current_name
                    .map(|name| now_playing_status(&name, &state))
                    .unwrap_or_else(|| "Idle".to_string());
                {
                    let mut id = identity.lock();
                    id.gender = crate::config::parse_gender(&gender);
                    id.status_text = status_text;
                    let _ = client.set_status(id.status(), &id.status_text);
                }
                config_store.update(|cfg| {
                    cfg.bot_gender = gender;
                });
            }

            BotCommand::OpenUrl { input, user_id, user_name } => {
                // On its own task: a slow server must not hold up `s` and `n`.
                let (web, client, i18n) = (web.clone(), client.clone(), i18n.clone());
                let (cmd_tx, opening) = (radio_cmd_tx.clone(), opening.clone());
                tokio::spawn(async move {
                    let Ok(_turn) = opening.acquire_owned().await else { return };
                    match crate::files::resolve::resolve(&input, &web, local_files).await {
                        Ok(found) => {
                            let _ = cmd_tx.send(BotCommand::SearchAndPlay {
                                request: crate::bot::commands::PlayRequest::Tracks {
                                    tracks: found.tracks.into_iter().map(Into::into).collect(),
                                    whole_list: found.is_list,
                                },
                                user_id,
                                user_name,
                            });
                        }
                        Err(e) => {
                            crate::bot::commands::send_reply_t(&client, &i18n, user_id, url_error_key(e), &[]);
                        }
                    }
                });
            }

            BotCommand::TrackInfo { generation, info } => {
                if file_player.is_stale_generation(generation) {
                    continue;
                }
                let renamed = state.lock().update_current_file(info);
                if let Some(name) = renamed {
                    announce_playing_status(&name);
                }
            }

            BotCommand::TrackEnded { service, generation, error } => {
                // Drop stale end-of-track signals from a track the user has
                // already skipped or stopped (generation no longer current).
                let stale = match service {
                    crate::services::Service::File => file_player.is_stale_generation(generation),
                    _ => youtube_player.is_stale_generation(generation),
                };
                if stale {
                    tracing::debug!("Ignoring stale {} TrackEnded (gen {generation})", service.name());
                    continue;
                }
                if let Some(ref e) = error {
                    tracing::warn!("{} track ended with error: {e}", service.name());
                    // A failed YouTube load surfaces here (start_track was
                    // fire-and-forget); apply the same consecutive-failure
                    // brake as synchronous start failures, otherwise a queue
                    // of dead tracks — or one dead track on repeat — advances
                    // in a tight endless loop.
                    if start_brake.on_failure() {
                        tracing::warn!(
                            "{MAX_CONSECUTIVE_START_FAILURES} consecutive track failures, stopping playback"
                        );
                        brake_stop!();
                        continue;
                    }
                } else {
                    start_brake.on_success();
                }
                let (ended_uri, may_advance) = {
                    let mut s = state.lock();
                    let uri = s.current().map(|e| e.track.uri().to_string());
                    (uri, s.try_arm_auto_advance())
                };
                if !may_advance {
                    tracing::debug!("Ignoring duplicate end-of-track: an advance is already in flight");
                    continue;
                }
                if error.is_some() {
                    // Failed load: nothing meaningful buffered, skip promptly.
                    // failed: false — the brake already counted this error above.
                    let _ = radio_cmd_tx.send(BotCommand::Next { user_id: 0, after_track: ended_uri, failed: false });
                } else {
                    // Natural end: same early-signal problem as Spotify — the
                    // decoder finished, the buffered tail hasn't played yet.
                    spawn_drained_advance(radio_cmd_tx.clone(), state.clone(), pipeline_drained.clone(), pause_flag.clone(), ended_uri);
                }
            }

            BotCommand::PlaybackStarted => {
                start_brake.on_success();
            }

            BotCommand::StartCurrent => {
                // Only when nothing is actually playing: a load that landed
                // while a track is running must not interrupt it.
                let track = {
                    let s = state.lock();
                    if s.status == PlaybackStatus::Idle {
                        s.current().map(|e| {
                            (e.track.service(), e.track.uri().to_string(), e.track.display_name())
                        })
                    } else {
                        None
                    }
                };
                if let Some((service, uri_str, name)) = track {
                    tracing::info!("Starting {name}: a background load refilled an idle queue");
                    if start_or_skip!(service, &uri_str, 0, &name) {
                        announce_playing_status(&name);
                    }
                }
            }

            BotCommand::PreloadNext => {
                let next_uri = {
                    let s = state.lock();
                    s.peek_next().map(|e| e.track.uri().to_string())
                };
                if let Some(uri_str) = next_uri {
                    if let Ok(uri) = SpotifyUri::from_uri(&uri_str) {
                        player.preload(&uri);
                        tracing::debug!("Preloading next track: {uri_str}");
                    }
                }
            }

            BotCommand::RadioPreFetch { track_uri, seed_service } => {
                let (should_extend, is_active, current_uri, seed) = {
                    let s = state.lock();
                    let cur_uri = s.current().map(|e| e.track.uri().to_string());
                    let seed = s.current().map(|e| (e.radio_seed(), e.context.clone()));
                    let at_end = s.upcoming_len() == 0;
                    let allow = s.current().map(|e| e.allow_recommend).unwrap_or(false);
                    let extend = match radio_skip_reason(s.radio_enabled, allow, at_end, s.repeat_active()) {
                        Some(reason) => {
                            tracing::debug!("Radio: skipping scheduled fetch - {reason}");
                            false
                        }
                        None => true,
                    };
                    (extend, s.status != PlaybackStatus::Idle, cur_uri, seed)
                };

                // The track must still be playing: a prefetch queued for a
                // track the user has since skipped is stale.
                if let (true, true, true, Some((seed_uri, context))) =
                    (should_extend, is_active, current_uri.as_deref() == Some(&track_uri), seed)
                {
                    let played_ids: Vec<String> = {
                        let s = state.lock();
                        s.queue.all_entries().map(|e| e.track.id().to_string()).collect()
                    };
                    match fetch_radio_for_seed(
                        seed_service,
                        &seed_uri,
                        radio_batch_size as usize,
                        &played_ids,
                        &metadata,
                        &youtube_metadata,
                        &mut youtube_radio,
                    )
                    .await
                    {
                        Ok(tracks) if !tracks.is_empty() => {
                            let count = {
                                let mut s = state.lock();
                                let fresh = s.filter_unqueued_similar(tracks);
                                let count = fresh.len();
                                s.enqueue_source_from(fresh, "Radio".to_string(), true, context);
                                count
                            };
                            tracing::info!("Radio: pre-fetched {count} tracks from seed {seed_uri}");
                        }
                        Ok(_) => tracing::info!("Radio: no recommendations found for {seed_uri}"),
                        Err(e) => tracing::warn!("Radio pre-fetch failed: {e}"),
                    }
                }
            }

            BotCommand::Quit { user_id: _ } => {
                tracing::info!("Quit command received, shutting down...");
                do_exit(BotExit::Quit);
                return;
            }

            BotCommand::Restart { user_id: _ } => {
                tracing::info!("Restart command received...");
                do_exit(BotExit::Restart);
                return;
            }

            BotCommand::SetService { service, user_id: _ } => {
                let mut s = state.lock();
                // The dispatcher already refuses the switch with a reply; this
                // is the backstop that keeps a disabled service unreachable no
                // matter what path produced the command.
                if s.enabled_services.allows(service) {
                    s.active_service = service;
                    tracing::info!("Active service switched to {}", service.name());
                } else {
                    tracing::warn!("Refusing switch to disabled service {}", service.name());
                }
            }

            // Admin: change the server default language (glang). Updates the
            // live i18n runtime and persists to config. Personal /lang picks
            // are untouched by design. English confirmation (control surface).
            BotCommand::SetDefaultLanguage { code, user_id } => {
                i18n.set_default(&code);
                config_store.update(|cfg| {
                    cfg.default_language = code.clone();
                });
                tracing::info!("Default language set to {code}");
                reply(user_id, &format!("Default language set to {code}"));
            }
        }
    }
}

async fn player_event_loop(
    mut events: librespot_playback::player::PlayerEventChannel,
    state: SharedState,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<BotCommand>,
    session: Arc<parking_lot::Mutex<librespot_core::session::Session>>,
    recovery_notify: Arc<tokio::sync::Notify>,
    pipeline_drained: Arc<AtomicBool>,
    pause_flag: Arc<AtomicBool>,
) {
    while let Some(event) = events.recv().await {
        match event {
            PlayerEvent::Playing { position_ms, .. } => {
                {
                    let mut s = state.lock();
                    s.status = PlaybackStatus::Playing;
                    s.position_ms = position_ms;
                }
                // Audio is really flowing: this, not a successful load
                // dispatch, is what resets the consecutive-failure brake.
                let _ = cmd_tx.send(BotCommand::PlaybackStarted);
            }
            PlayerEvent::Paused { position_ms, .. } => {
                let mut s = state.lock();
                s.status = PlaybackStatus::Paused;
                s.position_ms = position_ms;
            }
            PlayerEvent::EndOfTrack { track_id, .. } => {
                // A dead session surfaces a decrypt failure as a normal
                // EndOfTrack (librespot plays the still-encrypted bytes, the
                // decoder chokes, and it "ends" the track). Advancing here would
                // skip-storm through the whole queue in seconds. If the session
                // is invalid, this is a fake end: don't advance; wake the
                // recovery supervisor to rebuild the session instead.
                if session.lock().is_invalid() {
                    tracing::warn!("EndOfTrack with dead Spotify session; triggering recovery instead of advancing");
                    recovery_notify.notify_one();
                    continue;
                }
                // Guard against a stale EndOfTrack for a track we've already
                // moved past (e.g. the user skipped just as it ended), which
                // would otherwise double-advance the queue. Only advance if the
                // ended track is still the current one.
                let is_current = {
                    let s = state.lock();
                    match s.current().map(|e| e.track.uri().to_string()) {
                        Some(cur_uri) => cur_uri == track_id.to_uri(),
                        // If we can't compare, fall back to advancing (old behavior).
                        None => true,
                    }
                };
                // Under repeat-track the URI check above can't tell a duplicate
                // signal from a fresh one; the gate can.
                if is_current && !state.lock().try_arm_auto_advance() {
                    tracing::debug!("Ignoring duplicate Spotify EndOfTrack: an advance is already in flight");
                    continue;
                }
                if is_current {
                    tracing::info!("Track ended (decode); waiting for the buffered tail to play out");
                    // EndOfTrack means "finished decoding into the buffer",
                    // several seconds before the listener hears the end.
                    // Advance only after the pipeline runs dry, or the last
                    // seconds of every song get wiped by the track start.
                    // The after_track tag still guards against a manual `n`
                    // racing in during (or after) the wait.
                    spawn_drained_advance(
                        cmd_tx.clone(),
                        state.clone(),
                        pipeline_drained.clone(),
                        pause_flag.clone(),
                        Some(track_id.to_uri()),
                    );
                } else {
                    tracing::debug!("Ignoring stale Spotify EndOfTrack for {track_id:?}");
                }
            }
            PlayerEvent::Unavailable { track_id, .. } => {
                // librespot reports a refused audio key as an ordinary decode
                // failure, so without this check the log blames the track for
                // an account or session problem.
                let after_key_failure = crate::spotify::audio_key::failed_recently();
                tracing::warn!(
                    "Skipping {track_id:?}: {}",
                    crate::spotify::audio_key::skip_reason(after_key_failure)
                );
                if !state.lock().try_arm_auto_advance() {
                    tracing::debug!("Unavailable: an advance is already in flight, not sending a second");
                    continue;
                }
                // failed: true — an Unavailable is a track that could not play.
                // Without this the advance bypassed the failure brake entirely,
                // and under repeat-track one region-locked song looped forever.
                let _ = cmd_tx.send(BotCommand::Next {
                    user_id: 0,
                    after_track: Some(track_id.to_uri()),
                    failed: true,
                });
            }
            PlayerEvent::TimeToPreloadNextTrack { .. } => {
                let _ = cmd_tx.send(BotCommand::PreloadNext);
            }
            PlayerEvent::PositionChanged { position_ms, .. }
            | PlayerEvent::PositionCorrection { position_ms, .. }
            | PlayerEvent::Seeked { position_ms, .. } => {
                let mut s = state.lock();
                s.position_ms = position_ms;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bot::state::PlayerState;
    use crate::spotify::types::SpotifyTrack;
    use crate::track::Track;
    use rstest::rstest;

    // -- kick_action --

    #[rstest]
    // Kicked from a channel: left alone whatever the setting says.
    #[case(2, None, KickAction::Ignore)]
    #[case(2, Some(30), KickAction::Ignore)]
    // Kicked from the server. nSource is 0, but the SDK only promises "not
    // greater than zero", so a negative source is a server kick too.
    #[case(0, None, KickAction::Stop)]
    #[case(-1, None, KickAction::Stop)]
    #[case(0, Some(0), KickAction::Rejoin(0))]
    #[case(0, Some(30), KickAction::Rejoin(30))]
    fn kick_action_reads_source_then_config(
        #[case] source: i32,
        #[case] rejoin_after: Option<u32>,
        #[case] expected: KickAction,
    ) {
        assert_eq!(kick_action(source, rejoin_after), expected);
    }

    #[test]
    fn only_a_server_kick_turns_recovery_off() {
        assert!(kicked_off_server(0));
        assert!(kicked_off_server(-1));
        assert!(!kicked_off_server(7));
        // The hook and the event loop must agree on which kicks end the session.
        for source in [-1, 0, 1, 7] {
            assert_eq!(kicked_off_server(source), kick_action(source, None) != KickAction::Ignore);
        }
    }

    #[test]
    fn wait_or_shutdown_reports_an_interrupted_wait() {
        let flag = Arc::new(AtomicBool::new(false));
        assert!(wait_or_shutdown(&flag, Duration::from_millis(0)));
        flag.store(true, Ordering::Relaxed);
        assert!(!wait_or_shutdown(&flag, Duration::from_secs(30)));
    }

    // -- radio_skip_reason --

    #[rstest]
    // The ordinary case: radio on, single-track play, queue exhausted.
    #[case(true, true, true, false, true)]
    // Repeat of either kind holds the queue fixed - this is the combination
    // that grew a queue to 40-50 entries over an evening.
    #[case(true, true, true, true, false)]
    // Mid-queue there is nothing to extend yet.
    #[case(true, true, false, false, false)]
    // Radio off, or a track from a YouTube playlist (no recommendations seeded).
    #[case(false, true, true, false, false)]
    #[case(true, false, true, false, false)]
    fn radio_extends_only_at_the_end_of_a_queue_that_is_not_repeating(
        #[case] radio_on: bool,
        #[case] allow_recommend: bool,
        #[case] at_end: bool,
        #[case] repeat_active: bool,
        #[case] should_extend: bool,
    ) {
        let extends =
            radio_skip_reason(radio_on, allow_recommend, at_end, repeat_active).is_none();
        assert_eq!(extends, should_extend);
    }

    #[rstest]
    // Each reason is reported specifically: "radio did nothing" was previously
    // indistinguishable from "radio is off" when reading a log back.
    #[case(false, true, true, false, Some("radio is off"))]
    #[case(true, false, true, false, Some("the current track came from a YouTube playlist"))]
    #[case(true, true, true, true, Some("a repeat mode is on"))]
    #[case(true, true, false, false, Some("there are still tracks queued"))]
    #[case(true, true, true, false, None)]
    fn radio_skip_reason_names_the_specific_cause(
        #[case] radio_on: bool,
        #[case] allow_recommend: bool,
        #[case] at_end: bool,
        #[case] repeat_active: bool,
        #[case] expected: Option<&str>,
    ) {
        assert_eq!(
            radio_skip_reason(radio_on, allow_recommend, at_end, repeat_active),
            expected
        );
    }

    // -- search_error_key --

    #[test]
    fn an_empty_search_is_reported_as_no_results_not_as_a_failure() {
        // Both providers signal "nothing matched" as Err(NoResults) rather
        // than an empty Ok, so the single failure arm rendered it through the
        // failure template: "Search failed: No results found".
        assert_eq!(search_error_key(&BotError::NoResults), Key::NoResults);
    }

    #[test]
    fn a_real_search_failure_still_reports_its_error() {
        for e in [
            BotError::Playback("YouTube search failed: timeout".into()),
            BotError::SpotifyAuth("session died".into()),
            BotError::Config("bad".into()),
        ] {
            assert_eq!(search_error_key(&e), Key::SearchFailed, "{e}");
        }
    }

    #[test]
    fn the_no_results_reply_carries_no_error_text() {
        // Callers pass the {error} slot for both keys; the no-results template
        // must have no slot to fill, or the reply would leak "No results
        // found" into its own body.
        let dir = std::env::temp_dir().join(format!(
            "ttspotify_noresults_{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        let i18n = crate::i18n::I18n::load(&dir, "en");
        let rendered = i18n.tr(0, Key::NoResults, &[("error", "No results found".to_string())]);
        assert_eq!(rendered, "No results found");
        let _ = std::fs::remove_dir_all(&dir);
    }

    // -- startup_auth_plan --

    #[test]
    fn youtube_only_user_without_creds_skips_eager_connect() {
        assert_eq!(startup_auth_plan(false, false, true), StartupAuthPlan::Skip);
        assert_eq!(startup_auth_plan(false, false, false), StartupAuthPlan::Skip);
    }

    #[test]
    fn interactive_contexts_keep_fatal_eager_connect() {
        // Cached creds present, spotify default, or both — with OAuth feasible
        // a startup failure should still abort (user is there to see/fix it).
        assert_eq!(startup_auth_plan(true, false, true), StartupAuthPlan::ConnectFatal);
        assert_eq!(startup_auth_plan(false, true, true), StartupAuthPlan::ConnectFatal);
        assert_eq!(startup_auth_plan(true, true, true), StartupAuthPlan::ConnectFatal);
    }

    #[test]
    fn noninteractive_contexts_never_die_on_spotify_failure() {
        // systemd: OAuth infeasible. Failure must disable Spotify, not kill the
        // bot — a fatal exit here becomes a TT login/logout crash-restart loop.
        assert_eq!(startup_auth_plan(true, false, false), StartupAuthPlan::ConnectBestEffort);
        assert_eq!(startup_auth_plan(false, true, false), StartupAuthPlan::ConnectBestEffort);
        assert_eq!(startup_auth_plan(true, true, false), StartupAuthPlan::ConnectBestEffort);
    }

    // -- DrainWait --

    #[test]
    fn drain_wait_needs_two_consecutive_drained_polls() {
        let mut w = DrainWait::new();
        assert!(!w.observe(true));
        assert!(w.observe(true));
    }

    #[test]
    fn drain_wait_resets_on_a_busy_poll() {
        // A chunk can be in flight between the channel and the framer: one
        // empty poll isn't proof. A busy poll restarts the count.
        let mut w = DrainWait::new();
        assert!(!w.observe(true));
        assert!(!w.observe(false));
        assert!(!w.observe(true));
        assert!(w.observe(true));
    }

    // -- auto_advance_is_stale --

    #[test]
    fn manual_next_is_never_stale() {
        assert!(!auto_advance_is_stale(None, Some("spotify:track:a")));
        assert!(!auto_advance_is_stale(None, None));
    }

    #[test]
    fn auto_advance_runs_when_ended_track_is_still_current() {
        assert!(!auto_advance_is_stale(Some("spotify:track:a"), Some("spotify:track:a")));
    }

    #[test]
    fn auto_advance_is_stale_after_queue_moved() {
        // Track A ended naturally, but a manual `n` (processed first) already
        // advanced the queue to B — the auto-advance must not fire again.
        assert!(auto_advance_is_stale(Some("spotify:track:a"), Some("spotify:track:b")));
        assert!(auto_advance_is_stale(Some("spotify:track:a"), None));
    }

    // -- StartFailureBrake --

    #[test]
    fn brake_trips_after_cap_consecutive_failures() {
        let mut brake = StartFailureBrake::new(3);
        assert!(!brake.on_failure());
        assert!(!brake.on_failure());
        assert!(brake.on_failure());
        // Tripping resets the streak.
        assert!(!brake.on_failure());
    }

    #[test]
    fn brake_resets_on_immediate_success() {
        let mut brake = StartFailureBrake::new(3);
        assert!(!brake.on_failure());
        assert!(!brake.on_failure());
        brake.on_success();
        assert!(!brake.on_failure());
        assert!(!brake.on_failure());
        assert!(brake.on_failure());
    }

    // -- apply_seek_offset --

    #[test]
    fn seek_offsets_apply_and_floor_at_zero() {
        assert_eq!(apply_seek_offset(60_000, 10_000), 70_000);
        assert_eq!(apply_seek_offset(60_000, -10_000), 50_000);
        // replay's contract: a huge negative offset lands at 0.
        assert_eq!(apply_seek_offset(60_000, -86_400_000), 0);
    }

    #[test]
    fn seek_offsets_near_i32_max_do_not_wrap() {
        // sf2147483 sends offset 2_147_483_000; with any position > 647ms the
        // old i32 addition wrapped negative and the seek went backwards.
        assert_eq!(
            apply_seek_offset(60_000, i32::MAX),
            60_000u32.wrapping_add(i32::MAX as u32)
        );
        assert_eq!(apply_seek_offset(u32::MAX, i32::MAX), u32::MAX);
        assert_eq!(apply_seek_offset(0, i32::MIN), 0);
    }

    // -- channel_move_needs_flush --

    #[test]
    fn initial_join_does_not_flush() {
        use ::teamtalk::types::ChannelId;
        // prev == 0 means we had no channel yet (first join after login).
        assert!(!channel_move_needs_flush(ChannelId(0), ChannelId(5)));
    }

    #[test]
    fn rejoining_same_channel_does_not_flush() {
        use ::teamtalk::types::ChannelId;
        assert!(!channel_move_needs_flush(ChannelId(3), ChannelId(3)));
    }

    #[test]
    fn moving_between_channels_flushes() {
        use ::teamtalk::types::ChannelId;
        assert!(channel_move_needs_flush(ChannelId(1), ChannelId(5)));
        assert!(channel_move_needs_flush(ChannelId(5), ChannelId(1)));
    }

    fn track(id: &str, duration_ms: u32) -> Track {
        Track::Spotify(SpotifyTrack {
            id: id.to_string(),
            name: format!("T{id}"),
            artists: vec!["A".to_string()],
            album: "Album".to_string(),
            duration_ms,
            uri: format!("spotify:track:{id}"),
        })
    }

    fn enqueue(state: &mut PlayerState, durations_ms: &[u32]) {
        for (i, d) in durations_ms.iter().enumerate() {
            state.enqueue_source(vec![track(&i.to_string(), *d)], "u".into(), true);
        }
    }

    // -- empty / not-applicable cases --

    #[test]
    fn queue_wait_info_empty_when_no_current() {
        let state = PlayerState::new();
        assert_eq!(queue_wait_info(&state, state.upcoming_len()), "");
    }

    #[test]
    fn queue_wait_info_empty_when_only_current_track() {
        let mut state = PlayerState::new();
        enqueue(&mut state, &[180_000]);
        assert_eq!(queue_wait_info(&state, state.upcoming_len()), "");
    }

    // -- "next" position (1 upcoming) --

    #[test]
    fn queue_wait_info_one_upcoming_zero_position_says_next() {
        let mut state = PlayerState::new();
        // Two tracks: current full duration unplayed, one upcoming.
        // Wait = 60s remaining on current → rounds to 1 min.
        enqueue(&mut state, &[60_000, 120_000]);
        // position_ms=0 (default) → wait = 60_000 - 0 = 60_000ms → 1 min.
        assert_eq!(queue_wait_info(&state, state.upcoming_len()), " (next, ~1 min)");
    }

    #[test]
    fn queue_wait_info_subtracts_position_from_current_track_wait() {
        let mut state = PlayerState::new();
        enqueue(&mut state, &[180_000, 60_000]);
        state.position_ms = 150_000; // 30s left on current
        // Wait = 30s → (30000+30000)/60000 = 1 min.
        assert_eq!(queue_wait_info(&state, state.upcoming_len()), " (next, ~1 min)");
    }

    #[test]
    fn queue_wait_info_under_thirty_seconds_drops_minute_suffix() {
        let mut state = PlayerState::new();
        enqueue(&mut state, &[20_000, 60_000]);
        // Wait = 20s → (20000+30000)/60000 = 0 min → no "~N min".
        assert_eq!(queue_wait_info(&state, state.upcoming_len()), " (next)");
    }

    // -- multi-upcoming --

    #[test]
    fn queue_wait_info_multi_upcoming_uses_ahead_form() {
        let mut state = PlayerState::new();
        // queue [A=120s, B=60s, C=60s, D=60s], current=A, asking about D's wait.
        // upcoming_pos = total(4) - current_idx(0) - 1 = 3.
        // Wait = remaining(A=120s) + B(60s) + C(60s) = 240s = 4 min.
        // (D itself is not summed — wait is "until D starts".)
        enqueue(&mut state, &[120_000, 60_000, 60_000, 60_000]);
        assert_eq!(queue_wait_info(&state, state.upcoming_len()), " (3 ahead, ~4 min)");
    }

    #[test]
    fn queue_wait_info_does_not_count_last_upcoming_track_duration() {
        // Defensive test for the "wait until the newly-queued (last) track starts"
        // semantic: skip(current+1).take(upcoming_pos - 1) excludes the final entry.
        let mut state = PlayerState::new();
        // queue [A=60s, B=60s, C=999_999_000ms (huge)], current=A.
        // wait = 60s (remaining A) + 60s (B). C is excluded.
        enqueue(&mut state, &[60_000, 60_000, 999_999_000]);
        // Wait = 120s → (120000+30000)/60000 = 2 min.
        assert_eq!(queue_wait_info(&state, state.upcoming_len()), " (2 ahead, ~2 min)");
    }

    #[test]
    fn queue_wait_info_position_past_current_duration_saturates_to_zero() {
        // Edge: position_ms > current.duration_ms (shouldn't happen but
        // saturating_sub guards it). With upcoming_pos=1, only the (saturated)
        // remainder of the current track is summed → wait_ms=0 → "(next)".
        let mut state = PlayerState::new();
        enqueue(&mut state, &[10_000, 60_000]);
        state.position_ms = 99_999_999;
        assert_eq!(queue_wait_info(&state, state.upcoming_len()), " (next)");
    }

    // -- explicit picks: the position is the pick's slot, not the queue length --

    /// A plain next-up entry: what the tests below queue.
    fn entry(track: crate::track::Track) -> crate::bot::queue::QueueEntry {
        crate::bot::queue::QueueEntry {
            track,
            requester: "u".into(),
            allow_recommend: true,
            context: None,
            start_ms: None,
        }
    }

    #[test]
    fn an_explicit_pick_ahead_of_a_playlist_is_reported_as_next() {
        // The regression this suite used to miss: every production single-track
        // path enqueues via enqueue_next, which lands AHEAD of the source tier.
        // Current A (60s) + source [B, C, D] queued, then a pick X: X plays
        // next, so its wait is just A's remainder — not the whole queue's.
        let mut state = PlayerState::new();
        enqueue(&mut state, &[60_000, 300_000, 300_000, 300_000]);
        state.enqueue_next(entry(track("x", 60_000)));
        let pos = state.queue.next_up_len();
        assert_eq!(pos, 1);
        assert_eq!(queue_wait_info(&state, pos), " (next, ~1 min)");
    }

    #[test]
    fn a_second_pick_waits_behind_the_first_but_not_behind_the_source() {
        // Current A (60s), source [B=300s], picks X (60s) then Y.
        // Y is 2nd up: wait = remaining A + X = 2 min. B is behind both picks.
        let mut state = PlayerState::new();
        enqueue(&mut state, &[60_000, 300_000]);
        state.enqueue_next(entry(track("x", 60_000)));
        state.enqueue_next(entry(track("y", 60_000)));
        let pos = state.queue.next_up_len();
        assert_eq!(pos, 2);
        assert_eq!(queue_wait_info(&state, pos), " (2 ahead, ~2 min)");
    }

    #[test]
    fn a_position_past_the_queue_clamps_to_last_in_line() {
        let mut state = PlayerState::new();
        enqueue(&mut state, &[60_000, 60_000]);
        assert_eq!(queue_wait_info(&state, 99), " (next, ~1 min)");
        assert_eq!(queue_wait_info(&state, 0), "", "0 means nothing was added");
    }
}
