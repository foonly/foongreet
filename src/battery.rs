//! The system battery charge, from /sys/class/power_supply, shown under
//! the clock. Batteries of peripherals (mice, headsets: `scope` is
//! "Device") are left out.

use crate::canvas::{BRIGHT, Canvas, NORMAL};
use std::{
    fs,
    path::Path,
    time::{Duration, Instant},
};

const SUPPLIES: &str = "/sys/class/power_supply";
/// How often to read the charge.
const EVERY: Duration = Duration::from_secs(15);
/// Below this, while not charging, the charge is drawn bright.
const LOW: u8 = 15;

/// The charge as last read, for drawing under the clock.
#[derive(Default)]
pub struct Gauge {
    /// None without a battery (or in the demo).
    battery: Option<Battery>,
    read_at: Option<Instant>,
}

impl Gauge {
    /// Reads the charge again if it is time to. `demo` keeps it hidden,
    /// as the demo shows made-up machine details.
    pub fn poll(&mut self, demo: bool) {
        if demo || self.read_at.is_some_and(|t| t.elapsed() < EVERY) {
            return;
        }
        self.battery = read();
        self.read_at = Some(Instant::now());
    }

    /// Draws the charge right-aligned under the clock.
    pub fn draw(&self, c: &mut Canvas) {
        let Some(b) = self.battery else { return };
        let (text, level) = match b {
            Battery { percent, charging: true } => (format!("CHARGING {percent}%"), NORMAL),
            Battery { percent, .. } if percent < LOW => (format!("BATTERY LOW {percent}%"), BRIGHT),
            Battery { percent, .. } => (format!("BATTERY {percent}%"), NORMAL),
        };
        let (cw, ch) = (c.font.width, c.font.height);
        let cols = c.w / cw;
        c.text(cols.saturating_sub(text.len() + 2) * cw, 2 * ch, &text, level);
    }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Battery {
    /// Charge in percent, over all system batteries.
    pub percent: u8,
    pub charging: bool,
}

#[derive(Clone, Copy)]
struct Sample {
    capacity: u64,
    energy: Option<(u64, u64)>,
    charge: Option<(u64, u64)>,
    charging: bool,
}

/// None on a machine without a battery.
pub fn read() -> Option<Battery> {
    let mut samples = Vec::new();
    for entry in fs::read_dir(SUPPLIES).ok()?.flatten() {
        let dir = entry.path();
        let attr = |name| read_attr(&dir, name);
        if attr("type").as_deref() != Some("Battery")
            || attr("scope").as_deref() == Some("Device")
            || attr("present").as_deref() == Some("0")
        {
            continue;
        }
        let Some(capacity) = attr("capacity").and_then(|c| c.parse::<u64>().ok()) else { continue };
        let num = |name| attr(name).and_then(|v| v.parse::<u64>().ok());
        samples.push(Sample {
            capacity,
            energy: num("energy_now").zip(num("energy_full")),
            charge: num("charge_now").zip(num("charge_full")),
            charging: attr("status").as_deref() == Some("Charging"),
        });
    }
    combine(&samples)
}

/// Weighs batteries by size only when every battery reports the same unit
/// (energy in uWh, or charge in uAh); otherwise averages capacities.
fn combine(samples: &[Sample]) -> Option<Battery> {
    if samples.is_empty() {
        return None;
    }
    let charging = samples.iter().any(|s| s.charging);
    let weighted = |pick: fn(&Sample) -> Option<(u64, u64)>| -> Option<u64> {
        let (mut now, mut full) = (0u128, 0u128);
        for s in samples {
            let (n, f) = pick(s)?;
            now += n as u128;
            full += f as u128;
        }
        (full > 0).then(|| (now * 100 / full) as u64)
    };
    let percent = if samples.len() > 1 {
        weighted(|s| s.energy)
            .or_else(|| weighted(|s| s.charge))
            .unwrap_or_else(|| samples.iter().map(|s| s.capacity).sum::<u64>() / samples.len() as u64)
    } else {
        samples[0].capacity
    };
    Some(Battery { percent: percent.min(100) as u8, charging })
}

fn read_attr(dir: &Path, name: &str) -> Option<String> {
    fs::read_to_string(dir.join(name)).ok().map(|s| s.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multi_battery_weighting_requires_consistent_units() {
        // Two batteries both reporting energy: weighted by full capacity (25% of 100 + 100% of 300 = 81%).
        let same = [
            Sample { capacity: 25, energy: Some((25, 100)), charge: None, charging: false },
            Sample { capacity: 100, energy: Some((300, 300)), charge: None, charging: false },
        ];
        assert_eq!(combine(&same), Some(Battery { percent: 81, charging: false }));

        // Mixed units (energy vs charge) must fall back to capacity average (62%), not mix uWh and uAh.
        let mixed = [
            Sample { capacity: 25, energy: Some((25, 100)), charge: None, charging: false },
            Sample { capacity: 100, energy: None, charge: Some((300, 300)), charging: true },
        ];
        assert_eq!(combine(&mixed), Some(Battery { percent: 62, charging: true }));

        // Missing size on one battery must not drop it from the average.
        let partial = [
            Sample { capacity: 20, energy: Some((20, 100)), charge: None, charging: false },
            Sample { capacity: 80, energy: None, charge: None, charging: false },
        ];
        assert_eq!(combine(&partial), Some(Battery { percent: 50, charging: false }));
    }
}
