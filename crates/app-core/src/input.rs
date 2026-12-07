//! Translate key presses into the bytes a terminal program expects.

use crate::term_state::KeyModes;

/// A key press, independent of any GUI toolkit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyInput {
    /// Key name as reported by the GUI (`"enter"`, `"up"`, `"a"`, …). On non-Latin layouts this is the ASCII equivalent.
    pub key: String,
    /// The character the key would type, if any (e.g. `"ב"` on a Hebrew layout).
    pub key_char: Option<String>,
    /// Control held.
    pub ctrl: bool,
    /// Alt / Option held.
    pub alt: bool,
    /// Shift held.
    pub shift: bool,
    /// Super / Cmd held.
    pub platform: bool,
}

/// Encode a key press for the running program.
///
/// Returns `None` for keys that should arrive through the platform text-input path instead
/// (plain or shifted printable characters) and for Super/Cmd combinations, which are reserved
/// for application shortcuts. The exception is Cmd+Left / Cmd+Right alone, which move to the start and end of the
/// line like in iTerm2 (Ctrl+A / Ctrl+E, which shells and Claude's prompt already understand).
pub fn encode_key(input: &KeyInput, modes: KeyModes) -> Option<Vec<u8>> {
    if input.platform {
        if input.ctrl || input.alt || input.shift {
            return None;
        }
        return match input.key.as_str() {
            "left" => Some(vec![0x01]),
            "right" => Some(vec![0x05]),
            _ => None,
        };
    }
    let m = modifier_param(input);
    let has_mods = m > 1;
    let kitty = modes.kitty_disambiguate;
    let bytes = match input.key.as_str() {
        "enter" if kitty && has_mods => csi_u(13, m),
        "enter" if input.shift || input.alt => b"\x1b\r".to_vec(),
        "enter" => b"\r".to_vec(),
        "tab" if kitty && has_mods => csi_u(9, m),
        "tab" if input.shift => b"\x1b[Z".to_vec(),
        "tab" => b"\t".to_vec(),
        "backspace" if kitty && has_mods => csi_u(127, m),
        "backspace" if input.ctrl => vec![0x08],
        "backspace" if input.alt => b"\x1b\x7f".to_vec(),
        "backspace" => vec![0x7f],
        "escape" if kitty => csi_u(27, m),
        "escape" => vec![0x1b],
        "up" => cursor_key('A', m, modes.app_cursor),
        "down" => cursor_key('B', m, modes.app_cursor),
        "right" => cursor_key('C', m, modes.app_cursor),
        "left" => cursor_key('D', m, modes.app_cursor),
        "home" => cursor_key('H', m, modes.app_cursor),
        "end" => cursor_key('F', m, modes.app_cursor),
        "insert" => tilde(2, m),
        "delete" => tilde(3, m),
        "pageup" => tilde(5, m),
        "pagedown" => tilde(6, m),
        "f1" => ss3_function('P', m),
        "f2" => ss3_function('Q', m),
        "f3" => ss3_function('R', m),
        "f4" => ss3_function('S', m),
        "f5" => tilde(15, m),
        "f6" => tilde(17, m),
        "f7" => tilde(18, m),
        "f8" => tilde(19, m),
        "f9" => tilde(20, m),
        "f10" => tilde(21, m),
        "f11" => tilde(23, m),
        "f12" => tilde(24, m),
        "space" => return encode_char(' ', input, kitty, m),
        name => {
            let mut chars = name.chars();
            let ch = chars.next()?;
            if chars.next().is_some() {
                return None;
            }
            return encode_char(ch, input, kitty, m);
        }
    };
    Some(bytes)
}

fn encode_char(ch: char, input: &KeyInput, kitty: bool, m: u8) -> Option<Vec<u8>> {
    if !input.ctrl && !input.alt {
        return None;
    }
    let ch = ch.to_ascii_lowercase();
    if kitty {
        return Some(csi_u(ch as u32, m));
    }
    if input.ctrl {
        let code = match ch {
            'a'..='z' => ch as u8 & 0x1f,
            ' ' | '@' | '2' => 0x00,
            '[' => 0x1b,
            '\\' => 0x1c,
            ']' => 0x1d,
            '/' => 0x1f,
            _ => return None,
        };
        let mut bytes = Vec::with_capacity(2);
        if input.alt {
            bytes.push(0x1b);
        }
        bytes.push(code);
        return Some(bytes);
    }
    let text = input.key_char.clone().unwrap_or_else(|| ch.to_string());
    Some([b"\x1b".as_slice(), text.as_bytes()].concat())
}

