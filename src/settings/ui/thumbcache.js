/* Small LRU store for thumbnail data URLs. No DOM access, so it can be unit tested with Node
   while the settings page loads it as a plain script before app.js.

   `limit` is a soft cap: entries the caller marks as in use (cards currently mounted in the
   virtualized grid, the hero picture) are never evicted, so a burst of visible cards can exceed
   the cap until they scroll away. Everything else is dropped oldest-first. */
(function (root, factory) {
  var api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  root.ThumbCache = api;
})(typeof globalThis !== "undefined" ? globalThis : this, function () {
  "use strict";

  function ThumbCache(limit, keep) {
    this.limit = Math.max(0, Math.floor(+limit || 0));
    this.keep = typeof keep === "function" ? keep : function () { return false; };
    this.map = new Map();
  }

  ThumbCache.prototype.size = function () { return this.map.size; };

  ThumbCache.prototype.has = function (key) { return this.map.has(key); };

  /* A hit refreshes recency, so pictures the user keeps looking at stay in memory. */
  ThumbCache.prototype.get = function (key) {
    if (!this.map.has(key)) return undefined;
    var value = this.map.get(key);
    this.map.delete(key);
    this.map.set(key, value);
    return value;
  };

  /* A null / empty value means "no thumbnail": forget the key instead of caching a miss. */
  ThumbCache.prototype.set = function (key, value) {
    if (value == null || value === "") { this.map.delete(key); return; }
    if (this.map.has(key)) this.map.delete(key);
    this.map.set(key, value);
    this.trim();
  };

  ThumbCache.prototype.delete = function (key) { return this.map.delete(key); };

  ThumbCache.prototype.clear = function () { this.map.clear(); };

  ThumbCache.prototype.trim = function () {
    if (this.map.size <= this.limit) return;
    var it = this.map.keys();
    while (this.map.size > this.limit) {
      var next = it.next();
      if (next.done) break;                       // only in-use entries are left
      if (!this.keep(next.value)) this.map.delete(next.value);
    }
  };

  ThumbCache.prototype.keys = function () { return this.map.keys(); };

  return ThumbCache;
});
