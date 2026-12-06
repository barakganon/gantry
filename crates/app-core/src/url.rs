//! Find a URL at a position in a line of terminal text.

use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;

static URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"https?://[^\s<>"'`]+"#).expect("valid URL regex"));

/// A URL found in a line of terminal text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    /// Columns (char indices) the URL covers.
    pub cols: Range<usize>,
    /// The URL, without trailing punctuation.
    pub url: String,
}

/// Return the link covering char index `col` of `line`.
pub fn link_at(line: &str, col: usize) -> Option<Link> {
    URL.find_iter(line).find_map(|found| {
        let url = found.as_str().trim_end_matches(['.', ',', ')', ']', ';', ':', '!', '?']);
        let start = line[..found.start()].chars().count();
        let cols = start..start + url.chars().count();
        cols.contains(&col).then(|| Link { cols, url: url.to_string() })
    })
}

/// A link's cells: per row, its columns.
pub type LinkCells = Vec<(usize, Range<usize>)>;

/// The link covering `col` of row `row` (of `rows`, each `cols` wide; `text` gives a row's text), followed across
/// rows that wrap: a row filled to its last column runs on into the next row when that one starts with a character.
/// Its cells, per row, and the URL.
pub fn link_across(
    text: &dyn Fn(usize) -> String,
    rows: usize,
    cols: usize,
    row: usize,
    col: usize,
) -> Option<(LinkCells, String)> {
    let full = |row: usize| text(row).chars().count() >= cols;
    let starts = |row: usize| text(row).chars().next().is_some_and(|c| !c.is_whitespace());
    let mut first = row;
    while first > 0 && full(first - 1) && starts(first) {
        first -= 1;
    }
    let mut last = row;
    while last + 1 < rows && full(last) && starts(last + 1) {
        last += 1;
    }
    let joined: String = (first..=last).map(|row| format!("{:cols$}", text(row))).collect();
    let link = link_at(&joined, (row - first) * cols + col)?;
    let cells = (first..=last)
        .filter_map(|row| {
            let start = (row - first) * cols;
            let cells = link.cols.start.max(start)..link.cols.end.min(start + cols);
            (!cells.is_empty()).then(|| (row, cells.start - start..cells.end - start))
        })
        .collect();
    Some((cells, link.url))
}

