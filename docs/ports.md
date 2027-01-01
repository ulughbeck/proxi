# CLIProxyAPI d7cf8b61..96d7d7bb (dev) and Management Center 80a3727e..98adea31: decisions

Port into the Blood version. These are the only intended behavior differences from the Rust reference:
1. c56f8f37: Codex client version 0.177.1 -> 0.180.0 (user agent, version header, client_version of the model list).
2. 1db26aa9: Antigravity Hub 2.40.0 / 1042482837 -> 2.43.1 / 1051944599.
3. 49b2593c: a generic Antigravity 404 ("Requested entity was not found.", NOT_FOUND, no typed details, no reason, no
   other message) is transient. Try the same account up to 3 more times after 100, 200, 400 ms unless the answer
   states a delay; then rest that account's model for 30s, 1m, 2m, 4m, 15m, 1h, 12h on repeats, starting over after a
   success or 30 idle minutes past the end. Every other 404 stays "unsupported model". Same for an in-band error with
   code 5 or 404 before output starts. Source: internal/auth/antigravity/google_error_info.go and
   internal/runtime/executor/antigravity_executor_credits.go (branch dev).
4. 760ed40e, 41681e2a, ace29b6a: compaction summaries. Rust already seals capsules, sends tool_choice none and stops on an
   empty or incomplete summary. Add what is missing: a Gemini summary whose candidate did not finish with STOP
   (including no finish reason at all) and a Claude summary that ended in a refusal are errors (502, no second try).
5. Rust bug, not a port: after Google refuses a thought signature, `without_signatures` indexed the body mutably and so
   added `systemInstruction` and `system_instruction` with null `parts` to a request that had neither. The two spellings
   name one field, and the body always counted as changed, so a request with nothing to remove was sent twice. Blood adds
   neither and retries only a body it changed, as CLIProxyAPI does: scrubAntigravitySystemInstructionFieldDoc returns
   without a change when the field is missing (internal/runtime/executor/helps/antigravity_signature_scrub.go, commit
   99eb4a3b, same at origin/dev 7579374b).

Not ported, with the reason:
- 84cdca5a, c848039d, 69efc46f (billing-block prompt counters and continuity lineage): proxi sends only the prompt ID header on
  purpose, so the block ahead of the cached prefix never changes. Existing named deviation, kept.
- ca3da71e (user text after a date reminder): Rust already keeps it.
- ef88620a (unknown thread -> 404): proxi keeps no per-thread state.
- e509a69f (codex_vscode agent): proxi has no SIWC bypass by user agent; its version check already matches any codex*.
- cd7b7500, e464365c, cea0e34d (Interactions API), plugin, SDK, Kimi, Meta, Devin, AI Studio, docs: not in proxi.
- ac8a167c (built-in v0 management endpoints retired): CLIProxyAPI's own admin API, which proxi does not use.
- c4d071d1 (paired terminal errors): concerns CLIProxyAPI's stream wrapper; proxi writes the terminal error itself.
- Management Center: no change to Claude usage or reset grants since 80a3727e. Google Ultra is a provider proxi lacks.

Accepted differences, which no client can act on. The black-box runner treats each pair as equal:
- Reason phrases that Blood's `http` fixes: 413 "Content Too Large" and 422 "Unprocessable Content" (RFC 9110) where Rust's
  crate says "Payload Too Large" and "Unprocessable Entity", and 529 without words where Rust writes "<none>".
- The log lines of a WebSocket turn name its request. Rust's name none, because its span does not reach the connection's task.
- The order and case of response header names, and a length where the other server sends chunks.

- Blood answers where Rust panics, which drops the client's connection: an upstream answer whose tool call is not an object, and the
  like. The corpora count such lines (`PANIC`) and do not compare them.

Seen and left alone, because only malformed requests meet them:
- A path with an encoded slash outside a model's ID gets 400 from Blood's server where Rust answers 404.
- A body over 32 MiB sent in chunks gets a bare 413 from Blood's server, before proxi sees it, so it has no record.
- The reason in the plain-text 400 for a damaged compressed body: a bad gzip checksum reads "deflate decompression error"
  (Rust: "CRC computed does not match"), and bytes after a zstd frame "Data corruption detected" (Rust: "Unknown frame descriptor").

Safer than Rust on purpose:
- A caller whose `X-Forwarded-For` from a trusted proxy cannot be read (a word or a port in it, an empty value, bytes that are not ASCII,
  more than 32 addresses or 4 KiB) has no address and counts as another machine. Rust takes the proxy's address, so behind a proxy on
  this machine that appends to what the client sent, as nginx does with `$proxy_add_x_forwarded_for`, anybody could send garbage and be
  served without a key.
- A request without a `Host` (HTTP/1.1), with two, or with one that is no host and port (`localhost/x`, `a@localhost`, `localhost:`,
  port 0) gets a bare 400 from Blood's server on every path. Rust answers such a request to the page, `/healthz` and the API, and 403 under `/admin`.

Accepted differences in files and logins (`home/`, `auth/`):
- An error about a damaged file never repeats a string value from it: serde's `invalid type: string "..."` can hold a token.
- Every date a file holds that is none gets one message, `input contains invalid characters`, where chrono has several.
- A damaged `compactions.json` is logged with one type error for the whole file instead of serde's for the first wrong value. It is
  ignored all the same.
- `proxi doctor` gives a check 30 seconds as before, but a token refresh that has begun is carried to its end. So is one whose
  client went away: cut off between the provider's rotation and the save, it would sign the account out.
- Each refresh runs in a process of its own (`proxi refresh-helper-1`, see auth/apart.blood), which goes on when the server or
  `doctor` crashes, is killed or gets Ctrl-C. Rust loses such a login. Where no process can start, or it ends or hangs before
  it sent anything, the server refreshes in its own.
- An HTTP/1.1 answer over TLS that gives no length is whole only when the upstream ends TLS properly. Rust also takes one that
  breaks off there. No provider answers without a length.
- The lock Claude Code shares with proxi is a directory. When something else has its name, it is left alone.
- `proxi.pid` has a third line, `supervised`, when the server runs under the process that starts it again. Rust does not read it.
- The regular expressions in `server.log` are read by Blood's own parser, which words its errors differently.

Accepted differences in the dashboard and its API (`admin/`):
- The content security policy also allows `'wasm-unsafe-eval'`, which the WebAssembly interface needs.
- Files with a hash in their name are `immutable`, and all files are stored compressed and say `vary: accept-encoding`.
- Banked resets, asked for by the developer: after a spend whose answer was lost or settles nothing, Blood asks again only for the
  same reset under the same request ID, for ten minutes, and spends no other on the account until ten minutes after the last
  try. Rust spends the next one a minute later, and a Claude claim gets a new ID each time. Reference: Management Center
  createResetGrantOperations, which blocks an unsettled claim until the session ends; proxi has nobody to ask and goes on.
  Claims and the settle period are kept over restarts in `resets.json`, which neither Rust nor Management Center does.
- A wrong dashboard password holds the next one up for a second even when its client hangs up. Rust ends the delay with
  the connection, so a guesser who hangs up early gets dozens of guesses a second.
- Cancelling a sign-in discards its result, but a token request already sent still runs to its end.
- Saving settings answers 409 also when the file changes while it is being saved, not only before.
- A body of more than 256 KiB under `/admin/`, or 16 KiB under `/v0/management/`, gets a bare 413 before it is read, also from a
  client without a session, whom Rust tells 401 or 403. Rust says 400 to one with a session. Up to those sizes the answers are Rust's.
- Every failed write of the settings says "could not write configuration file", where Rust has several messages.
