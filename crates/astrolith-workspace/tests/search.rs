use astrolith_workspace::search::{SearchError, SearchOptions, search_project};
use std::{
    fs,
    path::PathBuf,
    sync::atomic::{AtomicBool, Ordering},
};

#[test]
fn empty_query_returns_empty_report_immediately() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("hello.txt"), "hello world\n").unwrap();

    let report = search_project(dir.path(), "", &SearchOptions::default(), None).unwrap();
    assert!(report.files.is_empty());
    assert_eq!(report.total_matches, 0);
    assert!(!report.truncated);

    // Even a missing root returns empty for an empty query without touching disk.
    let missing = dir.path().join("does-not-exist");
    let empty = search_project(&missing, "", &SearchOptions::default(), None).unwrap();
    assert_eq!(empty.total_matches, 0);
}

#[test]
fn literal_search_handles_case_whole_word_and_exact_positions() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir_all(root.join("src")).unwrap();
    // Use CRLF on line 1 and LF on line 2 to verify exact file byte ranges.
    let content = "alpha Beta alpha_beta\r\nALPHA beta\n";
    fs::write(root.join("src/sample.ts"), content).unwrap();

    // Case-insensitive default matches all three occurrences of "alpha".
    let report = search_project(root, "alpha", &SearchOptions::default(), None).unwrap();
    assert_eq!(report.files.len(), 1);
    assert_eq!(report.total_matches, 3);
    assert!(!report.truncated);

    let file = &report.files[0];
    assert_eq!(file.relative_path, PathBuf::from("src/sample.ts"));
    assert_eq!(file.matches[0].line, 1);
    assert_eq!(file.matches[0].column, 1);
    assert_eq!(&content[file.matches[0].byte_range.clone()], "alpha");
    assert_eq!(
        &file.matches[0].line_text[file.matches[0].match_start..file.matches[0].match_end],
        "alpha"
    );
    assert_eq!(file.matches[1].line, 1);
    assert_eq!(file.matches[1].column, 12);
    assert_eq!(&content[file.matches[1].byte_range.clone()], "alpha");
    assert_eq!(file.matches[2].line, 2);
    assert_eq!(file.matches[2].column, 1);
    assert_eq!(&content[file.matches[2].byte_range.clone()], "ALPHA");
    assert_eq!(file.matches[2].line_text, "ALPHA beta");

    // Case-sensitive matches only lowercase occurrences.
    let cs = search_project(
        root,
        "alpha",
        &SearchOptions {
            case_sensitive: true,
            ..SearchOptions::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(cs.total_matches, 2);

    // Whole-word excludes `alpha_beta`.
    let ww = search_project(
        root,
        "alpha",
        &SearchOptions {
            whole_word: true,
            ..SearchOptions::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(ww.total_matches, 2);
    assert_eq!(ww.files[0].matches[0].line, 1);
    assert_eq!(ww.files[0].matches[0].column, 1);
    assert_eq!(ww.files[0].matches[1].line, 2);
    assert_eq!(ww.files[0].matches[1].column, 1);
}

#[test]
fn unicode_case_insensitive_search_preserves_valid_utf8_offsets() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    // Turkish dotted capital 'İ' (2 bytes) expands to 3 bytes when lowercased.
    let content = "🦀 İstanbul Café ÜBER\n";
    fs::write(root.join("unicode.md"), content).unwrap();

    let report = search_project(root, "café", &SearchOptions::default(), None).unwrap();
    assert_eq!(report.total_matches, 1);
    let m = &report.files[0].matches[0];
    assert_eq!(m.line, 1);
    assert_eq!(m.column, 12);
    assert_eq!(&content[m.byte_range.clone()], "Café");
    assert_eq!(&m.line_text[m.match_start..m.match_end], "Café");

    let uber = search_project(root, "über", &SearchOptions::default(), None).unwrap();
    assert_eq!(uber.total_matches, 1);
    let m = &uber.files[0].matches[0];
    assert_eq!(&content[m.byte_range.clone()], "ÜBER");
    assert_eq!(&m.line_text[m.match_start..m.match_end], "ÜBER");
}

#[test]
fn regex_search_supports_patterns_whole_word_and_rejects_invalid_syntax() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let content = "const foo1 = 10;\nconst bar22 = 20;\nconst foobar = 30;\n";
    fs::write(root.join("code.ts"), content).unwrap();

    let report = search_project(
        root,
        r"(foo|bar)\d+",
        &SearchOptions {
            use_regex: true,
            ..SearchOptions::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(report.total_matches, 2);
    assert_eq!(
        &content[report.files[0].matches[0].byte_range.clone()],
        "foo1"
    );
    assert_eq!(
        &content[report.files[0].matches[1].byte_range.clone()],
        "bar22"
    );

    // Whole-word combined with regex excludes `foobar`.
    let ww = search_project(
        root,
        r"foo|bar",
        &SearchOptions {
            use_regex: true,
            whole_word: true,
            ..SearchOptions::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(ww.total_matches, 0);

    // Non-greedy quantifier and anchors.
    fs::write(root.join("tags.html"), "<a>one</a><b>two</b>\n").unwrap();
    let lazy = search_project(
        root,
        r"^<.*?>",
        &SearchOptions {
            use_regex: true,
            ..SearchOptions::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(lazy.total_matches, 1);
    let m = &lazy.files[0].matches[0];
    assert_eq!(&m.line_text[m.match_start..m.match_end], "<a>");

    // Pathological backtracking pattern completes quickly in PikeVM without matching.
    fs::write(root.join("stress.txt"), format!("{}\n", "a".repeat(120))).unwrap();
    let stress = search_project(
        root,
        r"(a+)+b",
        &SearchOptions {
            use_regex: true,
            ..SearchOptions::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(stress.total_matches, 0);

    // Invalid regex patterns fail with InvalidRegex.
    for bad in ["[unclosed", "(abc", "*bad", "a{5,2}", "a{99999}", r"foo\"] {
        let err = search_project(
            root,
            bad,
            &SearchOptions {
                use_regex: true,
                ..SearchOptions::default()
            },
            None,
        )
        .unwrap_err();
        assert!(
            matches!(err, SearchError::InvalidRegex(_)),
            "expected InvalidRegex for {bad:?}, got {err:?}"
        );
    }
}

#[test]
fn skips_ignored_dirs_symlinks_binary_and_oversized_files() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();

    for path in [
        "src/keep.astro",
        ".git/config",
        "node_modules/pkg/index.js",
        "dist/out.js",
        "target/debug/app.rs",
        ".astro/types.d.ts",
    ] {
        let full = root.join(path);
        fs::create_dir_all(full.parent().unwrap()).unwrap();
        fs::write(full, "needle\n").unwrap();
    }

    // Binary file with NUL byte and invalid UTF-8 file.
    fs::write(root.join("src/binary.bin"), b"needle\0binary").unwrap();
    fs::write(root.join("src/latin1.txt"), b"needle \xff\xfe").unwrap();

    // Oversized file.
    fs::write(root.join("src/large.txt"), "needle ".repeat(100)).unwrap();

    #[cfg(unix)]
    {
        let outside = tempfile::tempdir().unwrap();
        fs::write(outside.path().join("secret.txt"), "needle\n").unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join("linked_dir")).unwrap();
        std::os::unix::fs::symlink(
            outside.path().join("secret.txt"),
            root.join("src/linked.txt"),
        )
        .unwrap();
    }

    let report = search_project(
        root,
        "needle",
        &SearchOptions {
            max_file_bytes: 128,
            ..SearchOptions::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(report.files.len(), 1);
    assert_eq!(
        report.files[0].relative_path,
        PathBuf::from("src/keep.astro")
    );
    assert_eq!(report.total_matches, 1);
}

#[test]
fn truncates_long_lines_safely_and_enforces_max_matches_and_cancellation() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let prefix = "あ".repeat(150);
    let suffix = "い".repeat(150);
    let long_line = format!("{prefix}TARGET{suffix}\n");
    fs::write(root.join("long.txt"), &long_line).unwrap();

    let report = search_project(root, "TARGET", &SearchOptions::default(), None).unwrap();
    assert_eq!(report.total_matches, 1);
    let m = &report.files[0].matches[0];
    assert!(m.line_text.chars().count() <= 240);
    assert_eq!(&m.line_text[m.match_start..m.match_end], "TARGET");
    assert_eq!(&long_line[m.byte_range.clone()], "TARGET");
    assert_eq!(m.column, 151);

    // max_matches stops early and flags truncated.
    fs::write(root.join("many.txt"), "hit\nhit\nhit\nhit\nhit\n").unwrap();
    let capped = search_project(
        root,
        "hit",
        &SearchOptions {
            max_matches: 3,
            ..SearchOptions::default()
        },
        None,
    )
    .unwrap();
    assert_eq!(capped.total_matches, 3);
    assert!(capped.truncated);

    // Pre-cancelled flag stops before reading files.
    let cancel = AtomicBool::new(true);
    let cancelled = search_project(root, "hit", &SearchOptions::default(), Some(&cancel)).unwrap();
    assert_eq!(cancelled.total_matches, 0);
    assert!(cancelled.files.is_empty());
    assert!(cancel.load(Ordering::Relaxed));

    // Missing root returns SearchError::Io.
    let missing = root.join("missing");
    assert!(matches!(
        search_project(&missing, "hit", &SearchOptions::default(), None),
        Err(SearchError::Io(_))
    ));
}
