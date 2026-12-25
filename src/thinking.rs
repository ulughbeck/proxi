//! One reasoning model for every wire format. Reference: CLIProxyAPI internal/thinking.
//!
//! Formats parse their reasoning fields into [`Thinking`]. [`resolve`] fits that intent to the
//! model's capabilities, as its upstream lists them, and [`write()`] renders it in the upstream format.
//! Native requests keep their own fields unless the model name carries a suffix such as `(high)`.

use serde_json::{Value, json};

use crate::ir::Upstream;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Level {
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl Level {
    const ALL: [Level; 6] = [Level::Minimal, Level::Low, Level::Medium, Level::High, Level::XHigh, Level::Max];

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| text.trim().eq_ignore_ascii_case(level.as_str()))
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Level::Minimal => "minimal",
            Level::Low => "low",
            Level::Medium => "medium",
            Level::High => "high",
            Level::XHigh => "xhigh",
            Level::Max => "max",
        }
    }

    /// Token budget for budget-only models.
    pub fn budget(self) -> u32 {
        match self {
            Level::Minimal => 512,
            Level::Low => 1024,
            Level::Medium => 8192,
            Level::High => 24_576,
            Level::XHigh => 32_768,
            Level::Max => 128_000,
        }
    }

    /// Effort level for level-only models. Budgets above the high threshold are `xhigh`.
    pub fn from_budget(budget: u32) -> Self {
        match budget {
            0..=512 => Level::Minimal,
            513..=1024 => Level::Low,
            1025..=8192 => Level::Medium,
            8193..=24_576 => Level::High,
            _ => Level::XHigh,
        }
    }
}

/// Requested reasoning, independent of wire format.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Thinking {
    Off,
    /// Let the model decide how much to think.
    Auto,
    Level(Level),
    Budget(u32),
}

impl Thinking {
    /// An OpenAI `reasoning.effort` or `reasoning_effort` value.
    pub fn from_effort(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "none" => Some(Thinking::Off),
            "auto" => Some(Thinking::Auto),
            other => Level::parse(other).map(Thinking::Level),
        }
    }

    /// A model-name suffix: a level, `none`, `auto`, `-1`, or a token budget.
    pub fn from_suffix(text: &str) -> Option<Self> {
        match text.trim() {
            "-1" => Some(Thinking::Auto),
            "0" => Some(Thinking::Off),
            text => text.parse::<u32>().ok().map(Thinking::Budget).or_else(|| Self::from_effort(text)),
        }
    }

    /// Anthropic `thinking` and `output_config.effort`.
    pub fn from_claude(body: &Value) -> Option<Self> {
        let effort = body["output_config"]["effort"].as_str().and_then(Self::from_effort);
        match body["thinking"]["type"].as_str() {
            // `between_tools` is how Sonnet 5.5 turns thinking off.
            Some("disabled" | "between_tools") => Some(Thinking::Off),
            Some("adaptive") => Some(effort.unwrap_or(Thinking::Auto)),
            Some("enabled") => match body["thinking"]["budget_tokens"].as_u64() {
                Some(0) => Some(Thinking::Off),
                Some(budget) => Some(Thinking::Budget(budget.min(u32::MAX as u64) as u32)),
                None => Some(effort.unwrap_or(Thinking::Auto)),
            },
            _ => effort,
        }
    }

    /// The OpenAI effort name for this intent, if it has one.
    pub fn effort(self) -> Option<&'static str> {
        match self {
            Thinking::Off => Some("none"),
            Thinking::Auto => None,
            Thinking::Level(level) => Some(level.as_str()),
            Thinking::Budget(0) => Some("none"),
            Thinking::Budget(budget) => Some(Level::from_budget(budget).as_str()),
        }
    }
}

/// Strips a trailing `(effort)` or `(budget)`: `gpt-6-astra(high)` or `claude-opus-5-5(16000)`.
/// An unrecognized suffix is removed without setting reasoning.
pub fn split_suffix(model: &str) -> (String, Option<Thinking>) {
    let model = model.trim();
    if let Some(open) = model.rfind('(')
        && open > 0
        && let Some(inner) = model[open + 1..].strip_suffix(')')
    {
        return (model[..open].to_string(), Thinking::from_suffix(inner));
    }
    (model.to_string(), None)
}

