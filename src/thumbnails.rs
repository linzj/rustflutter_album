//! The decode pipeline: a pool of worker threads, a queue that only ever holds
//! what is on screen, and a bounded cache of the results.
//!
//! # What this replaces
//!
//! The Dart version was three pieces -- `DecodePool`, `ThumbnailLoader` and a
//! `CancelToken` threaded through both -- and the shape of all three was
//! decided by what it could not know. A `PhotoItem` learned it was wanted when
//! its cell was constructed and unwanted when the cell was disposed, so every
//! request had to carry a cancellation token, and the queue was a LIFO stack
//! so that a freed worker took the newest request rather than the oldest of a
//! backlog for rows the reader had already scrolled past.
//!
//! The grid here is virtualised by arithmetic rather than by widget lifecycle
//! (see `grid.rs`), which means the visible range is a value, recomputed every
//! frame. So the queue is replaced with that range each frame instead of grown
//! and filtered:
//!
//!   * Nothing needs a cancellation token. A request that stops being wanted
//!     stops being in the queue, which is the same thing and is free.
//!   * The queue cannot hold a backlog, so there is no backlog to prefer
//!     against, and it can be a plain front-to-back queue: first row first.
//!     LIFO was the answer to a problem this does not have.
//!
//! What survives unchanged is the part that was right for a reason: decodes run
//! on threads and never on the UI thread, the cache is bounded so a folder of
//! any size costs the same, and a decode already handed to a worker is allowed
//! to finish rather than being abandoned -- it has been paid for, and caching
//! it is cheaper than deciding not to.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};

use rustflutter::painting::Image;

use crate::native::{self, Pixels};

/// The longest edge a decoded thumbnail is scaled to. Cells are 120 logical
/// pixels, so this is a shade under 2x -- enough for a high-DPI display without
/// paying for a full-size decode.
pub const TARGET_WIDTH: i32 = 220;

/// How many thumbnails stay decoded. The number is the original's, so that the
/// two applications hold the same amount of the same folder in memory.
///
/// This is what makes the album's memory flat rather than proportional to the
/// folder: the 801st thumbnail evicts the least recently drawn one, whether the
/// folder holds a thousand photographs or a million.
pub const CACHE_CAPACITY: usize = 800;

/// How many bytes of decoded thumbnail stay resident. Upstream Flutter's
/// number, from `ImageCache._maximumSizeBytes`.
///
/// A count on its own does not bound memory: 800 landscape thumbnails are
/// 100 MB and 800 portrait ones are twice that, because the count says nothing
/// about the shape of what is counted. Every one of these is also a GPU
/// texture, and the driver keeps a system-memory backing for each, so a
/// thumbnail is charged roughly twice over against private bytes. Bounding the
/// bytes is what makes the ceiling a number rather than a hope.
///
/// Whichever limit binds first wins. Neither may evict a thumbnail the screen
/// is currently asking for -- see `evict`.
pub const CACHE_CAPACITY_BYTES: usize = 100 * 1024 * 1024;

/// What a decoded thumbnail of this size costs, in bytes of RGBA.
///
/// Saturating rather than wrapping: a negative or absurd size out of the
/// decoder should read as expensive and be evicted, not as free and be kept.
fn entry_bytes(width: i32, height: i32) -> usize {
    (width.max(0) as usize)
        .saturating_mul(height.max(0) as usize)
        .saturating_mul(4)
}

/// One decode, on its way to a worker.
struct Job {
    path: PathBuf,
}

/// One decode, on its way back. `Pixels` is plain bytes, so unlike the engine
/// image it becomes on arrival there is nothing here that has to be explained
/// to the compiler.
struct Decoded {
    path: PathBuf,
    thumbnail: Option<Pixels>,
}

/// The shared queue. `stop` is what unblocks the workers at shutdown; without
/// it they would sit in `wait` holding the process open.
struct Queue {
    jobs: Mutex<(VecDeque<Job>, bool)>,
    ready: Condvar,
}

