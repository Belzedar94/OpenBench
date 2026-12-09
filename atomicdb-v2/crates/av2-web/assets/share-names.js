// Account settings: complete the last account name typed in a share field
// (seaside_cliff, 9-Dec-2026).  The fields hold comma separated names, so
// the shared datalist is rebuilt on each keystroke with the text already
// typed plus each matching name: picking one keeps the names before it.
(function () {
  'use strict';
  const data = document.getElementById('acct-names-data');
  const list = document.getElementById('acct-names');
  if (!data || !list) { return; }
  let names = [];
  try { names = JSON.parse(data.textContent || '[]'); } catch (e) { return; }
  const MAX = 10;

  function fill(input) {
    const value = input.value;
    const cut = value.lastIndexOf(',');
    const head = cut < 0 ? '' : value.slice(0, cut + 1) + ' ';
    const typed = value.slice(cut + 1).trim().toLowerCase();
    const have = value.slice(0, cut < 0 ? 0 : cut).split(',').map(s => s.trim().toLowerCase());
    list.textContent = '';
    if (!typed) { return; }
    let shown = 0;
    for (const name of names) {
      const low = name.toLowerCase();
      if (!low.startsWith(typed) || have.includes(low)) { continue; }
      const option = document.createElement('option');
      option.value = head + name;
      list.appendChild(option);
      if (++shown >= MAX) { break; }
    }
  }

  document.querySelectorAll('input[data-names]').forEach(function (input) {
    input.addEventListener('input', function () { fill(input); });
    input.addEventListener('focus', function () { fill(input); });
  });
})();
