// Pure check of the Arrange snap resolver (ui/arrange.js `snap`); no DOM, cursor or clipboard is touched.
// Node: `node scripts/check-arrange-snap.js` (loads the real module into a sandbox with stubbed globals).
// Browser (no Node installed): a page that defines `fit`, `hosts`, `hostOf`, `allDisplays`, then loads
// ui/arrange.js and this file; results go to console and document.body.
(function () {
let hosts, ctx, snap, CENTER_SNAP_PX, CENTER_RELEASE_PX, assert;
const log = [];
if (typeof require === 'function') {
  const fs = require('fs'), path = require('path'), vm = require('vm'); assert = require('assert');
  const src = fs.readFileSync(path.join(__dirname, '..', 'ui', 'arrange.js'), 'utf8');
  hosts = new Map();
  ctx = { fit: {x:0, y:0, scale:.1, ox:0, oy:0}, hosts, hostOf: id => hosts.get(id),
    allDisplays: () => [...hosts.values()].flatMap(h => h.displays), Math, Map, Set, Object, Number, JSON };
  vm.createContext(ctx); vm.runInContext(src, ctx);
  ({snap, CENTER_SNAP_PX, CENTER_RELEASE_PX} = vm.runInContext('({snap, CENTER_SNAP_PX, CENTER_RELEASE_PX})', ctx));
} else {
  hosts = window.hosts; ctx = {fit: window.fit}; snap = window.snap;
  CENTER_SNAP_PX = window.CENTER_SNAP_PX; CENTER_RELEASE_PX = window.CENTER_RELEASE_PX;
  const eq = (a, b, m) => { if (JSON.stringify(a) !== JSON.stringify(b)) throw new Error((m || 'not equal') + ': ' + JSON.stringify(a) + ' vs ' + JSON.stringify(b)); };
  assert = { ok: (v, m) => { if (!v) throw new Error(m || 'assert.ok failed'); }, strictEqual: eq, deepStrictEqual: eq };
}
const print = s => { log.push(s); console.log(s); };
const disp = (host, id, gx, gy, w, h) => ({host, id, displayId:id, gx, gy, w, h});
function setup(list) { hosts.clear(); for (const [id, ds, locked] of list) hosts.set(id, {id, displays:ds, locked:!!locked}); }
const scale = ctx.fit.scale, px = n => n / scale; // screen px → units
const pos = d => ({gx:d.gx, gy:d.gy});
let n = 0, failed = 0;
const ok = (name, fn) => { try { fn(); n++; print('ok ' + name); } catch (e) { failed++; print('FAIL ' + name + ' — ' + e.message); } };

// A: 4K on host A at origin. B: Full HD on host B placed directly below (top touches 4K bottom).
// Perfect center x for FHD = (3840-1920)/2 = 960.
const k4 = () => disp('A', 1, 0, 0, 3840, 2160);
ok('center engages inside the small window', () => {
  const fhd = disp('B', 1, 900, 2160, 1920, 1080); setup([['A', [k4()]], ['B', [fhd]]]);
  const r = snap([fhd], [pos(fhd)], 60 - px(CENTER_SNAP_PX) / 2, 0, {});
  assert.strictEqual(900 + r.dx, 960); assert.ok(r.guides.some(g => g.v === 1920 && g.c));
});
ok('no center engage outside the window', () => {
  const fhd = disp('B', 1, 900, 5000, 1920, 1080); setup([['A', [k4()]], ['B', [fhd]]]); // far below: no edges near
  const off = Math.ceil(px(CENTER_SNAP_PX)) + 1;
  const r = snap([fhd], [pos(fhd)], 60 - off, 0, {});
  assert.strictEqual(r.dx, 60 - off); assert.ok(!r.guides.some(g => g.c));
});
ok('hysteresis holds inside release, lets go beyond it', () => {
  const fhd = disp('B', 1, 960, 5000, 1920, 1080); setup([['A', [k4()]], ['B', [fhd]]]);
  const hold = {};
  assert.strictEqual(snap([fhd], [pos(fhd)], 0, 0, hold).dx, 0); // engaged at exact center
  const mid = Math.round((px(CENTER_SNAP_PX) + px(CENTER_RELEASE_PX)) / 2); // beyond engage, inside release
  assert.strictEqual(snap([fhd], [pos(fhd)], mid, 0, hold).dx, 0, 'held');
  assert.strictEqual(snap([fhd], [pos(fhd)], mid, 0, {}).dx, mid, 'fresh drag does not engage there');
  const far = Math.ceil(px(CENTER_RELEASE_PX)) + 1;
  assert.strictEqual(snap([fhd], [pos(fhd)], far, 0, hold).dx, far, 'released');
  assert.strictEqual(hold.x, null);
});
ok('edge vs center tie → center; closer edge wins', () => {
  // `other` center x = 1000 (m centered ⇔ m.gx = 500); `wall` left edge at 1530 is an edge target for m's right edge.
  const other = disp('A', 1, 0, 0, 2000, 1000), wall = disp('C', 1, 1530, 5000, 10, 10);
  const m = disp('B', 1, 520, 3000, 1000, 1000); setup([['A', [other]], ['C', [wall]], ['B', [m]]]);
  let r = snap([m], [pos(m)], -10, 0, {}); // right edge 1510 (+20 to wall), center 1010 (-10): center closer
  assert.strictEqual(520 + r.dx, 500);
  r = snap([m], [pos(m)], 5, 0, {}); // right edge 1525 (+5), center 1025 (-25, in window): edge closer
  assert.strictEqual(520 + r.dx, 530); assert.ok(r.guides.some(g => g.v === 1530 && !g.c));
  // exact tie: right edge 1515 (+15 to wall), center 1015 (-15 to 1000)
  r = snap([m], [pos(m)], -5, 0, {});
  assert.strictEqual(520 + r.dx, 500, 'tie resolves to center'); assert.ok(r.guides.some(g => g.v === 1000 && g.c));
});
ok('axes resolve independently (center x + edge y)', () => {
  const fhd = disp('B', 1, 950, 2170, 1920, 1080); setup([['A', [k4()]], ['B', [fhd]]]);
  const r = snap([fhd], [pos(fhd)], 0, 0, {});
  assert.deepStrictEqual([950 + r.dx, 2170 + r.dy], [960, 2160]);
  assert.ok(r.guides.some(g => g.h === 2160 && !g.c));
});
ok('host-block drag (locked) snaps a member center', () => {
  const a1 = disp('B', 1, 925, 5000, 1920, 1080), a2 = disp('B', 2, 2845, 5000, 1920, 1080);
  setup([['A', [k4()]], ['B', [a1, a2], true]]);
  const r = snap([a1, a2], [pos(a1), pos(a2)], 0, 0, {});
  assert.strictEqual(925 + r.dx, 960);
});
ok('center snap that would disconnect same-host displays is dropped', () => {
  // Host A: a2 touches main's right edge by 30 units (y 2130..2160). Host C's center y 2700 is +30 from a2's
  // center (2670): the center snap (and the equal edge snaps) would push a2 to y 2160 = corner only, no shared edge.
  const main = disp('A', 1, 0, 0, 3840, 2160), a2 = disp('A', 2, 3840, 2130, 1920, 1080);
  const c = disp('C', 1, 9000, 2160, 1920, 1080);
  setup([['A', [main, a2]], ['C', [c]]]);
  const r = snap([a2], [pos(a2)], 0, 0, {});
  assert.strictEqual(2130 + r.dy, 2130, 'kept touching placement'); assert.ok(!r.guides.some(g => g.c && g.h != null));
  assert.deepStrictEqual(pos(a2), {gx:3840, gy:2130}, 'positions restored after probing');
});
ok('same-host center snap allowed when it stays touching', () => {
  const main = disp('A', 1, 0, 0, 3840, 2160), a2 = disp('A', 2, 3840, 560, 1920, 1080); // center y 1100 vs 1080
  setup([['A', [main, a2]]]);
  const r = snap([a2], [pos(a2)], 0, -10, {});
  assert.strictEqual(560 + r.dy, 540); assert.ok(r.guides.some(g => g.h === 1080 && g.c));
});
print(n + ' passed, ' + failed + ' failed (engage ' + CENTER_SNAP_PX + 'px, release ' + CENTER_RELEASE_PX + 'px)');
if (typeof process === 'object' && failed) process.exitCode = 1;
if (typeof document === 'object') document.body.textContent = log.join('\n');
})();
