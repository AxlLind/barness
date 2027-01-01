use barness_server::Mode;
use ratatui::style::Color;

pub const ACCENT: Color = Color::Rgb(79, 214, 232);
pub const PLAN: Color = Color::Rgb(255, 207, 112);
pub const WAITING: Color = Color::Rgb(143, 147, 255);
pub const GOOD: Color = Color::Rgb(127, 220, 154);
pub const BAD: Color = Color::Rgb(255, 122, 133);
pub const BAND: Color = Color::Rgb(29, 33, 48);
pub const LINE: Color = Color::Rgb(58, 64, 84);

pub fn mode(mode: Mode) -> Color {
    match mode {
        Mode::Build => ACCENT,
        Mode::Plan => PLAN,
    }
}
