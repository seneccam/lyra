//! Finding audio files in the folders and reading their tags and covers.

use crate::{Library, ScanReport, Song, UNKNOWN_ALBUM, UNKNOWN_ARTIST, hex, song_id};
use lofty::{
    file::{AudioFile, FileType, TaggedFileExt},
    picture::PictureType,
    tag::{Accessor, ItemKey, Tag},
};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    fs,
    path::{Path, PathBuf},
    sync::atomic::Ordering,
    time::UNIX_EPOCH,
};

/// What the player can decode. Opus and multichannel files are not among them.
const EXTENSIONS: &[&str] = &["m4a", "mp3", "flac", "wav", "ogg", "oga", "aif", "aiff"];
/// A cover image beside the songs, for files without an embedded one.
const COVER_NAMES: &[&str] = &["cover", "folder", "front", "album", "albumart"];
const COVER_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp"];
const MAX_COVER_BYTES: u64 = 32 << 20;
const MAX_DEPTH: usize = 24;
/// New files between two saves of the index, so closing the app during a long first scan of a
/// share does not lose it all.
const SAVE_EVERY: usize = 500;

pub(crate) fn run(library: &Library) -> ScanReport {
    let folders = library.folders();
    let old: HashMap<String, Song> = library
        .read()
        .songs
        .iter()
        .map(|song| (song.path.clone(), song.clone()))
        .collect();
    let mut report = ScanReport::default();
    let mut next: Vec<Song> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut covers = Covers {
        dir: library.art_dir(),
        beside: HashMap::new(),
    };
    let mut unsaved = 0;
    for root in &folders {
        let (files, readable) = audio_files(Path::new(root));
        let had_songs = old.values().any(|song| &song.root == root);
        if had_songs && (!readable || files.is_empty()) {
            log::info!("local folder {root} is not available; keeping its songs");
            report.offline.push(root.clone());
            next.extend(
                old.values()
                    .filter(|song| &song.root == root && seen.insert(song.path.clone()))
                    .cloned(),
            );
            continue;
        }
        if !readable {
            report.offline.push(root.clone());
        }
        for path in files {
            library.progress.fetch_add(1, Ordering::AcqRel);
            let Some(text) = path.to_str() else {
                report.unreadable += 1;
                continue;
            };
            if !seen.insert(text.to_owned()) {
                continue;
            }
            let Ok(meta) = fs::metadata(&path) else {
                report.unreadable += 1;
                continue;
            };
            let mtime = meta
                .modified()
                .ok()
                .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |since| since.as_secs() as i64);
            if let Some(known) = old.get(text)
                && known.size == meta.len()
                && known.mtime == mtime
            {
                let mut song = known.clone();
                song.root.clone_from(root);
                next.push(song);
                continue;
            }
            match read_song(&path, text, root, meta.len(), mtime, &mut covers) {
                Some(song) => {
                    report.added += usize::from(!old.contains_key(text));
                    next.push(song);
                    unsaved += 1;
                    if unsaved >= SAVE_EVERY {
                        unsaved = 0;
                        // What is not looked at yet stays as it was.
                        let mut so_far = next.clone();
                        so_far.extend(
                            old.values()
                                .filter(|song| !seen.contains(&song.path))
                                .cloned(),
                        );
                        library.save_index(&so_far);
                        library.write().set_songs(so_far);
                    }
                }
                None => report.unreadable += 1,
            }
        }
    }
    report.removed = old.keys().filter(|path| !seen.contains(*path)).count();
    report.songs = next.len();
    remove_unused_covers(&covers.dir, &next);
    library.save_index(&next);
    library.write().set_songs(next);
    report
}

/// Every audio file under `root`, and whether `root` itself could be read.
fn audio_files(root: &Path) -> (Vec<PathBuf>, bool) {
    let mut files = Vec::new();
    let mut visited: HashSet<PathBuf> = HashSet::new();
    let mut pending = vec![(root.to_path_buf(), 0usize)];
    let mut readable = false;
    while let Some((dir, depth)) = pending.pop() {
        // A link back up the tree would otherwise never end.
        if let Ok(real) = fs::canonicalize(&dir)
            && !visited.insert(real)
        {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        if depth == 0 {
            readable = true;
        }
        for entry in entries.flatten() {
            let path = entry.path();
            let hidden = entry.file_name().to_string_lossy().starts_with('.');
            // Follows links, so a linked folder or file counts.
            let Ok(meta) = fs::metadata(&path) else {
                continue;
            };
            if hidden {
                continue;
            }
            if meta.is_dir() {
                if depth < MAX_DEPTH {
                    pending.push((path, depth + 1));
                }
            } else if meta.is_file() && has_extension(&path, EXTENSIONS) {
                files.push(path);
            }
        }
    }
    files.sort();
    (files, readable)
}

fn has_extension(path: &Path, any_of: &[&str]) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| any_of.iter().any(|known| ext.eq_ignore_ascii_case(known)))
}

