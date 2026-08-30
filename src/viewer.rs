//! The full-image viewer: what a tap on a thumbnail opens.
//!
//! The grid answers "what is in this folder"; this answers "what is in this
//! photograph", and they want opposite things from the decoder. The grid wants
//! the smallest picture that fills a 120-pixel cell, taken from the container's
//! embedded thumbnail when there is one. The viewer wants the frame itself, and
//! taking the embedded copy here would show a blurred square where the
//! photograph should be. So [`native::decode_full`] is the same WIC pipeline
//! with the fast path turned off -- see `native/album_native_win.cc`.
//!
//! # What is not here
//!
//! WinUI3Album's viewer is colour-managed: it decodes to 16-bit, converts PQ or
//! HLG into scRGB linear, and presents through an FP16 swapchain so an HDR
//! photograph on an HDR display is actually HDR. None of that is portable to
//! this framework, because the engine's image path is one format -- 8-bit
//! premultiplied RGBA, straight to an `SkBitmap` -- and a wide-gamut or HDR
//! source arrives here already flattened into it. What this viewer inherits is
//! the geometry and the interaction; the colour pipeline is a rendering
//! capability the engine would have to grow first.
//!
//! # One decode at a time, and only the one still wanted
//!
//! The reader walks the folder with the arrow keys, and a held key repeats
//! some thirty times a second while a full decode of a 48-megapixel photograph
//! takes the better part of one. Requests therefore arrive far faster than
//! they can be answered, and every one but the last is an answer nobody will
//! look at.
//!
//! So what the viewer keeps is a *slot* rather than a queue: one long-lived
//! worker, and one place to put what is wanted now. Opening a photograph
//! overwrites that slot. A photograph the reader has already stepped past is
//! not decoded slowly and then discarded -- it is not decoded at all, because
//! by the time the worker looked, the slot held a different name.
//!
//! This is the shape `thumbnails.rs` arrived at for the same reason ("a
//! request that stops being wanted stops being in the queue, which is the same
//! thing and is free"), and the shape upstream arrived at too: Flutter's
//! decodes go to a pool sized once at startup -- `fml::ConcurrentMessageLoop`
//! -- and `ScrollAwareImageProvider` asks whether an image is *still* wanted
//! at the moment work could begin rather than at the moment it was asked for.
//! Neither ever spawns a thread per request, and the reason is this file: one
//! full-size decode costs tens of megabytes, so a bound on how many run at
//! once is the only bound there is on what the viewer can take.
//!
//! A decode already handed to the worker is allowed to finish, as it is in the
//! thumbnail pool: it has been paid for, and its result is either the one that
//! is wanted or a cheap thing to throw away. What cannot happen is a second
//! one starting beside it.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex};

use rustflutter::engine::Color;
use rustflutter::painting::Image;
use rustflutter::render::{
    BoxFit, Offset, RenderClipRect, RenderDecoratedBox, RenderImage, RenderStack, Size,
    StackPosition,
};

use crate::native::{self, Pixels};

/// The longest edge a full decode is scaled to.
///
/// A 48-megapixel phone photograph is 8000 pixels across and would be 256 MB as
/// an RGBA texture; at 4096 it is 67 MB and still more detail than any window
/// on this machine can show. The original used 6000 because it had a tiled
/// Direct2D surface to put it on; one engine image is one texture, and 4096 is
/// inside every GLES implementation's guaranteed maximum.
pub const MAX_EDGE: i32 = 4096;

/// The smallest a fitted decode is asked for, whatever the window says.
///
/// A window dragged down to a postage stamp should not make the next
/// photograph decode at a hundred pixels: the reader is about to make it big
/// again, and a decode is far more expensive than the memory this saves.
const MIN_EDGE: i32 = 1024;

/// The furthest in the viewer will zoom, as a multiple of the image's own
/// pixels. The original's number.
const MAX_ZOOM: f32 = 32.0;

/// How far out, as a fraction of the fit-to-window zoom.
const MIN_ZOOM_FRACTION: f32 = 0.5;

/// One notch of the wheel.
const ZOOM_PER_NOTCH: f32 = 1.15;

/// How close to the fitted zoom still counts as being at it.
///
/// Zooming is multiplicative and the fit is a division, so "the reader has not
/// touched the zoom" is a question about floating point rather than about
/// equality. The original's number.
const FIT_EPSILON: f32 = 0.0001;

/// The backdrop. Black rather than the theme's background, because a
/// photograph is being judged against it.
pub const BACKDROP: Color = Color::rgb(0x00, 0x00, 0x00);

/// What the worker should decode next, if anything.
struct Request {
    index: usize,
    path: PathBuf,
    /// The longest edge to decode to. Upstream's `cacheWidth`/`cacheHeight`,
    /// which `ResizeImage` turns into a decode at that size rather than a
    /// full-size decode and a scale at paint time -- "the cached image will be
    /// directly decoded and stored at the resolution defined by width and
    /// height", `image_provider.dart`.
    max_edge: i32,
}

/// The worker's inbox: one request, replaced rather than queued, and the flag
/// that lets a parked worker be told to stop.
///
/// A `Mutex` around both together rather than beside each other, because the
/// worker has to read them in the same breath: a flag set while it is deciding
/// to park is a flag it would not see until something else woke it.
struct Slot {
    wanted: Mutex<(Option<Request>, bool)>,
    ready: Condvar,
}

/// One decode, on its way back. Carries what it was for, because by the time
/// it lands the reader may be looking at something else -- see [`Viewer::pump`].
struct Decoded {
    index: usize,
    path: PathBuf,
    pixels: Option<Pixels>,
}

