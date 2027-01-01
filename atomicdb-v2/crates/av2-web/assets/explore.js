// v1 explore.html scripts that need no server data, moved verbatim into one
// deferred file (atomicdb/templates/atomicdb/explore.html, lines noted per block).
// The request row, the live line and the board are WASM islands in v2.
//
// v2: the explorer re-renders in place when a move is clicked (explore-nav.js),
// so the per-page blocks run from atomicdbExploreInit(), once per position;
// the keyboard block binds once.  Changes from v1 are marked "v2:".
window.atomicdbExploreInit = function () {

// ---- explore.html 136-165: tabs of the proposal panels
(function () {
  // v2: a deferred file, not an inline script inside the row.
  const row = document.querySelector('.pos-tools');
  if (!row) { return; }
  const panels = Array.from(row.querySelectorAll(':scope > details.suggest-name'));
  if (!panels.length) { return; }
  const buttons = panels.map(function (panel) {
    const summary = panel.querySelector(':scope > summary');
    const button = document.createElement('button');
    button.type = 'button';
    button.className = 'pos-tab';
    button.textContent = summary.textContent;
    button.title = summary.title;
    panel.classList.add('tabbed');
    panel.before(button);
    return button;
  });
  function show(index) {
    panels.forEach(function (panel, i) {
      const on = i === index;
      panel.open = on;
      buttons[i].setAttribute('aria-pressed', on ? 'true' : 'false');
    });
  }
  buttons.forEach(function (button, i) {
    button.addEventListener('click', function () {
      show(panels[i].open ? -1 : i);
    });
  });
  // A panel the server opened (a refused name) keeps its tab pressed.
  show(panels.findIndex(function (panel) { return panel.open; }));
}());

// ---- v2: the length of a description while it is written
(function () {
  const box = document.querySelector('.pos-tools textarea[name="text"]');
  const count = box && box.form.querySelector('[data-count]');
  if (!count) { return; }
  const paint = function () { count.textContent = box.value.length + ' / ' + box.maxLength; };
  box.addEventListener('input', paint);
  paint();
}());

// ---- explore.html 312-331: stale-page reload helper
    // A click refused because the page is out of date (the position was
    // searched, solved or changed since it loaded) reloads the page by
    // itself (cz_eclipsia, 16-Nov-2026).  At most once a minute per page, so
    // a refusal that a reload does not cure cannot loop.
    window.atomicdbReloadStale = function (say) {
      try {
        const k = 'atomicdb-stale-reload:' + location.pathname;
        const last = Number(sessionStorage.getItem(k)) || 0;
        if (Date.now() - last < 60000) { return false; }
        sessionStorage.setItem(k, String(Date.now()));
      } catch (e) { return false; }
      if (say) { say('Page out of date, reloading...'); }
      setTimeout(function () { location.reload(); }, 900);
      return true;
    };

// ---- explore.html 860-998: play a line
    (function () {
      const node = document.getElementById('atomicdb-playline');
      const row = document.getElementById('playrow');
      if (!node || !row) { return; }
      const data = JSON.parse(node.textContent);
      const STORE = 'atomicdb-autoplay';
      const PLAY_MAX_PLIES = 40;
      const PLAY_MARGIN_CP = 30;
      const PLAY_STEP_MS = 900;
      const buttons = {best: document.getElementById('play-best'),
                       random: document.getElementById('play-random')};
      const labels = {best: buttons.best.textContent,
                      random: buttons.random.textContent};
      const note = document.getElementById('playnote');
      let timer = null;
      function load() {
        try { return JSON.parse(sessionStorage.getItem(STORE) || 'null'); }
        catch (e) { return null; }
      }
      function save(state) {
        try {
          if (state) { sessionStorage.setItem(STORE, JSON.stringify(state)); }
          else { sessionStorage.removeItem(STORE); }
          return true;
        } catch (e) { return false; }
      }
      function say(text) {
        note.textContent = text || '';
        note.hidden = !text;
      }
      function lineName(mode) {
        return mode === 'random' ? 'random line' : 'best line';
      }
      function plies(n) { return n + (n === 1 ? ' ply' : ' plies'); }
      // Why nothing can be played from here, or '' when something can.
      function blocked() {
        if (!data.open) { return 'this position is closed'; }
        if (data.repeats) { return 'the best move here goes back to a position on your line'; }
        if (!data.rows.length) { return 'no stored moves here'; }
        if (!data.rows.some(r => r.uci === data.best)) {
          return 'the best move here is not a stored move to follow';
        }
        return '';
      }
      // The next row: the arrow's move, or for the random line any row with
      // a value within the margin of it, the arrow's move included.
      function pick(mode) {
        const best = data.rows.find(r => r.uci === data.best);
        if (!best || mode !== 'random' || best.score === null) { return best; }
        const pool = data.rows.filter(
          r => r.score !== null && r.score >= best.score - PLAY_MARGIN_CP);
        return pool[Math.floor(Math.random() * pool.length)] || best;
      }
      function idle(text) {
        clearTimeout(timer);
        timer = null;
        ['best', 'random'].forEach(mode => {
          buttons[mode].textContent = labels[mode];
          buttons[mode].disabled = false;
          buttons[mode].removeAttribute('aria-pressed');
        });
        say(text);
      }
      function playing(state) {
        ['best', 'random'].forEach(mode => {
          const on = mode === state.mode;
          buttons[mode].textContent = on ? 'Stop' : labels[mode];
          buttons[mode].disabled = !on;
          buttons[mode].setAttribute('aria-pressed', on ? 'true' : 'false');
        });
        say('Playing the ' + lineName(state.mode) + ': ' + plies(state.ply)
            + ' of at most ' + state.max);
      }
      function finish(state, reason) {
        save(null);
        idle(state.ply
          ? 'Played ' + plies(state.ply) + ' of the ' + lineName(state.mode)
            + '; stopped: ' + reason
          : 'Nothing to play: ' + reason);
      }
      function step() {
        timer = null;
        const state = load();
        // Stopped, or this page was reached some other way.
        if (!state || state.at !== data.key) { idle(''); return; }
        const reason = state.ply >= state.max
          ? 'reached the ' + state.max + '-ply limit' : blocked();
        if (reason) { finish(state, reason); return; }
        const next = pick(state.mode);
        state.at = next.key;
        state.ply += 1;
        if (!save(state)) { idle('Playing a line needs browser storage'); return; }
        // v2: through the in-place navigation when it is there.
        if (window.atomicdbNavigate) { window.atomicdbNavigate(next.url); } else { location.assign(next.url); }
      }
      function stop() {
        const state = load();
        if (!state || state.at !== data.key) { return false; }
        save(null);
        idle('Stopped after ' + plies(state.ply) + ' of the '
             + lineName(state.mode));
        return true;
      }
      function start(mode) {
        const state = {mode: mode, at: data.key, ply: 0, max: PLAY_MAX_PLIES};
        if (!save(state)) { idle('Playing a line needs browser storage'); return; }
        playing(state);
        step();
      }
      ['best', 'random'].forEach(mode => {
        buttons[mode].addEventListener('click', function () {
          if (!stop()) { start(mode); }
        });
      });
      // Esc and the history keys end a line in play (the keys script below).
      window.atomicdbStopLine = stop;
      function resume() {
        clearTimeout(timer);
        timer = null;
        const state = load();
        if (state && state.at === data.key) {
          playing(state);
          timer = setTimeout(step, PLAY_STEP_MS);
        } else {
          // A line that was heading somewhere else is over.
          if (state) { save(null); }
          idle('');
        }
      }
      // Back to a page restored from the back/forward cache: its old timer
      // must not walk on from a line that has moved past it.
      window.addEventListener('pageshow', function (event) {
        if (event.persisted) { resume(); }
      });
      window.addEventListener('pagehide', function () {
        clearTimeout(timer);
        timer = null;
      });
      // v2: a position left in place must not walk on.
      window.addEventListener('atomicdb-leave', function () { clearTimeout(timer); timer = null; }, {once: true});
      row.hidden = false;
      resume();
    }());
// ---- explore.html 1071-1114: FEN copy and lichess link
    (function () {
      // Copy the FEN as it stands in the box, edits included, and keep the
      // lichess link on the same FEN.
      var input = document.querySelector('.fenbox-here input[name="fen"]');
      var copy = document.getElementById('fen-copy');
      var lichess = document.getElementById('fen-lichess');
      var timer = null;
      // The icon turns into a tick when the FEN is on the clipboard; when it
      // is not, the FEN is left selected and the tooltip says what to press.
      function said(text) {
        var done = text === 'Copied';
        copy.classList.toggle('done', done);
        copy.title = text;
        copy.setAttribute('aria-label', text);
        clearTimeout(timer);
        timer = setTimeout(function () {
          copy.classList.remove('done');
          copy.title = 'Copy this FEN';
          copy.setAttribute('aria-label', 'Copy this FEN');
        }, 1500);
      }
      function fallback() {
        input.focus();
        input.select();
        try {
          said(document.execCommand('copy') ? 'Copied' : 'Press Ctrl+C');
        } catch (_error) {
          said('Press Ctrl+C');
        }
      }
      copy.addEventListener('click', function () {
        if (navigator.clipboard && window.isSecureContext) {
          navigator.clipboard.writeText(input.value.trim())
            .then(function () { said('Copied'); }, fallback);
        } else {
          fallback();
        }
      });
      input.addEventListener('input', function () {
        lichess.href = 'https://lichess.org/analysis/atomic/' +
          encodeURIComponent(input.value.trim().replace(/ /g, '_'))
            .replace(/%2F/g, '/');
      });
    }());

// ---- The end of the table (vote of 30-Dec-2026): the moves no engine has
// searched, and on an open position the solved ones that lose, each group
// under one line that opens it.  `data-tail` keeps them there when the table
// is sorted (shell.rs).
    (function () {
      const table = document.querySelector('.movecols table');
      const body = table && table.tBodies[0];
      if (!body) { return; }
      function fold(rows, least, tail, key, words) {
        if (rows.length < least) { return; }
        let open = false;
        try { open = localStorage.getItem(key) === '1'; } catch (e) {}
        const head = document.createElement('tr');
        const cell = document.createElement('td');
        const button = document.createElement('button');
        head.className = 'fold-row';
        head.dataset.ord = '-1';
        head.dataset.tail = tail;
        cell.colSpan = 7;
        button.type = 'button';
        words(button);
        cell.append(button);
        head.append(cell);
        rows.forEach(function (row) { row.dataset.tail = tail; });
        body.append(head, ...rows);
        function show(on) {
          open = on;
          rows.forEach(function (row) { row.style.display = on ? '' : 'none'; });
          button.setAttribute('aria-expanded', on ? 'true' : 'false');
        }
        button.addEventListener('click', function () {
          show(!open);
          try { localStorage.setItem(key, open ? '1' : '0'); } catch (e) {}
        });
        show(open);
      }
      const all = Array.from(body.rows);
      fold(all.filter(row => row.querySelector('span[data-fold]')), 6, '1', 'atomicdb.showUnexplored', function (button) {
        button.textContent = 'Not searched yet (' + all.filter(row => row.querySelector('span[data-fold]')).length + ')';
        // What the last search says of them, in the page's own units.
        const limit = document.querySelector('.eval-limit > .ev');
        if (limit) { button.append(' ', limit.cloneNode(true)); }
      });
      if (!table.dataset.open) { return; }
      const lost = all.filter(row => row.dataset.lost);
      fold(lost, 2, '2', 'atomicdb.showSolved', function (button) {
        const wins = document.createElement('span');
        wins.className = 'dim';
        wins.textContent = lost.length && lost[0].dataset.lost + ' wins';
        button.append(lost.length + ' solved ', wins);
      });
    })();

// ---- The line of moves under the board shows its end; what does not fit
// goes out on the left.
    (function () {
      const line = document.querySelector('.line-strip .linebox');
      if (!line) { return; }
      line.scrollLeft = line.scrollWidth;
      const paint = () => line.classList.toggle('more-left', line.scrollLeft > 2);
      line.addEventListener('scroll', paint, {passive: true});
      paint();
    }());

// ---- The FEN box opens under its button and stays as it was left.
    (function () {
      const button = document.getElementById('fen-open');
      if (!button) { return; }
      const root = document.documentElement;
      const paint = () => button.setAttribute('aria-expanded', root.dataset.fenbox ? 'true' : 'false');
      button.addEventListener('click', function () {
        if (root.dataset.fenbox) { delete root.dataset.fenbox; } else { root.dataset.fenbox = '1'; }
        try {
          if (root.dataset.fenbox) { localStorage.setItem('atomicdb-fenbox', '1'); } else { localStorage.removeItem('atomicdb-fenbox'); }
        } catch (e) {}
        paint();
        if (window.atomicdbFitColumn) { window.atomicdbFitColumn(); }
      });
      paint();
    }());
    if (window.atomicdbKeysHint) { window.atomicdbKeysHint(); }
    if (window.atomicdbFitColumn) { window.atomicdbFitColumn(); }
};