/// A decoded thumbnail and when it was last drawn.
struct Entry {
    image: Rc<Image>,
    used: u64,
    /// What the entry costs, in bytes of RGBA. Recorded rather than asked of
    /// the `Image`, because the size has to be subtractable after the image is
    /// gone and `Image::size` is an FFI call besides.
    bytes: usize,
}

/// The pipeline. Lives on the UI thread; the workers are behind the queue.
pub struct Thumbnails {
    queue: Arc<Queue>,
    results: mpsc::Receiver<Decoded>,
    workers: Vec<std::thread::JoinHandle<()>>,

    cache: HashMap<PathBuf, Entry>,
    /// Sent to the pool and not yet returned. After `set_window` drains the
    /// queue this is exactly the set a worker is holding, which is why a job
    /// can be dropped from the queue without leaking a permanent "in flight".
    pending: HashSet<PathBuf>,
    /// Paths that came back undecodable. Remembered for the same reason
    /// `Image::shared` remembers them: a file that would not open will not open
    /// next frame either, and retrying it sixty times a second is a busy loop
    /// with a picture of a folder in front of it.
    failed: HashSet<PathBuf>,
    /// What the last `set_window` asked for -- the realisation window as it
    /// stands. Kept rather than discarded because it is the one invariant the
    /// whole design rests on ("what is wanted is bounded by the screen"), and
    /// an invariant nothing can read is an invariant nothing can check.
    window: Vec<PathBuf>,

    /// What `cache` holds, in bytes. Kept as a running total rather than summed
    /// on demand: eviction asks for it on every frame something lands, and a
    /// walk of eight hundred entries to answer is a walk per frame.
    bytes: usize,

    clock: u64,
    decoded: u64,
}

impl Thumbnails {
    /// Starts the pool. `workers` is clamped to at least one.
    pub fn new(workers: usize) -> Thumbnails {
        let queue = Arc::new(Queue {
            jobs: Mutex::new((VecDeque::new(), false)),
            ready: Condvar::new(),
        });
        let (sender, results) = mpsc::channel();

        let mut handles = Vec::new();
        for index in 0..workers.max(1) {
            let queue = Arc::clone(&queue);
            let sender = sender.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("album.decode.{index}"))
                .spawn(move || run_worker(&queue, &sender));
            match spawned {
                Ok(handle) => handles.push(handle),
                // Out of threads. The pool runs with what it got; with none at
                // all nothing decodes and the album shows placeholders, which
                // is a worse album but a live one.
                Err(_) => break,
            }
        }

