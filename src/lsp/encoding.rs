use serde::{Deserialize, Serialize};

/// LSP zero-based line and UTF-16 code unit character offset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Position {
    pub line: u32,
    pub character: u32,
}

impl Position {
    /// Returns the position after the last character of `text`.
    pub fn end_of(text: &str) -> Self {
        let bytes = text.as_bytes();
        let mut line = 0;
        let mut start = 0;
        for (at, byte) in bytes.iter().enumerate() {
            // LSP also knows `\r` as the end of a line, and `\r\n` as a single one.
            if *byte == b'\n' || (*byte == b'\r' && bytes.get(at + 1) != Some(&b'\n')) {
                line += 1;
                start = at + 1;
            }
        }
        let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        Self {
            line: count(line),
            character: count(text[start..].encode_utf16().count()),
        }
    }
}

/// LSP half-open text range `[start, end)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Range {
    pub start: Position,
    pub end: Position,
}

/// Converts a UTF-8 byte column within a single line into a UTF-16 code-unit column.
///
/// Safely ignores a trailing `\r` (CRLF) and clamps out-of-range offsets to line end.
pub fn utf8_byte_col_to_utf16(line: &str, byte_col: usize) -> u32 {
    let clean = line.strip_suffix('\r').unwrap_or(line);
    let target = byte_col.min(clean.len());
    let mut utf16 = 0u32;
    for (idx, ch) in clean.char_indices() {
        if idx >= target {
            break;
        }
        utf16 = utf16.saturating_add(ch.len_utf16() as u32);
    }
    utf16
}

/// Splits document content into lines without `\n` or trailing `\r`, preserving
/// empty final lines after a trailing newline.
pub fn split_lines_crlf_safe(content: &str) -> Vec<&str> {
    content
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emoji_surrogate_pair_conversion() {
        // "🚀" is 4 UTF-8 bytes and 2 UTF-16 code units.
        let line = "let 🚀 = 42;";
        // 'l','e','t',' ' = 4 bytes, 4 utf16
        assert_eq!(utf8_byte_col_to_utf16(line, 4), 4);
        // After '🚀' (4 + 4 = 8 bytes), UTF-16 offset is 4 + 2 = 6
        assert_eq!(utf8_byte_col_to_utf16(line, 8), 6);
    }

    #[test]
    fn accented_chars_utf8_vs_utf16() {
        // "é" is 2 UTF-8 bytes, 1 UTF-16 code unit.
        let line = "const café = 'ação';";
        let eq_byte = line.find('=').unwrap();
        assert_eq!(utf8_byte_col_to_utf16(line, eq_byte), 11);
    }

    #[test]
    fn end_of_text_counts_lines_like_lsp() {
        let end = |text| {
            let Position { line, character } = Position::end_of(text);
            (line, character)
        };
        assert_eq!(end(""), (0, 0));
        assert_eq!(end("let a"), (0, 5));
        assert_eq!(end("a\nb\n"), (2, 0));
        assert_eq!(end("a\r\nb\rc\r"), (3, 0));
        assert_eq!(end("a\r\n\u{2028}\u{1F680}é"), (1, 4));
    }

    #[test]
    fn crlf_strips_carriage_return_at_line_end() {
        let line = "hello\r";
        assert_eq!(utf8_byte_col_to_utf16(line, 6), 5);
    }
}
