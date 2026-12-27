//! Music files the user owns, in folders on this computer or on a mounted network share.
//!
//! [`Library`] keeps the list of folders, scans them for audio files, reads their tags and
//! cover art, and remembers the result in an index so a start does not read every file again.
//! [`WithLocal`] is a [`lyra_core::Catalog`] that adds those songs, albums and artists to the
//! library of another catalog. The player opens a local song from its path
//! ([`Library::song_path`]) without the network or an account.
//!
//! A folder that cannot be read, or that had songs and is now empty, is taken for a share
//! that is not mounted: its songs stay in the index and play again once it is back.

#![forbid(unsafe_code)]

mod catalog;
mod scan;

pub use catalog::WithLocal;

use lyra_core::{Album, Artist, Artwork, AudioTraits, Track};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, OnceLock, RwLock,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
};

/// Prefix of a local song id. Catalog ids are digits and iCloud library ids start `i.`.
pub const SONG_PREFIX: &str = "local.";
pub const ALBUM_PREFIX: &str = "local-album.";
pub const ARTIST_PREFIX: &str = "local-artist.";

const UNKNOWN_ARTIST: &str = "Unknown Artist";
const UNKNOWN_ALBUM: &str = "Unknown Album";
const VARIOUS_ARTISTS: &str = "Various Artists";
const INDEX_VERSION: u32 = 1;

pub fn is_song_id(id: &str) -> bool {
    id.starts_with(SONG_PREFIX)
}

pub fn is_album_id(id: &str) -> bool {
    id.starts_with(ALBUM_PREFIX)
}

pub fn is_artist_id(id: &str) -> bool {
    id.starts_with(ARTIST_PREFIX)
}

/// Whether `id` names a local song, album or artist.
pub fn is_local_id(id: &str) -> bool {
    is_song_id(id) || is_album_id(id) || is_artist_id(id)
}

/// One audio file, as the index keeps it.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct Song {
    pub id: String,
    pub path: String,
    /// The configured folder this file was found in.
    pub root: String,
    pub size: u64,
    /// Modification time in seconds since 1970. With `size` it says whether to read the
    /// file again, and it is the song's date added.
    pub mtime: i64,
    pub title: String,
    pub artist: String,
    pub album: String,
    /// The album artist tag, when the file has one.
    #[serde(default)]
    pub album_artist: Option<String>,
    #[serde(default)]
    pub track: Option<u32>,
    #[serde(default)]
    pub disc: Option<u32>,
    #[serde(default)]
    pub year: Option<u32>,
    #[serde(default)]
    pub genre: Option<String>,
    #[serde(default)]
    pub composer: Option<String>,
    pub duration_ms: u64,
    #[serde(default)]
    pub sample_rate: Option<u32>,
    #[serde(default)]
    pub bits: Option<u8>,
    #[serde(default)]
    pub lossless: bool,
    /// File name of the cover in the art folder.
    #[serde(default)]
    pub art: Option<String>,
}

impl Song {
    fn album_id(&self) -> String {
        // Without an album artist tag, the songs of one album are the ones in one folder.
        let scope = match &self.album_artist {
            Some(artist) => fold(artist),
            None => Path::new(&self.path)
                .parent()
                .map(|dir| dir.to_string_lossy().into_owned())
                .unwrap_or_default(),
        };
        format!(
            "{ALBUM_PREFIX}{}",
            short_hash(&[&scope, "\0", &fold(&self.album)])
        )
    }
}

fn artist_id(name: &str) -> String {
    format!("{ARTIST_PREFIX}{}", short_hash(&[&fold(name)]))
}

fn song_id(path: &str) -> String {
    format!("{SONG_PREFIX}{}", short_hash(&[path]))
}

fn fold(text: &str) -> String {
    text.trim().to_lowercase()
}