// ---- The column of the board stays on screen while the moves scroll, all of
// it when it fits (seaside_cliff, 28-Dec-2026); atomicdb.css does the rest.
    (function () {
      let col = null;
      const grown = window.ResizeObserver && new ResizeObserver(function () {
        if (col.classList.contains('whole')) { col.style.setProperty('--col-h', col.offsetHeight + 'px'); }
      });
      window.atomicdbFitColumn = function () {
        const now = document.querySelector('.cols > .board-col');
        if (!now || !grown) { return; }
        if (now !== col) {
          grown.disconnect();
          col = now;
          grown.observe(col);
        }
        col.classList.add('whole');
        if (col.offsetHeight + 20 > window.innerHeight) { col.classList.remove('whole'); }
      };
      window.addEventListener('resize', () => window.atomicdbFitColumn());
    }());

// ---- A click on a line of the table plays its move (vote of 30-Dec-2026);
// the first cell ticks it.  The menu beside the title closes on a click
// elsewhere and on Escape.
    document.addEventListener('click', function (event) {
      const at = event.target;
      if (!at.closest) { return; }
      document.querySelectorAll('.pos-more[open]').forEach(menu => { if (!menu.contains(at)) { menu.open = false; } });
      if (event.defaultPrevented || event.button !== 0 || at.closest('a, button, input, label, summary')) { return; }
      const cell = at.closest('.pos-page .movecols td');
      const move = cell && cell.cellIndex > 0 && cell.parentNode.querySelector('a > strong[data-uci]');
      if (move && !String(window.getSelection())) { move.parentNode.click(); }
    });
    document.addEventListener('keydown', function (event) {
      const menu = event.key === 'Escape' && document.querySelector('.pos-more[open]');
      if (menu) { menu.open = false; menu.querySelector('summary').focus(); }
    });

