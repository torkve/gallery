// The photo editor (route /edit/:id, opened from the viewer).
//
// Edits are non-destructive data (DESIGN.md §4.3). The editor keeps an undo history
// of edit documents and saves the current one when the user asks: Save, or Done
// (save and close); leaving with unsaved edits asks first (in-app links, Escape) or
// offers to save them afterwards (browser Back). Saves are PUT /media/{id}/edits
// with expected_rev (a conflict asks whose version wins).
//
// The picture: geometry is drawn exactly on a canvas from the unedited source
// (`/preview?edits=none`), colours are previewed with a port of Shotwell's colour
// math, and the server's authoritative render of the unsaved state
// (POST /media/{id}/render-preview) replaces the canvas once it arrives.

import { ApiError, api as unboundApi, apiUrl, isAbort, request } from '../../core/api.js';
import { h } from '../../core/dom.js';
import { errorMessage } from '../../core/errors.js';
import { t } from '../../core/i18n.js';
import { shortcut } from '../../core/keys.js';
import { bus } from '../../core/store.js';
import { confirmDialog, openDialog } from '../../core/ui/dialog.js';
import { menuButton } from '../../core/ui/menu.js';
import { toast, toastError } from '../../core/ui/toast.js';
import { createAdjustPanel } from './adjust.js';
import { IDENTITY_ADJUSTMENTS } from './colour.js';
import { currentFileDialog, dateTimeDialog, developerDialog, developersFor, versionChoices, versionDialog } from './dialogs.js';
import { flipHorizontal, flipVertical, rotateCcw, rotateCw } from './geometry.js';
import { icon } from './icons.js';
import { createHistory, fromEdits, sameDoc, toEdits, update, validateEdits } from './model.js';
import { guessBasis, loadSource } from './source.js';
import { createStage } from './stage.js';
import { createCropTool, createRedEyeTool, createStraightenTool } from './tools.js';
import './strings.js';

const PREVIEW_DELAY = 300;
const PREVIEW_RETRIES = 20;
const CLIPBOARD_KEY = 'gallery.editor.adjustments';
const GROUP = 'shortcuts.group.editor';

/** A same-origin in-app path from ?from=, or null. */
export function safeReturn(v) {
  if (typeof v !== 'string' || !v.startsWith('/') || v.startsWith('//') || v.startsWith('/\\')) return null;
  return v;
}

/** The editor URL for an item, returning to `from` (default: the current location). */
export function editorUrl(id, { from = location.pathname + location.search, tool } = {}) {
  const q = new URLSearchParams();
  if (from) q.set('from', from);
  if (tool) q.set('tool', tool);
  return `/edit/${id}?${q}`;
}

