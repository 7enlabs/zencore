//! Docs must name the env var the code actually reads (issue #705):
//! `docs/ai-gateway.md` once said `ZENCORE_BASE_URL` while
//! `settings.rs` reads `ZEN_BASE_URL`, so a reader following the doc
//! set a variable nothing reads. This test ties the doc to the code.

use std::path::PathBuf;

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
}

fn read_file(rel: &str) -> String {
    let path = workspace_root().join(rel);
    std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("cannot read {}: {e}", path.display()))
}

fn markdown_files(dir: &PathBuf, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            markdown_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "md") {
            out.push(path);
        }
    }
}

#[test]
fn ai_gateway_doc_names_the_env_var_the_code_reads() {
    let doc = read_file("docs/ai-gateway.md");
    assert!(
        doc.contains("ZEN_BASE_URL"),
        "docs/ai-gateway.md must name ZEN_BASE_URL"
    );
    assert!(
        !doc.contains("ZENCORE_BASE_URL"),
        "docs/ai-gateway.md must not name the retired ZENCORE_BASE_URL"
    );
    let settings = read_file("crates/zen-cli/src/settings.rs");
    assert!(
        settings.contains("std::env::var(\"ZEN_BASE_URL\")"),
        "settings.rs must read ZEN_BASE_URL"
    );
    assert!(
        !settings.contains("ZENCORE_BASE_URL"),
        "settings.rs must not read ZENCORE_BASE_URL"
    );
}

#[test]
fn no_doc_names_the_retired_base_url_var() {
    let mut files = Vec::new();
    markdown_files(&workspace_root().join("docs"), &mut files);
    files.push(workspace_root().join("README.md"));
    let mut offenders = Vec::new();
    for path in files {
        if let Ok(text) = std::fs::read_to_string(&path)
            && text.contains("ZENCORE_BASE_URL")
        {
            offenders.push(path.display().to_string());
        }
    }
    assert!(
        offenders.is_empty(),
        "these docs name the retired ZENCORE_BASE_URL: {}",
        offenders.join(", ")
    );
}
