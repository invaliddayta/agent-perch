//! Keyboard → bytes for the host, as xterm.js sends them (xterm-256color). Printable text is
//! not handled here: it arrives through the hidden textarea's `input` events (keeps IME, phone
//! keyboards, autocorrect and dictation working).

#[derive(Debug, Clone, Copy, Default)]
pub struct Mods {
    pub shift: bool,
    pub alt: bool,
    pub ctrl: bool,
    pub meta: bool,
}

impl Mods {
    /// xterm's modifier parameter (1 + shift + 2·alt + 4·ctrl + 8·meta).
    fn param(self) -> u8 {
        1 + self.shift as u8 + 2 * self.alt as u8 + 4 * self.ctrl as u8 + 8 * self.meta as u8
    }
    fn any(self) -> bool {
        self.shift || self.alt || self.ctrl || self.meta
    }
}

/// Ctrl + key as a C0 control character.
pub fn ctrl_char(key: &str) -> Option<char> {
    let mut it = key.chars();
    let c = it.next()?;
    if it.next().is_some() {
        return None;
    }
    let c = c.to_ascii_lowercase();
    Some(match c {
        'a'..='z' => (c as u8 - b'a' + 1) as char,
        '@' | ' ' | '2' | '`' => '\0',
        '[' | '3' => '\x1b',
        '\\' | '4' => '\x1c',
        ']' | '5' => '\x1d',
        '^' | '6' | '~' => '\x1e',
        '_' | '-' | '7' | '/' => '\x1f',
        '8' | '?' => '\x7f',
        _ => return None,
    })
}

/// The bytes for a keydown, or None to let the browser handle it (text input, paste, shortcuts).
/// `code` is `KeyboardEvent.code` (used for Alt+letter on layouts where Alt composes).
pub fn encode(key: &str, code: &str, m: Mods, app_cursor: bool) -> Option<String> {
    let csi_mod = |fin: char| -> String {
        if m.any() {
            format!("\x1b[1;{}{fin}", m.param())
        } else if app_cursor {
            format!("\x1bO{fin}")
        } else {
            format!("\x1b[{fin}")
        }
    };
    let tilde = |n: u8| -> String {
        if m.any() {
            format!("\x1b[{n};{}~", m.param())
        } else {
            format!("\x1b[{n}~")
        }
    };
    let alt = |s: &str| {
        if m.alt {
            format!("\x1b{s}")
        } else {
            s.to_string()
        }
    };
    let out = match key {
        "Enter" => alt("\r"),
        "Backspace" => {
            if m.ctrl {
                alt("\x08")
            } else {
                alt("\x7f")
            }
        }
        "Tab" => {
            if m.shift {
                "\x1b[Z".into()
            } else {
                alt("\t")
            }
        }
        "Escape" => alt("\x1b"),
        "ArrowUp" => csi_mod('A'),
        "ArrowDown" => csi_mod('B'),
        "ArrowRight" => csi_mod('C'),
        "ArrowLeft" => csi_mod('D'),
        "Home" => csi_mod('H'),
        "End" => csi_mod('F'),
        "Insert" => tilde(2),
        "Delete" => tilde(3),
        "PageUp" => tilde(5),
        "PageDown" => tilde(6),
        "F1" | "F2" | "F3" | "F4" => {
            let fin = ['P', 'Q', 'R', 'S'][(key.as_bytes()[1] - b'1') as usize];
            if m.any() {
                format!("\x1b[1;{}{fin}", m.param())
            } else {
                format!("\x1bO{fin}")
            }
        }
        "F5" => tilde(15),
        "F6" => tilde(17),
        "F7" => tilde(18),
        "F8" => tilde(19),
        "F9" => tilde(20),
        "F10" => tilde(21),
        "F11" => tilde(23),
        "F12" => tilde(24),
        _ => {
            if m.meta {
                return None; // Cmd shortcuts belong to the browser
            }
            if m.ctrl {
                // Ctrl+V pastes through the browser; Ctrl+Shift+C copies (handled by the caller).
                if key.eq_ignore_ascii_case("v") && !m.alt {
                    return None;
                }
                let k = if key.chars().count() == 1 {
                    key.to_string()
                } else {
                    code_char(code)?.to_string()
                };
                let c = ctrl_char(&k)?;
                return Some(alt(&c.to_string()));
            }
            if m.alt {
                // Alt as Meta: ESC + the key (from `code` when Alt composed another character).
                let k = match code_char(code) {
                    Some(c) => {
                        if m.shift {
                            c.to_ascii_uppercase()
                        } else {
                            c
                        }
                    }
                    None if key.chars().count() == 1 => key.chars().next()?,
                    None => return None,
                };
                return Some(format!("\x1b{k}"));
            }
            return None;
        }
    };
    Some(out)
}

