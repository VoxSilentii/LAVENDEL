"use strict";
// Run with: node --test src/settings/ui/vgrid.test.js
const test = require("node:test");
const assert = require("node:assert/strict");
const { range } = require("./vgrid.js");

const ROW = 150, GAP = 16, PITCH = ROW + GAP;

function fullHeight(r) { return r.rows * ROW + (r.rows - 1) * GAP; }
function mountedHeight(r) {
  const rows = r.endRow - r.startRow;
  return r.padTop + rows * ROW + Math.max(0, rows - 1) * GAP + r.padBottom;
}
function calc(over) {
  return range(Object.assign({ total: 60, cols: 4, rowH: ROW, gap: GAP, viewTop: 0, viewH: 1000, overscan: 1 }, over));
}

test("empty list mounts nothing", () => {
  const r = calc({ total: 0 });
  assert.equal(r.rows, 0);
  assert.equal(r.start, 0);
  assert.equal(r.end, 0);
  assert.equal(r.count, 0);
  assert.equal(r.padTop, 0);
  assert.equal(r.padBottom, 0);
});

test("six cards are all mounted and need no bottom padding", () => {
  const r = calc({ total: 6, cols: 4 });
  assert.equal(r.rows, 2);
  assert.deepEqual([r.start, r.end, r.count], [0, 6, 6]);
  assert.equal(r.padTop, 0);
  assert.equal(r.padBottom, 0);
  assert.equal(mountedHeight(r), fullHeight(r));
});

test("a small list taller than the viewport still mounts the visible amount", () => {
  const r = calc({ total: 30, cols: 4, viewH: 600 });
  assert.ok(r.count < 30);
  assert.equal(r.count % 4, 0);
  assert.equal(mountedHeight(r), fullHeight(r));
});

test("60 cards: DOM count follows the viewport, not the data", () => {
  const r = calc({ total: 60 });
  assert.equal(r.rows, 15);
  // 1000 px viewport at 166 px pitch = 7 visible rows, plus one spare row on each side
  assert.deepEqual([r.startRow, r.endRow], [0, 8]);
  assert.equal(r.count, 32);
  assert.equal(mountedHeight(r), fullHeight(r));
});

test("100 cards: the mounted block stays bounded in the middle of the list", () => {
  const r = calc({ total: 100, viewTop: 5 * PITCH });
  assert.equal(r.rows, 25);
  assert.equal(r.startRow, 4);
  assert.equal(r.endRow, 13);
  assert.equal(r.count, 36);
  assert.equal(r.start, r.startRow * 4);
  assert.equal(r.end, r.endRow * 4);
  assert.equal(mountedHeight(r), fullHeight(r));
});

test("the bottom of the list needs no bottom padding", () => {
  const r = calc({ total: 100, viewTop: 100 * PITCH });
  assert.equal(r.endRow, r.rows);
  assert.equal(r.padBottom, 0);
  assert.equal(r.end, 100);
  assert.equal(mountedHeight(r), fullHeight(r));
});

test("scroll positions past the end clamp to the last row", () => {
  const r = calc({ total: 10, cols: 4, viewTop: 99999 });
  assert.equal(r.startRow, r.rows - 1);
  assert.equal(r.endRow, r.rows);
  assert.equal(r.start, 8);
  assert.equal(r.end, 10);
});

test("overscan is tunable and clamps at the list edges", () => {
  const a = calc({ total: 100, viewTop: 5 * PITCH, overscan: 0 });
  const b = calc({ total: 100, viewTop: 5 * PITCH, overscan: 2 });
  assert.equal(a.startRow, 5);
  assert.equal(a.endRow, 12);
  assert.equal(b.startRow, 3);
  assert.equal(b.endRow, 14);
  assert.equal(calc({ total: 100, overscan: 99 }).startRow, 0);
});

test("the view offset is relative to the grid, so the header above it does not matter", () => {
  const r = calc({ total: 60, viewTop: 3 * PITCH, viewH: 400 });
  assert.equal(r.startRow, 2);
  assert.equal(r.endRow, 7);
  assert.equal(r.padTop, 2 * PITCH);
});

test("invalid or missing geometry degrades safely", () => {
  assert.equal(range().count, 0);
  assert.equal(range({ total: 10, cols: 0, rowH: 0 }).count, 0);
  assert.equal(calc({ total: 10, cols: 0 }).count, 8);
});