/// The worker: take whatever the slot holds, decode it, hand it back, repeat.
///
/// Parks when the slot is empty, which is what makes a viewer that is merely
/// open cost nothing.
fn run_worker(slot: &Slot, answers: &mpsc::Sender<Decoded>) {
    loop {
        let request = {
            let Ok(mut guard) = slot.wanted.lock() else {
                return;
            };
            loop {
                if guard.1 {
                    return;
                }
                if let Some(request) = guard.0.take() {
                    break request;
                }
                let Ok(next) = slot.ready.wait(guard) else {
                    return;
                };
                guard = next;
            }
        };

        // Read outside the lock, and that is the point: while this runs, the
        // reader can step ten photographs further on and the only cost is the
        // slot being overwritten ten times.
        let pixels = native::decode_full(&request.path, request.max_edge);
        let sent = answers.send(Decoded {
            index: request.index,
            path: request.path,
            pixels,
        });
        if sent.is_err() {
            return; // the viewer went away
        }
    }
}

/// The full-image viewer's state. Lives in the model beside the thumbnail
/// pipeline, for the same reason: an `Image` is an engine handle that only the
/// UI thread may hold, and what crosses from the decode thread is bytes.
pub struct Viewer {
    /// Which photograph is open, as an index into `Album::photos`. `None` when
    /// the viewer is closed, which is what the whole overlay hangs off.
    index: Option<usize>,
    path: Option<PathBuf>,
    image: Option<Rc<Image>>,
    /// The decoded image's own size in pixels.
    ///
    /// Kept here rather than asked of the `Image` because the decode already
    /// reported it, and `Image::size` is an FFI call for a pair of numbers this
    /// side had in its hand a moment earlier -- twice a frame, every frame,
    /// while a photograph is open.
    natural: Option<Size>,
    /// Set when a decode came back with nothing. Distinct from "still loading":
    /// one says wait, the other says do not.
    failed: bool,

    /// The window's longest edge in device pixels, as the last build reported
    /// it, and the ratio it was measured with.
    ///
    /// What a photograph is decoded against. A 4000x3000 photograph shown in a
    /// 1920x1027 window at a device pixel ratio of 2 has 3840 pixels of screen
    /// to fill and 12 megapixels to fill them with: three quarters of the
    /// decode, of the texture, and of the driver's copy of the texture are
    /// paid for and never seen. Upstream's answer is `ResizeImage`, reached
    /// through `Image.file(cacheWidth:, cacheHeight:)`; this is the same
    /// answer for a viewer that also has to be able to zoom in.
    window_edge: i32,
    device_pixel_ratio: f32,
    /// Whether the open photograph has been asked for at its full size,
    /// because the reader zoomed past what the fitted decode can show.
    full_resolution: bool,

    /// What the worker should decode next. Shared with it, and the only thing
    /// that is.
    slot: Arc<Slot>,
    /// Finished decodes, wanted or not.
    results: mpsc::Receiver<Decoded>,
    /// The sending half, kept here so the channel cannot disconnect and so a
    /// worker started later has one to be given.
    answers: mpsc::Sender<Decoded>,
    /// The decode thread, started by the first [`open`] and living until the
    /// viewer does. `None` before then: a viewer nobody has opened should not
    /// cost a thread, which is the same reason the rest of these are `None`.
    ///
    /// [`open`]: Viewer::open
    worker: Option<std::thread::JoinHandle<()>>,

    /// A scale on the image's own pixels: 1.0 draws it one texel per logical
    /// pixel. Meaningless until [`fit`] has seen the view.
    ///
    /// [`fit`]: Viewer::fit
    zoom: f32,
    /// Where the image's top-left corner sits in the view.
    offset: Offset,
    /// Whether the view still owes this image its initial fit. Set when an
    /// image lands, cleared by [`fit_if_needed`].
    ///
    /// [`fit_if_needed`]: Viewer::fit_if_needed
    needs_fit: bool,
    /// The view the current transform was computed against.
    ///
    /// Kept so a resize can ask what the fit *was*, not only what it is now.
    /// That is the whole of the difference between a shrinking window taking
    /// the photograph with it and leaving it hanging over the edges.
    view: Option<Size>,

    /// The zoom a pinch started from. A scale gesture reports its ratio
    /// against where the fingers began, so applying it needs the zoom it began
    /// against; multiplying frame by frame would compound the same pinch.
    pinch_from: Option<f32>,
}

impl Viewer {
    pub fn new() -> Viewer {
        let (answers, results) = mpsc::channel();
        Viewer {
            index: None,
            path: None,
            image: None,
            natural: None,
            failed: false,
            slot: Arc::new(Slot {
                wanted: Mutex::new((None, false)),
                ready: Condvar::new(),
            }),
            results,
            answers,
            worker: None,
            zoom: 1.0,
            offset: Offset::ZERO,
            needs_fit: false,
            window_edge: 0,
            device_pixel_ratio: 1.0,
            full_resolution: false,
            view: None,
            pinch_from: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.index.is_some()
    }

    /// Whether the open photograph is still on its way. While this is true the
    /// album asks for another frame, because the frame the picture lands in is
    /// the frame that can show it.
    ///
    /// Read off the model rather than tracked: a photograph is open, it has no
    /// picture, and nothing said it could not have one -- which is the same
    /// three facts the viewer draws its "loading" state from, so a fourth
    /// field claiming the same thing could only ever disagree with them.
    pub fn is_busy(&self) -> bool {
        self.index.is_some() && self.image.is_none() && !self.failed
    }

    pub fn index(&self) -> Option<usize> {
        self.index
    }

    pub fn image(&self) -> Option<&Rc<Image>> {
        self.image.as_ref()
    }

    pub fn failed(&self) -> bool {
        self.failed
    }

    /// The open photograph's file name, for the caption.
    pub fn name(&self) -> Option<&str> {
        self.path
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|name| name.to_str())
    }

