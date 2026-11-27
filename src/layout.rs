//! Pane geometry: equal split of the area between the tab bar and the status bar.

use crate::session::Split;
use ratatui::layout::Rect;

/// Splits `area` into `n` equal panes; the remainder goes to the last pane.
pub fn pane_rects(area: Rect, n: usize, split: Split) -> Vec<Rect> {
    let count = n as u32;
    let total = match split {
        Split::Vertical => area.width,
        Split::Horizontal => area.height,
    } as u32;
    let each = total.checked_div(count).unwrap_or(0);
    (0..count)
        .map(|i| {
            let start = (i * each) as u16;
            let len = if i + 1 == count {
                total - i * each
            } else {
                each
            } as u16;
            match split {
                Split::Vertical => {
                    Rect::new(area.x.saturating_add(start), area.y, len, area.height)
                }
                Split::Horizontal => {
                    Rect::new(area.x, area.y.saturating_add(start), area.width, len)
                }
            }
        })
        .collect()
}

/// The rect inside a pane's 1-cell border. This is the PTY size.
pub fn inner(rect: Rect) -> Rect {
    Rect::new(
        rect.x.saturating_add(1),
        rect.y.saturating_add(1),
        rect.width.saturating_sub(2),
        rect.height.saturating_sub(2),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_pane_fills_area() {
        let area = Rect::new(0, 1, 100, 40);
        assert_eq!(pane_rects(area, 1, Split::Vertical), vec![area]);
        assert_eq!(pane_rects(area, 1, Split::Horizontal), vec![area]);
    }

    #[test]
    fn vertical_split_three_columns_cover_area_without_gaps() {
        let area = Rect::new(0, 1, 100, 40);
        let r = pane_rects(area, 3, Split::Vertical);
        let widths: Vec<u16> = r.iter().map(|r| r.width).collect();
        assert_eq!(widths, vec![33, 33, 34]);
        assert_eq!(r[0].x, 0);
        assert_eq!(r[1].x, 33);
        assert_eq!(r[2].x, 66);
        assert!(r.iter().all(|r| r.y == 1 && r.height == 40));
    }

    #[test]
    fn horizontal_split_rows() {
        let area = Rect::new(0, 1, 100, 40);
        let r = pane_rects(area, 3, Split::Horizontal);
        let heights: Vec<u16> = r.iter().map(|r| r.height).collect();
        assert_eq!(heights, vec![13, 13, 14]);
        assert_eq!(r[1].y, 14);
        assert_eq!(r[2].y, 27);
        assert!(r.iter().all(|r| r.x == 0 && r.width == 100));
    }

    #[test]
    fn zero_panes_is_empty() {
        assert!(pane_rects(Rect::new(0, 0, 10, 10), 0, Split::Vertical).is_empty());
    }

    #[test]
    fn inner_shrinks_by_border() {
        assert_eq!(inner(Rect::new(0, 0, 10, 5)), Rect::new(1, 1, 8, 3));
        let tiny = inner(Rect::new(0, 0, 1, 1));
        assert_eq!((tiny.width, tiny.height), (0, 0));
    }
}