/// xterm modifier parameter: 1 + shift + 2·alt + 4·ctrl.
fn modifier_param(input: &KeyInput) -> u8 {
    1 + input.shift as u8 + 2 * input.alt as u8 + 4 * input.ctrl as u8
}

fn csi_u(code: u32, m: u8) -> Vec<u8> {
    if m > 1 { format!("\x1b[{code};{m}u") } else { format!("\x1b[{code}u") }.into_bytes()
}

/// The readline/Emacs bytes shells and Claude read for a Text editing action (`id` in `shortcuts::ACTIONS`), like
/// iTerm's "Natural Text Editing". `None` for the selection actions and anything else.
pub fn edit_bytes(id: &str) -> Option<&'static [u8]> {
    Some(match id {
        "lineStart" => b"\x01",
        "lineEnd" => b"\x05",
        "wordLeft" => b"\x1bb",
        "wordRight" => b"\x1bf",
        "deleteToLineStart" => b"\x15",
        "deleteToLineEnd" => b"\x0b",
        "deleteWordRight" => b"\x1bd",
        "undoEdit" => b"\x1f",
        // Claude's Ctrl+G: the prompt opens in an editor (VS Code when found), long pastes in full.
        "editPrompt" => b"\x07",
        _ => return None,
    })
}

/// `count` presses of → (← for a negative count).
pub fn arrow_presses(count: i32, app_cursor: bool) -> Vec<u8> {
    cursor_key(if count > 0 { 'C' } else { 'D' }, 1, app_cursor).repeat(count.unsigned_abs() as usize)
}

/// The keys that wrap a selection on the prompt in a pair when `typed` opens one (`"` `'` `` ` `` `(` `[` `{`): from
/// the cursor to the selection's start (`moves` reach its end, `length` characters long), the opening half, to the
/// end, the closing half.
pub fn wrap_selection(typed: &str, moves: i32, length: usize, app_cursor: bool) -> Option<Vec<u8>> {
    let close = closing_pair(typed)?;
    let length = length as i32;
    Some(
        [arrow_presses(moves - length, app_cursor), typed.into(), arrow_presses(length, app_cursor), close.into()]
            .concat(),
    )
}

/// The closing half of a pair `typed` opens: a quote closes itself, a bracket its match.
pub fn closing_pair(typed: &str) -> Option<&str> {
    Some(match typed {
        "\"" | "'" | "`" => typed,
        "(" => ")",
        "[" => "]",
        "{" => "}",
        _ => return None,
    })
}

/// Down arrows for a positive count, Up for a negative one.
pub fn row_presses(count: i32, app_cursor: bool) -> Vec<u8> {
    cursor_key(if count > 0 { 'B' } else { 'A' }, 1, app_cursor).repeat(count.unsigned_abs() as usize)
}

/// A list key on the prompt: a newline, Tab (a level down; `outline` numbers it `1.1.`) or Shift+Tab (a level up).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListKey {
    /// Shift/Option+Enter.
    Newline,
    /// Tab, or Option+Tab when `outline`.
    Indent {
        /// Number the new level `1.1.`.
        outline: bool,
    },
    /// Shift+Tab.
    Outdent,
}

/// What a list key does: erase this many characters, maybe start a new line, then type `text`.
#[derive(Debug, PartialEq, Eq)]
pub struct ListEdit {
    /// Backspaces first.
    pub erase: usize,
    /// Then a newline.
    pub newline: bool,
    /// Then this text.
    pub text: String,
}

const LEVEL: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Marker {
    Bullet(char),
    Number(u32),
    Outline(Vec<u32>),
    Letter(u32),
    Roman(u32),
}

struct Item {
    indent: usize,
    marker: Marker,
    close: char,
    empty: bool,
}

fn roman(mut n: u32) -> String {
    let digits = [(10, "x"), (9, "ix"), (5, "v"), (4, "iv"), (1, "i")];
    let mut out = String::new();
    for (value, text) in digits {
        while n >= value {
            out += text;
            n -= value;
        }
    }
    out
}

