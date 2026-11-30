// Saved-search operations (rename, delete) shared by the list, the result view and
// the sidebar. They announce changes on the bus (`searches:changed`).

import { t } from '../../core/i18n.js';
import { bus } from '../../core/store.js';
import { confirmDialog, promptDialog } from '../../core/ui/dialog.js';
import { toast } from '../../core/ui/toast.js';
import './strings.js';

export async function renameSearch(api, sv) {
  const name = await promptDialog({ title: t('search.saved.renameTitle'), label: t('common.name'), value: sv.name, confirm: t('common.save'), maxLength: 200 });
  if (!name || name === sv.name) return null;
  const out = await api.patch(`/searches/${sv.id}`, { name });
  bus.emit('searches:changed', { id: sv.id });
  return out;
}

export async function deleteSearch(api, sv) {
  const ok = await confirmDialog({ title: t('search.saved.deleteTitle'), message: t('search.saved.deleteMessage', { name: sv.name }), confirm: t('common.delete'), danger: true });
  if (!ok) return null;
  await api.del(`/searches/${sv.id}`);
  bus.emit('searches:changed', { deleted: sv.id });
  toast(t('search.saved.deleted', { name: sv.name }), { type: 'success' });
  return true;
}
