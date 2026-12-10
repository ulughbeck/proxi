//! models.dev prices, copied into each attempt so historical estimates stay fixed.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Tokens {
    /// Total input, including cache reads and writes, for all wire formats.
    pub input: Option<u64>,
    /// Total output, including reasoning. Reasoning must not be charged a second time.
    pub output: Option<u64>,
    pub cache_read: Option<u64>,
    pub cache_write: Option<u64>,
    /// Part of the output, for Claude reported only with its token-count beta.
    pub reasoning: Option<u64>,
    pub cache_write_1h: Option<u64>,
    /// Web searches, which are charged per search on top of tokens: Anthropic's count, or OpenAI's finished calls.
    pub web_search: Option<u64>,
}

/// The usage object in an upstream body or event, whichever API it came from.
pub fn usage(value: &Value) -> &Value {
    if value["usageMetadata"].is_object() {
        &value["usageMetadata"]
    } else if value["usage"].is_object() {
        &value["usage"]
    } else if value["response"]["usage"].is_object() {
        &value["response"]["usage"]
    } else {
        &value["message"]["usage"]
    }
}

impl Tokens {
    pub fn observe(&mut self, format: crate::ir::Upstream, value: &Value) {
        let usage = usage(value);
        let (input, output, read, write, reasoning, one_hour) = match format {
            crate::ir::Upstream::Claude => {
                // Compaction and server-tool loops report each sampling pass in `iterations`, and the top-level
                // counts leave some passes out, so the passes are summed in their place, as LiteLLM does.
                let passes = usage["iterations"].as_array().filter(|passes| !passes.is_empty());
                let total = |passes: &[Value], pick: &dyn Fn(&Value) -> Option<u64>| {
                    passes.iter().filter_map(pick).fold(0u64, u64::saturating_add)
                };
                let count = |name: &str| match passes {
                    Some(passes) => Some(total(passes, &|pass| pass[name].as_u64())),
                    None => usage[name].as_u64(),
                };
                let read = count("cache_read_input_tokens");
                let write = count("cache_creation_input_tokens");
                let input = count("input_tokens")
                    .map(|n| n.saturating_add(read.unwrap_or(0)).saturating_add(write.unwrap_or(0)));
                let thinking = |usage: &Value| usage["output_tokens_details"]["thinking_tokens"].as_u64();
                // A sum is only known when every pass reports its part.
                let thinking = match passes {
                    Some(passes) if passes.iter().all(|pass| thinking(pass).is_some()) => {
                        Some(total(passes, &thinking))
                    }
                    Some(_) => None,
                    None => thinking(usage),
                };
                let one_hour = match passes {
                    Some(passes) if passes.iter().any(|pass| pass["cache_creation"].is_object()) => {
                        Some(total(passes, &|pass| pass["cache_creation"]["ephemeral_1h_input_tokens"].as_u64()))
                    }
                    _ => usage["cache_creation"]["ephemeral_1h_input_tokens"].as_u64(),
                };
                (input, count("output_tokens"), read, write, thinking, one_hour)
            }
            crate::ir::Upstream::Chat => (
                usage["prompt_tokens"].as_u64(),
                usage["completion_tokens"].as_u64(),
                usage["prompt_tokens_details"]["cached_tokens"].as_u64(),
                usage["prompt_tokens_details"]["cache_write_tokens"].as_u64(),
                usage["completion_tokens_details"]["reasoning_tokens"].as_u64(),
                None,
            ),
            crate::ir::Upstream::Responses => (
                usage["input_tokens"].as_u64(),
                usage["output_tokens"].as_u64(),
                usage["input_tokens_details"]["cached_tokens"].as_u64(),
                None,
                usage["output_tokens_details"]["reasoning_tokens"].as_u64(),
                None,
            ),
            crate::ir::Upstream::Gemini => {
                // Tokens read from tool results count as input. Reference: CLIProxyAPI bd5ec531.
                let prompt = usage["promptTokenCount"]
                    .as_u64()
                    .map(|count| count.saturating_add(usage["toolUsePromptTokenCount"].as_u64().unwrap_or(0)));
                let reasoning = usage["thoughtsTokenCount"].as_u64();
                let output = usage["candidatesTokenCount"]
                    .as_u64()
                    .map(|count| count.saturating_add(reasoning.unwrap_or(0)))
                    .or_else(|| {
                        usage["totalTokenCount"]
                            .as_u64()
                            .zip(prompt)
                            .map(|(total, prompt)| total.saturating_sub(prompt))
                    });
                (prompt, output, usage["cachedContentTokenCount"].as_u64(), None, reasoning, None)
            }
        };
        let web_search = match format {
            crate::ir::Upstream::Responses => responses_web_searches(value),
            _ => usage["server_tool_use"]["web_search_requests"].as_u64(),
        };
        for (to, from) in [
            (&mut self.input, input),
            (&mut self.output, output),
            (&mut self.cache_read, read),
            (&mut self.cache_write, write),
            (&mut self.reasoning, reasoning),
            (&mut self.cache_write_1h, one_hour),
            (&mut self.web_search, web_search),
        ] {
            if let Some(from) = from {
                *to = Some(to.unwrap_or(0).max(from));
            }
        }
    }
}

