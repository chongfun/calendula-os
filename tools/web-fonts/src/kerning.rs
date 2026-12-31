//! Pair kerning, by the rules of `kerning_entries` in
//! `tools/fontgen_common.py`: the `kern` table first, then the pair lookups of
//! the GPOS `kern` feature over it.

use std::collections::BTreeMap;

use skrifa::{
    raw::{types::Tag, TableProvider},
    FontRef, MetadataProvider,
};

/// Printable ASCII and the marks that sit against letters.
const CODEPOINTS: [(u16, u16); 4] = [
    (0x20, 0x7E),
    (0x2013, 0x2014),
    (0x2018, 0x2019),
    (0x201C, 0x201D),
];
const ELLIPSIS: u16 = 0x2026;
/// Half a pixel, in sixteenths. Less than that cannot be seen.
const MIN_ADJUST: i32 = 8;
const MAX_PAIRS: usize = 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pair {
    pub left: u16,
    pub right: u16,
    /// In sixteenths of a pixel.
    pub adjust: i16,
}

/// Adjustments in font units, by glyph.
type Adjustments = BTreeMap<(u16, u16), i16>;
/// The codepoints that kern, by the glyph that draws them.
type Glyphs = BTreeMap<u16, Vec<u16>>;

/// The kerning of one font file, before it is scaled to a size.
pub struct Kerning {
    glyphs: Glyphs,
    adjustments: Adjustments,
    units_per_em: i32,
}

impl Kerning {
    pub fn new(font: &FontRef) -> Self {
        let mut glyphs = Glyphs::new();
        let charmap = font.charmap();
        let codepoints = CODEPOINTS
            .iter()
            .flat_map(|&(first, last)| first..=last)
            .chain([ELLIPSIS]);
        for codepoint in codepoints {
            let glyph = charmap.map(u32::from(codepoint));
            if let Some(glyph) = glyph.and_then(|id| u16::try_from(id.to_u32()).ok()) {
                glyphs.entry(glyph).or_default().push(codepoint);
            }
        }
        let table = |tag: &[u8; 4]| {
            let data = font.data_for_tag(Tag::new(tag));
            Table(data.map_or(&[][..], |data| data.as_bytes()))
        };
        let mut adjustments = Adjustments::new();
        // A table that ends early keeps the pairs read so far.
        let _ = read_kern(table(b"kern"), &glyphs, &mut adjustments);
        let _ = read_gpos(table(b"GPOS"), &glyphs, &mut adjustments);
        Self {
            glyphs,
            adjustments,
            units_per_em: i32::from(table(b"head").u16(18).unwrap_or(0)).max(1),
        }
    }

    /// The pairs at `px`, sorted by codepoint. When there are too many, the
    /// largest adjustments stay.
    pub fn pairs(&self, px: u8) -> Vec<Pair> {
        let mut pairs = Vec::new();
        for ((left, right), &value) in &self.adjustments {
            let scaled = i32::from(value) * i32::from(px) * 16;
            let adjust = (f64::from(scaled) / f64::from(self.units_per_em)).round_ties_even();
            let adjust = adjust.clamp(f64::from(i16::MIN), f64::from(i16::MAX)) as i16;
            if i32::from(adjust).abs() < MIN_ADJUST {
                continue;
            }
            for &left in &self.glyphs[left] {
                for &right in &self.glyphs[right] {
                    pairs.push(Pair {
                        left,
                        right,
                        adjust,
                    });
                }
            }
        }
        pairs.sort_by_key(|pair| (-i32::from(pair.adjust).abs(), pair.left, pair.right));
        pairs.truncate(MAX_PAIRS);
        pairs.sort();
        pairs
    }
}

/// Font data from some offset on. Reads past the end give `None`.
#[derive(Clone, Copy)]
struct Table<'a>(&'a [u8]);

impl<'a> Table<'a> {
    fn u16(self, at: usize) -> Option<u16> {
        let bytes = self.0.get(at..at.checked_add(2)?)?;
        Some(u16::from_be_bytes([bytes[0], bytes[1]]))
    }

    fn size(self, at: usize) -> Option<usize> {
        self.u16(at).map(usize::from)
    }

    fn i16(self, at: usize) -> Option<i16> {
        self.u16(at).map(|value| value as i16)
    }

    fn from(self, at: usize) -> Option<Self> {
        self.0.get(at..).map(Table)
    }

    /// The table that the 16-bit offset at `at` points to.
    fn follow(self, at: usize) -> Option<Self> {
        self.from(self.size(at)?)
    }
}