/// A model's reasoning controls, from the `thinking` object of its entry in `crate::models`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Support {
    pub min: u32,
    pub max: u32,
    pub zero_allowed: bool,
    pub dynamic_allowed: bool,
    /// Token budgets remain available on models that also accept effort levels.
    pub budget_allowed: bool,
    /// The model turns thinking off with `between_tools` rather than `disabled`.
    pub between_tools: bool,
    /// Effort levels, lowest first. Empty for budget-only models.
    pub levels: Vec<Level>,
}

impl Support {
    fn from_entry(value: &Value) -> Option<Self> {
        let value = value.as_object()?;
        let number = |key: &str| value.get(key).and_then(Value::as_u64).unwrap_or(0).min(u32::MAX as u64) as u32;
        let flag = |key: &str| value.get(key).and_then(Value::as_bool).unwrap_or(false);
        let mut levels = value
            .get("levels")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|level| level.as_str().and_then(Level::parse))
            .collect::<Vec<_>>();
        levels.sort();
        Some(Self {
            min: number("min"),
            max: number("max"),
            zero_allowed: flag("zero_allowed"),
            dynamic_allowed: flag("dynamic_allowed"),
            budget_allowed: flag("budget_allowed"),
            between_tools: value.get("disable_type").and_then(Value::as_str) == Some("between_tools"),
            levels,
        })
    }

    /// Budget-only models take `budget_tokens`; any others take an effort level.
    pub fn uses_budget(&self) -> bool {
        self.levels.is_empty()
    }

    /// The supported level nearest to `level`, preferring the lower one on a tie.
    pub(crate) fn nearest(&self, level: Level) -> Level {
        // Above `high`, prefer the other high level before stepping down.
        let preferred = match level {
            Level::XHigh => [Level::XHigh, Level::Max],
            Level::Max => [Level::Max, Level::XHigh],
            _ => [level, level],
        };
        if let Some(level) = preferred.into_iter().find(|level| self.levels.contains(level)) {
            return level;
        }
        let distance = |candidate: &Level| (*candidate as i8 - level as i8).abs();
        self.levels.iter().copied().min_by_key(|candidate| (distance(candidate), *candidate)).unwrap_or(level)
    }
}

/// What the upstreams say about a model's reasoning.
#[derive(Debug, Clone, PartialEq)]
pub enum Model {
    /// No list describes it. Intent passes through with only format-level mapping.
    Unknown,
    /// It does not reason.
    Unsupported,
    Known(Support),
}

pub fn model(model: &str) -> Model {
    crate::models::with(model, |entry| match &entry["thinking"] {
        Value::Bool(false) => Model::Unsupported,
        thinking => Support::from_entry(thinking).map_or(Model::Unknown, Model::Known),
    })
    .unwrap_or(Model::Unknown)
}

/// Default Anthropic `max_tokens` when the client gives none. Capped so a non-streamed request stays valid.
pub fn default_max_tokens(model: &str) -> u64 {
    crate::models::with(model, |entry| entry["max_completion_tokens"].as_u64()).flatten().unwrap_or(64_000).min(64_000)
}

