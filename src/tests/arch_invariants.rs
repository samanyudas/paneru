//! Architecture invariants turning Paneru's `AGENTS.md` boundaries into deterministic checks.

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

#[test]
fn ecs_modules_do_not_call_appkit_foundation_or_raw_ax_directly() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ecs_dir = manifest_dir.join("src/ecs");
    let mut files = Vec::new();
    collect_rs_files(&ecs_dir, &mut files);
    files.sort();
    assert!(!files.is_empty(), "expected Rust sources under src/ecs");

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
            "objc2::rc",
            "route autoreleasepool through crate::platform::with_autoreleasepool",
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
        for (index, line) in text.lines().enumerate() {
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
fn clippy_suppressions_use_expect_with_reason() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let src_dir = manifest_dir.join("src");
    let mut files = Vec::new();
    collect_rs_files(&src_dir, &mut files);
    files.sort();

    let mut violations = Vec::new();
    for path in files {
        let rel = path.strip_prefix(manifest_dir).unwrap_or(&path);
        let text = fs::read_to_string(&path).expect("read src file");
        for (index, line) in text.lines().enumerate() {
            let code = strip_line_comment(line);
            let trimmed = code.trim_start();
            // Crate-level `#![allow(...)]` is permitted for feature-dependent lints; item-level
            // suppressions must use `#[expect(clippy::..., reason = "...")]`.
            if trimmed.starts_with("#[allow(") && trimmed.contains("clippy::") {
                violations.push(format!(
                    "{}:{}: use `#[expect(clippy::..., reason = \"...\")]` instead of `#[allow(...)]`",
                    rel.display(),
                    index + 1
                ));
            }
        }
    }

    assert!(
        violations.is_empty(),
        "Raw #[allow(clippy::...)] found:\n{}",
        violations.join("\n")
    );
}
