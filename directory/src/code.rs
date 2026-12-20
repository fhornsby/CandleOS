//! Join codes, such as K7Q-F3M-XP9-D2H, and reading them (and keys) from a
//! person at a terminal or from Candle Settings.
//!
//! Twelve characters from 31 that can't be taken for one another: no I, L or
//! O, and no 0 or 1. The dashes are only for reading, so they, spaces and
//! small letters are all fine. Ember Cloud reads them the same way
//! (`ComputerCodes.Normalise`).

use std::io::{self, BufRead, Read, Write};

use rustix::fd::AsFd;
use rustix::termios::{self, LocalModes, OptionalActions, SpecialCodeIndex, Termios};

use crate::Failure;

pub const ALPHABET: &str = "ABCDEFGHJKMNPQRSTUVWXYZ23456789";
pub const LENGTH: usize = 12;
const GROUP: usize = 3;

/// Dashes of every kind a word processor or a phone might make.
fn is_separator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '-' | '\u{2010}'..='\u{2014}' | '\u{2212}')
}

/// The twelve characters alone, in capitals, or None if it can't be a code.
pub fn normalise(typed: &str) -> Option<String> {
    if typed.len() > 64 {
        return None;
    }
    let mut code = String::with_capacity(LENGTH);
    for c in typed.chars().filter(|&c| !is_separator(c)) {
        let upper = c.to_ascii_uppercase();
        if !ALPHABET.contains(upper) || code.len() == LENGTH {
            return None;
        }
        code.push(upper);
    }
    (code.len() == LENGTH).then_some(code)
}

/// As it's shown while it's typed: "K7Q – F3_ – ___ – ___".
pub fn shown(partial: &str) -> String {
    let mut padded: Vec<char> = partial.chars().take(LENGTH).collect();
    padded.resize(LENGTH, '_');
    padded.chunks(GROUP).map(|group| group.iter().collect::<String>()).collect::<Vec<_>>().join(" – ")
}

/// Whether a person is typing, rather than Candle Settings sending it.
pub fn at_terminal() -> bool {
    termios::isatty(rustix::stdio::stdin())
}

/// The join code: typed into four groups at a terminal, or the first line
/// of standard input (as Candle Settings sends it, so that it's never on a
/// command line).
pub fn read_code() -> Result<String, Failure> {
    let typed = if at_terminal() {
        eprintln!("Type the computer's join code, from the Computers page of Ember Cloud.");
        eprintln!("The dashes are put in for you.");
        let code = Keys::read(|typed| {
            eprint!("\r\x1b[2KJoin code: {}", shown(typed));
            let _ = io::stderr().flush();
        })?;
        eprintln!();
        code
    } else {
        first_line()?
    };
    normalise(&typed).ok_or_else(|| {
        Failure::new(
            "that isn't a join code. It's 12 letters and numbers, such as K7Q-F3M-XP9-D2H, with no I, L or O, and no 0 or 1.",
        )
    })
}

/// A secret without showing it, such as the key for a sign-in server that
/// isn't on Ember Cloud, or the first line of standard input. Spaces taken out.
pub fn read_secret(prompt: &str) -> Result<String, Failure> {
    let secret = if at_terminal() {
        eprint!("{prompt}");
        let _ = io::stderr().flush();
        let secret = Keys::read_hidden()?;
        eprintln!();
        secret
    } else {
        first_line()?
    };
    Ok(secret.chars().filter(|c| !c.is_whitespace()).collect())
}

/// A line a person types, shown as they type it. Only at a terminal.
pub fn ask(prompt: &str) -> Result<String, Failure> {
    eprint!("{prompt}");
    let _ = io::stderr().flush();
    let mut line = String::new();
    io::stdin()
        .lock()
        .read_line(&mut line)
        .map_err(|e| Failure::new(format!("couldn't read what was typed: {e}")))?;
    Ok(line.trim().to_owned())
}

