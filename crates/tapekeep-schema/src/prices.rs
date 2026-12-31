use std::fmt;

use chrono::{DateTime, Datelike, NaiveDate, Timelike, Utc, Weekday};
use serde_json::Value;

use crate::observability::span_cost;
use crate::{HarnessKind, token_count};

pub const PRICES_AS_OF: &str = "2026-12-22";

const PER_TOKEN: f64 = 1.0 / 1_000_000.0;

#[derive(Clone, Copy)]
struct Price {
    names: &'static [&'static str],
    input: f64,
    output: f64,
    cache_read: f64,
    has_priced_writes: bool,
    has_fast_mode: bool,
    long: Option<LongPrompt>,
    half_price_until: Option<(i32, u32, u32)>,
    has_peak_hours: bool,
}

#[derive(Clone, Copy)]
struct LongPrompt {
    over_prompt_tokens: i64,
    input: f64,
    output: f64,
}

const fn price(names: &'static [&'static str], input: f64, cache_read: f64, output: f64) -> Price {
    Price {
        names,
        input,
        output,
        cache_read,
        has_priced_writes: false,
        has_fast_mode: false,
        long: None,
        half_price_until: None,
        has_peak_hours: false,
    }
}

impl Price {
    const fn claude(mut self) -> Self {
        self.has_priced_writes = true;
        self
    }

    const fn fast(mut self) -> Self {
        self.has_fast_mode = true;
        self
    }

    const fn long(mut self, over: i64, input: f64, output: f64) -> Self {
        self.long = Some(LongPrompt {
            over_prompt_tokens: over,
            input,
            output,
        });
        self
    }

    const fn half_price_until(mut self, year: i32, month: u32, day: u32) -> Self {
        self.half_price_until = Some((year, month, day));
        self
    }

    const fn peak_hours(mut self) -> Self {
        self.has_peak_hours = true;
        self
    }
}

