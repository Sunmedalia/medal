use ratatui::style::Color;
use ratatui::text::Line;

use crate::theme::ThemePalette;
use crate::wrap::display_width;

use super::highlight::{FenceHighlighter, highlight_code_line};
use super::{
    IncrementalMarkdownCache, MarkdownRenderOptions, MarkdownStreamCollector, render_markdown,
    render_markdown_with_options,
};

fn lines_to_text(lines: &[Line<'static>]) -> Vec<String> {
    lines
        .iter()
        .map(|l| {
            l.spans
                .iter()
                .map(|s| s.content.as_ref())
                .collect::<String>()
        })
        .collect()
}

#[test]
fn incremental_markdown_commits_completed_blocks_and_fences() {
    let theme = ThemePalette::adaptive(true);
    let mut stream = MarkdownStreamCollector::new();

    stream.push_delta("# Title\n\nFirst paragraph");
    let lines1 = stream.take_committed_lines(60, &theme);
    assert_ne!(lines1, Vec::new());
    assert_ne!(stream.active_tail_lines(60, &theme), Vec::new());

    stream.push_delta(" continued.\n\n```rust\nlet x = 42;\n```\n\n");
    let lines2 = stream.take_committed_lines(60, &theme);
    assert!(lines2.len() >= 4);

    let (full, rest) = stream.finish(60, &theme);
    assert!(full.contains("let x = 42;"));
    assert_eq!(rest, Vec::new());
}

#[test]
fn renders_tables_lists_and_blockquotes_within_width() {
    let theme = ThemePalette::adaptive(false);
    let md = "- item one\n- [x] done\n\n| ColA | ColB |\n|---|---|\n| foo | bar |\n\n> quoted line";
    let lines = render_markdown(md, 40, &theme);
    let joined = lines_to_text(&lines).join("\n");
    assert!(joined.contains("• item one"));
    assert!(joined.contains("☑ done"));
    assert!(joined.contains("╭─"));
    assert!(joined.contains("╰─"));
    assert!(joined.contains("ColA"));
    assert!(joined.contains("│ quoted line"));
}

#[test]
fn incremental_long_code_fence_preserves_every_line_and_single_frame() {
    let theme = ThemePalette::adaptive(true);
    let mut stream = MarkdownStreamCollector::new();
    let mut emitted = Vec::new();

    stream.push_delta("Intro line\n```rust\n");
    emitted.extend(stream.take_committed_lines(60, &theme));

    for chunk_start in (1..=30).step_by(3) {
        for i in chunk_start..(chunk_start + 3).min(31) {
            stream.push_delta(&format!("let v_{i} = {i}; // line {i}\n"));
        }
        emitted.extend(stream.take_committed_lines(60, &theme));
    }

    let tail_during = lines_to_text(&stream.active_tail_lines(60, &theme));
    assert!(tail_during.iter().all(|l| !l.contains("╭─ rust")));

    stream.push_delta("```\n\nDone.\n");
    emitted.extend(stream.take_committed_lines(60, &theme));
    let (_, final_rest) = stream.finish(60, &theme);
    emitted.extend(final_rest);

    let all = lines_to_text(&emitted);
    let headers = all.iter().filter(|l| l.contains("╭─ rust")).count();
    let footers = all.iter().filter(|l| l.starts_with('╰')).count();
    assert_eq!(headers, 1, "expected exactly 1 header in {all:#?}");
    assert_eq!(footers, 1, "expected exactly 1 footer in {all:#?}");
    for i in 1..=30 {
        let needle = format!("let v_{i} = {i};");
        assert!(all.iter().any(|l| l.contains(&needle)));
    }
    assert!(all.iter().any(|l| l.contains("Intro line")));
    assert!(all.iter().any(|l| l.contains("Done.")));
}

#[test]
fn incremental_markdown_handles_resize_tilde_and_nested_fences() {
    let theme = ThemePalette::adaptive(false);
    let mut stream = MarkdownStreamCollector::new();
    let mut emitted = Vec::new();

    stream.push_delta("# Alpha\n\nFirst block wraps cleanly across narrow widths.\n\n");
    emitted.extend(stream.take_committed_lines(80, &theme));

    stream.push_delta("Second block wraps differently after resize.\n\n");
    emitted.extend(stream.take_committed_lines(30, &theme));

    stream.push_delta("````markdown\n");
    for i in 1..=14 {
        if i == 5 {
            stream.push_delta("```rust\n");
        } else if i == 7 {
            stream.push_delta("```\n");
        } else {
            stream.push_delta(&format!("outer line {i}\n"));
        }
        emitted.extend(stream.take_committed_lines(60, &theme));
    }
    stream.push_delta("````\n\n~~~sh\necho hi\n~~~\n");
    let (_, tail) = stream.finish(60, &theme);
    emitted.extend(tail);

    let all = lines_to_text(&emitted).join("\n");
    assert_eq!(all.matches("First block").count(), 1);
    assert_eq!(all.matches("Second block").count(), 1);
    assert!(all.contains("outer line 1"));
    assert!(all.contains("outer line 14"));
    assert!(all.contains("echo hi"));
}

#[test]
fn rich_markdown_renders_wrapped_aligned_tables_callouts_links_and_line_numbers() {
    let theme = ThemePalette::adaptive(true);
    let md = "\
# `Core` Heading\n\n\
## Sub Section\n\n\
| Name | Description with long words | Count |\n\
|:-----|:---------------------------:|------:|\n\
| `fn` | Wraps cleanly across multiple lines without cutting data | 42 |\n\n\
> [!WARNING]\n\
> Keep sandbox enabled.\n\n\
See [medal docs](https://example.com/docs) and:\n\
- level one\n  - level two\n    - level three\n\n\
```sql\nSELECT id, count(*) FROM users WHERE active = TRUE; -- fetch\n```";

    let lines = render_markdown(md, 54, &theme);
    let joined = lines_to_text(&lines).join("\n");
    assert!(joined.lines().any(|l| l == "Core Heading"), "{joined}");
    assert!(!joined.contains("`Core`"), "{joined}");
    assert!(joined.contains("fn"), "{joined}");
    assert!(!joined.contains("`fn`"), "{joined}");
    assert!(joined.contains("───"), "{joined}");
    assert!(joined.lines().any(|l| l == "Sub Section"), "{joined}");
    assert!(joined.contains("╭─"), "{joined}");
    assert!(joined.contains("╰─"), "{joined}");
    assert!(joined.contains("multiple"), "{joined}");
    assert!(joined.contains("data"), "{joined}");
    assert!(joined.contains("┃ WARNING"), "{joined}");
    assert!(joined.contains("┃ Keep sandbox enabled."), "{joined}");
    assert!(
        joined.contains("medal docs (https://example.com/docs)"),
        "{joined}"
    );
    assert!(joined.contains("• level one"), "{joined}");
    assert!(joined.contains("◦ level two"), "{joined}");
    assert!(joined.contains("▪ level three"), "{joined}");
    assert!(joined.contains("╭─ sql · 1 line"), "{joined}");
    assert!(joined.contains("│  1  SELECT"), "{joined}");

    let no_nums = render_markdown_with_options(
        "```rust\nlet x: &'a str = \"hi\";\n```",
        60,
        &theme,
        MarkdownRenderOptions {
            show_line_numbers: false,
        },
    );
    let no_num_txt = lines_to_text(&no_nums).join("\n");
    assert!(no_num_txt.contains("│ let x:"));
    assert!(!no_num_txt.contains("│  1  "));
}

#[test]
fn wide_tables_syntax_comments_fences_and_images_handle_edge_cases() {
    let theme = ThemePalette::adaptive(true);

    // 1. Wide table with 200-char cell stays <= 60 cols with no trailing space after last border
    let long_cell = "word ".repeat(40);
    let tbl = format!("| Key | Description |\n|---|---|\n| k1 | {long_cell} |\n");
    let tbl_lines = render_markdown(&tbl, 60, &theme);
    for line in &tbl_lines {
        let txt: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(
            display_width(&txt) <= 60,
            "table row exceeded width 60: {txt:?}"
        );
        assert!(
            !txt.ends_with(' '),
            "table row has trailing space after border: {txt:?}"
        );
    }

    // 2. syntect highlights single-quoted strings, comments, numbers, and Rust attributes distinctly
    let js = highlight_code_line("const url = 'https://example.com'; // real", "js", &theme);
    let url_span = js
        .spans
        .iter()
        .find(|s| s.content.contains("https://example.com"))
        .expect("url span");
    let comment_span = js
        .spans
        .iter()
        .find(|s| s.content.contains("real"))
        .expect("comment span");
    assert_ne!(url_span.style, comment_span.style);

    let py = highlight_code_line("s = 'color #fff' # note", "py", &theme);
    let py_str = py
        .spans
        .iter()
        .find(|s| s.content.contains("#fff"))
        .expect("py string span");
    let py_cmt = py
        .spans
        .iter()
        .find(|s| s.content.contains("note"))
        .expect("py comment span");
    assert_ne!(py_str.style, py_cmt.style);

    let sql = highlight_code_line("SELECT 'a--b' -- c", "sql", &theme);
    let sql_str = sql
        .spans
        .iter()
        .find(|s| s.content.contains("a--b"))
        .expect("sql string span");
    let sql_kw = sql
        .spans
        .iter()
        .find(|s| s.content.contains("SELECT"))
        .expect("sql kw span");
    assert_ne!(sql_str.style, sql_kw.style);

    // 3. Indented 4-space ``` inside a fenced code block does not prematurely close stream
    let mut stream = MarkdownStreamCollector::new();
    stream.push_delta("```markdown\n");
    for i in 1..=13 {
        if i == 5 {
            stream.push_delta("    ```\n");
        } else {
            stream.push_delta(&format!("line {i}\n"));
        }
    }
    let mut emitted = lines_to_text(&stream.take_committed_lines(60, &theme));
    stream.push_delta("```\n");
    let (_, tail) = stream.finish(60, &theme);
    emitted.extend(lines_to_text(&tail));
    assert_eq!(emitted.iter().filter(|l| l.starts_with('╰')).count(), 1);
    assert!(emitted.iter().any(|l| l.contains("    ```")));

    // 4. Image links render alt text and URL
    let img = render_markdown("![arch diagram](https://example.com/a.png)", 60, &theme);
    let img_txt = lines_to_text(&img).join("\n");
    assert!(img_txt.contains("[img: arch diagram] (https://example.com/a.png)"));
}

#[test]
fn inline_code_strips_backticks_in_color_and_handles_cjk_separators() {
    let md = "运行 `cargo check`、`cargo test` 或 `cargo clippy`";
    let colored = ThemePalette::adaptive(true);
    let c_lines = render_markdown(md, 80, &colored);
    let c_text = lines_to_text(&c_lines).join("\n");
    assert_eq!(c_text, "运行 cargo check、cargo test 或 cargo clippy");
    assert!(!c_text.contains('`'));

    let spans: Vec<_> = c_lines.iter().flat_map(|l| l.spans.iter()).collect();
    for cmd in ["cargo check", "cargo test", "cargo clippy"] {
        assert!(
            spans
                .iter()
                .any(|s| s.content == cmd && s.style == colored.code_inline),
            "expected styled inline code span for {cmd}: {spans:?}"
        );
    }
    for sep in ["、", " 或 "] {
        assert!(
            spans
                .iter()
                .any(|s| s.content == sep && s.style == colored.normal),
            "expected plain separator span for {sep:?}: {spans:?}"
        );
    }

    let mono = ThemePalette::adaptive(false);
    let m_lines = render_markdown(md, 80, &mono);
    assert!(
        m_lines
            .iter()
            .flat_map(|l| l.spans.iter())
            .any(|s| s.content == "`cargo check`" && s.style == mono.code_inline)
    );
}

#[test]
fn incremental_markdown_cache_streams_blocks_fences_and_reuses_tail_cache() {
    let theme = ThemePalette::adaptive(true);
    let opts = MarkdownRenderOptions {
        show_line_numbers: true,
    };
    let mut cache = IncrementalMarkdownCache::default();
    let full = "First paragraph.\n\n```rust\nlet x = 1;\nlet y = 2;\n```\n\nStreaming tail...";
    let mut cur = String::new();
    for ch in full.chars() {
        cur.push(ch);
        cache.sync(&cur, 60, &theme, opts);
    }
    assert_ne!(cache.committed_lines(), []);
    assert_ne!(cache.tail_lines(), []);
    let joined: String = cache
        .committed_lines()
        .iter()
        .chain(cache.tail_lines())
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined.contains("First paragraph."), "{joined}");
    assert!(joined.contains("let x = 1;"), "{joined}");
    assert!(joined.contains("Streaming tail..."), "{joined}");

    // 相同长度重复同步走 O(1) 缓存命中，结果稳定
    let before_total = cache.total_lines();
    cache.sync(&cur, 60, &theme, opts);
    assert_eq!(cache.total_lines(), before_total);

    // 跨轮替换为更长但前缀完全不同的新内容时，必须整块重建而非拼入旧轮前缀
    let next_turn = "Completely different second turn answer with more content than the first paragraph and code block combined.";
    cache.sync(next_turn, 60, &theme, opts);
    let next_joined: String = cache
        .committed_lines()
        .iter()
        .chain(cache.tail_lines())
        .map(std::string::ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        next_joined.contains("Completely different second turn"),
        "{next_joined}"
    );
    assert!(!next_joined.contains("First paragraph."), "{next_joined}");

    // Collector 内部尾行缓存与行数统计保持一致
    let mut col = MarkdownStreamCollector::new();
    col.push_delta("Live **bold** tail");
    let cnt = col.active_tail_line_count_with_opts(60, &theme, opts);
    let lines = col.active_tail_lines_with_opts(60, &theme, opts);
    assert_eq!(cnt, lines.len());
    assert!(cnt >= 1);
}

