//! Pair kerning, by the rules of `kerning_entries` in
//! `tools/fontgen_common.py`: the `kern` table first, then the pair lookups of
//! the GPOS `kern` feature over it.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    vec::Vec,
};
use core::cmp::Ordering;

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
/// The most table entries to look at. Merriweather takes about 20,000, and a
/// damaged file can name billions.
const MAX_READS: u32 = 1_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pair {
    pub left: u16,
    pub right: u16,
    /// In sixteenths of a pixel.
    pub adjust: i16,
}

/// The codepoints that kern, by the glyph that draws them.
type Glyphs = BTreeMap<u16, Vec<u16>>;

/// The kerning of one font file, before it is scaled to a size.
pub struct Kerning {
    glyphs: Glyphs,
    /// In font units, by glyph.
    adjustments: BTreeMap<(u16, u16), i16>,
    units_per_em: i32,
}

impl Kerning {
    pub(crate) fn new(font: &FontRef) -> Self {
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
        let mut found = Found {
            glyphs: &glyphs,
            adjustments: BTreeMap::new(),
            reads_left: MAX_READS,
        };
        // A table that ends early keeps the pairs read so far.
        let _ = found.read_kern(table(b"kern"));
        let _ = found.read_gpos(table(b"GPOS"));
        Self {
            adjustments: found.adjustments,
            glyphs,
            units_per_em: i32::from(table(b"head").u16(18).unwrap_or(0)).max(1),
        }
    }

    /// The pairs at `px`, sorted by codepoint. When there are too many, the
    /// largest adjustments stay.
    pub fn pairs(&self, px: u8) -> Vec<Pair> {
        let mut pairs = Vec::new();
        for ((left, right), &value) in &self.adjustments {
            let scaled = i32::from(value) * i32::from(px) * 16;
            let adjust = divide(scaled, self.units_per_em);
            if adjust.abs() < MIN_ADJUST {
                continue;
            }
            for &left in &self.glyphs[left] {
                for &right in &self.glyphs[right] {
                    pairs.push((adjust, left, right));
                }
            }
        }
        pairs.sort_by_key(|&(adjust, left, right)| (-adjust.abs(), left, right));
        pairs.truncate(MAX_PAIRS);
        // Held to what a pair can store only now, so that the largest stay.
        let limit = i32::from(i16::MAX);
        let pairs = pairs.into_iter().map(|(adjust, left, right)| Pair {
            left,
            right,
            adjust: adjust.clamp(-limit, limit) as i16,
        });
        let mut pairs = pairs.collect::<Vec<_>>();
        pairs.sort();
        pairs
    }
}

/// Divides by a positive number and rounds as Python's `round` does. Halves go
/// to the even side.
fn divide(value: i32, by: i32) -> i32 {
    let (below, rest) = (value.div_euclid(by), value.rem_euclid(by));
    let up = match (rest * 2).cmp(&by) {
        Ordering::Less => false,
        Ordering::Equal => below % 2 != 0,
        Ordering::Greater => true,
    };
    below + i32::from(up)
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

/// The pairs read so far between glyphs that matter.
struct Found<'a> {
    glyphs: &'a Glyphs,
    adjustments: BTreeMap<(u16, u16), i16>,
    reads_left: u32,
}

