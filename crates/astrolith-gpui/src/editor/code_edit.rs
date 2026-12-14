#![allow(dead_code)]

//! Pure IDE code-editing operations independent of GPUI views and state.
//!
//! Each edit transforms a source string and byte selection into a new string
//! and adjusted byte selection while preserving line endings and UTF-8
//! boundaries.

use std::collections::HashMap;
use std::ops::Range;
use std::path::{Component, Path, PathBuf};

/// Comment delimiter syntax for a source language.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CommentSyntax {
    Line(&'static str),
    Block(&'static str, &'static str),
}

impl CommentSyntax {
    /// Resolve the comment syntax for a language identifier.
    pub(crate) fn for_language(language: &str) -> Option<Self> {
        match language.trim().to_ascii_lowercase().as_str() {
            "ts" | "typescript" | "tsx" | "js" | "javascript" | "jsx" | "jsonc" | "rs" | "rust"
            | "scss" | "less" => Some(Self::Line("//")),
            "css" => Some(Self::Block("/*", "*/")),
            "astro" | "html" | "xml" | "svg" | "svelte" | "vue" | "markdown" | "md" | "mdx" => {
                Some(Self::Block("<!--", "-->"))
            }
            "yaml" | "yml" | "toml" | "sh" | "bash" | "zsh" | "env" | "gitignore"
            | "dockerfile" | "makefile" | "python" | "py" => Some(Self::Line("#")),
            _ => None,
        }
    }
}

/// Output of a pure text transformation together with the adjusted selection.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TextEditResult {
    pub text: String,
    pub selection: Range<usize>,
}

#[derive(Clone, Copy, Debug)]
struct LineSpan {
    start: usize,
    content_end: usize,
    end: usize,
}

fn line_spans(source: &str) -> Vec<LineSpan> {
    let bytes = source.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\n' {
            let content_end = if i > start && bytes[i - 1] == b'\r' {
                i - 1
            } else {
                i
            };
            lines.push(LineSpan {
                start,
                content_end,
                end: i + 1,
            });
            start = i + 1;
        }
        i += 1;
    }
    lines.push(LineSpan {
        start,
        content_end: bytes.len(),
        end: bytes.len(),
    });
    lines
}

fn floor_char_boundary(source: &str, offset: usize) -> usize {
    let mut clamped = offset.min(source.len());
    while clamped > 0 && !source.is_char_boundary(clamped) {
        clamped -= 1;
    }
    clamped
}

fn normalize_selection(source: &str, selection: Range<usize>) -> Range<usize> {
    let a = floor_char_boundary(source, selection.start);
    let b = floor_char_boundary(source, selection.end);
    a.min(b)..a.max(b)
}

fn line_index_at(lines: &[LineSpan], offset: usize) -> usize {
    lines
        .partition_point(|line| line.start <= offset)
        .saturating_sub(1)
        .min(lines.len().saturating_sub(1))
}

fn covered_line_range(lines: &[LineSpan], selection: &Range<usize>) -> (usize, usize) {
    let first = line_index_at(lines, selection.start);
    let last = if selection.start == selection.end {
        first
    } else {
        line_index_at(lines, selection.end - 1)
    };
    (first, last)
}

fn leading_indent_len(content: &str) -> usize {
    content
        .bytes()
        .take_while(|byte| *byte == b' ' || *byte == b'\t')
        .count()
}

fn map_offset(offset: usize, edits: &[(Range<usize>, usize)], bias_right: bool) -> usize {
    let mut shifted = offset as isize;
    for (range, inserted_len) in edits {
        if offset < range.start {
            break;
        }
        if offset == range.start {
            if range.is_empty() && bias_right {
                shifted += *inserted_len as isize;
            }
            break;
        }
        if offset < range.end {
            shifted += (*inserted_len as isize) - ((offset - range.start) as isize);
            break;
        }
        shifted += (*inserted_len as isize) - (range.len() as isize);
    }
    shifted.max(0) as usize
}

