//! Provider spelling for model-family rules, not for routes or account identity.

pub(crate) fn provider_family(provider: &str) -> &str {
    match provider {
        "anthropic-platform" => "anthropic",
        "openai-platform" => "openai",
        other => other,
    }
}
