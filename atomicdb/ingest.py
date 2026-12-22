"""Ingesta y backup de AtomicDB. Unico punto de escritura del arbol.

Flujo por resultado de analisis (§2):
  upsert de hijos (expansion COMPLETA con movegen propio) -> cierres locales
  (terminal / MATE_PV) -> backup minimax en cascada hacia arriba -> eventos.
"""

import contextlib
import contextvars
import functools
import heapq
import json
import logging
import math
import os
import re
import time
from datetime import datetime, timedelta

from django.conf import settings
from django.db import (DatabaseError, IntegrityError, OperationalError, router,
                       transaction)
from django.db.models import Case, Max, Q, Value, When
from django.utils import timezone

from . import logic, proof, score_bands, solve_estimate, tb
from .database import atomic, connection, current_alias
from .models import (AnalysisTask, Campaign, ClosureProvenance, DBEvent,
                     Edge, PendingClaim, Position, TrustedAccount)

logger = logging.getLogger(__name__)

# Sondas profundas estilo chessdb.cn: sin TT persistente entre visitas, la
# profundidad se compra por sonda; evals fiables valen mas que anchura barata.
BUDGET_LADDER = [8_000_000, 32_000_000, 128_000_000, 512_000_000,
                 2_000_000_000]
# Visitor-requested reanalysis is deliberately steeper than autonomous tree
# exploration: 128M -> 512M -> 2B.  El primer peldano SIGUE a la
# capacidad donada (orden del propietario): 512M mientras las cajas de 288
# cores masticaban sondas en segundos (28-jul), de vuelta a 128M cuando la
# flota se fue (29-jul).  Si vuelve capacidad grande, subirlo es cambiar
# esta lista y nada mas: el suelo del boton masivo y los tests siguen a
# REQUEST_BUDGET_LADDER[0] mecanicamente.
REQUEST_BUDGET_LADDER = [128_000_000, 512_000_000, 2_000_000_000]
# THE 10B RUNG IS GONE.  One search that size holds a worker for half an hour
# on a single position, and the same nodes go further as 128M searches on the
# lines below it: a ply of children at 128M reproduces the verdict of a deep
# re-search 96-99% of the time (§ ``_breadth_swap_eligible``).  Once the 2B
# search here has run, the next request walks the lines below the position
# and buys up to SUBTREE_TASK_CAP searches of SUBTREE_SEARCH_NODES there
# (§ ``request_subtree``).  SUBTREE_REQUEST_NODES is the wire value of that
# request: the last stop of the explorer's depth slider and the ``budget`` of
# the public API still send it, so a script that asked for 10B keeps working
# and gets the new behaviour.  It is not a rung, and no task is ever bought
# at that size.
SUBTREE_REQUEST_NODES = 10_000_000_000
SUBTREE_SEARCH_NODES = REQUEST_BUDGET_LADDER[0]
SUBTREE_TASK_CAP = SUBTREE_REQUEST_NODES // SUBTREE_SEARCH_NODES   # 78
# Suelo para AVISAR a quien pidio un analisis.  Sigue al primer peldano de la
# escalera de peticiones — hoy 128M — porque es lo que define "esto lo pidio
# una persona": todo lo que sale de un click entra por ahi o por encima
# (``_request_rung``, la expansion de la frontera y el boton de jugadas sin
# mirar usan los tres el mismo suelo).
NOTIFY_MIN_BUDGET = REQUEST_BUDGET_LADDER[0]
# Two walks below a position pick children the proof-number way: the breadth
# swap's frontier expansion (``ATOMICDB_BREADTH_SWAP``,
# § ``_descend_frontier``) and the subtree request (§ ``request_subtree``).
# An OR node (the attacker to move) only needs ONE good try, so a narrow
# top-k is enough; an AND node (the defender to move) has to answer EVERY
# reply, so it takes them all.  The frontier expansion takes White as the
# attacker; the subtree request takes the side the position's value favours.
FRONTIER_OR_WIDTH = 3
FRONTIER_AND_CAP = 64
FRONTIER_BLIND_WIDTH = 8   # no ordering information at all: widen a little
FRONTIER_CLICK_CAP = 64    # hard ceiling of tasks queued by a single click
# When that frontier is itself spent, the click descends instead of giving
# up: proof-number search never abandons a node whose children are all
# searched, it walks to the most-proving one and grows the tree there.  The
# DAG transposes and can even close a cycle (1.Nf3 Nf6 2.Ng1 Ng8 IS the start
# position once the counters are stripped), so the descent carries a visited
# set and this hard ply guard-rail.  The subtree request shares both.
FRONTIER_DESCENT_MAX_PLIES = 32
# What one subtree request may read on its way down.  Near the root every
# line already has its 128M search for several plies, so the walk can read a
# lot of tree before it finds somewhere to buy.  It reads a level at a time,
# SUBTREE_CHUNK parents per statement, and stops reading once it has seen
# SUBTREE_SCAN_CAP child rows (plus the chunk that crossed the line): one
# click stays one bounded transaction on a tree of a hundred million
# positions.
SUBTREE_SCAN_CAP = 4_096
SUBTREE_CHUNK = 64
# |eval| >=: el motor ya vio mate (o tablas, o un eval enorme); cerrar es
# cuestion de PV.  Es el primer valor que no es un cp normal (§ score_bands).
MATE_BAND = score_bands.BIG_LOW          # 9000
# ---------------- mate CORTO: verificacion, no excavacion ----------------
#
# LA UNIDAD, PRIMERO, porque aqui se mezclan dos.  ``Position.mate_in`` cuenta
# PLIES (medias jugadas): es la LONGITUD del testigo guardado en ``won_line``
# — los tres sitios que lo escriben lo hacen como ``len(pv_rest)`` — y un nodo
# TERMINAL vale 0.  El MOTOR, en cambio, habla en JUGADAS: el ``score mate N``
# de UCI, que el worker convierte a ``eval_cp = (10_000 - |N|) * signo``
# (``Client/atomicdb_worker.py``).  Todo lo que sigue razona en PLIES y hace
# esa conversion una sola vez, en ``_mate_moves_to_plies``.
#
# EL DESPERDICIO.  ``budget_for`` sube el presupuesto a 128M en cuanto |eval|
# entra en la banda de mate, "para extraer la PV entera".  Para un mate LARGO
# es exactamente lo que hay que comprar.  Para un M2 es absurdo: el motor lo ve
# en unos miles de nodos, el worker manda ``go nodes N`` sin parada temprana
# (no hay forma de decirle "para cuando lo tengas") y el resto del minuto se
# gasta en alternativas que no deciden nada.
#
# LO QUE SE COMPRA EN SU LUGAR: una VERIFICACION.  Presupuesto proporcional a
# la distancia y UNA sola linea, porque para cerrar un nodo OR ganador basta la
# linea ganadora — un cierre ``MATE_PV`` no usa la segunda opinion de
# ordenacion para nada.  Y si la reclamacion era falsa, no se pierde: el
# testigo refutado ya re-arma la revisita profunda por su cuenta
# (``_revoke_contradicted_mate`` -> ``_queue_disputed_reanalysis``, y la deuda
# F0 de la flota), maquinaria que este clamp no toca.
#
# NI LOS MATES LARGOS NI LA BANDA SIN DISTANCIA DE MATE SE MUEVEN.  Solo se
# clampa una distancia de mate CONOCIDA y corta.  Un cp de tablebase entra en
# la banda como 9_500 - plies hasta las tablas (§ score_bands, 24-nov; antes,
# 9_500 plano): eso es distancia a las TABLAS, no a un mate, asi que no pasa
# el umbral y conserva su 128M.  Un ``backed_eval`` de banda caminado por un
# visitante tampoco tiene distancia, y ``budget_for`` ni lo mira.
MATE_CLAMP_PLIES = 6            # hasta M3 contando el ply del defensor
MATE_CLAMP_FLOOR = 2_000_000    # el F0 con el que el solver contesta esto
MATE_CLAMP_PER_PLY = 4_000_000
MATE_CLAMP_CAP = 32_000_000
MATE_CLAMP_MULTIPV = 1
# Techo de la banda de tablebase (§ score_bands: 9_500 - plies hasta las
# tablas; antes, el recorte plano del worker).  Por ENCIMA de el, un |eval_cp|
# solo puede venir de la formula de mate.
TB_CLAMP_CEILING = score_bands.TB_TOP    # 9500
# Tope de la PV que se guarda por linea.  ``last_analysis`` es un JSON por
# POSICION, asi que su tamano medio se multiplica por el numero de posiciones:
# a 1 KB por fila son 45 GB a 45M posiciones, mas que la tabla de posiciones
# entera.  Los plies 25 en adelante de una PV no-mate no deciden nada — ni
# ordenan la frontera ni sostienen un cierre — asi que se tiran.
#
# Las lineas de MATE se guardan ENTERAS y a proposito: son evidencia.  El
# testigo de un cierre MATE_PV se re-verifica jugada a jugada, y una PV de
# mate truncada dejaria de serlo.
STORED_PV_MAX_PLIES = 24
CASCADE_GUARD_LIMIT = 100_000
# How many times ONE backup_cascade call may rewrite the same position.  A
# cascade that converges rewrites a position at most once per change among
# its children, which in practice is a handful of times.  It is reached by a
# cycle of closed positions whose distances hold each other up: each lap adds
# one ply per node and the cascade never rests (23-Nov: four positions of a bishop
# and rook shuffle counted to mate_in 40,000 inside one drainer batch, its
# transaction open for an hour and the ingest writers blocked behind it).
# Past the limit the position is neither written again nor climbed from,
# and a CASCADE_CYCLE event names it; the next cascade starts a new count.
CASCADE_REWRITE_LIMIT = 32
PRIORITY_REFRESH_SECONDS = 30.0
# A legal terminal mate PV remains useful ENGINE evidence when the stronger
# exhaustive AND/OR certificate cannot be produced promptly.  This is one
# shared wall-clock allowance for the complete online submission.
#
# 5s, no 20 (28-jul): con el backlog post-Postgres los applies eran CPU-bound
# en estas pruebas online y la cola se comia la latencia; la flota F0
# re-certifica en diferido todo lo que aqui se degrade a ENGINE, asi que el
# tiempo online solo compra lo barato.
#
# 2.5s (18-nov), not 5: the movegen memo in ``logic`` makes a proof node
# ~1.5x cheaper, and with the fleet doubled 95% of the jobs that carry a mate
# were spending the whole 5s on proofs that never finish.  Replayed on 677
# real jobs from that night, each pyffish call charged the server's 3.45 ms,
# the memo at 2.5s gives byte-identical ``prepare_mate_proofs`` output to the
# old code at 5s in all 677 (91 PROVEN, 903 INCONCLUSIVE lines, none moved),
# at half the CPU per job.  Every proof that finished at all finished well
# under 1s; at 1s it was still 0 PROVEN lost, but 27 jobs ran out of time
# before verifying a mate PV, so 1s is too short.
ONLINE_MATE_PROOF_SECONDS = 2.5
_priority_refresh_cache = {'at': 0.0}


# Cuantos PASES se recuerdan por posicion (§ ``Position.analysis_passes``).
# Seis cubre la escalera de peticiones entera — 128M, 512M, 2B — con tres
# sitios de sobra para las sondas automaticas que caen entre medias, que es
# donde esta la lectura que se pidio: como se movio la eval al profundizar.
# Mas alla de eso lo que se recuerda ya no es una serie, es un archivo, y esto
# vive en una columna de una tabla de millones de filas.
PASS_HISTORY_MAX = 6
# Los campos numericos de una linea ``info`` de UCI que merece la pena leer.
# El worker guarda la linea CRUDA (``raw``) tal y como la escupio el motor, que
# es exactamente lo que se pidio poder ver; esto es para quien quiere el numero
# sin volver a parsear texto por su cuenta.
_INFO_FIELDS = ('depth', 'seldepth', 'nodes', 'nps', 'time', 'hashfull')
_INFO_RE = re.compile(r'\b(' + '|'.join(_INFO_FIELDS) + r') (\d+)\b')


def info_fields(raw):
    """Los enteros de una linea ``info`` de UCI: ``{'depth': 34, ...}``.

    Vacio para lo que no traiga linea cruda — un worker antiguo no la manda —
    y eso NO es un cero: no saber a que profundidad se busco algo y afirmar que
    fue a profundidad cero son cosas distintas, y la segunda es mentira.

    UN SOLO PARSEADOR para los dos consumidores (el resumen de pase que se
    guarda y el bloque de analisis que devuelve la API), por lo mismo de
    siempre: dos lecturas del mismo texto acaban discrepando.
    """
    if not isinstance(raw, str) or not raw:
        return {}
    return {name: int(value) for name, value in _INFO_RE.findall(raw)}


def pass_summary(lines, nodes_budget, best_eval, best_move, restricted,
                 showcase, now=None):
    """Lo que se recuerda de UN pase: una linea, sin PVs dentro.

    ``showcase`` dice si este pase se quedo con la foto vigente o si el
    arbitraje lo dejo fuera por mas corto o mas estrecho (§ ``ingest_analysis``).
    Es la mitad util del registro: sin ese campo, una serie de evals distintas
    no distingue "el motor cambio de opinion al profundizar" de "este numero
    salio de una sonda de 8M que no manda en este nodo".
    """
    top = next((ln for ln in lines if isinstance(ln, dict)), None) or {}
    info = info_fields(top.get('raw'))
    entry = {
        'budget': int(nodes_budget or 0),
        'lines': sum(1 for ln in lines if isinstance(ln, dict)),
        'eval_cp': best_eval,
        'move': best_move,
        'mate': top.get('mate'),
        'restricted': bool(restricted),
        'showcase': bool(showcase),
        'at': (now or timezone.now()).isoformat(),
    }
    for name in ('depth', 'seldepth', 'nodes'):
        if name in info:
            entry[name] = info[name]
    return entry


def capped_analysis(lines, max_plies=STORED_PV_MAX_PLIES):
    """Lo que se GUARDA de un analisis: PVs no-mate recortadas.

    No toca las lineas que el ingest ya uso para decidir nada — el recorte
    ocurre al persistir, no al razonar — y deja intactas las PVs con score de
    mate, que son evidencia y se re-verifican entera.
    """
    stored = []
    for line in lines:
        if not isinstance(line, dict):
            continue
        pv = line.get('pv')
        if (line.get('mate') is None and isinstance(pv, list)
                and len(pv) > max_plies):
            line = dict(line, pv=pv[:max_plies], pv_truncated=True)
        stored.append(line)
    return stored


# A partir de este presupuesto, los nodos se gastan en PROFUNDIDAD.
DEPTH_BUDGET_THRESHOLD = 512_000_000
DEPTH_MULTIPV = 2


def _mate_moves_to_plies(moves, winner_white, stm_white):
    """``score mate N`` de UCI (JUGADAS) -> plies hasta el mate.

    El que manda es el bando al turno: entrega el mate en su jugada N, o sea
    en el ply ``2N-1``.  Si el que gana es el otro, el mate cae en la jugada N
    del defensor y el turno actual no cuenta: ``2N`` plies.  Es la misma
    aritmetica que ya documenta la cascada ("4 plies, es decir mate en 3").
    """
    if moves <= 0:
        return 0
    return 2 * moves - 1 if winner_white == stm_white else 2 * moves


def claimed_mate_plies(pos):
    """Plies hasta el mate que ``pos`` RECLAMA, o ``None`` si no se sabe.

    Tres fuentes, de la mas explicita a la mas indirecta, y ninguna inventa un
    numero que no este escrito:

    1. ``mate_in``, que ya viene en plies.
    2. La distancia DECLARADA por el motor en la linea que encabeza
       ``last_analysis``: el campo ``mate`` es el ``score mate N`` de UCI tal
       cual, sin decodificar nada.  Se salta las lineas de un pase ANTERIOR
       (``prior_pass``), que no son el veredicto vigente.
    3. ``eval_cp`` decodificado, y solo por ENCIMA del recorte de tablebase:
       ahi el valor solo puede venir de la formula de mate del worker.  Es la
       fuente que cubre el caso frecuente — un hijo SEMBRADO desde la linea
       MultiPV del padre (``_seed_child_eval``) tiene ``eval_cp`` y nada mas.

    Un valor de la banda pero sin distancia de mate (un cp de tablebase, con
    su distancia a las tablas, o un eval enorme comprimido; § score_bands)
    cae por el suelo de las tres y devuelve ``None``, que es lo que hace que
    conserve el comportamiento de siempre.
    """
    if pos.mate_in is not None:
        return max(0, int(pos.mate_in))
    stm_white = pos.fen.split()[1] == 'w'
    for line in (pos.last_analysis or []):
        if not isinstance(line, dict) or line.get('prior_pass'):
            continue
        mate = line.get('mate')
        if mate:
            return _mate_moves_to_plies(abs(int(mate)), int(mate) > 0,
                                        stm_white)
        break            # la linea vigente no reclama mate: no hay distancia
    eval_cp = pos.eval_cp
    # Franja ABIERTA por los dos lados.  Por abajo, el recorte de tablebase.
    # Por arriba, +-10_000 exacto, que en este arbol significa "ganado" sin
    # distancia declarada — es el valor con el que la cascada respalda una
    # victoria probada — y no un mate en cero jugadas.
    if eval_cp is not None and TB_CLAMP_CEILING < abs(eval_cp) < 10_000:
        return _mate_moves_to_plies(10_000 - abs(eval_cp), eval_cp > 0,
                                    stm_white)
    return None


def _short_mate_clamp(pos):
    """``(budget_nodes, multipv)`` de la verificacion barata, o ``None``.

    ``None`` significa "aqui no manda esta politica": o no hay distancia
    conocida, o el mate es lo bastante largo como para que extraer la PV
    entera siga siendo lo que hay que comprar.  Es el UNICO sitio donde se
    decide que cuenta como mate corto; los sitios que encolan solo consultan.
    """
    plies = claimed_mate_plies(pos)
    if plies is None or plies > MATE_CLAMP_PLIES:
        return None
    return (min(MATE_CLAMP_CAP,
                max(MATE_CLAMP_FLOOR, MATE_CLAMP_PER_PLY * plies)),
            MATE_CLAMP_MULTIPV)


def multipv_for(visits, budget_nodes=None, seeding=False, clamp=None):
    """Cuantas variantes pedirle al motor, segun para que es este analisis.

    Medido (caso de la comunidad, 28-jul): con el MISMO presupuesto de nodos,
    MultiPV 5 llego a profundidad 18 y dijo "negras aguantan" (-89); MultiPV 1
    llego a 23 y dijo "negras perdidas" (-901).  A partir de cierto peldano la
    anchura no compra ordenacion, compra ruido caro.

    * SEMBRANDO (``bootstrap_root``): 5.  Ahi la anchura ES el producto — se
      esta ordenando un nivel entero por primera vez.
    * PRIMERA VISITA: 5, a cualquier presupuesto.  Desde que el primer
      peldano de peticion es 512M (28-jul), la regla de presupuesto pisaba a
      la de primera mirada — y una primera mirada existe para lo mismo que la
      siembra: informar un nivel entero de hijos.  Profundidad sin anchura en
      un nodo virgen deja al arbol dos hijos informados y nada que comparar.
    * REVISITA CON PRESUPUESTO ALTO: 2.  Dos, no una, para conservar una
      segunda opinion de ordenacion.
    * VERIFICACION DE MATE CORTO (``clamp`` de ``_short_mate_clamp``): 1.
      Aqui no se esta ordenando nada — se esta comprobando UNA linea que el
      motor ya afirma — y la segunda opinion cuesta la mitad del presupuesto
      de un nodo que se cierra con la primera.  Solo manda si el presupuesto
      que se va a comprar es de verdad el del clamp: cuando la escalera por
      visitas ya pide mas, esto es una revisita normal y la anchura vuelve a
      la politica de la casa.
    * El resto: la politica por visitas de siempre, 5 al empezar y 3 despues.
    """
    if seeding:
        return 5
    if (clamp is not None and budget_nodes is not None
            and budget_nodes <= clamp[0]):
        return clamp[1]
    if (budget_nodes is not None and visits >= 1
            and budget_nodes >= DEPTH_BUDGET_THRESHOLD):
        return DEPTH_MULTIPV
    return 5 if visits < 3 else 3


# ---------------- server-picked work: never below the first request rung ----
#
# Community poll, closed 5-0 in October 2026: when nobody is requesting
# analysis, the workers search the open positions the server picks at 128M
# nodes instead of the tiny searches (8M) behind the write floods of 8 and 11
# October.  Measured overnight before this rule: about 40 results a minute,
# almost all of them AUTO 8M and FILL 8M probes, with the five ingest writers
# saturated (p95 write wait of 2 to 4.5 minutes).
#
# ONE RULE, APPLIED WHERE EACH SUCH TASK IS CREATED.  Every task the server
# mints on its own (source AUTO or FILL, whatever the arm) goes through
# ``server_picked_budget``.  The arms still decide WHERE to look and quote
# their own price (``budget_for``, ``value_budget``, the arm constants); this
# only lifts that price to the floor, so a rung above it (512M, 2B) is
# untouched, and the hourly arm rates and the pool target go on counting
# tasks exactly as before.
#
# A CLAMP THAT IS THE PURCHASE KEEPS ITS BUDGET.  A short-mate verification
# (``_short_mate_clamp``) and the look at a sibling the proof no longer needs
# (``proof.proved_or_clamp``) are cheap on purpose, for the reasons written
# where they are defined.  The test is the one ``multipv_for`` uses to give
# them a single line: a budget at or below the clamp IS the clamp.  When the
# visit ladder already asks for more, the task is an ordinary look and the
# floor applies.
#
# Rolling back is setting this to 0: every arm then mints what it did before.
SERVER_PICKED_MIN_NODES = REQUEST_BUDGET_LADDER[0]


# ---------------- no deep rungs on interior positions, server-picked ----------
#
# Audit of 11-Nov-2026 (section 3.4): the automatic policy spent about 10T
# nodes a week, 16% of the fleet, on 512M and 2B searches of INTERIOR
# positions.  An interior position is one whose published value already stands
# on a child (``backed_move`` set, § ``_backed_for``): from then on its own
# search only refreshes ``eval_cp``, which the backup ignores, so buying it
# deeper moves nothing that is published.  The visit ladder of ``budget_for``,
# the request rungs the value walker climbs and the rungs the quality arm
# matches all reached those sizes on their own.
#
# THE SAME CHOKE POINT AS THE FLOOR ABOVE.  Every task the server mints goes
# through ``server_picked_budget``; the callers that know the position pass it
# as ``pos`` and an interior one is held at the first request rung.  A leaf
# keeps every rung, and so does anything a person asks for: a request never
# comes through here (``_request_rung``, the frontier button, Verify PV).
# The reanalysis of a refuted mate witness (``_queue_disputed_reanalysis``)
# is a deliberate depth purchase and does not come through here either, and
# neither does the pass that breaks a chosen repetition
# (``_queue_cycle_disambiguation``), which needs a deeper rung by design.
#
# ROLLBACK: ``ATOMICDB_AUTO_INTERIOR_DEEP_RUNGS=1`` in the environment (or the
# same name in settings) and a restart restores the old prices.
AUTO_INTERIOR_MAX_NODES = REQUEST_BUDGET_LADDER[0]
AUTO_INTERIOR_DEEP_RUNGS_SETTING = 'ATOMICDB_AUTO_INTERIOR_DEEP_RUNGS'


def auto_interior_deep_rungs():
    """Is the old behaviour (deep rungs on interior positions) restored?"""
    raw = getattr(settings, AUTO_INTERIOR_DEEP_RUNGS_SETTING, None)
    if raw is None:
        raw = os.environ.get(AUTO_INTERIOR_DEEP_RUNGS_SETTING, '')
    return str(raw).strip().lower() in ('1', 'true', 'yes')


def is_interior(pos):
    """Does this position's published value stand on a child already?"""
    return bool(getattr(pos, 'backed_move', None))


def caps_interior(pos, budget):
    """Would the automatic policy hold this purchase at the first rung?"""
    return (pos is not None and budget > AUTO_INTERIOR_MAX_NODES
            and is_interior(pos) and not auto_interior_deep_rungs())


def server_picked_budget(budget, clamp=None, pos=None):
    """The budget of a task the server mints on its own (AUTO or FILL).

    ``clamp`` is the ``(budget_nodes, multipv)`` pair the caller hands to
    ``multipv_for`` for the same task, if any.  ``pos`` is the position the
    task searches, when the caller has it: an interior one never gets more
    than ``AUTO_INTERIOR_MAX_NODES`` (§ the block above).
    """
    if clamp is not None and budget <= clamp[0]:
        return budget
    if caps_interior(pos, budget):
        budget = AUTO_INTERIOR_MAX_NODES
    return max(budget, SERVER_PICKED_MIN_NODES)


@functools.lru_cache(maxsize=1)
def root_key():
    """La clave de la posicion inicial, calculada una vez por proceso.

    ``logic.start_fen()`` es una constante de la variante: mismo FEN, misma
    canonicalizacion, mismo sha256 hasta que alguien cambie de juego.  Se
    cachea porque hay caminos — ``get_or_create_position``, y por tanto cada
    hijo de cada expansion — que la preguntan decenas de veces por nodo.
    """
    return logic.key_of(logic.start_fen())


def get_or_create_position(fen, campaign_id=None):
    """Upsert de una posicion por su identidad canonica.

    ``campaign_id`` solo viaja en los ``defaults``, y eso es la mitad de la
    politica de etiquetado: una posicion que YA existia conserva su dueno (o
    su ausencia de dueno) pase lo que pase.  La otra mitad la ponen los tres
    sitios que MATERIALIZAN nodos bajo un padre — ``expand``,
    ``materialise_won_line`` y el ``goto`` del explorador — pasando el dueno
    del padre.  El razonamiento entero esta en ``expand``.

    LA RAIZ NACE ALCANZABLE, y aqui porque es el unico sitio por el que pasa
    entera: la siembran ``bootstrap_root``, el gestor de prueba y cada test
    que monta un arbol, y todos entran por esta puerta.  Cualquier otra
    posicion nace SIN marcar y se la gana por herencia en ``expand`` — tener
    un FEN no demuestra un camino.
    """
    return _get_or_create_position(fen, campaign_id)[0]


def _get_or_create_position(fen, campaign_id=None):
    """``get_or_create_position`` that also says whether the row was born."""
    fen = logic.canonical_fen(fen)
    key = logic.key_of(fen)
    is_root = key == root_key()
    pos, created = Position.objects.get_or_create(
        key=key, defaults={'fen': fen, 'campaign_id': campaign_id,
                           'reachable': is_root})
    if created:
        t = logic.terminal_status(fen)
        if t:
            pos.status, pos.closure, pos.mate_in = t[0], 'TERMINAL', 0
            # Una posicion terminal lo es con el contador que sea: mate y
            # explosion tienen precedencia sobre la adjudicacion por reloj.
            if t[0] != 'DRAW':
                pos.clock_slack = logic.CLOCK_SLACK_MAX
            pos.save(update_fields=['status', 'closure', 'mate_in',
                                    'clock_slack'])
    elif is_root and not pos.reachable:
        # Raiz de una base anterior a la columna: se corrige sola en la
        # primera pasada en vez de esperar al backfill, que es lo que hace
        # que el BFS pueda arrancar aunque nadie lo haya sembrado.
        pos.reachable = True
        pos.save(update_fields=['reachable'])
    return pos, created


# ---------------- many positions at once ----------------
#
# ``expand`` used to call ``get_or_create_position`` and then
# ``Edge.objects.get_or_create`` once per legal move: a SELECT, and for a new
# row a SAVEPOINT, an INSERT and a RELEASE, twice per move.  On the live box
# (27-Nov, 12 cores at load 30, the ingest queue growing) one of those round
# trips cost 0.7 to 1.8 ms, an expansion of 35 moves paid about 280 of them,
# and ``expand`` plus the same pair in ``materialise_won_line`` were half of
# a writer's time (py-spy, two writers, 40 s each).
#
# ``positions_for`` is that same upsert for a whole set of keys: one SELECT of
# what exists, one INSERT of what does not (``ON CONFLICT DO NOTHING``, in key
# order so two writers inserting overlapping sets take the unique-index locks
# in the same order) and one SELECT of what the INSERT was about.  Each row it
# makes is the row ``_get_or_create_position`` makes: the canonical FEN, the
# campaign it is given, reachable when it is the root (or ``born_reachable``),
# and closed as TERMINAL, with mate_in 0 and the full clock margin for a
# decisive end, when the position is terminal.  A row that already exists is
# returned as it is, except the root row of an older base, which gets its
# ``reachable`` mark as there.  A row a concurrent writer inserts between the
# two statements is returned as that writer left it, exactly what the
# IntegrityError branch of ``get_or_create`` returned.

def positions_for(wanted, born_reachable=False):
    """``{key: Position}`` for ``wanted = {key: (canonical fen, campaign_id)}``.

    The keys must be ``logic.key_of`` of their FENs, and the FENs canonical.
    """
    if not wanted:
        return {}
    rows = existing_positions(wanted)
    rows.update(create_positions(
        {key: value for key, value in wanted.items() if key not in rows},
        born_reachable=born_reachable))
    return rows


def existing_positions(keys):
    """The rows that already exist among ``keys``, with the root fix-up of
    ``_get_or_create_position`` applied to them."""
    rows = {row.key: row for row in Position.objects.filter(key__in=list(keys))}
    root = rows.get(root_key())
    if root is not None and not root.reachable:
        root.reachable = True
        root.save(update_fields=['reachable'])
    return rows


def create_positions(new, born_reachable=False):
    """Insert the missing ``new = {key: (fen, campaign_id)}`` and return them
    as stored (§ ``positions_for``)."""
    if not new:
        return {}
    root = root_key()
    objs = []
    for key in sorted(new):
        fen, campaign_id = new[key]
        obj = Position(key=key, fen=fen, campaign_id=campaign_id,
                       reachable=key == root or bool(born_reachable))
        terminal = logic.terminal_status(fen)
        if terminal:
            obj.status, obj.closure, obj.mate_in = (terminal[0], 'TERMINAL',
                                                    0)
            if terminal[0] != 'DRAW':
                obj.clock_slack = logic.CLOCK_SLACK_MAX
        objs.append(obj)
    Position.objects.bulk_create(objs, ignore_conflicts=True)
    rows = {row.key: row for row in Position.objects.filter(key__in=list(new))}
    for key in sorted(set(new) - set(rows)):
        # Not reachable: a row that went missing between the INSERT and the
        # SELECT (nothing deletes positions).  The one-row door, as before.
        rows[key] = _get_or_create_position(new[key][0], new[key][1])[0]
    return rows


# ---------------- linking a new node to the children it already has ----------
#
# A node's edges are written by ``expand``, and ``expand`` runs when the
# node's first search is ingested.  A node that is born any other way — a
# click in the explorer, the Verify PV walk, a FEN pasted in the box or sent
# to the API — gets its row and, at most, the one edge from its parent.  Until
# its first search lands it does not see the positions its moves lead to,
# even when they are already in the tree through a transposition, and even
# when they are already solved.  A read-only sample of the live tree (21-Nov)
# found at least one existing child on 39% of the unexpanded nodes, 2.1 on
# average, and 7.6% of those links pointed at a solved child.
#
# So a node born on one of those paths is linked, right there, to the children
# that ALREADY EXIST: one movegen, one indexed lookup of all the child keys,
# one bulk insert.  Nothing is created that was not there: a missing child is
# still made by ``expand``, by its rules, when the node is searched.  The node
# stays ``expanded=False`` while its list of moves is still incomplete (when
# the links complete it, § ``mark_expanded_if_complete`` marks it), and
# that is exactly what the partial expansions of a click already were: the
# status cascade only closes it on a winning child (§ logic.backup_status) and
# the backed value treats the coverage as partial (§ the block above
# BACKED_MAX_PLIES).  Nothing in either rule changes here.
#
# The edges are the edges ``expand`` writes — ``(parent, move_uci, child)``,
# one per legal move, in movegen order — and the side effect ``expand`` has on
# an existing child is kept too: a new route revives a child from the
# tombstone.  Reachability is not inherited, as in ``expand``, because a node
# born on these paths is born unmarked (§ ``Position.reachable``): it has
# nothing to hand down, and ``backfill_reachable`` marks it like before.
#
# ``ATOMICDB_LINK_CHILDREN_AT_CREATION = False`` in settings turns it off
# (the behaviour before it), as a valve that needs a restart and no deploy.

def link_children_at_creation_enabled():
    return bool(getattr(settings, 'ATOMICDB_LINK_CHILDREN_AT_CREATION', True))


def link_existing_children(pos, moves=None):
    """Write the edges from ``pos`` to the children it already has.

    Returns the keys of the linked children that are closed (status other
    than UNKNOWN): an edge to one of them can change what ``pos`` is worth,
    and the caller climbs from ``pos`` with ``settle_linked_children`` once
    the edge from its own parent, if any, is written.  When the links gave
    ``pos`` an edge on every legal move, ``pos`` is marked expanded
    (§ ``mark_expanded_if_complete``) and the list is never empty: every
    linked child when none is closed.  An empty list means nothing to climb.
    A position that is closed or already expanded is left alone, as
    ``expand`` leaves it.

    ``moves``, when given, is the list of ``(uci, child key)`` to look at
    instead of every legal move: the explorer passes only the legal moves
    that have no edge yet, with the keys it already has at hand, so a view
    pays no move generation of its own (§ ``views._relink_on_view``).
    """
    if (not link_children_at_creation_enabled() or pos.expanded
            or pos.status != 'UNKNOWN'):
        return []
    # Two moves can lead to the same position (two pieces capturing on the
    # same square both explode), and ``expand`` writes one edge per move.
    legal = None
    if moves is None:
        legal = list(logic.legal_moves(pos.fen))
        moves = [(uci, logic.key_of(logic.apply_move(pos.fen, uci)))
                 for uci in legal]
    if not moves:
        return []
    found = {key: (status, priority) for key, status, priority in
             Position.objects.filter(key__in={key for _uci, key in moves})
             .values_list('key', 'status', 'priority')}
    if not found:
        return []
    Edge.objects.bulk_create(
        [Edge(parent_id=pos.key, move_uci=uci, child_id=key)
         for uci, key in moves if key in found],
        ignore_conflicts=True)
    # Same revival as ``expand``: a new route brings a child back from the
    # tombstone.  Only when there is one, so the usual cost stays at the
    # lookup and the insert.
    dead = [key for key, (_status, priority) in found.items()
            if priority <= DEAD / 2]
    if dead:
        Position.objects.filter(key__in=dead, priority__lte=DEAD / 2).update(
            priority=0.0)
    closed = [key for key, (status, _priority) in found.items()
              if status != 'UNKNOWN']
    # Every move looked at has its child: when that completes the move list,
    # the node is expanded (§ ``mark_expanded_if_complete``), and the caller
    # climbs from it even with no closed child, because the backed value of
    # a node reads its coverage from ``expanded``.  Only then, so a partial
    # link costs what it always cost.
    if (all(key in found for _uci, key in moves)
            and mark_expanded_if_complete(pos, legal)):
        return closed or sorted(found)
    return closed


def get_or_create_position_linked(fen, campaign_id=None):
    """``get_or_create_position`` for the paths that make nodes outside
    ``expand``: a position born here is linked to its existing children.

    Returns ``(pos, closed_children)``, the second as
    ``link_existing_children`` returns it (always empty for a position that
    already existed).
    """
    pos, created = _get_or_create_position(fen, campaign_id)
    return pos, (link_existing_children(pos) if created else [])


def settle_linked_children(pos, parent_keys=()):
    """Climb from a position that was just linked to a closed child.

    The same two climbs every other discovery of a closed child runs (the
    ``goto`` of the explorer, the PV walk, the landing of a search): the
    status cascade from ``pos``, which also re-reads its parents, and the
    backed values of ``pos`` and of its parents (§ ``Landing.backed_seeds``).
    ``pos`` is read again afterwards, so the caller sees what it is now.
    """
    backup_cascade([pos.key])
    backup_backed_evals([pos.key, *parent_keys])
    pos.refresh_from_db()
    return pos


# ---------------- a move list completed outside ``expand`` ----------------
#
# ``expanded`` says that the node has an edge on every legal move
# (§ ``Position.expanded``), and the status cascade only reads "every move
# loses" or "every move draws" on a node that says so (§ logic.backup_status).
# ``expand`` sets it, but edges are also written one at a time: a click
# (``views._materialise_child``), the move list and ``api/request-children``,
# the Verify PV walk, and the links of ``link_existing_children``.  A node
# whose move list those paths completed stayed ``expanded=False``, so a node
# whose every reply was already closed stayed open until its own search
# landed (Eclipsia, 28-Nov: 729bde46... waited 75 s with every reply closed).
#
# ``mark_expanded_if_complete`` is the rule that closes that gap: when the
# node has an edge on EVERY legal move, it is marked expanded right there,
# with the side effects ``expand`` has on the children it would have written
# (a child on the tombstone is revived, a reachable node hands its mark down
# one ply).  It writes no edge and makes no position, and a node with one
# legal move and no edge for it is left exactly as it was.  The caller runs
# the climb (``settle_linked_children``), so a node whose children allow it
# closes at once.

def mark_expanded_if_complete(pos, legal=None):
    """Mark ``pos`` expanded when it has an edge on every legal move.

    ``legal``, when given, is ``logic.legal_moves(pos.fen)`` as the caller
    already has it.  Returns True when this call marked the node; False when
    it was already expanded or closed, has no legal move, or a legal move
    still has no edge.  The marking is a conditional UPDATE, so a node that
    a concurrent writer expanded or closed meanwhile is not touched twice.
    """
    if pos.expanded or pos.status != 'UNKNOWN':
        return False
    legal = list(logic.legal_moves(pos.fen) if legal is None else legal)
    if not legal:
        return False
    edges = dict(Edge.objects.filter(parent_id=pos.key, move_uci__in=legal)
                 .values_list('move_uci', 'child_id'))
    if any(uci not in edges for uci in legal):
        return False
    marked = Position.objects.filter(
        pk=pos.pk, expanded=False, status='UNKNOWN').update(expanded=True)
    if not marked:
        return False
    pos.expanded = True
    children = sorted(set(edges.values()))
    # What ``expand`` does to the children it writes, for the ones that are
    # already there: a route revives, and reachability goes down one ply.
    Position.objects.filter(key__in=children,
                            priority__lte=DEAD / 2).update(priority=0.0)
    if pos.reachable:
        Position.objects.filter(key__in=children,
                                reachable=False).update(reachable=True)
    return True


def expand(pos):
    """Crea TODAS las aristas legales (movegen del ingestor, §3.3).

    HERENCIA DE CAMPANA.  Un hijo que NACE aqui bajo una posicion etiquetada
    nace con la misma etiqueta: es lo que hace que una campana siga creciendo
    con el arbol en vez de quedarse congelada en el subarbol que existia el
    dia que se activo.  Un hijo que YA EXISTIA no se toca ni aunque no tenga
    dueno, y eso es deliberado: por transposicion, media base cuelga de media
    base, y "adoptar al vuelo lo que me encuentro" convierte a la primera
    campana activa en propietaria del arbol entero.  El stock que si le toca a
    una campana se lo da el BFS de activacion, una vez, y con tope.

    Se pasa el ``campaign_id`` y no la instancia para no pagar una consulta a
    ``Campaign`` por expansion: aqui solo hace falta la clave ajena.

    HERENCIA DE ALCANZABILIDAD.  La arista que se acaba de crear ES el camino:
    si el padre cuelga de la raiz, el hijo cuelga de la raiz, y con eso el
    selector acotado deja de necesitar el recorrido global que antes contestaba
    esa misma pregunta (§ docs/selector-incremental.md).  Se propaga UN PLY y
    a proposito: marcar transitivamente desde aqui convertiria una expansion —
    trabajo acotado, dentro de una peticion — en un BFS de profundidad
    desconocida.  Lo que ese ply no alcanza (una transposicion que aterriza
    sobre un subarbol que nacio suelto) lo recoge ``backfill_reachable``, que
    recalcula la columna entera y esta hecho para volver a correr.
    """
    if pos.expanded or pos.status != 'UNKNOWN':
        return []
    # One movegen, then the whole move list in a handful of statements
    # (§ the block above ``positions_for``): the rows the per-move
    # ``get_or_create`` pair left, in the same order, with the same values.
    moves = []
    for uci in logic.legal_moves(pos.fen):
        child_fen = logic.canonical_fen(logic.apply_move(pos.fen, uci))
        moves.append((uci, child_fen, logic.key_of(child_fen)))
    rows = positions_for({key: (fen, pos.campaign_id)
                          for _uci, fen, key in moves},
                         born_reachable=pos.reachable)
    # Movegen order, as the loop wrote them: readers that ``order_by('id')``
    # take it for the order of the moves.
    Edge.objects.bulk_create(
        [Edge(parent_id=pos.key, move_uci=uci, child_id=key)
         for uci, _fen, key in moves],
        ignore_conflicts=True)
    # Ruta nueva via transposicion: revive.  Only the two columns the loop's
    # ``save(update_fields=...)`` wrote, so ``updated`` stays untouched as it
    # did there.
    dead = sorted(key for key, child in rows.items()
                  if child.priority <= DEAD / 2)
    if dead:
        Position.objects.filter(key__in=dead).update(priority=0.0)
        for key in dead:
            rows[key].priority = 0.0
    if pos.reachable:
        unmarked = sorted(key for key, child in rows.items()
                          if not child.reachable)
        if unmarked:
            Position.objects.filter(key__in=unmarked).update(reachable=True)
            for key in unmarked:
                rows[key].reachable = True
    pos.expanded = True
    pos.save(update_fields=['expanded'])
    return [rows[key] for _uci, _fen, key in moves]


def prepare_mate_proofs(parent_fen, lines, budget_positions=200_000,
                        deadline_seconds=ONLINE_MATE_PROOF_SECONDS):
    """Run CPU-heavy mate checks before opening a write transaction.

    Deadline exhaustion degrades a legally verified terminal PV to ENGINE
    evidence (``INCONCLUSIVE``).  It must never manufacture either an ANDOR
    proof or a dispute.
    """
    deadline = (None if deadline_seconds is None else
                time.monotonic() + max(0.0, float(deadline_seconds)))
    legal = set(logic.legal_moves(parent_fen))
    prepared = {}
    candidates = []
    for index, line in enumerate(lines):
        move = line.get('move')
        pv = line.get('pv')
        mate = line.get('mate')
        if (mate is None or not isinstance(pv, list) or not pv
                or move not in legal or pv[0] != move):
            continue
        try:
            child_fen = logic.apply_move(parent_fen, move)
        except Exception:
            continue
        winner_white = mate > 0
        pv_rest = pv[1:]
        if not logic.verify_mate_pv(
                child_fen, pv_rest, winner_white, deadline=deadline):
            continue
        candidates.append((len(pv_rest), index, child_fen,
                           winner_white, pv_rest))

    # Certify shortest witnesses first while preserving original MultiPV
    # indexes for the ingestion map.
    for _, index, child_fen, winner_white, pv_rest in sorted(candidates):
        worst_run = None
        if deadline is not None and time.monotonic() >= deadline:
            proof_result = 'INCONCLUSIVE'
        else:
            proof_result, worst_run = logic.prove_forced_mate(
                child_fen, winner_white, max_plies=len(pv_rest) + 2,
                budget_positions=budget_positions, hint_pv=pv_rest,
                deadline=deadline, return_run=True)
        prepared[index] = (winner_white, pv_rest, proof_result, worst_run)
    for index, line in enumerate(lines):
        if index in prepared:
            continue
        if deadline is not None and time.monotonic() >= deadline:
            break
        tb_line = prepare_tb_line(parent_fen, line, legal, deadline=deadline)
        if tb_line is not None:
            prepared[index] = tb_line
    return prepared


# ---------------- lines that end in a tablebase win ----------------
#
# A line does not have to end in mate to decide a position.  If it ends in a
# position the server's own tables cover, and the tables score it as a win
# for the side the engine says is winning, the line is as good a witness as
# a mate line: legal move by move, the defender's moves are the engine's,
# and the end is a fact the server checked itself.  It closes exactly like
# an uncertified mate line (so only for a trusted account, see the trust
# gate in ``ingest_analysis``), with the grade ``TB_LINE`` so that nothing
# that re-judges mate lines by searching for mate ever re-judges it.
#
# The engine has to claim a decided result (|eval| in the mate band, where
# the worker also puts its own tablebase scores): a line of a +3 search
# that happens to wander into a won ending is not a claim that the defender
# could not do better.
#
# THE 50-MOVE COUNTER.  A WDL from the tables holds from a fresh counter
# only, so the end keeps slack 0 and the line has to reach it with a capture
# or a pawn move.  Walking back, every quiet move spends one ply of margin
# (``logic.line_clock_slack``); a line that would need a negative margin is
# refused instead of being clamped to zero.  The closed nodes all get the
# smallest margin of the line, which is what lets every link of the chain
# inherit it safely when the line is materialised.
TB_LINE_VERDICT = 'TB_LINE'


def _tb_line_rejected(reason, **payload):
    DBEvent.objects.create(kind='TB_LINE_REJECTED',
                           payload={'reason': reason, **payload})


def prepare_tb_line(parent_fen, line, legal=None, deadline=None):
    """``(winner_white, pv_rest, 'TB_LINE', clock_slack)`` or None.

    ``line`` is one MultiPV line of a search of ``parent_fen``.  Lines with a
    mate score go through the mate checks instead; this only looks at lines
    whose score claims a decided result without a mate distance.  A line
    whose end the server's tables score differently from the claim is
    refused and recorded (``TB_LINE_REJECTED``).
    """
    move, pv, ev = line.get('move'), line.get('pv'), line.get('eval_cp')
    if (line.get('mate') is not None or not isinstance(ev, int)
            or isinstance(ev, bool) or abs(ev) < MATE_BAND
            or not isinstance(pv, list) or len(pv) < 2 or pv[0] != move):
        return None
    if legal is None:
        legal = set(logic.legal_moves(parent_fen))
    if move not in legal:
        return None
    fens = logic.walk_pv(parent_fen, pv, deadline=deadline)
    if fens is None:
        return None
    end = fens[-1]
    if (logic.terminal_status(end) is not None
            or not logic.tb_applicable(end, tb_server_max_men())):
        return None
    wdl = server_tables_wdl(end)
    if wdl is None:
        return None
    winner_white = ev > 0
    claimed = 'WHITE_WIN' if winner_white else 'BLACK_WIN'
    actual = logic.wdl_to_status(int(wdl), end.split()[1] == 'w')
    parent_key = logic.key_of(parent_fen)
    if actual != claimed:
        _tb_line_rejected('wdl-contradicts-claim', key=parent_key,
                          move=move, claimed=claimed, server_wdl=int(wdl))
        return None
    # The child is the first node the line would close; the slack walk
    # starts at the end (slack 0: a bare WDL) and stops at the child.
    slack = logic.line_clock_slack(fens[1:], pv[1:], 0)
    if slack is None:
        _tb_line_rejected('fifty-move-margin', key=parent_key, move=move,
                          plies=len(pv))
        return None
    return (winner_white, pv[1:], TB_LINE_VERDICT, slack)


def _seed_child_eval(child, ev, refresh=True):
    """Siembra la linea del padre en el hijo con un update CONDICIONAL.

    QUE PROTEGE, y sigue protegiendo.  Entre cargar al hijo y escribirlo puede
    colarse, en otro consumer, el ingest del analisis PROPIO del hijo.  Un
    save() normal pisaria ese analisis con la linea MultiPV del padre — mas
    vieja y menos fiable — asi que la condicion viaja en el WHERE del propio
    UPDATE y no en un ``if`` aparte: el hueco entre mirar y escribir es
    exactamente por donde se cuela la carrera.  El ultimo en llegar no gana por
    llegar el ultimo; gana quien busco.

    QUE YA NO PROTEGE: una SIEMBRA anterior.  Con ``eval_cp IS NULL`` a secas,
    el primer numero que se sembrara jamas en ese hijo se quedaba para siempre,
    aunque el pase de hoy dijera otra cosa por la misma jugada: la fila ensenaba
    el valor de anteayer mientras la linea vigente de arriba ensenaba el de
    ahora, y la tabla ordenaba por el viejo.  Reporte de comunidad, literal:
    "walked lines are not ordered correctly together with actual lines".  Una
    siembra no es una medida, es una reclamacion heredada; y a una reclamacion
    la sustituye la reclamacion nueva.

    EL DISCRIMINANTE son los NODOS, el mismo que decide el chip de la tabla
    (§ ``views._walked_value``): cero busqueda propia y cero peso en el respaldo
    significa que nadie ha mirado AQUI, y eso — solo eso — es lo que la siembra
    puede refrescar.  Con cualquiera de los dos, el numero es conocimiento de
    motor sobre esta posicion y la linea del padre no lo toca.

    ``refresh`` lo decide QUIEN LLAMA, porque no es una propiedad del hijo sino
    del pase: un pase que no arbitra este nodo puede estrenar hijos, pero no
    reescribir lo que dice la foto vigente (§ ``ingest_analysis``).  Con
    ``refresh=False`` la condicion vuelve a ser la de siempre, ``eval_cp IS
    NULL`` a secas, y sigue viviendo dentro del WHERE por lo mismo de arriba.
    """
    condition = Q(eval_cp__isnull=True)
    if refresh:
        condition |= Q(nodes_invested=0, backed_nodes=0)
    won = Position.objects.filter(key=child.key).filter(condition).update(
        eval_cp=ev, updated=timezone.now())
    if won:
        child.eval_cp = ev
    return bool(won)


def _seed_audience(child_keys, writer_key):
    """Everybody who has to hear that these children were just re-seeded.

    The graph transposes, so a child hangs from several parents, and a seed
    is a claim that any of them may refresh (invariant 2).  The ascent that
    follows an ingest used to start at the analysed position and its own
    parents only, so the OTHER parents of a re-seeded child were never told:
    they kept a backed value standing on the number the child had before.
    Live on 4-Oct: ``2e4f0bb1`` published ``1116 via d3c2`` while two of its
    rows had been re-seeded to 1019 from other positions, and ``ce6b2dfe``
    published ``1818 via b5c6`` over a row that read 1626 (Eclipsia, 13-Sep:
    "best move doesnt match eval").

    The children go in as seeds too: one that was walked before it was
    searched carries a backed value anchored on its old claim.  One indexed
    query, and only when this pass really changed a claim.
    """
    if not child_keys:
        return []
    audience = list(child_keys)
    audience.extend(Edge.objects.filter(child_id__in=child_keys)
                    .exclude(parent_id=writer_key)
                    .values_list('parent_id', flat=True))
    return audience


def _other_parents(closed_keys, writer_key):
    """Parents of the positions an ingest closed that nobody told.

    ``backup_cascade`` climbs from its seeds' parents, so seeding it with the
    analysed position alone left every OTHER parent of a closed child (the
    DAG transposes) UNKNOWN beside a proven winning child.  A won line is a
    chain whose links hang from the link before them, already closed, so the
    closed keys and the writer are left out: what remains are exactly the
    transpositions, found with one indexed query.
    """
    if not closed_keys:
        return []
    return list(Edge.objects.filter(child_id__in=closed_keys)
                .exclude(parent_id__in=[writer_key, *closed_keys])
                .values_list('parent_id', flat=True).distinct())


def ingest_analysis(position_key, lines, nodes_budget, machine='',
                    mate_proofs=None, restricted=False, defer_propagation=None,
                    trusted=True, arbiter_budget=None):
    """lines = [{'move': uci, 'eval_cp': int|None, 'mate': int|None,
                 'pv': [uci...]}] del MultiPV del motor (perspectiva blanca).
    Devuelve dict con resumen.

    ``restricted``: el pase se busco con ``searchmoves`` acotado a las jugadas
    sin resolver (§ views._live_moves), asi que su mejor linea es la mejor
    ENTRE LO QUE QUEDABA, no la de la posicion.  Con la jugada buena ya cerrada
    y fuera de la lista, ese numero es peor que la posicion, y ``eval_cp``
    alimenta budget_for, el breadth-swap, witness-refuted y la incertidumbre.
    Un pase asi puede MEJORAR ``eval_cp`` para el que mueve — eso lo ha
    demostrado — pero nunca empeorarlo, que es lo unico que no ha mirado.

    ``defer_propagation``: None (the default) climbs the ancestors right
    here, in the caller's transaction, exactly as it always did.  A dict
    stores the search on its own position and leaves the climb as a
    PropagationSeed row in the same transaction, with the dict's entries
    (the ``job`` and an optional ``verify``) beside the seeds; the drainer
    runs it later through the very same ``propagate_landings``
    (§ propagation_queue).

    ``trusted``: whether the account that delivered this search may close
    positions with lines the server could not prove (see the trust gate
    below).  The default keeps internal callers as they were; the ingest
    queue passes the delivering account's real standing.

    ``arbiter_budget``: the budget this pass ARBITRATES with, when it is not
    the nodes it ran (§ ``ingest_queue.arbiter_budget``).  A search that
    stopped at a mate ran a few thousand nodes of a 128M purchase, and as
    nodes it would lose the showcase to any older, mate-blind pass.  It
    decides the showcase, ``eval_cp``, ``best_move`` and the child seeds, and
    it is the ``_budget`` the showcase keeps; ``nodes_invested`` and the pass
    history keep counting the nodes that were really run.  None (the
    default) arbitrates with ``nodes_budget``, exactly as before.
    """
    if mate_proofs is None:
        snapshot = Position.objects.only('fen', 'status').get(key=position_key)
        if snapshot.status != 'UNKNOWN':
            return {'skipped': 'already-closed'}
        lines = score_bands.normalize_lines(
            lines, snapshot.fen.split()[1] == 'w')
        mate_proofs = prepare_mate_proofs(snapshot.fen, lines)

    arbiter = (nodes_budget if arbiter_budget is None
               else max(nodes_budget, arbiter_budget))
    with atomic():
        pos = Position.objects.select_for_update().get(key=position_key)
        if pos.status != 'UNKNOWN':
            return {'skipped': 'already-closed'}

        expand(pos)
        stm_white = pos.fen.split()[1] == 'w'
        # Every cp score on the stored scale, re-derived from the raw UCI line
        # the worker sends with it: tablebase wins by their distance to the
        # tables, huge evals compressed below them (§ score_bands).  Idempotent,
        # so a caller that already did it (ingest_queue.apply_job) loses
        # nothing, and a line without a raw line keeps its value.
        lines = score_bands.normalize_lines(lines, stm_white)

        # REFRESCAR UNA SIEMBRA ES ARBITRAR, asi que solo lo hace quien arbitra.
        # Un pase mas superficial que la foto vigente no manda en este nodo — ni
        # en el escaparate, ni en eval_cp, ni en best_move (§ mas abajo) — y
        # dejarle reescribir la siembra de los hijos seria colarle el voto por
        # la puerta de atras: la fila diria +900 de un pase de 8M mientras la
        # linea 1 de arriba sigue diciendo +50 con 512M debajo, que es
        # exactamente la discrepancia que el refresco viene a quitar.  Estrenar
        # hijos que no tenian nada si puede, y siempre pudo: eso es el
        # conocimiento bajando por las aristas y no pisa a nadie.
        #
        # Esto LEE los mismos datos que el arbitraje y no decide nada por el:
        # la foto vigente se vuelve a mirar abajo, en su sitio, sin cambios.
        showcase = [ln for ln in (pos.last_analysis or [])
                    if isinstance(ln, dict) and not ln.get('prior_pass')]
        seed_arbitrates = not (showcase and arbiter
                               < showcase[0].get('_budget', 0))

        # evals de hijos reportados por el motor
        best_eval, best_move = None, None
        closed_here = 0
        certified_here = 0
        revoked_here = []
        reseeded = []
        # Every position whose closure this pass writes.  The DAG transposes,
        # so ALL their parents re-evaluate below, not only ``pos``.
        closed_keys = []
        for index, ln in enumerate(lines):
            uci = ln['move']
            try:
                edge = Edge.objects.select_related('child').get(parent=pos, move_uci=uci)
            except Edge.DoesNotExist:
                continue  # el motor propuso algo que nuestro movegen no reconoce: fuera
            child = edge.child
            ev = ln.get('eval_cp')
            # La siembra solo pisa territorio SIN busqueda: el valor propio del
            # hijo (analisis directo o backup de su subarbol) es mas fiable que
            # la linea MultiPV del padre.  Este filtro es el atajo barato sobre
            # la foto ya cargada — quien decide de verdad es el WHERE del
            # UPDATE, que es atomico (§ _seed_child_eval).
            if (ev is not None and child.status == 'UNKNOWN'
                    and (child.eval_cp is None
                         or (seed_arbitrates
                             and not (child.nodes_invested
                                      or child.backed_nodes)))):
                previous = child.eval_cp
                if (_seed_child_eval(child, ev, refresh=seed_arbitrates)
                        and ev != previous):
                    reseeded.append(child.key)
            # cierre por mate verificado (§3.2)
            prepared_proof = mate_proofs.get(index)
            if (child.status != 'UNKNOWN' and prepared_proof is not None
                    and prepared_proof[2] == 'NO_MATE'):
                # El hijo YA estaba cerrado por un testigo sin certificar y
                # esta busqueda exhaustiva acaba de refutar ese mismo testigo.
                # Antes esto se caia por el suelo (el bucle solo miraba hijos
                # UNKNOWN) y el cierre falso se quedaba vivo para siempre.
                revoked_keys = _revoke_contradicted_mate(
                    child, pos, prepared_proof)
                if revoked_keys:
                    revoked_here.extend(revoked_keys)
                    child.refresh_from_db()
            if (child.status != 'UNKNOWN' and prepared_proof is not None
                    and prepared_proof[2] == 'PROVEN'):
                adopted = _adopt_certified_line(child, pos, prepared_proof)
                if adopted:
                    certified_here += 1
                    closed_keys.extend(adopted)
            if child.status == 'UNKNOWN' and prepared_proof is not None:
                winner_white, pv_rest, proof_result, worst_run = prepared_proof
                if proof_result == 'NO_MATE':
                    child.proof = 'DISPUTED'
                    child.won_line = ' '.join(pv_rest)
                    child.save(update_fields=['proof', 'won_line', 'updated'])
                    DBEvent.objects.create(kind='MATE_PROOF_DISPUTED', payload={
                        'key': child.key, 'parent': pos.key,
                        'winner': 'WHITE' if winner_white else 'BLACK',
                        'max_plies': len(pv_rest) + 2,
                    })
                    _refute_pending_claims(child.key, pv_rest)
                    _queue_disputed_reanalysis(child)
                    continue
                tb_line = proof_result == TB_LINE_VERDICT
            if (child.status == 'UNKNOWN' and prepared_proof is not None
                    and proof_result != 'PROVEN' and not trusted):
                # THE TRUST GATE.  The server could not prove this line in
                # its online budget, so closing on it would take the word of
                # the engine and of whoever ran it.  That word is taken only
                # from a trusted account (§ TrustedAccount).  From anyone
                # else the line is kept as a pending claim and the tree does
                # not move: the child stays open with the engine's score, so
                # it is searched again, and the claim resolves when the
                # child closes by any route.
                _record_pending_claim(child.key, pos.key, winner_white,
                                      pv_rest, tb_line)
            elif child.status == 'UNKNOWN' and prepared_proof is not None:
                child.status = 'WHITE_WIN' if winner_white else 'BLACK_WIN'
                child.closure = 'MATE_PV'
                child.proof = ('ANDOR' if proof_result == 'PROVEN'
                               else TB_LINE_VERDICT if tb_line
                               else 'ENGINE')
                child.won_line = ' '.join(pv_rest)
                # LONGITUD DEL TESTIGO que se acaba de guardar, ni mas ni
                # menos.  Con ``proof='ANDOR'`` es ademas una cota de verdad
                # (la busqueda exhaustiva cubrio len+2 plies); con
                # ``proof='ENGINE'`` es solo una linea legal que acaba en mate
                # si el defensor colabora, y puede quedarse CORTA — es
                # exactamente el caso que la certificacion existe para cazar.
                # Este brazo cierra un hijo UNKNOWN: aqui no se arbitra nada
                # contra un valor anterior, porque no lo hay.  El arbitraje
                # cuando el hijo YA estaba cerrado esta en
                # ``_adopt_certified_line``.
                child.mate_in = len(pv_rest)
                # Prueba exhaustiva: la racha reversible REAL del arbol
                # probado.  Testigo sin certificar: la cota burda por
                # longitud, que se recalcula al certificar.
                child.clock_slack = (
                    logic.slack_from_run(worst_run)
                    if proof_result == 'PROVEN' and worst_run is not None
                    else logic.slack_from_witness_length(len(pv_rest)))
                if tb_line:
                    # A line into a tablebase win names no mate distance,
                    # exactly like a TB closure, and its clock margin was
                    # measured along the line (``prepare_tb_line``).
                    child.mate_in = None
                    child.clock_slack = worst_run
                if pv_rest:
                    child.best_move = pv_rest[0]
                # CAS sobre el estado leido: el DAG transpone y el MISMO hijo
                # cuelga de dos padres — dos consumers pueden llegar aqui a la
                # vez con fotos UNKNOWN y el segundo pisaria un cierre ya
                # commiteado (incluso degradando ANDOR a ENGINE o cambiando el
                # veredicto).  Solo cierra quien encuentra el hijo AUN abierto;
                # el que pierde no emite eventos ni materializa nada.
                claimed = Position.objects.filter(
                    key=child.key, status='UNKNOWN',
                ).update(status=child.status, closure=child.closure,
                         proof=child.proof, won_line=child.won_line,
                         mate_in=child.mate_in, clock_slack=child.clock_slack,
                         best_move=child.best_move, updated=timezone.now())
                if not claimed:
                    continue
                _emit_closure_events(child)   # tambien cuenta y sale en feed
                # La linea ganadora deja de ser una cadena de texto y pasa a
                # ser arbol navegable: sin esto el explorador enseña el cierre
                # en la cabecera y "unexplored" en todas las filas.
                closed_keys.append(child.key)
                closed_keys.extend(materialise_won_line(child)['closed_keys'])
                closed_here += 1
            if ev is not None and (best_eval is None
                                   or (stm_white and ev > best_eval)
                                   or (not stm_white and ev < best_eval)):
                best_eval, best_move = ev, uci

        pos.visits += 1
        pos.nodes_invested += nodes_budget
        # Los numeros PROPIOS de este pase, antes de que el arbitraje de abajo
        # los toque: lo que sigue puede anular ``best_eval``/``best_move`` para
        # que un pase corto o restringido no mande en la posicion, y eso es una
        # decision sobre QUIEN DECIDE, no sobre lo que el motor dijo.  El
        # registro de pases guarda lo segundo — es la pregunta entera de
        # Wolfram: que evaluacion dio el motor a menos profundidad.
        pass_eval, pass_move = best_eval, best_move
        # El ESCAPARATE de lineas no se pisa NI hacia abajo NI hacia atras.
        #
        # ANCHURA.  Un visitante pide MultiPV 5 y ve sus cinco lineas; si
        # luego un pase FILL con searchmoves (1-2 lineas, 8M) re-toca la
        # posicion, ese pase aporta conocimiento pero no debe sustituir la
        # foto ancha por una rendija — 275 de 400 posiciones revisitadas
        # tenian el clobber cuando Wolfram lo reporto (29-jul).  Un analisis
        # mas PROFUNDO si sustituye aunque sea mas estrecho: esa es la
        # politica deliberada de MultiPV 2 en revisitas.
        #
        # PROFUNDIDAD.  La anchura entraba por su propia puerta — bastaba
        # empatar el numero de lineas para sustituir — asi que un pase de
        # 128M con cinco lineas borraba una foto de 640M con cinco lineas y
        # la posicion se quedaba contando la version pobre de lo que ya
        # sabia.  Un pase por DEBAJO del presupuesto que escribio la foto
        # vigente no tiene nada que anadirle: no manda ni el escaparate, ni
        # ``eval_cp``, ni ``best_move``.  Todo lo demas del ingest si ocurre
        # — visitas, nodos invertidos, hijos, mates, respaldo, credito de
        # maquina: el trabajo se hizo y se paga, simplemente no arbitra.  A
        # IGUAL presupuesto vuelve a decidir la anchura.
        #
        # DESCARTADO a proposito: colar al pase superficial cuando reclama
        # mate.  Los mates ya viajan por su propio canal — la prueba
        # certificada y ``won_line`` — que este arbitraje no toca; abrirles
        # ademas esta puerta seria decidir dos veces la misma cosa, y la
        # segunda con la evidencia peor.
        snapshot = capped_analysis(lines[:8])
        if snapshot:
            snapshot[0]['_budget'] = arbiter
        stored = pos.last_analysis or []
        current = [ln for ln in stored
                   if not (isinstance(ln, dict) and ln.get('prior_pass'))]
        prior = [ln for ln in stored
                 if isinstance(ln, dict) and ln.get('prior_pass')]
        stored_budget = (current[0].get('_budget', 0)
                         if current and isinstance(current[0], dict) else 0)
        shallower = bool(current) and arbiter < stored_budget
        took_showcase = not shallower and (
            not current or arbiter > stored_budget
            or len(snapshot) >= len(current))
        # LA SERIE DE PASES, y se anota SIEMPRE, gane o pierda el arbitraje: el
        # pase que pierde es exactamente el que responde "que evaluacion dio el
        # motor a menos profundidad" (Wolfram).  Lo mas nuevo primero, y el
        # recorte por el otro extremo.
        pos.analysis_passes = ([pass_summary(lines, nodes_budget, pass_eval,
                                             pass_move, restricted,
                                             took_showcase)]
                               + [entry for entry in (pos.analysis_passes or [])
                                  if isinstance(entry, dict)]
                               )[:PASS_HISTORY_MAX]
        if took_showcase:
            # Un pase mas ANCHO que el nuevo no se tira: sus lineas 3..N
            # llevan informacion que el pase profundo de 2 lineas no repite
            # (peticion de Wolfram).  Se conservan marcadas como pase
            # anterior; un pase nuevo igual de ancho las sustituye.
            # The kept lines go only when the new pass is as wide as THEY are.
            # Measured against the current pass instead, a third deeper and
            # narrow pass (128M x5, then 512M x2, then 2B x2) dropped the
            # five wide lines it was meant to keep.
            if current and len(current) > len(snapshot):
                prior = [dict(ln, prior_pass=True) for ln in current]
            elif len(snapshot) >= len(prior):
                prior = []
            pos.last_analysis = (snapshot + prior)[:10]
        # Un pase restringido no puede EMPEORAR la posicion para el que mueve:
        # no ha mirado las jugadas que le faltan, asi que su peor numero no es
        # una afirmacion sobre ellas.  Si mejora, si: eso lo ha demostrado con
        # una linea concreta, y el best_move la acompana.
        if restricted and best_eval is not None and pos.eval_cp is not None:
            improves = (best_eval > pos.eval_cp if stm_white
                        else best_eval < pos.eval_cp)
            if not improves:
                best_eval, best_move = None, None
        if shallower:
            # Mismo arbitraje que el escaparate, y por lo mismo: este numero
            # sale de una busqueda que la foto vigente ya supero.
            best_eval, best_move = None, None
        if best_move:
            pos.best_move = best_move
        if best_eval is not None:
            pos.eval_cp = best_eval
        # Campos EXPLICITOS: una revocacion disparada mas arriba en este mismo
        # bucle pudo recalcular status/closure/priority de esta misma fila, y
        # un save() completo los pisaria con el snapshot que cargamos antes.
        pos.save(update_fields=['visits', 'nodes_invested', 'last_analysis',
                                'analysis_passes', 'best_move', 'eval_cp',
                                'updated'])

    # STAGE (a) ENDS HERE.  Everything above is this position's own search
    # and the closures of its own children (the mates of its PV, revocations,
    # certified lines): facts about the position itself, committed together.
    # Everything below climbs through its ancestors and is the landing's
    # stage (b).  It runs right here by default, in this same transaction, as
    # it always did; with ``defer_propagation`` it waits in the durable queue
    # instead (§ propagation_queue), so a slow climb delays the parents'
    # numbers and never this result.
    landing = Landing.of(pos, closed_keys, reseeded)
    summary = {'closed_children': closed_here}
    if defer_propagation is None:
        summary.update(propagate_landings([landing])[pos.key])
    else:
        from . import propagation_queue
        propagation_queue.defer(landing, extra=defer_propagation)
        summary['propagation'] = 'deferred'
    if revoked_here:
        summary['revoked'] = len(revoked_here)
    if certified_here:
        summary['certified'] = certified_here
    return summary


class Landing:
    """What a landing's climb through its ancestors needs, and nothing else.

    The seed lists are computed where the search lands, right after its own
    position is written and inside the same transaction, with the very
    queries the inline climb always ran: ``others`` (the other parents of
    what it closed), ``parents`` and the audience of the children it
    re-seeded.  They are reads of the edge table, and nothing in the climb
    writes an edge, so reading them before the cascade (here) or after it
    (where the inline code used to read ``parents`` and the audience) gives
    the same lists.
    """

    __slots__ = ('key', 'pos', 'closed', 'others', 'parents', 'audience',
                 'source', 'extra')

    def __init__(self, key, closed, others, parents, audience, pos=None,
                 source=None, extra=None):
        self.key = key
        self.pos = pos
        self.closed = list(closed)
        self.others = list(others)
        self.parents = list(parents)
        self.audience = list(audience)
        self.source = source
        self.extra = dict(extra or {})

    @classmethod
    def of(cls, pos, closed_keys, reseeded):
        # The OTHER parents of what this pass closed (transpositions) are
        # neither ``pos`` nor above it, so the ascent starts at them too.
        # Without them they stayed UNKNOWN beside a proven winning child.
        others = _other_parents(closed_keys, pos.key)
        # El respaldo se siembra tambien con los PADRES.  Un analisis nuevo
        # no cambia necesariamente el backed de este nodo (un autoeco
        # bloqueado se queda igual y no propaga), pero SI cambia
        # ``nodes_invested`` — que es exactamente lo que las guardas de
        # calidad de los padres esperan.  Sin esta semilla, la compra de
        # convergencia analizaba al hijo y el padre bloqueado no se enteraba
        # jamas.
        parent_keys = list(Edge.objects.filter(child_id=pos.key)
                           .values_list('parent_id', flat=True))
        return cls(pos.key, closed_keys, others, parent_keys,
                   _seed_audience(reseeded, pos.key), pos=pos,
                   source=current_closure_source())

    def cascade_seeds(self):
        # And the closed positions THEMSELVES.  Each was closed with the
        # length of its own part of the line as its distance, the links of a
        # materialised chain included, and the cascade only re-derives the
        # nodes it visits, which were their parents.  A position that already
        # had a faster mate below it (another proven child) kept the longer
        # distance for good: live on 26-Oct, a page sample put it at about
        # 0.15% of the closed positions, some of them 20 plies or more too
        # long.  Seeding them lets ``mate_distance_refresh`` compare each with
        # all its children, and a change climbs the chain from there as any
        # other does.
        return [self.key, *self.closed, *self.others]

    def backed_seeds(self):
        # ``others`` too: their value stands on a child that is exact now.
        return [self.key, *self.parents, *self.others, *self.audience]

    def to_payload(self):
        return {'cascade': self.cascade_seeds(), 'backed': self.backed_seeds(),
                'closed': self.closed, 'others': self.others,
                'parents': self.parents, 'audience': self.audience,
                **self.extra}

    @classmethod
    def from_payload(cls, key, payload, source=None, pos=None):
        payload = payload or {}
        return cls(key, payload.get('closed') or (),
                   payload.get('others') or (), payload.get('parents') or (),
                   payload.get('audience') or (), pos=pos, source=source,
                   extra={name: payload[name] for name in ('job', 'verify')
                          if name in payload})


def propagate_landings(landings):
    """Stage (b) of one or more landings: the climb through their ancestors.

    This is, call for call and in the same order, the code that ran at the
    end of ``ingest_analysis`` (the status cascade, the backed values, the
    arms that read them, the recheck once committed), moved and not
    rewritten.  For one landing it is the inline climb exactly, with the
    seed lists in the order they always had.  For several (a batch of the
    drainer, all with the same closure source) the seeds of all of them go
    into ONE cascade and ONE backed ascent, merged without duplicates and in
    key order, and the arms of each landing run after them in landing order
    (see propagation_queue for why that reaches the same values).

    Each landing's ``pos`` is its row as its own stage (a) left it: the
    inline caller passes the very object it saved, and the drainer reads the
    rows before the climb starts, because the arms below read it that way.

    Returns ``{landed key: summary}``, each with the keys the inline ingest
    always returned.  The cascade and backed counts are the whole call's,
    shared by every landing in a batch.
    """
    landings = list(landings)
    if not landings:
        return {}
    if len(landings) == 1:
        cascade_seeds = landings[0].cascade_seeds()
        backed_seeds = landings[0].backed_seeds()
    else:
        cascade_seeds = sorted({key for landing in landings
                                for key in landing.cascade_seeds() if key})
        backed_seeds = sorted({key for landing in landings
                               for key in landing.backed_seeds() if key})
    cascade = {}
    changed = backup_cascade(cascade_seeds, report=cascade)
    climb = {}
    backed = backup_backed_evals(backed_seeds, report=climb)
    from . import autosolve, idle_repair
    landed = {landing.key for landing in landings}
    closed_all = {key for landing in landings for key in landing.closed}
    # The rechecks of a batch share their reads until one of them writes
    # (see _RecheckMemo).
    memo = _RecheckMemo() if len(landings) > 1 else None
    summaries = {}
    for landing in landings:
        pos, parent_keys = landing.pos, landing.parents
        uncertainty = _uncertainty_expand([pos.key, *parent_keys])
        refuted = _witness_refuted_revisit(pos, parent_keys)
        # La cascada corta del descenso por valor: el nodo que se acaba de
        # mirar a fondo deja sus respuestas sin juzgar en la cola a precio de
        # mirada, que es como el walker encuentra el siguiente cuello de
        # botella en vez de volver a la misma punta.  Con el descenso df-pn
        # no hace nada.
        cascaded = _queue_value_cascade(pos)
        # The idle fleet's repairs: a shallow search this position now shows,
        # or a parent with no search of its own between it and a searched
        # position, is bought one more search for when nobody is requesting
        # (§ idle_repair).
        repaired = idle_repair.queue_from_landing(pos, parent_keys)
        # A mate this position now shows, in its own first line or in the
        # line through a child, is bought one pass of the solver
        # (§ autosolve).
        autosolved = autosolve.queue_from_landing(pos)
        # Once this landing has committed, the positions its ascents read
        # are read again: a landing beside it may have changed another of
        # their children where this one could not see it (see the block
        # above RECHECK_MAX_KEYS).  The parents of ``closed_keys`` are this
        # position and ``others``, already on the list.  In a batch the
        # cascade climbed for every landing at once, so what it changed
        # leaves out every landed and every closed position of the batch.
        skip = ({pos.key, *landing.closed} if len(landings) == 1
                else landed | closed_all)
        _recheck_once_committed(
            pos.key, [pos.key, *parent_keys, *landing.others],
            [key for key in cascade.get('changed', ()) if key not in skip],
            memo=memo)
        summary = {'backed_up': changed, 'backed_evals': backed,
                   'uncertainty_expanded': uncertainty,
                   'witness_refuted': refuted}
        if cascaded:
            summary['cascaded'] = cascaded
        if repaired:
            summary['repaired'] = repaired
        if autosolved:
            summary['autosolved'] = autosolved
        summaries[pos.key] = summary
    # And, after the rechecks of each landing, the rows where this climb
    # may have met another one (see the block above CLIMB_RECHECK_MAX_KEYS).
    _recheck_meeting_points_once_committed(landings[0].key, climb)
    return summaries

def _revoke_contradicted_mate(child, parent, prepared_proof):
    """Retira un cierre de mate que esta busqueda exhaustiva acaba de refutar.

    Solo actua sobre lo que la refutacion realmente cubre: un cierre de mate
    SIN certificar (``MATE_PV`` con ``proof`` distinto de ``ANDOR``) cuya
    distancia declarada cabe dentro de los plies que la busqueda agoto.  Una
    busqueda que no encuentra mate en N plies no dice nada sobre un mate en
    N+5, asi que un ``mate_in`` mayor (o desconocido) NO se toca.
    """
    winner_white, pv_rest = prepared_proof[0], prepared_proof[1]
    want = 'WHITE_WIN' if winner_white else 'BLACK_WIN'
    searched_plies = len(pv_rest) + 2
    if (child.status != want or child.closure != 'MATE_PV'
            or child.proof == 'ANDOR' or child.mate_in is None
            or child.mate_in > searched_plies):
        return []
    DBEvent.objects.create(kind='MATE_PROOF_DISPUTED', payload={
        'key': child.key, 'parent': parent.key,
        'winner': 'WHITE' if winner_white else 'BLACK',
        'max_plies': searched_plies, 'was_closed': True,
        'claimed_mate_in': child.mate_in})
    outcome = revoke_closure(child.key, reason='mate-witness-refuted',
                             mark_disputed=True)
    return outcome['revoked']


# QUE PASA CUANDO UN ANALISIS NUEVO TRAE OTRA LINEA DE MATE PARA UN HIJO QUE YA
# ESTABA CERRADO.  La pregunta se plantea sola en cuanto la linea nueva es MAS
# LARGA que la guardada y del mismo signo: ¿manda el minimo (la cota mas
# fuerte) o manda la ultima (la busqueda mas profunda)?
#
# NINGUNA DE LAS DOS, y la razon esta en lo que ``mate_in`` significa aqui.  No
# es una cota flotante sobre la distancia: es la LONGITUD DEL TESTIGO guardado
# en ``won_line``.  Los dos numeros son propiedades de dos lineas distintas, no
# dos mediciones de la misma cosa:
#
# * Quedarse con el minimo es exactamente el bug que Wolfram reporto, un nivel
#   mas abajo: una PV de motor con horizonte (``proof='ENGINE'``) puede ser
#   corta porque la defensa que la refuta cae fuera de la busqueda, y el minimo
#   la conserva para siempre.  El testigo de 4 plies del nodo Ne5 es justo eso.
# * Quedarse con la ultima porque sea mas profunda tampoco vale: la evidencia
#   llega por la PV del PADRE, y en un DAG el mismo hijo cuelga de padres
#   analizados a presupuestos distintos.  "La ultima" haria ping-pong entre
#   dos afirmaciones igual de incertificadas, y encima dejaria el numero
#   apuntando a una linea que no es la guardada.
#
# ASI QUE: un testigo sin certificar solo lo retira quien puede refutarlo — una
# busqueda exhaustiva de SU horizonte.  Esa maquinaria ya existe y no se
# duplica aqui: ``_revoke_contradicted_mate`` online, ``recertify_mates`` y la
# deuda de la flota (``enqueue_engine_debt``, que encola TODO ``MATE_PV`` con
# ``proof='ENGINE'``) en diferido.  Una linea nueva mas larga no refuta nada:
# no dice que el mate corto no exista, solo que esta busqueda no lo vio.
#
# LO QUE SI ES EVIDENCIA MEJOR es un veredicto ``PROVEN``: un certificado
# AND/OR exhaustivo.  Hasta ahora se tiraba a la basura cuando el hijo ya
# estaba cerrado (el bucle de ingesta solo miraba hijos UNKNOWN), y con el se
# tiraba la unica forma que tenia el sistema de CORREGIR una distancia online.
# Sustituye al testigo sin certificar entero — linea, distancia, ``proof`` y
# ``clock_slack`` — en cualquier direccion, que es la misma regla que
# ``recertify_mates`` aplica en diferido, aplicada donde el certificado ya
# estaba en la mano.  De propina saca al nodo de la cola de deuda.
def _adopt_certified_line(child, parent, prepared_proof):
    """Un certificado exhaustivo sustituye a un testigo sin certificar.

    Returns the keys whose closure changed (the child, whose proof and
    distance its parents inherit, and whatever its new line closed), or an
    empty list when nothing was adopted.
    """
    winner_white, pv_rest, _verdict, worst_run = prepared_proof
    want = 'WHITE_WIN' if winner_white else 'BLACK_WIN'
    if (child.status != want or child.closure != 'MATE_PV'
            or child.proof == 'ANDOR' or not pv_rest):
        return []
    was = {'proof': child.proof, 'mate_in': child.mate_in,
           'won_line': child.won_line}
    child.proof = 'ANDOR'
    child.won_line = ' '.join(pv_rest)
    child.mate_in = len(pv_rest)
    child.best_move = pv_rest[0]
    child.clock_slack = (logic.slack_from_run(worst_run)
                         if worst_run is not None
                         else logic.slack_from_witness_length(len(pv_rest)))
    child.save(update_fields=['proof', 'won_line', 'mate_in', 'clock_slack',
                              'best_move', 'updated'])
    DBEvent.objects.create(kind='MATE_WITNESS_CERTIFIED', payload={
        'key': child.key, 'parent': parent.key,
        'winner': 'WHITE' if winner_white else 'BLACK',
        'mate_in': child.mate_in, 'was_mate_in': was['mate_in'],
        'was_proof': was['proof'],
        'line_changed': was['won_line'] != child.won_line})
    # La linea nueva tambien tiene que ser navegable, igual que en el cierre.
    return [child.key, *materialise_won_line(child)['closed_keys']]


# ---------------- the cascade's reads, a wave at a time ----------------
#
# THE COST (26-Nov-2026).  Sampled live on the drainer, 31% of its time was
# these two lines of backup_cascade, run for every key it pops:
#
#     pos = Position.objects.get(key=key)
#     edges = list(Edge.objects.filter(parent=pos).select_related('child'))
#
# Two round trips per visit, each a few random reads of a 56 GB table, one
# after the other at queue depth 1.  A batch of 128 landings pops a few
# thousand keys.
#
# THE SCHEME.  The visit loop is untouched: same frontier, same pops in the
# same order, same rules, same writes, same parents climbed.  Only where a
# visit gets its row and its children from changes.
#
# * A WAVE.  When the popped key's edges are not in hand, the reader loads
#   them for the popped key AND every key still in the frontier whose edges
#   are not in hand (up to CASCADE_WAVE_KEYS): one query for their edges,
#   one for every row among them and their children not in hand.  The next
#   pops of that wave are answered from memory.  A frontier of N keys costs
#   two queries, not 2N, and the database fetches the rows of a whole wave
#   in one bitmap scan, prefetching its pages, instead of one page at a time.
# * WHAT IS KEPT is what the database returned: the column values of each
#   row and the (move, child) of each edge, never a model object.  Every
#   visit builds FRESH Position objects from them, so whatever a visit does
#   to its objects without saving them (the rewrite limit sets fields and
#   then declines the save) is not seen by a later visit, exactly as a fresh
#   ``get`` would not see it.
# * THE CASCADE'S OWN WRITES.  Its only write to a position is the save of
#   _CASCADE_WRITTEN_FIELDS (the helpers it calls write events, provenance,
#   claims and tasks, never a position).  Right after each save the reader
#   copies the saved fields into the values it keeps for that key, so a
#   later visit of the key, or of any parent that reads it as a child,
#   reads what the database now holds: what a fresh read would return.  So
#   in any schedule in which no other transaction writes these rows during
#   the call, every visit reads exactly what the per-key read reads, and the
#   call writes exactly the same values.  The tests in
#   test_cascade_bulk_reads hold the two readers to that.
# * EDGE ORDER.  Ties among children are broken by list order
#   (``_witness_rank``, the witness of a new closure).  The per-key query
#   had no ORDER BY; on Postgres its plan is an index scan of the
#   (parent, move_uci) unique index (checked live, 26-Nov), so it listed a
#   parent's edges by move, while SQLite listed them by id.  Both readers
#   now say ``by move`` out loud: on Postgres the same scan answers it, so
#   the order production climbed with is the one written down, and the two
#   readers agree on every backend.
# * OTHER TRANSACTIONS.  A row another transaction commits after its wave
#   was loaded is read as it was at the load, a second or two earlier than a
#   per-key read would read it.  Under READ COMMITTED that is a schedule the
#   per-key reads already allow (their own read can land on either side of
#   that commit), and the landing that wrote the row leaves its own climb,
#   which reads it after its commit, plus the recheck after commit (see
#   the block above RECHECK_MAX_KEYS).  Nothing reads from the cache across
#   calls: each call starts empty.
# * MEMORY.  Past CASCADE_CACHE_ROWS rows the reader forgets everything and
#   loads again on the next miss.  Forgetting is always safe: a reload reads
#   the database, which already holds every write of the call.
#
# ``ATOMICDB_CASCADE_BULK_READS = False`` puts back the per-key reads.
CASCADE_WAVE_KEYS = 512
CASCADE_CACHE_ROWS = 200_000
_CASCADE_WRITTEN_FIELDS = ['status', 'closure', 'proof', 'best_move',
                           'mate_in', 'clock_slack', 'updated']
# The two JSON columns no rule of the cascade reads; a helper that did read
# one would load it on access, from the database, as a deferred field does.
_CASCADE_DEFERRED_FIELDS = ('last_analysis', 'analysis_passes')


def cascade_bulk_reads_enabled():
    return bool(getattr(settings, 'ATOMICDB_CASCADE_BULK_READS', True))


class _CascadePerKeyReader:
    """The reads backup_cascade always made: two queries per visit."""

    def visit(self, key, frontier):
        del frontier
        pos = Position.objects.get(key=key)
        return pos, list(Edge.objects.filter(parent=pos)
                         .select_related('child').order_by('move_uci'))

    def wrote(self, pos):
        pass


class _CascadeBulkReader:
    """The same reads, a wave of the frontier at a time (see above)."""

    def __init__(self, wave_keys=None, cache_rows=None):
        self.wave_keys = wave_keys or CASCADE_WAVE_KEYS
        self.cache_rows = cache_rows or CASCADE_CACHE_ROWS
        self.fields = [field.attname for field in Position._meta.concrete_fields
                       if field.name not in _CASCADE_DEFERRED_FIELDS]
        self.index = {name: i for i, name in enumerate(self.fields)}
        self.alias = current_alias()
        self.rows = {}          # key -> list of column values, as stored
        self.edges = {}         # parent key -> [(edge id, move, child key)]
        self.queries = 0        # what the waves cost, for the tests

    def visit(self, key, frontier):
        if key not in self.edges:
            self._load_wave(key, frontier)
        values = self.rows.get(key)
        if values is None:
            raise Position.DoesNotExist(
                'Position matching query does not exist.')
        pos = self._position(values)
        edges = []
        for edge_id, move, child_key in self.edges[key]:
            edge = Edge(id=edge_id, parent_id=key, move_uci=move,
                        child_id=child_key)
            edge._state.adding, edge._state.db = False, self.alias
            child = self.rows.get(child_key)
            if child is None:
                # Forgotten since its wave, or not there at the load: read it
                # now, and leave the edge out if it is not there at all, as
                # the inner join of the per-key query does.
                child = self._load_rows([child_key]).get(child_key)
                if child is None:
                    continue
            edge.child = self._position(child)
            edges.append(edge)
        return pos, edges

    def wrote(self, pos):
        values = self.rows.get(pos.key)
        if values is None:
            return
        for name in _CASCADE_WRITTEN_FIELDS:
            values[self.index[name]] = getattr(pos, name)

    def _position(self, values):
        return Position.from_db(self.alias, self.fields, list(values))

    def _load_wave(self, key, frontier):
        if len(self.rows) > self.cache_rows:
            self.rows, self.edges = {}, {}
        wave = [key]
        for other in frontier:
            if len(wave) >= self.wave_keys:
                break
            if other not in self.edges:
                wave.append(other)
        by_parent = {parent: [] for parent in wave}
        for edge_id, parent, move, child_key in (
                Edge.objects.filter(parent_id__in=wave)
                .values_list('id', 'parent_id', 'move_uci', 'child_id')):
            by_parent[parent].append((edge_id, move, child_key))
        self.queries += 1
        for parent, rows in by_parent.items():
            rows.sort(key=lambda row: row[1])
            self.edges[parent] = rows
        wanted = {parent for parent in wave if parent not in self.rows}
        wanted.update(child for rows in by_parent.values()
                      for _id, _move, child in rows
                      if child not in self.rows)
        if wanted:
            self._load_rows(wanted)

    def _load_rows(self, keys):
        loaded = {}
        keys = list(keys)
        for start in range(0, len(keys), 5000):
            for values in (Position.objects
                           .filter(key__in=keys[start:start + 5000])
                           .values_list(*self.fields)):
                loaded[values[self.index['key']]] = list(values)
            self.queries += 1
        self.rows.update(loaded)
        return loaded


def backup_cascade(seed_keys, report=None):
    """Recalcula el STATUS hacia arriba hasta punto fijo (§3.3).

    Ya NO toca ``eval_cp``.  Durante un tiempo hubo aqui un minimax de evals
    "en el sitio" que pisaba la columna con el min/max sobre los hijos, y eso
    resultó ser el bug que la comunidad reportó como "la propagacion recursiva
    sigue rota": la eval respaldada tiene su propia columna, ``backed_eval``,
    con guardas de cobertura y de calidad, y este minimax no tenia ninguna de
    las dos.  Con los dos escribiendo el mismo campo ganaba el ultimo, asi que
    un nodo cuya busqueda propia de 512M decia 413 se publicaba como 506 — el
    min sobre tres hermanos con evals sembradas por una busqueda mas somera,
    mientras otras veintidos respuestas no tenian numero ninguno.

    Ahora cada columna significa una sola cosa: ``eval_cp`` es lo que dijo el
    ultimo analisis DE ESTA posicion, ``backed_eval`` es lo que su subarbol
    sabe, y ``best_known_eval`` elige entre ambas en un solo sitio.

    ``report``, a dict, gets the keys the cascade ``changed``, in the order
    it wrote them: a landing reads their parents again once it has committed
    (see the block above RECHECK_MAX_KEYS).
    """
    frontier = set(seed_keys)
    for pid in Edge.objects.filter(child_id__in=list(seed_keys)).values_list(
            'parent_id', flat=True):
        frontier.add(pid)
    changed_total = 0
    changed_keys = []
    rewrites = {}           # key -> writes by this call (CASCADE_REWRITE_LIMIT)
    cycling = set()
    guard = 0
    # How each visit reads its row and its children (see the block above
    # _CascadeBulkReader): one query per wave of the frontier, or the two
    # per key it always was.
    reader = (_CascadeBulkReader() if cascade_bulk_reads_enabled()
              else _CascadePerKeyReader())
    while frontier and guard < CASCADE_GUARD_LIMIT:
        guard += 1
        key = frontier.pop()
        pos, edges = reader.visit(key, frontier)
        if edges:
            statuses = [_supporting_status(pos, e) for e in edges]
            new_status = (pos.status if pos.status != 'UNKNOWN' else
                          logic.backup_status(pos.fen, pos.expanded, statuses))
            dirty = False
            if new_status != pos.status and pos.status == 'UNKNOWN':
                pos.status, pos.closure = new_status, 'MINIMAX'
                pos.proof = _minimax_proof(pos, edges, new_status)
                # Testigo del minimax: la arista hacia el mejor hijo exacto.
                # Entre varios hijos ganadores manda el VERIFICADO: la
                # estrategia que este arbol exporta no debe apoyarse en un
                # testigo ENGINE existiendo uno ANDOR/TERMINAL/TB al lado.
                want = new_status
                winning = [e for e in edges if e.child.status == want]
                witness = (
                    next((e for e in winning
                          if _child_is_verified(e.child)), None)
                    or next(iter(winning), None)
                    or next((e for e in edges
                             if e.child.status != 'UNKNOWN'), None))
                if witness:
                    pos.best_move = witness.move_uci
                # El DTM practico (min para el ganador, max para el perdedor,
                # y un hijo sin distancia la deja desconocida) lo pone el
                # refresco de abajo, que corre en esta misma vuelta: la regla
                # vive en UN sitio, ``mate_distance_refresh``.
                dirty = True
                _emit_closure_events(pos)
            if pos.closure == 'MINIMAX' and pos.status != 'UNKNOWN':
                inherited = _minimax_proof(pos, edges, pos.status)
                if inherited != pos.proof:
                    pos.proof = inherited
                    dirty = True
                slack = _minimax_slack(pos, edges)
                if slack != pos.clock_slack:
                    pos.clock_slack = slack
                    dirty = True
            if pos.status in ('WHITE_WIN', 'BLACK_WIN'):
                # refresco retroactivo del DTM: la distancia de un nodo ya
                # cerrado se RECALCULA desde sus hijos, en cualquier direccion.
                #
                # Aqui vivia el bug que Wolfram reporto (1.Nf3 d5): el bloque
                # OR solo se dejaba ACORTAR (``1 + hijo < pos.mate_in``),
                # mientras el AND de al lado ya recalculaba exacto.  Cuando un
                # hijo CORREGIA su distancia hacia arriba — porque su testigo
                # de motor resulto ser una cota de horizonte y la certificacion
                # lo alargo — el ancestro OR se quedaba con la cota vieja para
                # siempre: el padre enseñaba "≤M2" con un unico hijo ganador a
                # 4 plies, es decir mate en 3 (1+4 = 5 plies).  Nada en el
                # sistema podia volver a subir ese numero.
                #
                # Que se conserva: el minimo de las cotas ACTUALES sigue siendo
                # la mejor cota actual, asi que la propiedad de cota superior no
                # se pierde por recalcular en las dos direcciones — se pierde
                # justamente por NO hacerlo, que es quedarse con una cota que
                # ya no sostiene ningun hijo.
                new_mate, new_move = mate_distance_refresh(pos, edges)
                if (new_mate, new_move) != (pos.mate_in, pos.best_move):
                    pos.mate_in, pos.best_move = new_mate, new_move
                    dirty = True
            if dirty and rewrites.get(pos.key, 0) >= CASCADE_REWRITE_LIMIT:
                # A cycle that never rests (§ CASCADE_REWRITE_LIMIT): the
                # row keeps its last write and its parents are not climbed
                # from again by this call.
                cycling.add(pos.key)
                dirty = False
            if dirty:
                rewrites[pos.key] = rewrites.get(pos.key, 0) + 1
                # Solo las columnas que ESTA cascada decide.  Un save()
                # completo escribia la fila entera desde una lectura sin
                # bloqueo y REVERTIA lo que otro consumer acababa de
                # commitear en el mismo ancestro (visits, eval, backed,
                # priority, campaign, expanded...) — la misma carrera que
                # ingest_analysis documenta y evita con update_fields unas
                # llamadas mas arriba.  En PG la escritura espera al commit
                # ajeno y luego lo pisaba: perdida garantizada, no azar.
                pos.save(update_fields=_CASCADE_WRITTEN_FIELDS)
                reader.wrote(pos)
                changed_total += 1
                changed_keys.append(pos.key)
                for e in Edge.objects.filter(child=pos).values_list(
                        'parent_id', flat=True):
                    frontier.add(e)
    if frontier:
        DBEvent.objects.create(kind='CASCADE_GUARD', payload={
            'iterations': guard, 'remaining': len(frontier),
            'seed_count': len(seed_keys),
        })
    if cycling:
        DBEvent.objects.create(kind='CASCADE_CYCLE', payload={
            'keys': sorted(cycling)[:20], 'count': len(cycling),
            'limit': CASCADE_REWRITE_LIMIT, 'iterations': guard,
            'seed_count': len(seed_keys),
        })
    if report is not None:
        report['changed'] = list(changed_keys)
    # Hook del gestor de prueba: los pn/dn del cono que acaba de moverse.
    # Va DESPUES del punto fijo exacto a proposito — la prueba se apoya en el
    # status, no al reves — y nunca puede tumbar una ingesta: unos numeros de
    # prueba viejos ordenan peor, no mienten.
    # Inside the drainer's batch the same call is made once the batch has
    # committed instead (see the block above proof_refresh_after_commit).
    seeds = list(seed_keys) + changed_keys
    sink = _proof_refresh_sink.get()
    if sink is not None:
        sink.append(seeds)
    else:
        proof.refresh_proof_numbers(seeds)
    return changed_total


# ---------------- the proof numbers of a drained batch ----------------
#
# THE COST (13-Nov-2026).  Profiled on the live drainer during a backlog,
# the pn/dn refresh was 65% of its time: 46% in the hook above, inside the
# batch transaction, and 19% in the refresh of the landed keys after the
# commit (propagation_queue._after_commit), which climbed again from keys
# the hook had already climbed from, with a cold carrier cache.
#
# THE RULE.  In a drained batch the hook leaves its call here and the batch
# makes the same calls, with the same seeds and in the same order, right
# after its commit and before anything else that follows it (the rechecks).
# The pn/dn read only ``key``, ``fen``, ``status`` and ``eval_cp`` (plus the
# solve gate's columns, which nothing here writes), and between the hook
# and the commit the batch writes none of them: the backed ascent writes the
# backed columns, the arms queue tasks.  So each call reads what it read in
# the transaction, and writes what it wrote.  The landed keys are seeds of
# every one of those calls, so their separate refresh after the commit, a
# second climb over unchanged rows, is gone.  Outside the transaction a row
# another transaction holds is no longer skipped (_refresh_campaign), so the
# calls only ever reach further.  Values and closures never read pn/dn.
_proof_refresh_sink = contextvars.ContextVar('atomicdb_proof_refresh_sink',
                                             default=None)


@contextlib.contextmanager
def proof_refresh_after_commit():
    """Collect the proof refreshes backup_cascade would make in here.

    Yields the list of seed lists, one per cascade, in call order; the
    caller passes them to refresh_collected_proof_numbers once it has
    committed.  Leave the block before the commit: a cascade that runs in a
    commit hook (a recheck) refreshes at once, as everywhere else.
    """
    calls = []
    token = _proof_refresh_sink.set(calls)
    try:
        yield calls
    finally:
        _proof_refresh_sink.reset(token)


def refresh_collected_proof_numbers(calls):
    """The refreshes proof_refresh_after_commit collected, in order."""
    for seeds in calls:
        proof.refresh_proof_numbers(seeds)


def closable_rows(keys):
    """The open positions among ``keys`` that their children decide now, as
    ``{key: (row, status, edges)}``.

    One step of backup_cascade, read only: the edges of the row, the status
    each child can SUPPORT (_supporting_status) and logic.backup_status, the
    three calls the cascade makes, so a position returned here is one the
    cascade would close.  Two indexed reads whatever the number of keys, and
    nothing is written.  recascade_status asks it of the whole table, a
    landing of what it touched once it has committed (see the block above
    RECHECK_MAX_KEYS) and sweep_stale_backed of its batches.
    """
    rows = {row.key: row for row in Position.objects.filter(
        key__in=list(keys), status='UNKNOWN').only(
            'key', 'fen', 'status', 'expanded')}
    edges = {}
    for edge in (Edge.objects.filter(parent_id__in=list(rows))
                 .select_related('child')
                 .defer('child__last_analysis', 'child__analysis_passes')):
        edges.setdefault(edge.parent_id, []).append(edge)
    decided = {}
    for key, row in rows.items():
        children = edges.get(key)
        if not children:
            continue
        status = logic.backup_status(
            row.fen, row.expanded,
            [_supporting_status(row, edge) for edge in children])
        if status != 'UNKNOWN':
            decided[key] = (row, status, children)
    return decided


def _status_eval(status):
    return {'WHITE_WIN': 10_000, 'BLACK_WIN': -10_000, 'DRAW': 0}.get(status)


def fresh_context_enabled():
    """Interruptor de la regla fresh-context (encendida por defecto).

    Existe para la ventana de despliegue: hasta que ``backfill_clock_slack``
    pase, la base viva tiene ``clock_slack`` NULL en todas partes y la regla
    bloquea cierres nuevos a traves de aristas tranquilas.  Bloquear cierres
    es CONSERVADOR (no cierra de menos por error, cierra de menos por
    prudencia), pero el propietario puede querer decidir cuando pagar ese
    precio.
    """
    return bool(getattr(settings, 'ATOMICDB_FRESH_CONTEXT', True))


def _supporting_status(pos, edge):
    """Status del hijo TAL COMO puede sostener el cierre de ``pos``.

    Un hijo decisivo alcanzado por arista tranquila sin margen de reloj no
    sostiene nada: para el padre cuenta como UNKNOWN, que es exactamente
    "todavia no lo sabemos", no "es tablas".  Las tablas y los UNKNOWN pasan
    tal cual: las tablas son inmunes al reloj (subirlo solo degrada victorias)
    y un UNKNOWN ya no sostiene nada.

    IMPORTANTE: esto endurece los cierres NUEVOS.  Los ya existentes no se
    re-derivan con esta regla — ver ``revoke_closure``, que sigue usando el
    backup liso — porque hacerlo antes del backfill desharia el arbol entero
    por un NULL, no por una refutacion.
    """
    child = edge.child
    if child.status in ('UNKNOWN', 'DRAW') or not fresh_context_enabled():
        return child.status
    if logic.edge_supports(pos.fen, edge.move_uci, child.clock_slack):
        return child.status
    return 'UNKNOWN'


def _minimax_slack(pos, edges):
    """``clock_slack`` de un cierre MINIMAX desde el de sus hijos."""
    if pos.status not in ('WHITE_WIN', 'BLACK_WIN'):
        return None            # las tablas no llevan slack
    mover_win = ('WHITE_WIN' if pos.fen.split()[1] == 'w' else 'BLACK_WIN')
    if pos.status == mover_win:
        winning = [(e.move_uci, e.child.clock_slack) for e in edges
                   if e.child.status == pos.status]
        return logic.minimax_slack(pos.fen, winning, [], mover_wins=True)
    return logic.minimax_slack(
        pos.fen, [], [(e.move_uci, e.child.clock_slack) for e in edges],
        mover_wins=False)


def mate_distance_refresh(pos, edges, loop_check='raise', overrides=None):
    """``(mate_in, best_move)`` de un nodo DECISIVO ya cerrado, desde sus hijos.

    ``loop_check`` and ``overrides`` belong to the rule against distances
    counted round a repetition (see the block above _loser_distance):
    ``'raise'``, the cascade's, looks for such a loop only when a loser node
    would lengthen; ``'always'``, the listed repair's, looks whenever a child
    sets the number.  ``overrides`` maps a key to the ``(mate_in, best_move)``
    a caller holds in memory and has not written yet (the backfill's
    overlay), so the walk reads what the caller reads.

    UNA sola regla, y publica: la usan la cascada exacta y el backfill
    ``backfill_mate_distance``, que asi convergen al MISMO punto fijo en vez de
    a dos parecidos.  Solo lee ``status``/``closure``/``proof``/``mate_in``/
    ``won_line``/``best_move`` del nodo y de los hijos, de modo que sirve
    igual con filas ORM que con proyecciones ligeras.

    * Nodo OR (gana el que mueve): ``min(testigo propio, 1 + mejor hijo
      ganador)``.  El minimo sobre el subconjunto de hijos CERRADOS es una
      cota, no un exacto, asi que un hijo puede acortar la distancia pero no
      alargarla por encima de la linea que el propio nodo tiene guardada.  Un
      cierre MINIMAX no guarda linea ninguna: su distancia es exactamente la
      de sus hijos, en las dos direcciones — ahi estaba el bug.
    * Nodo AND (pierde el que mueve): ``1 + max`` sobre TODOS los hijos, y solo
      con todos informados.  Eso es informacion completa, luego es exacto, y
      por eso si puede superar al testigo propio: el testigo sigue UNA defensa
      y el defensor elige la peor.  Con informacion parcial y testigo propio,
      ``max(testigo propio, 1 + hijos cerrados)``: los hijos ya cerrados son
      un suelo del exacto, y un testigo mas corto que una defensa conocida es
      horizonte.  Sin testigo propio, la distancia almacenada se queda.
    * Sin nada que nombrar, la distancia se queda en ``None``: un numero que
      ya no sostiene ningun hijo es peor que no tener numero.
    """
    mover_win = 'WHITE_WIN' if pos.fen.split()[1] == 'w' else 'BLACK_WIN'
    if pos.status != mover_win:
        return _loser_distance(pos, edges, loop_check, overrides)

    winners = [e for e in edges if e.child.status == pos.status
               and e.child.mate_in is not None]
    best = min(winners, key=_witness_rank) if winners else None
    own = _own_witness_plies(pos)
    derived = 1 + best.child.mate_in if best else None
    new_mate = min([d for d in (own, derived) if d is not None], default=None)
    from_child = best is not None and derived == new_mate
    if from_child and (new_mate != pos.mate_in
                       or (pos.best_move != best.move_uci
                           and _child_is_verified(best.child))):
        # el mate probado mas corto, y a igualdad el CERTIFICADO (F4b)
        return new_mate, best.move_uci
    if not from_child and new_mate != pos.mate_in:
        line = (pos.won_line or '').split()
        if own is not None and line:
            # la distancia vuelve a ser la del testigo propio (el hijo que la
            # acortaba se perdio): el testigo exportado vuelve con ella
            return new_mate, line[0]
    return new_mate, pos.best_move


# ---------------- a repetition cannot lengthen a mate ----------------
#
# THE CASE (25-Nov-2026).  db0d0bb0 (Black to move, MATE_PV, some replies
# still open) read M145: 289 plies over a won line of 30.  Its reply ...Ra5
# led to 578b4b77 (White, MINIMAX), whose only closed move Bd2 led to
# a1753496 (Black, every reply closed), whose reply ...Ra8 led to a09a3f5b
# (White), whose only closed move Bc1 led back to db0d0bb0.  Each of the four
# took its number from the next one: the side that is mated takes its longest
# reply, so db0d0bb0 took 1 + 578b4b77 over its own 30, and the loop had no
# finite solution.  Every lap added four plies, CASCADE_REWRITE_LIMIT stopped
# each cascade after 32 writes, and the next cascade went on from there.
#
# THE RULE.  A defence that repeats back into a position already proven
# cannot make that position's mate longer: the winner who meets it again
# plays on from the position as before.  So when the side that is mated
# would take a reply's number, and the chain of moves that number stands on
# (_support_next) comes back to the position itself within MATE_SUPPORT_HOPS,
# that reply is set aside and the next longest one is looked at, until one
# does not come back or what is left is the position's own witness.  If
# nothing is left on a position whose replies are all closed, its distance
# becomes unknown (None); the status stays, only the number goes.
#
# WHEN IT LOOKS.  A loop can only inflate by raising, so the cascade looks
# only when a loser node would lengthen (one indexed query per hop of the
# chain, and the chain ends at the first own witness).  The listed repair
# (backfill_mate_distance --keys-file) looks whenever a child sets the
# number, so a loop already inflated and at rest is found too.
# CASCADE_REWRITE_LIMIT stays as the backstop for loops longer than the hop
# limit.
MATE_SUPPORT_HOPS = 64


class _SupportNode:
    """What _support_next reads of a position (see _own_witness_plies)."""

    __slots__ = ('key', 'fen', 'status', 'closure', 'proof', 'won_line',
                 'mate_in', 'best_move')

    def __init__(self, key, fen, status, closure, proof, won_line, mate_in,
                 best_move):
        self.key, self.fen, self.status = key, fen, status
        self.closure, self.proof, self.won_line = closure, proof, won_line
        self.mate_in, self.best_move = mate_in, best_move


def _support_next(node, children):
    """The child the distance of ``node`` stands on, or ``None``.

    ``children`` are ``(move, key, status, mate_in)``.  The side that mates
    stands on its shortest winning child, the stored best move first among
    equals; the side that is mated on its longest reply that still fits
    under its stored number (a reply longer than that is one the position
    has set aside, or a raise not written yet: with no witness of its own
    and no reply that fits, the longest reply).  Either one stands on
    nothing below when its own witness gives the number or when no child
    gives it.  A position with no number, or a mated one whose replies have
    none, stands on the move it was closed through (``best_move``) while
    that move is still a win for the same side.
    """
    if node.status not in ('WHITE_WIN', 'BLACK_WIN'):
        return None
    mover_win = 'WHITE_WIN' if node.fen.split()[1] == 'w' else 'BLACK_WIN'
    own = _own_witness_plies(node)
    same = [c for c in children if c[2] == node.status and c[3] is not None]
    if node.mate_in is None or (node.status != mover_win and own is None
                                and not same):
        # No number, or a number no counted reply holds up: what is left of
        # it stands on the move it was closed through, if that is still a
        # win for the same side.
        if own is not None:
            return None
        through = [c for c in children if c[0] == node.best_move
                   and c[2] == node.status]
        return through[0][1] if through else None
    if node.status == mover_win:
        if not same:
            return None
        best = min(same, key=lambda c: (c[3], c[0] != node.best_move, c[0]))
        if own is not None and own <= 1 + best[3]:
            return None
        return best[1]
    fitting = [c for c in same if 1 + c[3] <= node.mate_in]
    if not fitting:
        if own is not None or not same:
            return None
        # No reply fits under a number nothing of its own holds up: a raise
        # still on its way, and it is the longest reply that will set it.
        fitting = same
    top = max(fitting, key=lambda c: (c[3], c[0] == node.best_move, c[0]))
    if own is not None and own >= 1 + top[3]:
        return None
    return top[1]


def support_reaches(start, target, hops=None, overrides=None):
    """True when the chain of moves the distance of ``start`` stands on
    reaches ``target`` within ``hops`` positions (see the block above).

    One indexed query per position, on the edges of its parent column; the
    position's own columns come in the same rows.  A chain that ends, comes
    back to a position it already passed without passing ``target``, or
    runs past ``hops`` does not reach it.
    """
    overrides = overrides or {}
    hops = MATE_SUPPORT_HOPS if hops is None else hops
    key, seen = start, set()
    for _hop in range(hops):
        if key == target:
            return True
        if key is None or key in seen:
            return False
        seen.add(key)
        rows = list(Edge.objects.filter(parent_id=key).values_list(
            'move_uci', 'child_id', 'child__status', 'child__mate_in',
            'parent__fen', 'parent__status', 'parent__closure',
            'parent__proof', 'parent__won_line', 'parent__mate_in',
            'parent__best_move'))
        if not rows:
            return False
        fen, status, closure, proof, won_line, mate_in, best_move = rows[0][4:]
        if key in overrides:
            mate_in, best_move = overrides[key]
        node = _SupportNode(key, fen, status, closure, proof, won_line,
                            mate_in, best_move)
        children = [(move, child, child_status,
                     overrides[child][0] if child in overrides else child_mate)
                    for move, child, child_status, child_mate, *_rest in rows]
        key = _support_next(node, children)
    return False


def _loser_distance(pos, edges, loop_check='raise', overrides=None):
    """The loser-to-move half of mate_distance_refresh (see its docstring
    and the block above MATE_SUPPORT_HOPS)."""
    dists = [e.child.mate_in for e in edges]
    full = bool(dists) and all(d is not None for d in dists)
    own = _own_witness_plies(pos)
    if not full and own is None:
        return pos.mate_in, pos.best_move
    if full:
        counted = list(edges)
        floor = None
    else:
        # Partial information under a witness of its own (quasa, 20-Nov):
        # the witness follows ONE defence, and the replies already closed
        # are a FLOOR under the exact ``1 + max`` of full information,
        # which can only add replies to the max.  A stored line shorter
        # than a reply already known to last longer is a horizon of the
        # search that wrote it.  The floor is taken over the witness, never
        # over the stored number, so a child that later shortens brings the
        # parent back down.
        counted = [e for e in edges if e.child.status == pos.status
                   and e.child.mate_in is not None]
        floor = own
    candidate = max([1 + e.child.mate_in for e in counted]
                    + ([floor] if floor is not None else []))
    key = getattr(pos, 'key', None)
    looks = key is not None and (
        loop_check == 'always'
        or (loop_check == 'raise'
            and (pos.mate_in is None or candidate > pos.mate_in)))
    excluded = set()
    if looks:
        for edge in sorted(counted, key=lambda e: (-e.child.mate_in,
                                                   e.move_uci)):
            length = 1 + edge.child.mate_in
            if floor is not None and length <= floor:
                break           # the own witness gives the number from here
            if (loop_check == 'raise' and pos.mate_in is not None
                    and length <= pos.mate_in):
                break           # no longer a raise: nothing to inflate
            if not support_reaches(edge.child.key, key,
                                   overrides=overrides):
                break
            excluded.add(edge.move_uci)
    if not excluded:
        return candidate, pos.best_move
    rest = [e for e in counted if e.move_uci not in excluded]
    if full:
        # A reply set aside is no longer a known distance: the own witness
        # is a floor again, exactly as under partial information.
        floor = own
    lengths = [1 + e.child.mate_in for e in rest]
    value = max(lengths + ([floor] if floor is not None else []),
                default=None)
    move = pos.best_move
    if move in excluded:
        # The exported defence must not be the one that comes back here.
        line = (pos.won_line or '').split()
        source = max(rest, key=lambda e: (e.child.mate_in, e.move_uci),
                     default=None)
        if source is not None and 1 + source.child.mate_in == value:
            move = source.move_uci
        elif own is not None and own == value and line:
            move = line[0]
        else:
            move = None
    return value, move


def _own_witness_plies(pos):
    """Distancia que este nodo sostiene POR SI MISMO, o ``None``.

    Un cierre ``MATE_PV`` lleva su propia linea re-verificada jugada a jugada:
    ese numero no lo derivo de las filas de sus hijos y por tanto ningun hijo
    puede ALARGARLO — si la linea guardada es una cota de horizonte del motor,
    quien la retira es la certificacion (``recertify_mates``, la deuda de la
    flota, ``_revoke_contradicted_mate``), no un minimax sobre hermanos.

    Las filas historicas que cerraron por MATE_PV antes de que existiera la
    columna ``won_line`` no tienen linea que medir; su ``mate_in`` almacenado
    sigue siendo una afirmacion propia, asi que vale de testigo.

    Cualquier otro cierre (MINIMAX, TB, SOLVE) no afirma distancia por su
    cuenta: la suya es exactamente la de sus hijos.
    """
    if pos.closure != 'MATE_PV':
        return None
    if pos.proof == TB_LINE_VERDICT:
        return None             # the line ends in a TB win, not in mate
    line = (pos.won_line or '').split()
    return len(line) if line else pos.mate_in


def _witness_rank(edge):
    """Orden del testigo exportable: mate mas corto, y a igualdad, VERIFICADO.

    La distancia manda porque es la unica parte que un usuario puede
    comprobar jugando; el desempate por certificacion es el arreglo de F4b:
    con dos mates de la misma longitud, exportar el que tiene prueba
    exhaustiva en vez del primero que devolvio el movegen.
    """
    return (edge.child.mate_in, 0 if _child_is_verified(edge.child) else 1)


# ---------------- valor RESPALDADO (backed eval) ----------------
#
# CONVENCION DE SIGNO.  Todo lo que hay aqui vive en perspectiva BLANCA,
# exactamente como ``eval_cp``.  Un negamax en perspectiva blanca es un
# minimax liso: max en un nodo con blancas al turno, min con negras.  Dentro
# de este modulo NO hay ni un solo cambio de signo; el unico flip a la
# perspectiva del que mueve ocurre una vez por ply, al pintar, en views.py.
#
# QUE ES.  ``eval_cp`` es la eval ALMACENADA del nodo: la que dejo su ultimo
# analisis.  ``backup_cascade`` la refina en el sitio, pero SOLO en nodos
# completamente expandidos y sin guardas de cobertura, y cada analisis nuevo
# la vuelve a pisar con la lectura puntual del motor.  ``backed_eval`` es un
# valor aparte y explicito: el negamax sobre los hijos con informacion,
# usando el backed del hijo si existe y su eval almacenada si no.  Ninguna
# pisa a la otra, y el respaldo atraviesa tambien lo que la cascada se niega
# a tocar (expansiones parciales de /goto/).
#
# GUARDAS (§ refinamiento de fase A).  Sobre una lista de jugadas COMPLETA
# (``expanded`` y todos los hijos informados) el negamax es el minimax de
# verdad y sustituye a la eval propia en cualquier direccion.  Sobre
# cobertura PARCIAL solo vale como "valor que el que mueve puede alcanzar":
# un hijo analizado demuestra que ese valor esta disponible, pero los hijos
# sin mirar pueden esconder algo mejor.  Por eso, con cobertura parcial, el
# valor solo se mueve en la direccion que FAVORECE al que mueve (max en un
# nodo OR, min en uno AND) y nunca en la contraria.  Asi el nodo OR (el
# atacante de la conjetura) jamas baja sin cobertura completa, y el nodo AND
# (el defensor) jamas sube: el min parcial es sistematicamente optimista para
# el atacante y queda vetado.
#
# CALIDAD.  Un valor respaldado arrastra el presupuesto de busqueda que lo
# sostiene.  Con cobertura parcial, un hijo solo puede desplazar la eval
# propia si su respaldo pesa al menos tanto como la busqueda que produjo esa
# eval propia: asi un analisis de 128M no pisa lo que respaldo uno de 10B.
# Un hijo con status PROBADO pesa mas que cualquier busqueda.
BACKED_MAX_PLIES = 64        # tope de profundidad del ascenso (generoso)
# A node can be woken once per LEVEL of the ascent, so the level bound above
# is already a bound per node.  This used to be 2 ("the DAG may come back to
# a node through another child"), which was a guess about how many roads
# lead to a position: the third wake was dropped WITHOUT A TRACE and the node
# kept what it had computed on its second visit, standing on a value its
# child no longer held (invariant 5).  Shuffling lines reach one position by
# many move orders of different lengths, which is why the community read it
# as a repetition bug: ``903168f5`` kept "490 via d8a5" while d8a5 said 522
# (Eclipsia, 4-Oct) and ``4e2549a5`` kept 916 under a 1163 (moky, 15-Sep).
# A sweep suffers it most: a 2000-seed batch shares one visit counter, so
# ``recascade_backed`` left stale ancestors of its own on every pass.
#
# The two bounds that remain, levels and recomputes, both leave a
# ``BACKED_GUARD`` event.  So does this one, should anybody lower it again.
# What the cap must never be asked to do again is to stop an ascent that
# has no resting state: that is a defect of the value being computed, and
# it is fixed where the value is computed, not by cutting the ascent short.
BACKED_MAX_REVISITS = BACKED_MAX_PLIES
BACKED_MAX_NODES = 50_000    # tope duro de recomputos por llamada
BACKED_EPSILON_CP = 10       # ruido que no merece seguir subiendo
# TOLERANCIA DE LA GUARDA DE CALIDAD.
#
# La guarda nacio para que un analisis de 8M no pisara lo que respaldo uno de
# 10B.  Comparada de forma estricta hacia tambien esto (caso real, 28-jul):
# un nodo con 128.111.808 nodos propios y un hijo con 128.007.926 de soporte.
# Una diferencia del 0,08% — la misma busqueda, practicamente — bloqueaba un
# desplazamiento favorable al que mueve, y la pagina mostraba 416 en la fila
# del hijo mientras la cabecera del padre seguia diciendo 369.
#
# Media orden de magnitud es la linea: separa "la misma busqueda" de "una
# busqueda seria contra una superficial", que es lo unico que la guarda
# queria distinguir.
BACKED_QUALITY_TOLERANCE = 0.5
PROVEN_QUALITY = 1 << 60     # calidad de un valor exacto (gana a toda busqueda)
# TOPE DEL PASEO QUE BUSCA LA REPETICION (§ _draw_cycling_children).  Mismo
# tope de cordura que ``FRONTIER_DESCENT_MAX_PLIES``: una espina mas larga que
# esto se deja pasar SIN reclamar ciclo, que es el error seguro.
BACKED_CYCLE_MAX_PLIES = 32
# How many positions the valuation of ONE returning child may re-read
# (see _value_on_line).  A loop is a handful of plies and a nest of them a
# few dozen; past this the walk's own verdict stands and the child is worth
# the draw, which is what it was worth before this budget existed.
BACKED_CYCLE_MAX_NODES = 64
# A wall-clock cap on the same valuation, per top-level call (CYCLE_DEADLINE_1019).
# The node budget above does not count the spine walks that every re-read
# position runs (_draw_cycling_children), and on 19-Oct-2026 a family full of
# loops turned that product into ten-minute ingests that held row locks and
# stalled the other writers.  Past the deadline the walk's verdict stands,
# exactly as when the node budget runs out.
BACKED_CYCLE_MAX_SECONDS = 1.0
_cycle_deadline = [0.0]

_BACKED_FIELDS = ['backed_eval', 'backed_move', 'backed_plies', 'backed_nodes']


class _ChildValue:
    """Lo que un hijo aporta al negamax del padre."""

    __slots__ = ('move', 'value', 'quality', 'plies', 'key', 'spine', 'cycles',
                 'floor', 'claim', 'returns', 'exact', 'circular', 'mate_in')

    def __init__(self, move, value, quality, plies, key=None, spine=None,
                 floor=False, exact=False, mate_in=None, claim=False):
        self.move, self.value = move, value
        self.quality, self.plies = quality, plies
        # The child's status is decided: its value is the truth, borrowed
        # from nobody, and no loop of pointers can pass through it.
        self.exact = exact
        # A decided win or loss: the plies to mate from the child, when
        # somebody counted them (``Position.mate_in``).  Only ties read it
        # (see _proof_rank).
        self.mate_in = mate_in
        # The child never had a search of its own and BORROWED this number
        # from the replies somebody opened (see is_floor).  What that is
        # worth to the parent is decided by the negamax, same as ``cycles``.
        self.floor = floor
        # The child never had a search of its own and its number is the one
        # an engine line through here left on it, borrowed from nobody (see
        # is_unsearched_claim).  The certificate holds against it as against
        # a floor (see the block above is_floor).
        self.claim = claim
        # Lo que necesita el paseo de repeticion: a donde lleva esta arista y
        # por donde sigue el hijo prestandose el valor.  ``spine`` solo se
        # rellena cuando el valor es PRESTADO: un status probado o una eval
        # propia no vienen de ninguna espina y no pueden ciclar.
        self.key, self.spine = key, spine
        # Lo pone el paseo (§ _draw_cycling_children) y lo VALORA el negamax
        # (§ _backed_for): el hecho del grafo — esta arista vuelve al padre —
        # se separa de lo que ese hecho vale, porque cuanto vale depende de
        # quien mueve y el paseo no tiene perspectiva.
        self.cycles = False
        # The parent's pointer through this move would close a loop: the
        # walk found the value coming back (set by backup_backed_evals,
        # kept when the returning line is valued), or the level is about to
        # write that loop (see _open_pointer_loops).  It only loses ties
        # (see _best_child).
        self.returns = False
        # The child's pointers run into a loop that does not pass through
        # the parent: its number is not shown to come from anywhere.  Set by
        # the walk of backup_backed_evals; it too only loses ties.
        self.circular = False


# ---------------- an echo is no value ----------------
#
# THE CASE (cz_eclipsia's rook ending below 795ffd96, 26-Oct-2026).  The 1208
# that a loop of pointers held on 20-Oct was still there after #77 and #80:
# 63 positions stood on each other at 1208, at distances that grew from
# about 2,500 to 3,365 plies, and an 8-pass recascade did not end it.  No
# loop of pointers held it at rest, so the loop rule had nothing to value:
# whenever one of them was recomputed it took the 1208 of a neighbour that
# had not been yet, one ply further, and the neighbour did the same a level
# later.  The number outlived its source by a week, and on the way it fooled
# the repetition walk: the top, 795ffd96 (own search 1234), read its three
# searched moves as lines that come back to it and published a draw.
#
# THE RULE.  A distance counts the plies of the chain of pointers that leads
# to the analysis a number comes from, and such a chain never repeats a
# position.  In a 10% page sample of production the same day, the only
# distances past 128 plies were this family's 1208; the ascent itself is
# BACKED_MAX_PLIES levels deep.  A distance past BACKED_ECHO_PLIES was
# counted round a cycle by a number that kept travelling after its source
# was gone: an echo.  An echo is no value.  The position stands for its own
# measure, like any position nobody has backed, and the next recompute of it
# writes what its moves are worth today.
#
# Nothing below that distance changes.  A position does not need this rule
# to forget its own echo: what it writes comes from its children, each of
# them read through this rule.
BACKED_ECHO_PLIES = 4 * BACKED_MAX_PLIES


def _child_contribution(move_uci, status, eval_cp, backed_eval, backed_nodes,
                        nodes_invested, backed_plies, child_key=None,
                        backed_move=None, mate_in=None):
    """Valor y calidad de un hijo, en perspectiva blanca.

    Un status resuelto entra con su valor de VERDAD (mate/tablas) y calidad
    de prueba; nunca con una eval. Si no, manda el backed del hijo, y solo en
    su ausencia su eval puntual.
    """
    exact = _status_eval(status)
    if exact is not None:
        return _ChildValue(move_uci, exact, PROVEN_QUALITY, 0, child_key,
                           exact=True, mate_in=mate_in)
    if backed_eval is not None and (backed_plies or 0) <= BACKED_ECHO_PLIES:
        # La calidad del mejor conocimiento del hijo es TODO lo invertido en
        # el, no solo el soporte de la hoja que respaldo el valor.  Con solo
        # ``backed_nodes`` la cadena quedaba clavada en la hoja mas debil:
        # cualquier ancestro con busqueda propia honda bloqueaba, la compra
        # de convergencia le compraba al hijo un analisis profundo que subia
        # ``nodes_invested``... y esta contribucion no lo miraba, asi que el
        # bloqueo era permanente y silencioso (caso Wolfram, 28-jul: espinas
        # de 2.6B bloqueando respaldos con soporte 128M para siempre).  El
        # propio nodo ya ENSEÑA su backed como mejor conocimiento; su padre
        # debe verlo con el peso de todo lo que lo corrobora.
        return _ChildValue(move_uci, backed_eval,
                           max(backed_nodes or 0, nodes_invested or 0),
                           backed_plies or 0, child_key, backed_move,
                           floor=is_floor(status, nodes_invested, backed_eval))
    if eval_cp is not None:
        return _ChildValue(move_uci, eval_cp, nodes_invested or 0, 0,
                           child_key, claim=not (nodes_invested or 0))
    return _ChildValue(move_uci, None, 0, 0, child_key)


def _better_for_mover(value, reference, stm_white):
    return value > reference if stm_white else value < reference


# ---------------- the floor: a borrowed number is not a value ----------------
#
# THE CASE (Eclipsia, 5-Oct).  After 1. e3 d6 2. Nc3 the position had 648M
# nodes of its own, two current lines, and said -743 with ...e5.  Its header
# read -363 through ...Bh3: a move outside both lines, which nobody had
# searched, and whose position knew ONE of White's thirty replies, valued from
# an 8M search two plies further down.  "The best move after Nc3 was b5, which
# is completely wrong and dangerous to include as the best line for either
# color."  Searched at 128M, ...Bh3 came back at +1491.
#
# WHAT WENT WRONG IS A DIRECTION, NOT A WEIGHT.  A position that was never
# searched and knows only some of its replies does not have a value.  Its
# number is the best of the replies somebody happened to open: what its mover
# gets AT LEAST, a floor, and every reply nobody opened may be better for that
# mover.  One ply up the same number is read from the other side of the
# board, and there it is a CEILING on what the move can bring.
#
# AND THE PARENT'S OWN SEARCH HAD ALREADY SPOKEN.  Two or more current lines
# are the engine's word that no move outside them is better for the mover
# than the last of them (see _showcase_bound).  That certificate is what lets
# a table with unopened moves be read as complete; here a move it covers came
# back claiming to beat it, on the strength of one opened reply.
#
# THE RULE.  The certificate holds against a floor.  A move outside the
# position's current lines that nobody has searched is not taken at a number
# better for the mover than the last of those lines.  It is read as what the
# certificate already calls it, a move nobody has valued, and the question is
# bought like every other open one (see _queue_quality_convergence).
#
# WHAT THIS DOES NOT TOUCH.  A child an engine searched backs up against any
# parent, as ordered on 8-Aug and 15-Aug: 128M moves 10B.  A move that heads
# one of the current lines refines its line however it is supported, which is
# the reported case of 28-Jul (369 in the header under a row at 416).  And a
# position with no certificate, a single line or none, has nothing to hold
# against anybody: a walked line shows what it leads to, as before.
#
# AND IT HOLDS AGAINST AN UNSEARCHED CLAIM TOO (cz_eclipsia, 28-Nov-2026).
# Below 14. h5 Qxe5 the whole line read +15.50 for White, nine plies deep,
# and all of it stood on 18. Ne4 h6: a move nobody had searched, carrying the
# number an engine line through it had left there in August.  At 18. Ne4 the
# own search's move ...d3 had since been proven lost, and a fresh 128M pass
# over the unsolved moves, ...h6 among them, put ...Rh4 at +16.25 and ...Bd2
# at +17.51 above three mates for White: ...h6 was rated no better for Black
# than a mate in 13.  The claim veto (see _backed_for) did not see it,
# because it compares a claim with the node's own number, and that number
# was the 14.19 of the refuted ...d3, which a restricted pass may not make
# worse.  So +15.50 beat every measured move and climbed the whole line.
#
# A claim is weaker than a floor, not stronger: a floor at least stands on a
# search of some reply, a claim on no search of the move at all.  The same
# certificate therefore holds against it: outside the current lines, a
# number nobody searched is not taken when it is better for the mover than
# the last of them, and its search is bought like a floor's.  One claim is
# exempt, as it is from the veto: the one on the own search's own move,
# whose value that search still is until the move is searched.


def is_floor(status, nodes_invested, backed_eval):
    """This position's number is a floor for its mover, not a value.

    Never searched, not proven, and standing on a number borrowed from the
    replies somebody opened.  A seeded claim is not this: it is what an
    engine said of a line through here, it carries no weight, and both the
    unsearched-claim veto and the certificate deal with it (see _backed_for
    and is_unsearched_claim).
    """
    return (backed_eval is not None and not (nodes_invested or 0)
            and _status_eval(status) is None)


def is_unsearched_claim(status, nodes_invested, backed_eval, eval_cp):
    """This position's number is a seeded claim: no search of its own.

    Not proven, never searched, with no backing of its own, and an
    ``eval_cp`` that an engine line through here left on it.  The
    certificate of the position above holds against it as against a floor
    (see the block above is_floor).
    """
    return (eval_cp is not None and backed_eval is None
            and not (nodes_invested or 0) and _status_eval(status) is None)


def _showcase_lines(last_analysis):
    """The moves that head the current lines of a showcase, or none.

    Empty exactly when _showcase_bound is ``None``: without a bound there is
    no certificate, and without a certificate nobody is outside of it.
    """
    if _showcase_bound(last_analysis) is None:
        return frozenset()
    moves = set()
    for line in last_analysis:
        if not isinstance(line, dict) or line.get('prior_pass'):
            continue
        pv = line.get('pv')
        move = line.get('move') or (pv[0] if isinstance(pv, list) and pv
                                    else None)
        if move:
            moves.add(move)
    return frozenset(moves)


def _beats_certificate(floor, value, move, bound, lines, stm_white):
    """A floor or an unsearched claim (``floor``), outside the lines, better
    for the mover than their last."""
    return (floor and bound is not None and move not in lines
            and _better_for_mover(value, bound, stm_white))


def _certificate_holds_against(child, best_move):
    """The certificate judges this ``_ChildValue``: a floor, or a claim on
    any move but the own search's own (see the block above is_floor)."""
    return child.floor or (child.claim and child.move != best_move)


def refuses_floor(row, child, move_uci):
    """``row`` does not take ``child``'s number through ``move_uci``.

    The explorer asks this of every row it paints, with the two positions in
    hand, and it is the question _backed_for answers for the backup: one
    predicate, or the table and the header tell two stories again.

    Floors only.  A refused unsearched claim already has its row: the
    explorer marks a number nothing has searched (``walked``), labels it
    ``borrowed`` when no line of this position gives it, and its tooltip
    says that the best line counts only searched moves until it is
    searched; the arrow follows the header's move.  Flagging it as a floor
    too would trade that link to the search that wrote the number for a
    second note saying the same thing.
    """
    return _beats_certificate(
        is_floor(child.status, child.nodes_invested, child.backed_eval),
        child.backed_eval, move_uci, _showcase_bound(row.last_analysis),
        _showcase_lines(row.last_analysis), row.fen.split()[1] == 'w')


# ---------------- repeticion: el hijo que vuelve a su propio padre ----------
#
# EL CASO EXACTO (comunidad).  "Move repetition creates illusion that line is
# solved as +9, while it is not the case ... due to the loop it uses
# circular reasoning to justify this eval and is unsound".  Y su version
# envenenada: "if engine erroneously evaluated something as +4 because it
# missed a tactics (and in fact it is a draw), and made a loop from +4, and you
# already know a refutation by deeper analysis, it is not possible to 'cleanse'
# that loop in the database by backpropagating evaluation from outside this
# loop".
#
# Son el mismo defecto.  El grafo es un DAG CON CICLOS de verdad — 1.Nf3 Nf6
# 2.Ng1 Ng8 ES la posicion inicial una vez fuera los contadores — asi que un
# valor puede salir de X, dar la vuelta y volver a entrar en X como si fuera
# conocimiento nuevo.  Se sostiene a si mismo, y nada de fuera del ciclo puede
# limpiarlo: el minimax prefiere el numero inflado a la refutacion honesta y la
# refutacion no tiene por donde entrar.
#
# La regla no es un parche, es teoria de juegos: una jugada que devuelve a una
# posicion que ya esta en su PROPIA linea de mejor juego es una REPETICION, y
# una repeticion vale TABLAS.  Ese hijo aporta 0 a este respaldo, no el numero
# que el ciclo se inventa.  Los que no ciclan compiten con su valor de verdad y
# el max/min elige honestamente: con alternativa real gana la alternativa, y
# sin ninguna el nodo vale tablas — que es exactamente lo que vale poder
# repetir.
#
# EL CERO ES UNA AFIRMACION, Y HAY QUE TRATARLO COMO TAL (Wolfram, 12-ago).  El
# primer parche lo escribio como valor libre: el hijo pasaba a valer 0 y se
# quedaba con el PESO DE BUSQUEDA del numero que acababa de tirar, asi que un
# paseo de punteros heredaba la autoridad de 128M de nodos de motor.  El
# residuo que reporto la comunidad son tres cosas en una frase — "eval already
# updated to 0 sometimes but I think it's buggy ... 0 was propagated from
# repetition somehow but was not displayed at child node and it was not 0
# anyway" — y cada una tiene su nombre:
#
#   (a) el 0 llegaba al padre, si;
#   (b) NINGUNA fila lo enseñaba: la tabla pinta el mejor conocimiento del hijo
#       — el numero circular, +903 — mientras la cabecera publicaba el 0 que el
#       padre habia usado por esa misma arista.  Dos numeros para una arista es
#       la definicion de "de donde sale esto";
#   (c) y no era 0: el que mueve tenia alternativas que nadie habia mirado
#       ("there were gray moves other than repetition and it was ignored",
#       11-ago).
#
# Lo que vale la LINEA sigue siendo tablas — eso no se toca, es (a) y es la
# regla del 3-ago.  Lo que cambia es de que esta hecho ese cero: es un hecho
# sobre un PASEO, no una medida.  Nadie ha buscado nunca si esa repeticion es
# forzada.  Asi que entra como entra en esta casa todo lo que no tiene motor
# detras:
#
#   * SIN PESO.  Calidad 0, por debajo de cualquier medida de verdad y bajo el
#     veto de calidad que ya existe.  Unas tablas PROBADAS le ganan el empate a
#     unas tablas caminadas, que es el orden correcto;
#   * SIN DECIDIR UN NODO CON COBERTURA PARCIAL.  Un nodo con jugadas que nadie
#     ha abierto no sabe que lo suyo sean tablas, ni por arriba ni por abajo:
#     publicar el cero ahi es el sintoma (c) literal.  Con cobertura COMPLETA
#     el max/min es el minimax de verdad y el cero manda: el que mueve no
#     tiene nada mejor que repetir y eso es un veredicto.  Sin ella se queda
#     con su ancla, y sin ancla no publica nada: es la misma aritmetica del
#     corte del 14-ago ("sin ancla, la derrota no se respalda") aplicada a la
#     otra mitad del tablero de valores.  Y en los dos casos compra la
#     desambiguacion (§ _queue_cycle_disambiguation), que es lo que impide que
#     "no publico nada" se convierta en un silencio permanente.
#
# El sintoma (b) se cierra en la vista con la misma regla leida al reves: un
# nodo que publica tablas por repeticion tiene que enseñar ESAS tablas en la
# fila de la que salen (§ views._child_moves, ``repetition_moves``).  La
# cabecera y la tabla dicen el mismo numero o el sitio esta mintiendo en una de
# las dos.
#
# COSTE.  Solo se camina lo que ya esta RESPALDADO (un status probado o una
# eval propia no vienen de ninguna espina) y el paseo se corta en el primer
# nodo sin ``backed_move``, que en un arbol normal es el primer paso.  Un ply
# del paseo es UNA consulta para todos los caminantes del nivel, no una por
# hijo.
#
# Y lo caminado se RECUERDA (``_SpineCache``), que es lo que separa un coste
# lineal de uno cuadratico: el ascenso sube por la misma espina nivel tras
# nivel, asi que sin memoria cada nivel volveria a bajarla entera.  Con ella,
# un nivel paga un solo paso nuevo — el suyo — y el resto del descenso ya
# estaba resuelto.  Lo que se guarda es o inmutable (a donde lleva una arista,
# el status del hijo) o lo mantiene al dia la propia cascada, que avisa a la
# cache de cada ``backed_move`` que escribe.


class _SpineCache:
    """Lo que el paseo de repeticion recuerda durante UNA cascada.

    ``steps`` son hechos del grafo: una arista lleva siempre al mismo hijo y
    el status del hijo no lo toca este ascenso.  ``spines`` es el
    ``backed_move`` VIGENTE de cada nodo que se ha leido o escrito, y por eso
    el bucle de niveles llama a ``wrote`` con cada fila que actualiza: la
    unica pieza mutable de la cache se entera de su propio cambio en vez de
    quedarse vieja.
    """

    __slots__ = ('steps', 'spines')

    def __init__(self):
        self.steps = {}      # (nodo, jugada) -> (hijo, status del hijo)
        self.spines = {}     # nodo -> backed_move vigente

    def wrote(self, key, move):
        self.spines[key] = move


def _draw_cycling_children(by_parent, cache, line=frozenset(),
                           circular=None):
    """MARCA todo hijo cuyo valor vuelve a su propio padre.

    Camina la espina del HIJO (``backed_move`` a ``backed_move``) buscando al
    padre que lo esta evaluando.  Si aparece, el valor del hijo esta pasando
    por X para justificarse en X: es una repeticion.

    Marca, no valora.  Un paseo por punteros ``backed_move`` establece un
    HECHO del grafo — esta arista vuelve aqui — y eso es todo lo que un paseo
    puede establecer.  Cuanto vale ese hecho, y sobre todo cuanto PESA, lo
    decide el negamax (§ _backed_for), que es donde vive el resto de la
    aritmetica.

    Paradas, todas ellas "no hay ciclo": la espina se acaba (nodo sin respaldo
    que prestar), la arista del respaldo ya no existe (respaldo mas viejo que
    el grafo), la espina llega a un nodo PROBADO (debajo de una prueba el
    valor no es prestado, es verdad) o se cierra sobre si misma sin pasar por
    X (ese ciclo es problema de OTRO padre, y ese padre lo vera cuando le
    toque).  Agotar el tope tampoco reclama nada: equivocarse hacia "no hay
    ciclo" deja el valor como estaba, y hacia "hay ciclo" inventaria tablas.

    Devuelve el conjunto ``{(parent_key, move_uci)}`` de hijos anulados: si
    uno de esos ceros acaba GANANDO el negamax de su padre, el llamante le
    compra la desambiguacion (§ _queue_cycle_disambiguation).

    ``line`` is every position the line under evaluation has ALREADY been
    through above the parent (see _value_on_line).  Coming back to any of
    them is the same repetition as coming back to the parent, and an edge
    that lands on one of them directly needs no walk at all.

    ``circular``, when given, collects ``(parent_key, move_uci)`` of the
    children whose spine closes on itself without passing through the
    parent.  That is no repetition here and stays unmarked, but it says the
    child's number is not shown to come from anywhere (see the block above
    _best_child).
    """
    cycled = set()
    walks = []
    for parent_key, children in by_parent.items():
        for child in children:
            if child.key in line:
                # Whatever that position stores, and even if it stores
                # nothing: by this path the move repeats, and that much
                # is known.
                child.cycles, child.plies = True, 0
                child.value = 0
                cycled.add((parent_key, child.move))
                continue
            if child.value is None or not child.spine:
                continue          # sin espina propia no hay ciclo que buscar
            # The pointer the child stores, before a returning line replaces
            # ``spine`` (see _open_pointer_loops, which walks it again).
            cache.spines.setdefault(child.key, child.spine)
            walks.append([parent_key, child, child.key, child.spine,
                          {child.key}])
    for _ in range(BACKED_CYCLE_MAX_PLIES):
        if not walks:
            break
        _resolve_spine_steps(cache, walks)
        alive = []
        for walk in walks:
            parent_key, child, node, move, seen = walk
            step = cache.steps.get((node, move))
            if step is None:
                continue                    # arista perdida: no hay ciclo
            below, status = step
            if below == parent_key or below in line:
                # Repeticion.  La distancia es CERO porque lo que esta arista
                # aporta nace AQUI — no lo presta nadie de mas abajo — y ademas
                # es lo que hace converger a ``recascade_backed``: con la
                # distancia del ciclo, cada pasada le sumaba un ply a la
                # anterior y la barrida no llegaba nunca a punto fijo.
                child.cycles, child.plies = True, 0
                cycled.add((parent_key, child.move))
                continue
            spine = cache.spines.get(below)
            if below in seen:
                if circular is not None:
                    circular.add((parent_key, child.move))
                continue
            if not spine or status != 'UNKNOWN':
                continue
            seen.add(below)
            walk[2], walk[3] = below, spine
            alive.append(walk)
        walks = alive
    return cycled


def _resolve_spine_steps(cache, walks):
    """Una consulta para los pasos del nivel que la cache todavia no sabe.

    Trae el hijo, su status y su ``backed_move`` de golpe, asi que un paso
    cacheado nunca necesita una segunda pregunta para seguir bajando.
    """
    unknown = [(node, move) for _p, _c, node, move, _s in walks
               if (node, move) not in cache.steps]
    if not unknown:
        return
    for parent_id, move_uci, child_id, status, spine in (
            Edge.objects.filter(
                parent_id__in={node for node, _m in unknown},
                move_uci__in={move for _n, move in unknown})
            .values_list('parent_id', 'move_uci', 'child_id',
                         'child__status', 'child__backed_move')):
        cache.steps[(parent_id, move_uci)] = (child_id, status)
        cache.spines[child_id] = spine


def _resolve_returning_children(by_parent, cache, line=frozenset(),
                                budget=None, only=None, unresolved=None,
                                deadline=None, verdicts=None):
    """Value a returning child ON THE LINE THAT RETURNS, not at a flat zero.

    WHAT THE FLAT ZERO GOT WRONG.  The walk establishes one fact: the
    child's best line comes back to the parent.  Scoring the whole CHILD as
    a draw says more than that: it says nobody on the way back has anything
    better to do than return, and nobody checked.  A repetition is a draw
    for the side that wants one only if the other side cannot leave the
    loop, and the other side moves at every second ply of it.

    The two faces of the same error, both reported:

      * the side that is WINNING lost its best move.  moky's position
        (15-Sep, ``f32c7439``): after Rf5+ Kg6 White may repeat with Rf6+
        or play Rg5+ for +1163.  Because the stored best line happened to
        repeat, Rf5+ was scored 0 and the node published its second move,
        g3, at +916: "a good line shown with a lowered eval";
      * the side that is LOSING was handed a draw.  Eclipsia's position
        (9-Sep, ``a1b1efea``): Black, down eleven pawns with every reply on
        the table, was published at 0 because shuffling the queen led back
        to the same position, as if White were obliged to shuffle along.

    Both were corrected only when the ascent happened to complete a full
    lap of the loop, so the result depended on where the ascent started.

    AND WHERE TWO LOOPS SHARE POSITIONS IT HAD NO RESTING STATE AT ALL.  The
    value that goes round a loop is the value of its exit, so the exit and
    the loop tie; the tie goes to the heavier support, and that is the
    loop, which inherits every node searched along it; the loop is then
    scored 0 by the position that closes it; the zero lowers the family,
    the exit wins again, and the tie is back.  Replayed on the real family
    of moky's position, with nothing else touching the graph, a sweep was
    still changing some twenty rows on its sixth pass.  The revisit cap
    froze that wheel at whatever phase it was in, and each of the three
    phases is a report: a 0 that is no draw, a second-best move at the top,
    a parent quoting a number its child no longer holds.

    THE RULE.  A repetition is worth a draw WHERE THE LINE RETURNS, and
    every position on the way back still chooses among all its moves.  So
    the returning child is re-evaluated with the line in hand
    (see _value_on_line): the edge that lands on the line is the draw, a
    child that would return in turn is valued the same way one ply deeper,
    and every other child keeps the value it stores.  If that negamax
    still picks the repetition, the child stays marked and is worth 0,
    exactly as before; if somebody on the way back has a better move, the
    child is worth that move.

    ``only`` restricts the work to the parents that will use it: a proven
    row never looks at its children (see _backed_for).

    ``unresolved``, when given, collects ``(parent_key, move_uci)`` of the
    returning children the budget ran out on.  The backup does not need it
    (the walk's verdict stands); the explorer does, to show such a row at
    its stored value instead (see line_moves).

    ``deadline``, a ``time.monotonic()`` instant, can only shorten the
    top-level call's own BACKED_CYCLE_MAX_SECONDS: a request that builds
    many tables shares one (see views._line_walk_budget).

    ``verdicts``, when given, collects what each position on the way back
    chose on its line, ``{(key, played): (move, value, repeats)}`` (see
    _value_on_line).  The backup does not need it; the explorer reads from
    it where the line leaves the loop (see line_moves).
    """
    if budget is None:
        _cycle_deadline[0] = time.monotonic() + BACKED_CYCLE_MAX_SECONDS
        if deadline is not None:
            _cycle_deadline[0] = min(_cycle_deadline[0], deadline)
    for parent_key, children in by_parent.items():
        if only is not None and parent_key not in only:
            continue
        played = line | {parent_key}
        for child in children:
            if not child.cycles or child.key in played:
                continue      # not returning, or the repetition itself
            spent = [BACKED_CYCLE_MAX_NODES] if budget is None else budget
            seen = _value_on_line(child.key, played, cache, spent, verdicts)
            if seen is None:
                if unresolved is not None:
                    unresolved.add((parent_key, child.move))
                continue      # out of budget: the walk's verdict stands
            value, quality, plies, spine, repeats = seen
            if repeats:
                continue      # a real repetition: stays marked, worth 0
            child.cycles = False
            child.value, child.quality = value, quality
            child.plies, child.spine = plies, spine


def _value_on_line(key, played, cache, budget, verdicts=None):
    """What ``key`` is worth to a line that already went through ``played``.

    The same negamax the node would run for itself (see _backed_for), with
    one difference: its children are read knowing which positions are
    already on the line.  Returns ``(value, quality, plies, move,
    repeats)``, where ``repeats`` says the node's best move on this line IS
    the repetition, or ``None`` when the budget ran out.

    THE DRAW BELONGS TO WHOEVER CAN PLAY THE REPEATING MOVE.  A move of
    this very position that lands on the line is not a claim about what
    the other side will do: the mover plays it and the position repeats.
    So the mover is never worse off here than that draw, whatever is still
    unopened and however little weight the draw carries.  Above this
    position it goes back to being what it is for everybody else: a zero
    with no search behind it, which settles only a fully covered position.
    opabinia's position (8-Sep, ``30f37471``) is the case.  White's two top
    moves, both at +86, shuffle the bishop; Black answers either by putting
    the queen back, and at that point White is not at +86 but at the best
    move that does not repeat, +68.  Without this the position that closes
    the loop kept its own +86 on the line, and the header above it read 86
    over a table whose rows all read 68.

    A node that publishes nothing on this line and cannot repeat by itself
    is worth its own measure, exactly as it is to any parent that reads it
    (see _child_contribution); with no measure either it is worth nothing
    known, and travels as ``None``.

    Nothing is written and nothing is bought from here: this is what the
    position is worth BY THIS PATH, and a path is not a fact about the
    position (invariant 6).
    """
    if (budget[0] <= 0 or len(played) >= BACKED_CYCLE_MAX_PLIES
            or time.monotonic() > _cycle_deadline[0]):
        return None
    budget[0] -= 1
    row = (Position.objects.filter(key=key)
           .only('key', 'fen', 'status', 'expanded', 'eval_cp',
                 'nodes_invested', 'best_move', 'last_analysis',
                 *_BACKED_FIELDS).first())
    if row is None:
        return None
    children = _backed_children_by_parent([key])
    _draw_cycling_children(children, cache, played)
    _resolve_returning_children(children, cache, played, budget,
                                verdicts=verdicts)
    verdict = _line_verdict(row, children.get(key, ()), played)
    if verdicts is not None:
        value, _quality, _plies, move, repeats = verdict
        verdicts[(key, frozenset(played))] = (move, value, repeats)
    return verdict


def _line_verdict(row, kids, played):
    """The negamax of _value_on_line once ``kids`` are valued on the line.

    ``row`` carries ``last_analysis``.  Returns ``(value, quality, plies,
    move, repeats)`` as _value_on_line does; the loop valuation of
    _loop_at_best_exit runs the same verdict on every position of a lap.
    """
    picks = []
    value, move, plies, quality = _backed_for(
        row, kids, bound=_showcase_bound(row.last_analysis),
        cycle_picks=picks, lines=_showcase_lines(row.last_analysis))
    if picks and move is not None and move == picks[0][0]:
        return 0, 0, 0, move, True
    own_return = next((c.move for c in kids if c.key in played), None)
    if own_return is not None and (
            value is None
            or _better_for_mover(0, value, row.fen.split()[1] == 'w')):
        return 0, 0, 0, own_return, True
    if value is None:
        return row.eval_cp, row.nodes_invested or 0, 0, None, False
    return value, max(quality, row.nodes_invested or 0), plies, move, False


def line_moves(row, line=frozenset(), deadline=None, detail=None):
    """The moves of ``row`` whose value depends on the line, and that value.

    Returns ``{move_uci: (value, repeats)}``, ``value`` from White's side,
    for every move that lands on the line or whose own line comes back to
    it.  ``repeats`` says the move is worth the draw of the repetition (0);
    otherwise ``value`` is what the move is worth on the line: the best way
    out of the loop (see _resolve_returning_children).  Every other move is
    worth the value its position stores and is left out.

    ``line`` is the positions the line has already been through above
    ``row``.  Empty, the line is ``row`` alone, which is exactly how the
    backup values the moves of ``row`` (played = {row}), so the rows of the
    explorer and the backed value read the same numbers.  The explorer
    passes the route the visitor came by (see views._child_moves).

    It is the SAME walk and the same valuation the backup runs, under the
    same budget, not a second copy of the predicate: two definitions of
    "this returns" are two definitions that drift apart.  A returning move
    the budget runs out on is left out, so the explorer shows its stored
    value.  ``deadline`` can only shorten that budget (see
    _resolve_returning_children).  Nothing is written.

    ``detail``, when given, is filled for every move valued at its way out
    (``repeats`` false) with WHERE the line returns and WHO leaves it, so
    the explorer can say so instead of a bare "returns" that reads as if the
    move itself repeated (a report of 26-Nov-2026: "one ply off"):

      * ``path``: ``[(key, move_uci), ...]``, the positions after the move
        and the move each one plays until the line is back on a position it
        has been through.  It is the very walk that marked the move, read
        back from the walk's cache, so it costs no query;
      * ``exit``: ``(index, move_uci, value)``, the first position of
        ``path`` (by index) whose choice on the line is not to go on round
        the loop, the move it plays instead, and what that move is worth
        from White's side.  ``None`` when the walk cannot say.
    """
    children = _backed_children_by_parent([row.key])
    cache = _SpineCache()
    line = frozenset(line)
    _draw_cycling_children(children, cache, line)
    kids = children.get(row.key, ())
    marked = {child.move for child in kids if child.cycles}
    if not marked:
        return {}
    # The returning lines, read back from the walk before the valuation
    # below replaces each child's ``spine`` with its choice on the line.
    paths = {}
    if detail is not None:
        played = line | {row.key}
        for child in kids:
            if child.cycles and child.key not in played:
                paths[child.move] = _returning_path(child.key, played, cache)
    unresolved = set()
    verdicts = {} if detail is not None else None
    _resolve_returning_children(children, cache, line, unresolved=unresolved,
                                deadline=deadline, verdicts=verdicts)
    out = {}
    for child in kids:
        if child.move not in marked:
            continue
        if child.cycles:
            if (row.key, child.move) in unresolved:
                continue      # out of budget: the stored value is shown
            out[child.move] = (0, True)
        elif child.value is not None:
            out[child.move] = (child.value, False)
            if detail is not None and paths.get(child.move):
                path = paths[child.move]
                detail[child.move] = {
                    'path': path,
                    'exit': _line_exit(path, line | {row.key}, verdicts)}
    return out


def _returning_path(key, played, cache):
    """The walk from ``key`` back onto ``played``, as ``[(key, move)]``.

    The same pointers _draw_cycling_children followed to mark the move,
    taken from the cache it filled: no query.  Empty when they no longer
    lead back (the walk only marks what does, so that is a cache gap).
    """
    path, seen = [], set()
    node = key
    for _ in range(BACKED_CYCLE_MAX_PLIES):
        move = cache.spines.get(node)
        step = cache.steps.get((node, move)) if move else None
        if step is None or node in seen:
            return []
        seen.add(node)
        path.append((node, move))
        node = step[0]
        if node in played:
            return path
    return []


def _line_exit(path, played, verdicts):
    """Where ``path`` leaves its loop: ``(index, move, value)`` or None.

    Each position of the returning line chose a move on its line
    (``verdicts``, see _value_on_line).  While that choice is the next step
    of the loop the line goes on round; the first one that chooses
    otherwise is the way out the move is worth.
    """
    played = frozenset(played)
    for index, (key, move) in enumerate(path):
        verdict = verdicts.get((key, played)) if verdicts else None
        if verdict is None:
            return None
        chosen, value, repeats = verdict
        if repeats or chosen is None:
            return None
        if chosen != move:
            return index, chosen, value
        played = played | {key}
    return None


def repetition_moves(row, line=frozenset()):
    """``{move_uci: value}``: the moves of ``row`` valued on the line.

    The value of each such move on the line, from White's side: 0 for a move
    that repeats, the best way out for a move whose line returns
    (see line_moves).  It was a set of the moves still worth a flat 0, which
    dropped a returning move valued at its way out, and the explorer then
    showed that move at the number its position stores, which came round
    the loop.
    """
    return {move: value
            for move, (value, _repeats) in line_moves(row, line).items()}


def coverage_is_partial(row, children):
    """Le falta a este nodo alguna respuesta por mirar.

    Es la condicion que degrada el respaldo en ``_backed_for``: mientras la
    cobertura sea parcial, el valor de los hijos entra con guardas y la
    autoridad de PRUEBA se corta.  Vive en una funcion con nombre porque
    ademas de gobernar el respaldo es lo que define una afirmacion FRAGIL
    (ver ``fragile_mate_claims``), y dos copias de este predicado son dos
    copias que se separan.
    """
    informed = [child for child in children if child.value is not None]
    if not informed:
        return True
    return not (bool(row.expanded) and len(informed) == len(children))


def _showcase_bound(last_analysis):
    """La cota del escaparate multipv de un nodo, o ``None``.

    Si el ultimo analisis emitio DOS o mas lineas vigentes, el motor afirmo
    algo sobre TODOS los demas movimientos: ninguno es mejor para el que
    mueve que la peor linea del escaparate.  Ese numero acota a los hijos
    sin informacion — materializados o no — con el soporte de la busqueda
    que lo emitio (Wolfram, 8-ago: "if engine runs in multipv 5 then all
    other moves are not better than 5 in multipv, for backing purposes").

    Con UNA sola linea vigente no hay cota: el PV1 es la eval propia del
    nodo, y usarla acotaria los desconocidos con el numero que el respaldo
    intenta refinar — el clavado de siempre con otro nombre.  Una linea
    vigente sin ``eval_cp`` (mate crudo) tampoco acota: la cota es un
    centipeon o no es.

    Recibe la LISTA, no la fila: la cascada carga sus filas con ``only()``
    y leer ``last_analysis`` fila a fila seria un N+1 sobre miles de nodos;
    el llamante lo trae aparte, una consulta por nivel y solo para las
    filas con huecos (§ backup_backed_evals).
    """
    showcase = [ln for ln in (last_analysis or [])
                if isinstance(ln, dict) and not ln.get('prior_pass')]
    if len(showcase) < 2:
        return None
    worst = showcase[-1].get('eval_cp')
    return worst if isinstance(worst, int) else None


# ---------------- a loop of pointers is not progress ----------------
#
# THE CASE (cz_eclipsia, 18-Oct).  "Starting from this node, there's no way
# to avoid an infinite loop while keeping the eval the same."  At 909727fb,
# White to move, Rd6-f6 Rf8-d8 Rf6-d6 Rd8-f8 comes back to the same position,
# and the four positions of that loop all published 1200, each one on the
# move to the next.  Following the best move went round for ever, and the
# backed chip of all four jumped to "repetition" instead of to the analysis
# the number comes from.
#
# THE MECHANISM.  A move whose value comes back to the parent is valued on
# the line that returns (see _resolve_returning_children), and what that
# line is worth is somebody's way OUT of the loop: the loop and the way out
# tie.  The tie went to the heavier support, and a returning line carries
# the heaviest search of every position it passes through, so it beat the
# very way out it was borrowing its value from.  Each position of the loop
# then stood on the next, the published line repeated, and since each
# recompute re-reads pointers the previous one had just moved, the family
# never came to rest: replayed on a copy of the real one (674 open
# positions), forty sweeps of the old rule were still rewriting rows, with
# phases where Black, twelve pawns down, was published at 0.
#
# THE RULE, in two parts with one purpose: the published line never goes
# round a loop that a position on it can leave for the same value.
#
#   1. Between moves of equal value, a move whose value comes back to the
#      position being recomputed never wins.  It is the side that wants
#      more than a draw that needs this: a returning line is worth its
#      value only because somebody leaves the loop later, so of two moves
#      worth the same, the one that does not come back is the progress.  A
#      move that returns still wins whenever it is strictly better (moky's
#      Rf5+, opabinia's queen: see the block above), and how the returning
#      line is valued one ply deeper is left exactly as it was.
#
#   2. A level never writes a loop of ``backed_move`` pointers at a value
#      other than 0.  Part 1 alone over-opens: when every position of a
#      loop is recomputed in the same level (a sweep, or the settling look
#      below), each one sees the loop and each one leaves it; one level
#      later none of them returns any more, the loop's heavier moves win the
#      ties again and all of them come back.  A wheel of period two, found
#      on a sampled family (fcb828cc, Rb8-c8 / Kb7-c7, all of it at 9500):
#      256 rows rewritten on every sweep.  So once a level has decided what
#      its positions stand on, those moves are followed through the moves
#      stored below them, and a loop that comes back to a position of the
#      level is opened at ONE of its positions: the first by key that has
#      another move worth the same.  The others keep standing round the
#      loop towards it, and that is the line to the way out.
#
# Neither part changes a value, so nothing anybody publishes moves by a
# centipawn.  What changes is the move a position stands on: the move the
# explorer recommends, the API's ``best_move``, and the spine the backed
# chip and the proof manager's value descent (proof._walk_spine) follow.
#
# WHY A LOOP CAN BE OPENED.  For every position of a loop to stand on the
# next, every one of them must strictly prefer going round.  Above zero,
# take the White position whose own way out is the best of the loop's:
# going round reaches the other ways out, none better than its own, or the
# repetition, worth 0.  It cannot strictly prefer that, so it has another
# move worth the same; below zero the same with Black.
#
# A LOOP THAT PROTECTS ITSELF (19-Oct, the same ring once the two parts
# above were live).  Parts 1 and 2 only look at loops through the position
# being recomputed, so the positions AROUND a loop were still free to stand
# on it: for them the loop's move is no repetition, it just ties with a move
# to a real source and carries more search.  Once they all drain into the
# loop, every same-value alternative of the loop's own positions runs back
# into it through them, each one is flagged as coming back, part 2 has no
# move to open with, and the loop rests.  Replayed on the complete region
# below the report (2,734 open positions, nothing frozen at a boundary), a
# `recascade_backed --keys` over the ring ended that way in 4 of 20 physical
# row orders, and one of them is exactly the ring production kept at 1208
# (d6f6, f8d8, f6d6, d8f8).
#
# So part 1 grades a tie by where the chain of pointers of each move goes
# (see _grounding): to a source (an own search, a proven position, a leaf,
# or a chain the walk could not follow to its end), into a loop that does
# not pass through this position, or back to this position, in that order
# of preference.  A position stands on a loop only when nothing that reaches
# a source is worth as much, so the positions around a loop drain to the
# sources at equal value, and the loop's own positions get a way out that
# does not come back.  Part 2 opens a loop only with a move that reaches a
# source.
#
# WHAT IT LEAVES ALONE.  A loop at 0 is the repetition draw, already marked
# as one and shown with the repetition chip.  A loop no position of the
# level can open at the same value used to stay as it was, because opening
# it changes a value (2e0b6263: the Black positions' own searches acted as
# ways out, every position strictly preferred going round, and the loop
# held 1117 and 1133 in turn); since 21-Oct-2026 such a loop is worth its
# best exit (see the block above _loop_at_best_exit), and its other
# positions are still woken once for a look.  A loop longer than
# BACKED_CYCLE_MAX_PLIES is not seen, the same bound as the repetition walk.
#
# COST.  The walk that marks returning moves already runs.  Part 2 walks the
# moves a level has just decided through the steps that walk has already
# read; it asks the database only for steps nobody had read, one query per
# ply.  No new lock: only rows of the level change, in the same bulk_update
# and the same transaction.


def _grounding(child):
    """Where the move's chain of pointers goes, as a tie-break: higher wins.

    2: to a source, or not known to loop; 1: into a loop that does not pass
    through the parent; 0: back to the parent (see the block above).
    """
    if child.returns:
        return 0
    return 1 if child.circular else 2


# ---------------- ties between moves of equal value ----------------
#
# THE CASE (1725116b, reported 25-Oct-2026).  Black to move, and every known
# move lost: most of them were proven losses, ...f4 a mate in one, while
# ...Nc6 and ...b6 were still open at the same number.  The position stood on
# ...f4, so the arrow and the published line went straight into the mate.
#
# WHY.  A proven child counted as a flat 10,000 with the heaviest support
# there is and no distance.  It beat every open move worth the same on
# weight, and among the proven ones the first edge the database returned
# won: the order rows happen to have on disk, not the movegen order this
# function's docstring promised.
#
# THE ORDER, among moves of equal value, best first:
#   1. where the move's chain of pointers goes (see _grounding): a move that
#      comes back here or runs into a loop elsewhere still loses its ties,
#      even to a proven loss, exactly as before;
#   2. how its proof ranks (see _proof_rank): a proven win, the soonest mate
#      first; then every move still open, together with a proven draw; then
#      a proven loss, the latest mate first.  An open move may still hold a
#      defence and a proven loss holds none, and among lost moves the side
#      to move resists longest;
#   3. the heavier support, so a proven draw still beats an open 0;
#   4. the shallower chain;
#   5. the position's own search move (``best_move``): among moves nothing
#      above tells apart, the one its engine chose, which is also the move
#      the explorer puts first among rows of equal rank (see
#      views._child_moves);
#   6. the move itself, alphabetically, so a replay decides the same
#      whatever order the database returns the edges in.
#
# Only ties change, so values stay where they were, and so does the
# grounding of a tie.  What moves is the move a position stands on, with its
# distance and support, and through them the arrow, the API ``best_move``
# and the chain the backed chip follows.
#
# WHEN EVERY MOVE IS MATED (20-Nov-2026).  A proven child enters as a flat
# 10,000 and an engine's unproven mate as 10,000 minus its moves, two
# scales.  So the side to move, choosing the least bad number, took an
# engine's "mate in 5" (9,995) over a proven mate in 13 (10,000): 465afa99
# stood on b4d6, #5, while f8e8 was proven to last 25 plies.  When every
# informed move is a mate against the mover, the moves are compared on the
# engine's scale instead (_defence_moves) and the longest defence is taken,
# after grounding, with the order above for what is still tied.  The value
# written is still the chosen child's own number, so a proven child keeps
# writing its 10,000.  The rule for the distance of a closed position is
# the same one (mate_distance_refresh: the side that is mated takes its
# longest reply).
_UNCOUNTED = float('-inf')


def _proof_rank(child, stm_white):
    """How a decided move ranks among moves of equal value: higher wins.

    ``(1, -mate_in)`` for a proven win of the side to move, ``(-1,
    mate_in)`` for a proven loss, ``(0, 0)`` for a move still open and for
    a proven draw.  A distance nobody counted ranks last of its kind, as in
    the explorer's table (see views._child_moves).
    """
    if not child.exact or not child.value:
        return 0, 0
    wins = (child.value > 0) == stm_white
    if child.mate_in is None:
        return (1 if wins else -1), _UNCOUNTED
    return (1, -child.mate_in) if wins else (-1, child.mate_in)


def _defence_moves(child, stm_white):
    """How many moves the side to move survives through ``child``, when
    the move is a mate against it, else ``None`` (see the block above
    _best_child).

    One scale, the engine's: moves to mate, ``10000 - |eval|``.  A proven
    loss with its plies counted is ``ceil(plies / 2)``, the same number an
    engine's ``score mate N`` gives for that line whoever moves first
    (_mate_moves_to_plies).  A proven loss nobody counted ranks last, as
    in _proof_rank.  An open move carrying a flat 10,000 is a reply already
    proven below a position that has not closed: no distance, and a move
    still open may hold a defence, so it ranks first, as it did on ties.
    """
    value = child.value
    if value is None or (value < 0) != stm_white or not value:
        return None
    if child.exact:
        if child.mate_in is None:
            return _UNCOUNTED
        return (child.mate_in + 1) // 2
    if abs(value) >= 10_000:
        return float('inf')
    if abs(value) > TB_CLAMP_CEILING:
        return 10_000 - abs(value)
    return None


def _best_child(children, stm_white, own_move=None):
    """The child the side to move stands on, among informed ``children``.

    Best value for the mover; among equal values, the order of the block
    above: grounding, proof rank, heavier support, shallower chain, the
    position's own search move (``own_move``), and the move alphabetically,
    so that a replay decides the same.

    When every move is a mate against the mover, the longest defence on
    one scale instead of the raw value (see the block above).
    """
    sign = 1 if stm_white else -1
    defences = [_defence_moves(c, stm_white) for c in children]
    if children and all(d is not None for d in defences):
        length = dict(zip(map(id, children), defences))
        return max(sorted(children, key=lambda c: c.move or ''),
                   key=lambda c: (_grounding(c), length[id(c)],
                                  _proof_rank(c, stm_white), c.quality,
                                  -c.plies,
                                  own_move is not None and c.move == own_move))
    return max(sorted(children, key=lambda c: c.move or ''),
               key=lambda c: (sign * c.value, _grounding(c),
                              _proof_rank(c, stm_white), c.quality,
                              -c.plies,
                              own_move is not None and c.move == own_move))


def _resolve_level_steps(cache, pairs, decided):
    """One query for the pointer steps the cache does not know yet.

    Like _resolve_spine_steps, except that a position of the level keeps the
    move the level has just decided for it, not the one still stored.
    """
    unknown = {(node, move) for node, move in pairs
               if move and (node, move) not in cache.steps}
    if not unknown:
        return
    for parent_id, move_uci, child_id, status, spine in (
            Edge.objects.filter(
                parent_id__in={node for node, _m in unknown},
                move_uci__in={move for _n, move in unknown})
            .values_list('parent_id', 'move_uci', 'child_id',
                         'child__status', 'child__backed_move')):
        cache.steps[(parent_id, move_uci)] = (child_id, status)
        if child_id not in decided:
            cache.spines[child_id] = spine


def _loop_still_closed(cache, members):
    """Every position of ``members`` still stands on the next one."""
    for index, key in enumerate(members):
        move = cache.spines.get(key)
        step = cache.steps.get((key, move)) if move else None
        if step is None or step[0] != members[(index + 1) % len(members)]:
            return False
    return True


def _open_pointer_loops(rows, children, decided, cache, showcases,
                        cycle_picks=None, budget=None, ruled=None):
    """Open the loops of pointers this level is about to write.

    ``decided`` maps every position of the level to the ``(value, move,
    plies, quality)`` it is about to be written with; ``cache`` already
    holds those moves (see _SpineCache.wrote).  A decided position may be
    replaced here by the same value through another move (see the block
    above), or, when no position of the level can do that, by what the
    loop is worth at its best exit (see _loop_at_best_exit).  Returns the
    positions of such a loop that are not in this level: the caller gives
    them a look.

    ``cycle_picks`` collects the repetition questions of the positions the
    loop rule decides; ``budget`` is the ``[seconds]`` that rule may still
    spend in this ascent (a fresh BACKED_LOOP_MAX_SECONDS when omitted);
    ``ruled`` collects the positions of the level it decided.
    """
    if budget is None:
        budget = [BACKED_LOOP_MAX_SECONDS]
    by_key = {row.key: row for row in rows}
    starts = sorted(key for key, (value, move, _p, _q) in decided.items()
                    if move and value and _status_eval(by_key[key].status)
                    is None)
    if not starts:
        return set()
    # The first step of every walk is known without asking: it is one of the
    # children this level has just read.
    for key in starts:
        move = decided[key][1]
        child = next((c for c in children.get(key, ()) if c.move == move),
                     None)
        if child is not None:
            status = 'EXACT' if child.exact else 'UNKNOWN'
            cache.steps.setdefault((key, move), (child.key, status))
    loops = {}
    walkers = [[key, key, [key]] for key in starts]
    for _ in range(BACKED_CYCLE_MAX_PLIES):
        if not walkers:
            break
        _resolve_level_steps(
            cache, [(node, cache.spines.get(node))
                    for _start, node, _path in walkers], decided)
        alive = []
        for walker in walkers:
            start, node, path = walker
            move = cache.spines.get(node)
            step = cache.steps.get((node, move)) if move else None
            if step is None:
                continue                  # the line ends: no loop
            below, status = step
            if status != 'UNKNOWN':
                continue                  # a proven value is nobody's echo
            if below == start:
                loops.setdefault(frozenset(path), path)
                continue
            if below in path:
                continue                  # a loop that does not pass here
            path.append(below)
            walker[1] = below
            alive.append(walker)
        walkers = alive
    wake = set()
    for members in sorted(loops.values()):
        if not _loop_still_closed(cache, members):
            continue                      # opened at a loop it shares
        ring = members + members[:1]
        opened = False
        for key in sorted(k for k in members if k in by_key):
            value, move = decided[key][:2]
            kids = children.get(key, ())
            loop_child = next((c for c in kids if c.move == move
                               and c.key == ring[ring.index(key) + 1]), None)
            if loop_child is None:
                continue
            was, loop_child.returns = loop_child.returns, True
            try:
                showcase = showcases.get(key)
                again = _backed_for(by_key[key], kids,
                                    bound=_showcase_bound(showcase),
                                    lines=_showcase_lines(showcase))
            finally:
                loop_child.returns = was
            out = next((c for c in kids if c.move == again[1]), None)
            if (again[0] == value and out is not None and out.move != move
                    and _grounding(out) == 2):
                # The same value through a move that reaches a source.
                decided[key] = again
                cache.wrote(key, again[1])
                opened = True
                break
        if not opened:
            if budget[0] > 0:
                # Nobody here leaves it for the same value: the loop is
                # worth its best exit.
                started, picks = time.monotonic(), []
                worth = _loop_at_best_exit(members, by_key, decided, cache,
                                           started + budget[0], picks)
                budget[0] -= time.monotonic() - started
                if worth is not None:
                    for key in members:
                        if key in by_key and worth[key] != decided[key]:
                            decided[key] = worth[key]
                            cache.wrote(key, worth[key][1])
                            if ruled is not None:
                                ruled.add(key)
                    if cycle_picks is not None:
                        cycle_picks.extend(pick for pick in picks
                                           if pick[1] in by_key)
            wake.update(key for key in members if key not in by_key)
    return wake


# ---------------- a loop of pointers is worth its best exit ----------------
#
# THE CASE (cz_eclipsia's family, 20-Oct, once #69 and #70 were live).  In
# the rook ending below 795ffd96 (2,734 open positions) three loops of
# pointers, 16 positions with 34 more draining into them, held 1208: more
# than any move that leaves them brings, so there was no tie for the rules
# above to break and every position of them strictly preferred going round.
# Each recascade also added plies, since each position counts its distance
# through the next one, round and round (about 2,110 by then).
#
# WHY THE RULES ABOVE DO NOT CATCH IT.  A move that comes back is valued on
# the line that returns, and that line is worth what its ways out bring, but
# a way out is read at the number it stores, and a way out can store the
# loop's own number: a move whose chain of pointers runs back into the loop
# hands the loop its value back.  Read that way the loop is a fixed point of
# its own numbers that nothing outside can lower: the defect of the 3-Aug
# report, on a longer circle.  And the valuation of a returning line is a
# search with a budget (see _value_on_line), which a family full of loops
# runs out of.
#
# THE RULE (owner, 21-Oct-2026).  A loop of pointers is worth its best exit.
# When a level is about to write a loop of backed_move pointers at a value
# other than 0, and none of its positions in the level can open it at the
# same value with a move that reaches a source (part 2 above), the loop is
# valued from the moves that leave it:
#
#   * the moves that keep play inside the loop bring no number of their own:
#     the moves between its positions, and the ways out whose chain of
#     pointers comes back into it, which only carry the loop's own number.
#     Each position chooses between its best way out and going on round, and
#     a full lap is the repetition, worth 0.  So a position is worth what the
#     side that wants to leave gets where it can, and a loop nobody wants to
#     leave is a draw;
#   * a way out whose chain runs into a loop elsewhere counts at the value
#     that loop holds, and loses ties (see _grounding).  That loop is worth
#     its own best exit when it is recomputed, and what drains into it
#     follows through the normal backup;
#   * the distance is counted from the way out: a position that goes round
#     is one ply further from the exit than the next one, and no stored
#     distance of the loop is read.
#
# Every position is valued on its own lap, starting from itself, by the same
# negamax and guards as the returning line of a single position
# (_line_verdict): coverage, floors, quality, and the draw belongs to whoever
# can play the repeating move.  So a position with replies nobody opened
# still keeps its own measure instead of a repetition, as before.
#
# EDGE CASES.
#   * No way out at all: everybody goes round and the loop is the
#     repetition, worth 0 with zero quality (a partially covered position
#     keeps its own measure instead).
#   * Overlapping and nested loops.  Pointers make at most one loop through
#     a position, but the move graph may have loops that share positions
#     with it.  Their moves are moves between positions of this loop, valued
#     on the lap (back to a position already on the lap is the repetition),
#     or ways out whose chain comes back, which keep play inside.  When a way
#     back holds an exit of its own further down, the loop is first worth
#     what it is worth without it; the way back stands on the loop, so the
#     normal backup wakes it, it finds that exit, and the loop's position
#     above it follows a level or two later in the same ascent.  A loop of
#     pointers elsewhere is that loop's business.
#   * Side to move: the position's own FEN.  Values stay in White's
#     perspective, max for White and min for Black, and nothing assumes the
#     sides alternate round the loop.
#   * Positions that drain into a loop are not decided here: they stand on a
#     position of the loop, their child, and the normal backup wakes them
#     when it changes (without writing the old number meanwhile, see the
#     block above _rows_that_wait).
#   * Exact closures: a proven position is never on a loop of pointers (the
#     walks stop there) and counts as a way out at its exact value; nothing
#     here writes status, closure or proof.
#   * Every other position backs up as before: the rule only runs on a loop
#     a level is about to write.
#
# COST.  One walk for the ways out, through the steps the level has already
# read and one query per ply for the rest (BACKED_CYCLE_MAX_PLIES at most),
# two reads for the positions of the loop (at most BACKED_CYCLE_MAX_PLIES of
# them), and arithmetic for the laps; the whole rule spends at most
# BACKED_LOOP_MAX_SECONDS per ascent.  Past any bound the loop is left as it
# is, as before.  Only rows of the level change, in the same bulk_update and
# transaction; the other positions of the loop are woken for a look, as
# part 2 already did.
BACKED_LOOP_MAX_SECONDS = 1.0


def _region_children(parent_keys, by_key, decided):
    """Children of ``parent_keys``; a child of the level counts as decided.

    Like _backed_children_by_parent, except that a child the level has just
    decided counts with what it is about to be written with: a loop is
    valued at the end of its level, from what that level says.
    """
    children = _backed_children_by_parent(parent_keys)
    for kids in children.values():
        for index, kid in enumerate(kids):
            row = by_key.get(kid.key)
            if row is None or kid.key not in decided:
                continue
            value, move, plies, quality = decided[kid.key]
            kids[index] = _child_contribution(
                kid.move, row.status, row.eval_cp, value, quality,
                row.nodes_invested, plies, kid.key, move, kid.mate_in)
    return children


def _loop_ways_out(members, children, cache, decided):
    """Sort the moves of a loop's positions by where they lead.

    Returns ``(inside, out, back)``, per position: the moves to positions of
    the loop, as ``(move, key)``; the ways out, counted at their own number
    (``circular`` set on one whose chain runs into a loop elsewhere); and the
    ways out whose chain of pointers comes back into the loop, as ``(child,
    chain)``, ``chain`` being the positions of the way out before it
    re-enters.  The last ones keep play inside the loop (see the block
    above).  One query per ply of the walk for the steps nobody has read.
    """
    ring = set(members)
    inside = {key: [] for key in members}
    out = {key: [] for key in members}
    back = {key: [] for key in members}
    walkers = []
    for key in members:
        for child in children.get(key, ()):
            if child.key in ring:
                inside[key].append((child.move, child.key))
                continue
            if child.spine:
                cache.spines.setdefault(child.key, child.spine)
            if (child.exact or child.value is None
                    or not cache.spines.get(child.key)):
                out[key].append(child)          # a source, or nothing known
                continue
            walkers.append([key, child, child.key, [child.key]])
    for _ in range(BACKED_CYCLE_MAX_PLIES):
        if not walkers:
            break
        _resolve_level_steps(
            cache, [(node, cache.spines.get(node))
                    for _key, _child, node, _chain in walkers], decided)
        alive = []
        for walker in walkers:
            key, child, node, chain = walker
            move = cache.spines.get(node)
            step = cache.steps.get((node, move)) if move else None
            if step is None:
                out[key].append(child)          # the chain ends: a source
                continue
            below, status = step
            if below in ring:
                back[key].append((child, chain))
                continue
            if status != 'UNKNOWN' or not cache.spines.get(below):
                out[key].append(child)          # a proven position, a source
                continue
            if below in chain:
                child.circular = True           # a loop elsewhere
                out[key].append(child)
                continue
            chain.append(below)
            walker[2] = below
            alive.append(walker)
        walkers = alive
    for key, child, _node, _chain in walkers:
        out[key].append(child)    # longer than the walk: as a source, as ever
    return inside, out, back


def _loop_at_best_exit(members, by_key, decided, cache, deadline, picks=None):
    """What every position of a loop of pointers is worth at its best exit.

    ``members`` is the loop in pointer order: each one stands on the next
    (``cache.spines``) and the last on the first.  ``by_key`` and
    ``decided`` are the rows of the level and what it is about to write.
    Returns ``{key: (value, move, plies, quality)}`` for every member, as
    _backed_for decides it over the member's ways out and the lap that goes
    round (see the block above), or ``None`` when a bound is hit: then the
    loop is left as it is.  ``picks`` collects the repetition questions of
    the members (see _queue_cycle_disambiguation).  Nothing is written.
    """
    if time.monotonic() > deadline:
        return None
    size = len(members)
    index = {key: number for number, key in enumerate(members)}
    inside, out, _back = _loop_ways_out(
        members, _region_children(members, by_key, decided), cache, decided)
    if time.monotonic() > deadline:
        return None
    rows = {row.key: row for row in Position.objects.filter(
        key__in=members).only(
            'key', 'fen', 'status', 'expanded', 'eval_cp', 'nodes_invested',
            'best_move', 'last_analysis', *_BACKED_FIELDS)}
    if any(key not in rows or _status_eval(rows[key].status) is not None
           for key in members):
        return None                   # the loop moved under us: leave it

    def repeated(move, key):
        child = _ChildValue(move, 0, 0, 0, key)
        child.cycles = child.returns = True
        return child

    def member(move, key, start, here, lap):
        """``key``'s move seen from lap position ``here``.

        Back to a position already on the lap is the repetition; ahead, it is
        what that position is worth on the rest of the lap.  Either way it
        keeps play inside the loop, so it loses ties to a way out.
        """
        position = (index[key] - start) % size
        if position <= here:
            return repeated(move, key)
        value, quality, plies, spine, repeats = lap[position]
        if repeats:
            return repeated(move, key)
        child = _ChildValue(move, value, quality, plies, key, spine,
                            floor=is_floor(rows[key].status,
                                           rows[key].nodes_invested,
                                           value if spine else None))
        child.returns = True
        return child

    worth = {}
    for start in range(size):
        if time.monotonic() > deadline:
            return None
        lap = {}
        for here in range(size - 1, 0, -1):
            key = members[(start + here) % size]
            kids = list(out[key]) + [member(move, other, start, here, lap)
                                     for move, other in inside[key]]
            lap[here] = _line_verdict(rows[key], kids, {
                members[(start + step) % size] for step in range(here)})
        key = members[start]
        kids = list(out[key]) + [member(move, other, start, 0, lap)
                                 for move, other in inside[key]]
        row, asked = rows[key], []
        worth[key] = _backed_for(row, kids,
                                 bound=_showcase_bound(row.last_analysis),
                                 cycle_picks=asked,
                                 lines=_showcase_lines(row.last_analysis))
        if picks is not None:
            picks.extend(asked)
    # By construction the lap ends in the repetition, so positions that all
    # go round are worth 0.  Anything else is a loop this rule did not
    # understand, and it is left as it is.
    onward = {key: other for key in members for move, other in inside[key]
              if move == worth[key][1]}
    for key in members:
        seen, node = [], key
        while node in onward and node not in seen:
            seen.append(node)
            node = onward[node]
        if node in seen and any(worth[other][0] for other in
                                seen[seen.index(node):]):
            return None
    return worth


# ---------------- a level never writes a number it is rewriting ----------------
#
# THE WHEEL (the same family, the same day).  Its recascades never came to
# rest either: thousands of rows rewritten on every pass, the 1208 still
# there and the plies still growing.  Replayed on small families full of
# loops, the old backup does that in about one family in a hundred, and every
# time the step is the same.  A position of a level reads a child's stored
# number while the same level is rewriting that child, and writes the old
# number; in the next level the position above it reads that, while it is
# itself being corrected; and so on round a cycle of positions, the old
# number always one position ahead of its correction, for ever, one ply
# longer at every step (64 plies a pass, one per level).  A loop of pointers
# is one snapshot of that wheel; where it stands at the end of a pass is
# where the loops show up.
#
# THE RULE.  A position whose decision stands on a child that its own level
# rewrites (a new value, distance or support) does not write that decision:
# it keeps what it stored, and the next level, which reads the child's new
# number, decides it again.  The position above one that waits read a
# number that stays, so it writes; along a chain they alternate.  A ring of
# rewrites, every one standing on the next, is written as before, and so are
# the positions the loop rule decided: their numbers come from the loop
# itself, not from a stored child.
#
# WHAT IT CHANGES.  When a write happens, never what is written at rest: a
# position that waits is decided again one level later from fresher numbers,
# and an ascent can only write fewer rows.  It does not end every wheel.
# Repetitions are seen only along the moves positions stand on, so round a
# cycle several numbers can all be consistent, and the backup can still
# swing between two of them.  Replayed on 8,900 random loop families, the
# ones that never came to rest fell from 82 to 15.  A family that does not
# come to rest is left at a recascade's pass limit, as before.


def _rows_that_wait(rows, children, decided, ruled=frozenset()):
    """The rows of a level that do not write now (see the block above).

    ``decided`` is what the level is about to write; ``ruled`` are the rows
    the loop rule decided.  A row waits when the child it stands on (not a
    returning one: a repetition or a line valued for it alone) gets a new
    value, distance or support in this same level and is written.
    """
    stored = {row.key: (row.backed_eval, row.backed_move, row.backed_plies,
                        row.backed_nodes) for row in rows}
    changed = {key for key, verdict in decided.items()
               if verdict != stored[key]}
    moved = {key for key in changed
             if (decided[key][0], decided[key][2], decided[key][3])
             != (stored[key][0], stored[key][2], stored[key][3])}
    stands_on = {}
    for row in rows:
        key = row.key
        move = decided[key][1]
        if key not in changed or not move or key in ruled:
            continue
        child = next((c for c in children.get(key, ()) if c.move == move),
                     None)
        if (child is not None and child.key in moved and not child.cycles
                and not child.returns):
            stands_on[key] = child.key
    writes = {}
    for start in sorted(stands_on):
        chain, node = [], start
        while (node in stands_on and node not in writes
               and node not in chain):
            chain.append(node)
            node = stands_on[node]
        if node in chain:
            # A ring of rewrites: written as before.
            for key in chain[chain.index(node):]:
                writes[key] = True
            chain = chain[:chain.index(node)]
            below = True
        else:
            below = writes.get(node, True)
        for key in reversed(chain):
            below = not below
            writes[key] = below
    return {key for key, write in writes.items() if not write}


def _backed_for(row, children, discrepancies=None, bound=None,
                cycle_picks=None, lines=frozenset()):
    """(valor, arista, plies, calidad) respaldados para ``row``.

    ``children`` son ``_ChildValue`` de TODAS las aristas del nodo (las que
    no aportan nada llevan ``value=None``).

    ``discrepancies``, si se pasa, recoge los casos en los que un hijo
    reclama un valor mejor para el que mueve con soporte por debajo de la
    tolerancia.  Ya no se bloquean (§ abajo), pero siguen siendo preguntas
    abiertas y el llamante las convierte en trabajo: ver
    ``_queue_quality_convergence``.

    ``cycle_picks`` recoge lo mismo para la otra pregunta abierta: el mejor
    conocimiento del nodo es una REPETICION.  Se apunta la eligiera o no —
    con cobertura completa manda y con cobertura parcial no decide nada —
    porque la pregunta ("¿de verdad no hay nada mejor que repetir?") es la
    misma en los dos casos y se compra igual (§ _queue_cycle_disambiguation).

    ``bound`` es la cota del escaparate multipv del PROPIO nodo
    (§ ``_showcase_bound``); el llamante la trae porque esta funcion no
    debe tocar la base de datos.

    ``lines`` are the moves that head that showcase (see _showcase_lines):
    a floor outside them does not beat the bound.
    """
    exact = _status_eval(row.status)
    if exact is not None:
        # Un backed jamas puede contradecir el status probado del propio nodo.
        return exact, row.best_move, 0, PROVEN_QUALITY
    informed = [c for c in children if c.value is not None]
    if not informed:
        return None, None, 0, 0
    stm_white = row.fen.split()[1] == 'w'
    for child in informed:
        if child.cycles:
            # LO QUE VALE UNA REPETICION (§ el bloque de arriba): tablas, que
            # es lo que vale la LINEA, y no el numero que el ciclo circula.  Y
            # sin un gramo de peso: nadie ha buscado jamas si esa repeticion es
            # forzada — es un hecho sobre un paseo por punteros ``backed_move``
            # — asi que compite con lo que compite un valor sin motor detras.
            # Un empate a tablas contra unas tablas PROBADAS lo gana la prueba,
            # que es exactamente el orden correcto.
            child.value, child.quality = 0, 0
    own = row.eval_cp
    own_quality = row.nodes_invested or 0
    # THE CERTIFICATE HOLDS AGAINST A FLOOR, AND AGAINST AN UNSEARCHED CLAIM
    # (see the block above is_floor).  The move is read as one nobody has
    # valued: it stops being informed for everything below, exactly like the
    # unopened moves the bound vouches for.
    floors = {id(c) for c in informed
              if not c.cycles and _beats_certificate(
                  _certificate_holds_against(c, row.best_move), c.value,
                  c.move, bound, lines, stm_white)}
    if floors:
        if discrepancies is not None:
            # What settles a floor is a search of the move itself, of any
            # size: a searched child backs up against any parent.  So the
            # purchase is the rung a visitor's click buys and no deeper,
            # not the parent's own depth as for a weakly supported value.
            rung = min(own_quality, REQUEST_BUDGET_LADDER[0])
            discrepancies.extend((c.move, row.key, rung)
                                 for c in informed if id(c) in floors)
        children = [_ChildValue(c.move, None, 0, 0, c.key)
                    if id(c) in floors else c for c in children]
        informed = [c for c in children if c.value is not None]
        if not informed:
            if own is None:
                return None, None, 0, 0
            return own, None, 0, own_quality
    # COBERTURA COMPLETA-CON-COTA (propietario, 8-ago; recortada 15-ago).
    # La cota del escaparate certifica que NINGUN hijo sin mirar es mejor
    # para el que mueve que la ultima linea del multipv, asi que con cota
    # las guardas de cobertura parcial dejan de aplicar y el negamax corre
    # sobre los hijos informados como si la mesa estuviera completa.  Es lo
    # que baja el +1051 de la cabecera al +589 del unico hijo mirado (caso
    # Eclipsia, 8-ago).
    #
    # Lo que la cota YA NO HACE (propietario, 15-ago): competir.  Entraba
    # al negamax como pseudo-hijo y en cuanto su numero era mejor para el
    # que mueve que TODOS los hijos medidos, ganaba ella — la cabecera
    # publicaba un valor sin arista (1326/1 con backed_move vacio, caso
    # 6c0c9151) y el hijo real a 1341 no subia nunca: el gate de
    # profundidad que se retiro el 8-ago, reintroducido por la puerta de
    # atras (el pase gordo del padre frenando al hijo de 128M).  La orden
    # es literal: "me da igual que el padre haya sido analizado por 10B
    # nodos y el hijo solo 128M, quiero que SIEMPRE se haga backprop".
    # La cota da PERMISO; el valor lo pone siempre un hijo de verdad, y
    # la discrepancia pase-del-padre contra hijo-somero ya tiene su canal
    # (§ _queue_quality_convergence).  Sigue exigiendo un hijo REAL
    # informado: una cota sin testigo no respalda nada.
    bounded = (bound is not None
               and (len(informed) < len(children)
                    or coverage_is_partial(row, children)))
    # Empates de valor: el orden del bloque de arriba de _best_child (que no
    # vuelva aqui, la prueba, el respaldo mas pesado, la cadena mas corta, la
    # jugada de la busqueda propia y la jugada), para que el resultado sea
    # determinista bajo replay.
    best = _best_child(informed, stm_white, row.best_move)
    complete = bounded or not coverage_is_partial(row, children)
    if best.cycles:
        # El mejor conocimiento de este nodo es repetir.  Es una pregunta
        # abierta ANTES de mirar si decide algo, y por eso se apunta aqui.
        if cycle_picks is not None:
            cycle_picks.append((best.move, row.key, own_quality))
        if not complete:
            # UNA REPETICION NO DECIDE UN NODO CON JUGADAS SIN MIRAR (Wolfram,
            # 11 y 12-ago).  Que la mejor respuesta CONOCIDA sea volver aqui no
            # dice nada de las que nadie ha abierto — "there were gray moves
            # other than repetition and it was ignored" — y publicar las tablas
            # es cerrar por arriba al que mueve con informacion parcial, justo
            # la direccion que esta casa tiene prohibida.  Se queda con su
            # ancla; sin ancla no sabe nada de si mismo y no respalda (mismo
            # corte que el del 14-ago para la derrota sin ancla).  La compra de
            # arriba es lo que hace que esto no sea un silencio permanente.
            if own is not None:
                return own, None, 0, own_quality
            return None, None, 0, 0
    if (own is not None and best.quality <= 0
            and (bounded or not complete)
            and _better_for_mover(best.value, own, stm_white)):
        # EL UNICO VETO DE CALIDAD QUE QUEDA: un valor favorable sin UN SOLO
        # nodo de motor detras — la banda de una linea CAMINADA por un
        # visitante — no desplaza una medida real.  Es el caso 28-jul que
        # pintaba 9994 BACKED sobre territorio sin un analisis, y una cota
        # de escaparate tampoco lo santifica: la cota acota lo que el motor
        # NO miro, no convierte en medida lo que nadie midio.  Se compra el
        # motor que falta y sera el quien lo diga.
        if discrepancies is not None:
            discrepancies.append((best.move, row.key, own_quality))
        # THE CLAIM IS VETOED; THE CHILDREN AN ENGINE DID MEASURE ARE NOT.
        # This used to return the node's own number outright, so one
        # unsearched line at the top of the table silenced every searched
        # move below it: ``2d39ae6a`` published its own 1207 over a row
        # searched at 512M that read 1131, because an unsearched h7g7
        # claimed 1117 ("best move doesnt match eval", Eclipsia, 13-Sep).
        # And the purchase above is the only way out of that state, so it
        # lasts exactly as long as that purchase waits in the queue.  The
        # first rule of the backup is that the best INFORMED child backs
        # up; a claim nobody searched is not better informed than a search.
        #
        # SO A VETOED CLAIM IS SET ASIDE, NOT OBEYED (26-Oct-2026).  The
        # other moves decide exactly as they would without it, also when
        # what they say is worse for the mover than the node's own number.
        # Keeping that number whenever no searched move beat it froze the
        # header at a search its own table refuted: ``d2501a13`` (Black to
        # move) held its own 1282 from ...Bg7 while ...Bg7, searched on its
        # own, read 1295 and ...Nc5 1285, because ...Rb8, seeded at 1216 by
        # another line, topped the table (``e214fcc0`` the same, 1304
        # instead of 1413).  Under partial coverage no value changes: the
        # directional guard below still keeps the own number unless a move
        # beats it.
        #
        # Two vetoed numbers are not set aside, and the node keeps its own
        # number as before unless a searched move beats it:
        #   * a claim on the own search's own move.  That search is the
        #     value of its move until the move is searched; a claim on it
        #     only says another line thought more of it.  Setting the move
        #     aside would value the node without its best move: on a
        #     sample of production (26-Oct), 26 of the 40 positions the
        #     rule changed without this exception were of this kind,
        #     ``2bd63fd6`` dropping from its own 1137 to its second line's
        #     873 and ``f8481e63`` from -118 to a loss;
        #   * a repetition.  It is no claim but a line that comes back
        #     here, a draw by the rules of the game (see _value_on_line),
        #     and a node with replies nobody opened keeps its own number
        #     with one (docs/value-semantics.md, invariant 6).
        vetoed = [c for c in informed
                  if c.quality <= 0
                  and _better_for_mover(c.value, own, stm_white)]
        if any(c.cycles or c.move == row.best_move for c in vetoed):
            rest = [c for c in informed
                    if c.quality > 0
                    and _better_for_mover(c.value, own, stm_white)]
        else:
            rest = [c for c in informed if c not in vetoed]
        if not rest:
            return own, None, 0, own_quality
        best = _best_child(rest, stm_white, row.best_move)
        if best.cycles and cycle_picks is not None:
            # A repetition the claim was hiding: the question is the same.
            cycle_picks.append((best.move, row.key, own_quality))
    if not complete:
        if own is not None:
            # GUARDA DIRECCIONAL (intacta): con cobertura parcial y sin cota
            # el valor solo se mueve en la direccion que favorece al que
            # mueve — los hijos sin mirar pueden esconder algo mejor, y eso
            # no es pesimismo sino la aritmetica del max.
            if not _better_for_mover(best.value, own, stm_white):
                return own, None, 0, own_quality
            # LA GUARDA DE CALIDAD YA NO VETA POR RATIO (propietario, 8-ago,
            # tras el caso Eclipsia; el racional es de Wolfram: "there is no
            # reason whatsoever to be pessimistic in eval propagation cause
            # solver should have independent notion of PN/DN").  Un hijo
            # favorable con motor detras se propaga con el soporte que
            # tenga; si ese soporte queda por debajo de la tolerancia sigue
            # siendo una pregunta abierta y la respuesta se sigue comprando
            # (§ _queue_quality_convergence), que es la mitad del sistema
            # que si funcionaba.
            if (best.quality < own_quality * BACKED_QUALITY_TOLERANCE
                    and discrepancies is not None):
                discrepancies.append((best.move, row.key, own_quality))
        elif (best.value <= -MATE_BAND if stm_white
              else best.value >= MATE_BAND):
            # SIN ANCLA, LA DERROTA NO SE RESPALDA (propietario, 14-ago).
            # Un nodo sin eval propia ni escaparate cuyo unico conocimiento
            # es una respuesta que PIERDE no sabe nada de si mismo: el que
            # mueve tiene el resto de la legalidad por abrir y no va a
            # elegir su derrota.  Es la misma aritmetica que ya rige los
            # cierres de status — una hija ganadora basta, la perdida exige
            # cobertura completa — aplicada al respaldo heuristico.  El
            # caso real: un mate MINIMAX llego por transposicion a la unica
            # hija materializada de dos nodos jamas analizados, el min
            # sobre ese subset de uno les sello backed 10000, y las dos
            # filas fantasma encabezaron la tabla por encima de la unica
            # jugada con 2B de motor detras (Nf3 d6, cadena de +1268
            # congelada).  El corte del 28-jul ya degradaba la CALIDAD de
            # estas pruebas parciales; el VALOR en banda de mate contra el
            # que mueve tampoco puede subir.  La ganancia del que mueve
            # sigue pasando con una sola hija, como siempre.
            return None, None, 0, 0
    quality = best.quality
    if (not complete or bounded) and quality >= PROVEN_QUALITY:
        # La autoridad de una PRUEBA termina en el primer nodo cuyas
        # alternativas no estan probadas.  Sin este corte, una linea que un
        # visitante CAMINO hasta un mate terminal (nodos sin eval propia, la
        # guarda direccional sin ancla) subia el valor de banda de mate con
        # peso de prueba por toda la cadena, y el explorador pintaba 9994
        # BACKED sobre territorio sin un solo analisis (caso Wolfram,
        # 28-jul).  El valor puede subir — es el mejor conocimiento — pero
        # con el soporte de BUSQUEDA del propio nodo (0 en un nodo caminado):
        # el primer ancestro con eval real lo bloquea y la convergencia
        # compra analisis de motor exactamente en la linea que el humano
        # exploro.  El soporte de busqueda real (no-prueba) sigue
        # atravesando nodos conectores como siempre.
        quality = row.nodes_invested or 0
    return best.value, best.move, 1 + best.plies, quality


def _rung_at_least(nodes):
    """El peldano de la escalera que iguala (o supera) ese soporte."""
    for rung in BUDGET_LADDER:
        if rung >= nodes:
            return rung
    return BUDGET_LADDER[-1]


# A search stops a few nodes past its budget (512,000,099 for 512M), so a
# support at most this fraction over a rung counts as that rung.
RUNG_OVERSHOOT_TOLERANCE = 0.01


def _rung_matching(nodes):
    """The rung that equals this support, the engine's overshoot included.

    _rung_at_least would round 512,000,099 nodes up to 2B, four times the
    search they measure.  A support further over a rung still rounds up.
    """
    for rung in BUDGET_LADDER:
        if nodes <= rung * (1 + RUNG_OVERSHOOT_TOLERANCE):
            return rung
    return BUDGET_LADDER[-1]


def _queue_cycle_disambiguation(picks):
    """Compra el analisis que deshace un respaldo decidido por un ciclo.

    EL CASO (Wolfram, 11-ago).  El paseo de repeticion anulo a tablas al
    unico hijo bueno de un nodo cuyas alternativas eran mates perdidos; el
    cero gano el negamax y borro un +9 de toda la linea de arriba.  El
    subarbol siguio analizandose, la espina dejo de ciclar... y nadie
    desperto al padre: el ascenso solo mira CAMBIOS de valor, y el backed
    del hijo no habia cambiado — el cero se quedo de titular hasta que un
    humano pateo la familia a clicks ("there were gray moves other than
    repetition and it was ignored").

    La salida es la de siempre en esta casa: una decision tomada con
    informacion incompleta COMPRA la informacion que falta.  Cuando el
    movimiento que el respaldo elige es uno que el paseo anulo, se le compra
    al hijo un pase MAS HONDO que el que ya tiene — repetir su peldano
    podria reproducir la misma espina; el siguiente re-ordena de verdad — y
    el ingest de ese pase siembra a los padres, que es el despertador que a
    este caso le faltaba.  Mismo brazo y mismo cupo que la convergencia de
    calidad: son la misma clase de pregunta abierta.

    DESDE EL 12-AGO SE COMPRA TAMBIEN LO QUE NO DECIDE.  Con cobertura parcial
    la repeticion ya no publica su cero (§ _backed_for), pero el nodo se queda
    igual de a oscuras: su mejor respuesta conocida sigue siendo volver por
    donde vino.  Callar ahi seria cambiar un numero malo por un silencio, que
    es el mismo clavado con mejor pinta.  La compra es lo que convierte la
    duda en trabajo, decida o no decida.
    """
    if not picks:
        return 0
    hourly = _arm_budget_room(QUALITY_ARM)
    if hourly <= 0:
        return 0
    pending = AnalysisTask.objects.filter(
        state='PENDING', arm=QUALITY_ARM).count()
    room = min(hourly, max(0, QUALITY_QUEUE_CAP - pending))
    if room <= 0:
        return 0
    made = 0
    for move_uci, parent_key, floor_quality in picks:
        if made >= room:
            break
        edge = (Edge.objects.filter(parent_id=parent_key, move_uci=move_uci)
                .select_related('child').first())
        if edge is None:
            continue
        child = edge.child
        if child.status != 'UNKNOWN':
            continue
        budget = _rung_at_least(max(floor_quality,
                                    (child.nodes_invested or 0) + 1))
        # No ``pos`` on purpose: the child here is interior by construction
        # (its value is the cycle), and what this buys is a pass that
        # re-orders its replies, which repeating its rung would not do.  It
        # is a small, targeted purchase under the quality arm's own ceiling,
        # not the visit ladder the interior cap is about.
        budget = server_picked_budget(budget)
        task, created = AnalysisTask.objects.get_or_create(
            position=child, generation=child.visits,
            defaults={'budget_nodes': budget,
                      'multipv': multipv_for(child.visits, budget),
                      'source': AnalysisTask.Source.FILL,
                      'arm': QUALITY_ARM})
        if created:
            made += 1
        elif task.state == 'PENDING' and task.budget_nodes < budget:
            adopted = AnalysisTask.objects.filter(
                id=task.id, state='PENDING',
                budget_nodes=task.budget_nodes).update(
                    budget_nodes=budget, source=AnalysisTask.Source.FILL,
                    arm=QUALITY_ARM)
            if adopted:
                made += 1
    if made:
        DBEvent.objects.create(kind='CYCLE_DISAMBIGUATION', payload={
            'queued': made, 'chosen_cycles': len(picks)})
    return made


def _queue_quality_convergence(discrepancies):
    """Convierte en trabajo los bloqueos LEGITIMOS de la guarda de calidad.

    Un hijo que reclama un valor mejor con 8M de soporte frente a los 10B del
    padre tiene razon o no la tiene, y hoy no hay forma de saberlo: la guarda
    se limita a callarlo.  Se le compra al hijo el peldano que iguala el
    soporte del padre y la siguiente cascada lo resuelve sola.

    Con la tolerancia de arriba, toda discrepancia acaba o DESPLAZANDO (misma
    busqueda) o CONVERGIENDO (busqueda distinta, se iguala).  Ninguna se queda
    en silencio, que era la forma de este sintoma.
    """
    if not discrepancies:
        return 0
    # El techo de gasto va DELANTE del cupo, y es el mismo para los dos
    # compradores de este brazo: la desambiguacion de ciclos y la convergencia
    # corren en la misma pasada de respaldo y gastan de la misma bolsa
    # (§ presupuesto HORARIO de los brazos).
    hourly = _arm_budget_room(QUALITY_ARM)
    if hourly <= 0:
        return 0
    # Cupo PROPIO: lo que hayan encolado cobertura o la reparacion de dn no es
    # cola de este brazo y no se le cobra (§ cupos por brazo).
    pending = AnalysisTask.objects.filter(
        state='PENDING', arm=QUALITY_ARM).count()
    room = min(hourly, max(0, QUALITY_QUEUE_CAP - pending))
    if room <= 0:
        return 0
    made = 0
    for move_uci, parent_key, own_quality in discrepancies:
        if made >= room:
            break
        edge = Edge.objects.filter(parent_id=parent_key,
                                   move_uci=move_uci).first()
        if edge is None:
            continue
        child = edge.child
        if child.status != 'UNKNOWN':
            continue
        budget = _rung_matching(own_quality)
        if caps_interior(child, budget):
            # Before the check: held at the first rung, a child that already
            # has it needs nothing (see ``server_picked_budget``).
            budget = AUTO_INTERIOR_MAX_NODES
        if (child.nodes_invested or 0) >= budget:
            continue                  # ya se le compro esa profundidad
        # After the check: the floor deepens a purchase, it never adds one.
        budget = server_picked_budget(budget, pos=child)
        task, created = AnalysisTask.objects.get_or_create(
            position=child, generation=child.visits,
            defaults={'budget_nodes': budget,
                      'multipv': multipv_for(child.visits, budget),
                      'source': AnalysisTask.Source.FILL,
                      'arm': QUALITY_ARM})
        if created:
            made += 1
        elif task.state == 'PENDING' and task.budget_nodes < budget:
            # Adoptarla la mete en la cola de ESTE brazo igual que crearla, asi
            # que cuesta cupo igual que crearla.  Y se escribe sobre el estado
            # que se leyo: si otro la arrendo entre medias, no hay nada que
            # subir y tampoco se cobra.
            adopted = AnalysisTask.objects.filter(
                id=task.id, state='PENDING',
                budget_nodes=task.budget_nodes).update(
                    budget_nodes=budget, source=AnalysisTask.Source.FILL,
                    arm=QUALITY_ARM)
            if adopted:
                made += 1
    if made:
        DBEvent.objects.create(kind='QUALITY_CONVERGENCE', payload={
            'queued': made, 'discrepancies': len(discrepancies)})
    return made


def _backed_stored(row, value, move, plies, quality):
    return (row.backed_eval == value and row.backed_move == move
            and row.backed_plies == plies and row.backed_nodes == quality)


def _backed_worth_propagating(row, value, move):
    """Corte de RUIDO: ¿despierta este cambio a los padres que NO se apoyan aqui?

    Cerca de las hojas el "no cambio nada" casi nunca dispara (las evals
    difieren siempre en algun cp), asi que el corte util es este: la arista
    que respalda el valor sigue siendo la misma y el valor se movio menos de
    BACKED_EPSILON_CP.  Un padre que tiene su ``backed_move`` en OTRO hermano
    conserva su valor pase lo que pase aqui, salvo que este nodo cruce al
    hermano en el que si se apoya — y ese cruce, con la deriva por debajo del
    umbral, es un margen menor que BACKED_EPSILON_CP que la barrida nocturna
    (``recascade_backed``) cierra.

    LO QUE ESTE CORTE NO DECIDE, y lo decia mal hasta el 2026-08-05: los
    padres que SI se apoyan en este nodo.  El docstring viejo prometia subir
    "si cambia la DECISION o el valor de verdad" y era falso tal cual estaba
    escrito, porque miraba si cambiaba la decision AQUI cuando lo que estaba
    en juego era la decision del PADRE.  Para un padre apoyado en esta arista
    no hay ruido que valga: su valor ES el de este nodo, asi que cualquier
    deriva lo deja pintando un numero que ya no tiene ningun hijo, y encima
    puede haber cruzado a un hermano suyo sin que nadie lo vuelva a mirar.

    EL CASO EXACTO (nodo ``344f43b90882``, reportado el 2026-08-05): el hijo
    ``b8d7`` subio de 1265 a 1269 — cuatro centipeones, por debajo del corte —
    con su arista intacta, asi que no aviso a nadie.  El padre se quedo con
    ``1265/b8d7`` mientras el hermano ``c6c5`` valia 1268: el minimo real
    habia cambiado de arista y el padre seguia apoyado en la vieja, mostrando
    un 1265 que ya no era de nadie.  Siete plies mas arriba el explorador
    pintaba ese mismo 1265 en la cabecera.  A esos padres los despierta
    ``_parents_to_wake`` SIEMPRE (§ invariante 5 de docs/value-semantics.md).
    """
    if (row.backed_eval is None) != (value is None):
        return True
    if value is None:
        return False
    if row.backed_move != move:
        return True
    return abs(value - row.backed_eval) >= BACKED_EPSILON_CP


def _parents_to_wake(propagate, standing):
    """Padres a recomputar tras cambiar estos nodos.  Dos motivos, UNA consulta.

    * ``propagate``: el cambio paso el corte de ruido, asi que despierta a
      TODOS sus padres, como siempre.
    * ``standing``: el cambio es pequeno y solo despierta a los padres que se
      APOYAN en la arista que lleva hasta el — los que tienen su
      ``backed_move`` puesto justo ahi.  Para ellos no es ruido: su valor sale
      de este hijo.

    La consulta es la misma que habia (aristas por ``child_id``), con tres
    columnas mas; el par ``(parent, move_uci)`` es unico, asi que
    ``parent__backed_move == move_uci`` identifica exactamente al padre que
    esta de pie sobre esta arista.
    """
    keys = set(propagate) | set(standing)
    if not keys:
        return ()
    wide = set(propagate)
    parents = set()
    for parent_id, move_uci, child_id, parent_move in Edge.objects.filter(
            child_id__in=keys).values_list(
                'parent_id', 'move_uci', 'child_id', 'parent__backed_move'):
        if child_id in wide or parent_move == move_uci:
            parents.add(parent_id)
    return parents


def _backed_children_by_parent(parent_keys):
    rows = Edge.objects.filter(parent_id__in=parent_keys).values_list(
        'parent_id', 'move_uci', 'child__status', 'child__eval_cp',
        'child__backed_eval', 'child__backed_nodes', 'child__nodes_invested',
        'child__backed_plies', 'child_id', 'child__backed_move',
        'child__mate_in')
    by_parent = {}
    for (parent_id, move_uci, status, eval_cp, backed_eval, backed_nodes,
         nodes_invested, backed_plies, child_id, backed_move,
         mate_in) in rows:
        by_parent.setdefault(parent_id, []).append(_child_contribution(
            move_uci, status, eval_cp, backed_eval, backed_nodes,
            nodes_invested, backed_plies, child_id, backed_move, mate_in))
    return by_parent


# ---------------- what a capped ascent leaves behind ----------------
#
# THE CASE (26-Oct-2026).  The top of the main line, 7e11bbf6 after 1.Nf3 f6
# 2.Nc3 c6, read 1183 over a best child at 1177, and that child read 1177
# over a child at 1213.  The chain of pointers below 7e11bbf6 was 77 plies
# long that evening: a number that changes at its bottom needs 77 levels to
# reach it, and an ascent stops after BACKED_MAX_PLIES = 64.  Every one of the
# 749 BACKED_GUARD events on record is that cut ("ply-guard"); 32 came from
# ingests that day, each one rewriting a median of a thousand rows of the
# family cz_eclipsia was analysing.  The parents of what the last level
# changed were never recomputed, and nothing would come back for them.
#
# THE RULE.  The cut stays: an ingest holds its transaction, and its row
# locks, for its whole ascent.  What the cut leaves is no longer lost.  The
# BACKED_GUARD event carries the frontier the next level would have read,
# and ``sweep_stale_backed`` seeds a later ascent with it, outside the
# ingest and in short transactions.  ``generation`` counts how many times a
# frontier has been carried that way, so a family whose ascents never come
# to rest is followed a bounded number of times and then left, with its keys
# on record, to a person.
BACKED_GUARD_KEYS = 2_000


def _guard_event(reason, keys, processed, plies, seed_keys, generation,
                 **extra):
    """The BACKED_GUARD event of an ascent that stopped with work left."""
    keys = sorted(set(keys))
    DBEvent.objects.create(kind='BACKED_GUARD', payload={
        'reason': reason, 'processed': processed, 'plies': plies,
        'seed_count': len(seed_keys), 'generation': generation,
        'left': len(keys), 'keys': keys[:BACKED_GUARD_KEYS], **extra})


# ---------------- an ingest carries its own cut on ----------------
#
# THE CASE (27-Oct-2026).  The main line was 63 to 66 plies of pointers long
# all day, a ply or two more than one ascent climbs, so nearly every result
# from its end was cut just below the top: 37 of the 39 cuts between 17:00
# and 18:00 UTC left their frontier within the first five plies.  The sweep
# carries a frontier on only once its event is older than the settle time,
# from a run every 15 minutes that settles again before it repairs: 10 to 25
# minutes in all.  Until then the start position and the first moves showed
# an old number (+12.30 at 17:00 over a line that said +12.10), and
# Eclipsia, pushing requests down that line, read it as results that moved
# nothing.
#
# THE RULE.  The cut stays inside the ingest's transaction, for the reason
# above.  An ingest collects the frontiers its ascents leave (carried_cuts)
# and, once its transaction has committed, carries them on itself in short
# transactions, as the sweep would (carry_cut_ascents).  A frontier wider than
# CARRY_MAX_KEYS (5 of the 219 cuts of 26-27 Oct) is left to the sweep, and
# so is whatever this carry cannot finish: the event of the cut is on record
# either way.
CARRY_MAX_KEYS = 64
_carried = contextvars.ContextVar('atomicdb_carried_cuts', default=None)


@contextlib.contextmanager
def carried_cuts():
    """Collect the frontiers that ascents cut by the ply guard leave in here.

    Yields the list they are added to.  An ascent outside such a block leaves
    its BACKED_GUARD event and nothing else, as it always did.
    """
    keys = []
    token = _carried.set(keys)
    try:
        yield keys
    finally:
        _carried.reset(token)


class _LevelDecision:
    """One level of the backup, decided and not yet written."""

    __slots__ = ('children', 'decided', 'waiting', 'wake', 'returning',
                 'discrepancies', 'cycle_picks')


def _decide_level(rows, spines, loop_budget):
    """What one level of the backup writes for ``rows``, without writing it.

    The body of every level of backup_backed_evals, and the check of
    ``sweep_stale_backed``: a position the sweep calls stale is one the
    backup would rewrite, because both ask this one function.  Nothing is
    written or bought here.  ``spines`` hears every decision, as the
    cascade needs, and ``loop_budget`` is the ``[seconds]`` the loop rule
    may still spend (see _loop_at_best_exit).
    """
    level = _LevelDecision()
    children = _backed_children_by_parent([row.key for row in rows])
    # Antes de que nadie compare: queda MARCADO el hijo que se justifica
    # pasando por su propio padre.  Lo que esa marca vale lo dice el
    # negamax, que es quien sabe de quien es el turno (§ _backed_for).
    # A proven row never reads its children, so only the open ones are
    # worth the walk that follows.
    open_rows = {row.key for row in rows
                 if _status_eval(row.status) is None}
    elsewhere = set()
    level.returning = {
        parent for parent, _move in
        _draw_cycling_children(children, spines, circular=elsewhere)
        if parent in open_rows}
    # A move that comes back here, or runs into a loop anywhere, loses
    # the ties of THIS level (see the block above _best_child); the
    # valuation of the returning line itself, one ply deeper, is left as
    # it was.
    for parent, kids in children.items():
        for kid in kids:
            kid.returns = kid.cycles
            kid.circular = (parent, kid.move) in elsewhere
    # And a child that returns is valued on the line that returns, so
    # the first answer is already the one a full lap would reach.
    _resolve_returning_children(children, spines, only=open_rows)
    # Los escaparates multipv, UNA consulta por nivel y solo para las
    # filas con huecos (aristas sin valor, o nodo sin expandir): son las
    # unicas donde la cota decide algo, y ``rows`` viene de un ``only()``
    # que a proposito no arrastra el JSON del escaparate por cada nodo.
    # A floor or an unsearched claim is judged against the bound (see
    # is_floor), so its row needs the showcase as much as a row with a gap
    # does.
    gaps = [row.key for row in rows
            if not row.expanded
            or any(c.value is None or c.floor or c.claim
                   for c in children.get(row.key, ()))]
    showcases = (dict(Position.objects.filter(key__in=gaps)
                      .values_list('key', 'last_analysis'))
                 if gaps else {})
    discrepancies = []
    cycle_picks = []
    decided = {}
    for row in rows:
        spines.wrote(row.key, row.backed_move)
        # Las dos preguntas abiertas del respaldo salen por parametro y el
        # final del nivel las compra.  La del ciclo se apunta aunque la
        # repeticion no acabe decidiendo nada, y a proposito ANTES del
        # corte de "sin cambios": un clavado viejo re-intenta la compra en
        # cada pasada y el dedup de tareas absorbe la repeticion.
        decided[row.key] = _backed_for(
            row, children.get(row.key, ()), discrepancies,
            bound=_showcase_bound(showcases.get(row.key)),
            cycle_picks=cycle_picks,
            lines=_showcase_lines(showcases.get(row.key)))
        spines.wrote(row.key, decided[row.key][1])
    # Before anything is written: no loop of pointers through this level
    # (see the block above _best_child), and a loop nobody here can
    # open for the same value is worth its best exit (see the block
    # above _loop_at_best_exit).
    ruled = set()
    wake = _open_pointer_loops(rows, children, decided, spines, showcases,
                               cycle_picks, loop_budget, ruled)
    # And nothing is written from a number this level is rewriting
    # (see the block above _rows_that_wait).
    waiting = _rows_that_wait(rows, children, decided, ruled)
    level.children, level.decided = children, decided
    level.waiting, level.wake = waiting, wake
    level.discrepancies, level.cycle_picks = discrepancies, cycle_picks
    return level


def backup_backed_evals(seed_keys, max_plies=BACKED_MAX_PLIES,
                        open_only=False, generation=0, report=None):
    """Recalcula el valor respaldado y lo sube por el DAG hasta que deje de
    importar.

    El ascenso es por NIVELES para que el coste en consultas no crezca con la
    anchura del arbol: un nivel entero cuesta cuatro sentencias (posiciones,
    aristas+hijos, bulk_update, padres) tenga tres hijos o sesenta.  Un DAG
    tiene varios padres por nodo y puede cerrar ciclos por transposicion, asi
    que el ascenso lleva contador de visitas por nodo, tope de plies y tope
    global de recomputos.

    A QUIEN DESPIERTA CADA CAMBIO (§ ``_parents_to_wake``): un cambio grande
    despierta a todos los padres; uno de ruido despierta solo a los que estan
    APOYADOS en la arista que cambio, porque el valor de esos ES el del hijo y
    no puede quedarse atras ni un centipeon.  El corte de ruido solo silencia
    hacia arriba mientras ningun ancestro este de pie sobre lo que se movio.

    ``open_only`` leaves proven positions out of every level: their parents
    read their status, never their backed value (see _child_contribution),
    so no reader loses anything, and the sweep never writes a proven row.
    ``generation`` goes into any BACKED_GUARD event (see the block above
    BACKED_GUARD_KEYS).  ``report``, a dict, is filled with how the ascent
    ended: ``levels``, ``processed``, ``changed``, the ``guard`` that cut
    it (or None), how many keys it ``left``, the ``rested_keys`` it decided
    and found already stored and the ``written_keys`` it rewrote, both in
    level order (see the block above CLIMB_RECHECK_MAX_KEYS); and, when a database error
    stops it, ``aborted`` and the ``frontier`` a retry has to start from.
    """
    frontier = [key for key in dict.fromkeys(seed_keys) if key]
    visits, changed_total, processed, plies = {}, 0, 0, 0
    dropped = []                 # wakes the revisit cap refused
    returning, settling = set(), False   # see the settling look below
    looked = set()               # woken once for a loop (_open_pointer_loops)
    loop_budget = [BACKED_LOOP_MAX_SECONDS]   # see _loop_at_best_exit
    spines = _SpineCache()       # memoria del paseo de repeticion, por llamada
    guard, left = None, []       # why the ascent stopped with work left
    written = []                 # what the current level has committed
    rested, wrote = [], []       # read for the meeting points (see below)
    try:
        while frontier and plies < max_plies:
            plies += 1
            written = []
            rows = Position.objects.filter(key__in=frontier)
            if open_only:
                rows = rows.filter(status='UNKNOWN')
            rows = list(rows.only(
                'key', 'fen', 'status', 'expanded', 'eval_cp', 'nodes_invested',
                'best_move', *_BACKED_FIELDS))
            if not rows:
                break
            processed += len(rows)
            level = _decide_level(rows, spines, loop_budget)
            returning.update(level.returning)
            decided, waiting = level.decided, level.waiting
            dirty, propagate, standing = [], [], []
            for row in rows:
                if row.key in waiting:
                    spines.wrote(row.key, row.backed_move)
                    continue
                value, move, below, quality = decided[row.key]
                if _backed_stored(row, value, move, below, quality):
                    rested.append(row.key)
                    continue
                if _backed_worth_propagating(row, value, move):
                    propagate.append(row.key)
                else:
                    # Ruido: solo lo veran los padres apoyados en esta arista.
                    standing.append(row.key)
                row.backed_eval, row.backed_move = value, move
                row.backed_plies, row.backed_nodes = below, quality
                spines.wrote(row.key, move)     # la cache no se queda vieja
                dirty.append(row)
            if dirty:
                Position.objects.bulk_update(dirty, _BACKED_FIELDS,
                                             batch_size=500)
                changed_total += len(dirty)
                written = [row.key for row in dirty]
                wrote.extend(written)
            _queue_quality_convergence(level.discrepancies)
            _queue_cycle_disambiguation(level.cycle_picks)
            # The other positions of a loop this level could not open get one
            # look per ascent: one of them may have the move that opens it.
            wake = [key for key in sorted(level.wake) if key not in looked]
            looked.update(wake)
            wake += sorted(waiting)
            if not (propagate or standing) and wake:
                frontier = wake
                continue
            if not (propagate or standing):
                # AT REST, OR ONLY OUT OF NEWS?  A row valued on a returning
                # line read the pointers of positions further round the loop,
                # and this ascent may have moved those pointers afterwards
                # without changing anything the row's own children show, so
                # nobody woke it.  Before resting, the rows that were valued
                # that way get one more look; when that look changes nothing
                # either, the ascent is done.  It costs one level, and only to
                # an ascent that met a loop.
                if settling or not returning:
                    break
                frontier, returning, settling = list(returning), set(), True
                continue
            settling = False
            if processed >= BACKED_MAX_NODES:
                guard = 'node-budget'
                left = [*_parents_to_wake(propagate, standing), *wake]
                break
            frontier = []
            for key in dict.fromkeys([*_parents_to_wake(propagate, standing),
                                      *wake]):
                seen = visits.get(key, 0)
                if seen < BACKED_MAX_REVISITS:
                    visits[key] = seen + 1
                    frontier.append(key)
                else:
                    dropped.append(key)
        else:
            if frontier:
                guard, left = 'ply-guard', list(frontier)
    except DatabaseError:
        # A deadlock with an ingest, a lock wait past lock_timeout: the level
        # being written rolls back.  Outside a transaction the levels before
        # it are committed, and the parents of what they changed are exactly
        # this level, so that is where the work starts again: a retry seeded
        # with the original keys would find them already written, see no
        # change and stop.  Inside one (an ingest) everything rolls back and
        # the job is retried whole, so there is nothing to leave on record.
        lost = list(frontier)
        if not connection.in_atomic_block:
            try:
                if written:
                    # The level was written before the error: its parents
                    # are the ones nobody has recomputed.
                    lost += list(_parents_to_wake(written, ()))
                _guard_event('aborted', lost, processed, plies, seed_keys,
                             generation)
            except DatabaseError:
                pass
        if report is not None:
            report.update(levels=plies, processed=processed,
                          changed=changed_total, guard='aborted',
                          left=len(set(lost)), aborted=True,
                          frontier=list(dict.fromkeys(lost)))
        raise
    if guard:
        # Cut by a bound: the event carries what the next level would have
        # read, for a later ascent to start from (see BACKED_GUARD_KEYS).
        _guard_event(guard, left, processed, plies, seed_keys, generation)
        carried = _carried.get()
        if carried is not None and guard == 'ply-guard':
            # And an ingest carries it on itself once it has committed (see
            # the block above CARRY_MAX_KEYS).
            carried.extend(left)
    if dropped:
        # A node the ascent refused to recompute is standing on a value that
        # nobody backs.  It says so, with enough keys to go and look.
        _guard_event('revisit-cap', dropped, processed, plies, seed_keys,
                     generation, dropped=len(dropped))
    if report is not None:
        report.update(levels=plies, processed=processed,
                      changed=changed_total,
                      guard=guard or ('revisit-cap' if dropped else None),
                      left=len(set(left) | set(dropped)),
                      rested_keys=rested, written_keys=wrote)
    return changed_total


def stale_backed_rows(keys):
    """The open positions among ``keys`` that one level of the backup would
    rewrite now, as ``{key: (stored, decided)}``.

    Both tuples are ``(backed_eval, backed_move, backed_plies,
    backed_nodes)``.  The decision is _decide_level's, the one every level
    of the ascent writes, so a row returned here is a row that
    backup_backed_evals would change (one that would only wait for a child
    of the same batch is returned too: what it stores is just as old).
    Proven positions are never looked at, and nothing is written or bought.
    """
    rows = list(Position.objects.filter(key__in=list(keys), status='UNKNOWN')
                .only('key', 'fen', 'status', 'expanded', 'eval_cp',
                      'nodes_invested', 'best_move', *_BACKED_FIELDS))
    if not rows:
        return {}
    level = _decide_level(rows, _SpineCache(), [BACKED_LOOP_MAX_SECONDS])
    stale = {}
    for row in rows:
        stored = (row.backed_eval, row.backed_move, row.backed_plies,
                  row.backed_nodes)
        if level.decided[row.key] != stored:
            stale[row.key] = (stored, level.decided[row.key])
    return stale


# A lock conflict is no reason to give up an ascent that runs outside a
# transaction.  Postgres names them by SQLSTATE: a deadlock (40P01), a lock
# wait past the session's lock_timeout (55P03), a serialization failure
# (40001); SQLite says "database is locked".  On 26-Oct-2026 a recascade of
# the main line died on the first of them, against an ingest writer.
_LOCK_CONFLICT_SQLSTATES = frozenset({'40P01', '55P03', '40001'})
BACKED_RETRY_SLEEPS = (1.0, 3.0, 9.0)


def is_lock_conflict(error):
    """``error`` is a lock conflict that another try may get past."""
    cause = getattr(error, '__cause__', None) or error
    code = getattr(cause, 'sqlstate', None) or getattr(cause, 'pgcode', None)
    if code:
        return code in _LOCK_CONFLICT_SQLSTATES
    return 'database is locked' in str(error).lower()


def backup_backed_evals_retrying(seed_keys, sleeps=None, report=None,
                                 **kwargs):
    """backup_backed_evals, tried again after a lock conflict.

    Only outside a transaction: inside one the conflict has already doomed
    the whole of it.  The next try starts from the level that was rolled
    back (the ``frontier`` of the report), plus the original seeds, because
    the levels before it are committed and seeding only the original keys
    would find nothing to change.  Returns the rows changed by every try;
    ``report`` gets the last try's report, the total ``changed`` and the
    number of ``retries``.  The conflict is raised again once ``sleeps``
    (by default BACKED_RETRY_SLEEPS) runs out.
    """
    if sleeps is None:
        sleeps = BACKED_RETRY_SLEEPS
    seeds, changed, retries = list(seed_keys), 0, 0
    for pause in (*sleeps, None):
        attempt = {}
        try:
            changed += backup_backed_evals(seeds, report=attempt, **kwargs)
        except OperationalError as error:
            changed += attempt.get('changed', 0)
            if (pause is None or connection.in_atomic_block
                    or not is_lock_conflict(error)):
                if report is not None:
                    report.update(attempt, changed=changed, retries=retries)
                raise
            retries += 1
            seeds = list(dict.fromkeys([*attempt.get('frontier', ()),
                                        *seeds]))
            time.sleep(pause)
            continue
        if report is not None:
            report.update(attempt, changed=changed, retries=retries)
        return changed


def carry_cut_ascents(keys, report=None):
    """Carry on, outside any transaction, the ascents cut at ``keys``.

    ``keys`` is what carried_cuts collected inside an ingest, whose ascents
    are generation 0, so the carry is generation 1, the same as the sweep's
    (see the block above CARRY_MAX_KEYS).  Returns the rows changed, or None
    when there is nothing to carry or the frontier is too wide and stays with
    the sweep.  A lock conflict that outlasts the retries is raised, with its
    frontier on record (BACKED_GUARD, "aborted").
    """
    keys = list(dict.fromkeys(key for key in keys if key))
    if not keys or len(keys) > CARRY_MAX_KEYS:
        return None
    return backup_backed_evals_retrying(keys, open_only=True, generation=1,
                                        report=report)


# ---------------- a landing reads its neighbours again ----------------
#
# THE CASE (29-Oct-2026).  9d0c0b45, Black to move with 28 replies, closes
# once every reply is proven a White win.  A visitor was requesting its
# replies, several to a click with the multi-select deployed that day, and
# they were proven one by one between 11:30 and 11:33 UTC.  The last two,
# f0e41a59 and fe8a79a1, closed in the same second, 11:33:06, each in the
# transaction of a different ingest process.  At READ COMMITTED a change is
# nobody else's until it commits, so each cascade read the other reply still
# open and neither closed the parent.  It stayed open until 11:34:11, when a
# visitor opened one of its moves and _materialise_child ran the cascade
# again; the sweep of that day compared backed values only.  The 72 hours
# before had four more: the last two replies closed 0.1 to 2.6 s apart, the
# parent 7 minutes to 13 hours late, and three of them closed outside any
# landing, as a visitor's click is.  The backed value meets the same race
# wherever two ingests reach one position (see sweep_stale_backed), and
# waited for the sweep, 10 to 25 minutes.
#
# THE RULE.  Once a landing has committed, the positions its ascents read
# children for are read again: the landed position, its parents, the other
# parents of what it closed and the parents of what its cascade closed on
# the way up, RECHECK_MAX_KEYS at most.  Of two landings that race, the one
# that commits last reads what both wrote, so between them the race closes.
# Read only first, the cascade's check (closable_rows) and the backup's
# (stale_backed_rows); a write only where one of them finds something, and
# only through backup_cascade and backup_backed_evals, so nothing is decided
# here that they would not decide.  A repair leaves a LANDING_RECHECK event;
# nothing found leaves nothing.  Measured on 300 landings of 29-Oct, the two
# checks cost 20 ms at the median and 91 ms at most.
#
# WHAT IT DOES NOT SEE: two ascents that meet higher up (the later levels of
# a backed ascent are not read again), and a landing whose process dies
# between its commit and its recheck.  The sweep looks for both, at the merge
# points of overlapping ingests and on its rotation.
#
# Measured on the same landings: 2.2 keys to read on average, 6 at most (96%
# of positions have a single parent, see idle_repair.REPAIR_PARENTS_MAX).
RECHECK_MAX_KEYS = 16
# A repair gives a row lock up quickly, as the sweep does (its --lock-timeout,
# below PostgreSQL's deadlock_timeout): a deadlock check must never pick the
# ingest that holds the row as its victim.  The tries after
# RECHECK_RETRY_SLEEPS are all a landing's process waits for; what they
# cannot get past stays for the sweep.
RECHECK_LOCK_TIMEOUT_MS = 200
RECHECK_RETRY_SLEEPS = (0.5, 2.0)
RECHECK_EVENT = 'LANDING_RECHECK'


@contextlib.contextmanager
def _brief_lock_waits(milliseconds=RECHECK_LOCK_TIMEOUT_MS):
    """PostgreSQL: in here a row lock is given up after ``milliseconds``.

    Set on the session and put back on the way out: the connection is the
    ingest process's own, and its next landing waits for locks as it always
    did.
    """
    if connection.vendor != 'postgresql':
        yield
        return
    with connection.cursor() as cursor:
        cursor.execute("SELECT current_setting('lock_timeout')")
        previous = cursor.fetchone()[0]
        cursor.execute("SELECT set_config('lock_timeout', %s, false)",
                       ['%dms' % milliseconds])
    try:
        yield
    finally:
        with connection.cursor() as cursor:
            cursor.execute("SELECT set_config('lock_timeout', %s, false)",
                           [previous])


def close_missed(keys, sleeps=RECHECK_RETRY_SLEEPS):
    """Close what is still open among ``keys``, with backup_cascade.

    One transaction, its rows locked first.  Two landings that commit
    together may both read the parent closable; the second to lock it finds
    it closed, so it is closed and announced once.  A lock conflict rolls the
    whole of it back, so it is tried again from the same keys, and raised
    once ``sleeps`` runs out.  Returns the keys it closed.  The recheck of a
    landing and sweep_stale_backed close what closable_rows found with it.
    """
    for pause in (*sleeps, None):
        try:
            with atomic():
                locked = list(Position.objects.select_for_update()
                              .filter(key__in=list(keys), status='UNKNOWN')
                              .order_by('key').values_list('key', flat=True))
                report = {}
                if locked:
                    backup_cascade(locked, report=report)
                changed = set(report.get('changed', ()))
                return [key for key in locked if key in changed]
        except OperationalError as error:
            if (pause is None or connection.in_atomic_block
                    or not is_lock_conflict(error)):
                raise
            time.sleep(pause)


def _recheck_once_committed(landed, keys, climbed, memo=None):
    """Register recheck_after_commit for when this transaction commits.

    On the AtomicDB alias, the one the landing's transaction is on: on any
    other alias the callback would find no transaction to wait for and run
    at once, before the commit it exists to follow.  Outside a transaction
    it runs at once, and everything it reads has committed already.  The
    closure source is read now, while the landing's is still set.  A plain
    function and not a partial: ``robust`` names the callback by its
    ``__qualname__`` when it logs a failure, and a partial has none.
    ``memo`` is the batch's _RecheckMemo, shared by its rechecks.
    """
    keys, climbed = list(keys), list(climbed)
    source = current_closure_source()
    provenance = current_closure_provenance()

    def recheck():
        recheck_after_commit(landed, keys, climbed=climbed, source=source,
                             provenance=provenance, memo=memo)

    transaction.on_commit(recheck, using=current_alias(), robust=True)


def recheck_after_commit(landed, keys, climbed=(), source=None,
                         provenance=None, memo=None):
    """Both rules again on what a landing read, once it has committed.

    Registered by ingest_analysis and by a TB landing (_apply_prepared_tb)
    with ``transaction.on_commit`` (see the block above RECHECK_MAX_KEYS).
    A solver certificate needs none: its cascade runs after its commit
    already.  ``keys`` are read in their order, and the parents of
    ``climbed`` (what the landing's cascade changed on the way up) after
    them.  ``source`` is the landing's (see closure_attribution): a closure
    found here is the one its own cascade would have written had the other
    landing committed first.  Returns ``{'checked', 'closed', 'stale',
    'changed'}``, or None when it failed.  It never raises: the landing it
    follows has committed, and what a failed recheck leaves is the sweep's.
    """
    try:
        with closure_attribution(source, provenance):
            return _recheck(landed, keys, climbed, memo)
    except Exception:       # noqa: BLE001 - the landing stands without it
        logger.exception('AtomicDB recheck after the landing on %s failed',
                         landed)
        return None


class _RecheckMemo:
    """What the rechecks of one drained batch have already read.

    In a batch every landing's recheck reads the parents of the same
    ``climbed`` list (what the batch's one cascade changed) and asks
    closable_rows about them again: 128 times the same reads of the same
    committed rows.  Two answers are kept here, and only these two:

    * the parents of a ``climbed`` prefix, a read of the edges;
    * closable_rows per key.  Its verdict on a key reads only that key's
      row and edges, never the other keys of the call, so a verdict kept
      from one call is the verdict of the next.

    stale_backed_rows is NOT kept: _decide_level judges a row together with
    the other rows of its call (the rows that wait, the loops of a level),
    so its verdict on a key depends on the call it came in.  It is read
    every time, as before.

    The memo holds while the rechecks only read, and stops holding when one
    of them writes: a recheck that finds anything clears it before it
    closes or climbs, and every later recheck reads afresh, exactly as it
    did without the memo.  The writes of other processes between two
    rechecks are what any recheck may miss already (see the block above
    RECHECK_MAX_KEYS); the queue climbs each of them in its own turn.
    """

    __slots__ = ('parents', 'closable')

    def __init__(self):
        self.parents = {}       # climbed prefix -> parent keys, in order
        self.closable = {}      # key -> closable_rows decided it

    def clear(self):
        self.parents.clear()
        self.closable.clear()


def _climbed_parents(climbed, memo):
    prefix = tuple(climbed[:RECHECK_MAX_KEYS])
    if memo is not None and prefix in memo.parents:
        return memo.parents[prefix]
    parents = list(Edge.objects.filter(child_id__in=prefix).order_by(
        'parent_id').values_list('parent_id', flat=True))
    if memo is not None:
        memo.parents[prefix] = parents
    return parents


def _closable_keys(keys, memo):
    if memo is None:
        return set(closable_rows(keys))
    missing = [key for key in keys if key not in memo.closable]
    if missing:
        found = closable_rows(missing)
        for key in missing:
            memo.closable[key] = key in found
    return {key for key in keys if memo.closable[key]}


def _recheck(landed, keys, climbed, memo=None):
    keys = list(dict.fromkeys(key for key in keys if key))
    climbed = list(dict.fromkeys(key for key in climbed if key))
    if climbed and len(keys) < RECHECK_MAX_KEYS:
        keys = list(dict.fromkeys([*keys, *_climbed_parents(climbed, memo)]))
    keys = keys[:RECHECK_MAX_KEYS]
    closing = sorted(_closable_keys(keys, memo))
    stale = sorted(key for key in stale_backed_rows(keys)
                   if key not in closing)
    summary = {'checked': len(keys), 'closed': [], 'stale': stale,
               'changed': 0}
    if not (closing or stale):
        return summary
    if memo is not None:
        # This recheck writes: whatever the batch read before is old now.
        memo.clear()
    with _brief_lock_waits():
        if closing:
            summary['closed'] = close_missed(closing)
        seeds = [*summary['closed'], *stale]
        if seeds:
            # A position closed here is seeded too: its parents read its
            # status now, and only an ascent through it tells them.
            summary['changed'] = backup_backed_evals_retrying(
                seeds, sleeps=RECHECK_RETRY_SLEEPS, generation=1)
    if summary['closed'] or stale:
        DBEvent.objects.create(kind=RECHECK_EVENT,
                               payload={'key': landed, **summary})
    return summary


# ---------------- two climbs that meet higher up ----------------
#
# THE CASE (27-Nov-2026).  0db83faa (after ...Qa7), Black to move, held
# 1294 via ...e6e5 for fourteen hours, while ...e6e5 read 1324 and ...h6g8
# 1316.  Two climbs ran in the same second, in two transactions:
#
# * the inline ingest of the reply after ...e6e5 raised ...e6e5 to 1324 and
#   read 0db83faa again, two plies up.  Its other child ...e6d5 still read
#   1290 there, so 0db83faa stood on 1290 via ...e6d5 exactly as stored, and
#   that climb wrote nothing more;
# * the drainer's climb of a search three plies under ...e6d5 raised ...e6d5
#   to 1330 and read 0db83faa too.  ...e6e5 still read 1294 there (the other
#   transaction had not committed), so it wrote 1294 via ...e6e5.
#
# At READ COMMITTED each one decided from a sibling the other was changing,
# and neither wrote what both changes together decide (1316 via ...h6g8).
# The recheck of a landing reads the landed position and its parents only,
# and the sweep looks for merge points two plies up from each job: this one
# was two plies above one landing and three above the other.
#
# THE RULE.  Once a climb has committed, the rows it decided are read again
# with stale_backed_rows: the rows it rewrote and the rows where it found its
# decision already stored.  Of two climbs that meet at a row, the one that
# commits last has that row on its list: the other one's change made it
# either rewrite the row (from a sibling the other was changing) or find it
# stored (because the other had rewritten it from the old number).  Read
# after its commit, the row shows both changes, and a row still stale climbs
# from there, as the recheck of a landing does.  The rows are read from the
# top of the climb down, CLIMB_RECHECK_MAX_KEYS at most: climbs meet where
# their paths join, above both landings.  What a wider climb leaves unread
# is still the sweep's.
CLIMB_RECHECK_MAX_KEYS = 256


def _meeting_points(climb):
    """The rows a committed climb reads again, from the top down."""
    rows = [*reversed(climb.get('rested_keys') or ()),
            *reversed(climb.get('written_keys') or ())]
    return list(dict.fromkeys(rows))[:CLIMB_RECHECK_MAX_KEYS]


def _recheck_meeting_points_once_committed(landed, climb):
    """Register recheck_meeting_points for when this transaction commits."""
    keys = _meeting_points(climb)
    if not keys:
        return

    def recheck():
        recheck_meeting_points(landed, keys)

    transaction.on_commit(recheck, using=current_alias(), robust=True)


def recheck_meeting_points(landed, keys):
    """The rows of a committed climb that one level of the backup would
    rewrite now, climbed again (see the block above CLIMB_RECHECK_MAX_KEYS).

    Returns ``{'checked', 'stale', 'changed'}``, or None when it failed.  It
    never raises: the climb it follows has committed, and what a failed
    recheck leaves is the sweep's.
    """
    try:
        stale = sorted(stale_backed_rows(keys))
        summary = {'checked': len(keys), 'stale': stale, 'changed': 0}
        if not stale:
            return summary
        with _brief_lock_waits():
            summary['changed'] = backup_backed_evals_retrying(
                stale, sleeps=RECHECK_RETRY_SLEEPS, generation=1)
        DBEvent.objects.create(kind=RECHECK_EVENT, payload={
            'key': landed, 'closed': [], 'meeting': True, **summary})
        return summary
    except Exception:       # noqa: BLE001 - the climb stands without it
        logger.exception('AtomicDB recheck of the climb from %s failed',
                         landed)
        return None


def known_eval_of(status, backed_eval, eval_cp):
    """``best_known_eval`` a partir de las COLUMNAS, sin instancia delante.

    Existe la version por columnas porque el selector acotado lee la base con
    ``values_list`` y no tiene fila que preguntar: materializar un
    ``Position`` por nodo para contestar lo que ya trae en la mano es justo el
    gasto que ese selector viene a quitar.  La regla de precedencia es UNA y
    vive aqui; ``best_known_eval`` la llama con los campos de la instancia.
    """
    exact = _status_eval(status)
    if exact is not None:
        return exact
    if backed_eval is not None:
        return backed_eval
    return eval_cp


def best_known_eval(pos):
    """Mejor conocimiento actual del nodo, en perspectiva blanca.

    Es lo que deben pintar tanto la cabecera de la posicion como la fila de
    la arista que apunta a ella: status probado > backed > eval puntual.
    """
    return known_eval_of(pos.status, pos.backed_eval, pos.eval_cp)


# ---------------- materializacion de la linea ganadora ----------------
#
# Un cierre MATE_PV vive SOLO en el nodo: ``expand`` se salta todo lo que no
# esta UNKNOWN, asi que la cadena del testigo no se materializa nunca y la
# linea ganadora es una cadena de texto, no arbol.  El explorador lo enseña
# tal cual: la cabecera dice "WHITE_WIN via MATE_PV, ≤M6" y la tabla de
# jugadas dice "unexplored" en las 30 filas, la ganadora incluida, porque el
# nodo no tiene ni una arista.  Navegar la jugada ganadora aterriza en una
# posicion que la base ni conoce.
#
# Materializar la cadena arregla eso sin inventar nada: cada posicion del
# camino existe ya como hecho (el testigo fue re-verificado jugada a jugada al
# cerrar), y cada sufijo es un mate igual de probado que el original, un ply
# mas corto.  Se materializa SOLO la arista de la linea — nada de expandir —
# asi que el selector sigue ignorando estos nodos exactamente como hasta ahora.

WON_LINE_MAX_PLIES = 64


def won_line_materialisable(pos):
    """Puede este nodo convertir su linea guardada en arbol?

    La condicion de ``materialise_won_line``, escrita UNA vez porque hay quien
    necesita saberla sin pagarla: el explorador ofrece el salto al final de la
    linea sabiendo que el click va a poder construir lo que le falte
    (§ ``views.explore``), y preguntarselo con una copia de esta regla es como
    un control acaba prometiendo un viaje que no existe.
    """
    return bool(pos.closure == 'MATE_PV'
                and pos.status in ('WHITE_WIN', 'BLACK_WIN')
                and pos.proof != 'DISPUTED'
                and (pos.won_line or '').split())


def materialise_won_line(pos, verify=False):
    """Crea la cadena de la ``won_line`` como arbol de verdad.

    Cada nodo del camino queda cerrado con el mismo status y la misma CLASE DE
    PRUEBA que el original: un ANDOR probo exhaustivamente ese subarbol, asi
    que sus sufijos son ANDOR; un ENGINE es un testigo legal sin certificar y
    sus sufijos heredan esa misma honestidad.  Un DISPUTED no materializa nada.

    ``clock_slack`` se hereda del nodo original.  Es CONSERVADOR por
    construccion: la racha reversible que le queda a un sufijo no puede ser
    mayor que la del arbol entero, asi que el slack real del sufijo es al
    menos este.  Prefiero subestimar el margen a inventarlo.

    ``closed_keys`` lists the nodes this call closed.  A chain node can hang
    from other parents too (transpositions), and the caller has those parents
    re-evaluated: the line is not their only way in.
    """
    line = (pos.won_line or '').split()
    if not won_line_materialisable(pos):
        return {'created_edges': 0, 'closed': 0, 'plies': 0,
                'closed_keys': []}
    tb_line = pos.proof == TB_LINE_VERDICT
    if verify and not (_tb_line_still_wins(pos, line) if tb_line
                       else logic.verify_mate_pv(
                           pos.fen, line, pos.status == 'WHITE_WIN')):
        return {'created_edges': 0, 'closed': 0, 'plies': 0,
                'closed_keys': [], 'rejected': 'witness-does-not-verify'}

    grade = (pos.proof if pos.proof in ('ANDOR', 'ENGINE', TB_LINE_VERDICT)
             else None)
    slack = pos.clock_slack
    chain = _won_line_chain(pos, line)
    if chain is None:
        return _materialise_stepwise(pos, line, tb_line, grade, slack)
    links, rows, created_edges = chain
    closed = 0
    closed_keys = []
    for index, key in links:
        if _close_won_line_link(pos, rows[key], line[index + 1:], tb_line,
                                grade, slack):
            closed += 1
            closed_keys.append(key)
    return {'created_edges': created_edges, 'closed': closed,
            'plies': len(links), 'closed_keys': closed_keys}


def _won_line_chain(pos, line):
    """The chain of ``pos``'s witness, written in a few statements.

    Returns ``(links, rows, created_edges)``: ``links`` the ``(index, key)``
    of every ply walked, ``rows`` one shared ``Position`` per key, so a
    position the line visits twice is one object, as the second
    ``get_or_create`` of the step-by-step walk saw the first one's writes.
    Or None, with nothing written, when the walk cannot be done ahead of
    the rows (a move that raises, or a stored FEN that is not the one the
    walk computed): the caller then walks step by step, as before.

    What it writes is what the step-by-step walk wrote: the walk stops at
    the first move that is not legal, each new node inherits the
    ``campaign_id`` of the node before it in the line (§ ``expand``), and
    each ply gets its edge unless ``(parent, move)`` already has one.
    """
    walk = []
    fen, parent = pos.fen, pos.key
    try:
        for index, uci in enumerate(line[:WON_LINE_MAX_PLIES]):
            if uci not in logic.legal_moves(fen):
                break                   # testigo historico ya no legal
            child_fen = logic.canonical_fen(logic.apply_move(fen, uci))
            child = logic.key_of(child_fen)
            walk.append((index, uci, parent, child_fen, child))
            fen, parent = child_fen, child
    except Exception:
        return None
    if not walk:
        return [], {}, 0
    rows = existing_positions({step[4] for step in walk})
    if any(step[4] in rows and rows[step[4]].fen != step[3] for step in walk):
        return None
    # Misma herencia que en ``expand``: la PV verificada tambien materializa
    # nodos nuevos, y los que nacen bajo una campana son suyos.
    new, campaign = {}, pos.campaign_id
    for _index, _uci, _parent, child_fen, child in walk:
        if child in rows:
            campaign = rows[child].campaign_id
        elif child in new:
            campaign = new[child][1]
        else:
            new[child] = (child_fen, campaign)
    rows.update(create_positions(new))
    pairs = list(dict.fromkeys((parent, uci, child)
                               for _index, uci, parent, _fen, child in walk))
    have = set(Edge.objects.filter(
        parent_id__in={parent for parent, _uci, _child in pairs},
        move_uci__in={uci for _parent, uci, _child in pairs},
    ).values_list('parent_id', 'move_uci'))
    missing, seen = [], set(have)
    for parent, uci, child in pairs:
        if (parent, uci) not in seen:
            seen.add((parent, uci))
            missing.append(Edge(parent_id=parent, move_uci=uci,
                                child_id=child))
    if missing:
        Edge.objects.bulk_create(missing, ignore_conflicts=True)
    return [(index, child) for index, _uci, _parent, _fen, child in walk], \
        rows, len(missing)


def _materialise_stepwise(pos, line, tb_line, grade, slack):
    """The walk one ply at a time: a row, an edge and a closure per ply."""
    created_edges = closed = 0
    closed_keys = []
    node, walked = pos, 0
    for index, uci in enumerate(line[:WON_LINE_MAX_PLIES]):
        if uci not in logic.legal_moves(node.fen):
            break                       # testigo historico ya no legal
        child = get_or_create_position(logic.apply_move(node.fen, uci),
                                       campaign_id=node.campaign_id)
        _edge, made = Edge.objects.get_or_create(
            parent=node, move_uci=uci, defaults={'child': child})
        if made:
            created_edges += 1
        walked += 1
        if _close_won_line_link(pos, child, line[index + 1:], tb_line,
                                grade, slack):
            closed += 1
            closed_keys.append(child.key)
        node = child
    return {'created_edges': created_edges, 'closed': closed, 'plies': walked,
            'closed_keys': closed_keys}


def _close_won_line_link(pos, child, suffix, tb_line, grade, slack):
    """Close one node of ``pos``'s chain; True when this call closed it."""
    closed = False
    if (tb_line and not suffix and child.status == 'UNKNOWN'
            and _close_tb_line_end(child, pos.status)):
        closed = True
    if suffix and child.status == 'UNKNOWN':
        child.status = pos.status
        child.closure = 'MATE_PV'
        child.proof = grade
        child.won_line = ' '.join(suffix)
        child.mate_in = None if tb_line else len(suffix)
        child.best_move = suffix[0]
        child.clock_slack = slack
        # Mismo CAS que el cierre de hijos del ingest: por transposicion
        # este nodo puede estar cerrandose a la vez desde otra PV en otro
        # consumer, y el que pierde no debe pisar ni duplicar eventos.
        claimed = Position.objects.filter(
            key=child.key, status='UNKNOWN',
        ).update(status=child.status, closure=child.closure,
                 proof=child.proof, won_line=child.won_line,
                 mate_in=child.mate_in, best_move=child.best_move,
                 clock_slack=child.clock_slack, updated=timezone.now())
        if claimed:
            _emit_closure_events(child)
            closed = True
    return closed


def _tb_line_still_wins(pos, line):
    """A ``TB_LINE`` witness, checked again: legal, and its end still won."""
    fens = logic.walk_pv(pos.fen, line)
    if not fens or len(fens) < 2:
        return False
    wdl = server_tables_wdl(fens[-1])
    return (wdl is not None and logic.wdl_to_status(
        int(wdl), fens[-1].split()[1] == 'w') == pos.status)


def _close_tb_line_end(end, status):
    """Close the last node of a ``TB_LINE`` from the server's own tables.

    It is the one node of the chain that does not rest on the line: the
    tables settle it on their own, so it closes as ``TB`` (slack 0, a bare
    WDL), and only if they still give the line's verdict.
    """
    wdl = server_tables_wdl(end.fen)
    if wdl is None or logic.wdl_to_status(
            int(wdl), end.fen.split()[1] == 'w') != status:
        return False
    claimed = Position.objects.filter(key=end.key, status='UNKNOWN').update(
        status=status, closure='TB', clock_slack=0, updated=timezone.now())
    if not claimed:
        return False
    end.status, end.closure, end.clock_slack = status, 'TB', 0
    _emit_closure_events(end, dtz=None, dtz_verified=False, clock_slack=0)
    return True


def _child_is_verified(child):
    return (child.closure in ('TERMINAL', 'TB')
            or child.proof == 'ANDOR')


# ---------------- revocacion de cierres ----------------
#
# POR QUE EXISTE.  Hasta aqui un cierre era para siempre: `verify_mates` podia
# marcar `proof='DISPUTED'` sobre un MATE_PV y el nodo seguia con su
# `status=WHITE_WIN` intacto, envenenando por MINIMAX a todos sus ancestros.
# El unico camino que reabria algo era el DISPUTED del ingest online, y solo
# porque alli el hijo todavia estaba UNKNOWN.  Esta es la pieza que faltaba:
# retirar un hecho exacto que perdio su evidencia Y deshacer, hasta punto
# fijo, exactamente lo que se sostenia sobre el.
#
# QUE SE REVOCA Y QUE NO.  Solo se revoca lo DERIVADO.  Un cierre TERMINAL
# (la propia posicion es terminal), un cierre TB (probe re-verificado en el
# servidor) y un MATE_PV con `proof='ANDOR'` (mate forzado demostrado
# exhaustivamente) son hechos INDEPENDIENTES de sus hijos: no los toca esta
# via, y ademas CORTAN la cascada, porque su status no cambia y por tanto el
# backup de sus padres tampoco.  Lo unico que depende de los hijos es el
# cierre MINIMAX, asi que la cascada hacia arriba es exactamente "recorrer
# ancestros MINIMAX y re-derivar su backup".
#
# NO ES MONOTONO AL REVES.  Un ancestro puede sobrevivir a la revocacion de un
# hijo (le queda otra arista ganadora) y caer despues, cuando se revoca un
# segundo hijo.  Por eso la cascada no lleva un `seen` que bloquee revisitas:
# lleva un contador de guarda y se apoya en que revocar es monotono (un nodo
# pasa de cerrado a UNKNOWN como mucho una vez).
REVOKE_GUARD_LIMIT = 100_000
_REVOKED_FIELDS = ['status', 'closure', 'proof', 'won_line', 'mate_in',
                   'clock_slack']


def _closure_is_independent(pos):
    """True si el cierre no se apoya en los hijos (y corta la cascada)."""
    return (pos.closure in ('TERMINAL', 'TB')
            or (pos.closure != 'MINIMAX' and pos.proof == 'ANDOR'))


def _witness_runs_through(pos, child_key):
    """True si el testigo de ``pos`` pasa por ese hijo exacto.

    Un nodo de una cadena materializada cierra por su propio sufijo, no por un
    backup, asi que la regla "solo se revocan los MINIMAX" lo dejaria en pie
    con su testigo ya refutado.  Si la PRIMERA jugada de su ``won_line`` lleva
    al nodo que se acaba de revocar, su linea entera esta refutada tambien y
    tiene que caer con el.
    """
    line = (pos.won_line or '').split()
    if pos.closure != 'MATE_PV' or not line or not child_key:
        return False
    if pos.proof == 'ANDOR':
        # An exhaustive AND/OR search proved THIS node on its own; it does not
        # rest on the child's uncertified witness even though its line runs
        # through it.  ANDOR keeps cutting the cascade, as it always did.
        return False
    return Edge.objects.filter(parent=pos, move_uci=line[0],
                               child_id=child_key).exists()


def _clear_closure(pos, mark_disputed=False):
    """Devuelve el nodo a UNKNOWN sin tocar nada heuristico.

    ``eval_cp``/``backed_eval``/``visits`` son conocimiento heuristico y
    sobreviven: lo que se retira es la PRETENSION de exactitud.

    ``mark_disputed`` conserva el rastro de la refutacion exactamente como ya
    hacia el camino DISPUTED del ingest online: el nodo vuelve a UNKNOWN pero
    guarda ``proof='DISPUTED'`` y el testigo refutado en ``won_line``, para que
    la deuda quede visible en vez de evaporarse.  Los ancestros que caen por
    cascada NO se marcan: su evidencia no fue refutada, simplemente desaparecio.
    """
    pos.status = 'UNKNOWN'
    pos.closure = None
    pos.mate_in = None
    pos.clock_slack = None      # el slack pertenecia al cierre retirado
    if mark_disputed:
        pos.proof = 'DISPUTED'
    else:
        pos.proof = None
        pos.won_line = None
    # Las lapidas las levanta ``_revive_tombstones`` en un solo UPDATE por
    # nivel, para que el contador que devuelve la revocacion sea el numero real
    # de resurrecciones y no se pise con este save.
    pos.save(update_fields=_REVOKED_FIELDS + ['updated'])


def _revive_tombstones(keys):
    """Levanta las lapidas de los nodos reabiertos y de sus hijos directos.

    Un nodo se marca DEAD cuando TODOS sus padres estan cerrados
    (``_still_reachable``).  Reabrir un ancestro vuelve a hacer relevante ese
    subarbol, asi que la lapida deja de ser cierta.  Se levanta un solo nivel:
    los nietos vuelven solos en cuanto el selector visite a sus padres, y una
    resurreccion recursiva del cono entero seria un UPDATE sin cota.

    ``updated`` SE ESCRIBE A MANO, y no es adorno.  Un ``update`` de queryset
    no dispara ``auto_now``, y resucitar es exactamente el momento en que esta
    fila vuelve a existir para el selector: pasa de lapida (fuera del filtro de
    vivas para siempre) a candidata con prioridad 0,0 — que ademas es un numero
    ALTO al lado de las que arrastran regret.  Sin la marca, una pasada
    incremental (§ modo delta) no la veria moverse, y una resucitada que
    quedase fuera de la bola se quedaria en la cola con ese 0,0 provisional.
    Mismo gesto que ya hacen los cierres (``_close_child``) y la siembra de
    eval del padre.
    """
    if not keys:
        return 0
    now = timezone.now()
    revived = Position.objects.filter(
        key__in=list(keys), priority__lte=DEAD / 2).update(priority=0.0,
                                                           updated=now)
    child_keys = list(Edge.objects.filter(parent_id__in=list(keys))
                      .values_list('child_id', flat=True))
    if child_keys:
        revived += Position.objects.filter(
            key__in=child_keys, priority__lte=DEAD / 2).update(priority=0.0,
                                                               updated=now)
    return revived


def revoke_closure(position_key, reason='', requeue=True, mark_disputed=False):
    """Retira un cierre y todo lo que se apoyaba en el. Punto fijo hacia arriba.

    Devuelve ``{'revoked': [keys...], 'requeued': task_id|None,
    'revived': int}``.  ``revoked`` sale en el orden en que la cascada los fue
    abriendo: el nodo semilla primero, luego sus ancestros MINIMAX.

    El reanalisis a presupuesto maximo se encola SOLO para la semilla: es la
    unica que perdio su evidencia propia.  Los ancestros revocados vuelven al
    selector normal y se re-cerraran solos en cuanto la semilla se cierre otra
    vez; encolar 2B para cada uno quemaria el presupuesto del proyecto en
    trabajo que la cascada hara gratis.
    """
    revoked, guard = [], 0
    pending = [(position_key, None)]
    while pending and guard < REVOKE_GUARD_LIMIT:
        guard += 1
        key, via_child = pending.pop(0)
        try:
            pos = Position.objects.select_for_update().get(key=key)
        except Position.DoesNotExist:
            continue
        if pos.status == 'UNKNOWN':
            continue                      # ya abierto: nada que retirar
        if key != position_key:
            if pos.closure == 'MINIMAX':
                edges = list(Edge.objects.filter(parent=pos)
                             .select_related('child'))
                derived = logic.backup_status(
                    pos.fen, pos.expanded, [e.child.status for e in edges])
                if derived == pos.status:
                    continue              # el backup se sostiene sin el hijo
            elif not _witness_runs_through(pos, via_child):
                continue                  # hecho independiente: corta aqui
        elif _closure_is_independent(pos):
            # La semilla se revoca a peticion expresa del llamante (es su
            # evidencia la que fallo), pero un TERMINAL jamas: la posicion es
            # terminal por movegen, no por creencia.
            if pos.closure == 'TERMINAL':
                return {'revoked': [], 'requeued': None, 'revived': 0}
        _clear_closure(pos, mark_disputed=mark_disputed and key == position_key)
        revoked.append(key)
        pending.extend((parent_id, key) for parent_id in
                       Edge.objects.filter(child=pos)
                       .values_list('parent_id', flat=True))

    if not revoked:
        return {'revoked': [], 'requeued': None, 'revived': 0}

    revived = _revive_tombstones(revoked)
    # Punto fijo desde abajo otra vez: lo que TODAVIA se sostiene con la
    # evidencia superviviente vuelve a cerrarse, y los DTM/testigos de los
    # ancestros que sobrevivieron se recalculan sin el hijo retirado.
    backup_cascade(revoked)
    requeued = None
    if requeue:
        seed = Position.objects.get(key=position_key)
        if seed.status == 'UNKNOWN':
            requeued = _queue_disputed_reanalysis(seed).id
    DBEvent.objects.create(kind='CLOSURE_REVOKED', payload={
        'key': position_key, 'reason': reason or 'evidence-withdrawn',
        'chain': revoked[:64], 'revoked': len(revoked),
        'revived': revived, 'requeued': requeued,
        'truncated': len(revoked) > 64})
    if guard >= REVOKE_GUARD_LIMIT:
        DBEvent.objects.create(kind='REVOKE_GUARD', payload={
            'key': position_key, 'iterations': guard,
            'remaining': len(pending)})
    return {'revoked': revoked, 'requeued': requeued, 'revived': revived}


def _minimax_proof(pos, edges, status):
    """Inherit the weakest assurance needed by this exact backup shape."""
    if not edges or status == 'UNKNOWN':
        return None
    stm_white = pos.fen.split()[1] == 'w'
    mover_win = 'WHITE_WIN' if stm_white else 'BLACK_WIN'
    if status == mover_win:
        witnesses = [e.child for e in edges if e.child.status == status]
        return ('ANDOR' if any(_child_is_verified(c) for c in witnesses)
                else 'ENGINE')
    # Losses and draws require complete coverage, so every child matters.
    return ('ANDOR' if all(_child_is_verified(e.child) for e in edges)
            else 'ENGINE')


# ---------------- atribucion de cierres ----------------
#
# LA PREGUNTA QUE NO SE PODIA RESPONDER.  "De los cierres de las ultimas 24
# horas, cuantos los produjo el explorador automatico y cuantos una persona
# pidiendo una jugada a mano?"  Hasta aqui no habia forma: un ``NODE_CLOSED``
# guardaba la posicion, el status y la clase de cierre, y nada mas.  La
# procedencia no es derivable a posteriori — un cierre MINIMAX en la cascada
# puede venir de una tarea AUTO, de un completado FILL, del click de un
# visitante o de un certificado SOLVE, y las cuatro escriben exactamente las
# mismas filas — asi que se REGISTRA en el momento, o se pierde.
#
# POR QUE UN CONTEXTVAR Y NO UN PARAMETRO.  El cierre no ocurre donde se sabe
# la procedencia.  ``apply_job`` conoce el ``source`` de su ``AnalysisTask``;
# el cierre lo emite ``backup_cascade`` cinco llamadas mas abajo, a veces
# sobre un ANCESTRO que nada tiene que ver con la posicion analizada, y por un
# camino (``ingest_analysis`` -> ``materialise_won_line`` -> cascada) que ya
# tiene tres puntos de emision.  Pasar el dato a mano seria tocar seis firmas
# y confiar en que ningun sitio nuevo se olvide; un contextvar lo lleva solo,
# es por hilo (cada worker de gunicorn tiene el suyo) y su valor por defecto
# es la respuesta honesta cuando nadie lo puso: NONE, "esto no salio de una
# tarea".
#
# LO QUE NO ES.  No es una fuente de verdad ni toca el cierre: es una etiqueta
# en el evento.  Un cierre mal atribuido sigue siendo un cierre correcto.
CLOSURE_SOURCE_NONE = 'NONE'
CLOSURE_SOURCE_SOLVE = 'SOLVE'
# El orden en el que se pintan y se cuentan: las tres colas de analisis en el
# mismo orden en que se sirven, luego los certificados, luego lo que no salio
# de ninguna tarea (comandos de mantenimiento, siembra).
CLOSURE_SOURCES = ('USER', 'FILL', 'AUTO', CLOSURE_SOURCE_SOLVE,
                   CLOSURE_SOURCE_NONE)

_closure_source = contextvars.ContextVar('atomicdb_closure_source',
                                         default=CLOSURE_SOURCE_NONE)
# WHO, beside WHICH QUEUE.  The source says which queue a closure came from;
# the provenance says which task, which account and which engine build
# produced it, so that a bad build or a hostile account can be traced to
# exactly what it closed (``ClosureProvenance``).  It rides the same
# contextvar route, for the same reason: the closure happens five calls
# below the place that knows.
_closure_provenance = contextvars.ContextVar('atomicdb_closure_provenance',
                                             default=None)


def _clean_provenance(provenance):
    if not provenance:
        return None
    task = provenance.get('task')
    try:
        task = None if task in (None, '') else int(task)
    except (TypeError, ValueError):
        task = None
    return {'task': task,
            'account': str(provenance.get('account') or '')[:64],
            'engine_sha': str(provenance.get('engine_sha') or '')[:64]}


@contextlib.contextmanager
def closure_attribution(source, provenance=None):
    """Marca a quien se le apuntan los cierres que ocurran aqui dentro.

    Se restaura siempre, incluso si la aplicacion revienta: un token de
    contextvar no es un global que haya que acordarse de limpiar.

    ``provenance`` is ``{'task', 'account', 'engine_sha'}`` of the analysis
    whose result is being applied, or None when no task produced it.
    """
    label = str(source or CLOSURE_SOURCE_NONE).upper()
    if label not in CLOSURE_SOURCES:
        label = CLOSURE_SOURCE_NONE
    token = _closure_source.set(label)
    provenance_token = _closure_provenance.set(_clean_provenance(provenance))
    try:
        yield label
    finally:
        _closure_provenance.reset(provenance_token)
        _closure_source.reset(token)


def current_closure_source():
    return _closure_source.get()


def current_closure_provenance():
    return _closure_provenance.get()


# ---------------- the trust gate ----------------
#
# Registration is open and any account can run a worker.  A line that ends
# in mate is checked move by move, and the server then tries to prove the
# mate exhaustively; that proof has a few seconds online and usually runs
# out (``INCONCLUSIVE``), and until now the line closed the position anyway
# on the engine's word.  A single submission with the cooperative line
# 1.Nf3 a6 2.Ng5 a5 3.Nxf7 closed the start position that way.
#
# Now an unproven line closes only when the account that delivered it is
# trusted (``TrustedAccount``, managed with ``manage.py atomicdb_trust``).
# Any other account's line is stored as a ``PendingClaim`` and changes
# nothing in the tree.  Proven closures are untouched: terminal positions,
# an exhaustive AND/OR proof, minimax over closed children, tablebases and
# replayed certificates close for everybody, as before.
#
# ``ATOMICDB_CLOSURE_TRUST_GATE = False`` in settings turns the gate off
# (every account trusted, the behaviour before it), as an emergency valve
# that needs a restart and no deploy.

def trust_gate_enabled():
    return bool(getattr(settings, 'ATOMICDB_CLOSURE_TRUST_GATE', True))


def account_trusted(username):
    """May this account close positions with lines the server did not prove?"""
    if not trust_gate_enabled():
        return True
    if not username:
        return False
    return TrustedAccount.objects.filter(username=username).exists()


def _record_pending_claim(position_key, parent_key, winner_white, pv_rest,
                          tb_line=False):
    """Keep an unproven line from an untrusted account, without using it.

    One open claim per position, account and line: the same search
    delivered twice is one claim.
    """
    provenance = current_closure_provenance() or {}
    account = provenance.get('account') or ''
    line = ' '.join(pv_rest)
    if PendingClaim.objects.filter(position_key=position_key,
                                   resolved__isnull=True, account=account,
                                   pv=line).exists():
        return None
    return PendingClaim.objects.create(
        position_key=position_key, parent_key=parent_key,
        task_id=provenance.get('task'), account=account,
        engine_sha=provenance.get('engine_sha') or '',
        kind=(PendingClaim.Kind.TB if tb_line else PendingClaim.Kind.MATE),
        winner='WHITE' if winner_white else 'BLACK', pv=line)


def _refute_pending_claims(position_key, pv_rest):
    """An exhaustive search found no mate on exactly this line."""
    return PendingClaim.objects.filter(
        position_key=position_key, resolved__isnull=True,
        pv=' '.join(pv_rest),
    ).update(resolved=timezone.now(),
             resolution=PendingClaim.Resolution.REFUTED)


def _resolve_pending_claims(pos):
    """The position closed: its open claims were right or wrong."""
    winner = {'WHITE_WIN': 'WHITE', 'BLACK_WIN': 'BLACK'}.get(pos.status)
    return PendingClaim.objects.filter(
        position_key=pos.key, resolved__isnull=True,
    ).update(resolved=timezone.now(), resolution=Case(
        When(winner=winner, then=Value(PendingClaim.Resolution.CONFIRMED)),
        default=Value(PendingClaim.Resolution.CONTRADICTED)))


def _record_provenance(pos):
    """Who closed ``pos``: one row per position, the latest closure wins."""
    provenance = current_closure_provenance() or {}
    row = ClosureProvenance(
        key=pos.key, closed_at=timezone.now(), status=pos.status or '',
        closure=pos.closure or '', proof=pos.proof or '',
        source=_closure_source.get(), task_id=provenance.get('task'),
        account=provenance.get('account') or '',
        engine_sha=provenance.get('engine_sha') or '')
    ClosureProvenance.objects.bulk_create(
        [row], update_conflicts=True, unique_fields=['key'],
        update_fields=['closed_at', 'status', 'closure', 'proof', 'source',
                       'task_id', 'account', 'engine_sha'])


def absorb_tasks(queryset):
    """El UNICO idioma de absorcion: PENDING que ya no compra nada, cerrada.

    Absorber es ``COMPLETED`` sin nodos y sin maquina: el trabajo se hizo,
    pero no lo hizo esta fila y no puede cobrarlo — los agregados por maquina
    filtran ``machine__in`` (§ contributors), asi que una fila sin maquina cae
    fuera de la contabilidad sola.  ``LEASED`` nunca entra: esa esta corriendo
    y cerrara sola, con sus nodos y su maquina.

    El filtro de estado vive AQUI y no en cada llamada, que es lo que hace de
    esto un idioma y no tres copias: quien absorbe solo dice QUE filas, y el
    como es siempre el mismo (§ ``ingest_queue._absorb_shadowed``,
    § ``_emit_closure_events``, § management/absorb_shadowed_tasks).
    """
    return (queryset.filter(state=AnalysisTask.TState.PENDING)
            .update(state=AnalysisTask.TState.COMPLETED,
                    completed=timezone.now(), nodes_searched=0))


def is_absorbed(task):
    """COMPLETED without a search: absorbed, not delivered (§ ``absorb_tasks``).

    The machine is what tells the two apart.  A row a worker delivered always
    carries the machine that ran it; an absorbed row never had a lease to get
    one from.
    """
    return (task.state == AnalysisTask.TState.COMPLETED
            and not task.nodes_searched and not task.machine)


def _emit_closure_events(pos, **extra):
    """El UNICO emisor de ``NODE_CLOSED``.

    ``extra`` son los campos que este camino de cierre sabe y los demas no
    (el DTZ de un TB, los nodos del certificado de un SOLVE).  Antes cada
    camino especial creaba SU evento y ademas llamaba aqui, asi que un cierre
    por certificado contaba DOS veces en el "cierres en 24h" de la portada y
    un cierre TB no cerraba la campana que colgaba de el.  Una sola puerta
    arregla las dos cosas.

    Y cerrar una posicion cierra sus PREGUNTAS.  Una PENDING sobre algo ya
    resuelto es un zombi perfecto: el selector salta lo que no esta en
    'UNKNOWN' (§ views.choose_pending), asi que no la sirve nadie nunca, y la
    absorcion por analisis (§ ingest_queue._absorb_shadowed) solo dispara
    cuando un analisis ATERRIZA en esa misma posicion — que es justo lo que ya
    no puede pasar.  30-jul en produccion: 318 peticiones USER PENDING, 126 de
    mas de 72h, y las mas viejas del dueno sobre posiciones con
    ``eval_cp=-9999`` y ``nodes_invested=0``, cerradas por propagacion sin que
    ningun motor las mirara.  Aqui pasan por las cinco puertas de cierre
    (terminal, MATE_PV, MINIMAX, certificado y TB) porque las cinco pasan por
    esta.
    """
    DBEvent.objects.create(kind='NODE_CLOSED', payload={
        'key': pos.key, 'status': pos.status, 'closure': pos.closure,
        'source': _closure_source.get(), **extra})
    _record_provenance(pos)
    _resolve_pending_claims(pos)
    absorb_tasks(AnalysisTask.objects.filter(position_id=pos.key))
    for camp in Campaign.objects.filter(root=pos,
                                        state=Campaign.CState.ACTIVE):
        DBEvent.objects.create(kind='CAMPAIGN_CLOSED', payload={
            'campaign': camp.name, 'status': pos.status})
        camp.apply_state(Campaign.CState.DONE)


DEAD = -1e9   # lapida: rama muerta, fuera de la cola para siempre
REGRET_WEIGHT = 3.0      # unidades de prioridad por cada 100cp de regret
DISCONNECTED_REGRET = 5  # posiciones sin camino a la raiz (cajetin FEN)
# Peso de una campana ACTIVA en la prioridad del selector.  La escala esta
# elegida contra el resto de la formula, no al azar: el termino de cercania al
# cierre vale como mucho 15, el salto de "mate visto" 50 y el regret resta
# hasta 90.  Cuarenta unidades por ``log1p(votos)`` ponen una campana muy
# votada por delante de la exploracion normal SIN llegar a tapar un mate a la
# vista, y el logaritmo hace que el voto veinte pese bastante menos que el
# segundo — un brigadeo de cookies mueve el orden, no lo compra.
CAMPAIGN_BONUS = 40.0
# Los tres sumandos y los dos restandos de la formula, con nombre.  Estaban
# escritos como literales dentro del bucle y ahi se quedaron mientras el bucle
# fue uno; con dos motores (v1 y el acotado) y un horizonte de poda que
# necesita el TECHO de lo que la formula puede sumar, un numero suelto en tres
# sitios es una divergencia esperando su turno.  Mismos valores, un solo sitio.
EVAL_PROXIMITY_CAP = 1500   # centipeones: tope del termino de cercania (15 u.)
MATE_BAND_BONUS = 50.0      # el motor ya vio mate: rematar
UNEXPANDED_BONUS = 2.0      # un nodo sin abrir cuesta poco y ensena mucho
VISIT_WEIGHT = 1.5          # frescura: cada visita ya pagada resta
REGRET_CAP = 3000           # centipeones: saturacion del regret (30 unidades)
# Precio del nodo CONECTADO pero fuera de la bola explorada.  Es la saturacion
# del regret, no un numero nuevo: el Dijkstra completo le habria dado como
# mucho esto, y quedarse fuera del horizonte significa exactamente "su camino
# desde la raiz cuesta al menos lo que ya no compensa medir".  Se llama aparte
# de ``DISCONNECTED_REGRET`` porque son la MISMA pregunta con respuestas
# opuestas: lejos (30) castiga, suelto (5) perdona.
FAR_REGRET = REGRET_CAP / 100.0


def _active_campaign_votes():
    """{id de campana: votos} de las ACTIVE, en UNA consulta por pasada.

    Se precarga entero a proposito: la alternativa es una consulta por
    posicion dentro de un bucle que recorre la base al completo.
    """
    return dict(Campaign.objects
                .filter(state=Campaign.CState.ACTIVE)
                .values_list('id', 'votes'))


def _campaign_bonus(campaign_id, campaign_votes):
    """El sumando de campana, o cero.

    Solo puntua una campana ACTIVE: una propuesta sin activar, o una en pausa,
    no aparece en el diccionario.  Es exactamente la linea entre "la comunidad
    pide" y "el propietario concede".
    """
    if campaign_id is None:
        return 0.0
    votes = campaign_votes.get(campaign_id)
    if votes is None:
        return 0.0
    return CAMPAIGN_BONUS * math.log1p(max(0, votes))


def _runits(regret):
    """Regret en UNIDADES de prioridad, con sus dos topes.

    ``inf`` no es "infinitamente malo": es "no cuelga de la raiz", y eso es el
    cajetin FEN que alguien pego a mano, que merece mirada aunque no este en
    el arbol.  El otro tope, la saturacion, dice que a partir de 30 unidades
    dar mas detalle no ordena nada mejor.
    """
    if regret == float('inf'):
        return DISCONNECTED_REGRET
    return min(regret, REGRET_CAP) / 100.0


def priority_of(known, expanded, visits, campaign_id, runits, campaign_votes):
    """LA formula del selector, en un solo sitio (§ ``refresh_priorities``).

    Los dos motores — la foto global y el acotado — tienen que dar el MISMO
    numero para el mismo nodo, y esa igualdad es la unica prueba que autoriza
    a conmutar.  Compartir la funcion la hace cierta por construccion en vez
    de por vigilancia.
    """
    e = abs(known) if known is not None else 0
    return (min(e, EVAL_PROXIMITY_CAP) / 100.0      # cercania al cierre
            + (MATE_BAND_BONUS if e >= MATE_BAND else 0.0)
            + (0.0 if expanded else UNEXPANDED_BONUS)
            - REGRET_WEIGHT * runits                # relevancia hacia la raiz
            - VISIT_WEIGHT * visits                 # frescura
            # El bono va DESPUES de todo lo demas: es un sumando, no puede
            # reescribir ninguna decision anterior, solo desempatar a favor de
            # la linea que la comunidad voto.
            + _campaign_bonus(campaign_id, campaign_votes))


def _priority_ceiling(campaign_votes):
    """Techo de TODO lo que la formula puede sumarle a un nodo cualquiera.

    Es la mitad de arriba del horizonte de poda: si ni sumando el maximo
    imaginable — cercania al tope, mate visto, sin expandir y la campana mas
    votada que haya — un nodo alcanza el corte del top-N, tampoco lo alcanzan
    sus descendientes, cuyo regret solo puede ser mayor.  Los restandos no
    entran: ``visits`` es >= 0 y solo puede bajar el numero.
    """
    best_votes = max(campaign_votes.values(), default=0)
    return (EVAL_PROXIMITY_CAP / 100.0 + MATE_BAND_BONUS + UNEXPANDED_BONUS
            + CAMPAIGN_BONUS * math.log1p(max(0, best_votes)))


class _TopK:
    """Los K mejores por prioridad, con memoria acotada a K.

    Dos usos y los dos son el mismo problema.  El horizonte de poda necesita
    saber cual es la prioridad del N-esimo mejor VISTO HASTA AHORA, y el modo
    sombra necesita devolver una cima sin escribirla.  Guardar todo y ordenar
    al final habria sido reintroducir exactamente el diccionario de millones
    de filas que este trabajo viene a quitar.

    El corte (``cut``) solo puede SUBIR segun entran candidatos, y eso es lo
    que hace que podar con el sea seguro: un corte bajo poda de menos — se
    explora de mas y se tarda mas — mientras que uno alto tiraria nodos que
    merecian estar.  Se peca por el lado que solo cuesta tiempo.
    """

    def __init__(self, k):
        self._k = max(0, int(k))
        self._heap = []

    def offer(self, key, priority):
        if self._k == 0:
            return
        if len(self._heap) < self._k:
            heapq.heappush(self._heap, (priority, key))
        elif priority > self._heap[0][0]:
            heapq.heapreplace(self._heap, (priority, key))

    @property
    def cut(self):
        """Prioridad del K-esimo mejor, o ``-inf`` mientras no haya K."""
        if len(self._heap) < self._k or not self._heap:
            return float('-inf')
        return self._heap[0][0]

    def as_dict(self):
        return {key: priority for priority, key in self._heap}


SELECTOR_HORIZON_FLOOR = 1_000


def selector_horizon_width():
    """Cuantos candidatos sostienen el corte del horizonte.

    Es la anchura de lo que alguien consume de verdad: ``next_tasks`` mira el
    top ``4*n`` y quien lo llama pide ``TASK_REFILL_COUNT`` por arriendo.  El
    suelo de mil manda mientras ese lote sea pequeno, y esta escrito como un
    maximo para que subir el lote suba el horizonte solo, sin que nadie tenga
    que acordarse.

    ``TASK_REFILL_COUNT`` se importa AQUI DENTRO y no arriba porque ``views``
    importa este modulo: el ciclo se evita retrasando la lectura hasta que hay
    alguien preguntando.
    """
    from .views import TASK_REFILL_COUNT
    return max(4 * TASK_REFILL_COUNT, SELECTOR_HORIZON_FLOOR)


BOUNDED_BATCH = 500   # claves por lote de expansion: un IN que toda base traga


def _regret_from_root():
    """Descenso por variante principal (estilo chessdb.cn): regret(pos) =
    suma, a lo largo del mejor camino desde la raiz, de cuanto peor es cada
    jugada respecto a la mejor alternativa del minimax en ese punto. Bajo la
    linea principal ~0; bajo un opening refutado, todo el subarbol carga con
    la diferencia. Dijkstra sobre el DAG (gaps >= 0, transposiciones toman
    la mejor ruta). Hijos sin eval heredan el regret del padre (optimismo)."""
    import heapq

    val, white_stm = {}, {}
    # El mapa de valores usa el MEJOR CONOCIMIENTO, no la eval cruda:
    # status probado > respaldado > eval propia, igual que
    # ``best_known_eval``.
    #
    # POR QUE IMPORTA (fuga del 28-jul).  Un nodo con dos padres se
    # alcanza por el camino MENOS informado: si uno de esos padres nunca
    # se analizo directamente tiene ``eval_cp`` None aunque la cascada ya
    # le haya subido un ``backed_eval`` decidido.  Con la eval cruda ese
    # padre no aporta gap ninguno, sus hijos heredan regret bajo, y como
    # el Dijkstra toma el MINIMO sobre caminos, un subarbol ya refutado
    # entra por la puerta de atras.  Eso tuvo al selector ocho horas
    # taladrando posiciones bajo una jugada que pierde en dos.
    settled = set()
    for key, fen, eval_cp, backed_eval, status in \
            Position.objects.values_list(
                'key', 'fen', 'eval_cp', 'backed_eval', 'status'):
        val[key] = known_eval_of(status, backed_eval, eval_cp)
        white_stm[key] = fen.split()[1] == 'w'
        if status != 'UNKNOWN':
            settled.add(key)
    children = {}
    for pid, cid in Edge.objects.values_list('parent_id', 'child_id'):
        children.setdefault(pid, []).append(cid)

    INF = float('inf')
    regret = dict.fromkeys(val, INF)
    root = root_key()
    if root in regret:
        regret[root] = 0.0
    heap = [(0.0, root)]
    while heap:
        r, k = heapq.heappop(heap)
        if r > regret.get(k, INF):
            continue
        if k in settled:
            # UN NODO CERRADO NO RELAJA HACIA ABAJO (fuga #2, 28-jul).
            #
            # Un cierre conserva su valor de verdad, asi que en la raiz un
            # WHITE_WIN ES el mejor hijo: su propio gap es cero, y con la
            # relajacion normal ese cero lo heredaban todos sus descendientes.
            # El resultado era una autopista de regret cero hacia el interior
            # de un subarbol ya resuelto — y desde la materializacion de las
            # ``won_line`` hay CADENAS enteras de nodos cerrados, asi que la
            # autopista pasaba a ser sistematica en vez de anecdotica.
            #
            # Un nodo cerrado no necesita mas trabajo debajo: lo que haya bajo
            # el solo merece atencion si algun camino ABIERTO llega tambien
            # (una transposicion), y ese camino se relaja por su cuenta.  Si
            # no lo hay, el nodo es inalcanzable de forma util y
            # ``_still_reachable`` ya lo entierra.
            #
            # Ojo a lo que NO cambia: el cerrado sigue contando como HIJO al
            # calcular el gap de sus hermanos, que es justo lo que hace que
            # una alternativa perdedora cargue con su distancia al mate.
            continue
        stm = white_stm.get(k)
        if stm is None:
            # RECIEN NACIDA entre las dos fotos: esta en la adyacencia (una
            # arista ya la nombra) pero no en el snapshot de posiciones, asi
            # que no se sabe ni quien mueve.  Saltarla es la misma regla
            # estructural del motor acotado: la siguiente pasada la ve
            # entera.  Era el KeyError que el servicio absorbia unas veces
            # por hora y que mataba la sombra en crudo (4-ago).
            continue
        kids = children.get(k, ())
        if not kids:
            continue
        known = [val[c] for c in kids if val.get(c) is not None]
        best = (max(known) if stm else min(known)) if known else None
        for c in kids:
            v = val.get(c)
            gap = 0.0
            if v is not None and best is not None:
                gap = (best - v) if stm else (v - best)
            nr = r + gap
            if nr < regret.get(c, INF):
                regret[c] = nr
                heapq.heappush(heap, (nr, c))
    return regret


class _BoundedNode:
    """La foto que el Dijkstra acotado necesita de un nodo, sin ORM detras.

    Un ``Position`` completo trae ``last_analysis`` (un JSON por fila), la FEN,
    la ``won_line`` y veinte columnas mas que aqui no pinta ninguna.  A
    millones de nodos eso es la diferencia entre una bola que cabe y una
    pasada que se come la maquina.
    """

    __slots__ = ('value', 'white_stm', 'settled', 'expanded', 'visits',
                 'campaign_id', 'priority')

    def __init__(self, fen, eval_cp, backed_eval, status, expanded, visits,
                 campaign_id, priority):
        self.value = known_eval_of(status, backed_eval, eval_cp)
        self.white_stm = fen.split()[1] == 'w'
        self.settled = status != 'UNKNOWN'
        self.expanded = expanded
        self.visits = visits
        self.campaign_id = campaign_id
        self.priority = priority


def _offer_real_parent(parents, child, nr, parent, move, edge_id, tie_cp):
    """Remember ``(parent, move)`` as a way into ``child`` at regret ``nr``.

    Keeps every candidate within ``tie_cp`` of the best one seen so far, not
    just the best: the tie is broken after the pass (§ atomicdb.real_parent),
    where the stored pointer and the proof numbers are at hand.  In-degree is
    small, so the list is too.
    """
    cands = parents.get(child)
    if cands is None:
        parents[child] = [(nr, parent, move, edge_id)]
        return
    cands.append((nr, parent, move, edge_id))
    floor = min(c[0] for c in cands)
    if len(cands) > 1:
        cands[:] = [c for c in cands if c[0] <= floor + tie_cp]


def _regret_from_root_bounded(campaign_votes=None, top_n=None,
                              batch_size=BOUNDED_BATCH, parents=None,
                              max_settled=None, tie_cp=0.0):
    """El mismo regret que ``_regret_from_root``, sin la foto del grafo.

    MISMA SEMANTICA, OTRA MEMORIA.  Los gaps se calculan igual, los nodos
    cerrados siguen sin relajar hacia abajo y las transposiciones siguen
    tomando la mejor ruta.  Lo que cambia es de donde salen los datos: en vez
    de dos diccionarios con la base entera dentro, la adyacencia y los valores
    se leen POR LOTES al expandir la frontera, y el cache local solo guarda la
    BOLA explorada y su borde.  Devuelve ``{clave: regret}`` de los nodos
    FINALIZADOS — quien no este es que quedo fuera de la bola, y quien pregunta
    (``refresh_priorities_v2``) sabe ponerle precio a eso.

    EL HORIZONTE.  Dijkstra saca del heap en orden no decreciente de regret,
    asi que en cuanto el mejor caso imaginable de lo que queda por sacar
    — todo lo que la formula puede sumar, menos lo que ya resta este regret —
    no alcanza al corte del top-N, no queda nada por descubrir que importe: lo
    de mas abajo solo puede tener MAS regret.  Ahi se para.  No es una
    aproximacion sobre la cima; es la observacion de que nadie consume las
    prioridades del fondo de la tabla.

    Y LO QUE ESO NO GARANTIZA, porque la memoria acotada depende de ello: la
    bola es pequena cuando el corte es ALTO.  Si el N-esimo mejor puntua bajo
    — pocos candidatos, o un arbol sin nada urgente — el horizonte no llega a
    morder y esto recorre lo que haga falta.  No es un fallo, es el mismo
    trabajo que hacia la version global y por el mismo motivo; lo que ya no
    hace es cargar el grafo entero ANTES de saber si le hace falta.  Cuanto
    mide la bola de verdad lo dice ``selector_shadow`` sobre la base viva, que
    es justo para lo que esta.

    LA CARRERA MUERE AQUI, Y NO POR UN ``try``.  El ``KeyError`` de la version
    global salia de mezclar dos fotos tomadas en momentos distintos: una clave
    que la adyacencia conocia y el mapa de valores no.  Con lecturas por lotes
    no hay dos fotos que casar — una clave que no vuelve del lote es un nodo
    recien nacido o una fila que aun no se ve, se salta, y la pasada siguiente
    la encuentra.  Saltarla cuesta un minuto de prioridad vieja; el
    ``KeyError`` costaba la pasada entera.

    THE REAL PARENT (MoKy, 24-Nov-2026; § atomicdb.real_parent).  With a
    ``parents`` dict, the relaxation also remembers WHICH edge gave each node
    its regret: ``parents[key]`` is the list of ``(regret, parent, move,
    edge_id)`` within ``tie_cp`` of the best way in.  The edge query then
    reads ``move_uci`` and ``id`` too; nothing else changes and the returned
    regrets are the same numbers.  ``max_settled`` stops the pass once that
    many nodes are final, for callers that only want the pointers and must
    not pay a ball the horizon fails to bound.  Both default off.
    """
    if campaign_votes is None:
        campaign_votes = _active_campaign_votes()
    if top_n is None:
        top_n = selector_horizon_width()
    ceiling = _priority_ceiling(campaign_votes)
    candidates = _TopK(top_n)

    INF = float('inf')
    node = {}        # clave -> _BoundedNode (la bola y su borde, nada mas)
    regret = {}      # mejor regret conocido (incluye frontera sin sacar)
    done = {}        # regret FINAL de lo que ya salio del heap

    root = root_key()
    regret[root] = 0.0
    heap = [(0.0, root)]
    while heap:
        batch = []
        while heap and len(batch) < batch_size:
            r, key = heapq.heappop(heap)
            if key in done or r > regret.get(key, INF):
                continue          # entrada rancia: ya salio por mejor camino
            batch.append((r, key))
        if not batch:
            continue              # el heap solo tenia rancias

        # EL CORTE, ANTES DE PAGAR NINGUNA CONSULTA.  El primero del lote es
        # el de menor regret; si ni el llega, ninguno de los que vienen detras
        # va a llegar tampoco.
        if (ceiling - REGRET_WEIGHT * min(batch[0][0], REGRET_CAP) / 100.0
                < candidates.cut):
            break

        keys = [key for _, key in batch]
        _load_bounded_nodes(node, keys)
        for r, key in batch:
            done[key] = r
            row = node.get(key)
            if row is None:
                continue          # fila que no esta: se salta, nunca KeyError
            # Solo los nodos que la cola puede servir sostienen el corte: un
            # cerrado o una lapida con prioridad alta lo subiria sin ser nunca
            # candidato a nada, y con el corte inflado se podaria de mas.
            if not row.settled and row.priority > DEAD / 2:
                candidates.offer(key, priority_of(
                    row.value, row.expanded, row.visits, row.campaign_id,
                    _runits(r), campaign_votes))

        # Un nodo CERRADO no relaja hacia abajo (misma regla que la version
        # global, y por la misma razon), asi que su adyacencia ni se pide.
        expanding = [key for _, key in batch
                     if key in node and not node[key].settled]
        adjacency = {}
        edge_meta = {}
        if expanding and parents is None:
            for parent, child in Edge.objects.filter(
                    parent_id__in=expanding).values_list('parent_id',
                                                         'child_id'):
                adjacency.setdefault(parent, []).append(child)
        elif expanding:
            for parent, child, move, edge_id in Edge.objects.filter(
                    parent_id__in=expanding).values_list(
                        'parent_id', 'child_id', 'move_uci', 'id'):
                adjacency.setdefault(parent, []).append(child)
                # Two moves into the same child (an explosion can do that):
                # the oldest edge speaks for the pair.
                held = edge_meta.get((parent, child))
                if held is None or edge_id < held[1]:
                    edge_meta[(parent, child)] = (move, edge_id)
        _load_bounded_nodes(node, {child for kids in adjacency.values()
                                   for child in kids})

        for r, key in batch:
            row = node.get(key)
            if row is None or row.settled:
                continue
            kids = adjacency.get(key, ())
            if not kids:
                continue
            seen = [node[c].value for c in kids
                    if c in node and node[c].value is not None]
            best = ((max(seen) if row.white_stm else min(seen))
                    if seen else None)
            for child in kids:
                target = node.get(child)
                if target is None or child in done:
                    continue
                gap = 0.0
                if target.value is not None and best is not None:
                    gap = ((best - target.value) if row.white_stm
                           else (target.value - best))
                nr = r + gap
                if parents is not None:
                    move, edge_id = edge_meta[(key, child)]
                    _offer_real_parent(parents, child, nr, key, move,
                                       edge_id, tie_cp)
                if nr < regret.get(child, INF):
                    regret[child] = nr
                    heapq.heappush(heap, (nr, child))
        if max_settled is not None and len(done) >= max_settled:
            break
    return done


def _load_bounded_nodes(node, keys):
    """Rellena el cache local con las claves que aun no estan, por lotes."""
    missing = sorted({key for key in keys if key not in node})
    for start in range(0, len(missing), BOUNDED_BATCH):
        chunk = missing[start:start + BOUNDED_BATCH]
        for row in Position.objects.filter(key__in=chunk).values_list(
                'key', 'fen', 'eval_cp', 'backed_eval', 'status', 'expanded',
                'visits', 'campaign_id', 'priority'):
            node[row[0]] = _BoundedNode(*row[1:])


def refresh_priorities_v1(force=False, top_k=None):
    """§4.1 — recalculo global (llamado por el selector). Prioridad =
    cercania al cierre local - regret acumulado desde la raiz - visitas
    + el bono de la campana ACTIVA a la que pertenezca la posicion.
    Respeta las lapidas (las ramas muertas no resucitan).

    EL BONO DE CAMPANA Y SUS TRES LIMITES.  Es un sumando y nada mas: se anade
    al final, sobre la prioridad ya calculada, y por eso no puede reescribir
    ninguna de las decisiones anteriores, solo desempatar a favor de la linea
    que la comunidad voto.  Los limites no son de estilo, son lo que impide
    que un voto compre cosas que un voto no puede comprar:

    1. NO RESUCITA LAPIDAS.  El filtro del bucle ya excluye ``priority <=
       DEAD/2``, asi que una rama enterrada no pasa por aqui ni con mil votos.
       Enterrarla fue una conclusion sobre el arbol; votar es una preferencia
       sobre en que mirar, y una preferencia no revoca una conclusion.
    2. NO PUNTUA LO CERRADO.  El mismo filtro exige ``status='UNKNOWN'``.  Una
       posicion resuelta no vuelve a la cola porque alguien la vote.
    3. NO TOCA LA BANDA USER.  El arriendo ordena por ``-source`` ANTES que
       por nada, y dentro de USER ignora la prioridad de la posicion a
       proposito (``views.api_lease``, ``human_rank``).  El bono vive en
       ``Position.priority``, que es lo que ordena AUTO y FILL: una campana
       muy votada nunca se pone por delante del click de una persona.

    Es O(grafo entero) — Dijkstra sobre todos los nodos y aristas, mas dos
    diccionarios con la base cargada en RAM.  A 450k posiciones son segundos
    de CPU; a 4,5M son decenas de segundos y gigabytes, multiplicados por cada
    proceso de gunicorn que lo dispare.  Por eso ya NO corre dentro de la
    request del worker (ver ``next_tasks``): lo llama el servicio
    ``refresh_selector``, un solo proceso, fuera del camino HTTP.

    ``force`` salta la cache de PRIORITY_REFRESH_SECONDS; el servicio la usa
    para que su propio intervalo sea el unico reloj que manda.

    ``top_k`` lo pone en MODO SOLO CALCULO: no escribe nada y devuelve
    ``{clave: prioridad}`` con los ``top_k`` mejores.  Existe para que el
    sombra (``selector_shadow``) pueda correr los dos motores sobre la MISMA
    base sin que ninguno pise al otro — comparar despues de escribir no
    compara nada.
    """
    now = time.monotonic()
    cached = _priority_refresh_cache
    if (top_k is None and not force and cached['at']
            and now - cached['at'] < PRIORITY_REFRESH_SECONDS):
        return False

    started = time.monotonic()
    # v1 no tiene modo delta y no va a tenerlo, pero SI deja el ancla: una
    # pasada suya repuntua el universo entero, asi que su hora es un "todo
    # estaba al dia aqui" perfectamente valido para el delta de v2 si alguien
    # conmuta de motor sin reiniciar.
    delivered_at = timezone.now()
    regret = _regret_from_root()
    campaign_votes = _active_campaign_votes()
    collector = _TopK(top_k) if top_k is not None else None
    scored = 0
    dirty = []
    for pos in Position.objects.filter(status='UNKNOWN',
                                       priority__gt=DEAD / 2) \
                               .iterator(chunk_size=2000):
        # Mismo criterio que el mapa del Dijkstra: un nodo sin eval
        # propia pero con respaldo decidido no es un nodo sin
        # informacion, ni en un sentido ni en el otro.
        prio = priority_of(best_known_eval(pos), pos.expanded, pos.visits,
                           pos.campaign_id,
                           _runits(regret.get(pos.key, float('inf'))),
                           campaign_votes)
        scored += 1
        if collector is not None:
            collector.offer(pos.key, prio)
            continue
        if pos.priority != prio:
            pos.priority = prio
            dirty.append(pos)
    if collector is not None:
        return collector.as_dict()
    for i in range(0, len(dirty), 500):
        Position.objects.bulk_update(dirty[i:i + 500], ['priority'])
    cached['at'] = now
    _record_pass('full', scored, started, delivered_at=delivered_at)
    return True


PRIORITY_WRITE_BATCH = 500

# ---------------- MODO DELTA: repuntuar lo que se movio ----------------
#
# EL PROBLEMA QUE RESUELVE.  El Dijkstra acotado dejo la lectura del grafo en
# la bola competitiva, pero la fase de ESCRITURA seguia recorriendo el
# universo UNKNOWN entero: doce millones y pico de filas leidas y
# re-puntuadas cada pasada para reescribir unas pocas.  Con la base tranquila
# eso son 206 s medidos; bajo tormenta de ingesta, con la misma tabla siendo
# escrita por el procesador de la cola, la pasada se estiraba a 2.400 s por
# contencion — o sea cuarenta minutos de retraso en una heuristica que dice
# hacia donde mirar, justo cuando mas se mueve el arbol.
#
# QUE SE REPUNTUA EN UNA PASADA DELTA, Y POR QUE ESAS TRES COSAS:
#
#   1. LA BOLA entera, siempre.  Es donde vive la cima, es la unica parte que
#      alguien consume de verdad, y ya esta calculada y en memoria: repuntuarla
#      no cuesta ninguna consulta extra que no estuviera pagada.  El delta
#      nunca puede dejar la cima vieja.
#   2. LO TOCADO desde la ultima pasada (``updated > since``).  Fuera de la
#      bola el regret es una CONSTANTE — 30 unidades si cuelga de la raiz, 5
#      si no — asi que la prioridad de un nodo de ahi fuera solo cambia si
#      cambian SUS columnas, y eso es exactamente lo que marca ``updated``.
#   3. LOS PADRES DIRECTOS de lo tocado.  Es el unico agujero real de la marca
#      y esta medido en el codigo, no supuesto: la cascada de respaldo escribe
#      a los padres con ``bulk_update(dirty, _BACKED_FIELDS)`` y esa lista NO
#      lleva ``updated``, asi que un padre puede estrenar ``backed_eval`` — que
#      ES un termino de la formula, via ``known_eval_of`` — sin que su marca se
#      mueva.  Un ply de padres cose el lado de las hojas (que cubre
#      ``updated``) con el lado de la raiz (que cubre la bola): los ancestros
#      mas altos de una cascada estan mas cerca de la raiz, y eso es estar
#      dentro de la bola.
#
# LO QUE NO CAMBIA, y es la frontera de esta palanca: la FORMULA, la semantica
# de los precios de fuera de la bola, las lapidas y el filtro
# ``status='UNKNOWN' AND priority > DEAD/2``.  El delta decide QUE FILAS SE
# REESCRIBEN, nunca CON QUE NUMERO.
#
# EL PRECIO, DICHO EN CLARO.  Una fila que no se toco y que quedo fuera de la
# bola conserva la prioridad de una pasada anterior.  Es la misma tolerancia
# que esta columna declara desde que dejo de calcularse dentro de la request —
# es una heuristica de hacia donde mirar, no una fuente de verdad — y la
# diferencia solo puede vivir en el FONDO de la tabla, que es la parte que
# ningun consumidor lee.

# Sin pasada en este intervalo, la siguiente es COMPLETA.  No es que el delta
# deje de ser correcto con una ventana larga (no deja: ``updated > since`` es
# igual de cierto con doce horas que con un minuto), es que a partir de cierto
# hueco lo tocado se acerca al universo entero y el delta pierde su razon.
#
# POR QUE DOCE HORAS Y NO DIEZ MINUTOS.  El hueco se mide entre INICIOS de
# pasada (el reloj se coge antes de leer nada, § refresh_priorities_v2), asi
# que el minimo alcanzable es la duracion de la pasada anterior mas el
# intervalo del servicio.  Con diez minutos el delta era inalcanzable por
# construccion: la primera pasada de un proceso es completa por diseno, una
# completa tarda mas de diez minutos en este grafo, y por lo tanto la
# siguiente tampoco calificaba — full para siempre, con el guard bloqueando
# exactamente lo que decia proteger.  El 4 de agosto de 2026 el servicio paso
# el dia entero asi: seis pasadas ``full`` de 24 minutos a 2,2 horas, doce
# millones de filas reescritas cada vez, y la web pagandolo.  El umbral tiene
# que ser MAS LARGO que cualquier pasada completa plausible; doce horas lo es
# con margen, y una ventana de doce horas sigue tocando una fraccion pequena
# del grafo (la bola manda en el coste de todas formas).
SELECTOR_DELTA_MAX_GAP = timedelta(hours=12)

# CUANTO SE ESCRIBE DE VERDAD, Y DE QUE TAMANO ES EL CAMBIO.
#
# El guard de ``priority != prio`` parecia bastar para que una pasada tranquila
# no tocara la tabla, y no basta: la noche del 5 de agosto de 2026 el selector
# reescribia unos CINCO MILLONES de filas por pasada — 704 UPDATE/s medidos en
# ``n_tup_upd`` — con el guard puesto.  No es que compare mal; es que las
# prioridades cambian de verdad, solo que por micro-derivas del regret y de los
# votos.  Un cambio de una milesima ordena la cola exactamente igual que no
# cambiarla, y cuesta lo mismo que uno grande: fila nueva en el WAL, entrada
# nueva en el indice de ``priority`` y contencion con quien este ingiriendo.
#
# La salida es un epsilon de escritura (``|delta| < eps`` no se escribe), pero
# el umbral NO se elige a ojo: demasiado alto congela la cima, demasiado bajo
# no ahorra nada, y entre esos dos errores no hay forma de distinguir sin ver
# el reparto.  Asi que antes del epsilon va la MEDIDA — seis cajones
# logaritmicos, seis comparaciones por fila y ninguna lista nueva — y el umbral
# se lee del histograma que el servicio publique en unas cuantas pasadas
# reales.
#
# Los cajones son ``|prio_nueva - prio_vieja|``: hasta 1e-3, 1e-2, 1e-1, 1, 10
# y lo que pase de ahi.  El techo entero de la formula son 67 unidades, asi que
# el ultimo cajon es "esto no es deriva, es que la posicion cambio".
_DELTA_BUCKETS = (('le-3', 1e-3), ('le-2', 1e-2), ('le-1', 1e-1),
                  ('le0', 1.0), ('le+1', 10.0))
_DELTA_BUCKET_OVERFLOW = 'gt+1'


def _new_delta_hist():
    """Los seis cajones a cero, y SIEMPRE los seis.

    Un cajon ausente y un cajon vacio se leen distinto cuando alguien apile
    pasadas de journalctl una detras de otra, y aqui el que falte es siempre
    informacion: "ninguna escritura fue tan pequena" es justo lo que hay que
    saber para elegir el epsilon.
    """
    hist = {name: 0 for name, _edge in _DELTA_BUCKETS}
    hist[_DELTA_BUCKET_OVERFLOW] = 0
    return hist


def _delta_bucket(size):
    """En que cajon cae un cambio de ese tamano."""
    for name, edge in _DELTA_BUCKETS:
        if size <= edge:
            return name
    return _DELTA_BUCKET_OVERFLOW


# El estado de la ultima pasada, POR PROCESO, mas una copia del marcador en
# disco.  El servicio del selector sigue sin persistir nada en la base; el
# marcador ``at`` va a un fichero en ``ATOMICDB_STATE_DIR`` (en el servidor,
# el ``StateDirectory=`` de systemd) porque sin el cada reinicio — deploy,
# crash, lo que sea — pagaba una pasada completa de horas justo despues de
# arrancar, que es el peor momento.  Solo se persiste el marcador de pasadas
# COMPLETADAS: una pasada matada a mitad no escribio el suyo, asi que la
# siguiente cubre desde el ultimo snapshot entero y no se salta nada
# (repuntuar de mas es idempotente, saltarse algo no lo seria).  Sin
# ``ATOMICDB_STATE_DIR`` — tests, desarrollo, el inline de emergencia — todo
# se comporta como antes: cada proceso lleva su propia ventana contigua.
_selector_delta_state = {'at': None, 'mode': '', 'rows': 0, 'seconds': 0.0,
                         'written': 0, 'unchanged': 0, 'ball': 0,
                         'hist': _new_delta_hist(), 'disk_checked': False}


def _delta_state_path():
    root = str(getattr(settings, 'ATOMICDB_STATE_DIR', '') or '')
    if not root:
        return None
    return os.path.join(root, 'selector_delta.json')


def _load_delta_state():
    """El marcador que dejo el proceso anterior, si hay y es de fiar.

    Cualquier cosa rara — fichero ausente, JSON roto, fecha sin zona — vale
    ``None`` y por lo tanto pasada completa, que es el fallback de siempre.
    La persistencia es una optimizacion; jamas puede tumbar una pasada.
    """
    path = _delta_state_path()
    if path is None:
        return None
    try:
        with open(path, encoding='utf-8') as fh:
            raw = json.load(fh).get('at')
        at = datetime.fromisoformat(raw)
    except (OSError, ValueError, TypeError, AttributeError):
        return None
    if timezone.is_naive(at):
        return None
    return at


def _persist_delta_state(at):
    path = _delta_state_path()
    if path is None:
        return
    try:
        tmp = path + '.tmp'
        with open(tmp, 'w', encoding='utf-8') as fh:
            json.dump({'at': at.isoformat()}, fh)
        os.replace(tmp, path)
    except OSError:
        pass


def _forget_delta_state_on_disk():
    path = _delta_state_path()
    if path is None:
        return
    try:
        os.remove(path)
    except OSError:
        pass

_PRIORITY_COLUMNS = ('key', 'eval_cp', 'backed_eval', 'expanded', 'visits',
                     'campaign_id', 'priority', 'reachable')


def selector_delta_enabled():
    """Pasadas incrementales.  ENCENDIDO por defecto, con vuelta atras.

    Al reves que ``ATOMICDB_SELECTOR_V2``: aquello estrenaba un motor y tenia
    que demostrarse en sombra antes de tocar nada, esto no cambia ningun
    numero — la formula, los precios y las lapidas son los mismos — solo deja
    de reescribir filas que nadie ha movido.  ``ATOMICDB_SELECTOR_DELTA =
    False`` devuelve la pasada completa con una linea de settings y un
    reinicio, sin desplegar.
    """
    return bool(getattr(settings, 'ATOMICDB_SELECTOR_DELTA', True))


def reset_selector_delta_state():
    """Olvida la ultima pasada: la siguiente sera completa.

    La usan los tests (cada uno tiene que empezar con la misma historia) y
    cualquiera que quiera forzar una pasada entera sin reiniciar el servicio.
    Olvidar incluye el disco: si el marcador persistido sobreviviera, el
    olvido no seria tal en cuanto el proceso reiniciase.
    """
    _selector_delta_state.update({'at': None, 'mode': '', 'rows': 0,
                                  'seconds': 0.0, 'written': 0,
                                  'unchanged': 0, 'ball': 0,
                                  'hist': _new_delta_hist(),
                                  'disk_checked': False})
    _forget_delta_state_on_disk()


def selector_pass_report():
    """Lo que la ultima pasada hizo, para el log del servicio.

    El histograma sale COPIADO.  Es un diccionario del estado del proceso y
    quien lo publique va a serializarlo mientras la siguiente pasada puede
    estar ya contando: prestarle el de dentro seria publicar una foto que se
    mueve sola.
    """
    return {'mode': _selector_delta_state['mode'],
            'rows': _selector_delta_state['rows'],
            'seconds': _selector_delta_state['seconds'],
            'written': _selector_delta_state['written'],
            'unchanged': _selector_delta_state['unchanged'],
            'ball': _selector_delta_state['ball'],
            'hist': dict(_selector_delta_state['hist'])}


def _record_pass(mode, rows, started, delivered_at=None, written=0,
                 unchanged=0, ball=0, hist=None):
    """Deja anotada la pasada para el log del servicio.

    Los contadores de ESCRITURA llegan en cero por defecto porque el motor
    legado (v1) no los pasa: no se instrumento ni se va a instrumentar, y un
    cero suyo no dice "no escribio nada" sino "por aqui no hay medida".  El que
    corre en el servidor es v2, que es quien los rellena.
    """
    _selector_delta_state['mode'] = mode
    _selector_delta_state['rows'] = rows
    _selector_delta_state['seconds'] = round(time.monotonic() - started, 3)
    _selector_delta_state['written'] = written
    _selector_delta_state['unchanged'] = unchanged
    _selector_delta_state['ball'] = ball
    _selector_delta_state['hist'] = (_new_delta_hist() if hist is None
                                     else hist)
    if delivered_at is not None:
        _selector_delta_state['at'] = delivered_at
        _persist_delta_state(delivered_at)


def _delta_since(now, delta=None):
    """Desde cuando mira esta pasada, o ``None`` si toca completa."""
    if delta is False or (delta is None and not selector_delta_enabled()):
        return None
    last = _selector_delta_state['at']
    if last is None and not _selector_delta_state['disk_checked']:
        _selector_delta_state['disk_checked'] = True
        last = _load_delta_state()        # el marcador del proceso anterior
        _selector_delta_state['at'] = last
    if last is None:
        return None                       # primera pasada de esta historia
    if now - last > SELECTOR_DELTA_MAX_GAP:
        return None                       # demasiado tiempo sin pasar por aqui
    return last


def _delta_keys(since, ball):
    """Bola + tocadas desde ``since`` + padres directos de las tocadas."""
    touched = sorted(Position.objects.filter(updated__gt=since)
                     .values_list('key', flat=True)
                     .iterator(chunk_size=2000))
    candidates = set(ball)
    candidates.update(touched)
    for start in range(0, len(touched), BOUNDED_BATCH):
        chunk = touched[start:start + BOUNDED_BATCH]
        candidates.update(Edge.objects.filter(child_id__in=chunk)
                          .values_list('parent_id', flat=True))
    return candidates


def _priority_rows(since, ball):
    """Las filas vivas que esta pasada tiene que repuntuar.

    El filtro de vivas es EL MISMO en los dos modos — abiertas y sin lapida —
    porque el modo no puede cambiar a quien se le pone precio, solo a cuantos
    se les vuelve a poner.
    """
    live = Position.objects.filter(status='UNKNOWN', priority__gt=DEAD / 2)
    if since is None:
        yield from live.values_list(*_PRIORITY_COLUMNS).iterator(
            chunk_size=2000)
        return
    keys = sorted(_delta_keys(since, ball))
    for start in range(0, len(keys), BOUNDED_BATCH):
        chunk = keys[start:start + BOUNDED_BATCH]
        yield from live.filter(key__in=chunk).values_list(*_PRIORITY_COLUMNS)


def refresh_priorities_v2(force=False, top_k=None, delta=None):
    """La MISMA pasada de ``refresh_priorities_v1``, acotada en memoria.

    Tres cosas cambian y ninguna es la formula:

    1. El regret sale del Dijkstra POR LOTES (``_regret_from_root_bounded``),
       que explora la bola competitiva en vez del grafo entero.
    2. El barrido lee COLUMNAS (``values_list`` + ``iterator``), no
       instancias: un ``Position`` completo arrastra ``last_analysis``, la FEN
       y la ``won_line``, y multiplicado por millones de filas eso era la
       mitad del problema.
    3. Las escrituras salen en lotes de ``PRIORITY_WRITE_BATCH`` sobre shells
       ``Position(key=...)`` con SOLO ``priority`` dentro, y la lista se vacia
       en cada vuelta.  La version global acumulaba todas las filas sucias
       antes del primer ``bulk_update``.

    LO QUE PASA CON LO QUE QUEDA FUERA DE LA BOLA, que es el unico sitio donde
    los dos motores pueden diferir: un nodo que el Dijkstra acotado no alcanzo
    cobra 30 unidades si cuelga de la raiz (``reachable``) y 5 si no.  Son las
    dos respuestas que ya daba la version global — la saturacion del regret y
    ``DISCONNECTED_REGRET`` — y con la columna se distinguen sin recorrer nada.
    Por eso el orden del despliegue no es negociable: migracion, luego
    ``backfill_reachable``, y solo entonces el conmutador.

    Y POR ESO LA COLUMNA TIENE QUE CONTESTAR LA PREGUNTA DEL DIJKSTRA, no la
    de la adyacencia.  Un nodo cuyo UNICO camino desde la raiz pasa por un nodo
    CERRADO no lo alcanza ninguno de los dos motores — un cierre no relaja
    hacia abajo, misma regla en los dos — asi que la foto global le daba
    ``inf``, o sea las 5 unidades del cajetin suelto.  Si ``reachable`` se
    sembrara con un BFS de aristas lo marcaria igual (la arista existe) y aqui
    cobraria 30: 75 unidades de diferencia sobre una formula cuyo techo entero
    son 67, que es decir cimas distintas.  ``backfill_reachable`` para el
    recorrido en los cerrados por esto y solo por esto; el precio de los dos
    motores vuelve a ser el mismo numero.

    Lo que sigue sin cambiar es quien entierra de verdad: ``_still_reachable``
    le pone la lapida cuando ``next_tasks`` se lo encuentra.

    ESCRIBIR MIENTRAS SE LEE, Y POR QUE ES SEGURO.  El barrido y los
    ``bulk_update`` se intercalan a proposito (es lo que acota la memoria), asi
    que una fila puede colarse o repetirse si el motor de base decide recorrer
    por el indice de ``priority``.  Repetida da el mismo numero; colada se
    queda con la prioridad de la pasada anterior — sesenta segundos de retraso
    en una heuristica sobre HACIA DONDE MIRAR, que es exactamente la tolerancia
    que esta columna declara desde que dejo de calcularse dentro de la request.

    MODO DELTA (``delta``, y § "repuntuar lo que se movio" mas arriba).  La
    pasada normal repuntua el universo UNKNOWN entero; la delta repuntua la
    bola, lo tocado desde la ultima pasada y los padres directos de lo tocado.
    ``None`` sigue al conmutador de settings, ``False`` fuerza la completa y
    ``True`` la pide aunque el conmutador este apagado — con o sin conmutador,
    la primera pasada del proceso y la que llega tras un hueco largo son
    completas de todas formas.  El modo sombra (``top_k``) NO usa delta jamas:
    compara cimas de dos motores y una cima a medio reescribir no compara nada.

    Y CADA PASADA DICE CUANTO ESCRIBIO.  ``rows`` cuenta lo repuntuado, que no
    es lo mismo que lo reescrito: la diferencia entre esos dos numeros es todo
    lo que el guard se ahorra, y hasta ahora no se veia.  Van al informe la
    cuenta de escrituras, la de filas identicas y el histograma de tamanos del
    cambio (§ ``_delta_bucket``), mas el tamano de la bola explorada.  De ahi
    sale el epsilon de escritura; medir primero es la mitad del trabajo.  El
    sombra no anota nada de esto — no escribe.
    """
    now = time.monotonic()
    cached = _priority_refresh_cache
    if (top_k is None and not force and cached['at']
            and now - cached['at'] < PRIORITY_REFRESH_SECONDS):
        return False

    started = time.monotonic()
    # El reloj se coge ANTES de nada: lo que se escriba mientras esta pasada
    # corre entra en la siguiente.  Al reves — cogerlo al final — habria una
    # ventana del tamano de la pasada en la que una escritura no la ve nadie.
    delivered_at = timezone.now()
    campaign_votes = _active_campaign_votes()
    # The real-parent pointers ride this pass for free when their writer is on
    # (§ atomicdb.real_parent): same Dijkstra, the predecessor kept.  Never in
    # shadow mode, which writes nothing.
    from . import real_parent
    parents = ({} if top_k is None and real_parent.writer_enabled()
               else None)
    regret = _regret_from_root_bounded(campaign_votes=campaign_votes,
                                       parents=parents,
                                       tie_cp=real_parent.TIE_CP)
    collector = _TopK(top_k) if top_k is not None else None
    since = None if collector is not None else _delta_since(delivered_at,
                                                            delta)
    scored = 0
    written = 0
    unchanged = 0
    hist = _new_delta_hist()
    dirty = []
    for (key, eval_cp, backed_eval, expanded, visits, campaign_id, priority,
         reachable) in _priority_rows(since, regret):
        r = regret.get(key)
        runits = (_runits(r) if r is not None
                  else (FAR_REGRET if reachable else DISCONNECTED_REGRET))
        prio = priority_of(known_eval_of('UNKNOWN', backed_eval, eval_cp),
                           expanded, visits, campaign_id, runits,
                           campaign_votes)
        scored += 1
        if collector is not None:
            collector.offer(key, prio)
            continue
        if priority == prio:
            unchanged += 1        # la fila que el guard se ahorra, contada
            continue
        written += 1
        if priority is not None:
            # Solo las que TENIAN precio entran al histograma: una fila sin
            # prioridad anterior no tiene tamano de cambio que medir, y meterla
            # en un cajon cualquiera enturbiaria justo la lectura que decide el
            # epsilon.
            hist[_delta_bucket(abs(prio - priority))] += 1
        dirty.append(Position(key=key, priority=prio))
        if len(dirty) >= PRIORITY_WRITE_BATCH:
            Position.objects.bulk_update(dirty, ['priority'])
            dirty = []
    if collector is not None:
        return collector.as_dict()
    if dirty:
        Position.objects.bulk_update(dirty, ['priority'])
    if parents is not None:
        real_parent.publish_from_pass(regret, parents)
    cached['at'] = now
    _record_pass('delta' if since is not None else 'full', scored, started,
                 delivered_at=delivered_at, written=written,
                 unchanged=unchanged, ball=len(regret), hist=hist)
    return True


def refresh_priorities(force=False, top_k=None, delta=None):
    """Puerta unica del recalculo: v1 por defecto, v2 con el conmutador.

    Los dos motores viven a la vez y eso es el plan, no un descuido.  El
    sombra (``selector_shadow``) necesita poder correr los dos sobre la misma
    base para publicar Jaccard y Kendall del top-1000 ANTES de que nadie
    conmute nada, y el dia que se conmute hace falta poder volver con una
    variable de entorno y un reinicio, sin desplegar codigo.

    ``delta`` solo significa algo con v2 puesto: v1 no tiene modo incremental
    y su pasada es completa por construccion.  Se acepta aqui igualmente para
    que quien llama a la puerta unica no tenga que saber cual de los dos
    motores hay detras.
    """
    if selector_v2_enabled():
        return refresh_priorities_v2(force=force, top_k=top_k, delta=delta)
    return refresh_priorities_v1(force=force, top_k=top_k)


def _still_reachable(pos):
    """Con todos los padres cerrados, analizarlo ya no influye arriba."""
    parents = Edge.objects.filter(child=pos)
    if not parents.exists():
        return True   # raiz o semilla sin padres
    return parents.filter(parent__status='UNKNOWN').exists()


def budget_for(pos):
    """Escalera por visita + salto directo si el motor ya vio mate.

    CARVE-OUT del salto de banda: una reclamacion de mate CORTO y con
    distancia CONOCIDA no compra la excavacion de 128M, compra su verificacion
    (``_short_mate_clamp``).  La banda SIN distancia — un cp de tablebase
    recortado — y los mates largos siguen saltando a 128M como siempre.

    La escalera por visitas sigue mandando cuando ya pide mas que el clamp, y
    eso es deliberado: dos sondas baratas que no cerraron el nodo son la senal
    de que la reclamacion no se sostiene, y desde ahi escalar es lo correcto.
    El clamp abarata la PRIMERA mirada; no pone un techo permanente ni puede
    dejar un nodo en un bucle de sondas de dos millones.
    """
    budget = BUDGET_LADDER[min(pos.visits, len(BUDGET_LADDER) - 1)]
    clamp = _short_mate_clamp(pos)
    if clamp is not None:
        return max(budget, clamp[0])
    if abs(pos.eval_cp or 0) >= MATE_BAND:
        budget = max(budget, BUDGET_LADDER[2])  # extraer la PV entera
    return budget


def inline_selector_enabled():
    """Interruptor de emergencia: el Dijkstra global, dentro de la request.

    Con ``ATOMICDB_INLINE_SELECTOR = True`` vuelve el comportamiento anterior
    a P0d — ``next_tasks`` refresca prioridades el mismo, por el MISMO codigo.
    Es la salida de emergencia si el servicio ``refresh_selector`` se cae y no
    hay nadie para levantarlo: una linea de settings y un reinicio del web,
    sin desplegar otro camino de codigo.
    """
    return bool(getattr(settings, 'ATOMICDB_INLINE_SELECTOR', False))


def selector_v2_enabled():
    """El selector ACOTADO en lugar de la foto global del grafo.

    APAGADO por defecto, y va a seguir apagado hasta que el sombra publique
    sus numeros: v1 sigue siendo lo desplegado y lo medido, y un motor nuevo
    que ordena la cola de toda la flota no se enciende porque los tests pasen.
    El orden completo esta en ``docs/selector-incremental.md``; el resumen es
    migracion, ``backfill_reachable``, sombra, y entonces esta variable.
    """
    return bool(getattr(settings, 'ATOMICDB_SELECTOR_V2', False))


def next_tasks(n):
    """Selector global best-first sobre todo el arbol.

    Sigue siendo GLOBAL: no hay una cola por campana ni un cupo reservado.  Lo
    unico que hacen las campanas activas es pesar mas dentro de la MISMA
    ordenacion (§ ``refresh_priorities``, ``CAMPAIGN_BONUS``), asi que una
    linea votada no puede dejar sin servir al resto del arbol — solo se pone
    delante mientras el resto no traiga algo mas urgente.

    Consume ``priority`` TAL Y COMO ESTE.  Quien la mantiene es el servicio
    ``refresh_selector``; aqui no se recalcula nada porque este codigo corre
    dentro de ``/atomicdb/api/lease``, y un Dijkstra sobre el grafo entero no
    tiene sitio en una request HTTP.  Una prioridad de hace un minuto ordena
    la cola igual de bien: el selector es una heuristica de PARA DONDE MIRAR,
    no una fuente de verdad.
    """
    if proof.selector_mode() == 'pn':
        return _next_tasks_by_proof(n)
    if inline_selector_enabled():
        refresh_priorities()
    tasks = []
    for pos in Position.objects.filter(status='UNKNOWN') \
                               .order_by('-priority')[:4 * n]:
        if len(tasks) >= n:
            break
        if not _still_reachable(pos):
            pos.priority = DEAD   # lapida (refresh_priorities la respeta)
            pos.save(update_fields=['priority'])
            continue
        clamp = _short_mate_clamp(pos)
        budget = server_picked_budget(budget_for(pos), clamp, pos=pos)
        task, _ = AnalysisTask.objects.get_or_create(
            position=pos, generation=pos.visits,
            defaults={'budget_nodes': budget,
                      'multipv': multipv_for(pos.visits, budget,
                                             clamp=clamp)})
        if task.state == 'PENDING':
            tasks.append(task)
    return tasks


# Colchon de tareas PENDING que el servicio selector mantiene lleno.  El
# lease solo rellena (4) con la cola VACIA: con decenas de slots consumiendo
# sondas de 128M, eso es operar clavado en cola cero — cada lease vacio paga
# el minteo inline y dos leases concurrentes mintean los MISMOS top-4 (el
# dedup de get_or_create hace que la oferta no escale con los que piden).
# Valles de utilizacion medidos por la flota de Lesha (28-jul).
# P6 (comunidad, 3-0, 28-ago-2026): 64 se quedaba seco entre pasadas del
# selector con una flota grande — lesha con 72 workers vio "no tasks
# available" en bucle (27-ago).  El colchon son filas, no computo: mintearlo
# hondo cuesta un bulk_create y ahorra los valles.
ANALYSIS_POOL_TARGET = 512


def top_up_analysis_pool(target=None):
    """Rellena la cola de analisis hasta ``target`` FUERA del camino HTTP.

    Devuelve cuantas tareas se mintearon.  Corre en el ciclo del servicio
    selector, DESPUES de los brazos con cupo (cobertura, dn, fragiles) y
    contando SOLO las tareas AUTO: si contase toda la cola, un backlog de
    peticiones USER o de FILL apagaria el colchon justo cuando la flota
    grande lo va a necesitar, y al reves, el colchon les comeria el cupo a
    los brazos si corriese antes.

    The idle fleet's repairs are AUTO as well, and they are left out: they
    wait for the narrow slots only (§ idle_repair), so counting them would
    shrink the pool every other slot eats from."""
    target = ANALYSIS_POOL_TARGET if target is None else target
    pending = AnalysisTask.objects.filter(
        state='PENDING', source=AnalysisTask.Source.AUTO).exclude(
            arm=IDLE_REPAIR_ARM).count()
    if pending >= target:
        return 0
    return len(next_tasks(target - pending))


# Marca del descenso que ARRANCO en la raiz de una campana de la comunidad.
# ``source`` dice como se sirve la tarea (sigue siendo AUTO, sin privilegios);
# ``arm`` dice quien la pidio, y esa es la mitad visible de "las campanas
# funcionan": quien vota puede ver su linea en la cola sin creerse un
# porcentaje.  Los brazos con cupo cuentan cada uno el SUYO, asi que un valor
# nuevo aqui no le toca el presupuesto a ninguno.
CAMPAIGN_ARM = 'campaign'
# Marca del descenso que ELIGIO el walker de la espina, y la unica de las dos
# que paga presupuesto horario (§ presupuesto HORARIO de los brazos).  Un
# descenso que arranca en una campana conserva su marca: la comunidad voto esa
# linea y su fraccion ya esta acotada aguas arriba al 35% de los descensos
# (§ ``proof.CAMPAIGN_DESCENT_SHARE``), asi que con campanas saturadas el
# techo real del walker es ~1/0,65 del presupuesto y sigue siendo del mismo
# orden.  Cobrarle a ``campaign`` seria peor de lo que arregla: en cuanto el
# presupuesto se agota el descenso vuelve a df-pn y esas compras siguen
# marcandose ``campaign``, o sea el brazo se quedaria apagado para siempre.
VALUE_DESCEND_ARM = 'descend'

# ---------------- presupuestos del descenso por VALOR ----------------
#
# LA OTRA MITAD DEL REWORK.  El walker de la espina (§ ``proof.descend_value``)
# decide DONDE se compra; aqui se decide CUANTO, y sin esta mitad la primera
# no vale nada: el 11-ago las 40 ultimas tareas AUTO salieron todas al primer
# peldano de la escalera de exploracion — 8M — porque ``budget_for`` cuenta
# VISITAS, y un nodo recien encontrado siempre tiene cero.  Ocho millones de
# nodos en la jugada que sostiene un +812 a 22 plies no mueven el numero; solo
# vuelven a decir lo que la siembra del padre ya decia.
#
# LA REGLA: el objetivo del paseo entra por el primer peldano de PETICIONES,
# el mismo que compra un click humano, porque es la misma clase de pregunta —
# "que pasa de verdad aqui" — y no una mirada de reconocimiento.  La escalera
# de exploracion deja de gobernar la linea principal y se queda para lo que
# siempre fue: miradas baratas a lo que todavia no se ha ordenado.
#
# LOS DESVIOS SON BARATOS A PROPOSITO.  Una alternativa competitiva se compra
# para saber si compite de verdad, no para resolverla: un peldano por encima
# de la mirada minima basta para eso.  Un hijo virgen se compra para tener su
# primera medida, que es exactamente el primer peldano.
VALUE_SPINE_NODES = REQUEST_BUDGET_LADDER[0]   # 128M: la punta de la espina
VALUE_BACKUP_NODES = BUDGET_LADDER[1]          # 32M: el desvio competitivo
VALUE_EXPLORE_NODES = BUDGET_LADDER[0]         # 8M: la primera mirada
# La CASCADA del cuello de botella.  Tras analizar un nodo de la espina, sus
# respuestas sin juzgar se miran baratas: es lo que descubre por donde sigue
# el cuello, y el propietario lo pidio con esas palabras ("como mucho una
# cascada rapida a 8M para encontrar el siguiente cuello").
#
# DOS TOPES QUE MIDEN COSAS DISTINTAS.  El cupo de abajo es el FRENO DE
# RAFAGA: un cuarto del colchon de PENDIENTES, para que la cascada no pueda
# convertir el reparto en un mar de sondas de 8M.  Acota el STOCK, y por eso
# no acotaba nada el 15-ago: con la flota sirviendo al instante la cola vuelve
# a cero entre resultado y resultado, el cupo no llega a tocar nunca y cada
# analisis que aterriza compra el siguiente.  El TECHO DE GASTO por hora
# (§ presupuesto HORARIO de los brazos) acota el CAUDAL, que es lo que ese dia
# se fue a 4.551 compras en una hora.  Se quedan los dos: son baratos y
# ninguno cubre el agujero del otro.
VALUE_CASCADE_NODES = BUDGET_LADDER[0]
VALUE_CASCADE_CAP = 16
VALUE_CASCADE_ARM = 'cascade'
# The prices above are what each arm asks for; a task is minted at no less
# than SERVER_PICKED_MIN_NODES (128M), the community poll of October 2026.


def value_budget(target):
    """Nodos que compra un objetivo del walker, por su BRAZO.

    Los dos brazos con suelo miran escaleras distintas y no es un descuido.
    Una punta ya comprada sube por la escalera de PETICIONES — 128M, 512M,
    2B — porque es la misma linea principal pidiendo mas profundidad.  Un
    nodo pre-ciclo sube por la de EXPLORACION a partir de lo que el hijo que
    cierra el bucle ya tiene: ahi no se busca profundidad, se busca que la
    espina deje de ser la misma (§ ``_queue_cycle_disambiguation``).
    """
    if target.arm == proof.VALUE_ARM_RUNG:
        return _next_rung(target.floor_nodes)
    if target.arm == proof.VALUE_ARM_CYCLE:
        return _rung_at_least(target.floor_nodes)
    if target.arm == proof.VALUE_ARM_BACKUP:
        return VALUE_BACKUP_NODES
    if target.arm == proof.VALUE_ARM_EXPLORE:
        return VALUE_EXPLORE_NODES
    return VALUE_SPINE_NODES


def _queue_value_cascade(pos, cap=VALUE_CASCADE_CAP):
    """Mira barato las respuestas SIN JUZGAR del nodo recien analizado.

    Corre despues del respaldo de cada ingesta y solo con el descenso por
    valor encendido: es su brazo de reconocimiento, no una politica general.
    Sin el, el walker baja a la punta de la espina, compra sus 128M... y el
    siguiente paseo vuelve a la misma punta, porque las respuestas que podrian
    mover el valor siguen sin tener ni un numero que ordenar.

    ``is_unjudged`` y no ``is_unexplored``: una eval SEMBRADA por el MultiPV
    del nodo ya es senal suficiente para ordenar, y recomprarla seria gasto
    que no descubre nada.  Es el criterio de los brazos automaticos y esa
    distincion es deliberada (§ ``is_unjudged``).

    Entra por banda AUTO — trabajo del sistema, no adelanta a nadie — y con
    cupo propio, contando SOLO su propia cola: lo que hayan encolado cobertura
    o calidad no es suyo y no se le cobra.  Encima del cupo va el techo de
    gasto por hora, que es el que aguanta con la flota rapida
    (§ presupuesto HORARIO de los brazos).
    """
    if proof.descent_mode() != proof.DESCENT_VALUE:
        return 0
    if pos.status != 'UNKNOWN':
        return 0
    hourly = _arm_budget_room(VALUE_CASCADE_ARM)
    if hourly <= 0:
        return 0
    pending = AnalysisTask.objects.filter(
        state='PENDING', arm=VALUE_CASCADE_ARM).count()
    room = min(cap, hourly, max(0, VALUE_CASCADE_CAP - pending))
    if room <= 0:
        return 0
    budget = server_picked_budget(VALUE_CASCADE_NODES)
    made = 0
    for child in unjudged_children(pos):
        if made >= room:
            break
        task, created = AnalysisTask.objects.get_or_create(
            position=child, generation=child.visits,
            defaults={'budget_nodes': budget,
                      'multipv': multipv_for(child.visits, budget),
                      'source': AnalysisTask.Source.AUTO,
                      'arm': VALUE_CASCADE_ARM})
        if created:
            made += 1
    if made:
        DBEvent.objects.create(kind='VALUE_CASCADE', payload={
            'key': pos.key, 'queued': made})
    return made


def _task_counter():
    """Contador monotono y barato para el reparto blando del repertorio.

    El id mas alto de la tabla de tareas ya es monotono y esta indexado, asi
    que no hace falta ni una columna nueva ni un COUNT sobre millones de
    filas.  Lo unico que se le pide es que avance.
    """
    return AnalysisTask.objects.order_by('-id').values_list(
        'id', flat=True).first() or 0


def _next_tasks_by_proof(n):
    """Selector df-pn: baja desde la raiz de cada campana activa.

    Coste O(profundidad x branching) de LECTURAS por tarea, sin una sola
    pasada global.  La asignacion blanda del repertorio (80/15/5 por defecto)
    se resuelve con un contador determinista: el mismo estado produce la misma
    cola, y un replay es reproducible.

    LAS CAMPANAS DE LA COMUNIDAD ENTRAN AQUI, y tienen que entrar aqui: este
    camino no lee ``Position.priority``, que es donde vivia el bono de campana
    (``CAMPAIGN_BONUS``), asi que con el selector en ``pn`` una campana ACTIVE
    ganaba la columna y no recibia ni una tarea.  Una fraccion acotada de los
    descensos ARRANCA en la raiz de una campana (§ ``proof.campaign_start`` y
    docs/solver-allocation.md); el resto del descenso es el de siempre.  Sin
    campanas ACTIVE — o con el conmutador apagado — la cola es identica a la
    de ayer.

    Y EL PRESUPUESTO LO PUEDE BAJAR LA PRUEBA.  Un hermano de un hijo ya
    PROBADO bajo un nodo OR no le debe nada a la prueba, y comprarle el
    peldano entero de la escalera es el gasto que el propietario senalo en
    ``3...Qd4`` (§ ``proof.proved_or_clamp``).

    CON ``ATOMICDB_DESCENT=value`` EL DESCENSO ES OTRO, y el presupuesto
    tambien: baja por la espina de ``backed_move`` hasta la hoja que sostiene
    el valor y la compra por el brazo que le corresponda
    (§ ``proof.descend_value``, ``value_budget``).  Todo lo demas de esta
    funcion — las campanas como punto de arranque, la reserva del lote, la
    lapida de lo inalcanzable y los dos clamps — es el mismo codigo para los
    dos modos, que es lo que hace que apagarlo sea una linea de entorno.
    """
    campaigns = proof.active_campaigns()
    if not campaigns:
        return []
    # EL TECHO DE GASTO SE MIRA UNA VEZ POR LOTE — aqui es puerta y no clip,
    # porque el lote ya viene acotado por quien pide (el relleno del arriendo
    # o el hueco del colchon) — y agotarlo NO deja la cola vacia: devuelve el
    # descenso a df-pn, que es el de siempre y no compra nada por su cuenta.
    # Asi el goteo del colchon y el arriendo siguen recibiendo tareas — el
    # presupuesto acota DONDE elige gastar el walker, no si la flota come
    # (§ presupuesto HORARIO de los brazos).
    by_value = (proof.descent_mode() == proof.DESCENT_VALUE
                and _arm_budget_room(VALUE_DESCEND_ARM) > 0)
    roots = proof.campaign_roots()
    base = _task_counter()
    tasks, seen, attempts = [], set(), 0
    # Dos presupuestos que no tienen nada que ver: cuantos DESCENSOS se
    # permite este selector, y cuantos NODOS se le encargan a la posicion que
    # encuentre.  Compartian nombre, y el segundo (>= 8.000.000) borraba la
    # cota del primero en cuanto el bucle acertaba una vez — dentro del camino
    # HTTP de /api/lease, que es donde menos gracia tiene.
    attempt_budget = 4 * max(1, n)
    while len(tasks) < n and attempts < attempt_budget:
        campaign = campaigns[attempts % len(campaigns)]
        counter = base + attempts
        start = proof.campaign_start(counter, roots)
        if by_value:
            target = proof.descend_value(campaign, counter=counter,
                                         avoid=seen, start=start)
            pos = None if target is None else target.position
        else:
            target = None
            pos, _plies = proof.descend(campaign, counter=counter, avoid=seen,
                                        start=start)
        attempts += 1
        if pos is None or pos.key in seen:
            continue
        seen.add(pos.key)
        if not _still_reachable(pos):
            pos.priority = DEAD
            pos.save(update_fields=['priority'])
            continue
        clamp = _short_mate_clamp(pos)
        # EL CARVE-OUT DEL MATE CORTO MANDA TAMBIEN SOBRE EL WALKER.  Una
        # reclamacion de mate en <=3 con distancia conocida no compra la
        # excavacion de 128M por bajar por la espina: compra su verificacion,
        # exactamente igual que la compraba por el descenso de siempre.  Y la
        # escalera por visitas que ``budget_for`` trae dentro sigue mandando
        # cuando ya pide mas que el clamp, que es la senal de que la
        # reclamacion no se sostiene.
        budget = (budget_for(pos) if target is None or clamp is not None
                  else value_budget(target))
        or_clamp = proof.proved_or_clamp(pos.key, campaigns)
        if or_clamp is not None:
            # El clamp de hermanos gana al carve-out del mate corto, y no es
            # una preferencia: aquel abarata la VERIFICACION de un nodo que
            # todavia le importa a la prueba; este dice que a la prueba ya no
            # le importa el nodo.  Cerrarlo exacto no compra nada.
            budget, clamp = min(budget, or_clamp[0]), or_clamp
        budget = server_picked_budget(budget, clamp, pos=pos)
        task, _created = AnalysisTask.objects.get_or_create(
            position=pos, generation=pos.visits,
            defaults={'budget_nodes': budget,
                      'arm': (CAMPAIGN_ARM if start is not None
                              else VALUE_DESCEND_ARM if by_value else ''),
                      'multipv': multipv_for(pos.visits, budget,
                                             clamp=clamp)})
        if task.state == 'PENDING':
            tasks.append(task)
    return tasks


def bootstrap_root(budget=None):
    """Base inicial solida: una pasada profunda (512M por defecto) para CADA
    movimiento desde startpos, servida antes que el selector (source USER)."""
    budget = budget or BUDGET_LADDER[-1]
    root = get_or_create_position(logic.start_fen())
    expand(root)
    made = 0
    for e in Edge.objects.filter(parent=root).select_related('child'):
        c = e.child
        if c.status != 'UNKNOWN':
            continue
        task = AnalysisTask.objects.filter(position=c, state='PENDING').first()
        if task:
            task.budget_nodes = max(task.budget_nodes, budget)
            fields = ['budget_nodes', 'source']
            if task.source != 'USER':
                fields.append(_stamp_request(task))
            task.source = 'USER'
            task.save(update_fields=fields)
        else:
            gen = c.visits
            while AnalysisTask.objects.filter(position=c,
                                              generation=gen).exists():
                gen += 1
            # Sembrando la raiz: la anchura ES el producto aqui.
            AnalysisTask.objects.create(position=c, generation=gen,
                                        budget_nodes=budget, source='USER',
                                        requested_at=timezone.now(),
                                        multipv=multipv_for(0, seeding=True))
        made += 1
    return made


_LADDER_EXHAUSTED = 'ladder-exhausted'   # interno: nunca sale del modulo
# What a one-search request answers for a position whose ladder is spent
# (§ ``request_analysis``, ``one_search``): nothing bought, and the searches
# below it are its own page's to ask for.  Unlike the sentinel above, this one
# does leave the module.
LADDER_SPENT = 'ladder-spent'


class RequestOutcome(str):
    """Request status that can carry frontier-expansion counters.

    It stays a plain ``str`` on purpose: the view still drops it straight
    into ``{'status': ...}``, explore.html still switches on it and the M1
    tests still compare it against a literal.  The walks below a position
    (the frontier expansion and the subtree request) and ``only_if_missing``
    attach a ``detail`` mapping, which the view merges into its payload.
    """

    def __new__(cls, value, **detail):
        outcome = super().__new__(cls, value)
        outcome.detail = detail
        return outcome


def _completed_max_budget(pos):
    return (AnalysisTask.objects.filter(
        position=pos, state=AnalysisTask.TState.COMPLETED)
        .order_by('-budget_nodes').values_list('budget_nodes', flat=True)
        .first())


def _searches_that_ran(tasks):
    """The rows of ``tasks`` an engine actually searched: COMPLETED with nodes.

    The one line ``searched_budget`` and ``searched_budgets`` both draw, so
    the explorer's depth column and a request that wants a search only if it
    is missing cannot disagree about what counts.
    """
    return tasks.filter(state=AnalysisTask.TState.COMPLETED,
                        nodes_searched__gt=0)


def searched_budget(pos):
    """The largest budget a search of ``pos`` has actually RUN, or ``None``.

    Not ``_completed_max_budget``.  That one answers "which rung has been
    bought", and a rung can be bought without anybody searching: a waiting
    request whose work something else did (the position closed, or another
    row covered it) is absorbed as COMPLETED with no nodes
    (§ ``absorb_tasks``).  This one answers "has an engine looked this deep
    here", which is the question of a caller who wants a search only if it is
    missing (§ ``_request_rung``, ``only_if_missing``).
    """
    return (_searches_that_ran(AnalysisTask.objects.filter(position=pos))
            .order_by('-budget_nodes').values_list('budget_nodes', flat=True)
            .first())


def searched_budgets(keys):
    """``{key: searched_budget}`` for many positions, in ONE aggregate.

    For the explorer's move table, which shows the deepest search each move's
    position has had (§ ``views._with_search_depth``): a table is thirty-odd
    rows, and asking ``searched_budget`` row by row would be thirty-odd
    statements for one page.  A position no search has reached is left out,
    not given a zero: no search is not a search of zero nodes.

    It is the budget the search was bought at (128M, 512M, 2B), not the nodes
    it reported: those run a little past the budget, or short of it when a
    search stops early, and the rung is what a chosen depth is compared with
    (§ ``_request_rung``).
    """
    keys = [key for key in keys if key]
    if not keys:
        return {}
    rows = (_searches_that_ran(
        AnalysisTask.objects.filter(position_id__in=keys))
        .values('position_id')
        .annotate(deepest=Max('budget_nodes')))
    return {row['position_id']: row['deepest'] for row in rows}


def front_of_own_queue(task):
    """Sitio de cola que deja a ``task`` la PRIMERA de su propio peticionario.

    Devuelve el valor que hay que escribir en ``queue_seq``, o ``None`` si ya
    va delante y no hay nada que mover.

    EL SUELO ES LA PRIMERA PENDIENTE DE ESA CUENTA, y ni un sitio mas arriba.
    Esa es la propiedad entera: la adelantada hereda un sitio que su cuenta YA
    tenia, asi que el numero de peticiones de esa cuenta por delante de
    cualquier fila ajena no cambia — mueve LAS SUYAS, no las de los demas.

    Lo ARRENDADO de la misma cuenta no entra en la cuenta del suelo y no hace
    falta que entre: la ventana del reparto ordena lo que corre por delante de
    lo que espera (§ ``live_request.fair_share``), asi que ningun valor escrito
    aqui puede saltarse la deuda de nodos que esa cuenta ya tiene en un motor.
    Es ahi y no aqui porque ahi es donde se suma.

    Solo mira la banda USER de la misma cuenta: es la particion en la que
    reparte ``fair_share``, y es la unica dentro de la cual reordenar no le
    quita el turno a nadie.
    """
    # LA PARTICION ES LA DEL REPARTO, NO LA DEL AUTOR.  ``fair_share``
    # agrupa por ``_effective_account()`` — el carril prestado si lo hay, el
    # autor si no (§ ``live_request``) — asi que buscar el suelo por
    # ``requested_by`` a secas leia una cola que el orden de servicio no usa.
    # En cuanto una fila viaja con carril ajeno (§ ``lanes.effective_account``,
    # que es lo que compra sumarse a una peticion), el numero calculado aqui
    # es el frente de OTRA particion y adelantar aterriza donde no hay frente
    # ninguno.  Hoy no hay ni una fila con carril puesto, asi que esto no
    # mueve ningun numero: es la misma regla escrita donde ya no puede
    # discrepar.
    account = task.lane_account or task.requested_by
    if not account:
        return None
    mine = (AnalysisTask.objects
            .filter(source=AnalysisTask.Source.USER,
                    state=AnalysisTask.TState.PENDING)
            .filter(Q(lane_account=account)
                    | Q(lane_account='', requested_by=account))
            # The fair share serves an account's normal requests before its
            # background ones (§ ``AnalysisTask.background``), so the front
            # is the front of the task's own group.
            .filter(background=task.background)
            .exclude(pk=task.pk))
    front = mine.order_by('queue_seq', 'id').values_list(
        'queue_seq', 'id').first()
    if front is None:
        return None
    front_seq, front_id = front
    if (task.queue_seq, task.pk) < (front_seq, front_id):
        return None
    return front_seq - 1


def _record_requester(task, username):
    """Anota que ``username`` TAMBIEN pidio esta tarea. Escribe si hace falta.

    Devuelve True cuando la tarea gana un peticionario NUEVO, que es lo unico
    que merece adelantarla.

    Reporte de comunidad (Eclipsia): "multiple people asking to analyse the
    same position should give it more precedence".  El segundo que pide algo
    ya encolado no recibe tarea propia — seria trabajo duplicado, y hasta hoy
    era ademas una fila muerta que la absorcion tenia que barrer despues — asi
    que lo que recibe es sitio en la que ya existe: su nombre en la fila (y
    con el, el aviso cuando aterrice) y un escalon de precedencia por cada
    persona que espera (§ ``live_request.SERVICE_KEYS``).

    SIN NOMBRE NO HAY VOTO.  Un click sin sesion no se distingue del anterior
    — es la misma decision que ya toma el reparto justo con la marea anonima,
    y por el mismo motivo: lo que no se puede distinguir no se puede contar.
    Lo que si hace un nombre nuevo sobre una peticion anonima es ADOPTARLA:
    pasa a ser suya, con su afinidad y su aviso, porque hasta ahora no era de
    nadie.
    """
    if not username or task.state not in (AnalysisTask.TState.PENDING,
                                          AnalysisTask.TState.LEASED):
        return False
    if not task.requested_by:
        # Adopting is not joining: the row becomes this name's request, and
        # its wait in that name's queue starts now.
        task.requested_by = username
        task.save(update_fields=['requested_by', _stamp_request(task)])
        return False
    if username == task.requested_by or username in (task.also_requested_by
                                                     or []):
        return False
    task.also_requested_by = list(task.also_requested_by or []) + [username]
    task.backers = len(task.also_requested_by)
    task.save(update_fields=['also_requested_by', 'backers'])
    return True


def add_requester(task, username):
    """Suma un peticionario Y le compra el frente de la cola de su autor.

    Las dos mitades del mismo trato, en una sola puerta: quien llama solo
    tiene que saber que alguien mas pidio esto.  Adelantar es lo que pone la
    peticion donde el recuento de personas decide de verdad — el escalon de
    ``backers`` desempata entre las que cobran a la vez, y las que cobran a la
    vez son las primeras de cada cuenta.

    No es un privilegio nuevo: adelantar una peticion propia ya lo puede hacer
    su autor con un click (§ ``views.api_queue_bump``), asi que sumarse a una
    ajena no compra nada que su autor no tuviera.

    Y ADEMAS LE PRESTA SU CARRIL, si el suyo esta mas despejado.  Adelantar
    dentro de la cola del autor no sirve de nada cuando esa cola entera esta
    detras de todo el mundo: era el aviso de Eclipsia del 15-ago sobre una
    peticion de soothdest, con el autor a unas 2.690 filas de profundidad.  El
    carril se resuelve AQUI y no en el orden de servicio porque los candidatos
    viven en una lista JSON y sus cargas son agregados sobre la misma tabla que
    la ventana esta recorriendo: ninguna de las dos cosas cabe en la unica
    sentencia que el arriendo puede permitirse.  Aqui cuesta un agregado
    pequeno sobre un click que ya escribe (§ ``lanes.effective_account``).
    """
    if not _record_requester(task, username):
        return False
    _resolve_lane_account(task)
    if task.state != AnalysisTask.TState.PENDING:
        # Ya esta en un motor: el orden de la cola no le dice nada, y lo unico
        # que faltaba — el aviso cuando aterrice — ya esta anotado.
        return True
    seq = front_of_own_queue(task)
    if seq is not None:
        task.queue_seq = seq
        task.save(update_fields=['queue_seq'])
    return True


def withdraw_requester(task, now=None):
    """Saca a su AUTOR de una peticion pendiente. Devuelve que le paso a la fila.

    Peticion de comunidad (asfault): "is there a way to cancel requests before
    they have started - for when you accidentally request analysis for some
    already deeply analysed line".

    DOS FINALES, Y LOS DECIDE QUIEN MAS ESPERA:

    * ``'handed-over'`` — la peticion tenia MAS PETICIONARIOS
      (§ ``also_requested_by``, desplegado ayer).  Cancelar retira TU parte, no
      la de los demas: el primero de los que se sumaron pasa a ser el autor y
      la fila sigue en la cola con su presupuesto y su generacion intactos.
      Cerrarla seria darle a una persona el poder de tirar la peticion de
      otras, que es exactamente lo contrario de lo que compro el recuento de
      personas.
    * ``'cancelled'`` — no la esperaba nadie mas, asi que la fila sale de la
      cola con ``CANCELLED`` (§ ``AnalysisTask.TState``, por que ese estado y
      no la absorcion).

    ``queue_seq`` VUELVE A CERO al cambiar de dueno, y no es un detalle: ese
    numero es un sitio DENTRO de la cola de un peticionario concreto
    (§ ``front_of_own_queue``), y heredado tal cual pondria la fila en un lugar
    de la cola nueva que su dueno nuevo no eligio.  Cero es "nunca se toco",
    que es literalmente cierto de esta fila en la cola a la que llega.

    Quien llama es el dueno de la transaccion y ya comprobo lo suyo: que la
    fila es de quien la retira y que sigue PENDING.  LEASED no llega hasta
    aqui nunca — eso ya esta en un motor y cierra solo, con sus nodos y su
    maquina.
    """
    backers = list(task.also_requested_by or [])
    if backers:
        task.requested_by = backers[0]
        task.also_requested_by = backers[1:]
        task.backers = len(backers) - 1
        task.queue_seq = 0
        task.save(update_fields=['requested_by', 'also_requested_by',
                                 'backers', 'queue_seq'])
        # EL CARRIL SE VUELVE A RESOLVER, por lo mismo que ``queue_seq`` vuelve
        # a cero: la fila cambio de dueno, asi que el prestamo de carril que
        # tenia hablaba de un reparto de peticionarios que ya no existe.  El
        # que se marcha puede ser justo el que prestaba el suyo, y el que entra
        # puede ser el que ya lo prestaba — y entonces el prestamo sobra,
        # porque prestarse el carril a uno mismo es lo que ya significa el
        # vacio (§ ``lanes.effective_account``).
        _resolve_lane_account(task)
        return 'handed-over'
    AnalysisTask.objects.filter(pk=task.pk).update(
        state=AnalysisTask.TState.CANCELLED, completed=now or timezone.now())
    return 'cancelled'


def clear_own_queue(username, now=None):
    """Retira a ``username`` de TODO lo que tiene esperando.

    Peticion de comunidad (Eclipsia, dos veces): una racha de peticiones que ya
    no se quieren se deshacia de una en una, y quien encola mil quinientas en
    una hora no vuelve a pulsar mil quinientas veces.

    Devuelve ``(retiradas, traspasadas)`` con la MISMA semantica por fila que
    el boton de una sola (§ ``withdraw_requester``): lo que otra persona
    tambien pidio cambia de dueno y sigue en la cola, y solo lo que no esperaba
    nadie mas sale de ella.

    DOS SENTENCIAS Y NO UNA POR FILA.  El caso que existe de verdad es el de la
    racha larga, y recorrerla en Python seria mil quinientos ``UPDATE``.  Lo
    que se recorre es solo lo que tiene mas peticionarios — cada traspaso va a
    un nombre distinto, asi que eso no es un ``UPDATE`` en bloque — y eso son
    unas pocas filas: sumarse a una peticion ajena es raro por construccion
    (hay que pedir LO MISMO mientras sigue viva).

    ``backers`` es la llave de la particion y no la lista JSON, por lo mismo
    que la columna existe: contar los elementos de un JSON no se escribe igual
    en SQLite que en PostgreSQL (§ ``AnalysisTask.backers``).  Es ademas la
    misma columna con la que el orden de servicio desempata, asi que si alguna
    vez se desincronizara de la lista, la cola ya estaria mal antes que esto.

    IDEMPOTENTE por construccion: el filtro es ``PENDING``, y a la segunda
    llamada no queda ninguna.
    """
    if not username:
        return 0, 0
    now = now or timezone.now()
    mine = AnalysisTask.objects.filter(source=AnalysisTask.Source.USER,
                                       requested_by=username,
                                       state=AnalysisTask.TState.PENDING)
    handed = withdrawn_by_hand = 0
    for task in mine.filter(backers__gt=0):
        # El recuento sale del RESULTADO y no del filtro que la trajo:
        # ``backers`` es un espejo de la lista, y una fila cuyo contador se
        # hubiera adelantado a su lista se retira de verdad en vez de
        # traspasarse.  Contarla como traspasada le diria a su autor que su
        # peticion sigue viva bajo otro nombre cuando ya no esta.
        if withdraw_requester(task, now=now) == 'handed-over':
            handed += 1
        else:
            withdrawn_by_hand += 1
    # ``mine`` se vuelve a evaluar: lo traspasado ya es de otro y no entra.
    cancelled = mine.filter(backers=0).update(
        state=AnalysisTask.TState.CANCELLED, completed=now)
    return cancelled + withdrawn_by_hand, handed


def restore_cancelled(task):
    """Devuelve a la cola una peticion retirada. DESHACER, no pedir de nuevo.

    Es lo que sostiene que cancelar una sola sea un click sin confirmacion: el
    error se deshace con otro click, y lo que vuelve es LA MISMA fila — su
    presupuesto, su generacion, su ruta y su sitio en la cola — no una peticion
    nueva que volveria a entrar por el suelo de la escalera.

    Devuelve False si ya no hay nada que deshacer: la fila volvio por otra via
    o la posicion se cerro mientras tanto, y resucitar una peticion sobre algo
    ya decidido crearia justo el zombi que el cierre barre
    (§ ``_emit_closure_events``).
    """
    if task.state != AnalysisTask.TState.CANCELLED:
        return False
    if task.position.status != 'UNKNOWN':
        return False
    AnalysisTask.objects.filter(pk=task.pk,
                                state=AnalysisTask.TState.CANCELLED).update(
        state=AnalysisTask.TState.PENDING, completed=None)
    return True


def _resolve_lane_account(task):
    """Reescribe ``lane_account`` con el mejor colocado de sus peticionarios.

    Se recalcula cada vez que cambia el CONJUNTO de peticionarios, que es
    cuando la respuesta puede cambiar.  No se recalcula despues: la asignacion
    es una foto, y si el respaldo elegido llena luego su propia cola la
    peticion viaja en un carril que ya no es el mas ligero.  Eso esta acotado
    — para entonces la peticion ya esta cerca del frente de ese carril — y se
    ve en la pagina de carriles, que es donde debe tomarse la siguiente
    decision sobre ella.
    """
    from . import lanes
    names = [name for name in
             [task.requested_by] + list(task.also_requested_by or []) if name]
    lane = lanes.effective_account(task.requested_by, task.also_requested_by,
                                   lanes.charged_loads(names))
    if lane != task.lane_account:
        task.lane_account = lane
        task.save(update_fields=['lane_account'])


def ladder_exhausted(pos):
    """True when the visitor ladder has nothing left to buy on ``pos`` itself.

    Read-only.  The view needs it to keep click deduplication anchored on
    the parent even though the request then places its tasks below it
    (§ ``request_subtree``).
    """
    if pos.status != 'UNKNOWN':
        return False
    completed_max = _completed_max_budget(pos)
    return (completed_max is not None
            and completed_max >= REQUEST_BUDGET_LADDER[-1])


def _next_rung(completed_max):
    """El peldano que le toca comprar a lo ya COMPLETADO: el primero por
    encima, o el ultimo cuando no queda ninguno."""
    if completed_max is None:
        return REQUEST_BUDGET_LADDER[0]
    for candidate in REQUEST_BUDGET_LADDER:
        if candidate > completed_max:
            return candidate
    return REQUEST_BUDGET_LADDER[-1]


def request_ladder_state(pos):
    """``(completed_max, peldano que toca)`` de esta posicion, sin escribir.

    Una sola consulta para las dos respuestas.  Existe para que el explorador
    pueda pintar el selector de profundidad con EL MISMO peldano por defecto
    que comprara el click (§ ``depth.context``): dos calculos separados del
    "siguiente peldano" es como una pagina acaba prometiendo un presupuesto y
    la vista encolando otro.
    """
    completed_max = _completed_max_budget(pos)
    return completed_max, _next_rung(completed_max)


def _apply_lifo_preference(task, requested_by):
    """P5 (comunidad, 3-0, 28-ago-2026): "newest first" por cuenta.

    La cuenta que activo la preferencia encola cada peticion nueva al frente
    de su propia cola, con la misma pieza que el boton Move to front
    (v. ``front_of_own_queue``): hereda el sitio de su primera pendiente y no
    mueve a nadie ajeno.  Sin preferencia no cambia un solo byte del camino
    historico.
    """
    if not requested_by:
        return
    from .models import ContributorPref
    if not ContributorPref.objects.filter(account=requested_by,
                                          lifo_queue=True).exists():
        return
    seq = front_of_own_queue(task)
    if seq is not None:
        task.queue_seq = seq
        task.save(update_fields=['queue_seq'])


def _stamp_request(task, now=None):
    """Mark ``task`` as a request made NOW.  Returns the field to save.

    For the paths that turn a row which already exists into somebody's
    request: a revived withdrawal, a server row promoted to USER, an
    anonymous request a name adopts.  ``created`` still says when the row was
    born; ``requested_at`` is what every "how long has this waited" reads
    (§ ``AnalysisTask.requested_at``).  Joining a request, moving it to the
    front and undoing a withdrawal do not come here: none of them is a new
    request.
    """
    task.requested_at = now or timezone.now()
    return 'requested_at'


def _revive_withdrawn(task, budget, multipv, requested_by='', route='',
                      source=AnalysisTask.Source.USER, background=False):
    """Bring a withdrawn row back as the request being made NOW.

    (position, generation) is unique, so a withdrawn row keeps the slot of its
    generation and nothing can be created next to it: a later purchase either
    comes back through this row or does not happen.

    NOTHING OF THE OLD REQUEST SURVIVES.  The author is whoever asks now, the
    backers and the place in the queue start from zero, and the budget is the
    one being asked for now.  It used to be the larger of the two, which let a
    request nobody wanted any more set the price of the next one: a row
    withdrawn at 512M, 2B or 10B came back at that budget whatever rung the
    next person picked ("impossible to send a 128M here", Eclipsia, 11-Oct;
    7,255 positions were in that state that day).  Withdrawing buys nothing
    and commits nobody (§ ``AnalysisTask.TState``), so there is nothing for
    the old budget to hold on to.

    Undoing a withdrawal is a different thing and has its own path
    (§ ``restore_cancelled``), which does return the row exactly as it was.

    Where the row lands in its author's queue is the caller's business, as it
    is for a row the caller creates: only the single request applies the
    newest-first preference (§ ``_apply_lifo_preference``).

    An ABSORBED row (§ ``is_absorbed``) comes back through here as well.  It
    is the same dead row on the same slot, reached by a different road.
    """
    task.state = AnalysisTask.TState.PENDING
    task.completed = None
    task.budget_nodes = budget
    task.source = source
    task.requested_by = requested_by
    task.also_requested_by = []
    task.backers = 0
    task.queue_seq = 0
    task.route = route
    task.multipv = multipv
    # The priority is the new request's too (§ AnalysisTask.background).
    task.background = background
    _stamp_request(task)
    task.save(update_fields=['state', 'completed', 'budget_nodes',
                             'source', 'requested_by', 'also_requested_by',
                             'backers', 'queue_seq', 'route', 'multipv',
                             'requested_at', 'background'])


def _merge_priority(task, background, fresh=False):
    """Apply a request's priority to a row it lands on.  Returns the fields
    to save (empty when nothing changed).

    ``fresh`` is a row that only now becomes a request (server work promoted
    to the visitor band): it takes this request's priority as it is.  On a
    row that already is a request a normal one wins: a normal request clears
    the background flag and a background one never sets it
    (§ ``AnalysisTask.background``).
    """
    wanted = background if fresh else (task.background and background)
    if wanted == task.background:
        return []
    task.background = wanted
    return ['background']


def _request_rung(pos, requested_by='', route='', budget_floor=None,
                  only_if_missing=False, only_unexplored=False,
                  background=False):
    """Buy the next ladder rung for ONE position. The caller owns the tx.

    Devuelve 'queued' | 'already-queued' | 'already-solved', o el centinela
    interno _LADDER_EXHAUSTED cuando el ultimo peldano ya esta COMPLETED:
    repetirlo seria gastar 2B en una busqueda que ya tenemos.
    ``requested_by`` y ``route`` viajan a la tarea (afinidad y orden de
    jugadas del peticionario); nunca PISAN lo ya guardado (el primer click
    conserva autoria y ruta).

    ``budget_floor`` es el peldano ELEGIDO por quien tiene derecho a elegirlo
    (§ ``depth``), ya validado por la vista.  Solo puede SUBIR el suelo, nunca
    bajarlo: una eleccion no puede abaratar una peticion por debajo de lo que
    la escalera compraria sola, asi que un peldano ya gastado (o cualquier cosa
    por debajo del que toca) no cambia absolutamente nada.

    ``only_if_missing`` IS THE OTHER QUESTION, and it is opt-in.  The ladder
    answers "search this deeper than last time": asked twice, it climbs.  A
    script that wants a position to HAVE a 128M search cannot ask that without
    risking the climb, because the first search can land between its look and
    its request, and then the same call buys 512M ("All I want is for my
    script not to accidentally trigger a search deeper than 128 MNodes",
    Torom, 11-Oct).  With the flag the budget is a target, the chosen rung or
    the first one:

    * a search that actually ran already covers it: nothing is bought and the
      answer is ``already-analyzed``, with the budget that covers it;
    * otherwise the purchase is made as always but never above the target,
      whatever the ladder, the visit count or a bought-but-unsearched rung
      would have asked for.

    Both are decided after the row lock below, so two callers cannot slip
    past each other.  A live request somebody else made at a larger budget is
    joined as it stands: it is theirs, and this call did not cause it.

    ``only_unexplored`` is for a door that only buys a FIRST look
    (§ ``views.api_public_request_children``): it picked the position because
    nobody had searched it, and a search that landed since must not turn that
    into a deeper one.  Asked again under the same lock: a position that is
    no longer unexplored (§ ``is_unexplored``) answers ``already-analyzed``
    and nothing is bought."""
    # The caller may hold a stale Position instance while another submit has
    # just advanced visits. Lock and refresh before choosing the generation so
    # a 512M/2B request cannot accidentally target the completed rung.
    pos = Position.objects.select_for_update().get(pk=pos.pk)
    if pos.status != 'UNKNOWN':
        return 'already-solved'
    if only_unexplored and not is_unexplored(pos):
        return RequestOutcome('already-analyzed',
                              completed_budget=searched_budget(pos))
    target = None
    if only_if_missing:
        target = budget_floor or REQUEST_BUDGET_LADDER[0]
        searched = searched_budget(pos)
        if searched is not None and searched >= target:
            return RequestOutcome('already-analyzed',
                                  completed_budget=searched)
    completed_max = _completed_max_budget(pos)
    if (target is None and completed_max is not None
            and completed_max >= REQUEST_BUDGET_LADDER[-1]):
        return _LADDER_EXHAUSTED
    floor = _next_rung(completed_max)
    clamp = _short_mate_clamp(pos)
    if clamp is not None and clamp[0] > (completed_max or 0):
        # Un mate corto con distancia conocida se VERIFICA, y una verificacion
        # no tiene por que entrar por el suelo de la escalera de peticiones: el
        # click quiere cerrar el nodo, no excavarlo.  La condicion es lo que
        # impide que esto se vuelva un techo — en cuanto lo ya COMPLETADO
        # alcanza al clamp, la escalera recupera el mando y el siguiente click
        # escala como siempre.
        floor = clamp[0]
    floor = max(floor, budget_for(pos))
    if budget_floor:
        # Va el ULTIMO y es un maximo, asi que gana tambien al carve-out del
        # mate corto: ese abarata la PRIMERA mirada de un nodo que reclama M2,
        # y quien elige 2B a mano no esta pidiendo una verificacion barata.
        floor = max(floor, budget_floor)
    if target is not None:
        floor = min(floor, target)
    task, created = AnalysisTask.objects.get_or_create(
        position=pos, generation=pos.visits,
        defaults={'budget_nodes': floor, 'source': 'USER',
                  'requested_by': requested_by, 'route': route,
                  'requested_at': timezone.now(), 'background': background,
                  'multipv': multipv_for(pos.visits, floor, clamp=clamp)})
    if created:
        _apply_lifo_preference(task, requested_by)
        return 'queued'
    if task.state == AnalysisTask.TState.CANCELLED:
        # Aqui hubo una peticion y su autor la retiro (§ ``withdraw_requester``).
        # La unicidad (posicion, generacion) deja el HUECO ocupado por esa fila,
        # asi que pedir otra vez no puede crear una nueva: o se revive esta, o
        # la posicion se queda sin poder pedirse nunca mas — que seria convertir
        # un boton de deshacer en una condena.
        _revive_withdrawn(task, floor,
                          multipv_for(pos.visits, floor, clamp=clamp),
                          requested_by, route, background=background)
        _apply_lifo_preference(task, requested_by)
        return 'queued'
    if is_absorbed(task):
        # AN ABSORBED ROW HOLDS THE SLOT TOO, and it did worse than a withdrawn
        # one: this function fell through to 'already-queued', so the page
        # said "queued" and nothing was.  It happens to an OPEN position when
        # it has a second task waiting on the next generation and the search
        # that lands first covers that task's budget
        # (§ ``ingest_queue._absorb_shadowed``).  The landing moves the visit
        # count onto the very generation the absorbed row sits on, and from
        # then on every request for the position met that row (97 open
        # positions on 11-Oct, the oldest from 12-Aug).
        #
        # It comes back through the same row for the same reason a withdrawn
        # one does, and the next generation is not a way out: the search that
        # completed there would be sitting on the slot the visit count points
        # at after it lands, and the position would be stuck again one search
        # later.
        _revive_withdrawn(task, floor,
                          multipv_for(pos.visits, floor, clamp=clamp),
                          requested_by, route, background=background)
        _apply_lifo_preference(task, requested_by)
        return 'queued'
    if task.state == 'PENDING':
        # An anonymous visitor's request that a signed-in one asks for again
        # becomes theirs (§ ``_record_requester``).  The receipt says so: the
        # bare "In the queue" read as nothing having happened (cz_eclipsia
        # and Opabinia, 3-Nov-2026).
        adopted = (bool(requested_by) and not task.requested_by
                   and task.source == 'USER')
        task.budget_nodes = max(task.budget_nodes, floor)
        promoted = task.source != 'USER'
        fields = (['source', 'budget_nodes', 'requested_by', 'route']
                  + _merge_priority(task, background, fresh=promoted))
        task.source = 'USER'   # promocion: al frente de la cola
        if requested_by and not task.requested_by:
            task.requested_by = requested_by
        if route and not task.route:
            task.route = route
        if promoted or adopted:
            # Server work becoming a request, or an anonymous request taking
            # a name: either way a request made now, on an old row.
            fields.append(_stamp_request(task))
        task.save(update_fields=fields)
        # OTRA PERSONA pidiendo lo mismo.  No se crea una fila paralela — dos
        # motores buscando la misma posicion con el mismo presupuesto es
        # trabajo tirado, y la fila de mas acababa siendo un zombi que la
        # absorcion tenia que barrer — pero tampoco se pierde: queda anotada en
        # la que ya existe, con su aviso y su escalon de precedencia.
        add_requester(task, requested_by)
        if promoted:
            return 'queued'
        if adopted:
            return RequestOutcome('already-queued', adopted=True)
    elif task.state == 'LEASED':
        if task.budget_nodes < floor:
            # The running engine cannot change its ``go nodes`` command.
            # Keep the user's deeper request as the next generation
            # instead of logging it as satisfied and silently losing it.
            follow_up = (AnalysisTask.objects.filter(
                position=pos, state=AnalysisTask.TState.PENDING,
                generation__gt=task.generation)
                .order_by('generation').first())
            if follow_up is None:
                generation = max(pos.visits + 1, task.generation + 1)
                while AnalysisTask.objects.filter(
                        position=pos, generation=generation).exists():
                    generation += 1
                AnalysisTask.objects.create(
                    position=pos, generation=generation,
                    budget_nodes=floor, source='USER',
                    requested_by=requested_by, route=route,
                    requested_at=timezone.now(), background=background,
                    multipv=multipv_for(generation, floor, clamp=clamp))
            else:
                follow_up.budget_nodes = max(follow_up.budget_nodes, floor)
                fields = (['budget_nodes', 'source', 'requested_by', 'route']
                          + _merge_priority(
                              follow_up, background,
                              fresh=follow_up.source != 'USER'))
                if follow_up.source != 'USER' or (
                        requested_by and not follow_up.requested_by):
                    fields.append(_stamp_request(follow_up))
                follow_up.source = 'USER'
                if requested_by and not follow_up.requested_by:
                    follow_up.requested_by = requested_by
                if route and not follow_up.route:
                    follow_up.route = route
                follow_up.save(update_fields=fields)
            return 'queued'
        # The existing lease already satisfies the requested rung. Mark it
        # as visitor-requested so subsequent clicks can be deduplicated
        # without consuming the hourly allowance repeatedly.
        fields = _merge_priority(task, background,
                                 fresh=task.source != 'USER')
        if task.source != 'USER':
            task.source = 'USER'
            fields += ['source', _stamp_request(task)]
        if fields:
            # A running search is not reordered by this, but the flag stays
            # right if the lease is ever handed back to the queue.
            task.save(update_fields=fields)
        # Sumarse a algo que YA esta en un motor no cambia ningun orden, pero
        # sigue habiendo alguien esperando el resultado: sin su nombre en la
        # fila, la campana solo sonaba para el primero.
        add_requester(task, requested_by)
    return 'already-queued'


def _frontier_rank(child, stm_white):
    """Explorer convention: an unanalysed child outranks a known bad one.

    "Unanalysed" has to mean no knowledge at all, not merely no eval of its
    own: a child whose subtree already backed a value IS informed, and ranking
    it as a blank sends visitor clicks at lines the tree has already judged.
    """
    known = best_known_eval(child)
    if known is None:
        return -9_999.5
    return known if stm_white else -known


def _rank_frontier(parent, moves):
    """``(ranked, informed)``: the unsolved children of ``parent``, best first.

    ``moves`` are the parent's ``(move_uci, child)`` pairs in movegen order;
    a child only needs ``key``, ``status``, ``eval_cp`` and ``backed_eval``.
    Ordering, by decreasing trust:

    1. the parent's stored MultiPV (``last_analysis``) — the engine's own
       ranking of the moves it just searched, emitted best first;
    2. what the tree already knows about each child (eval from the mover's
       point of view, the same convention the explorer's move table uses);
    3. nothing at all, in which case the legal-move order stands in for the
       ordering we do not have, and ``informed`` says so.

    Solved children never take a slot: an OR node cannot be proven through
    them and an AND node has nothing left to ask of them.  Two moves can lead
    to the same child (a capture that promotes explodes whatever it promotes
    to), and the child is ranked once.
    """
    stm_white = parent.fen.split()[1] == 'w'
    by_move, live, listed = {}, [], set()
    for move, child in moves:
        if child.status != 'UNKNOWN':
            continue
        by_move.setdefault(move, child)
        if child.key not in listed:
            listed.add(child.key)
            live.append(child)

    ranked, seen = [], set()
    for line in (parent.last_analysis or []):
        move = line.get('move') if isinstance(line, dict) else None
        child = by_move.get(move)
        if child is not None and child.key not in seen:
            seen.add(child.key)
            ranked.append(child)
    rest = [c for c in live if c.key not in seen]
    informed = bool(ranked) or any(c.eval_cp is not None for c in rest)
    # Stable sort over legal-move order: with no eval at all the fallback is
    # literally "the first N legal moves".
    rest.sort(key=lambda c: -_frontier_rank(c, stm_white))
    ranked.extend(rest)
    return ranked, informed


def _frontier_width(attacker_to_move, informed):
    """How many of the ranked children a node takes."""
    if attacker_to_move:  # OR node: one good try is enough to prove the branch
        return FRONTIER_OR_WIDTH if informed else FRONTIER_BLIND_WIDTH
    return FRONTIER_AND_CAP  # AND node: every reply has to be answered


def _frontier_children(parent, limit=None):
    """Unsolved children worth buying next, best first and already sliced.

    The ranking is ``_rank_frontier``'s.  White is the attacker here: an OR
    node is White to move.  ``limit`` is what a descending click has left of
    its budget, so an entire descent still fits inside one FRONTIER_CLICK_CAP
    allowance.
    """
    # order_by('id') keeps the movegen order expand() wrote the edges in.
    edges = (Edge.objects.filter(parent=parent).select_related('child')
             .order_by('id'))
    ranked, informed = _rank_frontier(
        parent, [(edge.move_uci, edge.child) for edge in edges])
    width = _frontier_width(parent.fen.split()[1] == 'w', informed)
    width = min(width, FRONTIER_CLICK_CAP)
    if limit is not None:
        width = min(width, max(0, limit))
    return ranked[:width]


def _ladder_spent_keys(children):
    """Which of these children have nothing left to buy, in one aggregate.

    The descent probes a whole level at a time and only buys at the level
    where it stops, so calling ``_request_rung`` child by child on the way
    down would put thousands of statements inside a single click's write
    transaction to learn what one grouped query already says.
    """
    keys = [child.key for child in children]
    if not keys:
        return set()
    top_rung = REQUEST_BUDGET_LADDER[-1]
    rows = (AnalysisTask.objects
            .filter(position_id__in=keys,
                    state=AnalysisTask.TState.COMPLETED)
            .values('position_id')
            .annotate(top=Max('budget_nodes')))
    return {row['position_id'] for row in rows
            if row['top'] is not None and row['top'] >= top_rung}


def _ensure_expanded(pos):
    """Materialise the legal edges of a level before anyone reads it.

    A ladder can be spent on a position whose edges were never written (a
    task completed without its analysis ever being ingested), and both the
    descent probe and the frontier selection read edges before deciding
    anything, so the level has to exist first.  Returns the locked row.
    """
    if pos.expanded or pos.status != 'UNKNOWN':
        return pos
    pos = Position.objects.select_for_update().get(pk=pos.pk)
    expand(pos)
    return pos


def _expand_frontier(parent, limit=None, requested_by='', route='',
                     background=False):
    """Spend an exhausted request one ply deeper, proof-number style.

    Every selected child re-enters the ordinary ladder at its own natural
    floor (typically 128M).  A child whose own ladder is already spent is
    counted and left alone here; following it is the descent's job, and only
    when EVERY candidate at this level is spent.

    ``route`` es la ruta declarada del peticionario hasta ``parent``: cada
    hija compra su tarea con ``ruta + su jugada`` y el aviso de vuelta habla
    en el orden del autor (sin esto, los avisos de un swap salian en linaje
    canonico — mismo bug que el click masivo).
    """
    parent = Position.objects.select_for_update().get(pk=parent.pk)
    expand(parent)   # no-op once the legal edges already exist
    ucis = {}
    if route:
        ucis = {e.child_id: e.move_uci
                for e in Edge.objects.filter(parent=parent)}
    counts = {'children_considered': 0, 'children_queued': 0,
              'children_solved': 0, 'children_exhausted': 0}
    for child in _frontier_children(parent, limit=limit):
        counts['children_considered'] += 1
        child_route = (route + ',' + ucis[child.key]
                       if route and child.key in ucis else '')
        outcome = _request_rung(child, requested_by, child_route,
                                background=background)
        if outcome == _LADDER_EXHAUSTED:
            counts['children_exhausted'] += 1
        elif outcome == 'already-solved':
            counts['children_solved'] += 1
        else:
            counts['children_queued'] += 1
    return counts


def _descent_outcome(status, stop, node, plies, totals):
    """One payload shape for both endings, so the UI never branches on keys."""
    return RequestOutcome(status, descent_plies=plies, descent_key=node.key,
                          descent_stop=stop, **totals)


def _descend_frontier(pos, requested_by='', route='', background=False):
    """Follow the spent line down until the click finds something to buy.

    Proof-number search does not give up on a node whose whole frontier is
    already searched: it walks to the most-proving node and grows the tree
    there.  This is the same move.  While every candidate at the current
    level has a spent ladder there is nothing left to buy here, so the
    request follows the single most promising one and asks the same question
    one ply lower:

      * an OR node (the attacker to move) only needs one good try, so the
        best eval leads;
      * an AND node (the defender to move) must survive every reply, so the
        unsolved child that is best FOR THE DEFENDER leads — the answer that
        is hardest to refute.

    Both are the same sentence in ``_frontier_children`` order, which ranks
    by the mover's own point of view.  Solved nodes are never followed: there
    is no question left to ask of them.  The visited set keeps a
    transposition cycle from looping (1.Nf3 Nf6 2.Ng1 Ng8 IS the start
    position once the counters are stripped) and the whole descent shares one
    FRONTIER_CLICK_CAP budget plus one hard ply guard.

    The way down writes nothing but the edges a level needs to be readable at
    all: a descent that finds everything reachable spent or solved answers
    'saturated' and has bought nothing.

    Only the breadth swap walks this way now.  Past the ladder, a plain
    request buys the subtree instead (§ ``request_subtree``).
    """
    totals = {'children_considered': 0, 'children_queued': 0,
              'children_solved': 0, 'children_exhausted': 0}
    visited = {pos.key}
    node, plies, walked_route = pos, 0, route
    while True:
        remaining = FRONTIER_CLICK_CAP - totals['children_queued']
        if remaining <= 0:
            return _descent_outcome('saturated', 'budget-spent', node,
                                    plies, totals)
        node = _ensure_expanded(node)
        children = _frontier_children(node, limit=remaining)
        spent = _ladder_spent_keys(children)
        if len(spent) < len(children):
            for name, value in _expand_frontier(
                    node, limit=remaining,
                    requested_by=requested_by,
                    route=walked_route, background=background).items():
                totals[name] += value
            return _descent_outcome('expanded', 'queued', node, plies, totals)
        # Every candidate here is spent: charge the level and step down.
        totals['children_considered'] += len(children)
        totals['children_exhausted'] += len(children)
        following = next((c for c in children if c.key not in visited), None)
        if following is None:
            return _descent_outcome('saturated', 'no-candidate', node,
                                    plies, totals)
        if plies >= FRONTIER_DESCENT_MAX_PLIES:
            return _descent_outcome('saturated', 'depth-guard', node,
                                    plies, totals)
        if walked_route:
            # La ruta del autor se alarga con cada paso del descenso; si la
            # arista no aparece (transposicion rara), la ruta se suelta y de
            # ahi para abajo el aviso hablara en canonico — honesto, no roto.
            step = Edge.objects.filter(parent=node, child=following) \
                               .values_list('move_uci', flat=True).first()
            walked_route = (walked_route + ',' + step) if step else ''
        visited.add(following.key)
        node, plies = following, plies + 1


# ---------------- the subtree request ----------------
#
# What the 10B rung became: the same nodes, spent as up to SUBTREE_TASK_CAP
# searches of SUBTREE_SEARCH_NODES on the lines below the position.  Two doors
# lead here, and both are a request somebody made on purpose: the plain
# button once the 2B search of the position has run, and the last stop of the
# depth slider (``SUBTREE_REQUEST_NODES``, also the API's ``budget``).

SUBTREE_EVENT = 'SUBTREE_REQUEST'


class _SubtreeChild:
    """A child as the subtree walk reads it: one edge row and nothing more.

    The attributes carry the names of the ``Position`` columns they come
    from, so ``_rank_frontier`` and ``best_known_eval`` read it the way they
    read a position, and the walk never loads a whole row per child.
    """

    __slots__ = ('key', 'status', 'eval_cp', 'backed_eval')

    def __init__(self, key, status, eval_cp, backed_eval):
        self.key = key
        self.status = status
        self.eval_cp = eval_cp
        self.backed_eval = backed_eval


class _SubtreeParent:
    """A position the walk reads below: what the ranking needs, and the
    requester's route down to it ('' when they declared none)."""

    __slots__ = ('key', 'fen', 'last_analysis', 'route')

    def __init__(self, key, fen, last_analysis, route):
        self.key = key
        self.fen = fen
        self.last_analysis = last_analysis
        self.route = route


def _subtree_attacker_white(pos):
    """The attacker of a subtree request: the side the position's value
    favours.

    ``backed_eval`` first and the position's own eval when nothing is
    backed, White-POV like every value column.  A position that favours
    nobody (no value, or exactly 0) keeps White, which is what the frontier
    expansion has always assumed.
    """
    value = pos.backed_eval if pos.backed_eval is not None else pos.eval_cp
    return value is None or value >= 0


def _subtree_parents(entries):
    """The positions of one chunk of the walk, ready to be read below.

    ``entries`` are ``(key, route)`` pairs in walk order, and so is the
    result.  One statement for the rows.  A position whose search ran but
    whose edges were never written (a task completed without its analysis
    ever being ingested) is expanded first, as the frontier descent does
    (§ ``_ensure_expanded``); a position that closed since the walk met it is
    dropped, because nothing below it is left to ask.
    """
    rows = {key: (fen, analysis, expanded, status)
            for key, fen, analysis, expanded, status in
            Position.objects.filter(key__in=[key for key, _route in entries])
            .values_list('key', 'fen', 'last_analysis', 'expanded',
                         'status')}
    parents = []
    for key, route in entries:
        if key not in rows:
            continue
        fen, analysis, expanded, status = rows[key]
        if status != 'UNKNOWN':
            continue
        if not expanded:
            expand(Position.objects.select_for_update().get(pk=key))
        parents.append(_SubtreeParent(key, fen, analysis, route))
    return parents


def _subtree_replies(parent_keys):
    """The replies of a chunk of parents in one statement, and how many.

    ``{parent: [(move_uci, child)]}``, each list in movegen order:
    ``order_by('id')`` keeps the order ``expand()`` wrote the edges in.  Only
    the columns the ranking reads come back.
    """
    replies = {key: [] for key in parent_keys}
    if not parent_keys:
        return replies, 0
    count = 0
    rows = (Edge.objects.filter(parent_id__in=parent_keys).order_by('id')
            .values_list('parent_id', 'move_uci', 'child_id', 'child__status',
                         'child__eval_cp', 'child__backed_eval'))
    for parent_id, move, child_id, status, eval_cp, backed_eval in rows:
        replies[parent_id].append(
            (move, _SubtreeChild(child_id, status, eval_cp, backed_eval)))
        count += 1
    return replies, count


def _subtree_candidates(parents, replies, attacker_white, visited):
    """The children one chunk asks about, in walk order: ``(child, route)``.

    The parents come in the order the walk met them, so the best line's
    children come first.  Inside a parent, ``_rank_frontier``'s order sliced
    to the parent's width: an OR node when the attacker of the request is to
    move, an AND node otherwise.  A child the walk already met (a
    transposition, or a cycle back to a position above) keeps the place it
    got first and is not asked about again.
    """
    candidates = []
    for parent in parents:
        moves = replies.get(parent.key, [])
        ranked, informed = _rank_frontier(parent, moves)
        attacker_to_move = (parent.fen.split()[1] == 'w') == attacker_white
        first_move = {}
        for move, child in moves:
            first_move.setdefault(child.key, move)
        for child in ranked[:_frontier_width(attacker_to_move, informed)]:
            if child.key in visited:
                continue
            visited.add(child.key)
            child_route = (parent.route + ',' + first_move[child.key]
                           if parent.route else '')
            candidates.append((child, child_route))
    return candidates


def _subtree_coverage(keys, requested_by):
    """Which of ``keys`` already have their 128M search, in two statements.

    Returns ``(searched, live)``.  ``searched`` holds the positions where a
    search of at least SUBTREE_SEARCH_NODES actually ran: COMPLETED with
    nodes, because an absorbed row bought its rung without anybody searching
    (the line ``searched_budget`` draws).  ``live`` says, for the others,
    whose live task already covers that budget:

    * ``'mine'``: a visitor request this requester is on, as its author or
      as a backer (two anonymous clicks share the one anonymous name, as they
      share a bucket in the fair share);
    * ``'others'``: a visitor request of somebody else;
    * ``'server'``: work the server picked itself (AUTO, FILL) at that
      budget or above.

    A visitor request covers the position at any budget: below 128M it can
    only be a short-mate verification, which the purchase would not raise
    either (§ ``_short_mate_clamp``).  Server work below 128M covers
    nothing, because buying raises it.
    """
    if not keys:
        return set(), {}
    searched = set(AnalysisTask.objects.filter(
        position_id__in=keys, state=AnalysisTask.TState.COMPLETED,
        nodes_searched__gt=0, budget_nodes__gte=SUBTREE_SEARCH_NODES)
        .values_list('position_id', flat=True))
    rest = [key for key in keys if key not in searched]
    live = {}
    if not rest:
        return searched, live
    precedence = ('server', 'others', 'mine')
    rows = (AnalysisTask.objects
            .filter(position_id__in=rest,
                    state__in=(AnalysisTask.TState.PENDING,
                               AnalysisTask.TState.LEASED))
            .filter(Q(source=AnalysisTask.Source.USER)
                    | Q(budget_nodes__gte=SUBTREE_SEARCH_NODES))
            .values_list('position_id', 'source', 'requested_by',
                         'also_requested_by'))
    for key, source, author, backers in rows:
        if source != AnalysisTask.Source.USER:
            whose = 'server'
        elif requested_by == author or (
                requested_by and requested_by in (backers or [])):
            whose = 'mine'
        else:
            whose = 'others'
        if (key not in live
                or precedence.index(whose) > precedence.index(live[key])):
            live[key] = whose
    return searched, live


def request_subtree(pos, requested_by='', route='', background=False):
    """Buy up to SUBTREE_TASK_CAP searches of SUBTREE_SEARCH_NODES below
    ``pos``, on the lines that decide it and the best lines first.

    WHICH POSITIONS.  The frontier expansion's choice, with the attacker
    taken from the position's value (§ ``_subtree_attacker_white``).  Where
    the attacker moves (an OR node) only the top FRONTIER_OR_WIDTH unsolved
    children are worth a search, because one good try proves the branch;
    where the defender moves (an AND node) every unsolved child is, because
    each reply has to be answered.  Solved children never take a slot.

    WHAT A POSITION GETS.  One whose 128M search has run is walked through:
    the walk asks the same question of its children, one ply lower.  One
    without it gets that search and is not walked through, because the
    search is what will order its children.  The purchase is
    ``_request_rung``'s ``only_if_missing`` one, so it never goes above
    128M (a claimed short mate can make it cheaper, § ``_short_mate_clamp``).

    WHOSE SEARCH.  A live task that already covers 128M is never bought
    twice, and it is not walked through either: its search has not landed.
    When the requester is already on it (their name, or the anonymous name
    for an anonymous click), it counts as one of this click's searches, so a
    click repeated while the first one's searches are still waiting buys
    nothing new, however far below they sit.  When it is somebody else's
    request it is theirs, and the click spends its searches elsewhere.  Work
    the server picked itself is promoted to the visitor band by the same
    purchase any request makes, and counts as bought.

    ORDER.  Breadth first, a ply at a time, and inside a ply in the order of
    the lines, the best line's positions first: when the cap cuts, the best
    lines got theirs.

    BOUNDS.  A visited set (the DAG transposes and can close a cycle), the
    descent's ply guard (FRONTIER_DESCENT_MAX_PLIES) and SUBTREE_SCAN_CAP
    child rows read, a level at a time and SUBTREE_CHUNK parents per
    statement.

    Every task goes to the visitor band with ``requested_by`` and the route
    extended with the moves of the path.  Returns 'expanded' when at least
    one search below now counts as this requester's, with the counters the
    page and the API report; 'saturated' when there was nothing to buy; and
    'already-solved' for a closed position.
    """
    with atomic():
        root = Position.objects.get(pk=pos.pk)
        if root.status != 'UNKNOWN':
            return RequestOutcome('already-solved')
        attacker_white = _subtree_attacker_white(root)
        counts = {'searches_queued': 0, 'searches_waiting': 0,
                  'positions_searched': 0, 'positions_others': 0}

        def counted():
            return counts['searches_queued'] + counts['searches_waiting']

        deepest = plies = scanned = 0
        stop = 'exhausted'
        visited = {root.key}
        level = [(root.key, route)]
        while level and stop == 'exhausted':
            if counted() >= SUBTREE_TASK_CAP:
                stop = 'cap'
                break
            if plies >= FRONTIER_DESCENT_MAX_PLIES:
                stop = 'depth-guard'
                break
            plies += 1
            following = []
            for start in range(0, len(level), SUBTREE_CHUNK):
                if scanned >= SUBTREE_SCAN_CAP:
                    stop = 'scan-limit'
                    break
                parents = _subtree_parents(level[start:start + SUBTREE_CHUNK])
                replies, read = _subtree_replies(
                    [parent.key for parent in parents])
                scanned += read
                candidates = _subtree_candidates(parents, replies,
                                                 attacker_white, visited)
                searched, live = _subtree_coverage(
                    [child.key for child, _route in candidates], requested_by)
                for child, child_route in candidates:
                    if counted() >= SUBTREE_TASK_CAP:
                        stop = 'cap'
                        break
                    if child.key in searched:
                        counts['positions_searched'] += 1
                        following.append((child.key, child_route))
                        continue
                    whose = live.get(child.key)
                    if whose == 'mine':
                        counts['searches_waiting'] += 1
                        if not background:
                            # A normal request lifts the requester's own
                            # background searches it counts as its own
                            # (§ ``_merge_priority``).
                            AnalysisTask.objects.filter(
                                position__key=child.key,
                                source=AnalysisTask.Source.USER,
                                state__in=(AnalysisTask.TState.PENDING,
                                           AnalysisTask.TState.LEASED),
                                background=True).update(background=False)
                        continue
                    if whose == 'others':
                        counts['positions_others'] += 1
                        continue
                    # ``Position(key=...)`` is only a handle: the purchase
                    # locks and re-reads the row itself.
                    outcome = _request_rung(Position(key=child.key),
                                            requested_by, child_route,
                                            only_if_missing=True,
                                            background=background)
                    if outcome == 'already-analyzed':
                        # Its search landed between the look and the lock.
                        counts['positions_searched'] += 1
                        following.append((child.key, child_route))
                    elif outcome in ('queued', 'already-queued'):
                        counts['searches_queued'] += 1
                        deepest = plies
                    # 'already-solved': it closed in between, nothing to ask.
                if stop != 'exhausted':
                    break
            level = following
        if counts['searches_queued']:
            DBEvent.objects.create(kind=SUBTREE_EVENT, payload={
                'key': root.key, 'queued': counts['searches_queued'],
                'waiting': counts['searches_waiting'], 'plies': deepest,
                'stop': stop})
        return RequestOutcome('expanded' if counted() else 'saturated',
                              subtree=True, subtree_plies=deepest,
                              subtree_stop=stop, positions_scanned=scanned,
                              **counts)


# Punto 2 del breadth-swap: desacuerdo propio-vs-respaldado que ya mueve el
# veredicto.  Por debajo del umbral es ruido de profundidad; por encima, el
# arbol es fino justo donde soporta carga.
UNCERTAINTY_GAP = 150
UNCERTAINTY_EXPAND_CAP = 4
# Excepcion de profundidad del breadth-swap: cuando el analisis nuevo de un
# hijo refuta la PROPIA linea-1 de un padre (el valor del hijo es peor para
# el que mueve que lo que el padre reclamaba, mas alla del umbral), la
# resolucion no es esperar cobertura de hermanos: es re-buscar el padre a
# ancho completo, que re-arbitre entre sus alternativas o conceda.  La
# guarda direccional retiene el valor viejo A PROPOSITO mientras tanto; sin
# este disparador, esa retencion correcta parecia un backprop roto (tres
# avistamientos de comunidad solo el 29-jul).
WITNESS_REFUTED_CAP = 2


def _witness_refuted_revisit(pos, parent_keys):
    """Encola re-busqueda profunda de los padres cuya linea-1 refuto ``pos``.

    Devuelve cuantas se encolaron.  Mismo flag que el resto del breadth-swap:
    es la pata de profundidad de la misma politica."""
    if not getattr(settings, 'ATOMICDB_BREADTH_SWAP', False):
        return 0
    # Relectura minima: la cascada de backed acaba de correr y el objeto en
    # memoria del ingest lleva el respaldo de ANTES de este analisis.
    row = Position.objects.filter(key=pos.key).only(
        'key', 'status', 'eval_cp', 'backed_eval').first()
    if row is None or row.status != 'UNKNOWN':
        return 0
    child_value = (row.backed_eval if row.backed_eval is not None
                   else row.eval_cp)
    if child_value is None or abs(child_value) >= MATE_BAND:
        return 0
    queued = 0
    parents = Position.objects.filter(
        key__in=[key for key in parent_keys if key], status='UNKNOWN')
    for parent in parents:
        if queued >= WITNESS_REFUTED_CAP:
            break
        if parent.eval_cp is None or abs(parent.eval_cp) >= MATE_BAND:
            continue
        lines = parent.last_analysis or []
        first = lines[0] if lines and isinstance(lines[0], dict) else None
        pv = (first or {}).get('pv') or []
        witness = pv[0] if pv else parent.best_move
        if not witness:
            continue
        edge = Edge.objects.filter(parent=parent, move_uci=witness,
                                   child=pos).first()
        if edge is None:
            continue
        mover_white = parent.fen.split()[1] == 'w'
        refuted = (child_value < parent.eval_cp - UNCERTAINTY_GAP
                   if mover_white
                   else child_value > parent.eval_cp + UNCERTAINTY_GAP)
        if not refuted:
            continue
        budget = max(BUDGET_LADDER[1], budget_for(parent))
        budget = server_picked_budget(budget, pos=parent)
        task, created = AnalysisTask.objects.get_or_create(
            position=parent, generation=parent.visits,
            defaults={'budget_nodes': budget, 'multipv': DEPTH_MULTIPV,
                      'source': AnalysisTask.Source.AUTO})
        if created:
            queued += 1
            DBEvent.objects.create(kind='WITNESS_REFUTED', payload={
                'parent': parent.key, 'child': pos.key, 'move': witness,
                'claimed': parent.eval_cp, 'child_value': child_value})
    return queued


def _uncertainty_expand(keys):
    """Compra los mejores hijos virgenes alli donde eval propio y backed
    discrepan mas de ``UNCERTAINTY_GAP``.

    Corre tras el refresco de backed de cada ingesta, solo sobre el nodo
    analizado y sus padres directos (coste acotado).  Entra por banda AUTO:
    una expansion del sistema no adelanta a las peticiones humanas.  El dedup
    de tareas y el filtro de hijos virgenes hacen que repetirse sea gratis:
    en cuanto los hijos existen, el disparador se apaga solo."""
    if not getattr(settings, 'ATOMICDB_BREADTH_SWAP', False):
        return 0
    queued_total = 0
    rows = Position.objects.filter(
        key__in=[key for key in keys if key], status='UNKNOWN').only(
        'key', 'fen', 'eval_cp', 'backed_eval', 'visits', 'expanded')
    for row in rows:
        if row.eval_cp is None or row.backed_eval is None:
            continue
        if (abs(row.eval_cp) >= MATE_BAND
                or abs(row.backed_eval) >= MATE_BAND):
            continue
        if abs(row.eval_cp - row.backed_eval) <= UNCERTAINTY_GAP:
            continue
        queued = enqueue_unexplored_children(
            row, cap=2, source=AnalysisTask.Source.AUTO,
            children=unjudged_children(row))
        if queued:
            queued_total += queued
            DBEvent.objects.create(kind='UNCERTAINTY_EXPAND', payload={
                'key': row.key, 'own': row.eval_cp,
                'backed': row.backed_eval, 'queued': queued})
        if queued_total >= UNCERTAINTY_EXPAND_CAP:
            break
    return queued_total


def _breadth_swap_eligible(pos):
    """Solo REVISITAS PROFUNDAS de nodos abiertos fuera de la banda de mate.

    La primera pasada siembra (MultiPV 5) y no se toca; un nodo en banda de
    mate quiere profundidad para extraer la PV entera; y un nodo cerrado no
    compra nada.  Medido en produccion (29-jul, n=800): un ply de hijos a
    128M reproduce el veredicto del re-search profundo el 96-99% de las
    veces — el peldano profundo por defecto compraba veredicto ya sabido.

    Y EL UMBRAL DE PROFUNDIDAD (Wolfram, 30-jul): aquella medicion era
    sobre re-searches de nodos que YA tenian su mirada profunda.  Con solo
    la primera pasada de 128M completada, el click siguiente es exactamente
    la primera busqueda honda MultiPV 2 — la que orienta el mejor camino —
    y convertirla en anchura le negaba al peticionario la informacion que
    estaba comprando ("I specifically wanted the high depth eval of the
    parent so the engine can hint me the best path").  El swap solo actua
    cuando el peldano de 512M ya esta gastado; hasta entonces, la escalera
    clasica manda."""
    if not getattr(settings, 'ATOMICDB_BREADTH_SWAP', False):
        return False
    if pos.status != 'UNKNOWN':
        return False
    if abs(pos.eval_cp or 0) >= MATE_BAND:
        return False
    completed = _completed_max_budget(pos)
    return completed is not None and completed >= REQUEST_BUDGET_LADDER[1]


def request_analysis(pos, requested_by='', route='', budget_floor=None,
                     only_if_missing=False, one_search=False,
                     only_unexplored=False, background=False):
    """Peticion publica: encola (o promociona) la tarea de esta posicion.
    Suelo de 128M: quien pide analisis merece profundidad de verdad.
    ``requested_by`` (cuenta OB del visitante logueado, o vacio) viaja hasta
    las tareas para la afinidad worker-peticionario del lease; ``route``
    (UCIs ya VALIDADOS por la vista) para pintar la peticion en el orden de
    jugadas de su autor.

    Con ``ATOMICDB_BREADTH_SWAP`` activo, una peticion sobre un nodo ya
    analizado compra ANCHURA en vez del siguiente peldano profundo: la
    frontera un ply mas abajo (estilo proof-number search), descendiendo por
    el hijo mas prometedor si hace falta.  Si el descenso se declara
    saturado, la informacion marginal vuelve a ser la profundidad y se cae
    al peldano clasico.  Sin el flag, la escalera de siempre.
    ``budget_floor`` (peldano elegido a mano, ya validado por la vista) APAGA
    ese swap: el swap existe porque la informacion marginal de un click POR
    DEFECTO suele estar en la anchura, y quien elige un peldano esta diciendo
    exactamente lo contrario — "quiero la eval profunda de este nodo para que
    el motor me oriente el mejor camino", que es la queja que acoto el swap en
    primer lugar (§ ``_breadth_swap_eligible``).

    Once the ladder is spent (2B COMPLETED here), the request buys the
    searches below the position instead (§ ``request_subtree``).  A
    ``budget_floor`` of SUBTREE_REQUEST_NODES is not a rung: it is the last
    stop of the depth slider, and it buys those searches whatever the ladder
    here says.

    ``only_if_missing`` (§ ``_request_rung``) asks about THIS node and
    nothing else, so it turns the swap off as well and never falls through to
    the searches below; asking for both at once is a caller's bug.

    ``one_search`` is for a door that buys at most one search per position,
    the multi-select of the explorer's move list (§ ``views._request_moves``):
    one click there can tick sixty-four moves, and each of them buying the
    searches below it would be thousands of searches.  So the swap, which
    buys up to FRONTIER_CLICK_CAP replies, is off, and a spent ladder answers
    LADDER_SPENT and buys nothing.

    The multi-select sends both flags when a depth is chosen there, and they
    compose: with a target ``_request_rung`` never reports a spent ladder, so
    LADDER_SPENT does not come back and the searches below are never reached,
    and a move already searched that deep answers 'already-analyzed'.  At
    most one search, never above the target.

    Devuelve 'queued' | 'already-queued' | 'already-solved' | 'expanded'
    | 'saturated', y 'already-analyzed' solo con ``only_if_missing``, y
    LADDER_SPENT solo con ``one_search``.

    ``only_unexplored`` (§ ``_request_rung``) only buys a first look, so it
    turns the swap off too and answers 'already-analyzed' for a position a
    search reached since the caller picked it.

    ``background`` marks every task this request creates as a background
    request, served after the same account's normal ones; a normal request
    lifts that mark from the rows it lands on (§ ``_merge_priority``)."""
    if budget_floor == SUBTREE_REQUEST_NODES:
        if only_if_missing or one_search or only_unexplored:
            raise ValueError('the subtree request buys searches below the '
                             'position; only_if_missing and one_search ask '
                             'about the position itself')
        return request_subtree(pos, requested_by=requested_by, route=route,
                               background=background)
    with atomic():
        swapped = False
        if budget_floor is None and not only_if_missing and not one_search \
                and not only_unexplored and _breadth_swap_eligible(pos):
            swapped = True
            outcome = _descend_frontier(pos, requested_by=requested_by,
                                        route=route, background=background)
            if outcome != 'saturated':
                DBEvent.objects.create(kind='BREADTH_SWAP', payload={
                    'key': pos.key, 'outcome': str(outcome),
                    **{name: value
                       for name, value in getattr(outcome, 'detail',
                                                  {}).items()
                       if isinstance(value, (int, str))}})
                return outcome
        outcome = _request_rung(pos, requested_by, route, budget_floor,
                                only_if_missing, only_unexplored,
                                background=background)
        if isinstance(outcome, RequestOutcome):
            return outcome      # it carries its own detail
        if outcome != _LADDER_EXHAUSTED:
            return RequestOutcome(outcome)
        if swapped:
            return RequestOutcome('saturated')
        if one_search:
            return RequestOutcome(LADDER_SPENT)
        return request_subtree(pos, requested_by=requested_by, route=route,
                               background=background)


def notification_deserved(source, budget_nodes):
    """Que tareas servidas merecen avisar a quien las pidio.

    La vuelta del circuito de ``request_analysis``, y con el mismo criterio
    que lo abrio: una tarea es de una PERSONA si entro por la banda USER o,
    como red de seguridad, si lleva al menos el suelo de la escalera de
    peticiones.  Lo segundo no es redundante — ``enqueue_unexplored_children``
    puede DEGRADAR a AUTO una tarea PENDING que nacio de un click y que
    conserva su ``requested_by`` — y por eso el criterio es una O y no una Y.

    Lo que queda fuera es lo que llenaria la campana de ruido: las semillas de
    cobertura (``FILL``, 8M, jugadas concretas por ``searchmoves``) y la
    exploracion autonoma del selector.  Ninguna de las dos la pidio nadie, y
    una expansion de cobertura puede encolar doscientas de golpe.

    Quien pide una EXPANSION no necesita nada especial aqui: las tareas hijas
    se crean con el mismo ``requested_by`` y por la misma banda USER, asi que
    el criterio por-tarea ya las cubre — cada hija que aterriza es un aviso
    hacia la posicion concreta que la persona podia querer ver.
    """
    return (source == AnalysisTask.Source.USER
            or (budget_nodes or 0) >= NOTIFY_MIN_BUDGET)


def _queue_disputed_reanalysis(pos):
    """Queue one maximum-budget follow-up without disturbing live leases."""
    pending = (AnalysisTask.objects.filter(position=pos, state='PENDING')
               .order_by('-generation').first())
    if pending is not None:
        # Un reanalisis por testigo refutado quiere PROFUNDIDAD por
        # definicion, tenga las visitas que tenga: es exactamente el caso en
        # el que la anchura ya demostro no estar viendo el fondo.  Intencion
        # explicita, no derivada de la politica por visitas.
        pending.budget_nodes = max(pending.budget_nodes, BUDGET_LADDER[-1])
        pending.multipv = DEPTH_MULTIPV
        pending.save(update_fields=['budget_nodes', 'multipv'])
        return pending

    generation = max(pos.visits, 0)
    used = set(AnalysisTask.objects.filter(position=pos)
               .values_list('generation', flat=True))
    while generation in used:
        generation += 1
    return AnalysisTask.objects.create(
        position=pos, generation=generation,
        budget_nodes=BUDGET_LADDER[-1],
        multipv=DEPTH_MULTIPV, source='AUTO')


# ---------------- cierre por certificado SOLVE ----------------
#
# Un ``PROVED`` de un voluntario no es una prueba.  Lo que hace solido un
# solver distribuido es que el hecho exacto entra SOLO despues de que el
# servidor haya reproducido la estrategia entera, con OTRA implementacion de
# las reglas (pyffish aqui, el movegen del motor alli).  Un certificado
# rechazado no muta el arbol: deja evento y la tarea en FAILED.

def apply_solve_result(task, outcome, certificate_blob=None, advisory_pn=None,
                       advisory_dn=None, searched_nodes=0, elapsed_seconds=0,
                       solver_build='', telemetry=None,
                       trusted_submitter=False):
    """Aplica un resultado SOLVE. Devuelve el resumen que ve el worker."""
    from . import solve, survive
    from .models import SolveTask

    disputed = False

    try:
        elapsed = max(0.0, min(float(elapsed_seconds or 0), 86_400.0))
    except (TypeError, ValueError):
        elapsed = 0.0

    verified, report, reason = False, None, ''
    verify_seconds = 0.0
    survival = outcome == 'DISPROVED_WHITE_WIN'
    if outcome == 'PROVED' or survival:
        if not certificate_blob:
            reason = f'{outcome} without a certificate'
        else:
            started = time.monotonic()
            try:
                if survival:
                    # SURVIVE50.  A different proof object, a different
                    # verifier, and the routing picks the native one above the
                    # size where the reference stops being affordable.
                    text = survive.decompress(certificate_blob)
                    report = survive.verify_certificate_auto(
                        text, root_fen=task.position.fen)
                else:
                    text = solve.decompress(certificate_blob)
                    report = solve.verify_certificate(
                        text, root_fen=task.position.fen, goal=task.goal)
                verified = True
            except solve.CertificateError as error:
                reason = str(error)
            except Exception as error:          # movegen/parse surprises
                reason = f'{type(error).__name__}: {error}'
            verify_seconds = time.monotonic() - started

    with atomic(), closure_attribution(CLOSURE_SOURCE_SOLVE):
        current = SolveTask.objects.select_for_update().get(pk=task.pk)
        if current.state == 'COMPLETED':
            return {'dup': True}
        current.outcome = outcome
        current.advisory_pn = advisory_pn
        current.advisory_dn = advisory_dn
        current.searched_nodes = max(0, int(searched_nodes or 0))
        current.elapsed_seconds = elapsed
        current.solver_build = (solver_build or '')[:64]
        if telemetry:
            current.telemetry = telemetry
        current.completed = timezone.now()
        if (outcome == 'PROVED' or survival) and not verified:
            current.state = 'FAILED'
            current.verified = False
            current.reject_reason = reason[:2000]
            current.save()
            DBEvent.objects.create(kind='SOLVE_REJECTED', payload={
                'task': current.pk, 'key': current.position_id,
                'reason': reason[:500], 'machine': current.machine})
            return {'rejected': True, 'reason': reason[:200]}

        current.state = 'COMPLETED'
        current.verified = verified
        current.reject_reason = ''
        if verified:
            current.certificate = certificate_blob
            current.certificate_bytes = len(certificate_blob)
            current.certificate_nodes = (report['states'] if survival
                                         else report['nodes'])
            current.certificate_format = (survive.CERTIFICATE_FORMAT if survival
                                          else solve.CERTIFICATE_FORMAT)
            if survival:
                current.survival_tau = report['root_tau']
                current.survival_states = report['states']
        current.save()

        closed = upgraded = False
        if survival and verified:
            # DELIBERATELY NOT A CLOSURE.  This refutes the boolean objective
            # WHITE_WIN and says nothing about BLACK_WIN: Black survives, which
            # is compatible with a draw AND with a Black win, and telling those
            # apart needs a different proof.  ``Position.status`` has no
            # NOT_WHITE_WIN, and inventing one out of this certificate is
            # exactly the conflation doc 18 §6.1 forbids.  So the fact lands on
            # the task and in the event log, the orchestrator drops the White
            # candidate, and the position stays as open as it was.
            DBEvent.objects.create(kind='SURVIVE_VERIFIED', payload={
                'task': current.pk, 'key': current.position_id,
                'seconds': round(verify_seconds, 4),
                'verifier': report.get('verifier', 'reference'),
                'tau': report['root_tau'],
                'entry_clock': report['entry_clock'],
                'states': report['states'], 'edges': report['edges'],
                'reachable': report['reachable'],
                'positions': report.get('positions', 0),
                'bytes': current.certificate_bytes,
                'stage': current.budget_stage,
                'solver_seconds': elapsed})
        elif verified:
            # The verifier's own cost is a pilot gate, so it is measured
            # rather than assumed: a proof-carrying design is only worth it
            # while checking stays much cheaper than searching.
            DBEvent.objects.create(kind='SOLVE_VERIFIED', payload={
                'task': current.pk, 'key': current.position_id,
                'seconds': round(verify_seconds, 4),
                'nodes': report['nodes'], 'depth': report['depth'],
                'bytes': current.certificate_bytes,
                'solver_seconds': elapsed})
            # Una posicion ABIERTA se cierra; una ya cerrada (la deuda
            # ENGINE) solo sube de grado.  Son dos cosas distintas y ninguna
            # de las dos debe hacer el trabajo de la otra.
            if Position.objects.filter(key=current.position_id,
                                       status='UNKNOWN').exists():
                closed = _close_by_certificate(current, report)
            else:
                upgraded = _upgrade_by_certificate(current, report)
        elif outcome == 'DISPROVED':
            disputed = _dispute_from_solver(current, trusted_submitter)
    if verified or disputed:
        # La cascada tambien va bajo la etiqueta: un certificado que cierra su
        # posicion cierra ademas ancestros por MINIMAX, y esos cierres son
        # tan del SOLVE como el primero.
        with closure_attribution(CLOSURE_SOURCE_SOLVE):
            backup_cascade([task.position_id])
            backup_backed_evals([task.position_id])
    return {'verified': verified, 'closed': closed, 'upgraded': upgraded,
            'disputed': disputed,
            'certificate_nodes': (report or {}).get('nodes', 0)}


# Cuanto silencio convierte un arriendo SOLVE en un arriendo MUERTO.  Vive
# AQUI, y no en las vistas, desde que el barrido dejo de depender de que
# alguien pidiese tarea: quien recicla es ``recycle_stale_solve_leases`` y la
# ventana es suya.  ``views.SOLVE_LEASE_MINUTES`` la reexporta para no tocar
# ninguna de sus referencias.
SOLVE_LEASE_MINUTES = 20


def requeue_solve_leases(leases):
    """Put leased SOLVE tasks back in the queue.  Returns how many.

    The one way a proof lease ends without a result: the sweep below hands it
    the leases that went silent, and ``views.api_release`` the ones a stopping
    worker gives back, so both leave a row alike.  ``attempts`` was counted
    when the lease was handed out and stays.
    """
    return leases.filter(state='LEASED').update(
        state='PENDING', machine='', lease_heartbeat_at=None,
        lease_token='', lease_session='')


def recycle_stale_solve_leases(now=None, minutes=SOLVE_LEASE_MINUTES):
    """Devuelve a PENDING los arriendos SOLVE sin latido.  Cuantos.

    POR QUE ES UNA FUNCION Y NO SEIS LINEAS DENTRO DEL ARRIENDO.  Vivia solo
    dentro de ``views.api_solve_acquire``, asi que el unico instante en el que
    una tarea congelada podia volver a la cola era... que alguien pidiese
    tarea.  Con la flota entera sin un solo worker en modo ``--solve`` eso no
    pasa nunca: medido el 20-ago, una fila LEASED desde el 29-jul a las 16:02
    — veintidos dias dentro de un arriendo de veinte minutos — con su posicion
    retenida y su ``attempts`` congelado, y cero peticiones a
    ``/api/solve/acquire`` en toda la ventana de logs retenida.  Un arriendo
    caduca porque pasa el tiempo, no porque llegue una visita.

    SIGUE LLAMANDOSE DESDE EL ARRIENDO, y tiene que seguir: el relevo de un
    worker reiniciado no puede esperar a la siguiente pasada del selector —
    son horas — y esa es exactamente la espera que el incidente t24 enseno a
    no pagar.  Lo que cambia es que ya no es el UNICO sitio; el ciclo
    periodico (§ ``refresh_selector``) lo llama tambien, y ahi es donde una
    flota que no pide nada deja de congelar trabajo para siempre.

    El evento se emite SOLO cuando recicla algo: una pasada limpia no tiene
    nada que contar y un cero por pasada seria ruido en el diario.
    """
    from .models import SolveTask

    stale = (now or timezone.now()) - timedelta(minutes=minutes)
    freed = requeue_solve_leases(SolveTask.objects.filter(
        leased_at__lt=stale,
    ).filter(Q(lease_heartbeat_at__isnull=True)
             | Q(lease_heartbeat_at__lt=stale)))
    if freed:
        DBEvent.objects.create(kind='SOLVE_LEASE_RECYCLED', payload={
            'freed': freed, 'minutes': int(minutes)})
    return freed


# Presupuesto del peldano F0 del doc 18: df-pn tactico + telemetria de
# fortaleza.  Certifica un mate tipico en menos de quince segundos, que es lo
# que hace viable pasarle la deuda entera a la flota.
DEBT_STAGE_NODES = 2_000_000
# Tope de cola SOLVE pendiente. Encolar 28.000 tareas de golpe no acelera
# nada: solo entierra las peticiones y el piloto bajo una montana de deuda.
DEBT_QUEUE_CAP = 500
DEBT_ARM = 'debt'


def enqueue_engine_debt(cap=DEBT_QUEUE_CAP, limit=None):
    """Pone la deuda de mates SIN CERTIFICAR en manos de la flota.

    QUE ES LA DEUDA.  Un cierre ``MATE_PV`` con ``proof='ENGINE'`` es un
    testigo legal cuyo certificado exhaustivo nunca se produjo: la busqueda
    online se quedo sin presupuesto.  Son verdad "probablemente", viven en la
    cascada exacta como si fueran verdad "seguro", y con la flota cerrando
    mates a este ritmo la deuda crece mas rapido de lo que un cron nocturno la
    absorbe.  Un df-pn a 2M nodos la certifica en segundos.

    BACKPRESSURE, Y EL CUPO ES SUYO.  Solo se rellena hasta ``cap`` tareas
    pendientes DE ESTE BRAZO.  Contaba la cola SOLVE entera, y eso no era
    backpressure: era inanicion cruzada.  El brazo fragil tiene su propio cupo
    de cincuenta (§ ``FRAGILE_QUEUE_CAP``, que promete por escrito que
    "compartir cap significaria que una purga de deuda mata este brazo o al
    reves") y esas cincuenta filas se restaban de estas quinientas, asi que
    con el brazo fragil lleno la deuda se quedaba en ``room=0`` para siempre.
    Medido el 20-ago en produccion: 550 PENDING contra un cap de 500, los dos
    brazos parados desde julio y ni un solo ``DEBT_ENQUEUED`` en catorce dias.

    QUE LA DEUDA VAYA LA ULTIMA NO ES COSA DEL CUPO, y por eso separarlos no
    le quita el turno a nadie: lo decide el ORDEN DE SERVICIO
    (``views.api_solve_acquire`` ordena por ``is_debt`` antes que por
    presupuesto), que es donde una peticion de visitante adelanta a la deuda
    aunque las dos esperen.  Un cupo compartido no priorizaba a nadie —
    solo apagaba brazos.

    Devuelve el numero de tareas creadas.
    """
    from .models import SolveTask

    pending = SolveTask.objects.filter(state='PENDING',
                                       arm=DEBT_ARM).count()
    room = max(0, int(cap) - pending)
    if limit is not None:
        room = min(room, int(limit))
    if room <= 0:
        return 0

    # Ya tienen tarea viva o certificado: no se re-encolan.
    taken = set(SolveTask.objects.filter(
        arm=DEBT_ARM,
        state__in=('PENDING', 'LEASED', 'COMPLETED'),
    ).values_list('position_id', flat=True))

    candidates = Position.objects.filter(
        closure='MATE_PV', status__in=('WHITE_WIN', 'BLACK_WIN'),
        won_line__isnull=False,
    ).exclude(won_line='').filter(
        Q(proof='ENGINE') | Q(proof__isnull=True)
    ).exclude(key__in=taken).order_by('key')

    made = []
    for position in candidates[:room * 2]:
        if len(made) >= room:
            break
        if position.key in taken:
            continue
        taken.add(position.key)
        made.append(SolveTask(
            position=position, goal=position.status,
            budget_stage='F0', budget_nodes=DEBT_STAGE_NODES,
            arm=DEBT_ARM))
    if not made:
        return 0
    SolveTask.objects.bulk_create(made, ignore_conflicts=True)
    DBEvent.objects.create(kind='DEBT_ENQUEUED', payload={
        'created': len(made), 'pending_before': pending, 'cap': int(cap)})
    return len(made)


# P9 (community poll, 4-0, 28-Aug-2026): a mate the engine reported is bought
# one F0 pass of the solver at 8M.  The arm lives in ``autosolve``.  It used to
# be a scan of ``Position`` by ``eval_cp`` OR ``backed_eval``, two unindexed
# columns, on every tick of the selector: with few matches that reads a large
# share of a table of 100M rows, the scale law the selector broke on 29-Aug.
# It also bought a failed pass again two minutes later, forever.  Now what
# qualifies is found where a search lands, and in a bounded walk round the
# completed searches (§ autosolve).
AUTOSOLVE95_ARM = 'autosolve95'
AUTOSOLVE95_THRESHOLD = 9500
AUTOSOLVE95_STAGE_NODES = 8_000_000


# ---------------- completado de cobertura ----------------
#
# EL CASO QUE LO PIDIO (Wolfram, 28-jul).  Un nodo con negras al turno tenia
# doce respuestas: nueve WHITE_WIN ya probadas (≤M8..M15), dos evaluadas en
# -1300 para el que mueve... y UNA sin analizar.  La guarda de cobertura hizo
# lo correcto — con una respuesta sin mirar, el minimax parcial es optimista y
# no se promueve — asi que el nodo siguio publicando su vieja eval de -150.
# Cuando un humano pidio a mano esa unica jugada y salio mate, la cobertura se
# completo y el valor salto a +1261 y subio al padre.
#
# El sistema sabia EXACTAMENTE lo que le faltaba y no hizo nada al respecto.
# Eso es lo que arregla esto: si un nodo esta a K jugadas de tener la verdad
# entera, se piden esas K jugadas.
COVERAGE_MISSING_MAX = 3
COVERAGE_DECISIVE_CP = 800
# CUPOS POR BRAZO.  El tope de FILL se media sobre ``source='FILL'``, que es la
# MEZCLA de tres productores repartidos en dos procesos: el convergedor de
# calidad (dentro del submit), el completado de cobertura y la reparacion de dn
# (dentro del servicio selector).  Cada uno leia la cola de los otros como si
# fuera suya, asi que el que llegaba segundo se encontraba el cupo gastado sin
# haber encolado nada — y las promociones AUTO->FILL engordaban esa poblacion
# sin contar contra el ``made`` de nadie.  Ahora cada brazo cuenta SU marca,
# como ya hacia el brazo fragil con ``arm=FRAGILE_ARM``.
#
# Los tres cupos suman los 200 de antes: el limite global sigue queriendo decir
# lo mismo, pero ahora cada brazo tiene su parte GARANTIZADA en vez de
# competida.  Cobertura se lleva la mitad porque es el unico que cierra nodos;
# los otros dos informan.
#
# Y MIDEN STOCK, NO CAUDAL.  Un cupo sobre lo PENDIENTE es un FRENO DE RAFAGA:
# dice cuanto trabajo sin servir puede haber a la vez.  Lo que NO dice es
# cuanto se compra por hora, y con la flota sirviendo al instante esas dos
# cosas dejan de parecerse (§ presupuesto HORARIO de los brazos).
COVERAGE_ARM = 'coverage'
DN_ARM = 'dn'
QUALITY_ARM = 'quality'
COVERAGE_QUEUE_CAP = 100
DN_REPAIR_QUEUE_CAP = 50
QUALITY_QUEUE_CAP = 50
COVERAGE_SCAN_ROWS = 2_000
# The arm's own price; minted at no less than SERVER_PICKED_MIN_NODES.
COVERAGE_SEED_NODES = 8_000_000


# ---------------- presupuesto HORARIO de los brazos del walker ---------------
#
# LO QUE FALLO (15-ago-2026).  Los cupos de arriba cuentan lo PENDIENTE, y lo
# pendiente solo se acumula cuando la flota va por detras.  Con la flota
# sirviendo al instante la cola vuelve a cero entre un resultado y el
# siguiente, el cupo no llega a tocar NUNCA, y cada analisis que aterriza
# compra el suyo: 4.551 compras de cascada en una hora, medidas ese dia contra
# un cupo de 16.  Un tope que solo aprieta cuando el sistema ya va lento no es
# un tope, es un freno de emergencia — y falla ABIERTO justo el dia que la
# flota es grande, que es cuando el gasto importa.
#
# LOS DOS MECANISMOS SE EXPLICAN EL UNO AL OTRO.  El cupo por cola es el freno
# de rafaga y se queda donde estaba, porque es barato y porque es lo que
# protege la cola de los demas brazos.  Esto es el TECHO DE GASTO: cuantas
# tareas puede CREAR un brazo por hora de reloj, vaya la flota como vaya.  Uno
# mira el stock, el otro el caudal, y ninguno tapa el agujero del otro.
#
# SIN ESTADO NUEVO.  La tabla de tareas ya guarda ``arm`` y ``created``, asi
# que el presupuesto es un COUNT sobre ella y no hay contador que mantener,
# que purgar ni que reconciliar tras un reinicio.  Lo unico que hizo falta es
# que ese COUNT sea una lectura de rango y no un recorrido de todo lo que ese
# brazo compro desde que existe (§ el indice compuesto de la migracion 0048).
# Dos procesos de ingesta pueden leer el mismo COUNT y comprar los dos: el
# rebase esta acotado por su concurrencia, y un lock distribuido para ahorrar
# unas pocas tareas costaria mas de lo que ahorra.
#
# QUIEN PAGA Y QUIEN NO.  Solo los brazos del WALKER, que son los que compran
# en bucle sobre su propio resultado.  Una peticion de una persona, el goteo
# del colchon, la siembra de la raiz y el reanalisis por testigo disputado no
# pasan por aqui y no pueden quedarse sin turno por culpa de un bucle
# automatico: ninguno de ellos se realimenta.
ARM_RATE_WINDOW = timedelta(hours=1)
# UN recibo por brazo y tramo, no uno por compra saltada.  El recibo existe
# para que el techo se vea en la portada de eventos; escribir uno por cada
# resultado que aterriza convertiria el arreglo del bucle de compras en un
# bucle de escrituras, que es el mismo error con otra tabla.
ARM_RATE_RECEIPT_WINDOW = timedelta(minutes=10)
ARM_RATE_EVENT = 'ARM_RATE_BUDGET'
# El numero vive AQUI, al lado de los cupos que completa, y el entorno solo lo
# pisa (§ OpenSite/settings.py).  La cascada lleva el doble que los otros dos
# porque compra la mirada mas barata de todas — 8M, un peldano de
# reconocimiento — y es la que descubre por donde sigue el cuello.
#
# The idle fleet's repairs (§ idle_repair) pay here too: each one is a search
# bought on the strength of a search that landed, the same loop the walker's
# arms are capped for.  Sixty an hour is a small share of what the fleet
# serves when it is idle, which is the only time an AUTO task is served.
#
# So do the solver passes bought for the mates the engine reported
# (§ autosolve), counted on their own table.  A pass of 8M that does not prove
# runs to its budget, 20 to 80 seconds on one core: sixty an hour keep one
# solver thread busy, and leave the debt and the fragile claims to any other.
IDLE_REPAIR_ARM = 'repair'
# The +16 sweep (§ atomicdb.sweep) pays here as well, though it does not feed
# on its own results: its ceiling is the share of the fleet it may take from
# the selector's own work while nobody is requesting, about half the tasks an
# hour the fleet serves.  ``0`` stops it.
SWEEP16_ARM = 'sweep16'
ARM_RATE_SETTING = {
    SWEEP16_ARM: ('ATOMICDB_ARM_RATE_SWEEP16', 1200),
    VALUE_CASCADE_ARM: ('ATOMICDB_ARM_RATE_CASCADE', 240),
    QUALITY_ARM: ('ATOMICDB_ARM_RATE_QUALITY', 120),
    VALUE_DESCEND_ARM: ('ATOMICDB_ARM_RATE_DESCEND', 120),
    IDLE_REPAIR_ARM: ('ATOMICDB_ARM_RATE_REPAIR', 60),
    AUTOSOLVE95_ARM: ('ATOMICDB_ARM_RATE_AUTOSOLVE', 60),
}


def arm_rate(arm):
    """Tareas por hora que ese brazo del walker se permite CREAR.

    ``0`` apaga el brazo entero, que es el rollback sin desplegar nada: una
    linea en el env file y un reinicio, igual que ``ATOMICDB_DESCENT``.

    Un valor mal escrito NO tumba el proceso ni estrena politica: manda el
    default.  Es la leccion de siempre con los conmutadores cableados al
    entorno — el despliegue tiene que poder accionarlos, y equivocarse al
    teclear uno no puede ser un incidente.

    A knob that ``OpenSite/settings.py`` does not mirror yet is read from the
    environment directly, so a new arm has its lever (and its rollback, ``0``)
    from the day it is deployed.
    """
    name, default = ARM_RATE_SETTING[arm]
    raw = getattr(settings, name, None)
    if raw is None:
        raw = os.environ.get(name, '')
    raw = str(raw).strip()
    return int(raw) if raw.isdigit() else default


def _arm_budget_room(arm, tasks=None):
    """Cuantas tareas MAS puede crear este brazo en la hora que corre.

    Cero deja recibo (uno por tramo) y es la respuesta a "salta la compra".
    Devuelve un HUECO y no un si/no porque un brazo compra en lotes: con la
    puerta sola, el ultimo lote de la hora entraria entero y el techo seria en
    realidad "el tope mas un cupo".  Clipando el lote, el techo lo es.

    Se pregunta ANTES de comprar y sobre la ventana movil, no sobre horas de
    reloj: un tope que se resetea en punto permite el doble del presupuesto a
    caballo del cambio de hora, y ese doble es exactamente la rafaga que esto
    existe para cortar.

    ``tasks`` is the table the arm buys into, analysis tasks unless it says
    otherwise: the solver passes count their own rows (§ autosolve).
    """
    rate = arm_rate(arm)
    if rate <= 0:
        # Apagado a mano no deja recibo: el recibo dice "este brazo alcanzo su
        # techo", y un brazo apagado no alcanzo nada.  Ademas se ahorra el
        # COUNT, que es lo unico que cuesta esta comprobacion.
        return 0
    made = (AnalysisTask.objects if tasks is None else tasks).filter(
        arm=arm, created__gte=timezone.now() - ARM_RATE_WINDOW).count()
    if made >= rate:
        _arm_rate_receipt(arm, rate, made)
        return 0
    return rate - made


def _arm_rate_receipt(arm, rate, made):
    since = timezone.now() - ARM_RATE_RECEIPT_WINDOW
    if DBEvent.objects.filter(kind=ARM_RATE_EVENT, ts__gte=since,
                              payload__arm=arm).exists():
        return
    DBEvent.objects.create(kind=ARM_RATE_EVENT, payload={
        'arm': arm, 'rate': rate, 'made': made,
        'window_minutes': int(ARM_RATE_WINDOW.total_seconds() // 60)})


def _coverage_children(parent_keys):
    rows = Edge.objects.filter(parent_id__in=list(parent_keys)).values_list(
        'parent_id', 'move_uci', 'child_id', 'child__status',
        'child__eval_cp', 'child__backed_eval')
    by_parent = {}
    for parent_id, move, child_id, status, eval_cp, backed in rows:
        known = backed if backed is not None else eval_cp
        by_parent.setdefault(parent_id, []).append(
            (move, child_id, status, known))
    return by_parent


def _coverage_gap(fen, children, missing_max):
    """Las jugadas que faltan para tener la verdad entera, o ``None``.

    El gate es deliberadamente estrecho.  No basta con que falten pocas
    jugadas: lo YA MIRADO tiene que ser unilateral EN CONTRA del que mueve —
    todo cerrado a favor del rival o evaluado por debajo de
    ``-COVERAGE_DECISIVE_CP`` desde su punto de vista.  Solo entonces las
    jugadas que faltan son la diferencia entre "no sabemos" y un cierre
    MINIMAX completo, que es lo que hace que valga la pena gastar en ellas.

    Un nodo equilibrado no entra: ahi las jugadas que faltan no deciden nada y
    pedirlas seria exploracion normal disfrazada de prioridad.
    """
    stm_white = fen.split()[1] == 'w'
    mover_win = 'WHITE_WIN' if stm_white else 'BLACK_WIN'
    mover_loss = 'BLACK_WIN' if stm_white else 'WHITE_WIN'
    missing, informed = [], 0
    for move, child_id, status, known in children:
        if status == mover_win:
            return None          # ya hay una ganadora: no es este caso
        if status == mover_loss:
            informed += 1
            continue
        if status == 'DRAW':
            return None          # unas tablas exactas rompen la unilateralidad
        if known is None:
            missing.append((move, child_id))
            continue
        mover_value = known if stm_white else -known
        if mover_value > -COVERAGE_DECISIVE_CP:
            return None          # algo que no pinta mal: no es unilateral
        informed += 1
    if not missing or len(missing) > missing_max or not informed:
        return None
    return missing


def enqueue_coverage_completion(cap=COVERAGE_QUEUE_CAP,
                                missing_max=COVERAGE_MISSING_MAX,
                                scan=COVERAGE_SCAN_ROWS):
    """Pide las pocas jugadas que le faltan a un nodo para cerrarse.

    Se escanea por ``updated`` descendente y con tope: la cobertura nueva
    aparece justo donde algo acaba de cambiar, asi que mirar lo mas reciente
    es a la vez lo mas barato y lo mas productivo.  El tope se cuenta sobre la
    marca de ESTE brazo (§ cupos por brazo), no sobre todo lo que sea FILL.
    """
    pending = AnalysisTask.objects.filter(
        state='PENDING', arm=COVERAGE_ARM).count()
    room = max(0, int(cap) - pending)
    if room <= 0:
        return 0

    candidates = list(Position.objects.filter(
        status='UNKNOWN', expanded=True,
    ).order_by('-updated').values_list('key', 'fen')[:scan])
    if not candidates:
        return 0
    children = _coverage_children([key for key, _fen in candidates])

    made = 0
    for key, fen in candidates:
        if made >= room:
            break
        gap = _coverage_gap(fen, children.get(key, ()), missing_max)
        if not gap:
            continue
        for _move, child_id in gap:
            if made >= room:
                break
            child = Position.objects.filter(key=child_id).first()
            if child is None or child.status != 'UNKNOWN':
                continue
            task, created = AnalysisTask.objects.get_or_create(
                position_id=child_id, generation=child.visits,
                defaults={'budget_nodes': server_picked_budget(
                              max(COVERAGE_SEED_NODES, budget_for(child)),
                              pos=child),
                          'multipv': DEPTH_MULTIPV,
                          'source': AnalysisTask.Source.FILL,
                          'arm': COVERAGE_ARM})
            if created:
                made += 1
            elif task.state == 'PENDING' \
                    and task.source == AnalysisTask.Source.AUTO:
                # Promocionarla mete una tarea mas en la cola de este brazo,
                # asi que cuesta cupo igual que crearla: contarla como gratis
                # era justo lo que dejaba crecer la poblacion por encima del
                # tope.  Se escribe sobre el estado leido y solo cuenta quien
                # encuentra la tarea todavia como la vio.
                promoted = AnalysisTask.objects.filter(
                    id=task.id, state='PENDING',
                    source=AnalysisTask.Source.AUTO).update(
                        source=AnalysisTask.Source.FILL, arm=COVERAGE_ARM)
                if promoted:
                    made += 1
    if made:
        DBEvent.objects.create(kind='COVERAGE_ENQUEUED', payload={
            'created': made, 'pending_before': pending, 'cap': int(cap),
            'scanned': len(candidates)})
    return made


# ---------------- reparacion de dn: el brazo adversarial ----------------
#
# EL HALLAZGO DE LA COMUNIDAD.  Wolfram comparo sus lineas exploradas a mano
# con las que dejo el selector automatico y encontro una diferencia que no es
# de gusto: las humanas acumulan ``dn`` ALTO — cada respuesta del defensor que
# alguien miro es una via mas de refutacion que habria que cerrar — mientras
# el selector deja ESPINAS con ``dn`` 1 o 2.  Una espina es una afirmacion a
# UNA pregunta sin responder de derrumbarse: basta que la unica replica viva
# resulte buena para que el subarbol entero deje de valer.  El arbol de prueba
# humano es mas robusto porque el humano se refuta a si mismo.
#
# QUE HACE ESTO.  Que el explorador automatico haga eso mismo: cuando un nodo
# AND del frente esta por debajo del suelo, se le compran las replicas del
# defensor que nadie ha mirado.  Si aguantan, el nodo sube de dn y la
# afirmacion queda de verdad sostenida; si una de ellas refuta, mejor
# enterarse ahora que despues de construir cien plies encima.
#
# QUE NO HACE.  No toca ``api_lease``.  Las tareas salen como ``FILL``, que ya
# existe y ya se sirve DESPUES de ``USER`` por el orden alfabetico descendente
# de ``-source``; el orden de servicio no se toca porque no hace falta
# tocarlo.  Y esta acotado dos veces: por su cupo PROPIO
# (``DN_REPAIR_QUEUE_CAP``, contado sobre la marca de este brazo y no sobre
# todo lo que sea FILL) y por un tope propio por ciclo.
#
# Suelo 2, no 1.  ``dn`` 1 es la espina pura; ``dn`` 2 es la espina con una
# sola replica mirada, que sigue siendo una afirmacion que dos preguntas
# tumban.  Subirlo mas convertiria el brazo en exploracion normal disfrazada.
DN_REPAIR_FLOOR = 2
# Cuantas replicas sin mirar se compran por nodo.  Tres, como el completado de
# cobertura: lo bastante para que el ``dn`` deje de ser trivial, lo bastante
# poco para que un nodo con setenta respuestas no se coma el ciclo entero.
DN_REPAIR_REPLIES = 3
# Tope por pasada del servicio del selector.  El brazo corre en cada ciclo, no
# una vez: repartirlo en el tiempo es lo que lo mantiene detras de lo urgente.
DN_REPAIR_MAX_PER_CYCLE = 24
# Cuantos nodos finos se MIRAN por pasada, se compre algo en ellos o no.  Sin
# esto el coste de una pasada lo fija el numero de espinas del arbol, no una
# constante: un frente con miles de nodos finos ya mirados haria dos consultas
# por cada uno para acabar sin encolar nada.
#
# El riesgo de mirar siempre los mismos primeros N esta acotado por como se
# vacia el conjunto: un nodo fino con replicas sin mirar sube de dn en cuanto
# se compran, y uno permanentemente fino sin nada que comprar es un nodo cuyo
# pn ya es infinito — es decir, refutado — y el frente no lo incluye.
DN_REPAIR_MAX_NODES = 200
DN_REPAIR_SEED_NODES = COVERAGE_SEED_NODES


def _dn_repair_replies(parent, replies):
    """Las replicas sin mirar de un nodo AND, en el orden que no tenemos.

    ``unjudged_children`` es exactamente el predicado que hace falta — ni
    status, ni respaldo, ni eval de ninguna procedencia — y devuelve en
    orden de movegen.  No hay nada mejor: una replica que el motor hubiera
    rankeado en su MultiPV tendria ``eval_cp`` sembrada por
    ``ingest_analysis`` y por tanto NO estaria en esta lista.  Las que
    quedan son las que ninguna busqueda menciono, asi que el orden de
    movegen es honesto (es el mismo argumento que ``FRONTIER_BLIND_WIDTH``)
    y ademas reproducible bajo replay.  (No ``unexplored_children``: desde
    que el boton humano recompra siembras, ese predicado incluye replicas
    que el MultiPV ya ranqueo, y este brazo automatico las daria por
    huerfanas y las compraria en bucle.)
    """
    return unjudged_children(parent)[:max(0, int(replies))]


def enqueue_dn_repair(cap=DN_REPAIR_QUEUE_CAP, floor=DN_REPAIR_FLOOR,
                      replies=DN_REPAIR_REPLIES,
                      per_cycle=DN_REPAIR_MAX_PER_CYCLE,
                      max_nodes=DN_REPAIR_MAX_NODES, campaigns=None):
    """Compra replicas sin mirar en los nodos AND finos del frente de prueba.

    Devuelve cuantas tareas se crearon.  Emite un ``DN_REPAIR`` por tanda con
    los conteos, que es de donde sale el KPI.
    """
    pending = AnalysisTask.objects.filter(
        state='PENDING', arm=DN_ARM).count()
    room = min(max(0, int(cap) - pending), max(0, int(per_cycle)))
    if room <= 0:
        return 0
    if campaigns is None:
        campaigns = proof.active_campaigns()
    if not campaigns:
        return 0

    made, nodes_repaired, scanned = 0, 0, 0
    for campaign in campaigns:
        if made >= room or scanned >= max_nodes:
            break
        for key, _fen, _pn, dn in proof.frontier_and_rows(campaign):
            if made >= room or scanned >= max_nodes:
                break
            if dn > floor:
                # El frente viene ordenado por pn, no por dn: aqui no se puede
                # cortar, hay que seguir mirando.  Y no cuenta como mirado:
                # descartarlo cuesta una comparacion, no una consulta.
                continue
            scanned += 1
            # ``expanded``, y no "tiene aristas": a un nodo sin expandir no le
            # faltan REPLICAS que mirar, le falta correr el movegen, y de eso
            # ya se encarga el analisis normal cuando le toque.  Contar sus
            # aristas parciales como si fueran la lista legal entera es
            # exactamente el agujero que la guarda de cobertura tapa.
            parent = Position.objects.filter(key=key, status='UNKNOWN',
                                             expanded=True).first()
            if parent is None:
                continue
            queued_here = 0
            for child in _dn_repair_replies(parent, replies):
                if made >= room:
                    break
                budget = max(DN_REPAIR_SEED_NODES, budget_for(child))
                budget = server_picked_budget(budget, pos=child)
                task, created = AnalysisTask.objects.get_or_create(
                    position=child, generation=child.visits,
                    defaults={'budget_nodes': budget,
                              # Anchura de PRIMERA MIRADA, no la de cobertura.
                              # El completado de cobertura pide profundidad
                              # porque va a cerrar un nodo; esto va a INFORMAR
                              # una replica virgen, que es para lo que la
                              # politica de la casa reserva MultiPV 5.
                              'multipv': multipv_for(child.visits, budget),
                              'source': AnalysisTask.Source.FILL,
                              'arm': DN_ARM})
                if created:
                    made += 1
                    queued_here += 1
                elif (task.state == 'PENDING'
                      and task.source == AnalysisTask.Source.AUTO):
                    # Promocionarla engorda la cola de este brazo igual que
                    # crearla, asi que cuesta cupo igual que crearla.
                    promoted = AnalysisTask.objects.filter(
                        id=task.id, state='PENDING',
                        source=AnalysisTask.Source.AUTO).update(
                            source=AnalysisTask.Source.FILL, arm=DN_ARM)
                    if promoted:
                        made += 1
                        queued_here += 1
            if queued_here:
                nodes_repaired += 1
    if made:
        DBEvent.objects.create(kind='DN_REPAIR', payload={
            'queued': made, 'nodes': nodes_repaired, 'examined': scanned,
            'floor': int(floor), 'pending_before': pending,
            'cap': int(cap), 'per_cycle': int(per_cycle)})
    return made


# ---------------- afirmaciones FRAGILES de mate ----------------
#
# EL CASO EXACTO (Wolfram, 28-jul).  Un nodo publicaba ``backed_eval`` 9994 —
# banda de mate — sobre territorio en el que nadie habia corrido un analisis:
# un visitante habia CAMINADO una linea hasta un mate terminal y el valor
# subio con peso de prueba por toda la cadena.  El corte de autoridad de
# ``_backed_for`` ya degrada la CALIDAD de ese valor en cuanto la cobertura es
# parcial, que es lo correcto y basta para que no envenene decisiones.  Pero
# deja la pregunta en pie: o ese mate existe, y entonces cerrar el nodo vale
# muchisimo, o no existe, y entonces la afirmacion es ruido caro.
#
# Un F0 de 2M la contesta en segundos.  Es el uso mas barato que tiene el
# solver y es exactamente el que el piloto no probo.
#
# LA LECCION DEL PILOTO, CLAVADA AQUI.  23 de las 36 tareas del piloto fueron
# DISPROVED instantaneos porque se preguntaba WHITE_WIN sobre posiciones con
# eval -10000 — es decir, se preguntaba si ganaba el bando que estaba
# perdiendo.  El objetivo va POR SIGNO del valor respaldado, siempre.
FRAGILE_ARM = 'fragile'
# Cupo PROPIO y pequeno.  Separado del de la deuda a proposito: son dos
# apetitos distintos y compartir cap significaria que una purga de deuda mata
# este brazo o al reves.  Pequeno porque cada tarea es una pregunta concreta,
# no una barrida.
FRAGILE_QUEUE_CAP = 50
FRAGILE_SCAN_ROWS = 2_000
# Mismo peldano F0 que la deuda HOY.  Constante propia para que ajustar uno no
# mueva el otro sin querer: son dos politicas que coinciden en un numero, no
# un numero compartido.
FRAGILE_STAGE_NODES = DEBT_STAGE_NODES


def fragile_mate_claims(scan=FRAGILE_SCAN_ROWS):
    """Nodos UNKNOWN que AFIRMAN mate y no lo tienen mirado por todos lados.

    Se escanea por ``updated`` descendente y con tope, igual que el completado
    de cobertura: una afirmacion fragil aparece justo donde algo acaba de
    moverse.  Devuelve ``[(Position, goal)]``, con el objetivo ya resuelto POR
    SIGNO.
    """
    rows = list(Position.objects.filter(status='UNKNOWN').filter(
        Q(backed_eval__gte=MATE_BAND) | Q(backed_eval__lte=-MATE_BAND)
    ).order_by('-updated')[:scan])
    if not rows:
        return []
    children = _backed_children_by_parent([row.key for row in rows])
    found = []
    for row in rows:
        if not coverage_is_partial(row, children.get(row.key, ())):
            continue
        goal = ('WHITE_WIN' if row.backed_eval > 0 else 'BLACK_WIN')
        found.append((row, goal))
    return found


def enqueue_fragile_mate_solves(cap=FRAGILE_QUEUE_CAP, scan=FRAGILE_SCAN_ROWS):
    """Pone las afirmaciones fragiles de mate delante del solver, a F0.

    Devuelve cuantas tareas se crearon.  El resultado ``DISPROVED`` que vuelva
    sigue siendo advisory y no cierra nada: sobre una posicion ``UNKNOWN``,
    ``_dispute_from_solver`` no tiene status que discutir y se limita a dejar
    la senal.  Esa semantica es de doc 18 y aqui no se toca.
    """
    from .models import SolveTask

    pending = SolveTask.objects.filter(state='PENDING',
                                       arm=FRAGILE_ARM).count()
    room = max(0, int(cap) - pending)
    if room <= 0:
        return 0

    candidates = fragile_mate_claims(scan=scan)
    if not candidates:
        return 0
    keys = [row.key for row, _goal in candidates]
    # Dedup en dos direcciones: nada que este brazo ya pregunto (aunque haya
    # terminado — repetir la misma pregunta al mismo presupuesto da la misma
    # respuesta) y nada que tenga YA un solve vivo por cualquier otra via.
    taken = set(SolveTask.objects.filter(
        position_id__in=keys, arm=FRAGILE_ARM,
        state__in=('PENDING', 'LEASED', 'COMPLETED'),
    ).values_list('position_id', flat=True))
    taken |= set(SolveTask.objects.filter(
        position_id__in=keys, state__in=('PENDING', 'LEASED'),
    ).values_list('position_id', flat=True))

    made = []
    for row, goal in candidates:
        if len(made) >= room:
            break
        if row.key in taken:
            continue
        taken.add(row.key)
        made.append(SolveTask(
            position=row, goal=goal, budget_stage='F0',
            budget_nodes=FRAGILE_STAGE_NODES, arm=FRAGILE_ARM))
    if not made:
        return 0
    SolveTask.objects.bulk_create(made, ignore_conflicts=True)
    DBEvent.objects.create(kind='FRAGILE_ENQUEUED', payload={
        'created': len(made), 'pending_before': pending, 'cap': int(cap),
        'candidates': len(candidates),
        'white': sum(1 for task in made if task.goal == 'WHITE_WIN'),
        'black': sum(1 for task in made if task.goal == 'BLACK_WIN')})
    return len(made)


def adversarial_arms_enabled():
    """Interruptor de despliegue de los dos brazos adversariales.

    Apagado por DEFECTO, y no por prudencia generica: el paquete existe para
    MEDIR si el explorador que se refuta a si mismo cierra mas, y esa medida
    necesita un "antes" tomado con el codigo ya desplegado y los brazos
    todavia quietos.  Se enciende con ``ATOMICDB_ADVERSARIAL = True`` cuando
    el snapshot de referencia esta en la tabla.
    """
    return bool(getattr(settings, 'ATOMICDB_ADVERSARIAL', False))


# Un click de visitante pide COMO MUCHO esto.  El completado automatico de
# cobertura se limita a tres jugadas porque busca cerrar un nodo; esto es otra
# cosa — "mirad todo lo que aqui no se ha mirado" — y sesenta y cuatro es una
# expansion generosa que sigue siendo una sola decision humana.
UNEXPLORED_CLICK_CAP = 64


def is_unexplored(child):
    """SIN EXPLORAR: nadie ha buscado AQUI todavia.

    El discriminante son los NODOS — el mismo de la siembra y del chip de la
    tabla (§ ``_seed_child_eval``, ``views._walked_value``): cero busqueda
    propia y cero peso en el respaldo.  Una eval SEMBRADA por la linea del
    padre no cuenta como exploracion: "una siembra no es una medida, es una
    reclamacion heredada", y el boton existe justo para comprar la medida.
    Antes esos hijos caminados quedaban fuera ("include all walked nodes in
    the Queue all unexplored button" — comunidad, 8-ago) y como ademas ya
    tenian un numero, nada volvia a pedirles analisis propio: la reclamacion
    heredada se quedaba de titular indefinidamente.

    Un hijo con RESPALDO si cuenta como explorado: su numero viene de
    busqueda real en su subarbol, no de una linea de paso.

    A BACKED NUMBER WITH NO NODES BEHIND IT IS NOT THAT.  A line a visitor
    walked carries a number up without a single engine node, and the page
    says so itself with the ``walked`` chip; a seeded reply somebody stepped
    into gets its own seeded number written back as its backing, with no
    nodes either.  This predicate used to ask for ``backed_eval is None`` as
    well, so any backed number exempted the move, measured or not: on
    ``82ec7537`` the button queued thirteen moves and skipped six that nobody
    had ever searched, five walked (Nd7 at -29 among them, -1417 once it was
    searched) and one seeded, which is the request of 8-Aug left half done
    ("the analyse all unanalysed button doesnt request the old walked
    nodes", Eclipsia, 11-Oct).  The discriminant is the one stated at the
    top, and only that: no search of its own and no search weight in its
    backing.

    Vive aqui, con nombre, porque la pagina tiene que ETIQUETAR con el mismo
    criterio con el que el boton CUENTA: mientras fueron dos predicados, el
    boton ofrecia "analizar 20 respuestas sin explorar" encima de una tabla
    con cero filas asi.
    """
    return (child.status == 'UNKNOWN'
            and not (child.nodes_invested or 0)
            and not (child.backed_nodes or 0))


def unexplored_children(pos):
    """Los hijos MATERIALIZADOS de ``pos`` que siguen sin explorar."""
    return [edge.child for edge in
            Edge.objects.filter(parent=pos).select_related('child')
            .order_by('id')
            if is_unexplored(edge.child)]


def is_unjudged(child):
    """Sin JUICIO de ninguna clase: ni status, ni eval de ninguna
    procedencia, ni respaldo.

    Es el criterio de los brazos AUTOMATICOS (§ dn-repair, § expansion por
    incertidumbre), y es deliberadamente MAS estrecho que ``is_unexplored``:
    una eval sembrada por el MultiPV del padre ya es una senal que esos
    brazos saben leer, y comprarle motor seria gasto que no descubre nada.
    El boton HUMANO si la recompra (§ is_unexplored), porque alli lo que se
    pide es la medida que la siembra no es.
    """
    return (child.status == 'UNKNOWN' and child.eval_cp is None
            and child.backed_eval is None)


def unjudged_children(pos):
    """Los hijos materializados de ``pos`` sin juicio de ninguna clase."""
    return [edge.child for edge in
            Edge.objects.filter(parent=pos).select_related('child')
            .order_by('id')
            if is_unjudged(edge.child)]


def enqueue_unexplored_children(pos, cap=UNEXPLORED_CLICK_CAP,
                                source=AnalysisTask.Source.USER,
                                requested_by='', route='', children=None):
    """Encola las jugadas sin mirar de ``pos``. Devuelve cuantas se encolaron.

    Es ``enqueue_coverage_completion`` sin su guarda de unilateralidad: alli
    el sistema decide que un nodo esta a punto de cerrarse, aqui lo decide una
    persona que esta mirando la pagina.  Lo que si comparte es el dedup: una
    jugada que ya tiene tarea viva no gasta cupo ni crea una segunda.

    ``route`` es la ruta declarada del peticionario HASTA ``pos``; cada tarea
    hija viaja con ``ruta + su jugada`` para que el aviso de vuelta cuente la
    linea en el orden del autor (el click masivo era el unico camino USER que
    perdia la ruta, y sus avisos salian en el linaje canonico).

    ``children`` deja al llamante elegir OTRO predicado — los brazos
    automaticos pasan ``unjudged_children`` porque una siembra ya les da
    senal; el boton humano usa el default y recompra la siembra a proposito.
    """
    edges_by_child = {}
    if route:
        edges_by_child = {e.child_id: e.move_uci
                          for e in Edge.objects.filter(parent=pos)}
    queued = 0
    for child in (unexplored_children(pos) if children is None
                  else children):
        if queued >= cap:
            break
        clamp = _short_mate_clamp(child)
        if clamp is None:
            # Un click humano compra sondas de grado peticion, no semillas de
            # cobertura: el primer analisis de cada respuesta entra por el
            # primer peldano de la escalera de peticiones (orden 28-jul, 512M).
            budget = max(REQUEST_BUDGET_LADDER[0], budget_for(child))
        else:
            # Salvo que la respuesta ya reclame un mate corto con distancia
            # conocida: eso se verifica barato.  Desde que los hijos con eval
            # SEMBRADA entran por este boton (una siembra no es una medida),
            # este brazo es un caso vivo: la linea del padre puede haber
            # dejado una distancia de mate, y a esa reclamacion no se le
            # compra una excavacion sino la verificacion que la iguala.
            # ``budget_for`` ya trae la escalera por visitas, que sigue
            # mandando cuando pide mas que el clamp.
            budget = budget_for(child)
        if source != AnalysisTask.Source.USER:
            # A system arm (the uncertainty expansion) mints through here.
            budget = server_picked_budget(budget, clamp, pos=child)
        child_route = ''
        if route and child.key in edges_by_child:
            child_route = route + ',' + edges_by_child[child.key]
        # La tarea viva se busca por POSICION, no por (posicion, generacion):
        # el dedup con generacion podia crear una segunda tarea si las visitas
        # se movieron desde que nacio la primera.  Y sumarse a la de otra
        # persona pasa por la MISMA puerta que el click individual
        # (``add_requester``): respaldo anotado, aviso de vuelta y sitio en la
        # cola — el click masivo era el unico camino que tiraba al segundo
        # peticionario (reporte de math_god, 17-ago: "it just ignores my
        # request").  Un respaldo cuenta en el total devuelto: el click de
        # quien se suma compro exactamente ese analisis, aunque no lo creara.
        vivo = (AnalysisTask.objects
                .filter(position=child,
                        state__in=(AnalysisTask.TState.PENDING,
                                   AnalysisTask.TState.LEASED))
                .order_by('id').first())
        if vivo is not None:
            respaldado = add_requester(vivo, requested_by)
            if vivo.state == AnalysisTask.TState.PENDING \
                    and vivo.source != source:
                vivo.source = source
                if child_route and not vivo.route:
                    vivo.route = child_route
                fields = ['source', 'route']
                if source == AnalysisTask.Source.USER:
                    fields.append(_stamp_request(vivo))
                vivo.save(update_fields=fields)
                queued += 1
            elif respaldado:
                queued += 1
            continue
        try:
            # Punto de guardado propio, EN LA CONEXION DE ATOMICDB (sin
            # ``using`` el savepoint caeria en la base default y el choque
            # dejaria rota la transaccion real): el llamante va dentro de
            # una transaccion (el padre bajo select_for_update) y esto no
            # puede romperla.
            with transaction.atomic(using=router.db_for_write(AnalysisTask)):
                AnalysisTask.objects.create(
                    position=child, generation=child.visits,
                    budget_nodes=budget,
                    multipv=multipv_for(child.visits, budget, clamp=clamp),
                    source=source, requested_by=requested_by,
                    route=child_route,
                    requested_at=(timezone.now()
                                  if source == AnalysisTask.Source.USER
                                  else None))
        except IntegrityError:
            # Carrera perdida: otra tarea de la MISMA generacion (otro padre
            # por transposicion, o el selector) nacio entre el dedup de
            # arriba y este insert, y (posicion, generacion) es unica.  Era
            # un 500 en el boton (reporte de Eclipsia, 6-sep).  Sumarse a
            # ella es exactamente el brazo del dedup; si ya no esta viva, no
            # hay nada que comprar.
            vivo = (AnalysisTask.objects
                    .filter(position=child,
                            state__in=(AnalysisTask.TState.PENDING,
                                       AnalysisTask.TState.LEASED))
                    .order_by('id').first())
            if vivo is not None:
                if add_requester(vivo, requested_by):
                    queued += 1
                continue
            # No race at all: the slot is held by a request somebody
            # WITHDREW.  The single click revives that row
            # (§ ``_revive_withdrawn``); this one used to skip the move in
            # silence, so the button kept counting a reply it could never
            # queue.
            withdrawn = (AnalysisTask.objects
                         .filter(position=child, generation=child.visits,
                                 state=AnalysisTask.TState.CANCELLED)
                         .first())
            if withdrawn is not None:
                _revive_withdrawn(
                    withdrawn, budget,
                    multipv_for(child.visits, budget, clamp=clamp),
                    requested_by, child_route, source=source)
                queued += 1
            continue
        queued += 1
    return queued


# ---------------- verificar la PV vigente de una posicion ----------------
#
# EL CASO QUE LO PIDIO (Wolfram, 30-jul).  Un nodo dice +9 a mucha profundidad
# y su respaldo dice +6.  Una de las dos afirmaciones es falsa: o la PV propia
# reclama una linea que los analisis de los hijos no sostienen, o el respaldo
# viene de un subarbol que nadie ha mirado lo suficiente.  El unico modo de
# saber cual era pedir analisis a mano, posicion por posicion, bajando por la
# linea — que es lo que este boton hace de una vez.
#
# LOS DOS USOS, QUE NO SON EL MISMO (Wolfram, 3-ago).  El boton se pulsa por
# dos motivos y hasta hoy solo servia bien para uno:
#
#   1. EXPANDIR HOJAS.  "once you covered the first PV, the highest leaf node
#      can be 2nd or 3rd line a PV, and would be nice to have it expanded with
#      one button."
#   2. MEJORAR LA PV DE UN NODO INTERNO.  "You request 10B analysis in internal
#      node and then once it is ready you click Verify PV to expand better
#      white moves than are currently in a tree.  Here it might be
#      counter-productive to expand a leaf if it is present yet."
#
# No hacen falta dos botones ni un desplegable donde elegir cual: los dos piden
# LO MISMO — comprar analisis exactamente donde falta verificacion — y solo se
# diferencian en donde esta ese sitio.  Asi que el click no pregunta, CAMINA:
# baja por la linea, cruza sin gastar todo lo que ya esta verificado y compra
# en el primer hueco.  Si el nodo interno acaba de recibir sus 10B, el paseo
# atraviesa lo cubierto y aparece por debajo (uso 2); si la linea 1 esta
# cubierta entera hasta su hoja, se pasa a la linea 2 y luego a la 3 (uso 1).
# Un solo boton, y el aviso de vuelta dice cual de las dos cosas acabo
# haciendo, que es la otra mitad de lo que pidio: "tell user directly after
# pressing the button what it actually did".
#
# DE DONDE SALEN LAS LINEAS.  De ``last_analysis`` mientras queden vigentes, y
# despues del ARBOL: cuando el ultimo pase fue mas profundo y mas estrecho que
# el anterior, las jugadas del ancho de ayer ya no estan en el escaparate pero
# siguen siendo hijos con eval sembrada, y por ahi se puede caminar igual (§
# ``_verify_candidates``).  El aviso dice cuando un candidato salio de ahi.
#
# DE QUIEN ES LA LINEA QUE SE SIGUE.  Del nodo donde se esta parado, siempre
# que ese nodo tenga analisis propio que la respalde: bajar es exactamente
# cambiar de opinion sobre la continuacion, y lo que sabe el de abajo es mas
# nuevo y mas profundo que la PV que el padre guardo.  Cuando el nodo no tiene
# con que opinar — nadie lo ha mirado todavia — sigue mandando la reclamacion
# heredada del nodo que se pulso.  El paseo avanza sobre AFIRMACIONES y nunca
# sobre ausencias, y de ahi sale solo la regla que se pedia: por debajo de un
# nodo sin verificar no hay nada de que fiarse, asi que en cuanto seguir exige
# inventarse su continuacion, el paseo se para.
#
# GUARDARRAILES, los mismos que el descenso de la frontera (§
# ``_descend_frontier``): un conjunto de visitados — el DAG transpone y hasta
# cierra ciclos, que 1.Nf3 Nf6 2.Ng1 Ng8 ES la posicion inicial — y un tope
# duro de plies.
#
# DIECISEIS PLIES.  Es una sola decision humana, igual que el boton masivo, asi
# que su coste tiene que estar acotado por algo que no dependa de lo que el
# motor decidiera guardar.  Ocho jugadas por bando es donde una discrepancia de
# tres peones ya se ha manifestado; mas alla, lo que hace falta no es este
# boton sino una campana.  ``STORED_PV_MAX_PLIES`` (24) recorta lo que se
# ALMACENA y no vale como tope aqui: es un limite de disco, no de gasto.
PV_VERIFY_MAX_PLIES = 16
# TRES LINEAS, y no las cinco que puede traer un multipv ancho: el respaldo lo
# mueven las alternativas que de verdad compiten con la principal, y a partir
# de la cuarta lo que hay es relleno de un escaparate.  El tope tambien acota
# lo que un click puede llegar a CAMINAR cuando no compra nada.
PV_VERIFY_MAX_LINES = 3


class VerifyOutcome(int):
    """Cuantas tareas compro el click, con el recibo de lo que hizo pegado.

    Sigue siendo un ``int`` a proposito, por lo mismo que ``RequestOutcome``
    sigue siendo un ``str``: la vista lo mete en ``{'queued': ...}`` tal cual y
    quien solo quiera el numero lo compara con un numero.  El detalle — que
    linea se siguio, cuanto llevaba verificado y que se compro — viaja aparte,
    para el unico que lo necesita: el aviso que lee el humano.
    """

    def __new__(cls, value, **detail):
        outcome = super().__new__(cls, value)
        outcome.detail = detail
        return outcome


def _verify_lines(pos):
    """Las lineas VIGENTES de ``pos``, en el orden en que las emitio el motor.

    Mismo criterio que ``solve_estimate.current_line`` — que es exactamente el
    primer elemento de esta lista — porque saltarse el escaparate ancho de un
    pase ANTERIOR es la misma regla contada dos veces: verificar la linea 2 de
    ayer seria verificar el veredicto de ayer.
    """
    return [line for line in (pos.last_analysis or [])
            if isinstance(line, dict) and not line.get('prior_pass')]


def _verify_tree_moves(pos, taken):
    """Los HIJOS que valen como candidato, mejor conocimiento primero.

    Ordenados como la tabla del explorador ordena sus filas: por el mejor
    conocimiento actual del hijo (§ ``best_known_eval``) puesto en la
    perspectiva del que mueve.  El desempate por UCI es solo para que dos
    clicks iguales compren lo mismo.

    QUE NO ENTRA.  Las jugadas que ya cubre una linea caminada (``taken``),
    porque seria caminar dos veces lo mismo; los hijos ya CERRADOS, que no
    tienen linea que verificar sino un veredicto; y los hijos de los que el
    arbol no sabe absolutamente nada — para esos esta el boton de al lado, que
    compra ANCHURA (§ ``is_unexplored``), y meterlos aqui convertiria un click
    de verificacion en uno de expansion a ciegas.
    """
    stm_white = pos.fen.split()[1] == 'w'
    ranked = []
    for edge in Edge.objects.filter(parent=pos).select_related('child'):
        child = edge.child
        if edge.move_uci in taken or child.status != 'UNKNOWN':
            continue
        known = best_known_eval(child)
        if known is None:
            continue
        ranked.append((-(known if stm_white else -known), edge.move_uci))
    ranked.sort()
    return [uci for _, uci in ranked]


def _verify_candidates(pos):
    """Que puede caminar este click: ``(numero, pv, sale del arbol)``.

    DOS FUENTES.  Primero las lineas VIGENTES de ``last_analysis``, que son las
    de siempre.  Y cuando se acaban — porque el ultimo pase fue mas profundo y
    mas estrecho que el anterior — se sigue por los HIJOS del arbol.

    POR QUE HACE FALTA LA SEGUNDA (Wolfram, 3-ago): "top 2 lines were covered,
    but top 5 lines from one of earlier passes were not, thus 4. h3 can still
    be covered by Verify PV".  El arbitraje entre pases es deliberado y no se
    toca: un pase mas profundo manda sobre el escaparate ancho de ayer, asi que
    ``_verify_lines`` deja fuera las lineas viejas y hace bien.  Pero las
    JUGADAS de aquel pase ancho no se fueron con el: el ingest las sembro como
    hijos con su eval (§ ``_seed_child_eval``), y ahi siguen, en el arbol, con
    conocimiento suficiente para saber cual mirar primero.  El escaparate viejo
    es una reclamacion caduca; el hijo expandido es un hecho.

    El tope es el de siempre — ``PV_VERIFY_MAX_LINES`` en TOTAL, no por fuente
    — porque lo que acota es lo que un click puede llegar a caminar, y al paseo
    le da igual de donde salio la jugada.
    """
    candidates, taken, slot = [], set(), 0
    for index, line in enumerate(_verify_lines(pos)[:PV_VERIFY_MAX_LINES],
                                 start=1):
        slot = index
        pv = line.get('pv')
        if not isinstance(pv, list) or not pv:
            continue           # una linea sin PV no es una linea que caminar
        candidates.append((index, list(pv), False))
        taken.add(pv[0])
    room = PV_VERIFY_MAX_LINES - len(candidates)
    if room > 0:
        for offset, uci in enumerate(_verify_tree_moves(pos, taken)[:room],
                                     start=1):
            # Una jugada suelta ES una linea: el paseo compra ese hijo y, si ya
            # estaba cubierto, sigue por la linea PROPIA del hijo — la misma
            # regla de ``_verify_step``, sin excepcion para esta puerta.
            candidates.append((slot + offset, [uci], True))
    return candidates


def _verify_step(node, spine, trust_own):
    """La jugada que toca desde ``node`` y la linea que queda por debajo.

    DOS FUENTES Y UN ORDEN.  Manda la linea PROPIA del nodo cuando el nodo
    tiene con que opinar (``trust_own``: su analisis ya cubre lo que este click
    le compraria); si no, sigue mandando la reclamacion heredada del nodo que
    se pulso.

    Devuelve ``(None, [])`` cuando no queda jugada legal que seguir — una PV
    vieja, o de antes de un rekey, deja de aplicar a mitad, y un TERMINAL no
    tiene continuacion ninguna.  Ahi el paseo se acaba sin error: el prefijo
    que si aplica es informacion, el resto no existe.
    """
    legal = logic.legal_moves(node.fen)
    if trust_own:
        own = (solve_estimate.current_line(node) or {}).get('pv')
        if isinstance(own, list) and own and isinstance(own[0], str) \
                and own[0] in legal:
            return own[0], list(own[1:])
    if spine and isinstance(spine[0], str) and spine[0] in legal:
        return spine[0], list(spine[1:])
    return None, []


def _buy_verification(child, requested_by='', route=''):
    """Compra la verificacion de UN nodo.  Devuelve ``(estado, presupuesto)``.

    Tres estados y ninguno es un error: ``'covered'`` (ya tiene COMPLETADO ese
    presupuesto o mas), ``'in-flight'`` (ya hay trabajo vivo suyo en la cola) y
    ``'queued'`` (creada, o promovida desde autonoma — que para quien mira la
    cola es lo mismo: adelanta).

    Presupuesto: ``max(REQUEST_BUDGET_LADDER[0], budget_for(child))``, el mismo
    suelo de grado peticion que el boton masivo.  ``budget_for`` manda cuando
    pide mas, y con el viaja su clamp de mates cortos: un nodo que ya reclama
    un mate corto con distancia conocida se VERIFICA barato en vez de
    excavarse.

    Lo COMPLETADO manda sobre el suelo de peticion.  El suelo existe para que
    un click no pague calderilla, no para encargar una busqueda peor que la
    guardada: un hijo con 512M completados no necesita los 128M del boton del
    padre, y encargarlos gastaba computo donado en repetir la respuesta que ya
    estaba.  Vale para las dos ramas del presupuesto — el clamp de mate corto
    pide aun menos, asi que lo respeta con mas razon.
    """
    clamp = _short_mate_clamp(child)
    # Verify PV compra la LINEA al grado de peticion, no la escalera de
    # budget_for: en una posicion muy visitada la escalera llega a 10B y un
    # click encolaba la PV entera a 10B por nodo (26 tareas, 25-ago). El
    # clamp de mates cortos sigue mandando porque pide aun menos, y lo
    # COMPLETADO sigue mandando sobre este suelo mas abajo.
    budget = (REQUEST_BUDGET_LADDER[0]
              if clamp is None else budget_for(child))
    done = _completed_max_budget(child)
    if done is not None and done >= budget:
        return 'covered', budget
    task, created = AnalysisTask.objects.get_or_create(
        position=child, generation=child.visits,
        defaults={'budget_nodes': budget,
                  'multipv': multipv_for(child.visits, budget, clamp=clamp),
                  'source': AnalysisTask.Source.USER,
                  'requested_by': requested_by,
                  'route': route,
                  'requested_at': timezone.now()})
    if created:
        # "Newest first" holds for the searches a line walk buys too
        # (seaside_cliff, 4-Nov-2026): they were the one purchase that
        # skipped it.
        _apply_lifo_preference(task, requested_by)
        return 'queued', budget
    if task.state == AnalysisTask.TState.CANCELLED:
        # A withdrawn request is not work in flight: nothing is queued and
        # nothing will be.  Taken for live work, the walk moved on and that
        # position was never searched however often the button was pressed.
        _revive_withdrawn(task, budget,
                          multipv_for(child.visits, budget, clamp=clamp),
                          requested_by, route)
        _apply_lifo_preference(task, requested_by)
        return 'queued', budget
    if task.state == 'PENDING' and task.source != AnalysisTask.Source.USER:
        task.source = AnalysisTask.Source.USER
        if requested_by and not task.requested_by:
            task.requested_by = requested_by
        if route and not task.route:
            task.route = route
        task.save(update_fields=['source', 'requested_by', 'route',
                                 _stamp_request(task)])
        _apply_lifo_preference(task, requested_by)
        return 'queued', budget
    return 'in-flight', budget


def _mark_verified(counts, plies):
    """Alarga el prefijo YA VERIFICADO del paseo, mientras siga siendo prefijo.

    Es la cifra que el aviso dice en voz alta ("covered for 6 plies"), asi que
    tiene que ser contigua y anterior a la primera compra: un nodo cubierto
    suelto por debajo del hueco no hace mas profunda la parte verificada.
    """
    if not counts['queued'] and counts['covered_plies'] == plies - 1:
        counts['covered_plies'] = plies


def _walk_pv_frontier(pos, pv, requested_by='', route=''):
    """Baja por ``pv`` comprando donde falta verificacion.  Devuelve el conteo.

    QUE MATERIALIZA.  Lo mismo que un click de navegacion y por las mismas tres
    llamadas que usa el ``goto`` del explorador: legalidad por
    ``logic.legal_moves``, nodo por ``get_or_create_position`` heredando la
    campana del padre, y arista por ``Edge.get_or_create``.  Aqui no se
    reimplementa ninguna regla; una PV es una ruta como cualquier otra y tiene
    que producir exactamente el mismo arbol que producirla a mano.

    QUE CRUZA SIN GASTAR: una posicion YA CERRADA (comprarle analisis a un nodo
    resuelto es gastar en una pregunta contestada) y una YA VERIFICADA a este
    presupuesto o mas.  Las dos se cuentan como parte de la linea cubierta y el
    paseo SIGUE: la discrepancia que se persigue puede estar debajo.

    NO se pide nada sobre ``pos``: su eval profundo es justamente la mitad del
    desacuerdo que hay que contrastar, y ya esta comprado.  Lo que falta es la
    otra mitad, que vive en la linea.
    """
    counts = {'queued': 0, 'in_flight': 0, 'covered_plies': 0, 'plies': 0,
              'budget': None, 'move': '', 'move_fen': ''}
    visited = {pos.key}
    node, spine, plies = pos, list(pv), 0
    # En ``pos`` la linea ya la eligio el llamante — es la que se esta
    # verificando — asi que su propio ``last_analysis`` no vuelve a opinar.
    trust_own = False
    # La ruta declarada del peticionario se alarga con cada ply caminado: el
    # aviso de cada nodo vuelve contando SU linea, no la canonica.
    walked_route = route
    while plies < PV_VERIFY_MAX_PLIES:
        uci, spine = _verify_step(node, spine, trust_own)
        if uci is None:
            break
        child, closed_below = get_or_create_position_linked(
            logic.apply_move(node.fen, uci), campaign_id=node.campaign_id)
        _edge, made = Edge.objects.get_or_create(parent=node, move_uci=uci,
                                                 defaults={'child': child})
        # The edge may complete ``node``'s move list (§
        # ``mark_expanded_if_complete``): then ``node`` is climbed too, by
        # one of the two climbs below or by its own.
        completed = made and mark_expanded_if_complete(node)
        if closed_below:
            # Born now and linked to closed children that already existed
            # (§ link_existing_children): the climb starts at the new node and
            # re-reads ``node`` on the way.  Read again, ``child`` says
            # whether that closed it, and the walk goes on from what it is.
            settle_linked_children(child, [node.key])
        elif completed or (child.status != 'UNKNOWN'
                           and node.status == 'UNKNOWN'):
            # LA MISMA CASCADA QUE EL ``goto`` DEL EXPLORADOR, y por el mismo
            # motivo (§ ``views.explore_play``, 29-jul): caminar una linea
            # tambien DESCUBRE terminales — el ultimo ply de una PV de mate
            # materializa el nodo explotado, que nace ya cerrado en
            # ``get_or_create_position`` — y sin esta llamada el padre se
            # queda UNKNOWN con un hijo ganador YA escrito en la tabla,
            # esperando a que un analisis ajeno toque la familia.  Es el
            # "delay" que la comunidad reporto en julio, reabierto por la otra
            # puerta que materializa aristas: el docstring de aqui arriba
            # promete que una PV "tiene que producir exactamente el mismo
            # arbol que producirla a mano", y hasta hoy no lo cumplia.
            #
            # LA GUARDA SOBRE ``node`` ACOTA EL COSTE a lo que hay que
            # arreglar: un padre ya cerrado no tiene nada que recalcular, asi
            # que un paseo por terreno resuelto sigue costando cero.
            backup_cascade([node.key])
            backup_backed_evals([node.key])
        if child.priority <= DEAD / 2:
            child.priority = 0.0   # ruta nueva: revive de la lapida
            child.save(update_fields=['priority'])
        if walked_route:
            walked_route = walked_route + ',' + uci
        parent_fen, node, plies = node.fen, child, plies + 1
        if child.key in visited:
            break              # ciclo o transposicion: la arista queda escrita
        visited.add(child.key)
        if child.status != 'UNKNOWN':
            # Un cierre no tiene linea que seguir, tiene un testigo: de aqui
            # para abajo vuelve a mandar la reclamacion heredada.
            trust_own = False
            _mark_verified(counts, plies)
            continue
        state, budget = _buy_verification(child, requested_by, walked_route)
        trust_own = state == 'covered'
        if state == 'covered':
            _mark_verified(counts, plies)
            continue
        if state == 'in-flight':
            counts['in_flight'] += 1
            continue
        if not counts['queued']:
            counts['budget'], counts['move'] = budget, uci
            counts['move_fen'] = parent_fen
        counts['queued'] += 1
    counts['plies'] = plies
    return counts


def verify_candidates(pos):
    """La lista de ``_verify_candidates``, para quien tiene que OFRECERLA.

    El explorador no puede numerar las lineas por su cuenta.  Si la pagina
    cuenta una lista y el paseo camina otra, pedir la 3 acaba comprando la que
    el servidor decida, que es justo lo que hay que cerrar, asi que el selector
    se pinta con ESTOS numeros y con ningun otro.
    """
    return _verify_candidates(pos)


def enqueue_pv_verification(pos, requested_by='', route='', line=0):
    """Compra analisis donde la verificacion de la linea FALTA.  Cuantas.

    Empieza por la linea VIGENTE de ``last_analysis`` — saltando el escaparate
    ancho de un pase anterior, con el mismo criterio que ``claimed_mate_plies``
    — y baja por ella con ``_walk_pv_frontier``.  Cuando esas lineas se acaban
    la lista sigue por los hijos del arbol (§ ``_verify_candidates``).

    CUANDO SE PASA AL SIGUIENTE CANDIDATO: solo cuando el anterior no ha
    dejado NADA que hacer.  Una linea que ya esta cubierta hasta su hoja es
    la peticion 1 de Wolfram — la principal esta hecha, lo que falta por
    expandir es la 2a o la 3a — y ahi pasar es exactamente lo que se pide.
    Una linea que esta EN LA COLA, en cambio, ya se pago: un segundo click
    sobre ella tiene que decir "esperando", no comprar la linea siguiente,
    porque si no doblar clicks doblaria la factura.

    ``line`` ELIGE CANDIDATO, y es la otra mitad de aquella peticion (Wolfram,
    14-ago): "verify PV still completely useless for requesting other lines in
    PV than second - it always tries to request first line".  El recorrido de
    arriba es una CAIDA, no una eleccion: para en el primer candidato con
    hueco, asi que mientras la linea 1 tenga algo que comprar la 3 es
    inalcanzable por muchos clicks que se le den.  Con ``line=N`` se camina la
    N y solo la N, sin caer a la siguiente cuando esa no tiene hueco, porque
    quien la nombro no pidio "la que sea" sino esa.  ``line=0`` sigue siendo la
    caida de siempre, que es lo que compra el click sin elegir.

    Un ``line`` que no esta en la lista NO se redondea al vecino mas cercano ni
    se degrada a la caida: vuelve ``unknown_line`` y no compra nada.  Aceptar a
    ojo un numero que no existe seria reproducir el bug por otra puerta: pedir
    una linea y pagar otra.

    Devuelve un ``VerifyOutcome``: el numero de tareas de siempre, y colgado de
    el lo que hara falta para CONTARLO — la linea que se siguio, si salio
    del arbol o de un analisis vigente, cuantos plies de ella estaban ya
    verificados y que se compro al final.

    El llamante es dueno de la transaccion, igual que en
    ``enqueue_unexplored_children``.
    """
    candidates = _verify_candidates(pos)
    if line:
        candidates = [cand for cand in candidates if cand[0] == line]
        if not candidates:
            return VerifyOutcome(0, line=line, lines_tried=0, from_tree=False,
                                 covered_plies=0, plies=0, in_flight=0,
                                 budget=None, move='', move_fen='',
                                 unknown_line=True)
    covered, walked, tried = 0, 0, 0
    for index, pv, from_tree in candidates:
        tried += 1
        walk = _walk_pv_frontier(pos, pv, requested_by=requested_by,
                                 route=route)
        covered = max(covered, walk['covered_plies'])
        walked = max(walked, walk['plies'])
        if walk['queued'] or walk['in_flight']:
            return VerifyOutcome(
                walk['queued'], line=index, lines_tried=tried,
                from_tree=from_tree,
                covered_plies=walk['covered_plies'], plies=walk['plies'],
                in_flight=walk['in_flight'], budget=walk['budget'],
                move=walk['move'], move_fen=walk['move_fen'])
    # Sin compra no hay linea que nombrar CUANDO se cayo por la lista; con una
    # elegida a mano si la hay, y el aviso tiene que decir SU numero o volvera
    # a hablar de la linea 1.  Lo caminado se cuenta igual: es lo que respalda
    # el "ya esta todo verificado".
    return VerifyOutcome(0, line=line, lines_tried=tried,
                         from_tree=bool(line) and bool(candidates[0][2]),
                         covered_plies=covered, plies=walked, in_flight=0,
                         budget=None, move='', move_fen='')


def _upgrade_by_certificate(task, report):
    """El cierre YA existe: esto sube su GRADO DE PRUEBA, no lo re-cierra.

    Es el camino de la deuda ENGINE.  El status no se toca — ya era ese — y
    tampoco el ``closure``: un ``MATE_PV`` certificado sigue siendo un
    MATE_PV, exactamente lo que produce ``verify_mates`` cuando le alcanza el
    presupuesto.  Lo que cambia es que deja de ser un testigo sin certificar.

    El slack se queda con el MEJOR de los dos: el almacenado venia de la cota
    burda ``100 - len(testigo)``, y el del certificado esta medido sobre la
    racha reversible real del arbol probado.
    """
    pos = Position.objects.select_for_update().get(key=task.position_id)
    if pos.status != task.goal or pos.status == 'UNKNOWN':
        return False
    if pos.proof == 'ANDOR':
        return False                       # ya estaba certificado
    pos.proof = 'ANDOR'
    certified = report.get('clock_slack')
    if certified is not None:
        pos.clock_slack = max(pos.clock_slack or 0, certified)
    pos.save(update_fields=['proof', 'clock_slack', 'updated'])
    DBEvent.objects.create(kind='PROOF_UPGRADED', payload={
        'key': pos.key, 'status': pos.status, 'closure': pos.closure,
        'certificate_nodes': report['nodes'],
        'clock_slack': pos.clock_slack, 'task': task.pk})
    return True


def _dispute_from_solver(task, trusted):
    """Un DISPROVED del solver sobre una posicion cerrada CON ESE MISMO status.

    El solver dice, con busqueda exhaustiva, que el objetivo NO se puede
    forzar; el arbol dice que si.  Uno de los dos miente y el arbol solo tiene
    un testigo sin certificar, asi que la sospecha es seria.

    Pero un DISPROVED NO trae certificado — mi solver solo los emite para
    PROVED — asi que es una afirmacion sin reproducir.  Aceptarla de
    cualquiera seria darle a un voluntario un boton para borrar cierres.  De
    modo que:

      * de una identidad de CONFIANZA (la misma puerta que los TB de seis
        piezas): revoca, porque ahi el operador responde por su maquina;
      * de cualquier otra: se registra la sospecha y se encola la
        re-certificacion servidor-side, que SI reproduce la refutacion antes
        de tocar nada.

    En los dos casos queda evento: la deuda sospechosa se ve.
    """
    pos = Position.objects.select_for_update().get(key=task.position_id)
    if pos.status != task.goal or pos.status == 'UNKNOWN':
        return False
    if _closure_is_independent(pos):
        return False                       # TERMINAL/TB/ANDOR: no se discute
    DBEvent.objects.create(kind='SOLVE_DISPUTE_SIGNAL', payload={
        'key': pos.key, 'status': pos.status, 'closure': pos.closure,
        'proof': pos.proof, 'task': task.pk, 'trusted': bool(trusted),
        'machine': task.machine})
    if not trusted:
        return False
    revoke_closure(pos.key, reason='solver-disproved-the-goal',
                   mark_disputed=True)
    return True


def _close_by_certificate(task, report):
    """Cierra la posicion con ``closure='SOLVE'`` y el slack del certificado."""
    pos = Position.objects.select_for_update().get(key=task.position_id)
    if pos.status != 'UNKNOWN':
        return False
    pos.status = task.goal
    pos.closure = 'SOLVE'
    pos.proof = 'ANDOR'          # reproducido entero, no un testigo
    pos.clock_slack = report.get('clock_slack')
    pos.save(update_fields=['status', 'closure', 'proof', 'clock_slack',
                            'updated'])
    _emit_closure_events(pos, certificate_nodes=report['nodes'],
                        depth=report['depth'],
                        clock_slack=report.get('clock_slack'), task=task.pk)
    return True


def _tb_rejected(position_key, reason, **payload):
    DBEvent.objects.create(kind='TB_REJECTED', payload={
        'key': position_key, 'reason': reason, **payload})


def tb_server_max_men():
    """The most pieces the server's own tables cover (5, or 6 with the six)."""
    return int(getattr(settings, 'ATOMICDB_TB_SERVER_MAX_MEN', 5))


def prepare_tb_closure(position_key, wdl, user=None, dtz=None):
    """Validate and, within the server's tables, probe TB before any encompassing write tx.

    ``dtz`` es ADITIVO y opcional: un worker anterior a este protocolo no
    lo manda y el cierre sigue exactamente igual, con ``clock_slack`` 0 —
    que es lo unico honesto, porque un WDL a secas asume haberse
    alcanzado justo tras un reset.  El WDL se sigue re-verificando en el
    servidor hasta ATOMICDB_TB_SERVER_MAX_MEN piezas (5 por defecto, 6 con
    las tablas de seis); el DTZ se ACEPTA SIN VERIFICAR y queda
    marcado como tal en el evento.  La verificacion dura del DTZ llega
    con los certificados de P1c.
    """
    try:
        pos = Position.objects.only('key', 'fen', 'status').get(
            key=position_key)
    except Position.DoesNotExist:
        return None
    if pos.status != 'UNKNOWN' or not logic.tb_applicable(pos.fen):
        return None
    try:
        wdl = int(wdl)
    except (TypeError, ValueError):
        wdl = 99
    if wdl not in (-2, -1, 0, 1, 2):
        _tb_rejected(pos.key, 'invalid-wdl', worker_wdl=wdl)
        return None

    men = logic.piece_count(pos.fen)
    server_max = tb_server_max_men()
    if men <= server_max:
        server_wdl = tb.probe_wdl(pos.fen, max_pieces=server_max)
        if server_wdl is None or int(server_wdl) != wdl:
            _tb_rejected(
                pos.key,
                'server-probe-unavailable' if server_wdl is None
                else 'wdl-mismatch',
                worker_wdl=wdl, server_wdl=server_wdl)
            return None
    else:
        trusted = set(getattr(settings, 'ATOMICDB_TB_TRUSTED', ()))
        username = getattr(user, 'username', '') if user is not None else ''
        if not (getattr(user, 'is_staff', False) or username in trusted):
            _tb_rejected(pos.key, 'untrusted-six-piece', worker_wdl=wdl,
                         username=username)
            return None
    try:
        dtz = None if dtz is None else int(dtz)
    except (TypeError, ValueError):
        dtz = None
    return {'key': pos.key, 'fen': pos.fen, 'wdl': wdl, 'dtz': dtz}


def prepare_server_tb_closure(position_key, fen):
    """Settle a searched position from the server's own tables, if they cover it.

    A worker only probes the tables it carries (the 3-4-5 set, or none on an
    old worker), so a position beyond them arrives as a plain search.  When
    the server's tables (ATOMICDB_TB_SERVER_MAX_MEN) cover it, their exact
    result goes through the same validation as a worker's WDL.  None when
    they don't, and the caller ingests the search as before.
    """
    wdl = server_tables_wdl(fen)
    if wdl is None:
        return None
    return prepare_tb_closure(position_key, wdl)


def server_tables_wdl(fen):
    """The WDL the server's own tables give for ``fen``, or None.

    None when the position is beyond ATOMICDB_TB_SERVER_MAX_MEN, carries
    castling rights or an en-passant square, or the probe fails.  The piece
    count is read from the FEN first, so a position the tables cannot cover
    never touches the disk.
    """
    server_max = tb_server_max_men()
    if not logic.tb_applicable(fen, server_max):
        return None
    return tb.probe_wdl(fen, max_pieces=server_max)


def _apply_prepared_tb(position_key, prepared):
    """Apply a server-validated TB result inside the caller's transaction."""
    if prepared is None or prepared.get('key') != position_key:
        return False
    with atomic():
        pos = Position.objects.select_for_update().get(key=position_key)
        if (pos.status != 'UNKNOWN' or pos.fen != prepared.get('fen')
                or not logic.tb_applicable(pos.fen)):
            return False
        wdl = prepared['wdl']
        dtz = prepared.get('dtz')
        stm_white = pos.fen.split()[1] == 'w'
        pos.status = logic.wdl_to_status(wdl, stm_white)
        pos.closure = 'TB'
        pos.clock_slack = (None if pos.status == 'DRAW'
                           else logic.slack_from_dtz(dtz))
        pos.save(update_fields=['status', 'closure', 'clock_slack',
                                'updated'])
        _emit_closure_events(pos, dtz=dtz, dtz_verified=False,
                             clock_slack=pos.clock_slack)
    cascade = {}
    backup_cascade([position_key], report=cascade)
    backup_backed_evals([position_key])
    # A TB landing closes a reply as an engine landing does, inside the same
    # queued transaction, so it meets the same race at the parent (see the
    # block above RECHECK_MAX_KEYS).  Its parents are read once committed.
    _recheck_once_committed(position_key, [position_key],
                            [position_key, *cascade.get('changed', ())])
    return True


def close_by_tb(position_key, wdl, user=None, dtz=None):
    """Cierra con WDL del lado al turno, dentro de una frontera verificable.

    Hasta ATOMICDB_TB_SERVER_MAX_MEN piezas el servidor repite siempre el
    probe con sus propias tablas (5 por defecto, 6 con las tablas de seis).
    Por encima, solo se aceptan de identidades explicitamente confiables.
    Todo rechazo queda registrado y nunca muta el arbol.
    """
    prepared = prepare_tb_closure(position_key, wdl, user=user, dtz=dtz)
    return _apply_prepared_tb(position_key, prepared)
