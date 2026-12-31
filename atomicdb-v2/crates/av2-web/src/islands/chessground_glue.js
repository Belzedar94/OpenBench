// Chessground calls for the board island (islands/board.rs).  The island owns
// the decisions (legal moves, promotion, where a move navigates, orientation,
// the arrow's colour); this file only drives Chessground, which is a JS
// library: v1's vendored build, loaded from the same static path.
import { Chessground } from '/static/atomicdb/vendor/chessground/chessground.min.js';

function destsMap(json) {
  return new Map(JSON.parse(json));
}

let serial = 0;
function brush(colour) {
  serial += 1;
  const name = `arrow${serial}`;
  return [name, {
    [name]: { key: name, color: colour, opacity: 1, lineWidth: 10 },
    [`${name}h`]: { key: `${name}h`, color: hoverColour(colour), opacity: 1, lineWidth: 10 },
  }];
}

// The arrow of the move under the mouse: blue, or orange beside an arrow the
// reader made blue (Max, 28-Dec-2026).
function hoverColour(colour) {
  const rgb = parseInt(colour.slice(1), 16);
  return (rgb & 255) > ((rgb >> 8) & 255) ? '#e07a10' : '#1f6fd0';
}

// The best move's arrow, and the one of the move under the mouse
// (`window.__av2HoverMove`, explore.js) when it is another move.
function shapes(bestMove, name) {
  const arrow = (uci, brush) => ({ orig: uci.slice(0, 2), dest: uci.slice(2, 4), brush });
  const under = window.__av2HoverMove || '';
  const out = bestMove.length >= 4 ? [arrow(bestMove, name)] : [];
  if (under.length >= 4 && under !== bestMove) { out.push(arrow(under, `${name}h`)); }
  return out;
}

export function mountBoard(el, fen, orientation, turn, destsJson, colour, bestMove, onMove) {
  const [name, brushes] = brush(colour);
  const ground = Chessground(el, {
    fen,
    orientation,
    turnColor: turn,
    coordinates: true,
    animation: { enabled: false },
    selectable: { enabled: true },
    draggable: { enabled: true, distance: 3, showGhost: true, deleteOnDropOff: false },
    premovable: { enabled: false },
    drawable: { enabled: false, visible: true, brushes, autoShapes: shapes(bestMove, name) },
    movable: {
      free: false,
      color: turn,
      dests: destsMap(destsJson),
      showDests: true,
      events: { after(from, to) { onMove(from, to); } },
    },
  });
  // Chessground maps a pointer to a square through the board's bounds,
  // which it caches and forgets only on a window scroll or resize, or when
  // the board itself changes size.  In v2 the board stays mounted while the
  // page moves around it (the in-place navigation swaps the line box, the
  // opening name and the tools above it; the request and live lines come
  // and go), so the cache went stale and a click landed rows away from the
  // cursor (Eclipsia, 30-Nov-2026).  Forget the bounds as each press starts,
  // before Chessground's own handler reads them: one getBoundingClientRect.
  const fresh = () => ground.state.dom.bounds.clear();
  el.addEventListener('mousedown', fresh, { capture: true, passive: true });
  el.addEventListener('touchstart', fresh, { capture: true, passive: true });
  return ground;
}

export function resetBoard(ground, fen, turn, destsJson) {
  ground.set({ fen, turnColor: turn, lastMove: undefined, movable: { color: turn, dests: destsMap(destsJson) } });
  ground.cancelMove();
}

export function restoreFen(ground, fen) {
  ground.set({ fen });
}

export function toggleOrientation(ground) {
  ground.toggleOrientation();
  return ground.state.orientation;
}

export function setArrow(ground, colour, bestMove) {
  const [name, brushes] = brush(colour);
  Object.assign(ground.state.drawable.brushes, brushes);
  ground.setAutoShapes(shapes(bestMove, name));
}
