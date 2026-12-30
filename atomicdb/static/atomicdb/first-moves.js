/* The first moves' chart (Max, 30-Dec-2026): the line under the pointer, or
   of the row under it, is lit and says its name and its value that day; its
   best and worst day are two dots.  Without this the chart is still there. */
(function () {
  var plot = document.getElementById("moves-plot");
  if (!plot) return;
  var svg = plot.querySelector("svg");
  var tip = plot.querySelector(".moves-tip");
  var dots = plot.querySelectorAll(".moves-dot");
  var DAYS = +svg.dataset.days, LO = +svg.dataset.lo, HI = +svg.dataset.hi;
  var rows = {};
  document.querySelectorAll("tr[data-mv]").forEach(function (r) { rows[r.dataset.mv] = r; });
  var lines = Array.prototype.map.call(svg.querySelectorAll(".mv"), function (p) {
    return {
      path: p, row: rows[p.dataset.mv], name: plot.querySelector('.moves-name[data-mv="' + p.dataset.mv + '"]'),
      days: p.dataset.days.split(",").map(function (d) { d = d.split(":"); return [+d[0], +d[1]]; })
    };
  });
  var lit = null;
  function at(line, ago) {
    var v = null;
    line.days.forEach(function (d) { if (d[0] >= ago) v = d[1]; });
    return v;
  }
  // The middle of a day; the oldest one is at the left edge.
  function left(ago) { return 100 * (DAYS - Math.min(ago, DAYS) + 0.5) / (DAYS + 1); }
  function top(v) { return 100 * (HI - Math.max(LO, Math.min(HI, v))) / (HI - LO); }
  // 10,000 stands for a solved move.
  function pawns(v) {
    if (Math.abs(v) >= 10000) return v > 0 ? "White wins" : "Black wins";
    return (v > 0 ? "+" : v < 0 ? "\u2212" : "") + (Math.abs(v) / 100).toFixed(2);
  }
  function put(el, ago, v) { el.style.left = left(ago) + "%"; el.style.top = top(v) + "%"; el.hidden = false; }
  function light(line, ago) {
    if (lit && lit !== line) {
      [lit.path, lit.row, lit.name].forEach(function (e) { if (e) e.classList.remove("on"); });
    }
    lit = line;
    plot.classList.toggle("lit", !!line);
    if (!line) {
      tip.hidden = true;
      dots.forEach(function (d) { d.hidden = true; });
      return;
    }
    [line.path, line.row, line.name].forEach(function (e) { if (e) e.classList.add("on"); });
    line.path.parentNode.appendChild(line.path);
    var best = line.days[0], worst = line.days[0];
    line.days.forEach(function (d) {
      if (d[1] > best[1]) best = d;
      if (d[1] < worst[1]) worst = d;
    });
    put(dots[0], best[0], best[1]);
    put(dots[1], worst[0], worst[1]);
    dots[1].hidden = best === worst;
    var v = at(line, ago);
    if (v === null) { ago = line.days[0][0]; v = line.days[0][1]; }
    tip.textContent = line.path.dataset.name + "  " + pawns(v);
    put(tip, ago, v);
    tip.classList.toggle("left", left(ago) > 80);
    tip.classList.toggle("below", top(v) < 12);
  }
  function near(e) {
    var box = svg.getBoundingClientRect();
    var day = Math.floor((DAYS + 1) * (e.clientX - box.left) / box.width);
    var ago = DAYS - Math.max(0, Math.min(DAYS, day));
    var y = 100 * (e.clientY - box.top) / box.height, found = null, least = 1e9;
    lines.forEach(function (l) {
      var v = at(l, ago);
      if (v !== null && Math.abs(top(v) - y) < least) { least = Math.abs(top(v) - y); found = l; }
    });
    return [found, ago];
  }
  ["pointerdown", "pointermove"].forEach(function (kind) {
    plot.addEventListener(kind, function (e) { var n = near(e); light(n[0], n[1]); });
  });
  plot.addEventListener("pointerleave", function (e) { if (e.pointerType === "mouse") light(null); });
  // A finger lights a line; the mouse, which has lit it already, opens it.
  plot.addEventListener("click", function (e) {
    if (e.pointerType === "touch") return;
    var a = lit && lit.row && lit.row.querySelector("a");
    if (a) a.click();
  });
  lines.forEach(function (l) {
    if (!l.row) return;
    l.row.addEventListener("pointerenter", function () { light(l, 0); });
    l.row.addEventListener("pointerleave", function () { light(null); });
    l.row.addEventListener("click", function (e) { if (!e.target.closest("a")) l.row.querySelector("a").click(); });
  });
})();