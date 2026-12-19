//! Architecture invariants turning Paneru's `AGENTS.md` boundaries into deterministic checks.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().and_then(|ext| ext.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

fn strip_line_comment(line: &str) -> &str {
    line.split("//").next().unwrap_or(line)
}

fn is_test_only_source(rel: &str) -> bool {
    rel == "crates/paneru-engine/src/test_support.rs"
        || rel.starts_with("crates/paneru-engine/src/test_support/")
        || Path::new(rel).file_name().and_then(|name| name.to_str()) == Some("tests.rs")
}

fn try_skip_char_literal(bytes: &[u8], idx: &mut usize) -> bool {
    if bytes[*idx] != b'\'' {
        return false;
    }
    if *idx + 2 < bytes.len() && bytes[*idx + 1] == b'\\' {
        let mut cursor = *idx + 3;
        let limit = (*idx + 12).min(bytes.len());
        while cursor < limit && bytes[cursor] != b'\n' {
            if bytes[cursor] == b'\'' {
                *idx = cursor + 1;
                return true;
            }
            cursor += 1;
        }
        return false;
    }
    if *idx + 2 < bytes.len()
        && bytes[*idx + 1] != b'\''
        && bytes[*idx + 1] != b'\n'
        && let Ok(text) = std::str::from_utf8(&bytes[*idx + 1..])
        && let Some(ch) = text.chars().next()
    {
        let end = *idx + 1 + ch.len_utf8();
        if end < bytes.len() && bytes[end] == b'\'' {
            *idx = end + 1;
            return true;
        }
    }
    false
}

fn skip_comment_or_literal(bytes: &[u8], idx: &mut usize, line: &mut usize) -> bool {
    if bytes[*idx] == b'/' && *idx + 1 < bytes.len() && bytes[*idx + 1] == b'/' {
        while *idx < bytes.len() && bytes[*idx] != b'\n' {
            *idx += 1;
        }
        return true;
    }
    if bytes[*idx] == b'/' && *idx + 1 < bytes.len() && bytes[*idx + 1] == b'*' {
        skip_block_comment(bytes, idx, line);
        return true;
    }
    if matches!(bytes[*idx], b'b' | b'c') && *idx + 1 < bytes.len() {
        if bytes[*idx + 1] == b'"' {
            *idx += 1;
            let _ = skip_quoted_string(bytes, idx, line);
            return true;
        }
        if bytes[*idx + 1] == b'r' {
            let mut probe = *idx + 1;
            let mut probe_line = *line;
            if try_skip_raw_string(bytes, &mut probe, &mut probe_line) {
                *idx = probe;
                *line = probe_line;
                return true;
            }
        }
    }
    if bytes[*idx] == b'r' && try_skip_raw_string(bytes, idx, line) {
        return true;
    }
    if try_skip_char_literal(bytes, idx) {
        return true;
    }
    if bytes[*idx] == b'"' {
        let _ = skip_quoted_string(bytes, idx, line);
        return true;
    }
    false
}

/// Scans an outer attribute `#[...]` starting at `*idx`, returning its flattened
/// inner text and advancing `*idx` past the closing `]`.
fn try_parse_outer_attribute(bytes: &[u8], idx: &mut usize, line: &mut usize) -> Option<String> {
    if *idx + 1 >= bytes.len() || bytes[*idx] != b'#' || bytes[*idx + 1] != b'[' {
        return None;
    }
    let body_start = *idx + 2;
    let mut cursor = body_start;
    let mut depth = 1usize;
    while cursor < bytes.len() && depth > 0 {
        if skip_comment_or_literal(bytes, &mut cursor, line) {
            continue;
        }
        match bytes[cursor] {
            b'\n' => *line += 1,
            b'[' => depth += 1,
            b']' => depth -= 1,
            _ => {}
        }
        cursor += 1;
    }
    let body_end = cursor.saturating_sub(1);
    *idx = cursor;
    let flattened: String = String::from_utf8_lossy(&bytes[body_start..body_end])
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect();
    Some(flattened)
}

fn skip_item_after_attributes(bytes: &[u8], idx: &mut usize, line: &mut usize) {
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    while *idx < bytes.len() {
        if skip_comment_or_literal(bytes, idx, line) {
            continue;
        }
        match bytes[*idx] {
            b'\n' => {
                *line += 1;
                *idx += 1;
            }
            b'(' => {
                paren_depth += 1;
                *idx += 1;
            }
            b')' => {
                paren_depth = paren_depth.saturating_sub(1);
                *idx += 1;
            }
            b'[' => {
                bracket_depth += 1;
                *idx += 1;
            }
            b']' => {
                bracket_depth = bracket_depth.saturating_sub(1);
                *idx += 1;
            }
            b';' if paren_depth == 0 && bracket_depth == 0 => {
                *idx += 1;
                return;
            }
            b'{' if paren_depth == 0 && bracket_depth == 0 => {
                let mut brace_depth = 1usize;
                *idx += 1;
                while *idx < bytes.len() && brace_depth > 0 {
                    if skip_comment_or_literal(bytes, idx, line) {
                        continue;
                    }
                    match bytes[*idx] {
                        b'\n' => *line += 1,
                        b'{' => brace_depth += 1,
                        b'}' => brace_depth -= 1,
                        _ => {}
                    }
                    *idx += 1;
                }
                return;
            }
            _ => *idx += 1,
        }
    }
}

