use std::fmt::Write;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;

use teamtalk::Client;

use crate::bot::state::{PlaybackStatus, SharedState};
use crate::i18n::{I18n, Key};
use crate::services::Service;

/// What a play request asks for; each service resolves it its own way.
#[derive(Debug)]
pub enum PlayRequest {
    /// Search text, a link or a URI.
    Query(String),
    /// A link to one service, whichever is active.
    ServiceLink { service: Service, link: String },
    /// The liked songs of the account signed in to the active service.
    Liked,
    /// A playlist uri from the library list. Always Spotify, even after a
    /// switch to another service.
    SpotifyPlaylist(String),
    /// Tracks already known, from any service: a user's favorites, all of them
    /// or the numbers they picked, or what `url` opened.
    Tracks { tracks: Vec<crate::track::Track>, whole_list: bool },
}

impl PlayRequest {
    /// The service that resolves this request, given the active one.
    pub fn service(&self, active: Service) -> Service {
        match self {
            Self::SpotifyPlaylist(_) => Service::Spotify,
            Self::ServiceLink { service, .. } => *service,
            Self::Query(_) | Self::Liked | Self::Tracks { .. } => active,
        }
    }

    /// Tracks named one by one play next, in the order asked for, the way a
    /// single `p` does. Anything else that brings several is a collection.
    pub fn is_explicit_picks(&self) -> bool {
        matches!(self, Self::Tracks { whole_list: false, .. })
    }
}

/// Commands sent from the bot thread to the async command processor.
#[derive(Debug)]
#[allow(dead_code)] // user_id fields kept for consistent command protocol + debug logging
pub enum BotCommand {
    SearchAndPlay { request: PlayRequest, user_id: i32, user_name: String },
    Play { user_id: i32 },
    Pause { user_id: i32 },
    Stop { user_id: i32 },
    /// `after_track`: Some(uri) when sent automatically because that track
    /// ended or failed — the handler drops it if the queue already moved past
    /// that track (races with a manual `n`). None for a user-issued skip.
    /// `failed`: true when this advance exists because the track could not
    /// play (e.g. Spotify Unavailable). The handler feeds those into the
    /// consecutive-failure brake so a queue of dead tracks — or one dead track
    /// on repeat — stops instead of skip-storming forever. Paths that already
    /// counted the failure themselves send false.
    Next { user_id: i32, after_track: Option<String>, failed: bool },
    /// Sent by the player event loop when Spotify reports audio actually
    /// playing. Resets the consecutive-failure brake — the signal a mere
    /// successful load dispatch cannot give (an unavailable track dispatches
    /// fine and only fails later).
    PlaybackStarted,
    Prev { user_id: i32 },
    Seek { offset_ms: i32, user_id: i32 },
    /// Jump to an absolute position, as `seek <seconds>` asks for.
    SeekTo { position_ms: u32, user_id: i32 },
    SetVolume { percent: u8, user_id: i32 },
    SetMode { mode: PlaybackMode, user_id: i32 },
    SetShuffle { enable: bool, user_id: i32 },
    RadioToggle { enable: bool, user_id: i32 },
    QueueClear { user_id: i32 },
    QueueRemove { index: usize, expected_uri: String, user_id: i32 },
    SearchOnly { query: String, user_id: i32 },
    SearchPick { user_id: i32, pick: usize, user_name: String },
    /// List the Spotify account's playlists to pick from, narrowed to those
    /// matching `query` when it is not empty; a single match plays.
    Library { query: String, user_id: i32, user_name: String },
    JoinChannel { path: String, user_id: i32 },
    ChangeNick { name: String, user_id: i32 },
    SetGender { gender: String, user_id: i32 },
    Quit { user_id: i32 },
    Restart { user_id: i32 },
    SetService { service: Service, user_id: i32 },
    /// Admin: set the server-wide default language (glang). Persisted to config.
    SetDefaultLanguage { code: String, user_id: i32 },
    /// Internal: pre-fetch radio recommendations while `track_uri` is playing
    RadioPreFetch { track_uri: String, seed_service: crate::services::Service },
    /// Internal: preload next track for gapless playback
    PreloadNext,
    /// Internal: start whatever the queue says is current. Sent when a
    /// background load fills a queue that had run dry - the queue makes the
    /// first arrival current, but only the command loop can start audio.
    StartCurrent,
    /// Internal: a YouTube or file track finished (or errored). `generation` identifies
    /// which load this belongs to so a stale completion (after the user already
    /// skipped/stopped) is dropped instead of double-advancing the queue.
    /// `error` carries a short failure reason when playback did not end cleanly.
    TrackEnded { service: Service, generation: u64, error: Option<String> },
    /// Open what `url` was given and play it.
    OpenUrl { input: String, user_id: i32, user_name: String },
    /// Internal: the file player learned the current track's name or length.
    TrackInfo { generation: u64, info: crate::files::player::TrackInfo },
}

/// What happens when a track ends. Shuffle is a separate toggle, the way it is
/// in Spotify, so it can be combined with either repeat mode.
#[derive(Debug)]
pub enum PlaybackMode {
    RepeatTrack,
    RepeatQueue,
    Off,
}

/// Maximum reply length before message-chunking kicks in.
pub const MAX_REPLY_LEN: usize = 500;

/// Split a message into chunks no larger than `max_len`, splitting on line
/// boundaries (never mid-line). A line that is itself longer than `max_len` is
/// returned as a single oversized chunk rather than truncated.
///
/// Empty input returns an empty Vec (nothing to send).
pub fn chunk_message(text: &str, max_len: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    if text.len() <= max_len {
        return vec![text.to_string()];
    }
    let mut chunks = Vec::new();
    let mut chunk = String::new();
    for line in text.lines() {
        // A single line longer than max_len can't be split at a line
        // boundary; hard-split it at char boundaries instead. Returning it
        // whole (the old behavior) handed TeamTalk a message over its size
        // limit, which the server rejects — the reply silently vanished.
        if line.len() > max_len {
            if !chunk.is_empty() {
                chunks.push(std::mem::take(&mut chunk));
            }
            let mut rest = line;
            while rest.len() > max_len {
                let mut cut = max_len;
                while cut > 0 && !rest.is_char_boundary(cut) {
                    cut -= 1;
                }
                if cut == 0 {
                    // max_len smaller than one character: take the character
                    // whole rather than looping forever.
                    cut = rest.chars().next().map(char::len_utf8).unwrap_or(rest.len());
                }
                chunks.push(rest[..cut].to_string());
                rest = &rest[cut..];
            }
            chunk.push_str(rest);
            continue;
        }
        if !chunk.is_empty() && chunk.len() + 1 + line.len() > max_len {
            chunks.push(std::mem::take(&mut chunk));
        }
        if !chunk.is_empty() {
            chunk.push('\n');
        }
        chunk.push_str(line);
    }
    if !chunk.is_empty() {
        chunks.push(chunk);
    }
    chunks
}

/// Send a reply to a user, splitting at line boundaries if it exceeds MAX_REPLY_LEN.
pub fn send_reply(client: &Client, user_id: i32, text: &str) {
    let uid = ::teamtalk::types::UserId(user_id);
    for chunk in chunk_message(text, MAX_REPLY_LEN) {
        let _ = client.send_to_user(uid, &chunk);
    }
}

/// Translated reply with the shared delivery rule: internally-generated events
/// (radio auto-advance, end-of-track) carry user_id 0 — no real recipient —
/// so those are dropped here rather than re-checked at every call site. The
/// one place both the dispatcher and the command processor deliver through.
pub fn send_reply_t(
    client: &Client,
    i18n: &crate::i18n::I18n,
    user_id: i32,
    key: Key,
    args: &[(&str, String)],
) {
    if user_id > 0 {
        send_reply(client, user_id, &i18n.tr(user_id, key, args));
    }
}

/// Result of the first-pass classification of an incoming message, before any
/// command-specific handling. Pure and unit-tested (see tests below).
#[derive(Debug, PartialEq)]
enum Input {
    /// Empty/whitespace-only message.
    Empty,
    /// Search cancellation word (a / cancel / abort / exit).
    Cancel,
    /// Bare number (search pick). `n` is as typed (1-based; 0 is a no-op).
    Number(usize),
    /// A command word plus its (case-preserved) argument string.
    Command { name: String, args: String },
}

/// Classify raw message text: strip an optional `/`/`!` prefix, detect cancel
/// words and bare-number picks, otherwise split into a lowercased command word
/// and its trimmed argument string.
fn classify_input(text: &str) -> Input {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Input::Empty;
    }
    let stripped = trimmed
        .strip_prefix('/')
        .or_else(|| trimmed.strip_prefix('!'))
        .unwrap_or(trimmed);

    match stripped.to_lowercase().as_str() {
        "a" | "cancel" | "abort" | "exit" => return Input::Cancel,
        _ => {}
    }
    if let Ok(n) = stripped.parse::<usize>() {
        return Input::Number(n);
    }
    let (cmd, args) = stripped
        .split_once(|c: char| c.is_whitespace())
        .map(|(c, a)| (c, a.trim()))
        .unwrap_or((stripped, ""));
    Input::Command {
        name: cmd.to_lowercase(),
        args: args.to_string(),
    }
}

/// Parsed volume command. `Set` carries the raw requested percent (unbounded;
/// the caller clamps against `max_volume`).
#[derive(Debug, PartialEq)]
enum VolumeParse {
    Show,
    Set(u16),
}

