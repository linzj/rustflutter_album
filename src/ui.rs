//! The screen: a toolbar and the grid under it, and the wiring that connects
//! them to the model.
//!
//! Two things here are worth reading for what they say about the framework
//! rather than about the album:
//!
//! **The view size comes from the top.** The framework's `BuildContext` carries
//! the element and the clock but not the view's geometry -- upstream that is
//! `MediaQuery`, an `InheritedWidget`, and the dependency tracking one needs is
//! not written yet. So the size arrives as a field on [`HomePage`], set by
//! [`AlbumApp::build`], which the host calls again whenever the view resizes.
//! The grid needs the viewport height to know which rows exist, and this is
//! where it gets it.
//!
//! **Background work reaches the tree through `begin_frame`.** A scan batch or
//! a decoded thumbnail arrives on a channel, not in a callback, and
//! [`AlbumApp::begin_frame`] is what drains them. Something then has to tell the
//! element tree that the page is out of date, and that is what the
//! [`StateHandle`] in `sink` is for: the page publishes its own handle while
//! building, and the frame loop uses it to mark the page dirty. It is the same
//! shape as `setState` from inside a `Stream` listener, with the listener
//! replaced by the loop the framework was already running.

use std::cell::RefCell;
use std::rc::Rc;

use rustflutter::ElementTree;
use rustflutter::gestures::PointerHandlers;
use rustflutter::prelude::*;
use rustflutter::render::{CrossAxisAlignment, EdgeInsets, RenderFlex, Size};
use rustflutter::widgets::{BoxedWidget, Container, Empty, Expanded, Pointer, SizedBox, Text};

use crate::album::Album;
use crate::grid::{self, GridMetrics};

/// The toolbar's height: a 44-pixel button with 8 above and below.
pub const TOOLBAR_HEIGHT: f32 = 60.0;

const PICK_BUTTON: u64 = 1;
const GRID_REGION: u64 = 2;

/// One full turn of the scanning spinner.
const SPINNER_PERIOD_MICROS: i64 = 1_200_000;

/// The colour a cell shows until its thumbnail arrives. The original's, and it
/// is doing real work: a grid of these is the shape of the album, so scrolling
/// ahead of the decoders shows you where you are rather than a void.
pub const PLACEHOLDER: Color = Color::rgb(0x2B, 0x2B, 0x2B);

/// The palette, matched to the original so the two look like the same
/// application. The Dart version seeded a Material 3 dark scheme from the
/// Windows accent blue; this names the handful of colours that actually reach
/// the screen.
pub fn album_theme() -> Theme {
    Theme {
        background: Color::rgb(0x1B, 0x1B, 0x1B),
        surface: Color::rgb(0x2B, 0x2B, 0x2B),
        surface_variant: Color::rgb(0x33, 0x33, 0x33),
        outline: Color::rgb(0x3D, 0x3D, 0x3D),
        primary: Color::rgb(0x00, 0x78, 0xD4), // the Windows accent
        on_primary: Color::WHITE,
        text: Color::rgb(0xEC, 0xEC, 0xEC),
        text_muted: Color::rgb(0x9A, 0x9A, 0x9A),
        radius: 4.0,
        ..Theme::dark()
    }
}

/// What the page remembers between frames.
#[derive(Default)]
pub struct HomeState {
    /// Scroll offset in logical pixels. Clamped against the content on every
    /// build, because the album grows while it is being scrolled -- an offset
    /// that was in range when the wheel turned may not be by the frame that
    /// shows it.
    pub scroll: f32,
    /// Which button is held, if any. One field for the whole screen, which is
    /// the convention [`Button::wired`] documents.
    pub pressed: Option<u64>,
    /// Bumped to mark the page dirty when the model changed underneath it.
    pub revision: u64,
}

/// The application. Owns the model; the tree borrows it while building.
pub struct AlbumApp {
    model: Rc<RefCell<Album>>,
    sink: Rc<RefCell<Option<StateHandle<HomeState>>>>,
}

impl AlbumApp {
    pub fn new(model: Rc<RefCell<Album>>) -> AlbumApp {
        AlbumApp { model, sink: Rc::new(RefCell::new(None)) }
    }
}

impl WidgetApplication for AlbumApp {
    fn background(&self) -> Color {
        album_theme().background
    }

    fn build(&mut self, context: &rustflutter::app::BuildContext) -> AnyWidget {
        provide(
            album_theme(),
            stateful(HomePage {
                size: context.size,
                model: Rc::clone(&self.model),
                sink: Rc::clone(&self.sink),
            }),
        )
    }

