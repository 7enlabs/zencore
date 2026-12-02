pub fn tool_long_docs(name: &str) -> Option<&'static str> {
    Some(match name {
        "Read" => include_str!("../../../docs/tools/read.md"),
        "Write" => include_str!("../../../docs/tools/write.md"),
        "Edit" => include_str!("../../../docs/tools/edit.md"),
        "MultiEdit" => include_str!("../../../docs/tools/multiedit.md"),
        "Bash" => include_str!("../../../docs/tools/bash.md"),
        "Glob" => include_str!("../../../docs/tools/glob.md"),
        "Grep" => include_str!("../../../docs/tools/grep.md"),
        "WebFetch" => include_str!("../../../docs/tools/webfetch.md"),
        "browser_navigate" => include_str!("../../../docs/tools/browser-navigate.md"),
        "browser_click" => include_str!("../../../docs/tools/browser-click.md"),
        "browser_type" => include_str!("../../../docs/tools/browser-type.md"),
        "browser_content" => include_str!("../../../docs/tools/browser-content.md"),
        "browser_screenshot" => include_str!("../../../docs/tools/browser-screenshot.md"),
        "browser_wait" => include_str!("../../../docs/tools/browser-wait.md"),
        "WebSearch" => include_str!("../../../docs/tools/websearch.md"),
        "TodoWrite" => include_str!("../../../docs/tools/todowrite.md"),
        "JobOutput" => include_str!("../../../docs/tools/joboutput.md"),
        "JobKill" => include_str!("../../../docs/tools/jobkill.md"),
        "delegate" => include_str!("../../../docs/tools/delegate.md"),
        "computer_screenshot" => include_str!("../../../docs/tools/computer-screenshot.md"),
        "computer_windows" => include_str!("../../../docs/tools/computer-windows.md"),
        "computer_move" => include_str!("../../../docs/tools/computer-move.md"),
        "computer_click" => include_str!("../../../docs/tools/computer-click.md"),
        "computer_scroll" => include_str!("../../../docs/tools/computer-scroll.md"),
        "computer_type" => include_str!("../../../docs/tools/computer-type.md"),
        "computer_key" => include_str!("../../../docs/tools/computer-key.md"),
        "computer_launch" => include_str!("../../../docs/tools/computer-launch.md"),
        "computer_focus" => include_str!("../../../docs/tools/computer-focus.md"),
        "computer_close" => include_str!("../../../docs/tools/computer-close.md"),
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_click_has_long_docs() {
        // Kills tool_docs.rs:12 delete match arm "browser_click": the
        // docs for browser_click must exist and be the click doc file.
        let docs = tool_long_docs("browser_click").expect("browser_click docs");
        assert!(docs.contains("# browser_click"), "{docs}");
    }

    #[test]
    fn every_builtin_has_docs() {
        for name in [
            "Read",
            "Write",
            "Edit",
            "MultiEdit",
            "Bash",
            "Glob",
            "Grep",
            "WebFetch",
            "browser_navigate",
            "browser_click",
            "browser_type",
            "browser_content",
            "browser_screenshot",
            "browser_wait",
            "WebSearch",
            "TodoWrite",
            "JobOutput",
            "JobKill",
            "delegate",
            "computer_screenshot",
            "computer_windows",
            "computer_move",
            "computer_click",
            "computer_scroll",
            "computer_type",
            "computer_key",
            "computer_launch",
            "computer_focus",
            "computer_close",
        ] {
            let docs = tool_long_docs(name).unwrap_or_else(|| panic!("missing docs for {name}"));
            assert!(docs.contains(&format!("# {name}")) || docs.contains(name));
            assert!(!docs.is_empty());
        }
        assert!(tool_long_docs("Nope").is_none());
    }
}
