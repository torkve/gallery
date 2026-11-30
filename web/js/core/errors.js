// Turning errors into user-facing text.

import { ApiError } from './api.js';
import { hasKey, t } from './i18n.js';
import { WebAuthnError } from './webauthn.js';

/**
 * A localized message for an error: ApiError codes map to `error.<code>` keys
 * (falling back to the server message), WebAuthn failures to `error.webauthn.<kind>`.
 */
export function errorMessage(e) {
  if (e instanceof ApiError) {
    if (e.code === 'rate_limited' && e.retryAfter) return t('error.rate_limited_after', { seconds: e.retryAfter });
    const key = `error.${e.code}`;
    if (e.code === 'validation_failed' && e.message) return e.message;
    if (hasKey(key)) return t(key);
    return e.message || t('error.internal');
  }
  if (e instanceof WebAuthnError) return t(`error.webauthn.${e.kind}`);
  if (e?.name === 'AbortError') return t('error.aborted');
  return String(e?.message ?? e ?? t('error.internal'));
}
