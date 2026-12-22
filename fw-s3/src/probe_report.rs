//! Boot panel-controller probe report written to `READER/PROBE.TXT`.

use crate::board::BoardProbe;
use core::fmt::Write as _;
use embedded_sdmmc::{BlockDevice, Mode};
use storage::card::Root;
use storage::library_sd::{open_or_make_dir, CATALOG_ROOT_DIR};

const REPORT_FILE: &str = "PROBE.TXT";
const REPORT_BYTES: usize = 640;

/// Write the report in the caller's session.
#[inline(never)]
pub(crate) fn write<D: BlockDevice>(root: &Root<'_, D>, diag: &BoardProbe) {
    let mut text = heapless::String::<REPORT_BYTES>::new();
    render(&mut text, diag);
    let written = (|| {
        let shelf = upload_store::library::open_library_root(root).map_err(|_| ())?;
        upload_store::reclaim::recover(root, shelf.as_ref()).map_err(|_| ())?;
        drop(shelf);
        let dir = open_or_make_dir(root, CATALOG_ROOT_DIR)?;
        let file = dir
            .open_file_in_dir(REPORT_FILE, Mode::ReadWriteCreateOrTruncate)
            .map_err(|_| ())?;
        file.write(text.as_bytes()).map_err(|_| ())?;
        file.close().map_err(|_| ())
    })();
    match written {
        Ok(()) => esp_println::println!("probe: wrote {}/{}", CATALOG_ROOT_DIR, REPORT_FILE),
        Err(()) => esp_println::println!("probe: report write failed"),
    }
}

fn render<const N: usize>(out: &mut heapless::String<N>, diag: &BoardProbe) {
    let _ = writeln!(out, "CalendulaOS display controller probe");
    let _ = writeln!(
        out,
        "firmware: {} v{}",
        crate::board::BOARD_IDENTITY,
        env!("CARGO_PKG_VERSION")
    );
    let _ = writeln!(out);
    diag.write_report(out);
    let _ = writeln!(out);
    let _ = writeln!(out, "This file is rewritten every time the device starts.");
    let _ = writeln!(out, "If your screen looks wrong, send it with your report.");
}
