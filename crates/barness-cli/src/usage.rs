use barness_server::ContextUsage;
use ratatui::style::Stylize;
use ratatui::text::Line;

use crate::theme;

const BAR_CELLS: usize = 12;
const BAR: &str = "━";

pub fn describe(usage: ContextUsage) -> Line<'static> {
    match share(usage) {
        Some((share, window)) => format!("{:.0}% of {}", 100.0 * share, compact(window)).into(),
        None => format!("{} tokens", compact(usage.tokens)).into(),
    }
}

pub fn describe_with_bar(usage: ContextUsage) -> Line<'static> {
    let mut line = describe(usage);
    if let Some((share, _)) = share(usage) {
        let filled = ((BAR_CELLS as f64 * share).round() as usize).min(BAR_CELLS);
        line.spans.splice(
            0..0,
            [
                BAR.repeat(filled).fg(theme::ACCENT).not_dim(),
                BAR.repeat(BAR_CELLS - filled).fg(theme::LINE).not_dim(),
                " ".into(),
            ],
        );
    }
    line
}

fn share(usage: ContextUsage) -> Option<(f64, u32)> {
    let window = usage.window.filter(|&window| window > 0)?;
    Some((f64::from(usage.tokens) / f64::from(window), window))
}

fn compact(count: u32) -> String {
    let (divisor, unit) = match count {
        0..1_000 => return count.to_string(),
        1_000..999_950 => (1e3, "k"),
        _ => (1e6, "M"),
    };
    let number = format!("{:.1}", f64::from(count) / divisor);
    format!("{}{unit}", number.trim_end_matches(".0"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_shows_the_percentage_of_the_window_or_else_the_tokens() {
        for (tokens, window, expected) in [
            (950, Some(32_768), "3% of 32.8k"),
            (18_240, Some(32_768), "56% of 32.8k"),
            (999_999, Some(1_000_000), "100% of 1M"),
            (1_234, None, "1.2k tokens"),
            (1_234, Some(0), "1.2k tokens"),
        ] {
            let usage = ContextUsage { tokens, window };
            assert_eq!(describe(usage).to_string(), expected);
        }
    }

    #[test]
    fn the_bar_fills_with_the_context_and_never_overflows() {
        for (tokens, filled) in [(0, 0), (50, 6), (100, 12), (150, 12)] {
            let window = Some(100);
            let line = describe_with_bar(ContextUsage { tokens, window });
            let cells = [0, 1].map(|span: usize| line.spans[span].width());
            assert_eq!(cells, [filled, BAR_CELLS - filled]);
        }
        let window = None;
        let unknown = ContextUsage { tokens: 5, window };
        assert_eq!(describe_with_bar(unknown), describe(unknown));
    }
}
