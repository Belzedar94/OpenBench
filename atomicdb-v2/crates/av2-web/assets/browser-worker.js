// "Run a worker", in the browser (Max, 29-Dec-2026): the page does one search
// after another for the account that is signed in, until Stop or until it is
// closed.  search-here.js has the engine and the site's doors; this file draws
// the box: the position of the moment, how far its search is, and the count.
(function () {
  'use strict';
  const KNOWN = 'atomicdb-engine-here';
  const START = 'rnbqkbnr/pppppppp/8/8/8/8/PPPPPPPP/RNBQKBNR w KQkq - 0 1';
  const box = document.getElementById('browserwork');
  if (!box) { return; }
  const base = box.dataset.engine;
  let w = null, asking = false, ticking = 0, shown = '', place = '';

  function el(tag, css, text) {
    const e = document.createElement(tag);
    if (css) { e.className = css; }
    if (text !== undefined) { e.textContent = text; }
    return e;
  }

  function button(text, click, css) {
    const e = el('button', css || 'reqbtn', text);
    e.type = 'button';
    e.addEventListener('click', click);
    return e;
  }

  function board(fen) {
    const b = el('a', 'cq-board');
    const men = fen.split(' ')[0].split('/').flatMap(r => [...r].flatMap(c => (/\d/.test(c) ? Array(+c).fill('') : [c])));
    men.forEach(function (c, i) {
      const s = el('span', (i + (i >> 3)) % 2 ? 'd' : 'l');
      if (c) {
        const img = el('img');
        img.src = '/static/atomicdb/pieces/' + (c === c.toUpperCase() ? 'w' : 'b') + c.toUpperCase() + '.svg';
        img.alt = '';
        s.append(img);
      }
      b.append(s);
    });
    b.title = 'Open this position';
    // The site's key of a position: its FEN without the two counters.
    const words = new TextEncoder().encode(fen.split(' ').slice(0, 4).join(' ') + ' 0 1');
    crypto.subtle.digest('SHA-256', words).then(function (sum) {
      b.href = '/atomicdb/explore/' + Array.from(new Uint8Array(sum), x => x.toString(16).padStart(2, '0')).join('') + '/';
      b.target = '_blank';
    });
    return b;
  }

  function score(best) {
    const n = Math.abs(best[1]);
    return (best[1] < 0 ? '\u2212' : '+') + (best[0] === 'mate' ? 'M' + n : (n / 100).toFixed(2));
  }

  function size(n) { return n >= 1e9 ? (n / 1e9).toFixed(1) + 'B' : Math.round(n / 1e6) + 'M'; }

  function known() { try { return localStorage.getItem(KNOWN) === base; } catch (error) { return false; } }

  async function start() {
    asking = false;
    const mine = w = {done: 0, mates: 0, nodes: 0, job: null, why: '', on: true, stopping: false};
    ticking = setInterval(draw, 1000);
    const work = window.atomicdbSearchHere.work(mine, base);
    draw();
    try { await work; } catch (error) { mine.why = error.message; }
    mine.on = false;
    clearInterval(ticking);
    draw();
    if (mine.done) { rank(); }
  }

  // The reader's own row is always on the page of the contributors.
  async function rank() {
    try {
      const page = await (await fetch('/atomicdb/contributors/', {cache: 'no-store'})).text();
      const mine = new DOMParser().parseFromString(page, 'text/html').querySelector('.lead-row.mine > span');
      place = mine ? '#' + mine.textContent.trim() : '';
    } catch (error) { place = ''; }
    if (w && !w.on) { draw(); }
  }

  function count(n, one, many) { return n.toLocaleString('en-US') + ' ' + (n === 1 ? one : many); }

  function draw() {
    const side = el('div', 'bw-side'), line = el('p');
    const job = w && w.on ? w.job : null;
    if (!job) {
      if (w) {
        line.append(w.why ? w.why[0].toUpperCase() + w.why.slice(1) : 'Stopped');
        side.append(line);
      }
      if (asking) {
        side.append(el('p', '', 'Downloads ' + box.dataset.emb + ' MB, only once'), button('Start', start, 'reqbtn main bw-start'),
          button('Cancel', function () { asking = false; draw(); }));
      } else {
        side.append(button(w ? 'Start again' : 'Start', function () {
          if (known()) { start(); return; }
          asking = true;
          draw();
        }, 'reqbtn main bw-start'));
      }
    } else {
      if (job.phase !== 'load' && !known()) { try { localStorage.setItem(KNOWN, base); } catch (error) { /* asks again */ } }
      const running = job.phase === 'run' || job.phase === 'save' || job.phase === 'searched';
      line.append(w.stopping ? 'Stopping' : job.phase === 'load' ? 'Loading the engine ' : running ? 'Searching ' : 'Waiting for a position');
      if (!w.stopping && job.phase === 'load') { line.append(el('b', '', Math.round(100 * job.share) + '%')); }
      if (!w.stopping && running) {
        line.append(el('b', '', Math.min(100, Math.floor(100 * job.nodes / job.budget)) + '%'), ' of ' + size(job.budget));
        if (job.best) { line.append(', ', el('b', '', score(job.best))); }
      }
      side.append(line);
      if (!w.stopping) { side.append(button('Stop', function () { w.stopping = true; w.stop(); draw(); })); }
    }
    if (w && w.done) {
      const sum = el('p', 'bw-sum');
      sum.append(el('b', '', count(w.done, 'position', 'positions')), ' searched, ', el('b', '', count(w.mates, 'mate', 'mates')), ' found');
      if (!w.on && place) {
        const a = el('a', '', 'You are ' + place + ' in the last 24 hours');
        a.href = '/atomicdb/contributors/';
        sum.append(el('br'), a);
      }
      side.append(sum);
    }
    show(job ? job.fen : '', side);
  }

  // The board is made again only for another position, and stays between two.
  function show(fen, side) {
    const old = box.querySelector('.cq-board');
    fen = fen || shown || START;
    box.replaceChildren(fen === shown && old ? old : board(fen), side);
    shown = fen;
  }

  if (!window.crossOriginIsolated || !window.WebAssembly) {
    box.replaceChildren(el('p', 'dim', 'This browser cannot run it.'));
  } else if (document.querySelector('.identity-user')) {
    draw();
  } else {
    const side = el('div', 'bw-side'), a = el('a', 'reqbtn main bw-start', 'Sign in to start');
    a.href = '/login/?next=' + location.pathname;
    side.append(a);
    show('', side);
  }
}());
