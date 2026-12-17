//! Terminal emulator state for one pane, wrapping `alacritty_terminal`.

use std::sync::{Arc, Mutex};

use alacritty_terminal::Term;
use alacritty_terminal::event::{Event, EventListener, WindowSize};
use alacritty_terminal::grid::{Dimensions, Scroll};
use alacritty_terminal::index::{Boundary, Column, Line, Point, Side};
use alacritty_terminal::selection::{Selection, SelectionType};
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::term::color::Colors;
use alacritty_terminal::term::{ClipboardType, Config, TermMode};
use alacritty_terminal::vte::ansi::{Color, CursorShape, NamedColor, Processor, Rgb as VteRgb};

use crate::palette::{DARK, Palette};
use crate::snapshot::{CellStyle, CellView, CursorView, Rgb, ScreenSnapshot};

/// How far a Shift+arrow moves the moving end of a prompt selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// One character (Shift+arrow).
    Char,
    /// To a word's edge (Shift+Option+arrow).
    Word,
    /// To the line's start or end (Shift+Cmd+arrow).
    Line,
}

/// Keyboard-relevant terminal modes set by the running program.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct KeyModes {
    /// DECCKM: arrow keys send `ESC O x` instead of `ESC [ x`.
    pub app_cursor: bool,
    /// Kitty keyboard protocol "disambiguate escape codes" flag.
    pub kitty_disambiguate: bool,
}

/// Mouse-wheel-relevant terminal modes set by the running program.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ScrollModes {
    /// Alternate screen is active.
    pub alt_screen: bool,
    /// Wheel should become arrow keys on the alternate screen.
    pub alternate_scroll: bool,
    /// The program wants mouse events.
    pub mouse_report: bool,
    /// Mouse events use SGR encoding.
    pub sgr_mouse: bool,
    /// Report motion while a button is held (1002).
    pub mouse_drag: bool,
    /// Report all motion (1003).
    pub mouse_motion: bool,
    /// DECCKM application cursor keys.
    pub app_cursor: bool,
}

type ColorFormatter = Arc<dyn Fn(VteRgb) -> String + Send + Sync>;
type SizeFormatter = Arc<dyn Fn(WindowSize) -> String + Send + Sync>;

/// A reply the terminal owes the program, in the order it was requested.
enum Reply {
    Text(String),
    Color(usize, ColorFormatter),
    TextAreaSize(SizeFormatter),
}

#[derive(Clone)]
pub(crate) struct Listener {
    replies: Arc<Mutex<Vec<Reply>>>,
    title: Arc<Mutex<Option<String>>>,
    clipboard: Arc<Mutex<Vec<String>>>,
}

impl EventListener for Listener {
    fn send_event(&self, event: Event) {
        let reply = match event {
            Event::PtyWrite(text) => Reply::Text(text),
            Event::ColorRequest(index, format) => Reply::Color(index, format),
            Event::TextAreaSizeRequest(format) => Reply::TextAreaSize(format),
            Event::Title(title) => {
                *self.title.lock().unwrap() = Some(title);
                return;
            }
            Event::ClipboardStore(ClipboardType::Clipboard, text) => {
                self.clipboard.lock().unwrap().push(text);
                return;
            }
            Event::ResetTitle => {
                *self.title.lock().unwrap() = None;
                return;
            }
            _ => return,
        };
        self.replies.lock().unwrap().push(reply);
    }
}

struct GridSize {
    cols: usize,
    rows: usize,
}

impl Dimensions for GridSize {
    fn total_lines(&self) -> usize {
        self.rows
    }
    fn screen_lines(&self) -> usize {
        self.rows
    }
    fn columns(&self) -> usize {
        self.cols
    }
}

/// One pane's terminal: parser, grid, scrollback, modes, and selection.
pub struct TermState {
    pub(crate) term: Term<Listener>,
    parser: Processor,
    replies: Arc<Mutex<Vec<Reply>>>,
    title: Arc<Mutex<Option<String>>>,
    clipboard: Arc<Mutex<Vec<String>>>,
    palette: Palette,
    cell_size: (u16, u16),
    /// Where the last selection started, for Shift-click.
    anchor: Option<(Point, Side)>,
    /// `anchor` is a click the program took (`note_click`), not the start of a selection.
    program_click: bool,
    /// The selection's moving end, for Shift+arrows.
    focus: Option<Point>,
    /// The program keeps its cursor at the prompt's caret in the alternate screen too (fullscreen Claude).
    alt_prompt: bool,
}

impl TermState {
    /// Create an empty terminal of the given size with kitty keyboard support enabled.
    pub fn new(cols: u16, rows: u16) -> Self {
        Self::with_config(cols, rows, Config { kitty_keyboard: true, ..Config::default() })
    }

    /// Like `new`, keeping `lines` lines of scrollback.
    pub fn with_scrollback(cols: u16, rows: u16, lines: usize) -> Self {
        Self::with_config(cols, rows, Config { kitty_keyboard: true, scrolling_history: lines, ..Config::default() })
    }

    fn with_config(cols: u16, rows: u16, config: Config) -> Self {
        let replies = Arc::new(Mutex::new(Vec::new()));
        let title = Arc::new(Mutex::new(None));
        let clipboard = Arc::new(Mutex::new(Vec::new()));
        let listener = Listener { replies: replies.clone(), title: title.clone(), clipboard: clipboard.clone() };
        let size = GridSize { cols: cols as usize, rows: rows as usize };
        TermState {
            term: Term::new(config, &size, listener),
            parser: Processor::new(),
            replies,
            title,
            clipboard,
            palette: DARK,
            cell_size: (0, 0),
            anchor: None,
            program_click: false,
            focus: None,
            alt_prompt: false,
        }
    }

    /// Treat the cursor as the prompt's caret in the alternate screen too.
    pub fn set_alt_prompt(&mut self, on: bool) {
        self.alt_prompt = on;
    }

    /// Use `palette` from now on, including for color query answers.
    pub fn set_palette(&mut self, palette: Palette) {
        self.palette = palette;
    }

    /// Feed program output into the terminal.
    pub fn feed(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
    }

    /// Take the bytes the terminal wants written back to the program (replies to queries).
    pub fn take_pty_writes(&mut self) -> Vec<u8> {
        let replies = std::mem::take(&mut *self.replies.lock().unwrap());
        let mut bytes = Vec::new();
        for reply in replies {
            let text = match reply {
                Reply::Text(text) => text,
                Reply::Color(index, format) => {
                    let color = self.term.colors()[index].unwrap_or_else(|| {
                        let rgb = self.default_color(index);
                        VteRgb { r: rgb.r, g: rgb.g, b: rgb.b }
                    });
                    format(color)
                }
                Reply::TextAreaSize(format) => format(WindowSize {
                    num_lines: self.term.screen_lines() as u16,
                    num_cols: self.term.columns() as u16,
                    cell_width: self.cell_size.0,
                    cell_height: self.cell_size.1,
                }),
            };
            bytes.extend_from_slice(text.as_bytes());
        }
        bytes
    }

    /// Palette color for an OSC color index: 0–255 indexed, 256 foreground, 257 background, 258 cursor.
    fn default_color(&self, index: usize) -> Rgb {
        match index {
            0..=255 => self.palette.indexed(index as u8),
            256 => self.palette.foreground,
            257 => self.palette.background,
            258 => self.palette.cursor,
            _ => self.palette.foreground,
        }
    }

    /// Take the texts programs asked to copy to the clipboard (OSC 52), oldest first.
    pub fn take_clipboard_stores(&mut self) -> Vec<String> {
        std::mem::take(&mut *self.clipboard.lock().unwrap())
    }

    /// Window title set by the program (OSC 0/2), if any.
    pub fn title(&self) -> Option<String> {
        self.title.lock().unwrap().clone()
    }