/// Fits the intent to the model, as CLIProxyAPI ValidateConfig does for cross-format and suffix requests.
/// Unsupported levels and budgets are clamped rather than rejected. `None` means send no reasoning settings.
pub fn resolve(format: Upstream, thinking: Thinking, model: &str) -> Option<Thinking> {
    let thinking = if thinking == Thinking::Budget(0) { Thinking::Off } else { thinking };
    let support = match self::model(model) {
        // OpenAI has no `max` level, which Claude clients ask for, so an unlisted GPT model gets its highest name.
        Model::Unknown if format == Upstream::Responses && thinking == Thinking::Level(Level::Max) => {
            return Some(Thinking::Level(Level::XHigh));
        }
        Model::Unknown => return Some(thinking),
        Model::Unsupported => return None,
        Model::Known(support) => support,
    };
    let fitted = match thinking {
        Thinking::Off => Thinking::Off,
        Thinking::Auto if support.dynamic_allowed => Thinking::Auto,
        Thinking::Auto if support.uses_budget() => Thinking::Budget(((support.min + support.max) / 2).max(support.min)),
        Thinking::Auto => Thinking::Level(support.nearest(Level::Medium)),
        Thinking::Level(level) if support.uses_budget() => Thinking::Budget(level.budget()),
        Thinking::Level(level) => Thinking::Level(support.nearest(level)),
        Thinking::Budget(budget) if support.uses_budget() || support.budget_allowed => Thinking::Budget(budget),
        Thinking::Budget(budget) => Thinking::Level(support.nearest(Level::from_budget(budget))),
    };
    Some(match fitted {
        Thinking::Budget(budget) if support.max > 0 && support.max >= support.min => {
            Thinking::Budget(budget.clamp(support.min, support.max))
        }
        // An OpenAI model that cannot turn reasoning off runs at its lowest level. A Claude `disabled` is fitted to the
        // model by `normalize_disabled_claude` instead.
        Thinking::Off if !support.zero_allowed && format != Upstream::Claude => match support.levels.first() {
            Some(level) => Thinking::Level(*level),
            None => Thinking::Budget(support.min),
        },
        fitted => fitted,
    })
}

/// Resolves and writes the intent, replacing any reasoning settings already in `body`.
pub fn apply(format: Upstream, body: &mut Value, thinking: Thinking, model: &str) {
    match resolve(format, thinking, model) {
        Some(thinking) => write(format, body, thinking, model),
        None => clear(format, body),
    }
}

fn clear(format: Upstream, body: &mut Value) {
    let Some(object) = body.as_object_mut() else { return };
    match format {
        Upstream::Chat => {
            object.remove("reasoning_effort");
            object.remove("reasoning");
        }
        Upstream::Responses => {
            if let Some(reasoning) = object.get_mut("reasoning").and_then(Value::as_object_mut) {
                reasoning.remove("effort");
            }
        }
        Upstream::Claude => {
            object.remove("thinking");
            remove_claude_effort(object);
        }
        Upstream::Gemini => {
            for gen_key in ["generationConfig", "generation_config"] {
                if let Some(config) = object.get_mut(gen_key).and_then(Value::as_object_mut) {
                    config.remove("thinkingConfig");
                    config.remove("thinking_config");
                }
            }
        }
    }
}

fn remove_claude_effort(object: &mut serde_json::Map<String, Value>) {
    if let Some(config) = object.get_mut("output_config").and_then(Value::as_object_mut) {
        config.remove("effort");
        if config.is_empty() {
            object.remove("output_config");
        }
    }
}

