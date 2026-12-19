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
