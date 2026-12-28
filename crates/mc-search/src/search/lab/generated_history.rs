//! A generated store of one project's chats, for comparing and timing the
//! history search. The same size and seed always give the same store.

use rusqlite::{params, Connection};

pub(crate) const PROJECT: &str = "generated";
pub(crate) const MAIN: &str = "main-chat";
pub(crate) const START_MS: i64 = 1_760_000_000_000;
/// The time between two messages of a chat.
pub(crate) const STEP_MS: i64 = 7 * 60_000;

pub(crate) struct Size {
    pub(crate) main_messages: i64,
    pub(crate) main_summaries: i64,
    pub(crate) small_chats: i64,
    /// Messages of each small chat; it has a summary for every 12 of them.
    pub(crate) small_messages: i64,
    /// Messages of other projects' chats in the same store.
    pub(crate) other_messages: i64,
    /// Length of the summaries' vectors; 0 stores none.
    pub(crate) dims: usize,
}

const COMMON: &str = "the a to of and in is that for it on with as this was be are not by an \
    from at or we has have will when which can but if then than only its";

/// Words in the proportions of written text: the n-th word is about 1/n as
/// frequent as the first, between names of files, functions and versions.
pub(crate) struct Words(u64);

impl Words {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(crate) fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }

    pub(crate) fn word(&mut self) -> String {
        let unit = self.next() as f64 / u64::MAX as f64;
        let rank = (unit * 30_000_f64.ln()).exp() as usize - 1;
        COMMON
            .split_whitespace()
            .nth(rank)
            .map_or_else(|| syllables(rank), str::to_owned)
    }

    pub(crate) fn identifier(&mut self) -> String {
        let n = self.below(4_000) as usize;
        let (left, right) = (syllables(100 + n), syllables(200 + n / 7));
        match n % 5 {
            0 => format!("{left}_{right}"),
            1 => format!("{left}-{right}.rs:{}", n % 900),
            2 => format!("--{left}-{right}"),
            3 => format!("v{}.{}.{}", n % 9, n % 40, n % 11),
            _ => format!("{left}::{right}()"),
        }
    }

    pub(crate) fn text(&mut self, words: usize) -> String {
        let mut text = String::new();
        for n in 0..words {
            if n > 0 {
                text.push(' ');
            }
            if self.below(16) == 0 {
                text.push_str(&self.identifier());
            } else {
                text.push_str(&self.word());
            }
            if self.below(12) == 0 {
                text.push('.');
            }
        }
        text
    }

    fn about(&mut self, words: u64) -> usize {
        (words / 3 + self.below(words * 4 / 3)) as usize
    }
}

fn syllables(mut n: usize) -> String {
    const START: [&str; 14] = [
        "b", "k", "d", "f", "g", "l", "m", "n", "p", "r", "s", "t", "v", "st",
    ];
    const END: [&str; 9] = ["a", "e", "i", "o", "u", "ar", "en", "il", "ot"];
    let mut word = String::new();
    loop {
        word.push_str(START[n % START.len()]);
        word.push_str(END[(n / START.len()) % END.len()]);
        n /= START.len() * END.len();
        if n == 0 && word.len() > 3 {
            return word;
        }
    }
}

fn person_text(words: &mut Words) -> String {
    let length = words.about(60);
    let text = words.text(length);
    match words.below(12) {
        0 => format!(
            "{text} <system-reminder>{}</system-reminder>",
            words.text(20)
        ),
        1 => format!("{text}\n{{\"tool\":\"{}\",\"ok\":true}}", words.word()),
        2 => format!("<system-reminder>{text}</system-reminder>"),
        3 => format!("{text} 永遠記憶之門"),
        _ => text,
    }
}

pub(crate) fn message(conn: &Connection, chat: &str, number: i64, role: &str, text: &str) {
    let id = format!("{chat}-{number}");
    let at = START_MS + number * STEP_MS;
    conn.prepare_cached(
        "INSERT INTO message_history_source(session_id,message_id,message_ordinal,source_version,
            normalized_content_hash,role,harness,updated_at) VALUES (?1,?2,?3,'v',?4,?5,'mock',?6)",
    )
    .unwrap()
    .execute(params![chat, id, number, text.len().to_string(), role, at])
    .unwrap();
    conn.prepare_cached(
        "INSERT INTO message_history_fts(session_id,message_ordinal,message_id,role,content)
         VALUES (?1,?2,?3,?4,?5)",
    )
    .unwrap()
    .execute(params![
        chat,
        number,
        id,
        role,
        crate::cjk::cjk_split(text).as_ref()
    ])
    .unwrap();
    conn.prepare_cached(
        "INSERT INTO message_fts_rowid_map(session_id,message_ordinal,fts_rowid,message_time_ms)
         VALUES (?1,?2,?3,?4)",
    )
    .unwrap()
    .execute(params![chat, number, conn.last_insert_rowid(), at])
    .unwrap();
}