fn first_line() -> Result<String, Failure> {
    let mut line = String::new();
    io::stdin()
        .lock()
        .take(8192)
        .read_line(&mut line)
        .map_err(|e| Failure::new(format!("couldn't read standard input: {e}")))?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// The terminal a key at a time, without echo, put back as it was however
/// this ends. Ctrl-C and Ctrl-D come through as keys, so that the terminal
/// is never left like this.
struct Keys {
    saved: Termios,
}

const CTRL_C: u8 = 0x03;
const CTRL_D: u8 = 0x04;
const CTRL_U: u8 = 0x15;
const BACKSPACE: u8 = 0x08;
const DELETE: u8 = 0x7f;
const ESCAPE: u8 = 0x1b;
const BELL: &str = "\x07";

impl Keys {
    fn open() -> Result<Self, Failure> {
        let stdin = rustix::stdio::stdin();
        let saved =
            termios::tcgetattr(stdin).map_err(|e| Failure::new(format!("couldn't use the terminal: {e}")))?;
        let mut raw = saved.clone();
        raw.local_modes.remove(LocalModes::ICANON | LocalModes::ECHO | LocalModes::ISIG | LocalModes::IEXTEN);
        raw.special_codes[SpecialCodeIndex::VMIN] = 1;
        raw.special_codes[SpecialCodeIndex::VTIME] = 0;
        termios::tcsetattr(stdin, OptionalActions::Flush, &raw)
            .map_err(|e| Failure::new(format!("couldn't use the terminal: {e}")))?;
        Ok(Self { saved })
    }

    fn next(&self) -> Result<u8, Failure> {
        let mut byte = [0u8];
        loop {
            match rustix::io::read(rustix::stdio::stdin().as_fd(), &mut byte) {
                Ok(0) => return Ok(CTRL_D),
                Ok(_) => return Ok(byte[0]),
                Err(rustix::io::Errno::INTR) => continue,
                Err(e) => return Err(Failure::new(format!("couldn't read the terminal: {e}"))),
            }
        }
    }

    /// Skips the rest of an escape sequence, such as an arrow key's.
    fn skip_escape(&self) -> Result<(), Failure> {
        if self.next()? == b'[' {
            while !(0x40..=0x7e).contains(&self.next()?) {}
        }
        Ok(())
    }

    /// A join code, with `show` called with what's typed so far after each key.
    fn read(show: impl Fn(&str)) -> Result<String, Failure> {
        let keys = Self::open()?;
        let mut typed = String::new();
        show(&typed);
        loop {
            match keys.next()? {
                CTRL_C | CTRL_D => return Err(Failure::cancelled()),
                b'\r' | b'\n' if typed.len() == LENGTH => return Ok(typed),
                b'\r' | b'\n' => eprint!("{BELL}"),
                BACKSPACE | DELETE => {
                    typed.pop();
                }
                CTRL_U => typed.clear(),
                ESCAPE => keys.skip_escape()?,
                key if key.is_ascii_alphanumeric() => {
                    let upper = char::from(key.to_ascii_uppercase());
                    if ALPHABET.contains(upper) && typed.len() < LENGTH {
                        typed.push(upper);
                    } else {
                        eprint!("{BELL}");
                    }
                }
                // Dashes, spaces, and the rest of a pasted en dash.
                _ => {}
            }
            show(&typed);
        }
    }

    fn read_hidden() -> Result<String, Failure> {
        let keys = Self::open()?;
        let mut typed = Vec::new();
        loop {
            match keys.next()? {
                CTRL_C => return Err(Failure::cancelled()),
                CTRL_D | b'\r' | b'\n' => break,
                BACKSPACE | DELETE => {
                    typed.pop();
                }
                CTRL_U => typed.clear(),
                ESCAPE => keys.skip_escape()?,
                key if typed.len() < 8192 => typed.push(key),
                _ => {}
            }
        }
        String::from_utf8(typed).map_err(|_| Failure::new("that isn't a key"))
    }
}

impl Drop for Keys {
    fn drop(&mut self) {
        let _ = termios::tcsetattr(rustix::stdio::stdin(), OptionalActions::Now, &self.saved);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_can_be_typed_any_way_but_must_be_whole() {
        for (typed, code) in [
            ("K7Q-F3M-XP9-D2H", Some("K7QF3MXP9D2H")),
            ("k7qf3mxp9d2h", Some("K7QF3MXP9D2H")),
            (" k7q f3m\txp9 d2h \n", Some("K7QF3MXP9D2H")),
            ("K7Q–F3M—XP9‐D2H", Some("K7QF3MXP9D2H")),
            ("K7Q-F3M-XP9-D2", None),
            ("K7Q-F3M-XP9-D2HH", None),
            ("K7Q-F3M-XP9-D2O", None),
            ("K7Q-F3M-XP9-D20", None),
            ("K7Q-F3M-XP9-D2I", None),
            ("K7Q-F3M-XP9-D2l", None),
            ("K7Q-F3M-XP9-D2é", None),
            ("", None),
        ] {
            assert_eq!(normalise(typed).as_deref(), code, "{typed:?}");
        }
    }

    #[test]
    fn a_code_is_shown_in_four_groups_as_its_typed() {
        assert_eq!(shown(""), "___ – ___ – ___ – ___");
        assert_eq!(shown("K7QF"), "K7Q – F__ – ___ – ___");
        assert_eq!(shown("K7QF3MXP9D2H"), "K7Q – F3M – XP9 – D2H");
    }

    #[test]
    fn the_alphabet_has_nothing_that_looks_like_anything_else() {
        assert_eq!(ALPHABET.len(), 31);
        assert!(!ALPHABET.contains(['I', 'L', 'O', '0', '1']));
    }
}
