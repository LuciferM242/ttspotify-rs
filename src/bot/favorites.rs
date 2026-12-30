//! Each user's own favorites, kept on the bot: one list per TeamTalk
//! username, holding tracks from any service.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::files::types::{FileRef, FileTrack};
use crate::services::Service;
use crate::spotify::types::SpotifyTrack;
use crate::track::Track;
use crate::youtube::types::YouTubeTrack;

/// The most tracks one user can keep.
pub const MAX_FAVORITES: usize = 500;

/// A track as the file holds it. Its own shape, so the file outlives changes
/// to the in-memory track types.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Saved {
    #[serde(deserialize_with = "saved_service")]
    service: Service,
    id: String,
    /// Spotify only: the uri the player starts.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    uri: String,
    name: String,
    artists: Vec<String>,
    #[serde(default)]
    album: String,
    duration_ms: u32,
}

/// `File` tags tracks but is no service a config may name, so `Service` itself
/// does not read it.
fn saved_service<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Service, D::Error> {
    let raw = String::deserialize(deserializer)?;
    if raw.eq_ignore_ascii_case(Service::File.name()) {
        return Ok(Service::File);
    }
    Service::parse(&raw).ok_or_else(|| serde::de::Error::custom("unknown service"))
}

impl From<&Track> for Saved {
    fn from(track: &Track) -> Self {
        match track {
            Track::Spotify(t) => Self {
                service: Service::Spotify,
                id: t.id.clone(),
                uri: t.uri.clone(),
                name: t.name.clone(),
                artists: t.artists.clone(),
                album: t.album.clone(),
                duration_ms: t.duration_ms,
            },
            Track::YouTube(t) => Self {
                service: Service::YouTube,
                id: t.id.clone(),
                uri: String::new(),
                name: t.name.clone(),
                artists: t.artists.clone(),
                album: t.album.clone(),
                duration_ms: t.duration_ms,
            },
            Track::File(t) => Self {
                service: Service::File,
                id: t.uri.clone(),
                uri: String::new(),
                name: t.title.clone(),
                artists: Vec::new(),
                album: String::new(),
                duration_ms: t.duration_ms,
            },
        }
    }
}

impl From<&Saved> for Track {
    fn from(saved: &Saved) -> Self {
        match saved.service {
            Service::Spotify => Track::Spotify(SpotifyTrack {
                id: saved.id.clone(),
                name: saved.name.clone(),
                artists: saved.artists.clone(),
                album: saved.album.clone(),
                duration_ms: saved.duration_ms,
                uri: if saved.uri.is_empty() {
                    format!("spotify:track:{}", saved.id)
                } else {
                    saved.uri.clone()
                },
            }),
            Service::YouTube => Track::YouTube(YouTubeTrack {
                id: saved.id.clone(),
                name: saved.name.clone(),
                artists: saved.artists.clone(),
                album: saved.album.clone(),
                duration_ms: saved.duration_ms,
            }),
            Service::File => {
                let source = FileRef::parse(&saved.id).unwrap_or(FileRef::Web(saved.id.clone()));
                let mut track = FileTrack::new(&source, &saved.name);
                track.duration_ms = saved.duration_ms;
                Track::File(track)
            }
        }
    }
}

impl Saved {
    fn is(&self, track: &Track) -> bool {
        self.service == track.service() && self.id == track.id()
    }
}

#[derive(Serialize)]
struct FileShape<'a> {
    users: &'a BTreeMap<String, Vec<Saved>>,
}

/// The file as read: each entry is checked on its own, so one this version
/// cannot read does not cost every user their list.
#[derive(Deserialize)]
struct FileRead {
    #[serde(default)]
    users: BTreeMap<String, Vec<serde_json::Value>>,
}

/// What `add` did. The number is the track's place in the list, from 1.
#[derive(Debug, PartialEq)]
pub enum Added {
    New(usize),
    Already(usize),
    Full,
    NotSaved,
}

/// The change could not be written to disk and was undone.
#[derive(Debug, PartialEq)]
pub struct NotSaved;