/// Returns a copy of `text` with every `#[cfg(test)]` item (including mid-file
/// `#[cfg(test)] mod ... { ... }`, `#[cfg(test)] fn ... { ... }`, and stacked
/// attributes before or after `#[cfg(test)]`) blanked to spaces while keeping
/// newlines intact so line numbers match the original file.
fn strip_cfg_test_items(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = bytes.to_vec();
    let mut idx = 0usize;
    let mut line = 1usize;
    let mut attr_group_start: Option<usize> = None;

    while idx < bytes.len() {
        if bytes[idx] == b'\n' {
            line += 1;
            idx += 1;
            continue;
        }
        if bytes[idx].is_ascii_whitespace() {
            idx += 1;
            continue;
        }
        if bytes[idx] == b'/' && idx + 1 < bytes.len() && matches!(bytes[idx + 1], b'/' | b'*') {
            skip_comment_or_literal(bytes, &mut idx, &mut line);
            continue;
        }
        if bytes[idx] == b'#' && idx + 1 < bytes.len() && bytes[idx + 1] == b'[' {
            let group_start = *attr_group_start.get_or_insert(idx);
            if let Some(attr) = try_parse_outer_attribute(bytes, &mut idx, &mut line)
                && attr == "cfg(test)"
            {
                loop {
                    while idx < bytes.len() {
                        if bytes[idx] == b'\n' {
                            line += 1;
                            idx += 1;
                        } else if bytes[idx].is_ascii_whitespace() {
                            idx += 1;
                        } else if bytes[idx] == b'/'
                            && idx + 1 < bytes.len()
                            && matches!(bytes[idx + 1], b'/' | b'*')
                        {
                            skip_comment_or_literal(bytes, &mut idx, &mut line);
                        } else {
                            break;
                        }
                    }
                    if try_parse_outer_attribute(bytes, &mut idx, &mut line).is_none() {
                        break;
                    }
                }
                skip_item_after_attributes(bytes, &mut idx, &mut line);
                for byte in &mut out[group_start..idx] {
                    if *byte != b'\n' {
                        *byte = b' ';
                    }
                }
                attr_group_start = None;
            }
            continue;
        }
        attr_group_start = None;
        if skip_comment_or_literal(bytes, &mut idx, &mut line) {
            continue;
        }
        idx += 1;
    }

    String::from_utf8(out).expect("stripped Rust source remains valid UTF-8")
}

fn skip_block_comment(bytes: &[u8], idx: &mut usize, line: &mut usize) {
    *idx += 2;
    let mut depth = 1usize;
    while *idx < bytes.len() && depth > 0 {
        if bytes[*idx] == b'\n' {
            *line += 1;
            *idx += 1;
        } else if bytes[*idx] == b'/' && *idx + 1 < bytes.len() && bytes[*idx + 1] == b'*' {
            depth += 1;
            *idx += 2;
        } else if bytes[*idx] == b'*' && *idx + 1 < bytes.len() && bytes[*idx + 1] == b'/' {
            depth -= 1;
            *idx += 2;
        } else {
            *idx += 1;
        }
    }
}