fn apply_edits(source: &str, edits: &[(Range<usize>, String)]) -> String {
    let mut out = String::with_capacity(source.len());
    let mut cursor = 0;
    for (range, replacement) in edits {
        out.push_str(&source[cursor..range.start]);
        out.push_str(replacement);
        cursor = range.end;
    }
    out.push_str(&source[cursor..]);
    out
}

/// Toggle line or block comments over the selection or current line.
pub(crate) fn toggle_source_comment(
    source: &str,
    selection: Range<usize>,
    syntax: CommentSyntax,
) -> Option<TextEditResult> {
    let selection = normalize_selection(source, selection);
    match syntax {
        CommentSyntax::Line(prefix) => toggle_line_comment(source, selection, prefix),
        CommentSyntax::Block(open, close) => toggle_block_comment(source, selection, open, close),
    }
}

fn toggle_line_comment(
    source: &str,
    selection: Range<usize>,
    prefix: &str,
) -> Option<TextEditResult> {
    let lines = line_spans(source);
    let (first, last) = covered_line_range(&lines, &selection);
    let non_empty: Vec<LineSpan> = lines[first..=last]
        .iter()
        .copied()
        .filter(|line| !source[line.start..line.content_end].trim().is_empty())
        .collect();
    if non_empty.is_empty() {
        return None;
    }

    let all_commented = non_empty.iter().all(|line| {
        let content = &source[line.start..line.content_end];
        let indent = leading_indent_len(content);
        content[indent..].starts_with(prefix)
    });

    let edits: Vec<(Range<usize>, String)> = if all_commented {
        non_empty
            .iter()
            .map(|line| {
                let content = &source[line.start..line.content_end];
                let indent = leading_indent_len(content);
                let start = line.start + indent;
                let mut end = start + prefix.len();
                if source.as_bytes().get(end) == Some(&b' ') {
                    end += 1;
                }
                (start..end, String::new())
            })
            .collect()
    } else {
        let min_indent = non_empty
            .iter()
            .map(|line| leading_indent_len(&source[line.start..line.content_end]))
            .min()
            .unwrap_or(0);
        let insertion = format!("{prefix} ");
        non_empty
            .iter()
            .map(|line| {
                let pos = line.start + min_indent;
                (pos..pos, insertion.clone())
            })
            .collect()
    };

    let edit_lens: Vec<(Range<usize>, usize)> = edits
        .iter()
        .map(|(range, replacement)| (range.clone(), replacement.len()))
        .collect();
    let bias_right = selection.start == selection.end;
    let new_start = map_offset(selection.start, &edit_lens, bias_right);
    let new_end = map_offset(selection.end, &edit_lens, bias_right);
    let text = apply_edits(source, &edits);
    Some(TextEditResult {
        text,
        selection: new_start..new_end.max(new_start),
    })
}

fn unwrap_block_inner<'a>(wrapped: &'a str, open: &str, close: &str) -> Option<(&'a str, usize)> {
    if wrapped.len() < open.len() + close.len()
        || !wrapped.starts_with(open)
        || !wrapped.ends_with(close)
    {
        return None;
    }
    let middle = &wrapped[open.len()..wrapped.len() - close.len()];
    let leading_space = usize::from(middle.starts_with(' '));
    let inner = middle.strip_prefix(' ').unwrap_or(middle);
    let inner = inner.strip_suffix(' ').unwrap_or(inner);
    Some((inner, open.len() + leading_space))
}

