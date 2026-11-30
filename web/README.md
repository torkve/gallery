# Gallery web client — conventions

Plain JavaScript: native ES modules, one stylesheet, no framework, no bundler, no
npm, no build step, no TypeScript. The server embeds this directory
(`crates/gallery-server/src/web.rs`; read from disk in debug builds, so a reload
picks up edits). The only third-party file allowed is vendored Leaflet
(`web/vendor/`).

## Hard rules (the CSP is `default-src 'self'`, no inline script or style)

- No inline `<script>`/`<style>`, no `style="…"`, no `onclick="…"`, no `eval`,
  `new Function`, `javascript:` URLs, `setAttribute('style', …)`, `.cssText`.
- **Never** `innerHTML`/`outerHTML`/`insertAdjacentHTML`/`document.write`. User
  data reaches the DOM only through `h()` children / `textContent` / attributes.
- Dynamic geometry goes through the CSSOM: `h('div', { style: { '--x': '12px' } })`
  or `el.style.setProperty(…)` (allowed), never a style attribute string.
- Server SVG (QR codes) is shown with `svgImage()` (blob: URL in an `<img>`).
- All URLs are same-origin; images use `apiUrl('/media/5/thumb/256')`.

`crates/gallery-server/tests/web_assets.rs` greps the sources for these sinks and
checks every file is served with an explicit type; add new file types to
`web::content_type` first.

## Layout

```
index.html            shell document + <template>s (tpl-shell, tpl-public)
app.js                bootstrap: theme, mock, auth state, api hooks, router start
sw.js                 service worker (static shell only; never /api)
manifest.webmanifest  PWA manifest; icons/ has the SVG icons
css/app.css           THE stylesheet (tokens on :root; add view rules at the end)
js/routes.js          route table + navigation menu (the only shared registry)
js/shell.js           top bar, nav, user menu, layouts
js/core/              framework-free helpers (below)
js/i18n/en.js, ru.js  core strings (shell, auth, settings, admin)
js/views/<area>/…     one module per view
mock/                 mock mode (debug builds and tests/web/devserver.py only)
```

## Core modules (`js/core/`)

| Module | Use it for |
|---|---|
| `dom.js` | `h(tag, attrs, ...children)`, `svg()`, `append/clear/replace`, `fromTemplate(id)`, `uid()`, `announce()`, `downloadFile()`, `copyText()` |
| `component.js` | `Scope` (`add/listen/interval/timeout/own/signal/child/dispose`), `scope()`, `mount()` |
| `router.js` | `route()`, `navigate(path, {replace})`, `currentRoute()`, `reload()` |
| `api.js` | `api.get/post/put/patch/del/pages`, `ApiError`, `isAbort`, `createPager`, `apiUrl`, `queryString` |
| `store.js` | `createStore(initial)` (`get/set/subscribe/select`), `bus` (`on/once/emit`) |
| `session.js` | `session` store (`user`, `setupRequired`, `methods`), `hasRole(role)`, `logout()` |
| `i18n.js` | `t(key, params)`, `addStrings({en, ru})`, `getLang()`, `setLang()` |
| `format.js` | `formatDateTime/Date/Relative/Bytes/Duration/Clock/Number` (locale-aware) |
| `keys.js` | `shortcut(combo, handler, {description, group, allowInInput, inDialog})`, `listShortcuts()` |
| `theme.js` | `getTheme/setTheme/applyTheme` (auto/light/dark) |
| `icons.js` | `icon(name, {label})` — stroke icons drawn with SVG DOM |
| `errors.js` | `errorMessage(err)` — localized text for ApiError / WebAuthn errors |
| `webauthn.js` | `createCredential(options)`, `getAssertion(options)`, base64url helpers |
| `virtual-list.js` | `createVirtualList({count, estimateSize, render, …})` — **interface**; 8b replaces the naive implementation |
| `ui/dialog.js` | `openDialog({title, content, actions})`, `confirmDialog`, `promptDialog`, `alertDialog` |
| `ui/toast.js` | `toast(msg, {type, action})`, `toastError(err)` |
| `ui/form.js` | `field({label, name, type, …})`, `bindForm(form, async (values) => …)`, `formError()`, `submitButton()`, `withBusy(button, fn)` |
| `ui/menu.js` | `menuButton({label, icon, items})`, `openMenu(anchor, items)` |
| `ui/table.js` | `dataTable({columns, empty, rowKey})` (`setRows/appendRows/updateRow/removeRow`), `loadMoreButton()` |
| `ui/tabs.js` | `tabs(items, ctx.path)` — link tabs where each tab is a route |
| `ui/svg-image.js` | `svgImage(svgText, {alt})` — server SVG as an `<img>` |

