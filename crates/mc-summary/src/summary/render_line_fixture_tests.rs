use crate::summary::line_fixture_tests::Random;
use crate::summary::render::DecayRenderCompartment;

const LATIN: [&str; 24] = [
    "the",
    "reader",
    "parser",
    "kept",
    "diagnostics",
    "stable",
    "while",
    "summary_due",
    "crates/mc-module/src/session.rs",
    "traced",
    "notice",
    "through",
    "regression",
    "test",
    "cargo",
    "fold",
    "baseline",
    "budget",
    "cache",
    "prefix",
    "rebuild",
    "memory",
    "and",
    "of",
];
const CJK: [&str; 24] = [
    "解析器",
    "读取了文件",
    "并保持诊断稳定",
    "缓存前缀",
    "重建",
    "の設定を確認した",
    "テストを追加",
    "メモリ",
    "🚀",
    "✅",
    "🔧📦",
    "历史记录",
    "折叠",
    "基线",
    "ストア",
    "和",
    "の",
    "在",
    "😀😀",
    "检查",
    "修复",
    "👍",
    "変更",
    "确认",
];
const CODE: [&str; 24] = [
    "```rust\nfn render_history_with_line(rows: &[Row]) -> RenderedHistory {\n    todo!()\n}\n```",
    "HISTORY_BUDGET_WHEN_WINDOW_UNKNOWN",
    "crate::summary::line::CountedCosts::new",
    "`render_decayed_with_items`",
    "0x9E37_79B9_7F4A_7C15",
    "{\"tier\":5,\"tokens\":20}",
    "SELECT message_id, at_ms FROM app_read_message_index",
    "->",
    "=>",
    "&&",
    "||",
    "/Users/someone/Work/Projects/CortexKit/magic-context/crates/mc-module/src/summary/head.rs:430",
    "assert_eq!(plan.total, 4991);",
    "Vec<Vec<usize>>",
    "fn",
    "let",
    "impl",
    "the",
    "and",
    "a3f9c0d2e1b4",
    "--features memory-replica",
    "cargo test --locked",
    "§12§",
    "x<y&z",
];

/// A generated summary written in `vocabulary`, its forms sized like real
/// ones (about 250, 115, 50 and 40 words), 25 summaries a day.
pub fn scripted_row(
    random: &mut Random,
    index: usize,
    vocabulary: &[&str; 24],
) -> DecayRenderCompartment {
    let text = |random: &mut Random, words: u64| {
        (0..random.between(words * 6 / 10, words * 14 / 10))
            .map(|_| vocabulary[random.between(0, 23) as usize])
            .collect::<Vec<_>>()
            .join(" ")
    };
    let start = index as i64 * 12 + 1;
    let day = index / 25;
    let date = format!("2026-{:02}-{:02}", 1 + day / 28 % 12, 1 + day % 28);
    DecayRenderCompartment {
        start_message: start,
        end_message: start + 11,
        title: text(random, 18),
        content: String::new(),
        start_date: Some(date.clone()),
        end_date: Some(date),
        p1: Some(text(random, 250)),
        p2: Some(text(random, 115)),
        p3: Some(text(random, 50)),
        p4: Some(text(random, 40)),
        importance: Some(if random.between(1, 100) <= 8 {
            random.between(90, 100) as i32
        } else {
            random.between(15, 89) as i32
        }),
        legacy: Some(0),
    }
}

/// The scripts the fold-time and budget measurements use, by name: which
/// vocabulary summary `index` of `count` is written in.
pub fn script(name: &str, index: usize, count: usize) -> &'static [&'static str; 24] {
    match name {
        "latin" => &LATIN,
        "cjk" => &CJK,
        "newest 400 cjk" if index + 400 >= count => &CJK,
        "newest 400 cjk" => &LATIN,
        "oldest cjk, newest 800 code" if index + 800 >= count => &CODE,
        "oldest cjk, newest 800 code" => &CJK,
        // 64 rows spread evenly over the session in Latin, the rest in CJK and
        // emoji: a sample of rows says little about the rest.
        "sample rows latin"
            if (0..64.min(count)).any(|k| k * (count - 1) / 63.min(count - 1).max(1) == index) =>
        {
            &LATIN
        }
        "sample rows latin" => &CJK,
        other => panic!("no script {other}"),
    }
}

pub fn scripted_session(name: &str, count: usize, seed: u64) -> Vec<DecayRenderCompartment> {
    let mut random = Random::new(seed);
    (0..count)
        .map(|index| scripted_row(&mut random, index, script(name, index, count)))
        .collect()
}
