// "Line sweep" (seaside_cliff, 28-Dec-2026): one click asks for every search
// that is missing down the line from the position on the page, and goes on as
// results come in, up to a cap.  The server does it (av2-server,
// api/line_sweep.rs); this shows what it would ask for, starts it, says how
// far it is and stops it.  The same card lists the account's sweeps on its
// queue page.  Rerun after an in-place navigation through
// window.atomicdbLineSweep (explore-nav.js apply()).
window.atomicdbLineSweep = function () {
  const URL_OF = key => '/atomicdb/line-sweep/' + key + '/';
  const KEPT = 'atomicdb.linesweep';
  const OPEN = 'atomicdb.linesweep.open';
  const list = document.getElementById('sweeps');
  const button = document.getElementById('sweepbtn');
  const gen = window.__av2Gen;
  const here = () => window.__av2Gen === gen;
  const number = n => Number(n).toLocaleString('en-US');
  const many = (n, one, more) => number(n) + ' ' + (n === 1 ? one : more);
  function el(tag, attrs, inside) {
    const e = document.createElement(tag);
    Object.entries(attrs || {}).forEach(([k, v]) => {
      if (k === 'click' || k === 'input') { e.addEventListener(k, v); }
      else if (v === true) { e.setAttribute(k, ''); }
      else if (v !== false && v !== null && v !== undefined) { e.setAttribute(k, v); }
    });
    [].concat(inside === undefined ? [] : inside).filter(x => x !== null).forEach(x => e.append(x));
    return e;
  }
  function ask(url, form) {
    const field = document.querySelector('[name=csrfmiddlewaretoken]');
    return fetch(url, form ? {
      method: 'POST',
      credentials: 'same-origin',
      headers: {'X-CSRFToken': field ? field.value : ''},
      body: new URLSearchParams(form),
    } : {credentials: 'same-origin'})
      .then(r => r.json().catch(() => ({})).then(d => ({code: r.status, data: d})));
  }
  const WORDS = {
    'login-required': 'Sign in to start a sweep',
    'already-running': 'You have a sweep running. Stop it first',
    'already-solved': 'This position is solved',
    'bad-limit': 'The limit is a number of pawns, for example 5.5',
    'bad-cap': 'The most requests is a number above 0',
    'busy': 'The server is busy, try again in a moment',
  };
  const word = r => WORDS[r.data.status]
    || (r.code === 403 ? 'Your session has ended, reload the page' : 'Server error, try again');

  // ---------------------------------------------------- how far a sweep is
  const pawns = cp => (cp >= 0 ? '+' : '\u2212') + (Math.abs(cp) / 100).toFixed(2);
  function state(s) {
    if (s.state === 'finished') { return 'Finished: nothing is missing any more'; }
    if (s.state === 'solved') { return 'Finished: the position is solved'; }
    if (s.state === 'stopped') { return s.waiting ? 'Stopped. ' + many(s.waiting, 'request still waits', 'requests still wait') + ' in your queue' : 'Stopped'; }
    if (s.state === 'cap') { return 'Finished: every request was used'; }
    if (s.queue_full) { return 'Your queue is full. It goes on when there is room'; }
    if (s.asked >= s.cap) { return 'Every request is out. Waiting for the last results'; }
    if (s.open) { return 'Running. It asks for more as results come in'; }
    return 'Running';
  }
  // What it did: the eval before and after, and the new main line.
  function result(s) {
    if (s.ended === null || s.state === 'solved') { return null; }
    const said = [];
    if (s.eval_before !== null && s.eval_after !== null) {
      said.push(el('span', {}, s.eval_before === s.eval_after ? ['Eval still ', el('strong', {}, pawns(s.eval_after))]
        : ['Eval ', pawns(s.eval_before), ' \u2192 ', el('strong', {}, pawns(s.eval_after))]));
      said.push(el('span', {}, s.new_line ? ['New main line: ', el('a', {href: s.new_line.url}, s.new_line.text || 'open it')]
        : 'Same main line'));
    }
    return said.length ? el('p', {class: 'sweep-nums'}, said) : null;
  }
  function card(s, after) {
    const running = s.ended === null;
    // Two buttons (Max and seaside_cliff, 28-Dec-2026): "Stop" leaves what it
    // asked for in the queue, "Clear" takes it out.
    const act = (action, text, title) => el('button', {type: 'button', class: action === 'clear' ? 'reqbtn drop' : 'reqbtn', title: title, click: function (event) {
      event.target.parentNode.querySelectorAll('button').forEach(b => { b.disabled = true; });
      if (action === 'clear') { event.target.textContent = 'Clearing\u2026'; }
      ask(URL_OF(s.key), {action: action, sweep: s.id}).then(after, after);
    }}, text);
    const buttons = el('span', {class: 'sweep-buttons'}, [
      running ? act('stop', 'Stop', 'Ask for nothing more. What waits in your queue stays there') : null,
      s.waiting ? act('clear', (running ? 'Stop and clear ' : 'Clear ') + number(s.waiting),
        'Take the ' + many(s.waiting, 'request', 'requests') + ' of this sweep that nobody has started out of your queue') : null]);
    const at = document.getElementById('sweepbox');
    const link = at && at.dataset.key === s.key ? null
      : el('a', {href: '/atomicdb/explore/' + s.key + '/' + (s.route ? '?play=' + s.route : '')}, s.line || 'Start position');
    const what = s.limit_cp === null ? 'Main line only' : 'Main line and Black replies below ' + pawns(s.limit_cp);
    const count = (n, text) => el('span', {}, [el('strong', {}, number(n)), text]);
    return el('div', {class: running ? 'sweep on' : 'sweep'}, [
      link ? el('p', {class: 'sweep-where'}, link) : null,
      el('p', {class: 'sweep-what'}, what),
      el('progress', {max: s.cap, value: s.asked, 'aria-label': 'Requests used'}),
      el('p', {class: 'sweep-nums'}, [
        count(s.asked, ' of ' + many(s.cap, 'request', 'requests') + ' used'),
        count(s.done, ' done'),
        count(s.solved, ' solved'),
        count(running ? s.open : s.waiting, running ? ' to go' : ' waiting'),
        s.missing ? el('span', {title: 'Searches missing on this line that the sweep has not asked for'},
          [el('strong', {}, number(s.missing) + (s.more ? '+' : '')), ' more to ask for']) : null]),
      result(s),
      el('p', {class: 'sweep-foot'}, [el('span', {class: 'dim'}, state(s)), buttons]),
    ]);
  }

  // ---------------------------------------------------- the queue page
  if (list && !list.dataset.ready) {
    list.dataset.ready = '1';
    const show = function () {
      ask(URL_OF('mine')).then(function (r) {
        const sweeps = r.data.sweeps || [];
        const now = sweeps.filter(s => s.ended === null);
        const old = sweeps.filter(s => s.ended !== null);
        const kept = list.querySelector('details');
        const open = !!kept && kept.open;
        list.replaceChildren();
        if (sweeps.length) { list.append(el('h3', {class: 'contrib-sub'}, 'Line sweeps')); }
        now.forEach(s => list.append(card(s, show)));
        if (old.length) {
          list.append(el('details', {class: 'sweep-old', open: open},
            [el('summary', {}, 'Earlier \u00b7 ' + old.length)].concat(old.map(s => card(s, show)))));
        }
        if (now.length) { setTimeout(show, 5000); }
      }).catch(() => setTimeout(show, 60000));
    };
    show();
  }

  // ---------------------------------------------------- the position page
  if (!button || button.dataset.ready) { return; }
  button.dataset.ready = '1';
  const box = document.getElementById('sweepbox');
  const key = box.dataset.key;
  let timer = 0;
  let looks = 0;
  // Once opened the panel stays open, here and further down the same line,
  // until it is closed by hand (seaside_cliff, 28-Dec-2026).
  const route = () => new URLSearchParams(location.search).get('play') || '';
  function staysOpen() {
    let at = null;
    try { at = JSON.parse(localStorage.getItem(OPEN)); } catch (e) { return false; }
    return !!at && (at.key === key || !at.route || (route() + ',').startsWith(at.route + ','));
  }
  function remember(open) {
    try {
      if (!open) { localStorage.removeItem(OPEN); return; }
      localStorage.setItem(OPEN, JSON.stringify({key: key, route: route()}));
    } catch (e) { /* a private window keeps nothing */ }
  }
  function kept() {
    try { return JSON.parse(localStorage.getItem(KEPT)) || {}; } catch (e) { return {}; }
  }

  function form(max, before) {
    // The numbers used last: in this browser, else in the account's last sweep.
    const last = before && {cap: before.cap, limit: before.limit_cp === null ? '' : String(before.limit_cp / 100)};
    const was = Object.assign({}, last, kept());
    const limit = el('input', {type: 'text', inputmode: 'decimal', id: 'sweeplimit', autocomplete: 'off',
      placeholder: 'none', value: was.limit || '', input: soon});
    const cap = el('input', {type: 'number', id: 'sweepcap', min: '1', max: max, step: '1',
      autocomplete: 'off', value: Math.min(was.cap || 200, max), input: soon});
    const says = el('p', {class: 'sweep-says', role: 'status'}, 'Looking\u2026');
    // A few limits with what each asks for, so nobody has to guess one.
    const picks = el('div', {class: 'sweep-picks', role: 'group', 'aria-label': 'Limits to pick', hidden: true});
    const same = b => b.setAttribute('aria-pressed', String(Number(limit.value.replace(',', '.')) * 100 === Number(b.dataset.cp) && !!limit.value.trim()));
    let tries = 0;
    function offer() {
      ask(URL_OF(key) + '?limits=1').then(function (r) {
        if (!here() || !picks.isConnected) { return; }
        // None: the look ended before the first limit. The next one gets further.
        const none = r.data.status === 'ok' && !(r.data.limits || []).length && tries < 4;
        if ((none || r.data.status === 'busy') && ++tries < 6) { setTimeout(offer, 2500); return; }
        (r.data.limits || []).forEach(function (l) {
          const text = '+' + l.limit_cp / 100;
          picks.append(el('button', {type: 'button', class: 'reqbtn', 'data-cp': l.limit_cp, click: function () {
            limit.value = String(l.limit_cp / 100);
            soon();
          }}, [el('strong', {}, text), ' ' + many(l.requests, 'search', 'searches')]));
        });
        picks.hidden = !picks.children.length;
        [...picks.children].forEach(same);
      }).catch(() => {});
    }
    const go = el('button', {type: 'button', class: 'reqbtn main start', disabled: true, click: start}, 'Start sweep');
    function look() {
      const mine = ++looks;
      go.disabled = true;
      ask(URL_OF(key) + '?limit=' + encodeURIComponent(limit.value)).then(function (r) {
        if (mine !== looks || !here()) { return; }
        if (r.data.status === 'busy') { timer = setTimeout(look, 2000); return; }
        if (r.data.status !== 'ok') { says.textContent = word(r); return; }
        if (!tries++) { offer(); }
        const d = r.data;
        const n = Math.min(Number(cap.value), d.max_cap);
        const more = d.complete ? '' : 'More than ';
        const parts = [more + many(d.requests, 'search is missing now', 'searches are missing now')];
        if (limit.value.trim()) {
          parts.push(more + many(d.under, 'searched Black reply is', 'searched Black replies are') + ' below the limit');
        }
        if (d.waiting) { parts.push(many(d.waiting, 'more is', 'more are') + ' in the queue already'); }
        says.replaceChildren();
        parts.forEach(t => says.append(el('span', {}, t)));
        if (n >= 1) {
          go.disabled = false;
          go.textContent = 'Start: ' + many(Math.min(n, d.requests), 'request', 'requests') + ' now, at most ' + number(n);
        } else {
          go.textContent = 'Start sweep';
        }
      }).catch(() => { says.textContent = 'Network error, try again'; });
    }
    function soon() {
      looks++;
      go.disabled = true;
      [...picks.children].forEach(same);
      clearTimeout(timer);
      timer = setTimeout(look, 400);
    }
    function start() {
      go.disabled = true;
      try {
        localStorage.setItem(KEPT, JSON.stringify({limit: limit.value.trim(), cap: Number(cap.value)}));
      } catch (e) { /* a private window keeps nothing */ }
      ask(URL_OF(key), {action: 'start', limit: limit.value, cap: cap.value, route: route()})
        .then(r => { if (r.data.status === 'started') { fill(); } else { says.textContent = word(r); } })
        .catch(() => { says.textContent = 'Network error, try again'; });
    }
    look();
    return [
      el('p', {class: 'sweep-lede'},
        'Follows the best line from here and asks for every Black reply nobody has searched. It goes on as results come in.'),
      el('div', {class: 'sweep-form'}, [
        el('label', {for: 'sweeplimit'}, ['Also follow Black replies with an eval below', limit]),
        picks,
        el('label', {for: 'sweepcap'}, ['Most requests', cap])]),
      says,
      el('p', {class: 'sweep-foot'}, go),
    ];
  }
  function fill() {
    clearTimeout(timer);
    ask(URL_OF('mine')).then(function (r) {
      if (!here() || box.hidden) { return; }
      if (r.code !== 200) { box.replaceChildren(el('p', {}, word(r))); return; }
      const running = r.data.sweeps.find(s => s.ended === null);
      const last = r.data.sweeps.find(s => s.key === key);
      box.replaceChildren();
      if (running) {
        box.append(card(running, fill));
        timer = setTimeout(fill, 5000);
        return;
      }
      form(r.data.max_cap, r.data.sweeps[0]).forEach(x => box.append(x));
      if (last) { box.append(card(last, fill)); }
    }).catch(function () {
      if (!here() || box.hidden) { return; }
      box.replaceChildren(el('p', {}, 'Network error, trying again'));
      timer = setTimeout(fill, 15000);
    });
  }
  function show(open) {
    box.hidden = !open;
    button.setAttribute('aria-expanded', String(open));
    clearTimeout(timer);
    looks++;
  }
  button.addEventListener('click', function () {
    show(box.hidden);
    remember(!box.hidden);
    if (!box.hidden) { fill(); }
  });
  // explore-nav.js sets the address of the new page after this has run.
  setTimeout(function () {
    if (!here() || !box.hidden || !staysOpen()) { return; }
    show(true);
    // Somebody stepping through moves asks for nothing on the way.
    timer = setTimeout(fill, 500);
  }, 0);
};
window.atomicdbLineSweep();
