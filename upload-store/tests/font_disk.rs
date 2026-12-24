//! The custom font slot against a real FAT filesystem, with the power cut
//! before every write.

mod slot_card;

use embedded_sdmmc::Mode;
use proto::font_pack::{FontPackHasher, FONT_PACK_CODEPOINT_COUNT, FONT_PACK_MAGIC};
use slot_card::{new_card, open_dirs, open_mgr, Dir};
use upload_store::font_slot::{self, FontError, FontUpload, MAX_FONT_PACK_BYTES};

/// A pack with one empty face, padded to span several clusters.
fn pack(name: &str, len: usize) -> Vec<u8> {
    let mut out = vec![0x33; len];
    out[..64 + 64].fill(0);
    out[..4].copy_from_slice(FONT_PACK_MAGIC);
    let name_at = 128u32;
    let data_at = name_at + name.len() as u32;
    for (at, value) in [
        (4, 1u16),
        (6, 64),
        (20, 1),
        (22, FONT_PACK_CODEPOINT_COUNT),
        (24, name.len() as u16),
    ] {
        out[at..at + 2].copy_from_slice(&value.to_le_bytes());
    }
    for (at, value) in [
        (8, len as u32),
        (28, 64),
        (32, 128),
        (36, name_at),
        (40, data_at),
    ] {
        out[at..at + 4].copy_from_slice(&value.to_le_bytes());
    }
    out[128..data_at as usize].copy_from_slice(name.as_bytes());
    let mut hasher = FontPackHasher::default();
    hasher.update(&out);
    out[12..20].copy_from_slice(&hasher.finish().to_le_bytes());
    out
}

fn upload(root: &Dir<'_>, bytes: &[u8], promised: u32) -> Result<(), FontError> {
    let mut upload = FontUpload::begin(root, promised)?;
    for chunk in bytes.chunks(4096) {
        if let Err(error) = upload.write(chunk) {
            upload.abandon();
            return Err(error);
        }
    }
    upload.install(root)
}

fn install(root: &Dir<'_>, bytes: &[u8]) -> Result<(), FontError> {
    upload(root, bytes, bytes.len() as u32)
}

fn listing(root: &Dir<'_>) -> String {
    let mut out = [0; 128];
    let piece = font_slot::read_listing(root, &mut out).expect("listing");
    assert_eq!(piece.len as u32, piece.total);
    String::from_utf8(out[..piece.len].to_vec()).expect("text")
}

fn installed(root: &Dir<'_>) -> Option<Vec<u8>> {
    let fonts = root.open_dir("READER").ok()?.open_dir("FONTS").ok()?;
    let file = fonts.open_file_in_dir("CUSTOM.FNT", Mode::ReadOnly).ok()?;
    let mut out = vec![0; file.length() as usize];
    let mut done = 0;
    while done < out.len() {
        done += file.read(&mut out[done..]).expect("read");
    }
    Some(out)
}

fn names(root: &Dir<'_>) -> Vec<String> {
    let mut names = Vec::new();
    root.open_dir("READER")
        .and_then(|reader| reader.open_dir("FONTS"))
        .expect("fonts")
        .iterate_dir(|entry| {
            if !entry.attributes.is_directory() {
                names.push(entry.name.to_string());
            }
            core::ops::ControlFlow::Continue(())
        })
        .expect("iterate");
    names
}

const LEN: usize = 40 * 1024;

#[test]
fn a_pack_is_installed_listed_replaced_and_removed() {
    let mgr = open_mgr(new_card());
    let (root, _books) = open_dirs(&mgr);
    assert_eq!(listing(&root), "");
    font_slot::remove(&root).expect("nothing to remove");

    let first = pack("Gentium", LEN);
    install(&root, &first).expect("install");
    assert_eq!(installed(&root), Some(first));
    assert_eq!(listing(&root), format!("{LEN}|Gentium"));

    let second = pack("Vollkorn", LEN + 700);
    install(&root, &second).expect("replace");
    assert_eq!(installed(&root), Some(second));
    assert_eq!(names(&root), ["CUSTOM.FNT"]);

    font_slot::remove(&root).expect("remove");
    assert_eq!(installed(&root), None);
    assert_eq!(listing(&root), "");
}

#[test]
fn a_bad_pack_is_refused_and_the_installed_one_stays() {
    let mgr = open_mgr(new_card());
    let (root, _books) = open_dirs(&mgr);
    let good = pack("Gentium", LEN);
    install(&root, &good).expect("install");

    let mut flipped = pack("Vollkorn", LEN);
    flipped[LEN - 1] ^= 1;
    let mut longer = pack("Vollkorn", LEN);
    longer.push(0);
    let whole = pack("Vollkorn", LEN);
    let refused = [
        (
            upload(&root, &whole[..LEN / 2], LEN as u32),
            FontError::NotAPack,
        ),
        (install(&root, &whole[..LEN / 2]), FontError::NotAPack),
        (install(&root, &longer), FontError::NotAPack),
        (install(&root, &flipped), FontError::NotAPack),
        (install(&root, b"PK"), FontError::NotAPack),
        (install(&root, b""), FontError::NotAPack),
        (
            upload(&root, &whole, MAX_FONT_PACK_BYTES + 1),
            FontError::TooLarge,
        ),
    ];
    for (at, (outcome, why)) in refused.into_iter().enumerate() {
        assert_eq!(outcome, Err(why), "case {at}");
    }
    let mut dropped = FontUpload::begin(&root, LEN as u32).expect("begin");
    dropped.write(&whole[..4096]).expect("write");
    dropped.abandon();

    assert_eq!(installed(&root), Some(good));
    assert_eq!(names(&root), ["CUSTOM.FNT"]);
}

/// Whatever write the power goes at, the next start finds one whole font: the
/// old one, or the new one.
#[test]
fn a_replacement_survives_a_cut_at_every_write() {
    let old = pack("Gentium", LEN);
    let new = pack("Vollkorn", LEN + 700);
    let start = {
        let disk = new_card();
        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        install(&root, &old).expect("install");
        disk.image()
    };

    let mut olds = 0;
    let mut news = 0;
    for cut in 1.. {
        let disk = new_card();
        disk.restore(&start);
        disk.cut_writes_from(Some(cut));
        {
            let mgr = open_mgr(disk.clone());
            let (root, _books) = open_dirs(&mgr);
            let _ = install(&root, &new);
        }
        let finished = disk.writes_seen() < cut;
        disk.cut_writes_from(None);

        let mgr = open_mgr(disk.clone());
        let (root, _books) = open_dirs(&mgr);
        font_slot::settle(&root).expect("settle");
        let found = installed(&root).unwrap_or_else(|| panic!("no font after a cut at {cut}"));
        if found == old {
            olds += 1;
        } else {
            assert!(found == new, "a mixed font after a cut at {cut}");
            news += 1;
        }
        // The slot is still usable, and what was left behind is not in it.
        install(&root, &old).unwrap_or_else(|why| panic!("{why:?} after a cut at {cut}"));
        assert_eq!(
            installed(&root).as_ref(),
            Some(&old),
            "after a cut at {cut}"
        );
        assert_eq!(names(&root), ["CUSTOM.FNT"], "after a cut at {cut}");
        if finished {
            break;
        }
    }
    assert!(olds > 0 && news > 1, "{olds} old, {news} new");
}