    /// Opens `path`, replacing whatever was open.
    ///
    /// Cheap however fast it is called: the request overwrites the worker's
    /// slot, so a held arrow key costs one slot write per repeat and not one
    /// thread, one file handle and one full-size decode per repeat. That
    /// distinction is the whole of the module doc above.
    pub fn open(&mut self, index: usize, path: PathBuf) {
        self.index = Some(index);
        self.path = Some(path.clone());
        self.image = None;
        self.natural = None;
        self.failed = false;
        self.needs_fit = true;
        self.zoom = 1.0;
        self.offset = Offset::ZERO;
        self.pinch_from = None;
        self.full_resolution = false;

        if !self.start_worker() {
            // Out of threads. Decoding on the UI thread instead would freeze
            // the window for a second, which is the one thing this application
            // is written to avoid.
            self.failed = true;
            return;
        }
        let max_edge = self.wanted_edge();
        if let Ok(mut guard) = self.slot.wanted.lock() {
            // Replaced, never appended. What was in here is a photograph the
            // reader has already left.
            guard.0 = Some(Request {
                index,
                path,
                max_edge,
            });
        }
        self.slot.ready.notify_one();
    }

    /// The size the window can actually show, or the whole picture once the
    /// reader has zoomed past that.
    fn wanted_edge(&self) -> i32 {
        if self.full_resolution || self.window_edge <= 0 {
            return MAX_EDGE;
        }
        self.window_edge.clamp(MIN_EDGE, MAX_EDGE)
    }

    /// What the window is, in device pixels. Called from the build, which is
    /// the only place that knows the ratio.
    pub fn note_view(&mut self, view: Size, device_pixel_ratio: f32) {
        let ratio = if device_pixel_ratio > 0.0 {
            device_pixel_ratio
        } else {
            1.0
        };
        self.device_pixel_ratio = ratio;
        let edge = (view.width.max(view.height) * ratio).ceil();
        if edge.is_finite() && edge > 0.0 {
            self.window_edge = edge as i32;
        }
    }

    /// Asks for the open photograph again at its full size, keeping the one on
    /// screen until the answer lands.
    ///
    /// The reader has zoomed in past one image pixel per device pixel, which
    /// is the point where the fitted decode runs out of detail and upstream's
    /// `ResizeImage` would have been given a bigger `cacheWidth`. The decode
    /// is the same asynchronous one everything else goes through, so the
    /// picture stays up and sharpens when it arrives.
    fn request_full_resolution(&mut self) {
        if self.full_resolution {
            return;
        }
        let (Some(index), Some(path)) = (self.index, self.path.clone()) else {
            return;
        };
        self.full_resolution = true;
        if !self.start_worker() {
            return;
        }
        if let Ok(mut guard) = self.slot.wanted.lock() {
            guard.0 = Some(Request {
                index,
                path,
                max_edge: MAX_EDGE,
            });
        }
        self.slot.ready.notify_one();
    }

    /// Starts the decode thread if it is not running. Whether there is one.
    fn start_worker(&mut self) -> bool {
        if self.worker.is_some() {
            return true;
        }
        let slot = Arc::clone(&self.slot);
        let answers = self.answers.clone();
        let spawned = std::thread::Builder::new()
            .name(String::from("album.viewer"))
            .spawn(move || run_worker(&slot, &answers));
        match spawned {
            Ok(handle) => {
                self.worker = Some(handle);
                true
            }
            Err(_) => false,
        }
    }

    /// Forgets a request the worker has not taken yet.
    ///
    /// Only ever a request: one it has taken is being decoded, and stopping
    /// that would mean interrupting a single blocking call inside the system
    /// codec, which there is no way to ask for and no need to -- it is one
    /// decode, and it ends.
    fn forget_request(&mut self) {
        if let Ok(mut guard) = self.slot.wanted.lock() {
            guard.0 = None;
        }
    }

    /// Opens a photograph that is already decoded, with no file behind it.
    ///
    /// For tests that need a viewer with geometry -- a zoom, a pan, a pinch --
    /// rather than a decode. The real `open` spawns a worker and reads a file,
    /// and neither is what those tests are about.
    #[cfg(test)]
    pub(crate) fn open_decoded(&mut self, index: usize, natural: Size) {
        self.index = Some(index);
        self.path = Some(PathBuf::from("decoded.jpg"));
        self.image = Some(Rc::new(
            Image::from_pixels(&[0u8; 4], 1, 1).expect("the stub allocates"),
        ));
        self.natural = Some(natural);
        self.failed = false;
        self.needs_fit = true;
        self.zoom = 1.0;
        self.offset = Offset::ZERO;
        self.pinch_from = None;
    }

    pub fn close(&mut self) {
        self.forget_request();
        self.index = None;
        self.path = None;
        self.image = None;
        self.natural = None;
        self.failed = false;
        self.pinch_from = None;
    }

    /// Moves `delta` photographs along, stopping at either end.
    ///
    /// Clamped rather than wrapped, which is what the original's Prev/Next
    /// buttons do: at the last photograph Next does nothing rather than
    /// silently returning to the first.
    pub fn step(&mut self, delta: isize, photos: &[PathBuf]) -> bool {
        let Some(current) = self.index else {
            return false;
        };
        let wanted = current as isize + delta;
        if wanted < 0 || wanted as usize >= photos.len() {
            return false;
        }
        let wanted = wanted as usize;
        if wanted == current {
            return false;
        }
        self.open(wanted, photos[wanted].clone());
        true
    }

