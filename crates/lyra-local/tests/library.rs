//! Scans of real files in a temporary folder.

use lofty::{
    config::WriteOptions,
    tag::{Accessor, ItemKey, Tag, TagExt, TagType},
};
use lyra_core::Catalog;
use lyra_local::{Library, WithLocal};
use std::{fs, path::Path, sync::Arc};

/// One second of silence: 16-bit stereo PCM at 44.1 kHz.
fn write_wav(path: &Path) {
    let (rate, channels, bits) = (44_100u32, 2u16, 16u16);
    let data = vec![0u8; (rate * u32::from(channels) * u32::from(bits) / 8) as usize];
    let mut wav = Vec::new();
    wav.extend(b"RIFF");
    wav.extend((36 + data.len() as u32).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16u32.to_le_bytes());
    wav.extend(1u16.to_le_bytes());
    wav.extend(channels.to_le_bytes());
    wav.extend(rate.to_le_bytes());
    wav.extend((rate * u32::from(channels) * u32::from(bits) / 8).to_le_bytes());
    wav.extend((channels * bits / 8).to_le_bytes());
    wav.extend(bits.to_le_bytes());
    wav.extend(b"data");
    wav.extend((data.len() as u32).to_le_bytes());
    wav.extend(data);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, wav).unwrap();
}

fn song(
    path: &Path,
    title: &str,
    artist: &str,
    album: &str,
    track: u32,
    album_artist: Option<&str>,
) {
    write_wav(path);
    let mut tag = Tag::new(TagType::Id3v2);
    tag.set_title(title.into());
    tag.set_artist(artist.into());
    tag.set_album(album.into());
    tag.set_track(track);
    if let Some(name) = album_artist {
        tag.insert_text(ItemKey::AlbumArtist, name.into());
    }
    tag.save_to_path(path, WriteOptions::default()).unwrap();
}

fn library(home: &Path, folders: &[&Path]) -> Library {
    let library = Library::open(home.join("local.json"), home.join("data"));
    for folder in folders {
        library.add_folder(folder.to_str().unwrap()).unwrap();
    }
    library
}

#[test]
fn a_scan_finds_songs_albums_and_artists() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    song(
        &music.join("Blue/01 one.wav"),
        "One",
        "Ada",
        "Blue",
        1,
        None,
    );
    song(
        &music.join("Blue/02 two.wav"),
        "Two",
        "Ada",
        "Blue",
        2,
        None,
    );
    song(
        &music.join("Mix/a.wav"),
        "Here",
        "Ada",
        "Mix",
        1,
        Some("Various Artists"),
    );
    song(
        &music.join("Mix/b.wav"),
        "There",
        "Bo",
        "Mix",
        2,
        Some("Various Artists"),
    );
    write_wav(&music.join("loose/untagged song.wav"));
    fs::write(music.join("Blue/cover.jpg"), b"not really a picture").unwrap();
    fs::write(music.join("notes.txt"), b"not music").unwrap();
    write_wav(&music.join(".hidden/skipped.wav"));

    let library = library(tmp.path(), &[&music]);
    let report = library.scan();
    assert_eq!((report.songs, report.added, report.removed), (5, 5, 0));
    assert_eq!(report.unreadable, 0);
    assert!(report.offline.is_empty());

    let albums = library.albums();
    let titles: Vec<&str> = albums.iter().map(|a| a.title.as_str()).collect();
    assert_eq!(titles, ["Blue", "Unknown Album", "Mix"]);
    let blue = &albums[0];
    assert_eq!(blue.artist, "Ada");
    assert_eq!(blue.tracks.len(), 2);
    assert_eq!(blue.tracks[1].title, "Two");
    assert_eq!(blue.tracks[1].duration_ms, 1000);
    assert!(blue.traits.lossless);
    let cover = blue.artwork.as_ref().expect("the cover beside the songs");
    assert_eq!(
        library.art_bytes(&cover.url_template).as_deref(),
        Some(&b"not really a picture"[..])
    );
    assert_eq!(albums[2].artist, "Various Artists");
    assert_eq!(albums[2].tracks.len(), 2);

    let untagged = &albums[1].tracks[0];
    assert_eq!(untagged.title, "untagged song");
    assert_eq!(untagged.artist, "Unknown Artist");

    let names: Vec<String> = library.artists().into_iter().map(|a| a.name).collect();
    assert_eq!(names, ["Ada", "Unknown Artist", "Various Artists"]);

    // Bo has no album of their own but their name on a song still opens a page.
    let bo_id = albums[2].tracks[1].artist_id.clone().unwrap();
    let bo = library.artist(&bo_id).unwrap();
    assert_eq!(bo.name, "Bo");
    assert!(bo.albums.is_empty());
    assert_eq!(bo.top_songs.len(), 1);

    let one = &blue.tracks[0];
    assert!(lyra_local::is_song_id(&one.id));
    assert_eq!(
        library.song_path(&one.id).unwrap(),
        music.join("Blue/01 one.wav")
    );
    assert_eq!(library.album(&blue.id).unwrap().tracks.len(), 2);

    let (songs, found_albums, artists) = library.search("ada blue");
    assert_eq!(songs.len(), 2);
    assert_eq!(found_albums.len(), 1);
    assert!(artists.is_empty());
}