fn toggle_block_comment(
    source: &str,
    selection: Range<usize>,
    open: &str,
    close: &str,
) -> Option<TextEditResult> {
    if selection.start < selection.end {
        let selected = &source[selection.start..selection.end];
        if let Some((inner, _)) = unwrap_block_inner(selected, open, close) {
            let mut text = String::with_capacity(source.len());
            text.push_str(&source[..selection.start]);
            text.push_str(inner);
            text.push_str(&source[selection.end..]);
            return Some(TextEditResult {
                text,
                selection: selection.start..selection.start + inner.len(),
            });
        }
        let before = &source[..selection.start];
        let after = &source[selection.end..];
        let open_with_space = format!("{open} ");
        let close_with_space = format!(" {close}");
        let open_match = if before.ends_with(&open_with_space) {
            Some(open_with_space.len())
        } else if before.ends_with(open) {
            Some(open.len())
        } else {
            None
        };
        let close_match = if after.starts_with(&close_with_space) {
            Some(close_with_space.len())
        } else if after.starts_with(close) {
            Some(close.len())
        } else {
            None
        };
        if let (Some(open_len), Some(close_len)) = (open_match, close_match) {
            let new_start = selection.start - open_len;
            let new_end = new_start + selected.len();
            let mut text = String::with_capacity(source.len() - open_len - close_len);
            text.push_str(&source[..new_start]);
            text.push_str(selected);
            text.push_str(&source[selection.end + close_len..]);
            return Some(TextEditResult {
                text,
                selection: new_start..new_end,
            });
        }
        let wrapped = format!("{open} {selected} {close}");
        let mut text = String::with_capacity(source.len() + open.len() + close.len() + 2);
        text.push_str(&source[..selection.start]);
        text.push_str(&wrapped);
        text.push_str(&source[selection.end..]);
        return Some(TextEditResult {
            text,
            selection: selection.start..selection.start + wrapped.len(),
        });
    }

    let lines = line_spans(source);
    let line = lines[line_index_at(&lines, selection.start)];
    let content = &source[line.start..line.content_end];
    let indent = leading_indent_len(content);
    let trimmed_end = content.trim_end_matches([' ', '\t']).len();
    if indent >= trimmed_end {
        return None;
    }
    let target_start = line.start + indent;
    let target_end = line.start + trimmed_end;
    let trimmed = &source[target_start..target_end];
    let caret = selection.start;

    if let Some((inner, lead_trim)) = unwrap_block_inner(trimmed, open, close) {
        let mut text = String::with_capacity(source.len());
        text.push_str(&source[..target_start]);
        text.push_str(inner);
        text.push_str(&source[target_end..]);
        let new_caret = if caret <= target_start {
            caret
        } else if caret >= target_end {
            caret - (trimmed.len() - inner.len())
        } else {
            target_start
                + caret
                    .saturating_sub(target_start + lead_trim)
                    .min(inner.len())
        };
        return Some(TextEditResult {
            text,
            selection: new_caret..new_caret,
        });
    }

    let wrapped = format!("{open} {trimmed} {close}");
    let mut text = String::with_capacity(source.len() + open.len() + close.len() + 2);
    text.push_str(&source[..target_start]);
    text.push_str(&wrapped);
    text.push_str(&source[target_end..]);
    let new_caret = if caret < target_start {
        caret
    } else if caret > target_end {
        caret + (wrapped.len() - trimmed.len())
    } else {
        caret + open.len() + 1
    };
    Some(TextEditResult {
        text,
        selection: new_caret..new_caret,
    })
}