/// Why a list of picks was refused.
#[derive(Debug, PartialEq)]
pub enum PickError {
    /// Not numbers, ranges and commas.
    Malformed,
    /// A number the list does not have.
    OutOfRange(usize),
}

/// Numbers picked from a list of `len`, as typed: `1,2,5`, `2:5`, `2-5`, or a
/// mix. From 1, in the order given, each once. A range may run backwards.
pub fn parse_picks(text: &str, len: usize) -> Result<Vec<usize>, PickError> {
    let number = |part: &str| part.trim().parse::<usize>().map_err(|_| PickError::Malformed);
    let in_range = |n: usize| if n == 0 || n > len { Err(PickError::OutOfRange(n)) } else { Ok(n) };

    let mut picks = Vec::new();
    let mut take = |n: usize| {
        if !picks.contains(&n) {
            picks.push(n);
        }
    };
    for part in text.split(',') {
        let part = part.trim();
        if let Some((from, to)) = part.split_once([':', '-']) {
            let (from, to) = (in_range(number(from)?)?, in_range(number(to)?)?);
            if from <= to {
                (from..=to).for_each(&mut take);
            } else {
                (to..=from).rev().for_each(&mut take);
            }
        } else {
            let mut any = false;
            for word in part.split_whitespace() {
                take(in_range(number(word)?)?);
                any = true;
            }
            if !any {
                return Err(PickError::Malformed);
            }
        }
    }
    Ok(picks)
}

/// Every user's favorites on one bot, saved on each change.
pub struct Favorites {
    path: PathBuf,
    users: BTreeMap<String, Vec<Saved>>,
    /// False when the file on disk holds something a save would destroy.
    writable: bool,
}

impl Favorites {
    /// Read the file, or start empty when there is none. Anything in it that
    /// cannot be read as favorites is kept in a copy beside it before a save
    /// can replace it; when that fails, nothing is saved at all.
    pub fn load(path: PathBuf) -> Self {
        let aside = path.with_extension("json.unreadable");
        let (users, writable) = match std::fs::read(&path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (BTreeMap::new(), true),
            Err(e) => {
                tracing::warn!("Favorites file {} cannot be read ({e}); favorites are off", path.display());
                (BTreeMap::new(), false)
            }
            Ok(bytes) => match serde_json::from_slice::<FileRead>(&bytes) {
                Err(e) => {
                    tracing::warn!(
                        "Favorites file {} is not readable ({e}); keeping it as {}",
                        path.display(),
                        aside.display()
                    );
                    (BTreeMap::new(), std::fs::rename(&path, &aside).is_ok())
                }
                Ok(file) => {
                    let mut skipped = 0;
                    let users: BTreeMap<String, Vec<Saved>> = file
                        .users
                        .into_iter()
                        .map(|(user, entries)| {
                            let known = entries
                                .into_iter()
                                .filter_map(|entry| {
                                    let saved = serde_json::from_value::<Saved>(entry).ok();
                                    skipped += usize::from(saved.is_none());
                                    saved
                                })
                                .collect();
                            (user, known)
                        })
                        .collect();
                    let kept = skipped == 0 || std::fs::write(&aside, &bytes).is_ok();
                    if skipped > 0 {
                        tracing::warn!(
                            "Favorites file {} has {skipped} entries this version cannot read; a copy is at {}",
                            path.display(),
                            aside.display()
                        );
                    }
                    (users, kept)
                }
            },
        };
        Self { path, users, writable }
    }

