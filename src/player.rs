//! Service-agnostic media player trait.
//!
//! Both Spotify (librespot-backed) and YouTube (rustypipe-backed in Phase 3)
//! implement this so the runner can drive either through one interface.
//! The audio sink is shared — both implementations push 44.1k stereo PCM
//! into the same `crossbeam_channel<Vec<i16>>` consumed by the audio
//! pipeline.

use crate::services::Service;

#[cfg_attr(test, mockall::automock)]
pub trait MediaPlayer: Send + Sync {
    /// Load and start playing the given service-specific URI.
    fn load(&self, uri: &str);

    /// Resume playback.
    fn play(&self);

    /// Pause playback (preserve position).
    fn pause(&self);

    /// Stop playback and release any held resources.
    fn stop(&self);

    /// Seek to absolute position in milliseconds. Returns whether a live
    /// track accepted the seek — false means nothing will move, so the caller
    /// must not flush buffered audio on the strength of it (a seek in the
    /// drain tail after end-of-track used to discard the last seconds of the
    /// song for a seek that went nowhere).
    fn seek(&self, position_ms: u32) -> bool;

    /// Hint the player to begin fetching the given URI in the background.
    /// Implementations may treat this as a no-op.
    fn preload(&self, uri: &str);
}

/// Pick the player that owns a track, by the service the track came from.
///
/// The runner holds one player per service and every per-track command has to
/// route to the right one; doing that inline meant the routing itself was
/// never tested. Sending a command to the wrong player is silent — the track
/// keeps playing and the command does nothing.
pub fn player_for<'a>(
    service: Service,
    spotify: &'a dyn MediaPlayer,
    youtube: &'a dyn MediaPlayer,
    files: &'a dyn MediaPlayer,
) -> &'a dyn MediaPlayer {
    match service {
        Service::Spotify => spotify,
        Service::YouTube => youtube,
        Service::File => files,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seek_on_a_spotify_track_reaches_only_the_spotify_player() {
        let mut spotify = MockMediaPlayer::new();
        let mut youtube = MockMediaPlayer::new();
        let files = MockMediaPlayer::new();
        spotify.expect_seek().times(1).withf(|ms| *ms == 30_000).return_const(true);
        youtube.expect_seek().never();

        assert!(player_for(Service::Spotify, &spotify, &youtube, &files).seek(30_000));
    }

    #[test]
    fn seek_on_a_youtube_track_reaches_only_the_youtube_player() {
        let mut spotify = MockMediaPlayer::new();
        let mut youtube = MockMediaPlayer::new();
        let files = MockMediaPlayer::new();
        youtube.expect_seek().times(1).withf(|ms| *ms == 5_000).return_const(true);
        spotify.expect_seek().never();

        assert!(player_for(Service::YouTube, &spotify, &youtube, &files).seek(5_000));
    }

    #[test]
    fn pause_reaches_only_the_player_that_is_playing() {
        // Pausing both meant librespot logged an error every time a YouTube
        // track was paused, because its own player was sitting stopped.
        let mut spotify = MockMediaPlayer::new();
        let mut youtube = MockMediaPlayer::new();
        let files = MockMediaPlayer::new();
        youtube.expect_pause().times(1).return_const(());
        spotify.expect_pause().never();

        player_for(Service::YouTube, &spotify, &youtube, &files).pause();
    }

    #[test]
    fn resume_reaches_only_the_player_that_is_paused() {
        let mut spotify = MockMediaPlayer::new();
        let mut youtube = MockMediaPlayer::new();
        let files = MockMediaPlayer::new();
        spotify.expect_play().times(1).return_const(());
        youtube.expect_play().never();

        player_for(Service::Spotify, &spotify, &youtube, &files).play();
    }

    #[test]
    fn preload_routes_by_service_too() {
        let mut spotify = MockMediaPlayer::new();
        let mut youtube = MockMediaPlayer::new();
        let files = MockMediaPlayer::new();
        spotify.expect_preload().times(1)
            .withf(|uri| uri == "spotify:track:abc").return_const(());
        youtube.expect_preload().never();

        player_for(Service::Spotify, &spotify, &youtube, &files).preload("spotify:track:abc");
    }

    /// Every method on the trait routes by service, not just the two above —
    /// a new method wired to the wrong player would fail silently.
    #[test]
    fn load_play_pause_and_stop_all_route_to_the_owning_player() {
        for service in [Service::Spotify, Service::YouTube, Service::File] {
            // The other two expect nothing, so any call on them fails the test.
            let mut spotify = MockMediaPlayer::new();
            let mut youtube = MockMediaPlayer::new();
            let mut files = MockMediaPlayer::new();
            let target = match service {
                Service::Spotify => &mut spotify,
                Service::YouTube => &mut youtube,
                Service::File => &mut files,
            };
            target.expect_load().times(1).return_const(());
            target.expect_play().times(1).return_const(());
            target.expect_pause().times(1).return_const(());
            target.expect_stop().times(1).return_const(());

            let player = player_for(service, &spotify, &youtube, &files);
            player.load("uri");
            player.play();
            player.pause();
            player.stop();
        }
    }
}
