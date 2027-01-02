// "Open the proof" (math_god, 31-Dec-2026): the server takes the proof of this
// position into its proof cache, and the page then shows the mate of every
// move the proof has.  Rerun after an in-place navigation (explore-nav.js
// apply()).
window.atomicdbProofOpen = function () {
  const button = document.getElementById('proofopen');
  if (!button || button.dataset.ready) { return; }
  button.dataset.ready = '1';
  const gen = window.__av2Gen;
  const words = button.textContent;
  const here = () => window.__av2Gen === gen;
  function stop(text) {
    button.textContent = text;
    setTimeout(() => { button.textContent = words; button.disabled = false; }, 4000);
  }
  async function ask(until) {
    let r, d;
    try {
      r = await fetch('/atomicdb/proof/' + button.dataset.key + '/open/', {method: 'POST', credentials: 'same-origin'});
      d = await r.json();
    } catch (e) {
      return stop('No answer, try again');
    }
    if (!here()) { return; }
    if (d.open) {
      if (window.atomicdbRefresh) { window.atomicdbRefresh(); } else { location.reload(); }
    } else if (d.wait && Date.now() < until) {
      setTimeout(() => { if (here()) { ask(until); } }, 1000);
    } else {
      stop(d.error || 'Still opening, try again in a minute');
    }
  }
  button.addEventListener('click', function () {
    button.disabled = true;
    button.textContent = 'Opening\u2026';
    ask(Date.now() + 5 * 60 * 1000);
  });
};
window.atomicdbProofOpen();
