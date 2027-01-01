//! A rough answer to one question: is a text written in another language than
//! English? It decides only where a ranking model that knows English alone
//! may move a search hit, so it needs positive evidence: words that English
//! doesn't have, or letters beyond ASCII. Without evidence a text counts as English.

/// As much of a text as is looked at.
const WORDS: usize = 80;
/// A text with fewer words, such as a question, needs one sign instead of two.
const SHORT: usize = 12;

const ENGLISH: &[&str] = &[
    "a", "and", "are", "as", "at", "be", "by", "can", "did", "do", "does", "for", "from", "has",
    "have", "how", "i", "in", "is", "it", "my", "not", "of", "on", "or", "should", "that", "the",
    "this", "to", "was", "we", "were", "what", "when", "where", "which", "who", "why", "will",
    "with", "you",
];

/// Frequent words of other languages that are neither English words nor
/// usual in code, paths or names.
#[rustfmt::skip]
const OTHERS: &[&str] = &[
    // German
    "aber", "auch", "auf", "beim", "dass", "dem", "der", "das", "ein", "eine", "einen", "haben",
    "ich", "ist", "kann", "mit", "nach", "nicht", "noch", "nur", "oder", "sich", "sind", "und",
    "vom", "von", "warum", "wenn", "werden", "wie", "wir", "wird", "wo", "wurde", "zum", "zur",
    // French
    "avec", "cette", "comment", "dans", "elle", "est", "les", "mais", "nous", "pas", "pourquoi",
    "que", "qui", "sont", "sur", "une", "vous",
    // Spanish, Portuguese, Italian
    "como", "cuando", "del", "donde", "esta", "este", "las", "los", "para", "pero", "por",
    "porque", "una", "uma", "isso", "quando", "che", "della", "gli", "nel", "perche",
    "sono", "questo",
    // Dutch, Danish, Norwegian, Swedish
    "een", "het", "maar", "niet", "ook", "voor", "waarom", "wordt", "zijn", "att", "det", "ikke",
    "inte", "jeg", "och", "og", "som",
    // Polish, Turkish
    "czy", "dla", "jak", "jest", "nie", "ama", "bir", "bu", "daha", "gibi", "ile", "kadar",
    "nasil", "neden", "nerede", "olarak", "sonra", "ve",
];

pub(super) fn is_foreign(text: &str) -> bool {
    let (mut words, mut english, mut other) = (0, 0, 0);
    for word in text
        .split(|c: char| !c.is_alphabetic())
        .filter(|word| !word.is_empty())
        .take(WORDS)
    {
        words += 1;
        let lower = word.to_lowercase();
        if ENGLISH.contains(&lower.as_str()) {
            english += 1;
        } else if !word.is_ascii() || OTHERS.contains(&lower.as_str()) {
            other += 1;
        }
    }
    let needed = if words < SHORT { 1 } else { 2 };
    other >= needed && other > english
}

#[cfg(test)]
mod tests {
    use super::is_foreign;

    #[test]
    fn other_languages_need_evidence() {
        for text in [
            "Warum wird die Datenbank beim Start zweimal geöffnet?",
            "wo steht die Einstellung",
            "Neden bu sohbet bu kadar yavas",
            "¿Cuando se guarda el resumen?",
            "Pourquoi les messages sont perdus",
            "Где хранится настройка",
            "設定はどこに保存されますか",
            "Die Nachricht ist nicht angekommen. Der Server und der Client haben sich nach einer \
             Minute getrennt, und wir wissen noch nicht, warum.",
        ] {
            assert!(is_foreign(text), "{text}");
        }
        for text in [
            "Where is the setting stored?",
            "mc.db schema_version 127 rollback",
            "import list_mismatch positions",
            "What did Müller say about the server?",
            "Fix: the café's menu loads for every user, and the last page does not repeat it",
            "let mut der = Certificate::from_der(&bytes)?; // the parser wants the der form of it",
            "",
        ] {
            assert!(!is_foreign(text), "{text}");
        }
    }
}
