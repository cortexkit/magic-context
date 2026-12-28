/// The log names one failed read, and no text of the runner's error.
pub fn assert_one_failure(log: &str, purpose: &str, code: &str, class: &str) {
    let lines: Vec<_> = log
        .lines()
        .filter(|line| line.contains("a transcript read failed"))
        .collect();
    assert_eq!(lines.len(), 1, "{log}");
    let line = lines[0];
    assert!(line.contains("WARN") && line.contains("session="), "{line}");
    for (field, value) in [("purpose", purpose), ("code", code), ("class", class)] {
        assert!(line.contains(&format!("{field}=\"{value}\"")), "{line}");
    }
    assert!(!line.contains("unavailable"), "{line}");
}