fn try_skip_raw_string(bytes: &[u8], idx: &mut usize, line: &mut usize) -> bool {
    let mut cursor = *idx + 1;
    let mut hashes = 0usize;
    while cursor < bytes.len() && bytes[cursor] == b'#' {
        hashes += 1;
        cursor += 1;
    }
    if cursor >= bytes.len() || bytes[cursor] != b'"' {
        return false;
    }
    *idx = cursor + 1;
    while *idx < bytes.len() {
        if bytes[*idx] == b'\n' {
            *line += 1;
            *idx += 1;
            continue;
        }
        if bytes[*idx] == b'"' {
            let mut end = *idx + 1;
            let mut matched = 0usize;
            while matched < hashes && end < bytes.len() && bytes[end] == b'#' {
                matched += 1;
                end += 1;
            }
            if matched == hashes {
                *idx = end;
                return true;
            }
        }
        *idx += 1;
    }
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AllowKind {
    Outer,
    Inner,
}

/// Collects every `#[<attr_name>(...)]` and `#![<attr_name>(...)]` attribute
/// span (including multi-line `rustfmt`-wrapped attributes) as
/// `(1-based start line, kind, flattened body)`.
fn find_lint_attributes(text: &str, attr_name: &str) -> Vec<(usize, AllowKind, String)> {
    let outer_prefix = format!("#[{attr_name}(");
    let inner_prefix = format!("#![{attr_name}(");
    let mut results = Vec::new();
    let bytes = text.as_bytes();
    let mut idx = 0;
    let mut line = 1usize;

    while idx < bytes.len() {
        if bytes[idx] == b'\n' {
            line += 1;
            idx += 1;
            continue;
        }
        if skip_comment_or_literal(bytes, &mut idx, &mut line) {
            continue;
        }
        let found_prefix = if bytes[idx..].starts_with(outer_prefix.as_bytes()) {
            Some((AllowKind::Outer, outer_prefix.len()))
        } else if bytes[idx..].starts_with(inner_prefix.as_bytes()) {
            Some((AllowKind::Inner, inner_prefix.len()))
        } else {
            None
        };
        if let Some((kind, prefix_len)) = found_prefix {
            let start_line = line;
            let body_start = idx + prefix_len;
            let mut cursor = body_start;
            let mut depth = 1usize;
            while cursor < bytes.len() && depth > 0 {
                if skip_comment_or_literal(bytes, &mut cursor, &mut line) {
                    continue;
                }
                match bytes[cursor] {
                    b'\n' => line += 1,
                    b'(' => depth += 1,
                    b')' => depth -= 1,
                    _ => {}
                }
                cursor += 1;
            }
            let body_end = cursor.saturating_sub(1);
            let body = String::from_utf8_lossy(&bytes[body_start..body_end])
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            results.push((start_line, kind, body));
            idx = cursor;
            continue;
        }
        idx += 1;
    }
    results
}

/// Collects every `#[allow(...)]` and `#![allow(...)]` attribute span (including
/// multi-line `rustfmt`-wrapped attributes) as `(1-based start line, kind, flattened body)`.
fn find_allow_attributes(text: &str) -> Vec<(usize, AllowKind, String)> {
    find_lint_attributes(text, "allow")
}

/// Extracts individual lint names from a flattened `allow(...)` or `expect(...)`
/// body, stripping `reason = "..."` and ignoring commas inside string literals.
fn extract_lint_names(body: &str) -> Vec<String> {
    let mut lints = Vec::new();
    let mut current = String::new();
    let mut in_string = false;
    let mut escaped = false;
    let mut paren_depth = 0usize;

    for ch in body.chars() {
        if in_string {
            current.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => {
                in_string = true;
                current.push(ch);
            }
            '(' => {
                paren_depth += 1;
                current.push(ch);
            }
            ')' => {
                paren_depth = paren_depth.saturating_sub(1);
                current.push(ch);
            }
            ',' if paren_depth == 0 => {
                let item = current.trim();
                if !item.is_empty() && !item.contains('=') {
                    lints.push(item.to_owned());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    let item = current.trim();
    if !item.is_empty() && !item.contains('=') {
        lints.push(item.to_owned());
    }
    lints
}

/// Validates production `#[allow(...)]` / `#![allow(...)]` attributes in a
/// single source file after stripping `#[cfg(test)]` items. Returns
/// `(violations, inner_count, deprecated_count)`.
fn check_production_allows(
    rel: &str,
    text: &str,
    inner_allowlist: &BTreeMap<&str, usize>,
    deprecated_allowlist: &BTreeMap<&str, usize>,
) -> (Vec<String>, usize, usize) {
    let prod = strip_cfg_test_items(text);
    let mut violations = Vec::new();
    let mut inner_count = 0usize;
    let mut deprecated_count = 0usize;

    for (line, kind, body) in find_allow_attributes(&prod) {
        let lints = extract_lint_names(&body);
        let has_banned_unused = lints
            .iter()
            .any(|lint| lint == "dead_code" || lint == "unused" || lint.starts_with("unused_"));
        match kind {
            AllowKind::Inner => {
                inner_count += 1;
                if !inner_allowlist.contains_key(rel) || has_banned_unused {
                    violations.push(format!(
                        "{rel}:{line}: disallowed production inner `#![allow({body})]`"
                    ));
                }
            }
            AllowKind::Outer => {
                let is_allowed_deprecated = deprecated_allowlist.contains_key(rel)
                    && !lints.is_empty()
                    && lints.iter().all(|lint| lint == "deprecated");
                if is_allowed_deprecated {
                    deprecated_count += 1;
                } else {
                    violations.push(format!(
                        "{rel}:{line}: disallowed production `#[allow({body})]` (no dead_code/unused or arbitrary allows in production; only allowlisted macOS SDK `#[allow(deprecated)]` sites are permitted)"
                    ));
                }
            }
        }
    }
    (violations, inner_count, deprecated_count)
}

#[test]
fn find_allow_attributes_handles_inner_outer_multiline_comments_and_strings() {
    let sample = r##"
#![allow(clippy::too_many_arguments)]
// #[allow(clippy::ignored_comment)]
// #![allow(clippy::ignored_inner_comment)]
/* #[allow(clippy::ignored_block)] #![allow(clippy::ignored_inner_block)] */
const EXAMPLE: &str = "#[allow(clippy::ignored_string)] #![allow(clippy::ignored_inner_string)]";
const QUOTE: char = '"';
#![allow(
    clippy::needless_pass_by_value,
    reason = "inner multiline",
)]
#[allow(clippy::single_line)]
fn a() {}
#[allow(
    clippy::multi_line,
    reason = "still disallowed",
)]
fn b() {}
"##;
    let found = find_allow_attributes(sample);
    assert_eq!(
        found,
        vec![
            (2, AllowKind::Inner, "clippy::too_many_arguments".to_owned()),
            (
                8,
                AllowKind::Inner,
                "clippy::needless_pass_by_value, reason = \"inner multiline\",".to_owned(),
            ),
            (12, AllowKind::Outer, "clippy::single_line".to_owned()),
            (
                14,
                AllowKind::Outer,
                "clippy::multi_line, reason = \"still disallowed\",".to_owned(),
            ),
        ]
    );
}

#[test]
fn ecs_modules_do_not_call_appkit_foundation_or_raw_ax_directly() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ecs_dir = manifest_dir.join("crates/paneru-engine/src/ecs");
    let mut files = Vec::new();
    collect_rs_files(&ecs_dir, &mut files);
    files.sort();
    assert!(
        !files.is_empty(),
        "expected Rust sources under crates/paneru-engine/src/ecs"
    );

    let forbidden = [
        (
            "objc2_app_kit",
            "route AppKit calls through src/platform/ or src/overlay.rs",
        ),
        (
            "objc2_foundation",
            "route Foundation calls through src/platform/ or src/overlay.rs",
        ),
        (
            "objc2_quartz_core",
            "route CoreAnimation calls through src/overlay.rs or src/cover_screen.rs",
        ),
        (
            "objc2_screen_capture_kit",
            "route ScreenCaptureKit calls through src/slice_screen.rs or src/cover_screen.rs",
        ),
        (
            "objc2::rc",
            "route autoreleasepool through crate::platform::with_autoreleasepool",
        ),
        (
            "accessibility_sys",
            "route Accessibility FFI through crates/paneru-engine/src/manager/ wrappers",
        ),
        (
            "ax_ffi",
            "route Accessibility FFI through WindowApi/ApplicationApi in crates/paneru-engine/src/manager/",
        ),
        (
            "skylight",
            "route SkyLight FFI through crates/paneru-engine/src/manager/ wrappers",
        ),
        (
            "AXUIElementCopyAttributeValue",
            "route Accessibility IPC through crates/paneru-engine/src/manager/ax_ffi.rs",
        ),
    ];

    let mut violations = Vec::new();
    for path in files {
        let rel = path.strip_prefix(manifest_dir).unwrap_or(&path);
        let rel_str = rel.to_string_lossy();
        if is_test_only_source(&rel_str) {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read ecs source file");
        let prod = strip_cfg_test_items(&text);
        for (index, line) in prod.lines().enumerate() {
            let code = strip_line_comment(line);
            for (token, guidance) in forbidden {
                if code.contains(token) {
                    violations.push(format!(
                        "{}:{}: forbidden `{token}` in src/ecs ({guidance})",
                        rel.display(),
                        index + 1
                    ));
                }
            }
        }
    }

    assert!(
        violations.is_empty(),
        "ECS boundary violations:\n{}",
        violations.join("\n")
    );
}

#[test]
fn ecs_ax_ipc_call_sites_stay_allowlisted() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ecs_dir = manifest_dir.join("crates/paneru-engine/src/ecs");
    let mut files = Vec::new();
    collect_rs_files(&ecs_dir, &mut files);
    files.sort();

    // Synchronous AX IPC calls on the main thread can stall CGEventTap. Keep every
    // ECS-layer call narrowed to a targeted app/window and explicitly accounted for here.
    let expected_counts: BTreeMap<&str, usize> = BTreeMap::from([
        ("crates/paneru-engine/src/ecs/native_membership.rs", 1),
        ("crates/paneru-engine/src/ecs/systems.rs", 2),
        ("crates/paneru-engine/src/ecs/systems/native_tabs.rs", 4),
        ("crates/paneru-engine/src/ecs/triggers.rs", 1),
    ]);
    let ax_methods = [".window_list(", ".focused_window(", ".ax_window_ids("];

    let mut actual_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut unexpected = Vec::new();

    for path in files {
        let rel = path
            .strip_prefix(manifest_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        if is_test_only_source(&rel) {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read ecs source file");
        let prod = strip_cfg_test_items(&text);
        let mut count = 0usize;
        for (index, line) in prod.lines().enumerate() {
            let code = strip_line_comment(line);
            for method in ax_methods {
                if code.contains(method) {
                    count += 1;
                    if !expected_counts.contains_key(rel.as_str()) {
                        unexpected.push(format!(
                            "{rel}:{}: unallowlisted synchronous AX call `{method}` in src/ecs; narrow via WindowServer metadata or audit and update arch_invariants.rs",
                            index + 1
                        ));
                    }
                }
            }
        }
        if count > 0 {
            actual_counts.insert(rel, count);
        }
    }

    assert!(
        unexpected.is_empty(),
        "Unexpected AX IPC call sites in src/ecs:\n{}",
        unexpected.join("\n")
    );
    for (file, max_count) in &expected_counts {
        let seen = actual_counts.get(*file).copied().unwrap_or(0);
        assert!(
            seen <= *max_count,
            "{file}: synchronous AX IPC call count grew from {max_count} to {seen}; avoid adding new main-thread AX fan-out"
        );
    }
}

#[test]
fn clippy_suppressions_use_expect_with_reason() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in [
        "src",
        "crates/paneru-bevy/src",
        "crates/paneru-types/src",
        "crates/paneru-engine/src",
        "tests",
    ] {
        collect_rs_files(&manifest_dir.join(dir), &mut files);
    }
    files.sort();
    assert!(!files.is_empty(), "expected workspace Rust sources");

    // Only these crate roots and the test-support root may use inner `#![allow(clippy::...)]`.
    // Outer `#[allow(clippy::...)]` is rejected everywhere in favor of `#[expect(clippy::..., reason = "...")]`.
    let inner_allowlist = [
        "crates/paneru-engine/src/lib.rs",
        "crates/paneru-engine/src/test_support.rs",
        "crates/paneru-types/src/lib.rs",
        "src/lib.rs",
        "src/main.rs",
    ];

    let mut violations = Vec::new();
    for path in files {
        let rel = path.strip_prefix(manifest_dir).unwrap_or(&path);
        let rel_str = rel.to_string_lossy();
        let text = fs::read_to_string(&path).expect("read src file");
        for (line, kind, body) in find_allow_attributes(&text) {
            if !body.contains("clippy::") {
                continue;
            }
            match kind {
                AllowKind::Outer => {
                    violations.push(format!(
                        "{rel_str}:{line}: use `#[expect(clippy::..., reason = \"...\")]` instead of `#[allow({body})]`"
                    ));
                }
                AllowKind::Inner if !inner_allowlist.contains(&rel_str.as_ref()) => {
                    violations.push(format!(
                        "{rel_str}:{line}: unallowlisted inner `#![allow({body})]` (use `#[expect(clippy::..., reason = \"...\")]` on the specific item instead)"
                    ));
                }
                AllowKind::Inner => {}
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Disallowed Clippy suppressions found:\n{}",
        violations.join("\n")
    );
}

#[test]
fn strip_cfg_test_items_skips_midfile_test_mods_and_preserves_production_lines() {
    let sample = r##"
fn before() {}
#[cfg(test)]
mod inline_tests {
    #[allow(dead_code)]
    const BRACES: &str = "}{";
    fn helper() {
        let _ = r#"}"#;
    }
}
#[allow(dead_code)]
fn after_mod() {}
#[allow(unused_variables)]
#[cfg(test)]
fn stacked_before() {
    let x = 1;
}
#[cfg(test)]
mod external_tests;
#[expect(clippy::too_many_lines, reason = "still visible")]
fn after_all() {}
"##;
    let stripped = strip_cfg_test_items(sample);
    assert_eq!(stripped.lines().count(), sample.lines().count());
    assert_eq!(
        find_allow_attributes(&stripped),
        vec![(11, AllowKind::Outer, "dead_code".to_owned())]
    );
    assert_eq!(
        find_lint_attributes(&stripped, "expect"),
        vec![(
            20,
            AllowKind::Outer,
            "clippy::too_many_lines, reason = \"still visible\"".to_owned()
        )]
    );
}

#[test]
fn extract_lint_names_splits_multi_lint_and_strips_reason() {
    assert_eq!(
        extract_lint_names(
            "clippy::too_many_arguments, clippy::too_many_lines, reason = \"a, b (c)\","
        ),
        vec![
            "clippy::too_many_arguments".to_owned(),
            "clippy::too_many_lines".to_owned(),
        ]
    );
    assert_eq!(
        extract_lint_names("deprecated"),
        vec!["deprecated".to_owned()]
    );
    assert_eq!(
        extract_lint_names("dead_code, unused_imports"),
        vec!["dead_code".to_owned(), "unused_imports".to_owned()]
    );
}

#[test]
fn find_expect_attributes_handles_multiline_multi_lint_and_ignores_comments_and_strings() {
    let sample = r##"
// #[expect(clippy::too_many_lines, reason = "comment")]
/* #[expect(clippy::too_many_arguments, reason = "block")] */
const S: &str = "#[expect(clippy::struct_excessive_bools, reason = \"str\")]";
#[expect(
    clippy::too_many_arguments,
    clippy::too_many_lines,
    reason = "contains (parens) and commas, here"
)]
fn f() {}
"##;
    let found = find_lint_attributes(sample, "expect");
    assert_eq!(
        found,
        vec![(
            5,
            AllowKind::Outer,
            "clippy::too_many_arguments, clippy::too_many_lines, reason = \"contains (parens) and commas, here\""
                .to_owned()
        )]
    );
    assert_eq!(
        extract_lint_names(&found[0].2),
        vec![
            "clippy::too_many_arguments".to_owned(),
            "clippy::too_many_lines".to_owned(),
        ]
    );
}

#[test]
fn production_allow_scanner_bans_dead_code_unused_and_allows_only_deprecated() {
    let inner_allowlist = BTreeMap::from([("crates/paneru-engine/src/lib.rs", 2)]);
    let deprecated_allowlist = BTreeMap::from([("crates/paneru-engine/src/manager.rs", 1)]);

    let sample = r"
#[cfg(test)]
mod tests {
    #[allow(dead_code, unused_variables)]
    fn ok_in_test() {}
}
#[allow(deprecated)]
fn macos_sdk_call() {}
#[allow(dead_code)]
fn bad_dead() {}
#[allow(unused_imports)]
use std::fmt;
";
    let (violations, inner_count, deprecated_count) = check_production_allows(
        "crates/paneru-engine/src/manager.rs",
        sample,
        &inner_allowlist,
        &deprecated_allowlist,
    );
    assert_eq!(inner_count, 0);
    assert_eq!(deprecated_count, 1);
    assert_eq!(
        violations.len(),
        2,
        "expected dead_code + unused_imports violations: {violations:?}"
    );
    assert!(violations[0].contains(":9:") && violations[0].contains("dead_code"));
    assert!(violations[1].contains(":11:") && violations[1].contains("unused_imports"));

    let (non_allowlisted, _, dep_count) = check_production_allows(
        "crates/paneru-engine/src/other.rs",
        "#[allow(deprecated)]\nfn unexpected_deprecated() {}\n",
        &inner_allowlist,
        &deprecated_allowlist,
    );
    assert_eq!(dep_count, 0);
    assert_eq!(non_allowlisted.len(), 1);
}

#[test]
fn production_allow_attributes_stay_allowlisted() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in [
        "src",
        "crates/paneru-bevy/src",
        "crates/paneru-types/src",
        "crates/paneru-engine/src",
    ] {
        collect_rs_files(&manifest_dir.join(dir), &mut files);
    }
    files.sort();
    assert!(!files.is_empty(), "expected production Rust sources");

    // Crate-root inner `#![allow(clippy::...)]` entries (zero dead_code/unused).
    let inner_allowlist: BTreeMap<&str, usize> = BTreeMap::from([
        ("crates/paneru-engine/src/lib.rs", 2),
        ("crates/paneru-types/src/lib.rs", 1),
        ("src/lib.rs", 1),
        ("src/main.rs", 1),
    ]);
    // Only unavoidable macOS SDK `#[allow(deprecated)]` sites may use outer `#[allow(...)]`.
    let deprecated_allowlist: BTreeMap<&str, usize> = BTreeMap::from([
        ("crates/paneru-engine/src/accessibility_prompt.rs", 1),
        ("crates/paneru-engine/src/manager.rs", 1),
    ]);

    let mut violations = Vec::new();
    let mut actual_inner: BTreeMap<String, usize> = BTreeMap::new();
    let mut actual_deprecated: BTreeMap<String, usize> = BTreeMap::new();

    for path in files {
        let rel = path
            .strip_prefix(manifest_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        if is_test_only_source(&rel) {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read production source file");
        let (file_violations, inner, deprecated) =
            check_production_allows(&rel, &text, &inner_allowlist, &deprecated_allowlist);
        violations.extend(file_violations);
        if inner > 0 {
            actual_inner.insert(rel.clone(), inner);
        }
        if deprecated > 0 {
            actual_deprecated.insert(rel, deprecated);
        }
    }

    assert!(
        violations.is_empty(),
        "Disallowed production `#[allow(...)]` attributes found:\n{}",
        violations.join("\n")
    );
    for (file, max_count) in &inner_allowlist {
        let seen = actual_inner.get(*file).copied().unwrap_or(0);
        assert!(
            seen <= *max_count,
            "{file}: inner `#![allow(...)]` count grew from {max_count} to {seen}"
        );
    }
    for (file, max_count) in &deprecated_allowlist {
        let seen = actual_deprecated.get(*file).copied().unwrap_or(0);
        assert!(
            seen <= *max_count,
            "{file}: `#[allow(deprecated)]` count grew from {max_count} to {seen}"
        );
    }
}

#[test]
fn production_expect_suppressions_stay_within_ratchet() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in [
        "src",
        "crates/paneru-bevy/src",
        "crates/paneru-types/src",
        "crates/paneru-engine/src",
    ] {
        collect_rs_files(&manifest_dir.join(dir), &mut files);
    }
    files.sort();
    assert!(!files.is_empty(), "expected production Rust sources");

    // Per-lint upper bounds equal to post-cleanup counts so complexity
    // suppressions can only ever decrease, never grow back.
    // The single remaining `clippy::too_many_arguments` is the
    // `#[cfg(any(test, feature = "test-support"))]` helper
    // `ecs/layout.rs::relative_positions_with_minimums`.
    let ceilings: BTreeMap<&str, usize> = BTreeMap::from([
        ("clippy::too_many_arguments", 1),
        ("clippy::too_many_lines", 0),
        ("clippy::struct_excessive_bools", 0),
    ]);
    let mut occurrences: BTreeMap<&str, Vec<String>> = BTreeMap::new();

    for path in files {
        let rel = path
            .strip_prefix(manifest_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        if is_test_only_source(&rel) {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read production source file");
        let prod = strip_cfg_test_items(&text);
        for (line, _, body) in find_lint_attributes(&prod, "expect") {
            for lint in extract_lint_names(&body) {
                if let Some((&tracked, _)) = ceilings.get_key_value(lint.as_str()) {
                    occurrences
                        .entry(tracked)
                        .or_default()
                        .push(format!("{rel}:{line}: #[expect({body})]"));
                }
            }
        }
    }

    let mut breaches = Vec::new();
    for (&lint, &ceiling) in &ceilings {
        let sites = occurrences.get(lint).map_or(&[][..], Vec::as_slice);
        if sites.len() > ceiling {
            breaches.push(format!(
                "{lint}: found {} production #[expect] sites, ceiling is {ceiling}:\n  {}",
                sites.len(),
                sites.join("\n  ")
            ));
        }
    }
    assert!(
        breaches.is_empty(),
        "Production #[expect] suppression ratchet exceeded:\n{}",
        breaches.join("\n")
    );
}

#[test]
fn tests_rs_submodules_are_cfg_test_gated() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in [
        "src",
        "crates/paneru-bevy/src",
        "crates/paneru-types/src",
        "crates/paneru-engine/src",
    ] {
        collect_rs_files(&manifest_dir.join(dir), &mut files);
    }
    files.sort();

    for path in files {
        if path.file_name().and_then(|name| name.to_str()) != Some("tests.rs") {
            continue;
        }
        let parent_dir = path.parent().expect("tests.rs has parent directory");
        let parent_file = parent_dir.with_extension("rs");
        let mod_file = parent_dir.join("mod.rs");
        let owner = if parent_file.exists() {
            parent_file
        } else {
            mod_file
        };
        let owner_text = fs::read_to_string(&owner).unwrap_or_else(|err| {
            panic!(
                "could not read parent module {} for {}: {err}",
                owner.display(),
                path.display()
            )
        });
        let prod = strip_cfg_test_items(&owner_text);
        assert!(
            !prod
                .lines()
                .any(|line| strip_line_comment(line).trim() == "mod tests;"),
            "{}: `mod tests;` must be gated by `#[cfg(test)]` so test-only files cannot bypass production scanners",
            owner.display()
        );
    }
}

#[test]
fn production_thread_sleep_calls_stay_allowlisted() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in [
        "src",
        "crates/paneru-bevy/src",
        "crates/paneru-types/src",
        "crates/paneru-engine/src",
    ] {
        collect_rs_files(&manifest_dir.join(dir), &mut files);
    }
    files.sort();
    assert!(!files.is_empty(), "expected production Rust sources");

    // Blocking thread::sleep on the main thread stalls CGEventTap input delivery.
    // Only audited bounded-settle, background-worker, or macOS SkyLight pacing sites are allowed.
    let expected_counts: BTreeMap<&str, usize> = BTreeMap::from([
        ("crates/paneru-engine/src/ecs/focus.rs", 1),
        ("crates/paneru-engine/src/ecs/pacing.rs", 1),
        ("crates/paneru-engine/src/ecs/systems/exit.rs", 1),
        ("crates/paneru-engine/src/lua/worker.rs", 1),
        ("crates/paneru-engine/src/manager/windows.rs", 1),
    ]);

    let mut actual_counts: BTreeMap<String, usize> = BTreeMap::new();
    let mut unexpected = Vec::new();

    for path in files {
        let rel = path
            .strip_prefix(manifest_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        if is_test_only_source(&rel) {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read src file");
        let prod = strip_cfg_test_items(&text);
        let mut count = 0usize;
        for (index, line) in prod.lines().enumerate() {
            let code = strip_line_comment(line);
            if code.contains("thread::sleep(") {
                count += 1;
                if !expected_counts.contains_key(rel.as_str()) {
                    unexpected.push(format!(
                        "{rel}:{}: unallowlisted `thread::sleep` in production code; use Bevy timers/state or an isolated worker",
                        index + 1
                    ));
                }
            }
        }
        if count > 0 {
            actual_counts.insert(rel, count);
        }
    }

    assert!(
        unexpected.is_empty(),
        "Unexpected production thread::sleep calls:\n{}",
        unexpected.join("\n")
    );
    for (file, max_count) in &expected_counts {
        let seen = actual_counts.get(*file).copied().unwrap_or(0);
        assert!(
            seen <= *max_count,
            "{file}: production thread::sleep count grew from {max_count} to {seen}"
        );
    }
}

fn is_raw_ax_ffi_symbol(ident: &str) -> bool {
    const ALLOWED_TYPES: &[&str] = &[
        "AXUIElementRef",
        "AXObserverRef",
        "AXObserverCallback",
        "AXObserverCallbackWithInfo",
    ];
    if ident.is_empty()
        || !ident
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        || ALLOWED_TYPES.contains(&ident)
    {
        return false;
    }
    ident.starts_with("AXUIElement")
        || ident.starts_with("_AXUIElement")
        || ident.starts_with("AXObserver")
        || ident.starts_with("_AXObserver")
}

/// Decodes Rust escape sequences in a non-raw string, byte-string, or C-string literal
/// (`\xHH`, `\u{...}`, `\0`, line continuations, and single-char escapes) so escaped
/// `#[link_name = "\x41XObserverCreate"]` or `b"\x41XObserverCreate\0"` cannot evade detection.
fn decode_rust_string_escapes(raw: &str, allow_unicode: bool) -> String {
    let bytes = raw.as_bytes();
    let mut out = String::with_capacity(raw.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'\\' {
            let ch = raw[i..].chars().next().expect("valid utf8 boundary");
            out.push(ch);
            i += ch.len_utf8();
            continue;
        }
        if i + 1 >= bytes.len() {
            out.push('\\');
            break;
        }
        i += 1;
        match bytes[i] {
            b'n' => {
                out.push('\n');
                i += 1;
            }
            b'r' => {
                out.push('\r');
                i += 1;
            }
            b't' => {
                out.push('\t');
                i += 1;
            }
            b'\\' => {
                out.push('\\');
                i += 1;
            }
            b'0' => {
                out.push('\0');
                i += 1;
            }
            b'\'' => {
                out.push('\'');
                i += 1;
            }
            b'"' => {
                out.push('"');
                i += 1;
            }
            b'\n' | b'\r' => {
                // Rust string continuation: `\` + newline strips following ASCII whitespace.
                while i < bytes.len() && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r') {
                    i += 1;
                }
            }
            b'x' if i + 2 < bytes.len() => {
                if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
                    && let Ok(val) = u8::from_str_radix(hex, 16)
                {
                    out.push(val as char);
                    i += 3;
                } else {
                    out.push('\\');
                    out.push('x');
                    i += 1;
                }
            }
            b'u' if allow_unicode && i + 1 < bytes.len() && bytes[i + 1] == b'{' => {
                if let Some(rel_end) = bytes[i + 2..].iter().position(|&b| b == b'}') {
                    let inner = &raw[i + 2..i + 2 + rel_end];
                    let digits: String = inner.chars().filter(|&c| c != '_').collect();
                    if !digits.is_empty()
                        && digits.len() <= 6
                        && let Ok(val) = u32::from_str_radix(&digits, 16)
                        && let Some(ch) = char::from_u32(val)
                    {
                        out.push(ch);
                        i += 2 + rel_end + 1;
                        continue;
                    }
                }
                out.push('\\');
                out.push('u');
                i += 1;
            }
            _ => {
                out.push('\\');
                let ch = raw[i..].chars().next().expect("valid utf8 boundary");
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
    out
}

fn skip_quoted_string(bytes: &[u8], idx: &mut usize, line: &mut usize) -> usize {
    *idx += 1;
    let content_start = *idx;
    while *idx < bytes.len() {
        if bytes[*idx] == b'\n' {
            *line += 1;
        } else if bytes[*idx] == b'\\' {
            if *idx + 1 < bytes.len() && bytes[*idx + 1] == b'\n' {
                *line += 1;
            }
            *idx += 2;
            continue;
        } else if bytes[*idx] == b'"' {
            let content_end = *idx;
            *idx += 1;
            return content_end - content_start;
        }
        *idx += 1;
    }
    bytes.len().saturating_sub(content_start)
}

fn check_string_literal_for_ax_symbol(
    prefix: &str,
    content: &str,
    is_raw: bool,
    start_line: usize,
    results: &mut Vec<(usize, String)>,
) {
    let decoded;
    let text: &str = if is_raw {
        content
    } else {
        decoded = decode_rust_string_escapes(content, prefix != "b");
        decoded.as_str()
    };
    let candidate = text.trim_end_matches('\0');
    if is_raw_ax_ffi_symbol(candidate) {
        results.push((start_line, format!("{prefix}\"{candidate}\"")));
    }
}

fn try_scan_prefixed_string(
    bytes: &[u8],
    idx: &mut usize,
    line: &mut usize,
    results: &mut Vec<(usize, String)>,
) -> bool {
    let start_line = *line;
    let (prefix_tag, quote_offset) = match bytes[*idx] {
        b'c' if *idx + 1 < bytes.len() && bytes[*idx + 1] == b'"' => ("c", 1),
        b'b' if *idx + 1 < bytes.len() && bytes[*idx + 1] == b'"' => ("b", 1),
        b'c' if *idx + 1 < bytes.len() && bytes[*idx + 1] == b'r' => ("c", 1),
        b'b' if *idx + 1 < bytes.len() && bytes[*idx + 1] == b'r' => ("b", 1),
        b'r' | b'"' => ("", 0),
        _ => return false,
    };

    if bytes[*idx + quote_offset] == b'"' {
        *idx += quote_offset;
        let content_start = *idx + 1;
        let len = skip_quoted_string(bytes, idx, line);
        let literal = String::from_utf8_lossy(&bytes[content_start..content_start + len]);
        check_string_literal_for_ax_symbol(
            prefix_tag,
            literal.as_ref(),
            false,
            start_line,
            results,
        );
        return true;
    }

    if bytes[*idx + quote_offset] == b'r' {
        let raw_start = *idx + quote_offset;
        let mut probe = raw_start;
        let mut probe_line = *line;
        if try_skip_raw_string(bytes, &mut probe, &mut probe_line) {
            let raw = String::from_utf8_lossy(&bytes[raw_start..probe]);
            if let Some(first_quote) = raw.find('"')
                && let Some(last_quote) = raw.rfind('"')
                && first_quote < last_quote
            {
                let literal = &raw[first_quote + 1..last_quote];
                check_string_literal_for_ax_symbol(prefix_tag, literal, true, start_line, results);
            }
            *idx = probe;
            *line = probe_line;
            return true;
        }
    }
    false
}

/// Scans Rust source outside comments, collecting every raw `AXUIElement*` /
/// `_AXUIElement*` / `AXObserver*` / `_AXObserver*` FFI identifier as well as
/// exact-symbol string, raw-string, byte-string, and C-string literals (catching
/// `#[link_name = "..."]` aliases and `dlsym` lookups) as `(1-based line, token)`.
fn find_raw_ax_ffi_references(text: &str) -> Vec<(usize, String)> {
    let mut results = Vec::new();
    let bytes = text.as_bytes();
    let mut idx = 0;
    let mut line = 1usize;

    while idx < bytes.len() {
        if bytes[idx] == b'\n' {
            line += 1;
            idx += 1;
            continue;
        }
        if bytes[idx] == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'/' {
            while idx < bytes.len() && bytes[idx] != b'\n' {
                idx += 1;
            }
            continue;
        }
        if bytes[idx] == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'*' {
            skip_block_comment(bytes, &mut idx, &mut line);
            continue;
        }
        if try_scan_prefixed_string(bytes, &mut idx, &mut line, &mut results) {
            continue;
        }
        if bytes[idx] == b'\'' {
            if idx + 3 < bytes.len() && bytes[idx + 1] == b'\\' && bytes[idx + 3] == b'\'' {
                idx += 4;
                continue;
            }
            if idx + 2 < bytes.len() && bytes[idx + 1] != b'\'' && bytes[idx + 2] == b'\'' {
                idx += 3;
                continue;
            }
        }
        if bytes[idx].is_ascii_alphabetic() || bytes[idx] == b'_' {
            let start = idx;
            idx += 1;
            while idx < bytes.len() && (bytes[idx].is_ascii_alphanumeric() || bytes[idx] == b'_') {
                idx += 1;
            }
            let ident = String::from_utf8_lossy(&bytes[start..idx]);
            if is_raw_ax_ffi_symbol(ident.as_ref()) {
                results.push((line, ident.into_owned()));
            }
            continue;
        }
        idx += 1;
    }
    results
}

#[test]
fn find_raw_ax_ffi_references_detects_bypasses_and_ignores_types_comments_and_strings() {
    let sample = r##"
use accessibility_sys::{AXObserverRef, AXUIElementRef, kAXUIElementDestroyedNotification};
// AXUIElementCopyAttributeValue in a line comment
/* _AXUIElementGetWindow and AXObserverCreate in a block comment */
const MSG: &str = "AXUIElementCreateApplication returned null";
const RAW_WITH_BACKSLASH_ZERO: &str = r#"AXObserverCreate\0"#;
const RAW_BYTES_WITH_BACKSLASH_ZERO: &[u8] = br#"AXUIElementCopyAttributeValue\0"#;
type Callback = AXObserverCallback;
unsafe extern "C" {
    fn _AXUIElementGetWindow(element: AXUIElementRef, wid: &mut i32) -> i32;
    pub fn AXObserverCreate(pid: i32) -> i32;
    #[link_name = "AXUIElementPerformAction"]
    fn aliased_perform(e: AXUIElementRef) -> i32;
    #[link_name = r#"_AXUIElementGetWindow"#]
    fn raw_aliased_wid(e: AXUIElementRef) -> i32;
    #[link_name = "\x41XObserverCreate"]
    fn hex_escaped_observer(pid: i32) -> i32;
    #[link_name = "\u{41}XUIElementPerformAction"]
    fn unicode_escaped_perform(e: AXUIElementRef) -> i32;
}
fn bypass(e: AXUIElementRef) {
    let _ = accessibility_sys::AXUIElementCopyAttributeValue(e);
    let _ = AXObserverAddNotification(e);
    let _ = c"AXUIElementSetAttributeValue";
    let _ = cr#"_AXUIElementCreateWithRemoteToken"#;
    let _ = c"\x41XUIElementSetAttributeValue";
    let _ = b"AXUIElementCopyAttributeValue\0";
    let _ = b"AXObserverCreate\x00";
    let _ = b"\x41XObserverAddNotification\0";
    let _ = br#"AXObserverAddNotification"#;
    let _ = "AX\
    ObserverCreate\0";
}
"##;
    let found = find_raw_ax_ffi_references(sample);
    assert_eq!(
        found,
        vec![
            (10, "_AXUIElementGetWindow".to_owned()),
            (11, "AXObserverCreate".to_owned()),
            (12, "\"AXUIElementPerformAction\"".to_owned()),
            (14, "\"_AXUIElementGetWindow\"".to_owned()),
            (16, "\"AXObserverCreate\"".to_owned()),
            (18, "\"AXUIElementPerformAction\"".to_owned()),
            (22, "AXUIElementCopyAttributeValue".to_owned()),
            (23, "AXObserverAddNotification".to_owned()),
            (24, "c\"AXUIElementSetAttributeValue\"".to_owned()),
            (25, "c\"_AXUIElementCreateWithRemoteToken\"".to_owned()),
            (26, "c\"AXUIElementSetAttributeValue\"".to_owned()),
            (27, "b\"AXUIElementCopyAttributeValue\"".to_owned()),
            (28, "b\"AXObserverCreate\"".to_owned()),
            (29, "b\"AXObserverAddNotification\"".to_owned()),
            (30, "b\"AXObserverAddNotification\"".to_owned()),
            (31, "\"AXObserverCreate\"".to_owned()),
        ]
    );
    let raw_nul_byte_sample = "let _ = br#\"AXObserverCreate\0\"#;\n";
    assert_eq!(
        find_raw_ax_ffi_references(raw_nul_byte_sample),
        vec![(1, "b\"AXObserverCreate\"".to_owned())]
    );
}

#[test]
fn raw_ax_ffi_is_confined_to_manager_ax_ffi() {
    const AX_FFI_PATH: &str = "crates/paneru-engine/src/manager/ax_ffi.rs";

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ax_ffi_abs = manifest_dir.join(AX_FFI_PATH);
    let ax_ffi_text = fs::read_to_string(&ax_ffi_abs)
        .expect("expected single AX FFI module at manager/ax_ffi.rs");

    assert!(
        ax_ffi_text.contains("extern \"C\""),
        "{AX_FFI_PATH} must own the private `extern \"C\"` AX bindings"
    );
    assert!(
        ax_ffi_text.contains("note_ax_error"),
        "{AX_FFI_PATH} must latch kAXErrorAPIDisabled via note_ax_error"
    );
    let ax_ffi_symbols = find_raw_ax_ffi_references(&ax_ffi_text);
    assert!(
        ax_ffi_symbols
            .iter()
            .any(|(_, sym)| sym.starts_with("AXUIElement") || sym.starts_with("_AXUIElement"))
            && ax_ffi_symbols
                .iter()
                .any(|(_, sym)| sym.starts_with("AXObserver")),
        "{AX_FFI_PATH} must contain both AXUIElement* and AXObserver* FFI bindings"
    );

    if let Some((_, extern_rest)) = ax_ffi_text.split_once("extern \"C\"")
        && let Some((_, block_rest)) = extern_rest.split_once('{')
        && let Some((block_body, _)) = block_rest.split_once('}')
    {
        for (offset, line) in block_body.lines().enumerate() {
            let code = strip_line_comment(line);
            assert!(
                !code
                    .split_whitespace()
                    .any(|tok| tok == "pub" || tok.starts_with("pub(")),
                "{AX_FFI_PATH}: `extern \"C\"` block line {} must not expose raw AX FFI symbols as `pub`",
                offset + 1
            );
        }
    }

    for (index, line) in ax_ffi_text.lines().enumerate() {
        let code = strip_line_comment(line).trim();
        if code.starts_with("pub")
            && let Some(fn_rest) = code.split("fn ").nth(1)
            && let Some(name) = fn_rest
                .split(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '_'))
                .next()
            && is_raw_ax_ffi_symbol(name)
        {
            panic!(
                "{AX_FFI_PATH}:{}: raw AX FFI symbol `{name}` must remain private",
                index + 1
            );
        }
    }

    let mut files = Vec::new();
    for dir in ["src", "crates"] {
        collect_rs_files(&manifest_dir.join(dir), &mut files);
    }
    files.sort();
    assert!(!files.is_empty(), "expected workspace Rust sources");

    let mut violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(manifest_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        if rel == AX_FFI_PATH {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read workspace source file");
        for (line, token) in find_raw_ax_ffi_references(&text) {
            violations.push(format!(
                "{rel}:{line}: forbidden raw AX FFI reference `{token}`; route through `{AX_FFI_PATH}` so kAXErrorAPIDisabled is unconditionally latched"
            ));
        }
    }

    assert!(
        violations.is_empty(),
        "Raw AX FFI boundary violations:\n{}",
        violations.join("\n")
    );
}