### Components

A component is a plain function returning `{ el, destroy }`. It acquires
everything (listeners outside `el`, timers, subscriptions, object URLs, child
components, requests) through a `Scope`, and `destroy()` disposes it:

```js
export function Countdown(until) {
  const s = scope();
  const el = h('span', { class: 'countdown' });
  const tick = () => { el.textContent = formatClock((until - Date.now()) / 1000); };
  tick();
  s.interval(tick, 1000);
  return s.component(el);           // → { el, destroy: () => s.dispose() }
}
// in a view: const c = ctx.scope.own(Countdown(t)); parent.append(c.el);
```

### Views and routing

A view module's **default export** receives `ctx` and returns a Node or
`{ el, destroy?, title?, update? }`, possibly async (the router shows "Loading…"
after 200 ms and an error panel with "Try again" if it throws):

- `ctx.params` route params, `ctx.query` URLSearchParams, `ctx.path`, `ctx.route.meta`
- `ctx.api` — the api client bound to `ctx.signal`: **use it for every request**;
  leaving the view aborts them (aborts are swallowed by the helpers)
- `ctx.scope` — disposed on navigation; `ctx.navigate(to, {replace})`; `ctx.setTitle(s)`
- `update(ctx)` — optional: called instead of a re-render when only the query
  string changed (filters, selection in the URL); return `false` to re-render
- Put the view's `<h1>` first: the router focuses it after navigation and sets
  `document.title` from `meta.title` (an i18n key) unless the view returns `title`
- Same-origin `<a href>` clicks are routed automatically; use real links for navigation

Routes are guarded in `app.js`: no session → `/login?next=…`; `meta.role` below
the user's role → `/forbidden`; `meta.public` routes need no session.
`html[data-route-state]` is `loading` / `ready` / `error` and `html[data-route]`
the matched pattern (the smoke tests wait on them).

### API calls

```js
const page = await ctx.api.get('/media', { query: { limit: 200, tag: 5 } });
await ctx.api.post('/media/trash', { media: ids });
try { … } catch (e) { if (e instanceof ApiError && e.code === 'edit_conflict') … else toastError(e); }
const pager = createPager(ctx.api, '/events', { query: { limit: 100 } });   // "load more"
for await (const items of ctx.api.pages('/tags')) …                        // all pages
```

`X-Requested-With: gallery` and the session cookie are always sent.
`unauthenticated` sends the user to login; `reauth_required` opens the re-auth
dialog and retries once (pass `{ reauth: false }` to handle it yourself). Bulk
changes that other views should notice: `bus.emit('media:changed', { ids })`.

### Strings

Never hard-code UI text. Core strings are in `js/i18n/en.js` + `ru.js` (same keys;
a test checks). A feature keeps its strings next to its views to avoid edit
collisions between packages:

```js
// js/views/events/strings.js
import { addStrings } from '../../core/i18n.js';
addStrings({
  en: { 'events.count': { one: '{count} event', other: '{count} events' } },
  ru: { 'events.count': { one: '{count} событие', few: '{count} события', many: '{count} событий', other: '{count} события' } },
});
```

Import it at the top of each view that uses it (`import './strings.js';`). Plural
values are objects selected with `Intl.PluralRules` by `params.count` (ru needs
`one/few/many/other`). Language changes re-render the shell and the current view.

### Styling