export default async function EditorView(ctx) {
  const id = Number(ctx.params.id);
  const back = safeReturn(ctx.query.get('from')) ?? `/?view=${id}`;
  let detail = await ctx.api.get(`/media/${id}`);
  const name = detail.title || detail.file_name || `#${id}`;
  const title = t('editor.titleOf', { name });

  const heading = h('h1', { class: 'editor-title' }, title);
  const closeLink = h('a', { class: 'button editor-close', href: back, dataset: { action: 'close' } }, t('editor.close'));
  if (detail.kind !== 'photo') {
    return h('section', { class: 'view view-editor-message' },
      h('div', { class: 'view-header' }, heading),
      h('div', { class: 'card stack' }, h('p', null, t('editor.notPhoto')), h('div', null, closeLink)));
  }

  const basis = guessBasis(detail) ?? { width: detail.width || 1, height: detail.height || 1 };
  let source;
  try {
    source = await loadSource(detail, basis, ctx.signal);
  } catch (e) {
    if (e?.name === 'AbortError') throw e;
    return h('section', { class: 'view view-editor-message', dataset: { editor: 'source-failed' } },
      h('div', { class: 'view-header' }, heading),
      h('div', { class: 'card stack' },
        h('p', { class: 'notice notice-error' }, detail.offline ? t('editor.offline') : t('editor.sourceFailed')),
        h('div', null, closeLink)));
  }

  const fileOrientation = () => detail.orientation ?? 1;
  const history = createHistory(fromEdits(detail.edits, fileOrientation(), basis));
  let rev = detail.edits_rev ?? 0;
  const scope = ctx.scope;

  // ---------------------------------------------------------------- stage + tools
  const stage = createStage(scope.child());
  stage.setSource(source);
  let tool = null; // geometry tool instance
  let toolScope = null;
  let trialAdjustments = null;

  function render() {
    if (tool) stage.show({ doc: tool.trial(), mode: tool.mode });
    else stage.show({ doc: history.current, mode: 'result', adjustments: trialAdjustments });
    syncButtons();
  }

  const panelHost = h('div', { class: 'editor-panel' });
  const adjust = createAdjustPanel({
    current: () => history.current.adjustments,
    preview: (adj) => {
      trialAdjustments = adj;
      stage.clearServer();
      cancelPreview();
      setRenderState('client');
      render();
    },
    commit: (adj, label = 'editor.step.adjust') => {
      trialAdjustments = null;
      commit(update(history.current, { adjustments: adj }), label);
    },
    enhance: () => enhance(),
    readOnly: false,
  });
  stage.setHistogram((hist) => adjust.histogram(hist));

  function showPanel() {
    if (tool) {
      const applyBtn = h('button', { type: 'button', class: 'primary', dataset: { action: 'tool-apply' }, on: { click: () => closeTool(true) } }, t('editor.apply'));
      const cancelBtn = h('button', { type: 'button', dataset: { action: 'tool-cancel' }, on: { click: () => closeTool(false) } }, t('editor.cancel'));
      panelHost.replaceChildren(h('h2', { class: 'editor-panel-title' }, t(tool.label)), tool.panel, h('div', { class: 'row editor-tool-actions' }, applyBtn, cancelBtn));
    } else {
      panelHost.replaceChildren(h('h2', { class: 'editor-panel-title' }, t('editor.adjust')), adjust.el);
    }
  }

  const factories = { crop: createCropTool, straighten: createStraightenTool, redeye: createRedEyeTool };

  function openTool(kind) {
    if (tool?.id === kind) return;
    if (tool) closeTool(true);
    toolScope = scope.child();
    tool = factories[kind]({ doc: history.current, stage, scope: toolScope, onChange: render });
    root.dataset.tool = kind;
    stage.clearServer();
    cancelPreview();
    setRenderState('client');
    showPanel();
    render();
    // Focus the tool's panel itself: Enter applies and Escape cancels from there (a
    // focused <select> would swallow them, a focused button would take Enter).
    tool.panel.setAttribute('tabindex', '-1');
    tool.panel.focus({ preventScroll: true });
  }

  function closeTool(applyIt) {
    if (!tool) return;
    const next = applyIt ? tool.apply() : null;
    const label = `editor.step.${tool.id}`;
    tool.destroy();
    toolScope.dispose();
    tool = null;
    toolScope = null;
    delete root.dataset.tool;
    showPanel();
    if (next) commit(next, label);
    else {
      render();
      schedulePreview(0);
    }
  }

  // ---------------------------------------------------------------- history + saving
  function commit(doc, label) {
    if (history.push(doc, label)) changed();
    else render();
  }

  function changed() {
    adjust.sync();
    stage.clearServer();
    setRenderState('client');
    render();
    refreshSaveState();
    schedulePreview();
  }
  scope.add(history.subscribe(() => syncButtons()));

  const editsKey = (doc) => JSON.stringify(toEdits(doc, fileOrientation()));
  // The initial document (what the server holds) is the saved state.
  const save = { state: 'saved', running: null, savedKey: editsKey(history.current), message: '', abandoned: false, leaving: false };
  const dirty = () => editsKey(history.current) !== save.savedKey;
  const statusText = h('span', { class: 'editor-status-text', role: 'status', dataset: { testid: 'save-status' } });
  const retryBtn = h('button', { type: 'button', class: 'link-button', hidden: true, on: { click: () => saveNow() } }, t('editor.status.retry'));
  const renderText = h('span', { class: 'editor-render-text muted', dataset: { testid: 'render-status' } });
  const saveBtn = h('button', { type: 'button', class: 'editor-save', dataset: { action: 'save' }, disabled: true, on: { click: () => saveNow() } }, t('editor.save'));

  function setSaveState(state, message = '') {
    save.state = state;
    save.message = message;
    root.dataset.save = state;
    statusText.textContent = state === 'error' ? t('editor.status.error', { message }) : t(`editor.status.${state}`);
    retryBtn.hidden = state !== 'error';
    saveBtn.disabled = state === 'saving' || state === 'saved';
  }

  /** "saved" / "dirty" from the document (a failed save keeps its message while dirty). */
  function refreshSaveState() {
    if (save.state === 'saving') return;
    if (!dirty()) setSaveState('saved');
    else if (save.state !== 'error') setSaveState('dirty');
  }

  function setRenderState(state) {
    root.dataset.serverRender = state;
    const key = { client: 'editor.render.client', waiting: 'editor.render.waiting', shown: 'editor.render.server', mismatch: 'editor.render.mismatch', error: 'editor.render.unavailable' }[state];
    renderText.textContent = key ? t(key) : '';
  }

  /**
   * Saves the current document; resolves true when the server holds it. Saves run
   * one at a time and go through the unbound client, so leaving the editor never
   * aborts a save half-way (a PUT the server committed but the client gave up on
   * would make the next one conflict).
   */
  async function saveNow() {
    if (tool) closeTool(true);
    while (save.running) await save.running.catch(() => {});
    if (save.abandoned) return false;
    const doc = history.current;
    const edits = toEdits(doc, fileOrientation());
    const key = JSON.stringify(edits);
    if (key === save.savedKey) {
      setSaveState('saved');
      return true;
    }
    const invalid = validateEdits(edits);
    if (invalid) {
      setSaveState('error', t('editor.invalid', { reason: invalid }));
      return false;
    }
    setSaveState('saving');
    const run = unboundApi.put(`/media/${id}/edits`, { edits, expected_rev: rev }).then((res) => {
      rev = res.edits_rev;
      save.savedKey = key;
      detail = { ...detail, edits: res.edits, edits_rev: rev };
      bus.emit('media:changed', { ids: [id] });
    });
    save.running = run;
    try {
      await run;
      save.running = null;
      if (scope.disposed) return true;
      setSaveState('saved');
      refreshSaveState();
      toast(t('editor.saved'), { type: 'success' });
      return true;
    } catch (e) {
      save.running = null;
      if (scope.disposed) {
        toast(t('editor.status.error', { message: errorMessage(e) }), { type: 'error' });
        return false;
      }
      if (e instanceof ApiError && e.code === 'edit_conflict') {
        setSaveState('error', errorMessage(e));
        // Other saves wait for the answer (no second PUT with the stale revision).
        const answer = conflict(e);
        save.running = answer.catch(() => {});
        const choice = await answer.catch(() => null);
        save.running = null;
        if (choice === 'overwrite') return saveNow();
        return false;
      }
      setSaveState('error', errorMessage(e));
      return false;
    }
  }

  async function conflict(e) {
    // Not dismissible: one of the two answers decides what happens to the edits.
    const d = openDialog({
      dismissible: false,
      title: t('editor.conflict.title'),
      content: h('p', null, t('editor.conflict.body')),
      actions: [
        { label: t('editor.conflict.reload'), value: 'reload' },
        { label: t('editor.conflict.overwrite'), value: 'overwrite', primary: true },
      ],
    });
    const choice = await d.result;
    if (choice === 'overwrite') {
      const current = e.details?.edits_rev;
      if (Number.isInteger(current)) rev = current;
      else rev = (await ctx.api.get(`/media/${id}`)).edits_rev;
    } else if (choice === 'reload') {
      // Their version wins: start over from it, nothing of ours is kept.
      save.abandoned = true;
      ctx.navigate(location.pathname + location.search, { replace: true });
    }
    return choice;
  }

  // ---------------------------------------------------------------- server render
  // The authoritative picture of the current document: the saved render
  // (`/preview?v=rev`, cacheable) when it is the saved state, otherwise
  // POST /media/{id}/render-preview of the unsaved edits (503 + Retry-After while
  // the server is busy: asked again).
  const preview = { timer: 0, controller: null, shownUrl: null };

  function cancelPreview() {
    clearTimeout(preview.timer);
    preview.controller?.abort();
    preview.controller = null;
  }
  scope.add(() => {
    cancelPreview();
    if (preview.shownUrl) URL.revokeObjectURL(preview.shownUrl);
  });

  function schedulePreview(delay = PREVIEW_DELAY) {
    cancelPreview();
    if (tool || trialAdjustments) {
      setRenderState('client');
      return;
    }
    const doc = history.current;
    preview.timer = setTimeout(() => loadServerRender(doc), delay);
  }

  /** Long edge of the stage in device pixels (the render-preview size). */
  function wantedEdge() {
    const r = stage.el.getBoundingClientRect();
    const px = Math.ceil(Math.max(r.width, r.height) * (window.devicePixelRatio || 1));
    return Math.max(64, Math.min(2048, px || 2048));
  }

  async function showRender(url, doc, blobUrl) {
    const r = await stage.loadServer(url, doc);
    if (blobUrl) {
      if (r === 'shown') {
        if (preview.shownUrl) URL.revokeObjectURL(preview.shownUrl);
        preview.shownUrl = blobUrl;
      } else {
        URL.revokeObjectURL(blobUrl);
      }
    }
    if (r === 'stale' || scope.disposed) return;
    setRenderState(r);
  }

  async function loadServerRender(doc) {
    if (tool || trialAdjustments || !sameDoc(doc, history.current)) return;
    const edits = toEdits(doc, fileOrientation());
    if (validateEdits(edits)) {
      setRenderState('client');
      return;
    }
    setRenderState('waiting');
    if (JSON.stringify(edits) === save.savedKey) {
      await showRender(apiUrl(`/media/${id}/preview`, { v: rev }), doc, null);
      return;
    }
    const controller = new AbortController();
    preview.controller = controller;
    for (let attempt = 0; ; attempt++) {
      try {
        const res = await request('POST', `/media/${id}/render-preview`, {
          body: { edits, max_edge: wantedEdge() }, raw: true, signal: controller.signal, headers: { Accept: 'image/jpeg' },
        });
        const blob = await res.blob();
        if (controller.signal.aborted || !sameDoc(doc, history.current)) return;
        await showRender(URL.createObjectURL(blob), doc, true);
        return;
      } catch (e) {
        if (isAbort(e) || controller.signal.aborted) return;
        if (e instanceof ApiError && e.status === 503 && attempt < PREVIEW_RETRIES) {
          const wait = Math.min(10, Math.max(1, e.retryAfter ?? 1));
          if (!(await pause(wait * 1000, controller.signal)) || !sameDoc(doc, history.current)) return;
          continue;
        }
        if (!scope.disposed && sameDoc(doc, history.current)) setRenderState('error');
        return;
      }
    }
  }

  /** Waits `ms`; resolves false when `signal` aborts first. */
  function pause(ms, signal) {
    return new Promise((resolve) => {
      const timer = setTimeout(() => {
        signal.removeEventListener('abort', onAbort);
        resolve(true);
      }, ms);
      const onAbort = () => {
        clearTimeout(timer);
        resolve(false);
      };
      signal.addEventListener('abort', onAbort, { once: true });
    });
  }

  // ---------------------------------------------------------------- operations
  const geom = (fn, label) => () => {
    if (tool) return;
    commit(update(history.current, { orientation: fn(history.current.orientation) }), label);
  };
  const rotateLeft = geom(rotateCcw, 'editor.step.rotate');
  const rotateRight = geom(rotateCw, 'editor.step.rotate');
  const flipH = geom(flipHorizontal, 'editor.step.flip');
  const flipV = geom(flipVertical, 'editor.step.flip');

  async function enhance() {
    if (tool) closeTool(true);
    try {
      const res = await ctx.api.post(`/media/${id}/edits/enhance`, {});
      commit(update(history.current, { adjustments: { ...IDENTITY_ADJUSTMENTS, ...res.adjustments } }), 'editor.step.enhance');
      toast(t('editor.adj.enhanced'), { type: 'success' });
    } catch (e) {
      toastError(e);
    }
  }

  function undo() {
    if (tool) {
      closeTool(false);
      return;
    }
    if (history.undo()) changed();
  }
  function redo() {
    if (tool) return;
    if (history.redo()) changed();
  }

  async function revert() {
    if (tool) closeTool(false);
    const ok = await confirmDialog({ title: t('editor.revert'), message: t('editor.revertConfirm'), confirm: t('editor.revert'), danger: true });
    if (!ok) return;
    commit(fromEdits(null, fileOrientation(), history.current.basis), 'editor.step.revert');
  }

  function copyAdjustments() {
    try {
      sessionStorage.setItem(CLIPBOARD_KEY, JSON.stringify(history.current.adjustments));
      toast(t('editor.copied'));
    } catch {
      // storage unavailable
    }
  }
  function pasteAdjustments() {
    let adj = null;
    try {
      adj = JSON.parse(sessionStorage.getItem(CLIPBOARD_KEY) ?? 'null');
    } catch {
      adj = null;
    }
    if (!adj || typeof adj !== 'object') {
      toast(t('editor.nothingToPaste'));
      return;
    }
    commit(update(history.current, { adjustments: { ...IDENTITY_ADJUSTMENTS, ...adj } }), 'editor.step.paste');
  }

  async function reloadDetail(next) {
    detail = next ?? (await ctx.api.get(`/media/${id}`));
  }

  /** An open tool: apply or drop its changes (asking when it has some); false = stay. */
  async function askTool() {
    if (!tool) return true;
    if (!tool.dirty) {
      closeTool(false);
      return true;
    }
    const d = openDialog({
      title: t('editor.unsaved.title'),
      content: h('p', null, t('editor.unsaved.body', { tool: t(tool.label) })),
      actions: [
        { label: t('editor.unsaved.stay'), value: 'stay' },
        { label: t('editor.unsaved.discard'), value: 'discard', danger: true },
        { label: t('editor.unsaved.apply'), value: 'apply', primary: true },
      ],
    });
    const choice = await d.result;
    if (choice !== 'apply' && choice !== 'discard') return false;
    closeTool(choice === 'apply');
    return true;
  }

  /**
   * Asks what to do with unsaved edits (an open tool first).
   * Resolves 'save' | 'discard' | 'stay'; 'none' when nothing is unsaved.
   */
  async function askUnsaved() {
    if (!(await askTool())) return 'stay';
    if (!dirty()) return 'none';
    const d = openDialog({
      title: t('editor.unsavedEdits.title'),
      content: h('p', null, t('editor.unsavedEdits.body')),
      actions: [
        { label: t('editor.unsaved.stay'), value: 'stay' },
        { label: t('editor.unsavedEdits.discard'), value: 'discard', danger: true },
        { label: t('editor.unsavedEdits.save'), value: 'save', primary: true },
      ],
    });
    const choice = await d.result;
    return choice === 'save' || choice === 'discard' ? choice : 'stay';
  }

  /** Before an action that reloads the editor: false when the user stays. */
  async function settle() {
    const choice = await askUnsaved();
    if (choice === 'stay') return false;
    if (choice === 'save') return saveNow();
    return true;
  }

  /** Starts the editor over (another rendition is another source and basis). */
  function restart() {
    save.leaving = true;
    ctx.navigate(location.pathname + location.search, { replace: true });
  }

  async function changeDeveloper() {
    if (!(await settle())) return;
    const next = await developerDialog({ api: ctx.api, detail });
    if (!next) return;
    restart();
  }

  async function uploadVersion() {
    if (!(await settle())) return;
    const r = await versionDialog({ api: ctx.api, detail });
    if (!r) return;
    bus.emit('media:changed', { ids: [id] });
    restart();
  }

  async function switchVersion() {
    if (!(await settle())) return;
    const next = await currentFileDialog({ api: ctx.api, detail });
    if (!next) return;
    bus.emit('media:changed', { ids: [id] });
    restart();
  }

  async function adjustDate() {
    const next = await dateTimeDialog({ api: ctx.api, detail });
    if (next) {
      await reloadDetail(next);
      bus.emit('media:changed', { ids: [id] });
    }
  }

  // ---------------------------------------------------------------- toolbar
  const btn = (action, label, iconName, run, extra = {}) => h('button', {
    type: 'button', class: ['icon-button', extra.toggle && 'editor-toggle'], 'aria-label': t(label), title: t(label),
    dataset: { action }, 'aria-pressed': extra.toggle ? 'false' : undefined,
    on: { click: run },
  }, icon(iconName));

  const buttons = {
    rotateLeft: btn('rotate-left', 'editor.rotateLeft', 'rotateLeft', rotateLeft),
    rotateRight: btn('rotate-right', 'editor.rotateRight', 'rotateRight', rotateRight),
    flipH: btn('flip-h', 'editor.flipH', 'flipH', flipH),
    flipV: btn('flip-v', 'editor.flipV', 'flipV', flipV),
    crop: btn('crop', 'editor.crop', 'crop', () => (tool?.id === 'crop' ? closeTool(true) : openTool('crop')), { toggle: true }),
    straighten: btn('straighten', 'editor.straighten', 'straighten', () => (tool?.id === 'straighten' ? closeTool(true) : openTool('straighten')), { toggle: true }),
    redeye: btn('redeye', 'editor.redeye', 'redeye', () => (tool?.id === 'redeye' ? closeTool(true) : openTool('redeye')), { toggle: true }),
    enhance: btn('enhance', 'editor.enhance', 'enhance', () => enhance()),
    undo: btn('undo', 'editor.undo', 'undo', undo),
    redo: btn('redo', 'editor.redo', 'redo', redo),
    revert: btn('revert', 'editor.revert', 'revert', revert),
  };
  const more = menuButton({
    label: t('editor.more'), icon: 'more', class: 'editor-more',
    items: () => [
      { label: t('editor.dateTime'), run: adjustDate },
      developersFor(detail).length > 1 ? { label: t('editor.developer'), run: changeDeveloper } : null,
      versionChoices(detail).length > 1 ? { label: t('editor.switchVersion'), run: switchVersion } : null,
      { label: t('editor.uploadVersion'), run: uploadVersion },
      { separator: true },
      { label: t('editor.copyAdjustments'), run: copyAdjustments },
      { label: t('editor.pasteAdjustments'), run: pasteAdjustments },
    ].filter(Boolean),
  });
  more.dataset.action = 'more';

  function syncButtons() {
    const busyTool = !!tool;
    for (const k of ['rotateLeft', 'rotateRight', 'flipH', 'flipV', 'enhance', 'revert']) buttons[k].disabled = busyTool;
    for (const k of ['crop', 'straighten', 'redeye']) buttons[k].setAttribute('aria-pressed', String(tool?.id === k));
    buttons.undo.disabled = !history.canUndo && !tool;
    buttons.redo.disabled = !history.canRedo || busyTool;
    const ul = history.undoLabel;
    const rl = history.redoLabel;
    buttons.undo.title = ul ? t('editor.undoStep', { step: t(ul) }) : t('editor.undo');
    buttons.redo.title = rl ? t('editor.redoStep', { step: t(rl) }) : t('editor.redo');
  }

  const toolbar = h('div', { class: 'editor-toolbar', role: 'toolbar', 'aria-label': t('editor.group') },
    h('div', { class: 'editor-toolbar-group' }, buttons.rotateLeft, buttons.rotateRight, buttons.flipH, buttons.flipV),
    h('div', { class: 'editor-toolbar-group' }, buttons.crop, buttons.straighten, buttons.redeye, buttons.enhance),
    h('div', { class: 'editor-toolbar-group' }, buttons.undo, buttons.redo, buttons.revert, more));

  const root = h('section', { class: 'view view-editor', dataset: { mediaId: id, source: source.kind } },
    h('div', { class: 'editor-header' }, heading,
      h('div', { class: 'row editor-header-actions' },
        saveBtn,
        h('button', { type: 'button', class: 'primary editor-close', dataset: { action: 'close' }, on: { click: () => done() } }, t('editor.close')))),
    toolbar,
    h('div', { class: 'editor-body' }, stage.el, panelHost),
    h('div', { class: 'editor-status' }, statusText, retryBtn, renderText));

  // ---------------------------------------------------------------- shortcuts
  const sc = (combo, fn, description, opts = {}) => scope.add(shortcut(combo, (e) => {
    const r = fn(e);
    return r === false ? false : undefined;
  }, { description, group: GROUP, ...opts }));
  sc('mod+r', rotateRight, 'editor.rotateRight');
  sc('mod+shift+r', rotateLeft, 'editor.rotateLeft');
  sc('mod+o', () => buttons.crop.click(), 'editor.crop');
  sc('mod+a', () => buttons.straighten.click(), 'editor.straighten');
  sc('mod+y', () => buttons.redeye.click(), 'editor.redeye');
  sc('mod+d', () => {
    if (tool) closeTool(true);
    adjust.el.querySelector('input')?.focus();
  }, 'editor.adjust');
  sc('mod+e', () => enhance(), 'editor.enhance');
  sc('mod+z', undo, 'editor.undo');
  sc('mod+shift+z', redo, 'editor.redo');
  sc('F4', adjustDate, 'editor.dateTime');
  sc('mod+Enter', uploadVersion, 'editor.uploadVersion');
  sc('mod+shift+c', copyAdjustments, 'editor.copyAdjustments');
  sc('mod+shift+v', pasteAdjustments, 'editor.pasteAdjustments');
  sc('Enter', (e) => {
    // Enter on a focused button, link or select keeps its own meaning.
    if (!tool || (e.target instanceof Element && e.target.closest('button, a, select'))) return false;
    closeTool(true);
    return undefined;
  }, 'editor.apply');
  sc('Escape', () => {
    if (tool) closeTool(false);
    else leave(back);
  }, 'editor.cancel');
  sc('mod+s', () => {
    saveNow();
  }, 'editor.save', { allowInInput: true });
  for (const [key, dx, dy] of [['ArrowLeft', -1, 0], ['ArrowRight', 1, 0], ['ArrowUp', 0, -1], ['ArrowDown', 0, 1]]) {
    sc(key, () => (tool?.nudge ? tool.nudge(dx, dy, false) : false), null);
    sc(`shift+${key}`, () => (tool?.nudge ? tool.nudge(dx, dy, true) : false), null);
  }
  sc('Delete', () => (tool?.removeSelected ? tool.removeSelected() || false : false), 'editor.redeye.remove');

  // ---------------------------------------------------------------- leaving
  const unsaved = () => (dirty() && !save.abandoned) || !!tool?.dirty;

  /** Done: save (when there is anything to save) and close. */
  async function done() {
    if (!(await askTool())) return;
    if (dirty() && !(await saveNow())) return;
    go(back);
  }

  /** Leaves for `to`, asking about unsaved edits first. */
  async function leave(to) {
    const choice = await askUnsaved();
    if (choice === 'stay') return;
    if (choice === 'save' && !(await saveNow())) return;
    go(to);
  }

  function go(to) {
    save.leaving = true;
    ctx.navigate(to, { replace: to === back });
  }

  // In-app links (the shell navigation, breadcrumbs): ask about unsaved edits and an
  // open tool's changes first. Captured before the router's own click handler.
  scope.listen(document, 'click', (e) => {
    if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    const a = e.target instanceof Element ? e.target.closest('a[href]') : null;
    if (!a || a.target || a.hasAttribute('download')) return;
    const url = new URL(a.href, location.href);
    if (url.origin !== location.origin || /^\/api(\/|$)/.test(url.pathname)) return;
    if (!unsaved()) return;
    e.preventDefault();
    e.stopPropagation();
    leave(url.pathname + url.search + url.hash);
  }, true);
  // Leaving by any other way (browser Back, a programmatic navigation) cannot be
  // asked about beforehand: offer to save the edits afterwards.
  // An open tool's unapplied changes count as edits here (applied, as Done would).
  scope.add(bus.on('route:leaving', () => {
    if (save.leaving || save.abandoned) return;
    const doc = tool?.dirty ? tool.apply() ?? history.current : history.current;
    if (editsKey(doc) === save.savedKey) return;
    save.leaving = true;
    offerSaveAfterLeaving(doc).catch((e) => console.warn('editor: offer to save failed', e));
  }));
  scope.listen(window, 'beforeunload', (e) => {
    if (!unsaved()) return;
    e.preventDefault();
    e.returnValue = '';
  });

  /** A toast after leaving with unsaved edits; its action saves them. */
  async function offerSaveAfterLeaving(doc) {
    // A save still in flight may cover the edits (and moves the revision on).
    while (save.running) await save.running.catch(() => {});
    if (save.abandoned || editsKey(doc) === save.savedKey) return;
    const edits = toEdits(doc, fileOrientation());
    if (validateEdits(edits)) return;
    const expected = rev;
    toast(t('editor.unsavedEdits.left', { name }), {
      type: 'error',
      timeout: 15000,
      action: {
        label: t('editor.unsavedEdits.save'),
        run: async () => {
          try {
            await unboundApi.put(`/media/${id}/edits`, { edits, expected_rev: expected });
            bus.emit('media:changed', { ids: [id] });
            toast(t('editor.savedOf', { name }), { type: 'success' });
          } catch (e) {
            toastError(e);
          }
        },
      },
    });
  }

  // ---------------------------------------------------------------- start
  setSaveState('saved');
  setRenderState('client');
  showPanel();
  render();
  // An already edited item: the server's render of it is current.
  if (detail.edits) schedulePreview(0);
  const wanted = ctx.query.get('tool');
  if (wanted && factories[wanted]) openTool(wanted);

  // Hooks for the browser tests (no effect on the UI).
  root.editor = {
    history, stage, get tool() { return tool; }, save: saveNow, flush: saveNow, openTool, closeTool,
    get rev() { return rev; }, get saveState() { return save.state; }, get dirty() { return dirty(); },
    source, toEdits: () => toEdits(history.current, fileOrientation()),
  };

  return {
    el: root,
    title,
    destroy() {
      cancelPreview();
      if (tool) {
        tool.destroy();
        tool = null;
      }
    },
  };
}
