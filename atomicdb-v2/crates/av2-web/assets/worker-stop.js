/* "Stop after this search" next to the visitor's own workers (worker-stop/). */
(function () {
  const rows = [...document.querySelectorAll('tr[data-machine]')];
  const DOOR = '/atomicdb/worker-stop/';
  const token = () => (document.cookie.match(/(?:^|; )csrftoken=([^;]+)/) || [])[1] || '';
  let me = null, stopping = new Set();
  function read(r) {
    if (!r.ok) { throw new Error(r.status); }
    return r.json().then(d => { me = d.account; stopping = new Set(d.stopping); });
  }
  function draw(row) {
    let box = row.querySelector('.worker-stop');
    if (!box) {
      box = document.createElement('div');
      box.className = 'worker-stop';
      row.lastElementChild.append(box);
    }
    const on = stopping.has(row.dataset.machine);
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'reqbtn';
    b.textContent = on ? 'Keep running' : 'Stop after this search';
    b.addEventListener('click', function () {
      b.disabled = true;
      fetch(DOOR, {method: 'POST', credentials: 'same-origin', headers: {'X-CSRFToken': token()},
        body: new URLSearchParams({machine: row.dataset.machine, action: on ? 'go' : 'stop'})})
        .then(read).then(() => draw(row)).catch(function () {
          draw(row);
          box.append(' Did not work, try again');
        });
    });
    const word = document.createElement('span');
    word.className = 'dim';
    word.textContent = on ? 'Stopping ' : '';
    box.replaceChildren(word, b);
  }
  if (!rows.length) { return; }
  fetch(DOOR, {credentials: 'same-origin'}).then(read).then(function () {
    rows.filter(r => r.dataset.owner === me).forEach(draw);
  }).catch(() => {});
}());