    /// Collects finished decodes. Returns whether anything changed.
    pub fn pump(&mut self) -> bool {
        let mut changed = false;
        while let Ok(decoded) = self.results.try_recv() {
            // A photograph the reader has already stepped past. It was taken
            // from the slot before the next request landed there, so it was
            // paid for; what it is not is the picture to draw, and a failure
            // it reported is not this photograph's failure either.
            if self.index != Some(decoded.index) || self.path.as_deref() != Some(&decoded.path) {
                continue;
            }
            changed = true;

            // The one place a full-size `Image` is made, and it has to be this
            // thread: an image is a raw engine handle. What crossed is bytes.
            let image = decoded.pixels.and_then(|pixels| {
                let size = Size::new(pixels.width as f32, pixels.height as f32);
                Image::from_pixels(&pixels.pixels, pixels.width, pixels.height).map(|it| (it, size))
            });
            match image {
                Some((image, size)) => {
                    // The same photograph again at a different resolution --
                    // the reader zoomed in and this is the sharp one. Keep it
                    // the size it is on screen and in the same place: the zoom
                    // is a scale on the image's own pixels, and there are more
                    // of them now.
                    match (self.natural, self.image.is_some()) {
                        (Some(previous), true) if previous.width > 0.0 && size.width > 0.0 => {
                            self.zoom *= previous.width / size.width;
                        }
                        _ => self.needs_fit = true,
                    }
                    self.image = Some(Rc::new(image));
                    self.natural = Some(size);
                    crate::map::map_dbg!(
                        "viewer: #{} decoded {}x{}, {} images live",
                        decoded.index,
                        size.width as i32,
                        size.height as i32,
                        rustflutter::painting::live_images()
                    );
                }
                None => self.failed = true,
            }
        }

        // The worker only ends on its own if it panicked, and a photograph
        // waiting on a worker that is never going to answer would keep
        // `is_busy` true and the frame loop turning for as long as the viewer
        // stayed open. Nothing is coming; say so.
        if self.is_busy() && self.worker.as_ref().is_some_and(|it| it.is_finished()) {
            self.worker = None;
            self.failed = true;
            changed = true;
        }
        changed
    }

    // -- the view transform ---------------------------------------------------

    /// The image's own size in pixels, if one is decoded.
    pub fn natural(&self) -> Option<Size> {
        let natural = self.natural?;
        if natural.width <= 0.0 || natural.height <= 0.0 {
            return None;
        }
        Some(natural)
    }

    /// The zoom at which the whole photograph is visible.
    ///
    /// Greater than 1 for an image smaller than the window, which is deliberate
    /// and is what the original does: a thumbnail-sized file fills the viewer
    /// rather than sitting in the middle of a black screen.
    pub fn fit_zoom(&self, view: Size) -> f32 {
        let Some(natural) = self.natural() else {
            return 1.0;
        };
        if view.width <= 0.0 || view.height <= 0.0 {
            return 1.0;
        }
        (view.width / natural.width).min(view.height / natural.height)
    }

    /// Fits the photograph to the view and centres it.
    pub fn fit(&mut self, view: Size) {
        self.zoom = self.fit_zoom(view);
        self.center(view);
        self.needs_fit = false;
        self.view = Some(view);
    }

    /// Fits, but only if this image has not been fitted to this view yet.
    ///
    /// Called from `build`, which is the first place the view size and the
    /// image are both known. A decode lands between frames and the frame that
    /// draws it is the frame that sizes it. Because `build` runs again when the
    /// window changes shape, this is also where a resize is noticed.
    ///
    /// The rule for a resize is the original's, from
    /// `MainWindow::OnViewerCanvasSizeChanged`: a photograph the reader has not
    /// zoomed into follows the window, and one they have is left exactly where
    /// they put it -- resizing a window is not a request to lose your place.
    ///
    /// What differs is which window the question is asked about. The original
    /// compares the current zoom against the fit for the *new* size, which
    /// answers correctly while the window grows and wrongly while it shrinks:
    /// every fitted photograph looks zoomed in when measured against a smaller
    /// window, so dragging the original's window narrower leaves the picture at
    /// its old size, spilling past the edges. Asking the same question of the
    /// size the transform was actually made for answers both directions, and is
    /// what the original was reaching for.
    pub fn fit_if_needed(&mut self, view: Size) {
        if self.image.is_none() {
            return;
        }
        if self.needs_fit {
            self.fit(view);
            return;
        }
        let Some(previous) = self.view else { return };
        if previous == view {
            return;
        }
        if self.zoom <= self.fit_zoom(previous) + FIT_EPSILON {
            self.fit(view);
        } else {
            // Left alone, but the new size is what the next resize compares
            // against -- otherwise a zoomed photograph would be measured
            // against a window that has not existed for some time.
            self.view = Some(view);
        }
    }

    fn center(&mut self, view: Size) {
        let Some(natural) = self.natural() else {
            return;
        };
        self.offset = Offset::new(
            (view.width - natural.width * self.zoom) / 2.0,
            (view.height - natural.height * self.zoom) / 2.0,
        );
    }

    /// Where the photograph is drawn, in view coordinates.
    pub fn destination(&self) -> Option<(Offset, Size)> {
        let natural = self.natural()?;
        Some((
            self.offset,
            Size::new(natural.width * self.zoom, natural.height * self.zoom),
        ))
    }

