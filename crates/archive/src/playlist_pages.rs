use std::collections::HashSet;
use std::time::{SystemTime, UNIX_EPOCH};

use music::{ItemId, Playlist, PlaylistDetail, Track, TrackId};
use serde::{Deserialize, Serialize};

/// The part of a key every kept page shares after the provider's slug. The slug comes first, so
/// signing out of a provider drops its pages along with its library snapshots.
const PART: &str = "playlist-pages";

/// Whole playlist pages of one provider as their last full read left them, filed in
/// `cache.sqlite` under its slug and the playlist id. Every method blocks on sqlite and json, so
/// a caller runs it off the main thread.
#[derive(Clone)]
pub struct PlaylistPages {
    cache: storage::Cache,
    provider: &'static str,
}

/// What a library row said about a playlist when its page was kept. A page whose stamp still
/// matches the row needs no fresh copy ahead of time.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Stamp {
    track_count: u32,
    modified_at: Option<i64>,
}

/// A kept page: the playlist, every one of its rows and the stamp it was checked against.
#[derive(Serialize, Deserialize)]
struct Kept<P, T> {
    stamp: Stamp,
    /// The provider's revision of the rows, for one that names it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    revision: Option<Vec<u8>>,
    playlist: P,
    tracks: T,
}

/// A kept page read for its stamp alone. Serde skips over the rows rather than building them.
#[derive(Deserialize)]
struct Heading {
    stamp: Stamp,
}

/// A kept page read for the songs it holds. Serde skips over the rest of each row.
#[derive(Deserialize)]
struct Marks {
    stamp: Stamp,
    #[serde(default)]
    revision: Option<Vec<u8>>,
    tracks: Vec<Mark>,
}

#[derive(Deserialize)]
struct Mark {
    id: Option<TrackId>,
}

/// How a kept page stands against the library row of its playlist.
#[derive(Debug, PartialEq, Eq)]
pub enum Standing {
    /// The provider names the revision the page was read at, so these are the playlist's songs.
    Current(HashSet<TrackId>),
    /// Nothing says the page is old, but the songs have to be asked for to be sure.
    Unsure,
    /// There is no page, or the playlist changed after it was kept.
    Outdated,
}

impl Marks {
    fn standing(self, row: &Playlist) -> Standing {
        if self.stamp != Stamp::of(row) || (row.revision.is_some() && row.revision != self.revision)
        {
            return Standing::Outdated;
        }
        // a server counts songs whose file is missing without listing them, and lists them again
        // under the same revision once the file is back
        if row.revision.is_none() || self.tracks.len() != row.track_count as usize {
            return Standing::Unsure;
        }
        Standing::Current(self.tracks.into_iter().filter_map(|mark| mark.id).collect())
    }
}

impl Stamp {
    pub fn of(playlist: &Playlist) -> Self {
        Self {
            track_count: playlist.track_count,
            modified_at: playlist.modified_at,
        }
    }
}

impl PlaylistPages {
    pub fn new(cache: storage::Cache, provider: &'static str) -> Self {
        Self { cache, provider }
    }

    /// The kept page of a playlist, or `None` when there is none or it no longer parses.
    pub fn read(&self, id: &ItemId) -> Option<PlaylistDetail> {
        let kept = self
            .cache
            .read(&self.key(id), |value| {
                serde_json::from_str::<Kept<Playlist, Vec<Track>>>(value)
            })
            .inspect_err(|error| log::warn!("catalog: cannot read a kept playlist: {error:#}"))
            .ok()??
            .inspect_err(|error| log::debug!("catalog: a kept playlist no longer parses: {error}"))
            .ok()?;
        let mut tracks = kept.tracks;
        music::share_text(&mut tracks);
        Some(PlaylistDetail {
            playlist: kept.playlist,
            tracks,
            continuation: None,
        })
    }

    /// The stamps of the kept pages of `ids`, in order, `None` where no page is kept.
    pub fn stamps(&self, ids: &[ItemId]) -> Vec<Option<Stamp>> {
        let keys: Vec<String> = ids.iter().map(|id| self.key(id)).collect();
        match self
            .cache
            .read_all(&keys, |value| serde_json::from_str::<Heading>(value))
        {
            Ok(read) => read
                .into_iter()
                .map(|heading| Some(heading?.ok()?.stamp))
                .collect(),
            Err(error) => {
                log::warn!("catalog: cannot read the kept playlists: {error:#}");
                vec![None; ids.len()]
            }
        }
    }

