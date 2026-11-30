// Incremental SHA-256 (FIPS 180-4) in plain JavaScript.
//
// WebCrypto's crypto.subtle.digest() only hashes a complete buffer, so a multi-GB
// video cannot be hashed with it without holding the whole file in memory. This
// implementation takes the file chunk by chunk:
//
//   const h = new Sha256();
//   h.update(chunk1);          // Uint8Array / ArrayBuffer, any length
//   h.update(chunk2);
//   const hex = h.hex();       // 64 lowercase hex digits (PROTOCOL.md §0)
//
// It runs in the hash worker (hash-worker.js) and is checked against the FIPS
// vectors and crypto.subtle in the smoke tests (tests/web/smoke_8c.py).

const K = new Uint32Array([
  0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
  0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
  0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
  0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
  0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
  0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
  0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
  0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
]);

const INIT = [0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19];

export class Sha256 {
  constructor() {
    this._h = new Uint32Array(INIT);
    this._w = new Uint32Array(64);
    this._buf = new Uint8Array(64); // pending partial block
    this._bufLen = 0;
    this._bytes = 0; // total length (a Number is exact up to 2^53 bytes)
    this._done = false;
  }

  /** Feeds bytes (Uint8Array, other typed array or ArrayBuffer). Returns this. */
  update(data) {
    if (this._done) throw new Error('sha256: update() after digest()');
    const bytes = data instanceof Uint8Array ? data
      : ArrayBuffer.isView(data) ? new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
        : new Uint8Array(data);
    let pos = 0;
    const len = bytes.length;
    this._bytes += len;
    if (this._bufLen > 0) {
      const take = Math.min(64 - this._bufLen, len);
      this._buf.set(bytes.subarray(0, take), this._bufLen);
      this._bufLen += take;
      pos = take;
      if (this._bufLen === 64) {
        this._block(this._buf, 0);
        this._bufLen = 0;
      }
    }
    // Whole blocks straight from the input (no copy).
    while (pos + 64 <= len) {
      this._block(bytes, pos);
      pos += 64;
    }
    if (pos < len) {
      this._buf.set(bytes.subarray(pos), 0);
      this._bufLen = len - pos;
    }
    return this;
  }

  /** Finishes and returns the 32-byte digest. */
  digest() {
    if (!this._done) {
      const bitsHi = Math.floor(this._bytes / 0x20000000); // bytes * 8 / 2^32
      const bitsLo = (this._bytes * 8) >>> 0;
      const buf = this._buf;
      buf[this._bufLen++] = 0x80;
      if (this._bufLen > 56) {
        buf.fill(0, this._bufLen);
        this._block(buf, 0);
        this._bufLen = 0;
      }
      buf.fill(0, this._bufLen);
      buf[56] = bitsHi >>> 24;
      buf[57] = bitsHi >>> 16;
      buf[58] = bitsHi >>> 8;
      buf[59] = bitsHi;
      buf[60] = bitsLo >>> 24;
      buf[61] = bitsLo >>> 16;
      buf[62] = bitsLo >>> 8;
      buf[63] = bitsLo;
      this._block(buf, 0);
      this._done = true;
    }
    const out = new Uint8Array(32);
    for (let i = 0; i < 8; i++) {
      const v = this._h[i];
      out[i * 4] = v >>> 24;
      out[i * 4 + 1] = v >>> 16;
      out[i * 4 + 2] = v >>> 8;
      out[i * 4 + 3] = v;
    }
    return out;
  }

  /** Finishes and returns the digest as 64 lowercase hex digits. */
  hex() {
    return toHex(this.digest());
  }

  _block(p, o) {
    const w = this._w;
    for (let i = 0; i < 16; i++) {
      const j = o + i * 4;
      w[i] = (p[j] << 24) | (p[j + 1] << 16) | (p[j + 2] << 8) | p[j + 3];
    }
    for (let i = 16; i < 64; i++) {
      const x = w[i - 15];
      const y = w[i - 2];
      const s0 = ((x >>> 7) | (x << 25)) ^ ((x >>> 18) | (x << 14)) ^ (x >>> 3);
      const s1 = ((y >>> 17) | (y << 15)) ^ ((y >>> 19) | (y << 13)) ^ (y >>> 10);
      w[i] = (w[i - 16] + s0 + w[i - 7] + s1) | 0;
    }
    const hh = this._h;
    let a = hh[0];
    let b = hh[1];
    let c = hh[2];
    let d = hh[3];
    let e = hh[4];
    let f = hh[5];
    let g = hh[6];
    let h = hh[7];
    for (let i = 0; i < 64; i++) {
      const S1 = ((e >>> 6) | (e << 26)) ^ ((e >>> 11) | (e << 21)) ^ ((e >>> 25) | (e << 7));
      const ch = (e & f) ^ (~e & g);
      const t1 = (h + S1 + ch + K[i] + w[i]) | 0;
      const S0 = ((a >>> 2) | (a << 30)) ^ ((a >>> 13) | (a << 19)) ^ ((a >>> 22) | (a << 10));
      const maj = (a & b) ^ (a & c) ^ (b & c);
      const t2 = (S0 + maj) | 0;
      h = g;
      g = f;
      f = e;
      e = (d + t1) | 0;
      d = c;
      c = b;
      b = a;
      a = (t1 + t2) | 0;
    }
    hh[0] = (hh[0] + a) | 0;
    hh[1] = (hh[1] + b) | 0;
    hh[2] = (hh[2] + c) | 0;
    hh[3] = (hh[3] + d) | 0;
    hh[4] = (hh[4] + e) | 0;
    hh[5] = (hh[5] + f) | 0;
    hh[6] = (hh[6] + g) | 0;
    hh[7] = (hh[7] + h) | 0;
  }
}

/** Lowercase hex of bytes. */
export function toHex(bytes) {
  let s = '';
  for (const b of bytes) s += (b < 16 ? '0' : '') + b.toString(16);
  return s;
}

/** SHA-256 hex of a whole buffer or string (UTF-8). */
export function sha256Hex(data) {
  const bytes = typeof data === 'string' ? new TextEncoder().encode(data) : data;
  return new Sha256().update(bytes).hex();
}
