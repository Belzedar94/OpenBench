// In-place navigation in the explorer (v2; owner decision W3, 28-Nov-2026).
//
// Clicking a move (table, line box, transpositions, board) fetches the next
// position's page as JSON from /atomicdb/nav/explore/<key>/?play=..., swaps
// the content of <main> and pushes the URL with history.pushState: no page
// load, no CSS/JS re-parse, the board stays mounted and only changes
// position.  Hovering a link prefetches it, and the best move of the table is
// prefetched as soon as a position opens (jean_heibig, 27-Dec-2026), so a
// click usually finds the answer already here.  Back and forward replay the same way.  Anything
// unexpected (an error, the WASM not loaded yet, a modified click) falls back
// to the normal page load, so the page works exactly as v1 without it.
(function () {
  'use strict';
  if (!window.history || !window.fetch || !document.getElementById('board')) { return; }
  const EXPLORE = '/atomicdb/explore/';
  const GOTO = '/atomicdb/goto/';
  const PREFETCH_MAX = 64;
  const HOVER_MS = 60;
  const BEST_MS = 200;              // the new position paints first
  const FRESH_MS = 60000;           // an older answer is asked for again
  const cache = new Map();          // url -> {p: Promise<data>, at, early}
  const times = window.__av2NavTimes = [];
  window.__av2Gen = window.__av2Gen || 0;

  function explorerUrl(href) {
    let u;
    try { u = new URL(href, location.href); } catch (e) { return null; }
    if (u.origin !== location.origin) { return null; }
    if (u.pathname.startsWith(EXPLORE) || u.pathname.startsWith(GOTO)) { return u; }
    return null;
  }

  function navUrl(u) {
    return '/atomicdb/nav' + u.pathname.slice('/atomicdb'.length) + u.search;
  }

  function ask(u, early) {
    const headers = {'Accept': 'application/json'};
    // The server leaves the position's notices unread for an early load.
    if (early) { headers['X-Early'] = '1'; }
    return fetch(navUrl(u), {headers: headers, credentials: 'same-origin'});
  }

  // With "Search all new moves" on, evals land while the reader moves around.
  function freshFor() {
    try { if (localStorage.getItem('atomicdb-every-move') === '1') { return 3000; } } catch (e) {}
    return FRESH_MS;
  }

  function load(u, early) {
    const key = u.pathname + u.search;
    let hit = cache.get(key);
    if (hit && Date.now() - hit.at > freshFor()) { cache.delete(key); hit = null; }
    if (!hit) {
      hit = {at: Date.now(), early: early};
      hit.p = ask(u, early).then(r => { if (!r.ok) { throw new Error('nav ' + r.status); } return r.json(); });
      hit.p.catch(() => { if (cache.get(key) === hit) { cache.delete(key); } });
      if (cache.size >= PREFETCH_MAX) { cache.delete(cache.keys().next().value); }
      cache.set(key, hit);
    } else if (hit.early && !early) {
      // Opened now: the visit the early load did not count.
      hit.early = false;
      ask(u, false).catch(() => {});
    }
    return hit.p;
  }

  // The first move of the table is the best one.
  let bestTimer = null;
  function loadBest() {
    clearTimeout(bestTimer);
    bestTimer = setTimeout(function () {
      const c = navigator.connection;
      if (document.hidden || (c && c.saveData)) { return; }
      const cell = document.querySelector('main .movecols a[href] > strong[data-uci]');
      const u = cell && explorerUrl(cell.parentNode.getAttribute('href'));
      if (u && u.pathname.startsWith(EXPLORE)) { load(u, true).catch(() => {}); }
    }, BEST_MS);
  }

  function ready() {
    return typeof window.__hydrateIsland === 'function' && typeof window.__av2BoardUpdate === 'function';
  }

  function apply(data) {
    const main = document.querySelector('main');
    const tpl = document.createElement('template');
    tpl.innerHTML = data.main;
    const oldBoard = main.querySelector('leptos-island[data-component^="Board_"]');
    const newBoard = tpl.content.querySelector('leptos-island[data-component^="Board_"]');
    if (!oldBoard || !newBoard) { return false; }
    const props = newBoard.dataset.props;
    // Tell what is running on the old position to stop (play-a-line timer,
    // the request row's polls).
    window.__av2Gen += 1;
    window.dispatchEvent(new Event('atomicdb-leave'));
    newBoard.replaceWith(oldBoard);
    main.replaceChildren(tpl.content);
    window.__av2BoardUpdate(props);
    main.querySelectorAll('leptos-island').forEach(el => {
      if (el !== oldBoard) { window.__hydrateIsland(el, el.dataset.component); }
    });
    document.title = data.title;
    const desc = document.querySelector('meta[name="description"]');
    if (desc && data.description) { desc.setAttribute('content', data.description); }
    const canon = document.querySelector('link[rel="canonical"]');
    if (canon && data.canonical) { canon.setAttribute('href', location.origin + data.canonical); }
    const root = document.documentElement;
    if (window.atomicdbNotation) { window.atomicdbNotation(root.dataset.notation === 'uci' ? 'uci' : 'san'); }
    if (window.atomicdbEval && root.dataset.eval === 'white') { window.atomicdbEval('white'); }
    if (window.atomicdbCsrf) { window.atomicdbCsrf(); }
    if (window.atomicdbExploreInit) { window.atomicdbExploreInit(); }
    // The multi-select bar of the new position starts hidden and unbound
    // (its old script still watched the table that was just replaced): bind
    // it, or it never shows and "Request N selected" stays at 0.
    if (window.atomicdbMultiSelect) { window.atomicdbMultiSelect(); }
    if (window.atomicdbProofUpload) { window.atomicdbProofUpload(); }
    if (window.atomicdbProofOpen) { window.atomicdbProofOpen(); }
    if (window.atomicdbLineSweep) { window.atomicdbLineSweep(); }
    if (window.atomicdbConquest) { window.atomicdbConquest(); }
    if (window.atomicdbProveHere) { window.atomicdbProveHere(); }
    if (window.atomicdbNotes) { window.atomicdbNotes(); }
    // Last: the app takes the page as the others left it.
    if (window.atomicdbPhone) { window.atomicdbPhone(); }
    loadBest();
    return true;
  }

  async function go(href, push) {
    let u = explorerUrl(href);
    if (!u || !ready()) { return false; }
    const t0 = performance.now();
    try {
      if (u.pathname.startsWith(GOTO)) {
        // A move into a position the tree does not have yet: the server
        // creates it and redirects; only the final URL is needed.
        const r = await fetch(u.href, {credentials: 'same-origin'});
        u = explorerUrl(r.url);
        if (!r.ok || !u || !u.pathname.startsWith(EXPLORE)) { location.assign(r.url || href); return true; }
      }
      const data = await load(u, false);
      if (!apply(data)) { location.assign(u.href); return true; }
      if (push) { history.pushState({av2: 1}, '', u.pathname + u.search); }
      times.push(Math.round((performance.now() - t0) * 10) / 10);
      if (times.length > 100) { times.shift(); }
    } catch (e) {
      location.assign(u.href);
    }
    return true;
  }

  // A board move always asks for the goto, which waits for the server's one
  // writer.  When the table already links the move's position, go there.
  function tableLink(href) {
    const u = explorerUrl(href);
    const uci = u && u.pathname.startsWith(GOTO) && u.pathname.split('/')[4];
    if (!uci || !/^[a-h][1-8][a-h][1-8][qrbn]?$/.test(uci)) { return href; }
    const cell = document.querySelector('main a[href] > strong[data-uci="' + uci + '"]');
    const row = cell && explorerUrl(cell.parentNode.getAttribute('href'));
    return row && row.pathname.startsWith(EXPLORE) ? row.href : href;
  }

  // The same position again, with what has landed since (multiselect.js).
  window.atomicdbRefresh = async function () {
    const at = location.href;
    const gen = window.__av2Gen;
    const u = explorerUrl(at);
    if (!u || !ready()) { return; }
    cache.delete(u.pathname + u.search);
    try {
      const data = await load(u, false);
      // Not over a move played in the meantime.
      if (location.href === at && window.__av2Gen === gen) { apply(data); }
    } catch (e) {}
  };

  // Board moves and play-a-line go through here (islands/board.rs, explore.js).
  window.atomicdbNavigate = function (href) {
    href = tableLink(href);
    return go(href, true).then(done => { if (!done) { location.assign(href); } });
  };

  document.addEventListener('click', function (e) {
    if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) { return; }
    const a = e.target.closest && e.target.closest('a[href]');
    if (!a || a.target || a.hasAttribute('download')) { return; }
    const u = explorerUrl(a.getAttribute('href'));
    if (!u || !ready()) { return; }
    e.preventDefault();
    go(u.href, true);
  });

  let hoverTimer = null;
  function prefetch(e) {
    const a = e.target.closest && e.target.closest('a[href]');
    if (!a) { return; }
    const u = explorerUrl(a.getAttribute('href'));
    // Never prefetch a goto: it writes.
    if (!u || !u.pathname.startsWith(EXPLORE)) { return; }
    clearTimeout(hoverTimer);
    hoverTimer = setTimeout(() => load(u, true).catch(() => {}), e.type === 'touchstart' ? 0 : HOVER_MS);
  }
  document.addEventListener('mouseover', prefetch, {passive: true});
  document.addEventListener('touchstart', prefetch, {passive: true});
  document.addEventListener('mouseout', () => clearTimeout(hoverTimer), {passive: true});

  history.replaceState({av2: 1}, '');
  loadBest();
  window.addEventListener('popstate', function () {
    go(location.href, false).then(done => { if (!done) { location.reload(); } });
  });
}());