    fn begin_frame(&mut self, context: &FrameContext) {
        // Drained before anything builds, so a build sees a settled model
        // rather than one moving underneath it.
        let changed = self.model.borrow_mut().pump();
        if changed {
            if let Some(handle) = self.sink.borrow().as_ref() {
                handle.set_state(|state| state.revision += 1);
            }
        }
        // A scan still walking, a decode still running, or a dialog still open:
        // each is a reason the next frame will differ from this one. When none
        // of them holds nothing asks, and the engine goes idle in front of a
        // finished album.
        if self.model.borrow().is_busy() {
            context.scheduler.request_frame();
        }
    }
}

/// The screen. Stateful because the scroll offset has to survive the rebuild
/// that scrolling causes.
struct HomePage {
    size: Size,
    model: Rc<RefCell<Album>>,
    sink: Rc<RefCell<Option<StateHandle<HomeState>>>>,
}

impl StatefulComponent for HomePage {
    type State = HomeState;

    fn build(
        &self,
        state: &HomeState,
        handle: StateHandle<HomeState>,
        context: &mut rustflutter::framework::BuildContext,
    ) -> AnyWidget {
        // Published so the frame loop can mark this element dirty when a
        // background thread produces something. Rewritten every build, which is
        // what keeps it pointing at the live element across a resize.
        *self.sink.borrow_mut() = Some(handle.clone());

        let theme = theme_of(context);
        let viewport_height = (self.size.height - TOOLBAR_HEIGHT).max(0.0);

        let (metrics, scroll, visible, status, scanning) = {
            let mut guard = self.model.borrow_mut();
            let album = &mut *guard;
            let count = album.photos.len();

            let metrics = GridMetrics::new(self.size.width, count);
            let scroll = state.scroll.clamp(0.0, metrics.max_scroll(viewport_height));
            let rows = metrics.visible_rows(scroll, viewport_height);
            let visible = metrics.indices(rows.clone(), count);

            // Slightly more than is on screen, so a flick lands on pictures
            // rather than placeholders. This is the whole of the realisation
            // window: the pipeline forgets everything outside it.
            let wanted = metrics.indices(metrics.with_overscan(rows), count);
            album.thumbnails.set_window(album.photos[wanted].to_vec());

            (metrics, scroll, visible, album.status.clone(), album.is_scanning())
        };

        let toolbar = toolbar(
            theme,
            status,
            scanning,
            state.pressed,
            handle.clone(),
            Rc::clone(&self.model),
            context.frame_time_micros(),
        );
        let grid = grid_area(
            metrics,
            scroll,
            metrics.max_scroll(viewport_height),
            handle,
            Rc::clone(&self.model),
            visible,
        );

        many(vec![toolbar, grid], move |children| {
            let mut children = children.into_iter();
            let (Some(toolbar), Some(grid)) = (children.next(), children.next()) else {
                return Box::new(Empty);
            };
            Box::new(
                RenderFlex::column()
                    .with_cross_axis_alignment(CrossAxisAlignment::Stretch)
                    .push(toolbar)
                    // The grid takes what the toolbar left, which is what makes
                    // `viewport_height` above the truth rather than a guess.
                    .push_flex(Expanded::new(grid)),
            )
        })
    }
}

/// The button, the status line and the scanning spinner.
#[allow(clippy::too_many_arguments)]
fn toolbar(
    theme: Rc<Theme>,
    status: String,
    scanning: bool,
    pressed: Option<u64>,
    handle: StateHandle<HomeState>,
    model: Rc<RefCell<Album>>,
    frame_time_micros: i64,
) -> AnyWidget {
    let button = Button::new(PICK_BUTTON, "选择文件夹")
        .with_pressed(pressed == Some(PICK_BUTTON))
        .with_handlers(
            PointerHandlers::new()
                .with_tap({
                    let handle = handle.clone();
                    move |_| {
                        // Opens the dialog on a thread of its own; the answer
                        // arrives through `Album::pump` a frame or many later.
                        model.borrow_mut().pick_folder();
                        handle.set_state(|state| state.revision += 1);
                    }
                })
                .with_press_change(move |down| {
                    handle.set_state(move |state| {
                        state.pressed = if down { Some(PICK_BUTTON) } else { None };
                    });
                }),
        );

    // Turned by the clock rather than by a controller: the spinner is a pure
    // function of the frame time, and frames are already being asked for while
    // a scan is running.
    let spinner: AnyWidget = if scanning {
        let turn = frame_time_micros.rem_euclid(SPINNER_PERIOD_MICROS) as f32
            / SPINNER_PERIOD_MICROS as f32;
        component(Spinner::new(turn).with_size(22.0))
    } else {
        leaf(|| SizedBox::new(22.0, 22.0))
    };

    many(vec![component(button), spinner], move |children| {
        let mut children = children.into_iter();
        let (Some(button), Some(spinner)) = (children.next(), children.next()) else {
            return Box::new(Empty);
        };
        let row = RenderFlex::row()
            .with_cross_axis_alignment(CrossAxisAlignment::Center)
            .with_spacing(12.0)
            .push(button)
            // One line, clipped rather than wrapped: the status is a folder's
            // worth of counting, and a toolbar that grows a second line as the
            // number passes ten thousand would move the grid under the reader.
            .push_flex(Expanded::new(
                Text::new(status.clone())
                    .with_size(theme.body_size)
                    .with_color(theme.text)
                    .with_max_lines(1),
            ))
            .push(spinner);

        Box::new(
            Container::new()
                .with_color(theme.surface)
                .with_height(TOOLBAR_HEIGHT)
                .with_padding(EdgeInsets::symmetric(12.0, 8.0))
                .with_child(row),
        )
    })
}

