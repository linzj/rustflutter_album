//! What the album is: a folder, the photographs found in it, and the pipeline
//! turning them into pictures.
//!
//! The Dart original called this `MainViewModel` and made it a `ChangeNotifier`
//! that the page listened to. There is no notifier here because there is
//! nothing to notify: the frame loop asks this object what changed, once per
//! frame, in [`Album::pump`]. That inversion is the whole difference between
//! the two designs, and it comes from the same place the grid's virtualisation
//! does -- the framework already runs a loop, so a second mechanism for "tell
//! me when something happens" would be a second answer to a question that is
//! already answered.

use std::path::PathBuf;
use std::sync::mpsc;

use crate::map::MapModel;
use crate::native;
use crate::scanner::{Scan, Scanner};
use crate::thumbnails::Thumbnails;
use crate::viewer::Viewer;

/// The album's model. Owned by the application, read while building.
pub struct Album {
    /// Every photograph found, in the order the walk produced them.
    pub photos: Vec<PathBuf>,
    /// The line under the toolbar. The original's wording, so that the two
    /// applications say the same thing at the same moment.
    pub status: String,
    pub folder: Option<PathBuf>,
    pub thumbnails: Thumbnails,
    /// The full-image viewer. Closed until a thumbnail is tapped, and while it
    /// is closed it costs a handful of `None`s.
    pub viewer: Viewer,
    /// The travel map: where the photographs were taken. Fed the same photo
    /// list the grid shows, once the walk that found it finishes.
    pub map: MapModel,
    /// Whether the map page is showing instead of the grid. A model field
    /// rather than page state so the headless render can open on it.
    pub map_mode: bool,

    scanner: Scanner,
    scan: Option<Scan>,
    /// The folder picker, if one is on screen. It is a channel rather than a
    /// call because the dialog blocks until it is dismissed, and the UI thread
    /// has frames to draw in the meantime.
    picking: Option<mpsc::Receiver<Option<PathBuf>>>,
}

impl Album {
    pub fn new() -> Album {
        Album {
            photos: Vec::new(),
            status: String::from("请选择一个文件夹"),
            folder: None,
            thumbnails: Thumbnails::with_default_workers(),
            viewer: Viewer::new(),
            map: MapModel::new(),
            map_mode: false,
            scanner: Scanner::new(),
            scan: None,
            picking: None,
        }
    }

