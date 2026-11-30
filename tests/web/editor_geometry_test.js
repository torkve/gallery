// Browser unit tests of the editor's geometry and edit model (web/js/views/editor/).
// Evaluated by tests/web/smoke_8d.py as the body of an async function in the page;
// returns { passed, failures: [...] }.

const G = await import('/js/views/editor/geometry.js');
const M = await import('/js/views/editor/model.js');
const failures = [];
let passed = 0;
const ok = (cond, msg) => {
  if (cond) passed += 1;
  else failures.push(msg);
};
const near = (a, b, eps = 1e-6) => Math.abs(a - b) <= eps;
const nearPt = (p, q, eps = 1e-6) => near(p[0], q[0], eps) && near(p[1], q[1], eps);

// ---- EXIF orientation ground truth (independent of geometry.js): where the raw pixel
// (x, y) of a w × h image lands in the oriented image.
const EXIF = {
  1: (x, y) => [x, y],
  2: (x, y, w) => [w - 1 - x, y],
  3: (x, y, w, h) => [w - 1 - x, h - 1 - y],
  4: (x, y, w, h) => [x, h - 1 - y],
  5: (x, y) => [y, x],
  6: (x, y, w, h) => [h - 1 - y, x],
  7: (x, y, w, h) => [h - 1 - y, w - 1 - x],
  8: (x, y, w) => [y, w - 1 - x],
};

for (let o = 1; o <= 8; o++) {
  const { mirrored, turns } = G.decompose(o);
  ok(G.compose(mirrored, turns) === o, `compose(decompose(${o}))`);
  let r = o;
  for (let i = 0; i < 4; i++) r = G.rotateCw(r);
  ok(r === o, `rotateCw^4(${o})`);
  ok(G.rotateCcw(G.rotateCw(o)) === o, `rotateCcw∘rotateCw(${o})`);
  ok(G.flipHorizontal(G.flipHorizontal(o)) === o, `flipH²(${o})`);
  ok(G.flipVertical(G.flipVertical(o)) === o, `flipV²(${o})`);
  ok(G.swapsDimensions(o) === (o >= 5), `swaps(${o})`);

  // Matrix vs EXIF pixel mapping on a 5 × 3 image (pixel centres).
  const w = 5;
  const h = 3;
  const m = G.orientationMatrix(o, w, h);
  const [ow, oh] = G.orientedSize(o, w, h);
  let good = true;
  for (let y = 0; y < h; y++) {
    for (let x = 0; x < w; x++) {
      const [ex, ey] = EXIF[o](x, y, w, h);
      const [mx, my] = G.apply(m, x + 0.5, y + 0.5);
      if (!nearPt([mx, my], [ex + 0.5, ey + 0.5])) good = false;
      if (ex < 0 || ey < 0 || ex >= ow || ey >= oh) good = false;
    }
  }
  ok(good, `orientationMatrix(${o}) maps pixels like EXIF ${o}`);

  // rotateCw / flips act on the displayed image.
  const cw = (x, y, W, H) => [H - 1 - y, x]; // turn the displayed W × H image clockwise
  const [dw, dh] = G.orientedSize(o, w, h);
  const after = G.orientationMatrix(G.rotateCw(o), w, h);
  let goodR = true;
  let goodH = true;
  let goodV = true;
  const fh = G.orientationMatrix(G.flipHorizontal(o), w, h);
  const fv = G.orientationMatrix(G.flipVertical(o), w, h);
  for (let y = 0; y < h; y++) {
    for (let x = 0; x < w; x++) {
      const [ex, ey] = EXIF[o](x, y, w, h);
      const [rx, ry] = cw(ex, ey, dw, dh);
      if (!nearPt(G.apply(after, x + 0.5, y + 0.5), [rx + 0.5, ry + 0.5])) goodR = false;
      if (!nearPt(G.apply(fh, x + 0.5, y + 0.5), [dw - 1 - ex + 0.5, ey + 0.5])) goodH = false;
      if (!nearPt(G.apply(fv, x + 0.5, y + 0.5), [ex + 0.5, dh - 1 - ey + 0.5])) goodV = false;
    }
  }
  ok(goodR, `rotateCw(${o}) turns the displayed image clockwise`);
  ok(goodH, `flipHorizontal(${o}) mirrors the displayed image left-right`);
  ok(goodV, `flipVertical(${o}) mirrors the displayed image top-bottom`);
}