pub(crate) fn summary(
    conn: &Connection,
    chat: &str,
    sequence: i64,
    (start, end): (i64, i64),
    words: &mut Words,
) -> i64 {
    let (title, content) = (words.text(7), words.about(70));
    let content = words.text(content);
    // One summary in nine was written before summaries had a fuller text.
    let detail = (sequence % 9 != 0).then(|| {
        let length = words.about(160);
        words.text(length)
    });
    conn.prepare_cached(
        "INSERT INTO compartments(session_id,harness,sequence,start_message,end_message,title,content,p1,created_at)
         VALUES (?1,'mock',?2,?3,?4,?5,?6,?7,?8)",
    )
    .unwrap()
    .execute(params![chat, sequence, start, end, title, content, detail, START_MS + end * STEP_MS])
    .unwrap();
    conn.last_insert_rowid()
}

pub(crate) fn chat(conn: &Connection, project: &str, chat: &str, messages: i64) {
    conn.execute(
        "INSERT INTO session_projects(session_id,harness,project_path,updated_at) VALUES (?1,'mock',?2,1)",
        params![chat, project],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO message_history_index(session_id,last_indexed_ordinal,dirty_floor_ordinal,updated_at,harness)
         VALUES (?1,?2,0,1,'mock')",
        params![chat, messages],
    )
    .unwrap();
}

fn messages(conn: &Connection, name: &str, count: i64, words: &mut Words) {
    for number in 1..=count {
        if number % 10 == 1 {
            message(conn, name, number, "user", &person_text(words));
        } else {
            let length = words.about(60);
            message(conn, name, number, "assistant", &words.text(length));
        }
    }
}

fn vector(words: &mut Words, dims: usize) -> Vec<f32> {
    (0..dims)
        .map(|_| words.below(2_001) as f32 / 1_000. - 1.)
        .collect()
}

pub(crate) fn query_vector(dims: usize) -> Vec<f32> {
    vector(&mut Words::new(99), dims)
}

fn summaries(
    conn: &Connection,
    name: &str,
    count: i64,
    messages: i64,
    dims: usize,
    words: &mut Words,
) {
    let each = messages / count;
    for sequence in 1..=count {
        let range = ((sequence - 1) * each + 1, sequence * each);
        let id = summary(conn, name, sequence, range, words);
        if dims > 0 {
            conn.prepare_cached(
                "INSERT INTO compartment_chunk_embeddings(compartment_id,session_id,project_path,harness,
                    window_index,start_ordinal,end_ordinal,chunk_hash,model_id,dims,vector,created_at)
                 VALUES (?1,?2,?3,'mock',0,?4,?5,'hash','model',?6,?7,1)",
            )
            .unwrap()
            .execute(params![
                id,
                name,
                PROJECT,
                range.0,
                range.1,
                dims as i64,
                crate::embedding::encode(&vector(words, dims))
            ])
            .unwrap();
        }
    }
}

pub(crate) fn generate(conn: &mut Connection, size: &Size) {
    let tx = conn.transaction().unwrap();
    let words = &mut Words::new(7);
    for n in 0..size.other_messages / 1_000 {
        let name = format!("other-{n}");
        chat(&tx, "another project", &name, 1_000);
        messages(&tx, &name, 1_000, words);
    }
    for n in 0..size.small_chats {
        let name = format!("small-{n:03}");
        chat(&tx, PROJECT, &name, size.small_messages);
        messages(&tx, &name, size.small_messages, words);
        summaries(
            &tx,
            &name,
            size.small_messages / 12,
            size.small_messages,
            size.dims,
            words,
        );
    }
    chat(&tx, PROJECT, MAIN, size.main_messages);
    messages(&tx, MAIN, size.main_messages, words);
    summaries(
        &tx,
        MAIN,
        size.main_summaries,
        size.main_messages,
        size.dims,
        words,
    );
    for n in 0..size.main_summaries {
        let sha = format!("{n:040x}");
        let message = words.text(14);
        tx.prepare_cached(
            "INSERT INTO git_commits(sha,project_path,short_sha,message,author,committed_at,indexed_at)
             VALUES (?1,?2,?3,?4,'a',?5,1)",
        )
        .unwrap()
        .execute(params![sha, PROJECT, &sha[32..], message, START_MS + n * STEP_MS])
        .unwrap();
    }
    tx.commit().unwrap();
}

/// Tool inputs of every kind a review sends, all different.
pub(crate) fn queries(count: usize, size: &Size) -> Vec<serde_json::Value> {
    let words = &mut Words::new(41);
    let day = |ms: i64| {
        chrono::DateTime::from_timestamp_millis(ms)
            .unwrap()
            .date_naive()
            .to_string()
    };
    let span = size.main_messages * STEP_MS;
    (0..count)
        .map(|n| {
            let query = match n % 8 {
                0 => words.word(),
                1 => words.identifier(),
                2 => format!("{} {}", words.word(), words.word()),
                3 => words.text(6),
                4 => format!("why does {} {}?", words.identifier(), words.text(8)),
                5 => format!("zzz{n}absent"),
                6 => format!("{} 記憶", words.word()),
                _ => format!("\"{}\" {}", words.text(3), words.identifier()),
            };
            let mut input = serde_json::json!({"query": query});
            if n % 3 == 0 {
                let from = START_MS + words.below(span as u64) as i64;
                input["from"] = day(from).into();
                if n % 2 == 0 {
                    input["to"] = day(from + span / 5).into();
                }
            }
            if n % 4 == 1 {
                input["include_agent"] = true.into();
            }
            if n % 5 == 2 {
                input["limit"] = (1 + words.below(3)).into();
            }
            input
        })
        .collect()
}
