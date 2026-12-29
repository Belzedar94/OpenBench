// The big board of a solved ending (Max, 29-Dec-2026).  A man that is picked
// up shows on every square whether White wins with it there; let go of it and
// it stays.  `endgames/look/` answers for all the men of a position at once,
// so picking one up asks nothing.
(function () {
  "use strict";
  const host = document.getElementById("endgame");
  if (!host) return;
  const board = host.querySelector(".eg-board");
  const say = host.querySelector(".eg-say");
  const field = host.querySelector("input[name=fen]");
  const turns = [...host.querySelectorAll("[data-turn]")];
  const words = { w: "White wins", n: "White does not win", "?": "Not known yet", ".": "Not a legal position", "-": "No table for this ending yet" };
  const paint = { w: "eg-w", n: "eg-n", "?": "eg-u" };
  // `men`: square (a1 = 0) to letter; `look`: the last answer; `picked`: the
  // square of the man in the hand; `asked`: only the last question counts;
  // `last`: the last position with an answer, where a failed question goes back.
  let men = new Map(), turn = "w", look = null, last = null, picked = null, held = null, asked = 0, seed = 0;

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
    const [rows, side] = fen.split(" ");
    men = new Map();
    rows.split("/").forEach((r, y) => {
      let x = 0;
      for (const c of r) {
        if (/\d/.test(c)) x += +c;
        else men.set((7 - y) * 8 + x++, c);
      }
    });
    turn = side;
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
    return rows.join("/") + " " + turn + " - - 0 1";
  }

  function draw() {
    const answers = picked != null && look ? look.men[picked] || "" : "";
    for (const [at, c] of cell) {
      const man = men.get(at);
      c.className = c.className.split(" ")[0] + (answers && paint[answers[at]] ? " " + paint[answers[at]] : "") + (at === picked ? " eg-from" : "");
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
    say.textContent = look ? words[look.now] : "\u00a0";
    say.dataset.say = look ? look.now : "";
    field.value = fen();
    turns.forEach((b) => b.setAttribute("aria-pressed", String(b.dataset.turn === turn)));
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
      look = last || { now: "-", men: {} };
      if (last) read(last.fen);
    }
    draw();
  }

  // The man in the hand to `to`, if there is an answer for it there.
  function put(to) {
    const from = picked, answer = look && look.men[from] ? look.men[from][to] : ".";
    picked = null;
    if (to != null && to !== from && answer !== "." && answer !== "-" && !men.has(to)) {
      men.set(to, men.get(from));
      men.delete(from);
      look = { now: answer, men: {} };
      ask({ fen: fen() });
    }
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
    if (picked != null && !men.has(at)) { put(at); return; }
    if (!men.has(at) || !look || !look.men[at]) return;
    held = { from: at, again: picked === at, x: e.clientX, y: e.clientY, img: cell.get(at).querySelector("img") };
    picked = at;
    board.setPointerCapture(e.pointerId);
    held.img.classList.add("eg-held");
    draw();
  });
  board.addEventListener("pointermove", lift);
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

  turns.forEach((b) => b.addEventListener("click", () => {
    if (b.dataset.turn === turn) return;
    turn = b.dataset.turn;
    picked = null;
    ask({ fen: fen() });
  }));
  document.getElementById("endgame-other").addEventListener("click", () => { picked = null; ask({ ending: host.dataset.ending, n: ++seed }); });
  if (host.dataset.fen) { read(host.dataset.fen); draw(); ask({ fen: host.dataset.fen }); }
})();
