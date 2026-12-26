// SPDX-License-Identifier: MIT
//! Fan curve: temperature (°C) → speed (%), driven by the host.

use ogm_plugin_api::Value;

/// At or above this temperature the fans run at 100 % whatever the curve says.
pub const EMERGENCY_TEMP: u32 = 90;
/// Lower the speed only after the temperature fell this much below the point where the
/// speed was last set, so the fans do not hunt around a curve point.
pub const HYSTERESIS: u32 = 3;

/// Default curve, as stored in the config.
pub fn default_curve() -> Value {
    serde_json::json!([[40, 30], [60, 45], [70, 60], [80, 80], [85, 100]])
}

/// Points of a curve value (`[[x, y], ...]`), sorted by temperature.
pub fn points(curve: &Value) -> Vec<(f64, f64)> {
    let mut pts: Vec<(f64, f64)> = curve
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|p| {
                    let p = p.as_array()?;
                    Some((p.first()?.as_f64()?, p.get(1)?.as_f64()?))
                })
                .collect()
        })
        .unwrap_or_default();
    pts.sort_by(|a, b| a.0.total_cmp(&b.0));
    pts
}

/// Speed for `temp`, linear between points and flat outside them, clamped to
/// `min..=100`.
pub fn speed_at(points: &[(f64, f64)], temp: u32, min: u32) -> u32 {
    if temp >= EMERGENCY_TEMP {
        return 100;
    }
    let t = f64::from(temp);
    let y = match points {
        [] => 100.0,
        [first, ..] if t <= first.0 => first.1,
        [.., last] if t >= last.0 => last.1,
        _ => {
            let i = points
                .iter()
                .position(|p| p.0 > t)
                .unwrap_or(points.len() - 1);
            let (a, b) = (points[i - 1], points[i]);
            a.1 + (b.1 - a.1) * (t - a.0) / (b.0 - a.0)
        }
    };
    (y.round().clamp(0.0, 100.0) as u32).clamp(min.min(100), 100)
}

/// Follows a curve with hysteresis.
#[derive(Debug, Default, Clone)]
pub struct CurveFollower {
    /// Last speed set and the temperature at that moment.
    last: Option<(u32, u32)>,
}

impl CurveFollower {
    /// The speed to set now, or `None` to leave it as is.
    pub fn next(&mut self, points: &[(f64, f64)], temp: u32, min: u32) -> Option<u32> {
        let target = speed_at(points, temp, min);
        let set = match self.last {
            None => true,
            Some((speed, _)) if target > speed => true,
            Some((speed, at)) if target < speed => temp + HYSTERESIS <= at,
            Some(_) => false,
        };
        if set {
            self.last = Some((target, temp));
            Some(target)
        } else {
            None
        }
    }

    pub fn reset(&mut self) {
        self.last = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolates_and_clamps() {
        let p = points(&serde_json::json!([[60, 50], [40, 30], [80, 90]]));
        assert_eq!(p[0], (40.0, 30.0));
        assert_eq!(speed_at(&p, 20, 0), 30);
        assert_eq!(speed_at(&p, 50, 0), 40);
        assert_eq!(speed_at(&p, 70, 0), 70);
        assert_eq!(speed_at(&p, 85, 0), 90);
        assert_eq!(speed_at(&p, 95, 0), 100);
        assert_eq!(speed_at(&p, 20, 35), 35);
        assert_eq!(speed_at(&[], 50, 0), 100);
    }

    #[test]
    fn hysteresis() {
        let p = points(&default_curve());
        let mut f = CurveFollower::default();
        assert_eq!(f.next(&p, 70, 30), Some(60));
        assert_eq!(f.next(&p, 70, 30), None);
        // Up immediately.
        assert_eq!(f.next(&p, 75, 30), Some(70));
        // Down only after falling by the hysteresis.
        assert_eq!(f.next(&p, 74, 30), None);
        assert_eq!(f.next(&p, 72, 30), Some(64));
    }
}