/// OpenAI reports no search count, so the finished `web_search_call` items in the response output are counted, once
/// per ID. Reference: CLIProxyAPI 82deffb9, applyResponsesOutputItemSliceUsage.
fn responses_web_searches(value: &Value) -> Option<u64> {
    let output = value["response"]["output"].as_array().or_else(|| value["output"].as_array())?;
    let mut seen = std::collections::BTreeSet::new();
    let count = output
        .iter()
        .filter(|item| item["type"] == "web_search_call")
        .filter(|item| !matches!(item["status"].as_str(), Some("failed" | "in_progress")))
        .filter(|item| item["id"].as_str().is_none_or(|id| seen.insert(id)))
        .count();
    Some(count as u64)
}

/// How the upstream served a request, where that changes its price.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Service {
    pub service_tier: Option<String>,
    /// Anthropic's fast mode, charged at a multiple of the standard rates.
    pub speed: Option<String>,
    /// Where Anthropic ran the request. Keeping inference in the US costs more.
    pub inference_geo: Option<String>,
}

impl Service {
    /// The request's own choices, until the upstream reports what it did.
    pub fn requested(body: &Value) -> Self {
        let mut service = Self::default();
        service.set(body["service_tier"].as_str(), body["speed"].as_str(), body["inference_geo"].as_str());
        service
    }

    /// OpenAI reports the tier on the response; Anthropic reports the tier, speed, and region in `usage`.
    pub fn observe(&mut self, response: &Value, value: &Value) {
        let usage = usage(value);
        let tier = response["service_tier"].as_str().or_else(|| usage["service_tier"].as_str());
        self.set(tier, usage["speed"].as_str(), usage["inference_geo"].as_str());
    }

