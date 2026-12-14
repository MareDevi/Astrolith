//! GUI-free workspace text search engine.
//!
//! Searches regular UTF-8 text files under a project root using the same
//! directory skip list and symlink-avoidance rules as [`crate::files`].
//! Supports literal search, case-sensitive or case-insensitive matching,
//! whole-word boundaries, bounded regular expressions (via a linear-time
//! PikeVM so user patterns cannot trigger catastrophic backtracking), and
//! cooperative cancellation between files.

use std::{
    cmp::Ordering,
    fmt,
    fs::{self, File},
    io::Read,
    ops::Range,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering as AtomicOrdering},
};

use crate::files::SKIPPED_DIRECTORIES;

/// Default cap on matches returned by one search.
pub const DEFAULT_MAX_MATCHES: usize = 2000;
/// Default maximum file size inspected by one search (2 MiB).
pub const DEFAULT_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Maximum preview characters kept in [`LineMatch::line_text`].
const MAX_PREVIEW_CHARS: usize = 240;
/// Target leading context characters shown before a match when truncating a long line.
const TRUNCATE_LEADING_CONTEXT_CHARS: usize = 60;
/// Maximum directory depth searched below the project root.
const MAX_SEARCH_DEPTH: usize = 32;
/// Maximum compiled PikeVM instructions permitted for one regex pattern.
const MAX_REGEX_INSTS: usize = 8_192;
/// Maximum repetition count allowed in `{m,n}` regex quantifiers.
const MAX_REGEX_REPEAT: usize = 1_000;

/// Configuration for [`search_project`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchOptions {
    /// Whether matching distinguishes letter case.
    pub case_sensitive: bool,
    /// Whether matches must align with word boundaries.
    pub whole_word: bool,
    /// Whether the query is interpreted as a regular expression.
    pub use_regex: bool,
    /// Maximum number of line matches returned before truncating the report.
    pub max_matches: usize,
    /// Files larger than this byte length are skipped.
    pub max_file_bytes: u64,
}

impl Default for SearchOptions {
    fn default() -> Self {
        Self {
            case_sensitive: false,
            whole_word: false,
            use_regex: false,
            max_matches: DEFAULT_MAX_MATCHES,
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
        }
    }
}

/// One matched span on a single line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineMatch {
    /// 1-based line number within the file.
    pub line: usize,
    /// 1-based Unicode scalar (`char`) column within the line.
    pub column: usize,
    /// Byte offset range of the match within the source file.
    pub byte_range: Range<usize>,
    /// Preview text for the matching line, safely truncated around the match if long.
    pub line_text: String,
    /// Start byte offset of the matched span inside [`Self::line_text`].
    pub match_start: usize,
    /// End byte offset of the matched span inside [`Self::line_text`].
    pub match_end: usize,
}

/// All matches collected from one project file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileSearchMatches {
    /// Path relative to the searched project root.
    pub relative_path: PathBuf,
    /// Canonical absolute path of the matched file.
    pub absolute_path: PathBuf,
    /// Matches within this file, in source order.
    pub matches: Vec<LineMatch>,
}

/// Aggregated result of [`search_project`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SearchReport {
    /// Matched files, in deterministic traversal order.
    pub files: Vec<FileSearchMatches>,
    /// Total number of [`LineMatch`] entries across [`Self::files`].
    pub total_matches: usize,
    /// Whether the search stopped early due to [`SearchOptions::max_matches`] or depth limits.
    pub truncated: bool,
}

/// Errors returned by [`search_project`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SearchError {
    /// The regular expression query is invalid or unsupported.
    InvalidRegex(String),
    /// An I/O error prevented accessing the project root.
    Io(String),
}

impl fmt::Display for SearchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRegex(message) => {
                write!(formatter, "invalid regular expression: {message}")
            }
            Self::Io(message) => write!(formatter, "search I/O error: {message}"),
        }
    }
}

impl std::error::Error for SearchError {}

/// Search UTF-8 text files under `root` for `query`.
///
/// Empty queries return an empty [`SearchReport`] immediately. Regular
/// expressions are validated before any filesystem traversal begins. Symlinks,
/// skipped dependency/build directories (matching [`crate::files::SKIPPED_DIRECTORIES`]),
/// binary or non-UTF-8 files, and files exceeding `options.max_file_bytes` are
/// skipped. When `cancel` becomes `true`, traversal stops cleanly between files.
pub fn search_project(
    root: &Path,
    query: &str,
    options: &SearchOptions,
    cancel: Option<&AtomicBool>,
) -> Result<SearchReport, SearchError> {
    if query.is_empty() {
        return Ok(SearchReport {
            files: Vec::new(),
            total_matches: 0,
            truncated: false,
        });
    }

    let matcher = Matcher::compile(query, options)?;

    if is_cancelled(cancel) {
        return Ok(SearchReport {
            files: Vec::new(),
            total_matches: 0,
            truncated: false,
        });
    }

    let canonical_root = fs::canonicalize(root)
        .map_err(|error| SearchError::Io(format!("{}: {error}", root.display())))?;
    if !canonical_root.is_dir() {
        return Err(SearchError::Io(format!(
            "{}: not a directory",
            canonical_root.display()
        )));
    }

    let mut report = SearchReport {
        files: Vec::new(),
        total_matches: 0,
        truncated: false,
    };
    let mut ctx = WalkContext {
        canonical_root: &canonical_root,
        matcher: &matcher,
        options,
        cancel,
        report: &mut report,
    };
    walk_directory(&canonical_root, Path::new(""), 0, &mut ctx)?;
    Ok(report)
}