fn short_hash(parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    for part in parts {
        hasher.update(part.as_bytes());
    }
    hex(&hasher.finalize()[..10])
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

#[derive(Default, Serialize, Deserialize)]
struct Config {
    folders: Vec<String>,
}

#[derive(Default, Serialize, Deserialize)]
struct Index {
    version: u32,
    songs: Vec<Song>,
}

#[derive(Default)]
struct State {
    /// None until the user changes the list: [`Library::default_folder`] then.
    folders: Option<Vec<String>>,
    songs: Vec<Song>,
    by_id: HashMap<String, usize>,
}

impl State {
    fn set_songs(&mut self, mut songs: Vec<Song>) {
        songs.sort_by(|a, b| a.path.cmp(&b.path));
        self.by_id = songs
            .iter()
            .enumerate()
            .map(|(i, song)| (song.id.clone(), i))
            .collect();
        self.songs = songs;
    }
}

/// What a scan found.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScanReport {
    pub songs: usize,
    pub added: usize,
    pub removed: usize,
    /// Files with an audio extension that could not be read.
    pub unreadable: usize,
    /// Folders that could not be read, or had songs and are now empty. Their songs are kept.
    pub offline: Vec<String>,
}

/// The local library: its folders and the songs found in them.
pub struct Library {
    config_path: PathBuf,
    data_dir: PathBuf,
    /// Scanned until the user changes the list of folders.
    default_folder: Option<String>,
    state: RwLock<State>,
    scanning: Mutex<()>,
    busy: AtomicBool,
    progress: AtomicUsize,
}

