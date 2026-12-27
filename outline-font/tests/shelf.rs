//! What the shelf loads, keeps and drops.

use outline_font::{Files, FontFile, Refused, Shelf, Style, Tones, Workspace};

static TTF: &[u8] = include_bytes!("../fixtures/literata.ttf");
static OTF: &[u8] = include_bytes!("../fixtures/literata.otf");
static JUNK: &[u8] = &[7; 5000];

const PX: u8 = 22;

/// Files by their place, counting the reads of each.
struct Card {
    files: Vec<&'static [u8]>,
    reads: Vec<usize>,
    /// How much of a file can be read before the card gives up.
    readable: usize,
    /// How many times the work may go on.
    steps: usize,
}

impl Card {
    fn new(files: &[&'static [u8]]) -> Self {
        Self {
            files: files.to_vec(),
            reads: vec![0; files.len()],
            readable: usize::MAX,
            steps: usize::MAX,
        }
    }
}

impl Files for Card {
    fn size(&mut self, file: u64) -> Option<usize> {
        self.files.get(file as usize).map(|data| data.len())
    }

    fn read(&mut self, file: u64, take: &mut dyn FnMut(&[u8])) -> bool {
        self.reads[file as usize] += 1;
        let data = self.files[file as usize];
        let readable = data.len().min(self.readable);
        data[..readable].chunks(512).for_each(take);
        readable == data.len()
    }