struct WalkContext<'a> {
    canonical_root: &'a Path,
    matcher: &'a Matcher,
    options: &'a SearchOptions,
    cancel: Option<&'a AtomicBool>,
    report: &'a mut SearchReport,
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(AtomicOrdering::Relaxed))
}

fn walk_directory(
    directory: &Path,
    relative: &Path,
    depth: usize,
    ctx: &mut WalkContext<'_>,
) -> Result<(), SearchError> {
    if is_cancelled(ctx.cancel) || ctx.report.truncated {
        return Ok(());
    }
    if depth > MAX_SEARCH_DEPTH {
        ctx.report.truncated = true;
        return Ok(());
    }

    let read_dir = match fs::read_dir(directory) {
        Ok(read_dir) => read_dir,
        Err(error) if depth > 0 => {
            tracing::debug!(
                path = %directory.display(),
                %error,
                "skipping unreadable directory during project search"
            );
            return Ok(());
        }
        Err(error) => {
            return Err(SearchError::Io(format!("{}: {error}", directory.display())));
        }
    };

    let mut directories: Vec<(String, PathBuf, PathBuf)> = Vec::new();
    let mut files: Vec<(String, PathBuf, PathBuf)> = Vec::new();

    for entry in read_dir {
        let Ok(entry) = entry else {
            continue;
        };
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if file_type.is_symlink() {
            continue;
        }
        let os_name = entry.file_name();
        let name = os_name.to_string_lossy().into_owned();
        let child_abs = directory.join(&os_name);
        if !child_abs.starts_with(ctx.canonical_root) {
            continue;
        }
        let child_rel = if relative.as_os_str().is_empty() {
            PathBuf::from(&os_name)
        } else {
            relative.join(&os_name)
        };

        if file_type.is_dir() {
            if SKIPPED_DIRECTORIES.contains(&name.as_str()) {
                continue;
            }
            directories.push((name, child_rel, child_abs));
        } else if file_type.is_file() {
            files.push((name, child_rel, child_abs));
        }
    }

    directories.sort_by(|left, right| compare_names(&left.0, &right.0));
    files.sort_by(|left, right| compare_names(&left.0, &right.0));

    for (_, child_rel, child_abs) in directories {
        if is_cancelled(ctx.cancel) || ctx.report.truncated {
            return Ok(());
        }
        walk_directory(&child_abs, &child_rel, depth + 1, ctx)?;
    }

    for (_, child_rel, child_abs) in files {
        if is_cancelled(ctx.cancel) || ctx.report.truncated {
            return Ok(());
        }
        search_file(&child_rel, &child_abs, ctx);
    }

    Ok(())
}

fn search_file(relative_path: &Path, absolute_path: &Path, ctx: &mut WalkContext<'_>) {
    let Ok(metadata) = fs::symlink_metadata(absolute_path) else {
        return;
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return;
    }
    if metadata.len() > ctx.options.max_file_bytes {
        return;
    }

    let Ok(file) = File::open(absolute_path) else {
        return;
    };
    let read_limit = ctx.options.max_file_bytes.saturating_add(1);
    let mut bytes = Vec::with_capacity(metadata.len().min(64 * 1024) as usize);
    if file.take(read_limit).read_to_end(&mut bytes).is_err() {
        return;
    }
    if bytes.len() as u64 > ctx.options.max_file_bytes {
        return;
    }
    if bytes.contains(&0) {
        return;
    }
    let Ok(content) = String::from_utf8(bytes) else {
        return;
    };

    let mut file_matches = Vec::new();
    let mut file_offset = 0usize;

    for (line_index, raw_segment) in content.split_inclusive('\n').enumerate() {
        let stripped = raw_segment.strip_suffix('\n').unwrap_or(raw_segment);
        let line_str = stripped.strip_suffix('\r').unwrap_or(stripped);

        for span in ctx.matcher.find_line_matches(line_str) {
            if ctx.report.total_matches >= ctx.options.max_matches {
                ctx.report.truncated = true;
                break;
            }
            let column = line_str[..span.start].chars().count() + 1;
            let (line_text, match_start, match_end) = build_preview(line_str, span.start, span.end);
            file_matches.push(LineMatch {
                line: line_index + 1,
                column,
                byte_range: (file_offset + span.start)..(file_offset + span.end),
                line_text,
                match_start,
                match_end,
            });
            ctx.report.total_matches += 1;
        }

        if ctx.report.truncated {
            break;
        }
        file_offset += raw_segment.len();
    }

    if !file_matches.is_empty() {
        ctx.report.files.push(FileSearchMatches {
            relative_path: relative_path.to_path_buf(),
            absolute_path: absolute_path.to_path_buf(),
            matches: file_matches,
        });
    }
}