#[test]
fn syntect_maintains_multiline_comment_and_string_state_across_lines() {
    let theme = ThemePalette::adaptive(true);

    let mut rust_hl = FenceHighlighter::new("rust", false).expect("rust highlighter");
    let r1 = rust_hl.highlight_line("/* start comment", &theme);
    let r2 = rust_hl.highlight_line("   still inside comment with let x = 42;", &theme);
    let r3 = rust_hl.highlight_line("   end comment */ let y = 99;", &theme);
    let cmt_style = r1
        .spans
        .iter()
        .find(|s| s.content.contains("start"))
        .expect("r1 comment")
        .style;
    let mid_style = r2
        .spans
        .iter()
        .find(|s| s.content.contains("let"))
        .expect("r2 inside comment")
        .style;
    let code_let_style = r3
        .spans
        .iter()
        .find(|s| s.content.contains("let"))
        .expect("r3 code let")
        .style;
    assert_eq!(
        cmt_style, mid_style,
        "line 2 must stay highlighted as block comment"
    );
    assert_ne!(
        cmt_style, code_let_style,
        "code after */ must exit block comment state"
    );

    let mut py_hl = FenceHighlighter::new("py", false).expect("py highlighter");
    let p1 = py_hl.highlight_line("doc = \"\"\"first line", &theme);
    let p2 = py_hl.highlight_line("def not_a_func():", &theme);
    let p3 = py_hl.highlight_line("end\"\"\"", &theme);
    let p4 = py_hl.highlight_line("def real_func():", &theme);
    let p1_str_style = p1
        .spans
        .iter()
        .find(|s| s.content.contains("first"))
        .expect("p1 str")
        .style;
    let p2_def_style = p2
        .spans
        .iter()
        .find(|s| s.content.contains("def"))
        .expect("p2 inside multiline str")
        .style;
    let p4_def_style = p4
        .spans
        .iter()
        .find(|s| s.content.contains("def"))
        .expect("p4 real def")
        .style;
    assert_eq!(p1_str_style, p2_def_style);
    assert_ne!(p1_str_style, p4_def_style);
    assert_ne!(p3.spans.len(), 0);
}

