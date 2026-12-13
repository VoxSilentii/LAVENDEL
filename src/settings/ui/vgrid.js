/* Pure range math for the virtualized library grid. No DOM access, so it can be unit tested
   with Node while the settings page loads it as a plain script before app.js. */
(function (root, factory) {
  var api = factory();
  if (typeof module === "object" && module.exports) module.exports = api;
  root.VGrid = api;
})(typeof globalThis !== "undefined" ? globalThis : this, function () {
  "use strict";

  /**
   * @param {object} input
   * @param {number} input.total   number of files in the filtered list
   * @param {number} input.cols    auto-fill column count
   * @param {number} input.rowH    measured card height
   * @param {number} input.gap     row gap (px)
   * @param {number} input.viewTop scroll offset relative to the grid's top border
   * @param {number} input.viewH   scroll viewport height
   * @param {number} [input.overscan] spare rows above and below
   * @returns object with rows, pitch, startRow, endRow, start, end, count, padTop and padBottom.
   *          `start`/`end` are item indices for the contiguous block to mount; `padTop`/`padBottom`
   *          keep the scroll height identical to the fully rendered grid.
   */
  function range(input) {
    input = input || {};
    var total = Math.max(0, Math.floor(+input.total || 0));
    var cols = Math.max(1, Math.floor(+input.cols || 1));
    var rowH = Math.max(0, +input.rowH || 0);
    var gap = Math.max(0, +input.gap || 0);
    var pitch = rowH + gap;
    var rows = Math.ceil(total / cols);
    var overscan = Math.max(0, Math.floor(input.overscan == null ? 1 : +input.overscan || 0));
    var viewTop = Math.max(0, +input.viewTop || 0);
    var viewH = Math.max(0, +input.viewH || 0);
    var empty = { rows: rows, pitch: pitch, startRow: 0, endRow: 0, start: 0, end: 0, count: 0, padTop: 0, padBottom: 0 };
    if (!total || !rows || !(rowH > 0)) return empty;

    var lastRow = rows - 1;
    var startRow = Math.floor(viewTop / pitch) - overscan;
    if (startRow < 0) startRow = 0;
    if (startRow > lastRow) startRow = lastRow;

    var endRow = Math.ceil((viewTop + viewH) / pitch) + overscan;
    if (endRow < startRow + 1) endRow = startRow + 1;
    if (endRow > rows) endRow = rows;

    var start = Math.min(total, startRow * cols);
    var end = Math.min(total, endRow * cols);
    return {
      rows: rows,
      pitch: pitch,
      startRow: startRow,
      endRow: endRow,
      start: start,
      end: end,
      count: end - start,
      padTop: startRow * pitch,
      padBottom: (rows - endRow) * pitch,
    };
  }

  return { range: range };
});
