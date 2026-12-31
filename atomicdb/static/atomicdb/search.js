// The opening search of the top bar (Max, 28-Dec-2026).
//
// While a name is typed it lists the openings that match, each with its eval
// from White's side. The arrows walk the list, Enter opens the marked one, and
// "/" jumps to the box from anywhere on the page. Without a marked opening
// Enter posts the form: a name, a FEN or a PGN.
(function () {
  'use strict';

  const form = document.getElementById('nav-search');
  const box = document.getElementById('nav-search-box');
  const list = document.getElementById('nav-search-list');
  if (!form || !box || !list) return;

  let timer = 0;
  let asked = '';
  let marked = -1;

  function show(visible) {
    list.hidden = !visible;
    box.setAttribute('aria-expanded', visible ? 'true' : 'false');
    if (!visible) mark(-1);
  }

  function mark(index) {
    marked = index;
    Array.from(list.children).forEach(function (row, i) {
      row.setAttribute('aria-selected', i === index ? 'true' : 'false');
    });
    if (index < 0) box.removeAttribute('aria-activedescendant');
    else box.setAttribute('aria-activedescendant', list.children[index].id);
  }

  function part(row, name, text) {
    const span = document.createElement('span');
    span.className = 'nav-search-' + name;
    span.textContent = text;
    row.appendChild(span);
  }

  function draw(openings) {
    list.textContent = '';
    openings.forEach(function (opening, i) {
      const row = document.createElement('a');
      row.href = opening.url;
      row.id = 'nav-search-' + i;
      row.tabIndex = -1;
      row.setAttribute('role', 'option');
      part(row, 'name', opening.also ? opening.name + ' (' + opening.also + ')' : opening.name);
      part(row, 'value', opening.value);
      if (opening.line) part(row, 'line', opening.line);
      list.appendChild(row);
    });
    mark(-1);
    show(openings.length > 0 && document.activeElement === box);
  }

  function ask() {
    const typed = box.value.trim();
    if (typed === asked) {
      show(list.children.length > 0);
      return;
    }
    asked = typed;
    // A FEN or a PGN is for Enter.
    if (typed.length < 2 || typed.length > 80 || typed.includes('/')) {
      draw([]);
      return;
    }
    fetch(form.getAttribute('action') + '?q=' + encodeURIComponent(typed))
      .then(function (answer) { return answer.ok ? answer.json() : {openings: []}; })
      .then(function (body) { if (asked === typed) draw(body.openings || []); })
      .catch(function () { if (asked === typed) { asked = ''; draw([]); } });
  }

  box.addEventListener('input', function () {
    window.clearTimeout(timer);
    timer = window.setTimeout(ask, 150);
  });
  box.addEventListener('focus', ask);

  box.addEventListener('keydown', function (event) {
    const rows = list.children.length;
    if (event.key === 'Escape') {
      if (list.hidden) box.blur();
      show(false);
    } else if ((event.key === 'ArrowDown' || event.key === 'ArrowUp') && !list.hidden && rows) {
      event.preventDefault();
      const step = event.key === 'ArrowDown' ? 1 : -1;
      mark(marked < 0 ? (step > 0 ? 0 : rows - 1) : (marked + step + rows) % rows);
    } else if (event.key === 'Enter' && marked >= 0) {
      event.preventDefault();
      window.location.assign(list.children[marked].href);
    }
  });

  // A press on a row must not take the focus first: that would close the list.
  list.addEventListener('mousedown', function (event) { event.preventDefault(); });
  box.addEventListener('blur', function () { show(false); });

  document.addEventListener('keydown', function (event) {
    if (event.key !== '/' || event.ctrlKey || event.metaKey || event.altKey || event.defaultPrevented) return;
    const at = document.activeElement;
    if (at && (at.isContentEditable || /^(INPUT|TEXTAREA|SELECT)$/.test(at.tagName))) return;
    if (!box.offsetParent) {
      // On a phone the box is in the closed menu.
      const toggle = document.getElementById('nav-toggle');
      if (toggle) toggle.click();
    }
    event.preventDefault();
    box.focus();
    box.select();
  });
}());
