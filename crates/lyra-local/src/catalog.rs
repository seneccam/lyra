//! A catalog whose library also holds the local songs.

use crate::{Library, is_album_id, is_artist_id, is_local_id, is_song_id};
use lyra_core::{
    Album, Artist, AutoplayContainer, BrowseHome, Catalog, Error, Genre, GenreDetail, Item,
    LibraryAdd, Lyrics, Playlist, RadioHome, Result, SearchResults, SearchSuggestions, Shelf,
    Station, StationTracks, Track,
};
use std::sync::Arc;

const NOT_FOR_LOCAL: &str = "This is not available for music on this computer.";

/// `inner`, with the local library's songs, albums and artists in its library, its search
/// results and behind their ids. Signed out of `inner`, the library is the local music alone.
/// Any other error of `inner` stays an error, so a list that was loaded before is not replaced
/// by a shorter one while the connection is down.
pub struct WithLocal {
    inner: Arc<dyn Catalog>,
    local: Arc<Library>,
}

impl WithLocal {
    pub fn new(inner: Arc<dyn Catalog>, local: Arc<Library>) -> Self {
        Self { inner, local }
    }

    /// `theirs` followed by `ours`.
    fn with<T>(&self, theirs: Result<Vec<T>>, ours: Vec<T>) -> Result<Vec<T>> {
        match theirs {
            Ok(mut all) => {
                all.extend(ours);
                Ok(all)
            }
            Err(Error::Unauthorized) if !ours.is_empty() => Ok(ours),
            Err(e) => Err(e),
        }
    }
}

fn not_for_local<T>() -> Result<T> {
    Err(Error::Other(NOT_FOR_LOCAL.into()))
}

impl Catalog for WithLocal {
    fn home(&self) -> Result<Vec<Shelf>> {
        self.inner.home()
    }

    fn search(&self, query: &str) -> Result<SearchResults> {
        let (songs, albums, artists) = self.local.search(query);
        let found = !(songs.is_empty() && albums.is_empty() && artists.is_empty());
        let mut results = match self.inner.search(query) {
            Ok(results) => results,
            Err(_) if found => SearchResults::default(),
            Err(e) => return Err(e),
        };
        // The user's own music comes first.
        results.songs.splice(0..0, songs);
        results.albums.splice(0..0, albums);
        results.artists.splice(0..0, artists);
        Ok(results)
    }

    fn suggestions(&self, query: &str) -> Result<Vec<String>> {
        self.inner.suggestions(query)
    }

    fn suggest(&self, query: &str) -> Result<SearchSuggestions> {
        self.inner.suggest(query)
    }

    fn genres(&self) -> Result<Vec<Genre>> {
        self.inner.genres()
    }

    fn genre(&self, id: &str) -> Result<GenreDetail> {
        self.inner.genre(id)
    }

    fn browse(&self) -> Result<BrowseHome> {
        self.inner.browse()
    }

    fn album(&self, id: &str) -> Result<Album> {
        if is_album_id(id) {
            return self.local.album(id).ok_or(Error::NotFound);
        }
        self.inner.album(id)
    }

    fn playlist(&self, id: &str) -> Result<Playlist> {
        self.inner.playlist(id)
    }

    fn artist(&self, id: &str) -> Result<Artist> {
        if is_artist_id(id) {
            return self.local.artist(id).ok_or(Error::NotFound);
        }
        self.inner.artist(id)
    }

    fn artist_top_songs(&self, id: &str) -> Result<Vec<Track>> {
        if is_artist_id(id) {
            return Ok(self.local.artist(id).map_or(Vec::new(), |a| a.top_songs));
        }
        self.inner.artist_top_songs(id)
    }

    fn lyrics(&self, track_id: &str) -> Result<Lyrics> {
        if is_song_id(track_id) {
            return Err(Error::NotFound);
        }
        self.inner.lyrics(track_id)
    }

    fn library_playlists(&self) -> Result<Vec<Playlist>> {
        self.inner.library_playlists()
    }

    fn library_albums(&self) -> Result<Vec<Album>> {
        self.with(self.inner.library_albums(), self.local.albums())
    }

    fn library_songs(&self, offset: usize) -> Result<Vec<Track>> {
        if offset > 0 {
            return self.inner.library_songs(offset);
        }
        self.with(self.inner.library_songs(0), self.local.tracks())
    }

    fn library_songs_paged(&self, on_page: &mut dyn FnMut(Vec<Track>) -> bool) -> Result<()> {
        let ours = self.local.tracks();
        if !ours.is_empty() && !on_page(ours) {
            return Ok(());
        }
        match self.inner.library_songs_paged(on_page) {
            Err(Error::Unauthorized) if !self.local.is_empty() => Ok(()),
            result => result,
        }
    }

    fn recently_played(&self) -> Result<Vec<Item>> {
        self.inner.recently_played()
    }

