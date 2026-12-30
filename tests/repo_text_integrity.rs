use std::path::{Path, PathBuf};
use std::process::Command;

const REPLACEMENT_CHAR: char = '\u{FFFD}';

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
}

fn text_integrity_findings(rel: &str, bytes: &[u8]) -> Vec<String> {
    let mut findings = Vec::new();
    let text = match std::str::from_utf8(bytes) {
        Ok(text) => text,
        Err(err) => {
            findings.push(format!(
                "{rel}: invalid UTF-8 at byte {} (lossy decode yields U+FFFD)",
                err.valid_up_to()
            ));
            return findings;
        }
    };
    for (index, line) in text.lines().enumerate() {
        if line.contains(REPLACEMENT_CHAR) {
            findings.push(format!("{rel}:{}: contains literal U+FFFD", index + 1));
        }
    }
    findings
}

fn tracked_files(root: &Path) -> Vec<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .expect("run git ls-files");
    assert!(
        output.status.success(),
        "git ls-files failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let listing = String::from_utf8(output.stdout).expect("git ls-files path bytes are UTF-8");
    listing
        .split('\0')
        .filter(|entry| !entry.is_empty())
        .map(str::to_owned)
        .collect()
}

#[test]
fn guard_rejects_invalid_utf8_and_literal_replacement_char() {
    let invalid = text_integrity_findings("bad.md", b"ok\ncrawl \x97 clock\n");
    assert_eq!(invalid.len(), 1);
    assert!(invalid[0].contains("invalid UTF-8"));

    let literal = text_integrity_findings("bad.md", "ok\ncrawl \u{FFFD} clock\n".as_bytes());
    assert_eq!(literal.len(), 1);
    assert!(literal[0].contains("U+FFFD"));

    assert!(text_integrity_findings("good.md", "ok \u{2014} fine\n".as_bytes()).is_empty());
}

#[test]
fn tracked_text_files_have_no_mojibake() {
    let root = repo_root();
    let files = tracked_files(&root);
    assert!(!files.is_empty(), "git ls-files returned no tracked files");

    let mut findings = Vec::new();
    for rel in &files {
        let path = root.join(rel);
        let bytes =
            std::fs::read(&path).unwrap_or_else(|err| panic!("read {}: {err}", path.display()));
        findings.extend(text_integrity_findings(rel, &bytes));
    }

    assert!(
        findings.is_empty(),
        "mojibake / invalid UTF-8 in tracked text files:\n{}",
        findings.join("\n")
    );
}
