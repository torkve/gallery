// The route table and the navigation menu — the only shared registry of views.
//
// To add a view: create js/views/<area>/<name>.js (default export = view function,
// see js/core/router.js) and add ONE line to ROUTES. To take over a placeholder,
// replace its loader `() => import('./views/placeholder.js')` with your module and
// drop the `owner` field. Order matters: the first matching pattern wins; keep the
// "*" route last.
//
// Route meta: title (i18n key), nav (NAV id to highlight), role (minimum role),
// public (no session needed), guestOnly (redirect away when logged in), layout
// ("public" for the centred auth layout), owner (package building a placeholder).

import { route } from './core/router.js';
// 8d: editor / people / map hooks in the shared grid and viewer (js/media/extensions.js).
import './views/editor/register.js';
import './views/people/register.js';
import './views/map/register.js';
// 8c: bulk actions, viewer slots, sidebar saved searches, drag-and-drop upload.
import './views/organize/boot.js';

const placeholder = () => import('./views/placeholder.js');

export const ROUTES = [
  // Auth (public)
  route('/login', () => import('./views/auth/login.js'), { title: 'auth.login.title', public: true, guestOnly: true, layout: 'public' }),
  route('/setup', () => import('./views/auth/setup.js'), { title: 'auth.setup.title', public: true, layout: 'public', mode: 'setup' }),
  route('/invite', () => import('./views/auth/setup.js'), { title: 'auth.invite.title', public: true, layout: 'public', mode: 'invite' }),

  // Library — 8b: timeline, grid, viewer
  route('/', () => import('./views/library/timeline.js'), { title: 'nav.timeline', nav: 'timeline' }),
  route('/hidden', () => import('./views/library/hidden.js'), { title: 'library.hidden.title', nav: 'timeline', role: 'admin' }),
  // Library — 8c: events, tags, search, flagged, last import, duplicates, trash, upload
  route('/events', () => import('./views/events/list.js'), { title: 'nav.events', nav: 'events' }),
  route('/events/:id', () => import('./views/events/detail.js'), { title: 'nav.events', nav: 'events' }),
  route('/tags', () => import('./views/tags/tree.js'), { title: 'nav.tags', nav: 'tags' }),
  route('/tags/:id', () => import('./views/tags/detail.js'), { title: 'nav.tags', nav: 'tags' }),
  route('/searches', () => import('./views/search/searches.js'), { title: 'nav.searches', nav: 'searches' }),
  route('/searches/new', () => import('./views/search/edit.js'), { title: 'search.edit.newTitle', nav: 'searches', role: 'editor', mode: 'new' }),
  route('/searches/:id', () => import('./views/search/saved.js'), { title: 'nav.searches', nav: 'searches' }),
  route('/searches/:id/edit', () => import('./views/search/edit.js'), { title: 'nav.searches', nav: 'searches', role: 'editor', mode: 'edit' }),
  route('/flagged', () => import('./views/library/flagged.js'), { title: 'nav.flagged', nav: 'flagged' }),
  route('/last-import', () => import('./views/library/last-import.js'), { title: 'nav.lastImport', nav: 'lastImport' }),
  route('/duplicates', () => import('./views/duplicates/duplicates.js'), { title: 'nav.duplicates', nav: 'duplicates' }),
  route('/trash', () => import('./views/library/trash.js'), { title: 'nav.trash', nav: 'trash' }),
  route('/missing', () => import('./views/library/missing.js'), { title: 'nav.missing', nav: 'missing', role: 'editor' }),
  route('/folders', () => import('./views/folders/view.js'), { title: 'nav.folders', nav: 'folders' }),
  route('/upload', () => import('./views/upload/view.js'), { title: 'nav.upload', nav: 'upload', role: 'editor' }),
  // Library — 8d: editor, people, map
  route('/edit/:id', () => import('./views/editor/view.js'), { title: 'nav.timeline', nav: 'timeline', role: 'editor' }),
  route('/people', () => import('./views/people/list.js'), { title: 'nav.people', nav: 'people' }),
  route('/people/unknown', () => import('./views/people/clusters.js'), { title: 'nav.people', nav: 'people' }),
  route('/people/suggestions', () => import('./views/people/suggestions.js'), { title: 'nav.people', nav: 'people' }),
  route('/people/:id', () => import('./views/people/detail.js'), { title: 'nav.people', nav: 'people' }),
  route('/map', () => import('./views/map/view.js'), { title: 'nav.map', nav: 'map' }),
  route('/map/media', () => import('./views/map/area.js'), { title: 'nav.map', nav: 'map' }),
  route('/map/places', () => import('./views/map/places.js'), { title: 'nav.map', nav: 'map' }),
  route('/map/places/:id', () => import('./views/map/places.js'), { title: 'nav.map', nav: 'map' }),

  // Account (8a)
  route('/settings', () => import('./views/settings/profile.js'), { title: 'settings.title', nav: 'settings' }),
  route('/settings/security', () => import('./views/settings/security.js'), { title: 'settings.tab.security', nav: 'settings' }),
  route('/settings/sessions', () => import('./views/settings/sessions.js'), { title: 'settings.tab.sessions', nav: 'settings' }),
  route('/settings/devices', () => import('./views/settings/devices.js'), { title: 'settings.tab.devices', nav: 'settings' }),

  // Administration (8a)
  route('/admin', () => import('./views/admin/users.js'), { title: 'admin.tab.users', nav: 'admin', role: 'admin' }),
  route('/admin/users', () => import('./views/admin/users.js'), { title: 'admin.tab.users', nav: 'admin', role: 'admin' }),
  route('/admin/jobs', () => import('./views/admin/jobs.js'), { title: 'admin.tab.jobs', nav: 'admin', role: 'admin' }),
  route('/admin/audit', () => import('./views/admin/audit.js'), { title: 'admin.tab.audit', nav: 'admin', role: 'admin' }),
  route('/admin/status', () => import('./views/admin/status.js'), { title: 'admin.tab.status', nav: 'admin', role: 'admin' }),
  route('/admin/import', () => import('./views/admin/import-report.js'), { title: 'admin.tab.import', nav: 'admin', role: 'admin' }),

  route('/forbidden', () => import('./views/not-found.js'), { title: 'forbidden.title', kind: 'forbidden' }),
  route('*', () => import('./views/not-found.js'), { title: 'notFound.title' }),
];