    fn recently_added(&self) -> Result<Vec<Item>> {
        const MOST: usize = 25;
        let mut albums = self.local.albums();
        albums.sort_by(|a, b| b.date_added.cmp(&a.date_added));
        albums.truncate(MOST);
        let ours: Vec<Item> = albums.into_iter().map(Item::Album).collect();
        match self.inner.recently_added() {
            Ok(mut items) => {
                items.extend(ours);
                // Stable, so Apple's order holds among items it gave no date.
                items.sort_by(|a, b| added(b).cmp(&added(a)));
                Ok(items)
            }
            Err(Error::Unauthorized) if !ours.is_empty() => Ok(ours),
            Err(e) => Err(e),
        }
    }

    fn add_to_library(&self, kind: LibraryAdd, id: &str) -> Result<()> {
        if is_local_id(id) {
            return Ok(());
        }
        self.inner.add_to_library(kind, id)
    }

    fn library_artists(&self) -> Result<Vec<Artist>> {
        self.with(self.inner.library_artists(), self.local.artists())
    }

    fn library_artist(&self, id: &str) -> Result<Artist> {
        if is_artist_id(id) {
            return self.local.artist(id).ok_or(Error::NotFound);
        }
        self.inner.library_artist(id)
    }

    fn made_for_you(&self) -> Result<Vec<Playlist>> {
        self.inner.made_for_you()
    }

    fn heavy_rotation(&self) -> Result<Vec<Item>> {
        self.inner.heavy_rotation()
    }

    fn image(&self, url: &str) -> Result<Vec<u8>> {
        if url.starts_with("file:") {
            return self.local.art_bytes(url).ok_or(Error::NotFound);
        }
        self.inner.image(url)
    }

    fn song(&self, id: &str) -> Result<Track> {
        if is_song_id(id) {
            return self.local.track(id).ok_or(Error::NotFound);
        }
        self.inner.song(id)
    }

    fn songs(&self, ids: &[&str]) -> Result<Vec<Track>> {
        let theirs: Vec<&str> = ids.iter().copied().filter(|id| !is_song_id(id)).collect();
        if theirs.len() == ids.len() {
            return self.inner.songs(ids);
        }
        let mut found = if theirs.is_empty() {
            Vec::new()
        } else {
            self.inner.songs(&theirs)?
        };
        found.extend(
            ids.iter()
                .filter(|id| is_song_id(id))
                .filter_map(|id| self.local.track(id)),
        );
        // In the order asked for, like the catalog's own answer.
        found.sort_by_key(|track| ids.iter().position(|id| *id == track.id));
        Ok(found)
    }

    fn radio(&self) -> Result<RadioHome> {
        self.inner.radio()
    }

    fn station(&self, id: &str) -> Result<Station> {
        self.inner.station(id)
    }

    fn station_for_song(&self, id: &str) -> Result<Station> {
        if is_song_id(id) {
            return not_for_local();
        }
        self.inner.station_for_song(id)
    }

    fn station_for_artist(&self, id: &str) -> Result<Station> {
        if is_artist_id(id) {
            return not_for_local();
        }
        self.inner.station_for_artist(id)
    }

    fn autoplay_station(
        &self,
        ids: &[String],
        container: Option<&AutoplayContainer>,
    ) -> Result<String> {
        // Apple cannot continue from songs it does not know.
        let theirs: Vec<String> = ids.iter().filter(|id| !is_local_id(id)).cloned().collect();
        if theirs.is_empty() {
            return Err(Error::NotFound);
        }
        self.inner.autoplay_station(&theirs, container)
    }

    fn autoplay_tracks(&self, id: &str, offset: usize, limit: usize) -> Result<StationTracks> {
        self.inner.autoplay_tracks(id, offset, limit)
    }

    fn station_tracks(&self, id: &str, offset: usize) -> Result<StationTracks> {
        self.inner.station_tracks(id, offset)
    }

    fn create_library_playlist(
        &self,
        name: &str,
        description: Option<&str>,
        tracks: &[Track],
    ) -> Result<Playlist> {
        if tracks.iter().any(|track| is_song_id(&track.id)) {
            return Err(Error::Other(
                "Apple Music playlists cannot hold music from this computer yet.".into(),
            ));
        }
        self.inner
            .create_library_playlist(name, description, tracks)
    }

    fn add_playlist_tracks(&self, id: &str, tracks: &[Track]) -> Result<()> {
        if tracks.iter().any(|track| is_song_id(&track.id)) {
            return Err(Error::Other(
                "Apple Music playlists cannot hold music from this computer yet.".into(),
            ));
        }
        self.inner.add_playlist_tracks(id, tracks)
    }
}

fn added(item: &Item) -> Option<&str> {
    match item {
        Item::Track(track) => track.date_added.as_deref(),
        Item::Album(album) => album.date_added.as_deref(),
        Item::Playlist(playlist) => playlist.date_added.as_deref(),
        Item::Artist(_) | Item::Station(_) => None,
    }
}
