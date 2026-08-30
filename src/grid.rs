//! The photo grid, and the arithmetic that keeps it affordable.
//!
//! # Virtualisation
//!
//! A folder can hold a hundred thousand photographs and the window can show two
//! hundred. Building the other 99,800 is the difference between an album and a
//! slideshow of one frame, so the grid builds the visible rows and nothing
//! else. This is the same thing `GridView.builder` does upstream and the same
//! thing `ItemsRepeater` did in the WinUI original, reached differently:
//!
//!   * Upstream a sliver asks its delegate for the children that intersect the
//!     viewport, and the element tree keeps the ones that still do.
//!   * Here the visible range is computed from the scroll offset and the
//!     viewport size -- both known at build time -- and the widgets for that
//!     range are the only ones made.
//!
//! The framework rebuilds the render tree every frame anyway (see the
//! repository's known limitations), so there is no work saved by keeping cells
//! between frames; what matters is that the count is bounded by the window
//! rather than by the folder. Two hundred cells a frame is nothing. A hundred
//! thousand would be everything.
//!
//! Because the range is a value rather than a lifecycle, the "realisation
//! window" the original managed with ElementPrepared / ElementClearing pairs is
//! here just the range handed to `Thumbnails::set_window` -- see that module for
//! what falls out of the difference.
//!
//! # Layout
//!
//! The geometry is `SliverGridDelegateWithMaxCrossAxisExtent`'s, so that the
//! same window width produces the same number of columns of the same width as
//! the Flutter version it is being compared against: as many columns of at most
//! `MAX_CELL` as fit, stretched to divide the width exactly, with a fixed row
//! height.

use std::ops::Range;
use std::path::PathBuf;

use rustflutter::engine::Color;
use rustflutter::render::{
    BoxFit, BoxedRender, RenderClipRect, RenderDecoratedBox, RenderImage, RenderStack,
    StackPosition,
};

use rustflutter::widgets::boxed;

use crate::thumbnails::Thumbnails;

/// The widest a cell is allowed to be before another column is added.
pub const MAX_CELL: f32 = 120.0;
/// Fixed row height, so rows are a stride rather than a sum.
pub const CELL_HEIGHT: f32 = 120.0;
/// The gap between cells, and the inset around the whole grid.
pub const SPACING: f32 = 2.0;

/// How many rows either side of the window are decoded ahead.
///
/// Only the visible rows are built, but a slightly wider range is asked for, so
/// that a scroll of one row lands on thumbnails that are already there instead
/// of on placeholders. Two rows is roughly a flick's worth; more would spend
/// decode threads on rows the reader may never reach, which is exactly what the
/// bounded window is there to prevent.
pub const OVERSCAN_ROWS: usize = 2;

/// Where every cell goes, given a width and a photo count.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GridMetrics {
    pub columns: usize,
    pub cell_width: f32,
    pub rows: usize,
    /// The content's height including the inset above and below it.
    pub content_height: f32,
}

impl GridMetrics {
    /// Resolves the layout for a viewport `width` logical pixels across.
    ///
    /// The column count is `ceil(width / (MAX_CELL + SPACING))`, which is
    /// upstream's rule and reads backwards until you see what it is for: it
    /// picks the fewest columns whose cells are no wider than `MAX_CELL`, and
    /// then the cells are widened to divide the width exactly. So the grid
    /// never leaves a ragged strip on the right.
    pub fn new(width: f32, count: usize) -> GridMetrics {
        let usable = (width - SPACING * 2.0).max(0.0);
        let columns = ((usable / (MAX_CELL + SPACING)).ceil() as usize).max(1);
        let gaps = SPACING * (columns.saturating_sub(1)) as f32;
        let cell_width = ((usable - gaps) / columns as f32).max(1.0);
        let rows = count.div_ceil(columns);
        let content_height = if rows == 0 {
            0.0
        } else {
            rows as f32 * CELL_HEIGHT + (rows - 1) as f32 * SPACING + SPACING * 2.0
        };
        GridMetrics {
            columns,
            cell_width,
            rows,
            content_height,
        }
    }

    /// How far the grid can scroll before it runs out. Zero when it all fits,
    /// which is what stops a half-empty album from scrolling at all.
    pub fn max_scroll(&self, viewport_height: f32) -> f32 {
        (self.content_height - viewport_height).max(0.0)
    }

    /// The rows that intersect a viewport `height` tall at `scroll`.
    ///
    /// Half-open, and clamped to the rows that exist. A partially visible row
    /// at either edge is included: it is on screen, so it has to be drawn.
    pub fn visible_rows(&self, scroll: f32, height: f32) -> Range<usize> {
        if self.rows == 0 || height <= 0.0 {
            return 0..0;
        }
        let stride = CELL_HEIGHT + SPACING;
        let top = (scroll - SPACING).max(0.0);
        let first = (top / stride).floor() as usize;
        let last = (((scroll + height - SPACING) / stride).ceil() as usize).min(self.rows);
        first.min(self.rows)..last.max(first.min(self.rows))
    }

