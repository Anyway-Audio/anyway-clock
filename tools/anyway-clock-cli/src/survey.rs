// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2026 Chase Fiore

//! `anyway-clock survey`: averages gpsd's 3D fixes over a window and
//! prints the `[gnss.survey]` block for clock.toml, which the GNSS sanity
//! position check compares every later fix with. Run it once, at
//! provisioning, with the antenna where it will stay. It needs gpsd to
//! have the receiver; on the timehat profile ts2phc holds the receiver's
//! serial port, so stop anyway-ts2phc and point gpsd at the port for the
//! survey (docs/provisioning.md).

use anyway_clock_core::sanity::Position;

/// The mean of the fixes, and the farthest fix from it, metres.
pub fn mean(fixes: &[Position]) -> Option<(Position, f64)> {
    if fixes.is_empty() {
        return None;
    }
    let n = fixes.len() as f64;
    let m = Position {
        lat_deg: fixes.iter().map(|p| p.lat_deg).sum::<f64>() / n,
        lon_deg: fixes.iter().map(|p| p.lon_deg).sum::<f64>() / n,
        alt_m: Some(fixes.iter().filter_map(|p| p.alt_m).sum::<f64>() / n),
    };
    let spread = fixes
        .iter()
        .map(|p| p.distance_m(&m))
        .fold(0.0f64, f64::max);
    Some((m, spread))
}

/// The block to add to clock.toml.
pub fn block(m: &Position, n: usize, spread_m: f64) -> String {
    format!(
        "# {n} 3D fixes from gpsd, farthest {spread_m:.1} m from their mean.\n[gnss.survey]\nlat = {:.7}\nlon = {:.7}\nalt_m = {:.1}\n",
        m.lat_deg,
        m.lon_deg,
        m.alt_m.unwrap_or(0.0)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mean_and_its_block() {
        assert!(mean(&[]).is_none());
        let at = |lat, alt| Position {
            lat_deg: lat,
            lon_deg: -30.25,
            alt_m: Some(alt),
        };
        let (m, spread) = mean(&[at(0.50001, 10.0), at(0.49999, 14.0)]).unwrap();
        assert!((m.lat_deg - 0.5).abs() < 1e-12);
        assert_eq!(m.alt_m, Some(12.0));
        // 0.00001 degree is about 1.1 m; with 2 m of height, about 2.3 m.
        assert!((spread - 2.29).abs() < 0.05, "{spread}");
        assert_eq!(
            block(&m, 2, spread),
            "# 2 3D fixes from gpsd, farthest 2.3 m from their mean.\n[gnss.survey]\nlat = 0.5000000\nlon = -30.2500000\nalt_m = 12.0\n"
        );
    }
}
