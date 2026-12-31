// proof/<key>/: click through an uploaded proof (math_god and jean_heibig,
// 31-Dec-2026).  Beside the board the winner's move, or every reply with the
// moves that are left after it, the longest first.  The state is the list of
// moves; `look/` answers for the position after them, with 202 while the
// server still unpacks the proof.
(function () {
  "use strict";
  const host = document.getElementById("proof");
  if (!host) return;
  const board = host.querySelector(".eg-board"), say = host.querySelector(".eg-say");
  const lineBox = host.querySelector(".pw-line"), what = host.querySelector(".pw-what"), list = host.querySelector(".pw-moves");
  const start = document.getElementById("proof-start"), back = document.getElementById("proof-back");
  const white = host.hasAttribute("data-white"), tables = host.hasAttribute("data-tables");
  const winner = white ? "White" : "Black", loser = white ? "Black" : "White";
  const NEXT = "abcdefgh";
  let line = [], seen = null, picked = null, lit = null, asked = 0;
  // The line asked for, until it is here, and the steps to go on from there.
  let goal = null, ahead = 0;

  const cell = new Map(Array.from({ length: 64 }, (_, i) => {
    const at = NEXT[i % 8] + (8 - (i >> 3)), c = document.createElement("span");
    c.className = (i + (i >> 3)) % 2 ? "d" : "l";
    c.dataset.at = at;
    board.append(c);
    return [at, c];
  }));
  const men = new Map();

  function read(fen) {
    men.clear();
    fen.split(" ")[0].split("/").forEach((r, y) => {
      let x = 0;
      for (const c of r) {
        if (/\d/.test(c)) x += +c;
        else men.set(NEXT[x++] + (8 - y), c);
      }
    });
  }
  const from = (m) => m[0].slice(0, 2), to = (m) => m[0].slice(2, 4);

  function draw() {
    const last = line.length ? line[line.length - 1] : "", moves = seen ? seen.moves : [];
    const goes = new Set(moves.map(from)), there = new Set(moves.filter((m) => from(m) === picked).map(to));
    for (const [at, c] of cell) {
      const man = men.get(at) || "";
      c.className = c.className.split(" ")[0] + (there.has(at) ? (white ? " eg-w" : " eg-n") + (man ? " eg-takes" : "") : "")
        + (at === picked ? " eg-from" : "") + (at === lit ? " eg-lit" : "") + (goes.has(at) ? " eg-goes" : "")
        + (last && (at === last.slice(0, 2) || at === last.slice(2, 4)) ? " pw-last" : "");
      if ((c.dataset.man || "") === man) continue;
      c.dataset.man = man;
      c.replaceChildren();
      if (!man) continue;
      const img = document.createElement("img");
      img.src = "/static/atomicdb/pieces/" + (man === man.toUpperCase() ? "w" : "b") + man.toUpperCase() + ".svg";
      img.alt = "";
      img.draggable = false;
      c.append(img);
    }
  }

  function tell() {
    const over = !seen.moves.length;
    say.textContent = over && !seen.table ? winner + " has won" : tables ? winner + " wins" : winner + " wins in " + seen.length;
    const n = seen.moves.length;
    what.textContent = seen.table ? "The tablebases know the rest" : over ? "" : seen.winner ? winner + " plays"
      : n === 1 ? loser + " has one move" : loser + " has " + n + " moves";
    // The line, each move a way back to it.
    const first = (host.dataset.fen.split(" ")[1] === "b") ? 1 : 0;
    lineBox.replaceChildren(...seen.line.flatMap((san, i) => {
      const b = document.createElement("button"), one = document.createElement("span"), ply = i + first;
      b.type = "button";
      b.dataset.ply = i + 1;
      b.textContent = san;
      if (i + 1 === seen.line.length) b.setAttribute("aria-current", "true");
      one.append(ply % 2 === 0 ? (ply >> 1) + 1 + ". " : i === 0 ? (ply >> 1) + 1 + "... " : "", b);
      return [one, " "];
    }));
    list.replaceChildren(...seen.moves.map((m, i) => {
      const li = document.createElement("li"), b = document.createElement("button"), left = document.createElement("span");
      b.type = "button";
      b.dataset.i = i;
      // After the winner's move its own count goes on; a reply leaves this much.
      left.textContent = tables ? "" : m[2] ? "M" + m[2] : "mate";
      b.append(m[1], left);
      li.append(b);
      return li;
    }));
    start.disabled = back.disabled = !line.length;
  }

  const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
  async function go(next, more) {
    const mine = ++asked;
    goal = next;
    ahead = more || 0;
    picked = lit = null;
    for (;;) {
      let r = null, v = null;
      try {
        r = await fetch("/atomicdb/proof/" + host.dataset.key + "/look/?play=" + next.join(","), { credentials: "same-origin" });
        v = await r.json();
      } catch (_e) { /* told below */ }
      if (mine !== asked) return;
      if (r && r.status === 202) {
        say.textContent = "Opening the proof\u2026";
        await sleep(700);
        if (mine !== asked) return;
        continue;
      }
      if (!r || !r.ok || !v) {
        goal = null;
        // The address had moves that the proof does not know.
        if (!seen && next.length) { go([]); return; }
        if (seen) tell(); else say.textContent = "\u00a0";
        what.textContent = (v && v.error) || "No answer from the server. Try again.";
        return;
      }
      line = next;
      goal = null;
      seen = v;
      read(v.fen);
      tell();
      draw();
      history.replaceState(null, "", line.length ? "?play=" + line.join(",") : location.pathname);
      if (ahead && v.moves.length) go([...line, v.moves[0][0]], ahead - 1);
      return;
    }
  }
  const play = (m) => go([...line, m[0]]);

  list.addEventListener("click", (e) => {
    const b = e.target.closest("button");
    if (b && seen) play(seen.moves[+b.dataset.i]);
  });
  const light = (e) => {
    const b = e.target.closest && e.target.closest("button"), at = b && seen && seen.moves[+b.dataset.i] ? to(seen.moves[+b.dataset.i]) : null;
    if (at !== lit) { lit = at; draw(); }
  };
  for (const on of ["pointerover", "focusin"]) list.addEventListener(on, light);
  for (const off of ["pointerleave", "focusout"]) list.addEventListener(off, () => { if (lit) { lit = null; draw(); } });
  lineBox.addEventListener("click", (e) => {
    const b = e.target.closest("button");
    if (b) go(line.slice(0, +b.dataset.ply));
  });
  board.addEventListener("click", (e) => {
    const c = e.target.closest(".eg-board span"), at = c && c.dataset.at;
    if (!at || !seen) return;
    // A pawn that promotes: the queen, the others are in the list.
    const fits = seen.moves.filter((m) => from(m) === picked && to(m) === at);
    if (fits.length) { play(fits.find((m) => m[0].endsWith("q")) || fits[0]); return; }
    picked = at !== picked && seen.moves.some((m) => from(m) === at) ? at : null;
    draw();
  });
  start.addEventListener("click", () => go([]));
  back.addEventListener("click", () => { if ((goal || line).length) go((goal || line).slice(0, -1)); });
  document.addEventListener("keydown", (e) => {
    if (e.ctrlKey || e.metaKey || e.altKey || (e.target.closest && e.target.closest("input, textarea, select"))) return;
    // Pressed again before the answer is here: one step more, but a key that
    // is held down goes on with the answers.
    const at = goal || line;
    if (e.key === "ArrowLeft" && at.length) go(at.slice(0, -1));
    else if (e.key === "ArrowRight" && goal) ahead += e.repeat ? 0 : 1;
    else if (e.key === "ArrowRight" && seen && seen.moves.length) play(seen.moves[0]);
    else return;
    e.preventDefault();
  });

  read(host.dataset.fen);
  draw();
  go((host.dataset.play || "").split(",").filter(Boolean));
})();