    /// The photo indices in a row range, clamped to the album.
    pub fn indices(&self, rows: Range<usize>, count: usize) -> Range<usize> {
        let start = (rows.start * self.columns).min(count);
        let end = (rows.end * self.columns).min(count);
        start..end.max(start)
    }

    /// A row range widened by the overscan, clamped to the rows that exist.
    pub fn with_overscan(&self, rows: Range<usize>) -> Range<usize> {
        let start = rows.start.saturating_sub(OVERSCAN_ROWS);
        let end = (rows.end + OVERSCAN_ROWS).min(self.rows);
        start..end.max(start)
    }

    /// Which photograph is under a point in the viewport, if any.
    ///
    /// The inverse of [`position`], and it exists because the grid is one hit
    /// target rather than one per cell: there are no cell widgets to be tapped,
    /// so the tap arrives at the grid and this is what turns it back into an
    /// index. The same arithmetic that decided where to draw the cell decides
    /// which cell was hit, which is the property that makes a grid of a hundred
    /// thousand photographs cost nothing to click on.
    ///
    /// Returns None for the gaps between cells and the inset around them, so a
    /// tap that lands in a seam opens nothing rather than opening a neighbour.
    ///
    /// [`position`]: GridMetrics::position
    pub fn index_at(&self, x: f32, y: f32, scroll: f32, count: usize) -> Option<usize> {
        let content_y = y + scroll;
        if x < SPACING || content_y < SPACING {
            return None;
        }

        let column_stride = self.cell_width + SPACING;
        let column = ((x - SPACING) / column_stride) as usize;
        if column >= self.columns || (x - SPACING) - column as f32 * column_stride > self.cell_width
        {
            return None; // past the last column, or in the gap after this one
        }

        let row_stride = CELL_HEIGHT + SPACING;
        let row = ((content_y - SPACING) / row_stride) as usize;
        if (content_y - SPACING) - row as f32 * row_stride > CELL_HEIGHT {
            return None; // in the gap below this row
        }

        let index = row * self.columns + column;
        // The last row is usually short, and the empty cells after it are not
        // photographs however much they look like part of the grid.
        (index < count).then_some(index)
    }

    /// Where a photo sits in content coordinates -- before the scroll offset is
    /// taken off, which is what `build` does when it positions the cell.
    pub fn position(&self, index: usize) -> (f32, f32) {
        let row = index / self.columns;
        let column = index % self.columns;
        (
            SPACING + column as f32 * (self.cell_width + SPACING),
            SPACING + row as f32 * (CELL_HEIGHT + SPACING),
        )
    }
}