        Thumbnails {
            queue,
            results,
            workers: handles,
            cache: HashMap::new(),
            pending: HashSet::new(),
            failed: HashSet::new(),
            window: Vec::new(),
            bytes: 0,
            clock: 0,
            decoded: 0,
        }
    }

    /// A pool sized for this machine: enough threads to keep the decoders busy,
    /// one left for the UI thread that is drawing what they produce.
    pub fn with_default_workers() -> Thumbnails {
        let workers = std::thread::available_parallelism()
            .map_or(4, |count| count.get().saturating_sub(1).clamp(1, 6));
        Thumbnails::new(workers)
    }

    /// The thumbnail for `path` if it is decoded, marking it as drawn.
    ///
    /// Returns None while it is still being decoded, and forever for a file
    /// that could not be. The caller draws a placeholder either way, which is
    /// what makes scrolling ahead of the decoders possible at all.
    pub fn get(&mut self, path: &Path) -> Option<Rc<Image>> {
        self.clock += 1;
        let clock = self.clock;
        let entry = self.cache.get_mut(path)?;
        entry.used = clock;
        Some(Rc::clone(&entry.image))
    }

    /// Replaces the queue with exactly the paths that are wanted now.
    ///
    /// Order matters: workers take from the front, so `wanted` should run in
    /// the order the reader will see them. Taken by value because the caller
    /// builds the list fresh every frame and this keeps it -- see [`window`].
    ///
    /// [`window`]: Thumbnails::window
    pub fn set_window(&mut self, wanted: Vec<PathBuf>) {
        if let Ok(mut guard) = self.queue.jobs.lock() {
            let (jobs, _) = &mut *guard;

            // Everything still queued was never dispatched, so it is not in
            // flight and the pending set should not claim it is. Anything a
            // worker has already taken is not here and stays pending, which is
            // what stops a job being decoded twice.
            for job in jobs.drain(..) {
                self.pending.remove(&job.path);
            }

            for path in &wanted {
                if self.cache.contains_key(path)
                    || self.failed.contains(path)
                    || self.pending.contains(path)
                {
                    continue;
                }
                self.pending.insert(path.clone());
                jobs.push_back(Job { path: path.clone() });
            }
        }
        self.window = wanted;
        self.queue.ready.notify_all();
    }

    /// The paths the last [`set_window`] asked for.
    ///
    /// [`set_window`]: Thumbnails::set_window
    pub fn window(&self) -> &[PathBuf] {
        &self.window
    }

    /// Files everything the workers have finished, turning pixels into engine
    /// images. Returns how many landed.
    ///
    /// This is the one place an `Image` is created, and it has to be this
    /// thread: an image is a raw engine handle, and the UI thread is the only
    /// one allowed to hold one. What crosses from the workers is bytes.
    pub fn collect(&mut self) -> usize {
        let mut landed = 0;
        while let Ok(decoded) = self.results.try_recv() {
            self.pending.remove(&decoded.path);
            landed += 1;
            self.decoded += 1;

            let Some(thumbnail) = decoded.thumbnail else {
                self.failed.insert(decoded.path);
                continue;
            };
            match Image::from_pixels(&thumbnail.pixels, thumbnail.width, thumbnail.height) {
                Some(image) => {
                    self.clock += 1;
                    let entry = Entry {
                        image: Rc::new(image),
                        used: self.clock,
                        bytes: entry_bytes(thumbnail.width, thumbnail.height),
                    };
                    self.bytes += entry.bytes;
                    // A path can land twice -- the window asked for it again
                    // while a worker still held the first decode -- and the
                    // replaced entry's bytes go with it.
                    if let Some(replaced) = self.cache.insert(decoded.path, entry) {
                        self.bytes -= replaced.bytes;
                    }
                }
                None => {
                    self.failed.insert(decoded.path);
                }
            }
        }
        if landed > 0 {
            self.evict();
        }
        landed
    }

    /// Whether a worker is holding a decode. While this is true the album asks
    /// for another frame, because the frame a thumbnail lands in is the frame
    /// that can show it.
    pub fn is_busy(&self) -> bool {
        !self.pending.is_empty()
    }

    pub fn cached(&self) -> usize {
        self.cache.len()
    }

    /// What the cache is holding, in bytes of decoded RGBA.
    pub fn cached_bytes(&self) -> usize {
        self.bytes
    }

    pub fn decoded_total(&self) -> u64 {
        self.decoded
    }

    pub fn worker_count(&self) -> usize {
        self.workers.len()
    }

    /// Forgets everything, for a new folder. The workers keep whatever they are
    /// holding; those results arrive, find no window that wants them, and are
    /// cached and then evicted like any other.
    pub fn clear(&mut self) {
        if let Ok(mut guard) = self.queue.jobs.lock() {
            guard.0.clear();
        }
        self.cache.clear();
        self.failed.clear();
        self.bytes = 0;
    }

    /// Drops least-recently-drawn entries until the cache is back inside both
    /// limits -- the count and the byte budget.
    ///
    /// A linear scan per eviction, which is cheap for the two reasons that
    /// matter: it only runs when the cache is over a limit, and it only runs on
    /// a frame where something finished decoding.
    ///
    /// Nothing the screen is currently asking for is ever evicted, however far
    /// over budget the cache is. Without that, a window wanting more than the
    /// budget would evict what it just decoded, ask for it again next frame,
    /// and decode the same screenful forever -- a busy loop that looks like a
    /// flickering grid. The budget bounds what is kept *behind* the window, and
    /// the window itself is bounded by the screen.
    fn evict(&mut self) {
        while self.cache.len() > CACHE_CAPACITY || self.bytes > CACHE_CAPACITY_BYTES {
            let wanted: HashSet<&Path> = self.window.iter().map(PathBuf::as_path).collect();
            let Some(oldest) = self
                .cache
                .iter()
                .filter(|(path, _)| !wanted.contains(path.as_path()))
                .min_by_key(|(_, entry)| entry.used)
                .map(|(path, _)| path.clone())
            else {
                // Everything left is on screen. Over budget and staying there
                // is the right answer; the alternative is not drawing.
                return;
            };
            if let Some(dropped) = self.cache.remove(&oldest) {
                self.bytes -= dropped.bytes;
            }
        }
    }
}

