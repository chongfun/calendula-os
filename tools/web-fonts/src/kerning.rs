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
        let coverage = table.u16(4)?;
        // Format 0, horizontal.
        let is_format0_horiz = coverage >> 8 == 0 && coverage & 1 == 1;
        if is_format0_horiz {
            let pairs = table.size(6)?;
            let full = 14 + pairs * 6;
            // A format 0 subtable with 10,921 or more pairs overflows its 16-bit
            // length field (either wrapping modulo 65,536 or clamping to 0xFFFF).
            // Check this before `length < 6` because wrapped lengths can be < 6.
            let subtable_len = if full > usize::from(u16::MAX)
                && ((full & 0xFFFF) == length || length == usize::from(u16::MAX))
                && table.0.len() >= full
            {
                full
            } else {
                if length < 6 {
                    return None;
                }
                length
            };
            let subtable = Table(table.0.get(..subtable_len)?);
            table = table.from(subtable_len)?;
            if pairs > 0 && subtable.0.len() < full {
                return None;
            }
            for pair in 0..pairs {
                let at = 14 + pair * 6;
                let key = (subtable.u16(at)?, subtable.u16(at + 2)?);
                insert(glyphs, out, key, subtable.i16(at + 4)?);
            }
        } else {
            if length < 6 {
                return None;
            }
            let _subtable = Table(table.0.get(..length)?);
            table = table.from(length)?;
        }
    }
    Some(())
}

fn insert(glyphs: &Glyphs, out: &mut Adjustments, key: (u16, u16), value: i16) {
    if value != 0 && glyphs.contains_key(&key.0) && glyphs.contains_key(&key.1) {
        out.insert(key, value);
    }
}

const MAX_PAIR_WORK: usize = 2_000_000;
const MAX_SCAN_WORK: usize = 2_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct BudgetExhausted;

struct GposBudget {
    pairs: usize,
    scans: usize,
}

impl Default for GposBudget {
    fn default() -> Self {
        Self {
            pairs: MAX_PAIR_WORK,
            scans: MAX_SCAN_WORK,
        }
    }
}

impl GposBudget {
    fn charge_pair(&mut self) -> Result<(), BudgetExhausted> {
        self.pairs = self.pairs.checked_sub(1).ok_or(BudgetExhausted)?;
        Ok(())
    }

