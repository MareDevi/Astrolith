//! Build-mode IDE chrome: unified bottom panel, persistent status bar,
//! editor breadcrumbs, fuzzy Quick Open, and document symbol picker.

pub(crate) mod bottom_panel;
pub(crate) mod breadcrumbs;
pub(crate) mod quick_open;
pub(crate) mod status_bar;
pub(crate) mod symbol_picker;

use std::path::Path;

use gpui_kit::assets::IconName;
use gpui_kit::base::input::DiagnosticSeverity;

use crate::editor::lsp::DocumentSymbolEntry;
use crate::project_discovery::WorkspaceDiagnostic;

/// Severity filter for the Problems tab in the Build bottom panel.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ProblemsFilter {
    #[default]
    All,
    Errors,
    Warnings,
}

/// Filter workspace diagnostics according to `filter`.
pub(crate) fn filter_diagnostics(
    diagnostics: &[WorkspaceDiagnostic],
    filter: ProblemsFilter,
) -> Vec<&WorkspaceDiagnostic> {
    diagnostics
        .iter()
        .filter(|entry| match filter {
            ProblemsFilter::All => true,
            ProblemsFilter::Errors => entry.severity == DiagnosticSeverity::Error,
            ProblemsFilter::Warnings => entry.severity == DiagnosticSeverity::Warning,
        })
        .collect()
}

/// Case-insensitive subsequence fuzzy scorer.
///
/// Returns `Some(score)` when every character of `query` appears in order in
/// `candidate`, with higher scores for contiguous runs, start-of-string and
/// path/word boundaries, exact prefixes, and tighter (shorter) candidates.
pub(crate) fn fuzzy_score(query: &str, candidate: &str) -> Option<i32> {
    let query = query.trim();
    if query.is_empty() {
        return Some(0);
    }

    let q_chars: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if q_chars.is_empty() {
        return Some(0);
    }
    let c_raw: Vec<char> = candidate.chars().collect();
    let c_lower: Vec<char> = c_raw
        .iter()
        .map(|ch| ch.to_lowercase().next().unwrap_or(*ch))
        .collect();

    if q_chars.len() > c_lower.len() {
        return None;
    }

    let mut q_ix = 0usize;
    let mut score: i32 = 0;
    let mut consecutive: i32 = 0;
    let mut first_match: Option<usize> = None;

    for (c_ix, &ch) in c_lower.iter().enumerate() {
        if ch == q_chars[q_ix] {
            if first_match.is_none() {
                first_match = Some(c_ix);
            }
            score += 10;
            if consecutive > 0 {
                score += 12 + (consecutive.min(5) * 2);
            }
            if c_ix == 0 {
                score += 18;
            } else {
                let prev = c_raw[c_ix - 1];
                let curr = c_raw[c_ix];
                if matches!(prev, '/' | '\\' | '_' | '-' | '.' | ' ')
                    || (prev.is_lowercase() && curr.is_uppercase())
                {
                    score += 12;
                }
            }
            consecutive += 1;
            q_ix += 1;
            if q_ix == q_chars.len() {
                break;
            }
        } else {
            consecutive = 0;
        }
    }

    if q_ix < q_chars.len() {
        return None;
    }

    if first_match == Some(0) && c_lower.starts_with(&q_chars) {
        score += 25;
    }

    // Prefer exact or prefix filename matches when candidate is a path.
    if let Some((_, file_name)) = candidate.rsplit_once('/') {
        let lower_name: String = file_name.to_lowercase();
        let lower_query: String = q_chars.iter().collect();
        if lower_name == lower_query {
            score += 45;
        } else if lower_name.starts_with(&lower_query) {
            score += 25;
        }
    }

    // Mild length penalty so tighter matches rank ahead of long paths.
    score -= (c_raw.len() as i32).min(200) / 3;
    Some(score)
}

