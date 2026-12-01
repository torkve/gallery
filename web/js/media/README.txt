# `js/media/` — shared media grid, selection, thumbnails, viewer (package 8b)
#
# (This contract is README.txt, not README.md: web_assets.rs rejects any .md file
# under web/ other than the root README.md, and 8b may not edit Rust.)

Owned by 8b. Packages 8c (events, tags, search, upload) and 8d (editor, people, map)
**use** these modules and extend them only through the registries in
`extensions.js` — do not edit the files here; ask 8b (or note it in your report) if
an extension point is missing. Everything is plain ES modules, no framework.

```
media/
  README.txt       this file (the contract)
  extensions.js    registries: bulk actions, viewer actions / info slots / overlays
  selection.js     createSelection()                       — selection model
  thumbs.js        thumbUrl(), thumbSize(), createThumbLoader() — lazy thumbnails
  source.js        createMediaSource()                     — segmented /media listing
  layout.js        justifiedRows()                         — pure layout function
  grid.js          createMediaGrid()                       — the grid component
  bulk-bar.js      createBulkBar()                         — selection toolbar
  actions.js       bulk/PATCH helpers (rate, flag, hide, trash, …)
  viewer.js        openViewer(), viewer URL handling
  strings.js       en + ru strings of this package (keys `media.*`)
```

## Quick start: a grid of any `/media` filter (e.g. an event's photos)

```js
import { createMediaGrid } from '../../media/grid.js';

export default async function EventDetail(ctx) {
  const ev = await ctx.api.get(`/events/${ctx.params.id}`);
  const grid = createMediaGrid(ctx, {
    query: { event: ev.id },      // any MediaListQuery filters (no cursor/limit)
    group: 'day',                 // 'day' (day headers) | 'none'
    scrubber: false,              // month scrubber on the right (timeline: true)
    empty: t('events.empty'),     // text shown when nothing matches
  });
  await grid.ready;               // first screen loaded (optional; lets the router
                                  // restore the scroll position on Back)
  const el = h('section', { class: 'view view-event' },
    h('div', { class: 'view-header' }, h('h1', null, ev.name)),
    grid.el);
  return { el, destroy: grid.destroy, update: (c) => grid.update(c) };
}
```

`createMediaGrid(ctx, opts)` owns everything it creates through a child of
`ctx.scope`; `destroy()` is idempotent (calling it from the view's destroy *and*
having the scope dispose it is fine). **Return `update: (c) => grid.update(c)`**
from your view: the viewer lives in the query string (`?view=<id>`), so opening and
closing it (and Back) are query-only navigations that the router hands to
`update()`. `grid.update(ctx)` returns `false` when anything other than `view`
changed in the query, so the router re-renders your view (do the same, or handle
your own query keys first and only then delegate).

### `createMediaGrid(ctx, opts)` → `grid`

| option | default | meaning |
|---|---|---|
| `query` | `{}` | `MediaListQuery` filters (`event`, `tag`, `person`, `rating_min`, `flagged`, `kind`, `from`, `to`, `bbox`, `place`, `q`, `search`, `trash`, `hidden` (`true` includes, `'only'` lists only hidden items), `roll`, `undated`, `offline`, `folder_root` + `folder` + `subfolders`, `query` (a `SearchQuery` as JSON text, e.g. `'{"op":"no_event"}'`), `sort`, `order`). Sent to `/media` and (for `sort=taken`) `/media/buckets`. |
| `group` | `'day'` | `'day'`: day headers (sticky) with a "select day" checkbox; only for `sort=taken`, other sorts are never grouped. `'none'`: no headers. |
| `scrubber` | `false` | month scrubber driven by `/media/buckets` (only for `sort=taken`). |
| `rowHeight` | `220` (`120` on phones) | target row height of the justified layout, CSS px. |
| `empty` | `t('media.empty')` | text (or Node) shown when the listing is empty. |
| `bulk` | `true` | show the bulk bar when something is selected. |
| `bulkContext` | `'library'` | which bulk actions apply: `'library'`, `'trash'` (restore/purge), or any string your registered actions test for. |
| `viewer` | `true` | clicking/Enter opens the viewer (`?view=<id>`). `false`, or a function `(item, index) => void` to handle activation yourself. |
| `itemBadges` | — | `(item) => Node[]` extra badges drawn on a tile (keep it cheap; tiles are recycled). |
| `live` | `true` | follow `/changes` and refresh changed items/segments. |
| `restoreKey` | history entry | key under which the scroll anchor is remembered for Back navigation. |
| `itemFilter` | — | `(item) => bool` optional client-side post-filter (prefer a `query` criterion). Counts are estimates until loaded. |
| `label` | `t('media.gridLabel')` | accessible name of the listbox. |

