//! Model pricing (`pricing`).

use pokeagent_server::pricing::{ModelRate, cost_for, rate_for};
use pokeagent_server::types::TokenUsage;

/// Any instant safely after the Sonnet 5 introductory window closes
/// (`Date.UTC(2026, 9, 1)`, 2026-10-01T00:00:00Z).
const AFTER_INTRO: i64 = 1_790_812_800_000;
/// Any instant safely inside the Sonnet 5 introductory window
/// (`Date.UTC(2026, 5, 1)`, 2026-06-01T00:00:00Z).
const DURING_INTRO: i64 = 1_780_272_000_000;

fn rate(input: f64, output: f64) -> Option<ModelRate> {
    Some(ModelRate { input, output })
}

fn usage(input: u64, output: u64, cache_read: u64, cache_write: u64) -> TokenUsage {
    TokenUsage {
        input,
        output,
        cache_read,
        cache_write,
    }
}

fn assert_close(actual: Option<f64>, expected: f64) {
    // bun's `toBeCloseTo(expected, 6)`.
    let actual = actual.expect("a known model has a cost");
    assert!(
        (actual - expected).abs() < 0.5e-6,
        "expected {actual} to be close to {expected}"
    );
}

#[test]
fn the_intro_window_instants_are_the_dates_the_typescript_names() {
    use chrono::{TimeZone, Utc};
    assert_eq!(
        Utc.with_ymd_and_hms(2026, 10, 1, 0, 0, 0)
            .unwrap()
            .timestamp_millis(),
        AFTER_INTRO
    );
    assert_eq!(
        Utc.with_ymd_and_hms(2026, 6, 1, 0, 0, 0)
            .unwrap()
            .timestamp_millis(),
        DURING_INTRO
    );
}

mod rate_for_fn {
    use super::*;

    #[test]
    fn resolves_each_known_family_from_its_exact_model_id() {
        assert_eq!(
            rate_for(Some("claude-fable-5"), AFTER_INTRO),
            rate(10.0, 50.0)
        );
        assert_eq!(
            rate_for(Some("claude-opus-5"), AFTER_INTRO),
            rate(5.0, 25.0)
        );
        assert_eq!(
            rate_for(Some("claude-sonnet-4-6"), AFTER_INTRO),
            rate(3.0, 15.0)
        );
        assert_eq!(
            rate_for(Some("claude-haiku-4-5"), AFTER_INTRO),
            rate(1.0, 5.0)
        );
    }

    #[test]
    fn matches_on_family_substring_so_dated_and_bedrock_style_ids_resolve() {
        assert_eq!(
            rate_for(Some("claude-opus-4-6"), AFTER_INTRO),
            rate(5.0, 25.0)
        );
        assert_eq!(
            rate_for(Some("us.anthropic.claude-opus-4-7-v1:0"), AFTER_INTRO),
            rate(5.0, 25.0)
        );
        assert_eq!(
            rate_for(Some("claude-sonnet-4-20250514"), AFTER_INTRO),
            rate(3.0, 15.0)
        );
    }

    #[test]
    fn applies_sonnet_5_intro_pricing_only_inside_its_window() {
        assert_eq!(
            rate_for(Some("claude-sonnet-5"), DURING_INTRO),
            rate(2.0, 10.0)
        );
        assert_eq!(
            rate_for(Some("claude-sonnet-5"), AFTER_INTRO),
            rate(3.0, 15.0)
        );
        // The promotion is Sonnet-5-specific — 4.6 bills the standard rate throughout.
        assert_eq!(
            rate_for(Some("claude-sonnet-4-6"), DURING_INTRO),
            rate(3.0, 15.0)
        );
    }

    #[test]
    fn returns_null_for_unknown_empty_and_undefined_model_ids() {
        assert_eq!(rate_for(None, AFTER_INTRO), None);
        assert_eq!(rate_for(Some(""), AFTER_INTRO), None);
        assert_eq!(rate_for(Some("gpt-5-codex"), AFTER_INTRO), None);
    }
}

mod cost_for_fn {
    use super::*;

    #[test]
    fn prices_each_token_bucket_at_its_own_multiplier() {
        // 1M input @ $5, 1M output @ $25, 1M cache read @ 0.1x input, 1M cache write @ 1.25x input.
        let cost = cost_for(
            Some("claude-opus-5"),
            &usage(1_000_000, 1_000_000, 1_000_000, 1_000_000),
            AFTER_INTRO,
        );
        assert_close(cost, 5.0 + 25.0 + 0.5 + 6.25);
    }

    #[test]
    fn scales_linearly_below_a_million_tokens() {
        let cost = cost_for(
            Some("claude-haiku-4-5"),
            &usage(500_000, 0, 0, 0),
            AFTER_INTRO,
        );
        assert_close(cost, 0.5);
    }

    #[test]
    fn is_zero_not_null_for_a_known_model_with_no_tokens() {
        assert_eq!(
            cost_for(Some("claude-opus-5"), &usage(0, 0, 0, 0), AFTER_INTRO),
            Some(0.0)
        );
    }

    #[test]
    fn returns_null_for_an_unknown_model_rather_than_pricing_it_at_zero() {
        assert_eq!(cost_for(None, &usage(100, 100, 0, 0), AFTER_INTRO), None);
        assert_eq!(
            cost_for(Some("some-other-llm"), &usage(100, 100, 0, 0), AFTER_INTRO),
            None
        );
    }
}
