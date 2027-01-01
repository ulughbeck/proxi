## How to work

- Leave your changes uncommitted. The developer reviews the working tree and commits it.
- Read a file right before you edit it. If it changed underneath you, build on the current state instead of reverting it; changes you don't recognize are probably another session's work in progress.
- proxi is pre-release, so the best design wins. When a config key, flag, log schema, or file format would be better shaped differently, replace it outright: no aliases, fallbacks, migrations, or upgrade notes. Claude Code, Codex, the upstream APIs, and the credential files proxi shares with those clients are fixed points you adapt to.
- Keep the product small: one command that checks everything over per-account flags, `config.toml` settings over new flags or environment variables, inline `inquire` menus over full-screen interfaces, and short `--help` text.
- The README is a public page for users. Development notes belong here, and what a reader can learn from `--help` or the code belongs in neither.
- Match the surrounding code's naming, idioms, and comment density. Comments explain why, in plain sentences.
- Change `integrations/pi/proxi.ts` together with the `/v1/models` list, and install it by copying it to `~/.pi/agent/extensions/pi-proxi.ts` on each machine.

## Checking your work

```sh
mise run check            # format, types, lint, tests, and the build and deploy scripts
mise exec -- blood ...    # direct Blood commands, such as `blood test gateway -k spend`
```

Run `mise run check` before you report a change as done, and report its result faithfully. Add a test with a scripted upstream when you change behavior a client or upstream can observe. `cli/stage_tests.blood` runs the whole server against one, as `cli/serving_tests.blood` and `cli/session_tests.blood` show; `gateway/bench_tests.blood` drives one turn on a virtual clock, for rules about time.

Install each substantial completed batch with `mise run deploy`. The user authorizes the installs and service restarts it does on every machine. Small edits can wait until the batch is complete.

## Real accounts

Mistakes here are expensive, so follow these exactly.

- The developer's real accounts live in `~/.proxi`. Run proxi with `mise run proxi ...`, which uses this project's `.proxi` folder, or with `PROXI_HOME` set to a temporary directory. Ask before running `up`, `down`, or `doctor` against `~/.proxi`.
- An account imported from Codex or Claude Code shares its refresh token with that client. Refreshing it rotates the token and can sign the developer out of their client, so never force refreshes on imported accounts.
- Never print the contents of credential files in `~/.proxi`, `~/.codex`, `~/.claude`, or `~/.pi`.
- Redeeming a banked reset spends it for good. Ask before anything could redeem one.
- The developer's own gateway usually runs on port 7769. Start test servers on another port with a temporary `PROXI_HOME`, and stop them by PID or with `down` in that home. `mise run proxi down` stops the developer's gateway, and `pkill -f "proxi up"` kills it and the shell running the command.
- `up --keep-alive` installs the machine's one service named `proxi`, whatever `PROXI_HOME` is, so running it with a test home replaces the developer's service.

## CLIProxyAPI parity

[CLIProxyAPI](https://github.com/router-for-me/CLIProxyAPI) is the behavioral reference for subscription authentication, upstream request preparation, and protocol mappings. Claude usage and reset grants follow [CLIProxyAPI Management Center](https://github.com/router-for-me/Cli-Proxy-API-Management-Center).

When proxi's behavior toward an upstream is in doubt or a gap turns up, port what these do instead of inventing a fix, and cite the function or commit in a `Reference:` comment. If they have no fix, say so, then propose proxi's own. Deviate only where their behavior would risk the developer's shared logins or money, and name each deviation.

## The code

proxi is written in [Blood](https://github.com/anomalyco/blood), one package per folder. `blood guide` teaches the language, `blood map --sig PACKAGE` lists a package, and `blood show NAME` prints any symbol, the standard library's included. `docs/blood.md` has the rules of this code and the traps we met.

- `contract/` holds every type and service that crosses a package, so packages agree without seeing each other. `formats/` translates between APIs, `providers/` prepares requests and reads answers, `net/` is the client side of HTTP, TLS and WebSocket, `auth/` and `home/` keep accounts and files, `logs/` and `evidence/` the request log, `gateway/` carries requests, `admin/` answers the dashboard, `web/` is the dashboard, and `cli/` has the commands and wires everything together.
- The dependencies have no cycles: `contract`, then `formats`, `net`, `home` and `logs`, then `providers`, `auth`, `gateway` and `admin`. `gateway` and `admin` do not see each other; `cli` mounts both on one port.
- A function names what it touches in `needs`. Only `cli` and tests provide live layers, and pure code takes the time, IDs and prices as arguments.
- A trap, such as an index out of bounds or an overflow, ends the process with every request in it. Outside data never reaches `v[i]`, `s[a..b]`, plain arithmetic or a cast before a bounds check. `proxi up` runs the server as a child and starts it again after a crash, which is a last resort and no excuse.
- Turns run on a reactor and a pool of worker threads. Nothing on the reactor may block, and a stopping server sets a flag instead of cancelling, because a cancelled token refresh can sign an account out.
- Secrets are `std.Redacted<str>`. An error message never holds a token, a prompt, a URL's query or a line of a settings file.
- `web/build.sh` writes the files under `web/dist` and `web/assets/generated.blood`, which the binary embeds. `net/native/` builds BoringSSL with the patches of `btls` and the decompressors. mise does both when their sources change, and neither result is in git.

## Where it came from

proxi was written in Rust up to commit 9f548929df13f97b0c145c8b75a9363477c41236. Comments that say what Rust does mean that version. `docs/ports.md` lists where this one differs on purpose; add to it when you decide on another difference.
