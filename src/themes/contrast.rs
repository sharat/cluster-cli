//! WCAG 2.x contrast ratios, used to keep every RGB theme readable.

/// An sRGB color.
pub type Rgb = (u8, u8, u8);

/// Minimum ratio for body text (WCAG AA).
pub const TEXT: f64 = 4.5;
/// Minimum ratio for status colors, muted text and the selection highlight
/// against the background.
pub const STATUS: f64 = 3.0;

fn luminance((r, g, b): Rgb) -> f64 {
    let channel = |value: u8| {
        let c = f64::from(value) / 255.0;
        if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) }
    };
    0.2126 * channel(r) + 0.7152 * channel(g) + 0.0722 * channel(b)
}

/// Contrast ratio between two colors, from 1.0 to 21.0.
pub fn ratio(a: Rgb, b: Rgb) -> f64 {
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// Black or white, whichever stands out more against `background`. One of the
/// two always reaches [`TEXT`].
pub fn black_or_white(background: Rgb) -> Rgb {
    let (black, white) = ((0, 0, 0), (255, 255, 255));
    if ratio(black, background) >= ratio(white, background) { black } else { white }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_matches_the_wcag_reference_values() {
        assert!((ratio((0, 0, 0), (255, 255, 255)) - 21.0).abs() < 0.01);
        assert!((ratio((119, 119, 119), (255, 255, 255)) - 4.48).abs() < 0.01);
        assert_eq!(ratio((9, 9, 9), (9, 9, 9)), 1.0);
    }
}
