//! Where the blocks of a page that scrolls stand in its view (the timeline's rows): which of them a view shows, and how far the page scrolls. Decisions
//! only, with no window in them, so that a test can ask them: `ui.rs` measures and draws what they answer.

/// Where a block stands in the page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placed {
    pub top: i32,
    pub height: i32,
}

/// The blocks any of which shows in a view `view` tall with `scroll` above it.
pub fn in_view(placed: &[Placed], scroll: i32, view: i32) -> std::ops::Range<usize> {
    let first = placed.partition_point(|block| block.top + block.height <= scroll);
    let end = placed.partition_point(|block| block.top < scroll + view);
    first..end.max(first)
}

/// How far a page `total` tall can be scrolled in a view `view` tall.
pub fn most_scroll(total: i32, view: i32) -> i32 {
    (total - view).max(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_view_shows_the_blocks_it_reaches() {
        let placed: Vec<Placed> = [(0, 100), (110, 50), (170, 200), (380, 30)].into_iter().map(|(top, height)| Placed { top, height }).collect();
        assert_eq!(in_view(&placed, 0, 100), 0..1);
        assert_eq!(in_view(&placed, 105, 60), 1..2, "past the end of the first, the gap and the second's top");
        assert_eq!(in_view(&placed, 120, 100), 1..3);
        assert_eq!(in_view(&placed, 380, 200), 3..4);
        assert_eq!(in_view(&[], 0, 100), 0..0);
        assert_eq!((most_scroll(410, 100), most_scroll(40, 100)), (310, 0));
    }
}
