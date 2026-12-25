//! Claude model families whose requests differ, and what each model refuses. Reference: CLIProxyAPI
//! claude_executor_request.go.

pub fn opus_5_5(model: &str) -> bool {
    model == "claude-opus-5-5" || model.starts_with("claude-opus-5-5-")
}

pub fn sonnet_5_5(model: &str) -> bool {
    model == "claude-sonnet-5-5" || model.starts_with("claude-sonnet-5-5-")
}

// Reference: CLIProxyAPI 0a50e349 and bdf1abd3. A route can include a provider prefix and a context suffix.
pub fn claude_5_6(model: &str) -> bool {
    let model = model.rsplit('/').next().unwrap_or(model);
    ["claude-opus-5-6", "claude-sonnet-5-6", "claude-opus-5.6", "claude-sonnet-5.6"]
        .iter()
        .any(|base| model.strip_prefix(base).is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '[', '('])))
}

pub fn sonnet_5(model: &str) -> bool {
    (model == "claude-sonnet-5" || model.starts_with("claude-sonnet-5-")) && !sonnet_5_5(model) && !claude_5_6(model)
}

pub fn haiku_5_5(model: &str) -> bool {
    model == "claude-haiku-5-5" || model.starts_with("claude-haiku-5-5-")
}

pub fn fable_5_1(model: &str) -> bool {
    model.starts_with("claude-fable-5-1")
}

pub fn fable_5_2(model: &str) -> bool {
    ["claude-fable-5-2", "claude-fable-5.2"]
        .iter()
        .any(|name| model.strip_prefix(name).is_some_and(|rest| rest.is_empty() || rest.starts_with(['-', '['])))
}

/// Models with effort per turn, for which Claude Code always sends `per-turn-control`.
/// Reference: CLIProxyAPI 6db7d4b8 claudeModelHasPerTurnEffort.
pub fn per_turn_effort(model: &str) -> bool {
    claude_5_6(model)
        || opus_5_5(model)
        || fable_5_1(model)
        || fable_5_2(model)
        || sonnet_5_5(model)
        || haiku_5_5(model)
}

pub fn per_turn_timing(model: &str) -> bool {
    !haiku_5_5(model)
        && (per_turn_effort(model)
            || ["claude-mythos-5-1", "claude-mythos-5-2", "claude-mythos-5.2"]
                .iter()
                .any(|name| model.starts_with(name)))
}

/// Models Claude Code shows thinking progress for.
pub fn progress_display(model: &str) -> bool {
    claude_5_6(model)
        || opus_5_5(model)
        || fable_5_1(model)
        || fable_5_2(model)
        || model.starts_with("claude-mythos-5-1")
        || sonnet_5(model)
        || sonnet_5_5(model)
        || haiku_5_5(model)
}

/// Models that bind signed thinking to the request prefix that produced it.
pub fn preserved_thinking(model: &str) -> bool {
    claude_5_6(model)
        || opus_5_5(model)
        || sonnet_5_5(model)
        || haiku_5_5(model)
        || fable_5_1(model)
        || fable_5_2(model)
}

/// Models that take a tool declared mid-conversation, for which Claude Code sends `mid-conversation-tool-changes` and
/// `inline-tools`. Reference: CLIProxyAPI 4f105a70, pinResponsesInlineAdditionalTools.
pub fn inline_tools(model: &str) -> bool {
    !legacy(model) && !sonnet_5(model)
}

/// Models without mid-conversation system messages.
pub fn legacy(model: &str) -> bool {
    matches!(
        model,
        "claude-3-5-haiku-20241022"
            | "claude-3-5-haiku-latest"
            | "claude-3-7-sonnet-20250219"
            | "claude-3-7-sonnet-latest"
            | "claude-haiku-4-5"
            | "claude-haiku-4-5-20251001"
            | "claude-opus-4"
            | "claude-opus-4-20250514"
            | "claude-opus-4-1"
            | "claude-opus-4-1-20250805"
            | "claude-opus-4-5"
            | "claude-opus-4-5-20251101"
            | "claude-opus-4-6"
            | "claude-opus-4-7"
            | "claude-sonnet-4"
            | "claude-sonnet-4-20250514"
            | "claude-sonnet-4-5"
            | "claude-sonnet-4-5-20250929"
            | "claude-sonnet-4-6"
    )
}

/// Opus 4.7 and later, Sonnet 5 and later, Fable and Mythos reject `temperature`
/// and `top_p` (Sonnet 5.5 any non-default value), so they are left out.
pub fn rejects_sampling(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    ["opus-4-7", "opus-4-8", "opus-5", "sonnet-5", "fable", "mythos"].iter().any(|k| m.contains(k))
}

/// Models that reject forced tool use (`tool_choice` `any` or `tool`) even with thinking off.
pub fn rejects_forced_tool_use(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    claude_5_6(&m) || ["opus-5-5", "sonnet-5-5", "fable-5-1", "mythos-5-1"].iter().any(|k| m.contains(k))
}

/// Models that reject a final assistant turn, which would continue it as a prefill: Fable, and Opus, Sonnet, or
/// Haiku 5 and later, plus Sonnet 4.6. Reference: CLIProxyAPI claudeModelRejectsAssistantPrefill.
pub fn rejects_prefill(model: &str) -> bool {
    let model = model.rsplit('/').next().unwrap_or(model).to_ascii_lowercase();
    let tokens = model.strip_prefix("claude-").unwrap_or(&model).split(['-', '.']).collect::<Vec<_>>();
    // A snapshot date such as 20250929 is not a version.
    let version = |token: &str| {
        (!token.is_empty() && token.len() < 8 && token.bytes().all(|byte| byte.is_ascii_digit()))
            .then(|| token.parse::<u32>().ok())
            .flatten()
    };
    match tokens.as_slice() {
        ["fable", ..] => true,
        [family @ ("opus" | "sonnet" | "haiku"), major, rest @ ..] => match version(major) {
            Some(major) if major >= 5 => true,
            Some(4) => {
                *family == "sonnet" && rest.first().and_then(|minor| version(minor)).is_some_and(|minor| minor >= 6)
            }
            _ => false,
        },
        _ => false,
    }
}
