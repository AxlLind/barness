use base64::Engine;
use base64::engine::general_purpose::STANDARD;

const MAX_MESSAGE_BYTES: usize = 2048;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Status<'a> {
    Clear,
    Idle,
    Working(&'a str),
    Asking(&'a str),
    Done(&'a str),
    Error(&'a str),
}

pub fn report(status: Status) -> String {
    let (state, message) = match status {
        Status::Clear => return "\x1b]7501;state=clear\x1b\\".into(),
        Status::Idle => ("idle", ""),
        Status::Working(message) => ("working", message),
        Status::Asking(message) => ("blocked:kind=question", message),
        Status::Done(message) => ("done", message),
        Status::Error(message) => ("error", message),
    };
    let message = one_line(message);
    let message = match message.is_empty() {
        true => String::new(),
        false => format!(":msg={}", STANDARD.encode(message)),
    };
    format!("\x1b]7501;state={state}:app=barness{message}\x1b\\")
}

fn one_line(text: &str) -> String {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty());
    let mut kept = String::new();
    for character in line.unwrap_or_default().chars() {
        if character.is_control() {
            continue;
        }
        if kept.len() + character.len_utf8() > MAX_MESSAGE_BYTES {
            break;
        }
        kept.push(character);
    }
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_carry_the_state_and_the_first_line_in_base64() {
        assert_eq!(report(Status::Clear), "\x1b]7501;state=clear\x1b\\");
        assert_eq!(
            report(Status::Idle),
            "\x1b]7501;state=idle:app=barness\x1b\\"
        );
        assert_eq!(
            report(Status::Done("\n  All good.\nMore detail")),
            "\x1b]7501;state=done:app=barness:msg=QWxsIGdvb2Qu\x1b\\"
        );
        assert_eq!(
            report(Status::Asking("Which?")),
            "\x1b]7501;state=blocked:kind=question:app=barness:msg=V2hpY2g/\x1b\\"
        );
        assert_eq!(
            report(Status::Working("")),
            "\x1b]7501;state=working:app=barness\x1b\\"
        );
    }

    #[test]
    fn messages_lose_control_characters_and_stay_within_the_limit() {
        assert_eq!(one_line("red\x1b[31m \x07bell"), "red[31m bell");
        let long = "é".repeat(MAX_MESSAGE_BYTES);
        assert_eq!(one_line(&long).len(), MAX_MESSAGE_BYTES);
        assert!(report(Status::Error(&long)).len() < 4096);
    }
}
