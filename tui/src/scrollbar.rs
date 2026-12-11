//! Shared geometry for the pane scroll columns.
//!
//! The renderer and the mouse handler both take their numbers from here, so the thumb a
//! reader sees under the pointer is exactly the one a drag follows. The columns are painted
//! straight into the buffer instead of through ratatui's `Scrollbar` widget: the widget keeps
//! its layout private, and a second copy of that math in the hit test could drift from it.

use crate::state::PaneRect;

/// A drawn scroll column: a one-cell track whose thumb covers `thumb_height` rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollbarGeometry {
    /// The one-cell-wide track in screen coordinates.
    pub track: PaneRect,
    /// Screen row where the thumb starts.
    pub thumb_y: u16,
    /// Height of the thumb in rows, never less than one.
    pub thumb_height: u16,
}

impl ScrollbarGeometry {
    /// Lays out the thumb for `total_rows` of content with `viewport_rows` visible from
    /// `start`.
    ///
    /// Returns `None` when the content fits, so no column is drawn and nothing is draggable.
    /// The thumb is proportional to the visible share of the log, which keeps its size stable
    /// while the viewport moves and makes the pointer-to-content mapping monotonic.
    pub fn layout(
        track: PaneRect,
        total_rows: usize,
        viewport_rows: usize,
        start: usize,
    ) -> Option<Self> {
        if track.height < 2 || viewport_rows == 0 || total_rows <= viewport_rows {
            return None;
        }
        let track_height = track.height as usize;
        let thumb_height = (track_height * viewport_rows / total_rows).max(1);
        let max_scroll = total_rows - viewport_rows;
        let start = start.min(max_scroll);
        let slack = track_height - thumb_height;
        let offset = (start * slack + max_scroll / 2) / max_scroll;
        Some(Self {
            track,
            thumb_y: track.y.saturating_add(offset as u16),
            thumb_height: thumb_height as u16,
        })
    }

    /// Whether a screen cell belongs to the scroll column.
    pub fn contains(&self, col: u16, row: u16) -> bool {
        self.track.contains(col, row)
    }

    /// Whether `row` sits on the thumb rather than on the bare track.
    pub fn holds_thumb(&self, row: u16) -> bool {
        row >= self.thumb_y && row < self.thumb_y.saturating_add(self.thumb_height)
    }

    /// How far inside the thumb the pointer grabbed it, so a drag does not teleport the thumb
    /// under the cursor. Pressing the bare track reports 0: the thumb top snaps to the pointer.
    pub fn grab_offset(&self, row: u16) -> u16 {
        if self.holds_thumb(row) {
            row - self.thumb_y
        } else {
            0
        }
    }

    /// Screen row of the thumb top while the pointer is at `row`, clamped to the track.
    pub fn thumb_top_for(&self, row: u16, grab_offset: u16) -> u16 {
        let slack = self.track.height.saturating_sub(self.thumb_height);
        row.saturating_sub(grab_offset)
            .clamp(self.track.y, self.track.y.saturating_add(slack))
    }

    /// First visible row for a thumb top row, given the scroll range the log allows.
    ///
    /// `max_scroll` is passed in instead of read from `total_rows` because a streaming log can
    /// grow between the press and the drag, and the thumb must stay pinned to the content that
    /// is on screen now.
    pub fn scroll_start_for(&self, thumb_top: u16, max_scroll: usize) -> usize {
        let slack = self.track.height.saturating_sub(self.thumb_height) as usize;
        if max_scroll == 0 || slack == 0 {
            return 0;
        }
        let offset = thumb_top.saturating_sub(self.track.y) as usize;
        let offset = offset.min(slack);
        (offset * max_scroll + slack / 2) / slack
    }
}

/// A thumb held by the pointer.
///
/// The geometry is frozen at press time so the thumb keeps the height it was grabbed with:
/// recomputing it per frame would make the thumb resize under the pointer as the viewport
/// moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollbarDrag {
    geometry: ScrollbarGeometry,
    grab_offset: u16,
    on_thumb: bool,
}

impl ScrollbarDrag {
    /// Captures a press at `row` inside `geometry`.
    pub fn new(geometry: ScrollbarGeometry, row: u16) -> Self {
        Self {
            geometry,
            grab_offset: geometry.grab_offset(row),
            on_thumb: geometry.holds_thumb(row),
        }
    }

