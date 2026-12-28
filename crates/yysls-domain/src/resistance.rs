//! Physical & attribute resistance curve (`yysls-ZD_QX_DMG-physical-resistance-20261018-v1`)
//! matching `modules/domain/physical-resistance.cjs`.

use anyhow::{bail, Result};

/// Exact piecewise resistance multiplier matching game bytecode PC199..232:
/// - `s < 0`: `1.0 - s / 200.0`
/// - `s > 75`: `25.0 / (s + 25.0)`
/// - `0 <= s <= 75`: `1.0 - s / 100.0`
#[inline]
pub fn physical_resistance_multiplier(signal: f64) -> Result<f64> {
    if !signal.is_finite() {
        bail!("missing_or_invalid_resistance_signal");
    }
    let m = if signal < 0.0 {
        1.0 - signal / 200.0
    } else if signal > 75.0 {
        25.0 / (signal + 25.0)
    } else {
        1.0 - signal / 100.0
    };
    if !m.is_finite() || m <= 0.0 {
        bail!("missing_or_invalid_resistance_multiplier");
    }
    Ok(m)
}

pub fn reconstruct_removal_gain(
    target_w_atk_pen_rdc: f64,
    physical_penetration_baseline: f64,
    flat_resistance_reduction: f64,
    physical_damage_with_effect: f64,
) -> Result<f64> {
    if !target_w_atk_pen_rdc.is_finite()
        || !physical_penetration_baseline.is_finite()
        || !flat_resistance_reduction.is_finite()
        || flat_resistance_reduction < 0.0
        || !physical_damage_with_effect.is_finite()
        || physical_damage_with_effect < 0.0
    {
        bail!("invalid_resistance_removal_input");
    }
    let with_signal = target_w_atk_pen_rdc - physical_penetration_baseline;
    let without_signal = with_signal + flat_resistance_reduction;
    let with_mult = physical_resistance_multiplier(with_signal)?;
    let without_mult = physical_resistance_multiplier(without_signal)?;
    Ok(physical_damage_with_effect * (1.0 - without_mult / with_mult))
}