// Navigation entries (shell sidebar). `role` hides an entry from lower roles.
export const NAV = [
  { section: 'library', items: [
    { id: 'timeline', href: '/', label: 'nav.timeline', icon: 'timeline' },
    { id: 'events', href: '/events', label: 'nav.events', icon: 'events' },
    { id: 'tags', href: '/tags', label: 'nav.tags', icon: 'tags' },
    { id: 'people', href: '/people', label: 'nav.people', icon: 'people' },
    { id: 'map', href: '/map', label: 'nav.map', icon: 'map' },
    { id: 'searches', href: '/searches', label: 'nav.searches', icon: 'search' },
    { id: 'folders', href: '/folders', label: 'nav.folders', icon: 'folder' },
  ] },
  { section: 'collections', items: [
    { id: 'flagged', href: '/flagged', label: 'nav.flagged', icon: 'flag' },
    { id: 'lastImport', href: '/last-import', label: 'nav.lastImport', icon: 'import' },
    { id: 'duplicates', href: '/duplicates', label: 'nav.duplicates', icon: 'duplicates' },
    { id: 'trash', href: '/trash', label: 'nav.trash', icon: 'trash' },
    // Only editors can act on missing files (remove them from the library).
    { id: 'missing', href: '/missing', label: 'nav.missing', icon: 'missing', role: 'editor' },
  ] },
  { section: 'manage', items: [
    { id: 'upload', href: '/upload', label: 'nav.upload', icon: 'upload', role: 'editor' },
    { id: 'settings', href: '/settings', label: 'nav.settings', icon: 'settings' },
    { id: 'admin', href: '/admin', label: 'nav.admin', icon: 'admin', role: 'admin' },
  ] },
];
