//! X4 battery estimation, as pure functions.
//!
//! The X4 has no fuel gauge. It reads the cell through a divider on an ADC
//! pin: [`median5`] drops outliers from one burst of conversions,
//! [`smooth_mv`] averages across bursts, and [`lipo_percent`] maps the result
//! to a charge. The X3 takes both from its gauge and uses none of this.

/// Open-circuit voltage of a single Li-Po cell (mV) against state of charge
/// (%) at a low drain. The cell sits on a plateau from about 3.70 to 3.95 V,
/// so a straight line reads too high over the lower half. The points are
/// upstream's (`marigold-os #40`) and were not measured on our units.
const LIPO_OCV_POINTS: [(u16, u8); 14] = [
    (3300, 0),
    (3450, 3),
    (3550, 7),
    (3620, 12),
    (3680, 20),
    (3720, 30),
    (3760, 40),
    (3800, 50),
    (3840, 60),
    (3900, 70),
    (3970, 80),
    (4060, 90),
    (4130, 96),
    (4200, 100),
];

// `lipo_percent` divides by the voltage step between neighbors and subtracts
// along both columns: voltage must rise strictly and charge must never fall.
const _: () = {
    assert!(LIPO_OCV_POINTS[0].1 == 0);
    assert!(LIPO_OCV_POINTS[LIPO_OCV_POINTS.len() - 1].1 == 100);
    let mut i = 1;
    while i < LIPO_OCV_POINTS.len() {
        assert!(LIPO_OCV_POINTS[i].0 > LIPO_OCV_POINTS[i - 1].0);
        assert!(LIPO_OCV_POINTS[i].1 >= LIPO_OCV_POINTS[i - 1].1);
        i += 1;
    }
};

/// Estimates a single Li-Po cell's state of charge (`0..=100`) from its
/// voltage in millivolts, interpolating linearly between the points of
/// [`LIPO_OCV_POINTS`] and rounding to the nearest percent. Voltages outside
/// the table clamp to 0 and 100.
pub fn lipo_percent(battery_mv: u16) -> u8 {
    let (empty_mv, empty_percent) = LIPO_OCV_POINTS[0];
    if battery_mv <= empty_mv {
        return empty_percent;
    }
    for pair in LIPO_OCV_POINTS.windows(2) {
        let (low_mv, low_percent) = pair[0];
        let (high_mv, high_percent) = pair[1];
        if battery_mv <= high_mv {
            let span_mv = u32::from(high_mv - low_mv);
            let offset_mv = u32::from(battery_mv - low_mv);
            let span_percent = u32::from(high_percent - low_percent);
            // At most `span_percent`, so the sum stays inside the segment.
            let step = (offset_mv * span_percent + span_mv / 2) / span_mv;
            return low_percent + step as u8;
        }
    }
    100
}

/// The median of five readings, which ignores up to two outliers where a mean
/// would pass a share of each one on.
pub fn median5(mut readings: [u16; 5]) -> u16 {
    for i in 1..readings.len() {
        let key = readings[i];
        let mut j = i;
        while j > 0 && readings[j - 1] > key {
            readings[j] = readings[j - 1];
            j -= 1;
        }
        readings[j] = key;
    }
    readings[2]
}

/// Folds a new voltage sample into the running estimate: three parts old to
/// one part new, rounded to the nearest millivolt. With no `previous` estimate
/// the sample passes through unchanged.
pub fn smooth_mv(previous: Option<u16>, sample_mv: u16) -> u16 {
    match previous {
        // A weighted mean of two `u16` values fits in a `u16`.
        Some(previous) => ((u32::from(previous) * 3 + u32::from(sample_mv) + 2) / 4) as u16,
        None => sample_mv,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lipo_percent_clamps_outside_the_table() {
        assert_eq!(lipo_percent(0), 0);
        assert_eq!(lipo_percent(3299), 0);
        assert_eq!(lipo_percent(3300), 0);
        assert_eq!(lipo_percent(4200), 100);
        assert_eq!(lipo_percent(4350), 100);
        assert_eq!(lipo_percent(u16::MAX), 100);
    }

    #[test]
    fn lipo_percent_returns_each_table_point_exactly() {
        for (mv, percent) in LIPO_OCV_POINTS {
            assert_eq!(lipo_percent(mv), percent, "at {mv} mV");
        }
    }

    #[test]
    fn lipo_percent_interpolates_between_points() {
        // Halfway between (3720, 30) and (3760, 40).
        assert_eq!(lipo_percent(3740), 35);
        // A quarter of the way from (3800, 50) to (3840, 60).
        assert_eq!(lipo_percent(3810), 53);
        // The straight 3300 to 4200 mV line this replaced read 44% here.
        assert_eq!(lipo_percent(3700), 25);
    }

    #[test]
    fn lipo_percent_never_falls_as_voltage_rises() {
        let mut previous = 0;
        for mv in 0..=u16::MAX {
            let percent = lipo_percent(mv);
            assert!(
                percent >= previous,
                "fell at {mv} mV: {percent} after {previous}"
            );
            assert!(percent <= 100, "{percent}% at {mv} mV");
            previous = percent;
        }
        assert_eq!(previous, 100);
    }

    #[test]
    fn median5_picks_the_middle_reading_in_any_order() {
        assert_eq!(median5([1, 2, 3, 4, 5]), 3);
        assert_eq!(median5([5, 4, 3, 2, 1]), 3);
        assert_eq!(median5([3, 5, 1, 4, 2]), 3);
        assert_eq!(median5([7, 7, 7, 7, 7]), 7);
        assert_eq!(median5([2, 2, 9, 9, 2]), 2);
    }

    #[test]
    fn median5_ignores_two_outliers() {
        // Two spikes high, two dropouts low, and one of each.
        assert_eq!(median5([1900, u16::MAX, 1901, u16::MAX, 1899]), 1901);
        assert_eq!(median5([1900, 0, 1901, 0, 1899]), 1899);
        assert_eq!(median5([1900, 0, 1901, u16::MAX, 1899]), 1900);
    }

    #[test]
    fn smooth_mv_passes_the_first_sample_through() {
        assert_eq!(smooth_mv(None, 3812), 3812);
        assert_eq!(smooth_mv(None, 0), 0);
    }

    #[test]
    fn smooth_mv_moves_a_quarter_of_the_way_to_the_sample() {
        assert_eq!(smooth_mv(Some(3800), 3800), 3800);
        assert_eq!(smooth_mv(Some(3800), 3840), 3810);
        assert_eq!(smooth_mv(Some(3800), 3760), 3790);
        // The extremes do not overflow.
        assert_eq!(smooth_mv(Some(u16::MAX), u16::MAX), u16::MAX);
        assert_eq!(smooth_mv(Some(0), u16::MAX), 16384);
    }

    #[test]
    fn smooth_mv_settles_on_a_steady_input() {
        // A step from 3700 to 4100 mV, as when a charger is plugged in.
        let mut estimate = Some(3700);
        for _ in 0..40 {
            estimate = Some(smooth_mv(estimate, 4100));
        }
        // Rounding can stop the estimate one millivolt short.
        let settled = estimate.expect("estimate was seeded");
        assert!(settled.abs_diff(4100) <= 1, "settled at {settled} mV");
    }
}
