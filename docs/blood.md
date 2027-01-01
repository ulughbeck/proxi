# Writing Blood here

What the code of this repository relies on, and the forms that work where the obvious one does not. `AGENTS.md` has the map of the packages.

`contract/` holds every type and service that crosses a package. Never copy a type to work around it.

## Streams

An upstream event is a `formats.Item`: `let i = formats.item(move sse)`. Ask the parser in this order, as Rust's gateway does: `normalize`, `end`,
`feed`, `failed`, `holdable`. `parser` and `full_to_events` take an `ir.Fresh` for calls the upstream left unnamed; give each request
its own seed, and another one to `renderer`. `Parser.notes` and the `notes` of `translate` are log lines for the caller to write.

## Rules

- Times are `stamp.At`, seconds and nanoseconds, good for any year. Use `plus`, `since` and `before`, never the fields.
- Pure code takes the time, IDs and catalog as arguments. Only `cli` and tests `provide` live layers; other packages say `needs`.
- Fail with `failure.Error` across packages and use Rust's message text. Never put a config line, URL query, token or prompt in one.
- Secrets are `std.Redacted<str>`. Only `account.Record.encode` and request headers expose them.
- A `BTreeMap` in Rust stays `std.BTreeMap`, because its order reaches the wire. Maps with client-chosen keys are `std.SecureMap`.
- Input from a client, upstream or file never reaches `v[i]`, `s[a..b]`, plain `+ - *` or a cast before a bounds check. A trap ends
  the process. Use `find`, `get_view`, `saturating_add`, and give every parser a fuzz corpus.
- Doc comments say why, in plain sentences, and keep Rust's `Reference:` lines. Name a file after its content. `priv` unless another file
  needs it. Tests keep the Rust test's name, in `*_tests.blood`.

## Traps, with the form that works

**Ownership**
1. A match can't change an enum's payload, and `match move` on a recursive enum deep-clones. State that changes is a struct with a
   `kind`, or one field per case (`formats.Parser`). There are no trait objects.
2. Returning `s.clone()` of a `s: str` parameter still counts as borrowing it when the caller passes a `view str`; the error points
   elsewhere. Take `s: view str` and return `s.to_owned()`.
3. A function can't return `mut`, or a view of a constant. Edit through `v.edit(k) { m => .. }` or an index from `ensure`.
4. A closure can't move a captured value. Compute it first, then `set_in`.
5. A tuple literal owns its strings: `[("class", cls.clone())]`.
6. `let .Ok(x) = r else { .. }` uses up `r`. Use `try { .. } catch { e => .. }` when you need the error.
7. A linear value (descriptor, database, `AtomicFile`, `Task`) must be used up on every path, and a fork can't capture one.
   Let the fork accept or open its own. Join each task: `let t = fork { .. }` then `t.join_ok()`.
8. A view blocks changes to its owner until its last use. Take slices you keep with `.clone()`.

**Values and text**

9. `std.text.trim` drops ASCII spaces only. Rust's `.trim()` is `trim.both` and `trim.end`.
10. Rust's `Map::remove` is `swap_remove`: the last member takes the hole. Port it as `swap_remove`.
11. `std.json.stop_at` stops at every non-ASCII byte. Use `find_escape` to scan strings.
12. `std.json` is not serde_json: raw number text, duplicate keys and lone surrogates differ. Use `json` for anything another program
    reads. `std.Json` derives are for DTOs and log rows, whose shapes have tests.
13. `$` interpolates in every string: `"$$ref"`. A one-line `"""` string is refused: use `r#"{"a":1}"#`.
14. `clone`, `copy` are reserved method names; `scope`, `fork`, `loop`, `region`, `test`, `service` are keywords.
15. `type X = T` needs a `where` rule; there are no plain aliases.
16. `[str; 10]` has no `contains`. Array literals of different length don't unify in an `if`.

**Syntax**

17. No trailing closure in a condition or a `for` header: `let hit = xs.any { .. }` first, or `xs.any({ .. })`.
18. `sort_by { a, b => .. }`, without parentheses.
19. A layer's `let` takes one direct call without type arguments: put `Shared.new_mutex<T>(..)` in a helper.
20. A `catch` after `f(g()?)` also catches `g`. Bind `g()?` first.

**Packages and builds**

21. `caps` limits what a package may provide or pass on, not what it `needs`. A pure or `needs`-only package has `caps: []`.
22. A failed `blood build` keeps the old binary. Delete the output first.
23. A transitive grant goes in `workspace.blood` `grants`, one per target. A direct dependency can't have one.
24. Every package you name must be a direct `Dep`. `unloaded` may only name folders with `.blood` files.
25. The browser entry is its own package, because `--allow-undefined` breaks native test links. Build it through `zig clang` and
    `zig wasm-ld` wrappers named `clang` and `wasm-ld`.

**Files, storage, sockets**

26. Not `Fs.lock_path` (it locks a different file) nor `Fs.write_atomic` (no sync, mode 0644). Use `std.os.lock_file_blocking` on
    `auth/<id>.lock`, `std.os.save_atomic` for `config.toml`, and `AtomicFile.create(path, 384)` with `commit_durable`.
27. bsqlite: run the schema at open, retry a reader's `open` on busy, one writer, and no `json_group_array`.
    `Database.query` takes only SELECT and PRAGMA.
28. `pkg/toml` keeps a comment above a deleted key and appends new account tables at the end; toml_edit does neither.
29. Not `BodyPlan.Worker` for streams: it can enqueue after the client left. A response pipe is `OpenedHead` plus `Chunk`s, also for
    errors. Pin the reactor's poll tokens (bit 63) and test them on upgrade.
30. `socket.read` and `write_all` need `tls.Error` arms even on a plain descriptor. Annotate header literals as `Vec<http.H2Field>`.
