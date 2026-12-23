//! What a collapsed tool block shows of an output: line counts, the changed
//! lines of a diff, and the latest lines. A digest is fed with the whole output,
//! of which a [`super::ToolBlock`] stores only the start.

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use super::{MAX_TOOL_DETAIL_BYTES, append_bounded};

const MAX_DIFF_BYTES: usize = 8 * 1024;
/// Latest lines kept of an output.
const MAX_LATEST_LINES: usize = 5;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DiffRowKind {
    Added,
    Removed,
    Context,
    /// A message of the tool, or the name of one of several files.
    Note,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiffRow {
    pub kind: DiffRowKind,
    /// Line number in the new file, or in the old one for a removed line.
    pub number: u64,
    pub text: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OutputDigest {
    pub total: usize,
    /// Lines that carry a line number, as in the listing of a file.
    pub numbered: usize,
    pub added: usize,
    pub removed: usize,
    /// The diff without its headers.
    pub diff: Vec<DiffRow>,
    /// Rows left out of `diff` because it is too long.
    pub cut: usize,
    latest: VecDeque<String>,
    /// The start of a line whose end has not arrived.
    partial: String,
    #[serde(skip)]
    parser: DiffParser,
    #[serde(skip)]
    diff_bytes: usize,
    /// Name in the last `---` header.
    #[serde(skip)]
    old_name: String,
    /// The only file so far, and where its rows start.
    #[serde(skip)]
    first_file: Option<(usize, String)>,
    #[serde(skip)]
    files: usize,
}

impl OutputDigest {
    pub(super) fn push(&mut self, text: &str) {
        let mut pieces = text.split('\n');
        if let Some(piece) = pieces.next() {
            append_bounded(&mut self.partial, piece, MAX_TOOL_DETAIL_BYTES);
        }
        for piece in pieces {
            self.end_line();
            append_bounded(&mut self.partial, piece, MAX_TOOL_DETAIL_BYTES);
        }
    }

    /// The output is complete; keep what a finished block shows.
    pub(super) fn finish(&mut self, edits_files: bool) {
        if !self.partial.is_empty() {
            self.end_line();
        }
        self.latest = VecDeque::new();
        if !edits_files {
            self.diff = Vec::new();
        }
    }

    pub(crate) fn latest(&self) -> impl Iterator<Item = &str> {
        let partial = (!self.partial.is_empty()).then_some(self.partial.as_str());
        let count = self.latest.len() + usize::from(partial.is_some());
        self.latest
            .iter()
            .map(String::as_str)
            .chain(partial)
            .skip(count.saturating_sub(MAX_LATEST_LINES))
    }

    pub(crate) fn bytes(&self) -> usize {
        let rows = self.diff.len() * size_of::<DiffRow>();
        rows + self.diff.iter().map(|row| row.text.len()).sum::<usize>()
    }

    fn end_line(&mut self) {
        let mut line = std::mem::take(&mut self.partial);
        if line.ends_with('\r') {
            line.pop();
        }
        self.total += 1;
        self.numbered += usize::from(is_numbered(&line));
        self.diff_line(&line);
        if self.latest.len() == MAX_LATEST_LINES {
            self.latest.pop_front();
        }
        self.latest.push_back(line);
    }

    fn diff_line(&mut self, line: &str) {
        match self.parser.next(line) {
            DiffLine::Added(number) => {
                self.added += 1;
                self.row(DiffRowKind::Added, number, &line[1..]);
            }
            DiffLine::Removed(number) => {
                self.removed += 1;
                self.row(DiffRowKind::Removed, number, &line[1..]);
            }
            DiffLine::Context(number) => self.row(DiffRowKind::Context, number, &line[1..]),
            DiffLine::OldFile(name) => self.old_name = name.to_string(),
            DiffLine::NewFile(name) => self.start_file(name),
            DiffLine::Marker => {}
            // Before the diff only failures matter, after it every message.
            DiffLine::Other => {
                if line.trim_start().starts_with('✗') || self.files > 0 && !line.trim().is_empty()
                {
                    self.row(DiffRowKind::Note, 0, line);
                }
            }
        }
    }

    fn start_file(&mut self, name: &str) {
        let name = if name == "/dev/null" {
            std::mem::take(&mut self.old_name)
        } else {
            name.to_string()
        };
        self.files += 1;
        if self.files == 1 {
            self.first_file = Some((self.diff.len(), name));
            return;
        }
        // The names matter only once there are several files.
        if let Some((at, text)) = self.first_file.take() {
            let row = DiffRow {
                kind: DiffRowKind::Note,
                number: 0,
                text,
            };
            self.diff.insert(at, row);
        }
        self.row(DiffRowKind::Note, 0, &name);
    }

    fn row(&mut self, kind: DiffRowKind, number: u64, text: &str) {
        if self.cut > 0 || self.diff_bytes + text.len() > MAX_DIFF_BYTES {
            self.cut += 1;
            return;
        }
        self.diff_bytes += text.len() + size_of::<DiffRow>();
        self.diff.push(DiffRow {
            kind,
            number,
            text: text.to_string(),
        });
    }
}

/// Whether the line starts with a line number, as in `   12\ttext`.
fn is_numbered(line: &str) -> bool {
    let line = line.trim_start_matches(' ');
    let rest = line.trim_start_matches(|c: char| c.is_ascii_digit());
    rest.len() < line.len() && rest.starts_with(['\t', '→'])
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DiffLine<'a> {
    Added(u64),
    Removed(u64),
    Context(u64),
    OldFile(&'a str),
    NewFile(&'a str),
    /// A fence, a hunk header, or a remark of the diff itself.
    Marker,
    Other,
}

/// Tells the lines of unified diffs from the text around them, so that a list
/// with `-` or `+` in front is not taken for changes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct DiffParser {
    fenced: bool,
    /// The last line was a `---` header.
    old_header: bool,
    /// Inside a diff with file headers.
    unified: bool,
    old: Side,
    new: Side,
}

/// Next line number and remaining lines of one side of a hunk.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Side {
    number: u64,
    left: u64,
}

impl Side {
    fn step(&mut self) -> u64 {
        self.left -= 1;
        self.number += 1;
        self.number - 1
    }
}

impl DiffParser {
    pub(crate) fn next<'a>(&mut self, line: &'a str) -> DiffLine<'a> {
        let old_header = std::mem::take(&mut self.old_header);
        if self.old.left > 0 || self.new.left > 0 {
            match line.as_bytes().first() {
                Some(b'-') if self.old.left > 0 => return DiffLine::Removed(self.old.step()),
                Some(b'+') if self.new.left > 0 => return DiffLine::Added(self.new.step()),
                Some(b' ') if self.old.left > 0 && self.new.left > 0 => {
                    self.old.step();
                    return DiffLine::Context(self.new.step());
                }
                Some(b'\\') => return DiffLine::Marker,
                _ => (self.old, self.new) = Default::default(),
            }
        }
        if line == "```diff" {
            self.fenced = true;
        } else if line == "```" && self.fenced {
            (self.fenced, self.unified) = (false, false);
        } else if let Some(name) = line.strip_prefix("--- ") {
            self.old_header = true;
            self.unified = false;
            return DiffLine::OldFile(file_name(name, "a/"));
        } else if let Some(name) = line.strip_prefix("+++ ").filter(|_| old_header) {
            self.unified = true;
            return DiffLine::NewFile(file_name(name, "b/"));
        } else if line.starts_with("@@ ") && (self.fenced || self.unified) {
            (self.old, self.new) = hunk(line).unwrap_or_default();
        } else if !line.starts_with("\\ ") {
            self.unified = false;
            return DiffLine::Other;
        }
        DiffLine::Marker
    }
}