    fn set(&mut self, tier: Option<&str>, speed: Option<&str>, geo: Option<&str>) {
        for (to, from) in [(&mut self.service_tier, tier), (&mut self.speed, speed), (&mut self.inference_geo, geo)] {
            if let Some(from) = from {
                *to = Some(from.chars().filter(|c| !c.is_control()).take(64).collect());
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Price {
    pub provider: String,
    pub model: String,
    pub fetched_at: i64,
    /// USD per million tokens, exactly as models.dev supplied it (including tier definitions).
    pub cost: Value,
}

impl Price {
    /// The cost in USD, or `None` when a rate it needs is unknown. models.dev's base prices do not establish batch,
    /// flex, priority, fast-mode, regional, one-hour cache-write, or per-search rates, so a request that used any
    /// of them has no estimate rather than a low one.
    pub fn estimate(&self, usage: &Tokens, service: &Service) -> Option<f64> {
        let standard = |value: &Option<String>, defaults: &[&str]| {
            value.as_deref().is_none_or(|value| defaults.contains(&value.to_ascii_lowercase().as_str()))
        };
        if !standard(&service.service_tier, &["auto", "default", "standard"])
            || !standard(&service.speed, &["standard"])
            || !standard(&service.inference_geo, &["global", "not_available"])
            || usage.cache_write_1h.unwrap_or(0) > 0
            || usage.web_search.unwrap_or(0) > 0
        {
            return None;
        }
        let input = usage.input?;
        let output = usage.output?;
        let mut cost = &self.cost;
        if let Some(tiers) = self.cost["tiers"].as_array() {
            let tier = tiers
                .iter()
                .filter(|tier| tier["tier"]["type"] == "context")
                .filter_map(|tier| Some((tier["tier"]["size"].as_u64()?, tier)))
                .filter(|(size, _)| input > *size)
                .max_by_key(|(size, _)| *size);
            if let Some((_, tier)) = tier {
                cost = tier;
            }
        } else if input > 200_000 && self.cost["context_over_200k"].is_object() {
            cost = &self.cost["context_over_200k"];
        }
        let read = usage.cache_read.unwrap_or(0);
        let write = usage.cache_write.unwrap_or(0);
        let uncached = input.checked_sub(read.checked_add(write)?)?;
        let reasoning_rate = cost["reasoning"].as_f64();
        let reasoning = if reasoning_rate.is_some_and(|rate| cost["output"].as_f64() != Some(rate)) {
            if output == 0 { 0 } else { usage.reasoning? }
        } else {
            0
        };
        let visible_output = output.checked_sub(reasoning)?;
        let mut total = 0.0;
        for (tokens, name) in [
            (uncached, "input"),
            (visible_output, "output"),
            (reasoning, "reasoning"),
            (read, "cache_read"),
            (write, "cache_write"),
        ] {
            if tokens > 0 {
                let rate = cost[name].as_f64()?;
                if !rate.is_finite() || rate < 0.0 {
                    return None;
                }
                total += tokens as f64 * rate / 1_000_000.0;
            }
        }
        total.is_finite().then_some(total)
    }
}

pub type Catalog = BTreeMap<String, Price>;

pub fn catalog(value: &Value, fetched_at: i64) -> Catalog {
    let mut prices = Catalog::new();
    for provider in ["openai", "anthropic", "google", "openrouter"] {
        if let Some(models) = value[provider]["models"].as_object() {
            for (model, entry) in models {
                if entry["cost"].is_object() {
                    prices.insert(
                        format!("{provider}/{model}"),
                        Price {
                            provider: provider.into(),
                            model: model.clone(),
                            fetched_at,
                            cost: entry["cost"].clone(),
                        },
                    );
                }
            }
        }
    }
    prices
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::ir::Upstream;

    #[test]
    fn claude_iterations_replace_the_top_level_counts() {
        // A compaction pass and the message pass. The top-level counts are the message pass alone.
        let usage = json!({"usage":{
            "input_tokens":40,"output_tokens":20,"cache_read_input_tokens":100,"cache_creation_input_tokens":10,
            "cache_creation":{"ephemeral_1h_input_tokens":0},
            "output_tokens_details":{"thinking_tokens":5},
            "server_tool_use":{"web_search_requests":0},
            "iterations":[
                {"type":"compaction","input_tokens":1000,"output_tokens":300,"output_tokens_details":{"thinking_tokens":0}},
                {"type":"message","input_tokens":40,"output_tokens":20,"cache_read_input_tokens":100,
                 "cache_creation_input_tokens":10,"cache_creation":{"ephemeral_1h_input_tokens":0},
                 "output_tokens_details":{"thinking_tokens":5}}
            ]
        }});
        let mut tokens = Tokens::default();
        tokens.observe(Upstream::Claude, &usage);
        assert_eq!(tokens.input, Some(1150));
        assert_eq!(tokens.output, Some(320));
        assert_eq!((tokens.cache_read, tokens.cache_write, tokens.cache_write_1h), (Some(100), Some(10), Some(0)));
        assert_eq!(tokens.reasoning, Some(5));
        // A stream's earlier events report less, and the larger totals stay.
        tokens.observe(Upstream::Claude, &json!({"message":{"usage":{"input_tokens":40,"output_tokens":1}}}));
        assert_eq!((tokens.input, tokens.output), (Some(1150), Some(320)));

        let price = Price {
            provider: "anthropic".into(),
            model: "claude-sonnet-4-6".into(),
            fetched_at: 0,
            cost: json!({"input":3,"output":15,"cache_read":0.3,"cache_write":3.75}),
        };
        let cost = price.estimate(&tokens, &Service::default()).unwrap();
        let expected = (1040.0 * 3.0 + 320.0 * 15.0 + 100.0 * 0.3 + 10.0 * 3.75) / 1_000_000.0;
        assert!((cost - expected).abs() < 1e-12, "{cost} != {expected}");

        // Thinking is only known when every pass reports it.
        let mut partial = Tokens::default();
        let mut usage = usage;
        usage["usage"]["iterations"][0].as_object_mut().unwrap().remove("output_tokens_details");
        partial.observe(Upstream::Claude, &usage);
        assert_eq!(partial.reasoning, None);
        assert_eq!(partial.output, Some(320));
    }

    #[test]
    fn claude_usage_without_iterations_is_read_from_the_top_level() {
        let mut tokens = Tokens::default();
        let usage = json!({"usage":{"input_tokens":40,"output_tokens":20,"cache_read_input_tokens":100,
            "cache_creation":{"ephemeral_1h_input_tokens":7},"iterations":[]}});
        tokens.observe(Upstream::Claude, &usage);
        assert_eq!((tokens.input, tokens.output, tokens.cache_read), (Some(140), Some(20), Some(100)));
        assert_eq!((tokens.cache_write, tokens.cache_write_1h), (None, Some(7)));
    }
}
