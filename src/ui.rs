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
use rustflutter::render::{
    CrossAxisAlignment, EdgeInsets, RenderClipRect, RenderFlex, RenderStack, Size, StackPosition,
};
use rustflutter::widgets::{
    BoxedWidget, Container, Empty, Expanded, Pointer, SizedBox, Text, boxed,
};

use crate::album::Album;
use crate::grid::{self, GridMetrics};
use crate::map_view::{self, MAP_BUTTON};

/// The toolbar's height: a 44-pixel button with 8 above and below.
pub const TOOLBAR_HEIGHT: f32 = 60.0;

const PICK_BUTTON: u64 = 1;
const GRID_REGION: u64 = 2;
const VIEWER_REGION: u64 = 3;
const CLOSE_BUTTON: u64 = 4;
const PREV_BUTTON: u64 = 5;
const NEXT_BUTTON: u64 = 6;

/// The viewer's controls: wide enough for three Chinese characters, and set in
/// from the edges far enough not to be mistaken for part of the photograph.
const CONTROL_WIDTH: f32 = 104.0;
const CONTROL_HEIGHT: f32 = 40.0;
const CONTROL_INSET: f32 = 16.0;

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
    /// Where the grid is scrolled to, and the fling that keeps it moving after
    /// a finger lifts. Clamped against the content on every build, because the
    /// album grows while it is being scrolled -- an offset that was in range
    /// when the wheel turned may not be by the frame that shows it.
    pub scroll: Scroll,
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
        AlbumApp {
            model,
            sink: Rc::new(RefCell::new(None)),
        }
    }
}

impl WidgetApplication for AlbumApp {
    fn background(&self) -> Color {
        album_theme().background
    }

    fn build(&mut self, context: &rustflutter::app::BuildContext) -> AnyWidget {
        // On a phone the status bar and the gesture bar are drawn over the
        // window, so the page is inset by what they cover -- and it has to be
        // told the size it is actually getting, because it lays the grid out
        // from that number rather than from the constraints it is handed.
        // On Windows every inset is zero and this is the window size, as it
        // was before.
        let padding = context.metrics.padding();
        let size = Size::new(
            (context.size.width - padding.horizontal()).max(0.0),
            (context.size.height - padding.vertical()).max(0.0),
        );
        // What a photograph is decoded against: the window in device pixels,
        // which is the most of it any screen can show. This is the only place
        // that knows the ratio -- the pages below are all in logical pixels.
        self.model
            .borrow_mut()
            .viewer
            .note_view(size, context.metrics.device_pixel_ratio as f32);
        provide(
            album_theme(),
            component(SafeArea::new(stateful(HomePage {
                size,
                model: Rc::clone(&self.model),
                sink: Rc::clone(&self.sink),
            }))),
        )
    }