struct Covers {
    dir: PathBuf,
    /// The cover image file in each folder looked at so far.
    beside: HashMap<PathBuf, Option<String>>,
}

impl Covers {
    /// Keeps `bytes` under the hash of its content, so the songs of an album share one file.
    fn keep(&self, bytes: &[u8]) -> Option<String> {
        if bytes.is_empty() {
            return None;
        }
        let name = hex(&Sha256::digest(bytes)[..16]);
        let path = self.dir.join(&name);
        if !path.exists() {
            fs::create_dir_all(&self.dir).ok()?;
            fs::write(&path, bytes).ok()?;
        }
        Some(name)
    }

    fn beside(&mut self, song: &Path) -> Option<String> {
        let dir = song.parent()?.to_path_buf();
        if let Some(known) = self.beside.get(&dir) {
            return known.clone();
        }
        let image = fs::read_dir(&dir).ok().and_then(|entries| {
            let mut images: Vec<PathBuf> = entries
                .flatten()
                .map(|entry| entry.path())
                .filter(|path| has_extension(path, COVER_EXTENSIONS))
                .filter(|path| {
                    path.file_stem()
                        .and_then(|stem| stem.to_str())
                        .is_some_and(|stem| {
                            COVER_NAMES
                                .iter()
                                .any(|name| stem.eq_ignore_ascii_case(name))
                        })
                })
                .collect();
            images.sort();
            images.into_iter().next()
        });
        let kept = image
            .filter(|path| fs::metadata(path).is_ok_and(|meta| meta.len() <= MAX_COVER_BYTES))
            .and_then(|path| fs::read(path).ok())
            .and_then(|bytes| self.keep(&bytes));
        self.beside.insert(dir, kept.clone());
        kept
    }
}

fn remove_unused_covers(dir: &Path, songs: &[Song]) {
    let used: HashSet<&str> = songs
        .iter()
        .filter_map(|song| song.art.as_deref())
        .collect();
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !used.contains(entry.file_name().to_string_lossy().as_ref()) {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn text(value: Option<std::borrow::Cow<'_, str>>) -> Option<String> {
    value
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

fn read_song(
    path: &Path,
    path_text: &str,
    root: &str,
    size: u64,
    mtime: i64,
    covers: &mut Covers,
) -> Option<Song> {
    let file = match lofty::read_from_path(path) {
        Ok(file) => file,
        Err(e) => {
            log::debug!("{path_text} skipped: {e}");
            return None;
        }
    };
    let properties = file.properties();
    let tag: Option<&Tag> = file.primary_tag().or_else(|| file.first_tag());
    let from_tag = |key: ItemKey| {
        tag.and_then(|tag| tag.get_string(key))
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    };
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let embedded = tag.and_then(|tag| {
        let pictures = tag.pictures();
        pictures
            .iter()
            .find(|picture| picture.pic_type() == PictureType::CoverFront)
            .or_else(|| pictures.first())
            .and_then(|picture| covers.keep(picture.data()))
    });
    let art = embedded.or_else(|| covers.beside(path));
    let lossless = match file.file_type() {
        FileType::Flac | FileType::Wav | FileType::Aiff => true,
        // ALAC says how many bits a sample has; AAC in the same container does not.
        FileType::Mp4 => properties.bit_depth().is_some(),
        _ => false,
    };
    Some(Song {
        id: song_id(path_text),
        path: path_text.to_owned(),
        root: root.to_owned(),
        size,
        mtime,
        title: text(tag.and_then(|tag| tag.title())).unwrap_or(stem),
        artist: text(tag.and_then(|tag| tag.artist())).unwrap_or_else(|| UNKNOWN_ARTIST.into()),
        album: text(tag.and_then(|tag| tag.album())).unwrap_or_else(|| UNKNOWN_ALBUM.into()),
        album_artist: from_tag(ItemKey::AlbumArtist),
        track: tag.and_then(|tag| tag.track()),
        disc: tag.and_then(|tag| tag.disk()),
        year: tag
            .and_then(|tag| tag.date())
            .map(|date| u32::from(date.year)),
        genre: text(tag.and_then(|tag| tag.genre())),
        composer: from_tag(ItemKey::Composer),
        duration_ms: properties.duration().as_millis() as u64,
        sample_rate: properties.sample_rate(),
        bits: properties.bit_depth(),
        lossless,
        art,
    })
}
