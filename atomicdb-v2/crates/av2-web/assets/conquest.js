// The conquest map (Max, 28-Dec-2026): the two plies below a position as
// blocks, each filled as far as it is done.  The whole page (#conquest), and
// the "Map" tab next to the moves of a position ([data-conquest]).
(function () {
  "use strict";
  const root = document.documentElement;
  const PIECES = "/static/atomicdb/pieces/";
  const el = (tag, cls, text) => {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  };
  const black = (n) => n.fen.split(" ")[1] === "b";
  // How full a block is: 36 bits left is empty, 10 is all but done.
  const share = (bits) => (bits == null ? 0 : bits <= 0 ? 1 : Math.min(1, Math.max(0, (36 - bits) / 26)));
  // The other scale, for who asks for it: all dark is as much left as in the
  // biggest block of the page, half dark is half of that.
  const LINEAR = "atomicdb-map-linear";
  const isLinear = () => { try { return localStorage.getItem(LINEAR) === "1"; } catch (_e) { return false; } };
  const evalText = (n) => {
    if (n.won === "draw") return "draw";
    if (n.won) return n.mate ? (n.won === "white" ? "+" : "\u2212") + "M" + n.mate : (n.won === "white" ? "White" : "Black") + " wins";
    if (n.cp == null) return "";
    return (n.cp > 0 ? "+" : n.cp < 0 ? "\u2212" : "") + (Math.abs(n.cp) / 100).toFixed(2);
  };
  // Two figures at most: it is an estimate.
  const about = (bits) => {
    const n = 2 ** bits;
    const [d, u] = [[1e15, "Q"], [1e12, "T"], [1e9, "B"], [1e6, "M"], [1e3, "K"], [1, ""]].find((x) => n >= x[0]) || [1, ""];
    const v = n / d;
    return "~" + (v >= 100 ? Math.round(v / 10) * 10 : v >= 10 ? Math.round(v) : v.toFixed(1)) + u;
  };
  const numbered = (moves, first) => moves.map((m, i) => ((first + i) % 2 ? "" : (first + i) / 2 + 1 + ". ") + m).join(" ");

  // Squarified blocks: [item, x, y, width, height].
  function squarify(items, x, y, w, h) {
    const out = [];
    items = items.filter((i) => i.w > 0).sort((a, b) => (a.last || 0) - (b.last || 0) || b.w - a.w);
    let total = items.reduce((s, i) => s + i.w, 0);
    let k = 0;
    while (k < items.length && w > 0.5 && h > 0.5) {
      const side = Math.min(w, h);
      const unit = (w * h) / total;
      let n = 0, sum = 0, best = Infinity;
      for (let j = k; j < items.length; j++) {
        const t = sum + items[j].w;
        const len = (t * unit) / side;
        const worst = Math.max(...items.slice(k, j + 1).map((i) => { const o = (i.w * unit) / len; return Math.max(o / len, len / o); }));
        if (worst > best) break;
        n++; sum = t; best = worst;
      }
      const len = (sum * unit) / side;
      let p = 0;
      for (const i of items.slice(k, k + n)) {
        const o = (i.w * unit) / len;
        out.push(w >= h ? [i, x, y + p, len, o] : [i, x + p, y, o, len]);
        p += o;
      }
      if (w >= h) { x += len; w -= len; } else { y += len; h -= len; }
      total -= sum; k += n;
    }
    return out;
  }

  // Equal tiles in rows, the one with most left first: only the fill differs.
  function tiles(items, x, y, w, h) {
    const n = items.length;
    let best = Infinity, cols = 1;
    for (let c = 1; c <= n; c++) {
      const rows = Math.ceil(n / c), shape = Math.abs(Math.log(w / c / (h / rows) / 1.25)) + (4 * (c * rows - n)) / n;
      if (shape < best) { best = shape; cols = c; }
    }
    const tw = w / cols, th = h / Math.ceil(n / cols);
    return items.sort((p, q) => (p.last || 0) - (q.last || 0) || q.w - p.w).map((i, k) => [i, x + (k % cols) * tw, y + Math.floor(k / cols) * th, tw, th]);
  }

  // What a position is cut into.  Black's replies: bigger when more is left,
  // the solved ones together.  White's moves: bigger when nearer to done,
  // the far ones together.
  function parts(node, most) {
    const kids = node.kids || [];
    if (black(node)) {
      const solved = kids.filter((k) => k.won === "white");
      const open = kids.filter((k) => k.won !== "white").map((k) => ({ n: k, w: Math.max(4, k.bits == null ? 34 : k.bits) ** 1.5 }));
      if (node.missing) open.push({ group: node.missing + " not searched", w: 34 ** 1.5 * Math.sqrt(node.missing), kind: "rest", last: 1 });
      const w = open.reduce((a, k) => a + k.w, 0) || 1;
      if (solved.length) open.push({ group: solved.length + " solved", nodes: solved, kind: "solved", last: 1, w: open.length ? Math.max(0.12, (solved.length / kids.length) * 0.16) * w : 1 });
      return open;
    }
    const moves = kids.map((k) => ({ n: k, w: k.won && k.won !== "white" ? 0.03 : 0.05 + share(k.bits) })).sort((a, b) => b.w - a.w);
    const top = moves.slice(0, most);
    const rest = moves.slice(most);
    const others = rest.length + (node.missing || 0);
    if (others) top.push({ group: others + " other moves", nodes: rest.map((r) => r.n), kind: "rest", last: 1, w: top.reduce((a, k) => a + k.w, 0) * 0.1 || 1 });
    return top;
  }

  function board(node) {
    const b = el("div", "cq-board");
    const at = (s) => (8 - +s[1]) * 8 + s.charCodeAt(0) - 97;
    const on = node.uci ? [at(node.uci.slice(0, 2)), at(node.uci.slice(2, 4))] : [];
    const men = node.fen.split(" ")[0].split("/").flatMap((r) => [...r].flatMap((c) => (/\d/.test(c) ? Array(+c).fill("") : [c])));
    men.forEach((c, i) => {
      const s = el("span", ((i + (i >> 3)) % 2 ? "d" : "l") + (on.includes(i) ? " mv" : ""));
      if (c) {
        const img = el("img");
        img.src = PIECES + (c === c.toUpperCase() ? "w" : "b") + c.toUpperCase() + ".svg";
        img.alt = "";
        s.append(img);
      }
      b.append(s);
    });
    return b;
  }

  // One map.  `small` is the tab of a position page: only the blocks, and a
  // click opens the position instead of the map below it.
  function makeMap(host, small) {
    let view = null, week = false, timer = 0, asked = 0, shown = "", most_left = null;
    const filled = (bits) => (bits == null || most_left == null ? share(bits) : 1 - 2 ** Math.min(0, bits - most_left));
    const tm = el("div", "cq-map");
    const side = small ? null : el("aside", "cq-side");
    host.replaceChildren(tm);
    if (side) host.append(side);

    const playOf = (path) => [...view.line.map((l) => l.uci), ...path.map((n) => n.uci)];
    // A line only leads somewhere when it starts at the start position.
    const fromStart = () => view.line.length > 0 || view.fen.startsWith("rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w");
    const place = (n, path) => {
      const play = fromStart() ? "?play=" + playOf(path).join(",") : "";
      return "/atomicdb/explore/" + n.key + "/" + play;
    };
    const mapAt = (n, path) => (fromStart() ? "/atomicdb/map/?play=" + playOf(path).join(",") : "/atomicdb/map/?key=" + n.key);
    const lineText = (path) => numbered([...view.line.map((l) => l.san), ...path.map((n) => n.san)], fromStart() ? 0 : black(view) ? 1 : 0);

    function tell(path, group) {
      if (!side) return;
      const n = path[path.length - 1] || view;
      const box = el("div");
      box.append(board(n), el("p", "cq-title", group ? group.group : path.length || view.line.length ? lineText(path) : "Start position"));
      if (group) {
        const names = (group.nodes || []).map((k) => k.san + (evalText(k) ? " " + evalText(k) : ""));
        box.append(el("p", "cq-name", (path.length ? "after " + lineText(path) + ": " : "") + names.slice(0, 24).join(", ") + (names.length > 24 ? "\u2026" : "")));
      } else {
        box.append(el("p", "cq-name", n.name || ""));
        const rows = [["Eval", evalText(n)], ["Left", n.won ? "" : n.bits == null ? "no estimate" : about(n.bits) + " positions"]];
        if (black(n) && n.kids) rows.push(["Replies solved", n.kids.filter((k) => k.won === "white").length + " of " + (n.kids.length + (n.missing || 0))]);
        if (n.busy) rows.push(["Searching now", String(n.busy)]);
        for (const [k, v] of rows) {
          if (!v) continue;
          const r = el("div", "cq-row");
          r.append(el("span", "", k), el("b", "", v));
          box.append(r);
        }
      }
      const key = el("div", "cq-key");
      for (const [c, t] of [["done", "done"], ["left", "left"], ["black", "Black wins"], ["draw", "draw"], ["busy", "searching now"]]) {
        const s = el("span", "", t);
        s.prepend(el("i", "cq-" + c));
        key.append(s);
      }
      if (view.since) {
        const l = el("label", "cq-week"), c = el("input");
        c.type = "checkbox"; c.checked = week;
        c.addEventListener("change", () => { week = c.checked; draw(); });
        l.append(c, " Done in the last 7 days");
        box.append(l);
      }
      const l = el("label", "cq-week"), c = el("input");
      c.type = "checkbox"; c.checked = isLinear();
      c.addEventListener("change", () => {
        try { if (c.checked) localStorage.setItem(LINEAR, "1"); else localStorage.removeItem(LINEAR); } catch (_e) { /* not kept */ }
        draw();
      });
      l.title = "All dark: as much left as in the biggest block here. Half dark: half of that.";
      l.append(c, " Linear scale");
      box.append(l);
      const go = el("a", "reqbtn", "Open position");
      go.href = place(n, path);
      side.replaceChildren(box, go, key);
    }

    function block(item, r, gap, path) {
      const [, x, y, w, h] = r;
      const n = item.n;
      const b = el(n ? "a" : "div", "cq-block" + (item.kind ? " cq-" + item.kind : "") + (n && n.won ? " cq-" + n.won : "") + (n && n.busy ? " cq-busy" : ""));
      b.style.cssText = `left:${x}px;top:${y}px;width:${Math.max(0, w - gap)}px;height:${Math.max(0, h - gap)}px`;
      const full = n ? [...path, n] : path;
      if (n) {
        b.href = small || n.won ? place(n, full) : mapAt(n, full);
        b.setAttribute("aria-label", lineText(full) + " " + evalText(n));
        if (!n.won) {
          const f = el("u");
          f.style.height = 100 * filled(n.bits) + "%";
          b.append(f);
        }
        if (week && view.since && n.bits != null && (!n.won || n.won === "white")) {
          const was = filled(n.bits_week == null ? n.bits : n.bits_week), now = n.won ? 1 : filled(n.bits);
          if (now > was) {
            const f = el("s");
            f.style.cssText = `bottom:${100 * was}%;height:${100 * (now - was)}%`;
            b.append(f);
          }
        }
      }
      // Of the solved ones, the part that was still open a week ago.
      const fresh = week && view.since && item.kind === "solved" ? item.nodes.filter((k) => k.bits_week > 0).length : 0;
      if (fresh) {
        const f = el("s");
        f.style.cssText = `top:0;bottom:0;height:auto;left:0;right:auto;width:${(100 * fresh) / item.nodes.length}%`;
        b.append(f);
      }
      // Text only where it fits: a big move, its name, eval and what is
      // left; then only the move; then nothing.
      const t = n ? n.san : item.group + (fresh ? ", " + fresh + " this week" : "");
      const left = n && !n.won && n.bits != null ? about(n.bits) + " left" : "";
      const more = n ? [n.name && w > 150 ? n.name : "", evalText(n), left].filter(Boolean) : [];
      const text = (size, lines) => {
        const d = el("div", "cq-text"), m = el("b", "", t);
        m.style.fontSize = size + "px";
        d.append(m, ...lines.map((x) => el("i", "", x)));
        b.append(d);
      };
      if (w > 118 && h > 92) text(n ? Math.min(30, Math.max(18, w / 8)) : 16, more);
      else if (w > Math.max(78, 9 * t.length + 14) && h > 44) text(15, more.length && w > 92 ? [more[more.length - 1]] : []);
      else if (w > 8 * t.length + 12 && h > 22) text(13, []);
      else if (!n && w > 46 && h > 54) { text(12, []); b.lastChild.classList.add("cq-wrap"); }
      else if (small) b.title = t;
      if (side) {
        const over = () => tell(full, n ? null : item);
        b.addEventListener("mouseenter", over);
        b.addEventListener("focus", over);
      }
      return b;
    }

    // The solved replies, or White's far moves, are a thin strip at the
    // bottom, so that the others get the room.
    const thin = (node, list) =>
      list.length > 1 ? list.find((i) => i.kind === "solved" || (i.kind === "rest" && !black(node))) : undefined;

    // The blocks of one position.
    function fill(node, x, y, w, h, gap, path, most) {
      const out = [];
      const list = parts(node, most);
      const strip = w > 260 && h > 170 && thin(node, list);
      const rest = strip ? list.filter((i) => i !== strip) : list;
      for (const r of (black(node) ? tiles : squarify)(rest, x, y, w, strip ? h - 28 : h)) out.push(block(r[0], r, gap, path));
      if (strip) {
        const b = block(strip, [strip, x, y + h - 28, w, 28], gap, path);
        b.classList.add("cq-strip");
        out.push(b);
      }
      return out;
    }

    function draw() {
      if (!view) return;
      const W = tm.clientWidth, H = tm.clientHeight;
      if (W < 40) return;
      const out = [];
      const list = parts(view, small ? 4 : 6);
      const leaves = isLinear()
        ? list.flatMap((i) => (i.n ? ((i.n.kids || []).length ? parts(i.n, small ? 4 : 6).map((k) => k.n) : [i.n]) : [])).filter((n) => n && !n.won && n.bits != null)
        : [];
      most_left = leaves.length ? Math.max(...leaves.map((n) => n.bits)) : null;
      const strip = thin(view, list);
      const rest = strip ? list.filter((i) => i !== strip) : list;
      for (const r of squarify(rest, 0, 0, W, strip ? H - 30 : H)) {
        const n = r[0].n;
        const [, x, y, w, h] = r;
        if (!n || !(n.kids || []).length || w < 90 || h < 70) { out.push(block(r[0], r, 6, [])); continue; }
        const a = el("div", "cq-move");
        a.style.cssText = `left:${x}px;top:${y}px;width:${w - 8}px;height:${h - 8}px`;
        const p = el(small ? "p" : "a", "cq-head");
        p.append(el("b", "", n.san), el("span", "", evalText(n)));
        if (n.bits != null && w > 170) p.append(el("span", "", about(n.bits) + " left"));
        if (n.name && w > 330) p.append(el("span", "", n.name));
        if (!small) {
          p.href = mapAt(n, [n]);
          p.addEventListener("mouseenter", () => tell([n]));
          p.addEventListener("focus", () => tell([n]));
        }
        a.append(p, ...fill(n, 0, 27, w - 8, h - 35, 3, [n], small ? 4 : 6));
        out.push(a);
      }
      if (strip) {
        const b = block(strip, [strip, 0, H - 28, W, 28], 4, []);
        b.classList.add("cq-strip");
        out.push(b);
      }
      if (!out.length) out.push(el("p", "dim", "Nothing below this position yet."));
      tm.replaceChildren(...out);
    }

    async function load(url, quiet) {
      const mine = ++asked;
      try {
        const r = await fetch(url, { headers: { accept: "application/json" } });
        if (!r.ok) throw new Error(String(r.status));
        const v = await r.json();
        if (mine !== asked) return;
        view = v;
        draw();
        if (!quiet) { tell([]); if (host.onmap) host.onmap(view); }
      } catch (_e) {
        if (mine === asked && !quiet) tm.replaceChildren(el("p", "dim", "The map did not load. Try again in a moment."));
      }
    }
    new ResizeObserver(() => draw()).observe(tm);
    return {
      show(url) {
        if (shown === url && view) { draw(); return; }
        shown = url;
        clearInterval(timer);
        load(url, false);
        timer = setInterval(() => {
          if (!host.isConnected) clearInterval(timer);
          else if (document.visibilityState === "visible" && tm.clientWidth) load(url, true);
        }, 30000);
      },
    };
  }

  // The page.
  const page = document.getElementById("conquest");
  if (page) {
    const map = makeMap(page, false);
    const crumbs = document.getElementById("conquest-line");
    page.onmap = (v) => {
      const out = [];
      if (v.line.length) {
        const s = el("a", "", "Start");
        s.href = "/atomicdb/map/";
        out.push(s);
      }
      v.line.forEach((l, i) => {
        const text = (i % 2 ? "" : i / 2 + 1 + ". ") + l.san;
        const a = el(i + 1 < v.line.length ? "a" : "b", "", text);
        if (a.tagName === "A") a.href = "/atomicdb/map/?play=" + v.line.slice(0, i + 1).map((x) => x.uci).join(",");
        out.push(a);
      });
      crumbs.replaceChildren(...out);
      if (v.name) crumbs.append(el("span", "", v.name));
    };
    const go = () => {
      const q = new URLSearchParams(location.search);
      const key = /^[0-9a-f]{64}$/.test(q.get("key") || "") ? q.get("key") : "line";
      map.show("/atomicdb/map/" + key + "/?play=" + encodeURIComponent(q.get("play") || ""));
    };
    document.addEventListener("click", (e) => {
      const a = e.target.closest && e.target.closest('a[href^="/atomicdb/map/"]');
      if (!a || e.button || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
      e.preventDefault();
      history.pushState(null, "", a.getAttribute("href"));
      go();
    });
    window.addEventListener("popstate", go);
    go();
  }

  // The tab of a position page.  explore-nav.js calls atomicdbConquest()
  // when it has put another position in place.
  let tab = null, tabHost = null;
  window.atomicdbConquest = function () {
    const host = document.querySelector("[data-conquest]");
    if (!host) return;
    const on = root.dataset.movestab === "map";
    document.querySelectorAll("[data-movestab]").forEach((b) => { if (b !== root) b.setAttribute("aria-pressed", String((b.dataset.movestab === "map") === on)); });
    if (!on) return;
    if (host !== tabHost) { tabHost = host; tab = makeMap(host, true); }
    tab.show("/atomicdb/map/" + host.dataset.conquest + "/?play=" + encodeURIComponent(host.dataset.play || ""));
  };
  document.addEventListener("click", (e) => {
    const b = e.target.closest && e.target.closest("button[data-movestab]");
    if (!b) return;
    if (b.dataset.movestab === "map") root.dataset.movestab = "map";
    else delete root.dataset.movestab;
    window.atomicdbConquest();
  });
})();
window.atomicdbConquest();