/// Builds the visible cells into a clipped stack.
///
/// The stack is absolutely positioned rather than a column of rows: every cell
/// already knows where it goes, so laying them out relative to each other would
/// be arithmetic done twice. It also means a cell that is half off the top is
/// simply positioned at a negative offset and clipped, with no special case.
pub fn build(
    metrics: &GridMetrics,
    scroll: f32,
    photos: &[PathBuf],
    visible: Range<usize>,
    thumbnails: &mut Thumbnails,
    placeholder: Color,
) -> RenderClipRect {
    let mut stack = RenderStack::new();

    for index in visible {
        let Some(path) = photos.get(index) else { break };
        let (x, y) = metrics.position(index);

        let cell: BoxedRender = match thumbnails.get(path) {
            // Cover crops to fill, which is what makes a grid of mixed
            // portrait and landscape photographs read as a grid. The clip is
            // what keeps the cropped edges inside the cell.
            Some(image) => boxed(RenderClipRect::new(
                RenderImage::new(image).with_fit(BoxFit::Cover),
            )),
            // The same flat card the original showed while decoding. Drawing
            // something rather than nothing is what keeps the grid's shape
            // visible while you scroll ahead of the decoders.
            None => boxed(RenderDecoratedBox::new().with_color(placeholder)),
        };

        stack = stack.push_positioned(
            cell,
            StackPosition {
                left: Some(x),
                top: Some(y - scroll),
                right: None,
                bottom: None,
                width: Some(metrics.cell_width),
                height: Some(CELL_HEIGHT),
            },
        );
    }

    RenderClipRect::new(stack)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn columns_divide_the_width_exactly() {
        let metrics = GridMetrics::new(800.0, 100);
        let usable = 800.0 - SPACING * 2.0;
        let spanned =
            metrics.cell_width * metrics.columns as f32 + SPACING * (metrics.columns - 1) as f32;
        assert!(
            (spanned - usable).abs() < 0.01,
            "{} columns of {} left a gap",
            metrics.columns,
            metrics.cell_width
        );
        assert!(
            metrics.cell_width <= MAX_CELL,
            "cells wider than the maximum"
        );
    }

    #[test]
    fn a_narrow_window_still_has_one_column() {
        let metrics = GridMetrics::new(40.0, 10);
        assert_eq!(metrics.columns, 1);
        assert_eq!(metrics.rows, 10);
    }

    #[test]
    fn rows_round_up_for_a_short_last_row() {
        let metrics = GridMetrics::new(800.0, 0);
        assert_eq!(metrics.rows, 0);
        assert_eq!(metrics.content_height, 0.0);

        let metrics = GridMetrics::new(800.0, 1);
        assert_eq!(metrics.rows, 1);

        let columns = GridMetrics::new(800.0, 100).columns;
        let metrics = GridMetrics::new(800.0, columns + 1);
        assert_eq!(metrics.rows, 2, "one photo past a full row needs a second");
    }

    #[test]
    fn an_album_that_fits_does_not_scroll() {
        let metrics = GridMetrics::new(800.0, 3);
        assert_eq!(metrics.max_scroll(600.0), 0.0);
    }

    #[test]
    fn only_the_rows_on_screen_are_visible() {
        let metrics = GridMetrics::new(800.0, 10_000);
        let rows = metrics.visible_rows(0.0, 600.0);
        assert_eq!(rows.start, 0);
        // 600 logical pixels of 122-pixel rows is five whole rows and part of
        // a sixth, and the partial one is on screen.
        assert_eq!(rows.end, 5);

        let scrolled = metrics.visible_rows(10_000.0, 600.0);
        assert!(scrolled.start > 80, "the window did not move: {scrolled:?}");
        assert!(
            scrolled.end - scrolled.start <= 7,
            "the window grew: {scrolled:?}"
        );
    }

    #[test]
    fn the_window_is_bounded_however_large_the_album_is() {
        let small = GridMetrics::new(800.0, 500);
        let huge = GridMetrics::new(800.0, 500_000);
        let a = small.visible_rows(0.0, 900.0);
        let b = huge.visible_rows(0.0, 900.0);
        assert_eq!(
            a.end - a.start,
            b.end - b.start,
            "the window followed the album's size"
        );
    }

    #[test]
    fn the_last_row_is_not_scrolled_past() {
        let metrics = GridMetrics::new(800.0, 1000);
        let end = metrics.max_scroll(600.0);
        let rows = metrics.visible_rows(end, 600.0);
        assert!(
            rows.end <= metrics.rows,
            "{rows:?} runs past {} rows",
            metrics.rows
        );
    }

    #[test]
    fn indices_stop_at_the_last_photo() {
        let metrics = GridMetrics::new(800.0, 10);
        // The last row is short, so the row range covers more cells than there
        // are photographs.
        let indices = metrics.indices(0..metrics.rows, 10);
        assert_eq!(indices, 0..10);
    }

    #[test]
    fn overscan_never_leaves_the_album() {
        let metrics = GridMetrics::new(800.0, 40);
        let widened = metrics.with_overscan(metrics.visible_rows(0.0, 600.0));
        assert_eq!(widened.start, 0);
        assert!(widened.end <= metrics.rows);
    }

    /// The round trip: every cell the grid draws is a cell a tap in the middle
    /// of it finds again.
    #[test]
    fn a_tap_finds_the_cell_it_landed_on() {
        let metrics = GridMetrics::new(800.0, 100);
        let scroll = 240.0;
        for index in 0..100 {
            let (x, y) = metrics.position(index);
            let middle_x = x + metrics.cell_width / 2.0;
            let middle_y = y + CELL_HEIGHT / 2.0 - scroll;
            assert_eq!(
                metrics.index_at(middle_x, middle_y, scroll, 100),
                Some(index),
                "cell {index} at ({middle_x}, {middle_y})"
            );
        }
    }

    #[test]
    fn a_tap_in_a_gap_opens_nothing() {
        let metrics = GridMetrics::new(800.0, 100);
        // The inset above the first row, and the seam between the first two
        // columns: both are grid, neither is a photograph.
        assert_eq!(metrics.index_at(60.0, 0.5, 0.0, 100), None);
        assert_eq!(
            metrics.index_at(metrics.cell_width + SPACING * 1.5, 60.0, 0.0, 100),
            None
        );
        assert_eq!(
            metrics.index_at(0.5, 60.0, 0.0, 100),
            None,
            "the left inset"
        );
    }

    #[test]
    fn a_tap_past_the_last_photograph_opens_nothing() {
        let metrics = GridMetrics::new(800.0, 10);
        // The last row is short. Whatever is right of the tenth cell looks like
        // grid and is not.
        let (x, y) = metrics.position(9);
        let beyond = x + metrics.cell_width + SPACING + metrics.cell_width / 2.0;
        assert_eq!(metrics.index_at(beyond, y + 60.0, 0.0, 10), None);
        // And below every row there is.
        assert_eq!(
            metrics.index_at(60.0, metrics.content_height + 40.0, 0.0, 10),
            None
        );
    }

    #[test]
    fn cells_are_laid_out_left_to_right_then_down() {
        let metrics = GridMetrics::new(800.0, 100);
        let (x0, y0) = metrics.position(0);
        let (x1, y1) = metrics.position(1);
        assert!(
            x1 > x0 && (y1 - y0).abs() < f32::EPSILON,
            "the second cell is not beside the first"
        );

        let (_, y_next_row) = metrics.position(metrics.columns);
        assert!(
            (y_next_row - y0 - CELL_HEIGHT - SPACING).abs() < 0.01,
            "row stride is wrong"
        );
    }
}
