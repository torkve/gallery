// The fetch wrapper for /api/v1 (docs/API.md).
//
//   import { api, ApiError } from '../core/api.js';
//   const tags = await ctx.api.get('/tags');                       // view-bound: aborted on navigation
//   const page = await api.get('/media', { query: { limit: 100, tag: 3 } });
//   await api.post('/media/trash', { media: [1, 2] });
//   await api.patch(`/media/${id}`, { rating: 5 });
//   await api.del(`/account/passkeys/${id}`);
//
// - JSON in and out; 204 → null. Every request sends `X-Requested-With: gallery`
//   (the server's CSRF check) and same-origin credentials (the session cookie).
// - Errors become ApiError { status, code, message, details } from the error
//   envelope; branch on `code`, never on `message`. Network failures have code
//   "network"; aborts re-throw the DOMException (test with isAbort(e)).
// - `unauthenticated` (401) calls the unauthenticated handler (app.js: back to
//   /login?next=…) unless `{ auth: false }`.
// - `reauth_required` (403) calls the re-auth handler (a dialog asking for a passkey
//   or password + second factor) and retries the request once on success; pass
//   `{ reauth: false }` to get the error instead.
// - Pagination: `api.pages(path, opts)` is an async iterator over pages following
//   `next`; `createPager(path, opts)` loads page after page for "load more" UIs.
// - Views use `ctx.api` (bound to the view's AbortSignal), so leaving a view aborts
//   its requests. Long-lived components use `api.with(scope.signal)`.

export const API_BASE = '/api/v1';

/** An error answered by the API (or a network failure). */
export class ApiError extends Error {
  constructor({ status = 0, code = 'internal', message = '', details = null, retryAfter = null } = {}) {
    super(message || code);
    this.name = 'ApiError';
    this.status = status;
    this.code = code;
    this.details = details;
    this.retryAfter = retryAfter;
  }
}

/** True for an AbortError (request aborted by navigation or the caller). */
export function isAbort(e) {
  return e?.name === 'AbortError';
}

let transport = (url, init) => fetch(url, init);
let urlRewriter = null;
let onUnauthenticated = null;
let reauthHandler = null;

/** Replaces fetch (the mock module uses this). */
export function setTransport(fn) {
  transport = fn;
}

/** Rewrites URLs built by apiUrl() (the mock maps media URLs to a placeholder). */
export function setUrlRewriter(fn) {
  urlRewriter = fn;
}

/** Called with the ApiError when a request answers `unauthenticated`. */
export function setUnauthenticatedHandler(fn) {
  onUnauthenticated = fn;
}

/**
 * Registers the re-authentication handler: an async function that resolves when
 * the user re-authenticated and rejects (or resolves false) when they gave up.
 */
export function setReauthHandler(fn) {
  reauthHandler = fn;
}

/** Builds a query string from an object (null/undefined skipped, arrays repeated). */
export function queryString(query) {
  if (!query) return '';
  const p = new URLSearchParams();
  for (const [k, v] of Object.entries(query)) {
    if (v === undefined || v === null || v === '') continue;
    if (Array.isArray(v)) for (const item of v) p.append(k, String(item));
    else p.append(k, String(v));
  }
  const s = p.toString();
  return s ? `?${s}` : '';
}

/**
 * The absolute URL of an API path, for <img src>, <video src>, download links.
 * `apiUrl('/media/5/thumb/256')` → "/api/v1/media/5/thumb/256".
 */
export function apiUrl(path, query) {
  const url = API_BASE + path + queryString(query);
  return urlRewriter ? urlRewriter(url) : url;
}

let reauthInFlight = null;
let lastReauthAt = 0;

/**
 * Runs (or joins) the re-auth prompt. A request that was sent before the last
 * successful re-authentication finished just retries: its reauth_required answer
 * predates the fresh session.
 */
async function runReauth(error, startedAt) {
  if (!reauthHandler) return false;
  if (startedAt < lastReauthAt) return true;
  // Concurrent requests share one prompt.
  if (!reauthInFlight) {
    reauthInFlight = Promise.resolve()
      .then(() => reauthHandler(error))
      .then((ok) => {
        if (ok !== false) lastReauthAt = performance.now();
        return ok;
      })
      .catch(() => false)
      .finally(() => {
        reauthInFlight = null;
      });
  }
  return (await reauthInFlight) !== false;
}

function isBodyInit(body) {
  return (
    body instanceof FormData ||
    body instanceof Blob ||
    body instanceof ArrayBuffer ||
    ArrayBuffer.isView(body) ||
    body instanceof URLSearchParams ||
    typeof body === 'string'
  );
}

async function parseError(res) {
  let envelope = null;
  try {
    envelope = await res.json();
  } catch {
    // Not JSON (proxy error page, etc.).
  }
  const err = envelope?.error;
  const retry = res.headers.get('retry-after');
  return new ApiError({
    status: res.status,
    code: err?.code ?? (res.status === 401 ? 'unauthenticated' : res.status >= 500 ? 'internal' : 'bad_request'),
    message: err?.message ?? res.statusText,
    details: err?.details ?? null,
    retryAfter: retry !== null && /^\d+$/.test(retry) ? Number(retry) : null,
  });
}

