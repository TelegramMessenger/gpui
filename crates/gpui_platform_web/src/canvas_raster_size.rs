const SMALL_GLYPH_CANVAS_SIDE: u32 = 64;

pub(crate) fn backing_size(width: u32, height: u32) -> (u32, u32) {
    if width <= SMALL_GLYPH_CANVAS_SIDE && height <= SMALL_GLYPH_CANVAS_SIDE {
        (SMALL_GLYPH_CANVAS_SIDE, SMALL_GLYPH_CANVAS_SIDE)
    } else {
        (width, height)
    }
}

#[cfg(test)]
mod tests {
    use super::backing_size;

    #[test]
    fn small_glyphs_share_one_backing_size_across_scales() {
        let initial = backing_size(13, 17);
        for (width, height) in [(17, 6), (26, 34), (34, 12), (13, 17)] {
            let backing = backing_size(width, height);
            assert_eq!(backing, initial);
            assert!(backing.0 >= width && backing.1 >= height);
        }
    }

    #[test]
    fn larger_glyphs_use_their_requested_size() {
        assert_eq!(backing_size(64, 64), (64, 64));
        assert_eq!(backing_size(65, 4), (65, 4));
        assert_eq!(backing_size(6, 65), (6, 65));
        assert_eq!(backing_size(4096, 1024), (4096, 1024));
        assert_eq!(backing_size(13, 17), (64, 64));
    }
}
