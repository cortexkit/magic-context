use cortexkit_role_tool_display::{
    canonical_body, schema::validate_detail, validate_write, DisplayLimits, DisplayWrite,
    DISPLAY_WRITE, MAX_WRITE_FRAME_BYTES,
};
use serde_json::Value;
use subc_protocol::{HEADER_LEN, MAX_DELIVERED_FRAME_LEN};

use super::{object, wire::Request, Body};
use crate::tool_views::detail::Cut;

const MAX_FRAME: usize = if (MAX_WRITE_FRAME_BYTES as usize) < MAX_DELIVERED_FRAME_LEN {
    MAX_WRITE_FRAME_BYTES as usize
} else {
    MAX_DELIVERED_FRAME_LEN
};

fn encode(write: &DisplayWrite) -> Option<Vec<u8>> {
    serde_jcs::to_vec(&Request {
        name: DISPLAY_WRITE,
        arguments: write,
    })
    .ok()
}

pub(super) fn frame(write: &DisplayWrite, limits: &DisplayLimits) -> Option<Vec<u8>> {
    validate_write(write, limits).ok()?;
    let body = encode(write)?;
    (body.len() + HEADER_LEN < MAX_FRAME).then_some(body)
}

pub(super) fn detail_budget(empty: &DisplayWrite, limits: &DisplayLimits) -> Option<usize> {
    // Replace the empty object's two bytes with the actual detail, leaving
    // one byte below the complete frame limit.
    let overhead = encode(empty)?.len() + HEADER_LEN - 2;
    Some((limits.max_detail_bytes as usize).min(MAX_FRAME.checked_sub(overhead + 1)?))
}

/// In the typed search detail the hit and its projected group are one item;
/// all other detail shapes have independent top-level item lists.
pub(super) fn cut_detail(body: &Body, paired: bool, max_bytes: usize) -> Option<Body> {
    validate_detail(body).ok()?;
    let fits =
        |candidate: &Body| canonical_body(candidate).is_ok_and(|bytes| bytes.len() <= max_bytes);
    if fits(body) {
        return Some(body.clone());
    }

    let arrays: Vec<_> = body
        .iter()
        .filter_map(|(key, value)| value.as_array().map(|items| (key, items)))
        .collect();
    let total = if paired {
        match arrays.as_slice() {
            [(_, left), (_, right)] if left.len() == right.len() => left.len(),
            _ => return None,
        }
    } else {
        arrays.iter().map(|(_, items)| items.len()).sum()
    };
    if total == 0 {
        return None;
    }
    // An earlier cut with no count means the true total is unknown. A new
    // exact cut must not turn a lower bound into a claimed total.
    let prior = if body.contains_key("truncated") {
        body.get("omittedItems").and_then(Value::as_u64)
    } else {
        Some(0)
    };
    let base: Body = body
        .iter()
        .filter(|(key, value)| {
            !value.is_array()
                && !matches!(key.as_str(), "truncated" | "omittedItems" | "omittedBytes")
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();

    let mut smallest = 0;
    let mut largest = total - 1;
    let mut best = None;
    // Keeping one more item cannot shrink the frame: it adds JSON bytes, and
    // omittedItems can lose at most one digit. Search the fitting prefix.
    while smallest <= largest {
        let keep = smallest + (largest - smallest) / 2;
        let count = prior.and_then(|prior| prior.checked_add((total - keep) as u64));
        let mut candidate = base.clone();
        candidate.extend(object(Cut::new(count, None))?);
        let mut left = keep;
        for (key, items) in &arrays {
            let take = left.min(items.len());
            if take > 0 {
                candidate.insert((*key).clone(), Value::Array(items[..take].to_vec()));
            }
            if !paired {
                left -= take;
            }
        }
        if fits(&candidate) {
            best = Some(candidate);
            smallest = keep + 1;
        } else if keep == 0 {
            break;
        } else {
            largest = keep - 1;
        }
    }
    best
}
