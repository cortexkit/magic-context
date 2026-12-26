use std::{borrow::Cow, sync::OnceLock};

use regex::Regex;
use rusqlite::{functions::FunctionFlags, types::ValueRef, Connection};

const SEPARATOR: char = '\u{2063}';

fn script() -> &'static Regex {
    static SCRIPT: OnceLock<Regex> = OnceLock::new();
    SCRIPT.get_or_init(|| {
        Regex::new(r"[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Hangul}]")
            .expect("valid CJK scripts")
    })
}

pub(crate) fn has_cjk_phrase(term: &str) -> bool {
    let mut previous_end = None;
    script()
        .find_iter(term)
        .any(|ch| previous_end.replace(ch.end()) == Some(ch.start()))
}

/// Separate every CJK character, including at a change of script. FTS5 treats
/// the separator as a token boundary; quoting several tokens makes a phrase.
pub(crate) fn cjk_split(text: &str) -> Cow<'_, str> {
    if text.is_ascii() {
        return Cow::Borrowed(text);
    }
    let mut result = None;
    let mut copied = 0;
    for ch in script().find_iter(text) {
        for at in [ch.start(), ch.end()] {
            if at <= copied
                || at == text.len()
                || text[..at].ends_with(SEPARATOR)
                || text[at..].starts_with(SEPARATOR)
            {
                continue;
            }
            let result = result.get_or_insert_with(|| String::with_capacity(text.len()));
            result.push_str(&text[copied..at]);
            result.push(SEPARATOR);
            copied = at;
        }
    }
    match result {
        Some(mut result) => {
            result.push_str(&text[copied..]);
            Cow::Owned(result)
        }
        None => Cow::Borrowed(text),
    }
}

/// Indexed text must not be used for display, hashing or embedding until its
/// search-only boundaries are removed.
pub(crate) fn original(text: &str) -> Cow<'_, str> {
    if text.contains(SEPARATOR) {
        Cow::Owned(text.replace(SEPARATOR, ""))
    } else {
        Cow::Borrowed(text)
    }
}

// Original U+2063 characters are indistinguishable from inserted separators.
pub(crate) fn restore(mut text: String) -> String {
    if text.contains(SEPARATOR) {
        text.retain(|ch| ch != SEPARATOR);
    }
    text
}

pub(crate) fn register(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "mc_cjk_split",
        1,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_INNOCUOUS,
        |ctx| {
            // SQLite TEXT can contain invalid UTF-8. Leave the stored value
            // untouched for summary repair, but make its postings writable
            // and deletable rather than stopping the whole transaction.
            let text = match ctx.get_raw(0) {
                ValueRef::Text(bytes) => Some(String::from_utf8_lossy(bytes)),
                _ => ctx.get::<Option<String>>(0)?.map(Cow::Owned),
            };
            Ok(text.map(|text| cjk_split(&text).into_owned()))
        },
    )?;
    conn.create_scalar_function(
        "mc_cjk_original",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        |ctx| {
            Ok(ctx
                .get::<Option<String>>(0)?
                .map(|text| original(&text).into_owned()))
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cjk_split_only_inserts_boundaries_and_is_idempotent() {
        let text = "a中文b!記憶 かな\nカタカナgo학교b";
        let split = cjk_split(text);
        assert_eq!(split, "a\u{2063}中\u{2063}文\u{2063}b!\u{2063}記\u{2063}憶\u{2063} \u{2063}か\u{2063}な\u{2063}\n\u{2063}カ\u{2063}タ\u{2063}カ\u{2063}ナ\u{2063}go\u{2063}학\u{2063}교\u{2063}b");
        assert!(matches!(cjk_split(&split), Cow::Borrowed(_)));
        assert_eq!(original(&split), text);
        assert!(matches!(cjk_split("café λ 😁"), Cow::Borrowed("café λ 😁")));
        assert_eq!(cjk_split("中"), "中");
    }
}
