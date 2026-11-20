//! Cheerflow's theme (`theme.css`): the colour roles and font as CSS
//! variables, for the cheer page and the wallet to include before their
//! own styles, which use only these variables.

/// The theme's CSS: `--cf-*` variables on `:root`.
pub const CSS: &str = include_str!("theme.css");

/// `--cf-bg` as RGB, for what paints before the CSS loads (the desktop
/// window's background).
pub const BACKGROUND: (u8, u8, u8) = (0x11, 0x1D, 0x21);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn background_matches_the_css() {
        let (r, g, b) = BACKGROUND;
        let hex = format!("--cf-bg: #{r:02X}{g:02X}{b:02X};");
        assert!(CSS.contains(&hex), "{hex} not in theme.css");
    }
}