#[test]
fn the_index_survives_a_restart_and_follows_the_files() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    song(&music.join("a.wav"), "A", "Ada", "Blue", 1, None);
    song(&music.join("b.wav"), "B", "Ada", "Blue", 2, None);
    library(tmp.path(), &[&music]).scan();

    let again = Library::open(tmp.path().join("local.json"), tmp.path().join("data"));
    assert_eq!(again.len(), 2, "loaded from the index without a scan");
    assert_eq!(again.folders(), [music.to_str().unwrap()]);

    fs::remove_file(music.join("b.wav")).unwrap();
    song(&music.join("c.wav"), "C", "Ada", "Blue", 3, None);
    let report = again.scan();
    assert_eq!((report.songs, report.added, report.removed), (2, 1, 1));
    let titles: Vec<String> = again.tracks().into_iter().map(|t| t.title).collect();
    assert_eq!(titles, ["A", "C"]);
}

#[test]
fn a_share_that_is_not_mounted_keeps_its_songs() {
    let tmp = tempfile::tempdir().unwrap();
    let (here, share) = (tmp.path().join("here"), tmp.path().join("share"));
    song(&here.join("a.wav"), "A", "Ada", "Blue", 1, None);
    song(&share.join("b.wav"), "B", "Bo", "Red", 1, None);
    let library = library(tmp.path(), &[&here, &share]);
    assert_eq!(library.scan().songs, 2);

    // An unmounted share is an empty folder, or no folder at all.
    fs::remove_file(share.join("b.wav")).unwrap();
    let report = library.scan();
    assert_eq!((report.songs, report.removed), (2, 0));
    assert_eq!(report.offline, [share.to_str().unwrap()]);
    fs::remove_dir(&share).unwrap();
    assert_eq!(library.scan().songs, 2);

    // Taking the folder off the list is how its songs go.
    library.remove_folder(share.to_str().unwrap()).unwrap();
    let report = library.scan();
    assert_eq!((report.songs, report.removed), (1, 1));
}

#[test]
fn folders_are_checked_when_added() {
    let tmp = tempfile::tempdir().unwrap();
    let library = library(tmp.path(), &[]);
    assert!(library.add_folder("").is_err());
    assert!(library.add_folder("music").is_err());
    assert!(
        library
            .add_folder(tmp.path().join("missing").to_str().unwrap())
            .is_err()
    );
    let folder = format!("{}/", tmp.path().display());
    library.add_folder(&folder).unwrap();
    assert_eq!(library.folders(), [tmp.path().to_str().unwrap()]);
    assert!(library.add_folder(&folder).is_err(), "already in the list");
}

#[test]
fn the_catalog_adds_local_music_to_the_library() {
    let tmp = tempfile::tempdir().unwrap();
    let music = tmp.path().join("music");
    song(&music.join("a.wav"), "A", "Ada", "Blue", 1, None);
    let library = Arc::new(library(tmp.path(), &[&music]));
    library.scan();
    let apple = Arc::new(lyra_core::mock::MockCatalog::default());
    let (their_songs, their_albums) = (
        apple.library_songs(0).unwrap().len(),
        apple.library_albums().unwrap().len(),
    );
    let catalog = WithLocal::new(apple, library.clone());

    let songs = catalog.library_songs(0).unwrap();
    assert_eq!(songs.len(), their_songs + 1);
    let ours = songs.last().unwrap();
    assert_eq!(ours.title, "A");
    assert_eq!(catalog.library_albums().unwrap().len(), their_albums + 1);

    assert_eq!(catalog.song(&ours.id).unwrap().title, "A");
    let album = catalog.album(ours.album_id.as_deref().unwrap()).unwrap();
    assert_eq!(album.title, "Blue");
    let artist = catalog.artist(ours.artist_id.as_deref().unwrap()).unwrap();
    assert_eq!(artist.name, "Ada");
    assert!(catalog.lyrics(&ours.id).is_err());
    assert!(catalog.station_for_song(&ours.id).is_err());

    let mut paged = 0;
    catalog
        .library_songs_paged(&mut |page| {
            paged += page.len();
            true
        })
        .unwrap();
    assert_eq!(paged, their_songs + 1);

    assert_eq!(catalog.search("blue").unwrap().albums[0].title, "Blue");
    assert!(
        catalog.image("file:///etc/passwd").is_err(),
        "only covers of the local library are read from disk"
    );
}
