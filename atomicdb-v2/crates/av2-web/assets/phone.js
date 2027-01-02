// The site as an app on a phone (Max and jean_heibig, 30-Dec-2026): opened
// from the home screen, a position fills the screen: name and eval, the board
// from edge to edge, the line, the three best moves and one bar at the bottom.
// Everything here is made from the page that is already there, so the links,
// the buttons and their rules stay the same; in a browser tab nothing changes.
(function () {
  'use strict';
  const root = document.documentElement;
  const TILES = 3;
  const HOLD_MS = 420;
  const STEP_MS = 900;
  const ICON = {
    back: 'M15 5l-7 7 7 7',
    forward: 'M9 5l7 7-7 7',
    search: 'M10.5 4a6.5 6.5 0 1 0 0 13 6.5 6.5 0 0 0 0-13zM15.5 15.5L20 20',
    play: 'M8 5l11 7-11 7z',
    stop: 'M7 7h10v10H7z',
    prove: 'M5 12.5l4.5 4.5L19 7.5',
    improve: 'M5 17l5-5 3 3 6-7M14 8h5v5',
    more: 'M5 12h.01M12 12h.01M19 12h.01',
    flip: 'M7 4v15M3.5 7.5L7 4l3.5 3.5M17 20V5M13.5 16.5L17 20l3.5-3.5',
    copy: 'M9 9h10v11H9zM5 15V4h10',
    share: 'M12 15V4M8 7.5L12 4l4 3.5M6 11v9h12v-9',
    close: 'M6 6l12 12M18 6L6 18',
  };

  const $ = (css, from) => (from || document).querySelector(css);
  const $$ = (css, from) => [...(from || document).querySelectorAll(css)];
  const words = e => (e ? e.textContent.replace(/\s+/g, ' ').trim() : '');

  function el(tag, css, text) {
    const e = document.createElement(tag);
    if (css) { e.className = css; }
    if (text !== undefined) { e.textContent = text; }
    return e;
  }

  // From White's side, always.
  function value(cell) {
    const ev = cell && $('.ev, .ev-proven', cell);
    if (!ev) { return ''; }
    if (ev.dataset.white) { return ev.dataset.white; }
    if (ev.dataset.cp === undefined) { return words(ev); }
    const black = ev.dataset.stm === 'b';
    const cp = Number(ev.dataset.cp) * (black ? -1 : 1);
    // A move without an eval has only its limit (explore.rs no_eval).
    const limit = ev.dataset.limit === undefined ? '' : black ? '>' : '<';
    return limit + (cp < 0 ? '\u2212' : cp > 0 ? '+' : '') + (Math.abs(cp) / 100).toFixed(2);
  }

  // ---- the moves
  function read(row) {
    const link = $('td:nth-child(2) a[href]', row);
    const move = $('td:nth-child(2) strong', row);
    if (!move) { return null; }
    const cell = n => { const t = words($(n, row)); return t === '-' ? '' : t; };
    const about = [];
    if (cell('.depthcol')) { about.push('depth ' + cell('.depthcol')); }
    if ($('.backed-mark', row)) { about.push(words($('.backed-mark', row))); }
    if (about.length) { about.unshift('entropy ' + (cell('.estcol') || '\u2013')); }
    return {
      href: link ? link.getAttribute('href') : '', san: words(move), enters: words($('.opening-enters', row)),
      eval: value($('.evval', row)), limit: !!$('.eval-limit', row), solved: !!$('.ev-proven', row), about: about.join(' \u00b7 ') || 'not searched yet',
    };
  }

  function rowOf(m) {
    const a = el('a', 'ph-row');
    a.href = m.href;
    a.dataset.about = m.about;
    const name = el('span');
    name.append(el('b', '', m.san));
    if (m.enters) { name.append(el('em', '', m.enters)); }
    a.append(name, el('span', 'ph-ev', m.eval || '\u2013'));
    return a;
  }

  function fold(title, list) {
    if (!list.length) { return []; }
    const d = el('details', 'ph-fold');
    d.append(el('summary', '', title), ...list.map(rowOf));
    return [d];
  }

  // A solved position: every move to mate, each one opens its position.
  // Until the line is there, and without a mate length, the best move alone.
  function toMate(best) {
    const box = el('div', 'ph-win');
    const add = function (text, href) {
      const a = el(href ? 'a' : 'b', '', text);
      if (href) { a.href = href; }
      box.append(a);
    };
    add(best.san, best.href);
    // From the page and not from the address, which changes after this runs
    // on a move in place (explore-nav.js).
    const data = $('#atomicdb-playline');
    if (!data || !best.href) { return box; }
    const moves = (new URL(best.href, location.href).searchParams.get('play') || '').split(',').slice(0, -1);
    fetch('/atomicdb/mate-line/' + JSON.parse(data.textContent).key + '/?play=' + encodeURIComponent(moves.join(',')), {credentials: 'same-origin'})
      .then(r => (r.ok ? r.json() : null))
      .then(function (d) {
        if (!d || !d.line.length || !box.isConnected) { return; }
        box.replaceChildren();
        d.line.forEach(s => add(s.num ? s.num + '\u00a0' + s.san : s.san, s.url));
        // The rest is in the proof and not in the tree.
        if (!/#$/.test(d.line[d.line.length - 1].san)) { box.append(el('span', '', '\u2026')); }
      })
      .catch(function () { /* the best move stays */ });
    return box;
  }

  function moves(panel, solved) {
    const all = $$('.movecols tbody tr', panel).map(read).filter(Boolean);
    const box = el('div', 'ph-moves');
    if (solved) {
      if (all[0]) { box.append(toMate(all[0])); }
      box.append(...fold('Other moves', all.slice(1)));
      return box;
    }
    const known = m => m.eval && !m.limit;
    const open = all.filter(m => !m.solved && known(m));
    const tiles = el('div', 'ph-tiles');
    open.slice(0, TILES).forEach((m, i) => {
      const a = el('a', i ? '' : 'best');
      a.href = m.href;
      a.dataset.about = m.about;
      a.append(el('b', '', m.san), el('span', 'ph-ev', m.eval));
      tiles.append(a);
    });
    if (tiles.children.length) { box.append(tiles); }
    box.append(...open.slice(TILES).map(rowOf));
    const done = all.filter(m => m.solved);
    const rest = all.filter(m => !m.solved && !known(m));
    box.append(...fold(done.length === 1 ? '1 solved move' : done.length + ' solved moves', done));
    box.append(...fold(rest.length === 1 ? '1 move not searched yet' : rest.length + ' moves not searched yet', rest));
    return box;
  }

  // Holding a move shows, right under it, what the table of the site has
  // besides the eval; a tap anywhere closes it.
  function about(a) {
    $$('.ph-about').forEach(e => e.remove());
    $$('.ph-moves .held').forEach(e => e.classList.remove('held'));
    if (!a) { return; }
    const box = el('p', 'ph-about');
    box.append(el('b', '', words($('b', a))), ...a.dataset.about.split(' \u00b7 ').map(t => el('span', '', t)));
    a.classList.add('held');
    (a.closest('.ph-tiles') || a).after(box);
  }
  let held = null;
  let holding = null;
  function let_go() { clearTimeout(holding); holding = null; }
  document.addEventListener('pointerdown', function (e) {
    const a = e.target.closest && e.target.closest('.ph-moves a[data-about]');
    held = null;
    if (!a) { return; }
    holding = setTimeout(() => { held = a; about(a); }, HOLD_MS);
  }, {passive: true});
  ['pointerup', 'pointercancel', 'pointermove'].forEach(function (type) {
    document.addEventListener(type, function (e) {
      if (type !== 'pointermove' || Math.abs(e.movementX) + Math.abs(e.movementY) > 6) { let_go(); }
    }, {passive: true});
  });
  document.addEventListener('click', function (e) {
    if (held && held.contains(e.target)) { e.preventDefault(); e.stopPropagation(); } else { about(null); }
    held = null;
  }, true);
  document.addEventListener('contextmenu', function (e) {
    if (e.target.closest && e.target.closest('.ph-moves a[data-about]')) { e.preventDefault(); }
  });

  // ---- "Play the win": the moves to mate one after another, until the end
  // or until a tap anywhere.
  let playing = false;
  let next = null;
  function play(on) {
    clearTimeout(next);
    playing = on;
    const step = () => $('.ph-win a');
    if (!on || !step()) { playing = false; }
    face('main', playing ? 'stop' : 'play', playing ? 'Stop' : 'Play the win', step() && (() => { if (play(!playing)) { step().click(); } }));
    return playing;
  }
  function onward() { next = setTimeout(() => { const a = $('.ph-win a'); if (a) { a.click(); } else { play(false); } }, STEP_MS); }
  document.addEventListener('pointerdown', function (e) {
    if (playing && !(e.target.closest && e.target.closest('#ph-main'))) { play(false); }
  }, {passive: true});

  // ---- one line above the bar: what a button has just done
  let fading = null;
  function say(text, ms) {
    const note = $('#ph-note');
    clearTimeout(fading);
    if (!note) { return; }
    const login = /^Sign in /.test(text) && $('header a.identity-link[href^="/login/"]');
    const word = login ? el('a', '', text) : text;
    if (login) { word.href = login.getAttribute('href'); }
    note.replaceChildren(word);
    note.hidden = !text;
    if (text && ms) { fading = setTimeout(() => { note.hidden = true; }, ms); }
  }

  // ---- the bar and the sheet of "More"
  function press(css, otherwise) {
    sheet(false);
    const b = $$(css).find(one => !one.disabled);
    if (b) { b.click(); return; }
    say(otherwise, 4000);
  }

  const svg = icon => '<svg viewBox="0 0 24 24" aria-hidden="true"><path d="' + ICON[icon] + '"/></svg>';

  // ---- a tap on the name finds an opening or opens a FEN or a PGN
  // (jean_heibig and Max, 1-Jan-2027): the field of the site's top bar, which
  // is not here (search.js lists the names that match).
  function find(open) {
    const form = $('#nav-search');
    if (!form) { return; }
    let box = $('#ph-find');
    if (!box) {
      if (!open) { return; }
      box = el('div', 'ph-find');
      box.id = 'ph-find';
      const button = function (act, css, label) {
        const b = el('button', css, label);
        b.type = 'button';
        b.addEventListener('click', act);
        return b;
      };
      const close = button(() => find(false), 'ph-x');
      close.innerHTML = svg('close');
      close.setAttribute('aria-label', 'Close');
      box.append(close, form, button(paste, 'ph-paste', 'Paste'));
      document.body.append(box);
      form.elements.fen.placeholder = 'Opening, FEN or PGN';
      form.elements.fen.setAttribute('enterkeyhint', 'go');
      form.elements.fen.setAttribute('autocapitalize', 'off');
    }
    const field = form.elements.fen;
    root.classList.toggle('ph-finding', open);
    field.value = '';
    if (open) { sheet(false); field.focus(); } else { field.blur(); }
  }

  // Straight to the position.  A browser that does not let the page read what
  // was copied leaves the field ready for a paste by hand.
  function paste() {
    const form = $('#nav-search');
    const field = form.elements.fen;
    const by_hand = function () { field.focus(); say('Hold the field to paste', 4000); };
    if (!navigator.clipboard || !navigator.clipboard.readText) { by_hand(); return; }
    navigator.clipboard.readText().then(function (text) {
      field.value = text.trim();
      if (field.value) { form.submit(); } else { field.focus(); say('Nothing is copied yet', 4000); }
    }, by_hand);
  }

  function sheet(open) {
    root.classList.toggle('ph-open', open);
    const more = $('#ph-more');
    if (more) { more.setAttribute('aria-expanded', String(open)); }
  }

  function dock() {
    let d = $('#ph-dock');
    if (d) { return d; }
    const note = el('p', 'ph-note');
    note.id = 'ph-note';
    note.hidden = true;
    note.setAttribute('role', 'status');
    d = el('nav', 'ph-dock');
    d.id = 'ph-dock';
    d.setAttribute('aria-label', 'This position');
    for (const name of ['back', 'forward', 'main', 'second', 'more']) {
      const b = el('button', name === 'main' ? 'go' : '');
      b.type = 'button';
      b.id = 'ph-' + name;
      d.append(b);
    }
    const shade = el('div', 'ph-shade');
    shade.addEventListener('click', function () { sheet(false); find(false); });
    document.body.append(note, d, shade);
    return d;
  }

  function face(id, icon, word, act) {
    const b = $('#ph-' + id);
    b.innerHTML = svg(icon);
    b.append(el('span', '', word));
    b.disabled = !act;
    b.onclick = act || null;
  }

  function links() {
    const box = el('div', 'ph-links');
    const seen = new Set();
    // "Sign in" and "Register" first: the site's own top bar is not here.
    $$('header a.identity-link').concat($$('#site-nav a[href]')).forEach(function (a) {
      const word = words(a);
      if (!word || seen.has(word)) { return; }
      seen.add(word);
      const c = el('a', '', word);
      c.href = a.getAttribute('href');
      box.append(c);
    });
    // Only who tries it in a browser tab needs a way back (/atomicdb/app/).
    if (trying()) {
      const b = el('button', '', 'Leave the app');
      b.type = 'button';
      b.addEventListener('click', function () { localStorage.removeItem('atomicdb-app'); location.reload(); });
      box.append(b);
    }
    return box;
  }

  function trying() {
    try {
      return localStorage.getItem('atomicdb-app') === '1' && navigator.standalone !== true && !matchMedia('(display-mode: standalone)').matches;
    } catch (_error) { return false; }
  }

  function copy(text, done) {
    const failed = () => say('This browser does not let the page copy', 4000);
    if (!navigator.clipboard) { failed(); return; }
    navigator.clipboard.writeText(text).then(() => say(done, 2500), failed);
  }

  // What people need most on a phone (Max): on top of the sheet.
  function first() {
    const row = el('div', 'ph-first');
    const add = function (icon, word, act) {
      const b = el('button', '');
      b.type = 'button';
      b.innerHTML = svg(icon);
      b.append(el('span', '', word));
      b.addEventListener('click', function () { sheet(false); act(); });
      row.append(b);
    };
    add('flip', 'Flip', () => window.dispatchEvent(new CustomEvent('atomicdb-flip')));
    const fen = $('.fenbox-here input[name="fen"]');
    if (fen) { add('copy', 'Copy FEN', () => copy(fen.value.trim(), 'FEN copied')); }
    add('share', 'Share', function () {
      if (navigator.share) {
        navigator.share({title: document.title, url: location.href}).catch(function () { /* closed without sharing */ });
      } else {
        copy(location.href, 'Link copied');
      }
    });
    return row;
  }

  // What the site's own buttons answer goes to the line above the bar.
  let watch = null;
  function follow() {
    if (watch) { watch.disconnect(); }
    const notes = $$('#reqnote, #msmainnote, #msaddnote, #playnote');
    const here = $('#provehere');
    watch = new MutationObserver(function (list) {
      for (const change of list) {
        const at = change.target.nodeType === 3 ? change.target.parentElement : change.target;
        if (!at) { continue; }
        if (here && here.contains(at)) { proving(here); continue; }
        const note = notes.find(n => n.contains(at));
        if (note && !note.hidden && words(note)) { say(words(note), 7000); }
      }
    });
    notes.concat(here || []).forEach(n => watch.observe(n, {childList: true, characterData: true, attributes: true, subtree: true}));
    if (here) { proving(here); }
  }

  function proving(here) {
    const busy = !here.hidden && !!here.children.length && !words(here).startsWith('On this computer');
    here.classList.toggle('ph-live', busy);
  }

  window.atomicdbPhone = function () {
    const main = $('main.pos-page');
    say('');
    root.classList.toggle('ph-pos', !!main && root.classList.contains('phone-app'));
    if (!root.classList.contains('ph-pos') || $('.ph-top')) { return; }
    const panel = $('.moves-panel', main);
    const keep = $('.board-keep', main);
    const verdict = $('.pos-head .verdict', panel);
    const solved = !!verdict;

    const top = el('div', 'ph-top');
    const title = $('#opening-name', main);
    const steps = $$('.linebox a', main);
    const last = words(steps[steps.length - 1]);
    const plain = !$('a', title || top) && /^Position$/.test(words(title));
    const name = el('button', 'ph-name');
    name.type = 'button';
    name.title = 'Find an opening, or open a FEN or a PGN';
    name.innerHTML = svg('search');
    name.prepend(el('b', '', plain && last ? last : words(title)));
    name.addEventListener('click', () => find(true));
    top.append(name);
    // "White wins · M3 · MATE_PV": how it was closed is for the site.
    // On the board of the mate itself, "M0" says nothing.
    const won = words(verdict).split(' \u00b7 ');
    const says = won.slice(0, Math.max(1, won.length - 1)).filter(w => w !== 'M0').join(' \u00b7 ');
    top.append(el('span', solved ? 'ph-verdict' : 'ph-ev', solved ? says : value($('.pos-eval', panel)) || '\u2013'));
    keep.before(top);
    const share = $('.evalbar > span', keep);
    if (share) { share.style.setProperty('--share', share.style.height); }
    keep.after(moves(panel, solved));

    const s = el('div', 'ph-sheet');
    const act = $('.pos-actions', main);
    const col = $('.board-col', main);
    s.append(el('i', 'ph-grip'), first());
    if (act) { s.append(act); }
    [...col.children].forEach(function (c) {
      if (![top, keep].includes(c) && !c.matches('.ph-moves, .ph-sheet, script, noscript, #provehere')) { s.append(c); }
    });
    s.append(panel, links());
    // Names, descriptions and campaigns: the end of the list.
    $$('.pos-more', s).forEach(d => { const tools = $('.pos-tools', d); if (tools) { s.append(tools); } d.remove(); });
    s.addEventListener('click', function (e) {
      if (e.target.closest('.act-main .reqbtn, #pvbtn, #play-best, #play-random')) { sheet(false); }
    });
    col.append(s);

    const view = $('#ph-dock') ? null : $('meta[name=viewport]');
    // Under the notch and down to the edge, only here.
    if (view) { view.content += ', viewport-fit=cover'; }
    dock();
    const ends = $$('.line-strip > a.line-go', keep);
    const back = ends.find(a => /back/i.test(a.title));
    const ahead = ends.find(a => a !== back);
    face('back', 'back', 'Back', back && (() => back.click()));
    face('forward', 'forward', 'Forward', ahead && (() => ahead.click()));
    if (solved) {
      if (play(playing)) { onward(); }
      const how = won[won.length - 1];
      face('second', 'improve', 'Improve', () => press('.improve-distance button',
        how === 'TERMINAL' ? 'The game is over here' :
          how === 'TB' ? 'This comes from the endgame tables, a search has nothing to add' :
            /^M[01]$/.test(won[1] || '') ? 'There is no shorter mate' : 'Sign in to search for a shorter mate'));
    } else {
      playing = false;
      face('main', 'search', 'Search', function () {
        // The big button's moves; when they have enough, the next size is a
        // choice and not one tap away.
        const big = $('#msmain');
        if (big && !big.dataset.moves) { sheet(false); say(words(big) + '. For a deeper search, open More', 4000); return; }
        press('#reqbtn, #msmain', 'Sign in to ask for a search');
      });
      face('second', 'prove', 'Prove', () => press('#provehere button', 'provari does not run in this browser'));
    }
    face('more', 'more', 'More', () => sheet(!root.classList.contains('ph-open')));
    sheet(false);
    find(false);
    follow();
    const cur = $('.linebox .cur', keep);
    if (cur) { cur.scrollIntoView({block: 'nearest', inline: 'center'}); }
    window.scrollTo(0, 0);
    window.dispatchEvent(new Event('resize'));
  };
}());
window.atomicdbPhone();