/// The scrollable grid.
///
/// A `leaf` rather than a widget per cell: the cells have no state of their own
/// -- a thumbnail lives in the pipeline's cache, not in the cell -- so there is
/// nothing for the element tree to preserve, and building two hundred elements
/// a frame to hold nothing would be the cost of virtualisation without its
/// benefit.
fn grid_area(
    metrics: GridMetrics,
    scroll: f32,
    max_scroll: f32,
    handle: StateHandle<HomeState>,
    model: Rc<RefCell<Album>>,
    visible: std::ops::Range<usize>,
) -> AnyWidget {
    let handlers = PointerHandlers::new()
        .with_scroll({
            let handle = handle.clone();
            move |delta| {
                let step = delta.dy;
                handle.set_state(move |state| {
                    state.scroll = (state.scroll + step).clamp(0.0, max_scroll);
                });
            }
        })
        // Dragging scrolls too, so a touchscreen or a trackpad behaves the way
        // the GridView it is being compared against does. The sign is opposite
        // to the wheel's: a finger moving down pulls the content down.
        .with_drag_update(move |drag| {
            let step = drag.delta.dy;
            handle.set_state(move |state| {
                state.scroll = (state.scroll - step).clamp(0.0, max_scroll);
            });
        });

    leaf(move || {
        let mut guard = model.borrow_mut();
        let album = &mut *guard;
        let cells = grid::build(
            &metrics,
            scroll,
            &album.photos,
            visible.clone(),
            &mut album.thumbnails,
            PLACEHOLDER,
        );
        Pointer::new(GRID_REGION, cells).with_handlers(handlers.clone())
    })
}

