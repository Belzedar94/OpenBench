// v1 explore.html "multi-select" script (tick several moves, request them
// all with one click: POST /atomicdb/request-moves/<key>/), moved verbatim
// into a deferred file.  What v1 printed into the script now rides on the
// bar: data-cap (MULTI_REQUEST_CAP), data-fen and data-key; the depth
// choice is read when the page carries it (v1 `{% if bar_rungs %}`).
// Rerun after an in-place navigation through window.atomicdbMultiSelect
// (explore-nav.js apply() calls it on every new position: the new bar comes
// hidden and unbound, so without it the bar never shows).
window.atomicdbMultiSelect = function () {
  const bar = document.getElementById('msbar');
  if (!bar || bar.dataset.ready) { return; }
  // A solved position has the boxes only with "Tick moves: Always" in the
  // settings (seaside_cliff, 23-Dec-2026).
  const solved = bar.dataset.solved === '1';
  if (solved && document.documentElement.dataset.ticks !== 'always') {
    return;
  }
  bar.dataset.ready = '1';
  const table = bar.parentNode.querySelector('table');
  if (!table) { return; }
  if (solved) {
    table.querySelectorAll('[data-tick]').forEach(chip => {
      const label = document.createElement('label');
      const box = document.createElement('input');
      label.className = 'ms-pick';
      box.type = 'checkbox';
      box.className = chip.className.replace('chip', 'ms-box');
      box.autocomplete = 'off';
      box.dataset.ms = chip.dataset.tick;
      box.setAttribute('aria-label', 'Select ' + chip.dataset.san);
      if (chip.hasAttribute('data-new')) {
        box.setAttribute('data-unanalysed', '');
      }
      chip.classList.add('ms-host');
      label.appendChild(box);
      chip.appendChild(label);
    });
    const head = table.querySelector('th');
    if (head) {
      head.style.minWidth = '3rem';
      head.style.boxSizing = 'content-box';
    }
  }
  function boxes() {
    return Array.from(table.querySelectorAll('input[data-ms]'));
  }
  if (!boxes().length) { return; }   // nothing on this page to tick
  const button = document.getElementById('msreq');
  const all = document.getElementById('msall');
  const unanalysed = document.getElementById('msnew');
  const unconfirmed = document.getElementById('msunconf');
  const clear = document.getElementById('msclear');
  const note = document.getElementById('msnote');
  const done = document.getElementById('msdone');
  const CAP = Number(bar.dataset.cap) || 64;
  const fen = bar.dataset.fen || '';
  const key = bar.dataset.key || '';
  const gen = window.__av2Gen;
  let sending = false;
  // Unanalysed moves "Select unanalysed" could not tick for the cap; said
  // in the note until the selection changes some other way.
  let leftOut = 0;
  const pick = document.getElementById('msdepth');
  // The bar's own depth choice, sent with every ticked move.  It reads no
  // slider: the slider prices this position, the bar its moves.
  function pickedRung() {
    if (!pick) { return null; }
    const nodes = Number(pick.value);
    // The first option is each move's own next rung: nothing to send.
    if (!nodes) { return null; }
    return {nodes: String(nodes),
            label: pick.options[pick.selectedIndex].textContent};
  }
  if (pick) {
    // The choice is remembered in this browser: most people want the same
    // depth page after page (cz_eclipsia, 3-Nov).  A remembered rung the
    // page does not offer is ignored.
    const PICK_KEY = 'atomicdb-msdepth';
    try {
      const kept = localStorage.getItem(PICK_KEY);
      if (kept && Array.from(pick.options).some(o => o.value === kept)) {
        pick.value = kept;
      }
    } catch (e) {}
    pick.addEventListener('change', function () {
      try { localStorage.setItem(PICK_KEY, pick.value); } catch (e) {}
      refresh();
    });
  }
  function shown(box) {
    const row = box.closest('tr');
    return !row || row.style.display !== 'none';
  }
  function ticked() {
    return boxes().filter(box => box.checked);
  }
  function say(text) {
    done.textContent = text || '';
    done.hidden = !text;
  }
  function csrf() {
    const field = document.querySelector('[name=csrfmiddlewaretoken]');
    return field ? field.value : '';
  }
  function refresh() {
    const picked = ticked();
    const n = picked.length;
    const folded = picked.filter(box => !shown(box)).length;
    const rung = pickedRung();
    let text = '';
    let refused = false;
    // Nothing ticked, nothing said: the boxes explain themselves.
    if (!n) {
      text = '';
    } else if (n > CAP) {
      text = 'At most ' + CAP + ' moves per click';
      refused = true;
    } else {
      const parts = [];
      // A chosen depth is a target: what is searched that deep is skipped.
      if (rung) {
        parts.push(rung.label + ' nodes is a target: moves already '
                   + 'searched that deep are skipped');
      }
      if (folded) {
        parts.push(folded === 1 ? '1 ticked move is folded away'
                   : folded + ' ticked moves are folded away');
      }
      if (leftOut) {
        parts.push(leftOut + ' more unanalysed '
                   + (leftOut === 1 ? 'move' : 'moves')
                   + ' left unticked, at most ' + CAP + ' per click');
      }
      text = parts.join(' · ');
    }
    if (!sending) { button.textContent = 'Request ' + n + ' selected'; }
    button.disabled = sending || refused || !n;
    note.textContent = text;
    note.hidden = !text;
    // Stuck to the bottom of the screen while it has something to send
    // or something to say.
    const live = n > 0 || !done.hidden;
    // Always in the row, so the buttons beside it never move; it is
    // only greyed out with nothing to clear (cz_eclipsia, 3-Nov-2026).
    clear.disabled = !live;
    bar.style.position = live ? 'sticky' : '';
    bar.style.borderTop = live ? '1px solid var(--border)' : '';
  }
  function receipt(counts) {
    const n = name => Number(counts[name]) || 0;
    const parts = [];
    if (n('queued')) { parts.push('Queued ' + n('queued')); }
    // Your own waiting requests, asked for again, go to the front of
    // your queue (bmanbj, 1-Dec-2026).
    if (n('moved-to-front')) {
      parts.push(n('moved-to-front') + ' moved to the front of your queue');
    }
    const waiting = n('already-queued') + n('already-requested');
    if (waiting) { parts.push(waiting + ' already in the queue'); }
    // Skipped by a chosen depth: a search that ran already reached it.
    if (n('already-analyzed')) {
      parts.push(n('already-analyzed') + ' already searched that deep');
    }
    if (n('already-solved')) {
      parts.push(n('already-solved') + ' already solved');
    }
    // A move searched to the top of the ladder buys nothing from here;
    // from its own page the next click buys the searches below it.
    if (n('ladder-spent')) {
      parts.push(n('ladder-spent')
                 + ' at full depth, open a move to search below it');
    }
    if (n('blocked')) { parts.push(n('blocked') + ' skipped, repetition'); }
    if (n('illegal')) { parts.push(n('illegal') + ' not legal here'); }
    if (n('queue-full')) {
      parts.push(n('queue-full') + ' left out, your queue is full');
    }
    return parts.join(' · ') || 'Nothing was requested';
  }
  const REFUSED = {
    'login-required': 'Your session has ended, reload the page',
    'already-solved': 'This position is already solved',
    'unknown-position': 'This position is gone, reload the page',
    'bad-budget': 'That depth is gone, reload the page',
    'no-moves': 'None of those moves can be requested here',
    'too-many': 'At most ' + CAP + ' moves per click',
    'queue-full-account': 'You have too many requests waiting',
    'busy': 'Server busy, try again',
  };
  const IN_FLIGHT = ['queued', 'already-queued', 'moved-to-front',
                     'already-requested'];
  function finish(d, offline) {
    sending = false;
    leftOut = 0;   // the next click of the button counts afresh
    if (d && (d.status === 'done' || d.status === 'partial')) {
      const moves = d.moves || [];
      const handled = new Set(moves.filter(m => m.status !== 'queue-full')
                                   .map(m => m.uci));
      boxes().forEach(box => {
        if (handled.has(box.dataset.ms)) { box.checked = false; }
      });
      say(receipt(d.counts || {}));
      const waiting = moves.filter(m => IN_FLIGHT.includes(m.status))
                           .map(m => m.uci);
      if (waiting.length) { watch(waiting); }
    } else if (d) {
      say(REFUSED[d.status] || 'Something went wrong');
      if (['already-solved', 'unknown-position', 'bad-budget']
            .includes(d.status) && window.atomicdbReloadStale
          && window.atomicdbReloadStale(say)) {
        return;
      }
    } else {
      say(offline ? 'Network error, try again'
                  : 'Server error, try again');
    }
    refresh();
  }
  function post(body, attempt) {
    fetch('/atomicdb/request-moves/' + key + '/', {
      method: 'POST',
      headers: {'Content-Type': 'application/x-www-form-urlencoded',
                'X-CSRFToken': csrf()},
      body: body})
      .then(r => r.json().catch(() => null).then(d => ({
        code: r.status, data: d,
        wait: Number(r.headers.get('Retry-After')) || 2})))
      .then(reply => {
        const d = reply.data;
        // Every move is its own commit, so sending the same click again
        // only finds the moves that went through already queued.
        if (reply.code === 503 && d && d.status === 'busy'
            && attempt < 9) {
          button.textContent = 'Server busy, retrying...';
          setTimeout(() => post(body, attempt + 1),
                     Math.max(reply.wait * 1000,
                              Math.min(1000 + attempt * 1000, 5000)));
          return;
        }
        finish(d, false);
      })
      .catch(() => finish(null, true));
  }
  button.addEventListener('click', function () {
    const moves = ticked().map(box => box.dataset.ms);
    if (!moves.length || sending) { return; }
    const body = {moves: moves.join(','),
                  route: new URLSearchParams(location.search)
                           .get('play') || ''};
    const rung = pickedRung();
    if (rung) { body.budget = rung.nodes; }
    if (solved) { body.solved = '1'; }
    sending = true;
    button.textContent = 'Requesting...';
    say('');
    refresh();
    post(new URLSearchParams(body).toString(), 0);
  });
  all.addEventListener('click', function () {
    boxes().forEach(box => { if (shown(box)) { box.checked = true; } });
    leftOut = 0;
    refresh();
  });
  // The unanalysed moves, folded or not, in table order and up to the
  // cap, counting what is ticked already.  With none on the page the
  // button stays hidden.
  function unanalysedBoxes() {
    return boxes().filter(box => box.hasAttribute('data-unanalysed'));
  }
  if (unanalysedBoxes().length) { unanalysed.style.display = ''; }
  unanalysed.addEventListener('click', function () {
    const waiting = unanalysedBoxes().filter(box => !box.checked);
    const room = Math.max(0, CAP - ticked().length);
    waiting.slice(0, room).forEach(box => { box.checked = true; });
    leftOut = Math.max(0, waiting.length - room);
    refresh();
  });
  // The moves with an unconfirmed mate or win (cz_eclipsia, 16-Nov-2026):
  // a new search of each, on any worker, is what can confirm the line.
  // Same cap and count as the button above; hidden when there are none.
  function unconfirmedBoxes() {
    return boxes().filter(box => {
      const row = box.closest('tr');
      return row && row.querySelector('.claim-mark');
    });
  }
  if (unconfirmed && unconfirmedBoxes().length) {
    unconfirmed.style.display = '';
    unconfirmed.addEventListener('click', function () {
      const waiting = unconfirmedBoxes().filter(box => !box.checked);
      const room = Math.max(0, CAP - ticked().length);
      waiting.slice(0, room).forEach(box => { box.checked = true; });
      leftOut = Math.max(0, waiting.length - room);
      refresh();
    });
  }
  // "Add all replies" (jean_heibig, 22-Dec-2026): every legal reply enters
  // the tree, nothing is requested.  The reload shows them as rows.
  const add = document.getElementById('msadd');
  if (add) {
    const label = add.textContent;
    add.addEventListener('click', function () {
      if (sending || add.disabled) { return; }
      add.disabled = true;
      add.textContent = 'Adding...';
      const body = new URLSearchParams({search: '0', route:
        new URLSearchParams(location.search).get('play') || ''}).toString();
      const failed = function (text) {
        add.disabled = false;
        add.textContent = label;
        say(text);
        refresh();
      };
      fetch('/atomicdb/request-moves/' + key + '/', {
        method: 'POST',
        headers: {'Content-Type': 'application/x-www-form-urlencoded',
                  'X-CSRFToken': csrf()},
        body: body})
        .then(r => r.json().catch(() => null))
        .then(d => {
          if (d && d.status === 'done') { location.reload(); return; }
          failed(d ? REFUSED[d.status] || 'Something went wrong'
                   : 'Server error, try again');
        })
        .catch(() => failed('Network error, try again'));
    });
  }
  clear.addEventListener('click', function () {
    boxes().forEach(box => { box.checked = false; });
    leftOut = 0;
    say('');
    refresh();
  });
  // A box ticked or unticked by hand makes the count of what the button
  // left out stale.
  table.addEventListener('change', function (event) {
    if (event.target.matches('input[data-ms]')) { leftOut = 0; refresh(); }
  });
  table.addEventListener('click', function (event) {
    // The whole chip cell toggles its box, so a thumb does not have to
    // hit the box itself.  Any click in the table may also be the fold's
    // button, which hides or shows ticked rows.
    const cell = event.target.closest('td');
    if (cell && cell.cellIndex === 0
        && !event.target.closest('label, a, button, input')) {
      const box = cell.querySelector('input[data-ms]');
      if (box) { box.checked = !box.checked; leftOut = 0; }
    }
    refresh();
  });
  // Reload when analysis lands on a move this bar requested.
  const watched = new Set();
  let baseline = null;
  let asks = 0;
  let looking = false;
  function digest(d) {
    const rows = {};
    d.moves.forEach(m => { rows[m.uci] = m; });
    return Array.from(watched).sort().map(uci => {
      const m = rows[uci] || {};
      return [uci, m.visits, m.score, m.mate, m.status,
              m.backed_plies].join('/');
    }).join(';');
  }
  function watch(moves) {
    moves.forEach(uci => watched.add(uci));
    baseline = null;   // more moves, a new baseline
    asks = 36;         // about six minutes, like the buttons at the top
    if (!looking) { looking = true; look(); }
  }
  function again() { setTimeout(look, 10000); }
  function look() {
    // v2: an in-place navigation left this position; stop asking.
    if (window.__av2Gen !== gen) { looking = false; return; }
    if (document.hidden) { again(); return; }   // a hidden tab asks nothing
    if (asks <= 0) {
      looking = false;
      if (!done.hidden) {
        say(done.textContent + ' · still waiting, check back in a while');
      }
      return;
    }
    asks -= 1;
    fetch('/atomicdb/api/query?fen=' + encodeURIComponent(fen))
      .then(r => r.json())
      .then(d => {
        if (!d || !Array.isArray(d.moves)) { again(); return; }
        const now = digest(d);
        if (baseline === null) {
          baseline = now;
        } else if (now !== baseline) {
          say('Analysis arrived, reloading...');
          location.reload();
          return;
        }
        again();
      })
      .catch(again);
  }
  refresh();
  bar.style.display = '';
};
window.atomicdbMultiSelect();