const PRICES: &[Price] = &[
    // why: Anthropic's list, read 2026-12-22 at https://platform.claude.com/docs/en/about-claude/pricing
    price(&["claude-fable-5-2", "claude-mythos-5-2"], 8.0, 0.20, 40.0)
        .claude()
        .fast(),
    price(&["claude-fable-5-1", "claude-mythos-5-1"], 10.0, 0.25, 50.0).claude(),
    price(&["claude-fable-5", "claude-mythos-5"], 10.0, 1.0, 50.0).claude(),
    price(&["claude-opus-5-6", "claude-opus-5-5"], 4.0, 0.20, 20.0)
        .claude()
        .fast(),
    price(&["claude-opus-5"], 5.0, 0.50, 25.0).claude().fast(),
    price(
        &[
            "claude-opus-4-8",
            "claude-opus-4-7",
            "claude-opus-4-6",
            "claude-opus-4-5",
            "claude-opus-4-5-20251101",
        ],
        5.0,
        0.50,
        25.0,
    )
    .claude(),
    price(
        &["claude-opus-4-1-20250805", "claude-opus-4-20250514"],
        15.0,
        1.50,
        75.0,
    )
    .claude(),
    price(&["claude-sonnet-5-6", "claude-sonnet-5-5"], 2.0, 0.10, 10.0).claude(),
    price(&["claude-sonnet-5"], 2.0, 0.20, 10.0).claude(),
    price(
        &[
            "claude-sonnet-4-6",
            "claude-sonnet-4-5",
            "claude-sonnet-4-5-20250929",
            "claude-sonnet-4-20250514",
        ],
        3.0,
        0.30,
        15.0,
    )
    .claude(),
    price(&["claude-haiku-5-5"], 0.10, 0.01, 0.50)
        .claude()
        .long(100_000, 5.0, 5.0),
    price(
        &["claude-haiku-4-5", "claude-haiku-4-5-20251001"],
        1.0,
        0.10,
        5.0,
    )
    .claude(),
    // why: OpenAI's list, read 2026-12-22 at https://developers.openai.com/api/docs/pricing and, for models gone from it, their own pages under /api/docs/models
    price(&["gpt-6.3-astra", "gpt-6.2-astra"], 8.0, 0.40, 40.0).long(272_000, 2.0, 1.5),
    price(&["gpt-6-astra"], 10.0, 1.0, 50.0).long(272_000, 2.0, 1.5),
    price(&["gpt-6.2-sol", "gpt-6.1-sol"], 2.0, 0.10, 10.0).long(272_000, 2.0, 1.5),
    price(&["gpt-6-sol"], 2.0, 0.20, 10.0).long(272_000, 2.0, 1.5),
    price(&["gpt-6.1-terra"], 1.0, 0.05, 5.0).long(272_000, 2.0, 1.5),
    price(&["gpt-6-luna"], 0.10, 0.01, 0.50).long(272_000, 2.0, 1.5),
    price(&["gpt-5.6-sol"], 5.0, 0.50, 30.0).long(272_000, 2.0, 1.5),
    price(&["gpt-5.6-terra"], 2.0, 0.20, 12.0).long(272_000, 2.0, 1.5),
    price(&["gpt-5.6-luna"], 0.20, 0.02, 1.20).long(272_000, 2.0, 1.5),
    price(&["gpt-5.5", "gpt-5.5-2026-04-23"], 5.0, 0.50, 30.0).long(272_000, 2.0, 1.5),
    price(&["gpt-5.4", "gpt-5.4-2026-03-05"], 2.50, 0.25, 15.0).long(272_000, 2.0, 1.5),
    price(
        &["gpt-5.4-mini", "gpt-5.4-mini-2026-03-17"],
        0.75,
        0.075,
        4.50,
    ),
    price(
        &["gpt-5.4-nano", "gpt-5.4-nano-2026-03-17"],
        0.20,
        0.02,
        1.25,
    ),
    price(
        &[
            "gpt-5.3-codex",
            "gpt-5.2-codex",
            "gpt-5.2",
            "gpt-5.2-2025-12-11",
        ],
        1.75,
        0.175,
        14.0,
    ),
    price(
        &[
            "gpt-5.1",
            "gpt-5.1-2025-11-13",
            "gpt-5.1-codex",
            "gpt-5.1-codex-max",
            "gpt-5",
            "gpt-5-2025-08-07",
            "gpt-5-codex",
        ],
        1.25,
        0.125,
        10.0,
    ),
    price(
        &["gpt-5.1-codex-mini", "gpt-5-mini", "gpt-5-mini-2025-08-07"],
        0.25,
        0.025,
        2.0,
    ),
    price(&["gpt-5-nano", "gpt-5-nano-2025-08-07"], 0.05, 0.005, 0.40),
    price(&["gpt-4.1", "gpt-4.1-2025-04-14"], 2.0, 0.50, 8.0),
    price(
        &["gpt-4.1-mini", "gpt-4.1-mini-2025-04-14"],
        0.40,
        0.10,
        1.60,
    ),
    price(
        &["gpt-4.1-nano", "gpt-4.1-nano-2025-04-14"],
        0.10,
        0.025,
        0.40,
    ),
    price(&["gpt-4o", "gpt-4o-2024-08-06"], 2.50, 1.25, 10.0),
    price(
        &["gpt-4o-mini", "gpt-4o-mini-2024-07-18"],
        0.15,
        0.075,
        0.60,
    ),
    price(&["o1", "o1-2024-12-17"], 15.0, 7.50, 60.0),
    price(&["o3", "o3-2025-04-16"], 2.0, 0.50, 8.0),
    price(&["o3-mini", "o3-mini-2025-01-31"], 1.10, 0.55, 4.40),
    price(&["o4-mini", "o4-mini-2025-04-16"], 1.10, 0.275, 4.40),
    price(&["codex-mini-latest"], 1.50, 0.375, 6.0),
    // why: Google's list, read 2026-12-22 at https://ai.google.dev/gemini-api/docs/pricing
    price(&["gemini-4-carbon"], 4.0, 0.20, 20.0),
    price(&["gemini-4-neon"], 3.0, 0.15, 15.0),
    price(&["gemini-helium", "gemini-4-hydrogen"], 1.50, 0.075, 7.50),
    price(&["gemini-3.8-flash", "gemini-3.6-flash"], 1.50, 0.15, 7.50)
        .half_price_until(2026, 12, 31),
    price(&["gemini-3.5-flash-lite"], 0.30, 0.03, 2.50),
    price(&["gemini-3.1-flash-lite"], 0.25, 0.025, 1.50),
    price(
        &[
            "gemini-3.1-pro-preview",
            "gemini-3.1-pro-preview-customtools",
        ],
        2.0,
        0.20,
        12.0,
    )
    .long(200_000, 2.0, 1.5),
    price(&["gemini-3-flash-preview"], 0.50, 0.05, 3.0),
    price(&["gemini-2.5-flash-lite"], 0.10, 0.01, 0.40),
    // why: xAI's list, read 2026-12-22 at https://docs.grok.com/developers/pricing; the higher price starts at 200,000 prompt tokens, not after them
    price(&["grok-4.7", "grok-4.6"], 2.0, 0.50, 6.0).long(199_999, 2.0, 2.0),
    price(&["grok-4.5"], 2.0, 0.30, 6.0).long(199_999, 2.0, 2.0),
    price(
        &[
            "grok-4.3",
            "grok-4.20-multi-agent-0309",
            "grok-4.20-0309-reasoning",
            "grok-4.20-0309-non-reasoning",
        ],
        1.25,
        0.20,
        2.50,
    )
    .long(199_999, 2.0, 2.0),
    // why: DeepSeek's off-peak list, read 2026-12-22 at https://api-docs.deepseek.com/quick_start/pricing
    price(
        &[
            "deepseek-flash",
            "deepseek-v4-flash",
            "deepseek-v4-flash-vision-exp",
        ],
        0.15,
        0.003,
        0.60,
    )
    .peak_hours(),
    price(&["deepseek-v4-pro"], 0.66, 0.022, 1.98).peak_hours(),
];