fn file_name<'a>(name: &'a str, prefix: &str) -> &'a str {
    // Some tools add a tab and a time.
    let name = name.split('\t').next().unwrap_or(name);
    name.strip_prefix(prefix).unwrap_or(name)
}

fn hunk(header: &str) -> Option<(Side, Side)> {
    fn side(range: &str, sign: char) -> Option<Side> {
        let range = range.strip_prefix(sign)?;
        let (number, left) = range.split_once(',').unwrap_or((range, "1"));
        Some(Side {
            number: number.parse().ok()?,
            left: left.parse().ok()?,
        })
    }

    let mut fields = header.strip_prefix("@@ ")?.split_whitespace();
    let old = side(fields.next()?, '-')?;
    let new = side(fields.next()?, '+')?;
    (fields.next()? == "@@").then_some((old, new))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn digest(pieces: &[&str]) -> OutputDigest {
        let mut digest = OutputDigest::default();
        for piece in pieces {
            digest.push(piece);
        }
        digest.finish(true);
        digest
    }

    fn rows(digest: &OutputDigest) -> Vec<String> {
        digest
            .diff
            .iter()
            .map(|row| {
                let sign = match row.kind {
                    DiffRowKind::Added => '+',
                    DiffRowKind::Removed => '-',
                    DiffRowKind::Context => ' ',
                    DiffRowKind::Note => '!',
                };
                format!("{}{sign}{}", row.number, row.text)
            })
            .collect()
    }

    /// The shape of jcode's `edit` output.
    const EDIT: &str = "Edited notes.txt: replaced 2 occurrence(s)\n\
        3- old\n3+ new\n\nContext after edit (lines 2-4):\n   2│ keep\n\n\
        File diff:\n```diff\n--- a/notes.txt\n+++ b/notes.txt\n\
        @@ -2,3 +2,4 @@\n keep\n-old\n+new\n+--- more\n end\n\
        @@ -40 +41 @@\n-last\n\\ No newline at end of file\n+LAST\n```\n";

    #[test]
    fn an_edit_is_reduced_to_its_numbered_changes() {
        let whole = digest(&[EDIT]);
        assert_eq!(
            rows(&whole),
            [
                "2 keep",
                "3-old",
                "3+new",
                "4+--- more",
                "5 end",
                "40-last",
                "41+LAST"
            ]
        );
        assert_eq!((whole.added, whole.removed), (3, 2));
        // Pieces can end anywhere, also inside a line.
        let letters: Vec<_> = EDIT.split_inclusive(|_| true).collect();
        assert_eq!(digest(&letters), whole);
    }

    #[test]
    fn text_that_only_looks_like_a_diff_is_none() {
        let text = "--- notes\n- one\n+ two\n@@ -1 +1 @@\n-old\n+new\n";
        assert_eq!(rows(&digest(&[text])), Vec::<String>::new());
    }

    #[test]
    fn several_files_and_messages_stay_recognizable() {
        let text = "✓ a.txt: created\n✗ c.txt: not found\n\nFile diff:\n```diff\n\
            --- /dev/null\n+++ b/a.txt\n@@ -0,0 +1 @@\n+a\n\
            --- a/b.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-b\n```\nError: hook failed\n";
        assert_eq!(
            rows(&digest(&[text])),
            [
                "0!✗ c.txt: not found",
                "0!a.txt",
                "1+a",
                "0!b.txt",
                "1-b",
                "0!Error: hook failed"
            ]
        );
    }

    #[test]
    fn counts_cover_a_diff_that_is_too_long_to_keep() {
        let mut text = "```diff\n--- a/x\n+++ b/x\n@@ -0,0 +1,5000 @@\n".to_string();
        text.push_str(&"+a line of some length\n".repeat(5000));
        let digest = digest(&[&text, "```\n"]);
        assert_eq!(digest.added, 5000);
        assert_eq!(digest.diff.len() + digest.cut, 5000);
        assert!(digest.bytes() <= MAX_DIFF_BYTES + size_of::<DiffRow>());
    }

    #[test]
    fn only_numbered_lines_of_a_listing_count() {
        let listing = digest(&["    1\tone\n    2\t\n", "   10\tten\n\n... 5 more lines\n"]);
        assert_eq!(listing.numbered, 3);
        assert_eq!(digest(&["Image: a.png\n2 of 3\n"]).numbered, 0);
    }

    #[test]
    fn the_latest_lines_include_an_unfinished_one() {
        let mut digest = OutputDigest::default();
        for n in 1..=9 {
            digest.push(&format!("row {n}\r\n"));
        }
        digest.push("tail");
        let latest: Vec<_> = digest.latest().collect();
        assert_eq!(latest, ["row 6", "row 7", "row 8", "row 9", "tail"]);
    }
}
