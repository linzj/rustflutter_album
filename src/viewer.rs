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
//!
//! # Two tiles, not one picture
//!
//! A photograph is held as up to two decodes rather than one, because the two
//! questions the viewer is asked have different answers:
//!
//!   * *what is this photograph* -- the whole of it, at the window's
//!     resolution. Twelve megapixels of a 48-megapixel file, because the other
//!     thirty-six cannot be shown on a screen this size and would cost a
//!     texture, the driver's copy of that texture, and the decode.
//!
//!   * *what is in this corner of it* -- one rectangle, at close to one pixel
//!     for one, once the reader has zoomed past what the first decode holds.
//!     A window's worth of pixels whatever the file's size, because a window
//!     is all that is on screen.
//!
//! So the base tile is the whole photograph and the detail tile is the part
//! being looked at, drawn over it. Zooming in fetches a sharper rectangle;
//! zooming out gives it back. The base underneath is what makes that bearable
//! to watch -- a pan that outruns the decoded rectangle shows the base's
//! pixels for a frame or two rather than a hole.
//!
//! Upstream has no equivalent, because Flutter never shows a photograph at
//! more than the resolution it decoded: `ResizeImage` picks a size once, and
//! `paintImage` measures that decode against `outputSize * devicePixelRatio`
//! and, in debug, tells you off for the difference. This viewer has to zoom,
//! so it asks the same question every frame instead of once -- see
//! [`Viewer::ensure_decode`] -- and the answer is a size *and* a rectangle.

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

use crate::native;

/// The longest edge a full decode is scaled to.
///
/// A 48-megapixel phone photograph is 8000 pixels across and would be 256 MB as
/// an RGBA texture; at 4096 it is 67 MB and still more detail than any window
/// on this machine can show. The original used 6000 because it had a tiled
/// Direct2D surface to put it on; one engine image is one texture, and 4096 is
/// inside every GLES implementation's guaranteed maximum.
pub const MAX_EDGE: i32 = 4096;

/// How much more resolution the screen has to want before a decode is redone.
///
/// Nothing is free about a decode, and a window dragged one pixel wider should
/// not cost one. Five per cent is below what an eye can see in a photograph
/// and above what a resize, a scrollbar or a rounding does.
const SHARPEN_RATIO: f32 = 1.05;

/// How much beyond the window a detail decode reaches, as a fraction of what
/// is visible.
///
/// The reader pans in small movements and each one that leaves the decoded
/// rectangle is a decode. A margin makes most of them land inside it, and
/// costs a little under a third more pixels than the window holds.
const DETAIL_MARGIN: f32 = 0.15;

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

/// A rectangle of the upright photograph, in the photograph's own pixels.
///
/// Upright: what the reader sees, after the EXIF orientation. The decoder
/// addresses the file the other way round, which is what
/// [`native::Region::from_upright`] is for and the only place the difference
/// is spelled out.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Crop {
    x: i32,
    y: i32,
    width: i32,
    height: i32,
}

impl Crop {
    fn contains(&self, other: &Crop) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.x + other.width <= self.x + self.width
            && other.y + other.height <= self.y + self.height
    }
}

/// What is being asked of the decoder: which part of the photograph, and how
/// many pixels of it.
///
/// Upstream's `ResizeImageKey`, which is a provider plus a width and a height:
/// two decodes of one file at two sizes are two different things and are
/// cached apart. This is that key with a rectangle added, and it is compared
/// for the same reason -- to know whether what is being asked for is what was
/// already asked for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Want {
    /// The part of the photograph, or `None` for the whole of it.
    crop: Option<Crop>,
    /// The longest edge that part may be decoded to. Upstream's
    /// `cacheWidth`/`cacheHeight`, which `ResizeImage` turns into a decode at
    /// that size rather than a full-size decode and a scale at paint time --
    /// "the cached image will be directly decoded and stored at the resolution
    /// defined by width and height", `image_provider.dart`.
    max_edge: i32,
}

/// A decoded piece of the open photograph, and where in it that piece is.
struct Tile {
    image: Rc<Image>,
    /// The part of the upright photograph this holds.
    crop: Crop,
    /// The decoded buffer's own size in pixels.
    ///
    /// Kept here rather than asked of the `Image` because the decode already
    /// reported it, and `Image::size` is an FFI call for a pair of numbers
    /// this side had in its hand a moment earlier -- twice a frame, every
    /// frame, while a photograph is open.
    size: Size,
}