    /// Change the grid size.
    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.term.resize(GridSize { cols: cols as usize, rows: rows as usize });
    }

    /// Record the cell size in pixels, used to answer text-area size queries.
    pub fn set_cell_size(&mut self, width: u16, height: u16) {
        self.cell_size = (width, height);
    }

    /// Modes that affect key encoding.
    pub fn key_modes(&self) -> KeyModes {
        let mode = self.term.mode();
        KeyModes {
            app_cursor: mode.contains(TermMode::APP_CURSOR),
            kitty_disambiguate: mode.contains(TermMode::DISAMBIGUATE_ESC_CODES),
        }
    }

    /// Modes that affect mouse-wheel handling.
    pub fn scroll_modes(&self) -> ScrollModes {
        let mode = self.term.mode();
        ScrollModes {
            alt_screen: mode.contains(TermMode::ALT_SCREEN),
            alternate_scroll: mode.contains(TermMode::ALTERNATE_SCROLL),
            mouse_report: mode.intersects(TermMode::MOUSE_MODE),
            sgr_mouse: mode.contains(TermMode::SGR_MOUSE),
            mouse_drag: mode.contains(TermMode::MOUSE_DRAG),
            mouse_motion: mode.contains(TermMode::MOUSE_MOTION),
            app_cursor: mode.contains(TermMode::APP_CURSOR),
        }
    }

    /// Whether the program enabled bracketed paste.
    pub fn bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    /// Scroll the viewport; positive moves towards older output.
    pub fn scroll_viewport(&mut self, lines: i32) {
        self.term.scroll_display(Scroll::Delta(lines));
    }

    /// Lines of scrollback above the screen and how many of them the viewport is scrolled up by.
    pub fn scroll_extent(&self) -> (usize, usize) {
        let grid = self.term.grid();
        (grid.history_size(), grid.display_offset())
    }

    /// Scroll the viewport to `offset` lines above the live output.
    pub fn scroll_to_offset(&mut self, offset: usize) {
        let (_, current) = self.scroll_extent();
        self.scroll_viewport(offset as i32 - current as i32);
    }

    /// Whether the program is on the alternate screen, which has no scrollback.
    pub fn alt_screen(&self) -> bool {
        self.term.mode().contains(TermMode::ALT_SCREEN)
    }

    /// Jump the viewport back to live output.
    pub fn scroll_to_bottom(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    /// Begin a selection at a viewport cell.
    pub fn start_selection(&mut self, col: u16, row: u16, right_half: bool) {
        self.start_selection_by(col, row, right_half, 1, false);
    }

    /// Begin a selection at a viewport cell by the click count: characters, the word there (double), its line
    /// (triple); or a rectangle of columns (`block`, Option-drag).
    pub fn start_selection_by(&mut self, col: u16, row: u16, right_half: bool, clicks: usize, block: bool) {
        let kind = match clicks {
            _ if block => SelectionType::Block,
            2 => SelectionType::Semantic,
            3.. => SelectionType::Lines,
            _ => SelectionType::Simple,
        };
        let point = self.viewport_point(col, row);
        self.anchor = Some((point, side(right_half)));
        self.program_click = false;
        self.focus = Some(point);
        self.term.selection = Some(Selection::new(kind, point, side(right_half)));
    }

    /// Select everything: the scrollback and the screen.
    pub fn select_all(&mut self) {
        let (start, end) = (Point::new(self.term.topmost_line(), Column(0)), self.last_cell());
        self.term.selection = Some(Selection::new(SelectionType::Simple, start, Side::Left));
        self.stretch_to(end, Side::Right);
    }

    /// Shift+arrows on a mouse selection, anywhere in the scrollback: move its moving end by `reach`, forward or back.
    /// `false` without a selection.
    pub fn stretch_selection(&mut self, reach: Reach, forward: bool) -> bool {
        let Some(focus) = self.focus.filter(|_| self.term.selection.is_some()) else { return false };
        let step = |point: Point| -> Point {
            if forward { point.add(&self.term, Boundary::Grid, 1) } else { point.sub(&self.term, Boundary::Grid, 1) }
        };
        let blank = |point: Point| self.term.grid()[point].c.is_whitespace();
        let to = match reach {
            Reach::Char => step(focus),
            Reach::Line => Point::new(focus.line, if forward { self.term.last_column() } else { Column(0) }),
            Reach::Word => {
                let mut point = step(focus);
                while blank(point) && point != step(point) {
                    point = step(point);
                }
                if forward { self.term.semantic_search_right(point) } else { self.term.semantic_search_left(point) }
            }
        };
        self.stretch_to(to, if forward { Side::Right } else { Side::Left });
        true
    }

    /// Shift+Up/Down on a mouse selection: move its moving end a line up or down. `false` without a selection.
    pub fn stretch_selection_rows(&mut self, down: bool) -> bool {
        let Some(focus) = self.focus.filter(|_| self.term.selection.is_some()) else { return false };
        let line: Line = if down { focus.line + 1 } else { focus.line - 1 };
        let line = line.clamp(self.term.topmost_line(), self.term.bottommost_line());
        self.stretch_to(Point::new(line, focus.column), if down { Side::Right } else { Side::Left });
        true
    }

    fn stretch_to(&mut self, point: Point, side: Side) {
        if let Some(selection) = self.term.selection.as_mut() {
            selection.update(point, side);
            self.focus = Some(point);
            self.term.scroll_to_point(point);
        }
    }

    fn last_cell(&self) -> Point {
        Point::new(self.term.bottommost_line(), self.term.last_column())
    }

    /// Shift-click: stretch the selection, or select from where the last one started, to a viewport cell; a column
    /// block when `block`. `false` when there is nothing to stretch from.
    pub fn extend_selection(&mut self, col: u16, row: u16, right_half: bool, block: bool) -> bool {
        if self.term.selection.is_none() {
            let Some((point, side)) = self.anchor else { return false };
            self.term.selection = Some(Selection::new(SelectionType::Simple, point, side));
        }
        if let Some(selection) = self.term.selection.as_mut().filter(|_| block) {
            selection.ty = SelectionType::Block;
        }
        self.update_selection(col, row, right_half);
        true
    }

    /// Select the next match of `query` (plain text, case-insensitive unless it has a capital) and scroll to it:
    /// older (up) or newer than the current selection, or the newest one when `fresh`. False when none.
    pub fn find(&mut self, query: &str, older: bool, fresh: bool) -> bool {
        use alacritty_terminal::index::Direction;
        use alacritty_terminal::term::search::RegexSearch;
        let Ok(mut regex) = RegexSearch::new(&regex::escape(query)) else { return false };
        let current = self.term.selection.as_ref().and_then(|selection| selection.to_range(&self.term));
        let (origin, side) = match current.filter(|_| !fresh) {
            Some(range) if older => (range.start.sub(&self.term, Boundary::None, 1), Side::Right),
            Some(range) => (range.end.add(&self.term, Boundary::None, 1), Side::Left),
            None => (self.last_cell(), Side::Right),
        };
        let direction = if older || fresh || current.is_none() { Direction::Left } else { Direction::Right };
        let Some(found) = self.term.search_next(&mut regex, origin, direction, side, None) else { return false };
        let mut selection = Selection::new(SelectionType::Simple, *found.start(), Side::Left);
        selection.update(*found.end(), Side::Right);
        self.term.selection = Some(selection);
        self.term.scroll_to_point(*found.start());
        true
    }

    /// Extend the current selection to a viewport cell.
    pub fn update_selection(&mut self, col: u16, row: u16, right_half: bool) {
        let point = self.viewport_point(col, row);
        if let Some(selection) = self.term.selection.as_mut() {
            selection.update(point, side(right_half));
            self.focus = Some(point);
        }
    }

    /// Remove any selection.
    pub fn clear_selection(&mut self) {
        self.term.selection = None;
    }

    /// Selected text in logical order, or `None` when nothing is selected.
    pub fn selection_text(&self) -> Option<String> {
        self.term.selection_to_string().filter(|text| !text.is_empty())
    }

    /// Text of a viewport row, one char per cell (wide-char spacers become spaces), trailing spaces trimmed.
    pub fn row_text(&self, row: u16) -> String {
        let line = Line(row as i32 - self.term.grid().display_offset() as i32);
        let grid_row = &self.term.grid()[line];
        let text: String = (0..self.term.columns())
            .map(|col| {
                let cell = &grid_row[Column(col)];
                if cell.flags.contains(Flags::WIDE_CHAR_SPACER) { ' ' } else { cell.c }
            })
            .collect();
        text.trim_end().to_string()
    }

    /// The viewport's size: (columns, rows).
    pub fn grid_size(&self) -> (usize, usize) {
        (self.term.columns(), self.term.screen_lines())
    }

    /// Viewport `(col, row)` of the cursor, if it is visible on screen.
    pub fn cursor_cell(&self) -> Option<(usize, usize)> {
        let point = self.term.grid().cursor.point;
        let row = point.line.0 + self.term.grid().display_offset() as i32;
        (0..self.term.screen_lines() as i32).contains(&row).then_some((point.column.0, row as usize))
    }

    /// How many characters the cursor must move to reach viewport cell `(col, row)`, negative for left. Only at a
    /// prompt (main screen, not scrolled back) and on the cursor's line, soft-wrapped rows included; a cell past the
    /// line's text means its end. `None` when it cannot or need not move.
    pub fn cursor_moves_to(&self, col: u16, row: u16) -> Option<i32> {
        let cursor = self.prompt_cursor()?;
        let steps = self.steps(cursor, (row as usize, self.clamp_to_text(row as usize, col as usize)))?;
        (steps != 0).then_some(steps)
    }

    /// A selection on the prompt's line, as an edit: the cursor moves this many characters to the selection's end,
    /// then this many Backspaces delete it. `None` without a selection there.
    pub fn prompt_selection_edit(&self) -> Option<(i32, usize)> {
        let cursor = self.prompt_cursor()?;
        let range = self.term.selection.as_ref()?.to_range(&self.term)?;
        let (start, end) = (range.start, range.end);
        if start.line.0 < 0 {
            return None;
        }
        let start = (start.line.0 as usize, self.clamp_to_text(start.line.0 as usize, start.column.0));
        let end = (end.line.0 as usize, self.clamp_to_text(end.line.0 as usize, end.column.0 + 1));
        let (moves, length) = (self.steps(cursor, end)?, self.steps(start, end)?);
        (length > 0).then_some((moves, length as usize))
    }

    /// The prompt line's cells (`(row, col)`): from the start of its first (soft-wrapped) row to the end of its text.
    pub fn prompt_line(&self) -> Option<((usize, usize), (usize, usize))> {
        let (row, _) = self.prompt_cursor()?;
        let cols = self.term.columns();
        let wraps = |row: usize| self.term.grid()[Line(row as i32)][Column(cols - 1)].flags.contains(Flags::WRAPLINE);
        let first = (0..row).rev().take_while(|&above| wraps(above)).last().unwrap_or(row);
        let last = (row..self.term.screen_lines() - 1).find(|&below| !wraps(below)).unwrap_or(row);
        Some(((first, 0), (last, self.clamp_to_text(last, cols))))
    }

    /// Claude's whole input box (between its `─` rules), as `prompt_line` gives one line: the first row's start to
    /// the end of the last row's text. `None` outside such a box.
    pub fn prompt_box(&self) -> Option<((usize, usize), (usize, usize))> {
        let rows = self.input_box_rows()?;
        let ruled = rows.start > 0 && rows.end < self.term.screen_lines();
        let last = rows.clone().rev().find(|&row| !self.row_text(row as u16).trim().is_empty()).filter(|_| ruled)?;
        Some(((rows.start, 0), (last, self.clamp_to_text(last, self.term.columns()))))
    }

    /// The prompt line's text up to the cursor, when the cursor is at its end.
    pub fn prompt_text_at_end(&self) -> Option<String> {
        let (_, end) = self.prompt_line()?;
        (self.prompt_cursor()? == end).then(|| self.prompt_text_to_cursor()).flatten()
    }

    /// The rows of Claude's input box: between the `─` rules above and below the prompt cursor.
    pub fn input_box_text(&self) -> Option<String> {
        Some(self.input_box_rows()?.map(|row| self.row_text(row as u16) + "\n").collect())
    }

    /// The rows of Claude's input box above the cursor's.
    pub fn input_box_rows_above(&self) -> Vec<String> {
        let (Some(rows), Some((cursor, _))) = (self.input_box_rows(), self.prompt_cursor()) else { return Vec::new() };
        (rows.start..cursor).map(|row| self.row_text(row as u16)).collect()
    }

    fn input_box_rows(&self) -> Option<std::ops::Range<usize>> {
        let (row, _) = self.prompt_cursor()?;
        let rule = |row: usize| self.row_text(row as u16).starts_with('─');
        let top = (0..row).rev().find(|&above| rule(above)).map_or(0, |above| above + 1);
        let bottom = (row..self.term.screen_lines()).find(|&below| rule(below)).unwrap_or(self.term.screen_lines());
        Some(top..bottom)
    }

    /// Up/Down presses (negative up), then characters, that reach a cell on another row of Claude's input box.
    pub fn box_moves_to(&self, col: u16, row: u16) -> Option<(i32, i32)> {
        let cursor = self.prompt_cursor()?;
        let (rows, chars, _) =
            self.box_path(cursor, (row as usize, col as usize), (0, 0)).filter(|_| row as usize != cursor.0)?;
        Some((rows, chars))
    }

    /// A selection over several rows of Claude's input box, to wrap: the moves (rows, then characters) from the cursor
    /// to just past its end, then, once one character is typed there, on to its start.
    pub fn box_selection_moves(&self) -> Option<((i32, i32), (i32, i32))> {
        let cursor = self.prompt_cursor()?;
        let range = self.term.selection.as_ref()?.to_range(&self.term)?;
        if range.start.line.0 < 0 || range.start.line == range.end.line {
            return None;
        }
        let (start, end) =
            ((range.start.line.0 as usize, range.start.column.0), (range.end.line.0 as usize, range.end.column.0 + 1));
        let (rows, chars, col) = self.box_path(cursor, end, (0, 0))?;
        let (back_rows, back_chars, _) = self.box_path((end.0, col + 1), start, (end.0, 1))?;
        Some(((rows, chars), (back_rows, back_chars)))
    }

    /// A selection in Claude's input box that `prompt_selection_edit` cannot reach (another row, or several), as an
    /// edit: the moves (rows, then characters) from the cursor to just past its end, then this many Backspaces delete
    /// it. Each row break inside it counts as one character, the newline or the space Claude wrapped at.
    pub fn box_selection_edit(&self) -> Option<((i32, i32), usize)> {
        const INDENT: usize = 2;
        let cursor = self.prompt_cursor()?;
        let range = self.term.selection.as_ref()?.to_range(&self.term)?;
        if range.start.line.0 < 0 {
            return None;
        }
        let rows = self.input_box_rows()?;
        let (start_row, end_row) = (range.start.line.0 as usize, range.end.line.0 as usize);
        if !rows.contains(&start_row) || !rows.contains(&end_row) {
            return None;
        }
        let text_end = |row: usize| self.clamp_to_text(row, self.term.columns()).max(INDENT);
        let start = range.start.column.0.clamp(INDENT, text_end(start_row));
        let end = (range.end.column.0 + 1).clamp(INDENT, text_end(end_row));
        let length = if start_row == end_row {
            self.chars_in_row(start_row, start..end)
        } else {
            self.chars_in_row(start_row, start..text_end(start_row))
                + (start_row + 1..end_row).map(|row| self.chars_in_row(row, INDENT..text_end(row))).sum::<usize>()
                + self.chars_in_row(end_row, INDENT..end)
                + (end_row - start_row)
        };
        let (rows, chars, _) = self.box_path(cursor, (end_row, end), (0, 0))?;
        (length > 0).then_some(((rows, chars), length))
    }

    /// Shift+Up/Down on a selection inside Claude's input box: its moving end goes one row up or down, keeping its
    /// column, and never leaves the box: past the first row it stops at the box's start, past the last at its end.
    /// `keyboard` is the selection made with Shift+arrows (`(anchor, focus)` carets); without it the mouse selection
    /// is used. Returns the new carets, or `None` when the selection is not all in the box.
    pub fn box_select_rows(
        &mut self,
        keyboard: Option<((usize, usize), (usize, usize))>,
        down: bool,
    ) -> Option<((usize, usize), (usize, usize))> {
        const INDENT: usize = 2;
        let (first, last) = self.prompt_box()?;
        let in_box = |(row, col): (usize, usize)| (first..=last).contains(&(row, col.max(INDENT)));
        let (anchor, focus) = match keyboard {
            Some(carets) => carets,
            None => {
                let range = self.term.selection.as_ref()?.to_range(&self.term)?;
                if range.start.line.0 < 0 {
                    return None;
                }
                let start = (range.start.line.0 as usize, range.start.column.0);
                let end = (range.end.line.0 as usize, range.end.column.0 + 1);
                let end = (end.0, self.clamp_to_text(end.0, end.1));
                match self.focus {
                    Some(point) if point == range.start => (end, start),
                    _ => (start, end),
                }
            }
        };
        if !in_box(anchor) || !in_box(focus) {
            return None;
        }
        let row = if down { focus.0 + 1 } else { focus.0.wrapping_sub(1) };
        let moved = if !down && (row < first.0 || focus.0 == 0) {
            (first.0, INDENT)
        } else if down && row > last.0 {
            last
        } else {
            (row, focus.1.max(INDENT).min(self.clamp_to_text(row, self.term.columns()).max(INDENT)))
        };
        self.select_cells(anchor, moved);
        self.focus = Some(self.viewport_point(moved.1 as u16, moved.0 as u16));
        Some((anchor, moved))
    }

    /// Shift-click in Claude's input box, or on a shell's prompt line: select from `from` (the caret a keyboard
    /// selection started at), else the cursor, to the clicked cell, clamped to the text. Returns the `(anchor, focus)`
    /// carets, or `None` when the click is outside or selects nothing.
    pub fn prompt_click_select(
        &mut self,
        from: Option<(usize, usize)>,
        col: u16,
        row: u16,
        right_half: bool,
    ) -> Option<((usize, usize), (usize, usize))> {
        let cursor = self.prompt_cursor()?;
        let (first, last, indent) = match self.prompt_box() {
            Some((first, last)) => (first, last, 2),
            None => {
                let (first, last) = self.prompt_line()?;
                (first, last, 0)
            }
        };
        let row = row as usize;
        let rows = first.0..=last.0;
        let offset = self.term.grid().display_offset() as i32;
        let clicked_outside = |(point, _): &(Point, Side)| !rows.contains(&((point.line.0 + offset) as usize));
        // After a click outside the prompt, Shift-click stretches from that click instead.
        if !rows.contains(&row)
            || self.program_click && self.anchor.as_ref().is_some_and(clicked_outside) && from.is_none()
        {
            return None;
        }
        let col = (col as usize + usize::from(right_half)).max(indent);
        let focus = (row, self.clamp_to_text(row, col).max(indent));
        let anchor = from.unwrap_or(cursor);
        if anchor == focus {
            return None;
        }
        self.select_cells(anchor, focus);
        self.focus = Some(self.viewport_point(focus.1 as u16, focus.0 as u16));
        Some((anchor, focus))
    }

    /// A click the program took (a mouse-reporting app such as fullscreen Claude): clear the selection and remember
    /// the cell, so a Shift-click after it selects from there.
    pub fn note_click(&mut self, col: u16, row: u16, right_half: bool) {
        let point = self.viewport_point(col, row);
        self.term.selection = None;
        self.anchor = Some((point, side(right_half)));
        self.program_click = true;
        self.focus = Some(point);
    }

    /// Characters in columns `cols` of viewport `row`; wide characters count once.
    fn chars_in_row(&self, row: usize, cols: std::ops::Range<usize>) -> usize {
        let line = &self.term.grid()[Line(row as i32)];
        cols.filter(|&col| col < self.term.columns() && !line[Column(col)].flags.contains(Flags::WIDE_CHAR_SPACER))
            .count()
    }

    /// Rows, then characters, from cell `from` to cell `to` (`(row, col)`) in Claude's input box, and the column it
    /// lands on. Each row passed pulls the cursor back to its end when shorter, as Claude's editor does; `grown` adds
    /// characters to one row's end.
    fn box_path(&self, from: (usize, usize), to: (usize, usize), grown: (usize, usize)) -> Option<(i32, i32, usize)> {
        const INDENT: usize = 2;
        let rows = self.input_box_rows()?;
        if !rows.contains(&from.0) || !rows.contains(&to.0) {
            return None;
        }
        let end = |row: usize| {
            self.row_text(row as u16).chars().count().max(INDENT) + if row == grown.0 { grown.1 } else { 0 }
        };
        let passed: Vec<usize> = if to.0 < from.0 { (to.0..from.0).collect() } else { (from.0 + 1..=to.0).collect() };
        let landed = passed.into_iter().fold(from.1, |col, row| col.min(end(row)));
        let col = to.1.clamp(INDENT, end(to.0));
        Some((to.0 as i32 - from.0 as i32, col as i32 - landed as i32, col))
    }

    /// The prompt line's text up to the cursor.
    pub fn prompt_text_to_cursor(&self) -> Option<String> {
        let cursor = self.prompt_cursor()?;
        let ((first, _), _) = self.prompt_line()?;
        let cols = self.term.columns();
        let row_upto = |row: usize| {
            let width = if row == cursor.0 { cursor.1 } else { cols };
            self.row_text(row as u16).chars().chain(std::iter::repeat(' ')).take(width).collect::<String>()
        };
        Some((first..=cursor.0).map(row_upto).collect())
    }

    /// The cell one `reach` from `from` (`(row, col)`) on the prompt line, forward or back, kept within it.
    pub fn prompt_step(&self, from: (usize, usize), reach: Reach, forward: bool) -> (usize, usize) {
        let Some((start, end)) = self.prompt_line() else { return from };
        let cols = self.term.columns();
        let (start, end) = (start.0 * cols + start.1, end.0 * cols + end.1);
        let cell = |index: usize| &self.term.grid()[Line((index / cols) as i32)][Column(index % cols)];
        let word = |index: usize| cell(index).c.is_alphanumeric() || cell(index).c == '_';
        let step = |index: usize| {
            if forward { (index < end).then_some(index + 1) } else { (index > start).then(|| index - 1) }
        };
        let next = |index: usize| {
            let mut index = step(index)?;
            while index < end && cell(index).flags.contains(Flags::WIDE_CHAR_SPACER) {
                index = step(index)?;
            }
            Some(index)
        };
        // The character a move crosses: the one at the index going forward, the one before it going back.
        let crossed = |index: usize| if forward { index } else { index - 1 };
        let at_edge = |index: usize| if forward { index >= end } else { index <= start };
        let mut index = (from.0 * cols + from.1).clamp(start, end);
        match reach {
            Reach::Char => index = next(index).unwrap_or(index),
            Reach::Line => index = if forward { end } else { start },
            Reach::Word => {
                while !at_edge(index) && !word(crossed(index)) {
                    index = next(index).unwrap_or(index);
                }
                while !at_edge(index) && word(crossed(index)) {
                    index = next(index).unwrap_or(index);
                }
            }
        }
        (index / cols, index % cols)
    }

    /// Select the cells between `a` and `b` (`(row, col)`, either order, the later one excluded); none when equal.
    pub fn select_cells(&mut self, a: (usize, usize), b: (usize, usize)) {
        if a == b {
            self.clear_selection();
            return;
        }
        let ((first_row, first_col), last) = if a < b { (a, b) } else { (b, a) };
        let cols = self.term.columns();
        let last = last.0 * cols + last.1 - 1;
        self.start_selection(first_col as u16, first_row as u16, false);
        self.update_selection((last % cols) as u16, (last / cols) as u16, true);
    }

    /// The cursor's viewport cell (`(row, col)`), when it sits at a prompt: main screen (or `alt_prompt`), not
    /// scrolled back.
    pub fn prompt_cursor(&self) -> Option<(usize, usize)> {
        if (self.alt_screen() && !self.alt_prompt) || self.term.grid().display_offset() != 0 {
            return None;
        }
        self.cursor_cell().map(|(col, row)| (row, col))
    }

    /// `col` on viewport `row`, no further than the end of its text (or the cursor, on the cursor's row).
    fn clamp_to_text(&self, row: usize, col: usize) -> usize {
        let end = self.row_text(row as u16).chars().count();
        let end = match self.cursor_cell() {
            Some((cursor_col, cursor_row)) if cursor_row == row => end.max(cursor_col),
            _ => end,
        };
        col.min(end)
    }

    /// Characters from viewport cell `from` to `to` (`(row, col)`), negative going left, when every row between
    /// them wraps into the next (one line of input); wide characters count once.
    fn steps(&self, from: (usize, usize), to: (usize, usize)) -> Option<i32> {
        let (grid, cols) = (self.term.grid(), self.term.columns());
        let (lo, hi) = if from <= to { (from, to) } else { (to, from) };
        let cell = |index: usize| &grid[Line((index / cols) as i32)][Column(index % cols)];
        if (lo.0..hi.0).any(|row| !cell(row * cols + cols - 1).flags.contains(Flags::WRAPLINE)) {
            return None;
        }
        let steps = (lo.0 * cols + lo.1..hi.0 * cols + hi.1)
            .filter(|&index| !cell(index).flags.contains(Flags::WIDE_CHAR_SPACER))
            .count() as i32;
        Some(if from <= to { steps } else { -steps })
    }

    /// Resolve the visible screen into plain data for rendering.
    pub fn snapshot(&self) -> ScreenSnapshot {
        let content = self.term.renderable_content();
        let cols = self.term.columns();
        let rows = self.term.screen_lines();
        let offset = content.display_offset as i32;
        let blank = CellView {
            ch: ' ',
            combining: None,
            style: CellStyle {
                fg: self.palette.foreground,
                bg: self.palette.background,
                bold: false,
                italic: false,
                underline: false,
                strikethrough: false,
                misspelled: false,
            },
            wide: false,
            spacer: false,
        };
        let mut grid = vec![vec![blank; cols]; rows];
        let selection = content.selection;
        for indexed in content.display_iter {
            let row = indexed.point.line.0 + offset;
            let col = indexed.point.column.0;
            if row < 0 || row as usize >= rows || col >= cols {
                continue;
            }
            let selected = selection.is_some_and(|range| range.contains(indexed.point));
            grid[row as usize][col] = self.cell_view(indexed.cell, content.colors, selected);
        }
        let cursor = (content.mode.contains(TermMode::SHOW_CURSOR) && content.cursor.shape != CursorShape::Hidden)
            .then(|| {
                let row = content.cursor.point.line.0 + offset;
                let col = content.cursor.point.column.0;
                (row >= 0 && (row as usize) < rows && col < cols).then(|| {
                    let cell = &grid[row as usize][col];
                    CursorView { col, row: row as usize, wide: cell.wide, ch: cell.ch, style: cell.style }
                })
            })
            .flatten();
        ScreenSnapshot {
            cols,
            rows: grid,
            cursor,
            background: self.palette.background,
            cursor_color: self.palette.cursor,
        }
    }

    fn viewport_point(&self, col: u16, row: u16) -> Point {
        let offset = self.term.grid().display_offset() as i32;
        Point::new(Line(row as i32 - offset), Column(col as usize))
    }

    fn cell_view(&self, cell: &Cell, colors: &Colors, selected: bool) -> CellView {
        let flags = cell.flags;
        let mut fg = self.resolve(cell.fg, colors);
        let mut bg = self.resolve(cell.bg, colors);
        if flags.contains(Flags::DIM) {
            fg = dim(fg);
        }
        if flags.contains(Flags::INVERSE) {
            std::mem::swap(&mut fg, &mut bg);
        }
        if flags.contains(Flags::HIDDEN) {
            fg = bg;
        }
        if selected {
            bg = self.palette.selection;
        }
        CellView {
            ch: cell.c,
            combining: cell.zerowidth().map(|marks| marks.to_vec()),
            style: CellStyle {
                fg,
                bg,
                bold: flags.contains(Flags::BOLD),
                italic: flags.contains(Flags::ITALIC),
                underline: flags.intersects(Flags::ALL_UNDERLINES),
                strikethrough: flags.contains(Flags::STRIKEOUT),
                misspelled: false,
            },
            wide: flags.contains(Flags::WIDE_CHAR),
            spacer: flags.contains(Flags::WIDE_CHAR_SPACER),
        }
    }

    fn resolve(&self, color: Color, colors: &Colors) -> Rgb {
        match color {
            Color::Spec(rgb) => Rgb { r: rgb.r, g: rgb.g, b: rgb.b },
            Color::Indexed(index) => colors[index as usize]
                .map(|rgb| Rgb { r: rgb.r, g: rgb.g, b: rgb.b })
                .unwrap_or_else(|| self.palette.indexed(index)),
            Color::Named(name) => colors[name as usize]
                .map(|rgb| Rgb { r: rgb.r, g: rgb.g, b: rgb.b })
                .unwrap_or_else(|| self.named(name)),
        }
    }

    fn named(&self, name: NamedColor) -> Rgb {
        let index = name as usize;
        match name {
            NamedColor::Foreground | NamedColor::BrightForeground => self.palette.foreground,
            NamedColor::DimForeground => dim(self.palette.foreground),
            NamedColor::Background => self.palette.background,
            NamedColor::Cursor => self.palette.cursor,
            _ if index < 16 => self.palette.ansi[index],
            // DimBlack..=DimWhite follow Cursor (258) in declaration order.
            _ => dim(self.palette.ansi[index - NamedColor::DimBlack as usize]),
        }
    }
}

