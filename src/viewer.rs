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
//! # One decode at a time, cancelled by dropping the answer
//!
//! Opening a photograph spawns a thread and keeps the receiving end of a
//! channel. Opening the next one replaces that receiver, which drops it, which
//! makes the old thread's `send` fail -- so a superseded decode delivers
//! nothing and exits. That is the whole of the cancellation the C# version
//! spends a `CancellationTokenSource` on, and it lands in the same place the
//! thumbnail pool did: a decode already running finishes, because it has been
//! paid for, and only its result is thrown away.

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;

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
    loading: Option<mpsc::Receiver<Option<Pixels>>>,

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
        Viewer {
            index: None,
            path: None,
            image: None,
            natural: None,
            failed: false,
            loading: None,
            zoom: 1.0,
            offset: Offset::ZERO,
            needs_fit: false,
            view: None,
            pinch_from: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.index.is_some()
    }

    /// Whether a decode is in flight. While this is true the album asks for
    /// another frame, because the frame the picture lands in is the frame that
    /// can show it.
    pub fn is_busy(&self) -> bool {
        self.loading.is_some()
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
    /// The previous decode's receiver goes first, on purpose: dropping it is
    /// what tells the thread behind it that nobody is listening.
    pub fn open(&mut self, index: usize, path: PathBuf) {
        self.loading = None;
        self.index = Some(index);
        self.path = Some(path.clone());
        self.image = None;
        self.natural = None;
        self.failed = false;
        self.needs_fit = true;
        self.zoom = 1.0;
        self.offset = Offset::ZERO;
        self.pinch_from = None;

        let (sender, receiver) = mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name(String::from("album.viewer"))
            .spawn(move || {
                let _ = sender.send(native::decode_full(&path, MAX_EDGE));
            });
        match spawned {
            Ok(_) => self.loading = Some(receiver),
            // Out of threads. Decoding on the UI thread instead would freeze
            // the window for a second, which is the one thing this application
            // is written to avoid.
            Err(_) => self.failed = true,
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
        self.loading = None;
        self.failed = false;
        self.needs_fit = true;
        self.zoom = 1.0;
        self.offset = Offset::ZERO;
        self.pinch_from = None;
    }

    pub fn close(&mut self) {
        self.loading = None;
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

    /// Collects a finished decode. Returns whether anything changed.
    pub fn pump(&mut self) -> bool {
        let Some(receiver) = &self.loading else {
            return false;
        };
        let decoded = match receiver.try_recv() {
            Ok(decoded) => decoded,
            Err(mpsc::TryRecvError::Empty) => return false,
            // The thread went away without sending, which it only does if it
            // panicked. Nothing is coming.
            Err(mpsc::TryRecvError::Disconnected) => None,
        };
        self.loading = None;

        // The one place a full-size `Image` is made, and it has to be this
        // thread: an image is a raw engine handle. What crossed is bytes.
        let image = decoded.and_then(|pixels| {
            let size = Size::new(pixels.width as f32, pixels.height as f32);
            Image::from_pixels(&pixels.pixels, pixels.width, pixels.height).map(|it| (it, size))
        });
        match image {
            Some((image, size)) => {
                self.image = Some(Rc::new(image));
                self.natural = Some(size);
                self.needs_fit = true;
            }
            None => self.failed = true,
        }
        true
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
