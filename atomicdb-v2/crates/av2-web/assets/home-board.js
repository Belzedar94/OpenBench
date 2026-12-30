// The home page's board (vote of 30-Dec-2026): the start position to play on
// (Max and math_god, 29-Dec-2026), and beside it the moves of the position on
// the board with their evals.  A move on the board, a press on a move of the
// list, "White's best opening" and today's line all go through `go`.  The
// start position comes with the page; the rest is the map's
// (`map/line/?play=`), read when somebody plays.  Without this script the
// board is a picture and every move a link to its page.
(function () {
  "use strict";
  const picture = document.querySelector(".home-best");
  const rows = document.querySelector(".home-list");
  const data = document.getElementById("home-start");
  if (!picture || !rows || !data) return;
  const root = document.documentElement;
  const title = document.querySelector(".home-name");
  const value = document.querySelector(".home-value");
  const where = document.querySelector(".home-where");
  const hint = document.querySelector(".home-hint");
  const steps = document.querySelector(".home-steps");
  const analyze = document.querySelector(".home-analyze");
  const start = Object.assign({ line: [], kids: [] }, JSON.parse(data.textContent));
  const views = new Map([["", Promise.resolve(start)]]);
  // The names met so far, by line: a position without one goes by the last
  // name on the way to it, as on its page.
  const names = new Map();
  // `play`: the moves asked for; `at`: those of the position on the board,
  // the same but while an answer is on its way; `longest`: as far as the
  // reader went, for the forward button; `view`: the board's data, once here.
  let ground = null, play = [], at = [], longest = [], view = start, shown = "";
  let best = "", under = "";

  const el = (tag, cls, text) => {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  };
  // In the words of home.rs (`node_value`).
  function evalNode(n) {
    if (n.won === "draw") return el("span", "", "Draw");
    if (n.won) return el("span", "", n.mate ? (n.won === "white" ? "+" : "\u2212") + "M" + n.mate : (n.won === "white" ? "White" : "Black") + " wins");
    if (n.cp == null) return el("span", "", "\u2014");
    const pawns = (n.cp > 0 ? "+" : n.cp < 0 ? "\u2212" : "") + (Math.abs(n.cp) / 100).toFixed(2);
    const e = el("span", "ev", root.dataset.eval === "white" ? pawns : String(n.cp));
    e.dataset.cp = e.dataset.orig = n.cp;
    e.dataset.stm = "w";
    return e;
  }
  // From White's side, to put the best move of the player first.
  const worth = (n) => (n.won === "white" ? 1e6 - (n.mate || 999) : n.won === "black" ? -1e6 + (n.mate || 999) : n.won ? 0 : n.cp);
  const split = (line) => (line ? line.split(",") : []);
  const page = (key, line) => "/atomicdb/explore/" + key + "/" + (line.length ? "?play=" + line.join(",") : "");
  const black = (fen) => fen.split(" ")[1] === "b";
  const legal = (v) => (v.kids || []).map((k) => k.uci).concat(v.more || []);

  function dests(v) {
    const out = new Map();
    for (const m of legal(v)) {
      const from = m.slice(0, 2), to = m.slice(2, 4);
      if (!out.has(from)) out.set(from, []);
      if (!out.get(from).includes(to)) out.get(from).push(to);
    }
    return out;
  }

  // The best move's arrow in the reader's colour, and the one of the move
  // under the mouse, as on the page of a position (chessground_glue.js).
  function arrows() {
    if (!ground) return;
    let colour = "#ff9d2e";
    try {
      const own = localStorage.getItem("atomicdb-arrow") || "";
      if (/^#[0-9a-f]{6}$/i.test(own)) colour = own;
    } catch (_e) { /* no storage: the usual one */ }
    const rgb = parseInt(colour.slice(1), 16);
    const other = (rgb & 255) > ((rgb >> 8) & 255) ? "#e07a10" : "#1f6fd0";
    const brush = (key, color) => (ground.state.drawable.brushes[key] = { key, color, opacity: 1, lineWidth: 10 });
    const a = brush("a" + colour.slice(1), colour), b = brush("b" + colour.slice(1), other);
    const arrow = (uci, br) => ({ orig: uci.slice(0, 2), dest: uci.slice(2, 4), brush: br.key });
    ground.setAutoShapes((best ? [arrow(best, a)] : []).concat(under && under !== best ? [arrow(under, b)] : []));
  }

  function board(v) {
    const side = black(v.fen) ? "black" : "white";
    ground.set({ fen: v.fen, turnColor: side, lastMove: undefined, movable: { color: side, dests: dests(v) } });
    ground.cancelMove();
  }

  // The moves of a position, best first for the player; those without an
  // eval go last.
  function sorted(v) {
    const side = black(v.fen) ? -1 : 1;
    const has = (n) => worth(n) != null;
    return (v.kids || []).slice().sort((a, b) => has(b) - has(a) || (has(a) ? side * (worth(b) - worth(a)) : 0));
  }

  function nameOf(line) {
    for (let n = line.length; n; n--) {
      const name = names.get(line.slice(0, n).join(","));
      if (name) return name;
    }
    return line.length ? "" : "Start position";
  }

  // The name and eval of the position on the board, and the way to it.
  function heading(v, line) {
    line.forEach((m, i) => {
      if (m.name) names.set(at.slice(0, i + 1).join(","), m.name);
    });
    if (v.name) names.set(at.join(","), v.name);
    const san = line.map((m, i) => (i % 2 ? "" : i / 2 + 1 + ". ") + m.san).join(" ");
    title.textContent = nameOf(at) || san;
    title.href = analyze.href = page(v.key, at);
    value.replaceChildren(evalNode(v));
    where.replaceChildren();
    line.forEach((m, i) => {
      const move = el("span", "", m.san);
      move.dataset.uci = m.uci;
      where.append(i ? " " : "after ", i % 2 ? "" : i / 2 + 1 + ". ", move);
    });
    where.title = san;
  }

  function list(v) {
    const kids = sorted(v);
    const named = kids.some((k) => k.name);
    rows.classList.toggle("bare", !named);
    rows.classList.remove("wait");
    rows.replaceChildren(...kids.map((k) => {
      const line = at.concat(k.uci);
      const row = el("a", "home-move"), move = el("strong", "", k.san), number = el("b");
      row.href = page(k.key, line);
      row.dataset.line = line.join(",");
      move.dataset.uci = k.uci;
      number.append(evalNode(k));
      const name = el("span", "", k.name);
      if (k.name) name.title = k.name;
      row.append(move, ...(named ? [name] : []), number);
      return row;
    }));
    if (v.missing) rows.append(el("p", "", v.missing + (v.missing === 1 ? " move" : " moves") + " not searched yet"));
    if (!kids.length && !v.missing) rows.append(el("p", "", "The game is over here"));
    best = kids.length && worth(kids[0]) != null ? kids[0].uci : "";
    under = "";
    arrows();
    if (window.atomicdbNotation) window.atomicdbNotation(root.dataset.notation === "uci" ? "uci" : "san");
  }

  function buttons() {
    const [first, back, next] = steps.children;
    first.disabled = back.disabled = !play.length;
    next.disabled = play.length >= longest.length;
    // Once somebody has played, the steps take the place of the hint.
    if (longest.length) {
      steps.hidden = false;
      hint.hidden = true;
    }
  }

  function read(line) {
    const name = line.join(",");
    if (!views.has(name)) {
      const asked = fetch("/atomicdb/map/line/?play=" + name).then((r) => (r.ok ? r.json() : Promise.reject(new Error(r.status))));
      views.set(name, asked);
      asked.catch(() => views.delete(name));
    }
    return views.get(name);
  }

  // Show the position after `line`.  When it is one move further, its board
  // and eval are known already and change at once; the rest follows.
  // `href`: where to go when the tree does not have the line.
  async function go(line, href) {
    const before = view;
    const next = before && line.length === at.length + 1 && at.every((m, i) => line[i] === m);
    const kid = next && (before.kids || []).find((k) => k.uci === line[at.length]);
    play = line;
    if (line.some((m, i) => longest[i] !== m)) longest = line;
    const name = (shown = line.join(","));
    buttons();
    rows.classList.add("wait");
    if (kid) {
      at = line;
      view = null;
      best = under = "";
      board({ fen: kid.fen });
      arrows();
      heading(kid, before.line.concat({ uci: kid.uci, san: kid.san }));
    }
    let v;
    try {
      v = await read(line);
    } catch (_e) {
      if (shown !== name) return;
      if (kid || href) return location.assign(kid ? page(kid.key, line) : href);
      play = at;
      rows.classList.remove("wait");
      return buttons();
    }
    if (shown !== name) return;
    at = line;
    view = v;
    board(v);
    heading(v, v.line || []);
    list(v);
  }

  function played(from, to) {
    const uci = ["", "q", "r", "b", "n"].map((p) => from + to + p).find((m) => view && legal(view).includes(m));
    if (!uci) return;
    // A move that the tree does not have: its page adds it.
    if ((view.kids || []).some((k) => k.uci === uci)) go(at.concat(uci));
    else location.assign("/atomicdb/goto/" + view.key + "/" + uci + "/" + (at.length ? "?play=" + at.join(",") : ""));
  }

  import("/static/atomicdb/vendor/chessground/chessground.min.js").then(({ Chessground }) => {
    const host = el("div", "atomic-board home-board");
    picture.replaceWith(host);
    ground = Chessground(host, {
      fen: start.fen,
      coordinates: true,
      animation: { enabled: false },
      draggable: { enabled: true, distance: 3, showGhost: true },
      premovable: { enabled: false },
      drawable: { enabled: false, visible: true },
      movable: { free: false, showDests: true, events: { after: played } },
    });
    // As chessground_glue.js: the bounds it keeps are dropped before each
    // press, for the page around the board changes its height.
    const fresh = () => ground.state.dom.bounds.clear();
    host.addEventListener("mousedown", fresh, { capture: true, passive: true });
    host.addEventListener("touchstart", fresh, { capture: true, passive: true });
    board(start);
    const kids = sorted(start);
    best = kids.length && worth(kids[0]) != null ? kids[0].uci : "";
    arrows();
    window.addEventListener("atomicdb-arrow", arrows);
    document.addEventListener("click", (e) => {
      const link = e.target.closest("a[data-line]");
      if (!link || e.button || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
      e.preventDefault();
      go(split(link.dataset.line), link.href);
    });
    rows.addEventListener("pointerover", (e) => {
      const row = e.pointerType === "mouse" && e.target.closest(".home-move");
      const uci = row ? row.querySelector("[data-uci]").dataset.uci : "";
      if (uci !== under) { under = uci; arrows(); }
    });
    rows.addEventListener("pointerleave", () => { under = ""; arrows(); });
    const [first, back, next] = steps.children;
    first.addEventListener("click", () => go([]));
    back.addEventListener("click", () => go(play.slice(0, -1)));
    next.addEventListener("click", () => go(longest.slice(0, play.length + 1)));
  }).catch(() => {});
})();
