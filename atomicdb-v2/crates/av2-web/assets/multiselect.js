// v1 explore.html "multi-select" script (tick several moves, request them
// all with one click: POST /atomicdb/request-moves/<key>/), moved verbatim
// into a deferred file.  What v1 printed into the script now rides on the
// bar: data-cap (MULTI_REQUEST_CAP), data-fen and data-key; the depth
// choice is read when the page carries it (v1 `{% if bar_rungs %}`).
// Rerun after an in-place navigation through window.atomicdbMultiSelect
// (explore-nav.js apply() calls it on every new position: the new bar comes
// hidden and unbound, so without it the bar never shows).
window.atomicdbMultiSelect = function () {
  const EVERY_WAIT_MS = 500;
  const EVERY_LOOK_MS = 3000;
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
      box.setAttribute('aria-label', 'Select ' + chip.dataset.move);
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
    // The browser keeps a choice of up to 128M for the next positions: the
    // default can be 512M for a move searched before, and a small choice
    // guards against that (cz_eclipsia, 1-Jan-2027).  A deeper one counts for
    // this position only: while it was kept too, one 2B picked long ago went
    // out with every later click, for up to 64 moves (jean_heibig,
    // 31-Dec-2026).
    const PICK_KEY = 'atomicdb-msdepth';
    const KEPT_MOST = 128000000;
    pick.value = '';
    try {
      const kept = localStorage.getItem(PICK_KEY) || '';
      if (Number(kept) <= KEPT_MOST
          && Array.from(pick.options).some(o => o.value === kept)) {
        pick.value = kept;
      }
    } catch (_e) { /* not kept */ }
    pick.addEventListener('change', function () {
      if (Number(pick.value) <= KEPT_MOST) {
        try { localStorage.setItem(PICK_KEY, pick.value); } catch (_e) { /* not kept */ }
      }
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
    if (down) { down.disabled = button.disabled; }
    note.textContent = text;
    note.hidden = !text;
    // Stuck to the bottom of the screen while it has something to send
    // or something to say.
    const live = n > 0 || !done.hidden;
    // Always in the row, so the buttons beside it never move; it is
    // only greyed out with nothing to clear (cz_eclipsia, 3-Nov-2026).
    clear.disabled = !live;
    bar.classList.toggle('live', live);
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
    // Skipped by a chosen depth (a search that ran already reached it), or
    // shown here as unanalysed and searched since the page was loaded.
    if (n('already-analyzed')) {
      parts.push(n('already-analyzed') + ' already searched'
                 + (pickedRung() ? ' that deep' : ''));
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
  function inFlight(moves) {
    return moves.filter(m => IN_FLIGHT.includes(m.status)).map(m => m.uci);
  }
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
      const waiting = inFlight(moves);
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
  // One request-moves call; `label` is the button that shows the retries.
  function send(at, body, attempt, label, end) {
    fetch('/atomicdb/request-moves/' + at + '/', {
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
          label.textContent = 'Server busy, retrying...';
          setTimeout(() => send(at, body, attempt + 1, label, end),
                     Math.max(reply.wait * 1000,
                              Math.min(1000 + attempt * 1000, 5000)));
          return;
        }
        end(d, false);
      })
      .catch(() => end(null, true));
  }
  // Settings > "After my searches": verify the line of each (as the single
  // request does, islands/request.rs).
  function thenVerify() {
    try { return localStorage.getItem('atomicdb-then-verify') === '1'; } catch (_e) { return false; }
  }
  button.addEventListener('click', function () {
    const picked = ticked();
    const moves = picked.map(box => box.dataset.ms);
    if (!moves.length || sending) { return; }
    const body = {moves: moves.join(','),
                  // Shown without a search: a first search or nothing, also
                  // when one has landed since the page was loaded.
                  new: picked.filter(box => box.hasAttribute('data-unanalysed'))
                             .map(box => box.dataset.ms).join(','),
                  route: new URLSearchParams(location.search)
                           .get('play') || ''};
    const rung = pickedRung();
    if (rung) { body.budget = rung.nodes; }
    if (solved) { body.solved = '1'; }
    if (thenVerify()) { body.then_verify = '1'; }
    sending = true;
    button.textContent = 'Requesting...';
    say('');
    refresh();
    send(key, new URLSearchParams(body).toString(), 0, button, finish);
  });
  // The big button under the board (vote of 30-Dec-2026): the page says which
  // moves and how deep (`main_pick`).  It leaves the ticks alone.
  const main = document.getElementById('msmain');
  if (main) {
    const label = main.textContent;
    const beside = document.getElementById('msmainnote');
    main.addEventListener('click', function () {
      const moves = main.dataset.moves;
      if (!moves || sending || main.disabled) { return; }
      const body = {moves: moves,
                    route: new URLSearchParams(location.search).get('play') || ''};
      // A first search or nothing; or up to this size, and nothing for a move
      // that reached it since the page was loaded.
      if (main.dataset.nodes === '0') { body.new = moves; } else { body.budget = main.dataset.nodes; }
      if (thenVerify()) { body.then_verify = '1'; }
      const tell = function (text, went) {
        beside.textContent = text;
        beside.hidden = false;
        beside.classList.toggle('went', went);
      };
      sending = true;
      main.disabled = true;
      main.textContent = 'Requesting...';
      beside.hidden = true;
      refresh();
      send(key, new URLSearchParams(body).toString(), 0, main, function (d, offline) {
        sending = false;
        main.textContent = label;
        const ok = d && (d.status === 'done' || d.status === 'partial');
        main.disabled = false;
        refresh();
        if (ok) {
          const counts = d.counts || {};
          tell(receipt(counts), true);
          const waiting = inFlight(d.moves || []);
          if (waiting.length) {
            watch(waiting);
            // What the page itself says from now on.
            if (!counts['queue-full']) {
              main.textContent = 'In the queue';
              main.disabled = true;
            }
          }
          return;
        }
        const why = d ? REFUSED[d.status] || 'Something went wrong'
          : offline ? 'Network error, try again' : 'Server error, try again';
        tell(why, false);
        if (d && ['already-solved', 'unknown-position'].includes(d.status)
            && window.atomicdbReloadStale) {
          window.atomicdbReloadStale(text => tell(text, false));
        }
      });
    });
  }
  // "Replies down the line" (seaside_cliff, 24-Dec-2026): from each ticked
  // move down the line its eval comes from, the Black replies no engine has
  // searched.  The first click counts them, the second one requests them.
  const down = document.getElementById('msline');
  const DOWN = down ? down.textContent : '';
  let found = null;   // what the first click counted
  function forget() {
    if (found && down && !sending) { found = null; down.textContent = DOWN; }
  }
  function many(n, one, some) { return n + ' ' + (n === 1 ? one : some); }
  function askDown(list, at, counts) {
    const stop = function (text) {
      sending = false;
      found = null;
      down.textContent = DOWN;
      say(text);
      refresh();
    };
    if (at === list.length) { stop(receipt(counts)); return; }
    down.textContent = 'Requesting ' + (at + 1) + ' of ' + list.length + '...';
    const asked = list[at].moves.join(',');
    const body = {moves: asked, new: asked, route: list[at].route};
    const rung = pickedRung();
    if (rung) { body.budget = rung.nodes; }
    send(list[at].key, new URLSearchParams(body).toString(), 0, down,
         function (d, offline) {
      if (d && (d.status === 'done' || d.status === 'partial')) {
        Object.keys(d.counts || {}).forEach(name => {
          counts[name] = (counts[name] || 0) + (Number(d.counts[name]) || 0);
        });
        if (d.status === 'partial') { stop(receipt(counts)); return; }
      } else if (!d || !['already-solved', 'unknown-position', 'no-moves']
                          .includes(d.status)) {
        // What went through before stays queued, so it is said too.
        const why = d ? REFUSED[d.status] || 'Something went wrong'
          : offline ? 'Network error, try again' : 'Server error, try again';
        stop(at ? receipt(counts) + ' · then stopped: ' + why : why);
        return;
      }
      askDown(list, at + 1, counts);
    });
  }
  if (down) {
    down.addEventListener('click', function () {
      const moves = ticked().map(box => box.dataset.ms);
      if (!moves.length || moves.length > CAP || sending) { return; }
      sending = true;
      say('');
      if (found) {
        refresh();
        askDown(found, 0, {});
        return;
      }
      down.textContent = 'Looking...';
      refresh();
      const ask = new URLSearchParams({moves: moves.join(',')});
      const play = new URLSearchParams(location.search).get('play');
      if (play !== null) { ask.set('play', play); }
      const end = function (text) {
        sending = false;
        if (!found) { down.textContent = DOWN; }
        say(text);
        refresh();
      };
      fetch('/atomicdb/line-replies/' + key + '/?' + ask)
        .then(r => r.json().catch(() => null))
        .then(d => {
          if (!d || d.status !== 'ok') {
            end(d ? REFUSED[d.status] || 'Something went wrong'
                  : 'Server error, try again');
            return;
          }
          // The ticks changed while the server looked: this is not their count.
          if (ticked().map(box => box.dataset.ms).join() !== moves.join()) {
            end('');
            return;
          }
          const queued = d.waiting ? ' · ' + d.waiting
            + ' already in the queue' : '';
          if (!d.replies) {
            end('No unanalysed Black replies on the way down' + queued);
            return;
          }
          const places = new Set(d.positions.map(p => p.key)).size;
          found = d.positions;
          down.textContent = 'Request ' + many(d.replies, 'reply', 'replies');
          end(many(d.replies, 'unanalysed Black reply',
                   'unanalysed Black replies') + ' in '
              + many(places, 'position', 'positions')
              + (d.more ? ', the most for one click' : '') + queued
              + ' · click again to request');
        })
        .catch(() => end('Network error, try again'));
    });
  }
  all.addEventListener('click', function () {
    boxes().forEach(box => { if (shown(box)) { box.checked = true; } });
    leftOut = 0;
    forget();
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
    forget();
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
      forget();
      refresh();
    });
  }
  // "Add all replies" (jean_heibig, 22-Dec-2026): every legal reply enters
  // the tree, nothing is requested.  The reload shows them as rows.
  const add = document.getElementById('msadd');
  if (add) {
    const label = add.textContent;
    const beside = document.getElementById('msaddnote');
    add.addEventListener('click', function () {
      if (sending || add.disabled) { return; }
      add.disabled = true;
      add.textContent = 'Adding...';
      if (beside) { beside.hidden = true; }
      const body = new URLSearchParams({search: '0', route:
        new URLSearchParams(location.search).get('play') || ''}).toString();
      const failed = function (text) {
        add.disabled = false;
        add.textContent = label;
        if (beside) { beside.textContent = text; beside.hidden = false; }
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
    forget();
    say('');
    refresh();
  });
  // A box ticked or unticked by hand makes the count of what the button
  // left out stale.
  table.addEventListener('change', function (event) {
    if (event.target.matches('input[data-ms]')) {
      leftOut = 0;
      forget();
      refresh();
    }
  });
  table.addEventListener('click', function (event) {
    // The whole chip cell toggles its box, so a thumb does not have to
    // hit the box itself.  Any click in the table may also be the fold's
    // button, which hides or shows ticked rows.
    const cell = event.target.closest('td');
    if (cell && cell.cellIndex === 0
        && !event.target.closest('label, a, button, input')) {
      const box = cell.querySelector('input[data-ms]');
      if (box) { box.checked = !box.checked; leftOut = 0; forget(); }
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
    // About six minutes, like the buttons at the top.
    asks = everyMove() ? 360000 / EVERY_LOOK_MS : 36;
    if (!looking) { looking = true; look(); }
  }
  function again() { setTimeout(look, everyMove() ? EVERY_LOOK_MS : 10000); }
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
          if (everyMove() && window.atomicdbRefresh) {
            // In place, and not under somebody's hands: the next look sees
            // the same change.
            if (ticked().length || sending || busy()) { again(); return; }
            baseline = now;
            window.atomicdbRefresh();
            again();
            return;
          }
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
  // Settings > "When I play a move" (jean_heibig, 31-Dec-2026): a
  // position opened from another one sends its moves that no engine has
  // searched, each with the size of a first search, and shows the evals as
  // they land.
  function busy() {
    const at = document.activeElement;
    return !!at && /^(INPUT|TEXTAREA|SELECT)$/.test(at.tagName);
  }
  function everyMove() {
    // It sends a lot of searches, so it is for those who may pick a depth:
    // people whose own machines searched something in the last days.
    if (!gen || solved || !pick) { return false; }
    try { return localStorage.getItem('atomicdb-every-move') === '1'; } catch (_e) { return false; }
  }
  function unsearched() {
    return boxes().filter(box => box.hasAttribute('data-unanalysed'))
                  .map(box => box.dataset.ms);
  }
  function askEvery(moves) {
    const part = moves.slice(0, CAP).join(',');
    const body = {moves: part, new: part,
                  route: new URLSearchParams(location.search).get('play') || ''};
    sending = true;
    refresh();
    send(key, new URLSearchParams(body).toString(), 0, button, function (d, offline) {
      const went = d && d.status === 'done';
      if (went && moves.length > CAP && window.__av2Gen === gen) {
        askEvery(moves.slice(CAP));
        return;
      }
      finish(d, offline);
    });
  }
  if (everyMove() && unsearched().length) {
    const asked = window.__av2Asked = window.__av2Asked || new Set();
    if (asked.has(key)) {
      watch(unsearched());
    } else {
      // A moment first: a line run through by key is not asked for, nor is
      // one that plays by itself.
      setTimeout(function () {
        const plays = document.querySelector('#playrow [aria-pressed="true"]');
        if (window.__av2Gen !== gen || sending || plays || !everyMove()) { return; }
        asked.add(key);
        askEvery(unsearched());
      }, EVERY_WAIT_MS);
    }
  }
};
// Ctrl+A or Cmd+A ticks every move the table shows (seaside_cliff,
// 24-Dec-2026).  With all of them ticked already, or no boxes on the page,
// the keys select the text of the page as usual.
document.addEventListener('keydown', function (event) {
  if (event.defaultPrevented || event.altKey || event.shiftKey
      || !(event.ctrlKey || event.metaKey)
      || (event.key !== 'a' && event.key !== 'A')) { return; }
  const target = event.target;
  const typing = target && (target.isContentEditable
    || /^(TEXTAREA|SELECT)$/.test(target.tagName)
    || (target.tagName === 'INPUT' && target.type !== 'checkbox'));
  const bar = document.getElementById('msbar');
  if (typing || !bar || bar.style.display === 'none') { return; }
  const left = Array.from(bar.parentNode.querySelectorAll('input[data-ms]'))
    .some(box => !box.checked && box.closest('tr').style.display !== 'none');
  if (!left) { return; }
  event.preventDefault();
  document.getElementById('msall').click();
});
window.atomicdbMultiSelect();
