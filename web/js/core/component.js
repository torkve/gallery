// The component convention.
//
// A component is a plain function that builds DOM and returns a *component
// instance*: `{ el, destroy }`. `el` is the root Node; `destroy()` releases
// everything the component acquired (listeners on window/document, subscriptions,
// timers, object URLs, child components, in-flight requests). Components never
// reach outside their `el` except through things registered on their scope.
//
//   export function Clock() {
//     const s = scope();
//     const el = h('time');
//     const tick = () => { el.textContent = new Date().toLocaleTimeString(); };
//     tick();
//     s.interval(tick, 1000);
//     return s.component(el);
//   }
//
// Views are components too (see router.js): the router hands each view a scope
// (`ctx.scope`) that is disposed on navigation.

/**
 * A disposer collection. Everything added runs (in reverse order) on dispose().
 */
export class Scope {
  constructor() {
    this._cleanups = [];
    this._disposed = false;
    this._controller = null;
  }

  /** True once dispose() has run. */
  get disposed() {
    return this._disposed;
  }

  /** Registers a cleanup function; returns it. Runs immediately if already disposed. */
  add(fn) {
    if (typeof fn !== 'function') return fn;
    if (this._disposed) {
      runSafely(fn);
    } else {
      this._cleanups.push(fn);
    }
    return fn;
  }

  /** addEventListener that is removed on dispose. */
  listen(target, type, handler, options) {
    target.addEventListener(type, handler, options);
    this.add(() => target.removeEventListener(type, handler, options));
  }

  /** setInterval cleared on dispose; returns the id. */
  interval(fn, ms) {
    const id = setInterval(fn, ms);
    this.add(() => clearInterval(id));
    return id;
  }

  /** setTimeout cleared on dispose; returns the id. */
  timeout(fn, ms) {
    const id = setTimeout(fn, ms);
    this.add(() => clearTimeout(id));
    return id;
  }

  /** Tracks a child component instance ({ destroy }); returns it. */
  own(child) {
    if (child && typeof child.destroy === 'function') this.add(() => child.destroy());
    return child;
  }

  /** An AbortSignal aborted on dispose (shared by all callers of this scope). */
  get signal() {
    if (!this._controller) {
      this._controller = new AbortController();
      if (this._disposed) this._controller.abort();
      else this.add(() => this._controller.abort());
    }
    return this._controller.signal;
  }

  /** A child scope disposed together with this one (and disposable earlier). */
  child() {
    const c = new Scope();
    const remove = this.add(() => c.dispose());
    c.add(() => {
      const i = this._cleanups.indexOf(remove);
      if (i >= 0) this._cleanups.splice(i, 1);
    });
    return c;
  }

  /** Runs all cleanups in reverse order. Idempotent. */
  dispose() {
    if (this._disposed) return;
    this._disposed = true;
    const fns = this._cleanups.splice(0).reverse();
    for (const fn of fns) runSafely(fn);
  }

  /** Wraps an element as a component instance whose destroy() disposes this scope. */
  component(el, extra = {}) {
    return { ...extra, el, destroy: () => this.dispose() };
  }
}

function runSafely(fn) {
  try {
    fn();
  } catch (e) {
    console.error('cleanup failed', e);
  }
}

/** Creates a new Scope. */
export function scope() {
  return new Scope();
}

/**
 * Mounts a component instance (or plain Node) into a container, replacing its
 * content; returns the instance (Nodes are wrapped with a no-op destroy).
 */
export function mount(container, instance) {
  const inst = toInstance(instance);
  container.replaceChildren(inst.el);
  return inst;
}

/** Normalises a Node or { el, destroy } to a component instance. */
export function toInstance(value) {
  if (value instanceof Node) return { el: value, destroy() {} };
  if (value && value.el instanceof Node) {
    return typeof value.destroy === 'function' ? value : { ...value, destroy() {} };
  }
  throw new TypeError('expected a Node or a component instance { el, destroy }');
}