    fn go_on(&mut self) -> bool {
        let go_on = self.steps > 0;
        self.steps = self.steps.saturating_sub(1);
        go_on
    }
}

fn style(file: u64) -> Style {
    Style { file, weight: 400 }
}

fn prepare(shelf: &mut Shelf, file: u64, text: &str, card: &mut Card) -> Result<(), Refused> {
    shelf.prepare(style(file), PX, text.chars(), card)
}

#[test]
fn a_letter_is_the_one_the_font_draws() {
    let mut card = Card::new(&[TTF]);
    let mut shelf = Shelf::new(1 << 20, Tones::WithGray);
    // The second page goes on from the first one's hints.
    prepare(&mut shelf, 0, "Hello", &mut card).unwrap();
    prepare(&mut shelf, 0, "worlds, Hag\u{4e00}", &mut card).unwrap();
    assert_eq!(card.reads, [1]);

    let font = FontFile::open(TTF, 400).unwrap();
    let face = font.face(PX).unwrap();
    let mut work = Workspace::default();
    for ch in "Hello, worldsag".chars() {
        let drawn = shelf.letter(style(0), PX, ch);
        assert_eq!(
            drawn,
            face.letter(ch, Tones::WithGray, &mut work).as_ref(),
            "{ch}"
        );
        assert!(drawn.is_some(), "{ch}");
    }
    assert_eq!(shelf.letter(style(0), PX, '\u{4e00}'), None);
    assert_eq!(shelf.letter(style(0), PX, 'z'), None, "not asked for");
    assert_eq!(shelf.letter(style(0), 26, 'H'), None, "another size");
}

#[test]
fn the_file_used_longest_ago_makes_room() {
    let mut card = Card::new(&[TTF, OTF, TTF]);
    let mut shelf = Shelf::new(TTF.len() + OTF.len(), Tones::WithGray);
    prepare(&mut shelf, 0, "a", &mut card).unwrap();
    prepare(&mut shelf, 1, "a", &mut card).unwrap();
    prepare(&mut shelf, 0, "b", &mut card).unwrap();
    assert_eq!(card.reads, [1, 1, 0], "both fit");

    // The third takes the place of the second, which was used before the first.
    let mut card = Card::new(&[TTF, OTF, OTF]);
    prepare(&mut shelf, 2, "a", &mut card).unwrap();
    prepare(&mut shelf, 0, "c", &mut card).unwrap();
    assert_eq!(card.reads, [0, 0, 1]);
    assert!(shelf.file_bytes() <= TTF.len() + OTF.len());

    // Its letters are still here, and only a new one needs the file.
    prepare(&mut shelf, 1, "a", &mut card).unwrap();
    assert_eq!(card.reads, [0, 0, 1]);
    assert!(shelf.letter(style(1), PX, 'a').is_some());
    prepare(&mut shelf, 1, "b", &mut card).unwrap();
    assert_eq!(card.reads, [0, 1, 1]);
}

#[test]
fn a_file_that_cannot_be_used_is_read_once() {
    let mut card = Card::new(&[JUNK, OTF]);
    let mut shelf = Shelf::new(OTF.len() - 1, Tones::WithGray);
    for file in [0, 1, 0, 1] {
        let drawn = prepare(&mut shelf, file, "a", &mut card);
        assert_eq!(drawn, Err(Refused::Unusable));
    }
    assert_eq!(card.reads, [1, 0], "a file over the limit is not read");
    assert_eq!(shelf.file_bytes(), 0);

    // After this the numbers can name other files.
    shelf.clear();
    card.files[0] = TTF;
    prepare(&mut shelf, 0, "a", &mut card).unwrap();
}

#[test]
fn a_failed_read_is_tried_again() {
    let mut card = Card::new(&[TTF]);
    let mut shelf = Shelf::new(1 << 20, Tones::WithGray);
    card.readable = 3000;
    assert_eq!(prepare(&mut shelf, 0, "a", &mut card), Err(Refused::Unread));
    assert_eq!(shelf.file_bytes(), 0);
    card.readable = usize::MAX;
    prepare(&mut shelf, 0, "a", &mut card).unwrap();
    assert!(shelf.letter(style(0), PX, 'a').is_some());
}

#[test]
fn stopped_work_keeps_what_it_drew() {
    let mut card = Card::new(&[TTF]);
    let mut shelf = Shelf::new(1 << 20, Tones::WithGray);
    // One step for the file and two for letters.
    card.steps = 3;
    assert_eq!(
        prepare(&mut shelf, 0, "abc", &mut card),
        Err(Refused::Stopped)
    );
    assert!(shelf.letter(style(0), PX, 'b').is_some());
    assert!(shelf.letter(style(0), PX, 'c').is_none());
    card.steps = usize::MAX;
    prepare(&mut shelf, 0, "abc", &mut card).unwrap();
    assert!(shelf.letter(style(0), PX, 'c').is_some());
    assert_eq!(card.reads, [1]);
}

#[test]
fn a_page_in_four_styles_keeps_them_all() {
    let mut card = Card::new(&[TTF]);
    let mut shelf = Shelf::new(1 << 20, Tones::WithGray);
    let styles = [300, 400, 500, 600, 700].map(|weight| Style { file: 0, weight });
    for style in styles {
        shelf.prepare(style, PX, "a".chars(), &mut card).unwrap();
    }
    let held = styles.map(|style| shelf.letter(style, PX, 'a').is_some());
    assert_eq!(held, [false, true, true, true, true]);
}

#[test]
fn samples_take_no_room_from_pages() {
    let mut card = Card::new(&[TTF]);
    let mut shelf = Shelf::new(1 << 20, Tones::WithGray);
    let styles = [300, 400, 500, 600].map(|weight| Style { file: 0, weight });
    for style in styles {
        shelf.prepare(style, PX, "ab".chars(), &mut card).unwrap();
        shelf.mark_saved(style, PX, 0);
    }
    let mut sample = |shelf: &mut Shelf, style: Style, px: u8, text: &str| {
        shelf.begin_sample(style, px);
        let drawn = shelf.prepare(style, px, text.chars(), &mut card);
        shelf.end_sample();
        drawn.unwrap();
    };
    for px in 23..29 {
        sample(&mut shelf, style(0), px, "ab");
        assert!(shelf.letter(style(0), px, 'a').is_some(), "{px}");
        assert!(!shelf.has_unsaved(style(0), px, 0), "it is not for a page");
    }
    assert!(shelf.letter(style(0), 27, 'a').is_none(), "only the last");
    for style in styles {
        assert!(shelf.letter(style, PX, 'b').is_some());
        assert!(!shelf.has_unsaved(style, PX, 0));
    }

    // Once chosen, it is where a page starts.
    let mut stopped = Card::new(&[TTF]);
    stopped.steps = 0;
    shelf
        .prepare(style(0), 28, "ab".chars(), &mut stopped)
        .unwrap();
    assert!(shelf.has_unsaved(style(0), 28, 0));

    // In a style of the pages it reuses page letters and keeps new ones apart.
    shelf.begin_sample(style(0), PX);
    let reused = shelf.prepare(style(0), PX, "ab".chars(), &mut stopped);
    shelf.end_sample();
    reused.unwrap();
    assert!(!shelf.has_unsaved(style(0), PX, 0));

    sample(&mut shelf, style(0), PX, "abc");
    assert!(shelf.letter(style(0), PX, 'c').is_some());
    assert!(!shelf.has_unsaved(style(0), PX, 0));
    shelf.drop_sample();
    assert!(shelf.letter(style(0), PX, 'c').is_none());
    assert!(shelf.letter(style(0), PX, 'a').is_some());
    assert!(shelf.letter(style(0), PX, 'b').is_some());

    sample(&mut shelf, style(0), 30, "a");
    shelf.drop_sample();
    assert!(shelf.letter(style(0), 30, 'a').is_none());
}

#[test]
fn begin_sample_drops_another_style_immediately() {
    let mut card = Card::new(&[TTF]);
    let mut shelf = Shelf::new(1 << 20, Tones::WithGray);

    shelf.begin_sample(style(0), 24);
    shelf.prepare(style(0), 24, "a".chars(), &mut card).unwrap();
    shelf.end_sample();
    assert!(shelf.letter(style(0), 24, 'a').is_some());

    // Re-sampling the same style keeps it across begin_sample.
    shelf.begin_sample(style(0), 24);
    assert!(shelf.letter(style(0), 24, 'a').is_some());
    shelf.end_sample();

    // Switching to another style frees the previous sample before preparing.
    shelf.begin_sample(style(0), 28);
    assert!(shelf.letter(style(0), 24, 'a').is_none());
    shelf.prepare(style(0), 28, "b".chars(), &mut card).unwrap();
    shelf.end_sample();
    assert!(shelf.letter(style(0), 28, 'b').is_some());
    assert!(shelf.letter(style(0), 24, 'a').is_none());
}

#[test]
fn a_letter_fits_the_width_it_is_measured_at() {
    let mut card = Card::new(&[TTF]);
    let mut shelf = Shelf::new(1 << 20, Tones::WithGray);
    let text = "The quick, brown fox; jumps over (lazy) dogs? \u{4e00}";
    let measured = shelf
        .measure(style(0), PX, text.chars(), &mut card)
        .unwrap();
    prepare(&mut shelf, 0, text, &mut card).unwrap();
    assert_eq!(card.reads, [1]);
    assert_eq!(measured.widths.len(), text.chars().count());

    let font = FontFile::open(TTF, 400).unwrap();
    let face = font.face(PX).unwrap();
    assert_eq!(measured.kerning, font.kerning().pairs(PX));
    for (ch, width) in text.chars().zip(&measured.widths) {
        let Some(letter) = shelf.letter(style(0), PX, ch) else {
            assert!(width.is_none(), "{ch}");
            continue;
        };
        let width = width.unwrap();
        assert_eq!(Some(width.advance_fp), face.advance_fp(ch), "{ch}");
        if letter.width == 0 {
            assert_eq!(width.width, 0);
            continue;
        }
        // Where the pen draws it, moved back to where its outline is.
        let shift = f32::from(letter.shift_fp) / 16.0;
        let left = f32::from(letter.x_offset) + shift;
        let right = left + f32::from(letter.width);
        let from = f32::from(width.x_offset);
        assert!(left > from - 1.0, "{ch}: {left} {width:?}");
        assert!(right < from + f32::from(width.width) + 1.0, "{ch}: {right}");
    }
}

#[test]
fn a_panel_without_gray_gets_none() {
    let mut card = Card::new(&[TTF]);
    let mut shelf = Shelf::new(1 << 20, Tones::BlackOnly);
    prepare(&mut shelf, 0, "g", &mut card).unwrap();
    let mono = shelf.letter(style(0), PX, 'g').unwrap();
    let font = FontFile::open(TTF, 400).unwrap();
    let gray = font
        .face(PX)
        .unwrap()
        .letter('g', Tones::WithGray, &mut Workspace::default())
        .unwrap();
    let black = |bits: &[u8], area: usize| {
        let mut at = 0;
        let mut next = || {
            at += 1;
            bits[(at - 1) / 8] >> (7 - (at - 1) % 8) & 1
        };
        (0..area).fold((0, 0), |(black, gray), _| match next() {
            0 => (black, gray),
            _ if next() == 1 => (black, gray + 1),
            _ => (black + 1, gray),
        })
    };
    let area =
        |letter: &outline_font::Letter| usize::from(letter.width) * usize::from(letter.height);
    let (mono_black, mono_gray) = black(&mono.bits, area(mono));
    let (gray_black, gray_gray) = black(&gray.bits, area(&gray));
    assert_eq!(mono_gray, 0);
    assert!(gray_gray > 0);
    assert!(mono_black > gray_black && mono_black < gray_black + gray_gray);
}

#[test]
fn saved_letters_are_the_ones_drawn() {
    let mut card = Card::new(&[TTF]);
    let mut shelf = Shelf::new(1 << 20, Tones::WithGray);
    let text = "Saved, and taken back? \u{4e00}";
    prepare(&mut shelf, 0, text, &mut card).unwrap();
    assert!(shelf.has_unsaved(style(0), PX, 0));
    let mut saved = Vec::new();
    shelf.save(style(0), PX, &mut saved);
    shelf.mark_saved(style(0), PX, 0);
    assert!(!shelf.has_unsaved(style(0), PX, 0));
    prepare(&mut shelf, 0, text, &mut card).unwrap();
    assert!(!shelf.has_unsaved(style(0), PX, 0), "nothing new");

    let mut woken = Shelf::new(1 << 20, Tones::WithGray);
    assert!(woken.restore(style(0), PX, 0, &saved));
    let mut empty = Card::new(&[JUNK]);
    prepare(&mut woken, 0, text, &mut empty).unwrap();
    assert_eq!(empty.reads, [0]);
    assert!(!woken.has_unsaved(style(0), PX, 0));
    for ch in text.chars() {
        let (was, is) = (&shelf, &woken);
        assert_eq!(was.letter(style(0), PX, ch), is.letter(style(0), PX, ch));
        assert_eq!(was.lacks(style(0), PX, ch), is.lacks(style(0), PX, ch));
    }
    assert!(woken.lacks(style(0), PX, '\u{4e00}'));

    // A new letter goes on from there, as from letters that were not saved.
    prepare(&mut shelf, 0, "g", &mut card).unwrap();
    prepare(&mut woken, 0, "g", &mut card).unwrap();
    assert_eq!(
        shelf.letter(style(0), PX, 'g'),
        woken.letter(style(0), PX, 'g')
    );
    assert!(woken.has_unsaved(style(0), PX, 0));

    for end in 0..saved.len() {
        let mut shelf = Shelf::new(1 << 20, Tones::WithGray);
        shelf.restore(style(0), PX, 0, &saved[..end]);
    }
    assert!(!Shelf::new(1, Tones::WithGray).restore(style(0), PX, 0, &saved[..saved.len() - 1]));
}

#[test]
fn each_copy_of_saved_letters_is_tracked() {
    let mut card = Card::new(&[TTF]);
    let mut shelf = Shelf::new(1 << 20, Tones::WithGray);
    let unsaved = |shelf: &Shelf| [0, 1].map(|copy| shelf.has_unsaved(style(0), PX, copy));
    let saved = |shelf: &Shelf| {
        let mut saved = Vec::new();
        shelf.save(style(0), PX, &mut saved);
        saved
    };
    prepare(&mut shelf, 0, "ab", &mut card).unwrap();
    assert_eq!(unsaved(&shelf), [true, true]);
    let two = saved(&shelf);
    shelf.mark_saved(style(0), PX, 0);
    assert_eq!(unsaved(&shelf), [false, true]);
    shelf.mark_saved(style(0), PX, 1);
    prepare(&mut shelf, 0, "c", &mut card).unwrap();
    assert_eq!(unsaved(&shelf), [true, true]);

    // A copy without one of the letters here is not up to date.
    assert!(shelf.restore(style(0), PX, 0, &two));
    assert_eq!(unsaved(&shelf), [true, true]);
    let three = saved(&shelf);
    assert!(shelf.restore(style(0), PX, 0, &three));
    assert_eq!(unsaved(&shelf), [false, true]);

    // What one copy adds, the other one lacks.
    let mut woken = Shelf::new(1 << 20, Tones::WithGray);
    assert!(woken.restore(style(0), PX, 1, &two));
    assert_eq!(unsaved(&woken), [true, false]);
    assert!(woken.restore(style(0), PX, 0, &three));
    assert_eq!(unsaved(&woken), [false, true]);
}

#[test]
fn letters_drawn_ahead_do_not_load_a_file() {
    let mut card = Card::new(&[TTF]);
    let mut shelf = Shelf::new(1 << 20, Tones::WithGray);
    let ahead = |shelf: &mut Shelf, letters: usize| {
        let mut left = letters;
        shelf.prepare_ahead(style(0), PX, "abc".chars(), &mut || {
            left = left.wrapping_sub(1);
            left != usize::MAX
        })
    };
    assert_eq!(ahead(&mut shelf, 9), Err(Refused::Unread));
    prepare(&mut shelf, 0, "x", &mut card).unwrap();
    assert!(shelf.is_loaded(0));

    // `prepare_ahead` asks once before the work starts and once for each letter.
    assert_eq!(ahead(&mut shelf, 2), Err(Refused::Stopped));
    assert!(shelf.letter(style(0), PX, 'a').is_some());
    assert!(shelf.letter(style(0), PX, 'b').is_none());
    assert_eq!(ahead(&mut shelf, 9), Ok(()));
    assert!(shelf.letter(style(0), PX, 'c').is_some());
    assert_eq!(card.reads, [1]);
}

/// So large that ASCII takes over half of the room a style starts a page with.
const HUGE_PX: u8 = 120;

/// Letters as [`Shelf::save`] writes them, of 1000 bytes each.
fn saved_letters(letters: core::ops::Range<u32>) -> Vec<u8> {
    let letters = letters.flat_map(|ch| {
        let mut letter = ch.to_le_bytes().to_vec();
        letter.extend_from_slice(&1000u16.to_le_bytes());
        letter.extend_from_slice(&[80, 80, 0, 0, 0]);
        letter.resize(letter.len() + 1000, 0x55);
        letter
    });
    letters.collect()
}

fn holds(shelf: &Shelf, ch: u32) -> bool {
    let ch = char::from_u32(ch).unwrap();
    shelf.letter(style(0), HUGE_PX, ch).is_some()
}

#[test]
fn common_letters_stay_when_the_room_runs_out() {
    let mut card = Card::new(&[TTF]);
    let mut shelf = Shelf::new(1 << 20, Tones::WithGray);
    assert!(shelf.restore(style(0), HUGE_PX, 0, &saved_letters(0x400..0x46e)));
    let mut page = |shelf: &mut Shelf, text: &str| {
        let drawn = shelf.prepare(style(0), HUGE_PX, text.chars(), &mut card);
        drawn.unwrap();
    };
    let ascii: String = (' '..='~').collect();
    page(&mut shelf, &ascii);
    page(&mut shelf, "\u{2019}");
    assert!(!holds(&shelf, 0x400), "there was room for everything");
    page(&mut shelf, "a");
    let common = (0x20..0x7f).chain([0x2019]);
    // `W` is too wide to draw at this size, which has to be remembered as well.
    let lacks = |ch: u32| shelf.lacks(style(0), HUGE_PX, char::from_u32(ch).unwrap());
    let lost: Vec<u32> = common
        .filter(|ch| !holds(&shelf, *ch) && !lacks(*ch))
        .collect();
    assert_eq!(lost, []);
}

#[test]
fn restored_letters_leave_room_for_a_page() {
    let mut card = Card::new(&[TTF]);
    let mut shelf = Shelf::new(1 << 20, Tones::WithGray);
    let (held, more) = (0x400..0x464, 0x464..0x4a0);
    assert!(shelf.restore(style(0), HUGE_PX, 0, &saved_letters(held.clone())));
    assert!(shelf.restore(style(0), HUGE_PX, 1, &saved_letters(more.clone())));
    shelf
        .prepare(style(0), HUGE_PX, "a".chars(), &mut card)
        .unwrap();
    assert!(held.clone().all(|ch| holds(&shelf, ch)));
    assert!(holds(&shelf, more.start), "as many as fit are taken");
    assert!(!holds(&shelf, more.end - 1));
}
