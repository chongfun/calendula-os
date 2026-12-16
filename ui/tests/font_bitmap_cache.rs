use ui::custom_font::BitmapCache;

/// Four of these fill the arena, so a fifth wraps onto the first.
const QUARTER: usize = BitmapCache::ARENA_BYTES / 4;
/// More glyphs than the cache has slots.
const MANY: u32 = BitmapCache::SLOTS as u32 * 3;

#[test]
fn repeated_glyphs_reuse_bytes_but_identity_offset_and_length_must_match() {
    let mut cache = BitmapCache::new();
    let mut reads = 0;
    for (identity, offset, len) in [(1, 20, 5), (1, 20, 5), (2, 20, 5), (2, 21, 5), (2, 21, 6)] {
        let bytes = cache
            .get_or_load(identity, offset, len, |bytes| {
                reads += 1;
                bytes.fill(offset as u8);
                Some(())
            })
            .unwrap();
        assert_eq!(bytes, vec![offset as u8; len]);
    }
    assert_eq!(reads, 4);
}

/// The cache is a firmware static on the X4 and a stack local on the X3,
/// so its size is budgeted on both.
#[test]
fn the_cache_stays_inside_its_ram_budget() {
    let bytes = core::mem::size_of::<BitmapCache>();
    if cfg!(feature = "device-x3") {
        assert!(bytes <= 2_400, "{bytes}");
    } else {
        assert!(bytes <= 3_744, "{bytes}");
    }
}

/// What a resident cache is for: the second page asks for the glyphs the
/// first one read and none of them goes back to the card.
#[test]
fn a_second_page_finds_the_first_pages_glyphs() {
    let mut cache = BitmapCache::new();
    let page = |cache: &mut BitmapCache| {
        let mut reads = 0;
        for glyph in 0..30u32 {
            let bytes = cache
                .get_or_load(7, glyph * 64, 40, |bytes| {
                    reads += 1;
                    bytes.fill(glyph as u8);
                    Some(())
                })
                .expect("the glyph loads");
            assert_eq!(bytes, vec![glyph as u8; 40]);
        }
        reads
    };
    assert_eq!(page(&mut cache), 30);
    assert_eq!(page(&mut cache), 0);
}

/// A read that is refused, as a staged draw refuses one when a press
/// arrives, leaves nothing behind, and the glyph loads on the next ask.
#[test]
fn a_refused_read_is_not_a_hit_later() {
    let mut cache = BitmapCache::new();
    assert!(cache.get_or_load(7, 64, 40, |_| None).is_none());
    let mut reads = 0;
    let bytes = cache
        .get_or_load(7, 64, 40, |bytes| {
            reads += 1;
            bytes.fill(9);
            Some(())
        })
        .expect("the glyph loads");
    assert_eq!(bytes, vec![9; 40]);
    assert_eq!(reads, 1);
}

#[test]
fn arena_wrap_invalidates_overwritten_glyphs_only() {
    let mut cache = BitmapCache::new();
    for offset in 0..5 {
        assert_eq!(
            cache
                .get_or_load(1, offset, QUARTER, |b| {
                    b.fill(offset as u8);
                    Some(())
                })
                .unwrap(),
            vec![offset as u8; QUARTER]
        );
    }
    // The fifth bitmap overwrites the first; the second is still resident.
    assert_eq!(
        cache
            .get_or_load(1, 1, QUARTER, |_| panic!("unaffected bitmap evicted"))
            .unwrap(),
        vec![1; QUARTER]
    );
    let mut reloaded = false;
    cache
        .get_or_load(1, 0, QUARTER, |b| {
            reloaded = true;
            b.fill(0);
            Some(())
        })
        .unwrap();
    assert!(reloaded);
}

#[test]
fn metadata_eviction_and_failed_reads_never_return_stale_bytes() {
    let mut cache = BitmapCache::new();
    for offset in 0..MANY {
        assert_eq!(
            cache
                .get_or_load(1, offset, 1, |b| {
                    b[0] = offset as u8;
                    Some(())
                })
                .unwrap(),
            &[offset as u8]
        );
    }
    assert!(cache
        .get_or_load(1, MANY, QUARTER, |b| {
            b.fill(99);
            None
        })
        .is_none());
    assert_eq!(
        cache
            .get_or_load(1, MANY, QUARTER, |b| {
                b.fill(42);
                Some(())
            })
            .unwrap(),
        vec![42; QUARTER]
    );
    // Force a failed wrapping write over previously valid data.
    cache
        .get_or_load(1, MANY + 1, QUARTER, |b| {
            b.fill(1);
            Some(())
        })
        .unwrap();
    cache
        .get_or_load(1, MANY + 2, QUARTER, |b| {
            b.fill(2);
            Some(())
        })
        .unwrap();
    assert!(cache
        .get_or_load(1, MANY + 3, QUARTER, |b| {
            b.fill(3);
            None
        })
        .is_none());
    assert_eq!(
        cache
            .get_or_load(1, 0, 1, |b| {
                b[0] = 7;
                Some(())
            })
            .unwrap(),
        &[7]
    );
}

#[test]
fn empty_and_oversized_bitmaps_do_not_read() {
    let mut cache = BitmapCache::new();
    assert_eq!(
        cache.get_or_load(1, 0, 0, |_| panic!("empty glyph read")),
        Some(&[][..])
    );
    assert!(cache
        .get_or_load(1, 0, BitmapCache::ARENA_BYTES + 1, |_| panic!(
            "oversized glyph read"
        ))
        .is_none());
}

#[test]
fn failed_wrapping_fill_invalidates_an_existing_hit() {
    let mut cache = BitmapCache::new();
    for offset in 0..4 {
        cache
            .get_or_load(1, offset, QUARTER, |b| {
                b.fill(offset as u8);
                Some(())
            })
            .unwrap();
    }
    assert!(cache
        .get_or_load(1, 4, QUARTER, |b| {
            b.fill(99);
            None
        })
        .is_none());
    let mut reads = 0;
    assert_eq!(
        cache
            .get_or_load(1, 0, QUARTER, |b| {
                reads += 1;
                b.fill(0);
                Some(())
            })
            .unwrap(),
        vec![0; QUARTER]
    );
    assert_eq!(reads, 1, "partially overwritten bitmap must be reloaded");
}

#[test]
fn repeated_page_text_reduces_reads_without_changing_bitmap_bytes() {
    let mut cache = BitmapCache::new();
    let text = "the reader turns the page and reads another line. ".repeat(20);
    let mut reads = 0;
    for ch in text.bytes() {
        // A synthetic 16x24 bitmap: the complete working set fits in 2KB.
        let expected = [ch; 48];
        let bytes = cache
            .get_or_load(1, u32::from(ch) * 48, 48, |b| {
                reads += 1;
                b.copy_from_slice(&expected);
                Some(())
            })
            .unwrap();
        assert_eq!(bytes, expected);
    }
    assert!(
        reads < text.len() / 10,
        "{reads} reads for {} glyphs",
        text.len()
    );
}
