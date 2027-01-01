use ratatui::text::Span;

pub fn wrapped(line: &str, width: usize) -> Vec<String> {
    let mut rows = Vec::new();
    let mut rest = line.trim_end();
    while Span::raw(rest).width() > width {
        let fitting = cut(rest, width);
        if fitting.is_empty() {
            break;
        }
        let indent = fitting.len() - fitting.trim_start().len();
        let end = match rest[fitting.len()..].starts_with(' ') {
            true => fitting.len(),
            false => fitting[indent..]
                .rfind(' ')
                .map_or(fitting.len(), |space| indent + space + 1),
        };
        rows.push(rest[..end].trim_end().to_owned());
        rest = rest[end..].trim_start();
    }
    rows.push(rest.to_owned());
    rows
}

pub fn cut(line: &str, width: usize) -> String {
    let mut free = width;
    line.chars()
        .take_while(|character| {
            let taken = Span::raw(character.to_string()).width();
            let fits = taken <= free;
            free = free.saturating_sub(taken);
            fits
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_wrap_at_spaces_but_not_inside_their_indentation() {
        for (line, expected) in [
            ("", [""].as_slice()),
            ("one two", ["one", "two"].as_slice()),
            ("one  two", ["one", "two"].as_slice()),
            ("abcdefg", ["abcde", "fg"].as_slice()),
            ("  abcdef", ["  abc", "def"].as_slice()),
        ] {
            assert_eq!(wrapped(line, 5), expected, "{line}");
        }
        assert_eq!(wrapped("ab", 0), ["ab"]);
    }
}