// ---- straighten: the server's canvas sizes (gallery-types edits.rs tests)
ok(String(G.straightenedSize(1000, 1000, 15)) === '1225,1225', 'straightened 1000² at 15° = 1225²');
ok(String(G.straightenedSize(1000, 1000, -15)) === '1225,1225', 'straightened 1000² at −15° = 1225²');
// 6000·cos 2.5° + 4000·sin 2.5° = 6168.77, 4000·cos 2.5° + 6000·sin 2.5° = 4257.91.
ok(String(G.straightenedSize(6000, 4000, -2.5)) === '6169,4258', 'straightened 6000×4000 at −2.5° = 6169×4258');
ok(String(G.straightenedSize(6000, 4000, 0)) === '6000,4000', 'no straighten keeps the basis');
{
  const S = G.straightenMatrix(6000, 4000, 10);
  const [Ws, Hs] = G.straightenedSize(6000, 4000, 10);
  ok(nearPt(G.apply(S, 3000, 2000), [Math.trunc(Ws / 2), Math.trunc(Hs / 2)]), 'straighten keeps the (integer) centre');
  const right = G.apply(S, 4000, 2000);
  ok(right[1] > Math.trunc(Hs / 2) + 100, 'positive straighten turns clockwise (a point right of centre moves down)');
  const S3 = G.straightenMatrix(1001, 701, 7.25);
  ok(nearPt(G.apply(S3, 500, 350), [Math.trunc(G.straightenedSize(1001, 701, 7.25)[0] / 2), Math.trunc(G.straightenedSize(1001, 701, 7.25)[1] / 2)]), 'odd sizes: integer halves like the server');
}

// ---- crop boxes are inclusive
{
  const c = G.rectToCrop({ x: 10, y: 20, w: 100, h: 50 }, 1000, 1000);
  ok(c.left === 10 && c.top === 20 && c.right === 109 && c.bottom === 69, `rectToCrop inclusive ${JSON.stringify(c)}`);
  const r = G.cropToRect(c);
  ok(r.x === 10 && r.y === 20 && r.w === 100 && r.h === 50, 'cropToRect inverse');
  const clamp = G.rectToCrop({ x: -5, y: 990, w: 2000, h: 40 }, 1000, 1000);
  ok(clamp.left === 0 && clamp.right === 999 && clamp.bottom === 999 && clamp.top <= 998, `clamped ${JSON.stringify(clamp)}`);
  const tiny = G.rectToCrop({ x: 500, y: 500, w: 0.2, h: 0.2 }, 1000, 1000);
  ok(tiny.right - tiny.left + 1 >= 2 && tiny.bottom - tiny.top + 1 >= 2, 'at least 2 × 2');
}

