/* "Stop after this search" next to the visitor's own workers, one by one or a
   whole computer at once (worker-stop/). */
(function () {
  const rows = [...document.querySelectorAll('tr[data-machine]')];
  const DOOR = '/atomicdb/worker-stop/';
  const token = () => (document.cookie.match(/(?:^|; )csrftoken=([^;]+)/) || [])[1] || '';
  let me = null, mine = [], stopping = new Set();
  function read(r) {
    if (!r.ok) { throw new Error(r.status); }
    return r.json().then(d => { me = d.account; stopping = new Set(d.stopping); });
  }
  // One button for these workers; `box` is its place on the page.
  function button(box, names, stop, go) {
    const on = names.every(n => stopping.has(n));
    const b = document.createElement('button');
    b.type = 'button';
    b.className = 'reqbtn';
    b.textContent = on ? go : stop;
    b.addEventListener('click', function () {
      b.disabled = true;
      fetch(DOOR, {method: 'POST', credentials: 'same-origin', headers: {'X-CSRFToken': token()},
        body: new URLSearchParams({machine: names.join('\n'), action: on ? 'go' : 'stop'})})
        .then(read).then(draw).catch(function () { draw(); box.append(' Did not work, try again'); });
    });
    const word = document.createElement('span');
    word.className = 'dim';
    word.textContent = on ? 'Stopping ' : '';
    box.replaceChildren(word, b);
  }
  function place(parent, first) {
    let box = parent.querySelector(':scope > .worker-stop');
    if (!box) {
      box = document.createElement('div');
      box.className = 'worker-stop';
      if (first) { parent.prepend(box); } else { parent.append(box); }
    }
    return box;
  }
  function draw() {
    const tables = new Map();
    mine.forEach(function (r) {
      const t = r.closest('table');
      tables.set(t, (tables.get(t) || []).concat(r.dataset.machine));
      button(place(r.lastElementChild), [r.dataset.machine], 'Stop after this search', 'Keep running');
    });
    tables.forEach(function (names, t) {
      if (names.length > 1) {
        button(place(t.parentElement, true), names, 'Stop all ' + names.length + ' after their searches', 'Keep all running');
      }
    });
  }
  if (!rows.length) { return; }
  fetch(DOOR, {credentials: 'same-origin'}).then(read).then(function () {
    mine = rows.filter(r => r.dataset.owner === me);
    draw();
  }).catch(() => {});
}());