impl Drop for Thumbnails {
    fn drop(&mut self) {
        // Told to stop and then woken: a worker parked in `wait` will not
        // notice a flag it is not awake to read.
        if let Ok(mut guard) = self.queue.jobs.lock() {
            guard.0.clear();
            guard.1 = true;
        }
        self.queue.ready.notify_all();
        for handle in self.workers.drain(..) {
            // A worker inside a decode finishes it first. That is bounded by
            // one image and it is why this joins rather than detaching: the
            // decoder writes into a buffer this process owns.
            let _ = handle.join();
        }
    }
}

/// A worker: take the front of the queue, decode, send it back, repeat.
fn run_worker(queue: &Queue, results: &mpsc::Sender<Decoded>) {
    loop {
        let job = {
            let Ok(mut guard) = queue.jobs.lock() else {
                return;
            };
            loop {
                if guard.1 {
                    return;
                }
                if let Some(job) = guard.0.pop_front() {
                    break job;
                }
                let Ok(next) = queue.ready.wait(guard) else {
                    return;
                };
                guard = next;
            }
        };

        let thumbnail = native::decode_thumbnail(&job.path, TARGET_WIDTH);
        if results
            .send(Decoded {
                path: job.path,
                thumbnail,
            })
            .is_err()
        {
            return; // the pipeline went away
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(names: &[&str]) -> Vec<PathBuf> {
        names.iter().map(PathBuf::from).collect()
    }

    /// Every decode fails under `cfg(test)` -- there is no WIC behind the
    /// stub -- so what these exercise is the bookkeeping either side of it,
    /// which is where the bugs live.
    #[test]
    fn a_window_queues_each_path_once() {
        let mut thumbnails = Thumbnails::new(1);
        thumbnails.set_window(paths(&["a.jpg", "b.jpg", "a.jpg"]));

        // The duplicate is not a third job: `pending` is a set, and it is what
        // set_window checks before enqueuing.
        assert_eq!(thumbnails.pending.len(), 2, "a.jpg was queued twice");
    }

    #[test]
    fn moving_the_window_drops_what_left_it() {
        let mut thumbnails = Thumbnails::new(1);
        thumbnails.set_window(paths(&["a.jpg", "b.jpg", "c.jpg", "d.jpg"]));
        thumbnails.set_window(paths(&["d.jpg"]));

        // Whatever a worker took stays pending; nothing that was only ever
        // queued does. So the second window can leave at most one job from the
        // first still outstanding per worker, plus d.jpg itself.
        assert!(
            thumbnails.pending.len() <= 2,
            "stale requests survived the window moving: {:?}",
            thumbnails.pending
        );
        assert!(thumbnails.pending.contains(Path::new("d.jpg")));
    }

    #[test]
    fn a_file_that_will_not_decode_is_not_asked_for_again() {
        let mut thumbnails = Thumbnails::new(1);
        thumbnails.set_window(paths(&["broken.jpg"]));

        while thumbnails.is_busy() {
            thumbnails.collect();
            std::thread::yield_now();
        }
        assert_eq!(thumbnails.failed.len(), 1, "the failure was not remembered");

        thumbnails.set_window(paths(&["broken.jpg"]));
        assert!(
            thumbnails.pending.is_empty(),
            "a known-bad file was queued again"
        );
        assert!(!thumbnails.is_busy());
    }

    #[test]
    fn eviction_keeps_the_cache_at_capacity() {
        let mut thumbnails = Thumbnails::new(1);
        // Built directly rather than decoded: the point is the eviction rule,
        // and the stub decoder cannot produce an entry to evict.
        for index in 0..CACHE_CAPACITY + 10 {
            thumbnails.clock += 1;
            let image = Image::from_pixels(&[0u8; 4], 1, 1).expect("the stubbed engine allocates");
            thumbnails.cache.insert(
                PathBuf::from(format!("{index}.jpg")),
                Entry {
                    image: Rc::new(image),
                    used: thumbnails.clock,
                    bytes: 4,
                },
            );
            thumbnails.bytes += 4;
        }
        thumbnails.evict();
        assert_eq!(thumbnails.cached(), CACHE_CAPACITY);
        assert_eq!(thumbnails.cached_bytes(), CACHE_CAPACITY * 4);
        // The oldest went first, so the newest are what is left.
        assert!(thumbnails.cache.contains_key(Path::new("809.jpg")));
        assert!(!thumbnails.cache.contains_key(Path::new("0.jpg")));
    }

    #[test]
    fn eviction_keeps_the_cache_inside_its_byte_budget() {
        let mut thumbnails = Thumbnails::new(1);
        // Ten entries, each a tenth of the budget plus a little, so the count
        // limit is nowhere near binding and only the bytes can evict.
        let each = CACHE_CAPACITY_BYTES / 10 + 1;
        for index in 0..10 {
            thumbnails.clock += 1;
            let image = Image::from_pixels(&[0u8; 4], 1, 1).expect("the stubbed engine allocates");
            thumbnails.cache.insert(
                PathBuf::from(format!("{index}.jpg")),
                Entry {
                    image: Rc::new(image),
                    used: thumbnails.clock,
                    bytes: each,
                },
            );
            thumbnails.bytes += each;
        }
        assert!(
            thumbnails.cached() < CACHE_CAPACITY,
            "the count must not bind"
        );
        thumbnails.evict();
        assert!(
            thumbnails.cached_bytes() <= CACHE_CAPACITY_BYTES,
            "over budget at {} bytes",
            thumbnails.cached_bytes()
        );
        assert!(!thumbnails.cache.contains_key(Path::new("0.jpg")));
        assert!(thumbnails.cache.contains_key(Path::new("9.jpg")));
    }

    #[test]
    fn eviction_never_drops_what_the_screen_is_asking_for() {
        let mut thumbnails = Thumbnails::new(1);
        // Every entry is in the window and the cache is far over budget. The
        // right answer is to stay over budget rather than evict a cell that is
        // about to be drawn and asked for again.
        let each = CACHE_CAPACITY_BYTES;
        for index in 0..4 {
            thumbnails.clock += 1;
            let path = PathBuf::from(format!("{index}.jpg"));
            let image = Image::from_pixels(&[0u8; 4], 1, 1).expect("the stubbed engine allocates");
            thumbnails.cache.insert(
                path.clone(),
                Entry {
                    image: Rc::new(image),
                    used: thumbnails.clock,
                    bytes: each,
                },
            );
            thumbnails.bytes += each;
            thumbnails.window.push(path);
        }
        thumbnails.evict();
        assert_eq!(thumbnails.cached(), 4, "the window was evicted");
    }
}
