//! The travel-map page: the painter that draws tiles, route and playback, and
//! the gestures and controls over it.
//!
//! The split of labour is the same as the grid's: [`MapModel`](crate::map)
//! owns the data and the background threads, this file owns the drawing. A
//! single [`RenderCustomPaint`] is the whole map -- tiles, track, stops,
//! marker, timeline -- because all of it is arithmetic on the same two
//! numbers (centre and zoom), and rebuilding a widget tree per tile would buy
//! nothing the painter does not already have.
//!
//! One drawing rule worth stating, because it is a promise the user asked
//! for: the playback marker is drawn **last**, after tiles, after the track,
//! after the stops. Nothing covers the red dot.

use std::cell::RefCell;
use std::rc::Rc;

use rustflutter::engine::{Canvas, Color, Paint, Rect, Style};
use rustflutter::gestures::PointerHandlers;
use rustflutter::painting::{ClipOp, RenderPath};
use rustflutter::prelude::*;
use rustflutter::render::{CustomPainter, RenderCustomPaint, RenderStack, Size, StackPosition};
use rustflutter::widgets::{Empty, Pointer, Text, boxed};

use crate::album::Album;
use crate::map::TileKey;
use crate::ui::HomeState;

/// Region ids, kept clear of the grid's and the viewer's (1..=6).
pub const MAP_BUTTON: u64 = 10;
const PLAY_BUTTON: u64 = 11;
const SPEED_BUTTON: u64 = 12;
const MAP_REGION: u64 = 13;

/// The seek bar along the bottom edge of the map.
pub const TIMELINE_HEIGHT: f32 = 28.0;
/// How tall a strip of the bottom edge answers taps and drags for the
/// timeline. Larger than the bar itself: 28 drawn pixels is a poor target,
/// and the overshoot upwards is dead strip padding when the strip is open.
const TIMELINE_HIT: f32 = 44.0;

/// The photo strip above the timeline: a header line and a row of the stop's
/// photographs. This is what puts the pictures on the route.
pub const STRIP_HEIGHT: f32 = 112.0;
const STRIP_TITLE: f32 = 26.0;
const THUMB: f32 = 74.0;
const THUMB_PITCH: f32 = 80.0;
const STRIP_INSET: f32 = 12.0;

/// The slice of a stop's photographs the strip can show at a scroll offset,
/// widened by one viewport on each side so a drag lands on pictures rather
/// than placeholders. The painter draws the exact on-screen range; this is
/// the decode window the build side hands the thumbnail pipeline. The two
/// differ deliberately: the window has to stay bounded by the screen, because
/// the pipeline never evicts anything inside its window (see
/// `Thumbnails::evict`), so handing it a whole stop would pin every
/// photograph of the stop in memory for as long as the stop is shown.
pub fn strip_window(scroll: f32, width: f32, len: usize) -> std::ops::Range<usize> {
    let first = (((scroll - STRIP_INSET - width).max(0.0) / THUMB_PITCH).floor() as usize).min(len);
    let last = (((scroll + width * 2.0) / THUMB_PITCH).ceil() as usize).min(len);
    first..last.max(first)
}

/// The playback controls: above the timeline (or the strip), inset from the
/// corner.
const CONTROL_HEIGHT: f32 = 40.0;
const CONTROL_INSET: f32 = 12.0;

/// The summary card in the top-left corner: what the trip came to. Its size
/// is arithmetic on the number of lines the model gives, so the painter (which
/// draws the card) and the layout (which places the text on it) agree without
/// either measuring text.
const SUMMARY_WIDTH: f32 = 276.0;
const SUMMARY_LINE: f32 = 20.0;
const SUMMARY_PAD: f32 = 9.0;
const SUMMARY_TEXT: f32 = 13.0;

/// The card's height for `lines` lines of summary.
fn summary_height(lines: usize) -> f32 {
    lines as f32 * SUMMARY_LINE + SUMMARY_PAD * 2.0
}

// The palette. The map's own, rather than the theme's, because it is read on
// top of tiles -- which are pale -- rather than on the window's dark chrome.
const BACKGROUND: Color = Color::rgb(0x14, 0x14, 0x14);
const TILE_EMPTY: Color = Color::rgb(0x1E, 0x1E, 0x1E);
const TRACK_FULL: Color = Color::argb(0xC0, 0x60, 0x60, 0x60);
const TRACK_PLAYED: Color = Color::rgb(0x00, 0x78, 0xD4);
const STOP_PASSED: Color = Color::rgb(0xF2, 0x8C, 0x28);
const STOP_FUTURE: Color = Color::rgb(0x8A, 0x8A, 0x8A);
const MARKER: Color = Color::rgb(0xE5, 0x11, 0x11);