// ---- J and L: one move back, and the top move (seaside_cliff,
// 26-Dec-2026).  J counts moves, not the pages visited: however the reader
// got here, it is one ply less of the line above the board.  Quick presses
// add up: JJ goes straight two moves back, LL plays two top moves.
    (function () {
      // A move under the mouse draws a second arrow, beside the one of the
      // best move (Max, 28-Dec-2026; chessground_glue.js draws it).  L still
      // plays the best move.
      let spot = '';
      function hover(uci) {
        if ((window.__av2HoverMove || '') === uci) { return; }
        window.__av2HoverMove = uci;
        window.dispatchEvent(new CustomEvent('atomicdb-arrow-move'));
      }
      document.addEventListener('pointermove', function (e) {
        // A page that changes under a still mouse also sends this event.
        const now = e.screenX + ',' + e.screenY;
        if (e.pointerType !== 'mouse' || now === spot) { return; }
        spot = now;
        const row = e.target.closest && e.target.closest('.movecols tr');
        const cell = row && row.querySelector('strong[data-uci]');
        hover(cell ? cell.dataset.uci : '');
      }, {passive: true});
      window.addEventListener('atomicdb-leave', () => hover(''));
      // The arrow's move, as board.rs draws it: the table's choice when
      // shell.rs set one, else the server's best move.
      window.atomicdbTopMove = function () {
        const board = document.querySelector('[data-best-move]');
        const choices = [window.__av2ArrowMove, board ? board.getAttribute('data-best-move') : ''];
        for (const best of choices) {
          const cell = best && document.querySelector('a > strong[data-uci="' + best + '"]');
          if (cell) { return cell.parentNode.href; }
        }
        return '';
      };
      // The sign after the line under the board plays the same move as L.
      const forward = function () {
        const link = document.querySelector('.line-strip > a.line-go:last-child');
        const href = window.atomicdbTopMove();
        if (link && href) { link.href = href; }
      };
      window.addEventListener('atomicdb-arrow-move', forward);
      forward();
      // The position `n` moves back on the line above the board.
      function back(n) {
        const start = document.querySelector('[data-line-start]');
        const steps = document.querySelectorAll('.linebox a > [data-uci]');
        const to = Math.max(0, steps.length - n);
        if (!steps.length) { return ''; }
        return to ? steps[to - 1].parentNode.href : (start ? start.dataset.lineStart : '');
      }
      const keys = [];
      let moving = false;
      // `key`: 'j' (back) or 'l' (the top move), `times` in a row.
      window.atomicdbStep = async function (key, times) {
        for (let i = 0; i < (times || 1); i += 1) { keys.push(key); }
        if (moving) { return; }
        moving = true;
        try {
          while (keys.length) {
            let n = 0;
            while (keys[0] === 'j') { keys.shift(); n += 1; }
            if (!n) { keys.shift(); }
            const href = n ? back(n) : window.atomicdbTopMove();
            if (!href) { break; }
            if (!window.atomicdbNavigate) { window.location.href = href; break; }
            const gen = window.__av2Gen;
            await window.atomicdbNavigate(href);
            if (window.__av2Gen === gen) { break; }   // the page did not change
          }
        } finally {
          keys.length = 0;
          moving = false;
        }
      };
    }());

