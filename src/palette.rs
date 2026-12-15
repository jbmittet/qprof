//! Terminal colors for plan-step attribution. `attribution` and `detail` only
//! tag text with step numbers; this module maps those numbers to ratatui
//! styles.

use qprof_core::attribution::Segment;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

/// Number of distinct background colors available for plan-step attribution.
pub const STEP_PALETTE_LEN: usize = 12;

const STEP_COLORS: [Color; STEP_PALETTE_LEN] = [
    Color::Rgb(24, 62, 96),  // blue
    Color::Rgb(70, 50, 120), // indigo
    Color::Rgb(20, 82, 78),  // teal
    Color::Rgb(96, 76, 18),  // olive
    Color::Rgb(138, 62, 24), // orange
    Color::Rgb(104, 38, 96), // magenta
    Color::Rgb(38, 78, 36),  // green
    Color::Rgb(92, 60, 40),  // brown
    Color::Rgb(60, 60, 60),  // slate
    Color::Rgb(28, 82, 104), // cyan
    Color::Rgb(84, 42, 70),  // plum
    Color::Rgb(46, 68, 28),  // moss
];

/// Stable color for a 1-based plan step. The palette repeats after
/// `STEP_PALETTE_LEN`; step numbers remain visible so color is never the only
/// cue.
pub fn step_style(number: usize) -> Style {
    let index = number.saturating_sub(1) % STEP_PALETTE_LEN;
    Style::default().bg(STEP_COLORS[index]).fg(Color::White)
}

/// Lines of step-tagged segments as styled terminal lines: a segment tagged
/// with a plan step gets that step's color.
pub fn styled_lines(lines: &[Vec<Segment>]) -> Vec<Line<'static>> {
    lines
        .iter()
        .map(|segments| {
            Line::from(
                segments
                    .iter()
                    .map(|segment| match segment.step {
                        Some(number) => Span::styled(segment.text.clone(), step_style(number)),
                        None => Span::raw(segment.text.clone()),
                    })
                    .collect::<Vec<_>>(),
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn step_palette_is_distinct_and_cycles() {
        assert_ne!(step_style(1), step_style(2));
        assert_eq!(step_style(1), step_style(STEP_PALETTE_LEN + 1));
        assert!(step_style(1).bg.is_some());
        assert_eq!(step_style(1).fg, Some(Color::White));
    }

    #[test]
    fn tagged_segments_get_their_step_color() {
        let lines = styled_lines(&[vec![Segment::plain("a "), Segment::step("b", 3)]]);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].spans[0].content, "a ");
        assert_eq!(lines[0].spans[0].style, Style::default());
        assert_eq!(lines[0].spans[1].content, "b");
        assert_eq!(lines[0].spans[1].style, step_style(3));
    }
}