/// Parse a volume command word + args, matching `v`, `volume`, `v50`, `v 50`.
/// Returns `None` if the command word is not a volume command at all.
fn parse_volume(cmd: &str, args: &str) -> Option<VolumeParse> {
    let is_vol_cmd = cmd == "v"
        || cmd == "volume"
        || (cmd.starts_with('v') && cmd.len() > 1 && cmd[1..].chars().all(|c| c.is_ascii_digit()));
    if !is_vol_cmd {
        return None;
    }
    let vol_str = if cmd.len() > 1 && cmd.starts_with('v') && cmd != "volume" {
        &cmd[1..]
    } else {
        args
    };
    match vol_str.parse::<u16>() {
        Ok(v) => Some(VolumeParse::Set(v)),
        // A number too big for u16 is still a set attempt: saturate so the
        // dispatcher's range check replies "volume must be 0..max" instead of
        // silently showing the current volume as if the user had asked.
        Err(_) if !vol_str.is_empty() && vol_str.chars().all(|c| c.is_ascii_digit()) => {
            Some(VolumeParse::Set(u16::MAX))
        }
        Err(_) => Some(VolumeParse::Show),
    }
}

/// Parsed seek command. `Seconds` is signed (negative = backward).
#[derive(Debug, PartialEq)]
enum SeekParse {
    Seconds(i32),
    Usage,
}

/// Parsed `seek` argument: an absolute position, in seconds.
#[derive(Debug, PartialEq)]
enum SeekTo {
    Seconds(u32),
    Usage,
}

/// Parse the argument to `seek`: whole seconds from the start of the track.
///
/// Seconds only. `2:30` is rejected rather than guessed at, so there is one
/// way of saying it and no reading of "2:30" as two seconds.
fn parse_seek_to(args: &str) -> Option<SeekTo> {
    let arg = args.trim();
    if arg.is_empty() || !arg.chars().all(|c| c.is_ascii_digit()) {
        return Some(SeekTo::Usage);
    }
    Some(arg.parse().map_or(SeekTo::Usage, SeekTo::Seconds))
}

/// Parse a seek command word + args. Matches bare `sf`/`sb` (default 10s) or
/// `sf`/`sb` immediately followed by digits (`sf10`); a non-numeric explicit
/// arg yields `Usage`. Returns `None` for anything that is not a seek command
/// (notably "sblah", which must not silently seek).
fn parse_seek(cmd: &str, args: &str) -> Option<SeekParse> {
    let is_seek = (cmd == "sf" || cmd == "sb")
        || ((cmd.starts_with("sf") || cmd.starts_with("sb"))
            && cmd.len() > 2
            && cmd[2..].chars().all(|c| c.is_ascii_digit()));
    if !is_seek {
        return None;
    }
    let direction: i32 = if cmd.starts_with("sf") { 1 } else { -1 };
    let num_str = if cmd.len() > 2 { &cmd[2..] } else { args };
    let secs: i32 = if num_str.is_empty() {
        10
    } else {
        match num_str.parse() {
            Ok(n) => n,
            Err(_) => return Some(SeekParse::Usage),
        }
    };
    // `sb -2147483648` has no positive counterpart in i32.
    Some(secs.checked_mul(direction).map_or(SeekParse::Usage, SeekParse::Seconds))
}

/// The distance a seek reply names. `unsigned_abs` because `i32::MIN` has no
/// `abs`.
fn seek_reply_seconds(secs: i32) -> String {
    secs.unsigned_abs().to_string()
}

/// Seconds to a millisecond offset without overflow: `sf3000000` used to wrap
/// i32 in release builds and seek backwards. Saturating keeps the sign, and
/// the runner clamps the resulting position to the track anyway.
fn seek_offset_ms(secs: i32) -> i32 {
    secs.saturating_mul(1000)
}

/// Parse the argument to `shuffle`. No argument toggles, so the answer depends
/// on `currently_on`. `None` means the argument was not understood.
fn parse_shuffle(args: &str, currently_on: bool) -> Option<bool> {
    match args.trim().to_lowercase().as_str() {
        "" => Some(!currently_on),
        "on" | "1" | "yes" | "true" => Some(true),
        "off" | "0" | "no" | "false" => Some(false),
        _ => None,
    }
}

/// Sanitize an error for display to a user: collapse to a single line and cap
/// the length, so a raw multi-line `Display` (which may embed internal detail)
/// doesn't flood a TeamTalk PM. Logs keep the full error.
/// The repeat mode a `mode` argument names, or `None` when it names none.
/// Shuffle is deliberately absent: it is a toggle of its own, so it can be
/// combined with repeat. The usage line must list exactly these spellings.
fn parse_mode(args: &str) -> Option<PlaybackMode> {
    match args.trim() {
        "r" | "repeat" => Some(PlaybackMode::RepeatTrack),
        "rq" | "repeat_queue" => Some(PlaybackMode::RepeatQueue),
        "off" | "o" | "none" => Some(PlaybackMode::Off),
        _ => None,
    }
}

/// What a `sp`/`yt` switch should do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServiceSwitch {
    /// The bot has this service turned off.
    NotEnabled,
    /// Already the active service.
    Already,
    /// Switch to it.
    Switch,
}

/// Decide a service switch. Pure, so the outcome is testable without a
/// TeamTalk client; every branch answers the user, because these are the
/// commands someone discovers which services a bot has with.
fn service_switch(target: Service, active: Service, enabled: bool) -> ServiceSwitch {
    if !enabled {
        ServiceSwitch::NotEnabled
    } else if active == target {
        ServiceSwitch::Already
    } else {
        ServiceSwitch::Switch
    }
}

pub fn user_error(e: impl std::fmt::Display) -> String {
    const MAX: usize = 200;
    let one_line: String = e
        .to_string()
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let trimmed = one_line.trim();
    if trimmed.chars().count() > MAX {
        let head: String = trimmed.chars().take(MAX - 3).collect();
        format!("{head}...")
    } else {
        trimmed.to_string()
    }
}

/// Render a search-results numbered listing. Header and footer are passed in
/// (translated by the caller) so this stays a pure formatter.
pub fn format_search_results(
    tracks: &[crate::track::Track],
    header: &str,
    footer: &str,
) -> String {
    let mut msg = format!("{header}\n");
    for (i, track) in tracks.iter().enumerate() {
        let _ = writeln!(msg, "  {}: {} [{}]",
            i + 1, track.display_name(), track.duration_display());
    }
    msg.push_str(footer);
    msg
}

/// Render the numbered playlist list. `line` renders one playlist (translated
/// by the caller).
pub fn format_library(
    playlists: &[crate::spotify::types::PlaylistEntry],
    header: &str,
    line: impl Fn(&crate::spotify::types::PlaylistEntry) -> String,
    footer: &str,
) -> String {
    let mut msg = format!("{header}\n");
    for (i, playlist) in playlists.iter().enumerate() {
        let _ = writeln!(msg, "  {}: {}", i + 1, line(playlist));
    }
    msg.push_str(footer);
    msg
}

/// What `fav` was asked to do.
#[derive(Debug, PartialEq)]
pub enum FavCommand {
    List,
    Add,
    /// The picks as typed, or None for the whole list.
    Play(Option<String>),
    /// The picks as typed, or None for the playing track.
    Remove(Option<String>),
    Usage,
}

