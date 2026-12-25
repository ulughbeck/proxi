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
mise run check            # fmt, clippy with warnings denied, and the tests
mise exec -- cargo ...    # direct cargo commands, with the pinned CMake on PATH
```

Run `mise run check` before you report a change as done, and report its result faithfully. Add a test with a mock upstream in `tests/` when you change behavior a client or upstream can observe.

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