/// `KeyA` -> 'a', `Digit1` -> '1'.
fn code_char(code: &str) -> Option<char> {
    if let Some(l) = code.strip_prefix("Key")
        && l.len() == 1
    {
        return l.chars().next().map(|c| c.to_ascii_lowercase());
    }
    if let Some(d) = code.strip_prefix("Digit")
        && d.len() == 1
    {
        return d.chars().next();
    }
    None
}

/// Text to send for a paste: bracketed when the app asked for it, line ends as CR.
pub fn paste(text: &str, bracketed: bool) -> String {
    let t = text.replace("\r\n", "\r").replace('\n', "\r");
    if bracketed {
        format!("\x1b[200~{t}\x1b[201~")
    } else {
        t
    }
}

/// The keybar's sticky Ctrl applied to typed data (`terminal.tsx` onData).
pub fn apply_sticky_ctrl(d: &str) -> String {
    let mut it = d.chars();
    match (it.next(), it.next()) {
        (Some(c), None) => {
            let u = c.to_ascii_uppercase() as u32;
            if (64..=95).contains(&u) {
                char::from_u32(u & 31)
                    .map(String::from)
                    .unwrap_or_else(|| d.into())
            } else if c == ' ' {
                "\0".into()
            } else {
                d.into()
            }
        }
        _ => d.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Mods = Mods {
        shift: false,
        alt: false,
        ctrl: false,
        meta: false,
    };

    #[test]
    fn named_keys() {
        assert_eq!(encode("Enter", "Enter", NONE, false).as_deref(), Some("\r"));
        assert_eq!(
            encode("Backspace", "", NONE, false).as_deref(),
            Some("\x7f")
        );
        assert_eq!(
            encode(
                "Tab",
                "",
                Mods {
                    shift: true,
                    ..NONE
                },
                false
            )
            .as_deref(),
            Some("\x1b[Z")
        );
        assert_eq!(
            encode("ArrowUp", "", NONE, false).as_deref(),
            Some("\x1b[A")
        );
        assert_eq!(encode("ArrowUp", "", NONE, true).as_deref(), Some("\x1bOA"));
        assert_eq!(
            encode("ArrowLeft", "", Mods { ctrl: true, ..NONE }, true).as_deref(),
            Some("\x1b[1;5D")
        );
        assert_eq!(
            encode("Delete", "", NONE, false).as_deref(),
            Some("\x1b[3~")
        );
        assert_eq!(
            encode(
                "PageUp",
                "",
                Mods {
                    shift: true,
                    ..NONE
                },
                false
            )
            .as_deref(),
            Some("\x1b[5;2~")
        );
        assert_eq!(encode("F1", "", NONE, false).as_deref(), Some("\x1bOP"));
        assert_eq!(encode("F12", "", NONE, false).as_deref(), Some("\x1b[24~"));
    }

    #[test]
    fn ctrl_alt_and_text() {
        let ctrl = Mods { ctrl: true, ..NONE };
        assert_eq!(encode("c", "KeyC", ctrl, false).as_deref(), Some("\x03"));
        assert_eq!(
            encode(
                "C",
                "KeyC",
                Mods {
                    shift: true,
                    ..ctrl
                },
                false
            )
            .as_deref(),
            Some("\x03")
        );
        assert_eq!(
            encode("[", "BracketLeft", ctrl, false).as_deref(),
            Some("\x1b")
        );
        assert_eq!(encode(" ", "Space", ctrl, false).as_deref(), Some("\0"));
        assert_eq!(encode("v", "KeyV", ctrl, false), None);
        assert_eq!(
            encode("a", "KeyA", NONE, false),
            None,
            "text comes through input events"
        );
        assert_eq!(
            encode("b", "KeyB", Mods { alt: true, ..NONE }, false).as_deref(),
            Some("\x1bb")
        );
        assert_eq!(
            encode("∫", "KeyB", Mods { alt: true, ..NONE }, false).as_deref(),
            Some("\x1bb")
        );
        assert_eq!(
            encode("c", "KeyC", Mods { meta: true, ..NONE }, false),
            None
        );
    }

    #[test]
    fn paste_and_sticky_ctrl() {
        assert_eq!(paste("a\nb", true), "\x1b[200~a\rb\x1b[201~");
        assert_eq!(paste("a\r\nb", false), "a\rb");
        assert_eq!(apply_sticky_ctrl("c"), "\x03");
        assert_eq!(apply_sticky_ctrl(" "), "\0");
        assert_eq!(apply_sticky_ctrl("ab"), "ab");
        assert_eq!(apply_sticky_ctrl("1"), "1");
    }
}
