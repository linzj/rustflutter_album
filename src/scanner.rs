//! Walking a folder for photographs, off the UI thread.
//!
//! The contract is the original's: a recursive enumeration that reports what it
//! finds in batches while it is still running, so the grid starts filling in
//! immediately instead of after the last directory. On a network share or a
//! phone backup with a hundred thousand files that is the difference between an
//! application that looks alive and one that looks hung.
//!
//! What replaced what: the Dart version spawned an `Isolate` and passed batches
//! over a `SendPort`, killing the isolate to cancel. Here it is a thread and an
//! `mpsc` channel, and cancellation is a generation counter the walk reads --
//! nothing is killed, the walk notices it has been superseded and returns. That
//! is the safer half of the trade: `Isolate.kill(immediate)` can stop a walk
//! anywhere, including between an allocation and the send that would have
//! handed it over.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;

/// How many paths accumulate before a batch is handed over. Small enough that
/// the first photographs appear almost at once, large enough that a folder of
/// 100k files is 400 sends rather than 100k.
const BATCH: usize = 256;

/// The extensions worth opening, matching the original's list exactly -- the
/// point of comparison is the same folder producing the same count.
const IMAGE_EXTENSIONS: &[&str] = &[
    "jpg", "jpeg", "jpe", "png", "gif", "bmp", "webp", "tif", "tiff", "ico", "heic", "heif",
];

/// Whether a path is one of the image types the album shows.
///
/// Case-insensitive, and on the extension only: opening every file to sniff its
/// header would multiply a scan's cost by the number of files it rejects.
pub fn is_image(path: &Path) -> bool {
    let Some(extension) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    IMAGE_EXTENSIONS
        .iter()
        .any(|known| extension.eq_ignore_ascii_case(known))
}

/// A scan in progress. Dropping it, or starting another, abandons the walk.
pub struct Scan {
    batches: mpsc::Receiver<Vec<PathBuf>>,
    /// True once the worker has hung up, which is the only "finished" signal --
    /// a walk that was cancelled and one that ran out of directories both end
    /// by dropping the sender.
    finished: bool,
}

impl Scan {
    /// Takes everything the walk has produced since the last call.
    ///
    /// Never blocks. Returns the paths found and whether the walk is over, so a
    /// caller can stop asking for frames once it is.
    pub fn drain(&mut self, into: &mut Vec<PathBuf>) -> bool {
        loop {
            match self.batches.try_recv() {
                Ok(batch) => into.extend(batch),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.finished = true;
                    break;
                }
            }
        }
        self.finished
    }
}

/// Starts scans and cancels the previous one when a new one begins.
pub struct Scanner {
    /// The generation the walk is allowed to be. A walk whose own generation
    /// stops matching this has been superseded and returns.
    live: Arc<AtomicU64>,
    next: u64,
}

impl Scanner {
    pub fn new() -> Scanner {
        Scanner {
            live: Arc::new(AtomicU64::new(0)),
            next: 0,
        }
    }

    /// Begins walking `root`, cancelling whatever was running.
    ///
    /// Cancellation is cooperative and so it is not instant: a walk already
    /// inside `read_dir` finishes that directory first. That is bounded by one
    /// directory's worth of entries, and the batches it produces afterwards go
    /// to a receiver nobody is reading.
    pub fn start(&mut self, root: PathBuf) -> Scan {
        self.next += 1;
        let generation = self.next;
        self.live.store(generation, Ordering::SeqCst);

        let (sender, receiver) = mpsc::channel();
        let live = Arc::clone(&self.live);
        let spawned = std::thread::Builder::new()
            .name(String::from("album.scan"))
            .spawn(move || walk(&root, &sender, &live, generation));

        Scan {
            batches: receiver,
            // No thread means no walk and nothing to wait for. Reporting it
            // finished immediately is what makes the status line say "no
            // photographs" rather than spin forever.
            finished: spawned.is_err(),
        }
    }
}

impl Default for Scanner {
    fn default() -> Scanner {
        Scanner::new()
    }
}

/// The walk itself: an explicit stack rather than recursion.
///
/// Explicit because a directory tree's depth is the user's to choose and a
/// recursive walk would put it on the thread's stack, and because an
/// unreadable directory has to skip rather than abort -- the original passed
/// `IgnoreInaccessible` to the same end. One `System Volume Information` in the
/// root should not empty the album.
fn walk(root: &Path, sender: &mpsc::Sender<Vec<PathBuf>>, live: &AtomicU64, generation: u64) {
    let mut batch: Vec<PathBuf> = Vec::with_capacity(BATCH);
    let mut stack: Vec<PathBuf> = vec![root.to_path_buf()];

    while let Some(directory) = stack.pop() {
        if live.load(Ordering::SeqCst) != generation {
            return;
        }
        let Ok(entries) = std::fs::read_dir(&directory) else {
            continue; // unreadable: skip it, keep the rest of the tree
        };

        for entry in entries.flatten() {
            // One stat per entry, from the directory read where the platform
            // already has the answer -- `file_type` on a DirEntry does not go
            // back to the filesystem on Windows.
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_symlink() {
                continue; // not followed: a link to an ancestor is a loop
            }
            let path = entry.path();
            if kind.is_dir() {
                stack.push(path);
            } else if is_image(&path) {
                batch.push(path);
                if batch.len() >= BATCH && sender.send(std::mem::take(&mut batch)).is_err() {
                    return; // nobody is listening any more
                }
                batch.reserve(BATCH);
            }
        }
    }

    if !batch.is_empty() {
        let _ = sender.send(batch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extensions_are_matched_whatever_the_case() {
        assert!(is_image(Path::new("a/b/photo.JPG")));
        assert!(is_image(Path::new("photo.heic")));
        assert!(is_image(Path::new("photo.TiFf")));
    }

    #[test]
    fn everything_else_is_left_alone() {
        assert!(!is_image(Path::new("notes.txt")));
        assert!(!is_image(Path::new("movie.mp4")));
        // No extension at all, which is the case that used to index past the
        // end of the string when this was written by hand.
        assert!(!is_image(Path::new("Makefile")));
        assert!(!is_image(Path::new("archive.jpg.zip")));
    }

    #[test]
    fn a_walk_reports_what_it_finds_and_then_reports_that_it_is_done() {
        let root = std::env::temp_dir().join("rustflutter_album_scan_test");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("nested")).expect("temp dir");
        std::fs::write(root.join("one.png"), b"x").expect("write");
        std::fs::write(root.join("skip.txt"), b"x").expect("write");
        std::fs::write(root.join("nested").join("two.JPEG"), b"x").expect("write");

        let mut scanner = Scanner::new();
        let mut scan = scanner.start(root.clone());

        let mut found = Vec::new();
        // The walk is on another thread, so "done" is what is waited for
        // rather than a fixed number of polls.
        while !scan.drain(&mut found) {
            std::thread::yield_now();
        }

        found.sort();
        assert_eq!(found.len(), 2, "found {found:?}");
        assert!(found.iter().all(|p| is_image(p)));
        let _ = std::fs::remove_dir_all(&root);
    }
}