#[test]
fn incremental_commit_caps_long_blank_line_free_lists_and_tables() {
    let theme = ThemePalette::adaptive(true);

    let mut long_list = MarkdownStreamCollector::new();
    for i in 1..=30 {
        long_list.push_delta(&format!("- item {i}\n"));
    }
    let early_list = long_list.take_committed_lines(60, &theme);
    assert!(
        !early_list.is_empty(),
        "long blank-line-free list must flush incrementally"
    );

    let mut long_table = MarkdownStreamCollector::new();
    long_table.push_delta("| Col A | Col B |\n|---|---|\n");
    for i in 1..=30 {
        long_table.push_delta(&format!("| k{i} | v{i} |\n"));
    }
    let early_table = long_table.take_committed_lines(60, &theme);
    assert!(
        !early_table.is_empty(),
        "long blank-line-free table must flush incrementally"
    );
}

#[test]
fn continued_table_does_not_duplicate_headers_or_corrupt_following_code_fence() {
    let theme = ThemePalette::from_preset(crate::theme::ThemePreset::Dark, true);
    for row_count in [24usize, 25usize, 50usize] {
        let mut stream = MarkdownStreamCollector::new();
        let mut emitted = Vec::new();
        stream.push_delta("| Key | Value |\n|---|---|\n");
        for i in 1..=row_count {
            stream.push_delta(&format!("| k{i} | v{i} |\n"));
            emitted.extend(stream.take_committed_lines(60, &theme));
        }
        stream.push_delta("```rust\nfn after_table() -> u32 { 42 }\n```\n");
        emitted.extend(stream.take_committed_lines(60, &theme));
        let (_, tail) = stream.finish(60, &theme);
        emitted.extend(tail);

        let text_lines = lines_to_text(&emitted);
        let joined = text_lines.join("\n");
        let header_count = text_lines
            .iter()
            .filter(|l| l.contains("Key") && l.contains("Value"))
            .count();
        let table_top_count = text_lines.iter().filter(|l| l.starts_with("╭─")).count();
        assert_eq!(
            header_count, 1,
            "table ({row_count} rows) duplicated header:\n{joined}"
        );
        // 1 for table top + 1 for `╭─ rust` code fence
        assert_eq!(
            table_top_count, 2,
            "expected 1 table top + 1 rust fence header ({row_count} rows):\n{joined}"
        );
        assert!(
            joined.contains("╭─ rust"),
            "rust code fence header missing after {row_count}-row table:\n{joined}"
        );
        assert!(
            joined.contains("fn after_table() -> u32 { 42 }"),
            "rust code body missing after {row_count}-row table:\n{joined}"
        );
        assert!(
            !joined.contains("```rust"),
            "raw fence delimiter leaked after {row_count}-row table:\n{joined}"
        );
        assert!(
            joined.contains(&format!("k{row_count}")),
            "last table row k{row_count} missing:\n{joined}"
        );
    }
}

