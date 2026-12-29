//! Read just the amounts and reset that can establish more room at a limit.

use cortexkit_role_budget::SpendLimit;
use mc_db::spend_restrictions::Limit;
use serde::Deserialize;
use serde_json::Value;

pub enum Status {
    TrackerAbsent,
    Reply(Value),
    Unavailable,
}

impl Status {
    pub fn from_reply(bytes: &[u8]) -> Self {
        let Ok(mut reply) = serde_json::from_slice::<Value>(bytes) else {
            return Self::Unavailable;
        };
        if reply.get("error").is_some() {
            return Self::Unavailable;
        }
        match reply.get_mut("result") {
            Some(result) => Self::Reply(result.take()),
            None => Self::Unavailable,
        }
    }

    pub fn releases(&self, limit: &Limit) -> bool {
        match self {
            Self::TrackerAbsent => true,
            Self::Reply(reply) => released(reply, limit) == Some(true),
            Self::Unavailable => false,
        }
    }
}

pub fn refused_limit(limit: &SpendLimit) -> Limit {
    Limit {
        scope: limit.scope.as_str().to_owned(),
        id: limit.id.clone(),
        period: limit.period.as_str().to_owned(),
        resets_at_ms: limit.resets_at_ms,
        room_nanos: limit.limit_nanos.saturating_sub(limit.spent_nanos),
    }
}

#[derive(Deserialize)]
struct Window {
    limit_nanos: Option<u64>,
    resets_at_ms: u64,
    priced_nanos: u64,
    held_nanos: u64,
    estimated_nanos: u64,
}

impl Window {
    fn read(row: &Value, period: &str) -> Option<Self> {
        Self::deserialize(row.get(period)?).ok()
    }

    fn releases(&self, limit: &Limit) -> bool {
        self.limit_nanos.is_none_or(|cap| {
            let spent = self
                .priced_nanos
                .saturating_add(self.held_nanos)
                .saturating_add(self.estimated_nanos);
            self.resets_at_ms > limit.resets_at_ms || cap.saturating_sub(spent) > limit.room_nanos
        })
    }
}

fn released(reply: &Value, limit: &Limit) -> Option<bool> {
    let period = limit.period.as_str();
    let default_field = match period {
        "day" => "day_nanos",
        "month" => "month_nanos",
        _ => return None,
    };
    // Missing rows only mean something on a readable status response.
    let overall = Window::read(reply.get("overall")?, period)?;
    match limit.scope.as_str() {
        "overall" => Some(overall.releases(limit)),
        scope @ ("project" | "sign_in" | "alfonso") => {
            let rows = reply.get(scope)?.as_object()?;
            if let Some(row) = rows.get(limit.id.as_deref()?) {
                return Some(Window::read(row, period)?.releases(limit));
            }
            if scope == "alfonso" {
                match reply
                    .get("alfonso_default")?
                    .as_object()?
                    .get(default_field)
                {
                    None | Some(Value::Null) => Some(true),
                    Some(cap) => {
                        let room = cap.as_u64()?;
                        Some(overall.resets_at_ms > limit.resets_at_ms || room > limit.room_nanos)
                    }
                }
            } else {
                Some(true)
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests;