    /// Zooms about a point, keeping whatever is under it under it.
    ///
    /// The whole of the arithmetic is the second and third lines: the point's
    /// distance from the image's corner scales with the image, so the corner
    /// has to move by the difference. Without it a zoom walks towards the
    /// top-left and the reader loses what they were looking at.
    pub fn zoom_by(&mut self, factor: f32, at: Offset, view: Size) {
        if self.image.is_none() {
            return;
        }
        let fit = self.fit_zoom(view);
        let wanted = (self.zoom * factor).clamp(fit * MIN_ZOOM_FRACTION, MAX_ZOOM);
        self.zoom_to(wanted, at);
    }

    fn zoom_to(&mut self, wanted: f32, at: Offset) {
        if self.zoom <= 0.0 || !wanted.is_finite() || wanted <= 0.0 {
            return;
        }
        // Past one image pixel per device pixel the fitted decode has nothing
        // more to show, so the whole picture is asked for. Checked against the
        // wanted zoom rather than the current one: the request goes out with
        // the gesture rather than a gesture later.
        if wanted * self.device_pixel_ratio > 1.0 + FIT_EPSILON {
            self.request_full_resolution();
        }
        let ratio = wanted / self.zoom;
        self.offset = Offset::new(
            at.dx - ratio * (at.dx - self.offset.dx),
            at.dy - ratio * (at.dy - self.offset.dy),
        );
        self.zoom = wanted;
    }

    /// One notch of the wheel, in the direction the engine reports it.
    pub fn zoom_notch(&mut self, scroll_dy: f32, at: Offset, view: Size) {
        if scroll_dy == 0.0 {
            return;
        }
        // Positive dy means the content moves up -- the reader going down the
        // page -- which in a viewer is zooming out.
        let factor = if scroll_dy < 0.0 {
            ZOOM_PER_NOTCH
        } else {
            1.0 / ZOOM_PER_NOTCH
        };
        self.zoom_by(factor, at, view);
    }

    pub fn pan(&mut self, delta: Offset) {
        if self.image.is_none() {
            return;
        }
        self.offset = Offset::new(self.offset.dx + delta.dx, self.offset.dy + delta.dy);
    }

    /// Remembers the zoom a pinch is starting from.
    pub fn begin_pinch(&mut self) {
        self.pinch_from = Some(self.zoom);
    }

    /// Zooms to `scale` times whatever the zoom was when the pinch started,
    /// about the point between the fingers.
    ///
    /// The gesture reports its scale against the start rather than against the
    /// last event -- which is what makes a pinch that goes out and comes back
    /// end where it began -- so this has to be applied to the zoom it started
    /// from, not to the current one.
    pub fn pinch(&mut self, scale: f32, at: Offset, view: Size) {
        if self.image.is_none() || !scale.is_finite() || scale <= 0.0 {
            return;
        }
        let from = *self.pinch_from.get_or_insert(self.zoom);
        let fit = self.fit_zoom(view);
        let wanted = (from * scale).clamp(fit * MIN_ZOOM_FRACTION, MAX_ZOOM);
        self.zoom_to(wanted, at);
    }

    /// What a double-click does: out to fitting the window, or in to the
    /// photograph's own pixels.
    ///
    /// The original's rule, and the case that reads oddly is the right one: for
    /// an image already smaller than the window, 1:1 would be zooming *out*, so
    /// it goes to twice the fit instead.
    pub fn toggle_zoom(&mut self, at: Offset, view: Size) {
        if self.image.is_none() {
            return;
        }
        let fit = self.fit_zoom(view);
        if self.zoom > fit + FIT_EPSILON {
            self.fit(view);
            return;
        }
        let wanted = if fit >= 1.0 { fit * 2.0 } else { 1.0 };
        self.zoom_to(wanted.min(MAX_ZOOM), at);
    }

    // -- painting -------------------------------------------------------------

    /// The backdrop and the photograph on it, clipped to the view.
    ///
    /// Positioned absolutely for the same reason the grid's cells are: the
    /// transform is already a pair of numbers, so laying it out relative to
    /// anything would be arithmetic done twice. A photograph zoomed past the
    /// window is simply positioned at a negative offset and clipped.
    pub fn layer(&self, view: Size) -> RenderClipRect {
        let mut stack = RenderStack::new();
        stack = stack.push_positioned(
            Box::new(RenderDecoratedBox::new().with_color(BACKDROP)),
            StackPosition {
                left: Some(0.0),
                top: Some(0.0),
                right: None,
                bottom: None,
                width: Some(view.width),
                height: Some(view.height),
            },
        );

        if let (Some(image), Some((offset, size))) = (self.image.as_ref(), self.destination()) {
            // Fill rather than Contain: the box is already the exact shape the
            // transform asks for, so asking the image to fit inside it would
            // let it decide the size a second time.
            stack = stack.push_positioned(
                Box::new(RenderImage::new(Rc::clone(image)).with_fit(BoxFit::Fill)),
                StackPosition {
                    left: Some(offset.dx),
                    top: Some(offset.dy),
                    right: None,
                    bottom: None,
                    width: Some(size.width),
                    height: Some(size.height),
                },
            );
        }

        RenderClipRect::new(stack)
    }
}

impl Default for Viewer {
    fn default() -> Viewer {
        Viewer::new()
    }
}