pub fn parse_fav(args: &str) -> FavCommand {
    let args = args.trim();
    let (verb, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let rest = rest.trim();
    let picks = || (!rest.is_empty()).then(|| rest.to_string());
    match verb.to_lowercase().as_str() {
        "" | "list" | "l" if rest.is_empty() => FavCommand::List,
        "add" | "a" if rest.is_empty() => FavCommand::Add,
        "play" | "p" => FavCommand::Play(picks()),
        "remove" | "rm" | "r" | "del" | "delete" => FavCommand::Remove(picks()),
        _ => FavCommand::Usage,
    }
}

/// A favorites list under its heading, numbered the way `fav play` and
/// `fav remove` take the numbers.
pub fn favorites_display(header: &str, tracks: &[crate::track::Track]) -> String {
    let mut out = header.to_string();
    for (i, track) in tracks.iter().enumerate() {
        let _ = write!(
            out,
            "\n  {}. [{}]: {} [{}]",
            i + 1,
            track.service().marker(),
            track.display_name(),
            track.duration_display()
        );
    }
    out
}

/// The service a link belongs to, when it is one of ours.
fn service_of_link(link: &str) -> Option<Service> {
    let link = link.trim();
    if !crate::files::types::is_web_link(link) {
        return None;
    }
    let host = reqwest::Url::parse(link).ok()?.host_str()?.to_lowercase();
    let on = |domain: &str| host == domain || host.strip_suffix(domain).is_some_and(|sub| sub.ends_with('.'));
    if on("youtube.com") || on("youtu.be") {
        Some(Service::YouTube)
    } else if host == "open.spotify.com" {
        Some(Service::Spotify)
    } else {
        None
    }
}

/// The tracks whose service this bot has.
pub fn playable_on(
    tracks: Vec<crate::track::Track>,
    enabled: crate::config::EnabledServices,
) -> Vec<crate::track::Track> {
    tracks.into_iter().filter(|track| enabled.allows(track.service())).collect()
}

/// Shared resources for command dispatch.
pub struct CommandDispatcher {
    pub state: SharedState,
    pub volume: Arc<AtomicU8>,
    pub cmd_tx: UnboundedSender<BotCommand>,
    pub max_volume: u8,
    pub start_time: std::time::Instant,
    pub auth: crate::bot::auth::AdminAuth,
    pub i18n: Arc<I18n>,
    pub favorites: Arc<parking_lot::Mutex<crate::bot::favorites::Favorites>>,
}

impl CommandDispatcher {
    fn send(&self, cmd: BotCommand) {
        if let Err(e) = self.cmd_tx.send(cmd) {
            tracing::error!("Failed to send command: {e}");
        }
    }

    fn reply(&self, client: &Client, user_id: i32, text: &str) {
        send_reply(client, user_id, text);
    }

    /// Reply with a translated message, resolved for the target user's
    /// language (seeded at dispatch). Help and the language-control surface
    /// keep using plain `reply` (always English) per the i18n design.
    fn reply_t(&self, client: &Client, user_id: i32, key: Key, args: &[(&str, String)]) {
        send_reply_t(client, &self.i18n, user_id, key, args);
    }

    /// Whether the caller may use admin-gated commands. Resolves the sender's
    /// TeamTalk user_type from the client cache (lazy; only callers that need
    /// it call this). Falls back to non-admin (0) if the user is not cached.
    fn is_caller_admin(&self, client: &Client, sender_id: i32, username: &str) -> bool {
        let user_type = client
            .get_user(::teamtalk::types::UserId(sender_id))
            .map(|u| u.user_type)
            .unwrap_or(0);
        self.auth.is_admin(username, user_type)
    }

    /// Act on a 1-based pick: a waiting playlist list takes it, otherwise the
    /// search results do.
    fn pick(&self, client: &Client, sender_id: i32, n: usize) {
        let user_name = format!("User#{sender_id}");
        let playlist = self.state.lock().take_library_pick(sender_id, n - 1);
        match playlist {
            Some(Some(uri)) => self.send(BotCommand::SearchAndPlay {
                request: PlayRequest::SpotifyPlaylist(uri),
                user_id: sender_id,
                user_name,
            }),
            Some(None) => self.reply_t(client, sender_id, Key::InvalidPick, &[]),
            None => self.send(BotCommand::SearchPick { user_id: sender_id, pick: n - 1, user_name }),
        }
    }

    /// `fav`: the sender's own list, kept under their username.
    fn favorites_command(&self, client: &Client, sender_id: i32, username: &str, args: &str) {
        use crate::bot::favorites::{parse_picks, Added, PickError, MAX_FAVORITES};

        // The numbers typed, or None after telling the user what was wrong.
        let picked = |text: &str, len: usize| match parse_picks(text, len) {
            Ok(picks) => Some(picks),
            Err(PickError::Malformed) => {
                self.reply_t(client, sender_id, Key::FavUsage, &[]);
                None
            }
            Err(PickError::OutOfRange(got)) => {
                self.reply_t(client, sender_id, Key::FavNoSuchNumber, &[
                    ("got", got.to_string()),
                    ("count", len.to_string()),
                ]);
                None
            }
        };
        let playing = || self.state.lock().current().map(|entry| entry.track.clone());

        match parse_fav(args) {
            FavCommand::Usage => self.reply_t(client, sender_id, Key::FavUsage, &[]),
            FavCommand::List => {
                let tracks = self.favorites.lock().list(username);
                if tracks.is_empty() {
                    self.reply_t(client, sender_id, Key::FavEmpty, &[]);
                } else {
                    let header = self.i18n.tr(sender_id, Key::FavListHeader, &[
                        ("count", tracks.len().to_string()),
                    ]);
                    self.reply(client, sender_id, &favorites_display(&header, &tracks));
                }
            }
            FavCommand::Add => {
                let Some(track) = playing() else {
                    self.reply_t(client, sender_id, Key::NothingPlaying, &[]);
                    return;
                };
                if matches!(&track, crate::track::Track::File(t) if !t.is_lasting()) {
                    self.reply_t(client, sender_id, Key::FavNotLasting, &[]);
                    return;
                }
                let added = self.favorites.lock().add(username, &track);
                let name = ("track", track.display_name());
                match added {
                    Added::New(n) => self.reply_t(client, sender_id, Key::FavAdded, &[
                        ("number", n.to_string()),
                        name,
                    ]),
                    Added::Already(n) => self.reply_t(client, sender_id, Key::FavAlready, &[
                        ("number", n.to_string()),
                        name,
                    ]),
                    Added::Full => self.reply_t(client, sender_id, Key::FavFull, &[
                        ("max", MAX_FAVORITES.to_string()),
                    ]),
                    Added::NotSaved => self.reply_t(client, sender_id, Key::FavNotSaved, &[]),
                }
            }
            FavCommand::Play(picks) => {
                let list = self.favorites.lock().list(username);
                if list.is_empty() {
                    self.reply_t(client, sender_id, Key::FavEmpty, &[]);
                    return;
                }
                let whole_list = picks.is_none();
                let chosen = match picks {
                    None => list,
                    Some(text) => match picked(&text, list.len()) {
                        Some(picks) => picks.iter().map(|n| list[n - 1].clone()).collect(),
                        None => return,
                    },
                };
                let enabled = self.state.lock().enabled_services;
                let tracks = playable_on(chosen, enabled);
                if tracks.is_empty() {
                    self.reply_t(client, sender_id, Key::FavNotPlayable, &[]);
                    return;
                }
                self.send(BotCommand::SearchAndPlay {
                    request: PlayRequest::Tracks { tracks, whole_list },
                    user_id: sender_id,
                    user_name: format!("User#{sender_id}"),
                });
            }
            FavCommand::Remove(None) => {
                let Some(track) = playing() else {
                    self.reply_t(client, sender_id, Key::NothingPlaying, &[]);
                    return;
                };
                let removed = self.favorites.lock().remove_track(username, &track);
                let key = match removed {
                    Ok(true) => Key::FavRemovedOne,
                    Ok(false) => Key::FavNotInList,
                    Err(_) => Key::FavNotSaved,
                };
                self.reply_t(client, sender_id, key, &[("track", track.display_name())]);
            }
            FavCommand::Remove(Some(text)) => {
                let mut favorites = self.favorites.lock();
                let len = favorites.list(username).len();
                if len == 0 {
                    drop(favorites);
                    self.reply_t(client, sender_id, Key::FavEmpty, &[]);
                    return;
                }
                let Some(picks) = picked(&text, len) else { return };
                let removed = favorites.remove(username, &picks);
                drop(favorites);
                match removed.as_deref() {
                    Err(_) => self.reply_t(client, sender_id, Key::FavNotSaved, &[]),
                    Ok([one]) => self.reply_t(client, sender_id, Key::FavRemovedOne, &[
                        ("track", one.display_name()),
                    ]),
                    Ok(many) => self.reply_t(client, sender_id, Key::FavRemovedMany, &[
                        ("count", many.len().to_string()),
                    ]),
                }
            }
        }
    }

    /// `url <link or path>`: Spotify and YouTube links go to their service,
    /// everything else is opened as a file.
    fn url_command(&self, client: &Client, sender_id: i32, args: &str) {
        let user_name = format!("User#{sender_id}");
        let command = match service_of_link(args) {
            Some(service) => {
                if !self.state.lock().enabled_services.allows(service) {
                    self.reply_t(client, sender_id, Key::ServiceNotEnabled, &[("service", service.name().to_string())]);
                    return;
                }
                let request = PlayRequest::ServiceLink { service, link: args.to_string() };
                BotCommand::SearchAndPlay { request, user_id: sender_id, user_name }
            }
            None => BotCommand::OpenUrl { input: args.to_string(), user_id: sender_id, user_name },
        };
        self.send(command);
        self.reply_t(client, sender_id, Key::UrlOpening, &[]);
    }

    /// `files`: the audio files uploaded to the bot's channel, to pick by number.
    fn files_command(&self, client: &Client, sender_id: i32, args: &str) {
        use teamtalk::types::UserRights;
        const SHOWN: usize = 50;
        const ADMIN: u32 = 2;
        let allowed = client.get_my_user_type() & ADMIN != 0
            || client.my_user_rights().has_any(UserRights::DOWNLOAD_FILES);
        if !allowed {
            self.reply_t(client, sender_id, Key::FilesNotAllowed, &[]);
            return;
        }
        let mut files = crate::files::channel::audio_files(client, client.my_channel_id().0);
        if files.is_empty() {
            self.reply_t(client, sender_id, Key::FilesNone, &[]);
            return;
        }
        let query = args.to_lowercase();
        files.retain(|f| f.title.to_lowercase().contains(&query));
        if files.is_empty() {
            self.reply_t(client, sender_id, Key::FilesNoMatch, &[("query", args.to_string())]);
            return;
        }
        let more = files.len().saturating_sub(SHOWN);
        files.truncate(SHOWN);
        let mut out = self.i18n.tr(sender_id, Key::FilesHeader, &[]);
        for (i, file) in files.iter().enumerate() {
            let _ = write!(out, "\n  {}. {}", i + 1, file.title);
        }
        if more > 0 {
            let _ = write!(out, "\n{}", self.i18n.tr(sender_id, Key::FilesMore, &[("count", more.to_string())]));
        }
        let _ = write!(out, "\n{}", self.i18n.tr(sender_id, Key::SearchResultsFooter, &[]));
        self.state.lock().insert_search_results(sender_id, files.into_iter().map(Into::into).collect());
        self.reply(client, sender_id, &out);
    }

    /// Dispatch a text message as a command. Returns true if handled, false to stop the bot.
    pub fn dispatch(&self, client: &Client, text: &str, sender_id: i32, username: &str) -> bool {
        // Resolve and cache the sender's language first: every reply in this
        // dispatch and in the async command processor reads the cache by id.
        self.i18n.seed(sender_id, username);

        let (cmd, args) = match classify_input(text) {
            Input::Empty => return true,
            Input::Cancel => {
                let mut state = self.state.lock();
                let removed_search = state.remove_search_results(sender_id);
                let removed_library = state.remove_library_results(sender_id);
                let removed = removed_search || removed_library;
                drop(state);
                if removed {
                    self.reply_t(client, sender_id, Key::SearchCancelled, &[]);
                }
                return true;
            }
            Input::Number(n) => {
                if n > 0 {
                    self.pick(client, sender_id, n);
                }
                return true;
            }
            Input::Command { name, args } => (name, args),
        };
        let args = args.as_str();

        // Admin gate: gated commands require an admin. A non-admin gets a SILENT
        // no-op (no reply) so the command's existence is never revealed, matching
        // the repo's service-private silent no-op convention. Every other command
        // falls through untouched.
        if crate::bot::auth::is_admin_command(&cmd)
            && !self.is_caller_admin(client, sender_id, username)
        {
            return true;
        }

        tracing::info!("Command from user {sender_id}: {cmd} {args}");

        // Volume and seek use dedicated parsers so their fiddly forms (v50,
        // sf10, and rejecting "sblah") stay unit-testable.
        if let Some(vol) = parse_volume(&cmd, args) {
            match vol {
                VolumeParse::Set(v) => {
                    if v > self.max_volume as u16 {
                        self.reply_t(client, sender_id, Key::VolumeRange, &[
                            ("max", self.max_volume.to_string()),
                            ("got", v.to_string()),
                        ]);
                    } else {
                        let capped = (v as u8).min(self.max_volume);
                        self.volume.store(capped, Ordering::Relaxed);
                        self.send(BotCommand::SetVolume { percent: capped, user_id: sender_id });
                        self.reply_t(client, sender_id, Key::VolumeSet, &[
                            ("percent", capped.to_string()),
                        ]);
                    }
                }
                VolumeParse::Show => {
                    let vol = self.volume.load(Ordering::Relaxed);
                    self.reply_t(client, sender_id, Key::VolumeShow, &[
                        ("percent", vol.to_string()),
                        ("max", self.max_volume.to_string()),
                    ]);
                }
            }
            return true;
        }
        let seek = parse_seek(&cmd, args);
        if (seek.is_some() || matches!(cmd.as_str(), "seek" | "replay" | "rp")) && self.state.lock().is_live() {
            self.reply_t(client, sender_id, Key::SeekLive, &[]);
            return true;
        }
        if let Some(seek) = seek {
            match seek {
                SeekParse::Seconds(secs) => {
                    self.send(BotCommand::Seek { offset_ms: seek_offset_ms(secs), user_id: sender_id });
                    let key = if secs >= 0 { Key::SeekForward } else { Key::SeekBackward };
                    self.reply_t(client, sender_id, key, &[
                        ("seconds", seek_reply_seconds(secs)),
                    ]);
                }
                SeekParse::Usage => {
                    self.reply_t(client, sender_id, Key::SeekUsage, &[]);
                }
            }
            return true;
        }

        match cmd.as_str() {
            // -- Playback --
            "p" | "play" => {
                if !args.is_empty() {
                    self.send(BotCommand::SearchAndPlay {
                        request: PlayRequest::Query(args.to_string()),
                        user_id: sender_id,
                        user_name: format!("User#{sender_id}"),
                    });
                    self.reply_t(client, sender_id, Key::Searching, &[]);
                } else {
                    let status = self.state.lock().status;
                    match status {
                        PlaybackStatus::Loading => {
                            self.reply_t(client, sender_id, Key::LoadingTrack, &[]);
                        }
                        // No reply either way: the music stopping or starting
                        // says it faster than a message can, and every other
                        // reply the bot sends carries something the audio does
                        // not. The branches below speak because nothing audible
                        // happens in them.
                        PlaybackStatus::Paused => {
                            self.send(BotCommand::Play { user_id: sender_id });
                        }
                        PlaybackStatus::Playing => {
                            self.send(BotCommand::Pause { user_id: sender_id });
                        }
                        PlaybackStatus::Idle => {
                            self.reply_t(client, sender_id, Key::NothingToPlay, &[]);
                        }
                    }
                }
            }
            "seek" => match parse_seek_to(args) {
                Some(SeekTo::Seconds(secs)) => {
                    self.send(BotCommand::SeekTo {
                        position_ms: secs.saturating_mul(1000),
                        user_id: sender_id,
                    });
                }
                _ => self.reply_t(client, sender_id, Key::SeekUsage, &[]),
            },
            "s" | "stop" => {
                self.send(BotCommand::Stop { user_id: sender_id });
            }
            "n" | "next" => {
                self.send(BotCommand::Next { user_id: sender_id, after_track: None, failed: false });
            }
            "o" | "prev" => {
                self.send(BotCommand::Prev { user_id: sender_id });
            }
            // Restart the current track from the start. Reuses Seek: a large
            // negative offset clamps to position 0 (works for both services).
            "replay" | "rp" => {
                self.send(BotCommand::Seek { offset_ms: -86_400_000, user_id: sender_id });
                self.reply_t(client, sender_id, Key::RestartingTrack, &[]);
            }
            "fav" | "favorite" | "favorites" => {
                self.favorites_command(client, sender_id, username, args);
            }
            "liked" => {
                self.send(BotCommand::SearchAndPlay {
                    request: PlayRequest::Liked,
                    user_id: sender_id,
                    user_name: format!("User#{sender_id}"),
                });
                self.reply_t(client, sender_id, Key::LoadingLiked, &[]);
            }
            // Spotify-only: list the account's playlists to pick one by number.
            "library" | "lib" => {
                if self.state.lock().active_service == Service::Spotify {
                    self.send(BotCommand::Library {
                        query: args.to_string(),
                        user_id: sender_id,
                        user_name: format!("User#{sender_id}"),
                    });
                    self.reply_t(client, sender_id, Key::LoadingLibrary, &[]);
                }
            }

            // -- Info --
            "c" | "current" => {
                let state = self.state.lock();
                if let Some(entry) = state.current() {
                    let pos_secs = state.position_ms / 1000;
                    let pos = format!("{}:{:02}", pos_secs / 60, pos_secs % 60);
                    let (idx, total) = state.queue.position();
                    let args = [
                        ("track", entry.track.display_name()),
                        ("index", idx.to_string()),
                        ("total", total.to_string()),
                        ("position", pos),
                        ("duration", entry.track.duration_display()),
                        ("modes", state.mode_display()),
                    ];
                    drop(state);
                    self.reply_t(client, sender_id, Key::CurrentTrack, &args);
                } else {
                    drop(state);
                    self.reply_t(client, sender_id, Key::NothingPlaying, &[]);
                }
            }

            // -- Queue --
            "queue" => {
                if args.starts_with("clear") {
                    self.send(BotCommand::QueueClear { user_id: sender_id });
                    self.reply_t(client, sender_id, Key::QueueCleared, &[]);
                } else if let Some(rest) = args.strip_prefix("rm") {
                    let rest = rest.trim();
                    if let Ok(n) = rest.parse::<usize>() {
                        if n == 0 {
                            self.reply_t(client, sender_id, Key::IndexStartsAtOne, &[]);
                        } else {
                            // `n` is the number shown by `queue`: 1 is the next
                            // track up, and the playing track has no number.
                            // The uri travels with the index: the removal runs
                            // later on the command processor, and if the queue
                            // shifted in between the handler must delete the
                            // track this reply names, not whatever slid into
                            // position n.
                            let state = self.state.lock();
                            let found = state
                                .upcoming()
                                .nth(n - 1)
                                .map(|e| (e.track.display_name(), e.track.uri().to_string()));
                            drop(state);
                            match found {
                                Some((name, expected_uri)) => {
                                    self.send(BotCommand::QueueRemove {
                                        index: n,
                                        expected_uri,
                                        user_id: sender_id,
                                    });
                                    self.reply_t(client, sender_id, Key::Removed, &[("name", name)]);
                                }
                                None => self.reply_t(client, sender_id, Key::NoTrackAtPosition, &[
                                    ("position", n.to_string()),
                                ]),
                            }
                        }
                    } else {
                        self.reply_t(client, sender_id, Key::QueueRmUsage, &[]);
                    }
                } else {
                    let state = self.state.lock();
                    let display = state.queue_display();
                    drop(state);
                    self.reply(client, sender_id, &display);
                }
            }

            // -- Modes --
            "mode" => match parse_mode(args) {
                Some(mode) => {
                    let key = match mode {
                        PlaybackMode::RepeatTrack => Key::ModeRepeatTrack,
                        PlaybackMode::RepeatQueue => Key::ModeRepeatQueue,
                        PlaybackMode::Off => Key::ModeOff,
                    };
                    self.send(BotCommand::SetMode { mode, user_id: sender_id });
                    self.reply_t(client, sender_id, key, &[]);
                }
                None => {
                    let state = self.state.lock();
                    let display = state.mode_display();
                    drop(state);
                    self.reply_t(client, sender_id, Key::ModeUsage, &[("modes", display)]);
                }
            },

            "shuffle" => {
                // A toggle of its own rather than a mode, so it can be combined
                // with repeat.
                let currently_on = self.state.lock().shuffle;
                let Some(enable) = parse_shuffle(args, currently_on) else {
                    self.reply_t(client, sender_id, Key::ShuffleUsage, &[]);
                    return true;
                };
                self.send(BotCommand::SetShuffle { enable, user_id: sender_id });
                let key = if enable { Key::ShuffleOn } else { Key::ShuffleOff };
                self.reply_t(client, sender_id, key, &[]);
            }

            // (volume and seek are handled before this match via parse_volume /
            // parse_seek so their fiddly forms stay unit-testable.)

            // -- Search --
            "search" => {
                if !args.is_empty() {
                    self.send(BotCommand::SearchOnly {
                        query: args.to_string(),
                        user_id: sender_id,
                    });
                    self.reply_t(client, sender_id, Key::Searching, &[]);
                } else {
                    // Re-display active search results if available
                    let header = self.i18n.tr(sender_id, Key::SearchResultsHeader, &[]);
                    let footer = self.i18n.tr(sender_id, Key::SearchResultsFooter, &[]);
                    let msg = self.state.lock()
                        .get_search_results(sender_id)
                        .map(|results| format_search_results(&results, &header, &footer));
                    match msg {
                        Some(m) => self.reply(client, sender_id, &m),
                        None => self.reply_t(client, sender_id, Key::SearchUsage, &[]),
                    }
                }
            }
            "pick" => {
                let trimmed = args.trim();
                if trimmed.is_empty() {
                    self.reply_t(client, sender_id, Key::PickUsage, &[]);
                } else if let Ok(n) = trimmed.parse::<usize>() {
                    if n > 0 {
                        self.pick(client, sender_id, n);
                    } else {
                        self.reply_t(client, sender_id, Key::PickTooLow, &[]);
                    }
                } else {
                    self.reply_t(client, sender_id, Key::PickUsage, &[]);
                }
            }

            // -- Radio / autoplay (both services) --
            "radio" => {
                let arg = args.trim().to_lowercase();
                if arg.starts_with("on") {
                    if self.state.lock().radio_enabled {
                        self.reply_t(client, sender_id, Key::RadioAlreadyOn, &[]);
                    } else {
                        self.send(BotCommand::RadioToggle { enable: true, user_id: sender_id });
                        self.reply_t(client, sender_id, Key::RadioEnabled, &[]);
                    }
                } else if arg.starts_with("off") {
                    if !self.state.lock().radio_enabled {
                        self.reply_t(client, sender_id, Key::RadioAlreadyOff, &[]);
                    } else {
                        self.send(BotCommand::RadioToggle { enable: false, user_id: sender_id });
                        self.reply_t(client, sender_id, Key::RadioDisabled, &[]);
                    }
                } else {
                    let key = if self.state.lock().radio_enabled {
                        Key::RadioStatusOn
                    } else {
                        Key::RadioStatusOff
                    };
                    self.reply_t(client, sender_id, key, &[]);
                }
            }

            // -- Link --
            "url" if !args.is_empty() => self.url_command(client, sender_id, args),
            "files" => self.files_command(client, sender_id, args),
            "link" | "url" => {
                let url = self.state.lock().current().map(|e| e.track.web_url());
                match url {
                    Some(u) => self.reply(client, sender_id, &u),
                    None => self.reply_t(client, sender_id, Key::NothingPlaying, &[]),
                }
            }

            // -- Service switching --
            // One body for both switches: the command names the service. A
            // refused switch is spoken, not silent — these are the commands a
            // user finds out which services exist with, so staying quiet would
            // leave a disabled service indistinguishable from a broken command.
            "sp" | "spotify" | "yt" | "youtube" => {
                // The arm patterns are exactly the spellings `parse` accepts.
                let Some(target) = Service::parse(&cmd) else { return true };
                let (active, enabled) = {
                    let s = self.state.lock();
                    (s.active_service, s.enabled_services.allows(target))
                };
                let name = target.name().to_string();
                match service_switch(target, active, enabled) {
                    ServiceSwitch::NotEnabled => {
                        self.reply_t(client, sender_id, Key::ServiceNotEnabled, &[("service", name)]);
                    }
                    ServiceSwitch::Already => {
                        self.reply_t(client, sender_id, Key::AlreadyOnService, &[("service", name)]);
                    }
                    ServiceSwitch::Switch => {
                        self.send(BotCommand::SetService { service: target, user_id: sender_id });
                        self.reply_t(client, sender_id, Key::SwitchedService, &[("service", name)]);
                    }
                }
            }

            // -- Bot management --
            "jc" => {
                if !args.is_empty() {
                    self.send(BotCommand::JoinChannel { path: args.to_string(), user_id: sender_id });
                }
            }
            "cn" => {
                if !args.is_empty() {
                    self.send(BotCommand::ChangeNick { name: args.to_string(), user_id: sender_id });
                    self.reply_t(client, sender_id, Key::Nickname, &[
                        ("name", args.to_string()),
                    ]);
                }
            }
            "gender" => {
                let g = args.trim().to_lowercase();
                if crate::config::is_valid_gender(&g) {
                    self.send(BotCommand::SetGender { gender: g.clone(), user_id: sender_id });
                    self.reply_t(client, sender_id, Key::GenderSet, &[("gender", g)]);
                } else {
                    self.reply_t(client, sender_id, Key::GenderUsage, &[]);
                }
            }
            "info" | "about" => {
                // Which services this bot offers, so an admin can see at a
                // glance why /sp or /yt refuses without reading the config.
                let services = self.state.lock().enabled_services.display();
                self.reply_t(client, sender_id, Key::Info, &[
                    ("version", env!("CARGO_PKG_VERSION").to_string()),
                    ("services", services.to_string()),
                ]);
            }

            // -- Language --
            // The language-control surface deliberately replies in English
            // (except the lang_set confirmation, which renders in the newly
            // picked language): it is the recovery hatch for anyone stuck in
            // a language they cannot read.
            "lang" => {
                let code = args.trim().to_lowercase();
                if code.is_empty() {
                    let listing = self
                        .i18n
                        .available()
                        .into_iter()
                        .map(|(code, name)| format!("  {code} - {name}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let current = self.i18n.lang_of(sender_id);
                    self.reply(client, sender_id, &format!(
                        "Available languages:\n{listing}\nYour language: {current}\n\
                         Use: lang <code>, or lang clear to follow the server default"
                    ));
                } else if code == "clear" {
                    // Remove the personal pick from the prefs list: the user
                    // follows the server default again (and future glang changes).
                    self.i18n.clear_pref(sender_id, username);
                    self.reply(client, sender_id, &format!(
                        "Language preference cleared. You now follow the server default ({})",
                        self.i18n.default_language()
                    ));
                } else if self.i18n.is_available(&code) {
                    self.i18n.set_pref(sender_id, username, &code);
                    let name = self.i18n.language_name(&code);
                    // Confirm in the just-picked language.
                    let msg = self.i18n.tr_in(&code, Key::LangSet, &[("language", name)]);
                    self.reply(client, sender_id, &msg);
                } else {
                    let codes = self
                        .i18n
                        .available()
                        .into_iter()
                        .map(|(code, _)| code)
                        .collect::<Vec<_>>()
                        .join(", ");
                    self.reply(client, sender_id, &format!(
                        "Unknown language: {code}. Available: {codes}"
                    ));
                }
            }
            // Admin-only (gated above via ADMIN_COMMANDS): set the server
            // default language. Personal picks are not touched.
            "glang" => {
                let code = args.trim().to_lowercase();
                if code.is_empty() {
                    self.reply(client, sender_id, &format!(
                        "Default language: {}\nUse: glang <code>",
                        self.i18n.default_language()
                    ));
                } else if self.i18n.is_available(&code) {
                    self.send(BotCommand::SetDefaultLanguage {
                        code,
                        user_id: sender_id,
                    });
                } else {
                    let codes = self
                        .i18n
                        .available()
                        .into_iter()
                        .map(|(code, _)| code)
                        .collect::<Vec<_>>()
                        .join(", ");
                    self.reply(client, sender_id, &format!(
                        "Unknown language: {code}. Available: {codes}"
                    ));
                }
            }
            "stats" => {
                let uptime = self.start_time.elapsed();
                let hours = uptime.as_secs() / 3600;
                let mins = (uptime.as_secs() % 3600) / 60;
                let state = self.state.lock();
                let tracks = state.tracks_played;
                let queue_len = state.upcoming_len();
                let vol = self.volume.load(Ordering::Relaxed);
                drop(state);
                let uptime_str = if hours > 0 {
                    format!("{hours}h {mins}m")
                } else {
                    format!("{mins}m")
                };
                self.reply_t(client, sender_id, Key::Stats, &[
                    ("uptime", uptime_str),
                    ("tracks", tracks.to_string()),
                    ("queue", queue_len.to_string()),
                    ("volume", vol.to_string()),
                ]);
            }
            "q" | "quit" => {
                self.send(BotCommand::Quit { user_id: sender_id });
                return false;
            }
            "rs" | "restart" => {
                self.send(BotCommand::Restart { user_id: sender_id });
                return false;
            }
            "h" | "help" => {
                let active = self.state.lock().active_service;
                let is_admin = self.is_caller_admin(client, sender_id, username);
                if args.is_empty() {
                    let text = help_text(&self.i18n, sender_id, active, is_admin);
                    self.reply(client, sender_id, &text);
                } else {
                    let topic = args.trim().to_lowercase();
                    // Hide gated topics from non-admins: fall to "Unknown command".
                    if !is_admin
                        && matches!(topic.as_str(), "q" | "quit" | "rs" | "restart" | "jc" | "glang")
                    {
                        self.reply_t(client, sender_id, Key::HelpUnknown, &[]);
                        return true;
                    }
                    let key = match topic.as_str() {
                        "p" | "play" => Key::HelpPlay,
                        "s" | "stop" => Key::HelpStop,
                        "n" | "next" => Key::HelpNext,
                        "o" | "prev" => Key::HelpPrev,
                        "replay" | "rp" => Key::HelpReplay,
                        "c" | "current" => Key::HelpCurrent,
                        "queue" => Key::HelpQueue,
                        "mode" => Key::HelpMode,
                        "shuffle" => Key::HelpShuffle,
                        "v" | "volume" => Key::HelpVolume,
                        "sf" | "sb" | "seek" => Key::HelpSeek,
                        "search" => Key::HelpSearch,
                        // Autoplay works on both services now, so the topic
                        // is no longer hidden from YouTube users.
                        "radio" => Key::HelpRadio,
                        "liked" => Key::HelpLiked,
                        "fav" | "favorite" | "favorites" => Key::HelpFav,
                        "link" => Key::HelpLink,
                        "url" => Key::HelpUrl,
                        "files" => Key::HelpFiles,
                        "stats" => Key::HelpStats,
                        "jc" => Key::HelpJc,
                        "lang" => Key::HelpLang,
                        "glang" => Key::HelpGlang,
                        "cn" => Key::HelpCn,
                        "gender" => Key::HelpGender,
                        "sp" | "spotify" | "yt" | "youtube" => Key::HelpService,
                        "rs" | "restart" => Key::HelpRestart,
                        "q" | "quit" => Key::HelpQuit,
                        _ => Key::HelpUnknown,
                    };
                    let detail = self.i18n.tr(sender_id, key, &[]);
                    self.reply(client, sender_id, &detail);
                }
            }

            _ => {}
        }

        true
    }
}

/// Build help text for the currently active service, in the caller's language.
fn help_text(i18n: &I18n, user_id: i32, active: Service, is_admin: bool) -> String {
    let mut out = i18n.tr(user_id, Key::HelpOverviewPlayback, &[]);
    out.push('\n');
    out.push_str(&i18n.tr(user_id, Key::HelpOverviewSpotify, &[]));
    out.push('\n');
    // Spotify-only commands stay out of another service's help.
    if active == Service::Spotify {
        out.push_str(&i18n.tr(user_id, Key::HelpOverviewLibrary, &[]));
        out.push('\n');
    }
    out.push_str(&i18n.tr(user_id, Key::HelpOverviewRest, &[]));
    if is_admin {
        out.push('\n');
        out.push_str(&i18n.tr(user_id, Key::HelpOverviewAdmin, &[]));
    }
    out.push('\n');
    out.push_str(&i18n.tr(user_id, Key::HelpOverviewFooter, &[
        ("service", active.name().to_string()),
    ]));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    fn cmd(name: &str, args: &str) -> Input {
        Input::Command { name: name.to_string(), args: args.to_string() }
    }

    fn yt(id: &str, name: &str, secs: u32) -> crate::track::Track {
        crate::track::Track::YouTube(crate::youtube::types::YouTubeTrack {
            id: id.to_string(),
            name: name.to_string(),
            artists: vec!["Artist".to_string()],
            album: String::new(),
            duration_ms: secs * 1000,
        })
    }

    #[rstest]
    #[case("https://www.youtube.com/watch?v=abc", Some(Service::YouTube))]
    #[case("https://music.youtube.com/watch?v=abc", Some(Service::YouTube))]
    #[case("https://youtu.be/abc?t=10", Some(Service::YouTube))]
    #[case("https://open.spotify.com/track/abc", Some(Service::Spotify))]
    #[case("https://notyoutube.com/a.mp3", None)]
    #[case("https://example.com/youtube.com/a.mp3", None)]
    #[case("C:\\youtube.com\\a.mp3", None)]
    fn url_hands_service_links_to_their_service(#[case] link: &str, #[case] service: Option<Service>) {
        assert_eq!(service_of_link(link), service);
    }

    #[rstest]
    #[case("", FavCommand::List)]
    #[case("  ", FavCommand::List)]
    #[case("list", FavCommand::List)]
    #[case("add", FavCommand::Add)]
    #[case("a", FavCommand::Add)]
    #[case("ADD", FavCommand::Add)]
    #[case("play", FavCommand::Play(None))]
    #[case("p", FavCommand::Play(None))]
    #[case("play 1,2,3,5,7", FavCommand::Play(Some("1,2,3,5,7".into())))]
    #[case("p  2:5 ", FavCommand::Play(Some("2:5".into())))]
    #[case("play 1, 3", FavCommand::Play(Some("1, 3".into())))]
    #[case("remove", FavCommand::Remove(None))]
    #[case("r", FavCommand::Remove(None))]
    #[case("r 3", FavCommand::Remove(Some("3".into())))]
    #[case("rm 3", FavCommand::Remove(Some("3".into())))]
    #[case("remove 1:4", FavCommand::Remove(Some("1:4".into())))]
    #[case("add something", FavCommand::Usage)]
    #[case("list 2", FavCommand::Usage)]
    #[case("1,2", FavCommand::Usage)]
    #[case("shuffle", FavCommand::Usage)]
    fn fav_subcommands(#[case] args: &str, #[case] expected: FavCommand) {
        assert_eq!(parse_fav(args), expected);
    }

    #[test]
    fn the_favorites_list_numbers_each_track_from_one() {
        let shown = favorites_display("Your favorites (2):", &[yt("a", "One", 65), yt("b", "Two", 600)]);
        assert_eq!(
            shown,
            "Your favorites (2):\n  1. [YT]: Artist - One [1:05]\n  2. [YT]: Artist - Two [10:00]"
        );
    }

    #[test]
    fn favorites_from_a_service_the_bot_lacks_are_left_out() {
        use crate::config::EnabledServices;
        let sp = crate::track::Track::Spotify(crate::spotify::types::SpotifyTrack {
            id: "s".into(),
            name: "Song".into(),
            artists: vec!["A".into()],
            album: String::new(),
            duration_ms: 1000,
            uri: "spotify:track:s".into(),
        });
        let both = vec![sp, yt("y", "Video", 10)];
        let ids = |enabled| -> Vec<String> {
            playable_on(both.clone(), enabled).iter().map(|t| t.id().to_string()).collect()
        };
        assert_eq!(ids(EnabledServices { spotify: true, youtube: true }), ["s", "y"]);
        assert_eq!(ids(EnabledServices { spotify: false, youtube: true }), ["y"]);
        assert_eq!(ids(EnabledServices { spotify: true, youtube: false }), ["s"]);
    }

    #[test]
    fn numbered_favorites_are_explicit_and_the_whole_list_is_a_collection() {
        let tracks = vec![yt("a", "One", 1), yt("b", "Two", 1)];
        assert!(PlayRequest::Tracks { tracks: tracks.clone(), whole_list: false }.is_explicit_picks());
        assert!(!PlayRequest::Tracks { tracks, whole_list: true }.is_explicit_picks());
        assert!(!PlayRequest::Liked.is_explicit_picks());
        assert!(!PlayRequest::Query("x".into()).is_explicit_picks());
    }

    #[test]
    fn help_lists_fav_and_keeps_liked_apart() {
        let i18n = test_i18n("en");
        let help = help_text(&i18n, 0, Service::YouTube, false);
        assert!(help.contains("\n  fav "), "{help}");
        assert!(!help.contains("also: fav"), "{help}");
        let topic = i18n.tr(0, Key::HelpFav, &[]);
        assert!(topic.contains("fav play 2:6") && topic.contains("fav remove"), "{topic}");
        assert!(!i18n.tr(0, Key::HelpLiked, &[]).contains("fav"));
    }

    #[rstest]
    #[case("es")]
    #[case("pt")]
    #[case("ru")]
    #[case("id")]
    fn every_language_has_the_favorites_strings(#[case] lang: &str) {
        let en = test_i18n("en");
        let other = test_i18n(lang);
        for key in [
            Key::FavEmpty,
            Key::FavListHeader,
            Key::FavAdded,
            Key::FavAlready,
            Key::FavFull,
            Key::FavRemovedOne,
            Key::FavRemovedMany,
            Key::FavNotInList,
            Key::FavNoSuchNumber,
            Key::FavUsage,
            Key::FavNotPlayable,
            Key::FavNotSaved,
            Key::HelpFav,
        ] {
            assert_ne!(other.tr(0, key, &[]), en.tr(0, key, &[]), "{lang} {key:?}");
        }
    }

    #[test]
    fn help_lists_radio_and_liked_on_both_services() {
        let i18n = test_i18n("en");
        for service in [Service::Spotify, Service::YouTube] {
            let help = help_text(&i18n, 0, service, false);
            assert!(help.contains("radio [on|off]") && help.contains("liked"), "{service:?}");
        }
    }

    #[test]
    fn a_library_pick_resolves_on_spotify_after_a_switch() {
        let pick = PlayRequest::SpotifyPlaylist("spotify:playlist:a".into());
        assert_eq!(pick.service(Service::YouTube), Service::Spotify);
        assert_eq!(PlayRequest::Query("x".into()).service(Service::YouTube), Service::YouTube);
        assert_eq!(PlayRequest::Liked.service(Service::YouTube), Service::YouTube);
    }

    #[test]
    fn help_lists_library_only_on_spotify() {
        let i18n = test_i18n("en");
        assert!(help_text(&i18n, 0, Service::Spotify, false).contains("library"));
        assert!(!help_text(&i18n, 0, Service::YouTube, false).contains("library"));
    }

    // -- mode --

    #[test]
    fn mode_accepts_its_spellings_and_rejects_shuffle() {
        assert!(matches!(parse_mode("r"), Some(PlaybackMode::RepeatTrack)));
        assert!(matches!(parse_mode("repeat"), Some(PlaybackMode::RepeatTrack)));
        assert!(matches!(parse_mode("rq"), Some(PlaybackMode::RepeatQueue)));
        assert!(matches!(parse_mode("repeat_queue"), Some(PlaybackMode::RepeatQueue)));
        assert!(matches!(parse_mode(" off "), Some(PlaybackMode::Off)));
        assert!(matches!(parse_mode("o"), Some(PlaybackMode::Off)));
        assert!(matches!(parse_mode("none"), Some(PlaybackMode::Off)));
        assert!(parse_mode("s").is_none(), "shuffle is a command of its own");
        assert!(parse_mode("").is_none());
    }

    #[test]
    fn the_mode_usage_line_advertises_only_spellings_mode_accepts() {
        // The usage line offered `s`, which the parser never took, so the one
        // reply that is supposed to teach the command taught it wrong.
        let i18n = test_i18n("en");
        let usage = i18n.tr(0, Key::ModeUsage, &[("modes", String::new())]);
        let listed = usage
            .split_once('[')
            .and_then(|(_, rest)| rest.split_once(']'))
            .map(|(inside, _)| inside)
            .expect("the usage line lists the modes in brackets");
        for spelling in listed.split('|') {
            assert!(
                parse_mode(spelling).is_some(),
                "usage advertises {spelling:?}, which mode does not accept"
            );
        }
    }

    // -- service switching --

    #[rstest]
    // A service the bot has turned off is named as such, whichever it is, and
    // being "already there" does not override that.
    #[case(Service::Spotify, Service::YouTube, false, ServiceSwitch::NotEnabled)]
    #[case(Service::YouTube, Service::Spotify, false, ServiceSwitch::NotEnabled)]
    #[case(Service::Spotify, Service::Spotify, false, ServiceSwitch::NotEnabled)]
    // Already the active one.
    #[case(Service::Spotify, Service::Spotify, true, ServiceSwitch::Already)]
    #[case(Service::YouTube, Service::YouTube, true, ServiceSwitch::Already)]
    // The switch itself, both directions.
    #[case(Service::Spotify, Service::YouTube, true, ServiceSwitch::Switch)]
    #[case(Service::YouTube, Service::Spotify, true, ServiceSwitch::Switch)]
    fn a_switch_is_refused_noted_or_made(
        #[case] target: Service,
        #[case] active: Service,
        #[case] enabled: bool,
        #[case] expected: ServiceSwitch,
    ) {
        assert_eq!(service_switch(target, active, enabled), expected);
    }

    #[test]
    fn both_spellings_of_each_switch_command_name_their_service() {
        // One arm serves all four commands by reading the service back out of
        // the command word, so these spellings must keep resolving.
        for c in ["sp", "spotify"] {
            assert_eq!(Service::parse(c), Some(Service::Spotify), "{c}");
        }
        for c in ["yt", "youtube"] {
            assert_eq!(Service::parse(c), Some(Service::YouTube), "{c}");
        }
    }

    #[test]
    fn the_library_lists_playlists_numbered_from_one() {
        use crate::spotify::types::PlaylistEntry;
        let playlists = vec![
            PlaylistEntry { uri: "spotify:playlist:a".into(), name: "Road".into(), tracks: 12 },
            PlaylistEntry { uri: "spotify:playlist:b".into(), name: "Sleep".into(), tracks: 3 },
        ];
        let text = format_library(
            &playlists,
            "Your playlists:",
            |p| format!("{} ({})", p.name, p.tracks),
            "Type a number",
        );
        assert_eq!(text, "Your playlists:\n  1: Road (12)\n  2: Sleep (3)\nType a number");
    }

    // -- help_text admin gating --

    /// An i18n runtime over the embedded catalogs, in a scratch config dir.
    fn test_i18n(lang: &str) -> I18n {
        let dir = std::env::temp_dir().join(format!(
            "ttspotify_help_{}_{lang}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&dir);
        I18n::load(&dir, lang)
    }

    #[rstest]
    #[case("en")]
    #[case("es")]
    #[case("pt")]
    #[case("ru")]
    #[case("id")]
    fn every_language_has_its_own_help(#[case] lang: &str) {
        // A missing key falls back to English, so identical output means the
        // translation is absent rather than merely similar.
        let i18n = test_i18n(lang);
        let english = help_text(&test_i18n("en"), 0, Service::Spotify, true);
        let translated = help_text(&i18n, 0, Service::Spotify, true);
        assert!(!translated.is_empty());
        if lang == "en" {
            assert_eq!(translated, english);
        } else {
            assert_ne!(translated, english, "{lang} help is falling back to English");
        }
        // Command names stay in English in every language: they are typed.
        assert!(translated.contains("queue rm"), "{lang}: command names must survive translation");
        assert!(translated.contains("shuffle"), "{lang}: shuffle must be listed");
    }

    #[rstest]
    #[case("en")]
    #[case("es")]
    #[case("pt")]
    #[case("ru")]
    #[case("id")]
    fn every_language_has_per_topic_help(#[case] lang: &str) {
        let i18n = test_i18n(lang);
        let english = test_i18n("en");
        for key in [Key::HelpQueue, Key::HelpMode, Key::HelpShuffle, Key::HelpPrev, Key::HelpRadio] {
            let text = i18n.tr(0, key, &[]);
            assert!(!text.is_empty(), "{lang}: {key:?} is empty");
            // The catalogs store one line per entry with \n escapes; if those
            // survive to the user the help arrives as one unreadable line.
            assert!(text.contains('\n'), "{lang}: {key:?} has no line breaks: {text}");
            assert!(!text.contains("\\n"), "{lang}: {key:?} has unescaped \\n: {text}");
            if lang != "en" {
                assert_ne!(
                    text,
                    english.tr(0, key, &[]),
                    "{lang}: {key:?} is falling back to English"
                );
            }
        }
    }

    #[test]
    fn help_hides_admin_commands_from_non_admins() {
        let i18n = test_i18n("en");
        // Admins see the gated jc/rs/q lines.
        let admin = help_text(&i18n, 0, Service::Spotify, true);
        assert!(admin.contains("jc <path>"), "admin help should list jc");
        assert!(admin.contains("Join channel"), "admin help should list jc");
        assert!(admin.contains("Restart\n"), "admin help should list rs/Restart");
        assert!(admin.contains("Quit"), "admin help should list q/Quit");
        assert!(admin.contains("glang"), "admin help should list glang");

        // Non-admins must not even see that those commands exist.
        let plain = help_text(&i18n, 0, Service::Spotify, false);
        assert!(!plain.contains("jc <path>"), "non-admin help must hide jc");
        assert!(!plain.contains("Join channel"), "non-admin help must hide jc");
        assert!(!plain.contains("Restart\n"), "non-admin help must hide rs");
        assert!(!plain.contains("Quit"), "non-admin help must hide q");
        assert!(!plain.contains("glang"), "non-admin help must hide glang");

        // Non-gated Bot lines stay visible for everyone.
        assert!(plain.contains("Change nickname"), "cn stays visible");
        assert!(plain.contains("Bot info"), "info stays visible");
        assert!(plain.contains("lang "), "lang stays visible for everyone");
    }

    // -- classify_input --

    #[test]
    fn classify_empty_and_whitespace() {
        assert_eq!(classify_input(""), Input::Empty);
        assert_eq!(classify_input("   "), Input::Empty);
    }

    #[test]
    fn classify_strips_slash_and_bang_prefix() {
        assert_eq!(classify_input("/next"), cmd("next", ""));
        assert_eq!(classify_input("!p photograph"), cmd("p", "photograph"));
    }

    #[test]
    fn classify_cancel_words_case_insensitive() {
        for w in ["a", "cancel", "abort", "exit", "CANCEL", "Exit"] {
            assert_eq!(classify_input(w), Input::Cancel, "{w}");
        }
    }

    #[test]
    fn classify_bare_number_is_pick() {
        assert_eq!(classify_input("3"), Input::Number(3));
        assert_eq!(classify_input("0"), Input::Number(0));
    }

    #[test]
    fn classify_lowercases_command_but_preserves_args() {
        assert_eq!(classify_input("PLAY Hello World"), cmd("play", "Hello World"));
        assert_eq!(classify_input("Search Photograph"), cmd("search", "Photograph"));
    }

    #[test]
    fn classify_command_without_args() {
        assert_eq!(classify_input("stop"), cmd("stop", ""));
    }

    // -- parse_volume --

    #[test]
    fn volume_forms() {
        assert_eq!(parse_volume("v", ""), Some(VolumeParse::Show));
        assert_eq!(parse_volume("volume", ""), Some(VolumeParse::Show));
        assert_eq!(parse_volume("v", "50"), Some(VolumeParse::Set(50)));
        assert_eq!(parse_volume("v50", ""), Some(VolumeParse::Set(50)));
        assert_eq!(parse_volume("volume", "30"), Some(VolumeParse::Set(30)));
        // Above-range still parses as Set; caller enforces the cap.
        assert_eq!(parse_volume("v101", ""), Some(VolumeParse::Set(101)));
        // Not a volume command.
        assert_eq!(parse_volume("view", ""), None);
        assert_eq!(parse_volume("next", ""), None);
    }

    // -- parse_seek --

    #[test]
    fn seek_to_takes_a_position_in_seconds() {
        assert_eq!(parse_seek_to("600"), Some(SeekTo::Seconds(600)));
        assert_eq!(parse_seek_to(" 45 "), Some(SeekTo::Seconds(45)));
        assert_eq!(parse_seek_to("0"), Some(SeekTo::Seconds(0)));
    }

    #[test]
    fn seek_to_rejects_anything_that_is_not_seconds() {
        // No mm:ss: one way of saying it, and "2:30" would otherwise be read
        // as 2 seconds by a lenient parser.
        assert_eq!(parse_seek_to("2:30"), Some(SeekTo::Usage));
        assert_eq!(parse_seek_to("later"), Some(SeekTo::Usage));
        assert_eq!(parse_seek_to("-5"), Some(SeekTo::Usage));
        assert_eq!(parse_seek_to(""), Some(SeekTo::Usage));
    }

    #[test]
    fn seek_forms() {
        assert_eq!(parse_seek("sf", ""), Some(SeekParse::Seconds(10)));
        assert_eq!(parse_seek("sb", ""), Some(SeekParse::Seconds(-10)));
        assert_eq!(parse_seek("sf30", ""), Some(SeekParse::Seconds(30)));
        assert_eq!(parse_seek("sb", "5"), Some(SeekParse::Seconds(-5)));
        assert_eq!(parse_seek("sf", "abc"), Some(SeekParse::Usage));
    }

    #[test]
    fn a_volume_too_big_for_u16_is_a_set_attempt_not_a_show() {
        // v99999 used to silently show the current volume; it must reach the
        // dispatcher as an (out-of-range) set so the user hears the range error.
        assert_eq!(parse_volume("v", "99999"), Some(VolumeParse::Set(u16::MAX)));
        assert_eq!(parse_volume("v99999", ""), Some(VolumeParse::Set(u16::MAX)));
        // Non-numeric still shows.
        assert_eq!(parse_volume("v", ""), Some(VolumeParse::Show));
        assert_eq!(parse_volume("v", "abc"), Some(VolumeParse::Show));
    }

    #[test]
    fn huge_seek_seconds_saturate_instead_of_wrapping() {
        // sf3000000: 3_000_000 * 1000 overflows i32; the release build wrapped
        // to a negative offset and a "forward" seek jumped to the track start.
        assert_eq!(seek_offset_ms(3_000_000), i32::MAX);
        assert_eq!(seek_offset_ms(-3_000_000), i32::MIN);
        assert_eq!(seek_offset_ms(30), 30_000);
        assert_eq!(seek_offset_ms(-10), -10_000);
    }

    #[test]
    fn the_most_negative_seek_argument_does_not_overflow() {
        assert_eq!(parse_seek("sb", "-2147483648"), Some(SeekParse::Usage));
        assert_eq!(parse_seek("sf", "-2147483648"), Some(SeekParse::Seconds(i32::MIN)));
        assert_eq!(seek_reply_seconds(i32::MIN), "2147483648");
    }

    #[test]
    fn seek_rejects_non_seek_words() {
        // Regression: "sblah" must NOT be treated as a seek.
        assert_eq!(parse_seek("sblah", ""), None);
        assert_eq!(parse_seek("sfx", ""), None);
        assert_eq!(parse_seek("stop", ""), None);
    }

    // -- parse_shuffle --

    #[rstest]
    // No argument flips whatever it currently is.
    #[case("", false, Some(true))]
    #[case("", true, Some(false))]
    #[case("  ", true, Some(false))]
    // Explicit forms ignore the current setting.
    #[case("on", true, Some(true))]
    #[case("ON", false, Some(true))]
    #[case("off", false, Some(false))]
    #[case(" Off ", true, Some(false))]
    #[case("yes", false, Some(true))]
    #[case("no", true, Some(false))]
    // Anything else is a usage error rather than a silent toggle.
    #[case("maybe", false, None)]
    #[case("onn", false, None)]
    fn parse_shuffle_forms(
        #[case] args: &str,
        #[case] currently_on: bool,
        #[case] expected: Option<bool>,
    ) {
        assert_eq!(parse_shuffle(args, currently_on), expected);
    }

    #[test]
    fn user_error_collapses_and_caps() {
        assert_eq!(user_error("simple error"), "simple error");
        assert_eq!(user_error("line one\nline two\r\nthree"), "line one line two  three");
        let long = "x".repeat(500);
        let out = user_error(long);
        assert_eq!(out.chars().count(), 200);
        assert!(out.ends_with("..."));
    }

    #[test]
    fn chunk_message_empty_returns_empty_vec() {
        assert!(chunk_message("", 500).is_empty());
    }

    #[test]
    fn chunk_message_short_returns_single_chunk() {
        let chunks = chunk_message("hello", 500);
        assert_eq!(chunks, vec!["hello".to_string()]);
    }

    #[test]
    fn chunk_message_exactly_max_len_returns_single_chunk() {
        let text = "a".repeat(500);
        let chunks = chunk_message(&text, 500);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].len(), 500);
    }

    #[test]
    fn chunk_message_multiline_under_max_returns_single_chunk() {
        let text = "line one\nline two\nline three";
        let chunks = chunk_message(text, 500);
        assert_eq!(chunks, vec![text.to_string()]);
    }

    #[test]
    fn chunk_message_splits_on_line_boundary_not_mid_line() {
        // Build a message where each line is 60 chars; with max_len 100,
        // each chunk should hold exactly one line (since 60+1+60 = 121 > 100).
        let line = "x".repeat(60);
        let text = format!("{line}\n{line}\n{line}");
        let chunks = chunk_message(&text, 100);
        assert_eq!(chunks.len(), 3);
        for chunk in &chunks {
            assert_eq!(chunk.len(), 60);
            assert!(!chunk.contains('\n'), "chunk must not span line boundaries");
        }
    }

    #[test]
    fn chunk_message_packs_multiple_lines_per_chunk_when_they_fit() {
        // Three 30-char lines, max 100. First two fit in one chunk
        // (30 + 1 + 30 = 61), third forces a new chunk
        // (61 + 1 + 30 = 92 fits actually). Use sizes that force 2 chunks:
        // 40-char lines, max 100. 40 + 1 + 40 = 81 fits;
        // 81 + 1 + 40 = 122 > 100 → second chunk.
        let line = "y".repeat(40);
        let text = format!("{line}\n{line}\n{line}");
        let chunks = chunk_message(&text, 100);
        assert_eq!(chunks.len(), 2);
        assert_eq!(chunks[0], format!("{line}\n{line}"));
        assert_eq!(chunks[1], line);
    }

    #[test]
    fn chunk_message_never_exceeds_max_len() {
        // The whole point of max_len: TeamTalk rejects oversized messages, so
        // an oversized chunk is a reply that silently never arrives. A single
        // line longer than the limit is hard-split mid-line.
        let line = "z".repeat(700);
        let chunks = chunk_message(&line, 500);
        assert_eq!(chunks.len(), 2);
        assert!(chunks.iter().all(|c| c.len() <= 500), "no chunk may exceed max_len");
        assert_eq!(chunks.join(""), line, "no content may be lost");
    }

    #[test]
    fn chunk_message_hard_split_lands_on_char_boundaries() {
        // Multibyte text must never be cut mid-character (that would panic on
        // the byte slice). Fill with 3-byte characters so 500 is mid-char.
        let line = "é".repeat(400); // 2 bytes per char, 800 bytes total
        let chunks = chunk_message(&line, 501); // 501 is mid-character
        assert!(chunks.iter().all(|c| c.len() <= 501));
        assert_eq!(chunks.join(""), line);
    }

    #[test]
    fn chunk_message_oversized_line_between_normal_lines_keeps_everything() {
        let long = "x".repeat(120);
        let text = format!("head\n{long}\ntail");
        let chunks = chunk_message(&text, 100);
        assert!(chunks.iter().all(|c| c.len() <= 100));
        let rejoined = chunks.join("\n").replace('\n', "");
        assert_eq!(rejoined, text.replace('\n', ""), "all content survives");
    }

    #[test]
    fn chunk_message_short_input_is_returned_verbatim() {
        // Short inputs (≤ max) round-trip exactly, including any trailing newline.
        let text = "hello\n";
        let chunks = chunk_message(text, 500);
        assert_eq!(chunks, vec!["hello\n".to_string()]);
    }

    #[test]
    fn chunk_message_long_input_with_trailing_newline_drops_empty_final_chunk() {
        // When the message is split via `lines()`, a trailing newline does not
        // emit an empty final element — `"a\n".lines()` yields just `["a"]`.
        // Build something long enough to force the split path.
        let line = "q".repeat(200);
        let text = format!("{line}\n{line}\n{line}\n");
        let chunks = chunk_message(&text, 250);
        // Each line is 200 chars; 200+1+200=401 > 250, so each chunk = 1 line.
        assert_eq!(chunks.len(), 3);
        for c in &chunks {
            assert_eq!(c.len(), 200);
            assert!(!c.ends_with('\n'));
        }
    }

    #[test]
    fn chunk_message_blank_lines_in_middle_are_preserved() {
        let text = "alpha\n\nbeta";
        let chunks = chunk_message(text, 500);
        assert_eq!(chunks, vec!["alpha\n\nbeta".to_string()]);
    }
}