/// The painter. Holds the model, reads it in `paint`, and -- like the grid's
/// realisation window -- asks for the tiles it can see while it is there.
struct MapPainter {
    model: Rc<RefCell<Album>>,
}

impl CustomPainter for MapPainter {
    fn paint(&self, canvas: &mut Canvas, size: Size) {
        let mut guard = self.model.borrow_mut();
        let album = &mut *guard;
        let map = &mut album.map;

        map.note_view_size(size.width, size.height);
        map.fit_if_needed(size.width, size.height);

        let (w, h) = (size.width, size.height);
        let zoom = map.zoom;
        let scale = 2f64.powf(zoom as f64);
        let (cx, cy) = (map.center_x, map.center_y);
        let to_screen = |x: f64, y: f64| {
            (
                ((x - cx) * scale + w as f64 / 2.0) as f32,
                ((y - cy) * scale + h as f64 / 2.0) as f32,
            )
        };

        // The background, then everything clipped to the box.
        let mut background = RenderPath::new();
        background.add_rect(Rect::xywh(0.0, 0.0, w, h));
        canvas.draw_path(&background, &Paint::new(BACKGROUND));
        canvas.save();
        canvas.clip_rect(Rect::xywh(0.0, 0.0, w, h), ClipOp::Intersect, false);

        // -- Tiles ------------------------------------------------------------
        // Drawn at the rounded zoom, scaled by what the continuous zoom adds
        // on top: a wheel notch moves the picture without swapping tiles.
        let zi = zoom.round().clamp(3.0, 18.0) as i32;
        let tile_span = 256.0 / 2f64.powi(zi); // tile edge in zoom-0 pixels
        let half_w = w as f64 / 2.0 / scale;
        let half_h = h as f64 / 2.0 / scale;
        let max_tile = (1i32 << zi) - 1;
        let tx0 = ((cx - half_w) / tile_span).floor() as i32;
        let tx1 = ((cx + half_w) / tile_span).floor() as i32;
        let ty0 = ((cy - half_h) / tile_span).floor() as i32;
        let ty1 = ((cy + half_h) / tile_span).floor() as i32;

        for ty in ty0.clamp(0, max_tile)..=ty1.clamp(0, max_tile) {
            for tx in tx0.clamp(0, max_tile)..=tx1.clamp(0, max_tile) {
                let key = TileKey {
                    z: zi,
                    x: tx,
                    y: ty,
                };
                let (sx, sy) = to_screen(tx as f64 * tile_span, ty as f64 * tile_span);
                let edge = (tile_span * scale) as f32;
                let dst = Rect::xywh(sx, sy, edge, edge);
                match map.tile(key) {
                    Some(image) => {
                        let src = Rect::xywh(0.0, 0.0, image.width() as f32, image.height() as f32);
                        canvas.draw_image_rect(&image, src, dst, None);
                    }
                    None => {
                        let mut cell = RenderPath::new();
                        cell.add_rect(dst);
                        canvas.draw_path(&cell, &Paint::new(TILE_EMPTY));
                    }
                }
            }
        }

        // -- The journey ------------------------------------------------------
        // Drawn only once the planner has settled: a route that is half road
        // and half straight stand-in reads as a bug, so while planning runs
        // the map shows tiles, stops and the status line, and nothing else.
        // The whole route in grey first, then the travelled part over it in
        // blue: the map reads as "what is done" against "what is to come".
        if map.route_ready() {
            let full = track_path(&map.track, i64::MAX, &to_screen);
            canvas.draw_path(
                &full,
                &Paint::new(TRACK_FULL)
                    .with_style(Style::Stroke { width: 2.5 })
                    .with_anti_alias(true),
            );
            let played = track_path(&map.track, map.playhead, &to_screen);
            canvas.draw_path(
                &played,
                &Paint::new(TRACK_PLAYED)
                    .with_style(Style::Stroke { width: 3.5 })
                    .with_anti_alias(true),
            );
        }

        // -- Stops ------------------------------------------------------------
        for stop in &map.stops {
            let (sx, sy) = to_screen(stop.x, stop.y);
            let reached = stop.end_ms <= map.playhead;
            canvas.draw_oval(Rect::from_circle(sx, sy, 6.5), &Paint::new(Color::WHITE));
            canvas.draw_oval(
                Rect::from_circle(sx, sy, 5.0),
                &Paint::new(if reached { STOP_PASSED } else { STOP_FUTURE }),
            );
        }

        // -- The timeline ------------------------------------------------------
        if map.route_ready() {
            let bar_top = h - TIMELINE_HEIGHT;
            let mid = bar_top + TIMELINE_HEIGHT / 2.0;
            let mut shade = RenderPath::new();
            shade.add_rect(Rect::xywh(0.0, bar_top, w, TIMELINE_HEIGHT));
            canvas.draw_path(&shade, &Paint::new(Color::argb(0xB0, 0x10, 0x10, 0x10)));

            let mut rail = RenderPath::new();
            rail.add_rect(Rect::xywh(0.0, mid - 1.5, w, 3.0));
            canvas.draw_path(&rail, &Paint::new(Color::rgb(0x4A, 0x4A, 0x4A)));

            let head_x = w * map.playhead_fraction();
            let mut done = RenderPath::new();
            done.add_rect(Rect::xywh(0.0, mid - 1.5, head_x.max(0.0), 3.0));
            canvas.draw_path(&done, &Paint::new(TRACK_PLAYED));

            canvas.draw_oval(
                Rect::from_circle(head_x, mid, 6.0),
                &Paint::new(Color::WHITE),
            );
            canvas.draw_oval(Rect::from_circle(head_x, mid, 4.0), &Paint::new(MARKER));
        }

        // -- The photo strip ----------------------------------------------------
        // The stop the playhead is at -- or the one a tap chose -- shows its
        // photographs in a row above the timeline. The thumbnails come from
        // the album's own pipeline; the build side asks for the window, and
        // here they are either drawn or their placeholder is.
        if map.route_ready() {
            if let Some(stop_index) = map.display_stop() {
                let strip_top = h - TIMELINE_HEIGHT - STRIP_HEIGHT;
                let mut shade = RenderPath::new();
                shade.add_rect(Rect::xywh(0.0, strip_top, w, STRIP_HEIGHT));
                canvas.draw_path(&shade, &Paint::new(Color::argb(0xC8, 0x12, 0x12, 0x12)));

                let stop = &map.stops[stop_index];
                let scroll = map.strip_scroll;
                let thumbs = &mut album.thumbnails;
                let first = ((scroll - STRIP_INSET).max(0.0) / THUMB_PITCH).floor() as usize;
                let last = (((scroll + w) / THUMB_PITCH).ceil() as usize).min(stop.photos.len());
                for i in first..last {
                    let sx = STRIP_INSET + i as f32 * THUMB_PITCH - scroll;
                    let dst = Rect::xywh(sx, strip_top + STRIP_TITLE, THUMB, THUMB);
                    match thumbs.get(&stop.photos[i]) {
                        Some(image) => {
                            // Centre-cropped to a square, the grid's own bargain:
                            // a strip of thumbnails is for recognition, not
                            // composition.
                            let (iw, ih) = (image.width() as f32, image.height() as f32);
                            let side = iw.min(ih).max(1.0);
                            let src = Rect::xywh((iw - side) / 2.0, (ih - side) / 2.0, side, side);
                            canvas.draw_image_rect(&image, src, dst, None);
                        }
                        None => {
                            let mut cell = RenderPath::new();
                            cell.add_rect(dst);
                            canvas.draw_path(&cell, &Paint::new(TILE_EMPTY));
                        }
                    }
                }
            }
        }

        // -- The summary card ---------------------------------------------------
        // The trip's accounting, top-left: how many photographs are on the
        // map, how many places, how many days and how far. The text itself is
        // laid out as widgets over this -- here is only the card it reads on,
        // because tiles are pale and white text on them is not text.
        let summary_lines = map.summary().len();
        if summary_lines > 0 {
            let mut card = RenderPath::new();
            card.add_rounded_rect(
                Rect::xywh(
                    CONTROL_INSET,
                    CONTROL_INSET,
                    SUMMARY_WIDTH,
                    summary_height(summary_lines),
                ),
                10.0,
                10.0,
            );
            canvas.draw_path(&card, &Paint::new(Color::argb(0xC8, 0x12, 0x12, 0x12)));
        }

        // -- The playback marker ----------------------------------------------
        // Last, always -- the one thing the user asked never to be covered:
        // tiles, track, stops, timeline and the photo strip all pass under
        // it, nothing passes over it. Drawn with the journey, not before it.
        if map.route_ready() {
            if let Some((x, y)) = map.position_at(map.playhead) {
                let (sx, sy) = to_screen(x, y);
                canvas.draw_oval(Rect::from_circle(sx, sy, 9.0), &Paint::new(Color::WHITE));
                canvas.draw_oval(Rect::from_circle(sx, sy, 7.0), &Paint::new(MARKER));
            }
        }

        canvas.restore();
    }

