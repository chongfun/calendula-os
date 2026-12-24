//! Where a SPI flash chip keeps its Quad Enable bit.
//!
//! On an ESP32-S3 with octal PSRAM, two PSRAM data lines share pads with the
//! flash's WP# and HOLD# inputs. The flash ignores those pads only while Quad
//! Enable is set. With it clear, PSRAM traffic makes flash read back wrong
//! (`esp-hal #6492`).

/// The status register command and mask that show Quad Enable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct QuadEnable {
    pub read_command: u8,
    pub mask: u32,
}

impl QuadEnable {
    pub const fn is_set(self, status: u32) -> bool {
        status & self.mask != 0
    }
}

/// How to read Quad Enable on the chip with this JEDEC ID (manufacturer in
/// bits 23:16), or `None` when the chip cannot be trusted to keep it.
///
/// The locations follow ESP-IDF's `flash_qio_mode.c`, whose default is bit 1 of
/// status register 2. Macronix and ISSI keep the bit in status register 1,
/// where the ROM's unlock before a flash write clears it. A chip like that
/// could start well and fail after the first update, so it gets `None`.
pub const fn stable_quad_enable(jedec_id: u32) -> Option<QuadEnable> {
    const MACRONIX: u32 = 0xC2;
    const ISSI: u32 = 0x9D;
    const XM25QU64A: u32 = 0x20_3817;
    // No chip answered: all lines low, all high, or esptool's raw value.
    if matches!(jedec_id, 0 | 0xFF_FFFF | 0x3F_FFFF | 0xFF_FF3F) || jedec_id > 0xFF_FFFF {
        return None;
    }
    if matches!(jedec_id >> 16, MACRONIX | ISSI) || jedec_id == XM25QU64A {
        return None;
    }
    Some(QuadEnable {
        read_command: 0x35,
        mask: 1 << 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn most_chips_show_quad_enable_in_status_register_two() {
        // The bench X4 Pro's chip, Winbond, GigaDevice and BoYa.
        for id in [0x85_2018, 0xEF_4018, 0xC8_4018, 0x68_4018] {
            let quad = stable_quad_enable(id).unwrap();
            assert_eq!(quad.read_command, 0x35);
            assert!(quad.is_set(0x02));
            assert!(quad.is_set(0xFF));
            assert!(!quad.is_set(0x00));
            assert!(!quad.is_set(0x40), "that is register 1's bit");
        }
    }

    #[test]
    fn chips_that_lose_quad_enable_on_a_write_are_refused() {
        assert_eq!(stable_quad_enable(0xC2_2018), None);
        assert_eq!(stable_quad_enable(0x9D_6018), None);
        assert_eq!(stable_quad_enable(0x20_3817), None);
        assert!(stable_quad_enable(0x20_4018).is_some());
    }

    #[test]
    fn a_chip_that_did_not_answer_is_refused() {
        for id in [0, 0xFF_FFFF, 0x3F_FFFF, 0xFF_FF3F, u32::MAX] {
            assert_eq!(stable_quad_enable(id), None);
        }
    }
}