fn read_kern(kern: Table, glyphs: &Glyphs, out: &mut Adjustments) -> Option<()> {
    if kern.u16(0)? != 0 {
        return None;
    }
    let mut table = kern.from(4)?;
    for _ in 0..kern.u16(2)? {
        let length = table.size(2)?;
        if length < 6 {
            return None;
        }
        let subtable = Table(table.0.get(..length)?);
        table = table.from(length)?;
        let coverage = subtable.u16(4)?;
        // Format 0, horizontal.
        if coverage >> 8 == 0 && coverage & 1 == 1 {
            for pair in 0..subtable.size(6)? {
                let at = 14 + pair * 6;
                let key = (subtable.u16(at)?, subtable.u16(at + 2)?);
                insert(glyphs, out, key, subtable.i16(at + 4)?);
            }
        }
    }
    Some(())
}

fn insert(glyphs: &Glyphs, out: &mut Adjustments, key: (u16, u16), value: i16) {
    if value != 0 && glyphs.contains_key(&key.0) && glyphs.contains_key(&key.1) {
        out.insert(key, value);
    }
}

fn read_gpos(gpos: Table, glyphs: &Glyphs, out: &mut Adjustments) -> Option<()> {
    const MAX_FEATURE_INDEX_VISITS: usize = 65_536;
    let features = gpos.follow(6)?;
    let lookups = gpos.follow(8)?;
    let lookup_count = lookups.size(0)?;
    if lookup_count == 0 {
        return Some(());
    }
    let mut seen_features = std::collections::BTreeSet::new();
    let mut wanted = std::collections::BTreeSet::new();
    let mut visits = 0usize;
    'features: for i in 0..features.size(0)? {
        let record = 2 + i * 6;
        if features.0.get(record..record + 4)? == b"kern" {
            let offset = features.size(record + 4)?;
            if !seen_features.insert(offset) {
                continue;
            }
            let feature = features.from(offset)?;
            for j in 0..feature.size(2)? {
                if visits >= MAX_FEATURE_INDEX_VISITS {
                    return None;
                }
                visits += 1;
                let index = feature.size(4 + j * 2)?;
                if index < lookup_count {
                    wanted.insert(index);
                    if wanted.len() == lookup_count {
                        break 'features;
                    }
                }
            }
        }
    }
    const MAX_PAIR_WORK: usize = 2_000_000;
    let mut work = MAX_PAIR_WORK;
    for index in wanted {
        let lookup = lookups.follow(2 + index * 2)?;
        let kind = lookup.u16(0)?;
        let mut seen_subtables = std::collections::BTreeSet::new();
        for i in 0..lookup.size(4)? {
            if work == 0 {
                return None;
            }
            work -= 1;
            let offset = lookup.size(6 + i * 2)?;
            if !seen_subtables.insert(offset) {
                continue;
            }
            let subtable = lookup.from(offset)?;
            match kind {
                2 => {
                    let _ = read_pairs(subtable, glyphs, out, &mut work);
                }
                // An extension record around a pair subtable.
                9 if subtable.u16(0)? == 1 && subtable.u16(2)? == 2 => {
                    let far = subtable.size(4)? << 16 | subtable.size(6)?;
                    let _ = read_pairs(subtable.from(far)?, glyphs, out, &mut work);
                }
                _ => {}
            }
        }
    }
    Some(())
}

/// The bytes of a value record, and where in it the advance change is.
fn value_record(format: u16) -> (usize, Option<usize>) {
    let bytes = |format: u16| (format & 0xFF).count_ones() as usize * 2;
    let advance = (format & 4 != 0).then(|| bytes(format & 3));
    (bytes(format), advance)
}