/// Renders resolved intent in one upstream format. Fields unrelated to reasoning are kept.
pub fn write(format: Upstream, body: &mut Value, thinking: Thinking, model: &str) {
    if !body.is_object() {
        return;
    }
    match format {
        Upstream::Chat => {
            let object = body.as_object_mut().expect("checked object");
            object.remove("reasoning_effort");
            match thinking {
                Thinking::Budget(budget) => {
                    if !object.get("reasoning").is_some_and(Value::is_object) {
                        object.insert("reasoning".into(), json!({}));
                    }
                    let reasoning = object.get_mut("reasoning").and_then(Value::as_object_mut).expect("object");
                    reasoning.remove("effort");
                    reasoning.remove("enabled");
                    reasoning.insert("max_tokens".into(), budget.into());
                }
                Thinking::Auto => {
                    // Reference: OpenRouter maps adaptive thinking to reasoning.enabled.
                    if !object.get("reasoning").is_some_and(Value::is_object) {
                        object.insert("reasoning".into(), json!({}));
                    }
                    let reasoning = object.get_mut("reasoning").and_then(Value::as_object_mut).expect("object");
                    reasoning.remove("effort");
                    reasoning.remove("max_tokens");
                    reasoning.insert("enabled".into(), true.into());
                }
                _ => {
                    if let Some(effort) = thinking.effort() {
                        if let Some(reasoning) = object.get_mut("reasoning").and_then(Value::as_object_mut) {
                            reasoning.remove("effort");
                            reasoning.remove("max_tokens");
                            reasoning.remove("enabled");
                            if reasoning.is_empty() {
                                object.remove("reasoning");
                            }
                        } else {
                            object.remove("reasoning");
                        }
                        object.insert("reasoning_effort".into(), effort.into());
                    } else {
                        object.remove("reasoning");
                    }
                }
            }
        }
        Upstream::Responses => {
            let Some(effort) = thinking.effort() else { return clear(format, body) };
            if !body["reasoning"].is_object() {
                body["reasoning"] = json!({});
            }
            body["reasoning"]["effort"] = effort.into();
        }
        Upstream::Claude => write_claude(body, thinking, model),
        Upstream::Gemini => {
            let support = self::model(model);
            let levels = match &support {
                Model::Known(support) => support.levels.clone(),
                Model::Unknown => gemini_levels(model),
                Model::Unsupported => return clear(format, body),
            };
            let level_model = !levels.is_empty();
            let nearest = |level| Support { levels: levels.clone(), ..Default::default() }.nearest(level);
            let (key, value) = match thinking {
                Thinking::Auto => ("thinkingBudget", json!(-1)),
                Thinking::Off if level_model && matches!(&support, Model::Known(support) if support.zero_allowed) => {
                    return clear(format, body);
                }
                Thinking::Off if level_model => ("thinkingLevel", json!(levels[0].as_str())),
                Thinking::Off => ("thinkingBudget", json!(0)),
                Thinking::Level(level) if level_model => ("thinkingLevel", json!(nearest(level).as_str())),
                Thinking::Level(level) => ("thinkingBudget", json!(level.budget())),
                Thinking::Budget(0) if level_model => ("thinkingLevel", json!(levels[0].as_str())),
                Thinking::Budget(budget) if level_model => {
                    ("thinkingLevel", json!(nearest(Level::from_budget(budget)).as_str()))
                }
                Thinking::Budget(budget) => ("thinkingBudget", json!(budget)),
            };
            let object = body.as_object_mut().expect("checked object");
            let gen_key = if object.contains_key("generation_config") && !object.contains_key("generationConfig") {
                "generation_config"
            } else {
                "generationConfig"
            };
            if !object.get(gen_key).is_some_and(Value::is_object) {
                object.insert(gen_key.into(), json!({}));
            }
            let generation = object.get_mut(gen_key).and_then(Value::as_object_mut).expect("object");
            let thinking_key =
                if generation.contains_key("thinking_config") && !generation.contains_key("thinkingConfig") {
                    "thinking_config"
                } else {
                    "thinkingConfig"
                };
            if !generation.get(thinking_key).is_some_and(Value::is_object) {
                generation.insert(thinking_key.into(), json!({}));
            }
            let config = generation.get_mut(thinking_key).and_then(Value::as_object_mut).expect("object");
            config.remove("thinkingBudget");
            config.remove("thinkingLevel");
            config.remove("thinking_budget");
            config.remove("thinking_level");
            config.insert(key.into(), value);
        }
    }
}