/// Case-insensitive name order with a byte tie-break, matching [`crate::files`].
fn compare_names(left: &str, right: &str) -> Ordering {
    left.to_lowercase()
        .cmp(&right.to_lowercase())
        .then_with(|| left.cmp(right))
}

/// Build a bounded line preview (at most [`MAX_PREVIEW_CHARS`] characters) and
/// adjusted UTF-8 byte offsets for the highlighted match span.
fn build_preview(line: &str, match_start: usize, match_end: usize) -> (String, usize, usize) {
    // Fast path: UTF-8 byte length is always >= char count.
    if line.len() <= MAX_PREVIEW_CHARS {
        return (line.to_owned(), match_start, match_end);
    }
    let char_starts: Vec<usize> = line.char_indices().map(|(idx, _)| idx).collect();
    let total_chars = char_starts.len();
    if total_chars <= MAX_PREVIEW_CHARS {
        return (line.to_owned(), match_start, match_end);
    }

    let match_start_char = char_starts
        .binary_search(&match_start)
        .unwrap_or_else(|idx| idx.min(total_chars));

    let mut win_start = match_start_char.saturating_sub(TRUNCATE_LEADING_CONTEXT_CHARS);
    let has_leading = win_start > 0;
    let mut available = MAX_PREVIEW_CHARS.saturating_sub(usize::from(has_leading));
    let has_trailing = win_start + available < total_chars;
    if has_trailing {
        available = available.saturating_sub(1);
    }
    let mut win_end = (win_start + available).min(total_chars);

    // If the window reached the end of the line with spare budget, pull start left
    // so the preview fills the available width while keeping the leading ellipsis flag consistent.
    if !has_trailing && win_start > 0 {
        let target_start = total_chars.saturating_sub(MAX_PREVIEW_CHARS.saturating_sub(1));
        win_start = target_start.min(win_start);
        win_end = total_chars;
    }

    let slice_start_byte = char_starts[win_start];
    let slice_end_byte = if win_end < total_chars {
        char_starts[win_end]
    } else {
        line.len()
    };

    let show_leading = win_start > 0;
    let show_trailing = win_end < total_chars;
    let mut preview = String::with_capacity(slice_end_byte - slice_start_byte + 6);
    let prefix_bytes = if show_leading {
        preview.push('…');
        '…'.len_utf8()
    } else {
        0
    };
    preview.push_str(&line[slice_start_byte..slice_end_byte]);
    if show_trailing {
        preview.push('…');
    }

    let clamped_start = match_start.clamp(slice_start_byte, slice_end_byte);
    let clamped_end = match_end.clamp(clamped_start, slice_end_byte);
    let adj_start = prefix_bytes + (clamped_start - slice_start_byte);
    let adj_end = prefix_bytes + (clamped_end - slice_start_byte);
    (preview, adj_start, adj_end)
}

fn is_word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

fn satisfies_whole_word(line: &str, start: usize, end: usize) -> bool {
    let matched = &line[start..end];
    let first_is_word = matched.chars().next().is_some_and(is_word_char);
    let last_is_word = matched.chars().next_back().is_some_and(is_word_char);
    let left_ok = !first_is_word || !line[..start].chars().next_back().is_some_and(is_word_char);
    let right_ok = !last_is_word || !line[end..].chars().next().is_some_and(is_word_char);
    left_ok && right_ok
}

enum Matcher {
    Literal {
        query: String,
        query_lower_chars: Vec<char>,
        case_sensitive: bool,
        whole_word: bool,
    },
    Regex(CompiledRegex),
}

impl Matcher {
    fn compile(query: &str, options: &SearchOptions) -> Result<Self, SearchError> {
        if options.use_regex {
            let compiled =
                CompiledRegex::compile(query, options.case_sensitive, options.whole_word)?;
            Ok(Self::Regex(compiled))
        } else {
            let query_lower_chars = if options.case_sensitive {
                Vec::new()
            } else {
                query.chars().flat_map(char::to_lowercase).collect()
            };
            Ok(Self::Literal {
                query: query.to_owned(),
                query_lower_chars,
                case_sensitive: options.case_sensitive,
                whole_word: options.whole_word,
            })
        }
    }

    fn find_line_matches(&self, line: &str) -> Vec<Range<usize>> {
        match self {
            Self::Literal {
                query,
                query_lower_chars,
                case_sensitive,
                whole_word,
            } => find_literal_matches(line, query, query_lower_chars, *case_sensitive, *whole_word),
            Self::Regex(regex) => regex.find_all(line),
        }
    }
}

