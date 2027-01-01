# The dashboard: loader ABI and `web/view`

Three parts. `web/view` is pure: a `Model`, `update(model, event) -> effects`, and `render(model, region) -> html.Html`; it
runs in the browser and in native tests alike. `web/wasm` keeps the model, measures the page before each event and turns
effects into the loader's imports. `web/site/loader.js` is the only JavaScript: it names no page, endpoint or element class.
`web/site/style.css` is Rust's file, byte for byte. `web/site/index.html` is Rust's page with two changed lines (the script
tag, and the theme colours as data on the `<meta>`), and `id="app"` on `<body>`.

## Build and what is served

`web/build.sh` (zig through `web/zigbin`, `blood build --opt z`) writes `web/assets/generated.blood` (`assets.built()`) and
`web/dist/` with `manifest.json`. Rows: `/` (also served as `/index.html`, `/providers`, `/logs`, `/settings`), `/style.css`,
`/index.js` (the loader), `/dash.<8 hex>.wasm` (`hashed: true`). The page names the module in `data-module` on its script tag
and the theme's storage key in `data-theme`.

The page needs `script-src 'self' 'wasm-unsafe-eval'` and nothing else beyond Rust's policy. Views never write a `style`
attribute, which `style-src 'self'` refuses: they write `data-style`, and the loader applies it through the CSSOM.

## What views may put in the HTML

| Attribute | Meaning |
|---|---|
| `data-act="verb:subject"` | a click here is sent as `click`. On an `<a>`, only a plain left click is; the browser keeps modified ones |
| `data-input`, `data-change` | `input` and `change` events of the controls inside, with the control's value (`true`/`false` for a checkbox) |
| `data-submit` on a form | `submit`, always prevented, with the form's fields as one JSON object (a checked box is `true`, a repeated name a list) |
| `data-keys` | `keydown` inside, with the key and the `data-act` of the focused element, separated by a newline |
| `data-move` | pointer moves and leaving, once per frame, with the pointer's position as a share of the element |
| `data-scroll` on a scrolling element | `scroll`, once per frame |
| `data-dialog` on a `<dialog>` | `cancel` and `close` |
| `data-key` | children with keys are matched by key and moved when patched; others by position |
| `data-region` | the element's children belong to another patch; an outer patch only keeps its attributes current |
| `data-replace` on a region | the region is rebuilt, not patched, so nothing in it keeps focus or state |
| `data-anchor` on a scrolling list | its first visible keyed row stays where it was on screen across a patch |
| `data-rev` on a control | when it changes, the control takes its value from its attributes again; otherwise what was typed stays |
| `data-style` | the element's inline style |

## Imports (the module calls the loader), module `env`

Strings are `(ptr, len)` UTF-8. Tokens are `u32` chosen by the module and echoed back.

| Import | Meaning |
|---|---|
| `dash_patch(id, html)` | make the children of element `id` equal to `html`, under the rules above |
| `dash_fetch(token, method, url, admin, body)` | `fetch`, same-origin credentials, `no-store`, `Accept: application/json`; `X-Proxi-Admin` when `admin` is not empty, `Content-Type: application/json` when `body` is not. Answered by `dash_on_fetch` |
| `dash_abort(token)` | abort that request; no answer is delivered |
| `dash_after(ms, token)`, `dash_every(ms, token)`, `dash_cancel(token)` | timers, answered by `dash_on_timer` |
| `dash_now() -> f64`, `dash_zone(at_ms) -> f64` | `Date.now()`; local minus UTC in minutes at an instant |
| `dash_metric(id, which) -> f64` | 0 `clientWidth`, 1 `scrollTop`, 2 distance from the bottom edge |
| `dash_media(query) -> u32`, `dash_hidden() -> u32` | `matchMedia(query).matches`, `document.hidden` |
| `dash_store_get(key, out) -> u32`, `dash_store_set(key, value)` | `localStorage`, errors swallowed |
| `dash_path(out) -> u32`, `dash_push(path)`, `dash_top()` | `location.pathname`, `history.pushState`, scroll the window to the top |
| `dash_theme(mode, dark)` | the theme on the root element, `color-scheme`, and the two `<meta>` contents |
| `dash_dialog(id, open)` | `showModal()` or `close()` |
| `dash_focus(selector)`, `dash_reveal(selector)` | focus the first match; scroll it into view |
| `dash_scroll(id, bottom)` | scroll an element to its top or bottom |
| `dash_confirm(message) -> u32` | `confirm()` |
| `dash_number(x, fraction, compact, out) -> u32` | `Intl.NumberFormat` of the browser's language: `fraction` digits after the point, compact notation when `compact` is not 0 |
| `dash_compare(a, b) -> i32` | `a.localeCompare(b)` |

## Exports (the loader calls the module)

| Export | When |
|---|---|
| `dash_start() -> u64` | once; returns the handle passed first to every other export |
| `dash_on_fetch(h, token, status, body)` | a request finished; status 0 is a network failure |
| `dash_on_timer(h, token)` | a timer fired |
| `dash_on_event(h, kind, action, value, x, y) -> u32` | a DOM event from the table above; nonzero asks the loader to `preventDefault` |
| `dash_on_world(h, what)` | `popstate`, `resize`, `visible`, `hidden`, `storage`, `scheme`, `unload` |

The loader also applies the stored theme before the stylesheet loads, so a saved dark theme never flashes light. That is
the one thing it does on its own.

## `web/view`

```blood
pub fn update(mut m: Model, move e: Event, mut out: Vec<Effect>) -> bool needs { Locale }   // true: stop the browser's own handling
pub fn render(m: Model, r: Region) -> html.Html needs { Locale }
pub service Locale { fn number(x: f64, fraction: u32, compact: bool) -> str; fn compare(a: str, b: str) -> i32 }
pub enum Region { Shell, Dashboard, Providers, Wizard, Requests, Detail, Logs, Checks, Settings }
pub enum Event { Start { path, theme }, Fetched { token, status, body }, Tick(u32), Dom { kind, verb, subject, value, x, y }, World { what, detail }, Settled }
pub enum Effect { Patch(Region), Fetch { token, method, path, body }, Abort(u32), After { ms, timer }, Every { ms, timer }, Cancel(u32),
    Push(str), Top, Theme, Store { key, value }, Dialog { id, open }, Focus(str), Reveal(str), Scroll { id, bottom },
    Confirm { message, verb, subject, value }, Settle }
```

A request in flight is a `Pending { token, req }` in the model; dropping it from the list is how a request is abandoned, so an
answer that comes anyway is ignored. A 401 on any call but the first two resets the model to the sign-in page. `Confirm`
comes back as `Dom { kind: "confirmed" }` when the person agrees, and `Settle` as `Event.Settled` once the page is patched
and measured again, which is when a list decides whether it wants another page.

`Locale` is how numbers are written and text is ordered. In the browser it is the two imports above; `Locale.English`
writes en-US in Blood, for the tests. Money is always en-US, as in the Rust page.

The page decodes `/admin` with lenient types of its own (`web/view/dto.blood`): every field the server may leave out is
optional and every number an `f64`, so a page never blanks on one field. `contract_tests.blood` pins them to
`contract/admin.blood` both ways.

## Known differences from the Rust page

- The offset of local time is looked up for the 400 days around now; a date further away takes the offset of the same time
  of year, which is wrong only where a zone's rules changed.
- The Rust page writes `class="null"` on elements it means to give no class. The Blood page gives them none.
