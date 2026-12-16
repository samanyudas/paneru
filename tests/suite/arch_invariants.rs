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

/// Returns only the production portion of a source file before an inline `#[cfg(test)] mod`.
fn production_prefix(text: &str) -> &str {
    let lines: Vec<&str> = text.lines().collect();
    let mut offset = 0;
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = strip_line_comment(line).trim();
        if trimmed == "#[cfg(test)]"
            && let Some(next) = lines.get(idx + 1)
            && strip_line_comment(next).trim_start().starts_with("mod ")
        {
            return &text[..offset];
        }
        offset += line.len() + 1;
    }
    text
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

/// Collects every `#[allow(...)]` and `#![allow(...)]` attribute span (including
/// multi-line `rustfmt`-wrapped attributes) as `(1-based start line, kind, flattened body)`.
fn find_allow_attributes(text: &str) -> Vec<(usize, AllowKind, String)> {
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
        if bytes[idx] == b'r' && try_skip_raw_string(bytes, &mut idx, &mut line) {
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
        if bytes[idx] == b'"' {
            idx += 1;
            while idx < bytes.len() {
                if bytes[idx] == b'\n' {
                    line += 1;
                } else if bytes[idx] == b'\\' {
                    idx += 2;
                    continue;
                } else if bytes[idx] == b'"' {
                    idx += 1;
                    break;
                }
                idx += 1;
            }
            continue;
        }
        let found_prefix = if bytes[idx..].starts_with(b"#[allow(") {
            Some((AllowKind::Outer, "#[allow(".len()))
        } else if bytes[idx..].starts_with(b"#![allow(") {
            Some((AllowKind::Inner, "#![allow(".len()))
        } else {
            None
        };
        if let Some((kind, prefix_len)) = found_prefix {
            let start_line = line;
            let body_start = idx + prefix_len;
            let mut cursor = body_start;
            let mut depth = 1usize;
            while cursor < bytes.len() && depth > 0 {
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
            "route Accessibility FFI through src/manager/ wrappers",
        ),
        (
            "skylight",
            "route SkyLight FFI through src/manager/ wrappers",
        ),
        (
            "AXUIElementCopyAttributeValue",
            "route Accessibility IPC through src/manager/ wrappers",
        ),
    ];

    let mut violations = Vec::new();
    for path in files {
        let rel = path.strip_prefix(manifest_dir).unwrap_or(&path);
        let text = fs::read_to_string(&path).expect("read ecs source file");
        let prod = production_prefix(&text);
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
        ("crates/paneru-engine/src/ecs/systems.rs", 6),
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
        let text = fs::read_to_string(&path).expect("read ecs source file");
        let prod = production_prefix(&text);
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
        ("crates/paneru-engine/src/ecs/systems.rs", 1),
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
        if rel.starts_with("crates/paneru-engine/src/test_support/")
            || rel == "crates/paneru-engine/src/test_support.rs"
        {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read src file");
        let prod = production_prefix(&text);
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