fn find_literal_matches(
    line: &str,
    query: &str,
    query_lower_chars: &[char],
    case_sensitive: bool,
    whole_word: bool,
) -> Vec<Range<usize>> {
    if query.is_empty() || line.is_empty() {
        return Vec::new();
    }

    if case_sensitive {
        let mut results = Vec::new();
        let mut offset = 0usize;
        while offset <= line.len() {
            let Some(rel) = line[offset..].find(query) else {
                break;
            };
            let start = offset + rel;
            let end = start + query.len();
            if !whole_word || satisfies_whole_word(line, start, end) {
                results.push(start..end);
                offset = end;
            } else {
                let step = line[start..].chars().next().map_or(1, char::len_utf8);
                offset = start + step;
            }
        }
        return results;
    }

    // Fast ASCII case-insensitive path without allocations.
    if line.is_ascii() && query.is_ascii() {
        let hay = line.as_bytes();
        let needle = query.as_bytes();
        if needle.len() > hay.len() {
            return Vec::new();
        }
        let mut results = Vec::new();
        let mut index = 0usize;
        while index + needle.len() <= hay.len() {
            if hay[index..index + needle.len()].eq_ignore_ascii_case(needle) {
                let start = index;
                let end = index + needle.len();
                if !whole_word || satisfies_whole_word(line, start, end) {
                    results.push(start..end);
                    index = end;
                    continue;
                }
            }
            index += 1;
        }
        return results;
    }

    // Unicode-safe case-insensitive path mapping folded chars back to exact byte ranges.
    if query_lower_chars.is_empty() {
        return Vec::new();
    }
    let mut folded: Vec<(char, usize, usize, bool, bool)> = Vec::with_capacity(line.len());
    for (byte_start, ch) in line.char_indices() {
        let byte_end = byte_start + ch.len_utf8();
        let mut lower_iter = ch.to_lowercase().peekable();
        let mut is_first = true;
        while let Some(lower_ch) = lower_iter.next() {
            let is_last = lower_iter.peek().is_none();
            folded.push((lower_ch, byte_start, byte_end, is_first, is_last));
            is_first = false;
        }
    }

    let needle_len = query_lower_chars.len();
    if needle_len > folded.len() {
        return Vec::new();
    }
    let mut results = Vec::new();
    let mut idx = 0usize;
    while idx + needle_len <= folded.len() {
        if folded[idx].3
            && folded[idx + needle_len - 1].4
            && folded[idx..idx + needle_len]
                .iter()
                .zip(query_lower_chars.iter())
                .all(|(entry, expected)| entry.0 == *expected)
        {
            let start = folded[idx].1;
            let end = folded[idx + needle_len - 1].2;
            if !whole_word || satisfies_whole_word(line, start, end) {
                results.push(start..end);
                idx += needle_len;
                continue;
            }
        }
        idx += 1;
    }
    results
}

#[derive(Clone, Debug)]
enum RegexAst {
    Empty,
    Char(char),
    Any,
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
    AnchorStart,
    AnchorEnd,
    WordBoundary {
        negated: bool,
    },
    Concat(Vec<RegexAst>),
    Alt(Vec<RegexAst>),
    Repeat {
        node: Box<RegexAst>,
        min: usize,
        max: Option<usize>,
        greedy: bool,
    },
}

#[derive(Clone, Debug)]
enum ClassItem {
    Char(char),
    Range(char, char),
    Digit,
    NotDigit,
    Word,
    NotWord,
    Space,
    NotSpace,
}

impl ClassItem {
    fn matches(&self, ch: char, case_sensitive: bool) -> bool {
        match self {
            Self::Char(expected) => chars_match(ch, *expected, case_sensitive),
            Self::Range(start, end) => char_in_range(ch, *start, *end, case_sensitive),
            Self::Digit => ch.is_ascii_digit(),
            Self::NotDigit => !ch.is_ascii_digit(),
            Self::Word => is_word_char(ch),
            Self::NotWord => !is_word_char(ch),
            Self::Space => ch.is_whitespace(),
            Self::NotSpace => !ch.is_whitespace(),
        }
    }
}

fn chars_match(actual: char, expected: char, case_sensitive: bool) -> bool {
    if case_sensitive || actual == expected {
        return actual == expected;
    }
    if actual.is_ascii() && expected.is_ascii() {
        return actual.eq_ignore_ascii_case(&expected);
    }
    actual.to_lowercase().eq(expected.to_lowercase())
}

fn char_in_range(ch: char, start: char, end: char, case_sensitive: bool) -> bool {
    if ch >= start && ch <= end {
        return true;
    }
    if case_sensitive {
        return false;
    }
    if ch.is_ascii() && start.is_ascii() && end.is_ascii() {
        let lower_ch = ch.to_ascii_lowercase();
        let upper_ch = ch.to_ascii_uppercase();
        return (lower_ch >= start && lower_ch <= end) || (upper_ch >= start && upper_ch <= end);
    }
    ch.to_lowercase().any(|c| c >= start && c <= end)
        || ch.to_uppercase().any(|c| c >= start && c <= end)
}

