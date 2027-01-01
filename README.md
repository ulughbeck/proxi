# proxi

proxi is a local gateway for your AI subscriptions.
Sign in once, point your agent at it, and proxi spreads requests across your accounts, fails over when one hits a limit, and falls back to API keys when no subscription can answer.

## Features

- Several ChatGPT, Claude, and Gemini accounts behind one endpoint, with OpenAI, Anthropic, and Gemini API keys as a fallback.
- Usage-aware routing: capacity that resets soonest is spent first, a session stays on one account so its prompt cache stays warm, and an account that hits a limit rests until it resets.
- Translation between Chat Completions, Responses (HTTP and WebSocket), and Messages, with streaming, tool calls, images, PDFs, structured output, and reasoning.
- A request log: which machine and client called, which accounts were tried, tokens, latency, estimated cost, and where a prompt stopped matching the cache.
- Logins shared with Codex and Claude Code, without signing either out.
- One binary and one config file.

## Install

proxi builds from source on macOS (Apple silicon) and Linux (x86_64 and arm64). [mise](https://mise.jdx.dev/getting-started.html) installs the compilers it needs. The BoringSSL TLS stack also needs a C and C++ compiler, Git, Python 3, curl, and shasum, which comes with Perl; a build for Linux needs rsync too.

```sh
mise install
mise run build            # prints where the binary is, target/<platform>/proxi
```

## Quick start

```sh
proxi login               # sign in to an account or add an API key
proxi up                  # listens on 127.0.0.1:7769
proxi doctor              # checks the server and every account without generating anything
```

With the proxy running, visit `http://127.0.0.1:7769/` or run `proxi web` to open the dashboard. It shows checks, request statistics, accounts, quota settings, live logs, and server settings. On the default loopback address, only the same computer can manage proxi through the dashboard.

Set `password = "your-password"` under `[dashboard]` in `~/.proxi/config.toml` to enable dashboard sign-in. The browser keeps the session for seven days, until you sign out or restart proxi. An empty password keeps the dashboard locked. The icon beside the sign-out button switches between System, Light, and Dark themes.

`proxi up -d` keeps serving after the terminal closes, until stopped or the machine restarts. `proxi up --keep-alive` installs it as a launchd agent on macOS or a systemd user service on Linux, so it starts at login or boot and restarts whenever it exits. `proxi logs` shows what the server logs and follows it live, and `proxi down` stops the server and removes its service.

Claude Code:

```sh
export ANTHROPIC_BASE_URL=http://127.0.0.1:7769 ANTHROPIC_AUTH_TOKEN=your-client-key
claude                    # Claude models through your Claude accounts
claude --model gpt-5.4    # a GPT model through a ChatGPT account
```

Codex, in `~/.codex/config.toml`:

```toml
model_provider = "proxi"

[model_providers.proxi]
name = "proxi"
base_url = "http://127.0.0.1:7769/v1"
env_key = "PROXI_KEY"     # the environment variable holding your client key
wire_api = "responses"
supports_websockets = true
model_catalog_url = "http://127.0.0.1:7769/v1/models"  # without it, Codex offers only its built-in models
```

[Pi](https://github.com/earendil-works/pi): copy [`integrations/pi/proxi.ts`](integrations/pi/proxi.ts) to `~/.pi/agent/extensions/`, then run `/login` in pi, choose proxi, and enter the base URL and a client key. The extension lists every model proxi serves and sends Claude models to the Anthropic endpoint and the rest to the Responses endpoint.

Antigravity CLI and other Gemini API clients: set `"modelProvider": "gemini"` in `~/.gemini/antigravity-cli/settings.json`, then:

```sh
export GOOGLE_GEMINI_BASE_URL=http://127.0.0.1:7769 GEMINI_API_KEY=your-client-key
agy                       # Gemini models, with the CLI's own effort control
```

The Gemini route takes requests as Gemini sends them, so it serves only Gemini models.

Any other client: use `http://127.0.0.1:7769/v1` as the OpenAI base URL, `http://127.0.0.1:7769` as the Anthropic one, or `http://127.0.0.1:7769` as the Gemini one. Until you configure client keys, any key is accepted from programs on the same machine; API requests from web pages need a client key.

## Supported providers

- OpenAI
  - `openai-api`: an API key.
  - `openai-oauth`: a ChatGPT plan, used as Codex uses it. Sign in, or import Codex's login.
  - `openai-siwc`: a ChatGPT plan, through [Sign in with ChatGPT](https://developers.openai.com/siwc) and the public Responses API.
- Anthropic
  - `anthropic-api`: an API key.
  - `anthropic-oauth`: a Claude Pro or Max plan, used as Claude Code uses it. Sign in, or import Claude Code's login.
- Google
  - `gemini-api`: a Gemini API key from Google AI Studio.
  - `gemini-oauth`: Gemini through Antigravity. Sign in with Google, or import a CLIProxyAPI Antigravity credential file. The retired Gemini CLI consumer login is not supported. Paid-credit fallback is disabled.
- OpenRouter
  - `openrouter`: an API key, entered directly or created through browser sign-in. Both methods use your OpenRouter credits.

## Accounts

`proxi login` opens a menu, and `proxi login <provider>` signs in directly. On a machine without a browser, add `--manual` to paste the redirect URL, or `--device` for `openai-oauth`. To renew a login that stopped working, sign in under its name: `proxi login <provider> --name <account>`. API keys can be piped: `printf %s "$KEY" | proxi login openai-api`.

`proxi login --import` adds an existing login: it lists the Codex and Claude Code logins on this machine, or takes a file, such as `proxi login --import ~/.codex/auth.json`, and works out its provider. A Codex or Claude Code login stays shared with that client: proxi picks up tokens the client refreshed and writes its own refreshes back, so both keep working. `proxi logout` signs out of an account and deletes only proxi's copy, so Codex and Claude Code stay signed in. A running server picks up account changes within two seconds.

## Serving other machines

Give each machine its own key in `~/.proxi/config.toml` and listen on a network address:

```toml
[server]
listen = "0.0.0.0:7769"

[keys]
laptop = "a-long-random-key"
desktop = "another-long-random-key"
```

Clients send the key as `Authorization: Bearer` or `x-api-key`, and their requests are logged under its name. Keys apply without a restart. Without keys, proxi serves only the machine it runs on.

A network address also serves the dashboard to every machine that reaches it, directly or through a reverse proxy, behind the dashboard password sign-in. Serve it over HTTPS, as from a reverse proxy, so the password and session do not cross the network in plain text.

In T3 Code, add Proxi as a CLIProxyAPI hub using its base URL and a key from `[keys]` as the management key. This shows Claude and Codex subscription quotas. Quota reads share a five-minute snapshot. The hub connection is read-only and cannot spend reset credits; configure inference routing separately.

## Request history

Every request is recorded in `~/.proxi/logs.sqlite`:

```sh
proxi requests --since 1h                   # recent requests, with Tailscale device names
proxi requests <request-id>                 # one request's attempts, retries, usage, and server logs as JSON
proxi stats --since 7d --group-by client    # or ip, model, agent, account
```

Each response carries an `x-proxi-request-id` header. A record holds the caller's IP and client key, every upstream attempt, token usage, time to first output, and how the request ended. Prompt text is not stored unless you turn on `capture-content`. Each attempt keeps hashes of its prompt parts instead, and `prefix.changed` shows where a prompt stopped matching the previous turn of its session, which is where the prompt cache stopped matching. Costs are estimates from [models.dev](https://models.dev/) prices, so on a subscription they show what the same tokens would cost through the API. `proxi stats --group-by account` separates what API keys actually spent.

Behind a reverse proxy or `tailscale serve`, list it in `observability.trusted-proxies` so proxi reads `X-Forwarded-For` and `Tailscale-User-Login` from it. Callers it forwards from other machines then need a client key; an unlisted proxy on this machine makes every caller look local.

## Configuration

The first command writes `~/.proxi/config.toml` with every setting, its default, and a comment. A running server applies edits within two seconds; changes to `[server]` and the request-log settings apply on the next start. `PROXI_HOME` moves the whole folder.

| Section | What it controls |
| --- | --- |
| `[server]` | Listen address and log level. |
| `[routing]` | Strategy (`use-expiring`, `balanced`, `fill-first`, `round-robin`), how full an account may get before new sessions avoid it, weekly pacing, extra usage, API-key fallback, and how many accounts one request tries. |
| `[banked-resets]` | Whether and when to automatically spend a saved one-time rate-limit reset (by default, within 5 minutes of expiration). |
| `[claude]` | Set `compress-requests = true` to gzip requests of 4 KiB or more to Anthropic. Off by default. |
| `[keys]` | The keys clients send to reach proxi, by client name. |
| `[observability]` | Request log retention, content capture, and trusted proxies. |
| `[accounts.<name>]` | Weight, fill order, an off switch, and Codex image generation for each account. Added and removed with the account. |

## Routing

- The model picks the vendor: `gpt-*`, `codex-*`, `o1`, `o3`, `o3-*`, and `o4-mini` go to OpenAI, `claude-*` to Anthropic, and `gemini-*` to Google. A prefix picks a provider, as in `openai-api/gpt-5.4`, and a suffix sets reasoning, as in `gpt-5.4(high)` or `claude-sonnet-4-6(16000)`.
- Subscriptions are tried first, ranked by the strategy. API keys serve only when no subscription can.
- A request moves to the next account when the upstream refuses it or drops before any output. Output that has started is never replayed.
- A limited account rests until its upstream reset time. When every account is rate limited, clients get 429 with `Retry-After`. When different problems block the pool, a 503 lists how many accounts each problem affects and gives the earliest retry time when known.
- Model lists come from each account's upstream and refresh hourly.
- OpenRouter keeps its full model IDs, such as `anthropic/claude-opus-5.5`. Use `openrouter/anthropic/claude-opus-5.5` to select OpenRouter explicitly.

## Limitations

- OpenAI, Anthropic, Gemini, and OpenRouter upstreams. No Realtime, image-generation, Gemini token-counting, or legacy Completions routes.
- Subscription access relies on undocumented endpoints that can change without notice.
- proxi is not affiliated with OpenAI, Anthropic, or Google. Check that your use fits their terms.

## Acknowledgements

proxi uses [CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI) as a behavioral reference for subscription authentication, upstream request preparation, and protocol mappings (commit 5fc580b1d72d87a7bcfe5cfb6f479c1aea5625b3, with selected changes through v8.0.76, commit 7df56074b252384d878ec4fca840552c6fb5236e, and commit c56f8f375c776490b31b39cf1a47a26456148bae).