/// Fallback levels for unlisted Gemini models. Listed models use their own capabilities.
/// Reference: CLIProxyAPI v8.0.46 internal/registry/models/models.json and thinking.ValidateConfig. Neon follows 88ef67a1,
/// and `gemini-flash-lite-latest` follows its levels in models.json at 8aaf875c.
fn gemini_levels(model: &str) -> Vec<Level> {
    let name = model.strip_prefix("models/").unwrap_or(model);
    if name.starts_with("gemini-flash-lite-latest") {
        vec![Level::Minimal, Level::Low, Level::Medium, Level::High]
    } else if name.starts_with("gemini-3") || name.starts_with("gemini-4") {
        if name.starts_with("gemini-3.1-flash-image") || name.starts_with("gemini-3.1-flash-lite") {
            vec![Level::Minimal, Level::High]
        } else if name.starts_with("gemini-3-pro") {
            vec![Level::Low, Level::High]
        } else if name.starts_with("gemini-4-hydrogen") || name.starts_with("gemini-4-neon") {
            vec![Level::Low, Level::Medium, Level::High, Level::XHigh]
        } else if name.starts_with("gemini-3.8") || name.starts_with("gemini-4") || name.starts_with("gemini-3.1-pro") {
            vec![Level::Low, Level::Medium, Level::High]
        } else {
            vec![Level::Minimal, Level::Low, Level::Medium, Level::High]
        }
    } else {
        Vec::new()
    }
}

/// Enriches a live Gemini model entry without adding models the account did not list.
/// Reference: CLIProxyAPI internal/registry/models/models.json, commits 9717e325 and 8aaf875c.
pub(crate) fn gemini_capabilities(model: &str, supported: Option<bool>) -> Value {
    if supported == Some(false) {
        return false.into();
    }
    let name = model.strip_prefix("models/").unwrap_or(model);
    let levels = gemini_levels(name);
    let (min, max, zero_allowed) = if name.starts_with("gemini-2.5-pro") {
        (128, 32768, false)
    } else if name.starts_with("gemini-2.5-flash") {
        (0, 24576, true)
    } else if !levels.is_empty() {
        let max = if name.starts_with("gemini-3.8") || name.starts_with("gemini-4") { 65535 } else { 32768 };
        (128, max, false)
    } else {
        // A flag proves support, but it does not describe an unknown model's controls.
        return supported.map_or(Value::Null, Value::Bool);
    };
    json!({"min":min,"max":max,"zero_allowed":zero_allowed,"dynamic_allowed":true,
        "levels":levels.into_iter().map(Level::as_str).collect::<Vec<_>>()})
}

fn write_claude(body: &mut Value, thinking: Thinking, model: &str) {
    let support = match self::model(model) {
        Model::Known(support) => Some(support),
        _ => None,
    };
    // A model no list describes is taken to be current, with adaptive thinking. One that lists effort levels but not
    // adaptive thinking, as Opus 4.5 does, takes a budget. Reference: CLIProxyAPI ConvertOpenAIResponsesRequestToClaude.
    let budget_only = support.as_ref().is_some_and(|support| support.uses_budget() || !support.dynamic_allowed);
    let thinking = match thinking {
        Thinking::Level(level) if budget_only => Thinking::Budget(level.budget()),
        Thinking::Budget(budget) if !budget_only => Thinking::Level(Level::from_budget(budget)),
        thinking => thinking,
    };
    let object = body.as_object_mut().expect("checked object");
    match thinking {
        Thinking::Off | Thinking::Budget(0) => {
            object.insert("thinking".into(), json!({"type":"disabled"}));
            remove_claude_effort(object);
        }
        Thinking::Auto if budget_only => {
            // `enabled` needs a budget; the midpoint of an unknown model's range is not known.
            write_claude_budget(body, Level::Medium.budget(), model);
        }
        Thinking::Auto => {
            object.insert("thinking".into(), json!({"type":"adaptive"}));
            remove_claude_effort(object);
        }
        Thinking::Budget(budget) => write_claude_budget(body, budget, model),
        Thinking::Level(level) => {
            object.insert("thinking".into(), json!({"type":"adaptive"}));
            let effort = match level {
                Level::Minimal => Level::Low,
                // Without listed levels, assume the newest effort set.
                level => support.as_ref().map_or(level, |support| support.nearest(level)),
            };
            let config = object.entry("output_config").or_insert_with(|| json!({}));
            if !config.is_object() {
                *config = json!({});
            }
            config["effort"] = effort.as_str().into();
        }
    }
    normalize_disabled_claude(body, model, false);
}