#[derive(Debug, Clone, Default)]
pub struct Request {
    pub at: DateTime<Utc>,
    pub input: i64,
    pub output: i64,
    pub cache_read: i64,
    pub write_5m: i64,
    pub write_1h: i64,
    pub write_unknown: i64,
    pub is_fast: bool,
    pub is_us_only: bool,
    pub may_be_several: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Cost {
    pub usd: f64,
    pub cache_saved_usd: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LeftOut {
    UnknownModel,
    CacheWrite,
    PromptLength,
    FastMode,
    ServiceTier,
    CachedPart,
    Thinking,
}

impl LeftOut {
    pub fn id(self) -> &'static str {
        match self {
            Self::UnknownModel => "unknown_model",
            Self::CacheWrite => "cache_write",
            Self::PromptLength => "prompt_length",
            Self::FastMode => "fast_mode",
            Self::ServiceTier => "service_tier",
            Self::CachedPart => "cached_part",
            Self::Thinking => "thinking",
        }
    }
}

impl fmt::Display for LeftOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::UnknownModel => "of models without a known price",
            Self::CacheWrite => "written to a cache (no price without knowing for how long)",
            Self::PromptLength => "in totals (long prompts cost more, their length is not logged)",
            Self::FastMode => "in fast mode (no list price for this model)",
            Self::ServiceTier => "at a special service tier",
            Self::CachedPart => "from tools that don't log which part was cached",
            Self::Thinking => "of thinking (may already be in the output)",
        })
    }
}

fn find(model: &str) -> Option<&'static Price> {
    PRICES.iter().find(|p| p.names.contains(&model))
}