Returned object:

```js
grid.el            // root element: put it in your view
grid.ready         // Promise resolved after the first visible screen is laid out
grid.source        // the MediaSource (below)
grid.selection     // the Selection (below)
grid.update(ctx)   // router update hook; false → re-render the view
grid.refresh()     // reload everything (keeps the scroll anchor)
grid.scrollToId(id, { align: 'center' })   // if the id is loaded
grid.focusId(id)   // keyboard focus on a loaded item
grid.jumpToMonth('2024-05')               // scroll to a month (segmented listings)
grid.loadSegment(segment)                 // load a segment and keep it loaded
grid.destroy()
```

## Selection (`selection.js`)

```js
import { createSelection } from '../../media/selection.js';
const sel = createSelection();            // grids create their own: grid.selection
sel.has(id); sel.size; sel.ids();          // ids() → number[] (insertion order)
sel.add(ids); sel.remove(ids); sel.toggle(id); sel.set(ids); sel.clear();
sel.anchor;                                // last clicked index (shift-range base) or null
const off = sel.subscribe((sel) => …);    // after every change; returns unsubscribe
```

The grid implements click / Ctrl(⌘)-click toggle / Shift-click range / long-press
on touch (enters selection mode; then taps toggle) / select-day checkbox /
Ctrl+A (select everything the listing matches, up to the bulk limit of 10 000) /
Escape (clear). Keyboard: arrows move focus across tiles (row-aware), Home/End,
PageUp/PageDown, Space toggles, Shift+arrows extend, Enter opens the viewer.

## Bulk actions — extension point for 8c / 8d (`extensions.js`)

The bulk bar shows every registered action whose `available()` returns true. 8b
registers rating (incl. Shotwell's increase / decrease, `>` / `<`), flag,
hide/unhide, title, comment, duplicate (`Ctrl+D`), remove from library
(`Shift+Delete`; files kept, optionally moved to the server trash), trash/restore,
purge (trash context), download, set date/time and shift date/time;
`views/editor/register.js` adds rotate, flip, revert to original, enhance (queued on
the server) and paste of the colour adjustments copied in the editor. 8c adds *tag* and *event* actions,
8d adds *people* and *location* actions — register them once at module load time
(import your registering module from your views, e.g. `import './bulk.js'`):

```js
import { registerBulkAction } from '../../media/extensions.js';

registerBulkAction({
  id: 'tags.add',                 // unique; re-registering an id replaces it
  group: 'organize',              // 'rate' | 'organize' | 'people' | 'location' | 'file' | 'danger'
  order: 10,                      // within the group
  label: 'tags.bulk.add',         // i18n key (button label / menu text)
  icon: 'tags',                   // icons.js name (optional)
  role: 'editor',                 // minimum role (default 'editor')
  available: ({ context }) => context === 'library',   // optional
  async run({ ids, api, selection, source, context }) {
    // ids: number[] (≤ 10 000). Use `api` (bound to the grid's scope).
    await api.post(`/tags/${tagId}/attach`, { media: ids });
    return { changed: ids };      // → grid refreshes these; bus 'media:changed' is emitted
  },
});
```

`run` may open dialogs (`ui/dialog.js`). Return `{ changed: ids }` to refresh those
tiles (the grid re-reads their summaries, and re-reads the segment when the grid's
filters are ones the client cannot evaluate, e.g. `tag`), `{ changed: ids, patch:
{ rating: 3 } }` to patch loaded summaries without a request, `{ removed: ids }`
when they left the listing, `{ reload: true }` to reload the whole grid (capture
times changed), or nothing. Errors thrown are shown as a toast.

- `available({ context, selection, source })` is re-evaluated whenever the selection
  changes (so "exactly one selected" works); `source.filters` holds the grid's
  `/media` filters (e.g. `source.filters.event`).
- `disabled({ context, selection, source })` (same timing) shows the button disabled,
  with the i18n key `disabledHint` as its tooltip (e.g. "Paste adjustments" with
  nothing copied).
- A dropdown instead of a click: `menu: ({ ids, api, ..., done }) => menuItems`
  (core/ui/menu.js items); call `done(promise)` with the action's result promise.
- **Registration is per module load**: import your registering module from
  `js/routes.js` (as `views/editor/register.js` is) so the actions exist in every
  grid — the timeline, flagged, trash, … — not only in the views you wrote.

## Dragging tiles — extension point (added by 8c)

Tiles are draggable (mouse) only while a handler is registered; dragging a
selected tile drags the whole selection, else just that tile:

```js
import { registerMediaDrag } from '../../media/extensions.js';
registerMediaDrag({
  enabled: ({ context }) => hasRole('editor'),      // asked on each press
  start: ({ ids, dataTransfer, context }) => { … }, // fill the drag data
});
```

8c puts `application/x-gallery-media+json` (`{"ids": […]}`) on the drag
(`views/organize/dnd.js`); drop targets are event cards, tag rows and the
sidebar's Events / Tags entries.

## Viewer (`viewer.js`) — extension points for 8c / 8d

The viewer is a full-screen overlay addressed by `?view=<id>` on the current
route (linkable; Back closes it). The grid opens it; to open one yourself:

```js
import { openViewerUrl } from '../../media/viewer.js';
ctx.navigate(openViewerUrl(id));       // current path + ?view=id (keeps other params)
```

It navigates across the grid's listing (arrows/swipe, with preloading). Outside a
grid use `createViewerHost(ctx, { ids: () => number[], items?: MediaSummary[] })`
from `viewer.js`: `host.open(id)` pushes `?view=id`, and your view's
`update: (c) => host.update(c)` opens/closes it on query changes. A hosted viewer
offers no "Remove from library" / "Duplicate" (nor Shift+Delete / Ctrl+D): they change
which items a listing holds, and only a grid shows that.

Viewer actions' `run` gets `{ item, detail, api, viewer, refresh }` (`refresh()`
re-reads the detail; when `edits_rev`/size changed the image is reloaded and the
grid tile updated). Other registries (all in `extensions.js`) get `{ item, detail,
api, scope, refresh }` where `detail` is `GET /media/{id}`, `scope` is disposed when the viewer
moves to another item or closes, `refresh()` re-fetches the detail and re-renders):

