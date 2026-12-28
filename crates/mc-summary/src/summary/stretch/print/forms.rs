use super::{HistoryStretch, PrintedStretch};

pub(super) struct FormChoice {
    pub(super) levels: Vec<u8>,
    base_level: u8,
    pub(super) tokens: usize,
    upgrades: Vec<usize>,
}

/// Try each uniform level on its own. Then offer one step of extra detail,
/// newest first; after a refusal, no older stretch can take that step.
pub(super) fn pick_forms(
    count: usize,
    share: usize,
    joint: usize,
    cost: impl Fn(usize, u8) -> usize,
) -> FormChoice {
    let mut base_level = 1;
    let uniform =
        |level| (0..count).map(|i| cost(i, level)).sum::<usize>() + joint * count.saturating_sub(1);
    let mut tokens = uniform(base_level);
    while tokens > share && base_level < 4 {
        base_level += 1;
        tokens = uniform(base_level);
    }
    let mut levels = vec![base_level; count];
    let mut upgrades = Vec::new();
    if tokens > share {
        // The shortest form can only shed coverage from the newest end.
        while tokens > share {
            let Some(level) = levels.pop() else { break };
            tokens -= cost(levels.len(), level) + joint * usize::from(!levels.is_empty());
        }
    } else if base_level > 1 {
        for i in (0..count).rev() {
            let candidate = tokens - cost(i, base_level) + cost(i, base_level - 1);
            if candidate > share {
                break;
            }
            levels[i] = base_level - 1;
            upgrades.push(i);
            tokens = candidate;
        }
    }
    FormChoice {
        levels,
        base_level,
        tokens,
        upgrades,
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

pub(super) struct Priced<'a> {
    row: Printable<'a>,
    costs: [Option<usize>; 4],
}

impl<'a> Priced<'a> {
    /// `price` counts the text of a form, given its level (1 to 4).
    pub(super) fn new(row: Printable<'a>, price: impl Fn(u8, &str) -> usize) -> Self {
        let mut level = 0;
        let costs = row.pieces.each_ref().map(|piece| {
            level += 1;
            piece.as_deref().map(|text| price(level, text))
        });
        Self { row, costs }
    }

    fn cost(&self, level: u8) -> usize {
        self.costs[usize::from(level - 1)..]
            .iter()
            .find_map(|&cost| cost)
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

fn joined(rows: &[Priced<'_>], levels: &[u8]) -> String {
    let mut text = String::new();
    for (row, &level) in rows.iter().zip(levels) {
        append_piece(&mut text, row.row.at(level).1);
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
    rows: &[Priced<'_>],
    share: f64,
    joint: usize,
    estimate: impl Fn(&str) -> usize,
) -> Printed {
    if rows.is_empty() {
        return Printed::default();
    }
    let share = share as usize;
    let cost = |i: usize, level| rows[i].cost(level);
    let mut choice = pick_forms(rows.len(), share, joint, cost);
    let check = |levels: &[u8]| {
        let text = joined(rows, levels);
        let tokens = if text.is_empty() { 0 } else { estimate(&text) };
        (text, tokens)
    };
    let (mut text, mut tokens) = check(&choice.levels);
    if tokens > share {
        let mut excess = tokens - share;
        while excess > 0 {
            let Some(saved) = remove_unit(&mut choice, joint, cost) else {
                break;
            };
            excess = excess.saturating_sub(saved);
        }
        (text, tokens) = check(&choice.levels);
        // Only a counter far from additive needs this safety net. Each step
        // removes an upgrade or a whole stretch, and an empty block always fits.
        while tokens > share {
            remove_unit(&mut choice, joint, cost);
            (text, tokens) = check(&choice.levels);
        }
    } else if tokens < share {
        // The estimate can be high at a joint. Try just the next step in
        // coverage or detail, and keep it only if the real count fits.
        let mut next = choice.levels.clone();
        if next.len() < rows.len() {
            next.push(4);
        } else if choice.base_level > 1 && choice.upgrades.len() < next.len() {
            let index = next.len() - choice.upgrades.len() - 1;
            next[index] = choice.base_level - 1;
        }
        if next != choice.levels {
            let (candidate, used) = check(&next);
            if used <= share {
                choice.levels = next;
                (text, tokens) = (candidate, used);
            }
        }
    }
    let rows = &rows[..choice.levels.len()];
    Printed {
        text,
        tokens,
        items: rows
            .iter()
            .zip(choice.levels)
            .map(|(row, level)| {
                let (level, _) = row.row.at(level);
                PrintedStretch {
                    stretch_index: row.row.stretch.stretch_index,
                    first_message: row.row.stretch.first_message,
                    last_message: row.row.stretch.last_message,
                    level,
                    tokens: row.cost(level) as u64,
                }
            })
            .collect(),
        last_sequence: rows.last().map(|row| row.row.stretch.last_sequence),
    }
}

fn remove_unit(
    choice: &mut FormChoice,
    joint: usize,
    cost: impl Fn(usize, u8) -> usize,
) -> Option<usize> {
    let previous = choice.tokens;
    if let Some(i) = choice.upgrades.pop() {
        let old = std::mem::replace(&mut choice.levels[i], choice.base_level);
        choice.tokens = choice.tokens - cost(i, old) + cost(i, choice.base_level);
    } else {
        let level = choice.levels.pop()?;
        choice.tokens -=
            cost(choice.levels.len(), level) + joint * usize::from(!choice.levels.is_empty());
    }
    Some(previous.saturating_sub(choice.tokens))
}
