// The uploaded proofs (Max, 29-Dec-2026): the board shows the position of the
// row under the pointer, and keeps the last one.
(function () {
  "use strict";
  const board = document.querySelector("#proofs .mini-board");
  if (!board) return;
  const line = document.getElementById("proof-line"), says = document.getElementById("proof-says");
  const list = document.querySelector("#proofs tbody");
  let on = null;
  function show(row) {
    if (!row || row === on || !row.dataset.fen) return;
    if (on) on.classList.remove("proof-on");
    on = row;
    on.classList.add("proof-on");
    const men = [];
    row.dataset.fen.split(" ")[0].split("/").forEach((rank, r) => {
      let file = 1;
      for (const c of rank) {
        if (c >= "1" && c <= "8") { file += +c; continue; }
        const img = document.createElement("img");
        img.src = "/static/atomicdb/pieces/" + (c < "a" ? "w" : "b") + c.toUpperCase() + ".svg";
        img.alt = "";
        img.style.gridArea = r + 1 + "/" + file++;
        men.push(img);
      }
    });
    board.replaceChildren(...men);
    line.textContent = row.dataset.line;
    says.textContent = row.dataset.says;
  }
  const row = (e) => show(e.target.closest("tr"));
  // The other proofs of a position, folded below its row.
  list.addEventListener("click", (e) => {
    const more = e.target.closest(".proof-rest");
    if (!more) return;
    const open = more.getAttribute("aria-expanded") !== "true";
    more.setAttribute("aria-expanded", open);
    for (let r = more.closest("tr").nextElementSibling; r && r.classList.contains("proof-more"); r = r.nextElementSibling) r.hidden = !open;
  });
  list.addEventListener("pointerover", row);
  list.addEventListener("focusin", row);
  show(list.querySelector("tr[data-fen]"));
})();