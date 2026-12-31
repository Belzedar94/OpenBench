// "Search here": the workers' engine in the visitor's own browser (jean_heibig
// and Max, 29-Dec-2026).  prove-here.js draws the line under the buttons; this
// file does the search the way a worker does (Client/atomicdb_worker.py): it
// queues the search of the position, takes that one, says once a minute that it
// is alive, and brings the result.  The doors are the workers' own, with the
// session of the page instead of a password.  `search.work` is the worker of the
// page "Run a worker" (browser-worker.js): one search after another.
(function () {
  'use strict';
  // The engine's build has eight threads at most.
  const THREADS = Math.min(8, Math.max(1, Math.floor((navigator.hardwareConcurrency || 2) / 2)));
  const HASH = 128;
  // `browser-`: a closed page is no computer that stopped (av2-projection).
  const WHO = {machine: 'browser-' + hex(4), worker_build: 2026123199, threads: THREADS, hash: HASH, os: 'browser'};
  // Any mate ends the search, for either side, as in the worker.
  const MATE_STOP_MOVES = 250;
  const TRAIL_FIRST_NODES = 8e6;
  // The biggest search that `work` takes: a few minutes on a slow computer.
  const WORK_NODES = 128e6;
  let engine = null;                // {worker, engine_sha, net_sha, line, broken}
  let held = null;                  // the lease, while there is one

  function hex(bytes) {
    return Array.from(crypto.getRandomValues(new Uint8Array(bytes)), x => x.toString(16).padStart(2, '0')).join('');
  }

  // ------------------------------------------------------------ the engine's words

  // `_read_search` and `last_complete_iteration` of the worker: the result is
  // the last whole group of lines without a bound; the reasons are there.
  function reader(white, budget, got) {
    const groups = [];
    Object.assign(got, {nodes: 0, best: null, trail: []});
    let point = TRAIL_FIRST_NODES;
    got.add = function (line) {
      const n = / nodes (\d+)/.exec(line);
      if (n) {
        got.nodes = Math.max(got.nodes, +n[1]);
        for (; +n[1] >= point && point < budget; point *= 2) {
          if (got.best) { got.trail.push([point / 1e6].concat(got.best)); }
        }
      }
      const m = /^info depth (\d+) seldepth \d+ multipv (\d+) score (cp|mate) (-?\d+)(.*?) pv (.+)/.exec(line);
      if (!m) { return; }
      const at = +m[2];
      const pv = m[6].trim().split(/\s+/);
      const bound = /\b(?:lower|upper)bound\b/.test(m[5]);
      const value = white ? +m[4] : -m[4];
      const entry = {move: pv[0], pv: pv, eval_cp: null, mate: null, raw: line.trim().replace(/ hashfull \d+/, '$& hash ' + HASH + 'MB')};
      if (m[3] === 'cp') {
        entry.eval_cp = Math.max(-9500, Math.min(9500, value));
      } else {
        entry.mate = value;
        entry.eval_cp = (10000 - Math.abs(value)) * (value > 0 ? 1 : -1);
      }
      if (at === 1 && !bound) {
        got.best = (entry.mate === null ? ['cp', entry.eval_cp] : ['mate', entry.mate]).concat(pv[0]);
      }
      const last = groups[groups.length - 1];
      if (!last || at <= last[last.length - 1].at) { groups.push([]); }
      groups[groups.length - 1].push({at: at, bound: bound, entry: entry});
    };
    got.lines = function () {
      const out = group => group.map(x => x.entry);
      const ordered = groups.filter(g => g.every((x, i) => x.at === i + 1));
      let prefix = [];
      for (let i = ordered.length - 1; i >= 0 && !prefix.length; i--) {
        const cut = ordered[i].findIndex(x => x.bound);
        prefix = cut < 0 ? ordered[i] : ordered[i].slice(0, cut);
      }
      if (prefix.length && prefix[0].entry.mate !== null) { return out(prefix); }
      const clean = ordered.filter(g => !g.some(x => x.bound));
      if (!clean.length) { return out(prefix); }
      const full = Math.max(...ordered.map(g => g.length));
      const whole = clean.filter(g => g.length === full);
      return out((whole.length ? whole : clean).pop());
    };
    return got;
  }

  // ------------------------------------------------------------ the engine

  async function loaded(base, r) {
    if (engine) { return engine; }
    const a = await fetch(base + 'manifest.json', {cache: 'no-cache'});
    if (!a.ok) { throw new Error('HTTP ' + a.status); }
    const manifest = await a.json();
    const net = manifest.referenceNetwork;
    if (r.halted) { throw new Error('stopped'); }
    return new Promise(function (yes, no) {
      const e = {
        worker: new Worker(base + 'atomic-stockfish.worker.js', {type: 'module'}),
        engine_sha: manifest.artifacts.find(x => x.name.endsWith('.wasm')).sha256,
        net_sha: net.sha256, line: null, broken: no};
      const fail = function (why) {
        if (engine === e) { engine = null; }
        e.worker.terminate();
        if (e.broken) { e.broken(new Error(why)); }
      };
      r.halt = () => fail('stopped');
      e.close = () => fail('closed');
      e.worker.onerror = function (event) {
        event.preventDefault();
        fail(event.message || 'the worker did not start');
      };
      e.worker.onmessage = function (m) {
        const d = m.data;
        if (d.type === 'line') { if (e.line) { e.line(d.line); } }
        else if (d.type === 'downloadProgress') { r.share = Math.min(1, d.loaded / net.bytes); }
        else if (d.type === 'ready') { engine = e; e.broken = null; yes(e); }
        else if (d.type === 'error' && (d.fatal || engine !== e)) { fail(d.message); }
      };
      e.worker.postMessage({
        type: 'initialize', networkUrl: base + net.name, expectedSha256: net.sha256,
        threads: THREADS, hashMiB: HASH, multiPv: 1});
    });
  }

  function run(e, task, read) {
    const go = 'go nodes ' + task.budget_nodes + (task.improve ? '' : ' mate ' + MATE_STOP_MOVES)
      + (task.searchmoves && task.searchmoves.length ? ' searchmoves ' + task.searchmoves.join(' ') : '');
    return new Promise(function (yes, no) {
      e.broken = no;
      e.line = function (line) {
        if (line.startsWith('bestmove')) { yes(); return; }
        read.add(line);
      };
      for (const command of ['setoption name AtomicDB Eval Scale value true', 'ucinewgame',
        'setoption name MultiPV value ' + task.multipv, 'position fen ' + task.fen, go]) {
        e.worker.postMessage({type: 'command', command: command});
      }
    }).finally(function () { e.line = e.broken = null; });
  }

  // ------------------------------------------------------------ the site's doors

  function token() {
    const field = document.querySelector('[name=csrfmiddlewaretoken]');
    return field ? field.value : '';
  }

  async function door(path, fields) {
    const a = await fetch('/atomicdb/' + path, {
      method: 'POST', credentials: 'same-origin', headers: {'X-CSRFToken': token()}, body: new URLSearchParams(fields)});
    const said = await a.json().catch(() => ({}));
    if (a.ok) { return said; }
    const why = new Error(a.status === 403 ? 'your session has ended' : said.error || said.status || 'HTTP ' + a.status);
    why.status = a.status;
    throw why;
  }

  const giveBack = () => ({machine: WHO.machine, leases: JSON.stringify([held])});

  async function release() {
    if (!held) { return; }
    const fields = giveBack();
    held = null;
    await door('api/release', fields).catch(() => {});    // else it comes back after four minutes
  }

  // A page that is closed gives its search back to the queue.
  window.addEventListener('pagehide', function () {
    if (held) { navigator.sendBeacon('/atomicdb/api/release', new URLSearchParams(Object.assign(giveBack(), {csrfmiddlewaretoken: token()}))); }
  });

  // Again while the site is busy or restarts, or the connection is gone for a
  // moment; `over` ends it.
  async function patient(path, fields, wait, over) {
    for (; ; wait *= 2) {
      try { return await door(path, fields); } catch (error) {
        if ((error.status && error.status !== 503) || wait > 80 || over()) { throw error; }
      }
      await new Promise(next => setTimeout(next, wait * 1000));
    }
  }

  // The answers of the "Search" button's door after which a search waits.
  const WAITS = ['queued', 'already-queued', 'moved-to-front', 'already-requested'];

  function request(r, over) {
    return patient('request/' + r.key + '/', {
      expect: parseFloat(r.depth) * (r.depth.endsWith('B') ? 1e9 : 1e6),
      route: new URL(r.url, location).searchParams.get('play') || ''}, 1, over);
  }

  // ------------------------------------------------------------ one search

  // `r`: the search of prove-here.js, which draws it once a second.  Sets its
  // `phase`, `share`, `nodes`, `budget`, `best`, and `halt`, the way to end it.
  async function search(r, b) {
    const e = await loaded(b.dataset.engine, r);
    let stopped = false;
    r.halt = () => { stopped = true; };
    const asked = await request(r, () => stopped);
    if (!WAITS.includes(asked.status)) { r.phase = 'old'; return; }
    if (stopped) { r.phase = 'back'; return; }
    const task = (await lease(e, {only: r.key}, 80, () => true)).task;
    if (!task) { r.phase = 'taken'; return; }
    if (stopped || task.fen !== r.fen) { await release(); r.phase = 'back'; return; }
    await play(r, e, task);
  }

  const shas = e => ({engine_sha: e.engine_sha, net_sha: e.net_sha});

  async function lease(e, which, wait, over) {
    const got = await patient('api/lease', Object.assign({lease_session: hex(16)}, which, WHO, shas(e)), wait, over);
    const task = got.tasks && got.tasks[0];
    if (task) { held = {task_id: task.id, lease_token: task.lease_token}; }
    return {task: task, stop: got.stop};
  }

  async function play(r, e, task) {
    let why = '';                   // the search was ended before its time
    const read = reader(task.fen.split(' ')[1] === 'w', task.budget_nodes, r);
    r.budget = task.budget_nodes;
    r.since = performance.now();
    r.phase = 'run';
    // A heartbeat's answer may come after its search, when the engine already
    // runs another one.
    let running = true;
    const end = function (reason) {
      if (!running) { return; }
      why = why || reason;
      e.worker.postMessage({type: 'command', command: 'stop'});
    };
    r.halt = () => end('stopped');
    const beat = setInterval(function () {
      const nps = Math.round(1000 * read.nodes / (performance.now() - r.since));
      door('api/heartbeat', Object.assign({nps: nps}, r.age ? {age: r.age()} : {}, WHO, held)).then(
        a => { if (a.stop) { r.told = true; end('stopped'); } },
        error => { if (error.status === 409) { end('lost'); } });
    }, 60000);
    try {
      await run(e, task, read);
    } catch (error) { await release(); throw error; } finally {
      running = false;
      clearInterval(beat);
    }
    const lines = read.lines();
    r.ms = performance.now() - r.since;
    if (why === 'lost') { held = null; r.phase = 'taken'; return; }
    if (why || !lines.length) { await release(); r.phase = 'back'; return; }
    r.phase = 'save';
    try {
      await patient('api/submit', Object.assign({
        machine: WHO.machine, lines: JSON.stringify(lines), elapsed: (r.ms / 1000).toFixed(2), nodes: read.nodes,
        searchmoves: (task.searchmoves || []).join(' '), trail: JSON.stringify(read.trail)}, shas(e), held), 5, () => false);
    } finally { held = null; }
    r.best = lines[0].mate === null ? ['cp', lines[0].eval_cp] : ['mate', lines[0].mate];
    r.phase = 'searched';
  }

  // One search after another, the ones a browser can finish, until `w.stop()`.
  // `w.job` is the search of the moment; `w.done`, `w.nodes` and `w.mates` count.
  search.work = async function (w, base) {
    let over = false, failed = 0;
    // The Stop of the workers page is for what began before it.
    const since = performance.now(), age = () => Math.floor((performance.now() - since) / 1000);
    w.stop = function () {
      over = true;
      if (w.job && w.job.halt) { w.job.halt(); }
    };
    const pause = async function (seconds) {
      for (; seconds > 0 && !over; seconds--) { await new Promise(next => setTimeout(next, 1000)); }
    };
    while (!over) {
      const r = w.job = {phase: 'load', share: 0, nodes: 0, budget: 0, best: null, age: age};
      try {
        const e = await loaded(base, r);
        r.halt = null;
        r.phase = 'ask';
        const {task, stop} = await lease(e, {max_budget: WORK_NODES, age: age()}, 1, () => over);
        if (stop) { w.why = 'stopped on the workers page'; break; }
        if (!task) { r.phase = 'idle'; await pause(30); continue; }
        if (over) { await release(); break; }
        r.fen = task.fen;
        await play(r, e, task);
        if (r.told) { w.why = 'stopped on the workers page'; break; }
        if (r.phase === 'back' && !over) { throw new Error('the engine found no move'); }
        failed = 0;
        if (r.phase === 'searched') {
          w.done += 1;
          w.nodes += r.nodes;
          if (r.best[0] === 'mate') { w.mates += 1; }
        }
      } catch (error) {
        if (over) { break; }
        // A busy site is asked again for as long as it takes; an engine that
        // ends three times in a row, or a session that ended, is the end.
        const site = error.status ? error.status >= 500 || error.status === 409 : error instanceof TypeError;
        if (!site && (error.status || ++failed === 3)) { throw error; }
        r.phase = 'idle';
        await pause(site ? 60 : 5);
      }
    }
  };

  // The memory goes to provari when that one starts.
  search.close = () => { if (engine) { engine.close(); } };
  search.reader = reader;
  window.atomicdbSearchHere = search;
}());