fn side(right_half: bool) -> Side {
    if right_half { Side::Right } else { Side::Left }
}

fn dim(color: Rgb) -> Rgb {
    let scale = |v: u8| (v as u16 * 2 / 3) as u8;
    Rgb { r: scale(color.r), g: scale(color.g), b: scale(color.b) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::palette::DARK;
    use crate::snapshot::Rgb;

    #[test]
    fn a_click_on_the_prompt_line_moves_the_cursor_there() {
        let mut t = TermState::new(10, 3);
        t.feed(b"hello");
        assert_eq!(t.cursor_moves_to(1, 0), Some(-4));
        assert_eq!(t.cursor_moves_to(8, 0), None, "past the text is the end, where the cursor already is");
        t.feed(b"\x1b[3D");
        assert_eq!(t.cursor_moves_to(9, 0), Some(3), "clamped to the end of the text");
    }

    #[test]
    fn a_click_follows_soft_wraps_but_not_other_lines() {
        let mut t = TermState::new(10, 3);
        t.feed(b"abcdefghijkl");
        assert_eq!(t.cursor_moves_to(3, 0), Some(-9), "from the wrapped row back to the first");
        let mut t = TermState::new(10, 3);
        t.feed(b"ab\r\ncd");
        assert_eq!(t.cursor_moves_to(0, 0), None, "a previous line is not the prompt");
    }

    #[test]
    fn find_walks_matches_from_the_newest_up_and_back_down() {
        let mut t = TermState::new(20, 4);
        t.feed(b"one Foo\r\ntwo foo\r\nthree");
        assert!(t.find("foo", true, true));
        assert_eq!(t.selection_text().as_deref(), Some("foo"), "the newest first");
        assert!(t.find("foo", true, false));
        assert_eq!(t.selection_text().as_deref(), Some("Foo"), "then the older one, any case");
        assert!(t.find("foo", false, false));
        assert_eq!(t.selection_text().as_deref(), Some("foo"));
        assert!(!t.find("Bar", true, true));
    }

    #[test]
    fn a_click_on_another_row_of_the_input_box_moves_by_rows_then_characters() {
        let mut t = TermState::new(20, 6);
        t.feed(
            b"\xe2\x94\x80\xe2\x94\x80\r\n> first line\r\n  ab\r\n  third one\r\n\xe2\x94\x80\xe2\x94\x80\x1b[4;12H",
        );
        assert_eq!(t.box_moves_to(6, 1), Some((-2, 2)), "through the short row, which pulls to its end");
        assert_eq!(t.box_moves_to(0, 2), Some((-1, -2)), "the indent is the row's start");
        assert_eq!(t.box_moves_to(5, 0), None, "the rule is not in the box");
        assert_eq!(t.box_moves_to(5, 3), None, "the cursor's own row");
    }

    #[test]
    fn the_prompt_box_spans_every_row_between_the_rules() {
        let mut t = TermState::new(20, 6);
        t.feed(b"\xe2\x94\x80\xe2\x94\x80\r\n> first line\r\n  ab\r\n  third one\r\n\xe2\x94\x80\xe2\x94\x80\x1b[3;5H");
        assert_eq!(t.prompt_box(), Some(((1, 0), (3, 11))));
        let mut plain = TermState::new(10, 3);
        plain.feed(b"$ ls");
        assert_eq!(plain.prompt_box(), None, "no input box in a shell");
    }

    #[test]
    fn a_selection_over_rows_of_the_input_box_wraps_end_first() {
        let mut t = TermState::new(20, 6);
        t.feed(
            b"\xe2\x94\x80\xe2\x94\x80\r\n> first line\r\n  ab\r\n  third one\r\n\xe2\x94\x80\xe2\x94\x80\x1b[4;12H",
        );
        t.start_selection(8, 1, false);
        t.update_selection(3, 2, true);
        assert_eq!(t.box_selection_moves(), Some(((-1, 0), (-1, 3))), "\"line\nab\": after b, then before l");
        t.start_selection(3, 2, false);
        t.update_selection(3, 2, true);
        assert_eq!(t.box_selection_moves(), None, "one row is the prompt line's case");
    }

    #[test]
    fn a_selection_elsewhere_in_the_input_box_becomes_moves_and_backspaces() {
        let mut t = TermState::new(20, 6);
        t.feed(
            b"\xe2\x94\x80\xe2\x94\x80\r\n> first line\r\n  ab\r\n  third one\r\n\xe2\x94\x80\xe2\x94\x80\x1b[4;12H",
        );
        t.start_selection(2, 1, false);
        t.update_selection(6, 1, true);
        assert_eq!(
            t.box_selection_edit(),
            Some(((-2, 3), 5)),
            "\"first\": up two rows (landing at col 4), right to its end, 5 deletes"
        );
        t.start_selection(8, 1, false);
        t.update_selection(3, 2, true);
        assert_eq!(t.box_selection_edit(), Some(((-1, 0), 7)), "\"line\\nab\": the row break is one more");
        t.start_selection(2, 1, false);
        t.update_selection(10, 3, true);
        assert_eq!(t.box_selection_edit(), Some(((0, 0), 23)), "three rows, ending at the cursor");
        t.start_selection(0, 0, false);
        t.update_selection(1, 0, true);
        assert_eq!(t.box_selection_edit(), None, "the rule above the box");
    }

    #[test]
    fn shift_up_and_down_keep_a_selection_inside_the_input_box() {
        let mut t = TermState::new(20, 6);
        t.feed(
            b"\xe2\x94\x80\xe2\x94\x80\r\n> first line\r\n  ab\r\n  third one\r\n\xe2\x94\x80\xe2\x94\x80\x1b[4;12H",
        );
        let cursor = t.prompt_cursor().unwrap();
        let up = t.box_select_rows(Some((cursor, cursor)), false);
        assert_eq!(up, Some(((3, 11), (2, 4))), "up one row, its column clamped to that row's text");
        assert_eq!(t.selection_text().as_deref(), Some("\n  third one"));
        let up = t.box_select_rows(up, false);
        assert_eq!(up, Some(((3, 11), (1, 4))));
        let up = t.box_select_rows(up, false);
        assert_eq!(up, Some(((3, 11), (1, 2))), "past the first row: the box's start, not the conversation");
        assert_eq!(t.box_select_rows(up, false), up, "and it stays there");
        let down = t.box_select_rows(up, true);
        assert_eq!(down, Some(((3, 11), (2, 2))));

        t.start_selection(2, 3, false);
        t.update_selection(6, 3, true);
        let mouse = t.box_select_rows(None, false);
        assert_eq!(mouse, Some(((3, 2), (2, 4))), "a mouse selection's moving end is its focus");

        t.start_selection(0, 0, false);
        t.update_selection(1, 0, true);
        assert_eq!(t.box_select_rows(None, false), None, "a selection outside the box is left to the scrollback");
    }

    #[test]
    fn shift_click_in_the_input_box_selects_from_the_cursor() {
        let mut t = TermState::new(20, 7);
        t.feed(
            b"old output\r\n\xe2\x94\x80\xe2\x94\x80\r\n> first line\r\n  ab\r\n  third one\r\n\xe2\x94\x80\xe2\x94\x80\x1b[3;3H",
        );
        t.start_selection(0, 0, false);
        t.update_selection(2, 0, true);
        t.clear_selection();
        let carets = t.prompt_click_select(None, 16, 2, false);
        assert_eq!(
            carets,
            Some(((2, 2), (2, 12))),
            "from the cursor, not the last selection; past the text is its end"
        );
        assert_eq!(t.selection_text().as_deref(), Some("first line"));
        assert_eq!(t.prompt_click_select(None, 5, 3, true), Some(((2, 2), (3, 4))), "onto another row");
        assert_eq!(
            t.prompt_click_select(Some((4, 4)), 2, 4, false),
            Some(((4, 4), (4, 2))),
            "from a keyboard selection"
        );
        assert_eq!(t.prompt_click_select(None, 3, 0, false), None, "outside the box");
    }

    #[test]
    fn shift_option_click_and_drag_extend_from_the_last_click_as_a_column() {
        let mut t = TermState::new(20, 4);
        t.feed(b"abcdef\r\nghijkl\r\nmnopqr");
        t.note_click(1, 0, false);
        assert!(t.extend_selection(3, 1, true, true), "Shift+Option+click");
        assert_eq!(t.selection_text().as_deref(), Some("bcd\nhij"));
        t.update_selection(2, 2, true);
        assert_eq!(t.selection_text().as_deref(), Some("bc\nhi\nno"), "dragging on keeps it a column");
        t.start_selection_by(4, 0, false, 1, true);
        t.update_selection(5, 1, true);
        assert!(t.extend_selection(5, 2, true, true), "Shift+Option+drag grows an Option+drag block");
        assert_eq!(t.selection_text().as_deref(), Some("ef\nkl\nqr"));
    }

    #[test]
    fn shift_click_after_a_click_the_program_took_selects_from_that_click() {
        let mut t = TermState::new(20, 7);
        t.feed(
            b"old output\r\n\xe2\x94\x80\xe2\x94\x80\r\n> first line\r\n  ab\r\n  third one\r\n\xe2\x94\x80\xe2\x94\x80\x1b[3;3H",
        );
        t.start_selection(4, 3, false);
        t.update_selection(8, 4, true);
        t.note_click(4, 0, false);
        assert_eq!(t.selection_text(), None, "the click clears the old selection");
        assert_eq!(
            t.prompt_click_select(None, 6, 2, false),
            None,
            "not from the cursor: the click was outside the box"
        );
        assert!(t.extend_selection(6, 0, false, false));
        assert_eq!(t.selection_text().as_deref(), Some("ou"), "from the click, not from the old selection");
    }

    #[test]
    fn a_selection_on_the_prompt_line_becomes_moves_and_backspaces() {
        let mut t = TermState::new(20, 3);
        t.feed(b"$ hello world");
        t.start_selection(8, 0, false);
        t.update_selection(12, 0, true);
        assert_eq!(t.prompt_selection_edit(), Some((0, 5)), "\"world\" ends at the cursor");
        t.start_selection(2, 0, false);
        t.update_selection(6, 0, true);
        assert_eq!(t.prompt_selection_edit(), Some((-6, 5)), "\"hello\": back to its end, then delete it");
        t.start_selection(10, 0, false);
        t.update_selection(19, 0, true);
        assert_eq!(t.prompt_selection_edit(), Some((0, 3)), "blank space past the text is not deleted");
    }

    #[test]
    fn a_selection_off_the_prompt_line_is_not_an_edit() {
        let mut t = TermState::new(20, 3);
        t.feed(b"old output\r\n$ ls");
        t.start_selection(0, 0, false);
        t.update_selection(2, 0, true);
        assert_eq!(t.prompt_selection_edit(), None);
    }

    #[test]
    fn prompt_steps_move_by_character_word_and_line() {
        let mut t = TermState::new(20, 3);
        t.feed(b"$ hello big_world");
        let cursor = t.prompt_cursor().unwrap();
        assert_eq!(cursor, (0, 17));
        assert_eq!(t.prompt_step(cursor, Reach::Char, false), (0, 16));
        assert_eq!(t.prompt_step(cursor, Reach::Char, true), (0, 17), "the end of the text is as far as it goes");
        assert_eq!(t.prompt_step(cursor, Reach::Word, false), (0, 8), "big_world is one word");
        assert_eq!(t.prompt_step((0, 8), Reach::Word, false), (0, 2));
        assert_eq!(t.prompt_step((0, 2), Reach::Word, true), (0, 7));
        assert_eq!(t.prompt_step(cursor, Reach::Line, false), (0, 0));
    }

    #[test]
    fn select_cells_then_delete_takes_exactly_those_characters() {
        let mut t = TermState::new(20, 3);
        t.feed(b"$ hello world");
        let cursor = t.prompt_cursor().unwrap();
        let word = t.prompt_step(cursor, Reach::Word, false);
        t.select_cells(cursor, word);
        assert_eq!(t.selection_text().as_deref(), Some("world"));
        assert_eq!(t.prompt_selection_edit(), Some((0, 5)));
        t.select_cells(cursor, cursor);
        assert_eq!(t.selection_text(), None);
    }

    #[test]
    fn the_prompt_line_spans_its_soft_wraps() {
        let mut t = TermState::new(10, 3);
        t.feed(b"x\r\n$ abcdefghij");
        assert_eq!(t.prompt_line(), Some(((1, 0), (2, 2))));
    }

    #[test]
    fn the_prompt_text_is_read_only_at_the_line_end() {
        let mut t = TermState::new(10, 3);
        t.feed(b"x\r\n> 1. abcdef");
        assert_eq!(t.prompt_text_at_end().as_deref(), Some("> 1. abcdef"));
        t.feed(b"\r\n  2. ");
        assert_eq!(t.prompt_text_at_end().as_deref(), Some("  2. "), "the typed space counts");
        t.feed(b"ab\x1b[D");
        assert_eq!(t.prompt_text_at_end(), None);
    }

    #[test]
    fn a_double_click_selects_the_word_and_a_triple_its_line() {
        let mut t = TermState::new(20, 2);
        t.feed(b"fix teh_bug now");
        t.start_selection_by(6, 0, false, 2, false);
        assert_eq!(t.selection_text().as_deref(), Some("teh_bug"));
        t.start_selection_by(6, 0, false, 3, false);
        assert_eq!(t.selection_text().as_deref().map(str::trim_end), Some("fix teh_bug now"));
    }

    #[test]
    fn shift_arrows_stretch_a_mouse_selection_anywhere() {
        let mut t = TermState::new(20, 3);
        t.feed(b"one two three\r\nfour five\r\n> ");
        t.start_selection(4, 0, false);
        t.update_selection(4, 0, true);
        assert!(t.stretch_selection(Reach::Char, true));
        assert_eq!(t.selection_text().as_deref(), Some("tw"));
        assert!(t.stretch_selection(Reach::Word, true));
        assert_eq!(t.selection_text().as_deref(), Some("two"), "to the end of the word, as on macOS");
        assert!(t.stretch_selection(Reach::Word, true));
        assert_eq!(t.selection_text().as_deref(), Some("two three"));
        assert!(t.stretch_selection_rows(true));
        assert_eq!(t.selection_text().as_deref(), Some("two three\nfour five"));
        assert!(t.stretch_selection(Reach::Line, false));
        assert_eq!(t.selection_text().as_deref(), Some("two three"), "back to the start of the second line");
        t.select_all();
        assert_eq!(t.selection_text().as_deref().map(str::trim_end), Some("one two three\nfour five\n>"));
        t.clear_selection();
        assert!(!t.stretch_selection(Reach::Char, true));
    }

    #[test]
    fn an_option_drag_selects_a_block_of_columns() {
        let mut t = TermState::new(20, 3);
        t.feed(b"a: one\r\nb: two\r\nc: six");
        t.start_selection_by(3, 0, false, 1, true);
        t.update_selection(5, 2, true);
        assert_eq!(t.selection_text().as_deref(), Some("one\ntwo\nsix"));
    }

    #[test]
    fn shift_click_selects_from_the_last_click() {
        let mut t = TermState::new(20, 2);
        t.feed(b"copy this text");
        assert!(!t.extend_selection(8, 0, true, false), "nothing clicked yet");
        t.start_selection(5, 0, false);
        t.clear_selection();
        assert!(t.extend_selection(8, 0, true, false));
        assert_eq!(t.selection_text().as_deref(), Some("this"));
        assert!(t.extend_selection(13, 0, true, false), "a selection stretches");
        assert_eq!(t.selection_text().as_deref(), Some("this text"));
    }

    #[test]
    fn option_shift_click_selects_a_column_block() {
        let mut t = TermState::new(20, 3);
        t.feed(b"a: one\r\nb: two\r\nc: six");
        t.start_selection_by(3, 0, false, 1, true);
        t.clear_selection();
        assert!(t.extend_selection(5, 2, true, true));
        assert_eq!(t.selection_text().as_deref(), Some("one\ntwo\nsix"));
    }

    #[test]
    fn no_click_to_move_on_the_alternate_screen() {
        let mut t = TermState::new(10, 3);
        t.feed(b"\x1b[?1049hhello");
        assert_eq!(t.cursor_moves_to(0, 0), None);
    }

    #[test]
    fn plain_text_lands_in_grid_and_moves_cursor() {
        let mut t = TermState::new(10, 3);
        t.feed(b"hi");
        let s = t.snapshot();
        assert_eq!((s.rows[0][0].ch, s.rows[0][1].ch), ('h', 'i'));
        let c = s.cursor.unwrap();
        assert_eq!((c.col, c.row), (2, 0));
    }

    #[test]
    fn sgr_colors_resolve() {
        let mut t = TermState::new(10, 3);
        t.feed(b"\x1b[31mA\x1b[38;2;1;2;3mB\x1b[0mC\x1b[38;5;196mD\x1b[38;5;244mE");
        let row = &t.snapshot().rows[0];
        assert_eq!(row[0].style.fg, DARK.ansi[1]);
        assert_eq!(row[1].style.fg, Rgb { r: 1, g: 2, b: 3 });
        assert_eq!(row[2].style.fg, DARK.foreground);
        assert_eq!(row[3].style.fg, Rgb { r: 255, g: 0, b: 0 });
        assert_eq!(row[4].style.fg, Rgb { r: 128, g: 128, b: 128 });
    }

    #[test]
    fn inverse_swaps_fg_and_bg() {
        let mut t = TermState::new(10, 3);
        t.feed(b"\x1b[7mZ");
        let style = t.snapshot().rows[0][0].style;
        assert_eq!((style.fg, style.bg), (DARK.background, DARK.foreground));
    }

    #[test]
    fn wide_char_marks_following_spacer() {
        let mut t = TermState::new(10, 3);
        t.feed("漢a".as_bytes());
        let row = &t.snapshot().rows[0];
        assert!(row[0].wide);
        assert!(row[1].spacer);
        assert_eq!(row[2].ch, 'a');
    }

    #[test]
    fn cursor_position_query_is_answered_once() {
        let mut t = TermState::new(10, 5);
        t.feed(b"\x1b[2;3H\x1b[6n");
        assert_eq!(t.take_pty_writes(), b"\x1b[2;3R".to_vec());
        assert!(t.take_pty_writes().is_empty());
    }

    #[test]
    fn color_queries_are_answered_from_the_palette() {
        let mut t = TermState::new(10, 3);
        t.feed(b"\x1b[6n\x1b]11;?\x07\x1b]10;?\x1b\\");
        let replies = String::from_utf8(t.take_pty_writes()).unwrap();
        assert_eq!(replies, "\x1b[1;1R\x1b]11;rgb:1414/1818/2121\x07\x1b]10;rgb:d8d8/dddd/e8e8\x1b\\");
    }

    #[test]
    fn set_palette_changes_query_answers() {
        let mut t = TermState::new(10, 3);
        t.set_palette(crate::palette::LIGHT);
        t.feed(b"\x1b]11;?\x07");
        assert_eq!(String::from_utf8(t.take_pty_writes()).unwrap(), "\x1b]11;rgb:f8f8/f9f9/fcfc\x07");
    }

    #[test]
    fn text_area_pixel_size_query_is_answered() {
        let mut t = TermState::new(10, 3);
        t.set_cell_size(8, 18);
        t.feed(b"\x1b[14t");
        assert_eq!(t.take_pty_writes(), b"\x1b[4;54;80t".to_vec());
    }

    #[test]
    fn kitty_keyboard_query_and_push_pop() {
        let mut t = TermState::new(10, 3);
        t.feed(b"\x1b[?u");
        assert_eq!(t.take_pty_writes(), b"\x1b[?0u".to_vec());
        assert!(!t.key_modes().kitty_disambiguate);
        t.feed(b"\x1b[>1u");
        assert!(t.key_modes().kitty_disambiguate);
        t.feed(b"\x1b[<u");
        assert!(!t.key_modes().kitty_disambiguate);
    }

    #[test]
    fn modes_are_reported() {
        let mut t = TermState::new(10, 3);
        t.feed(b"\x1b[?1h\x1b[?2004h\x1b[?1049h\x1b[?1000h\x1b[?1006h");
        assert!(t.key_modes().app_cursor);
        assert!(t.bracketed_paste());
        let s = t.scroll_modes();
        assert!(s.alt_screen && s.mouse_report && s.sgr_mouse && s.app_cursor);
    }

    #[test]
    fn selection_copies_logical_text() {
        let mut t = TermState::new(20, 3);
        t.feed(b"hello world");
        t.start_selection(0, 0, false);
        t.update_selection(4, 0, true);
        assert_eq!(t.selection_text().as_deref(), Some("hello"));
        assert_eq!(t.snapshot().rows[0][0].style.bg, DARK.selection);
        t.clear_selection();
        assert_eq!(t.selection_text(), None);
    }

    #[test]
    fn resize_changes_dimensions() {
        let mut t = TermState::new(10, 3);
        t.resize(20, 5);
        let s = t.snapshot();
        assert_eq!((s.cols, s.rows.len()), (20, 5));
    }

    #[test]
    fn viewport_scrolls_through_history() {
        let mut t = TermState::new(10, 5);
        for i in 0..30 {
            t.feed(format!("line{i}\r\n").as_bytes());
        }
        assert_eq!(t.row_text(0), "line26");
        t.scroll_viewport(5);
        assert_eq!(t.row_text(0), "line21");
        t.scroll_to_bottom();
        assert_eq!(t.row_text(0), "line26");
    }

    #[test]
    fn scroll_extent_follows_the_viewport() {
        let mut t = TermState::new(10, 5);
        assert_eq!(t.scroll_extent(), (0, 0));
        for i in 0..30 {
            t.feed(format!("line{i}\r\n").as_bytes());
        }
        assert_eq!(t.scroll_extent(), (26, 0));
        t.scroll_to_offset(10);
        assert_eq!(t.scroll_extent(), (26, 10));
        assert_eq!(t.row_text(0), "line16");
        t.scroll_to_offset(0);
        assert_eq!(t.scroll_extent(), (26, 0));
        assert!(!t.alt_screen());
        t.feed(b"\x1b[?1049h");
        assert!(t.alt_screen());
    }

    #[test]
    fn alt_prompt_keeps_the_caret_in_fullscreen() {
        let mut t = TermState::new(20, 5);
        t.feed(b"\x1b[?1049h\x1b[3;3Hhi");
        assert_eq!(t.prompt_cursor(), None);
        t.set_alt_prompt(true);
        assert_eq!(t.prompt_cursor(), Some((2, 4)));
    }

    #[test]
    fn osc_title_is_tracked() {
        let mut t = TermState::new(10, 3);
        assert_eq!(t.title(), None);
        t.feed(b"\x1b]2;build: ok\x07");
        assert_eq!(t.title().as_deref(), Some("build: ok"));
        t.feed(b"\x1b]0;second\x1b\\");
        assert_eq!(t.title().as_deref(), Some("second"));
    }

    #[test]
    fn osc52_copy_is_collected_and_paste_is_ignored() {
        let mut t = TermState::new(10, 3);
        assert!(t.take_clipboard_stores().is_empty());
        t.feed(b"\x1b]52;c;aGVsbG8=\x07");
        t.feed(b"\x1b]52;p;aWdub3JlZA==\x07");
        t.feed(b"\x1b]52;c;?\x07");
        assert_eq!(t.take_clipboard_stores(), vec!["hello".to_string()]);
        assert!(t.take_clipboard_stores().is_empty());
        assert!(t.take_pty_writes().is_empty());
    }

    #[test]
    fn history_is_bounded() {
        let mut t = TermState::new(10, 5);
        for i in 0..20_000 {
            t.feed(format!("line{i}\r\n").as_bytes());
        }
        t.scroll_viewport(1_000_000);
        assert_eq!(t.row_text(0), "line9996");
    }

    #[test]
    fn with_scrollback_keeps_that_many_lines() {
        let mut t = TermState::with_scrollback(10, 5, 1_000);
        for i in 0..3_000 {
            t.feed(format!("line{i}\r\n").as_bytes());
        }
        t.scroll_viewport(1_000_000);
        assert_eq!(t.row_text(0), "line1996");
    }
}