/// Concise mono tag for an LSP [`lsp_types::SymbolKind`].
pub(crate) fn symbol_kind_tag(kind: lsp_types::SymbolKind) -> &'static str {
    if kind == lsp_types::SymbolKind::FUNCTION {
        "fn"
    } else if kind == lsp_types::SymbolKind::METHOD {
        "method"
    } else if kind == lsp_types::SymbolKind::CONSTRUCTOR {
        "ctor"
    } else if kind == lsp_types::SymbolKind::CLASS {
        "class"
    } else if kind == lsp_types::SymbolKind::STRUCT {
        "struct"
    } else if kind == lsp_types::SymbolKind::INTERFACE {
        "iface"
    } else if kind == lsp_types::SymbolKind::ENUM {
        "enum"
    } else if kind == lsp_types::SymbolKind::ENUM_MEMBER {
        "member"
    } else if kind == lsp_types::SymbolKind::CONSTANT {
        "const"
    } else if kind == lsp_types::SymbolKind::VARIABLE {
        "var"
    } else if kind == lsp_types::SymbolKind::PROPERTY {
        "prop"
    } else if kind == lsp_types::SymbolKind::FIELD {
        "field"
    } else if kind == lsp_types::SymbolKind::TYPE_PARAMETER {
        "type"
    } else if kind == lsp_types::SymbolKind::MODULE {
        "mod"
    } else if kind == lsp_types::SymbolKind::NAMESPACE {
        "ns"
    } else if kind == lsp_types::SymbolKind::KEY {
        "key"
    } else {
        "sym"
    }
}

/// Split a project-relative path into `(segment_label, cumulative_relative_path)` pairs.
pub(crate) fn split_breadcrumb_segments(relative_path: &str) -> Vec<(String, String)> {
    let mut segments = Vec::new();
    let mut cumulative = String::new();
    for part in relative_path
        .split(['/', '\\'])
        .filter(|part| !part.is_empty())
    {
        if !cumulative.is_empty() {
            cumulative.push('/');
        }
        cumulative.push_str(part);
        segments.push((part.to_owned(), cumulative.clone()));
    }
    segments
}

/// Find the innermost document symbol enclosing `line_zero_based`.
pub(crate) fn enclosing_symbol(
    symbols: &[DocumentSymbolEntry],
    line_zero_based: u32,
) -> Option<&DocumentSymbolEntry> {
    symbols
        .iter()
        .filter(|symbol| {
            symbol.range.start.line <= line_zero_based && line_zero_based <= symbol.range.end.line
        })
        .max_by(|a, b| {
            let a_span = a.range.end.line.saturating_sub(a.range.start.line);
            let b_span = b.range.end.line.saturating_sub(b.range.start.line);
            a.depth.cmp(&b.depth).then_with(|| b_span.cmp(&a_span))
        })
}

/// Project-relative display path using `/` separators, falling back to the full path.
pub(crate) fn relative_display_path(root: Option<&Path>, path: &Path) -> String {
    root.and_then(|root| path.strip_prefix(root).ok())
        .unwrap_or(path)
        .to_string_lossy()
        .replace('\\', "/")
}