/**
 * Sends one request.
 *
 * @param {string} method
 * @param {string} path  API path below /api/v1, e.g. "/media/5"
 * @param {object} [opts]
 * @param {object} [opts.query]    query parameters
 * @param {any}    [opts.body]     plain object → JSON; FormData/Blob/ArrayBuffer/string as is
 * @param {AbortSignal} [opts.signal]
 * @param {object} [opts.headers]  extra headers
 * @param {boolean} [opts.raw]     resolve with the Response instead of parsed JSON
 * @param {boolean} [opts.auth=true]   false: do not run the unauthenticated handler
 * @param {boolean} [opts.reauth=true] false: do not prompt for re-authentication
 */
export async function request(method, path, opts = {}) {
  const { query, body, signal, headers = {}, raw = false, auth = true, reauth = true } = opts;
  const init = {
    method,
    credentials: 'same-origin',
    headers: { Accept: 'application/json', 'X-Requested-With': 'gallery', ...headers },
    signal,
  };
  if (body !== undefined) {
    if (isBodyInit(body)) {
      init.body = body;
    } else {
      init.body = JSON.stringify(body);
      init.headers['Content-Type'] = 'application/json';
    }
  }
  const url = API_BASE + path + queryString(query);
  const startedAt = performance.now();
  let res;
  try {
    res = await transport(url, init);
  } catch (e) {
    if (isAbort(e)) throw e;
    throw new ApiError({ status: 0, code: 'network', message: String(e?.message ?? e) });
  }
  if (res.ok) {
    if (raw) return res;
    if (res.status === 204 || res.status === 205) return null;
    const type = res.headers.get('content-type') ?? '';
    if (!type.includes('json')) return res;
    return res.json();
  }
  const error = await parseError(res);
  if (error.code === 'unauthenticated' && auth && onUnauthenticated) {
    onUnauthenticated(error);
  }
  if (error.code === 'reauth_required' && reauth && !signal?.aborted) {
    if (await runReauth(error, startedAt)) {
      return request(method, path, { ...opts, reauth: false });
    }
  }
  throw error;
}

/**
 * Async iterator over the pages of a keyset-paginated list:
 *   for await (const items of api.pages('/admin/audit', { query: { limit: 100 } })) …
 */
export async function* pages(path, opts = {}) {
  let cursor = opts.query?.cursor ?? null;
  for (;;) {
    const page = await request('GET', path, { ...opts, query: { ...opts.query, cursor } });
    yield page.items ?? [];
    if (!page.next) return;
    cursor = page.next;
  }
}

/**
 * A "load more" pager over a keyset-paginated list.
 *
 *   const pager = createPager(ctx.api, '/admin/users', { query: { limit: 50 } });
 *   const first = await pager.more();      // items of page 1
 *   if (!pager.done) await pager.more();   // items of page 2
 *
 * more() while a page is loading returns the same promise.
 */
export function createPager(client, path, opts = {}) {
  let cursor = null;
  let done = false;
  let loading = null;
  let total = 0;
  let generation = 0; // bumped by reset(): results of older requests are dropped
  return {
    get done() {
      return done;
    },
    get loading() {
      return loading !== null;
    },
    get count() {
      return total;
    },
    more() {
      if (done) return Promise.resolve([]);
      if (loading) return loading;
      const gen = generation;
      const p = client
        .get(path, { ...opts, query: { ...opts.query, cursor } })
        .then((page) => {
          if (gen !== generation) return []; // reset() meanwhile: stale page
          const items = page.items ?? [];
          total += items.length;
          cursor = page.next ?? null;
          done = !cursor;
          return items;
        })
        .finally(() => {
          if (loading === p) loading = null;
        });
      loading = p;
      return p;
    },
    /** Starts over from the first page; a page still loading is discarded. */
    reset() {
      generation += 1;
      loading = null;
      cursor = null;
      done = false;
      total = 0;
    },
  };
}

function client(defaultSignal) {
  const withSignal = (opts = {}) => (defaultSignal && !opts.signal ? { ...opts, signal: defaultSignal } : opts);
  return {
    request: (method, path, opts) => request(method, path, withSignal(opts)),
    get: (path, opts) => request('GET', path, withSignal(opts)),
    post: (path, body, opts) => request('POST', path, withSignal({ ...opts, body: body ?? {} })),
    put: (path, body, opts) => request('PUT', path, withSignal({ ...opts, body })),
    patch: (path, body, opts) => request('PATCH', path, withSignal({ ...opts, body })),
    del: (path, opts) => request('DELETE', path, withSignal(opts)),
    pages: (path, opts) => pages(path, withSignal(opts)),
    /** A client whose requests use `signal` unless given another one. */
    with: (signal) => client(signal),
    get signal() {
      return defaultSignal ?? null;
    },
  };
}

/** The unbound client (requests are not aborted on navigation). */
export const api = client(null);