#[derive(Clone, Debug)]
enum Inst {
    Char(char),
    Any,
    Class {
        negated: bool,
        items: Vec<ClassItem>,
    },
    AnchorStart,
    AnchorEnd,
    WordBoundary {
        negated: bool,
    },
    Split(usize, usize),
    Jump(usize),
    Match,
}

struct CompiledRegex {
    insts: Vec<Inst>,
    case_sensitive: bool,
}

impl CompiledRegex {
    fn compile(pattern: &str, case_sensitive: bool, whole_word: bool) -> Result<Self, SearchError> {
        let mut parser = RegexParser::new(pattern);
        let ast = parser.parse()?;
        let ast = if whole_word {
            RegexAst::Concat(vec![
                RegexAst::WordBoundary { negated: false },
                ast,
                RegexAst::WordBoundary { negated: false },
            ])
        } else {
            ast
        };
        let mut insts = Vec::new();
        emit_ast(&ast, &mut insts)?;
        push_inst(&mut insts, Inst::Match)?;
        Ok(Self {
            insts,
            case_sensitive,
        })
    }

    fn find_all(&self, line: &str) -> Vec<Range<usize>> {
        let chars: Vec<(usize, char)> = line.char_indices().collect();
        let mut results = Vec::new();
        let mut search_from = 0usize;
        let mut last_non_empty_end: Option<usize> = None;

        while search_from <= chars.len() {
            let Some((start_idx, end_idx)) = self.find_from(&chars, search_from) else {
                break;
            };
            if start_idx == end_idx {
                if last_non_empty_end == Some(start_idx) {
                    if end_idx >= chars.len() {
                        break;
                    }
                    search_from = end_idx + 1;
                    continue;
                }
                let byte_pos = char_idx_to_byte(&chars, line.len(), start_idx);
                results.push(byte_pos..byte_pos);
                if end_idx >= chars.len() {
                    break;
                }
                search_from = end_idx + 1;
            } else {
                let start_byte = char_idx_to_byte(&chars, line.len(), start_idx);
                let end_byte = char_idx_to_byte(&chars, line.len(), end_idx);
                results.push(start_byte..end_byte);
                last_non_empty_end = Some(end_idx);
                search_from = end_idx;
            }
        }
        results
    }

    fn find_from(&self, chars: &[(usize, char)], search_from: usize) -> Option<(usize, usize)> {
        let mut curr: Vec<(usize, usize)> = Vec::new();
        let mut next: Vec<(usize, usize)> = Vec::new();
        let mut step = StepState {
            out: Vec::new(),
            visited: vec![0; self.insts.len()],
            generation: 0,
        };
        let mut best: Option<(usize, usize)> = None;

        for pos in search_from..=chars.len() {
            step.generation += 1;
            step.out.clear();
            for &(pc, start) in &curr {
                self.add_thread(pc, start, pos, chars, &mut step);
            }
            if best.is_none() {
                self.add_thread(0, pos, pos, chars, &mut step);
            }

            next.clear();
            for &(pc, start) in &step.out {
                match &self.insts[pc] {
                    Inst::Match => {
                        best = Some((start, pos));
                        break;
                    }
                    Inst::Char(expected) => {
                        if let Some(&(_, ch)) = chars.get(pos)
                            && chars_match(ch, *expected, self.case_sensitive)
                        {
                            next.push((pc + 1, start));
                        }
                    }
                    Inst::Any => {
                        if pos < chars.len() {
                            next.push((pc + 1, start));
                        }
                    }
                    Inst::Class { negated, items } => {
                        if let Some(&(_, ch)) = chars.get(pos) {
                            let matched = items
                                .iter()
                                .any(|item| item.matches(ch, self.case_sensitive));
                            if matched != *negated {
                                next.push((pc + 1, start));
                            }
                        }
                    }
                    Inst::AnchorStart
                    | Inst::AnchorEnd
                    | Inst::WordBoundary { .. }
                    | Inst::Split(_, _)
                    | Inst::Jump(_) => {}
                }
            }

            std::mem::swap(&mut curr, &mut next);
            if curr.is_empty() && best.is_some() {
                break;
            }
        }

        best
    }