/// File icon matching a filename or relative path.
pub(crate) fn file_icon_for_path(path: &str) -> IconName {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    if lower.starts_with(".env")
        || matches!(
            lower.as_str(),
            "astro.config.mjs"
                | "astro.config.ts"
                | "astro.config.js"
                | "tsconfig.json"
                | "package.json"
                | "cargo.toml"
                | "mise.toml"
        )
    {
        return IconName::FileCog;
    }
    match lower.rsplit_once('.').map(|(_, ext)| ext) {
        Some(
            "astro" | "ts" | "tsx" | "js" | "jsx" | "mjs" | "cjs" | "mts" | "cts" | "rs" | "html"
            | "htm" | "css" | "scss" | "sass" | "less" | "svelte" | "vue" | "py" | "go" | "rb"
            | "sql" | "xml",
        ) => IconName::FileCode,
        Some("md" | "mdx" | "txt" | "rst") => IconName::FileText,
        Some("json" | "jsonc" | "yaml" | "yml" | "toml") => IconName::FileBraces,
        Some("png" | "jpg" | "jpeg" | "gif" | "webp" | "avif" | "svg" | "ico") => {
            IconName::FileImage
        }
        Some("sh" | "bash" | "zsh" | "fish") => IconName::FileTerminal,
        _ => IconName::File,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn diag(severity: DiagnosticSeverity, line: usize, message: &str) -> WorkspaceDiagnostic {
        WorkspaceDiagnostic {
            path: PathBuf::from("/proj/src/app.ts"),
            relative_path: "src/app.ts".into(),
            severity,
            message: message.into(),
            source: Some("ts".into()),
            code: None,
            line,
            column: 1,
        }
    }

    #[test]
    fn fuzzy_score_ranks_exact_and_boundary_matches_above_scattered_ones() {
        assert_eq!(fuzzy_score("", "src/pages/index.astro"), Some(0));
        assert_eq!(fuzzy_score("zzz", "src/pages/index.astro"), None);

        let exact_file = fuzzy_score("index.astro", "src/pages/index.astro").unwrap();
        let scattered = fuzzy_score("index.astro", "src/in/de/x.a_s_t_r_o.ts").unwrap();
        assert!(
            exact_file > scattered,
            "exact filename ({exact_file}) should outrank scattered ({scattered})"
        );

        let boundary = fuzzy_score("sp", "src/pages/blog.astro").unwrap();
        let mid_word = fuzzy_score("sp", "assets/display.astro").unwrap();
        assert!(
            boundary > mid_word,
            "segment boundary ({boundary}) should outrank mid-word ({mid_word})"
        );
    }

    #[test]
    fn symbol_kind_tag_formats_common_lsp_kinds() {
        assert_eq!(symbol_kind_tag(lsp_types::SymbolKind::FUNCTION), "fn");
        assert_eq!(symbol_kind_tag(lsp_types::SymbolKind::CLASS), "class");
        assert_eq!(symbol_kind_tag(lsp_types::SymbolKind::INTERFACE), "iface");
        assert_eq!(symbol_kind_tag(lsp_types::SymbolKind::CONSTANT), "const");
        assert_eq!(symbol_kind_tag(lsp_types::SymbolKind::PROPERTY), "prop");
        assert_eq!(symbol_kind_tag(lsp_types::SymbolKind::EVENT), "sym");
    }

    #[test]
    fn split_breadcrumb_segments_builds_cumulative_paths() {
        assert_eq!(
            split_breadcrumb_segments("src/pages/blog/post.mdx"),
            vec![
                ("src".to_owned(), "src".to_owned()),
                ("pages".to_owned(), "src/pages".to_owned()),
                ("blog".to_owned(), "src/pages/blog".to_owned()),
                ("post.mdx".to_owned(), "src/pages/blog/post.mdx".to_owned()),
            ]
        );
        assert_eq!(
            split_breadcrumb_segments("/README.md/"),
            vec![("README.md".to_owned(), "README.md".to_owned())]
        );
        assert!(split_breadcrumb_segments("").is_empty());
    }

    #[test]
    fn filter_diagnostics_respects_severity_selection() {
        let items = vec![
            diag(DiagnosticSeverity::Error, 1, "bad"),
            diag(DiagnosticSeverity::Warning, 2, "warn"),
            diag(DiagnosticSeverity::Info, 3, "note"),
        ];
        assert_eq!(filter_diagnostics(&items, ProblemsFilter::All).len(), 3);
        let errors = filter_diagnostics(&items, ProblemsFilter::Errors);
        assert_eq!(errors.len(), 1);
        assert_eq!(errors[0].message, "bad");
        let warnings = filter_diagnostics(&items, ProblemsFilter::Warnings);
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].message, "warn");
    }

    #[test]
    fn enclosing_symbol_picks_innermost_nested_symbol() {
        let symbols = vec![
            DocumentSymbolEntry {
                name: "Outer".into(),
                detail: None,
                kind: lsp_types::SymbolKind::CLASS,
                container: None,
                range: lsp_types::Range::new(
                    lsp_types::Position::new(0, 0),
                    lsp_types::Position::new(30, 0),
                ),
                selection_range: lsp_types::Range::new(
                    lsp_types::Position::new(0, 6),
                    lsp_types::Position::new(0, 11),
                ),
                depth: 0,
            },
            DocumentSymbolEntry {
                name: "innerMethod".into(),
                detail: None,
                kind: lsp_types::SymbolKind::METHOD,
                container: Some("Outer".into()),
                range: lsp_types::Range::new(
                    lsp_types::Position::new(5, 2),
                    lsp_types::Position::new(15, 3),
                ),
                selection_range: lsp_types::Range::new(
                    lsp_types::Position::new(5, 2),
                    lsp_types::Position::new(5, 13),
                ),
                depth: 1,
            },
        ];
        assert_eq!(
            enclosing_symbol(&symbols, 10).map(|s| s.name.as_str()),
            Some("innerMethod")
        );
        assert_eq!(
            enclosing_symbol(&symbols, 2).map(|s| s.name.as_str()),
            Some("Outer")
        );
        assert_eq!(enclosing_symbol(&symbols, 40), None);
    }
}
