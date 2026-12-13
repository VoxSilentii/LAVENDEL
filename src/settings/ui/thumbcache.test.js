"use strict";
// Run with: node --test src/settings/ui/thumbcache.test.js
const test = require("node:test");
const assert = require("node:assert/strict");
const ThumbCache = require("./thumbcache.js");

const keys = c => [...c.keys()];

test("a miss is not stored and get returns it as undefined", () => {
  const c = new ThumbCache(4);
  assert.equal(c.get("a"), undefined);
  assert.equal(c.has("a"), false);
  assert.equal(c.size(), 0);
});

test("a hit refreshes recency, so the least recently used entry is evicted first", () => {
  const c = new ThumbCache(3);
  c.set("a", "A"); c.set("b", "B"); c.set("c", "C");
  assert.equal(c.get("a"), "A");                 // a is now the newest
  c.set("d", "D");                               // b was the least recently used
  assert.deepEqual(keys(c), ["c", "a", "d"]);
});

test("the limit evicts the oldest entry and overwriting a key refreshes it", () => {
  const c = new ThumbCache(2);
  c.set("a", "A"); c.set("b", "B"); c.set("a", "A2");
  c.set("c", "C");
  assert.deepEqual(keys(c), ["a", "c"]);
  assert.equal(c.get("a"), "A2");
});

test("keys kept by the caller survive the trim", () => {
  const inUse = new Set(["a"]);
  const c = new ThumbCache(2, k => inUse.has(k));
  c.set("a", "A"); c.set("b", "B"); c.set("c", "C");
  assert.deepEqual(keys(c), ["a", "c"]);        // b went, the pinned a stayed
  inUse.delete("a");
  c.set("d", "D");                              // the oldest entry is now a
  assert.deepEqual(keys(c), ["c", "d"]);
});

test("a larger in-use set may exceed the limit on purpose", () => {
  const all = ["a", "b", "c"];
  const c = new ThumbCache(1, k => all.includes(k));
  all.forEach(k => c.set(k, k.toUpperCase()));
  assert.equal(c.size(), 3);
});

test("null and empty values are forgotten, not cached as misses", () => {
  const c = new ThumbCache(4);
  c.set("a", "A");
  c.set("a", null);
  c.set("b", "");
  assert.equal(c.size(), 0);
  assert.equal(c.has("a"), false);
});

test("delete and clear drop entries", () => {
  const c = new ThumbCache(4);
  c.set("a", "A"); c.set("b", "B");
  assert.equal(c.delete("a"), true);
  assert.equal(c.delete("a"), false);
  c.clear();
  assert.equal(c.size(), 0);
});

test("a zero limit keeps nothing that is not in use", () => {
  const c = new ThumbCache(0);
  c.set("a", "A");
  assert.equal(c.size(), 0);
});

// ---- 200-300 entries: the limits the settings page really runs with ----

test("250 unique thumbnails keep exactly the newest 120, with no duplicates", () => {
  const c = new ThumbCache(120);
  for (let i = 0; i < 250; i++) c.set("p" + i, "u" + i);
  assert.equal(c.size(), 120);
  const k = keys(c);
  assert.equal(k.length, c.size(), "the reported size matches the key list");
  assert.equal(new Set(k).size, c.size(), "no key is stored twice");
  assert.equal(k[0], "p130");
  assert.equal(k[119], "p249");
  assert.equal(c.get("p129"), undefined);
  assert.equal(c.get("p130"), "u130");
});

test("300 entries: the exact LRU order is the last 120, oldest first", () => {
  const c = new ThumbCache(120);
  for (let i = 0; i < 300; i++) c.set("p" + i, "u" + i);
  assert.deepEqual(keys(c), Array.from({ length: 120 }, (_, i) => "p" + (i + 180)));
  assert.equal(c.get("p179"), undefined);
  assert.equal(c.get("p180"), "u180");
  assert.equal(c.get("p299"), "u299");
});

test("recently used pictures survive a long eviction run, and the order is exact", () => {
  const c = new ThumbCache(120);
  for (let i = 0; i < 120; i++) c.set("p" + i, "u" + i);
  for (let i = 0; i < 20; i++) assert.equal(c.get("p" + i), "u" + i);  // touch the oldest 20
  for (let i = 120; i < 160; i++) c.set("p" + i, "u" + i);            // 40 new pictures
  assert.equal(c.size(), 120);
  // The order is read before any verification `get`: a hit refreshes recency, so reading a key
  // would move it and hide whether eviction picked the right entry.
  const k = keys(c);
  for (let i = 0; i < 20; i++) assert.equal(c.get("p" + i), "u" + i, "p" + i + " is still here");
  assert.equal(c.has("p59"), false, "the least recently used untouched entries went first");
  assert.equal(c.has("p60"), true);
  assert.equal(k[0], "p60");
  assert.equal(k[60], "p0");
  assert.equal(k[79], "p19");
  assert.equal(k[80], "p120");
  assert.equal(k[119], "p159");
});

test("hero and mounted cards are pinned: 300 entries still fit 120 and never drop them", () => {
  const pinned = new Set(["hero"]);
  for (let i = 0; i < 12; i++) pinned.add("card" + i);
  const c = new ThumbCache(120, k => pinned.has(k));
  for (const k of pinned) c.set(k, "u-" + k);
  for (let i = 0; i < 300; i++) c.set("u" + i, "u" + i);
  assert.equal(c.size(), 120, "pinned entries do not raise the cap above 120");
  for (const k of pinned) assert.equal(c.has(k), true, k + " is never evicted");
  assert.equal(c.has("u192"), false, "the oldest unpinned entry made room");
  assert.equal(c.has("u193"), true);
  const k = keys(c);
  assert.equal(k[0], "hero");
  assert.equal(k[12], "card11");
  assert.equal(k[13], "u193");
  assert.equal(new Set(k).size, 120);
});

test("after eviction a picture is a miss, can be loaded again and re-enters in order", () => {
  const c = new ThumbCache(120);
  for (let i = 0; i < 200; i++) c.set("p" + i, "u" + i);
  assert.equal(c.get("p0"), undefined, "the page re-requests it from the worker");
  c.set("p0", "fresh");
  assert.equal(c.size(), 120);
  assert.equal(c.get("p0"), "fresh");
  assert.equal(keys(c)[119], "p0");
  assert.equal(c.has("p80"), false, "the new entry evicted the oldest remaining one");
});

test("overwriting a key refreshes it without growing the cache or duplicating it", () => {
  const c = new ThumbCache(120);
  for (let i = 0; i < 250; i++) c.set("p" + i, "u" + i);
  c.set("p249", "again");
  assert.equal(c.size(), 120);
  assert.equal(c.get("p249"), "again");
  assert.equal(keys(c)[119], "p249");
  assert.equal(new Set(keys(c)).size, 120);
});