    /// Escape closes the viewer, the arrow keys step through it.
    ///
    /// The original's three bindings, from `OnViewerKeyDown`, and the same three
    /// only. There they hang off the overlay's `KeyDown` and so are reached
    /// through focus; here there is no focus tree, so this is the application
    /// layer and the check on `is_open` is what stands in for one. That is the
    /// honest version of the difference and not a workaround: with the grid
    /// showing, these keys mean nothing and are left to the system.
    ///
    /// A repeat counts, so a held arrow key walks the folder.
    fn on_key(&mut self, event: &KeyEvent, _keyboard: &Keyboard) -> bool {
        if !event.is_down() || event.synthesized {
            return false;
        }
        let mut album = self.model.borrow_mut();
        if !album.viewer.is_open() {
            return false;
        }
        match event.logical {
            LogicalKey::ESCAPE => album.viewer.close(),
            LogicalKey::ARROW_LEFT => album.step_viewer(-1),
            LogicalKey::ARROW_RIGHT => album.step_viewer(1),
            _ => return false,
        }
        drop(album);
        // Nothing else marks the page dirty: the key arrived between frames and
        // the tree is not being built, so the handle is the only way in.
        if let Some(handle) = self.sink.borrow().as_ref() {
            handle.set_state(|state| state.revision += 1);
        }
        true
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
        let mut album = self.model.borrow_mut();
        if album.is_busy() {
            context.scheduler.request_frame();
        } else if album.map.loading() && !album.map.poll_armed {
            // Map background work repaints on arrival, but arrivals are only
            // collected on a frame -- so while it runs, poll gently. A plain
            // throttled request_frame cannot do this: the request only chains
            // frame to frame, and skipping one stops the clock. The task
            // executor's delayed drain is the framework's "later": the sleep
            // wakes the event loop in 140 ms, the wake counts as a reason for
            // one more frame, and that frame's pump is the poll.
            album.map.poll_armed = true;
            let model = Rc::clone(&self.model);
            rustflutter::task::spawn(async move {
                rustflutter::task::sleep(std::time::Duration::from_millis(140)).await;
                if let Ok(mut album) = model.try_borrow_mut() {
                    album.map.poll_armed = false;
                }
            });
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

    /// Moves a fling on, and asks for another frame while one is in flight.
    ///
    /// The only animation on this page. Everything else here changes because
    /// something happened -- a photograph finished decoding, a folder was
    /// picked -- and the frame that shows it is asked for by whatever did it.
    fn advance(&self, state: &mut HomeState, frame_time_micros: i64) -> bool {
        // Told rather than measured: the grid is drawn by arithmetic rather
        // than laid out as widgets, so nothing hands the extent back the way
        // a ListView would. A fling has to be clamped against the same number
        // the drag is. The viewport comes with it because the scroll reports
        // both together -- the scrollbar works out how long the content is
        // from the pair. Set here rather than in build because correcting a
        // jump past the end takes the scroll mutably, and advance runs first.
        let viewport_height = (self.size.height - TOOLBAR_HEIGHT).max(0.0);
        let count = self.model.borrow().photos.len();
        let metrics = GridMetrics::new(self.size.width, count);
        state
            .scroll
            .set_extent(metrics.max_scroll(viewport_height), viewport_height);
        let mut again = state.scroll.advance(frame_time_micros);
        // The map's playback is the page's other animation. It advances here,
        // beside the fling, because here is where the frame clock lives.
        let mut album = self.model.borrow_mut();
        if album.map_mode && album.map.advance(frame_time_micros) {
            again = true;
        }
        again
    }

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

        let (metrics, scroll, visible, count, status, scanning, viewing, map_mode) = {
            let mut guard = self.model.borrow_mut();
            let album = &mut *guard;
            let count = album.photos.len();

            let metrics = GridMetrics::new(self.size.width, count);
            let scroll = state
                .scroll
                .offset
                .clamp(0.0, metrics.max_scroll(viewport_height));
            let rows = metrics.visible_rows(scroll, viewport_height);
            let visible = metrics.indices(rows.clone(), count);

            // Slightly more than is on screen, so a flick lands on pictures
            // rather than placeholders. This is the whole of the realisation
            // window: the pipeline forgets everything outside it.
            //
            // Computed even while the viewer is covering the grid, and
            // deliberately: it is arithmetic, the decodes it asks for have
            // already happened, and it means closing the viewer returns to a
            // grid of photographs rather than one of placeholders. The map
            // page asks for its own window instead: the photographs of the
            // stop its strip is showing.
            if album.map_mode {
                if let Some(stop) = album.map.display_stop() {
                    // The strip's visible slice, not the stop's whole list:
                    // the pipeline never evicts what the window names, so the
                    // window has to stay bounded by the screen the way the
                    // grid's is.
                    let photos = &album.map.stops[stop].photos;
                    let window = map_view::strip_window(
                        album.map.strip_scroll,
                        self.size.width,
                        photos.len(),
                    );
                    album.thumbnails.set_window(photos[window].to_vec());
                }
            } else {
                let wanted = metrics.indices(metrics.with_overscan(rows), count);
                album.thumbnails.set_window(album.photos[wanted].to_vec());
            }

            // The first frame that has both the picture and the window it is
            // going into is the frame that can size it.
            album.viewer.fit_if_needed(self.size);

            (
                metrics,
                scroll,
                visible,
                count,
                album.status.clone(),
                album.is_scanning(),
                album.viewer.is_open(),
                album.map_mode,
            )
        };

        // The overlay covers the toolbar as well as the grid, which is what the
        // original does -- a photograph is being looked at, and the chrome of
        // the folder it came from is not part of that.
        if viewing {
            return viewer_overlay(
                theme,
                self.size,
                count,
                state.pressed,
                handle,
                Rc::clone(&self.model),
            );
        }

        let toolbar = toolbar(
            theme,
            status,
            scanning,
            map_mode,
            state.pressed,
            handle.clone(),
            Rc::clone(&self.model),
            context.frame_time_micros(),
        );

        // The map page: the toolbar stays -- it is the way back to the grid --
        // and everything under it is the painter's.
        if map_mode {
            let area = Size::new(self.size.width, viewport_height);
            let page = map_view::map_page(area, state.pressed, handle, Rc::clone(&self.model));
            return many(vec![toolbar, page], move |children| {
                let mut children = children.into_iter();
                let (Some(toolbar), Some(page)) = (children.next(), children.next()) else {
                    return boxed(Empty);
                };
                boxed(
                    RenderFlex::column()
                        .with_cross_axis_alignment(CrossAxisAlignment::Stretch)
                        .push(toolbar)
                        .push_flex(Expanded::new(page)),
                )
            });
        }
        // Two hundred and forty photographs is a long way down with nothing to
        // say how far. The bar wraps the grid rather than sitting beside it in
        // a stack, which is the original's arrangement too: a scrollbar is an
        // ancestor of the list, never something the list makes room for. It is
        // told nothing -- where the scroll is, how big the viewport, how long
        // the content, all of it arrives by the notifications the scroll
        // sends -- but the scroll only dispatches through a sink it was given
        // during a build, and that binding has to sit *inside* the bar or the
        // announcements bubble past its listener without crossing it. That
        // wiring is [`GridWithSink`], the bar's child.
        let scrolling = state.scroll.clone();
        let grid_model = Rc::clone(&self.model);
        let grid_handle = handle;
        let scrollable = stateful(Scrollbar::new(move || {
            component(GridWithSink {
                scroll: scrolling.clone(),
                metrics,
                offset: scroll,
                count,
                handle: grid_handle.clone(),
                model: Rc::clone(&grid_model),
                visible: visible.clone(),
            })
        }));

        many(vec![toolbar, scrollable], move |children| {
            let mut children = children.into_iter();
            let (Some(toolbar), Some(grid)) = (children.next(), children.next()) else {
                return boxed(Empty);
            };
            boxed(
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
    map_mode: bool,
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
                    let model = Rc::clone(&model);
                    move |_| {
                        // Opens the dialog on a thread of its own; the answer
                        // arrives through `Album::pump` a frame or many later.
                        model.borrow_mut().pick_folder();
                        handle.set_state(|state| state.revision += 1);
                    }
                })
                .with_press_change({
                    let handle = handle.clone();
                    move |down| {
                        handle.set_state(move |state| {
                            state.pressed = if down { Some(PICK_BUTTON) } else { None };
                        });
                    }
                }),
        );

    // The grid/map toggle. The label says where a tap takes you, not where
    // you are -- the same convention as a door marked "push".
    let map_toggle = Button::new(MAP_BUTTON, if map_mode { "网格" } else { "地图" })
        .with_pressed(pressed == Some(MAP_BUTTON))
        .with_handlers(
            PointerHandlers::new()
                .with_tap({
                    let handle = handle.clone();
                    move |_| {
                        let mut album = model.borrow_mut();
                        album.map_mode = !album.map_mode;
                        // A replay only advances on the map page; left running
                        // in the grid it would hold the frame loop open for
                        // nothing, invisible.
                        if !album.map_mode {
                            album.map.playing = false;
                        }
                        drop(album);
                        handle.set_state(|state| state.revision += 1);
                    }
                })
                .with_press_change(move |down| {
                    handle.set_state(move |state| {
                        state.pressed = if down { Some(MAP_BUTTON) } else { None };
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

    many(
        vec![component(button), component(map_toggle), spinner],
        move |children| {
            let mut children = children.into_iter();
            let (Some(button), Some(map_toggle), Some(spinner)) =
                (children.next(), children.next(), children.next())
            else {
                return boxed(Empty);
            };
            let row = RenderFlex::row()
                .with_cross_axis_alignment(CrossAxisAlignment::Center)
                .with_spacing(12.0)
                .push(button)
                .push(map_toggle)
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

            boxed(
                Container::new()
                    .with_color(theme.surface)
                    .with_height(TOOLBAR_HEIGHT)
                    .with_padding(EdgeInsets::symmetric(12.0, 8.0))
                    .with_child(row),
            )
        },
    )
}

/// The grid plus the one line of wiring the [`Scrollbar`] around it needs.
///
/// The scroll announces where it is by notification, but only through a sink
/// it was handed during a build -- and the bar hears those by being an
/// ancestor of the announcing element, which is why this lives *under* the bar
/// rather than beside it. Every rebuild rebinds the sink and re-says where the
/// grid is scrolled to, so nothing here can go stale.
struct GridWithSink {
    scroll: Scroll,
    metrics: GridMetrics,
    offset: f32,
    count: usize,
    handle: StateHandle<HomeState>,
    model: Rc<RefCell<Album>>,
    visible: std::ops::Range<usize>,
}

impl Component for GridWithSink {
    fn build(&self, context: &mut rustflutter::framework::BuildContext) -> AnyWidget {
        self.scroll
            .set_notification_sink(context.notification_sink());
        grid_area(
            self.metrics,
            self.offset,
            self.count,
            self.handle.clone(),
            Rc::clone(&self.model),
            self.visible.clone(),
        )
    }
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
    count: usize,
    handle: StateHandle<HomeState>,
    model: Rc<RefCell<Album>>,
    visible: std::ops::Range<usize>,
) -> AnyWidget {
    let handlers = PointerHandlers::new()
        .with_scroll({
            let handle = handle.clone();
            move |scroll| {
                let step = scroll.delta.dy;
                handle.set_state(move |state| state.scroll.scroll_by(step));
            }
        })
        // A finger landing on a moving grid stops it there, rather than
        // waiting to see whether the press becomes a drag. Two hundred
        // photographs is a long way to fling, and a fling that cannot be
        // caught is a list that has to be waited out.
        .with_pointer_down({
            let handle = handle.clone();
            move |_| {
                handle.set_state(|state| state.scroll.stop());
            }
        })
        // A tap opens the photograph it landed on. There is no cell widget to
        // hang this on -- the grid is one hit target, because building two
        // hundred elements a frame to hold no state would be the cost of
        // virtualisation without its benefit -- so the tap arrives here with a
        // position, and `index_at` is the same arithmetic that drew the cell,
        // run backwards.
        .with_tap({
            let handle = handle.clone();
            let model = Rc::clone(&model);
            move |tap| {
                let at = tap.local_position;
                let Some(index) = metrics.index_at(at.dx, at.dy, scroll, count) else {
                    return; // a seam between cells, or past the last photograph
                };
                model.borrow_mut().open_viewer(index);
                handle.set_state(|state| state.revision += 1);
            }
        })
        // Dragging scrolls too, so a touchscreen or a trackpad behaves the way
        // the GridView it is being compared against does. The sign is opposite
        // to the wheel's: a finger moving down pulls the content down. A drag
        // past the slop is also what stops it being a tap, so scrolling with a
        // held button does not open whatever it started on.
        .with_drag_update({
            let handle = handle.clone();
            move |drag| {
                let step = drag.delta.dy;
                handle.set_state(move |state| state.scroll.scroll_by(-step));
            }
        })
        // And letting go throws the grid, which is the whole difference
        // between a list that feels like the platform's and one that stops
        // dead under the finger. The sign is the drag's, for the same reason.
        .with_drag_end(move |end| {
            let velocity = end.velocity.dy;
            handle.set_state(move |state| state.scroll.fling(-velocity));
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

/// The full-image viewer, over everything.
///
/// The photograph and its controls are one absolutely positioned stack, for the
/// same reason the grid is: the transform is already a pair of numbers, and the
/// controls sit at corners rather than in a flow. The stack hit-tests topmost
/// first, so the buttons take a press that lands on them and the picture takes
/// everything else.
fn viewer_overlay(
    theme: Rc<Theme>,
    view: Size,
    count: usize,
    pressed: Option<u64>,
    handle: StateHandle<HomeState>,
    model: Rc<RefCell<Album>>,
) -> AnyWidget {
    let (caption, note, at_first, at_last) = {
        let album = model.borrow();
        let index = album.viewer.index().unwrap_or(0);
        let name = album.viewer.name().unwrap_or("").to_string();
        // The original's caption, down to the spacing: a name and where it sits
        // in the folder, which is the only thing that tells you a viewer opened
        // on the photograph you meant.
        let caption = format!("{name}   ({}/{count})", index + 1);
        let note = if album.viewer.failed() {
            // The same reasons as a placeholder cell: no codec, no file, no
            // memory. Named rather than silent, because a black screen and a
            // slow decode look identical.
            Some(format!("无法打开：{name}"))
        } else if album.viewer.image().is_none() {
            Some(String::from("正在打开…"))
        } else {
            None
        };
        (caption, note, index == 0, index + 1 >= count)
    };

    let picture = picture_area(view, handle.clone(), Rc::clone(&model));
    let close = overlay_button(
        CLOSE_BUTTON,
        "关闭",
        pressed,
        true,
        handle.clone(),
        Rc::clone(&model),
        |album| album.viewer.close(),
    );
    let previous = overlay_button(
        PREV_BUTTON,
        "上一张",
        pressed,
        !at_first,
        handle.clone(),
        Rc::clone(&model),
        |album| album.step_viewer(-1),
    );
    let next = overlay_button(
        NEXT_BUTTON,
        "下一张",
        pressed,
        !at_last,
        handle,
        model,
        |album| album.step_viewer(1),
    );

    many(vec![picture, close, previous, next], move |children| {
        let mut children = children.into_iter();
        let (Some(picture), Some(close), Some(previous), Some(next)) = (
            children.next(),
            children.next(),
            children.next(),
            children.next(),
        ) else {
            return boxed(Empty);
        };

        let controls_top = ((view.height - CONTROL_HEIGHT) / 2.0).max(0.0);
        let right_edge = (view.width - CONTROL_INSET - CONTROL_WIDTH).max(CONTROL_INSET);

        let mut stack = RenderStack::new()
            .push_positioned(picture, fill(view))
            .push_positioned(
                Box::new(
                    Text::new(caption.clone())
                        .with_size(14.0)
                        .with_color(Color::WHITE)
                        .with_max_lines(1),
                ),
                at(
                    CONTROL_INSET,
                    CONTROL_INSET + 10.0,
                    (right_edge - CONTROL_INSET * 2.0).max(1.0),
                    20.0,
                ),
            );

        if let Some(note) = &note {
            stack = stack.push_positioned(
                Box::new(
                    Text::new(note.clone())
                        .with_size(15.0)
                        .with_color(theme.text_muted)
                        .with_max_lines(1)
                        .centered(),
                ),
                at(0.0, (view.height / 2.0 - 11.0).max(0.0), view.width, 22.0),
            );
        }

        stack = stack
            .push_positioned(
                close,
                at(right_edge, CONTROL_INSET, CONTROL_WIDTH, CONTROL_HEIGHT),
            )
            .push_positioned(
                previous,
                at(CONTROL_INSET, controls_top, CONTROL_WIDTH, CONTROL_HEIGHT),
            )
            .push_positioned(
                next,
                at(right_edge, controls_top, CONTROL_WIDTH, CONTROL_HEIGHT),
            );

        boxed(RenderClipRect::new(stack))
    })
}

/// The photograph itself, and the gestures over it.
fn picture_area(
    view: Size,
    handle: StateHandle<HomeState>,
    model: Rc<RefCell<Album>>,
) -> AnyWidget {
    let painting = Rc::clone(&model);
    let handlers = PointerHandlers::new()
        // The wheel zooms rather than scrolls, which is the original's
        // behaviour and is why `ScrollEvent` had to start carrying where the
        // pointer was: a zoom that ignores it walks towards the top-left corner
        // and takes what you were looking at with it.
        .with_scroll({
            let handle = handle.clone();
            let model = Rc::clone(&model);
            move |scroll| {
                model
                    .borrow_mut()
                    .viewer
                    .zoom_notch(scroll.delta.dy, scroll.local_position, view);
                handle.set_state(|state| state.revision += 1);
            }
        })
        // A double tap toggles between fitting the window and the photograph's
        // own pixels. The framework recognises it now, so the viewer's own
        // timing and slop are gone -- along with the difference between what
        // this called a double click and what the rest of the system does.
        .with_double_tap({
            let handle = handle.clone();
            let model = Rc::clone(&model);
            move |tap| {
                model
                    .borrow_mut()
                    .viewer
                    .toggle_zoom(tap.local_position, view);
                handle.set_state(|state| state.revision += 1);
            }
        })
        // Pinching zooms about the point between the fingers, which is the
        // same rule the wheel follows and for the same reason: zoom about
        // anything else and what the reader was looking at slides away.
        //
        // The scale is measured from where the fingers started, so each update
        // asks for the ratio since the last one -- applying the absolute scale
        // every frame would compound it.
        .with_scale_start({
            let handle = handle.clone();
            let model = Rc::clone(&model);
            move |_| {
                model.borrow_mut().viewer.begin_pinch();
                handle.set_state(|state| state.revision += 1);
            }
        })
        .with_scale_update({
            let handle = handle.clone();
            let model = Rc::clone(&model);
            move |scale| {
                let mut guard = model.borrow_mut();
                guard
                    .viewer
                    .pinch(scale.scale, scale.local_focal_point, view);
                guard.viewer.pan(scale.focal_delta);
                drop(guard);
                handle.set_state(|state| state.revision += 1);
            }
        })
        .with_drag_update(move |drag| {
            model.borrow_mut().viewer.pan(drag.delta);
            handle.set_state(|state| state.revision += 1);
        });

    leaf(move || {
        let album = painting.borrow();
        Pointer::new(VIEWER_REGION, album.viewer.layer(view)).with_handlers(handlers.clone())
    })
}

/// A control on top of the photograph.
fn overlay_button(
    id: u64,
    label: &'static str,
    pressed: Option<u64>,
    enabled: bool,
    handle: StateHandle<HomeState>,
    model: Rc<RefCell<Album>>,
    action: fn(&mut Album),
) -> AnyWidget {
    let mut button = Button::new(id, label)
        .with_pressed(pressed == Some(id))
        .with_enabled(enabled);
    if enabled {
        let press_handle = handle.clone();
        button = button.with_handlers(
            PointerHandlers::new()
                .with_tap(move |_| {
                    action(&mut model.borrow_mut());
                    handle.set_state(|state| state.revision += 1);
                })
                .with_press_change(move |down| {
                    press_handle.set_state(move |state| {
                        state.pressed = if down { Some(id) } else { None };
                    });
                }),
        );
    }
    component(button)
}

/// A stack position covering the whole view.
fn fill(view: Size) -> StackPosition {
    at(0.0, 0.0, view.width, view.height)
}

fn at(left: f32, top: f32, width: f32, height: f32) -> StackPosition {
    StackPosition {
        left: Some(left),
        top: Some(top),
        right: None,
        bottom: None,
        width: Some(width),
        height: Some(height),
    }
}

/// Builds the whole screen outside the shell, for the headless render and for
/// tests: the same widget tree, reconciled into the same element tree.
pub fn mount(model: Rc<RefCell<Album>>, size: Size) -> (ElementTree, BoxedWidget) {
    let mut tree = ElementTree::new();
    let app = provide(
        album_theme(),
        stateful(HomePage {
            size,
            model,
            sink: Rc::new(RefCell::new(None)),
        }),
    );
    tree.rebuild(app);
    let root = tree.build_render_tree().unwrap_or_else(|| boxed(Empty));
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
        model.borrow_mut().photos = (0..count)
            .map(|index| PathBuf::from(format!("{index}.jpg")))
            .collect();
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

    /// A press and a release in the same place: a tap, as far as the router is
    /// concerned, because it never travelled past the slop.
    fn press(at: Offset, change: PointerChange) -> PointerEvent {
        PointerEvent {
            view_id: 0,
            device: 0,
            pointer_id: 1,
            change,
            kind: PointerKind::Mouse,
            signal_kind: SignalKind::None,
            buttons: if change == PointerChange::Down { 1 } else { 0 },
            time_stamp_micros: 0,
            position: at,
            delta: Offset::ZERO,
            scroll_delta: Offset::ZERO,
            pressure: 1.0,
            local_position: at,
        }
    }

    /// Taps `at` and rebuilds whatever that dirtied, returning the new tree.
    fn tap(
        tree: &mut ElementTree,
        root: &BoxedWidget,
        router: &mut GestureRouter,
        at: Offset,
        size: Size,
    ) -> BoxedWidget {
        router.dispatch(root, &press(at, PointerChange::Down));
        router.dispatch(root, &press(at, PointerChange::Up));
        tree.rebuild_dirty();
        let mut rebuilt = tree.build_render_tree().expect("the tree has a root");
        rebuilt.layout(BoxConstraints::tight(size.width, size.height));
        rebuilt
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
        router.dispatch(&root, &wheel(at, 2_000.0));

        // The handler called set_state, so the page is dirty; rebuilding is
        // what re-runs the arithmetic and asks for a new window.
        assert!(
            tree.rebuild_dirty() > 0,
            "the scroll did not mark anything dirty"
        );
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
        assert!(
            second.len() < 200,
            "{} of 5000 wanted at once",
            second.len()
        );
    }

    /// One touch event of a flick, at a stated moment. The clock is the point:
    /// a fling is measured in pixels per second, and without timestamps there
    /// is no second.
    fn touch(at: Offset, change: PointerChange, delta: Offset, micros: i64) -> PointerEvent {
        PointerEvent {
            view_id: 0,
            device: 0,
            pointer_id: 1,
            change,
            kind: PointerKind::Touch,
            signal_kind: SignalKind::None,
            buttons: if change == PointerChange::Up { 0 } else { 1 },
            time_stamp_micros: micros,
            position: at,
            delta,
            scroll_delta: Offset::ZERO,
            pressure: 1.0,
            local_position: at,
        }
    }

    /// One finger of a two-finger gesture.
    fn finger(id: i64, at: Offset, change: PointerChange, micros: i64) -> PointerEvent {
        PointerEvent {
            pointer_id: id,
            ..touch(at, change, Offset::ZERO, micros)
        }
    }

    /// Pinching the open photograph, end to end.
    ///
    /// Two fingers cannot be injected into this emulator -- a production image
    /// will not let a shell write to /dev/input -- so the gesture is driven
    /// through the tree instead. Everything below the platform's own
    /// MotionEvent handling is here: the hit test, the router deciding this is
    /// a pinch rather than two drags, and the viewer applying it.
    #[test]
    fn two_fingers_spreading_zoom_the_photograph() {
        let model = album_of(8);
        let size = Size::new(900.0, 700.0);
        // A photograph that is already decoded: this test is about the
        // gesture, and these paths have no files behind them.
        model
            .borrow_mut()
            .viewer
            .open_decoded(0, Size::new(4000.0, 3000.0));

        let (tree, mut root) = mount(Rc::clone(&model), size);
        root.layout(BoxConstraints::tight(size.width, size.height));
        model.borrow_mut().viewer.fit_if_needed(size);
        let fitted = model
            .borrow()
            .viewer
            .destination()
            .expect("an open photograph")
            .1;

        let mut router = GestureRouter::new();
        let centre = Offset::new(size.width / 2.0, size.height / 2.0);
        let mut now = 1_000_000;
        router.dispatch(
            &root,
            &finger(
                1,
                Offset::new(centre.dx - 50.0, centre.dy),
                PointerChange::Down,
                now,
            ),
        );
        now += 16_667;
        router.dispatch(
            &root,
            &finger(
                2,
                Offset::new(centre.dx + 50.0, centre.dy),
                PointerChange::Down,
                now,
            ),
        );
        // Both fingers out to twice the separation, four frames apiece.
        for step in 1..=4 {
            let spread = 50.0 + 50.0 * step as f32 / 4.0;
            now += 16_667;
            router.dispatch(
                &root,
                &finger(
                    1,
                    Offset::new(centre.dx - spread, centre.dy),
                    PointerChange::Move,
                    now,
                ),
            );
            now += 16_667;
            router.dispatch(
                &root,
                &finger(
                    2,
                    Offset::new(centre.dx + spread, centre.dy),
                    PointerChange::Move,
                    now,
                ),
            );
        }

        let zoomed = model.borrow().viewer.destination().expect("still open").1;
        assert!(
            zoomed.width > fitted.width * 1.5,
            "the photograph should have grown from {} to about {}, not {}",
            fitted.width,
            fitted.width * 2.0,
            zoomed.width
        );
        drop(tree);
    }

    /// A flick, end to end: the grid has to keep moving after the finger has
    /// gone, and then stop asking for frames.
    ///
    /// This is the one thing about touch scrolling that a wheel test cannot
    /// cover -- a wheel notch is over the instant it arrives -- and it is what
    /// a phone shows immediately: a grid that stops dead where the finger left
    /// it looks broken next to anything else on the device.
    #[test]
    fn a_flick_keeps_the_grid_moving_after_the_finger_lifts() {
        let model = album_of(5_000);
        let size = Size::new(900.0, 700.0);
        let (mut tree, mut root) = mount(Rc::clone(&model), size);
        root.layout(BoxConstraints::tight(size.width, size.height));

        let mut router = GestureRouter::new();
        let x = size.width / 2.0;
        let mut y = TOOLBAR_HEIGHT + 500.0;
        let mut now = 1_000_000;
        let down = touch(Offset::new(x, y), PointerChange::Down, Offset::ZERO, now);
        router.dispatch(&root, &down);
        // Eight 60Hz frames, 40 logical pixels each: 2400 pixels a second, a
        // brisk but ordinary flick.
        for _ in 0..8 {
            now += 16_667;
            y -= 40.0;
            let step = Offset::new(0.0, -40.0);
            let moved = touch(Offset::new(x, y), PointerChange::Move, step, now);
            router.dispatch(&root, &moved);
        }
        now += 16_667;
        let up = touch(Offset::new(x, y), PointerChange::Up, Offset::ZERO, now);
        router.dispatch(&root, &up);

        // What the finger itself moved.
        tree.rebuild_dirty();
        let mut root = tree.build_render_tree().expect("the tree has a root");
        root.layout(BoxConstraints::tight(size.width, size.height));
        let dragged = model.borrow().thumbnails.window().to_vec();

        assert!(
            tree.advance_frame(now),
            "letting go of a flick should have left something moving"
        );

        let mut frames = 1;
        loop {
            tree.rebuild_dirty();
            let mut rebuilt = tree.build_render_tree().expect("the tree has a root");
            rebuilt.layout(BoxConstraints::tight(size.width, size.height));
            now += 16_667;
            frames += 1;
            assert!(
                frames < 300,
                "a fling should not still be going five seconds later"
            );
            if !tree.advance_frame(now) {
                break;
            }
        }
        assert!(frames > 20, "a fling should last some frames, not {frames}");

        tree.rebuild_dirty();
        let mut settled = tree.build_render_tree().expect("the tree has a root");
        settled.layout(BoxConstraints::tight(size.width, size.height));
        let flung = model.borrow().thumbnails.window().to_vec();
        assert_ne!(dragged, flung, "the grid stopped the moment the finger did");
    }

    /// A tap, end to end: a real pointer press and release through the real
    /// router, landing on a grid that has no cell widgets at all -- so what
    /// turns it into a photograph is `GridMetrics::index_at`, and this is what
    /// pins that the arithmetic runs backwards as well as forwards.
    #[test]
    fn a_tap_on_a_thumbnail_opens_it() {
        let model = album_of(500);
        let size = Size::new(900.0, 700.0);
        let (mut tree, mut root) = mount(Rc::clone(&model), size);
        root.layout(BoxConstraints::tight(size.width, size.height));
        assert!(!model.borrow().viewer.is_open(), "the viewer started open");

        let mut router = GestureRouter::new();
        let metrics = GridMetrics::new(size.width, 500);
        // The middle of the first cell, in the grid's own coordinates, put back
        // into the window's by adding the toolbar.
        let (x, y) = metrics.position(0);
        let at = Offset::new(
            x + metrics.cell_width / 2.0,
            TOOLBAR_HEIGHT + y + grid::CELL_HEIGHT / 2.0,
        );
        let root = tap(&mut tree, &root, &mut router, at, size);

        assert_eq!(
            model.borrow().viewer.index(),
            Some(0),
            "the wrong photograph opened"
        );

        // And the overlay has taken the screen: a tap where a different cell
        // would be does not change which photograph is open, because the grid
        // is not under it any more.
        let elsewhere = Offset::new(400.0, TOOLBAR_HEIGHT + 300.0);
        let _ = tap(&mut tree, &root, &mut router, elsewhere, size);
        assert_eq!(
            model.borrow().viewer.index(),
            Some(0),
            "the grid was still taking taps behind the viewer"
        );
    }

    #[test]
    fn the_close_button_closes_the_viewer() {
        let model = album_of(500);
        let size = Size::new(900.0, 700.0);
        model.borrow_mut().open_viewer(7);

        let (mut tree, mut root) = mount(Rc::clone(&model), size);
        root.layout(BoxConstraints::tight(size.width, size.height));
        assert!(model.borrow().viewer.is_open());

        let mut router = GestureRouter::new();
        // Where `viewer_overlay` puts it: inset from the top right corner.
        let at = Offset::new(
            size.width - CONTROL_INSET - CONTROL_WIDTH / 2.0,
            CONTROL_INSET + CONTROL_HEIGHT / 2.0,
        );
        let _ = tap(&mut tree, &root, &mut router, at, size);

        assert!(
            !model.borrow().viewer.is_open(),
            "the close button did not close it"
        );
    }

    #[test]
    fn the_next_button_walks_the_folder() {
        let model = album_of(500);
        let size = Size::new(900.0, 700.0);
        model.borrow_mut().open_viewer(0);

        let (mut tree, mut root) = mount(Rc::clone(&model), size);
        root.layout(BoxConstraints::tight(size.width, size.height));

        let mut router = GestureRouter::new();
        let next = Offset::new(
            size.width - CONTROL_INSET - CONTROL_WIDTH / 2.0,
            size.height / 2.0,
        );
        let root = tap(&mut tree, &root, &mut router, next, size);
        assert_eq!(model.borrow().viewer.index(), Some(1));

        // The first photograph is behind us, so Previous is live now and
        // takes us back.
        let previous = Offset::new(CONTROL_INSET + CONTROL_WIDTH / 2.0, size.height / 2.0);
        let root = tap(&mut tree, &root, &mut router, previous, size);
        assert_eq!(model.borrow().viewer.index(), Some(0));

        // And at the first photograph it is disabled, so it does nothing
        // rather than stepping off the front of the folder.
        let _ = tap(&mut tree, &root, &mut router, previous, size);
        assert_eq!(model.borrow().viewer.index(), Some(0));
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
            router.dispatch(&root, &wheel(at, delta));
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

    /// One key going down, as the shell delivers it.
    fn key(logical: LogicalKey) -> KeyEvent {
        KeyEvent {
            change: KeyChange::Down,
            physical: PhysicalKey(0),
            logical,
            character: None,
            synthesized: false,
            time_stamp_micros: 0,
        }
    }

    #[test]
    fn escape_closes_the_viewer() {
        let model = album_of(20);
        model.borrow_mut().open_viewer(7);
        assert!(model.borrow().viewer.is_open());

        let mut app = AlbumApp::new(Rc::clone(&model));
        assert!(app.on_key(&key(LogicalKey::ESCAPE), &Keyboard::new()));
        assert!(!model.borrow().viewer.is_open(), "escape did not close it");
    }

    #[test]
    fn the_arrow_keys_step_through_the_folder() {
        let model = album_of(20);
        model.borrow_mut().open_viewer(7);
        let mut app = AlbumApp::new(Rc::clone(&model));
        let keyboard = Keyboard::new();

        assert!(app.on_key(&key(LogicalKey::ARROW_RIGHT), &keyboard));
        assert_eq!(model.borrow().viewer.index(), Some(8));

        assert!(app.on_key(&key(LogicalKey::ARROW_LEFT), &keyboard));
        assert!(app.on_key(&key(LogicalKey::ARROW_LEFT), &keyboard));
        assert_eq!(model.borrow().viewer.index(), Some(6));
    }

    #[test]
    fn the_grid_leaves_every_key_to_the_system() {
        // With no viewer open these keys mean nothing here. Reporting them as
        // handled would be a lie the moment anything acts on the answer -- and
        // Escape in particular has to stay the system's, not ours.
        let model = album_of(20);
        let mut app = AlbumApp::new(Rc::clone(&model));
        let keyboard = Keyboard::new();
        for logical in [
            LogicalKey::ESCAPE,
            LogicalKey::ARROW_LEFT,
            LogicalKey::ARROW_RIGHT,
        ] {
            assert!(!app.on_key(&key(logical), &keyboard));
        }
    }

    #[test]
    fn a_release_and_a_synthesized_press_are_left_alone() {
        // Acting on the up as well as the down would step twice per keystroke;
        // acting on a synthesized event would step because a *modifier* was
        // being reconciled somewhere else entirely.
        let model = album_of(20);
        model.borrow_mut().open_viewer(7);
        let mut app = AlbumApp::new(Rc::clone(&model));
        let keyboard = Keyboard::new();

        let mut release = key(LogicalKey::ARROW_RIGHT);
        release.change = KeyChange::Up;
        assert!(!app.on_key(&release, &keyboard));

        let mut invented = key(LogicalKey::ARROW_RIGHT);
        invented.synthesized = true;
        assert!(!app.on_key(&invented, &keyboard));

        assert_eq!(model.borrow().viewer.index(), Some(7), "the viewer moved");
    }

    #[test]
    fn a_held_arrow_key_keeps_walking() {
        // Auto-repeat arrives as Repeat rather than Down, and holding the key
        // is how anybody actually flips through a folder.
        let model = album_of(20);
        model.borrow_mut().open_viewer(0);
        let mut app = AlbumApp::new(Rc::clone(&model));
        let keyboard = Keyboard::new();

        let mut repeat = key(LogicalKey::ARROW_RIGHT);
        repeat.change = KeyChange::Repeat;
        for _ in 0..3 {
            assert!(app.on_key(&repeat, &keyboard));
        }
        assert_eq!(model.borrow().viewer.index(), Some(3));
    }
}
