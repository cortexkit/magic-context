use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::Path;

use serde::Serialize;

#[derive(Default)]
pub(super) struct Record {
    pub shown: BTreeSet<String>,
    pub opened: BTreeSet<String>,
    pub opened_people: BTreeSet<String>,
}

impl Record {
    pub(super) fn mark(&self, reference: &str) -> &'static str {
        if self.opened.contains(reference) {
            " (you read this)"
        } else if self.shown.contains(reference) {
            " (shown before, not opened)"
        } else {
            ""
        }
    }
}

pub(super) fn log(out: &Path, value: &impl Serialize) -> Result<(), String> {
    let path = out.join("history-searches.jsonl");
    let mut line = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    line.push(b'\n');
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .and_then(|mut file| -> io::Result<()> { file.write_all(&line) })
        .map_err(|error| format!("{}: {error}", path.display()))
}