fn read_pairs(
    table: Table,
    glyphs: &Glyphs,
    out: &mut Adjustments,
    work: &mut usize,
) -> Option<()> {
    let coverage = table.follow(2)?;
    let (first_len, advance) = value_record(table.u16(4)?);
    let (second_len, _) = value_record(table.u16(6)?);
    let Some(advance) = advance else {
        return Some(());
    };
    match table.u16(0)? {
        1 => {
            for &first in glyphs.keys() {
                let Some(index) = coverage_index(coverage, first) else {
                    continue;
                };
                if index >= table.size(8)? {
                    continue;
                }
                let set = table.follow(10 + index * 2)?;
                for i in 0..set.size(0)? {
                    if *work == 0 {
                        return None;
                    }
                    *work -= 1;
                    let at = 2 + i * (2 + first_len + second_len);
                    let value = set.i16(at + 2 + advance)?;
                    insert(glyphs, out, (first, set.u16(at)?), value);
                }
            }
        }
        2 => {
            let (classes1, classes2) = (table.follow(8)?, table.follow(10)?);
            let (count1, count2) = (table.size(12)?, table.size(14)?);
            // Resolve second-glyph classes once per subtable instead of per first glyph.
            // The tool leaves a second glyph with no class alone.
            let second_classes: Vec<(u16, usize)> = glyphs
                .keys()
                .filter_map(|&second| Some((second, class_of(classes2, second)?)))
                .filter(|&(_, class2)| class2 < count2)
                .collect();
            for &first in glyphs.keys() {
                if coverage_index(coverage, first).is_none() {
                    continue;
                }
                let class1 = class_of(classes1, first).unwrap_or(0);
                if class1 >= count1 {
                    continue;
                }
                for &(second, class2) in &second_classes {
                    if *work == 0 {
                        return None;
                    }
                    *work -= 1;
                    let cell = class1
                        .checked_mul(count2)?
                        .checked_add(class2)?
                        .checked_mul(first_len + second_len)?;
                    let value = table.i16(16usize.checked_add(cell)?.checked_add(advance)?)?;
                    insert(glyphs, out, (first, second), value);
                }
            }
        }
        _ => {}
    }
    Some(())
}

fn coverage_index(coverage: Table, glyph: u16) -> Option<usize> {
    let format = coverage.u16(0)?;
    let count = coverage.size(2)?;
    if format == 1 {
        return (0..count).find(|i| coverage.u16(4 + i * 2) == Some(glyph));
    }
    if format != 2 {
        return None;
    }
    let mut before: usize = 0;
    for i in 0..count {
        let (first, last) = (coverage.u16(4 + i * 6)?, coverage.u16(6 + i * 6)?);
        if (first..=last).contains(&glyph) {
            return before.checked_add(usize::from(glyph - first));
        }
        before = before.checked_add(usize::from(last.checked_sub(first)?) + 1)?;
    }
    None
}

