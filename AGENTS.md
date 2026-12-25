## How we work

- Leave your changes uncommitted. The developer reviews the working tree and commits it.
- Read a file right before you edit it. If it changed underneath you, build on the current state instead of reverting it; changes you don't recognize are probably another session's work in progress.
- proxi is pre-release, so the best design wins. When a config key, flag, log schema, or file format would be better shaped differently, replace it outright: no aliases, fallbacks, migrations, or upgrade notes. Claude Code, Codex, the upstream APIs, and the credential files proxi shares with those clients are fixed points you adapt to.
- Keep the product small: one command that checks everything over per-account flags, `config.toml` settings over new flags or environment variables, inline `inquire` menus over full-screen interfaces, and short `--help` text.
- The README is a public page for users. Development notes belong here, and what a reader can learn from `--help` or the code belongs in neither.
- Match the surrounding code's naming, idioms, and comment density. Comments explain why, in plain sentences.
- `integrations/pi/proxi.ts` is the source of the Pi extension and reads `/v1/models`. Change it with that model list, and install it by copying it to `~/.pi/agent/extensions/pi-proxi.ts` on each machine.

## Invariants

- Formats (`src/formats/`) and providers (`src/providers/`) stay independent. The gateway makes every upstream-specific decision through the `Provider` trait.
- Output that has started streaming to a client is never replayed on another account.
- The request log never slows a request: a full queue drops records rather than blocking.

## Checking your work

```sh
mise run check            # fmt, clippy with warnings denied, and the tests
mise exec -- cargo ...    # direct cargo commands, with the pinned CMake on PATH
```

Run `mise run check` before you report a change as done, and report its result faithfully. Add a test with a mock upstream in `tests/` when you change behavior a client or upstream can observe.

Install each substantial completed batch with `mise run deploy`. It runs the checks, then installs proxi on this machine and on the ssh hosts in `PROXI_DEPLOY_HOSTS` (set in the untracked `mise.local.toml`), restarts each `proxi` service, and verifies health and the embedded web files. Linux binaries are cross-built here with zig. A Mac target builds on the Mac from a synced copy, because BoringSSL needs the Apple SDK. The user authorizes these installs and restarts. Small edits can wait until the batch is complete.

## Real accounts

Mistakes here are expensive, so follow these exactly.

- The developer's real accounts live in `~/.proxi`. Run proxi with `mise run proxi ...`, which uses this project's `.proxi` folder, or with `PROXI_HOME` set to a temporary directory. Ask before running `up`, `down`, or `doctor` against `~/.proxi`.
- An account imported from Codex or Claude Code shares its refresh token with that client. Refreshing it rotates the token and can sign the developer out of their client, so never force refreshes on imported accounts.
- Never print the contents of credential files in `~/.proxi`, `~/.codex`, `~/.claude`, or `~/.pi`.
- Redeeming a banked reset spends it for good. Ask before anything could redeem one.
- The developer's own gateway usually runs on port 7769. Start test servers on another port with a temporary `PROXI_HOME`, and stop them by PID or with `down` in that home. `mise run proxi down` stops the developer's gateway, and `pkill -f "proxi up"` kills it and the shell running the command.
- `up --keep-alive` installs the machine's one service named `proxi`, whatever `PROXI_HOME` is, so running it with a test home replaces the developer's service.

## Unproven paths

Claude Opus and Sonnet 5.6 request shaping, Claude inline tool additions and compressed requests, Codex inline audio, Chat grammar tools, Claude prompt IDs, Antigravity bare Gemini family routing, and OpenRouter tool-result media relay have mock coverage only.

These have not been exercised against real accounts. Say so when your change depends on one: requests with a real OpenAI API key, token rotation, logins shared with Codex and Claude Code, request signing for Claude subscriptions, Claude's reset-grant endpoint, redeeming a reset on either vendor, Sign in with ChatGPT's registration, signing in again, refresh, accepted request fields, and error codes, and OpenAI compaction, which returned 404 at the endpoint CLIProxyAPI also uses. Claude Threads through proxi, Claude reset-grant types and model-weekly refills, and moving a Codex WebSocket turn to another account mid-session have mock coverage only.

Gemini API-key model discovery, generation, and tool calls through the Responses route, including JSON and failed tool results, have been checked with a real account and the Pi extension. Antigravity Unified OAuth sign-in, client-specific refresh, refresh scopes and the retry without `aicode`, account tracking including imported business accounts, project discovery, token rotation, private schemas, token counts, search, signature replay including signed answer text, the retry without signatures after Google refuses one, `TOS_VIOLATION` and the other policy suspensions including the final structured 403 and its redacted appeal link, in-band stream errors and their statuses, `CONTINUATION` finish reasons, free-tier onboarding's operation polling, tool-result media inside `functionResponse.parts`, the `retrieveUserQuotaSummary` usage reading, per-account `sessionId`s including scoped client IDs, uppercase `thinkingLevel`s, dedicated `web_search` requests for search-only turns, the catalog's `webSearchModelIds`, and tuple `items` rewriting still have mock coverage only. Search-only turns go to `web_search` only for a model the Antigravity catalog names in `webSearchModelIds`, where a thinking group's member inherits its group's listing; a model no catalog has described keeps the dedicated route. proxi does not resume a turn Antigravity leaves at `CONTINUATION`, as CLIProxyAPI does, and ends it as cut short. Its Cloud Code calls use HTTP/1.1 but still advertise ALPN `http/1.1`, unlike the native client. Gemini OAuth uses the current Antigravity flow, not the retired Gemini CLI consumer login. It never starts paid-tier onboarding or retries with paid credits.

OpenRouter key checks, model discovery, browser sign-in, generation, and reasoning replay have mock coverage only. Browser sign-in creates a paid API key, so it uses API-key routing and billing rules.

## CLIProxyAPI parity

[CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI) is the behavioral reference for subscription authentication, upstream request preparation, and protocol mappings. Claude usage and reset grants follow [CLIProxyAPI Management Center](https://github.com/router-for-me/Cli-Proxy-API-Management-Center) (`src/services/api/claudeUsage.ts`, `claudeResetGrants.ts`).

The client versions proxi presents as (`CODEX_VERSION`, `CLAUDE_CODE_VERSION`, and Antigravity's release and changelist in `src/providers/google/mod.rs`) live in the code. Update them when CLIProxyAPI does.

When proxi's behavior toward an upstream is in doubt or a gap turns up, port what these do instead of inventing a fix, and cite the function or commit in a `Reference:` comment. If they have no fix, say so, then propose proxi's own. Deviate only where their behavior would risk the developer's shared logins or money, and name each deviation.

The CLIProxyAPI quota hub adapter follows `ListAuthFiles` and `APICall` at `9717e325`, and T3 Code's `apps/server/src/usage/cliproxyApi.ts`. It deliberately uses configured client Bearer keys, permits only Claude/Codex quota GETs with provider-built headers, and shares five-minute quota snapshots to limit vendor polling. It does not proxy arbitrary URLs or spend resets. Raw vendor quota reports are separate from routing windows, so Claude model-scoped limits never cool the entire account. Hub compatibility has mock coverage only; no live T3 hub connection has been checked.