    /// How the kept page of each of `rows` stands against it, in order.
    pub fn standings(&self, rows: &[Playlist]) -> Vec<Standing> {
        let keys: Vec<String> = rows.iter().map(|row| self.key(&row.id)).collect();
        let read = self
            .cache
            .read_all(&keys, |value| serde_json::from_str::<Marks>(value))
            .inspect_err(|error| log::warn!("catalog: cannot read the kept playlists: {error:#}"))
            .unwrap_or_default();
        let mut read = read.into_iter();
        rows.iter()
            .map(|row| match read.next() {
                Some(Some(Ok(marks))) => marks.standing(row),
                _ => Standing::Outdated,
            })
            .collect()
    }

    /// Keeps a playlist's whole page. `at` is how new its rows are, in milliseconds, and a page
    /// older than the one already kept leaves that one in place.
    pub fn keep(&self, stamp: Stamp, playlist: &Playlist, tracks: &[Track], at: i64) {
        let kept = Kept {
            stamp,
            revision: playlist.revision.clone(),
            playlist,
            tracks,
        };
        let written = serde_json::to_string(&kept)
            .map_err(anyhow::Error::from)
            .and_then(|value| self.cache.write_newer(&self.key(&playlist.id), &value, at));
        if let Err(error) = written {
            log::warn!("catalog: cannot keep a playlist: {error:#}");
        }
    }

    fn key(&self, id: &ItemId) -> String {
        format!("{}/{PART}/{}", self.provider, id.as_str())
    }
}

/// Now, in milliseconds since the epoch, which is what [`PlaylistPages::keep`] compares.
pub fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn playlist(count: u32) -> Playlist {
        Playlist {
            id: ItemId::provider("p.1"),
            track_count: count,
            modified_at: Some(1),
            ..Default::default()
        }
    }

    #[test]
    fn an_older_read_never_replaces_a_newer_page() {
        let dir = tempfile::tempdir().unwrap();
        let pages =
            PlaylistPages::new(storage::Cache::at(dir.path().join("cache.sqlite")), "apple");
        let (newer, older) = (playlist(2), playlist(1));
        pages.keep(Stamp::of(&newer), &newer, &[], 20);
        pages.keep(Stamp::of(&older), &older, &[], 10);
        let id = ItemId::provider("p.1");
        assert_eq!(pages.read(&id).unwrap().playlist.track_count, 2);
        assert_eq!(
            pages.stamps(&[id, ItemId::provider("p.2")]),
            vec![Some(Stamp::of(&newer)), None]
        );
    }

    /// A page answers for its playlist only when the provider names the same revision and listed
    /// every row it counts. An edit that keeps the count changes the revision alone.
    #[test]
    fn only_a_whole_page_of_the_same_revision_is_current() {
        let dir = tempfile::tempdir().unwrap();
        let pages = PlaylistPages::new(
            storage::Cache::at(dir.path().join("cache.sqlite")),
            "subsonic",
        );
        let at = |revision: Option<&str>| Playlist {
            revision: revision.map(|revision| revision.as_bytes().to_vec()),
            ..playlist(2)
        };
        let song = |id: &str| Track {
            id: Some(TrackId::from(id)),
            ..Default::default()
        };
        let standing = |row: Playlist| pages.standings(&[row]).remove(0);
        assert_eq!(standing(at(Some("a"))), Standing::Outdated);

        let (kept, songs) = (at(Some("a")), [song("one"), song("two")]);
        pages.keep(Stamp::of(&kept), &kept, &songs, 10);
        let held = songs.iter().filter_map(|song| song.id.clone()).collect();
        assert_eq!(standing(at(Some("a"))), Standing::Current(held));
        assert_eq!(standing(at(Some("b"))), Standing::Outdated);
        assert_eq!(standing(at(None)), Standing::Unsure);

        pages.keep(Stamp::of(&kept), &kept, &songs[..1], 20);
        assert_eq!(standing(at(Some("a"))), Standing::Unsure);

        let unnamed = at(None);
        pages.keep(Stamp::of(&unnamed), &unnamed, &songs, 30);
        assert_eq!(standing(at(Some("a"))), Standing::Outdated);
    }
}