    /// Everything this painter draws lives in the model and changes under it,
    /// so there is nothing to compare: repaint always.
    fn should_repaint(&self, _old: &dyn CustomPainter) -> bool {
        true
    }

    fn kind_id(&self) -> std::any::TypeId {
        std::any::TypeId::of::<Self>()
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

/// The track as a path, up to and including `until`. Points closer together
/// on screen than a pixel and a half are one point -- route geometry is far
/// denser than any zoom it is viewed at.
fn track_path(
    track: &[crate::map::TrackPoint],
    until: i64,
    to_screen: &dyn Fn(f64, f64) -> (f32, f32),
) -> RenderPath {
    let mut path = RenderPath::new();
    let mut last = (f32::MAX, f32::MAX);
    for point in track {
        if point.t > until {
            break;
        }
        let (sx, sy) = to_screen(point.x, point.y);
        if (sx - last.0).abs() + (sy - last.1).abs() < 1.5 {
            continue;
        }
        if last.0 == f32::MAX {
            path.move_to(sx, sy);
        } else {
            path.line_to(sx, sy);
        }
        last = (sx, sy);
    }
    path
}

/// The map page: the painted map, the playback controls, and the status line
/// while the pipeline is still working.
pub fn map_page(
    area: Size,
    pressed: Option<u64>,
    handle: StateHandle<HomeState>,
    model: Rc<RefCell<Album>>,
) -> AnyWidget {
    let (status, playing, speed, clock, has_track, strip_title, summary) = {
        let album = model.borrow();
        // The strip and its title belong to a settled journey; while the
        // planner is still asking the server there is nothing to show yet.
        let strip_title = if album.map.route_ready() {
            album
                .map
                .display_stop()
                .and_then(|index| album.map.stop_title(index))
        } else {
            None
        };
        (
            album.map.status.clone(),
            album.map.playing,
            album.map.speed,
            album.map.playhead_display(),
            album.map.route_ready(),
            strip_title,
            album.map.summary(),
        )
    };

    let painting = map_area(area, handle.clone(), Rc::clone(&model));

    let play = map_button(
        PLAY_BUTTON,
        if playing { "暂停" } else { "播放" }.to_string(),
        pressed,
        has_track,
        handle.clone(),
        Rc::clone(&model),
        |album| album.map.toggle_play(),
    );
    let speed_button = map_button(
        SPEED_BUTTON,
        format!("{speed}x"),
        pressed,
        has_track,
        handle.clone(),
        Rc::clone(&model),
        |album| album.map.cycle_speed(),
    );

    many(vec![painting, play, speed_button], move |children| {
        let mut children = children.into_iter();
        let (Some(painting), Some(play), Some(speed_button)) =
            (children.next(), children.next(), children.next())
        else {
            return boxed(Empty);
        };

        let strip_top = area.height - TIMELINE_HEIGHT - STRIP_HEIGHT;
        let controls_top = if strip_title.is_some() {
            (strip_top - CONTROL_HEIGHT - 8.0).max(CONTROL_INSET)
        } else {
            (area.height - TIMELINE_HEIGHT - CONTROL_HEIGHT - CONTROL_INSET).max(CONTROL_INSET)
        };

        let mut stack = RenderStack::new().push_positioned(painting, fill(area));

        if !status.is_empty() {
            // Before the track exists the line is all there is, so it is
            // centred; while routes are being optimised it is a progress
            // note, and a centred one would sit on the map for minutes.
            let (top, width, size_pts, centered) = if has_track {
                (CONTROL_INSET, area.width / 2.0, 13.0, false)
            } else {
                (
                    (area.height / 2.0 - 22.0).max(0.0),
                    (area.width - CONTROL_INSET * 2.0).max(1.0),
                    15.0,
                    true,
                )
            };
            let text = Text::new(status.clone())
                .with_size(size_pts)
                .with_color(Color::WHITE)
                .with_max_lines(2);
            let text = if centered { text.centered() } else { text };
            stack = stack.push_positioned(Box::new(text), at(CONTROL_INSET, top, width, 44.0));
        }

        // The summary card's lines, over the card the painter drew.
        for (i, line) in summary.iter().enumerate() {
            stack = stack.push_positioned(
                Box::new(
                    Text::new(line.clone())
                        .with_size(if i == 0 {
                            SUMMARY_TEXT + 1.0
                        } else {
                            SUMMARY_TEXT
                        })
                        .with_color(if i + 1 == summary.len() && summary.len() > 3 {
                            Color::rgb(0xB0, 0xB0, 0xB0)
                        } else {
                            Color::rgb(0xEC, 0xEC, 0xEC)
                        })
                        .with_max_lines(1),
                ),
                at(
                    CONTROL_INSET + SUMMARY_PAD,
                    CONTROL_INSET + SUMMARY_PAD + i as f32 * SUMMARY_LINE,
                    SUMMARY_WIDTH - SUMMARY_PAD * 2.0,
                    SUMMARY_LINE,
                ),
            );
        }

        // The strip's header line, over the shaded band the painter drew.
        if let Some(title) = &strip_title {
            stack = stack.push_positioned(
                Box::new(
                    Text::new(title.clone())
                        .with_size(14.0)
                        .with_color(Color::rgb(0xEC, 0xEC, 0xEC))
                        .with_max_lines(1),
                ),
                at(
                    CONTROL_INSET,
                    strip_top + 5.0,
                    (area.width - CONTROL_INSET * 2.0).max(1.0),
                    18.0,
                ),
            );
        }

        if has_track {
            stack = stack
                .push_positioned(play, at(CONTROL_INSET, controls_top, 88.0, CONTROL_HEIGHT))
                .push_positioned(
                    speed_button,
                    at(CONTROL_INSET + 96.0, controls_top, 72.0, CONTROL_HEIGHT),
                );
            if !clock.is_empty() {
                stack = stack.push_positioned(
                    Box::new(
                        Text::new(clock.clone())
                            .with_size(14.0)
                            .with_color(Color::WHITE)
                            .with_max_lines(1),
                    ),
                    at(
                        (area.width - 190.0).max(CONTROL_INSET),
                        controls_top + 10.0,
                        180.0,
                        20.0,
                    ),
                );
            }
        }

        boxed(stack)
    })
}

/// The painted map and the gestures over it.
///
/// The bottom edge belongs to the chrome: the timeline seeks, the photo strip
/// scrolls horizontally and opens photographs, and everything above it is the
/// map's own pan and zoom. A press landing in the strip is the strip's for
/// the whole gesture, even if the finger wanders out of it.
fn map_area(area: Size, handle: StateHandle<HomeState>, model: Rc<RefCell<Album>>) -> AnyWidget {
    let strip_top = area.height - TIMELINE_HEIGHT - STRIP_HEIGHT;

    let handlers = PointerHandlers::new()
        // The wheel zooms about the cursor -- unless the cursor is over the
        // photo strip, where it scrolls the photographs instead.
        .with_scroll({
            let handle = handle.clone();
            let model = Rc::clone(&model);
            move |scroll| {
                let mut album = model.borrow_mut();
                let y = scroll.local_position.dy;
                if album.map.display_stop().is_some() && y >= strip_top {
                    let count = album
                        .map
                        .display_stop()
                        .map(|i| album.map.stops[i].photos.len())
                        .unwrap_or(0);
                    album.map.scroll_strip_by(
                        scroll.delta.dy,
                        count,
                        THUMB_PITCH,
                        area.width - STRIP_INSET * 2.0,
                    );
                } else {
                    album.map.zoom_by(
                        scroll.delta.dy,
                        (scroll.local_position.dx, y),
                        (area.width, area.height),
                    );
                }
                drop(album);
                handle.set_state(|state| state.revision += 1);
            }
        })
        // A double tap steps one zoom level in, about the tap.
        .with_double_tap({
            let handle = handle.clone();
            let model = Rc::clone(&model);
            move |tap| {
                if tap.local_position.dy >= strip_top {
                    return; // chrome, not map
                }
                model.borrow_mut().map.zoom_by(
                    -500.0,
                    (tap.local_position.dx, tap.local_position.dy),
                    (area.width, area.height),
                );
                handle.set_state(|state| state.revision += 1);
            }
        })
        // A press decides who owns the gesture. The timeline's band comes
        // first -- it overlaps the strip's bottom padding -- then the strip,
        // and anything else is the map's pan.
        .with_pointer_down({
            let model = Rc::clone(&model);
            move |down| {
                let mut album = model.borrow_mut();
                let y = down.local_position.dy;
                if album.map.route_ready() && y >= area.height - TIMELINE_HIT {
                    album.map.seeking = true;
                    album.map.strip_dragging = false;
                    album.map.seek(down.local_position.dx / area.width);
                } else {
                    album.map.seeking = false;
                    album.map.strip_dragging = album.map.display_stop().is_some()
                        && y >= strip_top
                        && y < strip_top + STRIP_HEIGHT;
                }
            }
        })
        .with_drag_update({
            let handle = handle.clone();
            let model = Rc::clone(&model);
            move |drag| {
                let mut album = model.borrow_mut();
                if album.map.seeking {
                    // Dragging the playhead: seek to where the finger is.
                    album.map.seek(drag.local_position.dx / area.width);
                } else if album.map.strip_dragging {
                    let count = album
                        .map
                        .display_stop()
                        .map(|i| album.map.stops[i].photos.len())
                        .unwrap_or(0);
                    // The finger pulls the photographs, so the content moves
                    // with it -- the same sign as the grid's drag.
                    album.map.scroll_strip_by(
                        -drag.delta.dx,
                        count,
                        THUMB_PITCH,
                        area.width - STRIP_INSET * 2.0,
                    );
                } else {
                    album.map.pan_by(drag.delta.dx, drag.delta.dy);
                }
                drop(album);
                handle.set_state(|state| state.revision += 1);
            }
        })
        .with_drag_end({
            let model = Rc::clone(&model);
            move |_| {
                let mut album = model.borrow_mut();
                album.map.seeking = false;
                album.map.strip_dragging = false;
            }
        })
        // A tap: on the timeline it seeks; on a photograph in the strip it
        // opens the viewer; on a stop it chooses that stop's photographs;
        // on open map it lets the playhead's stop take the strip back.
        .with_tap({
            let handle = handle.clone();
            let model = Rc::clone(&model);
            move |tap| {
                let x = tap.local_position.dx;
                let y = tap.local_position.dy;
                let mut guard = model.borrow_mut();
                let album = &mut *guard;
                let strip = album.map.display_stop();
                if album.map.route_ready() && y >= area.height - TIMELINE_HIT {
                    album.map.seek(x / area.width);
                } else if let Some(stop) =
                    strip.filter(|_| y >= strip_top && y < strip_top + STRIP_HEIGHT)
                {
                    if y >= strip_top + STRIP_TITLE {
                        let i = ((x - STRIP_INSET + album.map.strip_scroll) / THUMB_PITCH)
                            .floor()
                            .max(0.0) as usize;
                        if let Some(path) = album.map.stops[stop].photos.get(i).cloned() {
                            if let Some(index) = album.photos.iter().position(|p| *p == path) {
                                album.open_viewer(index);
                            }
                        }
                    }
                    // Taps on the header line do nothing.
                } else {
                    let hit = album.map.stop_at(x, y, (area.width, area.height), 14.0);
                    album.map.tap_select(hit);
                }
                drop(guard);
                handle.set_state(|state| state.revision += 1);
            }
        });

    leaf(move || {
        Pointer::new(
            MAP_REGION,
            RenderCustomPaint::bare()
                .with_preferred_size(area)
                .with_painter(Rc::new(MapPainter {
                    model: Rc::clone(&model),
                })),
        )
        .with_handlers(handlers.clone())
    })
}

/// One of the playback controls, wired the way the viewer's buttons are.
fn map_button(
    id: u64,
    label: String,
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

fn fill(view: Size) -> StackPosition {
    StackPosition {
        left: Some(0.0),
        top: Some(0.0),
        right: None,
        bottom: None,
        width: Some(view.width),
        height: Some(view.height),
    }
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