    /// Collects everything the background threads produced since the last
    /// frame. Returns whether anything changed, which is what decides if the
    /// page is rebuilt.
    ///
    /// Called once per frame from `begin_frame`, before any building, so that
    /// a build sees a settled model rather than one moving underneath it.
    pub fn pump(&mut self) -> bool {
        let mut changed = false;

        if let Some(picking) = &self.picking {
            match picking.try_recv() {
                Ok(Some(folder)) => {
                    self.picking = None;
                    self.open(folder);
                    changed = true;
                }
                // Cancelled, or the dialog could not be shown. Either way there
                // is no folder and nothing on screen changes.
                Ok(None) | Err(mpsc::TryRecvError::Disconnected) => {
                    self.picking = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        if let Some(scan) = &mut self.scan {
            let before = self.photos.len();
            let finished = scan.drain(&mut self.photos);
            if self.photos.len() != before {
                self.status = format!("已找到 {} 张图片…", self.photos.len());
                changed = true;
            }
            if finished {
                self.scan = None;
                self.status = if self.photos.is_empty() {
                    String::from("该文件夹下未找到图片")
                } else {
                    format!("完成：共 {} 张图片", self.photos.len())
                };
                // The walk is done, so the map can start: it reads the same
                // list the grid shows, subfolders and all.
                if !self.photos.is_empty() {
                    self.map.start(self.photos.clone());
                }
                changed = true;
            }
        }

        // The map's own pipelines: EXIF, routes, tiles.
        if self.map.pump() {
            changed = true;
        }

        // A decode that landed is a cell that can stop showing a placeholder.
        if self.thumbnails.collect() > 0 {
            changed = true;
        }

        // And the viewer's own decode, which is one photograph rather than a
        // screenful but is the same arrangement: bytes on a channel, turned
        // into an engine image here because here is the UI thread.
        if self.viewer.pump() {
            changed = true;
        }

        changed
    }

    /// Opens the photograph at `index` in the full-image viewer.
    ///
    /// Out of range does nothing, which is what a tap on the empty part of a
    /// short last row produces.
    pub fn open_viewer(&mut self, index: usize) {
        let Some(path) = self.photos.get(index) else {
            return;
        };
        self.viewer.open(index, path.clone());
    }

    /// Moves the viewer `delta` photographs along, if it is open.
    pub fn step_viewer(&mut self, delta: isize) {
        self.viewer.step(delta, &self.photos);
    }

    /// Whether anything is still running. While this is true the application
    /// asks for another frame; when it goes false the engine goes idle and a
    /// finished album costs nothing to keep on screen.
    pub fn is_busy(&self) -> bool {
        self.scan.is_some()
            || self.picking.is_some()
            || self.thumbnails.is_busy()
            || self.viewer.is_busy()
            || self.map.is_busy()
    }

    pub fn is_scanning(&self) -> bool {
        self.scan.is_some()
    }

    /// Opens the system folder picker, unless one is already up.
    ///
    /// The dialog runs its own modal loop, so it gets a thread of its own and
    /// answers through a channel. Blocking the UI thread instead would freeze
    /// the album behind the dialog -- which is what the Dart version does, and
    /// is visible when you drag the dialog across the window.
    pub fn pick_folder(&mut self) {
        if self.picking.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name(String::from("album.picker"))
            .spawn(move || {
                let _ = sender.send(native::pick_folder());
            });
        if spawned.is_ok() {
            self.picking = Some(receiver);
        }
    }

    /// Scans `root`, replacing whatever was on screen.
    ///
    /// Starting a scan cancels the one before it, so opening a folder while a
    /// large one is still walking does not interleave the two.
    pub fn open(&mut self, root: PathBuf) {
        self.photos.clear();
        self.thumbnails.clear();
        // The viewer holds an index into the list that is about to be emptied,
        // so it goes with it. So does the map: its stops are the old folder's.
        self.viewer.close();
        self.map = MapModel::new();
        self.status = String::from("正在扫描…");
        self.folder = Some(root.clone());
        self.scan = Some(self.scanner.start(root));
    }

    /// Blocks until the current scan finishes, for the headless render.
    ///
    /// Nothing in a windowed run calls this: there the scan reports in batches
    /// and each batch is a frame. A single-frame render has no next frame to
    /// put the results in, so it waits -- the same bargain
    /// `painting::wait_for_images` makes for decoding.
    pub fn wait_for_scan(&mut self, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        while self.scan.is_some() && std::time::Instant::now() < deadline {
            self.pump();
            std::thread::yield_now();
        }
    }

    /// Blocks until every queued decode has landed, for the headless render.
    pub fn wait_for_thumbnails(&mut self, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        while self.thumbnails.is_busy() && std::time::Instant::now() < deadline {
            self.thumbnails.collect();
            std::thread::yield_now();
        }
        self.thumbnails.collect();
    }

    /// Blocks until the open photograph has been decoded, for the headless
    /// render. A full frame is a second's work, so this is the longest of the
    /// three waits and the one most worth having a deadline on.
    pub fn wait_for_viewer(&mut self, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        while self.viewer.is_busy() && std::time::Instant::now() < deadline {
            self.viewer.pump();
            std::thread::yield_now();
        }
        self.viewer.pump();
    }

    /// Blocks until the map's pipelines have settled -- EXIF read, routes
    /// planned, the tiles in flight delivered -- for the headless render.
    /// Tiles beyond the deadline simply do not appear, which is the same
    /// bargain the thumbnails make.
    pub fn wait_for_map(&mut self, timeout: std::time::Duration) {
        let deadline = std::time::Instant::now() + timeout;
        while self.map.loading() && !self.map.playing && std::time::Instant::now() < deadline {
            self.pump();
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        self.map.pump();
    }
}

impl Default for Album {
    fn default() -> Album {
        Album::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_album_is_idle_and_says_so() {
        let album = Album::new();
        assert!(!album.is_busy(), "nothing has been asked for yet");
        assert_eq!(album.status, "请选择一个文件夹");
    }

    #[test]
    fn opening_a_folder_reports_what_is_in_it() {
        let root = std::env::temp_dir().join("rustflutter_album_model_test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp dir");
        for index in 0..3 {
            std::fs::write(root.join(format!("{index}.png")), b"x").expect("write");
        }

        let mut album = Album::new();
        album.open(root.clone());
        assert_eq!(album.status, "正在扫描…");
        assert!(album.is_busy());

        album.wait_for_scan(std::time::Duration::from_secs(10));
        assert_eq!(album.photos.len(), 3, "{:?}", album.photos);
        assert_eq!(album.status, "完成：共 3 张图片");
        assert!(!album.is_scanning());

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_folder_with_no_photographs_says_that_rather_than_nothing() {
        let root = std::env::temp_dir().join("rustflutter_album_empty_test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp dir");
        std::fs::write(root.join("readme.txt"), b"x").expect("write");

        let mut album = Album::new();
        album.open(root.clone());
        album.wait_for_scan(std::time::Duration::from_secs(10));

        assert!(album.photos.is_empty());
        assert_eq!(album.status, "该文件夹下未找到图片");

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn opening_a_second_folder_forgets_the_first() {
        let root = std::env::temp_dir().join("rustflutter_album_reopen_test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("temp dir");
        std::fs::write(root.join("a.png"), b"x").expect("write");

        let mut album = Album::new();
        album.open(root.clone());
        album.wait_for_scan(std::time::Duration::from_secs(10));
        assert_eq!(album.photos.len(), 1);

        // The empty one: if the first scan's results survived, this would still
        // report one photograph.
        let other = std::env::temp_dir().join("rustflutter_album_reopen_other");
        let _ = std::fs::remove_dir_all(&other);
        std::fs::create_dir_all(&other).expect("temp dir");
        album.open(other.clone());
        assert!(
            album.photos.is_empty(),
            "the previous folder's photos were kept"
        );
        album.wait_for_scan(std::time::Duration::from_secs(10));
        assert_eq!(album.status, "该文件夹下未找到图片");

        let _ = std::fs::remove_dir_all(&root);
        let _ = std::fs::remove_dir_all(&other);
    }
}