/// Move all lines covered by `selection` one line up or down.
pub(crate) fn move_lines(
    source: &str,
    selection: Range<usize>,
    up: bool,
) -> Option<TextEditResult> {
    let selection = normalize_selection(source, selection);
    let lines = line_spans(source);
    let (first, last) = covered_line_range(&lines, &selection);

    if up {
        if first == 0 {
            return None;
        }
        let neighbor = lines[first - 1];
        let block_start = lines[first].start;
        let block_content_end = lines[last].content_end;
        let sep = &source[neighbor.content_end..neighbor.end];
        let neighbor_content = &source[neighbor.start..neighbor.content_end];
        let block_content = &source[block_start..block_content_end];

        let mut text = String::with_capacity(source.len());
        text.push_str(&source[..neighbor.start]);
        text.push_str(block_content);
        text.push_str(sep);
        text.push_str(neighbor_content);
        text.push_str(&source[block_content_end..]);

        let shift = neighbor_content.len() + sep.len();
        let new_start = selection.start - shift;
        let new_end = if selection.end <= block_content_end {
            selection.end - shift
        } else {
            neighbor.start + block_content.len() + sep.len()
        };
        Some(TextEditResult {
            text,
            selection: new_start..new_end,
        })
    } else {
        if last + 1 >= lines.len() {
            return None;
        }
        let neighbor = lines[last + 1];
        let block_start = lines[first].start;
        let block_content_end = lines[last].content_end;
        let sep = &source[block_content_end..lines[last].end];
        let neighbor_content = &source[neighbor.start..neighbor.content_end];
        let block_content = &source[block_start..block_content_end];

        let mut text = String::with_capacity(source.len());
        text.push_str(&source[..block_start]);
        text.push_str(neighbor_content);
        text.push_str(sep);
        text.push_str(block_content);
        text.push_str(&source[neighbor.content_end..]);

        let shift = neighbor_content.len() + sep.len();
        let new_block_start = block_start + shift;
        let neighbor_eol_len = neighbor.end - neighbor.content_end;
        let new_start = selection.start + shift;
        let new_end = if selection.end <= block_content_end {
            selection.end + shift
        } else {
            new_block_start + block_content.len() + neighbor_eol_len
        };
        Some(TextEditResult {
            text,
            selection: new_start..new_end,
        })
    }
}

/// Duplicate all lines covered by `selection` immediately below and select the copy.
pub(crate) fn duplicate_selection_or_lines(
    source: &str,
    selection: Range<usize>,
) -> Option<TextEditResult> {
    let selection = normalize_selection(source, selection);
    let lines = line_spans(source);
    let (first, last) = covered_line_range(&lines, &selection);
    let block_start = lines[first].start;
    let block_content_end = lines[last].content_end;
    let block_content = &source[block_start..block_content_end];
    let eol = if lines[last].end > lines[last].content_end {
        &source[lines[last].content_end..lines[last].end]
    } else if source.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };

    let mut text = String::with_capacity(source.len() + eol.len() + block_content.len());
    text.push_str(&source[..block_content_end]);
    text.push_str(eol);
    text.push_str(block_content);
    text.push_str(&source[block_content_end..]);

    let shift = block_content.len() + eol.len();
    Some(TextEditResult {
        text,
        selection: (selection.start + shift)..(selection.end + shift),
    })
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

/// Return the identifier/word byte range containing or touching `offset`.
pub(crate) fn word_range_at(source: &str, offset: usize) -> Option<Range<usize>> {
    let offset = floor_char_boundary(source, offset);
    let next_is_word = source[offset..].chars().next().is_some_and(is_word_char);
    let prev_is_word = source[..offset]
        .chars()
        .next_back()
        .is_some_and(is_word_char);
    if !next_is_word && !prev_is_word {
        return None;
    }

    let mut start = offset;
    for ch in source[..offset].chars().rev() {
        if !is_word_char(ch) {
            break;
        }
        start -= ch.len_utf8();
    }

    let mut end = offset;
    for ch in source[offset..].chars() {
        if !is_word_char(ch) {
            break;
        }
        end += ch.len_utf8();
    }

    (start < end).then_some(start..end)
}

/// Find the next occurrence of `needle` at or after `search_from`, wrapping to `0..search_from`,
/// while skipping any range present in `exclude`.
pub(crate) fn next_occurrence_range(
    source: &str,
    needle: &str,
    search_from: usize,
    exclude: &[Range<usize>],
) -> Option<Range<usize>> {
    if needle.is_empty() || needle.len() > source.len() {
        return None;
    }
    let search_from = floor_char_boundary(source, search_from);

    let mut cursor = search_from;
    while cursor <= source.len() {
        let Some(rel) = source[cursor..].find(needle) else {
            break;
        };
        let start = cursor + rel;
        let candidate = start..start + needle.len();
        if !exclude.contains(&candidate) {
            return Some(candidate);
        }
        cursor = candidate.end;
    }

    let mut cursor = 0;
    while cursor < search_from {
        let Some(rel) = source[cursor..].find(needle) else {
            break;
        };
        let start = cursor + rel;
        if start >= search_from {
            break;
        }
        let candidate = start..start + needle.len();
        if !exclude.contains(&candidate) {
            return Some(candidate);
        }
        cursor = candidate.end;
    }

    None
}

