//! Shared flags for unsaved deterministic signals. The archive compiles the
//! regular expressions and validates raw rules, including kinds newer than us.
use clap::{ArgMatches, Args, Command, Error, FromArgMatches, error::ErrorKind};
use serde::Serialize;
use serde_json::Value;

use super::{finite, threshold};

pub(super) fn raw_rule(text: &str) -> std::result::Result<Value, String> {
    let rule: Value = serde_json::from_str(text).map_err(|e| format!("invalid JSON: {e}"))?;
    if !rule.is_object() {
        return Err("expected a JSON object".into());
    }
    Ok(rule)
}

pub(super) fn nonempty(text: &str) -> std::result::Result<String, &'static str> {
    if text.trim().is_empty() {
        return Err("expected a nonempty value");
    }
    Ok(text.to_owned())
}

pub(super) fn bounded<const MAX: usize>(text: &str) -> Result<String, String> {
    if text.chars().count() > MAX {
        return Err(format!("expected at most {MAX} characters"));
    }
    Ok(nonempty(text)?)
}

const KINDS: [&str; 7] = [
    "event_match",
    "trace_metric",
    "retry_loop",
    "cache_thrash",
    "secret_in_prompt",
    "scope_drift",
    "latency_spike",
];

// Build the wire value while parsing so incompatible options fail before
// loading a saved archive or making a request to check the local server.
#[derive(Serialize)]
pub(crate) struct Rule(Value);

impl Args for Rule {
    fn augment_args(cmd: Command) -> Command {
        RuleFlags::augment_args(cmd)
    }

    fn augment_args_for_update(cmd: Command) -> Command {
        RuleFlags::augment_args_for_update(cmd)
    }
}

impl FromArgMatches for Rule {
    fn from_arg_matches(matches: &ArgMatches) -> Result<Self, Error> {
        let flags = RuleFlags::from_arg_matches(matches)?;
        for kind in KINDS {
            if matches.contains_id(kind) && flags.kind.as_deref() != Some(kind) {
                return Err(Error::raw(
                    ErrorKind::ArgumentConflict,
                    format!("Use --kind {kind} with its flags. Supply --rule-json on its own."),
                ));
            }
        }
        flags
            .build()
            .map(Self)
            .map_err(|why| Error::raw(ErrorKind::ValueValidation, why))
    }

    fn update_from_arg_matches(&mut self, matches: &ArgMatches) -> Result<(), Error> {
        *self = Self::from_arg_matches(matches)?;
        Ok(())
    }
}

#[derive(Args, Serialize)]
#[command(groups(KINDS.map(|kind| clap::ArgGroup::new(kind).multiple(true))))]
#[command(group(clap::ArgGroup::new("rule").required(true).args(["kind", "rule_json"])))]
struct RuleFlags {
    #[arg(long, value_name = "JSON", value_parser = raw_rule)]
    #[serde(skip)]
    rule_json: Option<Value>,
    #[arg(long, value_parser = KINDS)]
    kind: Option<String>,