    fn add_thread(
        &self,
        pc: usize,
        start: usize,
        pos: usize,
        chars: &[(usize, char)],
        step: &mut StepState,
    ) {
        if step.visited[pc] == step.generation {
            return;
        }
        step.visited[pc] = step.generation;
        match &self.insts[pc] {
            Inst::Jump(target) => {
                self.add_thread(*target, start, pos, chars, step);
            }
            Inst::Split(first, second) => {
                self.add_thread(*first, start, pos, chars, step);
                self.add_thread(*second, start, pos, chars, step);
            }
            Inst::AnchorStart => {
                if pos == 0 {
                    self.add_thread(pc + 1, start, pos, chars, step);
                }
            }
            Inst::AnchorEnd => {
                if pos == chars.len() {
                    self.add_thread(pc + 1, start, pos, chars, step);
                }
            }
            Inst::WordBoundary { negated } => {
                let left_word = pos > 0 && is_word_char(chars[pos - 1].1);
                let right_word = pos < chars.len() && is_word_char(chars[pos].1);
                let is_boundary = left_word != right_word;
                if is_boundary != *negated {
                    self.add_thread(pc + 1, start, pos, chars, step);
                }
            }
            Inst::Char(_) | Inst::Any | Inst::Class { .. } | Inst::Match => {
                step.out.push((pc, start));
            }
        }
    }
}

struct StepState {
    out: Vec<(usize, usize)>,
    visited: Vec<usize>,
    generation: usize,
}

fn char_idx_to_byte(chars: &[(usize, char)], line_len: usize, idx: usize) -> usize {
    chars.get(idx).map_or(line_len, |&(byte, _)| byte)
}

fn push_inst(insts: &mut Vec<Inst>, inst: Inst) -> Result<usize, SearchError> {
    if insts.len() >= MAX_REGEX_INSTS {
        return Err(SearchError::InvalidRegex("pattern is too complex".into()));
    }
    let idx = insts.len();
    insts.push(inst);
    Ok(idx)
}

fn emit_ast(ast: &RegexAst, insts: &mut Vec<Inst>) -> Result<(), SearchError> {
    match ast {
        RegexAst::Empty => Ok(()),
        RegexAst::Char(ch) => {
            push_inst(insts, Inst::Char(*ch))?;
            Ok(())
        }
        RegexAst::Any => {
            push_inst(insts, Inst::Any)?;
            Ok(())
        }
        RegexAst::Class { negated, items } => {
            push_inst(
                insts,
                Inst::Class {
                    negated: *negated,
                    items: items.clone(),
                },
            )?;
            Ok(())
        }
        RegexAst::AnchorStart => {
            push_inst(insts, Inst::AnchorStart)?;
            Ok(())
        }
        RegexAst::AnchorEnd => {
            push_inst(insts, Inst::AnchorEnd)?;
            Ok(())
        }
        RegexAst::WordBoundary { negated } => {
            push_inst(insts, Inst::WordBoundary { negated: *negated })?;
            Ok(())
        }
        RegexAst::Concat(nodes) => {
            for node in nodes {
                emit_ast(node, insts)?;
            }
            Ok(())
        }
        RegexAst::Alt(branches) => {
            if branches.is_empty() {
                return Ok(());
            }
            if branches.len() == 1 {
                return emit_ast(&branches[0], insts);
            }
            let mut end_jumps = Vec::with_capacity(branches.len() - 1);
            for (index, branch) in branches.iter().enumerate() {
                let is_last = index + 1 == branches.len();
                if is_last {
                    emit_ast(branch, insts)?;
                } else {
                    let split_idx = push_inst(insts, Inst::Split(0, 0))?;
                    let branch_start = insts.len();
                    emit_ast(branch, insts)?;
                    let jump_idx = push_inst(insts, Inst::Jump(0))?;
                    let next_branch = insts.len();
                    insts[split_idx] = Inst::Split(branch_start, next_branch);
                    end_jumps.push(jump_idx);
                }
            }
            let end_target = insts.len();
            for jump_idx in end_jumps {
                insts[jump_idx] = Inst::Jump(end_target);
            }
            Ok(())
        }
        RegexAst::Repeat {
            node,
            min,
            max,
            greedy,
        } => {
            for _ in 0..*min {
                emit_ast(node, insts)?;
            }
            match max {
                None => {
                    let split_idx = push_inst(insts, Inst::Split(0, 0))?;
                    let body_start = insts.len();
                    emit_ast(node, insts)?;
                    push_inst(insts, Inst::Jump(split_idx))?;
                    let after = insts.len();
                    insts[split_idx] = if *greedy {
                        Inst::Split(body_start, after)
                    } else {
                        Inst::Split(after, body_start)
                    };
                }
                Some(max_count) => {
                    for _ in *min..*max_count {
                        let split_idx = push_inst(insts, Inst::Split(0, 0))?;
                        let body_start = insts.len();
                        emit_ast(node, insts)?;
                        let after = insts.len();
                        insts[split_idx] = if *greedy {
                            Inst::Split(body_start, after)
                        } else {
                            Inst::Split(after, body_start)
                        };
                    }
                }
            }
            Ok(())
        }
    }
}

struct RegexParser {
    chars: Vec<char>,
    pos: usize,
}

impl RegexParser {
    fn new(pattern: &str) -> Self {
        Self {
            chars: pattern.chars().collect(),
            pos: 0,
        }
    }