// ---- explore.html 1001-1040: keyboard shortcuts, off while typing.  Every
// reader can give them other keys ("change keys" under the board;
// seaside_cliff, 26-Dec-2026): kept in this browser, no account needed.
    (function () {
      const STORE = 'atomicdb.keys';
      const stopLine = function () {
        return window.atomicdbStopLine ? window.atomicdbStopLine() : false;
      };
      // In place, like a click on the row (.max44444, 23-Dec-2026).
      function step(key, times) {
        return function (n) { stopLine(); window.atomicdbStep(key, times * n); return true; };
      }
      function press(id) {
        return function () {
          const button = document.getElementById(id);
          if (!button || button.disabled) { return false; }
          button.click();
          return true;
        };
      }
      // K and I (seaside_cliff, 26-Dec-2026): the move under or over the
      // arrow's one in the table, among the rows on show.  The arrow goes
      // with it, so L plays it; the next position starts at its top move.
      function select(by) {
        return function (n) {
          const cells = [...document.querySelectorAll('.movecols a > strong[data-uci]')]
            .filter(cell => cell.offsetParent !== null);
          const href = window.atomicdbTopMove();
          const from = cells.findIndex(cell => cell.parentNode.href === href);
          const cell = cells[Math.min(cells.length - 1, Math.max(0, from + by * n))];
          if (!cell) { return false; }
          stopLine();
          document.querySelectorAll('tr.keypick').forEach(row => row.classList.remove('keypick'));
          const row = cell.closest('tr');
          row.classList.add('keypick');
          row.scrollIntoView({block: 'nearest'});
          window.__av2ArrowMove = cell.dataset.uci;
          window.dispatchEvent(new CustomEvent('atomicdb-arrow-move'));
          return true;
        };
      }
      // `run` answers whether it did something with the key.
      const ACTIONS = [
        {id: 'back', name: 'One move back', key: 'j', run: step('j', 1)},
        {id: 'back2', name: 'Two moves back', key: 'shift+j', run: step('j', 2)},
        {id: 'best', name: 'Play the selected move (at first, the best)', key: 'l', run: step('l', 1)},
        {id: 'best2', name: 'Play two best moves', key: 'shift+l', run: step('l', 2)},
        // Not B by default: B plays the best move for those used to it.
        // Of the move picked with K and I, else of the position; the eval of a
        // move without a chip is its own (seaside_cliff, 28-Dec-2026).
        {id: 'source', name: 'Go to the position the eval of the selected move comes from (backed)', key: 'g',
         run: function () {
           const row = document.querySelector('tr.keypick');
           const link = row
             ? row.querySelector('a.backed-mark') || (row.querySelector('a > strong[data-uci]') || {}).parentNode
             : document.querySelector('.pos-eval a.backed-mark');
           if (!link) { return false; }
           stopLine();
           link.click();
           return true;
         }},
        {id: 'down', name: 'Select the next move of the table', key: 'k', run: select(1)},
        {id: 'up', name: 'Select the move above it', key: 'i', run: select(-1)},
        {id: 'before', name: 'Page you visited before', key: 'arrowleft',
         run: function () { stopLine(); history.back(); return true; }},
        {id: 'after', name: 'Page you visited after', key: 'arrowright',
         run: function () { stopLine(); history.forward(); return true; }},
        {id: 'flip', name: 'Flip the board', key: 'f',
         run: function () { window.dispatchEvent(new CustomEvent('atomicdb-flip')); return true; }},
        {id: 'request', name: 'Request analysis', key: 'q', run: press('reqbtn')},
        {id: 'unanalysed', name: 'Request the unanalysed moves', key: 'u', run: press('allbtn')},
        {id: 'verify', name: 'Verify PV', key: 'v', run: press('pvbtn')},
        {id: 'sweep', name: 'Open the line sweep', key: 's', run: press('sweepbtn')},
      ];
      const byId = id => ACTIONS.find(a => a.id === id);
      // A number before a key repeats it, as in vim: 6L, 2K (seaside_cliff,
      // 26-Dec-2026).  "Change keys" turns it off.
      const COUNTS = 'atomicdb.keycounts';
      let counts = true;
      let typed = '';
      let typedAt = 0;
      let mine = {};      // the keys the reader chose: {action: key, '' = none}
      function load() {
        mine = {};
        try { counts = localStorage.getItem(COUNTS) !== 'off'; } catch (e) { counts = true; }
        try {
          const kept = JSON.parse(localStorage.getItem(STORE)) || {};
          ACTIONS.forEach(function (a) {
            if (typeof kept[a.id] === 'string') { mine[a.id] = kept[a.id]; }
          });
        } catch (e) { mine = {}; }
      }
      const keyOf = a => (a.id in mine ? mine[a.id] : a.key);
      const owner = key => ACTIONS.find(a => key && keyOf(a) === key);
      // 'j', 'shift+j', 'arrowleft', '?': a letter reads the same with Caps
      // Lock; Shift only counts where it does not make another character.
      function nameOf(event) {
        const key = event.key === ' ' ? 'space' : event.key.toLowerCase();
        const letter = key.length > 1 || key !== key.toUpperCase();
        return event.shiftKey && letter ? 'shift+' + key : key;
      }
      function shown(key) {
        if (!key) { return 'none'; }
        const shift = key.startsWith('shift+');
        const bare = shift ? key.slice(6) : key;
        const NAMES = {arrowleft: '\u2190', arrowright: '\u2192', arrowup: '\u2191', arrowdown: '\u2193', space: 'Space'};
        const text = NAMES[bare] || (bare.length === 1 ? bare.toUpperCase() : bare[0].toUpperCase() + bare.slice(1));
        return (shift ? 'Shift ' : '') + text;
      }

      document.addEventListener('keydown', function (event) {
        if (event.defaultPrevented || event.ctrlKey || event.metaKey
            || event.altKey) { return; }
        const target = event.target;
        if (target && (target.isContentEditable
            || /^(TEXTAREA|SELECT)$/.test(target.tagName)
            // A ticked move keeps the focus: the keys still walk the moves
            // (seaside_cliff, 28-Dec-2026), and Space ticks it.
            || (target.tagName === 'INPUT' && (target.type !== 'checkbox' || event.key === ' ')))) { return; }
        if (document.querySelector('dialog[open]')) { return; }
        if (event.key === 'Escape') {
          if (stopLine()) { event.preventDefault(); }
          return;
        }
        const key = nameOf(event);
        if (/^[0-9]$/.test(key) && counts && !owner(key)) {
          const old = event.timeStamp - typedAt > 2000 ? '' : typed;
          typed = (old + key).slice(-2);
          typedAt = event.timeStamp;
          return;
        }
        if (/^(shift\+)?shift$/.test(key)) { return; }
        const times = event.timeStamp - typedAt > 2000 ? 1 : Math.max(1, Number(typed) || 1);
        typed = '';
        // Shift with a key that has no Shift shortcut reads as the key
        // alone, and B plays the best move while nothing else has it
        // (cz_eclipsia, 9-Dec-2026).
        const bare = key.replace(/^shift\+/, '');
        const action = owner(key) || owner(bare) || (bare === 'b' ? byId('best') : null);
        if (action && action.run(times)) { event.preventDefault(); }
      });

      // The hint under the board shows the reader's keys.
      window.atomicdbKeysHint = function () {
        document.querySelectorAll('kbd[data-key-of]').forEach(function (k) {
          k.textContent = shown(keyOf(byId(k.dataset.keyOf)));
        });
      };

      // "change keys": one row per action; press its button, then the key.
      let box = null;
      let asking = null;
      function save() {
        try {
          if (Object.keys(mine).length) { localStorage.setItem(STORE, JSON.stringify(mine)); }
          else { localStorage.removeItem(STORE); }
        } catch (e) {}
        window.atomicdbKeysHint();
      }
      function say(text) { box.querySelector('.keys-note').textContent = text; }
      function paint() {
        box.querySelectorAll('[data-set]').forEach(function (button) {
          const a = byId(button.dataset.set);
          button.textContent = asking === a ? 'Press a key' : shown(keyOf(a));
          button.setAttribute('aria-pressed', asking === a ? 'true' : 'false');
        });
      }
      function give(a, key) {
        const other = owner(key);
        mine[a.id] = key;
        if (other && other !== a) { mine[other.id] = ''; }
        ACTIONS.forEach(function (x) { if (mine[x.id] === x.key) { delete mine[x.id]; } });
        save();
        say(other && other !== a ? '"' + other.name + '" has no key now.' : '');
      }
      function build() {
        box = document.createElement('dialog');
        box.className = 'keys-box';
        box.setAttribute('aria-label', 'Keyboard shortcuts');
        const title = document.createElement('h2');
        title.textContent = 'Keyboard shortcuts';
        const help = document.createElement('p');
        help.className = 'dim';
        help.textContent = 'Press a button, then the new key. Backspace leaves it without a key. The keys are kept in this browser.';
        const rows = document.createElement('div');
        rows.className = 'keys-rows';
        ACTIONS.forEach(function (a) {
          const name = document.createElement('span');
          name.textContent = a.name;
          const button = document.createElement('button');
          button.type = 'button';
          button.className = 'reqbtn';
          button.dataset.set = a.id;
          button.setAttribute('aria-label', 'Change the key: ' + a.name);
          rows.append(name, button);
        });
        const many = document.createElement('label');
        const tick = document.createElement('input');
        tick.type = 'checkbox';
        tick.checked = counts;
        tick.addEventListener('change', function () {
          counts = tick.checked;
          try {
            if (counts) { localStorage.removeItem(COUNTS); } else { localStorage.setItem(COUNTS, 'off'); }
          } catch (e) {}
        });
        many.append(tick, ' A number before a key repeats it: 6 and then L plays six moves');
        const note = document.createElement('p');
        note.className = 'keys-note';
        note.setAttribute('role', 'status');
        const foot = document.createElement('p');
        const reset = document.createElement('button');
        const close = document.createElement('button');
        [[reset, 'Use the normal keys'], [close, 'Close']].forEach(function (b) {
          b[0].type = 'button';
          b[0].className = 'reqbtn';
          b[0].textContent = b[1];
          foot.append(b[0], ' ');
        });
        box.append(title, help, rows, many, note, foot);
        box.addEventListener('click', function (event) {
          const button = event.target.closest('button');
          if (event.target === box || button === close) { box.close(); return; }
          if (button === reset) { mine = {}; asking = null; save(); say('Done.'); paint(); return; }
          if (!button) { return; }
          const a = byId(button.dataset.set);
          asking = asking === a ? null : a;
          say('');
          paint();
        });
        box.addEventListener('keydown', function (event) {
          if (!asking || /^(Shift|Control|Alt|Meta|CapsLock|Tab)$/.test(event.key)) { return; }
          event.preventDefault();
          event.stopPropagation();
          if (event.key !== 'Escape') {
            if (event.ctrlKey || event.metaKey || event.altKey) { say('Keys with Ctrl, Alt or Cmd belong to the browser.'); return; }
            if (event.key === 'Enter') { say('Enter is not free: it presses buttons.'); return; }
            give(asking, event.key === 'Backspace' ? '' : nameOf(event));
          }
          asking = null;
          paint();
        });
        box.addEventListener('close', function () { asking = null; });
        document.body.append(box);
      }
      document.addEventListener('click', function (event) {
        if (!event.target.closest || !event.target.closest('[data-keysedit]')) { return; }
        if (!box) { build(); }
        say('');
        paint();
        box.showModal();
      });
      window.addEventListener('storage', function (event) {
        if (event.key === STORE || event.key === null) { load(); window.atomicdbKeysHint(); }
      });
      load();
    }());


window.atomicdbExploreInit();
