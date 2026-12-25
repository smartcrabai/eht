//! The multi-line text field behind the prompt and free-text answers.
//!
//! Offsets into the text are byte offsets that always lie on a grapheme
//! boundary, so full-width characters and combining marks move and delete as
//! one unit. Rows are soft-wrapped to the width the view last drew.

use std::borrow::Cow;
use std::cell::Cell;
use std::collections::VecDeque;
use std::ops::Range;

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_segmentation::{GraphemeCursor, UnicodeSegmentation as _};

use crate::domain::magic_words::{MagicWordMatch, find_magic_words};

/// Rows shown before the field scrolls internally.
pub(crate) const MAX_ROWS: usize = 6;
/// Submitted inputs kept for Up and Down.
const MAX_HISTORY: usize = 100;
/// Drawn in place of a tab, which has no width of its own.
const TAB: &str = "    ";

/// What the word at the cursor asks suggestions for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Query<'a> {
    /// A command name without its `/`.
    Command(&'a str),
    /// Part of a path without its `@`.
    File(&'a str),
    /// The word after `/mcp`.
    McpSubcommand(&'a str),
    /// The server name after `/mcp test`, `login`, `logout`, `remove`,
    /// `enable` or `disable`.
    McpServer { action: &'a str, typed: &'a str },
}

#[derive(Debug, Default)]
pub struct Composer {
    text: String,
    cursor: usize,
    /// Column that repeated Up and Down aim for.
    column: Option<usize>,
    history: VecDeque<String>,
    /// The history entry on show, and the draft it replaced.
    recalled: Option<(usize, String)>,
    /// Esc hides the suggestions until the next edit.
    dismissed: bool,
    /// Highlighted suggestion.
    pub(crate) selected: usize,
    /// Changes whenever something visible does.
    pub(crate) revision: u64,
    width: Cell<usize>,
    /// First visible row.
    top: Cell<usize>,
}

impl From<&str> for Composer {
    fn from(text: &str) -> Self {
        let mut composer = Self::default();
        composer.insert(text);
        composer
    }
}

impl PartialEq<&str> for Composer {
    fn eq(&self, other: &&str) -> bool {
        self.text == *other
    }
}

impl Composer {
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn clear(&mut self) {
        self.replace_all(String::new());
        self.recalled = None;
    }

    /// Put `text` before the draft, which keeps its cursor.
    pub(crate) fn put_back(&mut self, text: &str) {
        if text.is_empty() {
            return;
        }
        let cursor = self.cursor;
        let separator = if self.text.is_empty() { "" } else { "\n" };
        let text = format!("{text}{separator}");
        self.splice(0..0, &text);
        self.move_to(text.len() + cursor);
    }

    /// The text that Up brings back into an empty field.
    pub(crate) fn last_entry(&self) -> Option<&str> {
        self.history.back().map(String::as_str)
    }

    /// Take the text for sending and remember it in the history, unless
    /// `keep` says that it must not be.
    pub(crate) fn submit(&mut self, keep: impl FnOnce(&str) -> bool) -> String {
        let text = std::mem::take(&mut self.text);
        self.clear();
        let text = text.trim();
        if !text.is_empty() && self.history.back().is_none_or(|last| last != text) && keep(text) {
            self.remember(text.to_string());
        }
        text.to_string()
    }

    /// Insert at the cursor. Line ends become `\n`; other control characters
    /// are dropped because they cannot be shown.
    pub(crate) fn insert(&mut self, text: &str) {
        let text: String = text
            .replace("\r\n", "\n")
            .replace('\r', "\n")
            .chars()
            .filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
            .collect();
        self.splice(self.cursor..self.cursor, &text);
    }

    /// Edit with one key; false when the key means nothing to a text field.
    pub(crate) fn on_key(&mut self, key: KeyEvent) -> bool {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('j') if ctrl => self.insert("\n"),
            KeyCode::Enter if key.modifiers.contains(KeyModifiers::SHIFT) => self.insert("\n"),
            KeyCode::Char(c) if !ctrl => self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Backspace => self.splice(self.before()..self.cursor, ""),
            KeyCode::Delete => self.splice(self.cursor..self.after(), ""),
            KeyCode::Left => self.move_to(self.before()),
            KeyCode::Right => self.move_to(self.after()),
            KeyCode::Home => {
                self.move_to(self.text[..self.cursor].rfind('\n').map_or(0, |at| at + 1));
            }
            KeyCode::End => self.move_to(
                self.text[self.cursor..]
                    .find('\n')
                    .map_or(self.text.len(), |at| self.cursor + at),
            ),
            KeyCode::Up => {
                if !self.move_row(true) {
                    self.recall(true);
                }
            }
            KeyCode::Down => {
                if !self.move_row(false) {
                    self.recall(false);
                }
            }
            _ => return false,
        }
        true
    }

    /// Move one visible row; false at the first or last one.
    pub(crate) fn move_row(&mut self, up: bool) -> bool {
        let rows = self.rows();
        let row = self.row(&rows);
        let Some(target) = (if up {
            row.checked_sub(1)
        } else {
            Some(row + 1).filter(|next| *next < rows.len())
        }) else {
            return false;
        };
        let column = self
            .column
            .unwrap_or_else(|| cells(&self.text[rows[row].start..self.cursor]));
        let range = rows[target].clone();
        // The end of a wrapped row is where the next row starts.
        let wrapped = rows.get(target + 1).is_some_and(|r| r.start == range.end);
        let mut used = 0;
        let mut at = range.end;
        for (index, grapheme) in self.text[range.clone()].grapheme_indices(true) {
            used += cells(grapheme);
            let last = range.start + index + grapheme.len() == range.end;
            if used > column || (wrapped && last) {
                at = range.start + index;
                break;
            }
        }
        self.move_to(at);
        self.column = Some(column);
        true
    }

    fn recall(&mut self, older: bool) {
        let shown = self.recalled.as_ref().map(|(index, _)| *index);
        let index = if older {
            shown.unwrap_or(self.history.len()).checked_sub(1)
        } else {
            shown.map(|index| index + 1)
        };
        let Some(index) = index else { return };
        let draft = match self.recalled.take() {
            Some((_, draft)) => draft,
            None => self.text.clone(),
        };
        if let Some(entry) = self.history.get(index) {
            self.replace_all(entry.clone());
            self.recalled = Some((index, draft));
        } else {
            self.replace_all(draft);
        }
        // Up and Down must keep walking the history past a `/command`.
        self.dismissed = true;
    }

    fn remember(&mut self, text: String) {
        self.history.push_back(text);
        if self.history.len() > MAX_HISTORY {
            self.history.pop_front();
        }
    }

    /// The suggestions the word at the cursor asks for, with that word's range.
    pub(crate) fn query(&self) -> Option<(Range<usize>, Query<'_>)> {
        if self.dismissed {
            return None;
        }
        let head = &self.text[..self.cursor];
        let start = head.rfind(char::is_whitespace).map_or(0, |at| {
            at + head[at..].chars().next().map_or(1, char::len_utf8)
        });
        let end = self.text[self.cursor..]
            .find(char::is_whitespace)
            .map_or(self.text.len(), |at| self.cursor + at);
        let word = &head[start..];
        // Only the first word of each argument is completed.
        let before: Vec<_> = head[..start].split_whitespace().collect();
        let argument = match before.as_slice() {
            ["/mcp"] => Some(Query::McpSubcommand(word)),
            [
                "/mcp",
                action @ ("test" | "login" | "logout" | "remove" | "enable" | "disable"),
            ] => Some(Query::McpServer {
                action,
                typed: word,
            }),
            _ => None,
        };
        if let Some(query) = argument.filter(|_| !word.starts_with('@')) {
            return Some((start..end, query));
        }
        let query = match word.strip_prefix('/') {
            Some(command) if start == 0 => Query::Command(command),
            _ => Query::File(word.strip_prefix('@')?),
        };
        Some((start..end, query))
    }

    pub(crate) fn dismiss(&mut self) {
        self.dismissed = true;
        self.revision += 1;
    }

    /// Highlight the suggestion at `index`.
    pub(crate) fn select(&mut self, index: usize) {
        if self.selected != index {
            self.selected = index;
            self.revision += 1;
        }
    }

    /// Replace the word at `range` with a suggestion.
    pub(crate) fn complete(&mut self, range: Range<usize>, word: &str) {
        self.splice(range, word);
        if self.text[self.cursor..].starts_with(char::is_whitespace) {
            self.move_to(self.after());
        } else {
            self.insert(" ");
        }
    }

    fn splice(&mut self, range: Range<usize>, text: &str) {
        if range.is_empty() && text.is_empty() {
            return;
        }
        // Editing a recalled entry starts a new draft; keep the old one in reach.
        if let Some((_, draft)) = self.recalled.take()
            && !draft.trim().is_empty()
        {
            self.remember(draft);
        }
        let cursor = range.start + text.len();
        self.text.replace_range(range, text);
        self.dismissed = false;
        self.selected = 0;
        self.move_to(cursor);
        self.revision += 1;
    }

    fn replace_all(&mut self, text: String) {
        self.text = text;
        self.dismissed = false;
        self.selected = 0;
        self.move_to(self.text.len());
        self.revision += 1;
    }

    /// Move to the first grapheme boundary at or after `at`: an inserted
    /// character can join the one that follows it.
    fn move_to(&mut self, mut at: usize) {
        let mut graphemes = GraphemeCursor::new(at, self.text.len(), true);
        while let Some(c) = self.text[at..].chars().next()
            && !graphemes.is_boundary(&self.text, 0).unwrap_or(true)
        {
            at += c.len_utf8();
            graphemes.set_cursor(at);
        }
        if self.cursor != at {
            self.cursor = at;
            self.revision += 1;
        }
        self.column = None;
    }

    fn before(&self) -> usize {
        let last = self.text[..self.cursor].graphemes(true).next_back();
        self.cursor - last.map_or(0, str::len)
    }

    fn after(&self) -> usize {
        let next = self.text[self.cursor..].graphemes(true).next();
        self.cursor + next.map_or(0, str::len)
    }

    fn rows(&self) -> Vec<Range<usize>> {
        let width = match self.width.get() {
            0 => usize::MAX,
            width => width,
        };
        let (mut rows, mut start, mut used) = (Vec::new(), 0, 0);
        for (at, grapheme) in self.text.grapheme_indices(true) {
            if grapheme == "\n" {
                rows.push(start..at);
                (start, used) = (at + 1, 0);
                continue;
            }
            let needed = cells(grapheme);
            if used + needed > width && at > start {
                rows.push(start..at);
                (start, used) = (at, 0);
            }
            used += needed;
        }
        rows.push(start..self.text.len());
        rows
    }

    fn row(&self, rows: &[Range<usize>]) -> usize {
        rows.partition_point(|row| row.start <= self.cursor)
            .saturating_sub(1)
    }

    /// Lay the text out in `width` cells: the visible rows, and the cursor as
    /// row and column among them.
    pub(crate) fn layout(&self, width: u16, highlight: bool) -> (Vec<Line<'_>>, (u16, u16)) {
        // The cursor needs a cell after a full row.
        self.width.set(usize::from(width).saturating_sub(1).max(1));
        let rows = self.rows();
        let row = self.row(&rows);
        let top = self
            .top
            .get()
            .min(rows.len().saturating_sub(MAX_ROWS))
            .clamp((row + 1).saturating_sub(MAX_ROWS), row);
        self.top.set(top);
        let hits = if highlight {
            find_magic_words(&self.text)
        } else {
            Vec::new()
        };
        let column = cells(&self.text[rows[row].start..self.cursor]);
        let cursor = (
            u16::try_from(row - top).unwrap_or(u16::MAX),
            u16::try_from(column).unwrap_or(u16::MAX),
        );
        let lines = rows
            .into_iter()
            .skip(top)
            .take(MAX_ROWS)
            .map(|row| self.line(row, &hits))
            .collect();
        (lines, cursor)
    }

    fn line(&self, row: Range<usize>, hits: &[MagicWordMatch]) -> Line<'_> {
        let span = |range: Range<usize>, style: Style| {
            let text = &self.text[range];
            let text = if text.contains('\t') {
                Cow::Owned(text.replace('\t', TAB))
            } else {
                Cow::Borrowed(text)
            };
            Span::styled(text, style)
        };
        let mut spans = Vec::new();
        let mut at = row.start;
        for hit in hits {
            let (start, end) = (hit.start.max(at), hit.end.min(row.end));
            if start < end {
                spans.push(span(at..start, Style::new()));
                spans.push(span(start..end, Style::new().yellow().bold()));
                at = end;
            }
        }
        spans.push(span(at..row.end, Style::new()));
        Line::from(spans)
    }
}