impl Found<'_> {
    /// `None` once the file has taken its share of time.
    fn spend(&mut self) -> Option<()> {
        self.reads_left = self.reads_left.checked_sub(1)?;
        Some(())
    }

    /// A later table's value replaces an earlier one's.
    fn insert(&mut self, left: u16, right: u16, value: i16) {
        if value != 0 && self.glyphs.contains_key(&left) && self.glyphs.contains_key(&right) {
            self.adjustments.insert((left, right), value);
        }
    }

    fn read_kern(&mut self, kern: Table) -> Option<()> {
        if kern.u16(0)? != 0 {
            return None;
        }
        let mut table = kern.from(4)?;
        for _ in 0..kern.u16(2)? {
            self.spend()?;
            let coverage = table.u16(4)?;
            // Format 0, horizontal.
            if coverage >> 8 == 0 && coverage & 1 == 1 {
                for pair in 0..table.size(6)? {
                    self.spend()?;
                    let at = 14 + pair * 6;
                    self.insert(table.u16(at)?, table.u16(at + 2)?, table.i16(at + 4)?);
                }
            }
            table = table.from(table.size(2)?)?;
        }
        Some(())
    }

    fn read_gpos(&mut self, gpos: Table) -> Option<()> {
        let features = gpos.follow(6)?;
        let lookups = gpos.follow(8)?;
        let mut wanted = BTreeSet::new();
        for i in 0..features.size(0)? {
            let record = 2 + i * 6;
            if features.0.get(record..record + 4)? == b"kern" {
                let feature = features.follow(record + 4)?;
                for j in 0..feature.size(2)? {
                    self.spend()?;
                    wanted.insert(feature.size(4 + j * 2)?);
                }
            }
        }
        for index in wanted {
            if index >= lookups.size(0)? {
                continue;
            }
            let lookup = lookups.follow(2 + index * 2)?;
            let kind = lookup.u16(0)?;
            for i in 0..lookup.size(4)? {
                self.spend()?;
                let subtable = lookup.follow(6 + i * 2)?;
                match kind {
                    2 => {
                        let _ = self.read_pairs(subtable);
                    }
                    // An extension record around a pair subtable.
                    9 if subtable.u16(0)? == 1 && subtable.u16(2)? == 2 => {
                        let far = subtable.size(4)? << 16 | subtable.size(6)?;
                        let _ = self.read_pairs(subtable.from(far)?);
                    }
                    _ => {}
                }
            }
        }
        Some(())
    }

    fn read_pairs(&mut self, table: Table) -> Option<()> {
        let coverage = table.follow(2)?;
        let (first_len, advance) = value_record(table.u16(4)?);
        let (second_len, _) = value_record(table.u16(6)?);
        let Some(advance) = advance else {
            return Some(());
        };
        let glyphs = self.glyphs;
        let mut firsts = Vec::new();
        for &glyph in glyphs.keys() {
            self.spend()?;
            if let Some(index) = coverage_index(coverage, glyph) {
                firsts.push((glyph, index));
            }
        }
        match table.u16(0)? {
            1 => {
                for (first, index) in firsts {
                    if index >= table.size(8)? {
                        continue;
                    }
                    let set = table.follow(10 + index * 2)?;
                    for i in 0..set.size(0)? {
                        self.spend()?;
                        let at = 2 + i * (2 + first_len + second_len);
                        self.insert(first, set.u16(at)?, set.i16(at + 2 + advance)?);
                    }
                }
            }
            2 => {
                let (classes1, classes2) = (table.follow(8)?, table.follow(10)?);
                let (count1, count2) = (table.size(12)?, table.size(14)?);
                // The tool leaves a second glyph with no class alone.
                let mut seconds = Vec::new();
                for &glyph in glyphs.keys() {
                    self.spend()?;
                    match class_of(classes2, glyph) {
                        Some(class) if class < count2 => seconds.push((glyph, class)),
                        _ => {}
                    }
                }
                for (first, _) in firsts {
                    self.spend()?;
                    let class = class_of(classes1, first).unwrap_or(0);
                    if class >= count1 {
                        continue;
                    }
                    for &(second, class2) in &seconds {
                        self.spend()?;
                        let cell = (class * count2).checked_add(class2)?;
                        let at = cell.checked_mul(first_len + second_len)?;
                        let value = table.from(at)?.i16(16 + advance)?;
                        self.insert(first, second, value);
                    }
                }
            }
            _ => {}
        }
        Some(())
    }
}

/// The bytes of a value record, and where in it the advance change is.
fn value_record(format: u16) -> (usize, Option<usize>) {
    let bytes = |format: u16| (format & 0xFF).count_ones() as usize * 2;
    let advance = (format & 4 != 0).then(|| bytes(format & 3));
    (bytes(format), advance)
}

/// Searches `count` sorted records of `len` bytes from `at` for the one whose
/// glyphs, from its first field to its last, hold `glyph`.
fn find(
    table: Table,
    at: usize,
    count: usize,
    (len, last): (usize, usize),
    glyph: u16,
) -> Option<usize> {
    let (mut low, mut high) = (0, count);
    while low < high {
        let middle = (low + high) / 2;
        let record = at + middle * len;
        if glyph < table.u16(record)? {
            high = middle;
        } else if glyph > table.u16(record + last)? {
            low = middle + 1;
        } else {
            return Some(record);
        }
    }
    None
}

fn coverage_index(coverage: Table, glyph: u16) -> Option<usize> {
    let count = coverage.size(2)?;
    if coverage.u16(0)? == 1 {
        return Some((find(coverage, 4, count, (2, 0), glyph)? - 4) / 2);
    }
    let range = find(coverage, 4, count, (6, 2), glyph)?;
    Some(coverage.size(range + 4)? + usize::from(glyph - coverage.u16(range)?))
}

