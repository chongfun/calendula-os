//! What a scan can tell about a file without loading it.

use outline_font::{closest, Header};

static TTF: &[u8] = include_bytes!("../fixtures/literata.ttf");
static OTF: &[u8] = include_bytes!("../fixtures/literata.otf");
static VARIABLE: &[u8] = include_bytes!("../fixtures/literata-variable.ttf");

fn read(data: &[u8]) -> Option<Header> {
    Header::read(data.len() as u32, |at, into| {
        let at = at as usize;
        let Some(from) = at.checked_add(into.len()).and_then(|end| data.get(at..end)) else {
            return false;
        };
        into.copy_from_slice(from);
        true
    })
}

#[test]
fn a_font_gives_its_weight_and_slant() {
    for data in [TTF, OTF] {
        let header = read(data).unwrap();
        assert_eq!((header.italic, header.weights), (false, (400, 400)));
    }
    let variable = read(VARIABLE).unwrap();
    assert!(
        variable.weights.0 <= 400 && variable.weights.1 >= 700,
        "{variable:?}"
    );
}

#[test]
fn different_files_have_different_identities() {
    let [ttf, otf, variable] = [TTF, OTF, VARIABLE].map(|data| read(data).unwrap().identity);
    assert!(ttf != otf && otf != variable && ttf != variable);
    assert_eq!(ttf, read(TTF).unwrap().identity);
}

#[test]
fn a_damaged_file_does_not_panic() {
    assert_eq!(read(b"X4FT, a font pack and not a font"), None);
    assert_eq!(read(&[]), None);
    for data in [TTF, VARIABLE] {
        for end in (0..400).chain([data.len() / 2, data.len() - 4]) {
            assert_eq!(read(&data[..end]), None);
        }
        for at in 0..400 {
            for value in [0, 0x7F, 0xFF] {
                let mut changed = data.to_vec();
                changed[at] = value;
                let _ = read(&changed);
            }
        }
    }
}

#[test]
fn the_closest_font_is_picked() {
    let font = |italic, low, high| Header {
        identity: 0,
        italic,
        weights: (low, high),
    };
    let pick = |fonts: &[Header], weight, italic| closest(fonts.iter().copied(), weight, italic);

    let four = [
        font(false, 400, 400),
        font(true, 400, 400),
        font(false, 700, 700),
        font(true, 700, 700),
    ];
    assert_eq!(pick(&four, 400, true), Some((1, 400)));
    assert_eq!(pick(&four, 700, false), Some((2, 700)));
    assert_eq!(pick(&four, 600, true), Some((3, 700)));

    // Slant comes before weight, and an upright stands in for a lost italic.
    assert_eq!(pick(&four[..2], 700, true), Some((1, 400)));
    assert_eq!(pick(&four[..1], 700, true), Some((0, 400)));

    let variable = [font(false, 200, 900)];
    assert_eq!(pick(&variable, 600, false), Some((0, 600)));
    assert_eq!(pick(&variable, 1000, false), Some((0, 900)));
    assert_eq!(pick(&[], 400, false), None);
}