/// Terminal cells `text` takes when drawn grapheme by grapheme.
fn cells(text: &str) -> usize {
    text.graphemes(true)
        .map(|grapheme| match grapheme {
            "\t" => TAB.len(),
            _ => Span::raw(grapheme).width(),
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(composer: &mut Composer, codes: &[KeyCode]) {
        for code in codes {
            composer.on_key(KeyEvent::new(*code, KeyModifiers::NONE));
        }
    }

    /// The text with `|` at the cursor.
    fn shown(composer: &Composer) -> String {
        let (before, after) = composer.text.split_at(composer.cursor);
        format!("{before}|{after}")
    }

    fn drawn(composer: &Composer, width: u16) -> (Vec<String>, (u16, u16)) {
        let (lines, cursor) = composer.layout(width, true);
        (lines.iter().map(ToString::to_string).collect(), cursor)
    }

    #[test]
    fn full_width_and_combined_characters_move_and_delete_as_one() {
        let mut composer = Composer::from("界e\u{301}👩‍💻尾");
        press(&mut composer, &[KeyCode::Left, KeyCode::Left]);
        assert_eq!(shown(&composer), "界e\u{301}|👩‍💻尾");
        assert_eq!(drawn(&composer, 40).1, (0, 3), "界 takes two cells");
        press(&mut composer, &[KeyCode::Delete]);
        assert_eq!(shown(&composer), "界e\u{301}|尾");
        press(&mut composer, &[KeyCode::Backspace, KeyCode::Char('中')]);
        assert_eq!(shown(&composer), "界中|尾");
        press(&mut composer, &[KeyCode::Right, KeyCode::Right]);
        assert_eq!(shown(&composer), "界中尾|");
        press(
            &mut composer,
            &[KeyCode::Home, KeyCode::Left, KeyCode::Backspace],
        );
        assert_eq!(shown(&composer), "|界中尾");
    }

    #[test]
    fn a_character_that_joins_its_neighbour_keeps_the_cursor_on_a_boundary() {
        let mut composer = Composer::from("a\u{301}");
        press(&mut composer, &[KeyCode::Home]);
        composer.insert("e");
        assert_eq!(shown(&composer), "e|a\u{301}");
        let mut composer = Composer::from("e");
        composer.insert("\u{301}");
        assert_eq!(shown(&composer), "e\u{301}|");
        press(&mut composer, &[KeyCode::Backspace]);
        assert!(composer.is_empty());
    }

    #[test]
    fn vertical_movement_keeps_the_column_across_full_width_rows() {
        let mut composer = Composer::from("abcdef\n界界\nabcdef");
        press(
            &mut composer,
            &[KeyCode::Left, KeyCode::Left, KeyCode::Left, KeyCode::Up],
        );
        assert_eq!(shown(&composer), "abcdef\n界|界\nabcdef");
        press(&mut composer, &[KeyCode::Up]);
        assert_eq!(shown(&composer), "abc|def\n界界\nabcdef");
        press(&mut composer, &[KeyCode::End]);
        assert_eq!(shown(&composer), "abcdef|\n界界\nabcdef");
        press(&mut composer, &[KeyCode::Down, KeyCode::Home]);
        assert_eq!(shown(&composer), "abcdef\n|界界\nabcdef");
    }

    #[test]
    fn long_rows_wrap_and_the_field_scrolls_after_six_rows() {
        let mut composer = Composer::from("界界界x");
        assert_eq!(
            drawn(&composer, 5),
            (vec!["界界".into(), "界x".into()], (1, 3))
        );
        press(&mut composer, &[KeyCode::Up]);
        assert_eq!(shown(&composer), "界|界界x", "wrapped rows count as rows");
        let mut composer = Composer::from("1\n2\n3\n4\n5\n6\n7");
        assert_eq!(
            drawn(&composer, 5).0,
            ["2", "3", "4", "5", "6", "7"],
            "the cursor row stays visible"
        );
        press(&mut composer, &[KeyCode::Up; 5]);
        assert_eq!(
            drawn(&composer, 5).0[0],
            "2",
            "no scroll before it is needed"
        );
        press(&mut composer, &[KeyCode::Up]);
        assert_eq!(drawn(&composer, 5), {
            let rows = ["1", "2", "3", "4", "5", "6"];
            (rows.map(String::from).to_vec(), (0, 1))
        });
    }

    #[test]
    fn pasted_line_ends_are_unified_and_control_characters_dropped() {
        let composer = Composer::from("a\r\nb\rc\n\td\u{1b}[31m");
        assert_eq!(composer.text(), "a\nb\nc\n\td[31m");
        assert_eq!(drawn(&composer, 40).0[3], "    d[31m");
    }

    #[test]
    fn history_keeps_a_hundred_entries_and_returns_to_the_draft() {
        let mut composer = Composer::default();
        for n in 0..=MAX_HISTORY {
            composer.insert(&format!("entry {n}"));
            assert_eq!(composer.submit(|_| true), format!("entry {n}"));
        }
        composer.insert("draft");
        press(&mut composer, &[KeyCode::Up; MAX_HISTORY + 5]);
        assert_eq!(shown(&composer), "entry 1|", "the oldest of the last 100");
        press(&mut composer, &[KeyCode::Down; MAX_HISTORY - 1]);
        assert_eq!(shown(&composer), "entry 100|");
        press(&mut composer, &[KeyCode::Down, KeyCode::Down]);
        assert_eq!(shown(&composer), "draft|");
    }

    #[test]
    fn editing_a_recalled_entry_keeps_the_replaced_draft_in_the_history() {
        let mut composer = Composer::from("old");
        composer.submit(|_| true);
        composer.insert("draft");
        press(&mut composer, &[KeyCode::Up, KeyCode::Char('!')]);
        assert_eq!(shown(&composer), "old!|");
        press(&mut composer, &[KeyCode::Up]);
        assert_eq!(shown(&composer), "draft|");
        press(&mut composer, &[KeyCode::Down]);
        assert_eq!(shown(&composer), "old!|");
    }

    #[test]
    fn returned_text_goes_before_the_draft_and_its_cursor_stays() {
        let mut composer = Composer::from("draft");
        press(&mut composer, &[KeyCode::Left, KeyCode::Left]);
        composer.put_back("返す\nsecond");
        assert_eq!(shown(&composer), "返す\nsecond\ndra|ft");
        let mut composer = Composer::default();
        composer.put_back("only");
        composer.put_back("");
        assert_eq!(shown(&composer), "only|");
    }

    #[test]
    fn queries_come_from_the_word_at_the_cursor() {
        let query = |text: &str| {
            let composer = Composer::from(text);
            composer
                .query()
                .map(|(range, query)| (range, format!("{query:?}")))
        };
        assert_eq!(query("/mo"), Some((0..3, "Command(\"mo\")".into())));
        assert_eq!(
            query("見て\u{3000}@src/"),
            Some((9..14, "File(\"src/\")".into()))
        );
        for none in ["", "plain", "/model x", "see /model", "a@b", "@a b"] {
            assert_eq!(query(none), None, "{none:?}");
        }
    }

    #[test]
    fn completing_replaces_the_whole_word_and_adds_one_space() {
        let mut composer = Composer::from("see @srrest now");
        press(&mut composer, &[KeyCode::Left; 8]);
        assert_eq!(shown(&composer), "see @sr|rest now");
        let (range, _) = composer
            .query()
            .unwrap_or_else(|| panic!("no query at {}", shown(&composer)));
        composer.complete(range, "@src/a.rs");
        assert_eq!(shown(&composer), "see @src/a.rs |now");
    }
}