Use the tokens (`--bg`, `--surface`, `--text`, `--text-muted`, `--border`,
`--accent`, `--danger`, …; dark mode is automatic) and the shared classes
(`view`, `view-header`, `card`, `stack`, `row`, `row-between`, `badge*`,
`notice*`, `primary`, `danger`, `icon-button`, `muted`, `small`, `mono`, `kv`,
`stat-grid`). Add view rules at the end of `css/app.css` under a comment, prefixed
with the view class (`.view-timeline …`). Phone breakpoint: `max-width: 760px`.

### Keyboard and accessibility

Register shortcuts through the view scope so they go away with the view:
`ctx.scope.add(shortcut('Delete', trash, { description: 'timeline.trash', group: 'shortcuts.group.timeline' }))`.
Follow Shotwell's bindings where it has them; `?` lists all registered shortcuts.
Buttons are `<button type="button">`, icon-only buttons get `aria-label`, dialogs
come from `ui/dialog.js` (focus trap, Escape, focus return), lists of links use
`aria-current="page"`, status text goes through `announce()` or a toast.

## Worked example: adding the Events view (package 8c)

1. `js/views/events/list.js`:

   ```js
   import { createPager } from '../../core/api.js';
   import { h } from '../../core/dom.js';
   import { formatDate } from '../../core/format.js';
   import { t } from '../../core/i18n.js';
   import { withBusy } from '../../core/ui/form.js';
   import { toastError } from '../../core/ui/toast.js';
   import './strings.js';

   export default async function EventsView(ctx) {
     const pager = createPager(ctx.api, '/events', { query: { limit: 100 } });
     const list = h('ul', { class: 'list-plain' });
     const more = h('button', { type: 'button' }, t('common.loadMore'));
     const load = async () => {
       const items = await pager.more();
       list.append(...items.map((ev) =>
         h('li', null, h('a', { href: `/events/${ev.id}` }, ev.name || formatDate(ev.start)))));
       more.hidden = pager.done;
     };
     more.addEventListener('click', () => withBusy(more, () => load().catch(toastError)));
     await load();
     return h('section', { class: 'view view-events' },
       h('div', { class: 'view-header' }, h('h1', null, t('nav.events'))),
       list, more);
   }
   ```

2. One line in `js/routes.js` (replacing the placeholder loader and `owner`):

   ```js
   route('/events', () => import('./views/events/list.js'), { title: 'nav.events', nav: 'events' }),
   ```

   A detail view is another line: `route('/events/:id', () => import('./views/events/detail.js'), { title: 'nav.events', nav: 'events' })`.

3. Strings in `js/views/events/strings.js` (en + ru), styles at the end of
   `css/app.css` under `/* events */`.

4. Check: `python3 tests/web/smoke.py --suite mock` (add a step for the view) and
   `cargo test -p gallery-server --test web_assets`.

## Mock mode

`/?mock=1` (admin), `/?mock=viewer`, `/?mock=anon` (logged out), `/?mock=setup`
(first run), `&mock_reauth=1` (re-auth prompts), `&mock_import=none` (no Shotwell
import has run), `/?mock=0` to leave. Responses come
from `docs/api-examples/*.response.json` (method + path → file name, numeric
segments → `id`); `mock/mock.js` adds the stateful auth flows. Media URLs built
with `apiUrl()` become `/mock/placeholder.svg`. Run without a backend:

```
python3 tests/web/devserver.py --port 8000     # http://localhost:8000/?mock=1
```

A debug build of `gallery serve` also serves `/mock/`; release builds do not.

## Tests

- `cargo test -p gallery-server --test web_assets` — types, ETags, SPA fallback,
  CSP header, traversal, source lint (sinks, inline handlers), en/ru key parity.
- `python3 tests/web/smoke.py [--suite mock|stub|real] [--no-slow]` — headless
  Firefox (Marionette + WebDriver BiDi, virtual WebAuthn authenticator): every view
  renders without console errors or CSP violations, auth flows end to end against
  the real server. Needs `firefox`, `certutil`, `openssl`, python `websocket-client`
  and `cargo build -p gallery-server` for the server suites.