fn parse_positive_usize(part: &str) -> Option<usize> {
    let trimmed = part.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let value = trimmed.parse::<usize>().ok()?;
    (value > 0).then_some(value)
}

/// Parse a 1-based `"line"` or `"line:column"` / `"line,column"` specification.
pub(crate) fn parse_line_column(input: &str) -> Option<(usize, Option<usize>)> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((line_part, col_part)) = trimmed.split_once([':', ',']) {
        let line = parse_positive_usize(line_part)?;
        let column = parse_positive_usize(col_part)?;
        Some((line, Some(column)))
    } else {
        let line = parse_positive_usize(trimmed)?;
        Some((line, None))
    }
}

fn normal_components(path: &Path, root: Option<&Path>) -> Vec<String> {
    let relative = root
        .and_then(|root| path.strip_prefix(root).ok())
        .unwrap_or(path);
    let components: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            Component::Normal(part) => Some(part.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if components.is_empty() {
        vec![path.to_string_lossy().into_owned()]
    } else {
        components
    }
}

/// Compute tab labels using `file_name()` when unique, or the shortest
/// distinguishing parent path prefix when multiple tabs share a basename.
pub(crate) fn disambiguate_tab_labels(paths: &[PathBuf], root: Option<&Path>) -> Vec<String> {
    let parts: Vec<Vec<String>> = paths
        .iter()
        .map(|path| normal_components(path, root))
        .collect();
    let mut depths: Vec<usize> = vec![1; parts.len()];

    loop {
        let labels: Vec<String> = parts
            .iter()
            .zip(&depths)
            .map(|(components, &depth)| {
                let start = components.len().saturating_sub(depth);
                components[start..].join("/")
            })
            .collect();

        let mut counts: HashMap<&str, usize> = HashMap::with_capacity(labels.len());
        for label in &labels {
            *counts.entry(label.as_str()).or_insert(0) += 1;
        }

        let mut expanded = false;
        for (index, label) in labels.iter().enumerate() {
            if counts[label.as_str()] > 1 && depths[index] < parts[index].len() {
                depths[index] += 1;
                expanded = true;
            }
        }
        if !expanded {
            return labels;
        }
    }
}

/// Detect the line ending label for a document (`"CRLF"` or `"LF"`).
pub(crate) fn detect_line_ending(text: &str) -> &'static str {
    if text.contains("\r\n") { "CRLF" } else { "LF" }
}