pub fn cost_of(model: &str, r: &Request) -> Result<Cost, LeftOut> {
    let p = find(model).ok_or(LeftOut::UnknownModel)?;
    if r.is_fast && !p.has_fast_mode {
        return Err(LeftOut::FastMode);
    }
    let prompt = r.input + r.cache_read + r.write_5m + r.write_1h + r.write_unknown;
    let (mut on_input, mut on_output) = (1.0, 1.0);
    if let Some(long) = p.long.filter(|l| prompt > l.over_prompt_tokens) {
        if r.may_be_several {
            return Err(LeftOut::PromptLength);
        }
        (on_input, on_output) = (long.input, long.output);
    }
    let mut on_all = PER_TOKEN;
    if r.is_fast {
        on_all *= 2.0;
    }
    if r.is_us_only {
        on_all *= 1.1;
    }
    if p.has_peak_hours && is_deepseek_peak(r.at) {
        on_all *= 2.0;
    }
    let until = p
        .half_price_until
        .and_then(|(y, m, d)| NaiveDate::from_ymd_opt(y, m, d));
    if until.is_some_and(|day| r.at.date_naive() <= day) {
        on_all *= 0.5;
    }
    let input = p.input * on_input * on_all;
    let cache_read = p.cache_read * on_input * on_all;
    let writes = if p.has_priced_writes {
        // why: Anthropic charges 1.25 times the input price for five minutes and twice for an hour
        input * (r.write_5m as f64 * 1.25 + r.write_1h as f64 * 2.0)
    } else {
        0.0
    };
    Ok(Cost {
        usd: r.input as f64 * input
            + r.cache_read as f64 * cache_read
            + writes
            + r.output as f64 * p.output * on_output * on_all,
        cache_saved_usd: r.cache_read as f64 * (input - cache_read),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Thinking {
    InOutput,
    Apart,
    Unclear,
}

pub type Tokens = [i64; 5];

// why: what a tool's own log says about one request, beyond the token counts, decides whether and how it can be priced
#[derive(Debug, Clone)]
pub struct Logged {
    pub write_5m: i64,
    pub write_1h: i64,
    pub is_fast: bool,
    pub is_us_only: bool,
    pub may_be_several: bool,
    pub has_special_tier: bool,
    pub hides_cached_part: bool,
    pub thinking: Thinking,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Priced {
    pub cost: Cost,
    pub unpriced_writes: i64,
    pub unclear_thinking: i64,
}

pub fn needs_raw_log(harness: HarnessKind) -> bool {
    matches!(harness, HarnessKind::ClaudeCode | HarnessKind::Copilot)
}

impl Logged {
    pub fn of(harness: HarnessKind, dedup_key: &str, raw_json: &str) -> Self {
        let raw: Value = if needs_raw_log(harness) {
            serde_json::from_str(raw_json).unwrap_or_default()
        } else {
            Value::Null
        };
        let logged = &raw["message"]["usage"];
        let writes = &logged["cache_creation"];
        let has_calls_apart = match harness {
            HarnessKind::Goose => !dedup_key.contains(":totals:"),
            HarnessKind::Copilot => raw["type"] == "session.usage_record",
            HarnessKind::Aider | HarnessKind::Grok => false,
            _ => true,
        };
        Self {
            write_5m: token_count(writes["ephemeral_5m_input_tokens"].as_i64()),
            write_1h: token_count(writes["ephemeral_1h_input_tokens"].as_i64()),
            is_fast: logged["speed"] == "fast",
            is_us_only: logged["inference_geo"] == "us",
            may_be_several: !has_calls_apart,
            has_special_tier: logged["service_tier"]
                .as_str()
                .is_some_and(|tier| !matches!(tier, "" | "standard")),
            hides_cached_part: harness == HarnessKind::Cursor
                || (harness == HarnessKind::Copilot
                    && !matches!(
                        raw["type"].as_str(),
                        Some("session.usage_record" | "session.shutdown")
                    )),
            thinking: match harness {
                HarnessKind::GeminiCli | HarnessKind::OpenCode => Thinking::Apart,
                HarnessKind::Codex => Thinking::InOutput,
                _ => Thinking::Unclear,
            },
        }
    }

    pub fn price(&self, model: &str, at: DateTime<Utc>, tokens: Tokens) -> Result<Priced, LeftOut> {
        let [input, output, cache_read, cache_write, thinking] = tokens.map(|n| n.max(0));
        let (write_5m, write_1h) = (self.write_5m.max(0), self.write_1h.max(0));
        let request = Request {
            at,
            input,
            output: match self.thinking {
                Thinking::Apart => output + thinking,
                Thinking::InOutput | Thinking::Unclear => output,
            },
            cache_read,
            write_5m,
            write_1h,
            write_unknown: (cache_write - write_5m - write_1h).max(0),
            is_fast: self.is_fast,
            is_us_only: self.is_us_only,
            may_be_several: self.may_be_several,
        };
        let cost = cost_of(model, &request)?;
        if self.has_special_tier {
            return Err(LeftOut::ServiceTier);
        }
        if self.hides_cached_part {
            return Err(LeftOut::CachedPart);
        }
        Ok(Priced {
            cost,
            unpriced_writes: request.write_unknown,
            unclear_thinking: match self.thinking {
                Thinking::Unclear => thinking,
                Thinking::Apart | Thinking::InOutput => 0,
            },
        })
    }
}

pub fn estimate_usage(
    harness: HarnessKind,
    model: &str,
    at: DateTime<Utc>,
    tokens: Tokens,
    dedup_key: &str,
    raw_json: &str,
) -> Option<f64> {
    if find(model).is_none() || tokens.iter().all(|n| *n <= 0) {
        return None;
    }
    let priced = Logged::of(harness, dedup_key, raw_json)
        .price(model, at, tokens)
        .ok()?;
    span_cost(Some(priced.cost.usd))
}

pub fn has_price(model: &str) -> bool {
    find(model).is_some()
}

// why: Chinese public holidays are off-peak too, but the page gives no dates; they count as peak here
fn is_deepseek_peak(at: DateTime<Utc>) -> bool {
    !matches!(at.weekday(), Weekday::Sat | Weekday::Sun) && matches!(at.hour(), 1..=3 | 6..=9)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, HashSet};
    use std::path::{Path, PathBuf};

    use super::*;

    const M: i64 = 1_000_000;

    fn at(time: &str) -> DateTime<Utc> {
        time.parse().unwrap()
    }

    fn request(input: i64, cache_read: i64, output: i64) -> Request {
        Request {
            at: at("2026-12-22T12:00:00Z"),
            input,
            cache_read,
            output,
            ..Request::default()
        }
    }

    #[track_caller]
    fn costs(model: &str, r: &Request, usd: f64) {
        let got = cost_of(model, r).unwrap().usd;
        assert!((got - usd).abs() < 1e-9, "{model}: {got}, expected {usd}");
    }

    #[test]
    fn anthropic_with_both_kinds_of_cache_writes_fast_mode_and_us_only() {
        let all = Request {
            write_5m: M,
            write_1h: M,
            ..request(M, M, M)
        };
        costs("claude-opus-5-6", &all, 4.0 + 0.20 + 5.0 + 8.0 + 20.0);
        costs(
            "claude-opus-4-5-20251101",
            &all,
            5.0 + 0.50 + 6.25 + 10.0 + 25.0,
        );
        costs(
            "claude-opus-4-1-20250805",
            &all,
            15.0 + 1.50 + 18.75 + 30.0 + 75.0,
        );
        costs("claude-sonnet-5-6", &all, 2.0 + 0.10 + 2.50 + 4.0 + 10.0);
        costs("claude-fable-5-2", &all, 8.0 + 0.20 + 10.0 + 16.0 + 40.0);
        let fast = Request {
            is_fast: true,
            ..request(M, 0, M)
        };
        costs("claude-opus-5-6", &fast, 8.0 + 40.0);
        assert_eq!(cost_of("claude-sonnet-5-6", &fast), Err(LeftOut::FastMode));
        let us_only = Request {
            is_us_only: true,
            ..request(M, 0, 0)
        };
        costs("claude-opus-5-6", &us_only, 4.4);
        let saved = cost_of("claude-opus-5-6", &request(0, M, 0)).unwrap();
        assert!((saved.cache_saved_usd - 3.80).abs() < 1e-9);
    }

    #[test]
    fn a_long_prompt_costs_more_and_cached_tokens_count_towards_its_length() {
        costs("claude-haiku-5-5", &request(100_000, 0, M), 0.01 + 0.50);
        costs("claude-haiku-5-5", &request(100_000, M, 0), 0.05 + 0.05);
        costs("gpt-6.2-sol", &request(272_000, 0, M), 0.544 + 10.0);
        costs("gpt-6.2-sol", &request(M, M, M), 4.0 + 0.20 + 15.0);
        costs(
            "gemini-3.1-pro-preview",
            &request(200_000, 0, M),
            0.40 + 12.0,
        );
        costs(
            "gemini-3.1-pro-preview",
            &request(M, M, M),
            4.0 + 0.40 + 18.0,
        );
        let total = Request {
            may_be_several: true,
            ..request(M, 0, M)
        };
        assert_eq!(cost_of("gpt-6.2-sol", &total), Err(LeftOut::PromptLength));
        costs("claude-opus-5-6", &total, 24.0);
    }

    #[test]
    fn xai_charges_double_from_200_000_prompt_tokens_on() {
        costs(
            "grok-4.7",
            &request(99_999, 100_000, M),
            0.199998 + 0.05 + 6.0,
        );
        costs(
            "grok-4.7",
            &request(100_000, 100_000, M),
            0.40 + 0.10 + 12.0,
        );
        costs("grok-4.6", &request(M, M, M), 4.0 + 1.0 + 12.0);
        costs("grok-4.5", &request(M, M, M), 4.0 + 0.60 + 12.0);
        costs("grok-4.3", &request(M, M, M), 2.50 + 0.40 + 5.0);
        let build = cost_of("grok-build", &request(M, 0, 0));
        assert_eq!(build, Err(LeftOut::UnknownModel));
    }

    #[test]
    fn openai_google_and_deepseek() {
        costs("gpt-5-codex", &request(M, M, M), 1.25 + 0.125 + 10.0);
        costs("o4-mini-2025-04-16", &request(M, M, M), 1.10 + 0.275 + 4.40);
        costs("gemini-4-neon", &request(M, M, M), 3.0 + 0.15 + 15.0);
        let mut flash = request(M, M, M);
        costs("gemini-3.8-flash", &flash, 0.75 + 0.075 + 3.75);
        flash.at = at("2027-01-01T00:00:00Z");
        costs("gemini-3.8-flash", &flash, 1.50 + 0.15 + 7.50);
        let mut deepseek = request(M, M, M);
        for (time, times) in [
            ("2026-12-22T00:59:59Z", 1.0),
            ("2026-12-22T01:00:00Z", 2.0),
            ("2026-12-22T04:00:00Z", 1.0),
            ("2026-12-22T09:59:59Z", 2.0),
            ("2026-12-20T09:00:00Z", 1.0),
        ] {
            deepseek.at = at(time);
            costs("deepseek-v4-pro", &deepseek, times * (0.66 + 0.022 + 1.98));
        }
    }

    #[test]
    fn a_name_that_is_not_listed_exactly_has_no_price() {
        for model in [
            "claude-opus-6",
            "claude-opus-4-5-20260101",
            "anthropic/claude-opus-5-6",
            "Claude-Opus-5-6",
            "gpt-5-unheard-of",
            "",
        ] {
            let got = cost_of(model, &request(M, 0, 0));
            assert_eq!(got, Err(LeftOut::UnknownModel), "{model}");
        }
    }

    #[test]
    fn an_estimate_needs_a_known_model_tokens_and_a_log_that_hides_nothing() {
        let noon = at("2026-12-22T12:00:00Z");
        let estimate = |harness, model: &str, tokens, key: &str, raw: &str| {
            estimate_usage(harness, model, noon, tokens, key, raw)
        };
        let claude = HarnessKind::ClaudeCode;
        let opus = "claude-opus-5-6";
        let near = |got: Option<f64>, usd: f64| {
            assert!((got.unwrap() - usd).abs() < 1e-9, "{got:?}, expected {usd}");
        };
        near(estimate(claude, opus, [M, M, M, 0, 0], "k", "{}"), 24.2);
        let writes = r#"{"message":{"usage":{"cache_creation":{"ephemeral_5m_input_tokens":1000000,"ephemeral_1h_input_tokens":1000000}}}}"#;
        near(
            estimate(claude, opus, [0, 0, 0, 2 * M, 0], "k", writes),
            13.0,
        );
        let batch = r#"{"message":{"usage":{"service_tier":"batch"}}}"#;
        for (harness, model, tokens, key, raw) in [
            (claude, "model-1", [M, M, 0, 0, 0], "k", "{}"),
            (claude, opus, [0; 5], "k", "{}"),
            (claude, opus, [M, M, 0, 0, 0], "k", batch),
            (HarnessKind::Cursor, opus, [M, M, 0, 0, 0], "k", "{}"),
            (
                HarnessKind::Goose,
                "gpt-6.2-sol",
                [M, 0, 0, 0, 0],
                "goose:s:totals:1",
                "{}",
            ),
        ] {
            let got = estimate(harness, model, tokens, key, raw);
            assert_eq!(got, None, "{harness:?} {model} {raw}");
        }
        near(
            estimate(
                HarnessKind::GeminiCli,
                "gemini-4-neon",
                [0, M, 0, 0, M],
                "k",
                "",
            ),
            30.0,
        );
        near(
            estimate(HarnessKind::Codex, "gpt-6.2-sol", [0, M, 0, 0, M], "k", ""),
            10.0,
        );
    }

    #[test]
    fn no_model_is_listed_twice() {
        let mut seen = HashSet::new();
        for name in PRICES.iter().flat_map(|p| p.names) {
            assert!(seen.insert(name), "{name}");
        }
    }

    fn files_in(dir: &Path, found: &mut Vec<PathBuf>) {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                files_in(&path, found);
            } else {
                found.push(path);
            }
        }
    }

    #[test]
    fn every_model_in_our_recordings_has_a_price_or_a_reason_why_not() {
        const NO_PRICE: &[(&str, &str)] = &[
            ("mock", "the pretend model of our test machines"),
            ("Rig/mock", "the same"),
            ("customendpoint/Rig/mock", "the same"),
            ("gemini-2.5-pro", "Google's price page no longer lists it"),
            (
                "gemini-4-neon-high",
                "Antigravity's own name, on no price page",
            ),
        ];
        const KEYS: &[&str] = &[
            "model",
            "modelId",
            "modelID",
            "model_id",
            "model_name",
            "resolvedModel",
            "selectedModel",
        ];
        let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        let mut files = Vec::new();
        for dir in [
            "tapekeep-cli/tests/fixtures",
            "tapekeep-export/tests/fixtures",
            "tapekeep-harnesses/testdata",
            "tapekeep-harnesses/tests/fixtures",
        ] {
            files_in(&crates.join(dir), &mut files);
        }
        let mut named: BTreeMap<String, PathBuf> = BTreeMap::new();
        for file in files {
            let bytes = std::fs::read(&file).unwrap();
            let text = String::from_utf8_lossy(&bytes);
            let mut quoted = text.split('"').skip(1);
            while let Some(key) = quoted.next() {
                if KEYS.contains(&key)
                    && quoted.next().is_some_and(|between| between.trim() == ":")
                    && let Some(model) = quoted.next()
                    && !model.starts_with('<')
                {
                    named.insert(model.to_string(), file.clone());
                }
            }
        }
        assert!(named.contains_key("claude-opus-5-6"), "found {named:?}");
        let excused: BTreeSet<&str> = NO_PRICE.iter().map(|(name, _)| *name).collect();
        for (model, file) in &named {
            assert!(
                find(model).is_some() != excused.contains(model.as_str()),
                "{model} in {} needs a price in PRICES or a reason in NO_PRICE, not both",
                file.display()
            );
        }
        for name in excused {
            assert!(
                named.contains_key(name),
                "{name} is in no recording any more"
            );
        }
    }
}