    /// Whether the press landed on the thumb instead of the bare track.
    ///
    /// A thumb press must not move the viewport; only a track press jumps to the pointed row.
    pub fn on_thumb(&self) -> bool {
        self.on_thumb
    }

    /// First content row while the pointer is at `row`, using the scroll range the pane
    /// allows now.
    pub fn scroll_start(&self, row: u16, max_scroll: usize) -> usize {
        let thumb_top = self.geometry.thumb_top_for(row, self.grab_offset);
        self.geometry.scroll_start_for(thumb_top, max_scroll)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(y: u16, height: u16) -> PaneRect {
        PaneRect {
            x: 39,
            y,
            width: 1,
            height,
        }
    }

    #[test]
    fn thumb_is_proportional_and_stays_inside_the_track() {
        assert_eq!(
            ScrollbarGeometry::layout(track(0, 10), 10, 10, 0),
            None,
            "a log that fits has no column"
        );

        let top = ScrollbarGeometry::layout(track(3, 10), 100, 10, 0).unwrap();
        assert_eq!((top.thumb_y, top.thumb_height), (3, 1));
        let bottom = ScrollbarGeometry::layout(track(3, 10), 100, 10, 90).unwrap();
        assert_eq!(
            (bottom.thumb_y, bottom.thumb_height),
            (12, 1),
            "the thumb must sit on the last track row at the tail"
        );

        let half = ScrollbarGeometry::layout(track(3, 10), 100, 10, 45).unwrap();
        assert_eq!(half.thumb_y, 8, "halfway through the log is halfway down");

        // A large viewport keeps a long thumb and leaves room to travel.
        let wide = ScrollbarGeometry::layout(track(0, 20), 100, 50, 50).unwrap();
        assert_eq!((wide.thumb_y, wide.thumb_height), (10, 10));
    }

    #[test]
    fn pointer_rows_map_back_to_content_rows() {
        let geometry = ScrollbarGeometry::layout(track(0, 10), 100, 10, 0).unwrap();
        assert_eq!(geometry.scroll_start_for(0, 90), 0);
        assert_eq!(geometry.scroll_start_for(4, 90), 40);
        assert_eq!(geometry.scroll_start_for(9, 90), 90);
        assert_eq!(
            geometry.scroll_start_for(40, 90),
            90,
            "past the track clamps to the tail"
        );
        assert_eq!(geometry.scroll_start_for(5, 0), 0, "nothing to scroll");
    }

    #[test]
    fn grabbing_the_thumb_keeps_the_grab_point_under_the_pointer() {
        let geometry = ScrollbarGeometry::layout(track(0, 20), 100, 50, 40).unwrap();
        assert_eq!((geometry.thumb_y, geometry.thumb_height), (8, 10));
        assert!(!geometry.contains(38, 12), "only the track column is draggable");
        assert!(geometry.contains(39, 12));
        assert_eq!(geometry.grab_offset(12), 4);
        assert_eq!(geometry.grab_offset(2), 0, "a bare track press grabs the top");
        assert_eq!(geometry.thumb_top_for(12, 4), 8, "a press alone must not jump");
        assert_eq!(geometry.thumb_top_for(13, 4), 9);
        assert_eq!(geometry.thumb_top_for(0, 4), 0, "clamped to the track top");
        assert_eq!(geometry.thumb_top_for(19, 4), 10, "clamped to the track bottom");
    }

    #[test]
    fn a_drag_tracks_the_grabbed_row_and_a_track_press_jumps() {
        let geometry = ScrollbarGeometry::layout(track(0, 20), 100, 50, 40).unwrap();

        // Grabbing the thumb (rows 8..18) at row 12 keeps the log still until the pointer moves.
        let thumb = ScrollbarDrag::new(geometry, 12);
        assert!(thumb.on_thumb());
        assert_eq!(thumb.scroll_start(12, 50), 40);
        assert_eq!(thumb.scroll_start(13, 50), 45);

        // A bare-track press at row 2 anchors the thumb top there instead of keeping the grab.
        let track = ScrollbarDrag::new(geometry, 2);
        assert!(!track.on_thumb());
        assert_eq!(track.scroll_start(0, 50), 0);
        assert_eq!(track.scroll_start(7, 50), 35);
    }
}