// ---- the whole pipeline, all orientations, with and without straighten/crop
let seed = 7;
const rnd = () => {
  seed = (seed * 1103515245 + 12345) >>> 0;
  return seed / 4294967296;
};
for (let o = 1; o <= 8; o++) {
  for (const deg of [0, 3.5, -12]) {
    const basis = { width: 6000, height: 4000 };
    const [Ws, Hs] = G.straightenedSize(6000, 4000, deg);
    const crop = G.rectToCrop({ x: Ws * 0.1, y: Hs * 0.2, w: Ws * 0.6, h: Hs * 0.5 }, Ws, Hs);
    const doc = { basis, straighten: deg, crop, orientation: o };
    const p = G.pipeline(doc);
    const [cw, ch] = G.cropSize(crop);
    ok(String(p.display) === String(G.orientedSize(o, cw, ch)), `display size o=${o} θ=${deg}`);
    // Round trips raw ↔ display.
    let rt = true;
    for (let i = 0; i < 20; i++) {
      const q = [rnd() * 6000, rnd() * 4000];
      if (!nearPt(G.apply(p.displayToRaw, ...G.apply(p.rawToDisplay, ...q)), q, 1e-6)) rt = false;
    }
    ok(rt, `raw↔display round trip o=${o} θ=${deg}`);
    // The crop's top-left canvas corner lands where EXIF puts the cropped image's (0, 0).
    const tl = G.apply(p.canvasToDisplay, crop.left + 0.5, crop.top + 0.5);
    const [ex, ey] = EXIF[o](0, 0, cw, ch);
    ok(nearPt(tl, [ex + 0.5, ey + 0.5]), `crop origin o=${o} θ=${deg}`);
    // The full (uncropped) oriented canvas contains the crop rectangle.
    const fr = G.mapRect(p.canvasToFull, G.cropToRect(crop));
    const back = G.mapRect(p.fullToCanvas, fr);
    ok(near(back.x, crop.left) && near(back.y, crop.top) && near(back.w, cw) && near(back.h, ch), `crop ↔ full canvas o=${o} θ=${deg}`);
    // Without straighten, raw pixel (x, y) → display like EXIF of the crop window.
    if (!deg) {
      const x = crop.left + 3;
      const y = crop.top + 2;
      const d = G.apply(p.rawToDisplay, x + 0.5, y + 0.5);
      const [ex2, ey2] = EXIF[o](3, 2, cw, ch);
      ok(nearPt(d, [ex2 + 0.5, ey2 + 0.5]), `raw pixel → display o=${o}`);
    }
  }
}

// ---- the straighten tool's inscribed crop stays valid and inside the master
for (const deg of [0.5, 5, -15, 30, 45, -45]) {
  for (const crop of [null, { left: 1000, top: 500, right: 2999, bottom: 1999 }]) {
    const c = G.inscribedCrop(6000, 4000, crop, 0, deg);
    const e = { version: 1, basis: { width: 6000, height: 4000 }, straighten_deg: deg, crop: c };
    ok(M.validateEdits(e) === null, `inscribed crop valid θ=${deg} ${JSON.stringify(c)}`);
    // All four corners map back inside the master (no black corners).
    const Sinv = G.invert(G.straightenMatrix(6000, 4000, deg));
    const corners = [[c.left, c.top], [c.right + 1, c.top], [c.left, c.bottom + 1], [c.right + 1, c.bottom + 1]].map(([x, y]) => G.apply(Sinv, x, y));
    ok(corners.every(([x, y]) => x >= -1.5 && y >= -1.5 && x <= 6001.5 && y <= 4001.5), `inscribed crop inside the master θ=${deg}`);
  }
}
// Re-straightening keeps the crop centre (Shotwell derotates it first).
{
  const c1 = G.inscribedCrop(6000, 4000, { left: 1000, top: 1000, right: 2999, bottom: 2999 }, 0, 8);
  const c2 = G.inscribedCrop(6000, 4000, c1, 8, 0);
  const ctr = [(c2.left + c2.right + 1) / 2, (c2.top + c2.bottom + 1) / 2];
  ok(nearPt(ctr, [2000, 2000], 3), `straighten 8° and back keeps the centre ${ctr}`);
}

// ---- levelling a drawn line
ok(near(G.levelAngle(0, 0, 100, 10, 0, 1), -(Math.atan(0.1) * 180) / Math.PI), 'level a line sloping down → counter-clockwise');
ok(near(G.levelAngle(0, 0, 100, 10, 0, 2), (Math.atan(0.1) * 180) / Math.PI), 'mirrored orientation reverses the angle');
ok(near(G.levelAngle(0, 0, 10, 100, 2, 1), 2 + (Math.atan(0.1) * 180) / Math.PI), 'near-vertical line levels to vertical');
ok(G.levelAngle(0, 0, 2, 2, 0, 1) === null, 'a click is not a line');

