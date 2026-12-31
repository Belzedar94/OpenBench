// The pages of the solved endings (Max, 29-Dec-2026).  In the list the board
// has the pawns of the ending under the pointer, and it is the filter: a
// click on the lower half of a file asks for a white pawn there, on the upper
// half for a black one.  An ending is also its mirror image.
(function () {
  "use strict";
  const list = document.getElementById("endgames");
  if (!list) return;
  const cells = [...list.querySelector(".eg-board").children];
  const clear = document.getElementById("endgames-clear"), none = document.getElementById("endgames-none");
  const FILES = "abcdefgh";
  const flip = (files) => files.split("/").map((s) => [...s].reverse().map((c) => FILES[7 - FILES.indexOf(c)]).join("")).join("/");
  const words = (files) => files.split("/").filter(Boolean).map((s) => [...s].join(" ")).join(" \u2013 ");
  const rows = [...list.querySelectorAll("[data-pawns]")].map((a) => ({ a, files: a.dataset.pawns, href: a.getAttribute("href") }));
  // The squares of the pawns to look for, and the pawns on the board now.
  const want = new Set();
  let shown = rows[0].files;

  const squares = (files) => files.split("/").flatMap((s, black) => [...s].map((c) => (black ? 8 : 48) + FILES.indexOf(c)));
  const pawn = (at, maybe) => {
    const img = document.createElement("img");
    img.src = "/static/atomicdb/pieces/" + (at < 32 ? "bP" : "wP") + ".svg";
    img.alt = "";
    if (maybe) img.className = "eg-maybe";
    return img;
  };
  function draw(maybe) {
    const on = new Set(shown === null ? want : squares(shown));
    cells.forEach((c, at) => {
      c.replaceChildren(...(on.has(at) ? [pawn(at)] : at === maybe ? [pawn(at, true)] : []));
      c.classList.toggle("eg-pick", want.has(at));
    });
  }
  function filter() {
    const fits = (files) => { const has = new Set(squares(files)); return [...want].every((at) => has.has(at)); };
    let any = false;
    for (const r of rows) {
      const files = [r.files, flip(r.files)].find(fits);
      r.a.parentNode.hidden = !files;
      if (!files) continue;
      any = true;
      r.a.dataset.pawns = files;
      r.a.title = "";
      r.a.firstElementChild.textContent = words(files);
      r.a.href = r.href + (files === r.files ? "" : "?mirror=1");
    }
    list.querySelectorAll("section").forEach((s) => { s.hidden = !s.querySelector("li:not([hidden])"); });
    none.hidden = any;
    clear.hidden = !want.size;
  }
  const target = (e) => {
    const at = cells.indexOf(e.target.closest(".eg-board span"));
    return at < 0 ? undefined : (at < 32 ? 8 : 48) + (at % 8);
  };
  const board = cells[0].parentNode;
  board.addEventListener("pointermove", (e) => { if (e.pointerType === "mouse") draw(target(e)); });
  board.addEventListener("pointerleave", () => draw());
  board.addEventListener("click", (e) => {
    const at = target(e);
    if (at === undefined) return;
    if (!want.delete(at)) want.add(at);
    shown = want.size ? null : rows[0].files;
    filter();
    draw();
  });
  clear.addEventListener("click", () => { want.clear(); shown = rows[0].files; filter(); draw(); });
  const show = (e) => {
    const a = e.target.closest && e.target.closest("[data-pawns]");
    if (a && shown !== a.dataset.pawns) { shown = a.dataset.pawns; draw(); }
  };
  list.addEventListener("pointerover", show);
  list.addEventListener("focusin", show);
  list.querySelectorAll(".eg-list").forEach((l) => l.addEventListener("pointerleave", () => { if (want.size) { shown = null; draw(); } }));
})();

