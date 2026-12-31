// "Upload a proof" (seaside_cliff, 23-Dec-2026): sends a provari proof file
// (.pvr) of the position on the page to POST /atomicdb/api/proof with the
// site's session.  The server checks the whole proof; the answer is said
// next to the button.  Rerun after an in-place navigation through
// window.atomicdbProofUpload (explore-nav.js apply()).
window.atomicdbProofUpload = function () {
  const box = document.getElementById('proofup');
  if (!box || box.dataset.ready) { return; }
  box.dataset.ready = '1';
  const file = document.getElementById('prooffile');
  const send = document.getElementById('proofsend');
  const note = document.getElementById('proofnote');
  const gen = window.__av2Gen;
  const MAX = Number(box.dataset.max);
  let sending = false;
  function say(text) {
    note.textContent = text || '';
    note.hidden = !text;
  }
  function refresh() {
    const f = file.files[0];
    const big = !!f && f.size > MAX;
    send.disabled = sending || !f || big;
    return big;
  }
  file.addEventListener('change', function () {
    say(refresh() ? 'The file is too large: at most ' + (MAX >> 20) + ' MB' : '');
  });
  send.addEventListener('click', function () {
    if (sending || send.disabled) { return; }
    sending = true;
    refresh();
    say('Checking the proof. This can take up to 5 minutes...');
    const field = document.querySelector('[name=csrfmiddlewaretoken]');
    const body = new FormData();
    body.append('fen', box.dataset.fen);
    body.append('proof', file.files[0]);
    const over = function (text) {
      sending = false;
      refresh();
      say(text);
    };
    fetch('/atomicdb/api/proof', {
      method: 'POST',
      credentials: 'same-origin',
      headers: {'X-CSRFToken': field ? field.value : ''},
      body: body})
      .then(r => r.json().catch(() => null).then(d => ({code: r.status, data: d})))
      .then(function (reply) {
        const d = reply.data;
        if (d && d.status === 'accepted') {
          if (d.outcome === 'unchanged') {
            over('The proof is correct, but it changes nothing: this position '
                 + 'already has a result that is as good');
            return;
          }
          over('Proof accepted'
               + (d.bound ? ': mate in at most ' + d.bound + ' moves' : ''));
          // Show the closed position, unless the visitor has moved on.
          if (window.__av2Gen === gen) { setTimeout(() => {
            if (window.__av2Gen === gen) { location.reload(); }
          }, 1500); }
          return;
        }
        if (d && d.status === 'checking') {
          over('This is a big proof, the check goes on without you. '
               + 'Look at this position again in half an hour');
          return;
        }
        if (d && d.status === 'rejected') {
          over('Proof rejected: ' + d.reason);
        } else if (reply.code === 403) {
          over('Your session has ended, reload the page');
        } else {
          over((d && (d.reason || d.error)) || 'Server error, try again');
        }
      })
      .catch(() => over('Network error, try again'));
  });
  refresh();
};
window.atomicdbProofUpload();