static PATH: LazyLock<Regex> = LazyLock::new(|| Regex::new(r#"[^\s"'`<>()\[\]{}|│,;]+"#).expect("valid path regex"));
static LINE_SUFFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^(.+?)(?::(\d+))?(?::(\d+))?$").expect("valid line suffix regex"));

/// What looks like a file path in a line of terminal text; whether it exists is the caller's to check.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PathLink {
    /// Columns (char indices) the path and its `:line:col` cover.
    pub cols: Range<usize>,
    /// The path as written, e.g. `~/x` or `src/a.rs`.
    pub path: String,
    /// The line from a `:line` suffix.
    pub line: Option<u32>,
    /// The column from a `:line:col` suffix.
    pub column: Option<u32>,
}

/// Return the path-like word covering char index `col` of `line`: one with a `/`, a leading `~`, or an extension,
/// e.g. `src/main.rs:42:7`, `~/notes`, `Cargo.toml`; a leading `@` (Claude's file mention) is dropped.
pub fn path_at(line: &str, col: usize) -> Option<PathLink> {
    PATH.find_iter(line).find_map(|found| {
        let word = found.as_str().trim_end_matches(['.', ',', ':', '!', '?']);
        let skip = usize::from(word.starts_with('@'));
        let word = &word[skip..];
        let start = line[..found.start()].chars().count() + skip;
        let cols = start..start + word.chars().count();
        if !cols.contains(&col) || word.contains("://") {
            return None;
        }
        let parts = LINE_SUFFIX.captures(word)?;
        let path = parts.get(1)?.as_str();
        let number = |at: usize| parts.get(at).and_then(|n| n.as_str().parse().ok());
        let named = path.contains('/')
            || path.starts_with('~')
            || path.rsplit_once('.').is_some_and(|(stem, ext)| {
                !stem.is_empty() && !ext.is_empty() && ext.chars().all(|ch| ch.is_ascii_alphanumeric())
            });
        named.then(|| PathLink { cols, path: path.to_string(), line: number(2), column: number(3) })
    })
}

/// Documents and media: they open in their default app rather than an editor.
const DOCUMENTS: &[&str] = &[
    "html", "htm", "pdf", "svg", "png", "jpg", "jpeg", "gif", "webp", "heic", "bmp", "tiff", "ico", "mp4", "mov",
    "m4v", "webm", "mp3", "wav", "m4a", "doc", "docx", "xls", "xlsx", "ppt", "pptx", "key", "numbers", "pages", "zip",
    "dmg", "pkg", "app", "dxf", "dwg",
];

/// Whether a file at `path` belongs in a code editor: anything but documents and media.
pub fn opens_in_editor(path: &std::path::Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .is_none_or(|ext| !DOCUMENTS.contains(&ext.to_ascii_lowercase().as_str()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn documents_open_in_their_app_and_code_in_the_editor() {
        use std::path::Path;
        for path in ["report.html", "plan.PDF", "shot.png", "plan.svg", "deck.pptx"] {
            assert!(!opens_in_editor(Path::new(path)), "{path}");
        }
        for path in ["main.rs", "notes.md", "data.json", "Makefile", "data.csv"] {
            assert!(opens_in_editor(Path::new(path)), "{path}");
        }
    }

    #[test]
    fn finds_paths_with_lines_and_skips_plain_words() {
        let link = path_at("⎿  Read crates/app/src/main.rs:42:7 (12 lines)", 12).unwrap();
        assert_eq!(
            (link.cols, link.path.as_str(), link.line, link.column),
            (8..35, "crates/app/src/main.rs", Some(42), Some(7))
        );
        assert_eq!(path_at("see ~/notes.", 6).map(|l| l.path).as_deref(), Some("~/notes"));
        assert_eq!(path_at("edit @Cargo.toml now", 7).map(|l| (l.cols, l.path)), Some((6..16, "Cargo.toml".into())));
        assert_eq!(path_at("plain words here", 2), None);
        assert_eq!(path_at("go to https://x.io/p", 8), None);
    }

    fn url_at(line: &str, col: usize) -> Option<String> {
        link_at(line, col).map(|link| link.url)
    }

    #[test]
    fn finds_url_under_column() {
        let line = "see https://example.com/a?b=1 now";
        assert_eq!(url_at(line, 4).as_deref(), Some("https://example.com/a?b=1"));
        assert_eq!(url_at(line, 28).as_deref(), Some("https://example.com/a?b=1"));
        assert_eq!(url_at(line, 2), None);
        assert_eq!(url_at(line, 30), None);
    }

    #[test]
    fn trailing_punctuation_is_not_part_of_url() {
        assert_eq!(url_at("(https://x.io/p).", 5).as_deref(), Some("https://x.io/p"));
    }

    #[test]
    fn link_reports_its_column_range() {
        let link = link_at("see https://x.io/p now", 6).unwrap();
        assert_eq!((link.cols, link.url.as_str()), (4..18, "https://x.io/p"));
    }

    #[test]
    fn a_link_wrapped_over_rows_is_found_from_any_of_them() {
        let rows = ["see https:/", "/x.io/a/b/c", "d) after", "  https://y"];
        let text = |row: usize| rows[row].to_string();
        let whole = Some((vec![(0, 4..11), (1, 0..11), (2, 0..1)], "https://x.io/a/b/cd".to_string()));
        assert_eq!(link_across(&text, 4, 11, 0, 6), whole);
        assert_eq!(link_across(&text, 4, 11, 2, 0), whole);
        assert_eq!(link_across(&text, 4, 11, 2, 4), None);
        assert_eq!(link_across(&text, 4, 11, 3, 4), Some((vec![(3, 2..11)], "https://y".to_string())));
    }

    #[test]
    fn columns_count_chars_not_bytes() {
        let line = "שלום http://a.b";
        assert_eq!(url_at(line, 5).as_deref(), Some("http://a.b"));
    }
}