impl Library {
    /// The library of this user, loaded from disk on first use.
    pub fn shared() -> &'static Arc<Library> {
        static SHARED: OnceLock<Arc<Library>> = OnceLock::new();
        SHARED.get_or_init(|| {
            let config = dirs::config_dir().unwrap_or_else(std::env::temp_dir);
            let data = dirs::data_dir().unwrap_or_else(std::env::temp_dir);
            let mut library = Library::open(
                config.join("lyra").join("local.json"),
                data.join("lyra").join("local"),
            );
            library.default_folder = dirs::audio_dir()
                .filter(|dir| dir.is_dir())
                .and_then(|dir| dir.to_str().map(str::to_owned));
            Arc::new(library)
        })
    }

    /// A library with its folder list in `config_path` and its index and covers in `data_dir`.
    pub fn open(config_path: PathBuf, data_dir: PathBuf) -> Self {
        let folders = fs::read(&config_path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Config>(&bytes).ok())
            .map(|config| config.folders);
        let index = fs::read(data_dir.join("index.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Index>(&bytes).ok())
            .filter(|index| index.version == INDEX_VERSION)
            .unwrap_or_default();
        let mut state = State {
            folders,
            ..State::default()
        };
        state.set_songs(index.songs);
        Self {
            config_path,
            data_dir,
            default_folder: None,
            state: RwLock::new(state),
            scanning: Mutex::new(()),
            busy: AtomicBool::new(false),
            progress: AtomicUsize::new(0),
        }
    }

    fn read(&self) -> std::sync::RwLockReadGuard<'_, State> {
        self.state.read().unwrap_or_else(|e| e.into_inner())
    }

    fn write(&self) -> std::sync::RwLockWriteGuard<'_, State> {
        self.state.write().unwrap_or_else(|e| e.into_inner())
    }

    fn art_dir(&self) -> PathBuf {
        self.data_dir.join("art")
    }

    /// The folders that are scanned. For [`Library::shared`], until the user changes the list
    /// this is the system's music folder, when there is one.
    pub fn folders(&self) -> Vec<String> {
        match &self.read().folders {
            Some(folders) => folders.clone(),
            None => self.default_folder.iter().cloned().collect(),
        }
    }

    /// Adds a folder. `~` stands for the home folder. The folder has to exist now, so a
    /// share has to be mounted when it is added.
    pub fn add_folder(&self, folder: &str) -> Result<(), String> {
        let folder = folder.trim();
        if folder.is_empty() {
            return Err("Type the path of a folder.".into());
        }
        let path = match folder.strip_prefix('~') {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => dirs::home_dir()
                .ok_or("There is no home folder.")?
                .join(rest.trim_start_matches('/')),
            _ => PathBuf::from(folder),
        };
        if !path.is_absolute() {
            return Err("Type the full path, such as /mnt/music.".into());
        }
        if !path.is_dir() {
            return Err(format!("{} is not a folder.", path.display()));
        }
        let path = path
            .to_str()
            .ok_or("This folder's name is not valid text.")?
            .trim_end_matches('/')
            .to_owned();
        let path = if path.is_empty() { "/".into() } else { path };
        let mut folders = self.folders();
        if folders.contains(&path) {
            return Err("This folder is already in the list.".into());
        }
        folders.push(path);
        self.save_folders(folders).map_err(|e| e.to_string())
    }

    /// Takes a folder off the list. Its songs go at the next scan.
    pub fn remove_folder(&self, folder: &str) -> io::Result<()> {
        let mut folders = self.folders();
        folders.retain(|f| f != folder);
        self.save_folders(folders)
    }

    fn save_folders(&self, folders: Vec<String>) -> io::Result<()> {
        let config = Config { folders };
        write_json(&self.config_path, &config)?;
        self.write().folders = Some(config.folders);
        Ok(())
    }

    pub fn is_empty(&self) -> bool {
        self.read().songs.is_empty()
    }

    pub fn len(&self) -> usize {
        self.read().songs.len()
    }

    /// Whether a scan is running, and how many files it has looked at so far.
    pub fn scanning(&self) -> Option<usize> {
        self.busy
            .load(Ordering::Acquire)
            .then(|| self.progress.load(Ordering::Acquire))
    }

    /// Looks through the folders and updates the index. Blocking, and slow the first time on
    /// a network share: every new file is opened for its tags. A second call while one runs
    /// waits for it and then scans again.
    pub fn scan(&self) -> ScanReport {
        let _one_at_a_time = self.scanning.lock().unwrap_or_else(|e| e.into_inner());
        self.busy.store(true, Ordering::Release);
        self.progress.store(0, Ordering::Release);
        let report = scan::run(self);
        self.busy.store(false, Ordering::Release);
        report
    }

    fn save_index(&self, songs: &[Song]) {
        let index = Index {
            version: INDEX_VERSION,
            songs: songs.to_vec(),
        };
        if let Err(e) = write_json(&self.data_dir.join("index.json"), &index) {
            log::warn!("local library index not saved: {e}");
        }
    }

    /// Where the file of song `id` is. The file may be gone, or on a share that is not mounted.
    pub fn song_path(&self, id: &str) -> Option<PathBuf> {
        let state = self.read();
        let song = &state.songs[*state.by_id.get(id)?];
        Some(PathBuf::from(&song.path))
    }

    pub fn song(&self, id: &str) -> Option<Song> {
        let state = self.read();
        Some(state.songs[*state.by_id.get(id)?].clone())
    }

    fn artwork(&self, song: &Song) -> Option<Artwork> {
        let path = self.art_dir().join(song.art.as_deref()?);
        Some(Artwork {
            url_template: url::Url::from_file_path(path).ok()?.into(),
            width: 600,
            height: 600,
            bg_color: None,
            text_color1: None,
            text_color2: None,
        })
    }

    /// The bytes of a cover that [`Artwork::url_template`] of a local song names. None for
    /// any other address, including other `file:` ones.
    pub fn art_bytes(&self, url: &str) -> Option<Vec<u8>> {
        if !url.starts_with("file:") {
            return None;
        }
        let path = url::Url::parse(url).ok()?.to_file_path().ok()?;
        if path.parent()? != self.art_dir() {
            return None;
        }
        let name = path.file_name()?.to_str()?;
        if !name.bytes().all(|b| b.is_ascii_hexdigit()) {
            return None;
        }
        fs::read(path).ok()
    }

    fn track_of(&self, song: &Song) -> Track {
        let hi_res = song.lossless
            && (song.sample_rate.is_some_and(|rate| rate > 48_000)
                || song.bits.is_some_and(|bits| bits > 16));
        Track {
            id: song.id.clone(),
            title: song.title.clone(),
            artist: song.artist.clone(),
            album: song.album.clone(),
            album_id: Some(song.album_id()),
            artist_id: Some(artist_id(&song.artist)),
            duration_ms: song.duration_ms,
            date_added: Some(iso_date(song.mtime)),
            track_number: song.track,
            disc_number: song.disc,
            artwork: self.artwork(song),
            traits: AudioTraits {
                lossless: song.lossless,
                hi_res_lossless: hi_res,
                atmos: false,
            },
            composer: song.composer.clone(),
            genre: song.genre.clone(),
            release_date: song.year.map(|year| year.to_string()),
            in_library: true,
            ..Track::default()
        }
    }

    pub fn track(&self, id: &str) -> Option<Track> {
        self.song(id).map(|song| self.track_of(&song))
    }

    /// Every song, by artist, album, disc and track.
    pub fn tracks(&self) -> Vec<Track> {
        let state = self.read();
        let mut songs: Vec<&Song> = state.songs.iter().collect();
        songs.sort_by_cached_key(|song| {
            (
                fold(song.album_artist.as_deref().unwrap_or(&song.artist)),
                fold(&song.album),
                song.disc.unwrap_or(1),
                song.track.unwrap_or(u32::MAX),
                fold(&song.title),
            )
        });
        songs.into_iter().map(|song| self.track_of(song)).collect()
    }

    /// Every album with its songs, by artist and title.
    pub fn albums(&self) -> Vec<Album> {
        let state = self.read();
        let mut groups: BTreeMap<String, Vec<&Song>> = BTreeMap::new();
        for song in &state.songs {
            groups.entry(song.album_id()).or_default().push(song);
        }
        let mut albums: Vec<Album> = groups
            .into_iter()
            .map(|(id, songs)| self.album_of(id, songs))
            .collect();
        albums.sort_by_cached_key(|album| (fold(&album.artist), fold(&album.title)));
        albums
    }

    fn album_of(&self, id: String, mut songs: Vec<&Song>) -> Album {
        songs.sort_by_key(|song| {
            (
                song.disc.unwrap_or(1),
                song.track.unwrap_or(u32::MAX),
                song.path.as_str(),
            )
        });
        let first = songs[0];
        let artist = match &first.album_artist {
            Some(artist) => artist.clone(),
            None if songs.iter().all(|s| fold(&s.artist) == fold(&first.artist)) => {
                first.artist.clone()
            }
            None => VARIOUS_ARTISTS.to_owned(),
        };
        let tracks: Vec<Track> = songs.iter().map(|song| self.track_of(song)).collect();
        let all = |test: fn(&Track) -> bool| tracks.iter().all(test);
        Album {
            id,
            title: first.album.clone(),
            artist_id: Some(artist_id(&artist)),
            artist,
            release_year: songs.iter().filter_map(|s| s.year).max(),
            date_added: songs.iter().map(|s| s.mtime).max().map(iso_date),
            genre: songs.iter().find_map(|s| s.genre.clone()),
            artwork: songs.iter().find_map(|song| self.artwork(song)),
            traits: AudioTraits {
                lossless: all(|t| t.traits.lossless),
                hi_res_lossless: all(|t| t.traits.hi_res_lossless),
                atmos: false,
            },
            tracks,
            in_library: true,
            ..Album::default()
        }
    }

    pub fn album(&self, id: &str) -> Option<Album> {
        let state = self.read();
        let songs: Vec<&Song> = state
            .songs
            .iter()
            .filter(|song| song.album_id() == id)
            .collect();
        (!songs.is_empty()).then(|| self.album_of(id.to_owned(), songs))
    }

    /// The artists that have an album, by name, without their albums.
    pub fn artists(&self) -> Vec<Artist> {
        let mut seen = HashSet::new();
        let mut artists: Vec<Artist> = self
            .albums()
            .into_iter()
            .filter(|album| seen.insert(album.artist_id.clone()))
            .map(|album| Artist {
                id: album.artist_id.unwrap_or_default(),
                name: album.artist,
                genre: album.genre.clone(),
                genres: album.genre.into_iter().collect(),
                artwork: album.artwork,
                ..Artist::default()
            })
            .collect();
        artists.sort_by_cached_key(|artist| fold(&artist.name));
        artists
    }

    /// One artist with their albums and songs. An artist who only appears on other artists'
    /// albums has songs and no albums.
    pub fn artist(&self, id: &str) -> Option<Artist> {
        let albums: Vec<Album> = self
            .albums()
            .into_iter()
            .filter(|album| album.artist_id.as_deref() == Some(id))
            .collect();
        let mut songs: Vec<Track> = albums.iter().flat_map(|a| a.tracks.clone()).collect();
        let on_albums: HashSet<String> = songs.iter().map(|t| t.id.clone()).collect();
        songs.extend(
            self.tracks()
                .into_iter()
                .filter(|t| t.artist_id.as_deref() == Some(id) && !on_albums.contains(&t.id)),
        );
        let name = match albums.first() {
            Some(album) => album.artist.clone(),
            None => songs.first()?.artist.clone(),
        };
        let genres: Vec<String> =
            albums
                .iter()
                .filter_map(|a| a.genre.clone())
                .fold(Vec::new(), |mut all, genre| {
                    if !all.contains(&genre) {
                        all.push(genre);
                    }
                    all
                });
        Some(Artist {
            id: id.to_owned(),
            name,
            genre: genres.first().cloned(),
            genres,
            artwork: albums
                .iter()
                .find_map(|a| a.artwork.clone())
                .or_else(|| songs.iter().find_map(|t| t.artwork.clone())),
            top_songs: songs,
            albums,
            ..Artist::default()
        })
    }

    /// Songs, albums and artists whose names contain every word of `query`.
    pub fn search(&self, query: &str) -> (Vec<Track>, Vec<Album>, Vec<Artist>) {
        const MOST: usize = 25;
        let words: Vec<String> = query.split_whitespace().map(fold).collect();
        if words.is_empty() {
            return Default::default();
        }
        let hit = |fields: &[&str]| {
            let text = fields.iter().map(|f| fold(f)).collect::<Vec<_>>().join(" ");
            words.iter().all(|word| text.contains(word.as_str()))
        };
        let mut tracks = self.tracks();
        tracks.retain(|t| hit(&[&t.title, &t.artist, &t.album]));
        tracks.truncate(MOST);
        let mut albums = self.albums();
        albums.retain(|a| hit(&[&a.title, &a.artist]));
        albums.truncate(MOST);
        let mut artists = self.artists();
        artists.retain(|a| hit(&[&a.name]));
        artists.truncate(MOST);
        (tracks, albums, artists)
    }
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let dir = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(dir)?;
    let bytes = serde_json::to_vec(value).map_err(io::Error::other)?;
    // Written beside the file and moved over it, so a crash leaves the old one whole.
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, bytes)?;
    fs::rename(tmp, path)
}

/// `YYYY-MM-DDTHH:MM:SSZ` for seconds since 1970, the shape of Apple's `dateAdded`.
fn iso_date(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let rest = secs.rem_euclid(86_400);
    // Days to a date in the Gregorian calendar (Howard Hinnant's `civil_from_days`).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3600,
        rest % 3600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_are_iso_8601() {
        assert_eq!(iso_date(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso_date(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(iso_date(1_798_329_599), "2026-12-26T23:59:59Z");
    }

    #[test]
    fn ids_tell_local_things_apart_from_apple_ones() {
        assert!(is_song_id(&song_id("/music/a.flac")));
        assert!(is_local_id(&artist_id("Nina Simone")));
        assert!(!is_local_id("1440857781"));
        assert!(!is_local_id("i.AbCd1234"));
        assert!(!is_local_id("l.AbCd1234"));
        assert_eq!(artist_id("Nina Simone"), artist_id("  nina simone "));
    }
}
