// "Who wins here?" (jean_heibig and Max, 29-Dec-2026): the first click saves
// the note as an intuition and opens the rest of the line.
(function () {
  "use strict";
  window.atomicdbNotes = function () {
    const form = document.querySelector("form.note:not([data-bound])");
    if (!form) { return; }
    form.dataset.bound = "1";
    const button = form.querySelector(".reqbtn.main");
    // The save under way, one at a time: the last pick is what stays.
    let saving = null;
    let again = false;
    async function save() {
      try {
        do {
          again = false;
          const body = new URLSearchParams(new FormData(form));
          body.set("quick", "1");
          const r = await fetch(form.action, {method: "POST", body, credentials: "same-origin", redirect: "manual"});
          if (r.status !== 204) { throw new Error(r.status); }
        } while (again);
        form.dataset.saved = "1";
      } catch (_e) {
        button.textContent = "Not saved yet: save";
      }
      saving = null;
    }
    form.addEventListener("click", function (e) {
      // A click on the result that is already picked opens the line too.
      if (e.target.name === "result") { form.classList.add("open"); }
      // The arrow keys go back to the board after a click with the mouse.
      if (e.detail && e.target.matches("input")) { e.target.blur(); }
    });
    form.addEventListener("change", function (e) {
      if (e.target.name !== "result" || form.dataset.saved) { return; }
      if (saving) { again = true; } else { saving = save(); }
    });
    form.addEventListener("submit", function (e) {
      if (!saving) { return; }
      e.preventDefault();
      saving.then(() => form.requestSubmit(e.submitter));
    });
  };
})();
window.atomicdbNotes();