/// Anthropic requires 1024 <= budget_tokens < max_tokens.
fn write_claude_budget(body: &mut Value, budget: u32, model: &str) {
    let max_tokens = body["max_tokens"].as_u64().unwrap_or_else(|| default_max_tokens(model)).max(2048);
    let budget = u64::from(budget).clamp(1024, max_tokens - 1024);
    let object = body.as_object_mut().expect("checked object");
    object.insert("max_tokens".into(), max_tokens.into());
    object.insert("thinking".into(), json!({"type":"enabled","budget_tokens":budget}));
    remove_claude_effort(object);
}

/// Maps a disable request to what the model accepts: `between_tools` on a model that turns thinking off that way,
/// which `between_tools` also says when no list describes the model, or the lowest setting of a model that cannot
/// turn thinking off, as its upstream lists. Reference: CLIProxyAPI disableThinking.
pub fn normalize_disabled_claude(body: &mut Value, model: &str, between_tools: bool) {
    if body["thinking"]["type"] != "disabled" {
        return;
    }
    let support = match self::model(model) {
        Model::Known(support) => Some(support),
        _ => None,
    };
    if between_tools || support.as_ref().is_some_and(|support| support.between_tools) {
        // `between_tools` takes no other thinking fields, and only some efforts, so the model's default is used.
        body["thinking"] = json!({ "type": "between_tools" });
        if let Some(object) = body.as_object_mut() {
            remove_claude_effort(object);
        }
    } else if let Some(support) = support.filter(|support| !support.zero_allowed) {
        disable_claude_thinking(body, &support.levels);
    }
}

