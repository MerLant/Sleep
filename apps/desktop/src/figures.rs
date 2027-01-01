//! How measurements look to the user.

/// Milliseconds, with as many digits as say something.
pub fn number(value: f32) -> String {
    let digits = if value >= 9.95 {
        0
    } else if value >= 0.995 {
        1
    } else {
        2
    };
    format!("{value:.digits$}").replace('.', ",")
}

/// Quiet sounds count as well: -60 dB is empty, 0 dB is full.
pub fn fullness(peak: f32) -> f32 {
    (1.0 + 20.0 * peak.max(1e-6).log10() / 60.0).clamp(0.0, 1.0)
}
