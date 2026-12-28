use crate::memory_profile::history_settings;

const MARKERS: [&str; 4] = ["=== P1 ===", "=== P2 ===", "=== P3 ===", "=== P4 ==="];

pub(crate) type Forms = [Option<String>; 4];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReplyError {
    Markers,
    Citation,
    RequiredForms,
}

impl std::fmt::Display for ReplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Markers => "expected four non-empty forms under their exact markers, in order",
            Self::Citation => "a message range is outside the stretch or inverted",
            Self::RequiredForms => "no usable P4 or no usable longer form",
        })
    }
}

#[derive(Debug)]
pub(crate) struct InitialReply<'a> {
    forms: [&'a str; 4],
    lengths: [usize; 4],
    first: i64,
    last: i64,
}

/// This check precedes length handling: even a body that won't be stored may
/// not cite a message outside the stretch.
pub(crate) fn parse(text: &str, first: i64, last: i64) -> Result<InitialReply<'_>, ReplyError> {
    let sections = sections(text);
    if sections.len() != 4
        || sections
            .iter()
            .enumerate()
            .any(|(index, &(marker, body))| marker != index || body.is_empty())
    {
        return Err(ReplyError::Markers);
    }
    let forms = std::array::from_fn(|i| sections[i].1);
    if !forms.iter().all(|body| valid_citations(body, first, last)) {
        return Err(ReplyError::Citation);
    }
    Ok(InitialReply {
        forms,
        lengths: forms.map(|body| body.chars().count()),
        first,
        last,
    })
}

impl InitialReply<'_> {
    pub(crate) fn over_lengths(&self) -> [Option<usize>; 4] {
        let limits = history_settings().accepted;
        std::array::from_fn(|i| (self.lengths[i] > limits[i]).then_some(self.lengths[i]))
    }

    pub(crate) fn over_instruction(&self) -> Option<String> {
        let asked = history_settings().asked;
        let lines: Vec<_> = self
            .over_lengths()
            .into_iter()
            .enumerate()
            .filter_map(|(i, size)| {
                size.map(|size| {
                    format!(
                        "P{} is {} characters; the limit is {}.",
                        i + 1,
                        commas(size),
                        commas(asked[i])
                    )
                })
            })
            .collect();
        (!lines.is_empty()).then(|| lines.join("\n"))
    }

    /// The offline history lab passes no rewrite. The background writer
    /// passes at most one; a failed rewrite leaves the in-limit forms untouched.
    pub(crate) fn finish(self, rewritten: Option<&str>) -> Result<Forms, ReplyError> {
        let over = self.over_lengths();
        let limits = history_settings().accepted;
        let mut replacements = [None; 4];
        if let Some(text) = rewritten {
            // Ignore unnamed sections altogether. An incomplete or invalid
            // rewrite of the named set is not a source of replacement forms.
            let mut valid = true;
            for (i, body) in sections(text)
                .into_iter()
                .filter(|(i, _)| over[*i].is_some())
            {
                valid &= replacements[i].is_none()
                    && !body.is_empty()
                    && valid_citations(body, self.first, self.last);
                replacements[i] = Some(body);
            }
            if !valid
                || over
                    .iter()
                    .zip(replacements)
                    .any(|(size, body)| size.is_some() && body.is_none())
            {
                replacements = [None; 4];
            }
        }
        let forms = std::array::from_fn(|i| {
            if over[i].is_none() {
                Some(self.forms[i].to_owned())
            } else {
                replacements[i]
                    .filter(|body| body.chars().count() <= limits[i])
                    .map(str::to_owned)
            }
        });
        if forms[3].is_none() || forms[..3].iter().all(Option::is_none) {
            return Err(ReplyError::RequiredForms);
        }
        Ok(forms)
    }
}

fn sections(text: &str) -> Vec<(usize, &str)> {
    let mut sections = Vec::new();
    let mut active = None;
    let mut offset = 0;
    for line in text.split_inclusive('\n') {
        let marker = line
            .strip_suffix('\n')
            .map_or(line, |line| line.strip_suffix('\r').unwrap_or(line));
        let start: usize = offset;
        offset += line.len();
        if let Some(index) = MARKERS.iter().position(|&m| m == marker) {
            if let Some((previous, body_start)) = active.replace((index, offset)) {
                sections.push((previous, text[body_start..start].trim()));
            }
        }
    }
    if let Some((index, body_start)) = active {
        sections.push((index, text[body_start..].trim()));
    }
    sections
}

fn valid_citations(body: &str, first: i64, last: i64) -> bool {
    // Parentheses explicitly identify a citation. A bare range that ends
    // before the stretch may instead be a count, so keep accepting those.
    static CITATION: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\(\s*([0-9]+)-([0-9]+)\s*\)").unwrap());
    if !CITATION.captures_iter(body).all(|range| {
        range[2].parse::<i64>().is_ok_and(|end| {
            end <= last
                && range[1]
                    .parse::<i64>()
                    .is_ok_and(|start| (first..=end).contains(&start))
        })
    }) {
        return false;
    }
    // A whole run of these characters is one candidate or none. This skips
    // both halves of a date or dotted version range without consuming the
    // punctuation between two independent citations.
    body.split(|c: char| !(c.is_ascii_digit() || matches!(c, '.' | '-')))
        .all(|piece| {
            let Some((start, end)) = piece.split_once('-') else {
                return true;
            };
            let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
            if !digits(start) || !digits(end) {
                return true;
            }
            let Ok(end) = end.parse::<i64>() else {
                return false;
            };
            end < first
                || (end <= last
                    && start
                        .parse::<i64>()
                        .is_ok_and(|start| (first..=end).contains(&start)))
        })
}

fn commas(value: usize) -> String {
    let text = value.to_string();
    let mut result = String::with_capacity(text.len() + text.len() / 3);
    for (i, digit) in text.chars().enumerate() {
        if i != 0 && (text.len() - i).is_multiple_of(3) {
            result.push(',');
        }
        result.push(digit);
    }
    result
}