// The big board of an ending.  Under "Play" it is a game: a dot on every legal
// move of the man in the hand, and beside the board all the moves, the best
// ones for the side that moves first.  Under "Put anywhere" the dots are where
// the result is another than now; let go of the man and it stays.
// `endgames/look/` answers for all the men of a position at once, so picking
// one up asks nothing.
(function () {
  "use strict";
  const host = document.getElementById("endgame");
  if (!host) return;
  const board = host.querySelector(".eg-board");
  const say = host.querySelector(".eg-say");
  const field = host.querySelector("input[name=fen]");
  const side = host.querySelector(".eg-turn");
  const list = host.querySelector(".eg-moves");
  const modes = [...host.querySelectorAll("[data-mode]")];
  const back = document.getElementById("endgame-back");
  const words = { w: "White wins", n: "White does not win", "?": "Not known yet", ".": "Not a legal position", "-": "No table for this ending yet" };
  const paint = { w: " eg-w", n: " eg-n", "?": " eg-u" };
  // `men`: square (a1 = 0) to letter; `look`: the last answer; `picked`: the
  // square of the man in the hand; `asked`: only the last question counts;
  // `last`: the last position with an answer, where a failed question goes
  // back; `rest`: the FEN after the side to move; `played`: the positions
  // before each move.
  const NOWHERE = "- - 0 1";
  let men = new Map(), turn = "w", rest = NOWHERE, look = null, last = null, picked = null, held = null, over = null, asked = 0;
  let play = true, played = [], lit = null;

  const cells = Array.from({ length: 64 }, (_, i) => {
    const at = (7 - (i >> 3)) * 8 + (i % 8);
    const c = document.createElement("span");
    c.className = (i + (i >> 3)) % 2 ? "d" : "l";
    c.dataset.at = at;
    board.append(c);
    return [at, c];
  });
  const cell = new Map(cells);

  function read(fen) {
    const [rows, side, ...more] = fen.split(" ");
    men = new Map();
    rows.split("/").forEach((r, y) => {
      let x = 0;
      for (const c of r) {
        if (/\d/.test(c)) x += +c;
        else men.set((7 - y) * 8 + x++, c);
      }
    });
    turn = side;
    rest = more.join(" ") || NOWHERE;
  }

  function fen() {
    const rows = [];
    for (let y = 7; y >= 0; y--) {
      let r = "", gap = 0;
      for (let x = 0; x < 8; x++) {
        const c = men.get(y * 8 + x);
        if (!c) { gap++; continue; }
        r += (gap || "") + c;
        gap = 0;
      }
      rows.push(r + (gap || ""));
    }
    return rows.join("/") + " " + turn + " " + rest;
  }

  // The answer for the man on `from` with it on `to`; nothing where it
  // cannot go.
  function answer(from, to) {
    if (!look) return "";
    if (play) return ((look.play || {})[from] || {})[to]?.[0] || "";
    const a = (look.men[from] || "")[to];
    return a === "." || a === "-" ? "" : a || "";
  }
  const movable = (at) => men.has(at) && !!look && !!(play ? (look.play || {})[at] : look.men[at]);

  function draw() {
    for (const [at, c] of cell) {
      const man = men.get(at), a = picked != null && at !== picked ? answer(picked, at) : "";
      const dot = a && (play || a !== look.now) ? paint[a] + (man ? " eg-takes" : "") : "";
      c.className = c.className.split(" ")[0] + dot + (at === picked ? " eg-from" : "") + (at === lit ? " eg-lit" : "") + (movable(at) ? " eg-goes" : "");
      if ((c.dataset.man || "") === (man || "")) continue;
      c.dataset.man = man || "";
      c.replaceChildren();
      if (!man) continue;
      const img = document.createElement("img");
      img.src = "/static/atomicdb/pieces/" + (man === man.toUpperCase() ? "w" : "b") + man.toUpperCase() + ".svg";
      img.alt = "";
      img.draggable = false;
      c.append(img);
    }
    tell();
    field.value = fen();
    side.textContent = turn === "w" ? "White to move" : "Black to move";
    modes.forEach((b) => b.setAttribute("aria-pressed", String((b.dataset.mode === "play") === play)));
    back.hidden = !played.length;
  }

  // Every legal move with its dot.
  function moves() {
    const rank = turn === "w" ? "w?n" : "n?w";
    const all = !play || !look ? [] : Object.entries(look.play || {}).flatMap(([from, m]) => Object.entries(m).map(([to, [a, , san]]) => ({ from, to, a, san })));
    all.sort((x, y) => rank.indexOf(x.a) - rank.indexOf(y.a));
    lit = null;
    list.replaceChildren(...all.map((m) => {
      const li = document.createElement("li"), b = document.createElement("button"), dot = document.createElement("i");
      b.type = "button";
      b.title = words[m.a];
      b.dataset.from = m.from;
      b.dataset.to = m.to;
      dot.className = paint[m.a].trim();
      b.append(dot, m.san);
      li.append(b);
      return li;
    }));
  }
  const light = (e) => {
    const b = e.target.closest && e.target.closest(".eg-moves button"), at = b ? +b.dataset.to : null;
    if (at !== lit) { lit = at; draw(); }
  };
  for (const on of ["pointerover", "focusin"]) list.addEventListener(on, light);
  for (const off of ["pointerleave", "focusout"]) list.addEventListener(off, () => { lit = null; draw(); });
  list.addEventListener("click", (e) => {
    const b = e.target.closest("button");
    if (b) { picked = +b.dataset.from; put(+b.dataset.to); }
  });

  // The result now, or where the man in the hand is held over.
  function tell() {
    const there = picked != null && over != null && over !== picked ? answer(picked, over) : "";
    say.textContent = look ? words[there || look.now] : "\u00a0";
  }

  async function ask(query) {
    const mine = ++asked;
    try {
      const r = await fetch("/atomicdb/endgames/look/?" + new URLSearchParams(query));
      if (!r.ok) throw new Error(String(r.status));
      const v = await r.json();
      if (mine !== asked) return;
      read(v.fen);
      look = last = v;
    } catch (_e) {
      if (mine !== asked) return;
      look = last || { now: "-", men: {}, play: {} };
      if (last) read(last.fen);
    }
    moves();
    draw();
  }

  // The man in the hand to `to`, if there is an answer for it there.
  function put(to) {
    const from = picked, now = to != null && to !== from ? answer(from, to) : "";
    picked = null;
    if (now && play) {
      played.push(fen());
      read(look.play[from][to][1]);
    } else if (now && !men.has(to)) {
      men.set(to, men.get(from));
      men.delete(from);
      rest = NOWHERE;
      played = [];
    } else {
      draw();
      return;
    }
    look = { now, men: {}, play: {} };
    moves();
    ask({ fen: fen() });
    draw();
  }

  const under = (e) => {
    const c = document.elementFromPoint(e.clientX, e.clientY);
    const s = c && c.closest && c.closest(".eg-board span");
    return s ? +s.dataset.at : null;
  };
  function lift(e) {
    const img = held && held.img;
    if (img) img.style.transform = `translate(${e.clientX - held.x}px, ${e.clientY - held.y}px)`;
  }
  function drop() {
    if (held && held.img) { held.img.style.transform = ""; held.img.classList.remove("eg-held"); }
    held = null;
  }

  // Drag a man, or press it and then the square it goes to.
  board.addEventListener("pointerdown", (e) => {
    if (e.button) return;
    const at = under(e);
    if (at == null) return;
    e.preventDefault();
    if (picked != null && (!men.has(at) || (play && answer(picked, at)))) { put(at); return; }
    if (!movable(at)) return;
    held = { from: at, again: picked === at, x: e.clientX, y: e.clientY, img: cell.get(at).querySelector("img") };
    picked = at;
    board.setPointerCapture(e.pointerId);
    held.img.classList.add("eg-held");
    draw();
  });
  board.addEventListener("pointermove", (e) => {
    lift(e);
    if (picked != null && over !== (over = under(e))) tell();
  });
  board.addEventListener("pointerleave", () => { over = null; tell(); });
  board.addEventListener("pointerup", (e) => {
    if (!held) return;
    const { from, again } = held;
    drop();
    const to = under(e);
    if (to !== from) put(to);
    else if (again) { picked = null; draw(); }
  });
  board.addEventListener("pointercancel", () => { drop(); picked = null; draw(); });
  document.addEventListener("keydown", (e) => { if (e.key === "Escape" && picked != null) { drop(); picked = null; draw(); } });

  side.addEventListener("click", () => {
    turn = turn === "w" ? "b" : "w";
    rest = NOWHERE;
    played = [];
    picked = null;
    ask({ fen: fen() });
  });
  modes.forEach((b) => b.addEventListener("click", () => { play = b.dataset.mode === "play"; picked = null; moves(); draw(); }));
  back.addEventListener("click", () => { picked = null; ask({ fen: played.pop() }); });
  if (host.dataset.fen) { read(host.dataset.fen); draw(); ask({ fen: host.dataset.fen }); }
})();