/// Human-readable display name for a language identifier.
pub(crate) fn language_display_name(language: &str) -> &'static str {
    match language.trim().to_ascii_lowercase().as_str() {
        "astro" => "Astro",
        "ts" | "typescript" => "TypeScript",
        "tsx" => "TSX",
        "js" | "javascript" => "JavaScript",
        "jsx" => "JSX",
        "md" | "markdown" => "Markdown",
        "mdx" => "MDX",
        "css" => "CSS",
        "scss" => "SCSS",
        "less" => "Less",
        "json" => "JSON",
        "jsonc" => "JSONC",
        "html" => "HTML",
        "xml" => "XML",
        "svg" => "SVG",
        "yaml" | "yml" => "YAML",
        "toml" => "TOML",
        "svelte" => "Svelte",
        "vue" => "Vue",
        "rs" | "rust" => "Rust",
        "sh" | "bash" | "zsh" => "Shell",
        "py" | "python" => "Python",
        _ => "Plain text",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comment_syntax_maps_supported_languages() {
        for lang in [
            "ts",
            "typescript",
            "tsx",
            "js",
            "javascript",
            "jsx",
            "jsonc",
            "rs",
            "rust",
            "scss",
            "less",
            "TypeScript",
        ] {
            assert_eq!(
                CommentSyntax::for_language(lang),
                Some(CommentSyntax::Line("//")),
                "expected // for {lang}"
            );
        }
        assert_eq!(
            CommentSyntax::for_language("css"),
            Some(CommentSyntax::Block("/*", "*/"))
        );
        for lang in [
            "astro", "html", "xml", "svg", "svelte", "vue", "markdown", "md", "mdx",
        ] {
            assert_eq!(
                CommentSyntax::for_language(lang),
                Some(CommentSyntax::Block("<!--", "-->")),
                "expected HTML block comment for {lang}"
            );
        }
        for lang in [
            "yaml",
            "yml",
            "toml",
            "sh",
            "bash",
            "zsh",
            "env",
            "gitignore",
            "dockerfile",
            "makefile",
            "python",
            "py",
        ] {
            assert_eq!(
                CommentSyntax::for_language(lang),
                Some(CommentSyntax::Line("#")),
                "expected # for {lang}"
            );
        }
        assert_eq!(CommentSyntax::for_language("json"), None);
        assert_eq!(CommentSyntax::for_language("text"), None);
    }

    #[test]
    fn toggle_line_comment_inserts_at_common_indent_and_round_trips() {
        let source = "  let a = 1;\n\n    let b = 2;\n";
        let commented =
            toggle_source_comment(source, 0..source.len(), CommentSyntax::Line("//")).unwrap();
        assert_eq!(commented.text, "  // let a = 1;\n\n  //   let b = 2;\n");
        assert_eq!(commented.selection, 0..commented.text.len());

        let uncommented = toggle_source_comment(
            &commented.text,
            commented.selection,
            CommentSyntax::Line("//"),
        )
        .unwrap();
        assert_eq!(uncommented.text, source);
        assert_eq!(uncommented.selection, 0..source.len());
    }

    #[test]
    fn toggle_line_comment_preserves_crlf_and_handles_no_space_after_prefix() {
        let source = "  //foo\r\n  // bar\r\n";
        let uncommented =
            toggle_source_comment(source, 0..source.len(), CommentSyntax::Line("//")).unwrap();
        assert_eq!(uncommented.text, "  foo\r\n  bar\r\n");

        let recommented = toggle_source_comment(
            &uncommented.text,
            uncommented.selection,
            CommentSyntax::Line("//"),
        )
        .unwrap();
        assert_eq!(recommented.text, "  // foo\r\n  // bar\r\n");
    }

    #[test]
    fn toggle_line_comment_ignores_blank_only_selection_and_shifts_caret() {
        assert_eq!(
            toggle_source_comment("   \n  \n", 0..6, CommentSyntax::Line("//")),
            None
        );

        let source = "const x = 1;";
        let commented = toggle_source_comment(source, 6..6, CommentSyntax::Line("//")).unwrap();
        assert_eq!(commented.text, "// const x = 1;");
        assert_eq!(commented.selection, 9..9);

        let uncommented = toggle_source_comment(
            &commented.text,
            commented.selection,
            CommentSyntax::Line("//"),
        )
        .unwrap();
        assert_eq!(uncommented.text, source);
        assert_eq!(uncommented.selection, 6..6);
    }

    #[test]
    fn toggle_block_comment_wraps_and_unwraps_selection_and_current_line() {
        let source = "body { color: red; }";
        let wrapped =
            toggle_source_comment(source, 7..18, CommentSyntax::Block("/*", "*/")).unwrap();
        assert_eq!(wrapped.text, "body { /* color: red; */ }");
        assert_eq!(
            &wrapped.text[wrapped.selection.clone()],
            "/* color: red; */"
        );

        let unwrapped = toggle_source_comment(
            &wrapped.text,
            wrapped.selection,
            CommentSyntax::Block("/*", "*/"),
        )
        .unwrap();
        assert_eq!(unwrapped.text, source);
        assert_eq!(&unwrapped.text[unwrapped.selection.clone()], "color: red;");

        // Empty selection toggles trimmed content of current line while preserving indent and CRLF.
        let astro = "  <h1>Hi</h1>\r\n";
        let line_wrapped =
            toggle_source_comment(astro, 4..4, CommentSyntax::Block("<!--", "-->")).unwrap();
        assert_eq!(line_wrapped.text, "  <!-- <h1>Hi</h1> -->\r\n");
        assert_eq!(line_wrapped.selection, 9..9);

        let line_unwrapped = toggle_source_comment(
            &line_wrapped.text,
            line_wrapped.selection,
            CommentSyntax::Block("<!--", "-->"),
        )
        .unwrap();
        assert_eq!(line_unwrapped.text, astro);
        assert_eq!(line_unwrapped.selection, 4..4);

        assert_eq!(
            toggle_source_comment("   \n", 1..1, CommentSyntax::Block("<!--", "-->")),
            None
        );
    }

    #[test]
    fn move_lines_shifts_single_and_multi_line_blocks_preserving_crlf() {
        let source = "first\r\nsecond\r\nthird";
        assert_eq!(move_lines(source, 0..0, true), None);
        assert_eq!(move_lines(source, 16..16, false), None);

        // Move lines 1..=2 up above line 0.
        let moved_up = move_lines(source, 8..17, true).unwrap();
        assert_eq!(moved_up.text, "second\r\nthird\r\nfirst");
        assert_eq!(&moved_up.text[moved_up.selection.clone()], "econd\r\nth");

        // Move the same block back down.
        let moved_down = move_lines(&moved_up.text, moved_up.selection, false).unwrap();
        assert_eq!(moved_down.text, source);
        assert_eq!(moved_down.selection, 8..17);

        // Full-line selection including newline moving to the final line without trailing newline.
        let lf = "alpha\nbeta";
        let down = move_lines(lf, 0..6, false).unwrap();
        assert_eq!(down.text, "beta\nalpha");
        assert_eq!(&down.text[down.selection], "alpha");
    }

    #[test]
    fn duplicate_selection_or_lines_duplicates_spanned_lines_and_preserves_eol() {
        let lf = "alpha\nbeta\ngamma";
        let dup_caret = duplicate_selection_or_lines(lf, 2..2).unwrap();
        assert_eq!(dup_caret.text, "alpha\nalpha\nbeta\ngamma");
        assert_eq!(dup_caret.selection, 8..8);

        let dup_multi = duplicate_selection_or_lines(lf, 1..8).unwrap();
        assert_eq!(dup_multi.text, "alpha\nbeta\nalpha\nbeta\ngamma");
        assert_eq!(&dup_multi.text[dup_multi.selection], "lpha\nbe");

        let crlf = "one\r\ntwo";
        let dup_last = duplicate_selection_or_lines(crlf, 6..6).unwrap();
        assert_eq!(dup_last.text, "one\r\ntwo\r\ntwo");
        assert_eq!(dup_last.selection, 11..11);
    }

    #[test]
    fn word_range_at_finds_ascii_and_unicode_identifiers() {
        let source = "const café_1 = value + 42;";
        assert_eq!(word_range_at(source, 0), Some(0..5));
        assert_eq!(word_range_at(source, 5), Some(0..5));
        assert_eq!(word_range_at(source, 7).map(|r| &source[r]), Some("café_1"));
        assert_eq!(word_range_at(source, source.find('+').unwrap()), None);
        assert_eq!(word_range_at("", 0), None);
    }

    #[test]
    fn next_occurrence_range_wraps_and_skips_excluded_ranges() {
        let source = "foo bar foo baz foo";
        assert_eq!(
            next_occurrence_range(source, "foo", 0, std::slice::from_ref(&(0..3))),
            Some(8..11)
        );
        assert_eq!(
            next_occurrence_range(source, "foo", 11, &[0..3, 8..11]),
            Some(16..19)
        );
        assert_eq!(
            next_occurrence_range(source, "foo", 19, &[8..11, 16..19]),
            Some(0..3)
        );
        assert_eq!(
            next_occurrence_range(source, "foo", 0, &[0..3, 8..11, 16..19]),
            None
        );
        assert_eq!(next_occurrence_range(source, "", 0, &[]), None);
    }

    #[test]
    fn parse_line_column_accepts_valid_inputs_and_rejects_zero_or_garbage() {
        assert_eq!(parse_line_column("42"), Some((42, None)));
        assert_eq!(parse_line_column(" 42 "), Some((42, None)));
        assert_eq!(parse_line_column("42:10"), Some((42, Some(10))));
        assert_eq!(parse_line_column("42,10"), Some((42, Some(10))));
        assert_eq!(parse_line_column("0"), None);
        assert_eq!(parse_line_column("0:10"), None);
        assert_eq!(parse_line_column("42:0"), None);
        assert_eq!(parse_line_column("42:"), None);
        assert_eq!(parse_line_column("42:10:2"), None);
        assert_eq!(parse_line_column("-1"), None);
        assert_eq!(parse_line_column("+1"), None);
        assert_eq!(parse_line_column("abc"), None);
        assert_eq!(parse_line_column(""), None);
    }

    #[test]
    fn disambiguate_tab_labels_uses_shortest_unique_parent_prefix() {
        let root = Path::new("/workspace");
        let paths = vec![
            PathBuf::from("/workspace/src/pages/index.astro"),
            PathBuf::from("/workspace/src/components/index.astro"),
            PathBuf::from("/workspace/src/pages/about.astro"),
        ];
        assert_eq!(
            disambiguate_tab_labels(&paths, Some(root)),
            vec!["pages/index.astro", "components/index.astro", "about.astro",]
        );

        let nested = vec![
            PathBuf::from("/workspace/src/a/shared/index.astro"),
            PathBuf::from("/workspace/src/b/shared/index.astro"),
            PathBuf::from("/workspace/src/c/index.astro"),
        ];
        assert_eq!(
            disambiguate_tab_labels(&nested, Some(root)),
            vec![
                "a/shared/index.astro",
                "b/shared/index.astro",
                "c/index.astro",
            ]
        );

        let root_and_child = vec![
            PathBuf::from("/workspace/index.astro"),
            PathBuf::from("/workspace/pages/index.astro"),
        ];
        assert_eq!(
            disambiguate_tab_labels(&root_and_child, Some(root)),
            vec!["index.astro", "pages/index.astro"]
        );
    }

    #[test]
    fn line_ending_and_language_display_name() {
        assert_eq!(detect_line_ending("a\nb\n"), "LF");
        assert_eq!(detect_line_ending("a\r\nb\r\n"), "CRLF");
        assert_eq!(detect_line_ending("plain"), "LF");

        assert_eq!(language_display_name("astro"), "Astro");
        assert_eq!(language_display_name("typescript"), "TypeScript");
        assert_eq!(language_display_name("tsx"), "TSX");
        assert_eq!(language_display_name("javascript"), "JavaScript");
        assert_eq!(language_display_name("jsx"), "JSX");
        assert_eq!(language_display_name("markdown"), "Markdown");
        assert_eq!(language_display_name("mdx"), "MDX");
        assert_eq!(language_display_name("css"), "CSS");
        assert_eq!(language_display_name("scss"), "SCSS");
        assert_eq!(language_display_name("json"), "JSON");
        assert_eq!(language_display_name("html"), "HTML");
        assert_eq!(language_display_name("yaml"), "YAML");
        assert_eq!(language_display_name("toml"), "TOML");
        assert_eq!(language_display_name("svelte"), "Svelte");
        assert_eq!(language_display_name("vue"), "Vue");
        assert_eq!(language_display_name("text"), "Plain text");
        assert_eq!(language_display_name("unknown"), "Plain text");
    }
}