#[test]
fn syntect_respects_truecolor_flag_and_caches_invalidate_on_theme_override() {
    let dark = ThemePalette::from_preset(crate::theme::ThemePreset::Dark, true);
    assert!(!dark.truecolor);
    let dark_line = highlight_code_line("fn main() { let x = 42; }", "rust", &dark);
    assert!(
        dark_line
            .spans
            .iter()
            .all(|s| !matches!(s.style.fg, Some(Color::Rgb(_, _, _)))),
        "non-truecolor theme must quantize syntect colors to ANSI 256: {dark_line:?}"
    );
    assert!(
        dark_line
            .spans
            .iter()
            .any(|s| matches!(s.style.fg, Some(Color::Indexed(_))))
    );

    let tc = ThemePalette::from_preset(crate::theme::ThemePreset::Truecolor, true);
    assert!(tc.truecolor);
    let tc_line = highlight_code_line("fn main() { let x = 42; }", "rust", &tc);
    assert!(
        tc_line
            .spans
            .iter()
            .any(|s| matches!(s.style.fg, Some(Color::Rgb(_, _, _))))
    );

    // Changing custom theme overrides invalidates IncrementalMarkdownCache
    let custom_cfg = crate::theme::ThemeConfig {
        preset: crate::theme::ThemePreset::Dark,
        accent: Some("#ff8800".to_owned()),
        ..crate::theme::ThemeConfig::default()
    };
    let custom = ThemePalette::from_config(&custom_cfg, true);
    let opts = MarkdownRenderOptions::default();
    let mut cache = IncrementalMarkdownCache::default();
    cache.sync("[docs](https://example.com)", 60, &dark, opts);
    let before = cache.tail_lines().to_vec();
    cache.sync("[docs](https://example.com)", 60, &custom, opts);
    let after = cache.tail_lines().to_vec();
    assert_ne!(before, after);
}

#[test]
fn ordered_list_wrap_aligns_under_two_digit_items() {
    let lines = render_markdown(
        "10. 中文内容混合 English words and numbers",
        16,
        &ThemePalette::adaptive(true),
    );
    assert!(lines.len() > 1);
    assert!(lines[0].to_string().starts_with("10. "));
    for line in &lines[1..] {
        assert!(line.to_string().starts_with("    "), "{line}");
        assert!(line.width() <= 16);
    }
}