```js
// A toolbar button / shortcut in the viewer (8d: edit, rotate ']' '[' (Shotwell), …).
registerViewerAction({ id: 'editor.open', label: 'editor.open', icon: 'edit', order: 50,
  role: 'editor', shortcut: 'ctrl+e', run: ({ item, detail, viewer }) => … });

// Replace a slot of the info panel. Slots: 'tags', 'event' (8c: editable chips),
// 'map' (8d: mini-map), 'people' (8d). Default renders read-only chips / nothing.
registerViewerSlot('tags', ({ detail, api, scope, refresh }) => Node);

// Overlay on the displayed image (8d: face boxes). `layout(box)` is called with the
// displayed image rectangle in overlay coordinates {x, y, w, h} after every
// zoom/pan/resize; boxes in the API are normalised 0..1 of the oriented image.
registerViewerOverlay({ id: 'faces', order: 10,
  create: ({ detail, api, scope }) => ({ el, layout(box) {}, destroy() {} }) });
```

## Thumbnails (`thumbs.js`)

```js
thumbUrl(id, size)              // apiUrl(`/media/${id}/thumb/${size}`) (+ ?v=edits_rev)
thumbSize(cssPx)                // 256 or 512 chosen by cssPx × devicePixelRatio
const loader = createThumbLoader({ rootMargin: '600px' });
loader.observe(img, item, cssPx);   // sets src when near the viewport; cancels when it leaves
loader.unobserve(img);
loader.destroy();
```

A failed thumbnail (e.g. `503` while derivatives are not generated yet) shows a
neutral placeholder tile with the kind icon; it is retried on the next refresh.

## Listing model (`source.js`)

`createMediaSource(api, query)` — used by the grid; usable alone for lists that are
not grids. With `sort=taken` (the default) the listing is split into **month
segments** from `/media/buckets?by=day` (exact counts, so the scroll height and the
scrubber are right before anything loads); a segment loads its items with
`/media?local_from=&local_to=` (its days) when it comes near the viewport and is evicted
when far away (memory stays bounded at any library size). Other sorts load one
linear keyset-paged segment. Items are `MediaSummary` objects.

```js
await src.init()       // reads /media/buckets (segmented) — call again to refresh
src.segments           // [{ key, month, days, count, state: 'idle'|'loading'|'loaded'|'error', items }]
src.months             // [{ key: 'YYYY-MM'|null, count, first: segment index }]
src.total / src.complete / src.filters
await src.load(segment) / src.evict(segment)
src.locate(id) → { segment, index, item } | null;  src.item(id);  src.segmentForDay('2024-05-17')
src.patchItem(id, detailOrPatch);  src.removeItems(ids);  src.matches(item)
await src.allIds(max)  // every id of the listing (keyset paging), for "select all"
src.subscribe(fn)      // ({ type: 'segment'|'reset'|'items', … })

A segment owns a range of *local* capture days (what the buckets count) and loads
`/media?local_from=&local_to=` (the same local days), so the counts match the
buckets exactly; the "No date" segment loads `/media?undated=true`.
```
