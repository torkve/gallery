// WebAuthn glue between the server's JSON and navigator.credentials.
//
// The server (webauthn-rs 0.6) sends PublicKeyCredential{Creation,Request}Options
// as JSON with binary fields base64url-encoded without padding: `challenge`,
// `user.id`, `excludeCredentials[].id`, `allowCredentials[].id`. It expects the
// credential back in the same encoding, shaped like webauthn-rs's
// RegisterPublicKeyCredential / PublicKeyCredential:
//
//   { id, rawId, type: "public-key",
//     response: { clientDataJSON, attestationObject, transports? }            (create)
//     response: { clientDataJSON, authenticatorData, signature, userHandle }  (get)
//     extensions: getClientExtensionResults() }
//
// The conversion is done by hand (not PublicKeyCredential.parse*FromJSON) so it
// works in every browser with WebAuthn and tolerates extra fields.

/** Encodes bytes as base64url without padding. */
export function b64urlEncode(buffer) {
  const bytes = buffer instanceof Uint8Array ? buffer : new Uint8Array(buffer);
  let s = '';
  for (let i = 0; i < bytes.length; i += 0x8000) {
    s += String.fromCharCode.apply(null, bytes.subarray(i, i + 0x8000));
  }
  return btoa(s).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
}

/** Decodes base64url (padding optional; plain base64 accepted too) to a Uint8Array. */
export function b64urlDecode(text) {
  const b64 = String(text).replace(/-/g, '+').replace(/_/g, '/');
  const padded = b64 + '='.repeat((4 - (b64.length % 4)) % 4);
  const bin = atob(padded);
  const out = new Uint8Array(bin.length);
  for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
  return out;
}

/** Whether this browser can do WebAuthn at all (secure context + API). */
export function webauthnAvailable() {
  return window.isSecureContext && typeof window.PublicKeyCredential === 'function' && !!navigator.credentials;
}

function dropNulls(value) {
  if (Array.isArray(value)) return value.map(dropNulls);
  if (value && typeof value === 'object' && !(value instanceof Uint8Array)) {
    const out = {};
    for (const [k, v] of Object.entries(value)) {
      if (v !== null && v !== undefined) out[k] = dropNulls(v);
    }
    return out;
  }
  return value;
}

function unwrap(options) {
  // Accept both the bare options and webauthn-rs's { publicKey: … } wrapper.
  return dropNulls(options && options.publicKey ? options.publicKey : options);
}

function descriptors(list) {
  return (list ?? []).map((c) => ({ ...c, id: b64urlDecode(c.id) }));
}

/** Server JSON → PublicKeyCredentialCreationOptions. */
export function creationOptionsFromJSON(json) {
  const o = unwrap(json);
  const out = { ...o, challenge: b64urlDecode(o.challenge), user: { ...o.user, id: b64urlDecode(o.user.id) } };
  if (o.excludeCredentials) out.excludeCredentials = descriptors(o.excludeCredentials);
  return out;
}

/** Server JSON → PublicKeyCredentialRequestOptions. */
export function requestOptionsFromJSON(json) {
  const o = unwrap(json);
  const out = { ...o, challenge: b64urlDecode(o.challenge) };
  if (o.allowCredentials) out.allowCredentials = descriptors(o.allowCredentials);
  return out;
}

function extensionResults(cred) {
  try {
    return cred.getClientExtensionResults?.() ?? {};
  } catch {
    return {};
  }
}

/** Registration credential → JSON the server accepts. */
export function registrationToJSON(cred) {
  const r = cred.response;
  const response = {
    clientDataJSON: b64urlEncode(r.clientDataJSON),
    attestationObject: b64urlEncode(r.attestationObject),
  };
  const transports = typeof r.getTransports === 'function' ? r.getTransports() : null;
  if (transports && transports.length) response.transports = transports;
  return {
    id: cred.id,
    rawId: b64urlEncode(cred.rawId),
    type: cred.type,
    response,
    extensions: extensionResults(cred),
  };
}

/** Assertion credential → JSON the server accepts. */
export function assertionToJSON(cred) {
  const r = cred.response;
  const response = {
    clientDataJSON: b64urlEncode(r.clientDataJSON),
    authenticatorData: b64urlEncode(r.authenticatorData),
    signature: b64urlEncode(r.signature),
  };
  if (r.userHandle && r.userHandle.byteLength) response.userHandle = b64urlEncode(r.userHandle);
  return {
    id: cred.id,
    rawId: b64urlEncode(cred.rawId),
    type: cred.type,
    response,
    extensions: extensionResults(cred),
  };
}

/** Error thrown when the user cancelled or the authenticator refused. */
export class WebAuthnError extends Error {
  constructor(kind, cause) {
    super(kind);
    this.name = 'WebAuthnError';
    this.kind = kind; // "cancelled" | "unsupported" | "exists" | "security" | "failed"
    this.cause = cause;
  }
}

function classify(e) {
  if (e instanceof WebAuthnError) return e;
  switch (e?.name) {
    case 'AbortError':
      return e; // propagate aborts unchanged
    case 'NotAllowedError':
      return new WebAuthnError('cancelled', e);
    case 'InvalidStateError':
      return new WebAuthnError('exists', e);
    case 'NotSupportedError':
      return new WebAuthnError('unsupported', e);
    case 'SecurityError':
      return new WebAuthnError('security', e);
    default:
      return new WebAuthnError('failed', e);
  }
}

/** Runs navigator.credentials.create with server options; resolves to the JSON credential. */
export async function createCredential(options, { signal } = {}) {
  if (!webauthnAvailable()) throw new WebAuthnError('unsupported');
  try {
    const cred = await navigator.credentials.create({ publicKey: creationOptionsFromJSON(options), signal });
    if (!cred) throw new WebAuthnError('cancelled');
    return registrationToJSON(cred);
  } catch (e) {
    throw classify(e);
  }
}

/** Runs navigator.credentials.get with server options; resolves to the JSON assertion. */
export async function getAssertion(options, { signal, mediation } = {}) {
  if (!webauthnAvailable()) throw new WebAuthnError('unsupported');
  try {
    const req = { publicKey: requestOptionsFromJSON(options), signal };
    if (mediation) req.mediation = mediation;
    const cred = await navigator.credentials.get(req);
    if (!cred) throw new WebAuthnError('cancelled');
    return assertionToJSON(cred);
  } catch (e) {
    throw classify(e);
  }
}