fn parse_roman(text: &str) -> Option<u32> {
    (1..40).find(|&n| roman(n) == text)
}

/// A list item line, its prompt sign or indent (two cells) already cut off.
fn item(line: &str) -> Option<Item> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    let (marker, rest) = line[indent..].split_once(' ')?;
    let mut close = '.';
    let marker = match marker.chars().collect::<Vec<_>>()[..] {
        [bullet @ ('-' | '*' | '•' | '◦')] => Marker::Bullet(bullet),
        _ => {
            let body = marker.strip_suffix(['.', ')'])?;
            close = marker.chars().last()?;
            let roman_level = indent / LEVEL % 3 == 2;
            if let Ok(n) = body.parse() {
                Marker::Number(n)
            } else if body.contains('.') && close == '.' {
                Marker::Outline(body.split('.').map(str::parse).collect::<Result<_, _>>().ok()?)
            } else if let Some(n) = parse_roman(body).filter(|_| roman_level || body.len() > 1) {
                Marker::Roman(n)
            } else if let [letter @ 'a'..='z'] = body.chars().collect::<Vec<_>>()[..] {
                Marker::Letter(letter as u32 - 'a' as u32 + 1)
            } else {
                return None;
            }
        }
    };
    Some(Item { indent, marker, close, empty: rest.trim().is_empty() })
}

impl Marker {
    fn next(&self) -> Marker {
        match self {
            Marker::Number(n) => Marker::Number(n + 1),
            Marker::Letter(n) => Marker::Letter((n + 1).min(26)),
            Marker::Roman(n) => Marker::Roman(n + 1),
            Marker::Outline(parts) => {
                let mut parts = parts.clone();
                *parts.last_mut().unwrap() += 1;
                Marker::Outline(parts)
            }
            bullet => bullet.clone(),
        }
    }

    fn child(&self, outline: bool, indent: usize) -> Marker {
        match self {
            Marker::Number(n) if outline => Marker::Outline(vec![*n, 1]),
            Marker::Outline(parts) if outline => Marker::Outline([parts.as_slice(), &[1]].concat()),
            Marker::Bullet(_) | Marker::Outline(_) => self.clone(),
            _ => [Marker::Number(1), Marker::Letter(1), Marker::Roman(1)][indent / LEVEL % 3].clone(),
        }
    }

    fn text(&self, close: char) -> String {
        match self {
            Marker::Bullet(bullet) => format!("{bullet} "),
            Marker::Number(n) => format!("{n}{close} "),
            Marker::Letter(n) => format!("{}{close} ", char::from(b'a' + (*n - 1) as u8)),
            Marker::Roman(n) => format!("{}{close} ", roman(*n)),
            Marker::Outline(parts) => format!("{}. ", parts.iter().map(u32::to_string).collect::<Vec<_>>().join(".")),
        }
    }
}

/// Claude wraps long input itself, so a row continues the one above when that row's text left no room for this
/// row's first word in `width` cells. Returns how many of the `above` rows join `line`, and the joined line.
pub fn join_wrapped(above: &[String], line: &str, width: usize) -> (usize, String) {
    let text = |row: &str| row.chars().skip(2).collect::<String>();
    let mut joined = line.to_string();
    let mut taken = 0;
    for row in above.iter().rev() {
        let rest = text(&joined);
        let word = rest.split(' ').next().unwrap_or_default().chars().count();
        let prev = text(row).trim_end().chars().count();
        if rest.starts_with(' ') || word == 0 || prev + 1 + word <= width.saturating_sub(4) {
            break;
        }
        joined = format!("{} {}", row.trim_end(), rest);
        taken += 1;
    }
    (taken, joined)
}