// ---- face boxes: oriented uncropped ↔ displayed
for (let o = 1; o <= 8; o++) {
  const doc = { basis: { width: 6000, height: 4000 }, straighten: 0, crop: { left: 600, top: 400, right: 5399, bottom: 3599 }, orientation: o };
  const b = { x: 0.3, y: 0.3, w: 0.2, h: 0.1 };
  const d = G.faceBoxToDisplay(b, doc);
  const back = G.displayBoxToFace(d, doc);
  ok(d && near(back.x, b.x, 1e-9) && near(back.y, b.y, 1e-9) && near(back.w, b.w, 1e-9) && near(back.h, b.h, 1e-9), `face box round trip o=${o}`);
  const noCrop = { ...doc, crop: null };
  const same = G.faceBoxToDisplay(b, noCrop);
  ok(near(same.x, b.x) && near(same.y, b.y) && near(same.w, b.w) && near(same.h, b.h), `face box without crop is unchanged o=${o}`);
  ok(G.faceBoxToDisplay({ x: 0, y: 0, w: 0.05, h: 0.05 }, doc) === null, `face box cropped away o=${o}`);
}

// ---- model: Edits ↔ working document, validation like the server
{
  const edits = { version: 1, basis: { width: 6000, height: 4000 }, redeye: [{ x: 2100, y: 1300, radius: 18 }], straighten_deg: -1.5, crop: { left: 120, top: 80, right: 5879, bottom: 3919 }, orientation: 6, adjustments: { exposure: 1.5, contrast: 2, saturation: 1, tint: 0, temperature: -1, shadows: 6, highlights: -4, expansion: { black: 4, white: 251 } } };
  const doc = M.fromEdits(edits, 1, { width: 1, height: 1 });
  const back = M.toEdits(doc, 1);
  ok(JSON.stringify(back) === JSON.stringify(edits), `Edits round trip ${JSON.stringify(back)}`);
  ok(M.validateEdits(back) === null, 'example edits valid');
  const plain = M.fromEdits(null, 6, { width: 6000, height: 4000 });
  ok(JSON.stringify(M.toEdits(plain, 6)) === '{"version":1}', 'no edits → {version: 1}');
  ok(M.toEdits(M.update(plain, { orientation: 1 }), 6).orientation === 1, 'orientation differing from the file is stored');
  ok(M.validateEdits({ version: 1, crop: { left: 0, top: 0, right: 1, bottom: 1 } }) === 'basis', 'crop needs basis');
  ok(M.validateEdits({ version: 1, basis: { width: 100, height: 100 }, crop: { left: 0, top: 0, right: 100, bottom: 10 } }) === 'crop', 'crop beyond basis');
  ok(M.validateEdits({ version: 1, basis: { width: 1000, height: 1000 }, straighten_deg: 15, crop: { left: 204, top: 204, right: 1019, bottom: 1019 } }) === null, 'straightened crop on the enlarged canvas');
  ok(M.validateEdits({ version: 1, basis: { width: 1000, height: 1000 }, straighten_deg: 15, crop: { left: 0, top: 0, right: 1225, bottom: 10 } }) === 'crop', 'crop beyond the straightened canvas');
  ok(M.validateEdits({ version: 1, straighten_deg: 46 }) === 'straighten', 'straighten beyond 45°');
  ok(M.validateEdits({ version: 1, adjustments: { shadows: -1, expansion: { black: 0, white: 255 } } }) === 'adjustments.shadows', 'shadows below 0');
  ok(M.validateEdits({ version: 1, adjustments: { expansion: { black: 9, white: 9 } } }) === 'adjustments.expansion', 'black ≥ white');
  ok(M.validateEdits({ version: 1, basis: { width: 10, height: 10 }, redeye: [{ x: 10, y: 0, radius: 2 }] }) === 'redeye', 'red-eye outside the basis');
  const h = M.createHistory(plain);
  h.push(M.update(plain, { orientation: 1 }), 'a');
  h.push(M.update(h.current, { orientation: 3 }), 'b');
  ok(h.undo() && h.current.orientation === 1 && h.redo() && h.current.orientation === 3, 'undo / redo');
  h.undo();
  h.push(M.update(h.current, { orientation: 8 }), 'c');
  ok(!h.canRedo && h.current.orientation === 8, 'a new step drops the redo branch');
}

return { passed, failures };
