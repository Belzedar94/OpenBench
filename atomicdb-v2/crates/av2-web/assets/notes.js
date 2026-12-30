// "Who wins here?" (jean_heibig and Max, 29-Dec-2026): the first click saves
// the note as an intuition and opens the rest of the line.
(function () {
  "use strict";
  window.atomicdbNotes = function () {
    const form = document.querySelector("form.note:not([data-bound])");
    if (!form) { return; }
    form.dataset.bound = "1";
    const save = form.querySelector(".reqbtn.main");
    form.addEventListener("click", function (e) {
      // A click on the result that is already picked opens the line too.
      if (e.target.name === "result") { form.classList.add("open"); }
      // The arrow keys go back to the board after a click with the mouse.
      if (e.detail && e.target.matches("input")) { e.target.blur(); }
    });
    form.addEventListener("change", async function (e) {
      if (e.target.name !== "result" || form.dataset.saved) { return; }
      const body = new URLSearchParams(new FormData(form));
      body.set("quick", "1");
      try {
        const r = await fetch(form.action, {method: "POST", body, credentials: "same-origin", redirect: "manual"});
        if (r.status !== 204) { throw new Error(r.status); }
        form.dataset.saved = "1";
      } catch (_e) {
        save.textContent = "Not saved yet: save";
      }
    });
  };
})();
window.atomicdbNotes();