impl Tile {
    /// Decoded pixels per photograph pixel: how much of the photograph's own
    /// detail this tile actually holds.
    fn scale(&self) -> f32 {
        if self.crop.width <= 0 {
            return 0.0;
        }
        self.size.width / self.crop.width as f32
    }
}

/// What the worker should decode next, if anything.
struct Request {
    index: usize,
    path: PathBuf,
    want: Want,
    /// The same rectangle in the frame's own pixels, which is what the decoder
    /// takes. Worked out on this side because this side is the one that knows
    /// the orientation.
    region: Option<native::Region>,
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
    /// What was asked for, so the answer can be put where it belongs -- and so
    /// an answer to a question nobody is asking any more can be recognised.
    want: Want,
    decode: Option<native::Decode>,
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
        let decode = native::decode_region(&request.path, request.region, request.want.max_edge);
        let sent = answers.send(Decoded {
            index: request.index,
            path: request.path,
            want: request.want,
            decode,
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
    /// The whole photograph, at the window's resolution. What the reader sees
    /// when they open it, and the backdrop everything else is drawn on.
    base: Option<Tile>,
    /// The part of it they have zoomed into, at closer to its own resolution.
    /// `None` whenever the base tile is as sharp as the screen can tell.
    detail: Option<Tile>,
    /// The photograph's own size in pixels, upright.
    ///
    /// The photograph's, not the decode's: the zoom is a scale on *this*, so a
    /// tile that arrives at a different resolution changes what is on screen
    /// and not where it is. That is the whole reason this is the photograph's
    /// size and not the buffer's.
    natural: Option<Size>,
    /// The frame's own size and which way up it is, as the decoder reported
    /// them. What a rectangle of the upright photograph is turned back into a
    /// rectangle of the file with.
    frame: (i32, i32),
    orientation: u16,
    /// Set when a decode came back with nothing. Distinct from "still loading":
    /// one says wait, the other says do not.
    failed: bool,
    /// Set when a *rectangle* came back with nothing, which is not the same
    /// thing: the whole photograph is still on screen. Asking again would fail
    /// again, once a frame, so this photograph goes without its detail tile.
    detail_failed: bool,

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
    /// What was last put in the worker's slot, so that a question already
    /// asked is not asked again once a frame until it is answered.
    pending: Option<Want>,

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
            base: None,
            detail: None,
            natural: None,
            frame: (0, 0),
            orientation: 1,
            failed: false,
            detail_failed: false,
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
            pending: None,
            view: None,
            pinch_from: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.index.is_some()
    }

    /// Whether anything the viewer asked for is still on its way. While this
    /// is true the album asks for another frame, because the frame the picture
    /// lands in is the frame that can show it.
    ///
    /// A rectangle counts as well as the whole photograph. Nothing else would
    /// wake the loop: the reader lets go of the wheel, the sharper tile
    /// arrives a hundred milliseconds later, and without this the picture
    /// stays soft until they happen to move the mouse.
    ///
    /// Read off the model rather than tracked -- a photograph is open, nothing
    /// has failed, and either there is no picture or there is a question
    /// outstanding. A field claiming the same thing could only ever come to
    /// disagree with them.
    pub fn is_busy(&self) -> bool {
        self.index.is_some() && !self.failed && (self.base.is_none() || self.pending.is_some())
    }

    pub fn index(&self) -> Option<usize> {
        self.index
    }

    pub fn image(&self) -> Option<&Rc<Image>> {
        self.base.as_ref().map(|tile| &tile.image)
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
        self.path = Some(path);
        self.base = None;
        self.detail = None;
        self.natural = None;
        self.frame = (0, 0);
        self.orientation = 1;
        self.failed = false;
        self.detail_failed = false;
        self.needs_fit = true;
        self.zoom = 1.0;
        self.offset = Offset::ZERO;
        self.pinch_from = None;
        self.pending = None;

        if !self.start_worker() {
            // Out of threads. Decoding on the UI thread instead would freeze
            // the window for a second, which is the one thing this application
            // is written to avoid.
            self.failed = true;
            return;
        }
        // The whole photograph first, always: it is what the reader asked to
        // see, and until it lands this side does not even know how big the
        // photograph is, which is what every rectangle below is measured in.
        let max_edge = self.wanted_edge();
        self.request(Want {
            crop: None,
            max_edge,
        });
    }

    /// Puts `want` in the worker's slot, unless it is already there.
    ///
    /// Replaced, never appended. What was in the slot is either a photograph
    /// the reader has already left or a rectangle they have already zoomed
    /// past, and neither is worth a decode.
    fn request(&mut self, want: Want) {
        if self.pending == Some(want) {
            return;
        }
        let (Some(index), Some(path)) = (self.index, self.path.clone()) else {
            return;
        };
        if !self.start_worker() {
            return;
        }
        let region = want.crop.map(|crop| {
            native::Region::from_upright(
                crop.x,
                crop.y,
                crop.width,
                crop.height,
                self.frame,
                self.orientation,
            )
        });
        if let Ok(mut guard) = self.slot.wanted.lock() {
            guard.0 = Some(Request {
                index,
                path,
                want,
                region,
            });
        }
        self.pending = Some(want);
        self.slot.ready.notify_one();
    }

    /// The longest edge the window itself can show.
    fn wanted_edge(&self) -> i32 {
        if self.window_edge <= 0 {
            return MAX_EDGE;
        }
        self.window_edge.clamp(MIN_EDGE, MAX_EDGE)
    }

    /// The longest edge the whole photograph is decoded to: what the window
    /// can show, and never more than the photograph has.
    ///
    /// The clamp downwards is upstream's `allowUpscaling: false`. A decoder
    /// asked for more pixels than the file holds gives back the file's, so
    /// asking is not wrong so much as it is a promise this side would then
    /// believe -- and go on believing every frame, re-asking for a size it can
    /// never be given.
    fn base_edge(&self, natural: Size) -> i32 {
        let photograph = natural.width.max(natural.height).ceil() as i32;
        self.wanted_edge().min(photograph.max(1))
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

    /// Asks for a decode, if what is on screen is not what is decoded.
    ///
    /// Called once a frame from [`fit_if_needed`], which is one place rather
    /// than three on purpose: a window that grows, a zoom that goes past the
    /// decode and a pan that leaves the decoded rectangle are the same
    /// question asked three ways, and a trigger hung off each of the three is
    /// three chances to answer it differently.
    ///
    /// The question is upstream's. `paintImage` measures the decode it was
    /// given against `outputSize * devicePixelRatio` -- the rectangle the
    /// image is painted into, in device pixels -- and in debug says so out
    /// loud, telling you the `cacheWidth` you should have asked for. A
    /// `ResizeImage` given that width is a different `ResizeImageKey` and so a
    /// different decode. All that is different here is that the answer is a
    /// rectangle as well as a size, and that it is asked every frame instead
    /// of once, because a viewer that zooms changes the answer.
    ///
    /// [`fit_if_needed`]: Viewer::fit_if_needed
    fn ensure_decode(&mut self, view: Size) {
        let (Some(natural), Some(base)) = (self.natural(), self.base.as_ref()) else {
            return;
        };

        // The whole photograph, at what the window can show. A window that has
        // grown -- dragged wider, maximised, moved to a bigger screen -- wants
        // more pixels than the decode on screen holds, and until it is asked
        // for them the picture is the old decode stretched.
        let base_edge = self.base_edge(natural);
        if base.size.width.max(base.size.height) * SHARPEN_RATIO < base_edge as f32 {
            self.request(Want {
                crop: None,
                max_edge: base_edge,
            });
            return;
        }

        // What the screen is asking of the photograph, in its own pixels: one
        // device pixel wants one photograph pixel, and never more than the
        // photograph has.
        let wanted = (self.zoom * self.device_pixel_ratio).min(1.0);
        if self.detail_failed || wanted <= base.scale() * SHARPEN_RATIO {
            // The base tile is already as sharp as this screen can tell. A
            // detail tile here would be a second texture holding a picture the
            // reader cannot tell from the first.
            self.detail = None;
            return;
        }

        let Some(visible) = self.visible_crop(view, natural) else {
            return;
        };
        if let Some(detail) = self.detail.as_ref() {
            if detail.crop.contains(&visible) && wanted <= detail.scale() * SHARPEN_RATIO {
                return;
            }
        }
        // The margin is a convenience and it is the first thing to go. On a
        // big window at a high device pixel ratio the visible rectangle alone
        // is close to the texture limit, and keeping a margin round it would
        // mean scaling the whole thing down to fit -- paying in detail the
        // reader can see for decodes they may never need.
        let padded = self.padded_crop(visible, natural);
        let crop = if padded.width.max(padded.height) as f32 * wanted > MAX_EDGE as f32 {
            visible
        } else {
            padded
        };
        let longest = crop.width.max(crop.height) as f32 * wanted;
        self.request(Want {
            crop: Some(crop),
            max_edge: (longest.ceil() as i32).clamp(1, MAX_EDGE),
        });
    }

    /// The part of the photograph the window is showing, in photograph pixels.
    ///
    /// `None` when none of it is -- a pan that has thrown the picture off the
    /// edge of the window, which the gesture handling allows.
    fn visible_crop(&self, view: Size, natural: Size) -> Option<Crop> {
        if self.zoom <= 0.0 || !self.zoom.is_finite() {
            return None;
        }
        let left = (-self.offset.dx / self.zoom).max(0.0).floor();
        let top = (-self.offset.dy / self.zoom).max(0.0).floor();
        let right = ((view.width - self.offset.dx) / self.zoom)
            .min(natural.width)
            .ceil();
        let bottom = ((view.height - self.offset.dy) / self.zoom)
            .min(natural.height)
            .ceil();
        if !(right > left && bottom > top) {
            return None;
        }
        Some(Crop {
            x: left as i32,
            y: top as i32,
            width: (right - left) as i32,
            height: (bottom - top) as i32,
        })
    }

    /// `visible` with a margin round it, clipped to the photograph.
    ///
    /// The margin is what makes panning bearable: without it every movement of
    /// the mouse leaves the decoded rectangle and asks for another one.
    fn padded_crop(&self, visible: Crop, natural: Size) -> Crop {
        let pad_x = (visible.width as f32 * DETAIL_MARGIN).round() as i32;
        let pad_y = (visible.height as f32 * DETAIL_MARGIN).round() as i32;
        let full = (natural.width.round() as i32, natural.height.round() as i32);
        let left = (visible.x - pad_x).max(0);
        let top = (visible.y - pad_y).max(0);
        let right = (visible.x + visible.width + pad_x).min(full.0);
        let bottom = (visible.y + visible.height + pad_y).min(full.1);
        Crop {
            x: left,
            y: top,
            width: (right - left).max(1),
            height: (bottom - top).max(1),
        }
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
        self.base = Some(whole_of(natural));
        self.detail = None;
        self.natural = Some(natural);
        self.frame = (natural.width as i32, natural.height as i32);
        self.orientation = 1;
        self.failed = false;
        self.detail_failed = false;
        self.needs_fit = true;
        self.zoom = 1.0;
        self.offset = Offset::ZERO;
        self.pinch_from = None;
    }

    pub fn close(&mut self) {
        self.forget_request();
        self.index = None;
        self.path = None;
        self.base = None;
        self.detail = None;
        self.natural = None;
        self.failed = false;
        self.detail_failed = false;
        self.pinch_from = None;
        self.pending = None;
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

            // The question this answers is no longer outstanding, whether
            // or not it was answered well.
            if self.pending == Some(decoded.want) {
                self.pending = None;
            }

            // The one place a full-size `Image` is made, and it has to be this
            // thread: an image is a raw engine handle. What crossed is bytes.
            // The bytes are freed at the end of this closure, which is as soon
            // as the engine has them.
            let made = decoded.decode.and_then(|decode| {
                let pixels = &decode.pixels;
                let image = Image::from_pixels(&pixels.pixels, pixels.width, pixels.height)?;
                let size = Size::new(pixels.width as f32, pixels.height as f32);
                let frame = if decode.frame.0 > 0 && decode.frame.1 > 0 {
                    decode.frame
                } else {
                    // A decoder that did not say -- the portable one, which
                    // applies no orientation, and the stub the tests run
                    // against. What came back is then the frame as far as
                    // anything here can tell.
                    (pixels.width, pixels.height)
                };
                Some((Rc::new(image), size, frame, decode.orientation))
            });

            let Some((image, size, frame, orientation)) = made else {
                match decoded.want.crop {
                    // The whole photograph would not decode. That is this
                    // photograph failing, and the viewer says so.
                    None => self.failed = true,
                    // One rectangle of it would not, which is a sharpening
                    // that did not happen rather than a failure: the whole
                    // photograph is still on screen. Not asked for again --
                    // it would fail again, once a frame, for as long as the
                    // reader stayed zoomed in.
                    Some(_) => self.detail_failed = true,
                }
                continue;
            };

            match decoded.want.crop {
                None => {
                    // The whole photograph. What came back with it is how big
                    // the photograph is and which way up, which is what every
                    // rectangle asked for later is worked out from.
                    self.frame = frame;
                    self.orientation = orientation;
                    let upright = native::upright_size(frame, orientation);
                    let natural = if upright.0 > 0 && upright.1 > 0 {
                        Size::new(upright.0 as f32, upright.1 as f32)
                    } else {
                        size
                    };
                    // A photograph that had no size is a new one, and a new
                    // one is fitted to the window. The same one again, decoded
                    // larger because the window grew, is not: the zoom is a
                    // scale on the photograph rather than on the buffer, so
                    // there is nothing to put back.
                    if self.natural.is_none() {
                        self.needs_fit = true;
                    }
                    self.natural = Some(natural);
                    self.base = Some(Tile {
                        image,
                        crop: whole(natural),
                        size,
                    });
                }
                Some(crop) => self.detail = Some(Tile { image, crop, size }),
            }
            crate::map::map_dbg!(
                "viewer: #{} decoded {}x{} of {:?}, {} images live",
                decoded.index,
                size.width as i32,
                size.height as i32,
                decoded.want.crop,
                rustflutter::painting::live_images()
            );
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
        if self.base.is_none() {
            return;
        }
        if self.needs_fit {
            self.fit(view);
        } else if self.view.is_some_and(|previous| previous != view) {
            let previous = self.view.expect("checked just above");
            if self.zoom <= self.fit_zoom(previous) + FIT_EPSILON {
                self.fit(view);
            } else {
                // Left alone, but the new size is what the next resize
                // compares against -- otherwise a zoomed photograph would be
                // measured against a window that has not existed for some
                // time.
                self.view = Some(view);
            }
        }
        // And whatever the transform ended up being, the decode is measured
        // against it. This is the one caller; see `ensure_decode` for why
        // there is only one.
        self.ensure_decode(view);
    }

    fn center(&mut self, view: Size) {
        let Some((_, drawn)) = self.destination() else {
            return;
        };
        self.offset = Offset::new(
            (view.width - drawn.width) / 2.0,
            (view.height - drawn.height) / 2.0,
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
        if self.base.is_none() {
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
        if self.base.is_none() {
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
        if self.base.is_none() || !scale.is_finite() || scale <= 0.0 {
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
        if self.base.is_none() {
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
    ///
    /// Up to two pictures, base first: the whole photograph, and over the part
    /// of it the reader has zoomed into, the same part decoded sharper. They
    /// are the same picture at two resolutions and land in exactly the same
    /// place, so the seam is invisible while the detail tile covers the
    /// window, and while it does not what shows through is the photograph
    /// rather than a hole.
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

        for tile in [self.base.as_ref(), self.detail.as_ref()]
            .into_iter()
            .flatten()
        {
            let (offset, size) = self.placement(tile);
            // Fill rather than Contain: the box is already the exact shape the
            // transform asks for, so asking the image to fit inside it would
            // let it decide the size a second time.
            stack = stack.push_positioned(
                Box::new(RenderImage::new(Rc::clone(&tile.image)).with_fit(BoxFit::Fill)),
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

    /// Where a tile goes, in view coordinates.
    ///
    /// The tile covers a rectangle of the photograph and the photograph is
    /// drawn at `offset` scaled by `zoom`, so this is that rectangle put
    /// through the same transform -- which is what makes two tiles at two
    /// resolutions line up: they are not placed relative to each other at all.
    fn placement(&self, tile: &Tile) -> (Offset, Size) {
        (
            Offset::new(
                self.offset.dx + tile.crop.x as f32 * self.zoom,
                self.offset.dy + tile.crop.y as f32 * self.zoom,
            ),
            Size::new(
                tile.crop.width as f32 * self.zoom,
                tile.crop.height as f32 * self.zoom,
            ),
        )
    }
}

/// The rectangle that is all of a photograph of this size.
fn whole(natural: Size) -> Crop {
    Crop {
        x: 0,
        y: 0,
        width: natural.width.round() as i32,
        height: natural.height.round() as i32,
    }
}

/// A base tile covering a photograph of this size, with a picture in it that
/// is not one. For the tests, which are about the geometry.
#[cfg(test)]
fn whole_of(natural: Size) -> Tile {
    Tile {
        image: Rc::new(Image::from_pixels(&[0u8; 4], 1, 1).expect("the stub allocates")),
        crop: whole(natural),
        size: natural,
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
        let natural = Size::new(width as f32, height as f32);
        viewer.base = Some(whole_of(natural));
        viewer.natural = Some(natural);
        viewer.frame = (width, height);
        viewer.needs_fit = true;
        viewer
    }

    /// The same, with the base tile holding `decoded` pixels along the
    /// photograph's longest edge rather than all of them.
    ///
    /// Which is every photograph this file is about: a 48-megapixel file shown
    /// whole in a 2000-pixel window is decoded to 2000 pixels, and what the
    /// reader can see beyond that is what the detail tile is for.
    fn viewer_decoded_at(width: i32, height: i32, decoded: i32) -> Viewer {
        let mut viewer = viewer_of(width, height);
        let natural = viewer.natural.expect("viewer_of set it");
        let scale = decoded as f32 / natural.width.max(natural.height);
        viewer.base = Some(Tile {
            size: Size::new(
                (natural.width * scale).round(),
                (natural.height * scale).round(),
            ),
            ..whole_of(natural)
        });
        viewer
    }

    /// A tile of `crop`, decoded at one pixel for one.
    fn sharp_tile(crop: Crop) -> Tile {
        Tile {
            image: Rc::new(Image::from_pixels(&[0u8; 4], 1, 1).expect("the stub allocates")),
            crop,
            size: Size::new(crop.width as f32, crop.height as f32),
        }
    }

    /// What the worker hands back: a buffer of `width` x `height` taken from a
    /// frame of `frame`, the way the decoder reports it.
    fn decode_of(width: i32, height: i32, frame: (i32, i32)) -> native::Decode {
        native::Decode {
            pixels: native::Pixels {
                pixels: crate::native::PixelBuffer::Owned(vec![
                    0u8;
                    (width as usize)
                        * (height as usize)
                        * 4
                ]),
                width,
                height,
            },
            frame,
            orientation: 1,
        }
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
    fn a_window_that_grows_asks_for_the_photograph_again() {
        // The bug: `note_view` recorded the new window and nothing acted on
        // it, so a photograph opened in a small window and then maximised was
        // the small decode stretched across the big one.
        let mut viewer = viewer_decoded_at(4000, 3000, 1000);
        let small = Size::new(1000.0, 750.0);
        viewer.note_view(small, 1.0);
        viewer.fit_if_needed(small);
        assert_eq!(
            viewer.pending, None,
            "the decode already had every pixel this window can show"
        );

        let large = Size::new(2000.0, 1500.0);
        viewer.note_view(large, 1.0);
        viewer.fit_if_needed(large);
        assert_eq!(
            viewer.pending,
            Some(Want {
                crop: None,
                max_edge: 2000
            }),
            "the window doubled and the photograph was not asked for again"
        );
    }

    #[test]
    fn a_photograph_is_never_asked_for_at_more_than_it_has() {
        // Upstream's `allowUpscaling: false`. A 600-pixel photograph in a
        // 2000-pixel window is decoded at 600 and blown up on the GPU, because
        // asking for 2000 would be asking for pixels that are not in the file
        // -- and then asking again, every frame, on being given 600.
        let mut viewer = viewer_decoded_at(600, 400, 600);
        let view = Size::new(2000.0, 1500.0);
        viewer.note_view(view, 1.0);
        viewer.fit_if_needed(view);
        assert_eq!(viewer.pending, None, "more pixels than the file holds");
    }

    #[test]
    fn a_bigger_decode_of_the_same_photograph_leaves_it_where_it_is() {
        // The window grew and the photograph came back with more pixels. The
        // zoom is a scale on the photograph rather than on the buffer, so more
        // pixels are more detail and nothing else: not a different size on
        // screen, not a different place, and not a refit.
        let mut viewer = viewer_decoded_at(4000, 3000, 1000);
        viewer.needs_fit = false;
        viewer.zoom = 0.25;
        viewer.offset = Offset::new(-10.0, -20.0);

        viewer
            .answers
            .send(Decoded {
                index: 0,
                path: PathBuf::from("photo.jpg"),
                want: Want {
                    crop: None,
                    max_edge: 2000,
                },
                decode: Some(decode_of(200, 150, (4000, 3000))),
            })
            .expect("the viewer holds the receiver");
        assert!(viewer.pump(), "the decode was not taken");

        assert_eq!(viewer.zoom, 0.25, "a sharper decode changed the zoom");
        assert_eq!(viewer.offset.dx, -10.0);
        assert_eq!(viewer.offset.dy, -20.0);
        assert!(
            !viewer.needs_fit,
            "a re-decode threw away the reader's place"
        );
        assert_eq!(
            viewer.natural(),
            Some(Size::new(4000.0, 3000.0)),
            "the photograph is its own size, not the buffer's"
        );
    }

    #[test]
    fn zooming_in_asks_for_the_part_that_is_visible_rather_than_all_of_it() {
        // The feature. At one pixel for one, a 48-megapixel photograph in this
        // window shows 2 megapixels of itself; the other 46 are not on screen
        // and are not worth a decode, a texture, or the driver's copy of that
        // texture.
        let mut viewer = viewer_decoded_at(8000, 6000, 2000);
        let view = Size::new(2000.0, 1000.0);
        viewer.note_view(view, 1.0);
        viewer.fit_if_needed(view);
        assert_eq!(viewer.pending, None, "the fitted decode was enough");

        // In to one photograph pixel per screen pixel, looking at a corner.
        viewer.zoom = 1.0;
        viewer.offset = Offset::new(-3000.0, -2000.0);
        viewer.fit_if_needed(view);

        let want = viewer.pending.expect("nothing sharper was asked for");
        let crop = want.crop.expect("the whole photograph, not a part of it");
        let visible = Crop {
            x: 3000,
            y: 2000,
            width: 2000,
            height: 1000,
        };
        assert!(
            crop.contains(&visible),
            "the rectangle asked for does not cover the window: {crop:?}"
        );
        assert!(
            crop.width < 8000 && crop.height < 6000,
            "the whole photograph was asked for after all: {crop:?}"
        );
        assert!(
            want.max_edge <= 3000,
            "a window's worth of pixels, not a file's: {}",
            want.max_edge
        );
    }

    #[test]
    fn the_margin_gives_way_before_the_sharpness_does() {
        // A big window on a high-resolution screen: what the reader can see is
        // already close to the largest texture there is, and a margin round it
        // would push the decode past that -- which is paid for in the detail
        // they are looking at.
        let mut viewer = viewer_decoded_at(8000, 6000, 3840);
        let view = Size::new(1920.0, 1080.0);
        viewer.note_view(view, 2.0);
        viewer.fit_if_needed(view);
        assert_eq!(viewer.pending, None, "the fitted decode was enough");

        // One photograph pixel per device pixel, which at this ratio is half
        // a logical pixel.
        viewer.zoom = 0.5;
        viewer.offset = Offset::new(-1000.0, -1000.0);
        viewer.fit_if_needed(view);

        let want = viewer.pending.expect("nothing sharper was asked for");
        let crop = want.crop.expect("a rectangle");
        assert_eq!(
            (crop.width, crop.height),
            (3840, 2160),
            "the margin was kept and the reader paid for it"
        );
        assert_eq!(
            want.max_edge, 3840,
            "what is on screen is not at one pixel for one"
        );
    }

    #[test]
    fn a_decode_in_flight_keeps_the_frame_loop_turning() {
        // The reader lets go of the wheel and the sharper tile is a hundred
        // milliseconds behind them. Nothing else would ask for the frame it
        // lands in.
        let mut viewer = viewer_decoded_at(8000, 6000, 2000);
        let view = Size::new(2000.0, 1000.0);
        viewer.note_view(view, 1.0);
        viewer.fit_if_needed(view);
        assert!(
            !viewer.is_busy(),
            "nothing was asked for, so nothing is due"
        );

        viewer.zoom = 1.0;
        viewer.offset = Offset::new(-3000.0, -2000.0);
        viewer.fit_if_needed(view);
        assert!(viewer.pending.is_some());
        assert!(
            viewer.is_busy(),
            "a rectangle is on its way and no frame will be asked for"
        );
    }

    #[test]
    fn a_pan_inside_the_decoded_rectangle_asks_for_nothing() {
        // The margin earning its keep: a reader dragging a photograph moves it
        // a few pixels at a time, and a decode for every one of those would be
        // a decode every frame.
        let mut viewer = viewer_decoded_at(8000, 6000, 2000);
        let view = Size::new(2000.0, 1000.0);
        viewer.note_view(view, 1.0);
        viewer.fit_if_needed(view);
        viewer.zoom = 1.0;
        viewer.offset = Offset::new(-3000.0, -2000.0);
        viewer.fit_if_needed(view);

        // The answer lands.
        let crop = viewer.pending.expect("asked").crop.expect("a rectangle");
        viewer.detail = Some(sharp_tile(crop));
        viewer.pending = None;

        viewer.pan(Offset::new(-50.0, -20.0));
        viewer.fit_if_needed(view);
        assert_eq!(viewer.pending, None, "a nudge cost a decode");

        viewer.pan(Offset::new(-600.0, 0.0));
        viewer.fit_if_needed(view);
        assert!(
            viewer.pending.is_some(),
            "a pan out of the decoded rectangle went unnoticed"
        );
    }

    #[test]
    fn zooming_back_out_gives_the_sharp_tile_back() {
        let mut viewer = viewer_decoded_at(8000, 6000, 2000);
        let view = Size::new(2000.0, 1000.0);
        viewer.note_view(view, 1.0);
        viewer.fit_if_needed(view);
        viewer.zoom = 1.0;
        viewer.offset = Offset::new(-3000.0, -2000.0);
        viewer.fit_if_needed(view);
        viewer.detail = Some(sharp_tile(
            viewer.pending.expect("asked").crop.expect("a rectangle"),
        ));

        viewer.fit(view);
        viewer.fit_if_needed(view);
        assert!(
            viewer.detail.is_none(),
            "the sharp tile was held on to after the reader zoomed out of it"
        );
    }

    #[test]
    fn the_sharp_tile_lands_exactly_over_the_part_it_is_of() {
        // Both tiles are placed by putting their rectangle through the same
        // transform, which is what makes them line up: neither is positioned
        // relative to the other, so there is nothing to drift.
        let mut viewer = viewer_decoded_at(4000, 3000, 1000);
        viewer.zoom = 2.0;
        viewer.offset = Offset::new(-100.0, -50.0);

        let (offset, size) = viewer.placement(&sharp_tile(Crop {
            x: 300,
            y: 200,
            width: 400,
            height: 100,
        }));
        assert_eq!(offset.dx, -100.0 + 600.0);
        assert_eq!(offset.dy, -50.0 + 400.0);
        assert_eq!(size.width, 800.0);
        assert_eq!(size.height, 200.0);

        let (base, whole) = viewer.placement(viewer.base.as_ref().expect("a base tile"));
        assert_eq!(base.dx, -100.0);
        assert_eq!(base.dy, -50.0);
        assert_eq!(whole.width, 8000.0, "the base covers the whole photograph");
    }

    #[test]
    fn a_rectangle_that_will_not_decode_leaves_the_photograph_alone() {
        // A failed detail decode is a sharpening that did not happen. The
        // photograph is still on screen, so it is not a failure -- and it is
        // not asked for again either, because it would fail again once a frame
        // for as long as the reader stayed zoomed in.
        let mut viewer = viewer_decoded_at(4000, 3000, 1000);
        let want = Want {
            crop: Some(Crop {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            }),
            max_edge: 100,
        };
        viewer.pending = Some(want);
        viewer
            .answers
            .send(Decoded {
                index: 0,
                path: PathBuf::from("photo.jpg"),
                want,
                decode: None,
            })
            .expect("the viewer holds the receiver");
        viewer.pump();

        assert!(
            !viewer.failed(),
            "one rectangle failed the whole photograph"
        );
        assert!(viewer.image().is_some(), "the picture went with it");
        assert!(
            viewer.detail_failed,
            "it will be asked for again every frame"
        );
        assert_eq!(viewer.pending, None);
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
                want: Want {
                    crop: None,
                    max_edge: MAX_EDGE,
                },
                decode: None,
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