/// The class the table gives a glyph, or `None` when it does not name it.
fn class_of(classes: Table, glyph: u16) -> Option<usize> {
    let format = classes.u16(0)?;
    if format == 1 {
        let index = usize::from(glyph.checked_sub(classes.u16(2)?)?);
        return (index < classes.size(4)?)
            .then(|| classes.size(6 + index * 2))
            .flatten();
    }
    if format != 2 {
        return None;
    }
    (0..classes.size(2)?).find_map(|i| {
        let at = 4 + i * 6;
        (classes.u16(at)?..=classes.u16(at + 2)?)
            .contains(&glyph)
            .then(|| classes.size(at + 4))
            .flatten()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn corrupt_kern_and_gpos_tables_do_not_spin_or_overflow() {
        let mut glyphs = Glyphs::new();
        glyphs.insert(1, vec![b'A' as u16]);
        glyphs.insert(2, vec![b'V' as u16]);
        let mut out = Adjustments::new();

        // Format 0 kern table with 100 subtables claiming length 0.
        let kern_bytes = [0, 0, 0, 100, 0, 0, 0, 0, 0, 0];
        assert_eq!(read_kern(Table(&kern_bytes), &glyphs, &mut out), None);
        assert!(out.is_empty());

        // Unknown coverage/class format 3 must return None.
        let bad_fmt = [0, 3, 0, 1, 0, 1, 0, 2, 0, 0];
        assert_eq!(coverage_index(Table(&bad_fmt), 1), None);
        assert_eq!(class_of(Table(&bad_fmt), 1), None);

        // Format 2 PairPos whose (class1 * count2 + class2) * record_len overflows u32.
        let mut pos = Vec::new();
        pos.extend_from_slice(&2u16.to_be_bytes()); // format 2
        pos.extend_from_slice(&16u16.to_be_bytes()); // coverage offset
        pos.extend_from_slice(&0x00FFu16.to_be_bytes()); // valueFormat1 (16 bytes)
        pos.extend_from_slice(&0x00FFu16.to_be_bytes()); // valueFormat2 (16 bytes)
        pos.extend_from_slice(&24u16.to_be_bytes()); // classDef1 offset
        pos.extend_from_slice(&32u16.to_be_bytes()); // classDef2 offset
        pos.extend_from_slice(&0xFFFFu16.to_be_bytes()); // count1
        pos.extend_from_slice(&0xFFFFu16.to_be_bytes()); // count2
                                                         // coverage at 16: format 1, glyph 1
        pos.extend_from_slice(&[0, 1, 0, 1, 0, 1, 0, 0]);
        // classDef1 at 24: format 1, start=1, count=1, class=0xFFFE
        pos.extend_from_slice(&[0, 1, 0, 1, 0, 1, 0xFF, 0xFE]);
        // classDef2 at 32: format 1, start=2, count=1, class=0xFFFE
        pos.extend_from_slice(&[0, 1, 0, 2, 0, 1, 0xFF, 0xFE]);
        let mut work = 100;
        assert_eq!(read_pairs(Table(&pos), &glyphs, &mut out, &mut work), None);
        assert!(out.is_empty());
    }

    #[test]
    fn gpos_pair_work_budget_stops_repeated_scans() {
        let mut glyphs = Glyphs::new();
        glyphs.insert(1, vec![b'A' as u16]);
        glyphs.insert(2, vec![b'V' as u16]);
        let mut out = Adjustments::new();

        // Format 1 PairPos with a PairSet claiming 1000 pairs and a budget of 4.
        let mut pos = Vec::new();
        pos.extend_from_slice(&1u16.to_be_bytes()); // format 1
        pos.extend_from_slice(&12u16.to_be_bytes()); // coverage offset
        pos.extend_from_slice(&0x0004u16.to_be_bytes()); // valueFormat1 (xAdvance)
        pos.extend_from_slice(&0u16.to_be_bytes()); // valueFormat2
        pos.extend_from_slice(&1u16.to_be_bytes()); // pairSetCount
        pos.extend_from_slice(&18u16.to_be_bytes()); // pairSetOffset
                                                     // coverage at 12: format 1, glyph 1
        pos.extend_from_slice(&[0, 1, 0, 1, 0, 1]);
        // pairSet at 18: 1000 records of (second=99, xAdvance=0)
        pos.extend_from_slice(&1000u16.to_be_bytes());
        for _ in 0..1000 {
            pos.extend_from_slice(&[0, 99, 0, 0]);
        }
        let mut work = 4;
        assert_eq!(read_pairs(Table(&pos), &glyphs, &mut out, &mut work), None);
        assert_eq!(work, 0);
        assert!(out.is_empty());
    }

    #[test]
    fn kern_subtable_cannot_read_past_declared_length() {
        let mut glyphs = Glyphs::new();
        glyphs.insert(1, vec![b'A' as u16]);
        glyphs.insert(2, vec![b'V' as u16]);
        let mut out = Adjustments::new();

        // Format-0 subtable declaring length=8 and nPairs=65535 with plenty of trailing padding.
        let mut kern = vec![0, 0, 0, 1]; // version 0, 1 subtable
        kern.extend_from_slice(&0u16.to_be_bytes()); // subtable version
        kern.extend_from_slice(&8u16.to_be_bytes()); // declared length = 8
        kern.extend_from_slice(&0x0001u16.to_be_bytes()); // format 0, horizontal
        kern.extend_from_slice(&0xFFFFu16.to_be_bytes()); // nPairs = 65535
        kern.extend(std::iter::repeat_n(0u8, 128));
        assert_eq!(read_kern(Table(&kern), &glyphs, &mut out), None);
        assert!(out.is_empty());
    }

    #[test]
    fn gpos_repeated_feature_offsets_are_deduplicated() {
        let mut glyphs = Glyphs::new();
        glyphs.insert(1, vec![b'A' as u16]);
        glyphs.insert(2, vec![b'V' as u16]);
        let mut out = Adjustments::new();

        // Minimal GPOS header (10 bytes): featureList at 10, lookupList after featureList.
        let repeats: u16 = 2000;
        let feature_list_len = 2 + usize::from(repeats) * 6;
        let lookup_list_at = 10 + feature_list_len;
        let mut gpos = Vec::new();
        gpos.extend_from_slice(&0x0001_0000u32.to_be_bytes()); // version 1.0
        gpos.extend_from_slice(&0u16.to_be_bytes()); // scriptList
        gpos.extend_from_slice(&10u16.to_be_bytes()); // featureList offset
        gpos.extend_from_slice(&(lookup_list_at as u16).to_be_bytes()); // lookupList offset
        gpos.extend_from_slice(&repeats.to_be_bytes());
        for _ in 0..repeats {
            // Each record points back to offset 2 in FeatureList ("rn" = 0x726e lookupCount).
            gpos.extend_from_slice(b"kern\x00\x02");
        }
        // LookupList with 1 empty lookup (count = 1, offset = 0xFFFF -> out of bounds).
        gpos.extend_from_slice(&1u16.to_be_bytes());
        gpos.extend_from_slice(&0xFFFFu16.to_be_bytes());
        // Calling read_gpos must deduplicate offset 2 and return promptly.
        let _ = read_gpos(Table(&gpos), &glyphs, &mut out);
        assert!(out.is_empty());
    }
}