/// The class the table gives a glyph, or `None` when it does not name it.
fn class_of(classes: Table, glyph: u16) -> Option<usize> {
    if classes.u16(0)? == 1 {
        let index = usize::from(glyph.checked_sub(classes.u16(2)?)?);
        return (index < classes.size(4)?)
            .then(|| classes.size(6 + index * 2))
            .flatten();
    }
    let range = find(classes, 4, classes.size(2)?, (6, 2), glyph)?;
    classes.size(range + 4)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A `kern` table with one subtable of `pairs` pairs, which says it is
    /// `len` bytes long. The header claims 65,535 subtables.
    fn kern(len: u16, pairs: &[(u16, u16, i16)]) -> Vec<u8> {
        let mut table = Vec::new();
        for field in [0, u16::MAX, 0, len, 1, pairs.len() as u16, 0, 0, 0] {
            table.extend(field.to_be_bytes());
        }
        for &(left, right, value) in pairs {
            table.extend(left.to_be_bytes());
            table.extend(right.to_be_bytes());
            table.extend(value.to_be_bytes());
        }
        table
    }

    fn read(
        table: &[u8],
        read: fn(&mut Found<'_>, Table) -> Option<()>,
    ) -> (Option<()>, BTreeMap<(u16, u16), i16>, u32) {
        let glyphs = (1..=100).map(|glyph| (glyph, Vec::from([glyph])));
        let glyphs = glyphs.collect::<Glyphs>();
        let mut found = Found {
            glyphs: &glyphs,
            adjustments: BTreeMap::new(),
            reads_left: MAX_READS,
        };
        let end = read(&mut found, Table(table));
        (end, found.adjustments, found.reads_left)
    }

    /// 16 pixels to 2,048 units turns 8 units into a sixteenth of a pixel.
    #[test]
    fn halves_round_to_even_as_in_the_tool() {
        let sizes = [
            (52, None),
            (60, Some(8)),
            (68, Some(8)),
            (131, Some(16)),
            (132, Some(16)),
            (133, Some(17)),
            (140, Some(18)),
        ];
        for (units, want) in sizes {
            for sign in [1, -1] {
                let kerning = Kerning {
                    glyphs: Glyphs::from([(1, Vec::from([0x41]))]),
                    adjustments: BTreeMap::from([((1, 1), units * sign)]),
                    units_per_em: 2048,
                };
                let got = kerning.pairs(16).first().map(|pair| pair.adjust);
                assert_eq!(got, want.map(|adjust: i16| adjust * sign), "{units}");
            }
        }
    }

    /// At 16 units and 255 pixels, both values are past what a pair can hold.
    #[test]
    fn the_largest_adjustment_stays_when_it_is_past_the_limit() {
        let letters = 0x41..=0x61;
        let pairs = letters.clone().flat_map(|left| {
            let rights = letters.clone();
            rights.map(move |right| ((left, right), -129))
        });
        let mut adjustments = pairs.collect::<BTreeMap<_, _>>();
        assert!(adjustments.len() > MAX_PAIRS);
        adjustments.insert((0x61, 0x61), -256);
        let kerning = Kerning {
            glyphs: letters
                .map(|letter| (letter, Vec::from([letter])))
                .collect(),
            adjustments,
            units_per_em: 16,
        };
        let pairs = kerning.pairs(255);
        assert_eq!(pairs.len(), MAX_PAIRS);
        let strongest = Pair {
            left: 0x61,
            right: 0x61,
            adjust: -i16::MAX,
        };
        assert_eq!(pairs.last(), Some(&strongest));
    }

    #[test]
    fn a_kern_table_gives_the_pairs_that_matter() {
        let pairs = [(1, 2, -90), (1, 300, -50), (2, 1, 0)];
        let (_, found, _) = read(&kern(32, &pairs), |found, table| found.read_kern(table));
        assert_eq!(found, BTreeMap::from([((1, 2), -90)]));
    }

    /// A length of zero makes each subtable the next one.
    #[test]
    fn a_kern_table_that_repeats_itself_runs_out() {
        let (end, found, left) = read(&kern(0, &[(1, 2, -90); 100]), |found, table| {
            found.read_kern(table)
        });
        assert_eq!((end, left), (None, 0));
        assert_eq!(found, BTreeMap::from([((1, 2), -90)]));
    }

    /// One lookup that names the same pair table 20,000 times. No letter is in
    /// that table, so looking the letters up is all the work there is.
    #[test]
    fn a_lookup_that_repeats_a_table_runs_out() {
        const TIMES: u16 = 20_000;
        let lookup = [2, 0, TIMES];
        let offsets = alloc::vec![6 + 2 * TIMES; usize::from(TIMES)];
        // Format 1, its letter list 10 bytes on, an advance change, no pairs.
        let pairs = [1, 10, 4, 0, 0, 1, 1, 500];
        // The features at 10, with one that uses lookup 0, and the lookups.
        let start = [1, 0, 0, 10, 24];
        let features = [1, 0x6B65, 0x726E, 8, 0, 1, 0];
        let fields = start.into_iter().chain(features).chain([1, 4]);
        let fields = fields.chain(lookup).chain(offsets).chain(pairs);
        let table = fields.flat_map(u16::to_be_bytes).collect::<Vec<_>>();
        let (end, found, left) = read(&table, |found, table| found.read_gpos(table));
        assert_eq!((end, left, found.len()), (None, 0, 0));
    }
}