    fn charge_scan(&mut self) -> Result<(), BudgetExhausted> {
        self.scans = self.scans.checked_sub(1).ok_or(BudgetExhausted)?;
        Ok(())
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
    let mut budget = GposBudget::default();
    for index in wanted {
        if budget.charge_pair().is_err() {
            return None;
        }
        let lookup = lookups.follow(2 + index * 2)?;
        let kind = lookup.u16(0)?;
        let mut seen_subtables = std::collections::BTreeSet::new();
        for i in 0..lookup.size(4)? {
            if budget.charge_pair().is_err() {
                return None;
            }
            let offset = lookup.size(6 + i * 2)?;
            if !seen_subtables.insert(offset) {
                continue;
            }
            let subtable = lookup.from(offset)?;
            let result = match kind {
                2 => read_pairs(subtable, glyphs, out, &mut budget),
                // An extension record around a pair subtable.
                9 if subtable.u16(0)? == 1 && subtable.u16(2)? == 2 => {
                    let far = subtable.size(4)? << 16 | subtable.size(6)?;
                    read_pairs(subtable.from(far)?, glyphs, out, &mut budget)
                }
                _ => Ok(Some(())),
            };
            if result.is_err() {
                return None;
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
    budget: &mut GposBudget,
) -> Result<Option<()>, BudgetExhausted> {
    let Some(coverage) = table.follow(2) else {
        return Ok(None);
    };
    let (Some(vf1), Some(vf2), Some(format)) = (table.u16(4), table.u16(6), table.u16(0)) else {
        return Ok(None);
    };
    let (first_len, advance) = value_record(vf1);
    let (second_len, _) = value_record(vf2);
    let Some(advance) = advance else {
        return Ok(Some(()));
    };
    match format {
        1 => {
            let Some(pair_set_count) = table.size(8) else {
                return Ok(None);
            };
            let covered = read_coverage(coverage, glyphs, budget)?;
            for (first, index) in covered {
                if index >= pair_set_count {
                    continue;
                }
                let Some(set) = table.follow(10 + index * 2) else {
                    return Ok(None);
                };
                let Some(pair_count) = set.size(0) else {
                    return Ok(None);
                };
                for i in 0..pair_count {
                    budget.charge_pair()?;
                    let at = 2 + i * (2 + first_len + second_len);
                    let (Some(second), Some(value)) = (set.u16(at), set.i16(at + 2 + advance))
                    else {
                        return Ok(None);
                    };
                    insert(glyphs, out, (first, second), value);
                }
            }
        }
        2 => {
            let (Some(classes1), Some(classes2), Some(count1), Some(count2)) = (
                table.follow(8),
                table.follow(10),
                table.size(12),
                table.size(14),
            ) else {
                return Ok(None);
            };
            let covered = read_coverage(coverage, glyphs, budget)?;
            if covered.is_empty() {
                return Ok(Some(()));
            }
            let first_classes = read_classes(classes1, glyphs, budget)?;
            let second_class_map = read_classes(classes2, glyphs, budget)?;
            // Resolve second-glyph classes once per subtable instead of per first glyph.
            // The tool leaves a second glyph with no class alone.
            let second_classes: Vec<(u16, usize)> = second_class_map
                .into_iter()
                .filter(|&(_, class2)| class2 < count2)
                .collect();
            for (first, _) in covered {
                let class1 = first_classes.get(&first).copied().unwrap_or(0);
                if class1 >= count1 {
                    continue;
                }
                for &(second, class2) in &second_classes {
                    budget.charge_pair()?;
                    let Some(cell) = class1
                        .checked_mul(count2)
                        .and_then(|c| c.checked_add(class2))
                        .and_then(|c| c.checked_mul(first_len + second_len))
                        .and_then(|c| 16usize.checked_add(c))
                        .and_then(|c| c.checked_add(advance))
                    else {
                        return Ok(None);
                    };
                    let Some(value) = table.i16(cell) else {
                        return Ok(None);
                    };
                    insert(glyphs, out, (first, second), value);
                }
            }
        }
        _ => {}
    }
    Ok(Some(()))
}

fn read_coverage(
    coverage: Table,
    glyphs: &Glyphs,
    budget: &mut GposBudget,
) -> Result<BTreeMap<u16, usize>, BudgetExhausted> {
    let mut out = BTreeMap::new();
    if glyphs.is_empty() {
        return Ok(out);
    }
    let (Some(format), Some(count)) = (coverage.u16(0), coverage.size(2)) else {
        return Ok(out);
    };
    if format == 1 {
        for i in 0..count {
            budget.charge_scan()?;
            let Some(glyph) = coverage.u16(4 + i * 2) else {
                break;
            };
            if glyphs.contains_key(&glyph) {
                out.entry(glyph).or_insert(i);
                if out.len() == glyphs.len() {
                    break;
                }
            }
        }
        return Ok(out);
    }
    if format != 2 {
        return Ok(out);
    }
    let mut unmatched: Vec<u16> = glyphs.keys().copied().collect();
    let mut before: usize = 0;
    for i in 0..count {
        budget.charge_scan()?;
        let (Some(first), Some(last)) = (coverage.u16(4 + i * 6), coverage.u16(6 + i * 6)) else {
            break;
        };
        let Some(span) = last.checked_sub(first) else {
            break;
        };
        let start = unmatched.partition_point(|&g| g < first);
        let end = unmatched.partition_point(|&g| g <= last);
        if start < end {
            for &glyph in &unmatched[start..end] {
                if let Some(index) = before.checked_add(usize::from(glyph - first)) {
                    out.insert(glyph, index);
                }
            }
            unmatched.drain(start..end);
            if unmatched.is_empty() {
                break;
            }
        }
        let Some(next) = before.checked_add(usize::from(span) + 1) else {
            break;
        };
        before = next;
    }
    Ok(out)
}

/// The classes the table gives the wanted glyphs. Glyphs not named are omitted.
fn read_classes(
    classes: Table,
    glyphs: &Glyphs,
    budget: &mut GposBudget,
) -> Result<BTreeMap<u16, usize>, BudgetExhausted> {
    let mut out = BTreeMap::new();
    if glyphs.is_empty() {
        return Ok(out);
    }
    let Some(format) = classes.u16(0) else {
        return Ok(out);
    };
    if format == 1 {
        let (Some(start_glyph), Some(count)) = (classes.u16(2), classes.size(4)) else {
            return Ok(out);
        };
        for &glyph in glyphs.keys() {
            budget.charge_scan()?;
            if let Some(index) = glyph.checked_sub(start_glyph).map(usize::from) {
                if index < count {
                    if let Some(class) = classes.size(6 + index * 2) {
                        out.insert(glyph, class);
                    }
                }
            }
        }
        return Ok(out);
    }
    if format != 2 {
        return Ok(out);
    }
    let Some(count) = classes.size(2) else {
        return Ok(out);
    };
    let mut unmatched: Vec<u16> = glyphs.keys().copied().collect();
    for i in 0..count {
        budget.charge_scan()?;
        let at = 4 + i * 6;
        let (Some(first), Some(last), Some(class)) =
            (classes.u16(at), classes.u16(at + 2), classes.size(at + 4))
        else {
            break;
        };
        if first > last {
            continue;
        }
        let start = unmatched.partition_point(|&g| g < first);
        let end = unmatched.partition_point(|&g| g <= last);
        if start < end {
            for &glyph in &unmatched[start..end] {
                out.insert(glyph, class);
            }
            unmatched.drain(start..end);
            if unmatched.is_empty() {
                break;
            }
        }
    }
    Ok(out)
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

        // Unknown coverage/class format 3 must return empty maps.
        let bad_fmt = [0, 3, 0, 1, 0, 1, 0, 2, 0, 0];
        let mut budget = GposBudget {
            pairs: 100,
            scans: 100,
        };
        assert_eq!(
            read_coverage(Table(&bad_fmt), &glyphs, &mut budget),
            Ok(BTreeMap::new())
        );
        assert_eq!(
            read_classes(Table(&bad_fmt), &glyphs, &mut budget),
            Ok(BTreeMap::new())
        );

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
        let mut budget = GposBudget {
            pairs: 100,
            scans: 100,
        };
        assert_eq!(
            read_pairs(Table(&pos), &glyphs, &mut out, &mut budget),
            Ok(None)
        );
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
        let mut budget = GposBudget {
            pairs: 4,
            scans: 100,
        };
        assert_eq!(
            read_pairs(Table(&pos), &glyphs, &mut out, &mut budget),
            Err(BudgetExhausted)
        );
        assert_eq!(budget.pairs, 0);
        assert!(out.is_empty());
    }

    #[test]
    fn gpos_coverage_and_class_scans_respect_scan_budget() {
        let mut glyphs = Glyphs::new();
        glyphs.insert(1, vec![b'A' as u16]);
        glyphs.insert(2, vec![b'V' as u16]);
        let mut out = Adjustments::new();

        // Format 1 coverage with 10 unmatched glyphs and scans=3.
        let mut cov1 = Vec::new();
        cov1.extend_from_slice(&1u16.to_be_bytes()); // format 1
        cov1.extend_from_slice(&10u16.to_be_bytes()); // glyphCount
        for g in 10u16..20 {
            cov1.extend_from_slice(&g.to_be_bytes());
        }
        let mut budget = GposBudget {
            pairs: 50,
            scans: 3,
        };
        assert_eq!(
            read_coverage(Table(&cov1), &glyphs, &mut budget),
            Err(BudgetExhausted)
        );
        assert_eq!(budget.scans, 0);
        assert_eq!(budget.pairs, 50);

        let mut pos1 = Vec::new();
        pos1.extend_from_slice(&1u16.to_be_bytes()); // format 1
        pos1.extend_from_slice(&12u16.to_be_bytes()); // coverage offset
        pos1.extend_from_slice(&0x0004u16.to_be_bytes()); // valueFormat1
        pos1.extend_from_slice(&0u16.to_be_bytes()); // valueFormat2
        pos1.extend_from_slice(&0u16.to_be_bytes()); // pairSetCount
        pos1.extend_from_slice(&0u16.to_be_bytes()); // unused offset
        pos1.extend_from_slice(&cov1);
        let mut budget = GposBudget {
            pairs: 50,
            scans: 3,
        };
        assert_eq!(
            read_pairs(Table(&pos1), &glyphs, &mut out, &mut budget),
            Err(BudgetExhausted)
        );
        assert_eq!(budget.scans, 0);
        assert_eq!(budget.pairs, 50);

        // Format 2 coverage with 10 unmatched ranges and scans=3.
        let mut cov2 = Vec::new();
        cov2.extend_from_slice(&2u16.to_be_bytes()); // format 2
        cov2.extend_from_slice(&10u16.to_be_bytes()); // rangeCount
        for i in 0u16..10 {
            let g = 10 + i * 2;
            cov2.extend_from_slice(&g.to_be_bytes()); // start
            cov2.extend_from_slice(&g.to_be_bytes()); // end
            cov2.extend_from_slice(&i.to_be_bytes()); // startCoverageIndex
        }
        let mut budget = GposBudget {
            pairs: 50,
            scans: 3,
        };
        assert_eq!(
            read_coverage(Table(&cov2), &glyphs, &mut budget),
            Err(BudgetExhausted)
        );
        assert_eq!(budget.scans, 0);
        assert_eq!(budget.pairs, 50);

        let mut pos1_cov2 = pos1[..12].to_vec();
        pos1_cov2.extend_from_slice(&cov2);
        let mut budget = GposBudget {
            pairs: 50,
            scans: 3,
        };
        assert_eq!(
            read_pairs(Table(&pos1_cov2), &glyphs, &mut out, &mut budget),
            Err(BudgetExhausted)
        );
        assert_eq!(budget.scans, 0);
        assert_eq!(budget.pairs, 50);

        // Format 2 ClassDef with 10 unmatched ranges and scans=3.
        let mut cls2 = Vec::new();
        cls2.extend_from_slice(&2u16.to_be_bytes()); // format 2
        cls2.extend_from_slice(&10u16.to_be_bytes()); // rangeCount
        for i in 0u16..10 {
            let g = 10 + i * 2;
            cls2.extend_from_slice(&g.to_be_bytes()); // start
            cls2.extend_from_slice(&g.to_be_bytes()); // end
            cls2.extend_from_slice(&1u16.to_be_bytes()); // class
        }
        let mut budget = GposBudget {
            pairs: 50,
            scans: 3,
        };
        assert_eq!(
            read_classes(Table(&cls2), &glyphs, &mut budget),
            Err(BudgetExhausted)
        );
        assert_eq!(budget.scans, 0);
        assert_eq!(budget.pairs, 50);

        // Format 2 PairPos: coverage matches glyph 1 (1 scan), then classDef1 exhausts remaining 3 scans.
        let mut pos2 = Vec::new();
        pos2.extend_from_slice(&2u16.to_be_bytes()); // format 2
        pos2.extend_from_slice(&16u16.to_be_bytes()); // coverage offset
        pos2.extend_from_slice(&0x0004u16.to_be_bytes()); // valueFormat1
        pos2.extend_from_slice(&0u16.to_be_bytes()); // valueFormat2
        pos2.extend_from_slice(&22u16.to_be_bytes()); // classDef1 offset
        pos2.extend_from_slice(&22u16.to_be_bytes()); // classDef2 offset
        pos2.extend_from_slice(&2u16.to_be_bytes()); // count1
        pos2.extend_from_slice(&2u16.to_be_bytes()); // count2
        pos2.extend_from_slice(&[0, 1, 0, 1, 0, 1]); // coverage at 16: format 1, glyph 1
        pos2.extend_from_slice(&cls2); // classDef at 22
        let mut budget = GposBudget {
            pairs: 50,
            scans: 4,
        };
        assert_eq!(
            read_pairs(Table(&pos2), &glyphs, &mut out, &mut budget),
            Err(BudgetExhausted)
        );
        assert_eq!(budget.scans, 0);
        assert_eq!(budget.pairs, 50);

        // Truncated format 1 coverage and format 2 ClassDef claiming 65,535 entries stop at first OOB read.
        let trunc_cov1 = [0, 1, 0xFF, 0xFF];
        let mut budget = GposBudget {
            pairs: 50,
            scans: 10,
        };
        assert_eq!(
            read_coverage(Table(&trunc_cov1), &glyphs, &mut budget),
            Ok(BTreeMap::new())
        );
        assert_eq!(budget.scans, 9);

        let trunc_cls2 = [0, 2, 0xFF, 0xFF];
        let mut budget = GposBudget {
            pairs: 50,
            scans: 10,
        };
        assert_eq!(
            read_classes(Table(&trunc_cls2), &glyphs, &mut budget),
            Ok(BTreeMap::new())
        );
        assert_eq!(budget.scans, 9);
    }

    #[test]
    fn kern_wrapped_format0_subtable_reads_all_pairs() {
        let mut glyphs = Glyphs::new();
        glyphs.insert(1, vec![b'A' as u16]);
        glyphs.insert(2, vec![b'V' as u16]);

        for (pairs, expected_len, adjust) in [(11_000usize, 478u16, -42i16), (10_921, 4, -15)] {
            assert_eq!((14 + pairs * 6) & 0xFFFF, usize::from(expected_len));
            let mut kern = vec![0, 0, 0, 1]; // version 0, 1 subtable
            kern.extend_from_slice(&0u16.to_be_bytes()); // subtable version
            kern.extend_from_slice(&expected_len.to_be_bytes()); // wrapped length
            kern.extend_from_slice(&0x0001u16.to_be_bytes()); // format 0, horizontal
            kern.extend_from_slice(&(pairs as u16).to_be_bytes()); // nPairs
            kern.extend_from_slice(&[0u8; 6]); // searchRange, entrySelector, rangeShift
            for _ in 0..(pairs - 1) {
                kern.extend_from_slice(&[0, 99, 0, 99, 0, 0]);
            }
            kern.extend_from_slice(&1u16.to_be_bytes());
            kern.extend_from_slice(&2u16.to_be_bytes());
            kern.extend_from_slice(&adjust.to_be_bytes());

            let mut out = Adjustments::new();
            assert_eq!(read_kern(Table(&kern), &glyphs, &mut out), Some(()));
            assert_eq!(out.get(&(1, 2)), Some(&adjust));
        }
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
