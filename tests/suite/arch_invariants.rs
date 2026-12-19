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

fn is_tests_rs_cfg_test_gated_in_owner(owner_text: &str) -> bool {
    let prod = strip_cfg_test_items(owner_text);
    !has_out_of_line_mod_tests(&prod) && has_out_of_line_mod_tests(owner_text)
}

fn resolve_tests_rs_owner(manifest_dir: &Path, rel: &str) -> Option<PathBuf> {
    let path = manifest_dir.join(rel);
    let parent_dir = path.parent()?;
    let parent_file = parent_dir.with_extension("rs");
    if parent_file.exists() {
        return Some(parent_file);
    }
    let mod_file = parent_dir.join("mod.rs");
    if mod_file.exists() {
        return Some(mod_file);
    }
    None
}

fn is_test_only_source(manifest_dir: &Path, rel: &str) -> bool {
    if rel == "crates/paneru-engine/src/test_support.rs"
        || rel.starts_with("crates/paneru-engine/src/test_support/")
    {
        return true;
    }
    if Path::new(rel).file_name().and_then(|name| name.to_str()) == Some("tests.rs") {
        return resolve_tests_rs_owner(manifest_dir, rel)
            .and_then(|owner| fs::read_to_string(owner).ok())
            .is_some_and(|owner_text| is_tests_rs_cfg_test_gated_in_owner(&owner_text));
    }
    false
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

fn skip_trivia(bytes: &[u8], idx: &mut usize, line: &mut usize) {
    while *idx < bytes.len() {
        if bytes[*idx] == b'\n' {
            *line += 1;
            *idx += 1;
        } else if bytes[*idx].is_ascii_whitespace() {
            *idx += 1;
        } else if bytes[*idx] == b'/' && *idx + 1 < bytes.len() && bytes[*idx + 1] == b'/' {
            while *idx < bytes.len() && bytes[*idx] != b'\n' {
                *idx += 1;
            }
        } else if bytes[*idx] == b'/' && *idx + 1 < bytes.len() && bytes[*idx + 1] == b'*' {
            skip_block_comment(bytes, idx, line);
        } else {
            break;
        }
    }
}

fn scan_balanced(
    bytes: &[u8],
    idx: &mut usize,
    line: &mut usize,
    open: u8,
    close: u8,
) -> Option<(usize, usize)> {
    if *idx >= bytes.len() || bytes[*idx] != open {
        return None;
    }
    *idx += 1;
    let body_start = *idx;
    let mut depth = 1usize;
    while *idx < bytes.len() && depth > 0 {
        if skip_comment_or_literal(bytes, idx, line) {
            continue;
        }
        match bytes[*idx] {
            b'\n' => *line += 1,
            b if b == open => depth += 1,
            b if b == close => depth -= 1,
            _ => {}
        }
        *idx += 1;
    }
    if depth != 0 {
        return None;
    }
    Some((body_start, *idx - 1))
}

fn is_ident_start(byte: u8) -> bool {
    byte.is_ascii_alphabetic() || byte == b'_'
}

fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn read_ident(bytes: &[u8], idx: &mut usize) -> Option<String> {
    if *idx + 2 < bytes.len()
        && bytes[*idx] == b'r'
        && bytes[*idx + 1] == b'#'
        && is_ident_start(bytes[*idx + 2])
    {
        let start = *idx + 2;
        let mut end = start + 1;
        while end < bytes.len() && is_ident_continue(bytes[end]) {
            end += 1;
        }
        *idx = end;
        return Some(String::from_utf8_lossy(&bytes[start..end]).into_owned());
    }
    if *idx >= bytes.len() || !is_ident_start(bytes[*idx]) {
        return None;
    }
    let start = *idx;
    let mut end = start + 1;
    while end < bytes.len() && is_ident_continue(bytes[end]) {
        end += 1;
    }
    *idx = end;
    Some(String::from_utf8_lossy(&bytes[start..end]).into_owned())
}

fn read_path(bytes: &[u8], idx: &mut usize, line: &mut usize) -> Option<String> {
    let mut path = String::new();
    skip_trivia(bytes, idx, line);
    if *idx + 1 < bytes.len() && bytes[*idx] == b':' && bytes[*idx + 1] == b':' {
        path.push_str("::");
        *idx += 2;
        skip_trivia(bytes, idx, line);
    }
    let first = read_ident(bytes, idx)?;
    path.push_str(&first);
    loop {
        let saved_idx = *idx;
        let saved_line = *line;
        skip_trivia(bytes, idx, line);
        if *idx + 1 < bytes.len() && bytes[*idx] == b':' && bytes[*idx + 1] == b':' {
            *idx += 2;
            skip_trivia(bytes, idx, line);
            if let Some(seg) = read_ident(bytes, idx) {
                path.push_str("::");
                path.push_str(&seg);
                continue;
            }
        }
        *idx = saved_idx;
        *line = saved_line;
        break;
    }
    Some(path)
}

fn normalize_code_fragment(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut idx = 0usize;
    let mut line = 1usize;
    while idx < bytes.len() {
        skip_trivia(bytes, &mut idx, &mut line);
        if idx >= bytes.len() {
            break;
        }
        let before = idx;
        if skip_comment_or_literal(bytes, &mut idx, &mut line) {
            out.push_str(&text[before..idx]);
            continue;
        }
        let ch = text[idx..].chars().next().expect("valid UTF-8");
        out.push(ch);
        idx += ch.len_utf8();
    }
    out
}

fn split_top_level_comma(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut idx = 0usize;
    let mut line = 1usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;

    while idx < bytes.len() {
        if skip_comment_or_literal(bytes, &mut idx, &mut line) {
            continue;
        }
        match bytes[idx] {
            b'\n' => line += 1,
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b',' if paren == 0 && bracket == 0 && brace == 0 => {
                parts.push(&text[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
        idx += 1;
    }
    parts.push(&text[start..]);
    parts
}

fn extract_string_literal_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('"')
        && let Some(inner) = rest.strip_suffix('"')
    {
        return Some(decode_rust_string_escapes(inner, true));
    }
    if let Some(rest) = trimmed.strip_prefix('r') {
        let hashes = rest.bytes().take_while(|&b| b == b'#').count();
        let after_hashes = &rest[hashes..];
        let suffix = format!("\"{}", "#".repeat(hashes));
        if let Some(inner) = after_hashes
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix(&suffix))
        {
            return Some(inner.to_owned());
        }
    }
    None
}

fn meta_has_path_to_tests_rs(meta: &str) -> bool {
    let bytes = meta.as_bytes();
    let mut idx = 0usize;
    let mut line = 1usize;
    let Some(path) = read_path(bytes, &mut idx, &mut line) else {
        return false;
    };
    skip_trivia(bytes, &mut idx, &mut line);
    if path_matches_attr(&path, "path") && idx < bytes.len() && bytes[idx] == b'=' {
        idx += 1;
        skip_trivia(bytes, &mut idx, &mut line);
        let value = normalize_code_fragment(&meta[idx..]);
        if let Some(unquoted) = extract_string_literal_value(&value)
            && (unquoted == "tests.rs" || unquoted.ends_with("/tests.rs"))
        {
            return true;
        }
    } else if path_matches_attr(&path, "cfg_attr")
        && let Some((args_start, args_end)) = scan_balanced(bytes, &mut idx, &mut line, b'(', b')')
    {
        let parts = split_top_level_comma(&meta[args_start..args_end]);
        if parts.len() >= 2
            && parts[1..]
                .iter()
                .any(|nested| meta_has_path_to_tests_rs(nested))
        {
            return true;
        }
    }
    false
}

/// Strips comments while preserving literals, then collapses whitespace for
/// compact diagnostic strings without letting `//` comments swallow later lines.
fn flatten_display_body(args: &str) -> String {
    let bytes = args.as_bytes();
    let mut stripped = String::with_capacity(args.len());
    let mut idx = 0usize;
    let mut line = 1usize;
    while idx < bytes.len() {
        if bytes[idx] == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'/' {
            while idx < bytes.len() && bytes[idx] != b'\n' {
                idx += 1;
            }
            stripped.push(' ');
            continue;
        }
        if bytes[idx] == b'/' && idx + 1 < bytes.len() && bytes[idx + 1] == b'*' {
            skip_block_comment(bytes, &mut idx, &mut line);
            stripped.push(' ');
            continue;
        }
        let before = idx;
        if skip_comment_or_literal(bytes, &mut idx, &mut line) {
            stripped.push_str(&args[before..idx]);
            continue;
        }
        if bytes[idx] == b'\n' {
            line += 1;
        }
        let ch = args[idx..].chars().next().expect("valid UTF-8");
        stripped.push(ch);
        idx += ch.len_utf8();
    }
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Returns `true` if `text` contains an out-of-line `mod tests;` declaration
/// (with any visibility modifier, whitespace, or comments) or a
/// `#[path = "...tests.rs"]` attribute (including inside `cfg_attr(...)`).
fn has_out_of_line_mod_tests(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut idx = 0usize;
    let mut line = 1usize;
    let mut prev2 = String::new();
    let mut prev1 = String::new();

    while idx < bytes.len() {
        skip_trivia(bytes, &mut idx, &mut line);
        if idx >= bytes.len() {
            break;
        }
        if bytes[idx] == b'#' {
            let mut probe = idx + 1;
            let mut probe_line = line;
            skip_trivia(bytes, &mut probe, &mut probe_line);
            if probe < bytes.len() && bytes[probe] == b'!' {
                probe += 1;
                skip_trivia(bytes, &mut probe, &mut probe_line);
            }
            if probe < bytes.len()
                && bytes[probe] == b'['
                && let Some((meta_start, meta_end)) =
                    scan_balanced(bytes, &mut probe, &mut probe_line, b'[', b']')
            {
                if meta_has_path_to_tests_rs(&text[meta_start..meta_end]) {
                    return true;
                }
                idx = probe;
                line = probe_line;
                continue;
            }
        }
        if skip_comment_or_literal(bytes, &mut idx, &mut line) {
            prev2 = std::mem::take(&mut prev1);
            prev1.clear();
            continue;
        }
        if let Some(ident) = read_ident(bytes, &mut idx) {
            prev2 = std::mem::replace(&mut prev1, ident);
            continue;
        }
        let ch = text[idx..].chars().next().expect("valid UTF-8");
        idx += ch.len_utf8();
        if ch == ';' && prev2 == "mod" && prev1 == "tests" {
            return true;
        }
        prev2 = std::mem::take(&mut prev1);
        prev1.clear();
    }
    false
}

/// Scans an outer attribute `#[...]` starting at `*idx`, returning its normalized
/// inner text (comments and whitespace stripped outside literals) and advancing
/// `*idx` past the closing `]`.
fn try_parse_outer_attribute(bytes: &[u8], idx: &mut usize, line: &mut usize) -> Option<String> {
    if *idx >= bytes.len() || bytes[*idx] != b'#' {
        return None;
    }
    let mut probe = *idx + 1;
    let mut probe_line = *line;
    skip_trivia(bytes, &mut probe, &mut probe_line);
    if probe >= bytes.len() || bytes[probe] != b'[' {
        return None;
    }
    let (body_start, body_end) = scan_balanced(bytes, &mut probe, &mut probe_line, b'[', b']')?;
    *idx = probe;
    *line = probe_line;
    let raw = String::from_utf8_lossy(&bytes[body_start..body_end]);
    Some(normalize_code_fragment(&raw))
}

fn read_plain_keyword<'a>(bytes: &'a [u8], idx: &mut usize) -> Option<&'a str> {
    if *idx >= bytes.len() || !is_ident_start(bytes[*idx]) {
        return None;
    }
    if *idx + 2 < bytes.len()
        && bytes[*idx] == b'r'
        && bytes[*idx + 1] == b'#'
        && is_ident_start(bytes[*idx + 2])
    {
        return None;
    }
    let start = *idx;
    let mut end = start + 1;
    while end < bytes.len() && is_ident_continue(bytes[end]) {
        end += 1;
    }
    *idx = end;
    std::str::from_utf8(&bytes[start..end]).ok()
}

/// Returns `true` when the tokens starting at `start` introduce a Rust item
/// (which may contain commas in generics or `where` clauses before its `;` or
/// `{ ... }` body), and `false` for non-item targets such as enum variants,
/// struct fields, match arms, statements, or expression arguments.
fn starts_with_item_keyword(bytes: &[u8], start: usize) -> bool {
    let mut pos = start;
    let mut dummy_line = 1usize;
    skip_trivia(bytes, &mut pos, &mut dummy_line);
    let Some(mut kw) = read_plain_keyword(bytes, &mut pos) else {
        return false;
    };
    if kw == "pub" {
        skip_trivia(bytes, &mut pos, &mut dummy_line);
        if pos < bytes.len() && bytes[pos] == b'(' {
            let _ = scan_balanced(bytes, &mut pos, &mut dummy_line, b'(', b')');
            skip_trivia(bytes, &mut pos, &mut dummy_line);
        }
        let Some(next) = read_plain_keyword(bytes, &mut pos) else {
            return false;
        };
        kw = next;
    }
    while matches!(kw, "default" | "async" | "unsafe") {
        skip_trivia(bytes, &mut pos, &mut dummy_line);
        let Some(next) = read_plain_keyword(bytes, &mut pos) else {
            return false;
        };
        kw = next;
    }
    if kw == "extern" {
        skip_trivia(bytes, &mut pos, &mut dummy_line);
        if pos < bytes.len() && bytes[pos] == b'"' {
            let _ = skip_quoted_string(bytes, &mut pos, &mut dummy_line);
            skip_trivia(bytes, &mut pos, &mut dummy_line);
        }
        if pos < bytes.len() && bytes[pos] == b'{' {
            return true;
        }
        let Some(next) = read_plain_keyword(bytes, &mut pos) else {
            return false;
        };
        if next == "crate" {
            return true;
        }
        kw = next;
    }
    match kw {
        "fn" => {
            skip_trivia(bytes, &mut pos, &mut dummy_line);
            pos < bytes.len() && bytes[pos] != b'('
        }
        "union" => {
            skip_trivia(bytes, &mut pos, &mut dummy_line);
            read_ident(bytes, &mut pos).is_some()
        }
        "struct" | "enum" | "trait" | "impl" | "mod" | "type" | "static" | "const" | "use"
        | "macro_rules" => true,
        _ => false,
    }
}

/// If `*idx` points at the opening `<` of a balanced generic argument list
/// (such as `HashMap<String, i32>` in a struct field), advances `*idx` past
/// the matching `>` and returns `true`; otherwise leaves `*idx` unchanged
/// (for comparison or shift operators like `a < b` or `1 << 3`).
fn try_skip_balanced_angles(bytes: &[u8], idx: &mut usize, line: &mut usize) -> bool {
    if *idx >= bytes.len() || bytes[*idx] != b'<' {
        return false;
    }
    if (*idx > 0 && bytes[*idx - 1] == b'<')
        || (*idx + 1 < bytes.len() && matches!(bytes[*idx + 1], b'=' | b'<'))
    {
        return false;
    }
    let mut probe = *idx + 1;
    let mut probe_line = *line;
    let mut angle_depth = 1usize;
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;

    while probe < bytes.len() && angle_depth > 0 {
        if skip_comment_or_literal(bytes, &mut probe, &mut probe_line) {
            continue;
        }
        match bytes[probe] {
            b'\n' => {
                probe_line += 1;
                probe += 1;
            }
            b'(' => {
                paren_depth += 1;
                probe += 1;
            }
            b')' => {
                if paren_depth == 0 {
                    return false;
                }
                paren_depth -= 1;
                probe += 1;
            }
            b'[' => {
                bracket_depth += 1;
                probe += 1;
            }
            b']' => {
                if bracket_depth == 0 {
                    return false;
                }
                bracket_depth -= 1;
                probe += 1;
            }
            b';' | b'{' | b'}' | b'#' if paren_depth == 0 && bracket_depth == 0 => return false,
            b'=' if paren_depth == 0
                && bracket_depth == 0
                && probe + 1 < bytes.len()
                && bytes[probe + 1] == b'>' =>
            {
                return false;
            }
            b'-' if probe + 1 < bytes.len() && bytes[probe + 1] == b'>' => {
                probe += 2;
            }
            b'<' if paren_depth == 0 && bracket_depth == 0 => {
                angle_depth += 1;
                probe += 1;
            }
            b'>' if paren_depth == 0 && bracket_depth == 0 => {
                angle_depth -= 1;
                probe += 1;
            }
            b if paren_depth == 0 && bracket_depth == 0 && is_ident_start(b) => {
                if let Some(kw) = read_plain_keyword(bytes, &mut probe) {
                    if matches!(
                        kw,
                        "if" | "else" | "let" | "match" | "return" | "for" | "while" | "loop"
                    ) {
                        return false;
                    }
                } else {
                    probe += 1;
                }
            }
            _ => probe += 1,
        }
    }
    if angle_depth == 0 {
        *idx = probe;
        *line = probe_line;
        true
    } else {
        false
    }
}

fn skip_item_after_attributes(bytes: &[u8], idx: &mut usize, line: &mut usize) {
    let is_item = starts_with_item_keyword(bytes, *idx);
    let mut paren_depth = 0usize;
    let mut bracket_depth = 0usize;
    while *idx < bytes.len() {
        if skip_comment_or_literal(bytes, idx, line) {
            continue;
        }
        if !is_item
            && paren_depth == 0
            && bracket_depth == 0
            && bytes[*idx] == b'<'
            && try_skip_balanced_angles(bytes, idx, line)
        {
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
                if paren_depth == 0 {
                    return;
                }
                paren_depth -= 1;
                *idx += 1;
            }
            b'[' => {
                bracket_depth += 1;
                *idx += 1;
            }
            b']' => {
                if bracket_depth == 0 {
                    return;
                }
                bracket_depth -= 1;
                *idx += 1;
            }
            b'}' if paren_depth == 0 && bracket_depth == 0 => {
                return;
            }
            b',' if !is_item && paren_depth == 0 && bracket_depth == 0 => {
                *idx += 1;
                return;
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
                if !is_item {
                    let mut after = *idx;
                    let mut after_line = *line;
                    skip_trivia(bytes, &mut after, &mut after_line);
                    if after < bytes.len() && bytes[after] == b',' {
                        *idx = after + 1;
                        *line = after_line;
                    }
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
        if bytes[idx] == b'#' {
            let group_start = *attr_group_start.get_or_insert(idx);
            if let Some(attr) = try_parse_outer_attribute(bytes, &mut idx, &mut line) {
                if attr == "cfg(test)" {
                    loop {
                        skip_trivia(bytes, &mut idx, &mut line);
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct LintAttr {
    line: usize,
    kind: AllowKind,
    body: String,
    lints: Vec<String>,
    cfg_condition: Option<String>,
}

fn path_matches_attr(path: &str, name: &str) -> bool {
    path == name || path.ends_with(&format!("::{name}"))
}

fn collect_lint_attrs_from_meta(
    meta: &str,
    start_line: usize,
    kind: AllowKind,
    target_attr: &str,
    cfg_condition: Option<&str>,
    out: &mut Vec<LintAttr>,
) {
    let bytes = meta.as_bytes();
    let mut idx = 0usize;
    let mut line = start_line;
    let Some(path) = read_path(bytes, &mut idx, &mut line) else {
        return;
    };
    skip_trivia(bytes, &mut idx, &mut line);
    let Some((args_start, args_end)) = scan_balanced(bytes, &mut idx, &mut line, b'(', b')') else {
        return;
    };
    let args = &meta[args_start..args_end];
    if path_matches_attr(&path, target_attr) {
        // Extract lints from raw args (preserving newlines for `//` comments)
        // and strip comments before flattening the diagnostic body.
        let lints = extract_lint_names(args);
        let body = flatten_display_body(args);
        out.push(LintAttr {
            line: start_line,
            kind,
            body,
            lints,
            cfg_condition: cfg_condition.map(str::to_owned),
        });
    } else if path_matches_attr(&path, "cfg_attr") {
        let parts = split_top_level_comma(args);
        if parts.len() >= 2 {
            let pred = normalize_code_fragment(parts[0]);
            let combined = match cfg_condition {
                Some(outer) => format!("{outer} && {pred}"),
                None => pred,
            };
            for nested in &parts[1..] {
                if !nested.trim().is_empty() {
                    collect_lint_attrs_from_meta(
                        nested,
                        start_line,
                        kind,
                        target_attr,
                        Some(&combined),
                        out,
                    );
                }
            }
        }
    }
}

/// Collects every `#[<attr_name>(...)]` and `#![<attr_name>(...)]` attribute
/// span (including whitespace/comments between attribute tokens, multi-line
/// attributes, and nested `cfg_attr(...)` wrappers).
fn find_lint_attributes(text: &str, attr_name: &str) -> Vec<LintAttr> {
    let mut results = Vec::new();
    let bytes = text.as_bytes();
    let mut idx = 0usize;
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
        if bytes[idx] == b'#' {
            let start_line = line;
            let mut probe = idx + 1;
            let mut probe_line = line;
            skip_trivia(bytes, &mut probe, &mut probe_line);
            let kind = if probe < bytes.len() && bytes[probe] == b'!' {
                probe += 1;
                skip_trivia(bytes, &mut probe, &mut probe_line);
                AllowKind::Inner
            } else {
                AllowKind::Outer
            };
            if probe < bytes.len()
                && bytes[probe] == b'['
                && let Some((meta_start, meta_end)) =
                    scan_balanced(bytes, &mut probe, &mut probe_line, b'[', b']')
            {
                collect_lint_attrs_from_meta(
                    &text[meta_start..meta_end],
                    start_line,
                    kind,
                    attr_name,
                    None,
                    &mut results,
                );
                idx = probe;
                line = probe_line;
                continue;
            }
        }
        idx += 1;
    }
    results
}

/// Collects every `#[allow(...)]` and `#![allow(...)]` attribute span (including
/// `cfg_attr`-wrapped and comment/whitespace-separated forms).
fn find_allow_attributes(text: &str) -> Vec<LintAttr> {
    find_lint_attributes(text, "allow")
}

/// Extracts normalized individual lint names from an `allow(...)` or
/// `expect(...)` body, stripping comments, whitespace inside paths, and
/// `reason = "..."` key-value arguments.
fn extract_lint_names(body: &str) -> Vec<String> {
    let mut lints = Vec::new();
    for part in split_top_level_comma(body) {
        let norm = normalize_code_fragment(part);
        if norm.is_empty() || norm.contains('=') {
            continue;
        }
        lints.push(norm);
    }
    lints
}

/// Validates production `#[allow(...)]` / `#![allow(...)]` attributes (including
/// `cfg_attr`-wrapped allows) in a single source file after stripping
/// `#[cfg(test)]` items. Returns `(violations, deprecated_count, conditional_counts)`.
fn check_production_allows(
    rel: &str,
    text: &str,
    inner_allowlist: &BTreeMap<&str, &[&str]>,
    deprecated_allowlist: &BTreeMap<&str, usize>,
    conditional_allowlist: &BTreeMap<(&str, &str), (&[&str], usize)>,
) -> (Vec<String>, usize, BTreeMap<String, usize>) {
    let prod = strip_cfg_test_items(text);
    let mut violations = Vec::new();
    let mut deprecated_count = 0usize;
    let mut conditional_counts: BTreeMap<String, usize> = BTreeMap::new();

    for attr in find_allow_attributes(&prod) {
        let lints = &attr.lints;
        match attr.kind {
            AllowKind::Inner => {
                let allowed = if attr.cfg_condition.is_none() && !lints.is_empty() {
                    inner_allowlist.get(rel).is_some_and(|allowed_lints| {
                        lints
                            .iter()
                            .all(|lint| allowed_lints.contains(&lint.as_str()))
                    })
                } else {
                    false
                };
                if !allowed {
                    let cond_note = attr
                        .cfg_condition
                        .as_deref()
                        .map_or(String::new(), |c| format!(" under cfg_attr({c})"));
                    violations.push(format!(
                        "{rel}:{}: disallowed production inner `#![allow({})]`{cond_note}",
                        attr.line, attr.body
                    ));
                }
            }
            AllowKind::Outer => match attr.cfg_condition.as_deref() {
                None => {
                    let is_allowed_deprecated = deprecated_allowlist.contains_key(rel)
                        && !lints.is_empty()
                        && lints.iter().all(|lint| lint == "deprecated");
                    if is_allowed_deprecated {
                        deprecated_count += 1;
                    } else {
                        violations.push(format!(
                            "{rel}:{}: disallowed production `#[allow({})]` (only allowlisted macOS SDK `#[allow(deprecated)]` sites are permitted)",
                            attr.line, attr.body
                        ));
                    }
                }
                Some(cond) => {
                    let is_allowed_conditional = conditional_allowlist
                        .get(&(rel, cond))
                        .is_some_and(|(allowed_lints, _)| {
                            !lints.is_empty()
                                && lints
                                    .iter()
                                    .all(|lint| allowed_lints.contains(&lint.as_str()))
                        });
                    if is_allowed_conditional {
                        *conditional_counts.entry(cond.to_owned()).or_insert(0) += 1;
                    } else {
                        violations.push(format!(
                            "{rel}:{}: disallowed production `#[cfg_attr({cond}, allow({}))]`",
                            attr.line, attr.body
                        ));
                    }
                }
            },
        }
    }
    (violations, deprecated_count, conditional_counts)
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
            LintAttr {
                line: 2,
                kind: AllowKind::Inner,
                body: "clippy::too_many_arguments".to_owned(),
                lints: vec!["clippy::too_many_arguments".to_owned()],
                cfg_condition: None,
            },
            LintAttr {
                line: 8,
                kind: AllowKind::Inner,
                body: "clippy::needless_pass_by_value, reason = \"inner multiline\",".to_owned(),
                lints: vec!["clippy::needless_pass_by_value".to_owned()],
                cfg_condition: None,
            },
            LintAttr {
                line: 12,
                kind: AllowKind::Outer,
                body: "clippy::single_line".to_owned(),
                lints: vec!["clippy::single_line".to_owned()],
                cfg_condition: None,
            },
            LintAttr {
                line: 14,
                kind: AllowKind::Outer,
                body: "clippy::multi_line, reason = \"still disallowed\",".to_owned(),
                lints: vec!["clippy::multi_line".to_owned()],
                cfg_condition: None,
            },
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
        if is_test_only_source(manifest_dir, &rel_str) {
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
        if is_test_only_source(manifest_dir, &rel) {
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
        for attr in find_allow_attributes(&text) {
            if !attr.lints.iter().any(|lint| lint.starts_with("clippy::")) {
                continue;
            }
            match attr.kind {
                AllowKind::Outer => {
                    violations.push(format!(
                        "{rel_str}:{}: use `#[expect(clippy::..., reason = \"...\")]` instead of `#[allow({})]`",
                        attr.line, attr.body
                    ));
                }
                AllowKind::Inner if !inner_allowlist.contains(&rel_str.as_ref()) => {
                    violations.push(format!(
                        "{rel_str}:{}: unallowlisted inner `#![allow({})]` (use `#[expect(clippy::..., reason = \"...\")]` on the specific item instead)",
                        attr.line, attr.body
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
        vec![LintAttr {
            line: 11,
            kind: AllowKind::Outer,
            body: "dead_code".to_owned(),
            lints: vec!["dead_code".to_owned()],
            cfg_condition: None,
        }]
    );
    assert_eq!(
        find_lint_attributes(&stripped, "expect"),
        vec![LintAttr {
            line: 20,
            kind: AllowKind::Outer,
            body: "clippy::too_many_lines, reason = \"still visible\"".to_owned(),
            lints: vec!["clippy::too_many_lines".to_owned()],
            cfg_condition: None,
        }]
    );
}

#[test]
fn strip_cfg_test_items_stops_at_enum_variants_struct_fields_and_scope_bounds() {
    let sample = r"
enum Source {
    File(String),
    #[cfg(test)]
    Inline(String),
    #[allow(dead_code)]
    SiblingVariant,
}
#[allow(dead_code)]
enum AfterVariant {
    A,
}
struct ConfigRow {
    #[cfg(test)]
    pub test_map: std::collections::HashMap<String, i32>,
    #[allow(dead_code)]
    sibling_field: i32,
    #[cfg(test)]
    last_field_without_comma: usize
}
#[allow(dead_code)]
struct AfterField;
#[cfg(test)]
fn generic_test_helper<A, B>(_a: A, _b: B)
where
    A: Clone,
    B: Copy,
{
    #[allow(dead_code)]
    let _ = 1;
}
#[allow(dead_code)]
fn after_generic_item() {}
fn match_arms(v: i32) {
    match v {
        #[cfg(test)]
        x if x < 0 => {
            #[allow(dead_code)]
            let _ = x;
        }
        #[allow(dead_code)]
        _ => {}
    }
    match v {
        #[cfg(test)]
        crate::Probe => 1,
        #[allow(dead_code)]
        _ => 2,
    }
}
struct FieldEdgeCases {
    #[cfg(test)]
    union: u8,
    #[allow(dead_code)]
    after_union: u8,
}
struct TupleFnField(
    #[cfg(test)] fn(u8) -> u8,
    #[allow(dead_code)] u8,
);
enum ShiftDiscriminants {
    #[cfg(test)]
    A = 1 << 3,
    #[allow(dead_code)]
    B = 64 >> 1,
}
";
    let stripped = strip_cfg_test_items(sample);
    assert_eq!(stripped.lines().count(), sample.lines().count());
    let allows = find_allow_attributes(&stripped);
    let lines: Vec<usize> = allows.iter().map(|attr| attr.line).collect();
    assert_eq!(
        lines,
        vec![6, 9, 16, 21, 32, 41, 47, 54, 59, 64],
        "cfg(test) variant/field/arm must not hide sibling or following production allows: {allows:?}"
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
        vec![LintAttr {
            line: 5,
            kind: AllowKind::Outer,
            body: "clippy::too_many_arguments, clippy::too_many_lines, reason = \"contains (parens) and commas, here\""
                .to_owned(),
            lints: vec![
                "clippy::too_many_arguments".to_owned(),
                "clippy::too_many_lines".to_owned(),
            ],
            cfg_condition: None,
        }]
    );
    assert_eq!(
        found[0].lints,
        vec![
            "clippy::too_many_arguments".to_owned(),
            "clippy::too_many_lines".to_owned(),
        ]
    );
}

#[test]
fn find_lint_attributes_handles_cfg_attr_comments_and_whitespace() {
    let sample = r#"
# /* inner */ ! /* c */ [ /* c */ allow /* c */ ( clippy :: needless_pass_by_value , warnings ) ]
#[ cfg_attr ( not ( feature = "lua" ) , allow ( /* c */ dead_code ) ) ]
#[cfg_attr(feature = "a", derive(Debug), cfg_attr(feature = "b", expect(
    // line comment must not hide the tracked lint on the next line
    clippy :: too_many_lines
)))]
fn f() {}
"#;
    let allows = find_allow_attributes(sample);
    assert_eq!(
        allows.len(),
        2,
        "expected inner + cfg_attr allow: {allows:?}"
    );
    assert_eq!(allows[0].kind, AllowKind::Inner);
    assert_eq!(
        allows[0].lints,
        vec![
            "clippy::needless_pass_by_value".to_owned(),
            "warnings".to_owned(),
        ]
    );
    assert_eq!(allows[1].kind, AllowKind::Outer);
    assert_eq!(
        allows[1].cfg_condition.as_deref(),
        Some("not(feature=\"lua\")")
    );
    assert_eq!(allows[1].lints, vec!["dead_code".to_owned()]);

    let expects = find_lint_attributes(sample, "expect");
    assert_eq!(
        expects.len(),
        1,
        "expected nested cfg_attr expect: {expects:?}"
    );
    assert_eq!(
        expects[0].cfg_condition.as_deref(),
        Some("feature=\"a\" && feature=\"b\"")
    );
    assert_eq!(expects[0].lints, vec!["clippy::too_many_lines".to_owned()]);
}

#[test]
fn production_allow_scanner_bans_dead_code_unused_cfg_attr_and_extra_root_lints() {
    let inner_allowlist: BTreeMap<&str, &[&str]> = BTreeMap::from([(
        "crates/paneru-engine/src/lib.rs",
        &["clippy::needless_pass_by_value"][..],
    )]);
    let deprecated_allowlist = BTreeMap::from([("crates/paneru-engine/src/manager.rs", 1)]);
    let conditional_allowlist: BTreeMap<(&str, &str), (&[&str], usize)> = BTreeMap::from([(
        (
            "crates/paneru-engine/src/events.rs",
            r#"not(feature="lua")"#,
        ),
        (&["dead_code"][..], 1),
    )]);

    let sample = r#"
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
#[cfg_attr(not(feature = "lua"), allow(dead_code))]
fn unallowlisted_cfg_dead() {}
"#;
    let (violations, deprecated_count, _) = check_production_allows(
        "crates/paneru-engine/src/manager.rs",
        sample,
        &inner_allowlist,
        &deprecated_allowlist,
        &conditional_allowlist,
    );
    assert_eq!(deprecated_count, 1);
    assert_eq!(
        violations.len(),
        3,
        "expected dead_code + unused_imports + unallowlisted cfg_attr violations: {violations:?}"
    );
    assert!(violations[0].contains(":9:") && violations[0].contains("dead_code"));
    assert!(violations[1].contains(":11:") && violations[1].contains("unused_imports"));
    assert!(violations[2].contains(":13:") && violations[2].contains("cfg_attr"));

    let (non_allowlisted, dep_count, _) = check_production_allows(
        "crates/paneru-engine/src/other.rs",
        "#[allow(deprecated)]\nfn unexpected_deprecated() {}\n",
        &inner_allowlist,
        &deprecated_allowlist,
        &conditional_allowlist,
    );
    assert_eq!(dep_count, 0);
    assert_eq!(non_allowlisted.len(), 1);

    // Adding `warnings` to an existing approved crate-root inner allow must fail,
    // including across a newline after a `//` line comment.
    let (broadened_root, _, _) = check_production_allows(
        "crates/paneru-engine/src/lib.rs",
        "#![allow(clippy::needless_pass_by_value, warnings)]\n",
        &inner_allowlist,
        &deprecated_allowlist,
        &conditional_allowlist,
    );
    assert_eq!(
        broadened_root.len(),
        1,
        "expected broadened crate-root inner allow to fail: {broadened_root:?}"
    );
    let (broadened_root_multiline, _, _) = check_production_allows(
        "crates/paneru-engine/src/lib.rs",
        "#![allow(\n    clippy::needless_pass_by_value,\n    // comment before sneaky lint\n    warnings\n)]\n",
        &inner_allowlist,
        &deprecated_allowlist,
        &conditional_allowlist,
    );
    assert_eq!(
        broadened_root_multiline.len(),
        1,
        "expected multiline commented crate-root inner allow with warnings to fail: {broadened_root_multiline:?}"
    );

    // Allowlisted conditional exception succeeds, while any extra lint fails.
    let (ok_cond, _, cond_counts) = check_production_allows(
        "crates/paneru-engine/src/events.rs",
        "#[cfg_attr(not(feature = \"lua\"), allow(dead_code))]\nfn lua_only() {}\n",
        &inner_allowlist,
        &deprecated_allowlist,
        &conditional_allowlist,
    );
    assert!(ok_cond.is_empty(), "unexpected violation: {ok_cond:?}");
    assert_eq!(cond_counts.get(r#"not(feature="lua")"#), Some(&1));
}

type InnerAllowlist = BTreeMap<&'static str, &'static [&'static str]>;
type DeprecatedAllowlist = BTreeMap<&'static str, usize>;
type ConditionalAllowlist =
    BTreeMap<(&'static str, &'static str), (&'static [&'static str], usize)>;

fn production_allowlists() -> (InnerAllowlist, DeprecatedAllowlist, ConditionalAllowlist) {
    // Per-root allowlist of individual inner `#![allow(...)]` lint names.
    let inner = BTreeMap::from([
        (
            "crates/paneru-engine/src/lib.rs",
            &[
                "clippy::needless_pass_by_value",
                "clippy::missing_errors_doc",
                "clippy::missing_panics_doc",
                "clippy::must_use_candidate",
                "clippy::return_self_not_must_use",
            ][..],
        ),
        (
            "crates/paneru-types/src/lib.rs",
            &["clippy::needless_pass_by_value"][..],
        ),
        ("src/lib.rs", &["clippy::needless_pass_by_value"][..]),
        ("src/main.rs", &["clippy::needless_pass_by_value"][..]),
    ]);
    // Only unavoidable macOS SDK `#[allow(deprecated)]` sites may use outer `#[allow(...)]`.
    let deprecated = BTreeMap::from([
        ("crates/paneru-engine/src/accessibility_prompt.rs", 1),
        ("crates/paneru-engine/src/manager.rs", 1),
    ]);
    // Conditional `#[cfg_attr(..., allow(...))]` sites for optional `lua` feature builds.
    let conditional = BTreeMap::from([
        (
            (
                "crates/paneru-engine/src/events.rs",
                r#"not(feature="lua")"#,
            ),
            (&["dead_code"][..], 2),
        ),
        (
            (
                "crates/paneru-engine/src/config.rs",
                r#"not(feature="lua")"#,
            ),
            (&["dead_code"][..], 3),
        ),
        (
            (
                "crates/paneru-engine/src/ecs/script_state.rs",
                r#"not(feature="lua")"#,
            ),
            (&["dead_code"][..], 2),
        ),
    ]);
    (inner, deprecated, conditional)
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

    let (inner_allowlist, deprecated_allowlist, conditional_allowlist) = production_allowlists();

    let mut violations = Vec::new();
    let mut actual_deprecated: BTreeMap<String, usize> = BTreeMap::new();
    let mut actual_conditional: BTreeMap<(String, String), usize> = BTreeMap::new();

    for path in files {
        let rel = path
            .strip_prefix(manifest_dir)
            .unwrap_or(&path)
            .to_string_lossy()
            .into_owned();
        if is_test_only_source(manifest_dir, &rel) {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read production source file");
        let (file_violations, deprecated, conditional) = check_production_allows(
            &rel,
            &text,
            &inner_allowlist,
            &deprecated_allowlist,
            &conditional_allowlist,
        );
        violations.extend(file_violations);
        if deprecated > 0 {
            actual_deprecated.insert(rel.clone(), deprecated);
        }
        for (cond, count) in conditional {
            actual_conditional.insert((rel.clone(), cond), count);
        }
    }

    assert!(
        violations.is_empty(),
        "Disallowed production `#[allow(...)]` attributes found:\n{}",
        violations.join("\n")
    );
    for (file, max_count) in &deprecated_allowlist {
        let seen = actual_deprecated.get(*file).copied().unwrap_or(0);
        assert!(
            seen <= *max_count,
            "{file}: `#[allow(deprecated)]` count grew from {max_count} to {seen}"
        );
    }
    for ((file, cond), (_, max_count)) in &conditional_allowlist {
        let seen = actual_conditional
            .get(&(file.to_string(), cond.to_string()))
            .copied()
            .unwrap_or(0);
        assert!(
            seen <= *max_count,
            "{file}: `#[cfg_attr({cond}, allow(...))]` count grew from {max_count} to {seen}"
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
        if is_test_only_source(manifest_dir, &rel) {
            continue;
        }
        let text = fs::read_to_string(&path).expect("read production source file");
        let prod = strip_cfg_test_items(&text);
        for attr in find_lint_attributes(&prod, "expect") {
            for lint in &attr.lints {
                if let Some((&tracked, _)) = ceilings.get_key_value(lint.as_str()) {
                    occurrences
                        .entry(tracked)
                        .or_default()
                        .push(format!("{rel}:{}: #[expect({})]", attr.line, attr.body));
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
        assert!(
            is_tests_rs_cfg_test_gated_in_owner(&owner_text),
            "{}: `mod tests;` must be gated by `#[cfg(test)]` regardless of visibility so test-only files cannot bypass production scanners",
            owner.display()
        );
    }
}

#[test]
fn tests_rs_gate_rejects_ungated_visible_and_path_declarations() {
    assert!(is_tests_rs_cfg_test_gated_in_owner(
        "#[cfg(test)]\nmod tests;\n"
    ));
    assert!(is_tests_rs_cfg_test_gated_in_owner(
        "#[cfg(test)]\npub(crate) mod tests;\n"
    ));
    assert!(!is_tests_rs_cfg_test_gated_in_owner("mod tests;\n"));
    assert!(!is_tests_rs_cfg_test_gated_in_owner(
        "pub(crate) mod tests;\n"
    ));
    assert!(!is_tests_rs_cfg_test_gated_in_owner("pub mod tests;\n"));
    assert!(!is_tests_rs_cfg_test_gated_in_owner(
        "pub(super) /* c */ mod /* c */ tests;\n"
    ));
    assert!(!is_tests_rs_cfg_test_gated_in_owner(
        "#[path = \"tests.rs\"]\nmod hidden;\n"
    ));
    assert!(!is_tests_rs_cfg_test_gated_in_owner(
        "#[cfg(test)]\nmod tests;\n#[cfg_attr(not(test), path = \"config/tests.rs\")]\nmod prod_alias;\n"
    ));
    assert!(!is_tests_rs_cfg_test_gated_in_owner(
        "fn no_tests_mod() {}\n"
    ));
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
        if is_test_only_source(manifest_dir, &rel) {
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