/// Builds the whole screen outside the shell, for the headless render and for
/// tests: the same widget tree, reconciled into the same element tree.
pub fn mount(model: Rc<RefCell<Album>>, size: Size) -> (ElementTree, BoxedWidget) {
    let mut tree = ElementTree::new();
    let app = provide(
        album_theme(),
        stateful(HomePage { size, model, sink: Rc::new(RefCell::new(None)) }),
    );
    tree.rebuild(app);
    let root = tree.build_render_tree().unwrap_or_else(|| Box::new(Empty));
    (tree, root)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use rustflutter::gestures::{
        GestureRouter, PointerChange, PointerEvent, PointerKind, SignalKind,
    };
    use rustflutter::render::{BoxConstraints, Offset};

    fn laid_out(model: Rc<RefCell<Album>>, width: f32, height: f32) -> BoxedWidget {
        let (_tree, mut root) = mount(model, Size::new(width, height));
        root.layout(BoxConstraints::tight(width, height));
        root
    }

    /// A folder of `count` photographs that were never on a disk. Everything
    /// above the decoder works on paths, so this exercises all of it.
    fn album_of(count: usize) -> Rc<RefCell<Album>> {
        let model = Rc::new(RefCell::new(Album::new()));
        model.borrow_mut().photos =
            (0..count).map(|index| PathBuf::from(format!("{index}.jpg"))).collect();
        model
    }

    /// One wheel notch of `dy` logical pixels over the middle of the grid.
    fn wheel(at: Offset, dy: f32) -> PointerEvent {
        PointerEvent {
            view_id: 0,
            device: 0,
            pointer_id: 1,
            change: PointerChange::Hover,
            kind: PointerKind::Mouse,
            // A scroll arrives as a hover carrying a signal rather than as its
            // own kind of event, which is the engine's shape, not ours.
            signal_kind: SignalKind::Scroll,
            buttons: 0,
            time_stamp_micros: 0,
            position: at,
            delta: Offset::ZERO,
            scroll_delta: Offset::new(0.0, dy),
            pressure: 0.0,
            local_position: at,
        }
    }

    #[test]
    fn an_empty_album_still_lays_out() {
        let model = Rc::new(RefCell::new(Album::new()));
        let root = laid_out(model, 900.0, 700.0);
        assert_eq!(root.size(), Size::new(900.0, 700.0));
    }

    #[test]
    fn the_grid_gets_what_the_toolbar_leaves() {
        let model = album_of(500);
        let root = laid_out(Rc::clone(&model), 900.0, 700.0);
        assert_eq!(root.size(), Size::new(900.0, 700.0));

        // The window the pipeline was asked for is the visible rows plus the
        // overscan, and nothing else -- which is the property the whole design
        // rests on. 500 photographs, a window that shows a few dozen.
        let album = model.borrow();
        let metrics = GridMetrics::new(900.0, 500);
        let rows = metrics.visible_rows(0.0, 700.0 - TOOLBAR_HEIGHT);
        let wanted = metrics.indices(metrics.with_overscan(rows), 500);
        assert!(
            wanted.len() < 200,
            "asked for {} of 500 photographs at once",
            wanted.len()
        );
        // Everything wanted was queued or is in flight; nothing else was.
        assert!(album.thumbnails.is_busy() || wanted.is_empty());
    }

    #[test]
    fn a_folder_of_a_hundred_thousand_builds_the_same_screen_as_one_of_five_hundred() {
        // If this were not virtualised the second one would not return in any
        // reasonable time; that it does, and asks for the same number of
        // thumbnails, is the test.
        let small = album_of(500);
        let huge = album_of(100_000);
        let a = laid_out(Rc::clone(&small), 900.0, 700.0);
        let b = laid_out(Rc::clone(&huge), 900.0, 700.0);

        assert_eq!(a.size(), b.size());
        assert_eq!(
            small.borrow().thumbnails.window().len(),
            huge.borrow().thumbnails.window().len(),
            "the realisation window followed the album's size"
        );
    }

    /// The wheel, end to end: a real pointer event through the real router,
    /// into the real `set_state`, out the other side as a different set of
    /// photographs being asked for.
    #[test]
    fn the_wheel_moves_the_realisation_window() {
        let model = album_of(5_000);
        let size = Size::new(900.0, 700.0);
        let (mut tree, mut root) = mount(Rc::clone(&model), size);
        root.layout(BoxConstraints::tight(size.width, size.height));

        let first = model.borrow().thumbnails.window().to_vec();
        assert!(!first.is_empty(), "nothing was wanted before scrolling");

        let mut router = GestureRouter::new();
        // Over the middle of the grid, which is below the toolbar.
        let at = Offset::new(size.width / 2.0, TOOLBAR_HEIGHT + 200.0);
        router.dispatch(root.as_ref(), &wheel(at, 2_000.0));

        // The handler called set_state, so the page is dirty; rebuilding is
        // what re-runs the arithmetic and asks for a new window.
        assert!(tree.rebuild_dirty() > 0, "the scroll did not mark anything dirty");
        let mut root = tree.build_render_tree().expect("the tree has a root");
        root.layout(BoxConstraints::tight(size.width, size.height));

        let second = model.borrow().thumbnails.window().to_vec();
        assert_ne!(first, second, "the window did not move");
        assert!(
            first.iter().all(|path| !second.contains(path)),
            "2000 pixels is more than a screen, so nothing should have stayed"
        );
        // Larger, not equal: at rest the album is against the top, so the
        // overscan only has somewhere to go downwards. Away from either edge it
        // reaches both ways.
        assert!(
            second.len() > first.len(),
            "{} at the top, {} in the middle -- the overscan did not open up",
            first.len(),
            second.len()
        );
        assert!(second.len() < 200, "{} of 5000 wanted at once", second.len());
    }

    #[test]
    fn the_wheel_stops_at_the_top_and_at_the_bottom() {
        let model = album_of(60);
        let size = Size::new(900.0, 700.0);
        let (mut tree, mut root) = mount(Rc::clone(&model), size);
        root.layout(BoxConstraints::tight(size.width, size.height));

        let resting = model.borrow().thumbnails.window().to_vec();
        let mut router = GestureRouter::new();
        let at = Offset::new(size.width / 2.0, TOOLBAR_HEIGHT + 200.0);

        // Sixty photographs fit, so there is nowhere to go in either
        // direction. Without the clamp the grid would scroll off the screen and
        // leave an empty window behind.
        for delta in [-5_000.0, 5_000.0] {
            router.dispatch(root.as_ref(), &wheel(at, delta));
            tree.rebuild_dirty();
            let mut rebuilt = tree.build_render_tree().expect("the tree has a root");
            rebuilt.layout(BoxConstraints::tight(size.width, size.height));
            assert_eq!(
                model.borrow().thumbnails.window(),
                resting.as_slice(),
                "a scroll of {delta} moved an album that fits"
            );
        }
    }
}