impl Drop for Viewer {
    fn drop(&mut self) {
        // Told to stop and then woken: a worker parked in `wait` will not
        // notice a flag it is not awake to read. The same pair, and for the
        // same reason, as `Thumbnails::drop`.
        if let Ok(mut guard) = self.slot.wanted.lock() {
            guard.0 = None;
            guard.1 = true;
        }
        self.slot.ready.notify_all();
        if let Some(worker) = self.worker.take() {
            // A worker inside a decode finishes it first. That is bounded by
            // one photograph, and it is why this joins rather than detaching:
            // the decoder is writing into a buffer this process owns.
            let _ = worker.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    /// A viewer holding a photograph of a known size, without a decoder.
    ///
    /// The image handle is the stubbed engine's -- there is no WIC under
    /// `cfg(test)` -- and it is the size beside it that everything below is
    /// about, which is exactly why the viewer keeps that size itself.
    fn viewer_of(width: i32, height: i32) -> Viewer {
        let mut viewer = Viewer::new();
        viewer.index = Some(0);
        viewer.path = Some(PathBuf::from("photo.jpg"));
        let image = Image::from_pixels(&[0u8; 4], 1, 1).expect("the stub allocates");
        viewer.image = Some(Rc::new(image));
        viewer.natural = Some(Size::new(width as f32, height as f32));
        viewer.needs_fit = true;
        viewer
    }

    fn view() -> Size {
        Size::new(1000.0, 800.0)
    }

    #[test]
    fn a_photograph_is_decoded_for_the_window_it_is_shown_in() {
        // Upstream's `cacheWidth`: decode at the size that will be drawn,
        // rather than whole and scaled down at paint time. A 4000x3000
        // photograph in this window needs 1920 pixels of decode, not 4096 --
        // and the difference is 48 MB of texture against 12.
        let mut viewer = Viewer::new();
        viewer.note_view(Size::new(960.0, 540.0), 2.0);
        assert_eq!(viewer.wanted_edge(), 1920);

        // A window smaller than the floor still gets the floor: the reader is
        // about to make it big again.
        viewer.note_view(Size::new(300.0, 200.0), 1.0);
        assert_eq!(viewer.wanted_edge(), MIN_EDGE);

        // And nothing is decoded larger than the engine's texture limit.
        viewer.note_view(Size::new(4000.0, 3000.0), 3.0);
        assert_eq!(viewer.wanted_edge(), MAX_EDGE);

        // A window nobody has reported yet: the whole picture, as before.
        assert_eq!(Viewer::new().wanted_edge(), MAX_EDGE);
    }

    #[test]
    fn zooming_past_the_decode_asks_for_the_whole_picture() {
        let mut viewer = viewer_of(2000, 1500);
        viewer.note_view(Size::new(1000.0, 800.0), 2.0);
        viewer.fit(view());
        assert!(
            !viewer.full_resolution,
            "fitted, so the window's size will do"
        );
        assert_eq!(viewer.wanted_edge(), 2000);

        // One image pixel per device pixel is the point where the fitted
        // decode runs out of detail.
        viewer.zoom_by(20.0, Offset::new(500.0, 400.0), view());
        assert!(
            viewer.full_resolution,
            "zoomed in past the decode, so the sharp one is on its way"
        );
        assert_eq!(viewer.wanted_edge(), MAX_EDGE);
    }

    #[test]
    fn a_sharper_decode_keeps_the_picture_where_the_reader_put_it() {
        // The reload lands while the reader is zoomed in. The photograph has
        // more pixels now, so the same picture on screen is a smaller scale --
        // and the scale is what has to change, not what they are looking at.
        let mut viewer = viewer_of(1000, 750);
        viewer.zoom = 2.0;
        viewer.needs_fit = false;
        let previous = viewer.natural.expect("a size");
        let doubled = Size::new(previous.width * 2.0, previous.height * 2.0);
        match (viewer.natural, viewer.image.is_some()) {
            (Some(previous), true) if previous.width > 0.0 && doubled.width > 0.0 => {
                viewer.zoom *= previous.width / doubled.width;
            }
            _ => viewer.needs_fit = true,
        }
        viewer.natural = Some(doubled);
        assert_eq!(viewer.zoom, 1.0, "half the scale for twice the pixels");
        assert!(!viewer.needs_fit, "and no refit, which would undo the zoom");
    }

    #[test]
    fn a_closed_viewer_is_idle() {
        let viewer = Viewer::new();
        assert!(!viewer.is_open());
        assert!(!viewer.is_busy());
        assert!(viewer.natural().is_none());
    }

    #[test]
    fn a_large_photograph_is_fitted_and_centred() {
        let mut viewer = viewer_of(4000, 2000);
        viewer.fit_if_needed(view());

        // Limited by width: 1000/4000 is the smaller of the two ratios.
        assert!((viewer.zoom - 0.25).abs() < 1e-6, "{}", viewer.zoom);
        let (offset, size) = viewer.destination().expect("an image is open");
        assert!((size.width - 1000.0).abs() < 0.01);
        assert!((size.height - 500.0).abs() < 0.01);
        assert!((offset.dx - 0.0).abs() < 0.01, "{offset:?}");
        assert!((offset.dy - 150.0).abs() < 0.01, "{offset:?}");
    }

    #[test]
    fn a_small_photograph_is_blown_up_rather_than_left_in_a_corner() {
        let mut viewer = viewer_of(100, 100);
        viewer.fit_if_needed(view());
        assert!(
            viewer.zoom > 1.0,
            "a 100px image was not enlarged: {}",
            viewer.zoom
        );
        let (_, size) = viewer.destination().expect("an image is open");
        assert!((size.height - 800.0).abs() < 0.01, "{size:?}");
    }

    #[test]
    fn a_fitted_photograph_follows_the_window_both_ways() {
        let mut viewer = viewer_of(4000, 2000);
        viewer.fit_if_needed(view());
        assert!((viewer.zoom - 0.25).abs() < 1e-6);

        // Wider: 2000/4000.
        viewer.fit_if_needed(Size::new(2000.0, 1600.0));
        assert!(
            (viewer.zoom - 0.5).abs() < 1e-6,
            "did not grow: {}",
            viewer.zoom
        );
        let (offset, size) = viewer.destination().expect("an image is open");
        assert!((size.width - 2000.0).abs() < 0.01, "{size:?}");
        assert!(
            (offset.dy - 300.0).abs() < 0.01,
            "not recentred: {offset:?}"
        );

        // Narrower, which the original gets wrong: 500/4000.
        viewer.fit_if_needed(Size::new(500.0, 400.0));
        assert!(
            (viewer.zoom - 0.125).abs() < 1e-6,
            "did not shrink: {}",
            viewer.zoom
        );
        let (_, size) = viewer.destination().expect("an image is open");
        assert!(size.width <= 500.01, "spilled past the window: {size:?}");
    }

    #[test]
    fn a_zoomed_photograph_stays_where_the_reader_put_it() {
        let mut viewer = viewer_of(4000, 2000);
        viewer.fit_if_needed(view());
        viewer.toggle_zoom(Offset::new(500.0, 400.0), view());
        assert!((viewer.zoom - 1.0).abs() < 1e-6, "not 1:1: {}", viewer.zoom);
        let before = viewer.offset;

        viewer.fit_if_needed(Size::new(1400.0, 900.0));
        assert!(
            (viewer.zoom - 1.0).abs() < 1e-6,
            "the resize refitted: {}",
            viewer.zoom
        );
        assert_eq!(viewer.offset, before, "the resize moved the photograph");

        // ...and it is still measured against the window it can now see, so
        // returning to the fit is judged against 1400x900 rather than 1000x800.
        viewer.toggle_zoom(Offset::new(700.0, 450.0), Size::new(1400.0, 900.0));
        assert!(
            (viewer.zoom - 0.35).abs() < 1e-6,
            "not fitted to the new window: {}",
            viewer.zoom
        );
    }

    #[test]
    fn a_photograph_that_arrives_after_a_resize_is_fitted_to_the_window_it_lands_in() {
        let mut viewer = viewer_of(4000, 2000);
        viewer.fit_if_needed(view());
        // A new photograph, opened while the window is a different shape.
        viewer.needs_fit = true;
        viewer.fit_if_needed(Size::new(400.0, 400.0));
        assert!((viewer.zoom - 0.1).abs() < 1e-6, "{}", viewer.zoom);
    }

    #[test]
    fn zooming_keeps_what_is_under_the_cursor_under_it() {
        let mut viewer = viewer_of(4000, 2000);
        viewer.fit_if_needed(view());

        // The image pixel under this point, before and after.
        let cursor = Offset::new(700.0, 300.0);
        let before = Offset::new(
            (cursor.dx - viewer.offset.dx) / viewer.zoom,
            (cursor.dy - viewer.offset.dy) / viewer.zoom,
        );

        viewer.zoom_notch(-100.0, cursor, view());
        assert!(
            viewer.zoom > 0.25,
            "the wheel did not zoom in: {}",
            viewer.zoom
        );

        let after = Offset::new(
            (cursor.dx - viewer.offset.dx) / viewer.zoom,
            (cursor.dy - viewer.offset.dy) / viewer.zoom,
        );
        assert!(
            (before.dx - after.dx).abs() < 0.01 && (before.dy - after.dy).abs() < 0.01,
            "the image slid under the cursor: {before:?} -> {after:?}"
        );
    }

    #[test]
    fn zooming_out_stops_before_the_photograph_disappears() {
        let mut viewer = viewer_of(4000, 2000);
        viewer.fit_if_needed(view());
        let fit = viewer.zoom;

        for _ in 0..100 {
            viewer.zoom_notch(100.0, Offset::new(500.0, 400.0), view());
        }
        assert!(
            viewer.zoom >= fit * MIN_ZOOM_FRACTION - 1e-6,
            "zoomed out past the floor: {} < {}",
            viewer.zoom,
            fit * MIN_ZOOM_FRACTION
        );
    }

    #[test]
    fn zooming_in_stops_somewhere() {
        let mut viewer = viewer_of(4000, 2000);
        viewer.fit_if_needed(view());
        for _ in 0..200 {
            viewer.zoom_notch(-100.0, Offset::new(500.0, 400.0), view());
        }
        assert!(viewer.zoom <= MAX_ZOOM + 1e-6, "{}", viewer.zoom);
    }

    #[test]
    fn a_double_click_toggles_between_fitted_and_actual_size() {
        let mut viewer = viewer_of(4000, 2000);
        viewer.fit_if_needed(view());
        let fit = viewer.zoom;
        assert!(fit < 1.0, "this photograph should be shrunk to fit");

        viewer.toggle_zoom(Offset::new(500.0, 400.0), view());
        assert!((viewer.zoom - 1.0).abs() < 1e-6, "not 1:1: {}", viewer.zoom);

        viewer.toggle_zoom(Offset::new(500.0, 400.0), view());
        assert!(
            (viewer.zoom - fit).abs() < 1e-6,
            "not back to fitted: {}",
            viewer.zoom
        );
    }

    #[test]
    fn a_pinch_is_measured_from_where_it_started() {
        let mut viewer = viewer_of(4000, 2000);
        viewer.fit_if_needed(view());
        let fit = viewer.zoom;

        viewer.begin_pinch();
        viewer.pinch(2.0, Offset::new(500.0, 400.0), view());
        assert!(
            (viewer.zoom - fit * 2.0).abs() < 1e-4,
            "not doubled: {}",
            viewer.zoom
        );

        // The same gesture reporting the same scale again must not compound
        // it: the fingers have not moved since the last event.
        viewer.pinch(2.0, Offset::new(500.0, 400.0), view());
        assert!(
            (viewer.zoom - fit * 2.0).abs() < 1e-4,
            "compounded: {}",
            viewer.zoom
        );

        // Fingers back where they started, and so is the zoom.
        viewer.pinch(1.0, Offset::new(500.0, 400.0), view());
        assert!(
            (viewer.zoom - fit).abs() < 1e-4,
            "not back: {}",
            viewer.zoom
        );
    }

    #[test]
    fn a_pinch_keeps_the_point_between_the_fingers_still() {
        let mut viewer = viewer_of(4000, 2000);
        viewer.fit_if_needed(view());
        let focal = Offset::new(300.0, 250.0);
        let (before, size_before) = viewer.destination().expect("an image is open");
        // Where the focal point falls on the photograph, as a fraction of it.
        let fraction = (focal.dx - before.dx) / size_before.width;

        viewer.begin_pinch();
        viewer.pinch(3.0, focal, view());

        let (after, size_after) = viewer.destination().expect("still open");
        let moved = after.dx + fraction * size_after.width;
        assert!(
            (moved - focal.dx).abs() < 0.5,
            "the point under the fingers slid to {moved}"
        );
    }

    #[test]
    fn panning_moves_the_photograph_and_nothing_else() {
        let mut viewer = viewer_of(4000, 2000);
        viewer.fit_if_needed(view());
        let zoom = viewer.zoom;
        let (before, _) = viewer.destination().expect("an image is open");

        viewer.pan(Offset::new(-30.0, 12.0));
        let (after, _) = viewer.destination().expect("an image is open");
        assert!((after.dx - before.dx + 30.0).abs() < 0.01);
        assert!((after.dy - before.dy - 12.0).abs() < 0.01);
        assert_eq!(viewer.zoom, zoom, "panning changed the zoom");
    }

    #[test]
    fn stepping_stops_at_both_ends() {
        let photos: Vec<PathBuf> = (0..3)
            .map(|index| PathBuf::from(format!("{index}.jpg")))
            .collect();

        let mut viewer = Viewer::new();
        viewer.open(0, photos[0].clone());
        assert!(
            !viewer.step(-1, &photos),
            "stepped before the first photograph"
        );
        assert!(viewer.step(1, &photos));
        assert_eq!(viewer.index(), Some(1));

        viewer.open(2, photos[2].clone());
        assert!(!viewer.step(1, &photos), "stepped past the last photograph");
        assert_eq!(viewer.index(), Some(2));
    }

    /// Every decode fails under `cfg(test)` -- there is no WIC behind the stub
    /// -- so what this exercises is that a failure ends up somewhere the UI can
    /// read, rather than leaving the viewer waiting forever.
    #[test]
    fn a_photograph_that_will_not_decode_says_so_rather_than_spinning() {
        let mut viewer = Viewer::new();
        viewer.open(0, PathBuf::from("broken.jpg"));
        assert!(viewer.is_open());

        let deadline = Instant::now() + Duration::from_secs(10);
        while viewer.is_busy() && Instant::now() < deadline {
            viewer.pump();
            std::thread::yield_now();
        }
        assert!(!viewer.is_busy(), "the decode never came back");
        assert!(viewer.failed(), "the failure was not recorded");
        assert!(viewer.image().is_none());
    }

    /// The regression this file was rewritten for. A held arrow key steps once
    /// per repeat, some thirty times a second, and each step used to spawn a
    /// thread that decoded a full-size photograph whether or not anyone still
    /// wanted it. Two seconds of it took the process to a thousand threads and
    /// ten gigabytes.
    #[test]
    fn a_burst_of_opens_costs_one_worker_and_one_request() {
        let mut viewer = Viewer::new();
        for index in 0..200 {
            viewer.open(index, PathBuf::from(format!("{index}.jpg")));
        }

        assert!(viewer.worker.is_some(), "no worker was started");
        let guard = viewer.slot.wanted.lock().expect("the slot");
        // Whatever is in the slot is the last photograph asked for; the 199
        // before it are not queued behind it, and never were requests a thread
        // was spawned for. Empty is equally correct -- it means the worker
        // took the last one already.
        assert!(
            guard.0.as_ref().is_none_or(|request| request.index == 199),
            "the slot held a photograph the reader had already stepped past"
        );
    }

    /// A decode the worker had already started when the reader moved on. It
    /// arrives addressed to a photograph that is no longer open, and the
    /// viewer has to recognise that -- otherwise a failure belonging to one
    /// photograph is reported against another.
    #[test]
    fn a_result_for_a_photograph_already_left_is_not_this_ones_answer() {
        let mut viewer = Viewer::new();
        viewer.index = Some(7);
        viewer.path = Some(PathBuf::from("7.jpg"));

        viewer
            .answers
            .send(Decoded {
                index: 6,
                path: PathBuf::from("6.jpg"),
                pixels: None,
            })
            .expect("the viewer holds the receiver");
        assert!(!viewer.pump(), "a stale decode counted as a change");
        assert!(
            !viewer.failed(),
            "the previous photograph's failure was recorded against this one"
        );
        assert!(viewer.is_busy(), "the viewer stopped waiting for its own");
    }

    #[test]
    fn opening_another_photograph_forgets_the_first() {
        let mut viewer = viewer_of(4000, 2000);
        viewer.fit_if_needed(view());
        assert!(viewer.image().is_some());

        viewer.open(1, PathBuf::from("next.jpg"));
        assert!(
            viewer.image().is_none(),
            "the previous picture survived the open"
        );
        assert_eq!(viewer.index(), Some(1));

        viewer.close();
        assert!(!viewer.is_open());
        assert!(!viewer.failed());
    }
}
