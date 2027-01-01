use std::time::Duration;

use ratatui::style::Stylize;
use ratatui::text::Span;

use crate::theme;

const WORD: &str = "working";
const SCRAMBLED: &[u8] = b"0123456789abcdef#$%&@";
const SCRAMBLED_STRIDE: usize = 8;
const STEP: Duration = Duration::from_millis(110);
const HIDDEN_STEPS: usize = 6;

pub fn working(elapsed: Duration) -> Vec<Span<'static>> {
    let step = (elapsed.as_millis() / STEP.as_millis()) as usize;
    let last = WORD.len() - 1 + 2 * HIDDEN_STEPS;
    let light = last.abs_diff(step % (2 * last));
    WORD.char_indices()
        .map(
            |(index, letter)| match light.abs_diff(index + HIDDEN_STEPS) {
                0 => {
                    let scrambled = SCRAMBLED[step * SCRAMBLED_STRIDE % SCRAMBLED.len()];
                    Span::from(char::from(scrambled).to_string())
                        .light_cyan()
                        .bold()
                        .not_dim()
                }
                1 => Span::from(letter.to_string()).fg(theme::ACCENT).not_dim(),
                _ => Span::from(letter.to_string()).fg(theme::ACCENT),
            },
        )
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn at_most_one_letter_is_scrambled_and_every_letter_gets_a_turn() {
        let mut scrambled = [false; WORD.len()];
        for step in 0..100 {
            let shown: String = working(STEP * step)
                .iter()
                .map(|span| span.content.as_ref())
                .collect();
            assert_eq!(shown.len(), WORD.len());
            let changed: Vec<usize> = (0..WORD.len())
                .filter(|&index| shown.as_bytes()[index] != WORD.as_bytes()[index])
                .collect();
            assert!(changed.len() <= 1, "{shown}");
            changed.iter().for_each(|&index| scrambled[index] = true);
        }
        assert_eq!(scrambled, [true; WORD.len()]);
    }
}
