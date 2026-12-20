//! GPUI key names to Linux evdev codes.
//!
//! GPUI reports what a key types on the host's layout ("!", "a", "enter"),
//! not where it sits. The phone's uinput keyboard goes through its own xkb
//! keymap, US by default, so a character is sent as the US key that types
//! it, with Shift added when that key needs it and the user isn't already
//! holding it. Text typed on a German or French host comes out right; keys
//! that only exist on other layouts (é, ß) have no US key and are dropped.

pub const KEY_LEFTCTRL: u16 = 29;
pub const KEY_LEFTSHIFT: u16 = 42;
pub const KEY_LEFTALT: u16 = 56;
pub const KEY_LEFTMETA: u16 = 125;

/// `(code, needs_shift)` for a GPUI key name.
pub fn lookup(key: &str) -> Option<(u16, bool)> {
    let plain = |code| Some((code, false));
    let shifted = |code| Some((code, true));
    let mut chars = key.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        if ch.is_ascii_lowercase() {
            return plain(letter(ch));
        }
        if ch.is_ascii_uppercase() {
            return shifted(letter(ch.to_ascii_lowercase()));
        }
        return match ch {
            '1'..='9' => plain(2 + (ch as u16 - '1' as u16)),
            '0' => plain(11),
            '!' => shifted(2),
            '@' => shifted(3),
            '#' => shifted(4),
            '$' => shifted(5),
            '%' => shifted(6),
            '^' => shifted(7),
            '&' => shifted(8),
            '*' => shifted(9),
            '(' => shifted(10),
            ')' => shifted(11),
            '-' => plain(12),
            '_' => shifted(12),
            '=' => plain(13),
            '+' => shifted(13),
            '[' => plain(26),
            '{' => shifted(26),
            ']' => plain(27),
            '}' => shifted(27),
            ';' => plain(39),
            ':' => shifted(39),
            '\'' => plain(40),
            '"' => shifted(40),
            '`' => plain(41),
            '~' => shifted(41),
            '\\' => plain(43),
            '|' => shifted(43),
            ',' => plain(51),
            '<' => shifted(51),
            '.' => plain(52),
            '>' => shifted(52),
            '/' => plain(53),
            '?' => shifted(53),
            ' ' => plain(57),
            _ => None,
        };
    }
    if let Some(number) = key.strip_prefix('f').and_then(|n| n.parse::<u16>().ok()) {
        return match number {
            1..=10 => plain(58 + number),
            11 => plain(87),
            12 => plain(88),
            13..=24 => plain(183 + number - 13),
            _ => None,
        };
    }
    match key {
        "escape" => plain(1),
        "backspace" => plain(14),
        "tab" => plain(15),
        "enter" => plain(28),
        "space" => plain(57),
        "capslock" => plain(58),
        "home" => plain(102),
        "up" => plain(103),
        "pageup" => plain(104),
        "left" => plain(105),
        "right" => plain(106),
        "end" => plain(107),
        "down" => plain(108),
        "pagedown" => plain(109),
        "insert" => plain(110),
        "delete" => plain(111),
        "menu" => plain(139),
        "back" => plain(158),
        "forward" => plain(159),
        "printscreen" | "print" => plain(99),
        "pause" => plain(119),
        _ => None,
    }
}

fn letter(ch: char) -> u16 {
    const CODES: [u16; 26] = [
        30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 49, 24, 25, 16, 19, 31, 20, 22, 47,
        17, 45, 21, 44,
    ];
    CODES[(ch as u8 - b'a') as usize]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys() {
        assert_eq!(lookup("a"), Some((30, false)));
        assert_eq!(lookup("z"), Some((44, false)));
        assert_eq!(lookup("Q"), Some((16, true)));
        assert_eq!(lookup("m"), Some((50, false)));
        assert_eq!(lookup("1"), Some((2, false)));
        assert_eq!(lookup("0"), Some((11, false)));
        assert_eq!(lookup("!"), Some((2, true)));
        assert_eq!(lookup("?"), Some((53, true)));
        assert_eq!(lookup("enter"), Some((28, false)));
        assert_eq!(lookup("f1"), Some((59, false)));
        assert_eq!(lookup("f10"), Some((68, false)));
        assert_eq!(lookup("f12"), Some((88, false)));
        assert_eq!(lookup("é"), None);
        assert_eq!(lookup("frobnicate"), None);
    }
}