/// The lowest thinking a Claude model accepts: adaptive at its lowest effort. The client asked for no thinking, so
/// none is shown.
pub(crate) fn disable_claude_thinking(body: &mut Value, levels: &[Level]) {
    body["thinking"] = json!({ "type": "adaptive", "display": "omitted" });
    let lowest = levels.iter().copied().find(|level| *level > Level::Minimal).unwrap_or(Level::Low);
    if !body["output_config"].is_object() {
        body["output_config"] = json!({});
    }
    body["output_config"]["effort"] = lowest.as_str().into();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gemini_flash_lite_latest_has_the_flash_lite_levels() {
        // Reference: CLIProxyAPI models.json at 8aaf875c.
        let support = gemini_capabilities("gemini-flash-lite-latest", None);
        assert_eq!(support["levels"], json!(["minimal", "low", "medium", "high"]));
        assert_eq!((support["min"].as_u64(), support["max"].as_u64()), (Some(128), Some(32768)));
    }

    /// What upstream model lists report about the models these tests use.
    fn listed() {
        crate::models::learn(&[
            json!({"id":"gpt-5.5","thinking":{"levels":["low","medium","high","xhigh"]}}),
            json!({"id":"claude-sonnet-4-6","thinking":{"min":1024,"max":64000,"zero_allowed":true,"dynamic_allowed":true,"levels":["low","medium","high","max"]}}),
            json!({"id":"claude-opus-4-6","thinking":{"min":1024,"max":128000,"zero_allowed":true,"dynamic_allowed":true,"levels":["low","medium","high","max"]}}),
            json!({"id":"claude-opus-4-5-20251101","max_completion_tokens":64000,"thinking":{"min":1024,"max":64000,"zero_allowed":true,"levels":["low","medium","high"]}}),
            json!({"id":"claude-sonnet-4-5-20250929","max_completion_tokens":64000,"thinking":{"min":1024,"max":64000,"zero_allowed":true}}),
            json!({"id":"claude-opus-4-1-20250805","thinking":{"min":1024,"max":32000,"zero_allowed":true}}),
            json!({"id":"claude-opus-5-5","thinking":{"dynamic_allowed":true,"levels":["low","medium","high","xhigh","max"]}}),
            json!({"id":"claude-3-5-haiku-20241022","thinking":false}),
        ]);
    }

    #[test]
    fn levels_and_budgets_use_the_reference_conversions() {
        assert_eq!(Level::Low.budget(), 1024);
        assert_eq!(Level::Medium.budget(), 8192);
        assert_eq!(Level::from_budget(8192), Level::Medium);
        assert_eq!(Level::from_budget(8193), Level::High);
        assert_eq!(Level::from_budget(100_000), Level::XHigh);
        assert_eq!(Thinking::from_suffix("16000"), Some(Thinking::Budget(16_000)));
        assert_eq!(Thinking::from_suffix("none"), Some(Thinking::Off));
        assert_eq!(Thinking::from_suffix("-1"), Some(Thinking::Auto));
        assert_eq!(Thinking::from_suffix("XHigh"), Some(Thinking::Level(Level::XHigh)));
        assert_eq!(Thinking::from_suffix("fast"), None);
    }

    #[test]
    fn intent_is_fitted_to_listed_capabilities() {
        listed();
        // Level-only OpenAI model without `max` or `minimal`.
        assert_eq!(
            resolve(Upstream::Responses, Thinking::Level(Level::Max), "gpt-5.5"),
            Some(Thinking::Level(Level::XHigh))
        );
        assert_eq!(
            resolve(Upstream::Responses, Thinking::Level(Level::Minimal), "gpt-5.5"),
            Some(Thinking::Level(Level::Low))
        );
        assert_eq!(
            resolve(Upstream::Responses, Thinking::Budget(20_000), "gpt-5.5"),
            Some(Thinking::Level(Level::High))
        );
        // It cannot turn reasoning off, and does not choose dynamically.
        assert_eq!(resolve(Upstream::Responses, Thinking::Off, "gpt-5.5"), Some(Thinking::Level(Level::Low)));
        assert_eq!(resolve(Upstream::Responses, Thinking::Auto, "gpt-5.5"), Some(Thinking::Level(Level::Medium)));
        // Sonnet 4.6 has `max` but not `xhigh`.
        assert_eq!(
            resolve(Upstream::Claude, Thinking::Level(Level::XHigh), "claude-sonnet-4-6"),
            Some(Thinking::Level(Level::Max))
        );
        // Budget-only Claude models, including an undated alias.
        assert_eq!(
            resolve(Upstream::Claude, Thinking::Level(Level::High), "claude-sonnet-4-5"),
            Some(Thinking::Budget(Level::High.budget()))
        );
        assert_eq!(
            resolve(Upstream::Claude, Thinking::Budget(500), "claude-opus-4-1-20250805"),
            Some(Thinking::Budget(1024))
        );
        assert_eq!(resolve(Upstream::Claude, Thinking::Auto, "claude-opus-5-5"), Some(Thinking::Auto));
        assert_eq!(resolve(Upstream::Claude, Thinking::Level(Level::High), "claude-3-5-haiku-20241022"), None);
        assert_eq!(
            resolve(Upstream::Responses, Thinking::Level(Level::Max), "gpt-future"),
            Some(Thinking::Level(Level::XHigh))
        );
        assert_eq!(
            resolve(Upstream::Claude, Thinking::Level(Level::Max), "claude-future"),
            Some(Thinking::Level(Level::Max))
        );
        assert_eq!(resolve(Upstream::Claude, Thinking::Off, "claude-opus-4-1-20250805"), Some(Thinking::Off));
    }

    #[test]
    fn claude_writes_adaptive_effort_or_a_valid_budget() {
        listed();
        let mut body = json!({"max_tokens":1500,"output_config":{"effort":"high","format":{"type":"json_schema"}}});
        apply(Upstream::Claude, &mut body, Thinking::Level(Level::High), "claude-sonnet-4-5-20250929");
        assert_eq!(body["thinking"], json!({"type":"enabled","budget_tokens":1024}));
        assert_eq!(body["max_tokens"], 2048);
        assert_eq!(body["output_config"], json!({"format":{"type":"json_schema"}}));

        let mut body = json!({});
        apply(Upstream::Claude, &mut body, Thinking::Level(Level::XHigh), "claude-opus-4-6");
        assert_eq!(body, json!({"thinking":{"type":"adaptive"},"output_config":{"effort":"max"}}));

        // Opus 4.5 lists effort levels but has no adaptive thinking, so it takes a budget.
        let mut body = json!({"max_tokens":32000});
        apply(Upstream::Claude, &mut body, Thinking::Level(Level::High), "claude-opus-4-5-20251101");
        assert_eq!(body["thinking"]["type"], "enabled");
        assert!(body["thinking"]["budget_tokens"].as_u64().unwrap() >= 1024);

        let mut body = json!({"thinking":{"type":"enabled","budget_tokens":4000}});
        apply(Upstream::Claude, &mut body, Thinking::Off, "claude-opus-5-5");
        assert_eq!(body, json!({"thinking":{"type":"adaptive","display":"omitted"},"output_config":{"effort":"low"}}));

        let mut body = json!({"thinking":{"type":"adaptive"},"output_config":{"effort":"high"}});
        apply(Upstream::Claude, &mut body, Thinking::Level(Level::High), "claude-3-5-haiku-20241022");
        assert_eq!(body, json!({}));

        // Sonnet 5.5 turns thinking off with `between_tools`, whether a list says so or the caller knows it.
        crate::models::learn(&[json!({"id":"claude-sonnet-5-5-test","thinking":{"zero_allowed":true,
            "dynamic_allowed":true,"disable_type":"between_tools","levels":["low","medium","high"]}})]);
        let mut body = json!({"thinking":{"type":"adaptive"},"output_config":{"effort":"high"}});
        apply(Upstream::Claude, &mut body, Thinking::Off, "claude-sonnet-5-5-test");
        assert_eq!(body, json!({"thinking":{"type":"between_tools"}}));
        let mut body = json!({"thinking":{"type":"disabled"},"output_config":{"effort":"low","format":{}}});
        normalize_disabled_claude(&mut body, "claude-unlisted", true);
        assert_eq!(body, json!({"thinking":{"type":"between_tools"},"output_config":{"format":{}}}));
    }

    #[test]
    fn claude_fields_parse_into_one_intent() {
        assert_eq!(
            Thinking::from_claude(&json!({"thinking":{"type":"enabled","budget_tokens":5000}})),
            Some(Thinking::Budget(5000))
        );
        assert_eq!(Thinking::from_claude(&json!({"thinking":{"type":"adaptive"}})), Some(Thinking::Auto));
        assert_eq!(
            Thinking::from_claude(&json!({"thinking":{"type":"adaptive"},"output_config":{"effort":"max"}})),
            Some(Thinking::Level(Level::Max))
        );
        assert_eq!(Thinking::from_claude(&json!({"thinking":{"type":"disabled"}})), Some(Thinking::Off));
        assert_eq!(Thinking::from_claude(&json!({"thinking":{"type":"between_tools"}})), Some(Thinking::Off));
        assert_eq!(Thinking::from_claude(&json!({})), None);
    }

    #[test]
    fn write_preserves_sibling_thinking_config_and_chat_reasoning_keys() {
        let mut gemini = json!({"generationConfig":{"thinkingConfig":{"includeThoughts":true,"thinkingBudget":2048,"thinking_budget":1024}}});
        write(Upstream::Gemini, &mut gemini, Thinking::Level(Level::High), "gemini-3-pro");
        assert_eq!(
            gemini["generationConfig"]["thinkingConfig"],
            json!({"includeThoughts":true,"thinkingLevel":"high"})
        );

        let mut snake =
            json!({"generation_config":{"thinking_config":{"include_thoughts":true,"thinking_budget":1024}}});
        write(Upstream::Gemini, &mut snake, Thinking::Level(Level::High), "gemini-3-pro");
        assert!(snake.get("generationConfig").is_none());
        assert_eq!(
            snake["generation_config"]["thinking_config"],
            json!({"include_thoughts":true,"thinkingLevel":"high"})
        );

        let mut chat = json!({"reasoning":{"exclude":true,"effort":"low"}});
        write(Upstream::Chat, &mut chat, Thinking::Budget(4096), "openrouter/model");
        assert_eq!(chat["reasoning"], json!({"exclude":true,"max_tokens":4096}));
    }
}