    /// Where a bot keeps its favorites: `state/favorites/<config name>.json`.
    pub fn path_for(config_path: &str) -> PathBuf {
        let name = std::path::Path::new(config_path)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| "bot".to_string());
        crate::paths::state_dir().join("favorites").join(format!("{name}.json"))
    }

    fn key(username: &str) -> String {
        username.trim().to_lowercase()
    }

    /// The user's list, in the order they added it.
    pub fn list(&self, username: &str) -> Vec<Track> {
        self.users
            .get(&Self::key(username))
            .map(|list| list.iter().map(Track::from).collect())
            .unwrap_or_default()
    }

    pub fn add(&mut self, username: &str, track: &Track) -> Added {
        let list = self.users.entry(Self::key(username)).or_default();
        if let Some(at) = list.iter().position(|saved| saved.is(track)) {
            return Added::Already(at + 1);
        }
        if list.len() >= MAX_FAVORITES {
            return Added::Full;
        }
        list.push(Saved::from(track));
        let place = list.len();
        if self.save() {
            return Added::New(place);
        }
        let key = Self::key(username);
        if let Some(list) = self.users.get_mut(&key) {
            list.pop();
            if list.is_empty() {
                self.users.remove(&key);
            }
        }
        Added::NotSaved
    }

    /// Remove the numbered entries (from 1, as `parse_picks` returns them) and
    /// hand back what was removed, in list order.
    pub fn remove(&mut self, username: &str, picks: &[usize]) -> Result<Vec<Track>, NotSaved> {
        let key = Self::key(username);
        let Some(before) = self.users.get(&key).cloned() else {
            return Ok(Vec::new());
        };
        let (gone, stay): (Vec<_>, Vec<_>) = before
            .iter()
            .cloned()
            .enumerate()
            .partition(|(at, _)| picks.contains(&(at + 1)));
        if gone.is_empty() {
            return Ok(Vec::new());
        }
        if stay.is_empty() {
            self.users.remove(&key);
        } else {
            self.users.insert(key.clone(), stay.into_iter().map(|(_, saved)| saved).collect());
        }
        if !self.save() {
            self.users.insert(key, before);
            return Err(NotSaved);
        }
        Ok(gone.iter().map(|(_, saved)| Track::from(saved)).collect())
    }

    /// Remove this track from the user's list. False when it was not there.
    pub fn remove_track(&mut self, username: &str, track: &Track) -> Result<bool, NotSaved> {
        let at = self
            .users
            .get(&Self::key(username))
            .and_then(|list| list.iter().position(|saved| saved.is(track)));
        match at {
            Some(at) => Ok(!self.remove(username, &[at + 1])?.is_empty()),
            None => Ok(false),
        }
    }

    /// Whether the lists are on disk as they are in memory.
    fn save(&self) -> bool {
        if !self.writable {
            return false;
        }
        let json = match serde_json::to_string_pretty(&FileShape { users: &self.users }) {
            Ok(json) => json,
            Err(e) => {
                tracing::warn!("Could not serialize favorites: {e}");
                return false;
            }
        };
        match crate::paths::write_atomic(&self.path, json.as_bytes()) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!("Could not save favorites {}: {e}", self.path.display());
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spotify(id: &str) -> Track {
        Track::Spotify(SpotifyTrack {
            id: id.to_string(),
            name: format!("Song {id}"),
            artists: vec!["Artist".to_string()],
            album: "Album".to_string(),
            duration_ms: 200_000,
            uri: format!("spotify:track:{id}"),
        })
    }

    fn youtube(id: &str) -> Track {
        Track::YouTube(YouTubeTrack {
            id: id.to_string(),
            name: format!("Video {id}"),
            artists: vec!["Channel".to_string()],
            album: String::new(),
            duration_ms: 100_000,
        })
    }

    fn temp_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("favs_{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("favorites").join("bot.json")
    }

    fn ids(tracks: &[Track]) -> Vec<&str> {
        tracks.iter().map(Track::id).collect()
    }

    #[test]
    fn picks_are_numbers_and_ranges_in_the_order_typed() {
        assert_eq!(parse_picks("1,2,3,5,7", 9), Ok(vec![1, 2, 3, 5, 7]));
        assert_eq!(parse_picks("2:5", 9), Ok(vec![2, 3, 4, 5]));
        assert_eq!(parse_picks("2-5", 9), Ok(vec![2, 3, 4, 5]));
        assert_eq!(parse_picks("7, 1 ,3:4", 9), Ok(vec![7, 1, 3, 4]));
        assert_eq!(parse_picks("1 2 3", 9), Ok(vec![1, 2, 3]));
        assert_eq!(parse_picks("4", 4), Ok(vec![4]));
    }

    #[test]
    fn a_backwards_range_runs_backwards_and_repeats_count_once() {
        assert_eq!(parse_picks("5:2", 9), Ok(vec![5, 4, 3, 2]));
        assert_eq!(parse_picks("2,2,1:3", 9), Ok(vec![2, 1, 3]));
    }

    #[test]
    fn a_number_the_list_lacks_is_named() {
        assert_eq!(parse_picks("0", 9), Err(PickError::OutOfRange(0)));
        assert_eq!(parse_picks("1,10", 9), Err(PickError::OutOfRange(10)));
        assert_eq!(parse_picks("3:4000000000", 9), Err(PickError::OutOfRange(4_000_000_000)));
        assert_eq!(parse_picks("1", 0), Err(PickError::OutOfRange(1)));
    }

    #[test]
    fn a_number_too_big_to_be_a_number_is_malformed() {
        assert_eq!(parse_picks("99999999999999999999999999", 9), Err(PickError::Malformed));
    }

    #[test]
    fn anything_but_numbers_is_malformed() {
        for text in ["", "  ", "abc", "1,,2", "1,", "2:", ":3", "1:2:3", "-1", "2.5"] {
            assert_eq!(parse_picks(text, 9), Err(PickError::Malformed), "{text:?}");
        }
    }

    #[test]
    fn each_user_has_their_own_list_whatever_the_case_of_the_name() {
        let mut favs = Favorites::load(temp_file("own"));
        assert_eq!(favs.add("Alice", &spotify("a")), Added::New(1));
        assert_eq!(favs.add("bob", &youtube("b")), Added::New(1));
        assert_eq!(favs.add("ALICE", &youtube("c")), Added::New(2));
        assert_eq!(ids(&favs.list("alice")), ["a", "c"]);
        assert_eq!(ids(&favs.list("Bob")), ["b"]);
        assert!(favs.list("carol").is_empty());
    }

    #[test]
    fn a_track_is_kept_once_and_the_same_id_on_another_service_is_another_track() {
        let mut favs = Favorites::load(temp_file("once"));
        assert_eq!(favs.add("u", &spotify("x")), Added::New(1));
        assert_eq!(favs.add("u", &spotify("x")), Added::Already(1));
        assert_eq!(favs.add("u", &youtube("x")), Added::New(2));
    }

    #[test]
    fn a_full_list_takes_no_more() {
        let mut favs = Favorites::load(temp_file("full"));
        let key = Favorites::key("u");
        let filler: Vec<Saved> =
            (0..MAX_FAVORITES).map(|i| Saved::from(&spotify(&i.to_string()))).collect();
        favs.users.insert(key, filler);
        assert_eq!(favs.add("u", &spotify("one more")), Added::Full);
        assert_eq!(favs.add("u", &spotify("7")), Added::Already(8));
    }

    #[test]
    fn removing_by_number_returns_what_went_and_renumbers_the_rest() {
        let mut favs = Favorites::load(temp_file("remove"));
        for id in ["a", "b", "c", "d"] {
            favs.add("u", &spotify(id));
        }
        let removed = favs.remove("u", &[4, 2]).unwrap();
        assert_eq!(ids(&removed), ["b", "d"]);
        assert_eq!(ids(&favs.list("u")), ["a", "c"]);
        assert!(favs.remove("u", &[9]).unwrap().is_empty());
        assert!(favs.remove("nobody", &[1]).unwrap().is_empty());
    }

    #[test]
    fn removing_a_track_finds_it_by_service_and_id() {
        let mut favs = Favorites::load(temp_file("track"));
        favs.add("u", &spotify("a"));
        favs.add("u", &youtube("b"));
        assert_eq!(favs.remove_track("u", &youtube("a")), Ok(false));
        assert_eq!(favs.remove_track("u", &youtube("b")), Ok(true));
        assert_eq!(ids(&favs.list("u")), ["a"]);
    }

    #[test]
    fn the_list_survives_a_restart_with_every_field() {
        let path = temp_file("restart");
        let mut favs = Favorites::load(path.clone());
        favs.add("u", &spotify("a"));
        favs.add("u", &youtube("b"));
        favs.remove("u", &[1]).unwrap();
        favs.add("u", &spotify("c"));

        let again = Favorites::load(path);
        let list = again.list("u");
        assert_eq!(ids(&list), ["b", "c"]);
        assert_eq!(list[0].service(), Service::YouTube);
        assert_eq!(list[0].display_name(), "Channel - Video b");
        assert_eq!(list[0].duration_ms(), 100_000);
        assert_eq!(list[1].uri(), "spotify:track:c");
        assert_eq!(list[1].display_name(), "Artist - Song c");
    }

    #[test]
    fn a_file_that_is_not_favorites_is_moved_aside_not_overwritten() {
        let path = temp_file("unreadable");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{ half a file").unwrap();

        let mut favs = Favorites::load(path.clone());
        assert!(favs.list("u").is_empty());
        favs.add("u", &spotify("a"));

        let aside = path.with_extension("json.unreadable");
        assert_eq!(std::fs::read_to_string(aside).unwrap(), "{ half a file");
        assert_eq!(ids(&Favorites::load(path).list("u")), ["a"]);
    }

    #[test]
    fn a_file_that_cannot_be_opened_is_never_replaced() {
        // A directory where the file should be: reading it fails, and not
        // because it is missing.
        let path = temp_file("locked");
        std::fs::create_dir_all(&path).unwrap();

        let mut favs = Favorites::load(path.clone());
        assert_eq!(favs.add("u", &spotify("a")), Added::NotSaved);
        assert!(favs.list("u").is_empty(), "a change that was not saved is undone");
        assert!(path.is_dir());
    }

    #[test]
    fn a_removal_that_cannot_be_saved_is_undone() {
        let mut favs = Favorites::load(temp_file("undo"));
        favs.add("u", &spotify("a"));
        favs.add("u", &spotify("b"));
        favs.writable = false;
        assert!(favs.remove("u", &[1]).is_err());
        assert_eq!(favs.remove_track("u", &spotify("b")), Err(NotSaved));
        assert_eq!(ids(&favs.list("u")), ["a", "b"]);
    }

    #[test]
    fn an_entry_this_version_cannot_read_costs_only_itself() {
        let path = temp_file("entry");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let file = r#"{"users": {
            "u": [
                {"service": "Tidal", "id": "t", "name": "T", "artists": [], "duration_ms": 1},
                {"service": "YouTube", "id": "y", "name": "Y", "artists": ["C"], "duration_ms": 2}
            ],
            "v": [{"service": "spotify", "id": "s", "name": "S", "artists": ["A"], "duration_ms": 3}]
        }}"#;
        std::fs::write(&path, file).unwrap();

        let mut favs = Favorites::load(path.clone());
        assert_eq!(ids(&favs.list("u")), ["y"]);
        assert_eq!(favs.list("v")[0].uri(), "spotify:track:s");

        // The first save drops the entry, so the whole file is kept beside it.
        assert_eq!(favs.add("u", &spotify("new")), Added::New(2));
        let aside = path.with_extension("json.unreadable");
        assert_eq!(std::fs::read_to_string(aside).unwrap(), file);
    }

    #[test]
    fn a_bots_file_is_named_after_its_config() {
        let path = Favorites::path_for("/home/x/.config/ttspotify/config/teddy bear.json");
        assert!(path.ends_with("state/favorites/teddy bear.json"), "{}", path.display());
    }

    #[test]
    fn a_link_is_kept_and_read_back() {
        let source = FileRef::Web("https://example.com/a.mp3".into());
        let track = Track::File(FileTrack::new(&source, "My Radio"));
        let json = serde_json::to_string(&Saved::from(&track)).unwrap();
        let back = Track::from(&serde_json::from_str::<Saved>(&json).unwrap());
        assert_eq!((back.uri(), back.display_name().as_str()), ("https://example.com/a.mp3", "My Radio"));
        assert!(serde_json::from_str::<Service>("\"File\"").is_err(), "a config cannot name it");
    }
}