    fn parse(&mut self) -> Result<RegexAst, SearchError> {
        let expr = self.parse_alt()?;
        if let Some(ch) = self.peek() {
            return Err(SearchError::InvalidRegex(format!(
                "unexpected character '{ch}'"
            )));
        }
        Ok(expr)
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += 1;
        Some(ch)
    }

    fn parse_alt(&mut self) -> Result<RegexAst, SearchError> {
        let mut branches = vec![self.parse_concat()?];
        while self.peek() == Some('|') {
            self.bump();
            branches.push(self.parse_concat()?);
        }
        if branches.len() == 1 {
            Ok(branches.pop().unwrap_or(RegexAst::Empty))
        } else {
            Ok(RegexAst::Alt(branches))
        }
    }

    fn parse_concat(&mut self) -> Result<RegexAst, SearchError> {
        let mut items = Vec::new();
        while let Some(ch) = self.peek() {
            if matches!(ch, ')' | '|') {
                break;
            }
            let atom = self.parse_atom()?;
            let node = self.parse_quantifier(atom)?;
            items.push(node);
        }
        match items.len() {
            0 => Ok(RegexAst::Empty),
            1 => Ok(items.pop().unwrap_or(RegexAst::Empty)),
            _ => Ok(RegexAst::Concat(items)),
        }
    }

    fn parse_atom(&mut self) -> Result<RegexAst, SearchError> {
        let ch = self
            .bump()
            .ok_or_else(|| SearchError::InvalidRegex("unexpected end of pattern".into()))?;
        match ch {
            '.' => Ok(RegexAst::Any),
            '^' => Ok(RegexAst::AnchorStart),
            '$' => Ok(RegexAst::AnchorEnd),
            '*' | '+' | '?' => Err(SearchError::InvalidRegex(format!(
                "dangling quantifier '{ch}'"
            ))),
            '{' => {
                if self.peek().is_some_and(|next| next.is_ascii_digit()) {
                    Err(SearchError::InvalidRegex(
                        "dangling repetition quantifier '{'".into(),
                    ))
                } else {
                    Ok(RegexAst::Char('{'))
                }
            }
            '(' => {
                if self.peek() == Some('?') {
                    self.bump();
                    if self.peek() == Some(':') {
                        self.bump();
                    } else {
                        return Err(SearchError::InvalidRegex(
                            "unsupported group syntax '(?...'".into(),
                        ));
                    }
                }
                let inner = self.parse_alt()?;
                if self.bump() != Some(')') {
                    return Err(SearchError::InvalidRegex("unclosed group '('".into()));
                }
                Ok(inner)
            }
            '[' => self.parse_char_class(),
            '\\' => self.parse_escape(),
            other => Ok(RegexAst::Char(other)),
        }
    }

    fn parse_quantifier(&mut self, atom: RegexAst) -> Result<RegexAst, SearchError> {
        let Some(ch) = self.peek() else {
            return Ok(atom);
        };
        let (min, max) = match ch {
            '*' => {
                self.bump();
                (0, None)
            }
            '+' => {
                self.bump();
                (1, None)
            }
            '?' => {
                self.bump();
                (0, Some(1))
            }
            '{' if self
                .chars
                .get(self.pos + 1)
                .is_some_and(|next| next.is_ascii_digit()) =>
            {
                self.parse_brace_quantifier()?
            }
            _ => return Ok(atom),
        };

        if matches!(
            atom,
            RegexAst::AnchorStart | RegexAst::AnchorEnd | RegexAst::WordBoundary { .. }
        ) {
            return Err(SearchError::InvalidRegex(
                "cannot apply quantifier to zero-width assertion".into(),
            ));
        }

        let greedy = if self.peek() == Some('?') {
            self.bump();
            false
        } else {
            true
        };

        let next_is_quantifier = match self.peek() {
            Some('*' | '+' | '?') => true,
            Some('{') => self
                .chars
                .get(self.pos + 1)
                .is_some_and(|next| next.is_ascii_digit()),
            _ => false,
        };
        if next_is_quantifier {
            return Err(SearchError::InvalidRegex(
                "consecutive quantifiers are not allowed".into(),
            ));
        }

        Ok(RegexAst::Repeat {
            node: Box::new(atom),
            min,
            max,
            greedy,
        })
    }

    fn parse_brace_quantifier(&mut self) -> Result<(usize, Option<usize>), SearchError> {
        // Consume '{'
        self.bump();
        let min = self.parse_usize_digits()?;
        let max = match self.peek() {
            Some('}') => {
                self.bump();
                Some(min)
            }
            Some(',') => {
                self.bump();
                if self.peek() == Some('}') {
                    self.bump();
                    None
                } else {
                    let upper = self.parse_usize_digits()?;
                    if self.bump() != Some('}') {
                        return Err(SearchError::InvalidRegex(
                            "unclosed repetition quantifier '{'".into(),
                        ));
                    }
                    if upper < min {
                        return Err(SearchError::InvalidRegex(format!(
                            "repetition range {{{min},{upper}}} is reversed"
                        )));
                    }
                    Some(upper)
                }
            }
            _ => {
                return Err(SearchError::InvalidRegex(
                    "invalid repetition quantifier".into(),
                ));
            }
        };
        if min > MAX_REGEX_REPEAT || max.is_some_and(|upper| upper > MAX_REGEX_REPEAT) {
            return Err(SearchError::InvalidRegex(format!(
                "repetition bound exceeds {MAX_REGEX_REPEAT}"
            )));
        }
        Ok((min, max))
    }

