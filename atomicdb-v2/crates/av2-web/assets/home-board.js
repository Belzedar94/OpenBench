// The big board of the home page is one to play on (Max, 29-Dec-2026): after
// a move its replies stand next to the board with their evals, in the place
// of the other openings, until the reader closes them, and the big title is
// of the position on the board.  The data is the
// map's (`map/line/?play=`), so the tree is read only when somebody plays.
// Without this script the board is the picture with a link that it was.
(function () {
  "use strict";
  const pictures = [...document.querySelectorAll(".home-best")];
  const panel = document.querySelector(".home-moves");
  const others = document.querySelector(".home-others");
  const steps = document.querySelector(".home-steps");
  const title = document.querySelector(".home-number");
  if (!pictures.length || !panel || !steps || !title) return;
  const best = [...title.childNodes];
  const root = document.documentElement;
  const analyze = document.querySelector(".home-analyze");
  const today = document.querySelector(".home-today");
  const hint = document.querySelector(".home-hint");
  const split = (play) => (play ? play.split(",") : []);
  const views = new Map();
  // The names met so far, by line: a position without one goes by the last
  // name on the way to it, as on its page.
  const names = new Map(pictures.map((p) => [p.dataset.play, p.getAttribute("aria-label")]));
  // `play`: the moves asked for; `at`: those of the position on the board,
  // the same but while an answer is on its way; `longest`: as far as the
  // reader went, for the forward button; `view`: the board's data, once here.
  let ground = null, play = [], at = [], longest = [], view = null, shown = "";

  const el = (tag, cls, text) => {
    const e = document.createElement(tag);
    if (cls) e.className = cls;
    if (text != null) e.textContent = text;
    return e;
  };
  const evalText = (n) => {
    if (n.won === "draw") return "Draw";
    if (n.won) return n.mate ? (n.won === "white" ? "+" : "\u2212") + "M" + n.mate : (n.won === "white" ? "White" : "Black") + " wins";
    return n.cp == null ? "" : (n.cp > 0 ? "+" : n.cp < 0 ? "\u2212" : "") + (Math.abs(n.cp) / 100).toFixed(2);
  };
  // From White's side, to put the best move of the player first.
  const worth = (n) => (n.won === "white" ? 1e6 - (n.mate || 999) : n.won === "black" ? -1e6 + (n.mate || 999) : n.won ? 0 : n.cp);
  const query = () => (at.length ? "?play=" + at.join(",") : "");
  const page = (key) => "/atomicdb/explore/" + key + "/" + query();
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

  function arrow(uci) {
    ground.setAutoShapes(uci ? [{ orig: uci.slice(0, 2), dest: uci.slice(2, 4), brush: "home" }] : []);
  }

  function board(v) {
    const side = black(v.fen) ? "black" : "white";
    ground.set({ fen: v.fen, turnColor: side, lastMove: undefined, movable: { color: side, dests: dests(v) } });
    ground.cancelMove();
    arrow("");
  }

  function nameOf(line) {
    for (let n = line.length; n; n--) {
      const name = names.get(line.slice(0, n).join(","));
      if (name) return name;
    }
    return line.length ? "" : "Start position";
  }

  // The name and eval of the position on the board, its moves below.
  function heading(v, line) {
    line.forEach((m, i) => {
      if (m.name) names.set(line.slice(0, i + 1).map((x) => x.uci).join(","), m.name);
    });
    const link = el("a", "", nameOf(at)), big = el("strong"), moves = el("span", "dim");
    if (v.key) link.href = page(v.key);
    big.append(link, " ", evalText(v));
    line.forEach((m, i) => {
      const move = el("span", "", m.san);
      move.dataset.uci = m.uci;
      moves.append(i ? " " : "", i % 2 ? "" : i / 2 + 1 + ". ", move);
    });
    if (!line.length) moves.textContent = "\u00a0";
    title.replaceChildren(big, moves);
  }

  function notation() {
    if (window.atomicdbNotation) window.atomicdbNotation(root.dataset.notation === "uci" ? "uci" : "san");
  }

  // The moves of `v`, next to the board.
  function list(v, line) {
    if (v.name) names.set(at.join(","), v.name);
    heading(v, line);
    const head = el("h2", "", "Moves");
    const close = el("button", "", "\u00d7");
    close.type = "button";
    close.title = "Back to the other openings";
    close.setAttribute("aria-label", close.title);
    close.addEventListener("click", rest);
    head.append(close);
    const named = (v.kids || []).some((k) => k.name);
    const box = el("div", named ? "" : "bare");
    const side = black(v.fen) ? -1 : 1;
    const has = (n) => worth(n) != null;
    const rows = (v.kids || []).slice().sort((a, b) => has(b) - has(a) || (has(a) ? side * (worth(b) - worth(a)) : 0));
    for (const k of rows) {
      const row = el("button", "home-move");
      row.type = "button";
      const move = el("strong", "", k.san);
      move.dataset.uci = k.uci;
      row.append(move, ...(named ? [el("span", "", k.name || "")] : []), el("b", "", evalText(k) || "\u2014"));
      if (k.name) row.title = k.name;
      row.addEventListener("click", () => go(at.concat(k.uci), k));
      row.addEventListener("pointerenter", () => arrow(k.uci));
      row.addEventListener("pointerleave", () => arrow(""));
      box.append(row);
    }
    if (v.missing) box.append(el("p", "dim", v.missing + (v.missing === 1 ? " move" : " moves") + " not searched yet"));
    const scroll = el("div", "home-list");
    scroll.append(box);
    panel.replaceChildren(head, scroll);
    panel.hidden = false;
    if (hint) hint.classList.remove("on");
    if (others) others.hidden = true;
    notation();
  }

  function buttons() {
    const [first, back, next] = steps.children;
    first.disabled = back.disabled = !play.length;
    next.disabled = play.length >= longest.length;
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

  // Show the position after `line`.  `kid` is what is known of it already:
  // the board and the evals change at once, and the rest follows.
  async function go(line, kid) {
    const before = view;
    play = line;
    if (line.some((m, i) => longest[i] !== m)) longest = line;
    const name = (shown = line.join(","));
    buttons();
    if (kid) {
      at = line;
      view = null;
      board({ fen: kid.fen });
      if (analyze) analyze.href = page(kid.key);
      if (before && before.line) list(kid, before.line.concat({ uci: kid.uci, san: kid.san }));
    }
    let v;
    try {
      v = await read(line);
    } catch (_e) {
      if (shown !== name) return;
      if (kid) return location.assign(page(kid.key));
      play = at;
      return buttons();
    }
    if (shown !== name) return;
    at = line;
    view = v;
    board(v);
    list(v, v.line);
    if (analyze) analyze.href = page(v.key);
  }

  // An opening on the board, before anybody plays: the best one, or today's.
  function rest() {
    const news = today && pictures[1] && today.getAttribute("aria-pressed") === "true";
    const on = pictures[news ? 1 : 0];
    play = at = longest = split(on.dataset.play);
    shown = view = null;
    panel.hidden = true;
    if (hint) hint.classList.add("on");
    if (others) others.hidden = false;
    if (analyze) analyze.href = on.getAttribute("href");
    board({ fen: on.dataset.fen });
    buttons();
    if (news) heading({}, []);
    else title.replaceChildren(...best);
    if (near || news) ready();
  }

  // The moves of the opening on the board, so that the first one can be
  // played on it: read when the mouse comes near, or at once without one.
  let near = false;
  async function ready() {
    near = true;
    const line = play;
    let v;
    try {
      v = await read(play);
    } catch (_e) {
      return;
    }
    if (shown !== null || play !== line) return;
    view = v;
    board(v);
    if (!best[0].isConnected) heading(v, v.line);
    notation();
  }

  function played(from, to) {
    const uci = ["", "q", "r", "b", "n"].map((p) => from + to + p).find((m) => legal(view).includes(m));
    const kid = (view.kids || []).find((k) => k.uci === uci);
    if (kid) go(at.concat(uci), kid);
    // A move that the tree does not have: its page adds it.
    else if (uci) location.assign("/atomicdb/goto/" + view.key + "/" + uci + "/" + query());
  }

  import("/static/atomicdb/vendor/chessground/chessground.min.js").then(({ Chessground }) => {
    const host = el("div", "atomic-board home-board");
    pictures[0].before(host);
    pictures.forEach((p) => { p.hidden = true; });
    ground = Chessground(host, {
      fen: pictures[0].dataset.fen,
      coordinates: true,
      animation: { enabled: false },
      draggable: { enabled: true, distance: 3, showGhost: true },
      premovable: { enabled: false },
      drawable: { enabled: false, visible: true, brushes: { home: { key: "home", color: "#1f6fd0", opacity: 1, lineWidth: 10 } } },
      movable: { free: false, showDests: true, events: { after: played } },
    });
    // As chessground_glue.js: the bounds it keeps are dropped before each
    // press, for the page around the board changes its height.
    const fresh = () => ground.state.dom.bounds.clear();
    host.addEventListener("mousedown", fresh, { capture: true, passive: true });
    host.addEventListener("touchstart", fresh, { capture: true, passive: true });
    // Until somebody plays, a click that picks no man up opens the position,
    // as on the small boards (math_god).
    let down = null;
    host.addEventListener("pointerdown", (e) => {
      down = e.button || ground.state.selected ? null : [e.clientX, e.clientY];
    }, { capture: true, passive: true });
    host.addEventListener("click", (e) => {
      const still = down && Math.hypot(e.clientX - down[0], e.clientY - down[1]) < 4;
      if (still && shown === null && !ground.state.selected && analyze) location.assign(analyze.href);
    });
    if (today) {
      today.addEventListener("click", () => {
        today.setAttribute("aria-pressed", String(today.getAttribute("aria-pressed") !== "true"));
        rest();
      });
    }
    const [first, back, next] = steps.children;
    first.addEventListener("click", () => go([]));
    back.addEventListener("click", () => go(play.slice(0, -1)));
    next.addEventListener("click", () => go(longest.slice(0, play.length + 1)));
    steps.hidden = false;
    rest();
    if (matchMedia("(hover: none)").matches) ready();
    else host.addEventListener("pointerenter", ready, { once: true });
  }).catch(() => {});
})();
