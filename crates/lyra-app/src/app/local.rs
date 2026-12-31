//! Music on this computer: the folders in Settings and the scans of them.

use lyra_local::{Library, ScanReport};
use rune::TextEdit;

use super::{Load, Lyra};

/// What Settings shows for the local library.
#[derive(Default)]
pub struct LocalUi {
    /// The folder path being typed.
    pub input: TextEdit,
    pub error: Option<String>,
    pub scanning: bool,
    /// Asked for while a scan ran, so another one follows it.
    again: bool,
    pub folders: Vec<String>,
    pub songs: usize,
    /// Folders the last scan could not read. Their songs are kept.
    pub offline: Vec<String>,
}

impl Lyra {
    /// Whether Albums, Songs and Artists show only the music from the local folders.
    pub fn local_only(&self) -> bool {
        self.lib_view_cache.borrow().local_only()
    }

    pub fn toggle_local_only(&mut self) {
        let on = !self.local_only();
        self.lib_view_cache.get_mut().set_local_only(on);
    }

    /// Opens Songs, Albums or Artists with only the music from the local folders.
    pub fn show_local(&mut self, tab: super::LibTab) {
        self.lib_view_cache.get_mut().set_local_only(true);
        self.go(super::Page::Library(tab));
    }

    /// Whether this launch has a local library. Mock and headless mock runs do not read the
    /// user's folders.
    pub fn has_local_library(&self) -> bool {
        !self.be.mock
    }

    /// Reads the folder list and starts the first scan.
    pub(super) fn boot_local_library(&mut self) {
        if !self.has_local_library() {
            return;
        }
        let library = Library::shared();
        self.local.folders = library.folders();
        self.local.songs = library.len();
        if self.offline_mode {
            self.show_local_music_offline();
        }
        self.scan_local_library(false);
    }

    /// In Offline Mode the library lists are not asked for again, so the local music is put
    /// into them here: beside what was loaded while online, or alone.
    fn show_local_music_offline(&mut self) {
        fn put<T>(list: &mut Load<Vec<T>>, ours: Vec<T>, id: fn(&T) -> &str) {
            if ours.is_empty() && list.ready().is_none() {
                return;
            }
            let mut all = match std::mem::take(list) {
                Load::Ready(all) => all,
                _ => Vec::new(),
            };
            all.retain(|item| !lyra_local::is_local_id(id(item)));
            all.extend(ours);
            *list = Load::Ready(all);
        }
        let library = Library::shared();
        put(&mut self.lib_songs, library.tracks(), |t| &t.id);
        put(&mut self.lib_albums, library.albums(), |a| &a.id);
        put(&mut self.lib_artists, library.artists(), |a| &a.id);
        self.lib_view_cache.get_mut().clear();
    }

    /// Looks through the folders again. `notify` says what was found in a toast.
    pub fn scan_local_library(&mut self, notify: bool) {
        if !self.has_local_library() {
            return;
        }
        if self.local.scanning {
            self.local.again = true;
            return;
        }
        self.local.scanning = true;
        self.spawn(
            "local library scan",
            |_| Library::shared().scan(),
            move |s, report| {
                s.local_scan_done(&report, notify);
                true
            },
        );
    }

    fn local_scan_done(&mut self, report: &ScanReport, notify: bool) {
        self.local.scanning = false;
        self.local.songs = report.songs;
        self.local.offline.clone_from(&report.offline);
        if report.added > 0 || report.removed > 0 {
            self.local_library_changed();
        }
        if std::mem::take(&mut self.local.again) {
            self.scan_local_library(notify);
        } else if notify {
            self.show_toast(match (report.added, report.removed) {
                (0, 0) => "Local music is up to date".to_owned(),
                (added, 0) => format!("Added {}", songs(added)),
                (0, removed) => format!("Removed {}", songs(removed)),
                (added, removed) => format!("Added {}, removed {removed}", songs(added)),
            });
        }
    }

    /// Loads the library lists again, and forgets the local pages that were open before.
    fn local_library_changed(&mut self) {
        self.albums.retain(|id, _| !lyra_local::is_album_id(id));
        self.artists.retain(|id, _| !lyra_local::is_artist_id(id));
        self.lib_artist_detail
            .retain(|id, _| !lyra_local::is_artist_id(id));
        if self.offline_mode {
            self.show_local_music_offline();
            return;
        }
        self.library_changed();
        let force = std::mem::replace(&mut self.startup.force_refresh, true);
        self.load_recent();
        self.load_library_albums();
        self.load_library_artists();
        self.load_library_songs();
        self.startup.force_refresh = force;
        self.ensure_page(&self.page.clone());
    }

    pub fn add_local_folder(&mut self) {
        let typed = self.local.input.text.to_string();
        match Library::shared().add_folder(&typed) {
            Ok(()) => {
                self.local.input = TextEdit::default();
                self.local.error = None;
                self.local.folders = Library::shared().folders();
                self.scan_local_library(true);
            }
            Err(why) => self.local.error = Some(why),
        }
    }

    pub fn remove_local_folder(&mut self, folder: &str) {
        match Library::shared().remove_folder(folder) {
            Ok(()) => {
                self.local.error = None;
                self.local.folders = Library::shared().folders();
                self.scan_local_library(true);
            }
            Err(e) => self.local.error = Some(format!("The folder list was not saved: {e}")),
        }
    }
}

fn songs(count: usize) -> String {
    if count == 1 {
        "1 song".to_owned()
    } else {
        format!("{count} songs")
    }
}
