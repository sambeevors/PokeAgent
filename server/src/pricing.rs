//! Dollar pricing for Claude models, in USD per million tokens.
//!
//! Upstream deliberately reported token COUNTS only, on the grounds that
//! pricing drifts with every model generation. That reasoning is sound, so the
//! table below is built to be cheap to maintain rather than exhaustive:
//!
//!   - Rates are keyed by model FAMILY (a substring of the model id), not by
//!     exact id, so `claude-opus-5`, `claude-opus-4-8` and a Bedrock-style
//!     `us.anthropic.claude-opus-4-7-v1:0` all resolve without new entries.
//!   - An unknown family returns `None` rather than 0. Callers must treat that
//!     as "cost unknown" and say so in the UI — silently pricing an unknown
//!     model at zero is how a dashboard ends up lying about spend.
//!
//! Cache multipliers follow the published ratios: cache READS bill at 0.1x the
//! input rate, cache WRITES at 1.25x (the 5-minute TTL). The JSONL reports a
//! single `cache_creation_input_tokens` bucket with no TTL breakdown, so 1h-TTL
//! writes (2x) are under-counted.

use crate::types::TokenUsage;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelRate {
    /// USD per million uncached input tokens.
    pub input: f64,
    /// USD per million output tokens.
    pub output: f64,
}

/// Cache reads bill at 0.1x the model's input rate.
pub const CACHE_READ_MULTIPLIER: f64 = 0.1;
/// Cache writes bill at 1.25x the input rate for the default 5-minute TTL.
pub const CACHE_WRITE_MULTIPLIER: f64 = 1.25;

/// Family substrings checked in order, so more specific keys must come first
/// (`opus-4-6` before `opus`). Matching is done on the lowercased model id.
const FAMILY_RATES: [(&str, ModelRate); 5] = [
    // Fable / Mythos tier.
    ("fable", rate(10.0, 50.0)),
    ("mythos", rate(10.0, 50.0)),
    // Opus tier — 5, 4.8, 4.7 and 4.6 all price identically.
    ("opus", rate(5.0, 25.0)),
    // Sonnet tier. Sonnet 5 has promotional pricing (see SONNET_5_INTRO below);
    // this is the standard rate every other Sonnet bills at.
    ("sonnet", rate(3.0, 15.0)),
    // Haiku tier.
    ("haiku", rate(1.0, 5.0)),
];

const fn rate(input: f64, output: f64) -> ModelRate {
    ModelRate { input, output }
}

/// Sonnet 5 launched with introductory pricing that expires at the end of
/// 2026-08-31 UTC, after which it reverts to the standard Sonnet rate. Encoded
/// with its expiry so the table doesn't quietly over-report spend the day the
/// promotion lapses.
const SONNET_5_INTRO: ModelRate = rate(2.0, 10.0);
/// First instant at which intro pricing no longer applies (2026-09-01T00:00:00Z).
pub const SONNET_5_INTRO_EXPIRES_AT: i64 = 1_788_220_800_000;

/// Look up the per-million-token rate for a model id. Returns `None` when the
/// id is absent or belongs to a family this table doesn't know, which callers
/// must propagate as "unknown" rather than zero.
///
/// `now` is a parameter so the Sonnet 5 intro-pricing boundary is testable.
pub fn rate_for(model: Option<&str>, now: i64) -> Option<ModelRate> {
    let id = model.filter(|m| !m.is_empty())?.to_lowercase();
    if id.contains("sonnet") && id.contains("-5") && now < SONNET_5_INTRO_EXPIRES_AT {
        return Some(SONNET_5_INTRO);
    }
    FAMILY_RATES
        .iter()
        .find(|(key, _)| id.contains(key))
        .map(|&(_, family)| family)
}

/// Cost in USD for one usage record on a given model. Returns `None` when the
/// model is unknown — the caller decides whether that makes the whole
/// session's cost unknown or merely partial.
pub fn cost_for(model: Option<&str>, usage: &TokenUsage, now: i64) -> Option<f64> {
    let rate = rate_for(model, now)?;
    let per_token = |per_million: f64| per_million / 1_000_000.0;
    Some(
        usage.input as f64 * per_token(rate.input)
            + usage.output as f64 * per_token(rate.output)
            + usage.cache_read as f64 * per_token(rate.input) * CACHE_READ_MULTIPLIER
            + usage.cache_write as f64 * per_token(rate.input) * CACHE_WRITE_MULTIPLIER,
    )
}
