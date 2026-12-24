//! Standard text-token rates in USD per million, checked 2026-12-24.
//! https://developers.openai.com/api/docs/pricing
//! Historical models use the standard rates on their individual model pages.
use crate::token_usage::Tokens;

pub const DATE: &str = "2026-12-24";

pub fn estimate(model: &str, tokens: Tokens, request: bool) -> Option<f64> {
    // Dated snapshots have the same base-model rates.
    let base = model
        .rsplit_once('-')
        .and_then(|(prefix, day)| {
            let (prefix, month) = prefix.rsplit_once('-')?;
            let (prefix, year) = prefix.rsplit_once('-')?;
            (year.len() == 4
                && month.len() == 2
                && day.len() == 2
                && [year, month, day]
                    .iter()
                    .all(|s| s.bytes().all(|b| b.is_ascii_digit())))
            .then_some(prefix)
        })
        .unwrap_or(model);
    let (input, cached, output, long, writes) = match base {
        "gpt-6.3-astra" | "gpt-6.2-astra" => (8.0, 0.40, 40.0, true, true),
        "gpt-6.2-sol" | "gpt-6.1-sol" => (2.0, 0.10, 10.0, true, true),
        "gpt-6.1-terra" => (1.0, 0.05, 5.0, true, true),
        "gpt-6-luna" => (0.10, 0.01, 0.50, true, true),
        "gpt-6-astra" => (10.0, 1.0, 50.0, true, true),
        "gpt-6-sol" => (2.0, 0.20, 10.0, true, true),
        "gpt-5.6" | "gpt-5.6-sol" => (5.0, 0.50, 30.0, true, true),
        "gpt-5.6-terra" => (2.0, 0.20, 12.0, true, true),
        "gpt-5.6-luna" => (0.20, 0.02, 1.20, true, true),
        "gpt-5.5" => (5.0, 0.50, 30.0, true, false),
        "gpt-5.5-pro" | "gpt-5.4-pro" => (30.0, 30.0, 180.0, true, false),
        "gpt-5.4" => (2.50, 0.25, 15.0, true, false),
        "gpt-5.4-mini" => (0.75, 0.075, 4.50, false, false),
        "gpt-5.4-nano" => (0.20, 0.02, 1.25, false, false),
        "gpt-5.3-codex" | "gpt-5.2" | "gpt-5.2-codex" => (1.75, 0.175, 14.0, false, false),
        "gpt-5" | "gpt-5-codex" | "gpt-5.1" | "gpt-5.1-codex" | "gpt-5.1-codex-max" => {
            (1.25, 0.125, 10.0, false, false)
        }
        "gpt-5-mini" | "gpt-5.1-codex-mini" => (0.25, 0.025, 2.0, false, false),
        "gpt-5-nano" => (0.05, 0.005, 0.40, false, false),
        _ => return None,
    };
    let (input_multiplier, output_multiplier) = if long && request && tokens.input > 272_000 {
        (2.0, 1.5)
    } else {
        (1.0, 1.0)
    };
    let cache = tokens.cached.min(tokens.input);
    let write = if writes {
        tokens.write.min(tokens.input - cache)
    } else {
        0
    };
    // Local logs report total cache writes without the TTL split. Use the 30-minute rate.
    Some(
        ((tokens.input - cache - write) as f64 * input
            + cache as f64 * cached
            + write as f64 * input * 1.25)
            * input_multiplier
            / 1e6
            + tokens.output as f64 * output * output_multiplier / 1e6,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cached_and_reasoning_are_not_charged_twice() {
        let tokens = Tokens {
            input: 1_000_000,
            cached: 900_000,
            output: 100_000,
            reasoning: 80_000,
            ..Tokens::default()
        };
        assert!((estimate("gpt-6.2-sol", tokens, true).unwrap() - 2.08).abs() < 1e-8);
        assert!(estimate("codex-auto-review", tokens, true).is_none());
    }
}
