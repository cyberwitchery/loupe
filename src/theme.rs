//! The colors, for a light and for a dark terminal.

use std::sync::OnceLock;

use ratatui::style::{Color, Style};
use terminal_colorsaurus::{QueryOptions, ThemeMode, theme_mode};

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Theme {
    /// Ask the terminal for its background
    Auto,
    Light,
    Dark,
}

// Numbers from the 256 colors, because not every terminal knows more.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Palette {
    teal: u8,
    magenta: u8,
    grey: u8,
    /// What the analyst's questions stand on. None if the terminal's own background is not known.
    ground: Option<u8>,
}

const LIGHT: Palette = Palette { teal: 30, magenta: 125, grey: 242, ground: Some(253) };
const DARK: Palette = Palette { teal: 73, magenta: 175, grey: 247, ground: Some(236) };
/// Readable on both, for terminals that do not tell.
const EITHER: Palette = Palette { teal: 30, magenta: 132, grey: 243, ground: None };

static PALETTE: OnceLock<Palette> = OnceLock::new();

impl Theme {
    /// Sets the colors. This may talk to the terminal, so nothing else can be reading from it yet.
    pub fn apply(self) {
        let mode = match self {
            Self::Light => Some(ThemeMode::Light),
            Self::Dark => Some(ThemeMode::Dark),
            Self::Auto => theme_mode(QueryOptions::default()).ok(),
        };
        let _ = PALETTE.set(palette(mode));
    }
}

fn palette(mode: Option<ThemeMode>) -> Palette {
    match mode {
        Some(ThemeMode::Light) => LIGHT,
        Some(ThemeMode::Dark) => DARK,
        None => EITHER,
    }
}

fn current() -> Palette {
    PALETTE.get().copied().unwrap_or(EITHER)
}

pub fn teal() -> Style {
    Style::new().fg(Color::Indexed(current().teal))
}

pub fn magenta() -> Style {
    Style::new().fg(Color::Indexed(current().magenta))
}

/// For what should stand back. The dim attribute would not do: some terminals show it darker than normal text.
pub fn dim() -> Style {
    Style::new().fg(Color::Indexed(current().grey))
}

/// The background of the analyst's questions.
pub fn ground() -> Style {
    current().ground.map_or_else(Style::new, |grey| Style::new().bg(Color::Indexed(grey)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The contrast between two shades of the 256 colors, as the web's accessibility guidelines define it.
    fn contrast(color: u8, ground: [u8; 3]) -> f64 {
        let rgb = match color {
            232.. => [8 + 10 * (color - 232); 3],
            _ => [36, 6, 1].map(|n| [0, 95, 135, 175, 215, 255][((color - 16) / n % 6) as usize]),
        };
        let light = |rgb: [u8; 3]| {
            let part = rgb.map(|c| f64::from(c) / 255.0);
            let part = part.map(|c| if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) });
            0.2126 * part[0] + 0.7152 * part[1] + 0.0722 * part[2] + 0.05
        };
        let (a, b) = (light(rgb), light(ground));
        a.max(b) / a.min(b)
    }

    #[test]
    fn every_color_can_be_read() {
        let (white, black) = ([255; 3], [0; 3]);
        for (mode, ground, least) in [
            (Some(ThemeMode::Light), white, 4.0),
            (Some(ThemeMode::Dark), black, 7.0),
            (None, white, 4.0),
            (None, black, 4.0),
        ] {
            let Palette { teal, magenta, grey, .. } = palette(mode);
            for color in [teal, magenta, grey] {
                let contrast = contrast(color, ground);
                assert!(contrast >= least, "{mode:?} {color} {contrast}");
            }
        }
    }

    #[test]
    fn questions_can_be_read_on_their_ground() {
        for (mode, text, own) in [(ThemeMode::Light, 16, [255; 3]), (ThemeMode::Dark, 231, [0; 3])] {
            let Palette { teal, ground: Some(ground), .. } = palette(Some(mode)) else { panic!("{mode:?}") };
            let rgb = [8 + 10 * (ground - 232); 3];
            assert!(contrast(text, rgb) >= 7.0 && contrast(teal, rgb) >= 3.0, "{mode:?}");
            // It has to be seen, but quietly.
            assert!((1.15..2.0).contains(&contrast(ground, own)), "{mode:?} {}", contrast(ground, own));
        }
    }
}