/// What `key` does at the end of the prompt line `line` (text up to the cursor), with the input box's rows `above`
/// it; each still starts with the prompt sign or the two-cell indent. Lists number `1.`, `a.`, `i.` by level, or
/// `1.1.` in outline; a newline continues the item, and on an empty one goes a level up or ends the list. `None`
/// leaves the key to the program.
pub fn list_edit(above: &[String], line: &str, key: ListKey) -> Option<ListEdit> {
    let cut = |line: &str| line.chars().skip(2).collect::<String>();
    let line = cut(line);
    let pad = |indent: usize| " ".repeat(indent);
    let Some(current) = item(&line) else {
        let indent = matches!(key, ListKey::Indent { outline: false })
            && (line.ends_with(' ') && !line.trim().is_empty() || line.is_empty() && !above.is_empty());
        return indent.then(|| ListEdit { erase: 0, newline: false, text: pad(LEVEL) });
    };
    let erase = line.chars().count();
    let items = || above.iter().rev().filter_map(|row| item(&cut(row)));
    let replace = |indent: usize, marker: Marker, close: char| {
        Some(ListEdit { erase, newline: false, text: pad(indent) + &marker.text(close) })
    };
    match key {
        ListKey::Newline if !current.empty => Some(ListEdit {
            erase: 0,
            newline: true,
            text: pad(current.indent) + &current.marker.next().text(current.close),
        }),
        ListKey::Newline if current.indent == 0 => Some(ListEdit { erase, newline: false, text: String::new() }),
        ListKey::Indent { outline } if current.empty => {
            let parent = items().find(|above| above.indent == current.indent);
            let (marker, close) =
                parent.map_or((current.marker, current.close), |parent| (parent.marker, parent.close));
            let indent = current.indent + LEVEL;
            replace(indent, marker.child(outline, indent), close)
        }
        ListKey::Outdent | ListKey::Newline if current.empty && current.indent > 0 => {
            match items().find(|above| above.indent < current.indent) {
                Some(parent) => replace(parent.indent, parent.marker.next(), parent.close),
                None => replace(current.indent.saturating_sub(LEVEL), current.marker, current.close),
            }
        }
        _ => None,
    }
}

fn cursor_key(letter: char, m: u8, app_cursor: bool) -> Vec<u8> {
    if m > 1 {
        format!("\x1b[1;{m}{letter}")
    } else if app_cursor {
        format!("\x1bO{letter}")
    } else {
        format!("\x1b[{letter}")
    }
    .into_bytes()
}

fn tilde(number: u8, m: u8) -> Vec<u8> {
    if m > 1 { format!("\x1b[{number};{m}~") } else { format!("\x1b[{number}~") }.into_bytes()
}

