use super::{HistoryStretch, PrintedStretch};

pub(super) struct FormChoice {
    pub(super) levels: Vec<u8>,
    pub(super) base_level: u8,
    pub(super) tokens: usize,
}

/// Try each uniform level on its own, then offer one step of extra detail
/// to each stretch, newest first. Joined counts need not be monotone.
pub(super) fn pick_forms(count: usize, share: f64, cost: impl Fn(&[u8]) -> usize) -> FormChoice {
    let mut levels = vec![1; count];
    let mut base_level = 1;
    let mut tokens = cost(&levels);
    while tokens as f64 > share && base_level < 4 {
        base_level += 1;
        levels.fill(base_level);
        tokens = cost(&levels);
    }
    if base_level > 1 {
        for i in (0..count).rev() {
            levels[i] = base_level - 1;
            let candidate = cost(&levels);
            if candidate as f64 > share {
                levels[i] = base_level;
                break;
            }
            tokens = candidate;
        }
    }
    FormChoice {
        levels,
        base_level,
        tokens,
    }
}

pub(super) struct Printable<'a> {
    pub(super) stretch: &'a HistoryStretch,
    pub(super) pieces: [Option<String>; 4],
}

impl Printable<'_> {
    fn at(&self, level: u8) -> (u8, &str) {
        (level..=4)
            .find_map(|level| {
                self.pieces[usize::from(level - 1)]
                    .as_deref()
                    .map(|piece| (level, piece))
            })
            .expect("a printable stretch has P4")
    }
}

pub(super) fn append_piece(block: &mut String, piece: &str) {
    if !piece.is_empty() {
        if !block.is_empty() {
            block.push_str("\n\n");
        }
        block.push_str(piece);
    }
}

fn joined(rows: &[Printable<'_>], levels: &[u8]) -> String {
    let mut text = String::new();
    for (row, &level) in rows.iter().zip(levels) {
        append_piece(&mut text, row.at(level).1);
    }
    text
}

#[derive(Default)]
pub(super) struct Printed {
    pub(super) text: String,
    pub(super) tokens: usize,
    pub(super) items: Vec<PrintedStretch>,
    pub(super) last_sequence: Option<i64>,
}

pub(super) fn render(
    rows: &[Printable<'_>],
    budget: f64,
    share: f64,
    estimate: impl Fn(&str) -> usize,
) -> Printed {
    if rows.is_empty() {
        return Printed::default();
    }
    let cost = |levels: &[u8]| estimate(&joined(rows, levels));
    let FormChoice {
        mut levels,
        base_level,
        mut tokens,
    } = pick_forms(rows.len(), share, cost);
    // The shortest form may exceed the share; it is cut only when it exceeds
    // the whole history budget. Stretch texts must cover an unbroken run from
    // the first message of the session, so the newest stretches are the ones
    // that go: their summaries are printed in the ordinary way after the run.
    // Check prefixes from longest to shortest: summing pieces or assuming
    // monotone joined counts can skip the longest prefix that actually fits.
    while base_level == 4 && tokens as f64 > budget {
        levels.pop();
        if levels.is_empty() {
            return Printed::default();
        }
        tokens = cost(&levels);
    }
    let rows = &rows[..levels.len()];
    Printed {
        text: joined(rows, &levels),
        tokens,
        items: rows
            .iter()
            .zip(levels)
            .map(|(row, level)| {
                let (level, piece) = row.at(level);
                PrintedStretch {
                    stretch_index: row.stretch.stretch_index,
                    first_message: row.stretch.first_message,
                    last_message: row.stretch.last_message,
                    level,
                    tokens: estimate(piece) as u64,
                }
            })
            .collect(),
        last_sequence: rows.last().map(|row| row.stretch.last_sequence),
    }
}
