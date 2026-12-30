// "Prove here": provari in the visitor's own browser (jean_heibig; the line
// is Max's design, 29-Dec-2026).  One line under the buttons that changes:
// start, running, done.  Nothing loads before the click.
//
// "Search here", on the same line, is the workers' engine (search-here.js):
// one of the two runs at a time.
//
// The search belongs to the window, not to the position on the page: it goes
// on while the visitor walks through the tree (explore-nav.js), and the line
// then says which position it is about.  It takes half of the cores.  A proof
// goes through the door of the uploaded files, which checks all of it.  After
// one, "Prove the next one" goes on by itself through the shown wins that the
// site hands out, until Stop (Max, 30-Dec-2026).
//
// provari's worker (web/worker.js of its release) answers one request at a
// time and is stopped through a shared word, so the page has to be
// cross-origin isolated (server.rs `isolated`).  Where the browser does not
// have that, the line stays hidden.
(function () {
  'use strict';
  const SECONDS = 3600;
  const THREADS = Math.max(1, Math.floor((navigator.hardwareConcurrency || 2) / 2));
  // A quarter of the memory; Chrome tells it in GB, and never more than 8.
  const MEMORY = Math.min(2048, Math.max(256, (navigator.deviceMemory || 4) * 256));
  let engine = null;                // {worker, stop, asked, last, channel}
  let run = null;                   // the search, and how it ended
  let chain = null;                 // {tried, proved} while it goes from one to the next
  let ended = null;                 // the same after its end, and why
  let clicks = 0;                   // what was begun, so an older one knows that it is over
  let ticking = null;
  let asking = null;                // {key, kind}: a click that waits for a yes to the download

  // ------------------------------------------------------------ the worker

  function shut(e, why) {
    if (engine === e) { engine = null; }
    e.worker.terminate();
    if (e.channel) { e.channel.close(); }
    e.asked.forEach(a => a.no(new Error(why)));
    e.asked.clear();
  }

  function begin(base, manifest) {
    const e = {
      worker: new Worker(base + manifest.worker),
      stop: new Int32Array(new SharedArrayBuffer(4)),
      asked: new Map(),
      last: 0,
      channel: null};
    e.worker.onmessage = function (m) {
      const d = m.data;
      if (d.loading !== undefined) {
        if (run && run.phase === 'load' && d.share) { run.share = d.share; draw(); }
      } else if (d.progress !== undefined) {
        if (run) { run.nodes = d.progress.nodes; }
      } else if (e.asked.has(d.id)) {
        const a = e.asked.get(d.id);
        e.asked.delete(d.id);
        if (d.error === undefined) { a.yes(d.result); } else {
          a.no(new Error(d.error));
          if (d.fatal) { shut(e, d.error); }
        }
      }
    };
    e.worker.onerror = function (event) {
      event.preventDefault();
      shut(e, event.message || 'the worker did not start');
    };
    return e;
  }

  function ask(e, request) {
    return new Promise(function (yes, no) {
      const id = ++e.last;
      e.asked.set(id, {yes: yes, no: no});
      e.worker.postMessage(Object.assign({id: id}, request));
    });
  }

  async function loaded(base, r) {
    if (engine) { return engine; }
    const a = await fetch(base + 'manifest.json', {cache: 'no-cache'});
    if (!a.ok) { throw new Error('HTTP ' + a.status); }
    const manifest = await a.json();
    if (run !== r) { throw new Error('stopped'); }
    const e = engine = begin(base, manifest);
    const up = await ask(e, {type: 'load', base: base, manifest: manifest, game: 'atomic', search: true, stop: e.stop.buffer});
    // A thread that fails cannot say it through the busy worker.
    e.channel = new BroadcastChannel(up.channel);
    e.channel.onmessage = m => shut(e, String(m.data));
    return e;
  }

  // ------------------------------------------------------------ the search

  // The first click on this computer says how much it downloads and asks
  // (Max, 30-Dec-2026); later the files are in the browser's cache.
  const KNOWN = {prove: 'atomicdb-provari-here', search: 'atomicdb-engine-here'};
  function known(kind, base) {
    try { return localStorage.getItem(KNOWN[kind]) === base; } catch (error) { return false; }
  }

  function press(kind, b) {
    if (known(kind, kind === 'search' ? b.dataset.engine : b.dataset.base)) { begun(kind, b); return; }
    asking = {key: b.dataset.key, kind: kind};
    draw();
  }

  function begun(kind, b) {
    asking = null;
    if (kind === 'search') { search(b); } else { start(b); }
  }

  async function search(b) {
    const r = run = {
      kind: 'search', base: b.dataset.engine, key: b.dataset.key, fen: b.dataset.fen, depth: b.dataset.search,
      url: location.pathname + location.search,
      phase: 'load', share: 0, nodes: 0, budget: 0, ms: 0, since: performance.now(), stopped: false};
    chain = ended = null;
    clicks += 1;
    if (engine) { shut(engine, 'closed'); }
    if (!ticking) { ticking = setInterval(tick, 1000); }
    draw();
    try {
      await window.atomicdbSearchHere(r, b);
    } catch (error) {
      if (run !== r) { return; }
      r.phase = 'fail';
      r.why = error.message;
      r.said = !!error.status;
    }
    draw();
  }

  function start(b) {
    chain = ended = null;
    clicks += 1;
    return prove(b.dataset.base, {
      key: b.dataset.key, fen: b.dataset.fen, white: b.dataset.attacker !== 'black',
      signed: b.dataset.signed === '1', url: location.pathname + location.search, seconds: SECONDS});
  }

  async function onwards(b) {
    const base = b.dataset.base, click = ++clicks;
    const mine = chain = {tried: 0, proved: 0, why: ''};
    let after = '', unsaved = false;
    ended = null;
    draw();
    while (chain === mine) {
      const win = await patient('prove-next', () => new URLSearchParams({after: after}), () => chain === mine);
      if (chain !== mine) { break; }
      if (!win.fen) {
        mine.over = !win.reason;
        mine.why = win.reason || 'No more to prove for now';
        break;
      }
      const r = await prove(base, {
        key: win.key, fen: win.fen, white: win.attacker !== 'black', signed: true,
        url: '/atomicdb/explore/' + win.key + '/', seconds: win.seconds, chain: mine});
      after = win.key;
      if (r.phase === 'saved') { mine.proved += 1; }
      if (r.phase === 'saved' || (r.phase === 'none' && !r.stopped)) { mine.tried += 1; continue; }
      mine.why = r.phase === 'fail' ? 'provari ended with an error' : r.why || '';
      unsaved = r.phase === 'won';
      break;
    }
    if (click !== clicks) { return; }
    chain = null;
    // A proof that did not reach the site stays on the line, to save it again
    // or to download it.
    if (!unsaved && (mine.tried || mine.why)) { ended = mine; }
    draw();
  }

  async function prove(base, what) {
    if (window.atomicdbSearchHere) { window.atomicdbSearchHere.close(); }
    const r = run = Object.assign({
      kind: 'prove', base: base, phase: 'load', share: 0, nodes: 0, ms: 0, since: performance.now(), stopped: false}, what);
    if (!ticking) { ticking = setInterval(tick, 1000); }
    draw();
    try {
      const e = await loaded(r.base, r);
      if (run !== r) { return r; }
      Atomics.store(e.stop, 0, 0);
      r.phase = 'run';
      r.since = performance.now();
      draw();
      let got = null;
      for (let mb = MEMORY; !got; mb /= 2) {
        try {
          got = await ask(e, {type: 'prove', request: {
            fen: r.fen, attacker: r.white ? 'white' : 'black', seconds: r.seconds,
            memory_mb: mb, threads: THREADS, progress: 1}});
        } catch (error) {
          // Less memory, where the browser does not give that much.
          if (mb <= 256 || !/cannot give a search/.test(error.message)) { throw error; }
        }
      }
      r.ms = performance.now() - r.since;
      r.nodes = got.nodes;
      if (!got.found) { r.phase = 'none'; } else {
        r.mate = got.mate;
        r.proof = got.proof;
        r.phase = 'won';
        if (r.signed) { await save(r); }
      }
    } catch (error) {
      if (run !== r) { return r; }
      r.phase = 'fail';
      r.why = error.message;
    }
    draw();
    return r;
  }

  function stop() {
    const waiting = chain && (!run || run.chain !== chain);
    chain = null;
    if (!run || waiting) { draw(); return; }
    if (run.kind === 'search') {
      const r = run;
      r.stopped = r.halted = true;
      if (r.phase === 'load') { run = null; }
      if (r.halt) { r.halt(); }
    } else if (run.phase === 'load') {
      run = null;
      if (engine) { shut(engine, 'stopped'); }
    } else if (engine && run.phase === 'run') {
      run.stopped = true;
      Atomics.store(engine.stop, 0, 1);
    }
    draw();
  }

  async function save(r) {
    r.phase = 'save';
    r.why = '';
    draw();
    const body = function () {
      const f = new FormData();
      f.append('fen', r.fen);
      f.append('proof', new Blob([r.proof]), 'browser.pvr');
      return f;
    };
    const reply = await patient('proof', body, () => !!chain && chain === r.chain);
    if (reply.status === 'accepted') { r.phase = 'saved'; return; }
    r.phase = 'won';
    r.why = reply.reason || reply.error || 'server error';
  }

  // The site's answer; while `waits()`, a busy site is asked again.
  async function patient(door, body, waits) {
    for (let tries = 1; ; tries++) {
      const field = document.querySelector('[name=csrfmiddlewaretoken]');
      let reply = null, busy = 0;
      try {
        const a = await fetch('/atomicdb/api/' + door, {
          method: 'POST', credentials: 'same-origin',
          headers: {'X-CSRFToken': field ? field.value : ''}, body: body()});
        if (a.status === 403) { return {reason: 'your session has ended'}; }
        reply = await a.json().catch(() => null);
        if ([429, 502, 503, 504].includes(a.status)) { busy = Number(a.headers.get('Retry-After')) || 30; }
      } catch (error) {
        reply = {reason: 'network error'};
        busy = 30;
      }
      if (!busy || tries === 10) { return reply || {reason: 'server error'}; }
      for (let s = Math.min(busy, 60); s > 0 && waits(); s--) { await new Promise(yes => setTimeout(yes, 1000)); }
      if (!waits()) { return reply || {reason: 'server error'}; }
    }
  }

  // -------------------------------------------------------------- the line

  function clock(ms) {
    const s = Math.floor(ms / 1000);
    const two = n => String(n).padStart(2, '0');
    return (s >= 3600 ? Math.floor(s / 3600) + ':' + two(Math.floor(s / 60) % 60) : Math.floor(s / 60)) + ':' + two(s % 60);
  }

  function count(n) {
    const [by, unit] = n >= 1e9 ? [1e9, 'B'] : n >= 1e6 ? [1e6, 'M'] : [1e3, 'k'];
    const x = n / by;
    return (x < 10 && unit === 'B' ? x.toFixed(1) : Math.floor(x)) + unit + ' nodes';
  }

  function el(tag, text, css) {
    const e = document.createElement(tag);
    e.textContent = text;
    if (css) { e.className = css; }
    return e;
  }

  function button(text, title, click) {
    const e = el('button', text, 'reqbtn');
    e.type = 'button';
    if (title) { e.title = title; }
    e.addEventListener('click', click);
    return e;
  }

  function pawns(best) {
    const n = Math.abs(best[1]);
    return (best[1] < 0 ? '\u2212' : '+') + (best[0] === 'mate' ? 'M' + n : (n / 100).toFixed(2));
  }

  // The line while the engine searches, and after it.
  function searched(r, out, where, here, again) {
    const show = () => button('Show it', '', function () {
      run = null;
      if (window.atomicdbRenew) { window.atomicdbRenew(); } else { location.reload(); }
    });
    if (r.phase === 'run' || r.phase === 'save') {
      const part = Math.min(100, Math.floor(100 * r.nodes / r.budget));
      out.push(el('span', r.stopped ? 'Stopping' : 'Searching'));
      where();
      if (r.best) { out.push(el('b', pawns(r.best))); }
      out.push(el('span', r.phase === 'save' ? 'sending it' : part + '% of ' + count(r.budget), 'dim'));
      if (r.phase === 'run' && !r.stopped) { out.push(button('Stop', '', stop)); }
    } else if (r.phase === 'searched') {
      out.push(el('span', 'Searched'));
      where();
      out.push(el('b', pawns(r.best)), el('span', 'saved', 'dim'));
      if (here) { out.push(show()); } else { again(); }
    } else if (r.phase === 'old' && here) {
      out.push(el('span', 'The site has a newer search', 'dim'), show());
    } else {
      const why = el('span', r.phase === 'taken' ? 'A worker is searching it already'
        : r.phase === 'old' ? 'The site had a newer search'
        : r.phase === 'back' ? 'Stopped. A worker will search it'
        : r.said ? 'Not searched: ' + r.why : 'The engine did not finish', 'dim');
      if (r.why) { why.title = r.why; }
      out.push(why);
      again();
    }
  }

  function draw() {
    const b = document.getElementById('provehere');
    if (!b) { return; }
    const open = b.dataset.open === '1';
    const r = run;
    const here = !!r && r.key === b.dataset.key;
    const busy = !!r && ['load', 'run', 'save'].includes(r.phase);
    const side = x => x.white ? 'White' : 'Black';
    const out = [];
    const again = b.dataset.base ? [text => button(text, 'provari looks for a proof that ' + (b.dataset.attacker === 'black' ? 'Black' : 'White')
      + ' wins, on this computer, with half of its cores', () => press('prove', b))] : [];
    if (b.dataset.search && window.atomicdbSearchHere) {
      again.push(() => button('Search here', 'the engine searches this position for ' + b.dataset.search
        + ' nodes on this computer, with half of its cores, and the site keeps the result', () => press('search', b)));
    }
    const go = text => again.map(one => one(text));
    const onward = () => b.dataset.next ? [button('Prove the next one', 'goes on from one shown win to the next until you press Stop',
      () => { onwards(b); })] : [];
    const tally = c => c.proved + ' of ' + c.tried + ' proved';
    // The position the line is about, when it is not the one on the page.
    const where = () => {
      if (here) { return; }
      const a = el('a', 'another position');
      a.href = r.url;
      out.push(a);
    };
    if (r && r.phase === 'run' && !r.kept) {
      r.kept = true;
      try { localStorage.setItem(KNOWN[r.kind], r.base); } catch (error) { /* asks again */ }
    }
    if (!busy && open && asking && asking.key === b.dataset.key) {
      const kind = asking.kind;
      out.push(el('span', 'Downloads ' + (kind === 'search' ? b.dataset.emb : b.dataset.mb) + ' MB, only once'),
        button('Start', '', () => begun(kind, b)), button('Cancel', '', () => { asking = null; draw(); }));
    } else if (chain && (!r || r.chain !== chain)) {
      out.push(el('span', 'Asking the site for the next one'), button('Stop', '', stop));
    } else if (chain) {
      out.push(el('span', r.phase === 'load' ? 'Loading provari' : 'Proving'));
      where();
      out.push(el('b', r.phase === 'load' ? Math.round(100 * r.share) + '%' : clock(r.ms || performance.now() - r.since)));
      if (chain.tried) { out.push(el('span', tally(chain), 'dim')); }
      out.push(button('Stop', '', stop));
    } else if (ended && !busy) {
      const said = ended.why || 'stopped';
      out.push(el('span', said[0].toUpperCase() + said.slice(1)));
      if (ended.tried) { out.push(el('b', tally(ended))); }
      if (!ended.over) { out.push(...onward()); }
      if (open) { out.push(...go('Prove here')); }
    } else if (!r) {
      out.push(el('span', 'On this computer'), ...go('Prove here'));
    } else if (r.phase === 'load') {
      out.push(el('span', r.kind === 'search' ? 'Loading the engine' : 'Loading provari'),
        el('b', Math.round(100 * r.share) + '%'), button('Stop', '', stop));
    } else if (r.kind === 'search') {
      searched(r, out, where, here, () => { if (open) { out.push(...go('Prove here')); } });
    } else if (r.phase === 'run') {
      out.push(el('span', r.stopped ? 'Stopping' : 'Proving'));
      where();
      out.push(el('b', clock(performance.now() - r.since)));
      if (r.nodes >= 1000) { out.push(el('span', count(r.nodes), 'dim')); }
      if (!r.stopped) { out.push(button('Stop', '', stop)); }
    } else if (r.phase === 'fail') {
      const why = el('span', 'provari does not run in this browser', 'dim');
      why.title = r.why;
      out.push(why);
      if (open) { out.push(...go('Try again')); }
    } else if (r.phase === 'none') {
      out.push(el('span', r.stopped ? 'Stopped' : 'No win found'));
      where();
      out.push(el('b', clock(r.ms)), el('span', count(r.nodes), 'dim'), ...onward());
      if (open && !(here && !r.stopped && b.dataset.next)) { out.push(...go('Prove here')); }
    } else {
      out.push(el('span', side(r) + ' wins'), el('b', (r.white ? '+M' : '\u2212M') + r.mate));
      where();
      if (r.phase === 'save') { out.push(el('span', 'the site is checking it', 'dim')); }
      else if (r.phase === 'saved') {
        out.push(el('span', 'checked and saved', 'dim'));
        if (here && open) { out.push(button('Show it', '', () => location.reload())); }
        out.push(...onward());
      } else {
        out.push(el('span', r.signed ? 'not saved: ' + r.why : 'sign in to save it', 'dim'));
        if (r.signed) { out.push(button('Save again', '', () => save(r).then(draw))); }
        const file = el('a', 'Download the proof');
        file.href = r.file || (r.file = URL.createObjectURL(new Blob([r.proof])));
        file.download = r.key.slice(0, 12) + '-M' + r.mate + '.pvr';
        out.push(file);
      }
      if (open && !here && !busy) { out.push(...go('Prove here')); }
    }
    b.replaceChildren(...out);
    b.hidden = !(open || busy || chain || ended || (r && !here));
  }

  function tick() {
    const search = run && run.kind === 'search' && ['load', 'save'].includes(run.phase);
    if (run && (run.phase === 'run' || search)) { draw(); }
    else if (!run || (run.phase !== 'load' && run.phase !== 'save')) { clearInterval(ticking); ticking = null; }
  }

  window.atomicdbProveHere = function () {
    const b = document.getElementById('provehere');
    if (!b || !window.crossOriginIsolated || !window.WebAssembly) { return; }
    draw();
  };
}());
window.atomicdbProveHere();