    fn parse_usize_digits(&mut self) -> Result<usize, SearchError> {
        let start = self.pos;
        while self.peek().is_some_and(|ch| ch.is_ascii_digit()) {
            self.bump();
        }
        if self.pos == start {
            return Err(SearchError::InvalidRegex(
                "expected digit in repetition quantifier".into(),
            ));
        }
        let text: String = self.chars[start..self.pos].iter().collect();
        text.parse::<usize>()
            .map_err(|_| SearchError::InvalidRegex("repetition count overflow".into()))
    }

    fn parse_escape(&mut self) -> Result<RegexAst, SearchError> {
        let ch = self
            .bump()
            .ok_or_else(|| SearchError::InvalidRegex("trailing backslash '\\'".into()))?;
        match ch {
            'd' => Ok(RegexAst::Class {
                negated: false,
                items: vec![ClassItem::Digit],
            }),
            'D' => Ok(RegexAst::Class {
                negated: false,
                items: vec![ClassItem::NotDigit],
            }),
            'w' => Ok(RegexAst::Class {
                negated: false,
                items: vec![ClassItem::Word],
            }),
            'W' => Ok(RegexAst::Class {
                negated: false,
                items: vec![ClassItem::NotWord],
            }),
            's' => Ok(RegexAst::Class {
                negated: false,
                items: vec![ClassItem::Space],
            }),
            'S' => Ok(RegexAst::Class {
                negated: false,
                items: vec![ClassItem::NotSpace],
            }),
            'b' => Ok(RegexAst::WordBoundary { negated: false }),
            'B' => Ok(RegexAst::WordBoundary { negated: true }),
            'n' => Ok(RegexAst::Char('\n')),
            'r' => Ok(RegexAst::Char('\r')),
            't' => Ok(RegexAst::Char('\t')),
            c if !c.is_ascii_alphanumeric() => Ok(RegexAst::Char(c)),
            other => Err(SearchError::InvalidRegex(format!(
                "unsupported escape sequence '\\{other}'"
            ))),
        }
    }

    fn parse_char_class(&mut self) -> Result<RegexAst, SearchError> {
        let negated = if self.peek() == Some('^') {
            self.bump();
            true
        } else {
            false
        };

        let mut items = Vec::new();
        let mut first = true;
        while let Some(ch) = self.peek() {
            if ch == ']' && !first {
                self.bump();
                return Ok(RegexAst::Class { negated, items });
            }
            first = false;
            let item = self.parse_class_item()?;
            if self.peek() == Some('-') && self.chars.get(self.pos + 1).is_some_and(|&c| c != ']') {
                self.bump(); // consume '-'
                let end_item = self.parse_class_item()?;
                match (item, end_item) {
                    (ClassItem::Char(start), ClassItem::Char(end)) => {
                        if start > end {
                            return Err(SearchError::InvalidRegex(format!(
                                "invalid character range '{start}-{end}'"
                            )));
                        }
                        items.push(ClassItem::Range(start, end));
                    }
                    _ => {
                        return Err(SearchError::InvalidRegex(
                            "character class shorthand cannot be used in a range".into(),
                        ));
                    }
                }
            } else {
                items.push(item);
            }
        }

        Err(SearchError::InvalidRegex(
            "unclosed character class '['".into(),
        ))
    }

    fn parse_class_item(&mut self) -> Result<ClassItem, SearchError> {
        let ch = self
            .bump()
            .ok_or_else(|| SearchError::InvalidRegex("unclosed character class '['".into()))?;
        if ch != '\\' {
            return Ok(ClassItem::Char(ch));
        }
        let esc = self.bump().ok_or_else(|| {
            SearchError::InvalidRegex("trailing backslash in character class".into())
        })?;
        match esc {
            'd' => Ok(ClassItem::Digit),
            'D' => Ok(ClassItem::NotDigit),
            'w' => Ok(ClassItem::Word),
            'W' => Ok(ClassItem::NotWord),
            's' => Ok(ClassItem::Space),
            'S' => Ok(ClassItem::NotSpace),
            'n' => Ok(ClassItem::Char('\n')),
            'r' => Ok(ClassItem::Char('\r')),
            't' => Ok(ClassItem::Char('\t')),
            c if !c.is_ascii_alphanumeric() => Ok(ClassItem::Char(c)),
            other => Err(SearchError::InvalidRegex(format!(
                "unsupported escape '\\{other}' in character class"
            ))),
        }
    }
}