    #[arg(group = "event_match", long = "event-kind", value_name = "K",
        value_parser = ["user_msg", "assistant_msg", "thinking", "tool_call", "tool_result",
            "error", "usage", "system", "summary"])]
    event_kinds: Option<Vec<String>>,
    #[arg(group = "event_match", long = "tool", value_name = "REGEX", value_parser = bounded::<256>)]
    tool_name: Option<String>,
    #[arg(group = "event_match", long, value_parser = ["error", "ok"])]
    tool_status: Option<String>,
    #[arg(group = "event_match", long = "pattern", value_name = "REGEX", value_parser = bounded::<1000>)]
    text_pattern: Option<String>,
    #[arg(group = "event_match", long, value_parser = clap::value_parser!(u32).range(1..=1000))]
    min_matches: Option<u32>,

    #[arg(group = "trace_metric", long, required_if_eq("kind", "trace_metric"),
        value_parser = ["cost_usd", "input_tokens", "output_tokens", "cache_read_tokens",
            "tool_call_count", "error_count", "duration_ms", "primary_model", "harness"])]
    metric: Option<String>,
    #[arg(group = "trace_metric", long, required_if_eq("kind", "trace_metric"),
        value_parser = ["gt", "gte", "lt", "lte", "eq", "neq", "contains", "matches"])]
    op: Option<String>,
    #[arg(group = "trace_metric", long, required_if_eq("kind", "trace_metric"), value_parser = nonempty)]
    value: Option<String>,
    #[arg(group = "trace_metric", long, value_name = "REGEX", value_parser = bounded::<256>)]
    repo_pattern: Option<String>,
    #[arg(group = "trace_metric", long, value_parser = nonempty)]
    harness: Option<String>,

    #[arg(group = "retry_loop", long, value_parser = clap::value_parser!(u32).range(2..=1000))]
    min_consecutive: Option<u32>,
    #[arg(group = "cache_thrash", long, value_parser = clap::value_parser!(i64).range(0..))]
    min_input_tokens: Option<i64>,
    #[arg(group = "cache_thrash", long, value_parser = threshold)]
    max_cache_ratio: Option<f64>,
    #[arg(group = "secret_in_prompt", long, value_parser = clap::value_parser!(i64).range(1..))]
    min_redactions: Option<i64>,
    #[arg(group = "scope_drift", long, required_if_eq("kind", "scope_drift"), value_parser = bounded::<1000>)]
    paths: Option<String>,
    #[arg(group = "latency_spike", long, value_parser = clap::value_parser!(i64).range(0..))]
    max_ttft_ms: Option<i64>,
    #[arg(group = "latency_spike", long, value_parser = clap::value_parser!(i64).range(0..))]
    max_duration_ms: Option<i64>,
}

impl RuleFlags {
    fn build(self) -> Result<Value, &'static str> {
        if let Some(raw) = self.rule_json {
            return Ok(raw);
        }
        let mut rule =
            serde_json::to_value(&self).map_err(|_| "Could not encode the signal rule.")?;
        if let Value::Object(fields) = &mut rule {
            fields.retain(|_, v| !v.is_null());
        }
        match self.kind.as_deref() {
            Some("event_match")
                if self.event_kinds.is_none()
                    && self.tool_name.is_none()
                    && self.tool_status.is_none()
                    && self.text_pattern.is_none() =>
            {
                return Err("event_match needs --event-kind, --tool, --tool-status or --pattern.");
            }
            Some("latency_spike")
                if self.max_ttft_ms.is_none() && self.max_duration_ms.is_none() =>
            {
                return Err("latency_spike needs --max-ttft-ms or --max-duration-ms.");
            }
            Some("trace_metric") => {
                let op = self.op.as_deref().unwrap_or_default();
                let value = self.value.as_deref().unwrap_or_default();
                if matches!(self.metric.as_deref(), Some("harness" | "primary_model")) {
                    if !matches!(op, "eq" | "neq" | "contains" | "matches") {
                        return Err("A text metric needs --op eq, neq, contains or matches.");
                    }
                    if value.chars().count() > 256 {
                        return Err("A text metric takes at most 256 characters in --value.");
                    }
                } else {
                    if matches!(op, "contains" | "matches") {
                        return Err("A numeric metric needs --op gt, gte, lt, lte, eq or neq.");
                    }
                    // Keep whole counts exact, including integers larger than 2^53.
                    rule["value"] = if let Ok(n) = value.parse::<u64>() {
                        n.into()
                    } else {
                        finite(value)
                            .ok()
                            .filter(|&n| n >= 0.0)
                            .ok_or(
                                "A numeric metric needs a finite, nonnegative number in --value.",
                            )?
                            .into()
                    };
                }
            }
            _ => {}
        }
        Ok(rule)
    }
}