fn ss3_function(letter: char, m: u8) -> Vec<u8> {
    if m > 1 { format!("\x1b[1;{m}{letter}") } else { format!("\x1bO{letter}") }.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    const LEGACY: KeyModes = KeyModes { app_cursor: false, kitty_disambiguate: false };
    const APP_CURSOR: KeyModes = KeyModes { app_cursor: true, kitty_disambiguate: false };
    const KITTY: KeyModes = KeyModes { app_cursor: false, kitty_disambiguate: true };

    fn key(name: &str, mods: &str) -> KeyInput {
        KeyInput {
            key: name.into(),
            key_char: (name.chars().count() == 1).then(|| name.to_string()),
            ctrl: mods.contains('c'),
            alt: mods.contains('a'),
            shift: mods.contains('s'),
            platform: mods.contains('p'),
        }
    }

    fn enc(name: &str, mods: &str, modes: KeyModes) -> Option<Vec<u8>> {
        encode_key(&key(name, mods), modes)
    }

    #[test]
    fn join_wrapped_rows() {
        let above = ["> 1. one".to_string(), "  2. a long item that fills the row".to_string()];
        assert_eq!(join_wrapped(&above, "  wrapped", 40), (1, "  2. a long item that fills the row wrapped".into()));
        assert_eq!(join_wrapped(&above, "  next", 80), (0, "  next".into()));
        assert_eq!(join_wrapped(&above, "    nested", 40), (0, "    nested".into()));
    }

    #[test]
    fn enter_variants() {
        assert_eq!(enc("enter", "", LEGACY), Some(b"\r".to_vec()));
        assert_eq!(enc("enter", "s", LEGACY), Some(b"\x1b\r".to_vec()));
        assert_eq!(enc("enter", "a", LEGACY), Some(b"\x1b\r".to_vec()));
        assert_eq!(enc("enter", "", KITTY), Some(b"\r".to_vec()));
        assert_eq!(enc("enter", "s", KITTY), Some(b"\x1b[13;2u".to_vec()));
    }

    #[test]
    fn tab_backspace_escape() {
        assert_eq!(enc("tab", "", LEGACY), Some(b"\t".to_vec()));
        assert_eq!(enc("tab", "s", LEGACY), Some(b"\x1b[Z".to_vec()));
        assert_eq!(enc("tab", "s", KITTY), Some(b"\x1b[9;2u".to_vec()));
        assert_eq!(enc("backspace", "", LEGACY), Some(vec![0x7f]));
        assert_eq!(enc("backspace", "c", LEGACY), Some(vec![0x08]));
        assert_eq!(enc("backspace", "a", LEGACY), Some(b"\x1b\x7f".to_vec()));
        assert_eq!(enc("backspace", "c", KITTY), Some(b"\x1b[127;5u".to_vec()));
        assert_eq!(enc("escape", "", LEGACY), Some(vec![0x1b]));
        assert_eq!(enc("escape", "", KITTY), Some(b"\x1b[27u".to_vec()));
    }

    #[test]
    fn arrows_and_navigation() {
        assert_eq!(enc("up", "", LEGACY), Some(b"\x1b[A".to_vec()));
        assert_eq!(enc("up", "", APP_CURSOR), Some(b"\x1bOA".to_vec()));
        assert_eq!(enc("left", "c", LEGACY), Some(b"\x1b[1;5D".to_vec()));
        assert_eq!(enc("right", "s", APP_CURSOR), Some(b"\x1b[1;2C".to_vec()));
        assert_eq!(enc("home", "", LEGACY), Some(b"\x1b[H".to_vec()));
        assert_eq!(enc("end", "", APP_CURSOR), Some(b"\x1bOF".to_vec()));
        assert_eq!(enc("pageup", "", LEGACY), Some(b"\x1b[5~".to_vec()));
        assert_eq!(enc("delete", "c", LEGACY), Some(b"\x1b[3;5~".to_vec()));
        assert_eq!(enc("f1", "", LEGACY), Some(b"\x1bOP".to_vec()));
        assert_eq!(enc("f5", "", LEGACY), Some(b"\x1b[15~".to_vec()));
        assert_eq!(enc("f12", "s", LEGACY), Some(b"\x1b[24;2~".to_vec()));
    }

    #[test]
    fn editing_actions_become_readline_bytes() {
        assert_eq!(edit_bytes("lineStart"), Some(&b"\x01"[..]));
        assert_eq!(edit_bytes("wordRight"), Some(&b"\x1bf"[..]));
        assert_eq!(edit_bytes("undoEdit"), Some(&b"\x1f"[..]));
        assert_eq!(edit_bytes("selectLine"), None, "selection is drawn here, not sent");
        let editing = crate::shortcuts::ACTIONS.iter().filter(|a| a.group == crate::shortcuts::Group::Editing);
        assert!(
            editing.clone().all(|a| edit_bytes(a.id).is_some() || a.id.starts_with("select") || a.id.contains("aste"))
        );
    }

    #[test]
    fn a_pair_wraps_the_selection_and_other_keys_do_not() {
        assert_eq!(wrap_selection("(", -1, 2, false), Some(b"\x1b[D\x1b[D\x1b[D(\x1b[C\x1b[C)".to_vec()));
        assert_eq!(wrap_selection("\"", 0, 1, false), Some(b"\x1b[D\"\x1b[C\"".to_vec()));
        assert_eq!(wrap_selection("a", 0, 1, false), None);
    }

    #[test]
    fn arrow_presses_repeat_the_cursor_key() {
        assert_eq!(arrow_presses(2, false), b"\x1b[C\x1b[C".to_vec());
        assert_eq!(arrow_presses(-1, true), b"\x1bOD".to_vec());
    }

    #[test]
    fn control_and_alt_characters() {
        assert_eq!(enc("c", "c", LEGACY), Some(vec![0x03]));
        assert_eq!(enc("r", "c", LEGACY), Some(vec![0x12]));
        assert_eq!(enc("space", "c", LEGACY), Some(vec![0x00]));
        assert_eq!(enc("[", "c", LEGACY), Some(vec![0x1b]));
        assert_eq!(enc("x", "a", LEGACY), Some(b"\x1bx".to_vec()));
        assert_eq!(enc("c", "ca", LEGACY), Some(vec![0x1b, 0x03]));
        assert_eq!(enc("c", "c", KITTY), Some(b"\x1b[99;5u".to_vec()));
        assert_eq!(enc("x", "a", KITTY), Some(b"\x1b[120;3u".to_vec()));
    }

    #[test]
    fn ctrl_on_hebrew_layout_uses_ascii_key() {
        let input = KeyInput {
            key: "c".into(),
            key_char: Some("ב".into()),
            ctrl: true,
            alt: false,
            shift: false,
            platform: false,
        };
        assert_eq!(encode_key(&input, LEGACY), Some(vec![0x03]));
    }

    #[test]
    fn text_and_platform_keys_are_not_encoded() {
        assert_eq!(enc("a", "", LEGACY), None);
        assert_eq!(enc("a", "s", LEGACY), None);
        assert_eq!(enc("space", "", LEGACY), None);
        assert_eq!(enc("c", "p", LEGACY), None);
        assert_eq!(enc("enter", "p", LEGACY), None);
        assert_eq!(enc("up", "p", LEGACY), None);
    }

    #[test]
    fn cmd_left_and_right_go_to_line_start_and_end() {
        assert_eq!(enc("left", "p", LEGACY), Some(vec![0x01]));
        assert_eq!(enc("right", "p", LEGACY), Some(vec![0x05]));
        assert_eq!(enc("left", "p", KITTY), Some(vec![0x01]));
        // With another modifier they stay application shortcuts (pane focus is Cmd+Alt+arrows).
        assert_eq!(enc("left", "pa", LEGACY), None);
        assert_eq!(enc("right", "ps", LEGACY), None);
        assert_eq!(enc("left", "pc", LEGACY), None);
    }

    #[test]
    fn list_items_continue_and_end() {
        let next = |line: &str| list_edit(&[], line, ListKey::Newline);
        let typed = |text: &str| Some(ListEdit { erase: 0, newline: true, text: text.into() });
        assert_eq!(next("> 1. buy milk"), typed("2. "));
        assert_eq!(next("  9) ok"), typed("10) "));
        assert_eq!(next("❯ - a"), typed("- "));
        assert_eq!(next("❯\u{a0}1. foo"), typed("2. "), "as Claude draws it");
        assert_eq!(next("  • שלום"), typed("• "));
        assert_eq!(next("     b. x"), typed("   c. "));
        assert_eq!(next("        ii. x"), typed("      iii. "));
        assert_eq!(next("     1.2. x"), typed("   1.3. "));
        assert_eq!(next("  3. "), Some(ListEdit { erase: 3, newline: false, text: String::new() }));
        assert_eq!(next("> fix 1. bug"), None);
        assert_eq!(next("> hello"), None);
        assert_eq!(next("> 1."), None);
    }

    #[test]
    fn tab_and_shift_tab_move_an_empty_item_between_levels() {
        let rows = |rows: &[&str]| rows.iter().map(|row| row.to_string()).collect::<Vec<_>>();
        let edit = |erase, text: &str| Some(ListEdit { erase, newline: false, text: text.into() });
        let above = rows(&["❯ 1. fruit"]);
        assert_eq!(list_edit(&above, "  2. ", ListKey::Indent { outline: false }), edit(3, "   a. "));
        assert_eq!(list_edit(&above, "  2. ", ListKey::Indent { outline: true }), edit(3, "   1.1. "));
        let above = rows(&["❯ 1. fruit", "     a. apple", "        i. green"]);
        assert_eq!(list_edit(&above, "        ii. ", ListKey::Outdent), edit(10, "   b. "));
        assert_eq!(list_edit(&above, "     b. ", ListKey::Outdent), edit(6, "2. "), "back to the first level");
        assert_eq!(list_edit(&above, "     b. ", ListKey::Newline), edit(6, "2. "), "Enter on an empty item too");
        assert_eq!(list_edit(&above, "  2. ", ListKey::Outdent), None, "Shift+Tab stays Claude's at the top");
        assert_eq!(list_edit(&above, "  2. x", ListKey::Indent { outline: false }), None);
        assert_eq!(list_edit(&[], "> some text ", ListKey::Indent { outline: false }), edit(0, "   "));
        assert_eq!(list_edit(&[], "> @src/ma", ListKey::Indent { outline: false }), None, "Tab completes");
        assert_eq!(list_edit(&[], "> ", ListKey::Indent { outline: false }), None);
    }
}
