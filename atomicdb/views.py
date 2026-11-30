"""API de AtomicDB (worker) + paginas publicas del Explorer."""

import contextlib
import contextvars
import functools
import hashlib
import hmac
import json
import logging
import math
import secrets
import time
from datetime import timedelta
from urllib.parse import quote, urlsplit

from django.conf import settings
from django.contrib.auth import authenticate
from django.core import signing
from django.core.cache import cache
from django.db import DatabaseError, IntegrityError, OperationalError
from django.http import HttpResponse, HttpResponseNotAllowed, JsonResponse
from django.shortcuts import redirect, render
from django.utils import timezone
from django.views.decorators.csrf import csrf_exempt

import re

from django.db.models import (Case, Count, F, FloatField, IntegerField,
                              OuterRef, Q, Subquery, Value, When, Window)
from django.db.models.functions import Coalesce, RowNumber

from . import (community_names, contributors, depth, engine_policy, ingest,
               ingest_queue, lanes, live_request, logic, metrics,
               name_votes, notifications, opening_routes, openings,
               preferences, proof,
               revalidate, solve, solve_estimate)
from .database import atomic
from .metrics import worker_metrics
from .models import (AnalysisTask, ApiRequestLog, Campaign, CampaignVote,
                     DBEvent, Edge, IngestJob, OpeningNameSuggestion,
                     PendingClaim, Position, ProgressSnapshot, ProofCampaign,
                     ProofNode, RequestLog, SolveTask, WorkerPing)
from .models import ContributorPref, OPENING_NAME_MAX_CHARS
from . import idle_repair
from . import sweep
from . import proposed_campaigns
from . import san as move_names
from . import wdl as wdl_bars

# How long a lease lives without a heartbeat before the next ``api/lease``
# gives the task to somebody else.  A worker beats every 60 seconds and gives
# each beat 30 seconds to be answered (§ Client/atomicdb_worker
# ``_heartbeat_loop``).  Inside four minutes a lease therefore survives two
# beats lost outright, or one that times out; the try after that falls on the
# boundary.  That covers a short network drop or one slow answer, and a search
# whose machine went away is not left waiting for it.  It was 10 until
# 13-Oct-2026.  In the week before, 106 of 206,375 analyses needed a second
# lease and sat out that window before another machine could take them, and
# three heartbeats of 100,812 went unanswered.
#
# NOBODY COPIES THIS NUMBER.  The recycle in ``api_lease``, the leases the
# front page lists as running, the "no recent heartbeat" mark of the
# contributor page (§ contributors.present) and the explorer line that says a
# silent request "goes back in the queue" (§ live_request._narrate) all read
# it from here, so the sentence and the server cannot drift apart.
#
# TWO ORDERINGS HOLD IT IN PLACE, and ``LeaseWindowTests`` pins both with the
# value: it stays above ``RESTART_RECYCLE_MINUTES``, because a restarted
# worker takes its own dead lease back sooner than a stranger is given it,
# and above ``live_request.PROMISE_FRESH_SECONDS``, because a request is
# called quiet before it is called lost.
LEASE_MINUTES = 4
LEGACY_LEASE_MINUTES = 24 * 60
POST_DEPLOY_LEGACY_LEASE_MINUTES = 60
# Relevo tras reinicio: una peticion con la MISMA identidad de maquina, OTRA
# sesion y el heartbeat del titular mas viejo que esto recicla el lease en el
# acto en vez de esperar la ventana entera de caducidad. Los heartbeats van
# cada ~30-60s: tres minutos de silencio es un proceso muerto, no uno lento.
RESTART_RECYCLE_MINUTES = 3
LEGACY_DISPLAY_MINUTES = 60
# One task per lease is intentional. It makes the queue truthful and prevents
# a later task in a sequential batch expiring before the worker even starts it.
# Emergencia inline: el colchon lo mantiene el selector
# (ingest.top_up_analysis_pool); esto solo cubre el hueco entre ciclos.
TASK_REFILL_COUNT = 8
LEASE_TOKEN_BUILD = 2026072203
LEGACY_MAX_BUDGET = 128_000_000
# Un worker con --jobs K se presenta como K leaseholders, "base#0".."base#K-1",
# porque asi cada trabajo hereda TAL CUAL las reglas que el protocolo ya
# aplica por maquina: una asignacion viva, token de fencing, heartbeat y
# replay de una respuesta perdida.  No hace falta nada nuevo en el protocolo
# ni una columna nueva; el slot vive en la identidad.
#
# Este tope es lo unico que hay que anadir, y no es contra el contribuidor
# honesto: es contra el que se equivoca de cero en --jobs, o el que decide
# que la cola es suya.  32 deja sitio de sobra a una maquina grande de verdad
# y sigue impidiendo que una sola vacie la cola.
LEASES_PER_MACHINE = 32
# Cuantas tareas del peldano MAS ALTO puede tener ARRENDADAS a la vez una
# misma cuenta.  Es lo unico que el reparto justo no puede arreglar solo: un
# arriendo no se expropia, y una tarea de 10B ocupa su slot media hora
# (5,45M nodos/s medidos el 7-ago), setenta y ocho veces lo que ocupa una de
# 128M.  Con los nueve procesos que sostienen el pool, una cuenta que coja los
# nueve con tareas de 10B deja al siguiente que llegue esperando media hora
# aunque el orden sea impecable — es lo que se midio el 7-ago a las 10:21 UTC:
# soothdest con 9 de los 10 arriendos vivos, tres de ellos de 10B.
#
# NO ES UN NUMERO FIJO: es una FRACCION del pool vivo, con suelo de uno.  Fijo
# en 3 protege bien los nueve procesos de hoy y estrangularia una flota de
# noventa (una cuenta no podria comprar mas del 3% de la capacidad en trabajo
# profundo, que es justo el trabajo que vale); una fraccion sigue al pool sin
# que nadie tenga que acordarse de subirla.  Un tercio deja siempre dos
# tercios rotando cada veintitres segundos, que es lo que hace que el recien
# llegado entre en segundos.  Hoy: 10 procesos vivos // 3 = 3, que es
# exactamente el numero al ojo.
#
# El suelo de uno importa: sin el, un pool de dos procesos prohibiria el
# peldano mas alto a TODO el mundo.  Y el tope solo ordena, nunca deja hierro
# parado: si al respetarlo no queda nada que dar, ``api_lease`` repite el
# reparto sin el (§ ``choose_pending``, segunda pasada).
#
# THE THRESHOLD STAYS AT 10B although the request ladder now ends at 2B
# (§ ``ingest.SUBTREE_REQUEST_NODES``).  The cap exists for half-hour leases;
# following the ladder down would start capping 2B ones, which is a different
# policy.  Nothing queues a 10B search any more, so from here on the cap only
# orders the 10B requests that were already waiting, and the ones a withdrawal
# brings back as they were (§ ``ingest.restore_cancelled``).
DEEP_TASK_NODES = 10_000_000_000
DEEP_LEASES_POOL_SHARE = 3
DEEP_LEASES_FLOOR = 1
# Cuantos ids de la cola ya ordenada se bloquean de una vez.  Mismo tamano que
# el ``chunk_size`` con el que esto se recorria cuando era un solo cursor.
LEASE_SCAN_CHUNK = 64
# How many ordered ids the first page of step one reads (§
# ``_lease_order_pages``); the second reads eight times as many, and after
# that the whole queue is read.
LEASE_PAGE_ROWS = 4 * LEASE_SCAN_CHUNK
# How many waiting rows of each account the head of the queue reads (§
# ``_lease_head_pages``); the second try reads eight times as many, and after
# that the pages above take over.
LEASE_HEAD_ROWS = LEASE_SCAN_CHUNK
MAX_REPORTED_NPS = 1_000_000_000_000
# Techo de peticiones humanas esperando POR PERSONA (PENDING, source USER,
# sobre posiciones aun sin resolver).  Cinco mil salen de los numeros del
# 30-jul: la flota sirve ~1.100 tareas/hora y la cola humana viva ronda las
# 100, asi que son unas cuatro horas de trabajo y cincuenta veces el uso
# normal.  Quien usa la pagina no lo vera nunca; el dia que alguien la recorra
# con un script, el freno esta puesto.
#
# ERA GLOBAL, Y ESO ES LO QUE CAMBIA (decision del propietario, 15-ago: ni
# techo global ni techo en NODOS).  Sumando la cola de todo el mundo, una sola
# cuenta ocupada dejaba fuera a gente que no habia pedido nada — el mismo
# acaparamiento que los carriles existen para deshacer, puesto esta vez en la
# puerta de entrada.  Contado por peticionario, el freno sigue frenando al que
# se desboca y no le cuesta el turno a nadie mas: tu cola es tuya.
#
# Y SE CUENTA EN PETICIONES, NO EN NODOS, porque el presupuesto no lo elige
# una persona: lo elige la escalera de la posicion (§ ``ingest._request_rung``).
# Un tope en nodos castigaria a quien pincha en posiciones profundas que el
# propio sitio decidio que eran caras.  Una peticion si es lo que un humano
# hace, y contar lo que hace el humano es el unico tope sobre el que el humano
# puede razonar.
#
# La marea anonima comparte cubo (``requested_by`` vacio) y por tanto comparte
# UN cupo: es un solo miembro del comun, la misma decision que ya toman el
# reparto y el tope de arriendos profundos, y por el mismo motivo — lo que no
# se puede distinguir no se puede repartir.
#
# Solo se rechaza lo que pide una PERSONA: el selector y los brazos
# automaticos siguen encolando pase lo que pase.
# 10.000 desde el 5-nov-2026 (seaside_cliff lo alcanzaba una y otra vez; OK
# del propietario): el reparto justo por nodos ya hace que quien llena su cola
# espere el, asi que doblar el cupo no le quita turno a nadie con sesion.
REQUEST_QUEUE_MAX = 10_000
# UN recibo de negativa por cuenta y minuto, no uno por negativa
# (§ _queue_full_payload).  Una cuenta en el tope no deja de pedir: un cliente
# que reintenta sin pausa escribia una fila por intento, unas 110 por minuto
# de una sola cuenta el 2-nov.
LANE_CAP_RECEIPT_WINDOW = timedelta(minutes=1)
# A full per-account queue is the caller's own condition, not the server's:
# 429 Too Many Requests, with a Retry-After long enough for some of the
# account's waiting requests to be served.  It was a 503, which told scripts
# the server was down (§ _queue_full_payload).
QUEUE_FULL_STATUS = 429
QUEUE_FULL_RETRY_AFTER = 300
# How many moves one click of the move list's multi-select may request
# (§ api_request_moves).  The same ceiling as the other one-click batches,
# the unanalysed-moves button and the frontier expansion
# (§ ingest.UNEXPLORED_CLICK_CAP, ingest.FRONTIER_CLICK_CAP), and more than a
# position usually has moves.  What bounds a person's spending is still
# REQUEST_QUEUE_MAX above; this bounds what one click asks of the server.
MULTI_REQUEST_CAP = 64
MAX_SUBMIT_LINES_BYTES = 512 * 1024
MAX_SUBMIT_PV_PLIES = 512
# Breadcrumb reconstruction is public-request work. Keep the cycle-safe
# reverse search useful for recent rows that are not in a materialized map
# yet, but put hard ceilings on graph fan-out and memory.
# The tree reached 40-90 plies the day 372 community cores arrived, and a
# breadcrumb that cannot reach the root is worse than useless — it renders a
# headless tail.  96 plies is one Edge query per ply for ALL the rows on a
# page (the walk is batched), so the home costs at most ~96 queries behind a
# 15s cache.  Beyond this the answer is not a bigger ceiling but a lineage
# cached on the task at creation time; see the deep-line label below.
LINEAGE_SEARCH_MAX_PLIES = 96
LINEAGE_SEARCH_MAX_NODES = 1024
LINEAGE_SEARCH_MAX_FRONTIER = 64
LINEAGE_SEARCH_MAX_PARENTS_PER_CHILD = 16
LINEAGE_SEARCH_MAX_EDGE_ROWS = 4096
# ...and the walk above is what every explorer click paid, every time.  The
# night a batch job and a traffic record met on the same box, the VPS went to
# load 34 and a click on a deep position took ~300ms of window-function
# queries — recomputing a line to the root that had not changed since the
# previous click and almost never does.
#
# So it is cached, and age is the ONLY invalidation.  That is a choice, not a
# shortcut: A NEW EDGE CAN ONLY EVER MAKE A BREADCRUMB SHORTER, NEVER WRONG.
# The walk returns the minimum-ply line to the root; discovering a new
# transposition can only lower that minimum, so an older entry shows a line
# that is still legal, still reaches the same position, and is at worst
# longer than the best one known right now.  Nobody navigating a 96-ply line
# needs to see that improvement within the same minute.  Anything stronger —
# cross-process events, an invalidation protocol — is still infrastructure
# this does not need.
#
# WHAT CHANGED WITH THE SHARED CACHE.  The store is Redis now, so the five
# gunicorn workers no longer keep five independent copies — they keep one,
# which is the point, and it also means RESTARTING THE WEB NO LONGER CLEARS
# IT.  The emergency lever moved with the store: ``redis-cli -n 1 FLUSHDB``,
# or bumping the version below, which orphans every old entry at once.
#
# WHAT CHANGED WITH STALE-WHILE-REVALIDATE, AND IT IS THE INVARIANT TO READ
# CAREFULLY.  ``LINEAGE_CACHE_SECONDS`` IS NO LONGER THE TIMEOUT THAT REACHES
# THE BACKEND.  It is the FRESHNESS THRESHOLD over a much longer hard life
# (``LINEAGE_CACHE_TTL_SECONDS``, which is what Redis actually gets).
# Crossing the threshold does NOT remove the entry: it keeps being served,
# right away, and exactly ONE reader renews it in the background
# (§ revalidate).  The reason is measured: with the timeout reaching the
# backend, the entry evaporated and the next render paid the whole walk — 267
# events of 10-26s in seven hours, p50 15,1s, p90 27,3s, with gaps of 86-111s
# between them, which is precisely the rate at which this was expiring.  The
# slow queries inside those spikes were the walk's ``atomicdb_edge`` joins.
#
# THE PRICE, SAID PLAINLY.  A breadcrumb could already be 120s old; now it
# can be 120s PLUS however long the walk that renews it takes — sub-second
# when the box is quiet, up to ~26s in the worst measured case, which is
# exactly the case this fixes.  A few seconds on top of the two minutes that
# were already being given away, and what is given away is not correctness:
# by the argument above, an older line does not lie, it is at worst longer
# than the best one currently known.
LINEAGE_CACHE_SECONDS = 120
# Cuanto puede tener una entrada y seguir sirviendose mientras se renueva.
# Diez minutos es el tope de un fallo EN CADENA de refrescos, no la edad
# esperada: la esperada es la de arriba, porque el refresco sale disparado en
# el mismo instante en que se sirve lo viejo.  Pasado el tope se recalcula
# sincrono, que es preferible a afirmar un linaje de hace media hora.
LINEAGE_STALE_SECONDS = 600
# Vida DURA de la entrada en Redis, muy por encima del tope de edad, para que
# quien decida sea la guarda de arriba y no la expiracion del backend (mismo
# reparto que § metrics: PUBLIC_FRESH_SECONDS contra PUBLIC_TTL_SECONDS).
LINEAGE_CACHE_TTL_SECONDS = 3600
# El cerrojo del refresco dura mas que el peor paseo medido (27,3 s en p90) y
# mucho menos que el tope de edad: un worker que muera a mitad del refresco no
# puede dejar una entrada sin quien la renueve mas de un minuto.
LINEAGE_REFRESH_LOCK_SECONDS = 60
# Bump when the cached payload shape changes, so a deploy cannot read an old
# entry with new code.  ``0`` seconds above disables the cache outright.
# v2: las entradas van FECHADAS (``{'stored_at': ..., 'payload': ...}``), que
# es lo que permite preguntarles la edad en vez de solo si siguen ahi.
LINEAGE_CACHE_VERSION = 2
# Version PROPIA del rotulo de ruta (§ ``_route_label_cache_key``), que se
# mueve sola cuando cambia SU payload y sin arrastrar al linaje.
# v2: el payload lleva ademas el nombre de apertura de esa misma ruta.
ROUTE_LABEL_VERSION = 2
# Las claves de los hijos SIN arista de una posicion (§ ``_child_keys``).  Es
# lo unico cacheado de esta pagina que no puede quedarse obsoleto — el mapa
# (FEN del padre, jugada) -> clave del hijo no depende de nada que cambie — asi
# que el TTL no acota frescura, solo memoria, y puede ser mucho mas largo que
# el del linaje.  Una hora: una entrada son ~3 kB y las posiciones DISTINTAS
# que ve el explorador en una hora son millares, no millones, asi que el coste
# son unos pocos MB de un Redis que ya guarda entradas de linaje de 10 kB con
# dos minutos de vida.  ``0`` lo desactiva y cada render vuelve a preguntarle
# al movegen.
CHILD_KEY_CACHE_SECONDS = 3600
# How long a view of a node remembers that it already linked the node to the
# children that exist (§ ``_relink_on_view``).  Within the window a second
# view does not look again; past it, a child born since then gets its edge on
# the next view.  ``0`` looks on every view.
RELINK_ON_VIEW_SECONDS = 600
PLAY_ROUTE_MAX_PLIES = 64
PLAY_ROUTE_MAX_CHARS = PLAY_ROUTE_MAX_PLIES * 6
PLAY_UCI_RE = re.compile(r'^[a-h][1-8][a-h][1-8][qrbn]?$')
# What a link is told when its route is over the replay limit.  A route of
# perfectly legal moves that was only too long used to be answered "invalid
# UCI token", which sent the reader looking for a typo that was not there
# ("invalid UCI token somewhere (cant tell where) in completely valid URL",
# Eclipsia, 6-Oct: 76 plies).
PLAY_ROUTE_TOO_LONG = (
    f'move path is too long: a link carries at most {PLAY_ROUTE_MAX_PLIES} '
    'plies. Open the position without ?play= instead')
OPENING_ANCHOR_PARAM = 'opening'
# WHAT A JUMP REPORTS WHEN IT DOES NOT ARRIVE, and why the two jumps of this
# page report it the same way.  Both walks descend a chain the database
# asserts (the support spine of a backed value, the witness chain of a proof)
# and both can end somewhere that is not the end of that chain: the chain
# closes on itself, or it breaks before it runs out.  Landing silently in
# either case is what made a visitor read a working jump as a broken one
# ("BACKED is clickable although it doesn't always work correctly tbh",
# Wolfram), so the walk hands its outcome to the landing page and the landing
# page says it.  It travels as a query parameter because the one who knows is
# the walk and the one who has to say it is the destination; deducing it there
# would mean walking the chain again on every render, which is exactly what
# these walks do not do.
# The jump behind a borrowed number (see borrowed_source) goes sideways, not
# down a chain, and it does not always arrive either: when no other position's
# lines give the number, it lands on the position that holds it, and says so
# with the same label.
BACKED_REPETITION_PARAM = 'repetition'
JUMP_INCOMPLETE_PARAM = 'incomplete'
JUMP_REPETITION = 'repetition'
JUMP_INCOMPLETE = 'incomplete'
JUMP_OUTCOME_PARAM = {JUMP_REPETITION: BACKED_REPETITION_PARAM,
                      JUMP_INCOMPLETE: JUMP_INCOMPLETE_PARAM}
OPENING_ANCHOR_SALT = 'atomicdb.explorer.opening-anchor.v1'
OPENING_ANCHOR_MAX_CHARS = 1024
# board.js predates opening anchors and carries only one ``play`` value.
# A distinct, signed sentinel keeps drag/drop navigation working after the
# bounded replay route rolls over, without accepting any extra replay tokens.
OPENING_ANCHOR_PLAY_PREFIX = 'signed-opening.'
# Propuestas publicas de nombre de apertura (§ community_names). Mismo patron
# de rate-limit que RequestLog: contar filas propias por IP en una ventana.
SUGGESTION_NAME_MAX_CHARS = OPENING_NAME_MAX_CHARS
SUGGESTION_NAME_MIN_CHARS = 2
SUGGESTION_COMMENT_MAX_CHARS = 280
SUGGESTIONS_PER_IP_DAY = 10
SUGGESTION_MODERATION_PAGE = 100
# Letras (con acentos), cifras y la puntuacion que un nombre de apertura de
# verdad necesita. Nada de <>&"' ni control chars: el escapado de plantilla ya
# protege, pero un nombre no tiene por que contener markup para empezar.
SUGGESTION_NAME_RE = re.compile(r"^[0-9A-Za-zÀ-ÿ][0-9A-Za-zÀ-ÿ .,:'’\-()/]*$")

# ---- campanas de exploracion propuestas y votadas por la comunidad ----
#
# La identidad del votante es una cookie opaca, no la IP.  Las dos cosas que
# se protegen son distintas y una sola llave no vale para las dos: el tope de
# propuestas quiere "una persona no llena el buzon" (y una IP compartida son
# muchas personas), y el voto quiere "una persona un voto" (y una IP
# compartida seguiria siendo un voto).  La cookie separa a los visitantes de
# un mismo CGNAT sin fingir que identifica a nadie.
CAMPAIGN_VOTER_COOKIE = 'atomicdb_voter'
CAMPAIGN_VOTER_BYTES = 24            # token_urlsafe(24) -> 32 caracteres
CAMPAIGN_VOTER_COOKIE_SECONDS = 400 * 24 * 3600   # tope que aceptan los
CAMPAIGN_VOTER_RE = re.compile(r'^[A-Za-z0-9_-]{16,64}$')  # navegadores
CAMPAIGN_PROPOSALS_PER_VOTER_DAY = 3
CAMPAIGN_PROPOSER_MAX_CHARS = 64
# Titulo elegido por quien propone.  Es texto plano y se pinta escapado como
# todo lo demas; lo unico que se hace al recibirlo es colapsar espacios y
# recortarlo al ancho de la columna, que es tambien el ancho del titular.
CAMPAIGN_TITLE_MAX_CHARS = 64
# Cuanta linea entra en el rotulo de una campana. Un breadcrumb sin tope
# puede traer cien plies, y la tarjeta de portada es un titular.
CAMPAIGN_LINE_PLIES = 24
# Tope del etiquetado por BFS al activar. No es una estimacion del tamano de
# una campana: es lo que se acepta gastar de una vez dentro de un POST.
CAMPAIGN_TAG_MAX_NODES = 50_000
CAMPAIGN_TAG_BATCH = 500
HOME_ACTIVE_CAMPAIGNS = 2
HOME_PROPOSED_CAMPAIGNS = 6
# Open campaigns that are not the active one: proposed, or paused after
# losing the lead.  Both are listed and can be voted back in.
WAITING_CAMPAIGN_STATES = (Campaign.CState.PROPOSED, Campaign.CState.PAUSED)

logger = logging.getLogger(__name__)


class PlayRouteError(ValueError):
    """An explicit explorer route is malformed or illegal."""

    status_code = 400


class PlayRouteConflict(PlayRouteError):
    """A legal route does not identify the requested AtomicDB position."""

    status_code = 409


class PlayRouteLoop(PlayRouteError):
    """A route crosses a position it already went through: a repetition.

    Las repeticiones estan DESACTIVADAS en la navegacion (decision del
    propietario, 6-ago; invariante 6 de docs/value-semantics.md), asi que una
    ruta entrante que reentra no es un 400: todo hasta el cruce es una ruta
    perfectamente legal, y el saneo es TRUNCAR ahi.  La excepcion lleva lo
    necesario para aterrizar — la clave de la posicion anterior al cruce y
    los ucis hasta ella — y quien no la trate especialmente hereda el catch
    de ``PlayRouteError`` de siempre, que degrada a "sin ruta" y nunca a un
    bucle.
    """

    status_code = 302

    def __init__(self, message, end_key, ucis):
        super().__init__(message)
        self.end_key, self.ucis = end_key, ucis


def _auth(request):
    """Credenciales de worker: usuario correcto Y cuenta habilitada.

    Expulsar a alguien es ponerle ``Profile.enabled`` a False, y hasta ahora
    eso solo le cerraba OpenBench: sus workers seguian arrendando, latiendo y
    entregando analisis aqui como el primer dia.  El criterio es el mismo que
    el del protocolo de OpenBench (``authenticate(requireEnabled=True)``): sin
    perfil habilitado no hay usuario, y quien llame recibe el mismo 403 que
    quien se equivoca de contrasena.
    """
    return _auth_pair(request.POST.get('username', ''),
                      request.POST.get('password', ''))


def _auth_pair(username, password):
    """El criterio de ``_auth``, escrito una sola vez, para cualquier origen
    de credenciales: el POST de formulario de los workers y el cuerpo JSON
    que mandan los scripts de la comunidad (my-queue, 30-ago-2026)."""
    # Import local, como en ``_approver_gate``: mantiene a AtomicDB importable
    # sin arrastrar OpenBench.
    from OpenBench.models import Profile
    key = _auth_cache_key(username, password)
    user = _auth_cache_hit(key, username)
    if user is not None:
        return user
    user = authenticate(username=username, password=password)
    if user is None:
        return None
    if not Profile.objects.filter(user=user, enabled=True).exists():
        return None
    _auth_cache_store(key, user)
    return user


# Every worker call (lease, heartbeat, submit, request) carries the password,
# and ``authenticate`` runs the full PBKDF2 hash each time: on 18-nov-2026 at
# ~1400 requests a minute that was 83 % of the web workers' CPU and a load of
# 30 on 12 threads.  A success is remembered for a few minutes, keyed by a MAC
# of the pair (the password itself is never stored), and every hit is
# re-checked against the database in one cheap query: the account must still
# be active with an enabled profile, and the stored password hash must be the
# one that was verified.  So a password change or a disabled account takes
# effect on the very next request, not after the TTL.  Failures are never
# remembered: they always take the full path.
AUTH_CACHE_SECONDS = 300
AUTH_CACHE_PREFIX = 'atomicdb:auth:'


def _auth_cache_key(username, password):
    if not username or not password:
        return None
    mac = hmac.new(settings.SECRET_KEY.encode('utf-8'),
                   (username + '\0' + password).encode('utf-8'),
                   hashlib.sha256).hexdigest()
    return AUTH_CACHE_PREFIX + mac


def _password_fingerprint(user):
    # A digest of the stored hash, not the hash: the shared cache never holds
    # anything a password could be brute-forced from.
    return hashlib.sha256((user.password or '').encode('utf-8')).hexdigest()


def _auth_cache_hit(key, username):
    if key is None:
        return None
    from OpenBench.models import Profile
    try:
        entry = cache.get(key)
    except Exception:                   # noqa: BLE001 - a cache is optional
        return None
    if not entry:
        return None
    try:
        user_id, fingerprint = entry
    except (TypeError, ValueError):
        user_id, fingerprint = None, None
    profile = None
    if user_id is not None:
        profile = (Profile.objects.select_related('user')
                   .filter(user_id=user_id, enabled=True,
                           user__is_active=True)
                   .first())
    user = profile.user if profile is not None else None
    if (user is None or user.username != username
            or _password_fingerprint(user) != fingerprint):
        try:
            cache.delete(key)
        except Exception:               # noqa: BLE001
            pass
        return None
    return user


def _auth_cache_store(key, user):
    if key is None:
        return
    try:
        cache.set(key, (user.pk, _password_fingerprint(user)),
                  AUTH_CACHE_SECONDS)
    except Exception:                   # noqa: BLE001
        pass


# What a worker says about its own threads cannot be checked.  It is shown (the
# "cores" total, the contributor page), and the only work it decides is whether
# a slot is handed the idle fleet's repairs (§ idle_repair.fits_slot): a slot
# that misreports changes nothing else.  The engine cannot use more than this,
# so nothing above it is believable.
MAX_REPORTED_THREADS = 1024


def reported_threads(request):
    """The threads per engine a worker reports with this request, else 0.

    A ``--jobs`` slot reports its own engine's threads, not the machine's.
    """
    try:
        return min(MAX_REPORTED_THREADS,
                   max(0, int(request.POST.get('threads', 0) or 0)))
    except ValueError:
        return 0


MAX_WORKER_BUILD = 2_147_483_647  # the column is a 32-bit integer


def reported_worker_build(request):
    """The worker build the request announces, or 0 when it gives none.

    Anything unusable (missing, not a number, not positive, wider than the
    column) reads as 0, which the callers treat as "no build reported".
    """
    try:
        build = int(request.POST.get('worker_build', 0) or 0)
    except ValueError:
        return 0
    return build if 0 < build <= MAX_WORKER_BUILD else 0


class BadMaxBudget(ValueError):
    """A ``max_budget`` field that is present but is not a positive integer."""


def reported_max_budget(request):
    """The largest task, in nodes, this worker takes (``--max-budget``).

    None when the request carries no ``max_budget``, which is every worker
    before build 2026111704 and every newer one started without the flag: the
    lease then runs exactly as before.  A field that is present but is not a
    positive integer raises ``BadMaxBudget``, and the lease answers 400 rather
    than guess: read as "no cap", it would hand a 2B search to the slow
    machine the contributor meant to keep away from them.
    """
    raw = request.POST.get('max_budget', '')
    if raw == '':
        return None
    try:
        cap = int(raw)
    except (TypeError, ValueError):
        raise BadMaxBudget(raw) from None
    if cap <= 0:
        raise BadMaxBudget(raw)
    return cap


def _touch_worker(request, user):
    """Refresh capacity without changing, extending or reclaiming any lease."""
    machine = request.POST.get('machine', user.username)[:64]
    threads = reported_threads(request)
    try:
        hash_mb = max(0, int(request.POST.get('hash', 0) or 0))
    except ValueError:
        hash_mb = 0
    now = timezone.now()
    capacity = {
        'threads': threads,
        'hash_mb': hash_mb,
        'os': request.POST.get('os', '')[:64],
        'last_seen': now,
    }
    # The build rides on the same write.  Only a request that carries a
    # usable build changes it: the calls that omit it (or an old worker that
    # never sent one) keep the last value seen instead of wiping it.
    build = reported_worker_build(request)
    if build:
        capacity['worker_build'] = build
    ping, created = WorkerPing.objects.get_or_create(
        machine=machine, user=user.username, defaults=capacity)
    if not created:
        # Do not save the stale model instance: submit and heartbeat update
        # telemetry concurrently and a full save could roll those fields back.
        WorkerPing.objects.filter(pk=ping.pk).update(**capacity)
    return ping


# ---------------- API worker ----------------

def _live_moves(task):
    """Jugadas sin resolver de la posicion: el motor no debe gastar ni un
    nodo re-derivando defensas ya demostradas (go searchmoves). Vacio = sin
    restriccion (nada resuelto aun, o posicion sin expandir).

    QUE SIGNIFICA LO QUE VUELVE DE UN PASE ASI.  Un pase restringido no mide
    la posicion: mide LO MEJOR ENTRE LO QUE SIGUE SIN RESOLVER.  Si la jugada
    buena de verdad ya esta cerrada y fuera de la lista, el numero que devuelve
    el motor es PEOR que la posicion, y ese numero alimenta budget_for, el
    breadth-swap, witness-refuted y la incertidumbre.  Por eso el worker
    devuelve la restriccion que le dieron (§ ``ingest.ingest_analysis``,
    ``restricted``) y un pase restringido nunca puede EMPEORAR ``eval_cp`` para
    el que mueve: solo puede mejorarlo, que es lo unico que puede afirmar
    honestamente sobre la posicion entera.
    """
    pos = task.position
    if not pos.expanded:
        return []
    edges = list(Edge.objects.filter(parent=pos).select_related('child'))
    live = [e.move_uci for e in edges if e.child.status == 'UNKNOWN']
    if 0 < len(live) < len(edges):
        return live
    return []


def _account_queue_full(requested_by):
    """True si ESTA cuenta ya tiene su cupo de peticiones esperando.

    UNA sola definicion para las tres puertas que crean filas USER (el boton de
    una jugada, el de la linea entera y el masivo de jugadas sin mirar): eran
    tres copias del mismo ``count()`` y bastaba con anadir una cuarta puerta
    para que el tope dejase de existir sin que nadie lo notara.

    Cuenta lo que ESPERA y no lo que ya corre: lo arrendado tiene un motor
    encima y va a terminar, asi que sumarlo cobraria dos veces por el mismo
    trabajo.  Y solo sobre posiciones sin resolver, porque una PENDING sobre
    una posicion cerrada no la sirve nadie (§ ``live_request.SERVEABLE``): no
    es cola de nadie y no debe gastarle el cupo a nadie.
    """
    return (AnalysisTask.objects
            .filter(state='PENDING', source='USER',
                    position__status='UNKNOWN', requested_by=requested_by)
            .count() >= REQUEST_QUEUE_MAX)


def _queue_full_payload(requested_by):
    """La negativa, con el recibo de por que.  ``(cuerpo, codigo)``.

    El recibo, ``LANE_CAP_HIT``, es lo unico que convierte "me dijo que no"
    en algo que se puede mirar despues.  Llegar al tope es raro — hacen falta
    cinco mil peticiones esperando de una misma cuenta —, pero quien llega
    sigue pidiendo, asi que se escribe uno por cuenta y minuto
    (``LANE_CAP_RECEIPT_WINDOW``): lo que afirma, esta cuenta estaba en el
    tope a esta hora, ya lo dice el primero del minuto.

    Devuelve la pareja y no una respuesta porque el camino comun de las
    peticiones (``_queue_request``, que sirve al click y a la API oficial) habla
    en parejas: quien llama pone la envoltura.  Las puertas que si devuelven
    una respuesta usan ``_queue_full_response``, que es esta misma envuelta.
    """
    account = requested_by or '(anonymous)'
    since = timezone.now() - LANE_CAP_RECEIPT_WINDOW
    if not DBEvent.objects.filter(kind='LANE_CAP_HIT', ts__gte=since,
                                  payload__account=account).exists():
        DBEvent.objects.create(kind='LANE_CAP_HIT', payload={
            'account': account,
            'waiting': REQUEST_QUEUE_MAX,
        })
    return {'status': 'queue-full-account'}, QUEUE_FULL_STATUS


def _with_queue_full_retry(response):
    """``Retry-After`` on a whole-response queue-full refusal (429)."""
    if response.status_code == QUEUE_FULL_STATUS:
        response['Retry-After'] = str(QUEUE_FULL_RETRY_AFTER)
    return response


def _queue_full_response(requested_by):
    """La misma negativa para las puertas que devuelven ``JsonResponse``."""
    body, code = _queue_full_payload(requested_by)
    return _with_queue_full_retry(JsonResponse(body, status=code))


def machine_base(machine):
    """La maquina fisica detras de un slot: ``base#3`` -> ``base``.

    Un worker con --jobs se identifica por slot, y el tope de leases es por
    maquina, no por slot -- si no, --jobs 1000 lo sortearia trivialmente.
    """
    return (machine or '').split('#', 1)[0]


def _machine_at_lease_cap(machine):
    """True si la maquina fisica ya tiene todas sus asignaciones vivas.

    El prefijo se compara con el separador incluido: ``bob-pc-atomicdb`` y
    ``bob-pc-atomicdb2`` son maquinas distintas y un ``startswith`` a secas
    las mezclaria.  Se cuenta DESPUES de reciclar los leases caducados, en la
    misma transaccion, asi que un lease muerto no ocupa sitio.
    """
    base = machine_base(machine)
    if not base:
        return False
    held = (AnalysisTask.objects
            .filter(state='LEASED')
            .filter(Q(machine=base) | Q(machine__startswith=base + '#'))
            .count())
    return held >= LEASES_PER_MACHINE


def deep_lease_cap():
    """Cuantos arriendos del peldano mas alto puede tener una cuenta a la vez.

    Un tercio del pool VIVO, con suelo de uno.  "Vivo" se lee de donde ya lo
    lee la portada (``metrics.LIVE_SECONDS``): un slot que lleva tres minutos
    sin dar senales no esta sosteniendo la cola de nadie y no debe agrandar el
    cupo de nadie.
    """
    live = WorkerPing.objects.filter(
        last_seen__gte=timezone.now() - timedelta(
            seconds=metrics.LIVE_SECONDS)).count()
    return max(DEEP_LEASES_FLOOR, live // DEEP_LEASES_POOL_SHARE)


def _deep_capped_requesters():
    """Las cuentas que ya han llenado su cupo de arriendos profundos.

    Se cuenta DESPUES de reciclar los caducados, en la misma transaccion que
    ``_machine_at_lease_cap``: un arriendo muerto no ocupa cupo.  Solo la
    banda USER — AUTO y FILL no llegan al peldano de 10B (su escalera se para
    en 2B) y ademas ya van los ultimos por ``-source``.

    Los anonimos comparten ``requested_by`` vacio y por tanto CUBO: no se les
    puede distinguir, asi que la unica regla que se puede sostener es tratar
    la marea como una sola cuenta.  Es la misma decision que toma el reparto
    justo, y por el mismo motivo.
    """
    cap = deep_lease_cap()
    held = (AnalysisTask.objects
            .filter(state='LEASED', source=AnalysisTask.Source.USER,
                    budget_nodes__gte=DEEP_TASK_NODES)
            .values('requested_by').annotate(held=Count('id')))
    return frozenset(row['requested_by'] for row in held
                     if row['held'] >= cap)


def _lease_order(ordered, max_budget=None):
    """Step one of ``_locked_in_order``: the ids of ``ordered``, in order,
    without the tasks above ``max_budget``.  No locks are taken here."""
    if max_budget is None:
        return list(ordered.values_list('id', flat=True))
    return [task_id for task_id, budget
            in ordered.values_list('id', 'budget_nodes')
            if budget <= max_budget]


def _lease_order_pages(ordered, max_budget=None):
    """``_lease_order`` in pages: the first ``LEASE_PAGE_ROWS`` ids, then the
    next ``LEASE_PAGE_ROWS * 8``, then the whole list.  Each page is fetched
    only when everything before it has been handed out.

    WHY (25-Nov-2026).  With about 20k rows charged, step one pulled every
    ordered id into Python, plus a final sort of the whole queue of about a
    second, and ``choose_pending`` can run three times per lease; almost
    always the first chunk decides.  A page is the same statement with
    ``LIMIT``/``OFFSET``: the WHERE is the same, so the fair-share window
    still sums over every row and every row keeps its place, and PostgreSQL
    only keeps the top of the sort.  The pages are consecutive slices of the
    same total order (it ends in ``id``), so they hand out the ids in the
    order of the full list.

    THE LAST STEP IS THE FULL LIST, NOT ANOTHER OFFSET.  Each page is a new
    statement, and between two of them a row can complete or be leased and
    shift the rows behind it; an offset could then step over a row.  The full
    list, minus the ids already handed out, cannot.
    """
    seen = set()
    start = 0
    for size in (LEASE_PAGE_ROWS, LEASE_PAGE_ROWS * 8):
        if max_budget is None:
            page = list(ordered.values_list('id', flat=True)
                        [start:start + size])
            ids = page
        else:
            page = list(ordered.values_list('id', 'budget_nodes')
                        [start:start + size])
            ids = [task_id for task_id, _budget in page]
        seen.update(ids)
        yield ([task_id for task_id, budget in page if budget <= max_budget]
               if max_budget is not None else ids)
        if len(page) < size:
            return
        start += size
    yield [task_id for task_id in _lease_order(ordered, max_budget)
           if task_id not in seen]


def _lease_head_pages(ordered, max_budget=None, names=(), row_filter=None,
                      user_only=False):
    """The first ids of ``ordered``, in its order, read from the head of
    each account's queue instead of the whole queue.  A generator of id
    lists, like ``_lease_order_pages``; its return value says whether the
    lists covered every row of ``ordered`` (then nothing else needs reading).

    WHY (25-Nov-2026).  Even paged, ``ordered`` sums the fair-share window
    over every live row and joins every one to its position: about 17k rows
    on every lease, 2-5 s each under load, twenty at a time.  Only the head
    of each account's queue can be the next lease.

    WHY IT IS THE SAME ORDER.  The window sums each account's rows in the
    order leased first, then ``background``, ``queue_seq``, ``id``: a prefix
    sum.  The row set read here is, for each account, every leased row plus
    its first ``LEASE_HEAD_ROWS`` waiting rows in that order, which is a
    prefix of that order; the WHERE of ``ordered`` (closed positions, a
    worker's own filter) drops single rows and leaves a prefix a prefix.  So
    every row read gets the sums, and with them the keys, the whole queue
    would give it, and these rows come out in the order of the whole list.

    WHERE THE HEAD STOPS BEING ENOUGH.  The rows left out of an account
    (its tail) sort after its last row read: before ``lane_ahead`` the order
    has ``-source``, ``-own_first`` and ``-named_first``, and on an account
    with only plain rows those are one value for the whole account (§
    ``live_request.irregular_accounts``; the other accounts are read whole),
    while ``lane_ahead`` grows strictly down the account's queue.  So the
    list is exact up to and including the first "last row read" of any
    account that has a tail, and it is cut there.  Past that point the next
    try reads eight times as many rows, and then ``_lease_order_pages``
    reads the whole queue, minus what was already handed out.

    ``names`` are the accounts a backer match counts for (the worker's own
    and its listed ones); ``row_filter`` is the worker's own filter applied
    to ``ordered`` (the house accounts, a personal worker), so an account it
    leaves out entirely is not mistaken for one whose head is all closed;
    ``user_only`` says ``ordered`` holds no selector work, so a head that
    covers every account covers the whole list.
    """
    accounts = live_request.queued_accounts()
    irregular = live_request.irregular_accounts(names) & accounts
    regular = accounts - irregular
    for rows in (LEASE_HEAD_ROWS, LEASE_HEAD_ROWS * 8):
        heads = live_request.queue_heads(regular, rows)
        if row_filter is not None:
            # A plain row passes the worker's filter or not by its account
            # alone (the filter matches authors and backers, like the keys
            # above), so one row answers for the account.
            first = {head[0][2]: account
                     for account, head in heads.items() if head}
            admitted = {first[task_id] for task_id in AnalysisTask.objects
                        .filter(row_filter, id__in=list(first))
                        .values_list('id', flat=True)}
            heads = {account: head for account, head in heads.items()
                     if account in admitted}
        cut_accounts = {account for account, head in heads.items()
                        if len(head) > rows}
        if not cut_accounts and not user_only:
            # Every account fits: the queue is small and the pages below
            # read all of it, selector work included, cheaply.
            return False
        wanted = (Q(id__in=[task_id for head in heads.values()
                            for _background, _seq, task_id in head[:rows]])
                  | Q(state=AnalysisTask.TState.LEASED,
                      source=AnalysisTask.Source.USER))
        for account in irregular:
            wanted |= (Q(source=AnalysisTask.Source.USER)
                       & live_request._account_q(account))
        result = list(ordered.filter(wanted).values_list(
            'id', 'budget_nodes', 'lane_account', 'requested_by'))
        last = {}
        for index, (_id, _budget, lane, author) in enumerate(result):
            if (lane or author) in cut_accounts:
                last[lane or author] = index
        cut = len(result)
        for account in cut_accounts:
            index = last.get(account)
            # No row of it read (its whole head on closed positions), or a
            # last row with no budget (the next one could tie with it):
            # nothing here is certain.
            if index is None or result[index][1] <= 0:
                cut = 0
                break
            cut = min(cut, index + 1)
        yield [task_id for task_id, budget, _lane, _author in result[:cut]
               if max_budget is None or budget <= max_budget]
        if not cut_accounts:
            return True
    return False


def _locked_in_order(ordered, max_budget=None, heads=None):
    """Recorre ``ordered`` devolviendo las filas YA bloqueadas, en ese orden.

    El paso uno (``ordered``) calcula el sitio de cada tarea con una funcion
    de ventana y NO lleva candados, porque PostgreSQL no admite las dos cosas
    a la vez.  El paso dos los pone, por lotes de ``LEASE_SCAN_CHUNK`` ids y
    con el mismo ``skip_locked`` de siempre: lo que otro worker tenga cogido
    se cae del lote y se sigue por lo siguiente.

    Se barre la cola ENTERA, por lotes, y no un prefijo: la razon es la de
    siempre — un worker sin tablas no debe quedarse sin tarea porque las
    primeras de la cola sean todas de tablas.  En la practica el primer lote
    resuelve casi siempre en la primera fila; los demas son el camino raro.

    EL CANDADO ES SOLO DE LA TAREA (``of=('self',)``).  Sin ``of``, el
    ``FOR UPDATE SKIP LOCKED`` cubria todas las tablas del JOIN y saltaba la
    tarea mientras la ingesta tuviera cogida su POSICION, que en lo alto de
    una linea viva es casi siempre: el 28-oct una peticion de 128M espero
    1.912 s siendo la siguiente mientras se servian 60 tareas de detras.  La
    posicion aqui solo se lee (estado, visitas, FEN) y basta la foto de la
    sentencia; bloquearla ademas hacia esperar a la ingesta por todo el lote.

    ``max_budget`` (the worker's ``--max-budget``) drops the larger tasks
    from the id list of step one, before anything is locked.  Not in SQL:
    the fair-share window has to see every row (a WHERE runs before the
    window and would change the sums this worker orders by), and a skip in
    the loop below would lock every larger task on the way, hiding it from
    the other workers until this transaction ends.  Read here, those tasks
    are never locked and stay in the queue, in their place, for everyone
    else.  Step one costs the same query with one more column.  None keeps
    the historic column list.

    The ids come in pages (§ ``_lease_order_pages``): the rest of the queue
    is only read when nothing in the first pages could be taken.  With
    ``heads`` (a ``_lease_head_pages`` bound to ``ordered``) the first pages
    come from the head of each account's queue, and the whole-queue pages
    only follow, minus the ids already handed out, when those did not cover
    the whole list.
    """
    handed = set()

    def pages():
        complete = False
        if heads is not None:
            complete = yield from heads(max_budget)
        if not complete:
            for order in _lease_order_pages(ordered, max_budget):
                yield [task_id for task_id in order
                       if task_id not in handed]

    for order in pages():
        handed.update(order)
        for start in range(0, len(order), LEASE_SCAN_CHUNK):
            chunk = order[start:start + LEASE_SCAN_CHUNK]
            rows = {task.id: task for task in AnalysisTask.objects
                    .select_for_update(skip_locked=True, of=('self',))
                    .select_related('position')
                    .filter(id__in=chunk, state='PENDING')}
            for task_id in chunk:
                task = rows.get(task_id)
                # The budget is read again under the lock: a pending task
                # can be raised to a larger budget between the two steps.
                if task is not None and (max_budget is None
                                         or task.budget_nodes <= max_budget):
                    yield task


def _requeue_leases(leases):
    """Put leased analysis tasks back in the queue.  Returns how many.

    The one way a lease ends without a result.  The recycler of ``api_lease``
    hands it the leases that went silent past ``LEASE_MINUTES``, and
    ``api_release`` the ones a stopping worker gives back, so a task handed
    back early leaves exactly as one that timed out: PENDING, no machine, no
    heartbeat, token and session cleared.  ``leased_at`` stays, and it is what
    ``_absorb_requeued`` finds the row by.  ``attempts`` stays as well: it was
    counted when the lease was handed out, and a task that has had a lease
    never goes to a tokenless build again (§ ``choose_pending``).
    """
    return leases.filter(state='LEASED').update(
        state='PENDING', machine='', lease_heartbeat_at=None,
        lease_token='', lease_session='')


def _absorb_requeued():
    """Absorb the requeued tasks whose position closed while they were leased.

    A closure absorbs a position's PENDING tasks and skips its LEASED ones,
    so a lease that goes back after its position closed would sit in the
    queue for ever: ``choose_pending`` skips closed positions.  It is absorbed
    instead (§ ``ingest.absorb_tasks``): COMPLETED, no nodes, no machine.
    Never CANCELLED: that is a requester's own withdrawal, which
    ``ingest.restore_cancelled`` and a later request bring back to the queue.
    The rows are found by ``leased_at``: a PENDING row that carries one has
    had a lease.
    """
    ingest.absorb_tasks(AnalysisTask.objects.filter(
        state='PENDING', machine='', lease_heartbeat_at__isnull=True,
        leased_at__isnull=False).exclude(position__status='UNKNOWN'))


# P7 (comunidad, 3-0, 28-ago-2026): cuentas de LA CASA.  Su hierro come de
# la marea de fondo (AUTO/FILL) y de sus propias peticiones; un click de
# visitante nunca cae en su plato.  La flota comunitaria sigue sirviendolo
# todo — esto retira al worker de codex de la banda USER ajena, que era lo
# votado tras la queja de Eclipsia (25-ago).
HOUSE_ACCOUNTS = frozenset({'codex_local_worker'})


@csrf_exempt
def api_lease(request):
    user = _auth(request)
    if user is None:
        return JsonResponse({'error': 'bad credentials'}, status=403)
    # Read before anything is touched, so a bad value changes nothing.
    try:
        max_budget = reported_max_budget(request)
    except BadMaxBudget:
        return JsonResponse(
            {'error': 'max_budget must be a positive whole number of nodes'},
            status=400)
    ping = _touch_worker(request, user)
    machine = ping.machine
    slot_threads = reported_threads(request)

    try:
        worker_build = int(request.POST.get('worker_build', 0) or 0)
    except ValueError:
        worker_build = 0
    supports_lease_token = worker_build >= LEASE_TOKEN_BUILD
    lease_session = request.POST.get('lease_session', '')[:64]
    active_task_id = None

    with atomic():
        # recuperar leases caducados
        now = timezone.now()
        stale = now - timedelta(minutes=LEASE_MINUTES)
        legacy_stale = now - timedelta(minutes=LEGACY_LEASE_MINUTES)
        post_legacy_stale = now - timedelta(
            minutes=POST_DEPLOY_LEGACY_LEASE_MINUTES)
        _requeue_leases(AnalysisTask.objects.filter(
            lease_token__gt='', leased_at__lt=stale,
        ).filter(
            Q(lease_heartbeat_at__isnull=True)
            | Q(lease_heartbeat_at__lt=stale)))
        # A pre-deploy worker cannot heartbeat or fence a deep result. Give
        # already-running tokenless work a one-time long drain window; new
        # legacy assignments below are limited to short first attempts.
        _requeue_leases(AnalysisTask.objects.filter(
            lease_token='', lease_heartbeat_at__isnull=False,
            lease_heartbeat_at__lt=post_legacy_stale))
        _requeue_leases(AnalysisTask.objects.filter(
            lease_token='', lease_heartbeat_at__isnull=True,
            leased_at__lt=legacy_stale))
        # Un arriendo muerto sobre una posicion que SE CERRO mientras corria
        # no vuelve a la cola: el cierre absorbe las PENDING pero salta las
        # LEASED a proposito (§ ingest.absorb_tasks), y devolverla a PENDING
        # dejaba un zombi que nadie sirve nunca (choose_pending salta lo
        # cerrado) — las peticiones "colgadas para siempre" de un perfil,
        # 7-sep.  La consulta es del tamano de lo reciclado (unas filas).
        _absorb_requeued()

        # A second process using the same machine identity must not steal a
        # healthy assignment. The per-assignment token below fences old
        # processes once a genuinely stale lease is recycled.
        # Candado solo de la tarea (§ ``_locked_in_order``): sin ``of`` este
        # SELECT esperaba a cualquier ingesta que tuviera cogida su posicion.
        active_same_machine = (AnalysisTask.objects
            .select_for_update(of=('self',))
            .select_related('position')
            .filter(state='LEASED', machine=machine)
            .filter(Q(lease_token='', lease_heartbeat_at__isnull=True,
                      leased_at__gte=legacy_stale)
                    | Q(lease_token='',
                        lease_heartbeat_at__gte=post_legacy_stale)
                    | Q(lease_token__gt='', lease_heartbeat_at__gte=stale)
                    | Q(lease_token__gt='', lease_heartbeat_at__isnull=True,
                        leased_at__gte=stale))
            .order_by('leased_at', 'id').first())
        # "Serve others first" (§ ``ContributorPref.serve_others_first``):
        # la cuenta renuncia al own-first de abajo.  Una lectura por lease.
        # Three ways since 3-Nov: own first, queue order, others first.
        serve_order = preferences.serve_order(user.username)
        # ...and with "Others first", the accounts to serve before anyone.
        serve_first = preferences.serve_for(user.username)
        # ...and, since 8-Nov, what THIS worker was told to do instead
        # (§ ``WorkerServing``, cz_eclipsia).  A worker without a row, on an
        # account without a campaign, reads ('', None) and leases exactly as
        # before: none of the branches below is taken.
        #
        # ``server`` drops the account's affinity: its own requests and its
        # listed accounts' wait their turn like anybody's (queue order with
        # no list).  ``personal`` takes only the account's own requests and
        # its listed accounts', under every serve order, and is idle without
        # them: the contributor kept that machine for its own work, so it is
        # never handed somebody else's.  A campaign is then the one thing
        # it takes besides them.
        worker_mode, worker_campaign = preferences.worker_serving(
            user.username, machine)
        personal_for = []
        if worker_mode == 'server':
            serve_order, serve_first = 'queue', []
        elif worker_mode == 'personal':
            personal_for = preferences.serve_for_names(user.username)

        def requester_q(names):
            # "anonymous" names the requests made without an account, which
            # carry no name at all (seaside_cliff, 6-Nov-2026); no account
            # is called that (checked 6-Nov-2026).
            #
            # Since 8-Nov a listed account's requests include the ones it
            # only BACKED (Torom): what that account's own worker would
            # take as its own, a worker that serves it takes as its too.
            # The requests made without an account have nobody backing them.
            listed = Q(pk__in=[])
            for name in names:
                listed |= (Q(requested_by='')
                           if name.lower() == 'anonymous'
                           else Q(requested_by__iexact=name))
            return listed | _backed_q(_account_names(
                [name for name in names if name.lower() != 'anonymous']))

        # "Mine" is the account's own requests AND the ones it backed (Torom,
        # 8-Nov-2026): joining a request is asking for it, so this worker
        # treats it as the account's own under every setting — Mine first,
        # Mine only, and behind the rest with Others first.  Only the
        # preference of this worker changes: the owner stays the one charged
        # (``requested_by`` in the fair share) and every other worker sees
        # the queue as before.  Built once per lease, outside
        # ``choose_pending``, which can run up to three times.
        own_q = Q(requested_by=user.username) | _backed_q([user.username])
        favoured = requester_q(serve_first) if serve_first else Q()
        personal_q = (requester_q(personal_for)
                      if worker_mode == 'personal' else Q(pk__in=[]))
        # Every name a backer match counts for in the three Qs above: a row
        # one of them backed can sort apart from its account's other rows
        # (§ ``live_request.irregular_accounts``).
        backed_names = [user.username] + _account_names(
            [name for name in list(serve_first) + list(personal_for)
             if name.lower() != 'anonymous'])

        def choose_pending(honour_deep_cap=True, sweep_only=False):
            # Scan the ordered queue, rather than an arbitrary prefix: a
            # non-TB worker must not receive a TB task merely because several
            # TB positions happen to be ahead of the first compatible task.
            first = None
            supports_tb = request.POST.get('tb') == '1'
            capped = (_deep_capped_requesters() if honour_deep_cap
                      else frozenset())
            # Dentro de la banda USER la prioridad de POSICION no manda.
            # Un click es un click: ordenar a los humanos por la prioridad de
            # la POSICION hacia que una linea profunda y perdedora (prioridad
            # muy negativa) esperase detras de cada click fresco de cualquier
            # otro — Wolfram espero una hora mientras la cola volaba.  La
            # prioridad de posicion sigue mandando en AUTO y FILL, que es
            # donde significa algo (el selector la calcula para eso).
            human_rank = Case(
                When(source=AnalysisTask.Source.USER, then=Value(0.0)),
                default=F('position__priority'),
                output_field=FloatField())
            # Afinidad worker-peticionario: dentro de la banda USER, las
            # peticiones de la MISMA cuenta que corre este worker van
            # primero (quien pone hierro cobra el suyo antes); entre ellas
            # y entre las ajenas, el reparto justo de mas abajo.  AUTO/FILL ni
            # se enteran: own vale 0 en toda la banda.
            #
            # Con ``serve_others`` el signo se invierte: lo propio va DETRAS
            # de toda peticion ajena de la banda USER ("skip your own requests
            # while anyone else's are waiting", lo prometido a seaside_cliff
            # el 3-nov).  Solo reordena: sin ajenas, lo propio sale igual, y
            # sigue por delante de AUTO/FILL, que miran -source antes.
            # The listed accounts (§ preferences.serve_for): first of all
            # with Others first; with Mine first they share this account's
            # own band, so the fair share interleaves them with its own
            # requests instead of making them wait behind all of them
            # (seaside_cliff, 5-Nov-2026).  Queue order has no band to share.
            listed_band = {'others': 2, 'own': 1}.get(serve_order)
            own_first = Case(
                *([When(favoured, source=AnalysisTask.Source.USER,
                        then=Value(listed_band))]
                  if serve_first and listed_band else []),
                When(own_q, source=AnalysisTask.Source.USER,
                     then=Value({'own': 1, 'queue': 0,
                                 'others': -1}[serve_order])),
                default=Value(0), output_field=IntegerField())
            # Peticiones CON NOMBRE por delante de la marea anonima.  Un
            # "Analyse all" sin login encola decenas de tareas de cobertura;
            # un humano identificado que pide UNA posicion no debe esperar
            # detras de dos mil de esas (Lesha, 31-jul: sus requests en el
            # puesto ~1400 del FIFO, horas de cola).  Dentro de cada estrato
            # reparte el escalon de mas abajo; AUTO/FILL ni se enteran.
            #
            # ...Y una espera larga vale por un nombre.  El estrato ordenaba
            # el trafico del dia, pero sin caducidad no ordena: mata de hambre.
            # 30-jul, 318 peticiones USER PENDING con 269 de mas de 24h y 126
            # de mas de 72h mientras la cola servia sin parar — mientras entre
            # UNA nombrada al dia, lo anonimo no llega jamas al frente.
            # Pasado ``STARVED_AFTER`` la fila entra en el estrato nombrado, y
            # ahi vuelve a competir de tu a tu con lo nombrado fresco.  La
            # regla es la MISMA que cuentan las dos cifras de "cuanta cola
            # tengo delante", y por eso se lee de un solo sitio.
            named_first = live_request.named_first_rank(band_only=True)
            # ...y por ultimo el REPARTO JUSTO, que sustituye al FIFO puro por
            # id: los nodos que ese mismo peticionario ya tiene por delante en
            # su propia cola (§ ``live_request.fair_share``).  El ``id`` se
            # queda de desempate estable, que es lo que hace que dentro de una
            # sola cuenta el orden siga siendo el de llegada.
            #
            # LOS TRES ESCALONES DE ARRIBA NO SE TOCAN, y la prioridad de
            # posicion tampoco pierde nada: fuera de la banda USER la clave
            # del reparto vale cero en todas las filas, asi que dentro de
            # AUTO y de FILL sigue mandando ``-queue_rank`` y este escalon no
            # tiene ni voz.  Donde reparte es donde se pidio que repartiese.
            #
            # DOS PASOS, Y NO POR GUSTO.  PostgreSQL rechaza ``FOR UPDATE``
            # junto a una funcion de ventana ("FOR UPDATE is not allowed with
            # window functions"), asi que el orden se calcula en una lectura
            # sin candados y los candados se ponen despues, por lotes, sobre
            # ids ya ordenados.  La alternativa sin ventana — una subconsulta
            # correlacionada que sume el prefijo por fila — cabe en una sola
            # sentencia pero es O(n^2) sobre las pendientes: medido en
            # PostgreSQL 16 con las 2.825 filas de la racha del 6-ago, 2.549 ms
            # contra los 22,6 ms de hoy.  Asi son 28,9 ms.
            #
            # La carrera que abren los dos pasos se cierra sola: el lote se
            # vuelve a filtrar por ``state='PENDING'`` YA bajo candado, asi que
            # una fila que otro worker arrendo entre medias no se puede
            # arrendar dos veces — se cae del lote y se sigue por la siguiente,
            # exactamente igual que cuando ``skip_locked`` se la saltaba.
            # Entran tambien las ARRENDADAS, y hacen falta: son la mitad de lo
            # que un peticionario tiene en el sistema, y sin ellas la suma se
            # vacia en cuanto su primera tarea sale a un worker — la racha
            # recuperaria los nueve slots de inmediato.  No se pueden quitar
            # con un WHERE porque una ventana no ve lo que el WHERE ya tiro;
            # se caen solas al bloquear el lote, que solo mira PENDING.
            ordered = (AnalysisTask.objects.filter(live_request.CHARGED)
                # Una PENDING sobre una posicion CERRADA no la sirve nadie: se
                # descartaba mas abajo, fila a fila, y ahora se descarta en
                # SQL.  Ademas de barrer menos, es lo que hace que las sumas
                # del reparto sean LAS MISMAS que cuenta el estimador.
                .filter(live_request.SERVEABLE)
                .annotate(queue_rank=human_rank, own_first=own_first,
                          named_first=named_first))
            # The worker's own row filter, kept for the head of the queue
            # (§ ``_lease_head_pages``), which has to know it.
            row_filter = None
            # P7: la casa no toca peticiones USER ajenas (v. HOUSE_ACCOUNTS).
            if user.username in HOUSE_ACCOUNTS:
                row_filter = ~(Q(source=AnalysisTask.Source.USER)
                               & ~Q(requested_by=user.username))
                ordered = ordered.filter(row_filter)
            # The worker's own setting (§ ``worker_mode`` above).  A band key
            # goes in front of ``-source`` only when a campaign is followed:
            # its tasks are selector work, AUTO or FILL, and have to beat
            # the other selector work without passing any request.
            #
            # The personal filter keeps EVERY row of each requester it keeps,
            # leased ones included, so the fair-share sums of those requesters
            # are the ones every other worker sees.  A backed request is the
            # exception: its owner's other rows stay out, so here it sums only
            # what this worker could take.  That orders it among this
            # worker's own candidates and nowhere else; no other worker reads
            # this query.
            in_campaign = (Q(position__campaign_id=worker_campaign)
                           if worker_campaign else None)
            first_band = Q(source=AnalysisTask.Source.USER)
            if worker_mode == 'personal':
                first_band &= own_q | personal_q
                personal_filter = (first_band | in_campaign
                                   if in_campaign is not None else first_band)
                row_filter = (personal_filter if row_filter is None
                              else row_filter & personal_filter)
                ordered = ordered.filter(personal_filter)
            band_keys = ()
            if in_campaign is not None:
                ordered = ordered.annotate(serve_band=Case(
                    When(first_band, then=Value(2)),
                    When(in_campaign, then=Value(1)),
                    default=Value(0), output_field=IntegerField()))
                band_keys = ('-serve_band',)
            # Los dos escalones del medio se leen de ``live_request`` — son
            # LOS MISMOS objetos que usa el estimador, no una copia parecida.
            #
            # ``-queue_rank`` baja aqui, detras del reparto, y el orden que
            # sale es EL MISMO: dentro de la banda USER vale 0.0 en todas las
            # filas, asi que da igual donde este; fuera de ella ``named_first``
            # y ``fair_ahead`` valen 0 en todas, asi que sigue siendo el unico
            # (``served_rank`` tambien: vale 0 fuera de USER.)
            # que decide.  Ponerlo al final es lo que permite compartir los de
            # en medio literalmente.
            heads = None
            if sweep_only:
                # The +16 sweep's share of the fleet (see atomicdb.sweep):
                # its own tasks, oldest first, through the same checks below.
                ordered = sweep.waiting_tasks()
            else:
                ordered = (live_request.fair_share(ordered)
                           .order_by(*band_keys, '-source', '-own_first',
                                     *live_request.SERVICE_KEYS,
                                     '-queue_rank', 'id'))
                # The head of each account's queue first (§
                # ``_lease_head_pages``).  Not with a campaign: its band key
                # comes before everything and is read from the position.
                if in_campaign is None:
                    heads = functools.partial(
                        _lease_head_pages, ordered, names=backed_names,
                        row_filter=row_filter,
                        user_only=worker_mode == 'personal')
            for candidate in _locked_in_order(ordered, max_budget, heads):
                # A queued follow-up is an intent for the next visit, not a
                # parallel analysis. It becomes runnable only after the prior
                # generation commits, and never runs if that visit solved the
                # position outright.
                if (candidate.position.status != 'UNKNOWN'
                        or candidate.generation > candidate.position.visits):
                    continue
                # A tokenless first attempt remains compatible with a worker
                # that was already deployed before this protocol. Once an
                # attempt has been recycled, only a token-capable build may
                # take it: otherwise the deceased process could submit against
                # a new tokenless lease with the same machine identity.
                if (not supports_lease_token
                        and (candidate.attempts > 0
                             or candidate.budget_nodes > LEGACY_MAX_BUDGET)):
                    continue
                # El cupo de arriendos profundos.  No rechaza la peticion —
                # se acepto al pedirla y sigue en la cola — sino que la deja
                # pasar de turno mientras su autor tenga ocupado el pool con
                # otras tantas.  Se salta la fila y se SIGUE barriendo, que es
                # lo que convierte el tope en un reordenamiento y no en un
                # slot parado.
                if (candidate.budget_nodes >= DEEP_TASK_NODES
                        and candidate.source == AnalysisTask.Source.USER
                        and candidate.requested_by in capped):
                    continue
                # The idle fleet's repairs go to narrow engines only: a wide
                # one would buy the same shallow search again.  Skipped like
                # the rows above, so the scan goes on to the next task and the
                # slot is never left idle by it (§ idle_repair.fits_slot).
                if not idle_repair.fits_slot(candidate, slot_threads):
                    continue
                # A position the server's own tables cover is never served:
                # its exact result is on the server's disk, and the ingest
                # process closes it from there (§ ingest_queue.
                # close_queued_by_tables).  Only a probe that answers skips
                # the row, so a position the tables fail on is served as
                # before instead of waiting for a closure that never comes.
                if ingest.server_tables_wdl(candidate.position.fen) is not None:
                    continue
                if first is None:
                    first = candidate
                if supports_tb or not logic.tb_applicable(candidate.position.fen):
                    return candidate
            # Preserve the historic fallback when every queued task is TB.
            return first

        batch = []
        replayed = False
        if active_same_machine is not None:
            if (supports_lease_token and lease_session
                    and secrets.compare_digest(
                        active_same_machine.lease_session, lease_session)):
                # The first HTTP response may have been lost after commit.
                # Replay the exact task/token without changing the attempt.
                batch = [active_same_machine]
                replayed = True
            else:
                # REINICIO frente a ROBO.  Una sesion DISTINTA con el
                # heartbeat del titular ya frio no es un segundo proceso
                # robando trabajo vivo: es el relevo del muerto pidiendo
                # trabajo con su misma identidad.  Sin esto, el worker
                # relanzado se queda "sin tareas" hasta agotar la ventana
                # entera de caducidad (incidente t24, 29-jul: ~15 min de
                # maquina parada con 755 tareas en cola).  Un heartbeat
                # fresco sigue bloqueando: esa proteccion es la correcta.
                beat = (active_same_machine.lease_heartbeat_at
                        or active_same_machine.leased_at)
                dead = now - timedelta(minutes=RESTART_RECYCLE_MINUTES)
                if beat is not None and beat < dead:
                    AnalysisTask.objects.filter(
                        id=active_same_machine.id, state='LEASED',
                    ).update(state='PENDING', machine='',
                             lease_heartbeat_at=None, lease_token='',
                             lease_session='')
                    # El relevo no espera al proximo poll: con el zombi
                    # reciclado, ESTA misma request baja a elegir tarea.
                    active_same_machine = None
                else:
                    active_task_id = active_same_machine.id
        if (active_same_machine is None and not replayed
                and active_task_id is None):
            if _machine_at_lease_cap(machine):
                # La maquina fisica ya tiene LEASES_PER_MACHINE asignaciones
                # vivas repartidas entre sus slots.  No es un error del worker
                # honesto -- con --jobs sensato nunca se llega -- asi que se
                # le responde como a una cola vacia y reintenta, en vez de
                # fallar.
                pass
            else:
                chosen = None
                # The +16 sweep's fixed share of the leases, ahead of the
                # requests (owner and community, 11-Nov-2026).  A personal
                # worker never takes it: it serves its own account only.
                if worker_mode != 'personal' and sweep.take_share():
                    chosen = choose_pending(sweep_only=True)
                    if chosen is None:
                        sweep.note_waiting(False)
                if chosen is None:
                    chosen = choose_pending()
                # A personal worker with nothing to take does not refill the
                # selector's pool: it would not take those tasks either, and
                # every idle poll of it would add another handful.
                # Nor does a worker capped below what the server picks
                # (§ ``ingest.SERVER_PICKED_MIN_NODES``), for the same reason.
                if (chosen is None and worker_mode != 'personal'
                        and (max_budget is None
                             or max_budget >= ingest.SERVER_PICKED_MIN_NODES)):
                    ingest.next_tasks(TASK_REFILL_COUNT)
                    chosen = choose_pending()
                if chosen is None:
                    # NADA que dar respetando el cupo de arriendos profundos.
                    # Un slot parado es peor que un adelantamiento: el tope
                    # existe para repartir el pool cuando hay con quien
                    # repartirlo, no para dejar hierro donado sin trabajo
                    # mientras hay cola.  Sin esta pasada, una cuenta con
                    # veinte tareas de 10B y el resto de la cola vacia
                    # apagaria seis de los nueve procesos.
                    chosen = choose_pending(honour_deep_cap=False)
                if chosen is not None:
                    batch = [chosen]
        if not replayed:
            assigned_at = timezone.now()
            for t in batch:
                t.state, t.machine, t.leased_at = 'LEASED', machine, assigned_at
                t.lease_heartbeat_at = assigned_at
                t.lease_token = (secrets.token_urlsafe(32)
                                 if supports_lease_token else '')
                t.lease_session = (lease_session
                                   if supports_lease_token else '')
                t.attempts += 1
                t.save(update_fields=['state', 'machine', 'leased_at',
                                      'lease_heartbeat_at', 'lease_token',
                                      'lease_session', 'attempts'])

    # With one task per lease, the server can expose the exact current task
    # immediately even to the previous worker build, before its first heartbeat.
    if batch:
        WorkerPing.objects.filter(pk=ping.pk).update(
            current_task_id=batch[0].id,
            last_nps=0,
            nps_updated=None,
            last_seen=timezone.now(),
        )
    elif active_task_id is not None:
        WorkerPing.objects.filter(pk=ping.pk).update(
            current_task_id=active_task_id,
            last_seen=timezone.now(),
        )
    else:
        WorkerPing.objects.filter(pk=ping.pk).update(
            current_task_id=None,
            last_nps=0,
            nps_updated=None,
            last_seen=timezone.now(),
        )

    lines = _lease_lines(batch)
    return JsonResponse({'tasks': [
        {'id': t.id, 'fen': t.position.fen, 'budget_nodes': t.budget_nodes,
         'multipv': t.multipv, 'searchmoves': _live_moves(t),
         'lease_token': t.lease_token,
         # For the worker's console only, and additive: a worker that does
         # not know these keys never reads them (§ ``_lease_lines``).
         'source': t.source, 'requested_by': t.requested_by,
         'line': lines.get(t.id, '')}
        for t in batch]})


def _lease_lines(batch):
    """``{task id: SAN line from the root}`` for the tasks just leased.

    The worker prints it when the search starts, so its owner can see which
    position is being analysed (cz_eclipsia, 9-Nov-2026).  It is the line the
    workers page shows for the same task: the declared route when it still
    holds, otherwise the canonical lineage.

    A lease never waits for it.  The labels come from the caches the home
    page and the workers page fill; a label that is not cached yet is walked
    in the background and left out here, and the worker then prints the FEN.
    Nor can it fail a lease: the tasks are already committed to this worker,
    and a broken label must not turn that into an error response.
    """
    if not batch:
        return {}
    try:
        routes = _route_labels_many(
            [(t.route, t.position_id) for t in batch if t.route], wait=False)
        plain = [t.position_id for t in batch
                 if (t.route, t.position_id) not in routes]
        labels = _line_labels_many(plain, wait=False) if plain else {}
        lines = {}
        for t in batch:
            routed = routes.get((t.route, t.position_id))
            if routed is not None:
                lines[t.id] = routed[1]
            elif t.position_id in labels:
                lines[t.id] = labels[t.position_id][1]
        return lines
    except Exception:                   # noqa: BLE001
        logger.exception('atomicdb: no lease line for tasks %s',
                         [t.id for t in batch])
        return {}


@csrf_exempt
def api_heartbeat(request):
    """Publish live work and keep only that authenticated assignment alive."""
    if request.method != 'POST':
        return JsonResponse({'error': 'POST required'}, status=405)
    user = _auth(request)
    if user is None:
        return JsonResponse({'error': 'bad credentials'}, status=403)
    ping = _touch_worker(request, user)
    try:
        heartbeat_nps = max(0, min(int(request.POST.get('nps', 0) or 0),
                                   MAX_REPORTED_NPS))
    except ValueError:
        return JsonResponse({'error': 'invalid nps'}, status=400)
    raw_task_id = request.POST.get('task_id', '')
    current_task_id = None
    if raw_task_id:
        try:
            candidate = int(raw_task_id)
        except ValueError:
            return JsonResponse({'error': 'invalid task_id'}, status=400)
        keepalive_at = timezone.now()
        lease_token = request.POST.get('lease_token', '')
        renewed = (AnalysisTask.objects
            .filter(id=candidate, state='LEASED', machine=ping.machine)
            .filter(Q(lease_token='') | Q(lease_token=lease_token))
            .update(lease_heartbeat_at=keepalive_at))
        if renewed == 1:
            current_task_id = candidate
        else:
            return JsonResponse({'error': 'stale-lease'}, status=409)
    updates = {'current_task_id': current_task_id,
               'last_seen': timezone.now(),
               'last_nps': heartbeat_nps if current_task_id else 0,
               'nps_updated': timezone.now() if current_task_id else None}
    WorkerPing.objects.filter(pk=ping.pk).update(**updates)
    return JsonResponse({'ok': True, 'machine': ping.machine,
                         'current_task_id': current_task_id})


@csrf_exempt
def api_submit(request):
    submit_started = time.monotonic()
    user = _auth(request)
    if user is None:
        return JsonResponse({'error': 'bad credentials'}, status=403)
    try:
        task_id = int(request.POST['task_id'])
        raw_lines = request.POST['lines']
        if len(raw_lines.encode('utf-8')) > MAX_SUBMIT_LINES_BYTES:
            raise ValueError('lines payload is too large')
        lines = json.loads(raw_lines)
        if not isinstance(lines, list) or len(lines) > 32:
            raise ValueError('lines must be a list with at most 32 entries')
        for line in lines:
            if not isinstance(line, dict):
                raise ValueError('each line must be an object')
            move = line.get('move')
            if not isinstance(move, str) or not move or len(move) > 16:
                raise ValueError('invalid root move')
            for score_name in ('eval_cp', 'mate'):
                score = line.get(score_name)
                if score is not None and (not isinstance(score, int)
                                          or isinstance(score, bool)):
                    raise ValueError(f'invalid {score_name}')
            pv = line.get('pv')
            if pv is not None and (not isinstance(pv, list)
                                   or len(pv) > MAX_SUBMIT_PV_PLIES
                                   or any(not isinstance(item, str)
                                          or len(item) > 16 for item in pv)):
                raise ValueError('invalid or excessively long PV')
            raw = line.get('raw')
            if raw is not None and (not isinstance(raw, str)
                                    or len(raw) > 65_536):
                raise ValueError('raw line is too large')
    except Exception as e:
        return JsonResponse({'error': f'malformed: {e}'}, status=400)

    try:
        elapsed = float(request.POST.get('elapsed', 0) or 0)
        if not math.isfinite(elapsed):
            raise ValueError
        elapsed = min(max(elapsed, 0.0), 86_400.0)
    except (TypeError, ValueError):
        elapsed = 0.0
    try:
        searched = max(0, int(request.POST.get('nodes', 0) or 0))
    except ValueError:
        searched = 0
    tb_wdl = request.POST.get('tb_wdl')
    try:
        parsed_wdl = None if tb_wdl in (None, '') else int(tb_wdl)
    except ValueError:
        return JsonResponse({'error': 'malformed: invalid tb_wdl'}, status=400)
    # DTZ opcional y ADITIVO: sin el, el cierre TB vale solo con el reloj a
    # cero (clock_slack 0), que es lo que ya ocurria.  Un valor ilegible se
    # ignora en vez de rechazar el submit entero: es contexto de reloj, no el
    # hecho exacto, y el hecho exacto ya viene verificado aparte.
    tb_dtz = request.POST.get('tb_dtz')
    try:
        parsed_dtz = None if tb_dtz in (None, '') else int(tb_dtz)
    except (TypeError, ValueError):
        parsed_dtz = None
    if parsed_dtz is not None and abs(parsed_dtz) > 1024:
        parsed_dtz = None

    machine = request.POST.get('machine', '')
    engine_sha = _sha_field(request.POST.get('engine_sha', ''))
    net_sha = _sha_field(request.POST.get('net_sha', ''))
    provided_lease_token = request.POST.get('lease_token', '')
    try:
        snapshot = AnalysisTask.objects.select_related('position').get(id=task_id)
    except AnalysisTask.DoesNotExist:
        return JsonResponse({'error': 'malformed: unknown task'}, status=400)
    if snapshot.state not in ('LEASED', 'COMPLETED'):
        return JsonResponse({'error': 'not-leased'}, status=400)
    if not machine or machine != snapshot.machine:
        return JsonResponse({'error': 'not-your-lease'}, status=409)
    if (snapshot.lease_token
            and not secrets.compare_digest(snapshot.lease_token,
                                           provided_lease_token)):
        return JsonResponse({'error': 'stale-lease'}, status=409)
    if snapshot.state == 'COMPLETED':
        return JsonResponse({'ok': True, 'dup': True})

    # Reference engine only (§ engine_policy), and only once the policy file
    # turns the gate on; without it nothing changes.  This sits AFTER the
    # lease checks so nobody can push someone else's lease back to the queue
    # by sending an arbitrary sha.  The task goes back to the queue now rather
    # than when its lease times out, and the worker prints the body of a 4xx,
    # so whoever runs it reads the reason in their console.
    if engine_policy.rejects(engine_sha, tablebase=parsed_wdl is not None):
        with atomic():
            released = AnalysisTask.objects.filter(
                id=task_id, state='LEASED', machine=machine,
                attempts=snapshot.attempts, leased_at=snapshot.leased_at,
                lease_token=snapshot.lease_token,
            ).update(state='PENDING', machine='', lease_heartbeat_at=None,
                     lease_token='', lease_session='')
            if released:
                WorkerPing.objects.filter(
                    machine=machine, user=user.username,
                ).update(current_task_id=None)
                # The position may have closed during the search; then the
                # returned row buys nothing and is absorbed here, as the
                # api_lease recycler does, instead of lingering as a zombie.
                ingest.absorb_tasks(AnalysisTask.objects.filter(
                    id=task_id, state='PENDING',
                ).exclude(position__status='UNKNOWN'))
        logger.warning(
            'AtomicDB submit refused task=%s machine=%s user=%s engine=%s',
            task_id, machine, user.username, engine_sha[:12] or '-')
        return JsonResponse({'error': 'engine-not-accepted',
                             'detail': engine_policy.REJECTION_DETAIL},
                            status=403)

    # A partir de aqui el submit solo RECLAMA y ENCOLA: la parte cara (probar
    # mates, expandir, aristas, cascadas, retropropagacion) la hace despues
    # process_ingest_queue.  Reclamacion y encolado son un unico commit, asi
    # que un lease no puede caducar con el payload esperando en la cola.
    transaction_started = time.monotonic()
    with atomic():
        claimed = AnalysisTask.objects.filter(
            id=task_id, state='LEASED', machine=machine,
            attempts=snapshot.attempts, leased_at=snapshot.leased_at,
            lease_token=snapshot.lease_token,
        ).update(state='COMPLETED')
        if claimed != 1:
            current = AnalysisTask.objects.get(id=task_id)
            if current.state == 'COMPLETED':
                return JsonResponse({'ok': True, 'dup': True})
            if current.state != 'LEASED':
                return JsonResponse({'error': 'not-leased'}, status=400)
            if (current.machine == machine
                    and (current.attempts != snapshot.attempts
                         or current.leased_at != snapshot.leased_at
                         or current.lease_token != snapshot.lease_token)):
                return JsonResponse({'error': 'stale-lease'}, status=409)
            return JsonResponse({'error': 'not-your-lease'}, status=409)

        # Candado solo de la tarea (§ ``_locked_in_order``): la posicion no
        # se escribe en esta transaccion.
        task = (AnalysisTask.objects.select_for_update(of=('self',))
                .select_related('position').get(id=task_id))
        searched = min(searched, 2 * task.budget_nodes)
        job, _created = ingest_queue.enqueue(task, {
            'lines': lines,
            'nodes': searched,
            'elapsed': elapsed,
            'machine': machine,
            'username': user.username,
            'tb_wdl': parsed_wdl,
            'tb_dtz': parsed_dtz,
            # Estas lineas hablan de la posicion ENTERA o solo de lo que
            # quedaba sin resolver (§ ``_live_moves``).  El worker devuelve la
            # restriccion con la que busco; uno anterior a este build no la
            # manda, y entonces se toma el pase como completo, que es
            # exactamente lo que se hacia antes.
            'restricted': bool((request.POST.get('searchmoves') or '').split()),
        })
        task.state, task.machine = 'COMPLETED', machine
        task.completed = timezone.now()
        task.nodes_searched = searched
        task.elapsed_seconds = elapsed
        # La cuenta AUTENTICADA que entrega, que no es lo mismo que el dueno
        # del nombre de maquina: ese nombre lo elige el worker y dos cuentas
        # pueden anunciar el mismo (paso el 16-ago, soothdest y NitroColoraze
        # sobre "NitroColoraze-zen4", y la portada atribuyo los nodos al que
        # no los busco).  Con la cuenta estampada aqui, la atribucion de la
        # portada deja de adivinar duenos (§ contributors._account_totals).
        task.delivered_by = user.username
        # Procedencia opcional: un worker anterior a este build no la manda y
        # las columnas se quedan vacias, que es exactamente lo que ya pasaba.
        task.engine_sha = engine_sha
        task.net_sha = net_sha
        task.save(update_fields=[
            'state', 'machine', 'completed', 'delivered_by', 'nodes_searched',
            'elapsed_seconds', 'engine_sha', 'net_sha'])
        ping_updates = {
            'tasks_done': F('tasks_done') + 1,
            'last_seen': timezone.now(),
            # A DELIVERY, not a hello.  This is the only point in the protocol
            # where the server knows an analysis actually landed, so it is the
            # only honest place to stamp the evidence a contributor lane is
            # earned with (§ lanes, § migration 0041).  It sits beside the
            # ``tasks_done`` bump because they answer the same question, one
            # cumulatively and one with a date.
            'last_result_at': timezone.now(),
        }
        if searched > 0 and elapsed > 0:
            ping_updates.update({
                'last_nps': min(round(searched / elapsed),
                                MAX_REPORTED_NPS),
                'nps_updated': timezone.now(),
            })
        ping_updates['current_task_id'] = None
        WorkerPing.objects.filter(machine=machine, user=user.username).update(
            **ping_updates)
    transaction_seconds = time.monotonic() - transaction_started

    summary = {'queued': True, 'ingest_job': job.pk}
    apply_seconds = 0.0
    if ingest_queue.synchronous_ingest_enabled():
        # Interruptor de despliegue: mismo codigo de aplicacion, aqui mismo.
        apply_started = time.monotonic()
        applied, error = ingest_queue.process_job(job)
        apply_seconds = time.monotonic() - apply_started
        summary = applied if error is None else {'ingest_job': job.pk,
                                                 'ingest_error': error}
    total_seconds = time.monotonic() - submit_started
    logger.info(
        'AtomicDB submit task=%s machine=%s kind=%s lines=%s job=%s '
        'transaction_seconds=%.3f apply_seconds=%.3f total_seconds=%.3f',
        task_id, machine, 'tb' if parsed_wdl is not None else 'engine',
        len(lines), job.pk, transaction_seconds, apply_seconds, total_seconds)
    summary = dict(summary or {})
    summary['submit_timing_seconds'] = {
        'transaction': round(transaction_seconds, 3),
        'apply': round(apply_seconds, 3),
        'total': round(total_seconds, 3),
    }
    return JsonResponse({'ok': True, 'summary': summary})


def _sha_field(raw):
    """Un sha256 hex en minusculas, o cadena vacia. Nunca levanta.

    Es telemetria opcional que llega de un cliente no confiable: se sanea a
    lo que la columna admite y punto.  No cierra nada, no autoriza nada; solo
    hace ATRIBUIBLE un sesgo de evals a un binario concreto.
    """
    raw = str(raw or '').strip().lower()
    if len(raw) != 64 or any(ch not in '0123456789abcdef' for ch in raw):
        return ''
    return raw


# ---------------- handing leases back ----------------
#
# A worker that is stopped (Ctrl+C, SIGTERM, its window closed) used to leave
# its tasks LEASED until the recycler noticed the silence: LEASE_MINUTES for
# an analysis, SOLVE_LEASE_MINUTES for a proof.  ``api_release`` lets it hand
# them back on the way out, so the next ``api_lease`` gives them to somebody
# else at once.  It is additive: a worker that predates it never calls it, and
# its leases keep expiring exactly as before.

# What one call may name: every analysis lease a machine can hold at once
# (LEASES_PER_MACHINE, shared by its --jobs slots) plus its solver's.
RELEASE_MAX_LEASES = LEASES_PER_MACHINE + 1


def _release_entries(raw, machine):
    """The leases an ``api/release`` names, as (kind, id, token, machine).

    ``leases`` is a JSON list of objects with ``task_id``, ``lease_token``,
    ``machine`` (the caller's when absent) and ``kind``, ``analysis`` (the
    default) or ``solve``.  A malformed list raises ValueError and the whole
    call is refused: nothing is released by half.
    """
    try:
        entries = json.loads(raw or '[]')
    except ValueError:
        raise ValueError('leases is not JSON') from None
    if not isinstance(entries, list):
        raise ValueError('leases must be a list')
    if len(entries) > RELEASE_MAX_LEASES:
        raise ValueError(f'at most {RELEASE_MAX_LEASES} leases per call')
    parsed = []
    for entry in entries:
        if not isinstance(entry, dict):
            raise ValueError('each lease must be an object')
        kind = entry.get('kind', 'analysis')
        task_id = entry.get('task_id')
        token = entry.get('lease_token', '')
        owner = entry.get('machine', machine)
        if kind not in ('analysis', 'solve'):
            raise ValueError('kind must be analysis or solve')
        if (not isinstance(task_id, int) or isinstance(task_id, bool)
                or not 0 < task_id < 2 ** 63):
            raise ValueError('invalid task_id')
        if not isinstance(token, str) or not isinstance(owner, str):
            raise ValueError('lease_token and machine must be strings')
        parsed.append((kind, task_id, token, owner[:64]))
    return parsed


@csrf_exempt
def api_release(request):
    """Requeue the leases a stopping worker hands back.  Says how many.

    It checks what ``api_heartbeat`` and ``api_submit`` check: an enabled
    account, and for each lease the machine it was handed to and its token.
    A lease goes back only while it is still LEASED to that machine under
    that token, so a stale token, another machine's lease, a task already
    COMPLETED or CANCELLED and a repeated call are all no-ops.  Every machine
    named must be the caller's or one of its ``--jobs`` slots
    (§ ``machine_base``).  A tokenless lease, which only a build older than
    ``LEASE_TOKEN_BUILD`` holds, is never released here: the worker chooses
    its machine name, so only the token proves that the caller holds the
    lease.

    The rows go back through the recyclers' own helpers (``_requeue_leases``
    and ``_absorb_requeued``, ``ingest.requeue_solve_leases``), so a lease
    handed back leaves exactly as one that expired: same fields, the same
    absorption when its position closed meanwhile, and ``attempts`` counted
    once, when the lease was handed out.
    """
    if request.method != 'POST':
        return JsonResponse({'error': 'POST required'}, status=405)
    user = _auth(request)
    if user is None:
        return JsonResponse({'error': 'bad credentials'}, status=403)
    machine = request.POST.get('machine', user.username)[:64]
    try:
        named = _release_entries(request.POST.get('leases', ''), machine)
    except ValueError as exc:
        return JsonResponse({'error': f'malformed: {exc}'}, status=400)
    own = machine_base(machine)
    entries = sorted(entry for entry in named
                     if entry[2] and own and machine_base(entry[3]) == own)
    released = []
    solve_released = 0
    with atomic():
        for kind, task_id, token, owner in entries:
            if kind == 'solve':
                solve_released += ingest.requeue_solve_leases(
                    SolveTask.objects.filter(
                        id=task_id, machine=owner, lease_token=token))
            elif _requeue_leases(AnalysisTask.objects.filter(
                    id=task_id, machine=owner, lease_token=token)):
                released.append((task_id, owner))
        if released:
            _absorb_requeued()
            # Off the live view now, as after a submit, rather than once the
            # machine's last heartbeat is old enough.
            for task_id, owner in released:
                WorkerPing.objects.filter(
                    machine=owner, user=user.username,
                    current_task_id=task_id,
                ).update(current_task_id=None, last_nps=0, nps_updated=None)
    logger.info(
        'AtomicDB release machine=%s user=%s named=%s analysis=%s solve=%s',
        machine, user.username, len(named), len(released), solve_released)
    return JsonResponse({'ok': True,
                         'released': len(released) + solve_released})


# ---------------- API SOLVE (aditiva) ----------------
#
# Un worker anterior a este protocolo no llama a ninguno de estos endpoints y
# no cambia nada para el.  El patron de arriendo es EL MISMO que el de
# AnalysisTask — token de fencing por asignacion, heartbeat separado, sesion
# replayable — porque ya esta probado contra los modos de fallo reales
# (respuesta perdida tras el commit, proceso zombi con la misma identidad de
# maquina) y dos patrones distintos serian dos superficies de fallo.

# La ventana la define ``ingest`` desde que el barrido de arriendos muertos
# dejo de vivir aqui dentro (§ ``ingest.recycle_stale_solve_leases``): un
# arriendo caduca porque pasa el tiempo, no porque llegue una peticion.  Se
# reexporta con el mismo nombre para no tocar ninguna de sus referencias.
SOLVE_LEASE_MINUTES = ingest.SOLVE_LEASE_MINUTES
MAX_SOLVE_CERTIFICATE_BYTES = solve.MAX_COMPRESSED_BYTES


@csrf_exempt
def api_solve_acquire(request):
    """Arrienda UNA tarea de prueba. Sin tareas, responde con la lista vacia."""
    user = _auth(request)
    if user is None:
        return JsonResponse({'error': 'bad credentials'}, status=403)
    # The same cap as an analysis lease (§ ``reported_max_budget``): a proof
    # budget is a node count too, so a capped solver takes the proofs that
    # fit and leaves the rest for the others.
    try:
        max_budget = reported_max_budget(request)
    except BadMaxBudget:
        return JsonResponse(
            {'error': 'max_budget must be a positive whole number of nodes'},
            status=400)
    ping = _touch_worker(request, user)
    machine = ping.machine
    lease_session = request.POST.get('lease_session', '')[:64]

    with atomic():
        now = timezone.now()
        stale = now - timedelta(minutes=SOLVE_LEASE_MINUTES)
        # El mismo barrido de siempre, ahora en ``ingest`` porque el ciclo
        # periodico tambien tiene que poder hacerlo sin pasar por aqui.
        ingest.recycle_stale_solve_leases(now=now)

        # Candados solo de la tarea, aqui y al arrendar, por lo mismo que en
        # las de analisis (§ ``_locked_in_order``).
        active = (SolveTask.objects.select_for_update(of=('self',))
                  .select_related('position')
                  .filter(state='LEASED', machine=machine,
                          lease_heartbeat_at__gte=stale)
                  .order_by('leased_at', 'id').first())
        if active is not None:
            if lease_session and secrets.compare_digest(
                    active.lease_session, lease_session):
                # The first response may have been lost after the commit.
                # Replay the same assignment without burning an attempt.
                return JsonResponse({'tasks': [_solve_payload(active)]})
            # REINICIO frente a ROBO, el mismo relevo que ya tiene api_lease
            # (incidente t24).  Una sesion distinta con el latido del titular
            # ya frio no es un segundo proceso robandole trabajo vivo: es su
            # relevo pidiendo con su misma identidad de maquina.  Sin esto un
            # solver relanzado se queda mirando los 20 minutos enteros de
            # SOLVE_LEASE_MINUTES con la cola llena.
            beat = active.lease_heartbeat_at or active.leased_at
            dead = now - timedelta(minutes=RESTART_RECYCLE_MINUTES)
            if beat is None or beat >= dead:
                return JsonResponse({'tasks': []})
            SolveTask.objects.filter(id=active.id, state='LEASED').update(
                state='PENDING', machine='', lease_heartbeat_at=None,
                lease_token='', lease_session='')
            # El relevo no espera al proximo poll: con el zombi reciclado,
            # ESTA misma peticion baja a elegir tarea.

        # Orden: primero todo lo que NO es deuda (peticiones, piloto), y
        # dentro de cada grupo el presupuesto mayor primero.  La deuda de
        # certificacion es importante pero nunca urgente: si se sirviera por
        # tamano de presupuesto se colaria delante por ser barata.
        pending = SolveTask.objects.filter(state='PENDING')
        if max_budget is not None:
            pending = pending.filter(budget_nodes__lte=max_budget)
        task = (pending
                .select_for_update(skip_locked=True, of=('self',))
                .select_related('position')
                .annotate(is_debt=Case(
                    When(arm=ingest.DEBT_ARM, then=Value(1)),
                    default=Value(0), output_field=IntegerField()))
                .order_by('is_debt', '-budget_nodes', 'id').first())
        if task is None:
            return JsonResponse({'tasks': []})
        assigned_at = timezone.now()
        task.state, task.machine, task.leased_at = 'LEASED', machine, assigned_at
        task.lease_heartbeat_at = assigned_at
        task.lease_token = secrets.token_urlsafe(32)
        task.lease_session = lease_session
        task.attempts += 1
        task.save(update_fields=['state', 'machine', 'leased_at',
                                 'lease_heartbeat_at', 'lease_token',
                                 'lease_session', 'attempts'])
    return JsonResponse({'tasks': [_solve_payload(task)]})


def _solve_payload(task):
    return {
        'id': task.id,
        'fen': task.position.fen,
        'goal': task.goal,
        'stage': task.budget_stage,
        'budget_nodes': task.budget_nodes,
        'ruleset': logic.RULESET_ID,
        'lease_token': task.lease_token,
    }


@csrf_exempt
def api_solve_heartbeat(request):
    if request.method != 'POST':
        return JsonResponse({'error': 'POST required'}, status=405)
    user = _auth(request)
    if user is None:
        return JsonResponse({'error': 'bad credentials'}, status=403)
    ping = _touch_worker(request, user)
    try:
        task_id = int(request.POST.get('task_id', ''))
    except (TypeError, ValueError):
        return JsonResponse({'error': 'invalid task_id'}, status=400)
    renewed = (SolveTask.objects
               .filter(id=task_id, state='LEASED', machine=ping.machine,
                       lease_token=request.POST.get('lease_token', ''))
               .update(lease_heartbeat_at=timezone.now()))
    if renewed != 1:
        return JsonResponse({'error': 'stale-lease'}, status=409)
    return JsonResponse({'ok': True, 'current_task_id': task_id})


@csrf_exempt
def api_solve_submit(request):
    """Recibe un resultado SOLVE. El certificado se VERIFICA aqui, entero."""
    user = _auth(request)
    if user is None:
        return JsonResponse({'error': 'bad credentials'}, status=403)
    try:
        task_id = int(request.POST['task_id'])
    except (KeyError, TypeError, ValueError):
        return JsonResponse({'error': 'malformed: task_id'}, status=400)
    outcome = request.POST.get('outcome', '')
    if outcome not in ('PROVED', 'DISPROVED', 'UNKNOWN'):
        return JsonResponse({'error': 'malformed: outcome'}, status=400)
    machine = request.POST.get('machine', '')
    provided_token = request.POST.get('lease_token', '')

    try:
        task = SolveTask.objects.select_related('position').get(id=task_id)
    except SolveTask.DoesNotExist:
        return JsonResponse({'error': 'malformed: unknown task'}, status=400)
    if task.state == 'COMPLETED':
        return JsonResponse({'ok': True, 'dup': True})
    if task.state != 'LEASED':
        return JsonResponse({'error': 'not-leased'}, status=400)
    if not machine or machine != task.machine:
        return JsonResponse({'error': 'not-your-lease'}, status=409)
    if task.lease_token and not secrets.compare_digest(task.lease_token,
                                                       provided_token):
        return JsonResponse({'error': 'stale-lease'}, status=409)

    certificate = request.FILES.get('certificate')
    blob = certificate.read(MAX_SOLVE_CERTIFICATE_BYTES + 1) \
        if certificate is not None else b''
    if len(blob) > MAX_SOLVE_CERTIFICATE_BYTES:
        return JsonResponse({'error': 'certificate too large'}, status=413)

    def as_int(name):
        try:
            return int(request.POST.get(name, ''))
        except (TypeError, ValueError):
            return None

    # Telemetria de fortaleza: ADVISORY, saneada, y jamas capaz de cambiar un
    # veredicto (doc 18 §5: el clasificador solo afecta al scheduling).
    telemetry = {}
    for name in ('tt_hit', 'quiet_scc', 'reset_rate', 'stagnation',
                 'score'):
        raw = request.POST.get(f'fortress_{name}')
        if raw in (None, ''):
            continue
        try:
            telemetry[name] = max(0.0, min(1e9, float(raw)))
        except (TypeError, ValueError):
            continue

    trusted = set(getattr(settings, 'ATOMICDB_TB_TRUSTED', ()))
    trusted_submitter = bool(getattr(user, 'is_staff', False)
                             or user.username in trusted)

    summary = ingest.apply_solve_result(
        task, outcome=outcome, certificate_blob=blob or None,
        advisory_pn=as_int('pn'), advisory_dn=as_int('dn'),
        searched_nodes=as_int('nodes') or 0,
        elapsed_seconds=request.POST.get('elapsed', ''),
        telemetry=telemetry or None, trusted_submitter=trusted_submitter,
        solver_build=_sha_field(request.POST.get('solver_build', ''))
        or request.POST.get('solver_build', '')[:64])
    return JsonResponse({'ok': True, 'summary': summary})


# Sin limite de peticiones masivas (orden 28-jul: "lo volveremos a poner si
# se complica; ahora la queue va muy rapida").  El evento BULK_REQUEST se
# sigue registrando por IP: es la auditoria que permitiria reintroducir un
# limite informado el dia que haga falta.


def api_request_unexplored(request, key):
    """Pide TODAS las jugadas sin mirar de una posicion, de una vez.

    El completado automatico de cobertura solo actua cuando el nodo esta a
    punto de cerrarse.  Esto es la version humana: alguien mira una posicion,
    ve doce filas que dicen "unexplored" y decide que merecen atencion.

    SIN ``csrf_exempt``, a diferencia del protocolo de workers: esto no lo
    llama un worker sin navegador, lo llama el explorador — que tiene el token
    en la pagina y lo manda en ``X-CSRFToken``.  Exento, una pagina de terceros
    podia encolar hasta ``UNEXPLORED_CLICK_CAP`` analisis a nombre de quien la
    visitara estando logueado, y quedaban a su nombre.
    """
    if request.method != 'POST':
        return JsonResponse({'error': 'POST only'}, status=405)
    try:
        pos = Position.objects.get(key=key)
    except Position.DoesNotExist:
        return JsonResponse({'status': 'unknown-position'}, status=404)
    if pos.status != 'UNKNOWN':
        return JsonResponse({'status': 'already-solved'})
    # La misma puerta que el boton de una sola jugada: una expansion masiva no
    # tiene MENOS motivos para respetar el tope de cola que una peticion
    # suelta, y era el unico camino que entraba sin mirarlo.
    requested_by = (request.user.username
                    if request.user.is_authenticated else '')
    if _account_queue_full(requested_by):
        return _queue_full_response(requested_by)

    ip = _client_ip(request)

    # La ruta declarada del PETICIONARIO hasta esta pagina, igual que en
    # api_request: cada tarea hija hereda ruta + su jugada, y el aviso de
    # vuelta habla en el orden del autor y no en el linaje canonico (el bug
    # reportado: pedia por 1.Nf3 d6 y la campana contaba 1.Nf3 f6).
    route = ''
    raw_route = (request.POST.get('route') or '').strip()
    if raw_route:
        try:
            _validated_play_route(raw_route, key)
            route = raw_route
        except (PlayRouteError, PlayRouteConflict):
            route = ''

    with atomic():
        pos = Position.objects.select_for_update().get(key=key)
        pending = ingest.unexplored_children(pos)
        if not pending:
            return JsonResponse({'status': 'nothing-to-do', 'queued': 0})
        queued = ingest.enqueue_unexplored_children(
            pos, requested_by=requested_by, route=route)
        RequestLog.objects.create(ip=ip, position=pos)
        DBEvent.objects.create(kind='BULK_REQUEST', payload={
            'ip': ip, 'key': pos.key, 'queued': queued,
            'candidates': len(pending)})
    return JsonResponse({'status': 'queued', 'queued': queued,
                         'candidates': len(pending)})


@csrf_exempt
def api_my_queue(request):
    """La cola PROPIA en JSON: ids, estado y los enlaces para actuar.

    P3 (comunidad, 2-0, 28-ago-2026), peticion de Eclipsia (20-ago): sin los
    ids una retirada por script era imposible.  Las filas van en EL MISMO
    orden que pinta el perfil: lo arrendado delante, luego ``queue_seq`` y
    llegada.

    DOS PUERTAS, porque los dos lectores existen (reporte de Eclipsia,
    30-ago: la primera entrega salio solo con la del navegador y el caso de
    uso era el otro).  Un navegador logueado hace GET con su sesion.  Un
    script hace POST con ``username`` y ``password`` — las credenciales OB de
    siempre, por la misma puerta y con el mismo gate de cuenta habilitada que
    los workers (``_auth``).  ``csrf_exempt`` por lo mismo que sus vecinos de
    protocolo: un script no tiene token de pagina, y la credencial viaja en
    el cuerpo, no en la cookie que el CSRF protege.
    """
    if request.method == 'POST':
        account, err = _resolve_script_account(request)
        if err is not None:
            return err
    elif request.method != 'GET':
        return JsonResponse({'error': 'GET or POST only'}, status=405)
    elif request.user.is_authenticated:
        account = request.user.username
    else:
        return JsonResponse({'error': 'login required'}, status=401)
    running_first = Case(When(state=AnalysisTask.TState.LEASED, then=Value(0)),
                         default=Value(1), output_field=IntegerField())
    live = (AnalysisTask.TState.PENDING, AnalysisTask.TState.LEASED)
    rows = (AnalysisTask.objects
            .filter(requested_by=account, state__in=live)
            .select_related('position')
            .annotate(_run=running_first)
            # Normal before background: the order the account is served in
            # (§ ``live_request.fair_share``).
            .order_by('_run', 'background', 'queue_seq', 'id'))
    tasks = [{'task_id': t.id,
              'position': t.position.key,
              'fen': t.position.fen,
              'budget_nodes': t.budget_nodes,
              'state': t.state,
              'queue_seq': t.queue_seq,
              'priority': _priority_word(t),
              'backed': False,
              # The line the request shows on the queue pages (comma
              # separated UCI from the start position), '' when none was
              # declared and the canonical path is shown.  Additive.
              'moves': t.route,
              'bump': '/atomicdb/api/queue-bump/%d/' % t.id,
              'cancel': '/atomicdb/api/queue-cancel/%d/' % t.id}
             for t in rows[:200]]
    # Requests this account joined (``already-queued`` with ``backed``):
    # someone else owns them, so they carry no bump or cancel, but a script
    # that backed a position can follow it here like its own (Torom,
    # 8-Nov-2026).
    tasks.extend(
        {'task_id': t.id,
         'position': t.position.key,
         'fen': t.position.fen,
         'budget_nodes': t.budget_nodes,
         'state': t.state,
         'queue_seq': t.queue_seq,
         'priority': _priority_word(t),
         'backed': True,
         'moves': t.route,
         'bump': None,
         'cancel': None}
        for t in _backed_by(account, live)[:max(0, 200 - len(tasks))])
    return JsonResponse({'account': account, 'tasks': tasks})


@csrf_exempt
def api_my_workers(request):
    """Your own workers in JSON: the "Your workers" table of your profile.

    Torom (Discord, 26-Nov-2026).  The same two doors as ``api_my_queue``: a
    signed-in browser GETs it with its session, a script POSTs ``username``
    and ``password`` (form or JSON, § ``_resolve_script_account``).  Only the
    caller's own account is ever read: no parameter names another one.

    The rows come from ``contributors.my_workers``, which is the builder the
    profile table uses (§ ``contributors._worker_rows``), with the same reads
    bounded by the account's machines and the shared fleet snapshot.
    """
    if request.method == 'POST':
        account, err = _resolve_script_account(request)
        if err is not None:
            return err
    elif request.method != 'GET':
        return JsonResponse({'error': 'GET or POST only'}, status=405)
    elif request.user.is_authenticated:
        account = request.user.username
    else:
        return JsonResponse({'error': 'login required'}, status=401)
    workers = contributors.my_workers(account)
    return JsonResponse({
        'account': account,
        'online': sum(1 for row in workers if row['online']),
        'workers': workers,
    })


def _account_names(names):
    """``names`` plus the account names they match without case.

    The serve-for list is matched without case against ``requested_by``
    (§ ``requester_q`` in ``api_lease``), but a backer is stored under its
    exact account name and JSON containment compares exactly.  One read of
    the (small) user table, and only when a list is set.
    """
    names = [name for name in names if name]
    if not names:
        return []
    from django.contrib.auth.models import User
    from functools import reduce
    from operator import or_
    exact = User.objects.filter(
        reduce(or_, (Q(username__iexact=name) for name in names)))
    return list(dict.fromkeys(names + list(
        exact.values_list('username', flat=True))))


def _backed_q(names):
    """The tasks any of ``names`` backed (``also_requested_by``), as a Q.

    On PostgreSQL that is JSON containment (``jsonb @>``), evaluated on the
    live rows the lease query already narrowed to (``CHARGED``): it costs a
    comparison per live row and needs no index.  SQLite (the test runs) has
    no JSON containment, so there the few live rows with backers are read
    and matched here, exactly as ``_backed_by`` does, and the Q names their
    ids.  An empty name (a request made without an account) never matches.
    """
    from django.db import connections
    names = [name for name in names if name]
    if not names:
        return Q(pk__in=[])
    if connections[AnalysisTask.objects.all().db].vendor == 'postgresql':
        backed = Q(pk__in=[])
        for name in names:
            backed |= Q(also_requested_by__contains=[name])
        return backed
    wanted = set(names)
    return Q(pk__in=[
        pk for pk, backers in (AnalysisTask.objects
                               .filter(live_request.CHARGED, backers__gt=0)
                               .values_list('id', 'also_requested_by'))
        if wanted.intersection(backers or [])])


def _backed_by(account, states):
    """Live tasks owned by someone else that ``account`` joined.

    ``also_requested_by`` is a JSON list.  Postgres answers the containment
    with its index-friendly operator; other backends (the SQLite test runs)
    have no JSON containment, so the few live rows with backers are filtered
    here.
    """
    from django.db import connections
    base = (AnalysisTask.objects.filter(state__in=states)
            .exclude(requested_by=account)
            .select_related('position').order_by('id'))
    if connections[base.db].vendor == 'postgresql':
        return list(base.filter(also_requested_by__contains=[account])[:200])
    return [t for t in base.filter(backers__gt=0)
            if account in (t.also_requested_by or [])][:200]


def _resolve_script_account(request):
    """Credenciales de script en el cuerpo, form o JSON, criterio unico.

    Los scripts de la comunidad mandan JSON sin pensarlo dos veces, y con
    ``request.POST`` vacio la respuesta era "bad credentials" con la
    contrasena buena — indistinguible de equivocarse (Eclipsia, 30-ago).  Se
    aceptan los dos cuerpos; quien entra lo decide ``_auth_pair``, el mismo
    criterio de los workers.  Devuelve ``(cuenta, None)`` o ``(None,
    respuesta)``.
    """
    username = request.POST.get('username', '')
    password = request.POST.get('password', '')
    if not username and request.content_type == 'application/json':
        try:
            cuerpo = json.loads(request.body.decode('utf-8'))
            username = cuerpo.get('username', '')
            password = cuerpo.get('password', '')
        except (ValueError, AttributeError, UnicodeDecodeError):
            pass
    user = _auth_pair(username, password)
    if user is None:
        return None, JsonResponse({'error': 'bad credentials'}, status=403)
    return user.username, None


@csrf_exempt
def api_queue_bump_script(request, task_id):
    """Adelantar por PROTOCOLO: la puerta de scripts de ``api_queue_bump``.

    Reporte de Eclipsia (30-ago): my-queue da los ids "para retirar y
    adelantar por script", pero los dos controles eran formularios del
    navegador — sesion y CSRF, como debe ser alli.  Un script no lleva la
    cookie que el CSRF protege: entra con las credenciales OB de my-queue
    (§ ``_resolve_script_account``) y recibe JSON, sin recibos ni vueltas de
    pagina.  La operacion y las guardas son LAS MISMAS: cuenta propia, banda
    USER, PENDING, y el sitio que se hereda es el de tu primera pendiente
    (§ ``ingest.front_of_own_queue``).
    """
    if request.method != 'POST':
        return JsonResponse({'error': 'POST only'}, status=405)
    account, err = _resolve_script_account(request)
    if err is not None:
        return err
    with atomic():
        task = (AnalysisTask.objects.select_for_update()
                .filter(pk=task_id, source=AnalysisTask.Source.USER,
                        requested_by=account,
                        state=AnalysisTask.TState.PENDING).first())
        if task is None:
            return JsonResponse({'status': 'not-yours', 'moved': False})
        seq = ingest.front_of_own_queue(task)
        if seq is None:
            return JsonResponse({'status': 'already-first', 'moved': False})
        AnalysisTask.objects.filter(pk=task.pk).update(queue_seq=seq)
    # Same cache contract as the button (``api_queue_bump``): the cached
    # place of a request that just moved is forgotten.
    live_request.invalidate_queue_ahead(task_id)
    return JsonResponse({'status': 'moved', 'moved': True})


@csrf_exempt
def api_queue_cancel_script(request, task_id):
    """Retirar (o deshacer) por PROTOCOLO: la puerta de scripts del cancel.

    Mismas guardas y misma pareja que el boton (§ ``api_queue_cancel``):
    PENDING y solo PENDING, sin confirmacion y CON deshacer — ``undo=1``
    revive la fila con su presupuesto y su sitio
    (§ ``ingest.restore_cancelled``).  "No es tuya", "ya se sirvio" y "no
    existe" contestan lo mismo a proposito, igual que alli.
    """
    if request.method != 'POST':
        return JsonResponse({'error': 'POST only'}, status=405)
    account, err = _resolve_script_account(request)
    if err is not None:
        return err
    undo = request.POST.get('undo') == '1'
    if not undo and request.content_type == 'application/json':
        try:
            undo = json.loads(request.body.decode('utf-8')).get('undo') in (
                '1', 1, True)
        except (ValueError, AttributeError, UnicodeDecodeError):
            pass
    mine = AnalysisTask.objects.filter(pk=task_id,
                                       source=AnalysisTask.Source.USER,
                                       requested_by=account)
    with atomic():
        if undo:
            task = (mine.select_for_update()
                    .filter(state=AnalysisTask.TState.CANCELLED).first())
            if task is None:
                return JsonResponse({'status': 'nothing-to-undo'})
            status = ('restored' if ingest.restore_cancelled(task)
                      else 'nothing-to-undo')
            return JsonResponse({'status': status})
        task = (mine.select_for_update()
                .filter(state=AnalysisTask.TState.PENDING).first())
        if task is None:
            return JsonResponse({'status': 'not-yours'})
        return JsonResponse({'status': ingest.withdraw_requester(task)})


def api_pref_lifo(request):
    """Interruptor "newest first" del menu de ajustes (P5).  POST y de vuelta."""
    if request.method != 'POST':
        return JsonResponse({'error': 'POST only'}, status=405)
    if not request.user.is_authenticated:
        return JsonResponse({'error': 'login required'}, status=401)
    pref, _ = ContributorPref.objects.get_or_create(
        account=request.user.username)
    pref.lifo_queue = request.POST.get('lifo') == '1'
    pref.save(update_fields=['lifo_queue'])
    # The settings panel sends the page it was on; the profile sends nothing.
    back = request.POST.get('back') or ''
    if back.startswith('/atomicdb/'):
        return redirect(back)
    own_page = f'/atomicdb/user/{quote(request.user.username, safe="")}/'
    return redirect(own_page)


def api_pv_verify(request, key):
    """Encola analisis por cada posicion de la PV vigente de esta posicion.

    El boton de arriba compra PROFUNDIDAD aqui y el masivo compra ANCHURA aqui;
    este compra la LINEA. Es la respuesta al nodo cuyo eval propio profundo y
    cuyo respaldo no se ponen de acuerdo: la PV almacenada reclama algo, y lo
    unico que puede confirmarlo o tumbarlo es lo que digan los analisis de las
    posiciones por las que pasa.  Hasta ahora eso se hacia pidiendo analisis a
    mano, posicion por posicion.

    SIN ``csrf_exempt``, por lo mismo que sus dos vecinos: esto lo llama el
    fetch de explore.html, que tiene el token en la pagina.  Exento, una pagina
    de terceros podia encolar hasta ``PV_VERIFY_MAX_PLIES`` analisis a nombre
    de quien la visitara con sesion iniciada.

    NO escribe ``RequestLog``, y es deliberado: ese recibo es el dedup por
    ip+posicion del boton de peldano, y esto no compra un peldano en ESTA
    posicion — pone tareas en las de mas abajo.  Anotarlo aqui haria que el
    siguiente click en "Request analysis" se leyera como repetido.  Lo que si
    respeta, porque acota el gasto de verdad, es el tope de cola.

    DEVUELVE UN AVISO ESCRITO, no solo un numero: el mismo click puede acabar
    comprando por debajo de terreno ya verificado o mudarse a la segunda linea,
    y desde fuera las dos cosas se veian igual.  El texto lo compone el
    servidor entero, como la linea de estado del explorador, para que lo que
    dice el boton y lo que sabe el paseo no puedan discrepar.
    """
    if request.method != 'POST':
        return JsonResponse({'error': 'POST only'}, status=405)
    try:
        pos = Position.objects.get(key=key)
    except Position.DoesNotExist:
        return JsonResponse({'status': 'unknown-position'}, status=404)
    if pos.status != 'UNKNOWN':
        return JsonResponse({'status': 'already-solved'})
    # Afinidad worker-peticionario, igual que en ``api_request``: la cuenta OB
    # del visitante logueado viaja hasta cada tarea de la linea.
    requested_by = (request.user.username
                    if request.user.is_authenticated else '')
    if _account_queue_full(requested_by):
        return _queue_full_response(requested_by)
    # Y la ruta declarada del autor: cada tarea de la PV hereda ruta + los
    # plies caminados, y el aviso vuelve en SU orden de jugadas.
    route = ''
    raw_route = (request.POST.get('route') or '').strip()
    if raw_route:
        try:
            _validated_play_route(raw_route, key)
            route = raw_route
        except (PlayRouteError, PlayRouteConflict):
            route = ''
    # QUE LINEA, si el visitante eligio una.  Sin ``line`` el boton hace lo de
    # siempre, caer por la lista hasta el primer hueco, y con ella camina esa
    # (§ ingest.enqueue_pv_verification).
    #
    # Un valor ILEGIBLE se rechaza, no se redondea a cero.  Degradarlo a la
    # caida automatica volveria a comprar la linea 1 en silencio despues de que
    # alguien pidiera la 3, que es exactamente el bug del que viene esto: el
    # click tiene que fallar donde falla y no acabar pagando otra cosa.
    raw_line = (request.POST.get('line') or '').strip()
    try:
        line = int(raw_line) if raw_line else 0
    except ValueError:
        line = -1
    if line < 0:
        return JsonResponse(_pv_verify_payload(
            ingest.VerifyOutcome(0, line=0, unknown_line=True)), status=400)
    with atomic():
        pos = Position.objects.select_for_update().get(key=key)
        outcome = ingest.enqueue_pv_verification(pos,
                                                 requested_by=requested_by,
                                                 route=route, line=line)
    payload = _pv_verify_payload(outcome)
    # Pedir una linea que no existe es una peticion mal formada, y se contesta
    # como tal: el 200 lo reservan las peticiones que el servidor SI atendio,
    # compraran algo o no.
    return JsonResponse(payload,
                        status=400 if payload['status'] == 'unknown-line'
                        else 200)


def _pv_verify_payload(outcome):
    """El recibo del paseo, en el orden en que se lee: estado, cifras, frase.

    ``status`` y ``queued`` son los de siempre — explore.html lleva desde el
    primer dia decidiendo con ellos — y lo nuevo va al lado sin quitarles el
    sitio: que linea se siguio, cuantos plies de ella estaban ya verificados y
    la frase que lo cuenta.
    """
    detail = getattr(outcome, 'detail', None) or {}
    queued = int(outcome)
    if detail.get('unknown_line'):
        # Ni compra ni ausencia de trabajo: la peticion nombraba una linea que
        # esta posicion no ofrece.  Con ``nothing-to-do`` el explorador diria
        # "todo verificado", que es mentira sobre una linea que ni se miro.
        status = 'unknown-line'
    else:
        status = 'queued' if queued else 'nothing-to-do'
    return {'status': status,
            'queued': queued,
            'line': detail.get('line', 0),
            # ``line`` a secas ya no basta para saber que se camino: el numero
            # 3 puede ser la tercera linea vigente o un hijo del arbol al que
            # le toco ese puesto (§ ingest._verify_candidates).
            'from_tree': bool(detail.get('from_tree')),
            'plies': detail.get('plies', 0),
            'covered_plies': detail.get('covered_plies', 0),
            'message': _pv_verify_message(queued, detail)}


def _human_plies(n):
    """1 -> '1 ply'; 6 -> '6 plies'. Un plural mal puesto se lee como un bug."""
    return f'{n} ply' if n == 1 else f'{n} plies'


def _move_san(fen, move):
    """Una jugada suelta, en SAN, con el UCI como red de seguridad.

    Con los puntos suspensivos delante cuando la juegan las negras, que es como
    se nombra una jugada suelta en cualquier tablero: sin ellos "e6" y "e4" se
    leen como si movieran el mismo bando.  La FEN canonica no guarda el numero
    de jugada, asi que no se inventa uno.

    El movegen puede negarse — una FEN que ya no admite esa jugada por lo que
    sea — y quedarse sin frase por un adorno seria absurdo: el UCI dice lo
    mismo con menos gracia (§ san).
    """
    if not (move and fen):
        return move
    black = fen.split()[1:2] == ['b']
    san = move_names.san(fen, move)
    return f'...{san}' if black else san


def _pv_verify_san(detail):
    """La jugada que abre el hueco del paseo, nombrada como en un tablero."""
    return _move_san(detail.get('move_fen') or '', detail.get('move') or '')


def _pv_verify_line(detail):
    """Como se nombra el candidato que se camino: "line 3", "line 3 (from the
    tree)".

    Lo segundo cuando no salio de un analisis vigente sino de la tabla de hijos
    (§ ingest._verify_candidates).  Se dice porque no es lo mismo: una linea
    vigente es lo que el motor sostiene HOY, y un hijo del arbol es una jugada
    que un pase ancho anterior dejo sembrada y que nadie ha vuelto a mirar.
    """
    line = detail.get('line') or 0
    return (f'line {line} (from the tree)' if detail.get('from_tree')
            else f'line {line}')


def _pv_verify_message(queued, detail):
    """Que acabo haciendo el click, en una frase.

    La peticion literal de Wolfram: "tell user directly after pressing the
    button what it actually did".  El boton hace dos cosas distintas segun
    donde este el hueco — comprar por debajo de terreno ya verificado, o
    mudarse a la segunda linea porque la primera esta entera — y sin esta
    frase las dos se veian exactamente igual desde fuera: un numero.
    """
    if detail.get('unknown_line'):
        # La lista de la pagina y la de la posicion se han separado: entre el
        # render y el click aterrizo un pase nuevo.  Se dice y se manda
        # recargar; callarlo dejaria al visitante creyendo que pidio algo.
        named = _pv_verify_line(detail) if detail.get('line') else 'that line'
        return (f'{named.capitalize()} is not one of the lines stored here '
                'right now, so nothing was queued. Reload the page to see '
                'the current list.')
    where = _pv_verify_line(detail)
    covered = detail.get('covered_plies') or 0
    if queued:
        nodes = _human(detail.get('budget'))
        san = _pv_verify_san(detail)
        if covered:
            after = f', after {san}' if san else ''
            said = (f'{where.capitalize()} was already verified '
                    f'{_human_plies(covered)} down; queued {nodes} nodes '
                    f'below that{after}')
        else:
            after = f', starting after {san}' if san else ''
            said = f'Queued {nodes} nodes down {where}{after}'
        if queued > 1:
            said += f' ({queued} positions in all)'
        return said + '.'
    in_flight = detail.get('in_flight') or 0
    if in_flight:
        what = ('1 position on it is' if in_flight == 1
                else f'{in_flight} positions on it are')
        return f'{where.capitalize()} is already queued; {what} still in ' \
               'flight.'
    tried = detail.get('lines_tried') or 0
    if not tried:
        return 'No engine line is stored here yet, so there is nothing to ' \
               'verify.'
    if covered:
        # Con una linea ELEGIDA solo se camino esa, asi que se la nombra por su
        # numero: decir "line 1" despues de que alguien pidiera la 3 es la
        # misma confusion que traia el boton.  En la caida automatica no se
        # nombra un candidato sino CUANTOS se caminaron, y ahi la cifra es
        # ``lines_tried`` y no el numero del que se compro.
        if detail.get('line'):
            scope = _pv_verify_line(detail)
        else:
            scope = 'line 1' if tried == 1 else f'the top {tried} lines'
        return ('Everything this button can verify is already analysed: '
                f'{scope} covered {_human_plies(covered)} down.')
    return ('The stored line no longer applies here, so there was nothing '
            'to verify.')


def _subtree_message(detail):
    """What a request for the searches below a position did, in a sentence.

    Three endings that look the same from the button: searches went in, the
    click found the searches it already asked for still waiting (a repeated
    click), or there was nothing left to buy.  A count alone said none of
    that.
    """
    size = depth.SUBTREE_SEARCH_LABEL
    queued = detail.get('searches_queued') or 0
    waiting = detail.get('searches_waiting') or 0
    if queued:
        said = (f'Queued {queued} search{"" if queued == 1 else "es"} of '
                f'{size} below this position '
                f'({_human_plies(detail.get("subtree_plies") or 0)} deep)')
        if waiting:
            said += (f'; {waiting} more {"was" if waiting == 1 else "were"} '
                     'already queued')
        return said + '.'
    if waiting:
        return (f'Nothing new to queue: {waiting} '
                f'search{"" if waiting == 1 else "es"} of {size} below this '
                f'position {"is" if waiting == 1 else "are"} already queued.')
    if detail.get('subtree_stop') in ('scan-limit', 'depth-guard'):
        return ('Nothing queued: everything one request can reach below this '
                'position is already searched, queued or solved.')
    return ('Nothing left to queue below this position: everything within '
            'reach is already searched, queued or solved.')


def _client_ip(request):
    """Ultima entrada de XFF: la puso nuestro nginx, el cliente no la falsea."""
    return (request.META.get('HTTP_X_FORWARDED_FOR', '').split(',')[-1].strip()
            or request.META.get('REMOTE_ADDR', '0.0.0.0'))


def _api_request_once(request, key):
    """Peticion publica de analisis (estilo chessdb.cn), sin cuenta.

    Protecciones: dedup ip+posicion y tope global de cola.  SIN limite
    horario: el propietario lo retiro (28-jul) porque estaba frenando a la
    gente que de verdad usa el explorador mientras no frenaba a nadie mas —
    lo que acota el gasto real es el dedup (un click por posicion mientras su
    trabajo sigue vivo) y el techo de la cola, no un contador por IP.

    El peldano puede venir ELEGIDO en el POST (``budget``), y aqui es donde se
    decide si cuenta: la plantilla esconde el selector a quien no puede
    elegirlo, pero esconder un control no es negarlo — este endpoint acepta el
    POST de cualquiera.  ``depth.chosen_rung`` devuelve ``None`` para quien no
    tiene derecho, y entonces la peticion sigue por el peldano por defecto,
    exactamente igual que antes de que existiera el selector.
    """
    if request.method != 'POST':
        return JsonResponse({'error': 'POST only'}, status=405)
    ip = _client_ip(request)
    try:
        pos = Position.objects.get(key=key)
    except Position.DoesNotExist:
        return JsonResponse({'status': 'unknown-position'}, status=404)
    chosen, invalid = depth.chosen_rung(request)
    if invalid:
        return JsonResponse({'status': 'bad-budget'}, status=400)
    # P2 (comunidad, 5-0, 28-ago-2026): el ultimo peldano no entra sin
    # ``confirm=1``.  Un click accidental de 10B eran horas de flota sin
    # vuelta atras una vez arrendado (math_god y Eclipsia, 25-ago); el
    # explorador manda la marca tras un dialogo y un script que de verdad
    # quiere 10B la escribe a mano.
    #
    # The last stop is now the searches below the position, the same 10B of
    # nodes in up to 78 searches, and it keeps the confirmation.  The status
    # word keeps its name: it names the value on the wire, which did not
    # change.
    if (chosen == ingest.SUBTREE_REQUEST_NODES
            and request.POST.get('confirm') != '1'):
        return JsonResponse({'status': 'confirm-10b'}, status=400)
    # The page names the depth its button buys and sends it as ``expect``.
    # When a search lands the page reloads, and a stale tab, or a click meant
    # for something else, would otherwise buy the NEXT rung, one the visitor
    # never saw on the button: "the browser version should explicitly state
    # the amount of nodes it is requesting, if it is equal or lower than what
    # the position is already analysed at, prevent the request from going
    # through" (cz_eclipsia, 3-Nov-2026).  A rung chosen on the slider is the
    # depth the visitor named, so it is the one held to that rule.  Without
    # either, the request buys the next rung as it always has.
    target = (chosen if chosen and chosen != ingest.SUBTREE_REQUEST_NODES
              else _expected_budget(request.POST.get('expect')))
    if target is not None:
        completed_max, _due = ingest.request_ladder_state(pos)
        if completed_max is not None and completed_max >= target:
            return JsonResponse({'status': 'already-analyzed',
                                 'completed_budget': completed_max})
    requested_by = (request.user.username
                    if request.user.is_authenticated else '')
    payload, status = _queue_request(
        pos, ip, requested_by=requested_by, chosen=chosen,
        raw_route=request.POST.get('route'))
    # "...and verify its line" (seaside_cliff, 4-Nov-2026): the live request
    # on this position carries the flag, and when its search lands the
    # ingest walks the new PV like the Verify PV button would.
    if request.POST.get('then_verify') == '1' and payload.get('status') in (
            'queued', 'already-queued', 'already-requested'):
        marked = (AnalysisTask.objects
                  .filter(position=pos, source=AnalysisTask.Source.USER,
                          state__in=(AnalysisTask.TState.PENDING,
                                     AnalysisTask.TState.LEASED))
                  .update(then_verify=True))
        if marked:
            payload['then_verify'] = True
    return _with_queue_full_retry(JsonResponse(payload, status=status))


def _expected_budget(raw):
    """The ``expect`` of a request: a rung of the ladder, or ``None``.

    Anything else is ignored rather than refused: the field can only hold a
    request back, so a bad one is no reason to refuse the click.
    """
    try:
        value = int(raw)
    except (TypeError, ValueError):
        return None
    return value if value in ingest.REQUEST_BUDGET_LADDER else None


def _validated_route_for(raw_route, key):
    """La ruta declarada por quien pide (el ``?play=`` de su pagina), o vacia.

    Se valida ENTERA contra las reglas antes de guardarse, y una ruta rota no
    tumba la peticion: se pide igual y se pinta el linaje canonico.
    """
    raw_route = (raw_route or '').strip()
    if not raw_route:
        return ''
    try:
        _validated_play_route(raw_route, key)
        return raw_route
    except (PlayRouteError, PlayRouteConflict):
        return ''


# THE LINE A SCRIPT PLAYED, for the queue and the explorer link only.
#
# Community request (MoKy, 14-Nov-2026, approved by the owner): a bot that
# sends only a FEN sees its request on the queue pages under the canonical
# path of the tree, another move order, and cannot recognise its own opening.
# ``moves`` on ``api/request`` carries the line from the start position and
# ends up in ``AnalysisTask.route``, the same field the explorer button fills
# from its ``?play=``.  It is a LABEL: nothing in the ladder, the dedup, the
# queue order, the budgets or the propagation reads it.  It does not create
# positions either: every position of the line must already be in the tree,
# because the queue and the explorer can only show a line whose positions
# exist (§ ``_validated_play_route``), and materialising them would add edges
# to the tree from a request.
#
# The cap is the explorer's own (``PLAY_ROUTE_MAX_PLIES``): a longer line
# could be stored but never shown, since the ``?play=`` link refuses it.
API_MOVES_MAX_PLIES = PLAY_ROUTE_MAX_PLIES
API_MOVES_MAX_CHARS = API_MOVES_MAX_PLIES * 8


def _api_moves_route(raw, target_key):
    """``(route, '')`` for a usable ``moves`` line, or ``('', reason)``.

    ``raw`` is a list of UCI moves from the start position, separated by
    commas or spaces.  The route comes back in the stored form (comma
    separated, lower case).  A line that cannot be used never fails the
    request: the caller says why it was left out (``moves_ignored``) and the
    request goes on exactly as it would have without it.
    """
    raw = (raw or '').strip()
    if len(raw) > API_MOVES_MAX_CHARS:
        return '', f'the line is longer than {API_MOVES_MAX_PLIES} plies'
    ucis = [token.lower() for token in re.split(r'[\s,]+', raw) if token]
    if not ucis:
        return '', ''
    if len(ucis) > API_MOVES_MAX_PLIES:
        return '', f'the line is longer than {API_MOVES_MAX_PLIES} plies'
    fen = logic.start_fen()
    keys = [logic.key_of(fen)]
    seen = {keys[0]}
    for ply, uci in enumerate(ucis, start=1):
        if not PLAY_UCI_RE.fullmatch(uci):
            return '', f'ply {ply} ({uci}) is not a UCI move'
        # ``apply_move`` refuses an illegal move itself (the movegen raises,
        # pinned pieces included) and is cached, so a walker replaying the
        # same opening pays nothing for it; generating every legal move per
        # ply first cost more than the whole replay (MoKy, 14-Nov-2026).
        try:
            fen = logic.apply_move(fen, uci)
            legal = True
        except Exception:               # noqa: BLE001
            legal = False
        if not legal:
            return '', (f'ply {ply} ({uci}) is not a legal move in that '
                        'position')
        key = logic.key_of(fen)
        if key in seen:
            return '', f'the line repeats a position at ply {ply}'
        seen.add(key)
        keys.append(key)
    if keys[-1] != target_key:
        return '', 'the line does not end at the requested position'
    known = set(Position.objects.filter(key__in=keys)
                .values_list('key', flat=True))
    if any(key not in known for key in keys):
        return '', ('the line goes through positions AtomicDB does not '
                    'have yet')
    return ','.join(ucis), ''


def _queue_request(pos, ip, requested_by='', chosen=None, raw_route='',
                   only_if_missing=False, with_place=True, one_search=False,
                   checked_route=None, only_unexplored=False,
                   background=False):
    """EL camino de una peticion de analisis, y es uno solo para las dos puertas.

    El click del explorador entra por aqui desde siempre; la API oficial
    (§ ``api_public_request``, peticion de Wolfram) entra por aqui tambien, y
    ese es el punto entero de que esta funcion exista.  Una segunda
    implementacion "para la API" habria sido una segunda politica de dedup, un
    segundo techo de cola y una segunda escalera de presupuesto, y la que se
    quedase atras el dia que cambien las reglas le mentiria a quien la use.

    Devuelve ``(payload, codigo http)``.  Quien llama pone la envoltura — el
    metodo, la identidad, y lo que su puerta anada al cuerpo — y nada mas.

    ``with_place=False`` leaves ``ahead``, the place in the queue, out of the
    payload.  Working it out sorts the whole visitor band
    (§ ``live_request.queue_ahead``), which one click can afford.  The
    multi-select of the move list comes here once per ticked move and shows
    no place for any of them, so it would pay that sort up to
    ``MULTI_REQUEST_CAP`` times for nothing (§ ``api_request_moves``).

    ``one_search=True`` buys at most one search on ``pos``: a spent ladder
    answers ``ingest.LADDER_SPENT`` instead of buying the searches below it
    (§ ``ingest.request_analysis``).  The same multi-select passes it, so one
    click on sixty-four moves cannot turn into thousands of searches.

    ``only_unexplored=True`` buys a first look and nothing else: a position a
    search reached since the caller picked it answers ``already-analyzed``,
    decided under the purchase's row lock (§ ``ingest._request_rung``).
    ``api/request-children`` passes it.

    ``background=True`` is a background request (§ ``_request_priority``):
    the default of the script doors, never of a page.  A normal request lifts
    the background mark from the live request it lands on, also when it is
    answered ``already-requested`` (§ ``ingest._merge_priority``).
    """
    if only_if_missing and pos.status == 'UNKNOWN':
        # Answered before the dedup and the queue cap: a call with nothing to
        # buy is not a repeated click and needs no room in the queue.  No lock
        # here on purpose.  A search that ran stays run, so this yes cannot
        # turn into a no, and the purchase below asks again under the row
        # lock (§ ``ingest._request_rung``).
        searched = ingest.searched_budget(pos)
        if searched is not None and searched >= (
                chosen or ingest.REQUEST_BUDGET_LADDER[0]):
            return {'status': 'already-analyzed',
                    'completed_budget': searched}, 200
    hour_ago = timezone.now() - timedelta(hours=1)
    # A recent click is only a duplicate while the request it represented is
    # still queued or running.  Once that task has completed, the same visitor
    # must be able to request the next 128M -> 512M -> 2B rung, and past it
    # the searches below the position.  A RequestLog may also have been
    # created merely by adding a new FEN, without ever creating an
    # AnalysisTask, so the log alone is not evidence of work.
    recent_same_position = RequestLog.objects.filter(
        ip=ip, created__gte=hour_ago, position=pos,
    ).exists()
    active_user_request = AnalysisTask.objects.filter(
        position=pos,
        source=AnalysisTask.Source.USER,
        state__in=(AnalysisTask.TState.PENDING, AnalysisTask.TState.LEASED),
    ).exists()
    if recent_same_position and not active_user_request \
            and ingest.ladder_exhausted(pos):
        # Past the ladder a click puts its tasks BELOW the position
        # (§ ``ingest.request_subtree``), so the parent row alone can no
        # longer prove that the previous click is still being served.  The
        # direct children are the cheap check.  Searches further down need
        # none: the walk counts the requester's own live searches against its
        # cap, so a click repeated while they wait buys nothing new.
        active_user_request = AnalysisTask.objects.filter(
            position__edges_in__parent=pos,
            source=AnalysisTask.Source.USER,
            state__in=(AnalysisTask.TState.PENDING,
                       AnalysisTask.TState.LEASED),
        ).exists()
    if recent_same_position and active_user_request and chosen is None:
        # Un peldano ELEGIDO no es el mismo click otra vez: es "lo que hay
        # encolado aqui se me queda corto".  El dedup existe para que un click
        # repetido no compre dos veces lo mismo, y ``_request_rung`` ya sabe
        # subirle el presupuesto a la tarea que espera; devolver
        # 'already-requested' aqui dejaria al selector prometiendo una
        # profundidad que nunca llegaria a pedirse.  Solo alcanza a quien tiene
        # derecho a elegir (el resto llega con ``chosen is None``), y el techo
        # de cola de abajo sigue acotando el gasto igual que siempre.
        if not background:
            # The same address asking again from a page: what its script
            # queued in the background is now wanted at the normal level.
            AnalysisTask.objects.filter(
                position=pos, source=AnalysisTask.Source.USER,
                state__in=(AnalysisTask.TState.PENDING,
                           AnalysisTask.TState.LEASED),
                background=True).update(background=False)
        return {'status': 'already-requested'}, 200
    if _account_queue_full(requested_by):
        return _queue_full_payload(requested_by)
    # La ruta se valida AQUI y no antes: replicarla son hasta 64 jugadas contra
    # el movegen, y ninguna de las salidas de arriba la necesita.  Validarla al
    # entrar hacia que cada click repetido — que es la salida comun de un
    # explorador — pagase un rejuego entero para acabar diciendo
    # 'already-requested'.
    # ``checked_route`` is a route its door validated already
    # (§ ``_api_moves_route``), so it is not replayed a second time.
    route = (checked_route if checked_route is not None
             else _validated_route_for(raw_route, pos.key))
    # Task creation/promotion and its rate-limit receipt are one commit.  A
    # lock while writing RequestLog must roll the task mutation back as well;
    # otherwise a browser retry could accidentally request the next rung.
    with atomic():
        outcome = ingest.request_analysis(pos, requested_by=requested_by,
                                          route=route, budget_floor=chosen,
                                          only_if_missing=only_if_missing,
                                          one_search=one_search,
                                          only_unexplored=only_unexplored,
                                          background=background)
        # 'saturated' bought nothing, but it walked the tree to find that out
        # and the honest answer is still an answer: one click, one receipt,
        # so the per-position dedup keeps bounding what a descent costs us.
        if outcome in ('queued', 'already-queued', 'expanded', 'saturated'):
            RequestLog.objects.create(ip=ip, position=pos)
    payload = {'status': str(outcome)}
    # Only the walks below a position carry counters; every other status
    # keeps the exact single-key body explore.html has always parsed.
    payload.update(getattr(outcome, 'detail', None) or {})
    if payload.get('subtree'):
        # The sentence is composed here, where the counters are, and the
        # page and the API say it as it is (§ ``_subtree_message``).
        payload['message'] = _subtree_message(payload)
    if with_place and str(outcome) in ('queued', 'already-queued'):
        ahead = _user_queue_ahead(pos)
        if ahead is not None:
            payload['ahead'] = ahead
    return payload, 200


def _user_queue_ahead(pos):
    """Cuantas tareas USER PENDING cobran antes que la de esta posicion.

    El mismo orden que ``choose_pending`` (nombradas por delante de las
    anonimas, reparto justo dentro de cada estrato), sin own-first porque
    depende de que worker pregunte.  Es transparencia, no contrato: la cifra
    que ve el humano es "cuanta cola tengo delante", que era exactamente lo
    que el boton de espera no decia (Lesha, 31-jul: horas de espera con cara
    de 'waiting...' generico).

    El recuento vive en ``live_request``: la misma cifra la dice ahora el
    recibo del click Y la linea de estado del explorador, y dos implementaciones
    de "cuanta cola tengo delante" acabarian discrepando el dia que cambie el
    orden de servicio.
    """
    task = (AnalysisTask.objects
            .filter(position=pos, source=AnalysisTask.Source.USER,
                    state=AnalysisTask.TState.PENDING)
            .order_by('id').first())
    return live_request.queue_ahead(task)


def api_request(request, key):
    """Peticion de analisis de UNA posicion, desde el explorador.

    SIN ``csrf_exempt``: la exencion del protocolo de workers existe porque un
    worker no tiene navegador ni token, y esto es exactamente lo contrario —
    un fetch de explore.html, que manda el token de la propia pagina en
    ``X-CSRFToken``.  Mientras estuvo exenta, cualquier pagina de terceros
    podia gastarle la escalera de peticiones a un visitante logueado, y las
    peticiones quedaban atribuidas a el.
    """
    try:
        return _api_request_once(request, key)
    except OperationalError as error:
        # SQLite can reject a read->write transaction upgrade immediately
        # while the worker is committing a large analysis, even with a long
        # busy_timeout.  The atomic task+receipt block above guarantees that a
        # structured busy response has no committed side effect and is safe
        # for the browser to retry.
        message = str(error).lower()
        if 'database is locked' not in message \
                and 'database table is locked' not in message:
            raise
        response = JsonResponse({'status': 'busy'}, status=503)
        response['Retry-After'] = '2'
        return response


def api_request_moves(request, key):
    """Request several moves of a position with one click.

    The multi-select of the explorer's move list: a signed-in visitor ticks
    rows and one button requests every ticked move.  It answers two requests
    from the community: analysing the top lines of a position without
    opening each of them ("often i just want to analyse the top pv moves"),
    and queueing from a phone with fewer taps.

    EVERY MOVE TAKES THE PATH EVERY REQUEST TAKES (§ ``_queue_request``): the
    same dedup, ladder, per-account cap and receipts as the button on that
    move's own page.  This door only adds what a batch needs, and wherever it
    can it refuses before starting rather than half way through:

    * SIGNED IN ONLY.  The page offers the boxes to signed-in visitors, and
      hiding a control is not refusing it (§ ``depth``): a batch is charged
      to the account that clicks, against that account's own cap.
    * LEGAL MOVES OF THIS POSITION, deduplicated, in the order given.  The
      rest is IGNORED rather than refused and comes back under ``ignored``:
      the page only offers legal moves, so anything else comes from a stale
      or hand-made list, and one bad token should not cost the good ones.
    * AT MOST ``MULTI_REQUEST_CAP`` MOVES a click, refused whole above it.
    * ONE DEPTH FOR ALL OF THEM: the rung chosen in the bar's own depth
      choice (§ ``depth.bar_context``), under the rule of the single button
      (§ ``depth.chosen_rung``), so an account that may not choose has its
      choice dropped.  Every rung of the ladder, 2B included, is allowed,
      whatever the position's own depth.  The slider's LAST STOP, which the
      bar does not offer, is refused when posted (``top-rung-single``): it
      is not a rung but the searches below a position
      (``ingest.SUBTREE_REQUEST_NODES``), meant for one position at a time.
      So ``confirm``, which the single button asks for that stop alone,
      changes nothing here.
    * A CHOSEN DEPTH IS A TARGET, not a floor to climb from: a move a search
      already reached that deep is skipped (``already-analyzed``), and every
      other move gets exactly that rung.  This is ``only_if_missing``
      (§ ``ingest._request_rung``).  As a floor, ticking at 512M bought 2B
      for a move already searched at 512M, the very accident BManBJ asked
      to avoid (29-Oct: "I don't want to accidentally queue something for 2B
      when on its first visit it was analyzed at 512M if I'm just trying to
      update positions to 512M").  The move table shows the same line
      (§ ``_with_search_depth``), so what the page shows at 512M is what the
      click skips.  With no depth chosen each move still gets its own next
      rung, as from its own button.
    * ONE SEARCH A MOVE AT MOST.  A move searched to the top of the ladder
      buys nothing and says so (``ladder-spent``): from its own page the next
      click buys the searches below it, up to 78, and sixty-four of those in
      one click would be thousands of searches (§ ``_queue_request``,
      ``one_search``).  A target keeps that bound on its own: it never
      reaches the searches below, and a move whose 2B search ran is already
      searched deep enough for any rung, so it comes back
      ``already-analyzed`` rather than ``ladder-spent``.
    * A MOVE THAT IS NOT A NODE YET is made exactly as following it would
      make it (§ ``_materialise_child``), and a move that re-enters the line
      the page is on is skipped (``blocked``), for the reason ``goto`` does
      not follow it and the page offers no box there.
    * THE ACCOUNT'S QUEUE FILLING UP part way stops the batch: what was
      requested stays requested, and the rest comes back as ``queue-full``.

    The reply: an overall ``status``, ``done`` or ``partial`` when the queue
    filled up; ``counts`` per outcome; the outcome of each move, in order,
    under ``moves``; ``ignored``; and ``left_out``.

    NOT ``csrf_exempt``, for the reason its siblings give: the page sends its
    token in ``X-CSRFToken``, and exempt, a third-party page could spend the
    queue of anybody who visits it signed in.
    """
    if request.method != 'POST':
        return JsonResponse({'error': 'POST only'}, status=405)
    if not request.user.is_authenticated:
        return JsonResponse({'status': 'login-required'}, status=403)
    try:
        return _request_moves(request, key)
    except OperationalError as error:
        # The single button's answer (§ ``api_request``), and a retry is as
        # safe here: every move is its own commit, and a move that went
        # through comes back from the retry as already requested or queued.
        message = str(error).lower()
        if 'database is locked' not in message \
                and 'database table is locked' not in message:
            raise
        response = JsonResponse({'status': 'busy'}, status=503)
        response['Retry-After'] = '2'
        return response


def _request_moves(request, key):
    """The batch behind ``api_request_moves``, once the caller is known."""
    try:
        pos = Position.objects.get(key=key)
    except Position.DoesNotExist:
        return JsonResponse({'status': 'unknown-position'}, status=404)
    if pos.status != 'UNKNOWN':
        return JsonResponse({'status': 'already-solved'})
    chosen, invalid = depth.chosen_rung(request)
    if invalid:
        return JsonResponse({'status': 'bad-budget'}, status=400)
    # Keyed on the stop and not on the top of the ladder: 2B, the last rung,
    # is a choice like the others.  ``chosen`` is None for an account that
    # may not choose, so its choice of this stop is dropped, not refused.
    if chosen == ingest.SUBTREE_REQUEST_NODES:
        return JsonResponse({'status': 'top-rung-single'}, status=400)
    tokens = [token.strip()
              for token in (request.POST.get('moves') or '').split(',')]
    tokens = list(dict.fromkeys(token for token in tokens if token))
    legal = set(logic.legal_moves(pos.fen))
    wanted = [uci for uci in tokens if uci in legal]
    dropped = [token for token in tokens if token not in legal]
    # Echoed so the caller can see what was dropped, cut to the length of a
    # move and to the size of a click so a junk list is not echoed whole.
    ignored = [token[:8] for token in dropped[:MULTI_REQUEST_CAP]]
    if not wanted:
        return JsonResponse({'status': 'no-moves', 'ignored': ignored},
                            status=400)
    if len(wanted) > MULTI_REQUEST_CAP:
        return JsonResponse({'status': 'too-many', 'cap': MULTI_REQUEST_CAP},
                            status=400)
    username = request.user.username
    if _account_queue_full(username):
        return _queue_full_response(username)
    # The route of the page, validated as the other buttons validate it:
    # every task inherits it plus its own move, so the notification reads in
    # the order the visitor played.  It also names the line the page is on,
    # and without one that line is the canonical lineage, as on the page.
    explicit = None
    raw_route = (request.POST.get('route') or '').strip()
    if raw_route:
        try:
            explicit = _validated_play_route(raw_route, key)
        except (PlayRouteError, PlayRouteConflict):
            explicit = None
    route = raw_route if explicit is not None else ''
    top, line, active_ucis = (explicit if explicit is not None
                              else _canonical_route(pos))
    on_line = set(_route_prefix_keys(top, line, active_ucis) or ())
    # One query for the moves that are already edges.  The keys of the rest
    # come from the store the page filled when it drew them (§ _child_keys).
    children = {edge.move_uci: edge.child for edge in
                Edge.objects.filter(parent=pos, move_uci__in=wanted)
                .select_related('child')}
    keys = _child_keys(pos, [uci for uci in wanted if uci not in children])
    keys.update((uci, child.key) for uci, child in children.items())
    ip = _client_ip(request)
    outcomes = []
    for index, uci in enumerate(wanted):
        if keys[uci] in on_line:
            outcomes.append((uci, 'blocked'))
            continue
        child = (children.get(uci)
                 or _materialise_child(pos, uci, complete_parent=False))
        # A chosen depth is a target, the ``only_if_missing`` of the API: a
        # move already searched that deep answers ``already-analyzed``, and
        # any other gets that rung and nothing above it.  Without a choice
        # each move climbs its own ladder, as from its own button.
        payload, _code = _queue_request(
            child, ip, requested_by=username, chosen=chosen,
            raw_route=f'{route},{uci}' if route else '', with_place=False,
            one_search=True, only_if_missing=chosen is not None)
        if payload['status'] == 'queue-full-account':
            outcomes.extend((rest, 'queue-full') for rest in wanted[index:])
            break
        outcomes.append((uci, payload['status']))
    _complete_parent(pos)
    counts = {}
    for _uci, status in outcomes:
        counts[status] = counts.get(status, 0) + 1
    if dropped:
        counts['illegal'] = len(dropped)
    # The audit receipt of a batch, under the kind the other batch button
    # writes so one query reads both doors, and hidden from the public feed
    # with it (§ FEED_HIDDEN_KINDS).
    DBEvent.objects.create(kind='BULK_REQUEST', payload={
        'ip': ip, 'key': pos.key, 'via': 'moves',
        'queued': counts.get('queued', 0), 'candidates': len(wanted)})
    left_out = counts.get('queue-full', 0)
    return JsonResponse({
        'status': 'partial' if left_out else 'done',
        'counts': counts,
        'moves': [{'uci': uci, 'status': status}
                  for uci, status in outcomes],
        'ignored': ignored,
        'left_out': left_out,
    })


# ---------------- API oficial de peticion ----------------

# La puerta programatica NO lleva tope horario (decision del propietario,
# 17-ago): la web tampoco lo tiene y mantener uno solo aqui era una asimetria
# que empujaba a la gente a scriptear el click en vez de usar la API.  Lo que
# gobierna a todo el mundo, por cualquier puerta, es el tope de peticiones
# encoladas por persona (§ REQUEST_QUEUE_MAX) y el reparto por cuenta del
# orden de servicio.  Cada llamada sigue dejando su recibo en ApiRequestLog.


def _api_request_identity(request):
    """Quien pide, por la API: ``(usuario, credenciales rotas)``.

    Sin campos de credenciales la llamada es ANONIMA y se sirve, igual que un
    click sin sesion.  Con credenciales, tienen que valer: mandarlas mal no se
    degrada a anonimo en silencio, porque quien las manda esta pidiendo que su
    peticion quede a su nombre — con su afinidad, su aviso y su sitio en el
    reparto — y servirsela sin nombre seria contestarle que si a otra cosa.
    """
    if not request.POST.get('username') and not request.POST.get('password'):
        return None, False
    user = _auth(request)
    return (None, True) if user is None else (user, False)


# WHAT A SCRIPT QUEUES WAITS BEHIND WHAT ITS PERSON CLICKS (jean_heibig, with
# torom and Eclipsia, 25-Nov-2026): one account, a crawler on the API and the
# same person clicking in the explorer, and the clicks should come first.
#
# Told apart by the door, which is told apart by how it authenticates.  The
# pages queue through ``request/``, ``request-unexplored/`` and
# ``request-moves/``: session views WITHOUT ``csrf_exempt``, so a POST only
# gets through with the CSRF token of a page the site served.  The script
# doors (``api/request``, ``api/request-children``) are ``csrf_exempt`` and
# never read the session cookie: the identity is the ``username``/``password``
# in the body (§ ``_api_request_identity``).  No page of the site calls them.
# So no request header or body field decides it, and nothing a client sends
# can make a page click background or a script call normal without saying so
# (``priority=normal``, below).
API_PRIORITIES = {'low': True, 'normal': False}
API_DEFAULT_PRIORITY = 'low'


def _request_priority(request):
    """``(background, refusal)`` for a script door's ``priority`` field.

    ``low`` (the default) queues a background request, served after the same
    account's requests from the pages; ``normal`` asks for the level of a
    click.  Only the order inside the account changes, never its share of
    the queue against other accounts (§ ``live_request.fair_share``).
    """
    raw = (request.POST.get('priority') or API_DEFAULT_PRIORITY)
    background = API_PRIORITIES.get(raw.strip().lower())
    if background is None:
        return None, JsonResponse(
            {'status': 'refused',
             'reason': 'priority must be low (the default) or normal'},
            status=400)
    return background, None


def _priority_word(task):
    """The ``priority`` a reply shows for a live request: its row's own."""
    return 'low' if task.background else 'normal'


def _api_request_task(pos, username, newest=False):
    """La fila viva de esta posicion y si ``username`` figura como respaldo.

    Lo que el que llama necesita saber de vuelta es cual es SU tarea y si su
    nombre quedo anotado: 'already-queued' a secas no distingue "ya la pediste
    tu" de "acabas de sumarte a la de otra persona", y esa diferencia es la que
    decide si va a sonarle la campana cuando el analisis aterrice.

    ``newest=True`` is for a ``queued`` answer: a deeper request on a
    position whose smaller search is already running is queued as the NEXT
    generation behind it (§ ``ingest._request_rung``), and the row this
    request created or promoted is that one, not the running one.
    """
    task = (AnalysisTask.objects
            .filter(position=pos, source=AnalysisTask.Source.USER,
                    state__in=(AnalysisTask.TState.PENDING,
                               AnalysisTask.TState.LEASED))
            .order_by(*(('-generation', '-id') if newest else ('id',)))
            .first())
    if task is None:
        return None, False
    backed = bool(username) and username in (task.also_requested_by or [])
    return task, backed


@csrf_exempt
def api_public_request(request):
    """API oficial para pedir analisis de una FEN. POST, respuesta JSON.

    Peticion de comunidad (Wolfram): "is there official API for requesting
    analysis".  Hasta hoy la respuesta honesta era "manda el mismo POST que
    manda la pagina", y eso no es una API: la ruta del explorador lleva la
    CLAVE INTERNA de la posicion en vez de una FEN, exige el token CSRF de una
    pagina abierta, y su cuerpo esta afinado para lo que el boton necesita
    pintar y no para lo que un programa necesita leer.

    EL CAMINO ES EL DEL CLICK, y no es una manera de hablar: el trabajo lo hace
    ``_queue_request``, la misma funcion que sirve al boton.  Mismo dedup por
    ip+posicion, misma escalera de presupuesto (128M -> 512M -> 2B, y despues
    las busquedas de debajo), mismo techo de cola, mismo registro de
    peticionarios que convierte la segunda peticion de una posicion en un
    respaldo con su aviso, y misma contabilidad por cuenta.  Esta puerta solo
    pone lo suyo: identidad, tope y recibo.

    LA IDENTIDAD VIAJA EN EL CUERPO Y LA COOKIE DE SESION NO SE MIRA.  Es la
    unica combinacion segura de las tres cosas que esto tiene que ser a la vez.
    Tiene que estar EXENTA de CSRF, porque un script no tiene pagina de la que
    sacar un token.  Tiene que poder ir A NOMBRE de una cuenta, porque la
    afinidad worker-peticionario, el aviso de vuelta y el reparto justo cuelgan
    de un nombre.  Y no puede ser explotable desde una pagina de terceros —
    que es exactamente lo que documentan al reves los endpoints vecinos:
    "sin csrf_exempt, porque exenta una pagina cualquiera podria gastarle la
    escalera a quien la visite con la sesion iniciada".  Aqui no se puede poner
    el token, asi que lo que se quita es la cookie: un navegador que POSTee
    aqui a espaldas de su usuario llega como ANONIMO, que es lo mismo que
    cualquiera podia conseguir con curl.  Las credenciales son las del worker
    (cuenta habilitada), que es como este sitio ya autentica a un cliente sin
    navegador.

    UNA FEN QUE EL ARBOL NO TIENE SE SIEMBRA, igual que el cajetin de posicion
    de la portada: es lo que el sitio ya hace con una posicion nueva, y un
    404 aqui obligaria a todo cliente a pasar antes por un formulario HTML
    para poder preguntar por su propia partida.  Nace como cualquier semilla —
    contadores a cero y sin camino a la raiz — y lo que la trabaja es la
    escalera de peticiones, exactamente igual.

    Campos del POST: ``fen`` (obligatoria), ``budget`` (peldano, opcional y
    solo para quien tiene derecho a elegirlo), ``username``/``password``
    (opcionales), ``only_if_missing`` (opcional), ``priority`` (opcional,
    ``low`` by default: § ``_request_priority``).

    ``only_if_missing=1`` is for scripts.  Without it this door is the click:
    asked again once the first search has landed, it buys the next rung.
    With it the budget is a target (the chosen rung, or the first one): if a
    search that ran already covers it the answer is ``already-analyzed`` and
    nothing is queued, and otherwise nothing above the target is queued
    (§ ``ingest._request_rung``).  Only this door reads it from the caller;
    the explorer button has no use for it, and the multi-select of the move
    list sets it itself whenever a depth is chosen (§ ``_request_moves``).

    ``budget=10000000000`` (``ingest.SUBTREE_REQUEST_NODES``) is the last stop
    of the depth slider: up to 78 searches of 128M below the position
    (§ ``ingest.request_subtree``), for the same accounts and with no
    confirmation, as the top value of this door never had one.  It asks for
    searches below the position and ``only_if_missing`` asks about the
    position itself, so the two together are refused for everybody.
    """
    if request.method != 'POST':
        return JsonResponse({'status': 'refused', 'reason': 'POST only'},
                            status=405)
    user, bad_credentials = _api_request_identity(request)
    if bad_credentials:
        # Ni recibo ni consumo de cupo: unas credenciales mal escritas no
        # pueden dejar a nadie fuera de su propia hora.
        return JsonResponse(
            {'status': 'refused', 'reason': 'bad credentials'}, status=403)
    username = user.username if user is not None else ''
    ip = _client_ip(request)
    try:
        fen = _parse_public_fen(request.POST.get('fen', ''))
    except PublicFenError as error:
        return JsonResponse({'status': 'refused', 'reason': str(error)},
                            status=400)
    except Exception:
        return JsonResponse(
            {'status': 'refused', 'reason': 'that FEN could not be read'},
            status=400)
    chosen, invalid = depth.chosen_rung_for(request.POST.get('budget'), user)
    if invalid:
        return JsonResponse(
            {'status': 'refused',
             'reason': ('budget must be one of the ladder rungs ('
                        + ', '.join(str(rung)
                                    for rung in ingest.REQUEST_BUDGET_LADDER)
                        + f') or {ingest.SUBTREE_REQUEST_NODES}, which '
                        f'queues up to {ingest.SUBTREE_TASK_CAP} searches '
                        f'of {ingest.SUBTREE_SEARCH_NODES} below the '
                        'position')},
            status=400)
    background, refusal = _request_priority(request)
    if refusal is not None:
        return refusal
    only_if_missing = request.POST.get('only_if_missing') in ('1', 'true')
    if only_if_missing and depth.asks_for_subtree(request.POST.get('budget')):
        # Refused on what was asked, not on who asked: for an account that
        # may not choose, the budget would be dropped, and answering that
        # differently would tell anyone who may choose and who may not.
        return JsonResponse(
            {'status': 'refused',
             'reason': (f'budget {ingest.SUBTREE_REQUEST_NODES} queues '
                        'searches below the position, and only_if_missing '
                        'asks about the position itself: send one or the '
                        'other')},
            status=400)
    key = logic.key_of(fen)
    seeded = False
    closed_below = []
    try:
        with atomic():
            pos = Position.objects.filter(key=key).first()
            if pos is None:
                pos, closed_below = ingest.get_or_create_position_linked(fen)
                seeded = True
                DBEvent.objects.create(kind='SEEDED', payload={
                    'key': pos.key, 'fen': pos.fen, 'ip': ip, 'via': 'api'})
            # El recibo se escribe por LLAMADA ATENDIDA, incluidas las que el
            # dedup rechaza: esas tambien recorren el arbol para decir que no,
            # y el bucle que hay que acotar es justamente el que pregunta lo
            # mismo mil veces.
            ApiRequestLog.objects.create(account=username, ip=ip)
        if closed_below:
            # A seeded FEN has no parent yet; the climb from it is the one a
            # click runs (§ ingest.settle_linked_children).  After the seed's
            # own transaction, so the receipt does not wait on it.
            ingest.settle_linked_children(pos)
        # The line the caller played to get here, a label for the queue and
        # the explorer link and nothing more (§ ``_api_moves_route``).  Read
        # after the seeding, so a FEN this call added is already a position
        # the line can end on.
        moves_sent = bool((request.POST.get('moves') or '').strip())
        route, moves_reason = ('', '')
        if moves_sent:
            route, moves_reason = _api_moves_route(
                request.POST.get('moves'), pos.key)
            moves_sent = bool(route or moves_reason)
        payload, status = _queue_request(
            pos, ip, requested_by=username, chosen=chosen,
            only_if_missing=only_if_missing,
            checked_route=route if moves_sent else None,
            background=background)
    except OperationalError as error:
        # Mismo trato que el click, y por lo mismo: bajo SQLite un submit
        # grande puede rechazar la subida a escritura, y ningun efecto quedo
        # comprometido, asi que reintentar es seguro.
        message = str(error).lower()
        if 'database is locked' not in message \
                and 'database table is locked' not in message:
            raise
        response = JsonResponse(
            {'status': 'refused', 'reason': 'server busy, retry'}, status=503)
        response['Retry-After'] = '2'
        return response

    task, backed = _api_request_task(pos, username)
    payload.update({
        'key': pos.key,
        'fen': pos.fen,
        'seeded': seeded,
        'task': None if task is None else task.id,
        'budget_nodes': None if task is None else task.budget_nodes,
        # Waiting in the queue, or already on an engine.  The status word is
        # 'already-queued' for both, and a script had to make a second call
        # to tell them apart ("api/request should behave this way", Eclipsia,
        # 11-Oct).  A field next to the status and not a new status word: a
        # client that matches on 'already-queued' keeps working.
        'task_state': None if task is None else (
            'searching' if task.state == AnalysisTask.TState.LEASED
            else 'waiting'),
        # The live request's own priority, which a normal request on the
        # same row may already have lifted (§ ``_request_priority``).
        'priority': None if task is None else _priority_word(task),
        # Un 'already-queued' con esto a True es "ya estaba pedida y tu nombre
        # quedo anotado en ella": te avisara cuando aterrice y tu espera cuenta
        # para adelantarla.
        'backed': backed,
    })
    if moves_sent:
        payload.update(_api_moves_outcome(payload, task, route, moves_reason))
    if payload['status'] in _REQUEST_REFUSALS:
        payload['reason'] = _REQUEST_REFUSALS[payload['status']]
    return _with_queue_full_retry(JsonResponse(payload, status=status))


def _api_moves_outcome(payload, task, route, reason):
    """What the reply says about ``moves``: ``{'moves': ...}`` or
    ``{'moves_ignored': reason}``.  Only when the caller sent a line, so a
    reply to a call without one keeps exactly the fields it always had.

    THE FIRST LINE STAYS.  A live request that already shows a line keeps
    it, whoever asks again and with whatever line: the label belongs to the
    request, and a queue row that changed its move order on every repeated
    call would be as unrecognisable as the canonical one.  A live request
    with no line yet takes this one, also when the call was answered
    ``already-requested`` (the caller's own request, asked again with the
    line this time) or joined a request already on an engine, which the
    purchase path leaves untouched.  Only the empty label is written, and
    nothing else on the row.
    """
    if reason:
        return {'moves_ignored': reason}
    if task is None:
        if payload.get('subtree'):
            # The searches below carry the line, one move longer each
            # (§ ``ingest._expand_frontier``).
            return {'moves': route}
        return {'moves_ignored': 'no request is waiting on this position, '
                                 'so there is nothing to label'}
    if payload.get('status') in ('queued', 'already-queued',
                                 'already-requested') and not task.route:
        if AnalysisTask.objects.filter(pk=task.pk, route='').update(
                route=route):
            task.route = route
    if task.route == route:
        return {'moves': route}
    return {'moves_ignored': 'this request already shows another line'}


# La frase que acompana a cada negativa que el camino comun puede devolver.
# El ``status`` sigue siendo el contrato — un cliente decide con el — y esto es
# para el humano que esta leyendo la respuesta con los ojos.
_REQUEST_REFUSALS = {
    'already-requested': 'this address already has a live request on this '
                         'position; wait for it to land',
    # El tope es TUYO, y la frase tiene que decirlo: con el techo global, quien
    # leia "the visitor queue is at its cap" se quedaba esperando a que la cola
    # de otro bajase.  Lo que hay que hacer es otra cosa — dejar que aterrice
    # lo tuyo, o vaciarlo (§ ``api_queue_clear``) — y sin esa frase no habia
    # forma de saberlo desde la API.
    'queue-full-account': 'you already have the maximum number of requests '
                          'waiting; let some land or clear your queue',
    'saturated': 'nothing left to buy here or below it',
}


# THE EXPLORER'S "ANALYSE ALL UNANALYSED" BUTTON, AS AN API CALL.
#
# Community request (Discord, Nov-2026): a script that wanted the button had
# to make one ``api/request`` call per move, twenty and more for one position.
# ``api/request-children`` takes the FEN and does it in one call.
#
# The selection is the button's: every move whose position nobody has searched
# yet (§ ``ingest.is_unexplored``), plus the legal moves that are not a node
# yet, which nobody can have searched either.  ONE PLY: it never walks below
# the children.  Every chosen move then takes the path of ``api/request``
# (§ ``_queue_request``): the same identity rules, budgets, deduplication,
# joining, per-account cap and receipts.  What the multi-select of the move
# list adds for a batch is added here the same way (§ ``_request_moves``): one
# search a move at most, a chosen budget as a target, a move that is not a node
# made exactly as following it would make it, a move re-entering the line
# skipped, and the batch stopping where the account's queue fills up.
CHILDREN_REQUEST_CAP = ingest.UNEXPLORED_CLICK_CAP


@csrf_exempt
def api_public_request_children(request):
    """Request every unanalysed move of a FEN in one call.  POST, JSON reply.

    Fields: ``fen`` (required), ``budget``, ``username``/``password`` and
    ``moves`` (alias ``route``), all with their meaning in ``api/request``.
    ``budget=10000000000`` asks for the searches below ONE position, so it is
    refused here for everybody.

    ``select`` (torom, Discord, Nov-2026) names the moves instead: those
    legal moves and no others, as the multi-select of the move list requests
    them (§ ``_selected_moves``, ``_request_children``), so a script makes one
    call per parent position.  Its own parameter is called ``moves`` there,
    but here ``moves`` already is the line of ``api/request``.

    The reply: ``status`` (``done``, ``partial`` when the account's queue
    filled up part way, ``nothing-to-do`` when no move is left unanalysed, or
    ``already-solved``); ``queued``, one entry per move a new request was made
    for; ``skipped``, one entry per other legal move with its ``reason``; and
    ``counts``.
    """
    if request.method != 'POST':
        return JsonResponse({'status': 'refused', 'reason': 'POST only'},
                            status=405)
    user, bad_credentials = _api_request_identity(request)
    if bad_credentials:
        return JsonResponse(
            {'status': 'refused', 'reason': 'bad credentials'}, status=403)
    try:
        fen = _parse_public_fen(request.POST.get('fen', ''))
    except PublicFenError as error:
        return JsonResponse({'status': 'refused', 'reason': str(error)},
                            status=400)
    except Exception:
        return JsonResponse(
            {'status': 'refused', 'reason': 'that FEN could not be read'},
            status=400)
    raw_budget = request.POST.get('budget')
    if depth.asks_for_subtree(raw_budget):
        # Refused on what was asked, not on who asked (§ api_public_request).
        return JsonResponse(
            {'status': 'refused',
             'reason': (f'budget {ingest.SUBTREE_REQUEST_NODES} queues '
                        'searches below one position; this endpoint queues '
                        'one search per move, at a rung of the ladder')},
            status=400)
    chosen, invalid = depth.chosen_rung_for(raw_budget, user)
    if invalid:
        return JsonResponse(
            {'status': 'refused',
             'reason': ('budget must be one of the ladder rungs ('
                        + ', '.join(str(rung)
                                    for rung in ingest.REQUEST_BUDGET_LADDER)
                        + ')')},
            status=400)
    background, refusal = _request_priority(request)
    if refusal is not None:
        return refusal
    selected, illegal, given = None, [], []
    if 'select' in request.POST:
        selected, illegal, given, refusal = _selected_moves(
            request.POST.getlist('select'), fen)
        if refusal is not None:
            return refusal
    # Read exactly as ``api/request`` reads it (§ api_public_request), and
    # for any account.  The budget it can be sent with is a rung, since the
    # subtree stop is refused above for everybody.
    only_if_missing = request.POST.get('only_if_missing') in ('1', 'true')
    try:
        return _request_children(request, fen, user, chosen,
                                 selected=selected, illegal=illegal,
                                 given=given,
                                 only_if_missing=only_if_missing,
                                 background=background)
    except OperationalError as error:
        # The answer of ``api/request``, and a retry is as safe: every move is
        # its own commit, and a move that went through comes back from the
        # retry as already requested or queued.
        message = str(error).lower()
        if 'database is locked' not in message \
                and 'database table is locked' not in message:
            raise
        response = JsonResponse(
            {'status': 'refused', 'reason': 'server busy, retry'}, status=503)
        response['Retry-After'] = '2'
        return response


def _selected_moves(values, fen):
    """``select`` read: ``(legal moves, illegal tokens, every token as it
    is echoed, in the order given, refusal or None)``.

    The move list of the explorer's multi-select (§ ``_request_moves``), sent
    by a script: UCI moves separated by commas or spaces, or the field
    repeated.  Deduplicated in the order given.  A token that is not a legal
    move of ``fen`` is not refused: it comes back in ``skipped`` as
    ``illegal`` and the legal ones go ahead, as the multi-select ignores it.
    Refused whole, as the multi-select refuses them: a list naming no move,
    one with no legal move at all, and more than ``MULTI_REQUEST_CAP`` legal
    moves.
    """
    tokens = [token.lower() for value in values
              for token in re.split(r'[\s,]+', value or '') if token]
    tokens = list(dict.fromkeys(tokens))
    if not tokens:
        return None, [], [], JsonResponse(
            {'status': 'refused', 'reason': 'select names no move'},
            status=400)
    legal = set(logic.legal_moves(fen))
    selected = [uci for uci in tokens if uci in legal]
    # Echoed cut to the length of a move and to the size of a call, as the
    # multi-select echoes them, so a junk list is not echoed whole.
    given = [token if token in legal else token[:8] for token in tokens]
    illegal = [token[:8] for token in tokens if token not in legal]
    if not selected:
        return None, illegal, given, JsonResponse(
            {'status': 'refused',
             'reason': 'none of the moves in select is legal in this position',
             'skipped': [{'move': token, 'key': None, 'reason': 'illegal'}
                         for token in illegal[:MULTI_REQUEST_CAP]]},
            status=400)
    if len(selected) > MULTI_REQUEST_CAP:
        return None, illegal, given, JsonResponse(
            {'status': 'refused',
             'reason': f'select names more than {MULTI_REQUEST_CAP} legal '
                       'moves; send them in several calls'},
            status=400)
    return selected, illegal, given, None


def _request_children(request, fen, user, chosen, selected=None, illegal=(),
                      given=(), only_if_missing=False, background=True):
    """The batch behind ``api_public_request_children``, once the call is
    known to be well formed.

    ``selected`` is the ``select`` list, legal moves only: those moves and no
    others, under the multi-select's rules (§ ``_request_moves``).  A move
    the caller NAMED is requested whatever it has had, as from its own button:
    the next rung, or the chosen budget as a target.  Every decision about
    what to buy is taken under the purchase's row lock
    (§ ``ingest._request_rung``), so a search landing while the batch runs
    is counted, not raced: with a budget it answers ``already-analyzed`` once
    it covers the target, and without one the rung bought is the one after
    it, exactly as a click at that moment would buy.  Without ``selected``
    the moves are the unexplored ones, as the button picks them."""
    named = selected is not None
    username = user.username if user is not None else ''
    ip = _client_ip(request)
    key = logic.key_of(fen)
    seeded = False
    closed_below = []
    with atomic():
        pos = Position.objects.filter(key=key).first()
        if pos is None:
            pos, closed_below = ingest.get_or_create_position_linked(fen)
            seeded = True
            DBEvent.objects.create(kind='SEEDED', payload={
                'key': pos.key, 'fen': pos.fen, 'ip': ip, 'via': 'api'})
        # One receipt per call, in the same log as ``api/request``.
        ApiRequestLog.objects.create(account=username, ip=ip)
    if closed_below:
        ingest.settle_linked_children(pos)
    reply = {'key': pos.key, 'fen': pos.fen, 'seeded': seeded}

    raw_moves = request.POST.get('moves')
    if raw_moves is None:
        raw_moves = request.POST.get('route')
    route, moves_reason = ('', '')
    if (raw_moves or '').strip():
        route, moves_reason = _api_moves_route(raw_moves, pos.key)
        if route and len(route.split(',')) >= API_MOVES_MAX_PLIES:
            # Each request is listed under the line plus its own move, and
            # that one more ply is past what the explorer can show.
            route, moves_reason = '', (
                f'the line is longer than {API_MOVES_MAX_PLIES - 1} plies, '
                'which leaves no room for the move of each request')
        if route:
            reply['moves'] = route
        elif moves_reason:
            reply['moves_ignored'] = moves_reason

    if pos.status != 'UNKNOWN':
        reply.update({'status': 'already-solved', 'queued': [], 'skipped': [],
                      'counts': {}})
        return JsonResponse(reply)
    if _account_queue_full(username):
        body, code = _queue_full_payload(username)
        reply.update(body)
        reply['reason'] = _REQUEST_REFUSALS[body['status']]
        return _with_queue_full_retry(JsonResponse(reply, status=code))

    # The line the request is on, to skip a move that re-enters it, as the
    # move list does: the caller's line when it was usable, else the tree's.
    explicit = None
    if route:
        try:
            explicit = _validated_play_route(route, pos.key)
        except (PlayRouteError, PlayRouteConflict):
            explicit = None
    top, line, active_ucis = (explicit if explicit is not None
                              else _canonical_route(pos))
    on_line = set(_route_prefix_keys(top, line, active_ucis) or ())
    on_line.add(pos.key)
    child_route_fits = bool(route)

    legal = list(logic.legal_moves(pos.fen))
    edges = {edge.move_uci: edge.child for edge in
             Edge.objects.filter(parent=pos, move_uci__in=legal)
             .select_related('child')}
    keys = _child_keys(pos, [uci for uci in legal if uci not in edges])
    keys.update((uci, child.key) for uci, child in edges.items())
    known = Position.objects.in_bulk(
        [keys[uci] for uci in legal if uci not in edges], field_name='key')

    queued, skipped = [], []
    candidates = []
    skipped.extend({'move': token, 'key': None, 'reason': 'illegal'}
                   for token in illegal[:MULTI_REQUEST_CAP])
    for uci in (selected if named else legal):
        child = edges.get(uci) or known.get(keys[uci])
        if keys[uci] in on_line:
            skipped.append({'move': uci, 'key': keys[uci],
                            'reason': 'blocked'})
            continue
        if named:
            # Asked for by name: searched or not, it is requested, and a
            # transposition is linked when its turn comes below, by the
            # same ``_materialise_child`` that makes a new node.
            candidates.append(uci)
            continue
        if (child is not None and uci not in edges
                and (child.status != 'UNKNOWN'
                     or not ingest.is_unexplored(child))):
            # A transposition: the position is in the tree, reached by
            # another move order, but this move was never followed from here.
            # Linked first, as following it would link it, so what that
            # position knows (a closure, a value) reaches this parent too.
            child = _materialise_child(pos, uci, complete_parent=False)
            edges[uci] = child
        if child is not None and child.status != 'UNKNOWN':
            skipped.append({'move': uci, 'key': child.key,
                            'reason': 'closed'})
        elif child is not None and not ingest.is_unexplored(child):
            skipped.append({'move': uci, 'key': child.key,
                            'reason': 'already-analyzed'})
        else:
            candidates.append(uci)

    for index, uci in enumerate(candidates):
        if len(queued) >= CHILDREN_REQUEST_CAP:
            # The button's cap counts what it bought, so a move already
            # waiting costs nothing and a second call reaches the rest.
            skipped.extend({'move': rest, 'key': keys[rest],
                            'reason': 'batch-cap'}
                           for rest in candidates[index:])
            break
        child = edges.get(uci)
        if child is None:
            # A move that is not a node yet, or a transposition never
            # followed from here: made or linked as following it would.
            child = _materialise_child(pos, uci, complete_parent=False)
        if child.status != 'UNKNOWN':
            # Closed already, or making the node discovered that the move
            # ends the game.
            skipped.append({'move': uci, 'key': child.key,
                            'reason': 'closed'})
            continue
        child_route = f'{route},{uci}' if child_route_fits else ''
        # ``only_unexplored``: a child the button's rule picked was picked
        # because nobody had searched it, and that is asked again under the
        # purchase's lock, so a search that landed since is skipped rather
        # than deepened.  A child the caller named is requested as named.
        # ``only_if_missing`` is the caller's flag of ``api/request``, and a
        # chosen budget sets it too, as the multi-select does: either way the
        # budget is a target (the chosen rung, or the first one).
        payload, _code = _queue_request(
            child, ip, requested_by=username, chosen=chosen,
            checked_route=child_route, with_place=False, one_search=True,
            only_if_missing=only_if_missing or chosen is not None,
            only_unexplored=not named, background=background)
        status = payload['status']
        if status == 'already-solved':
            status = 'closed'    # closed while the batch ran
            payload = dict(payload, status=status)
        if status == 'queue-full-account':
            skipped.extend({'move': rest, 'key': keys[rest],
                            'reason': 'queue-full-account'}
                           for rest in candidates[index:])
            break
        task, backed = _api_request_task(child, username,
                                         newest=status == 'queued')
        # The same task fields as ``api/request`` (§ its payload): which
        # search, how deep, and whether it waits or is already on an engine.
        task_fields = {
            'task': None if task is None else task.id,
            'budget_nodes': None if task is None else task.budget_nodes,
            'task_state': None if task is None else (
                'searching' if task.state == AnalysisTask.TState.LEASED
                else 'waiting'),
            'priority': None if task is None else _priority_word(task)}
        if status == 'queued':
            entry = {'move': uci, 'key': child.key, **task_fields}
            queued.append(entry)
        else:
            entry = {'move': uci, 'key': child.key, 'reason': status}
            if payload.get('completed_budget') is not None:
                # The search that covers the target, as ``api/request`` says.
                entry['completed_budget'] = payload['completed_budget']
            if status in ('already-queued', 'already-requested'):
                entry.update(task_fields)
            if status == 'already-queued':
                entry['backed'] = backed
            skipped.append(entry)
        if child_route and task is not None:
            # The label rules of ``api/request`` (§ ``_api_moves_outcome``):
            # a live request with no line yet takes this one, also on a
            # repeated call or when joining a request already on an engine,
            # and a line already there stays.
            entry.update(_api_moves_outcome(payload, task, child_route, ''))

    # The moves made or linked above may have completed the position's move
    # list; then it is marked expanded and closes now if its replies allow
    # (§ ``_complete_parent``), instead of waiting for its own search.
    _complete_parent(pos)

    # Skipped moves come back in the order of the request: the caller's list,
    # or the legal moves.
    order = {move: index for index, move in enumerate(
        given if named else legal)}
    skipped.sort(key=lambda entry: order.get(entry['move'], len(order)))
    counts = {'queued': len(queued)}
    for entry in skipped:
        counts[entry['reason']] = counts.get(entry['reason'], 0) + 1
    if named and len(illegal) > MULTI_REQUEST_CAP:
        counts['illegal'] = len(illegal)
    left_out = counts.get('queue-full-account', 0)
    DBEvent.objects.create(kind='BULK_REQUEST', payload={
        'ip': ip, 'key': pos.key,
        'via': 'api-children-select' if named else 'api-children',
        'queued': len(queued), 'candidates': len(candidates)})
    if left_out:
        status = 'partial'
    elif not candidates:
        status = 'nothing-to-do'
    else:
        status = 'done'
    reply.update({'status': status, 'queued': queued, 'skipped': skipped,
                  'counts': counts})
    return JsonResponse(reply)


# ---------------- paginas publicas ----------------

def _board_rows(fen):
    """Filas 8..1 de [(casilla, pieza)] para la plantilla SVG."""
    board = fen.split()[0]
    rows = []
    for rank_str in board.split('/'):
        row = []
        for ch in rank_str:
            if ch.isdigit():
                row.extend([''] * int(ch))
            else:
                row.append(ch)
        rows.append(row)
    return rows


def _piece_code(ch):
    if not ch:
        return ''
    color = 'w' if ch.isupper() else 'b'
    return color + ch.upper()


def _ctx_board(fen):
    rows = _board_rows(fen)
    out = []
    for r, row in enumerate(rows):
        rank = 8 - r
        out.append([(_piece_code(p), (r + c) % 2 == 1,
                     'abcdefgh'[c] + str(rank))
                    for c, p in enumerate(row)])
    return out


def _route_query(ucis, opening_anchor=None):
    """Canonical query suffix for validated route or signed opening state."""
    parts = []
    if ucis:
        parts.append('play=' + ','.join(ucis))
    if opening_anchor:
        parts.append(
            f'{OPENING_ANCHOR_PARAM}='
            + quote(opening_anchor, safe=''),
        )
    return '' if not parts else '?' + '&'.join(parts)


def _explore_url(key, ucis=None, opening_anchor=None):
    return (
        f'/atomicdb/explore/{key}/'
        + _route_query(ucis, opening_anchor)
    )


def _goto_url(key, uci, ucis=None, opening_anchor=None):
    return (
        f'/atomicdb/goto/{key}/{uci}/'
        + _route_query(ucis, opening_anchor)
    )


def _backed_source_url(key, ucis=None):
    """Enlace al caminante de la espina, con la ruta propia del que pincha.

    A diferencia de ``_explore_url``, una ruta VACIA tambien viaja: en la
    posicion inicial la historia del visitante es legitimamente de cero plies,
    y omitir el parametro haria que el destino cayese al linaje canonico en
    vez de extender lo que esa persona camino de verdad.  ``None`` (sin ruta
    validada, o ancla de desbordamiento) sigue siendo un enlace pelado.
    """
    base = f'/atomicdb/backed-source/{key}/'
    return base if ucis is None else base + '?play=' + ','.join(ucis)


def _borrowed_source_url(key, uci, ucis=None):
    """Link to the writer of a borrowed number: this position and its move.

    The row already carries both, so a table full of borrowed rows still costs
    no query; finding the writer is paid on the click (see borrowed_source).
    ``ucis`` is the visitor's route to THIS position, as in ``goto``, under
    the route rule of ``_backed_source_url``: an empty route travels too and
    ``None`` is a bare link.
    """
    base = f'/atomicdb/borrowed-source/{key}/{uci}/'
    return base if ucis is None else base + '?play=' + ','.join(ucis)


def _proven_line_end_url(key, ucis=None):
    """Enlace al final de la linea probada, con la ruta propia del que pincha.

    Misma regla de ruta que ``_backed_source_url``, y por lo mismo: una ruta
    VACIA tambien viaja, porque cero plies de historia es una historia
    legitima y omitirla mandaria al destino al linaje canonico.
    """
    base = f'/atomicdb/proven-line-end/{key}/'
    return base if ucis is None else base + '?play=' + ','.join(ucis)


def _signed_opening_anchor(target_key, match, route_ply):
    """Bind the last catalogued opening to one exact explorer target.

    The token is only an overflow continuation for a route that was already
    replayed and validated.  Names never come from the token: consumers load
    the signed opening key from the immutable catalogue again.
    """
    if match is None:
        return None
    opening_key = match.get('position_key')
    matched_ply = match.get('matched_ply')
    if (
        not isinstance(opening_key, str)
        or isinstance(matched_ply, bool)
        or not isinstance(matched_ply, int)
        or matched_ply < 0
        or isinstance(route_ply, bool)
        or not isinstance(route_ply, int)
        or route_ply < matched_ply
    ):
        return None
    exact = openings.lookup_key(opening_key, community_names.hidden_keys())
    if exact is None or exact.get('position_key') != opening_key:
        return None
    return signing.dumps(
        {
            'v': 1,
            'target': target_key,
            'opening': opening_key,
            'matched_ply': matched_ply,
            'route_ply': route_ply,
        },
        salt=OPENING_ANCHOR_SALT,
        compress=True,
    )


def _validated_opening_anchor(raw, target_key):
    """Return a catalog-backed opening match and route ply, or fail closed."""
    if (
        not isinstance(raw, str)
        or not raw
        or len(raw) > OPENING_ANCHOR_MAX_CHARS
    ):
        return None, None
    try:
        payload = signing.loads(raw, salt=OPENING_ANCHOR_SALT)
    except (signing.BadSignature, TypeError, ValueError):
        return None, None
    if (
        not isinstance(payload, dict)
        or set(payload) != {
            'v', 'target', 'opening', 'matched_ply', 'route_ply',
        }
        or payload.get('v') != 1
        or payload.get('target') != target_key
    ):
        return None, None
    opening_key = payload.get('opening')
    matched_ply = payload.get('matched_ply')
    route_ply = payload.get('route_ply')
    if (
        not isinstance(opening_key, str)
        or isinstance(matched_ply, bool)
        or not isinstance(matched_ply, int)
        or matched_ply < 0
        or isinstance(route_ply, bool)
        or not isinstance(route_ply, int)
        or route_ply < matched_ply
    ):
        return None, None
    # A name hidden since the anchor was signed no longer anchors anything.
    exact = openings.lookup_key(opening_key, community_names.hidden_keys())
    if exact is None or exact.get('position_key') != opening_key:
        return None, None
    match = dict(exact)
    match.update({
        'matched_ply': matched_ply,
        'current_key': target_key,
        'exact': opening_key == target_key,
    })
    return match, route_ply


def _route_prefix_keys(top, line, active_ucis):
    """Las claves de la ruta activa, ply a ply, o ``None`` si no cuadran.

    Las dos formas de llegar a una ruta activa la traen ya recorrida: la ruta
    ``play`` se valida jugada a jugada y guarda la clave de cada prefijo, y el
    linaje canonico sale de las aristas, que son pares (padre, clave del
    hijo).  Devolver esas claves es lo que le ahorra al catalogo de aperturas
    un segundo rejuego identico del mismo prefijo (§ ``openings``,
    ``match_line_keys_object``).

    ``None`` cuando la correspondencia no es exacta — un paso por ply desde la
    posicion de arriba — y entonces quien pregunta rejuega, como siempre.  No
    es un caso esperado: es la garantia de que un desajuste degrade a lo
    lento y no a lo incorrecto.
    """
    if active_ucis is None:
        return None
    keys = [top.key, *(step['key'] for step in line)]
    if len(keys) != len(active_ucis) + 1:
        return None
    return keys


def _navigation_opening(active_ucis, raw_anchor, target_key, *,
                        explicit_play=False, route_keys=None):
    """Resolve opening state and the route that navigation should propagate.

    An explicitly supplied and validated ``play`` route wins.  Otherwise a
    valid target-bound opening anchor wins over reconstructed lineage: the
    latter may be a shorter transposition and must not erase overflow state.

    ``route_keys`` is the already-replayed key of every prefix of
    ``active_ucis`` (§ :func:`_route_prefix_keys`).  With it the catalogue is
    read by key; without it the line is replayed, which is the same answer for
    one move generation and one position setup per ply.

    A hidden name reads as no name (§ ``community_names.hidden_keys``).
    """
    hidden = community_names.hidden_keys()

    def matched(ucis):
        if route_keys is not None:
            try:
                return openings.match_line_keys(route_keys, hidden)
            except openings.InvalidOpeningLine:
                pass
        try:
            return openings.match_line(ucis, hidden)
        except openings.InvalidOpeningLine:
            return None

    if explicit_play and active_ucis is not None:
        return matched(active_ucis), len(active_ucis), active_ucis
    anchored, route_ply = _validated_opening_anchor(raw_anchor, target_key)
    if anchored is not None:
        return anchored, route_ply, None
    if active_ucis is not None:
        return matched(active_ucis), len(active_ucis), active_ucis
    exact = openings.lookup_key(target_key, hidden)
    if exact is None:
        return None, None, None
    return exact, exact['matched_ply'], None


def _opening_after_move(current, child_key, child_ply):
    """Advance a trusted opening anchor by one already-validated legal move."""
    exact = openings.lookup_key(child_key, community_names.hidden_keys())
    if exact is not None:
        result = dict(exact)
        if child_ply is not None:
            result['matched_ply'] = child_ply
        result.update({'current_key': child_key, 'exact': True})
        return result
    if current is None:
        return None
    result = dict(current)
    result.update({'current_key': child_key, 'exact': False})
    return result


def _child_navigation_state(active_ucis, current_opening, route_ply,
                            child_key, move_uci):
    """Choose a bounded replay route or a signed overflow anchor for a child."""
    child_ply = None if route_ply is None else route_ply + 1
    child_opening = _opening_after_move(
        current_opening, child_key, child_ply)
    child_route = (
        None if active_ucis is None else [*active_ucis, move_uci]
    )
    if child_route is not None and len(child_route) <= PLAY_ROUTE_MAX_PLIES:
        return child_route, None
    anchor_ply = child_ply
    if anchor_ply is None and child_opening is not None:
        anchor_ply = child_opening.get('matched_ply')
    child_anchor = _signed_opening_anchor(
        child_key, child_opening, anchor_ply)
    return None, child_anchor


def _batched_sans(fen, ucis):
    """Los SAN de toda una linea en UNA llamada, o ``None`` si no se pudo.

    ``None`` no significa "ruta invalida": significa "esto hay que hacerlo
    ply a ply", y quien recibe ``None`` vuelve al bucle estricto.  Ese bucle
    es el que dice cual fue el ply malo, y esa frase es la que ve el
    visitante — el lote solo existe para que la ruta BUENA, que es el 99% de
    los casos, no pague tres generaciones de movimientos por ply.
    """
    if not ucis:
        return []
    import pyffish as pf

    try:
        sans = list(pf.get_san_moves('atomic', fen, ucis))
    except Exception:
        return None
    return sans if len(sans) == len(ucis) else None


def _validated_play_route(raw, target_key):
    """Return a read-only, startpos-rooted route or ``None``.

    ``play`` is deliberately a compact list of UCI tokens rather than trusted
    lineage.  Every move is replayed with the Atomic rules, the terminal key
    must be the requested page, and every prefix must already exist in
    AtomicDB.  This makes a GET incapable of materialising a route merely by
    naming one.
    """
    if raw is None:
        return None
    if len(raw) > PLAY_ROUTE_MAX_CHARS:
        raise PlayRouteError(PLAY_ROUTE_TOO_LONG)
    ucis = [] if raw == '' else raw.split(',')
    if len(ucis) > PLAY_ROUTE_MAX_PLIES:
        raise PlayRouteError(PLAY_ROUTE_TOO_LONG)
    for ply, uci in enumerate(ucis, start=1):
        if not PLAY_UCI_RE.fullmatch(uci):
            raise PlayRouteError(
                f'move path contains an invalid UCI token at ply {ply}')

    import pyffish as pf

    fen = logic.start_fen()
    prefix_keys = [logic.key_of(fen)]
    white = True
    line = []
    # UNA llamada parsea y avanza la linea entera y devuelve todos los SAN;
    # ``get_san_moves`` levanta ``Invalid move`` en cuanto un ply no es legal,
    # asi que el lote comprueba exactamente lo mismo que el bucle de abajo.
    # Cuando el lote no sirve — un ply ilegal, o un build de PyFFish que no
    # sabe hacerlo — se cae al camino de siempre, ply a ply, que es el que
    # sabe DECIR cual fallo y por que.
    sans = _batched_sans(fen, ucis)
    seen_keys = {prefix_keys[0]}
    for index, uci in enumerate(ucis):
        if sans is None:
            if uci not in logic.legal_moves(fen):
                raise PlayRouteError(
                    'move path contains an illegal Atomic move')
        try:
            san = sans[index] if sans is not None else pf.get_san(
                'atomic', fen, uci)
            fen = logic.apply_move(fen, uci)
        except Exception as exc:
            raise PlayRouteError(
                'move path could not be replayed under Atomic rules') from exc
        child_key = logic.key_of(fen)
        if child_key in seen_keys:
            # Reentrada: la ruta vuelve a una posicion por la que ya paso.
            # Repeticiones desactivadas (§ PlayRouteLoop): se trunca en el
            # PRIMER cruce — la jugada que cierra el bucle y todo lo que
            # venga detras se caen — y el llamante aterriza en la posicion
            # anterior al cruce con la historia limpia hasta ahi.
            raise PlayRouteLoop('move path repeats a position',
                                prefix_keys[index], ucis[:index])
        seen_keys.add(child_key)
        prefix_keys.append(child_key)
        line.append({
            'uci': uci, 'san': san, 'key': child_key, 'white': white,
        })
        white = not white

    if prefix_keys[-1] != target_key:
        raise PlayRouteConflict(
            'move path does not reach the requested position')
    positions = Position.objects.only('key', 'fen').in_bulk(prefix_keys)
    if any(key not in positions for key in prefix_keys):
        raise PlayRouteConflict(
            'move path is not fully materialized in AtomicDB')
    return positions[prefix_keys[0]], line, ucis


def _play_route_error_response(exc):
    response = HttpResponse(
        str(exc), status=exc.status_code, content_type='text/plain')
    response['Cache-Control'] = 'no-store'
    return response


def _deepest_materialized_landing(raw):
    """El prefijo materializado mas largo de una ruta ``play`` legal, o None.

    Para enlaces cuya posicion — o cuyos prefijos — AtomicDB aun no ha
    materializado: el PGN pegado ES una linea legal, y la respuesta util no
    es un 404 ni una pagina de error sino aterrizar donde el arbol llega de
    verdad, con la historia truncada ahi ("it should just build a tree from
    the pgn" — comunidad, 7-ago).  Construir de verdad seria dejar que un
    GET materializara rutas a base de nombrarlas, y esa puerta sigue cerrada
    a proposito (§ _validated_play_route); desde el aterrizaje, cada /goto/
    ya crea un nodo por click, que es la tasa de siempre.

    Devuelve ``(key, ucis_truncados)`` o ``None`` si la ruta no es una linea
    Atomic legal desde la posicion inicial.  La posicion inicial esta
    siempre materializada, asi que una ruta legal siempre aterriza.
    """
    if not raw or len(raw) > PLAY_ROUTE_MAX_CHARS:
        return None
    ucis = raw.split(',')
    if len(ucis) > PLAY_ROUTE_MAX_PLIES or any(
            not PLAY_UCI_RE.fullmatch(uci) for uci in ucis):
        return None
    fen = logic.start_fen()
    prefix_keys = [logic.key_of(fen)]
    for uci in ucis:
        if uci not in logic.legal_moves(fen):
            return None
        try:
            fen = logic.apply_move(fen, uci)
        except Exception:
            return None
        prefix_keys.append(logic.key_of(fen))
    known = set(Position.objects.filter(key__in=prefix_keys)
                .values_list('key', flat=True))
    depth = 0
    for index, key in enumerate(prefix_keys):
        if key not in known:
            break
        depth = index
    return prefix_keys[depth], ucis[:depth]


def _canonical_route(pos):
    """Fallback lineage plus a replayable route when startpos was reached."""
    top, line = _line_to_root(pos)
    if top.fen != logic.start_fen():
        return top, line, None
    return top, line, [step['uci'] for step in line]


def _materialise_child(pos, uci, complete_parent=True):
    """The node ``uci`` leads to from ``pos``, made with its edge if missing.

    THE ONE WAY A CLICK MAKES A NODE.  Following a move (``goto``) and
    requesting it from the move list (``api_request_moves``) both come here,
    so a move requested before anybody followed it is born exactly as the
    click would have made it: same owner, same edge, same discovery of a
    terminal.  ``uci`` has to be a legal move of ``pos`` that does not
    re-enter the caller's line; both callers check that before they call.

    A new edge can complete ``pos``'s move list, and then ``pos`` is marked
    expanded (§ ``ingest.mark_expanded_if_complete``) and climbed, so it
    closes at once when its children allow.  A batch that makes several
    edges of the same ``pos`` passes ``complete_parent=False`` and asks once
    at the end (§ ``_complete_parent``).
    """
    # Misma herencia que en ``ingest.expand``: un nodo que nace de un click
    # bajo una linea de campana es de esa campana.  Por ``campaign_id``, que
    # es lo unico que hace falta y no cuesta una consulta a ``Campaign``.
    child, closed_below = ingest.get_or_create_position_linked(
        logic.apply_move(pos.fen, uci), campaign_id=pos.campaign_id)
    _edge, made = Edge.objects.get_or_create(parent=pos, move_uci=uci,
                                             defaults={'child': child})
    completed = (complete_parent and made
                 and ingest.mark_expanded_if_complete(pos))
    if closed_below:
        # The node was born now and some of the children it was linked to
        # (§ ingest.link_existing_children) are closed.  The climb starts at
        # the node and re-reads ``pos`` on the way, so it also does what the
        # branch below would do if the node closes.
        ingest.settle_linked_children(child, [pos.key])
    elif child.status != 'UNKNOWN' or completed:
        # Navegar puede DESCUBRIR un terminal (Bxe7 que explota al rey es
        # mate en 1 nada mas crear la arista).  Sin esta cascada el padre
        # seguia diciendo UNSOLVED +302 con un hijo WHITE_WIN TERMINAL en la
        # tabla hasta que algun analisis ajeno tocara la familia — el
        # "delay" que reporto la comunidad (29-jul).  El descubridor paga
        # las cuatro consultas de su hallazgo.
        ingest.backup_cascade([pos.key])
        ingest.backup_backed_evals([pos.key])
    if child.priority <= ingest.DEAD / 2:
        child.priority = 0.0   # ruta nueva: revive de la lapida
        child.save(update_fields=['priority'])
    return child


def _complete_parent(pos):
    """The end of a batch of moves of ``pos``: when ``pos`` now has an edge on
    every legal move, mark it expanded and climb from it.

    Asked once per batch instead of once per ``_materialise_child``, and
    asked even when the batch made no edge, so a node whose move list was
    already complete before the click is marked too.  Costs one movegen and
    one indexed read when it marks nothing.
    """
    if ingest.mark_expanded_if_complete(pos):
        ingest.settle_linked_children(pos)


def goto(request, key, uci):
    """Navegacion jugando: valida la jugada, crea/encuentra el hijo y salta."""
    try:
        pos = Position.objects.get(key=key)
    except Position.DoesNotExist:
        return redirect('/atomicdb/')
    raw_play = request.GET.get('play')
    board_anchor = None
    if (
        isinstance(raw_play, str)
        and raw_play.startswith(OPENING_ANCHOR_PLAY_PREFIX)
    ):
        board_anchor = raw_play[len(OPENING_ANCHOR_PLAY_PREFIX):]
        raw_play = None
    try:
        route = _validated_play_route(raw_play, key)
    except PlayRouteLoop as exc:
        # Ruta entrante con reentrada: aterriza en el primer cruce, truncada
        # (§ PlayRouteLoop).  La jugada pedida se pierde a proposito — venia
        # montada sobre una historia que ya no existe.
        response = redirect(_explore_url(exc.end_key, exc.ucis))
        response['Cache-Control'] = 'no-store'
        return response
    except PlayRouteError as exc:
        return _play_route_error_response(exc)
    if route is None:
        top, line, active_ucis = _canonical_route(pos)
    else:
        top, line, active_ucis = route
    current_opening, route_ply, active_ucis = _navigation_opening(
        active_ucis,
        request.GET.get(OPENING_ANCHOR_PARAM) or board_anchor,
        pos.key,
        explicit_play=route is not None,
        route_keys=_route_prefix_keys(top, line, active_ucis),
    )
    current_anchor = (
        None if active_ucis is not None
        else _signed_opening_anchor(pos.key, current_opening, route_ply)
    )
    if uci not in logic.legal_moves(pos.fen):
        return redirect(_explore_url(key, active_ucis, current_anchor))
    route_keys = _route_prefix_keys(top, line, active_ucis)
    if route_keys is not None:
        looped = logic.key_of(logic.apply_move(pos.fen, uci))
        if looped in route_keys:
            # REPETICION: la jugada vuelve a una posicion de la propia linea.
            # No se navega (propietario, 6-ago; invariante 6): se aterriza en
            # AQUELLA posicion con su historia — rebobinar, no reentrar — y
            # sin efectos: ni arista nueva ni lapida revivida, cero
            # escrituras.  Es la guardia del servidor detras del bloqueo de
            # la tabla: un enlace viejo o construido a mano acaba aqui.
            at = route_keys.index(looped)
            response = redirect(_explore_url(looped, active_ucis[:at]))
            response['Cache-Control'] = 'no-store'
            return response
    child = _materialise_child(pos, uci)
    child_route, child_anchor = _child_navigation_state(
        active_ucis, current_opening, route_ply, child.key, uci)
    return redirect(_explore_url(child.key, child_route, child_anchor))


def _jump_landing_url(key, ucis, outcome):
    """Explore URL of a landing, carrying what the walk could not finish.

    The jumps of the explorer share this so that a chain that closed on
    itself and a chain that broke read the same on arrival whichever control
    was clicked.  A completed walk lands with no extra parameter: there is
    nothing to explain.
    """
    url = _explore_url(key, ucis)
    param = JUMP_OUTCOME_PARAM.get(outcome)
    if param:
        url += ('&' if '?' in url else '?') + param + '=1'
    return url


# How far the walk below goes down.  It used to be ingest.BACKED_MAX_PLIES,
# what ONE ascent climbs, on the belief that no spine could be longer.  The
# main line is (27-Oct-2026: 63 to 66 plies below the start position), and
# its values climb on past a cut (ingest.carry_cut_ascents), so the chip of
# the start position landed a ply or two short of the origin and called the
# chain broken.  A distance past BACKED_ECHO_PLIES is an echo, not a value
# (see ingest), so that is as far as a legitimate spine reaches.
BACKED_SPINE_MAX_PLIES = ingest.BACKED_ECHO_PLIES


def _walk_backed_spine(pos):
    """Baja por la espina de soporte hasta donde NACE el valor respaldado.

    Devuelve ``(origen, ucis_caminados, resultado)``, con el MISMO tercer valor
    que el paseo de la linea probada (§ ``_walk_proven_line``): cadena vacia
    cuando se llego al final de la cadena, ``JUMP_REPETITION`` cuando se cerro
    sobre si misma y ``JUMP_INCOMPLETE`` cuando se rompio antes de acabarse.
    El valor de un nodo respaldado no es suyo: se lo presta ``backed_move``, y
    ese hijo puede a su vez estar prestandolo.  Bajar a mano esa cadena es lo
    que este paseo ahorra.

    PARADAS QUE SON UNA LLEGADA, todas ellas "este nodo ES el origen":
      * ``status != UNKNOWN``: el valor viene de un cierre PROBADO, y por
        debajo de una prueba no hay nada que buscar.
      * sin ``backed_move``, o ``backed_eval`` a None: no hay espina.
      * ``backed_eval == eval_cp``: la busqueda propia del nodo ancla el
        valor; el respaldo solo coincide con lo que el motor ya dijo aqui.

    PARADAS QUE NO SON UNA LLEGADA, y por eso viajan etiquetadas:
      * la arista ``backed_move`` no existe (respaldo mas viejo que el grafo).
        A diferencia de la linea probada, aqui no hay nada que materializar:
        ``backed_move`` es el soporte de un numero, no un ply demostrado, y
        crear esa arista seria inventarse el grafo que sostenia el valor.
      * el hijo ya estaba visitado: el DAG transpone y un ciclo colgaria esto.
        Una espina que vuelve sobre sus pasos no tiene origen que enseñar,
        tiene una REPETICION, el mismo ciclo que el respaldo marca al subir y
        valora como tablas (§ ``ingest._draw_cycling_children``,
        ``_backed_for``).
      * the cap of ``BACKED_SPINE_MAX_PLIES``: a spine longer than any
        distance a value may legitimately carry is the chain saying
        something odd.

    Una consulta por paso como mucho.  Es un GET esporadico de un click
    humano, no algo que se pague al pintar una tabla.
    """
    node, walked, seen = pos, [], {pos.key}
    for _ in range(BACKED_SPINE_MAX_PLIES):
        if node.status != 'UNKNOWN':
            return node, walked, ''
        if not node.backed_move or node.backed_eval is None:
            return node, walked, ''
        if node.backed_eval == node.eval_cp:
            return node, walked, ''
        edge = (Edge.objects.select_related('child')
                .filter(parent=node, move_uci=node.backed_move).first())
        if edge is None:
            # El respaldo es mas viejo que el grafo que lo sostenia: se
            # aterriza donde el paseo llego, DICIENDOLO.  Callarlo dejaba al
            # visitante en un nodo cualquiera con cara de fuente.
            return node, walked, JUMP_INCOMPLETE
        if edge.child.key in seen:
            return node, walked, JUMP_REPETITION
        seen.add(edge.child.key)
        walked.append(node.backed_move)
        node = edge.child
    # El tope corto el descenso con la espina todavia viva: tampoco es un
    # origen, y el destino lo dice igual que las otras dos paradas raras.
    return node, walked, JUMP_INCOMPLETE


def backed_source(request, key):
    """Salta al ply donde NACE el valor respaldado de esta posicion.

    Un GET puro: lee, redirige y no escribe nada — ni siquiera marca avisos
    como vistos, porque de eso ya se encarga el ``explore`` de destino.

    La ruta declarada en ``?play=`` se revalida entera contra la posicion DE
    PARTIDA, igual que en ``api_request``: un enlace no puede materializar una
    historia con solo nombrarla.  Si vale, el destino la recibe extendida con
    los ucis de la espina y el visitante aterriza con SU partida, no con un
    linaje canonico reconstruido.  Si no vale (o no viene), redirect pelado.
    """
    try:
        pos = Position.objects.get(key=key)
    except Position.DoesNotExist:
        return render(request, 'atomicdb/missing.html', status=404)
    try:
        route = _validated_play_route(request.GET.get('play'), pos.key)
    except PlayRouteError:
        route = None
    origin, walked, outcome = _walk_backed_spine(pos)
    ucis = None
    if route is not None:
        _top, _line, play_ucis = route
        ucis = [*play_ucis, *walked]
    # El destino revalida la ruta y RECHAZA la que se pase de largo.  Una
    # espina profunda bajo una partida larga puede desbordar el tope, y
    # entonces el enlace propio serviria una pagina de error: mejor llegar sin
    # historia que no llegar.
    if ucis is not None and len(ucis) > PLAY_ROUTE_MAX_PLIES:
        ucis = None
    response = redirect(_jump_landing_url(origin.key, ucis, outcome))
    # El origen se mueve en cuanto cae analisis nuevo bajo esta posicion: este
    # 302 no es cacheable por nadie.
    response['Cache-Control'] = 'no-store'
    return response


# EL OTRO SALTO DE ESTA PAGINA, y por que no es el de arriba.
# ``backed_source`` baja hasta donde NACE un numero abierto y por eso se para
# en cuanto encuentra algo probado: debajo de una prueba no hay busqueda que
# perseguir.  Una posicion CERRADA tiene la pregunta contraria — no de donde
# sale el valor, sino donde acaba la linea que lo demuestra — y esa la
# contesta este paseo.
# Peticion de Eclipsia en #suggestions: "something clickable to immediately
# take you to the terminal position".
#
# Tope: el MISMO con el que se guardo la linea (``ingest.WON_LINE_MAX_PLIES``),
# leido de alli y no copiado, para que ninguna linea legitima pueda quedarse a
# medio recorrer si ese numero se mueve.
PROVEN_LINE_MAX_PLIES = ingest.WON_LINE_MAX_PLIES


def _proven_next_move(pos):
    """Con que jugada arranca la linea probada de esta posicion, o ``''``.

    La linea GUARDADA manda cuando existe: es literalmente lo que el
    explorador imprime bajo el veredicto, y un salto que acabase en otro
    sitio contradiria a la pagina desde la que se pincha.  Un cierre MINIMAX
    no guarda linea, solo el testigo de cada nodo, y ahi ese testigo es el
    arranque.

    ``best_move`` de un nodo ABIERTO es una heuristica, no un testigo, asi
    que una posicion sin cerrar no arranca ninguna linea probada.
    """
    if pos.status == 'UNKNOWN':
        return ''
    line = (pos.won_line or '').split()
    return line[0] if line else (pos.best_move or '')


def _walk_proven_line(pos, materialise=False):
    """Walk the proven line of a closed position down to its last node.

    Returns ``(final, walked_ucis, outcome)``, where ``outcome`` is ``''``
    when the line was walked to its end, ``JUMP_REPETITION`` when it closed
    back on a position already crossed, and ``JUMP_INCOMPLETE`` when the
    chain broke before the line ran out.

    WHY A MISSING EDGE IS NOT A STOP, which is the bug this walk was reported
    with.  A closure records its winning line as TEXT; the chain of positions
    it names becomes a real tree only when ``ingest.materialise_won_line``
    runs, and closures older than that helper (or nodes where a visitor
    clicked the first winning move by hand and nothing else) have the first
    ply in the tree and nothing below it.  Following edges, the walk landed
    one ply in and stopped: on a mate in two you were dropped on the position
    before the mate, which is exactly what Eclipsia reported with the line
    "Bd7 Bxd7#" printed beside the chip.  The line is proven, so the plies it
    names are not a guess and materialising them invents nothing: the same
    helper that the closure path already calls is asked for the chain, once
    per line and bounded by its own ply cap, and the walk carries on.

    Materialising is for the CLICK only.  A page render never writes, so the
    default is off and a read-only walk still stops where the tree does.

    THE REAL STOPS, all of them "the proof ends here":
      * the stored line ran out, or the node declares no continuation.  A
        stored line is the line the page prints beside the chip, so its end
        is the end of the trip: walking past it would land the visitor
        somewhere the page never mentioned.
      * the witness no longer replays, so not even materialising produces
        the ply (``materialise_won_line`` cuts at the first illegal move).
      * the walk comes back to a position it already crossed: the DAG
        transposes and a cycle would hang this.

    One statement per ply, and only on the click: the page that offers the
    jump pays nothing for it (see ``explore``, ``proven_end_url``).
    """
    if pos.status == 'UNKNOWN':
        # Un nodo ABIERTO puede llevar ``won_line`` puesta: es el testigo
        # REFUTADO que guarda ``proof='DISPUTED'``.  Recorrerlo seria pasear
        # una linea que el propio sistema ya declaro falsa, asi que aqui no
        # hay nada probado que seguir ni con la URL escrita a mano.
        return pos, [], ''
    node, walked, seen = pos, [], {pos.key}
    line = (pos.won_line or '').split()
    # Which nodes have already been asked for their chain.  One call per
    # stored line: the helper builds the WHOLE chain in one go, so asking the
    # same node twice would only repeat the work of the first call.
    built = set()
    for step in range(PROVEN_LINE_MAX_PLIES):
        if line:
            # The root's stored line is being followed, so the node that owns
            # it is the root: its chain is what has to exist.
            uci, owner = (line[step] if step < len(line) else ''), pos
        else:
            # Node by node down a witness chain.  A node that carries its own
            # stored line owns it from here on.
            uci = _proven_next_move(node)
            owner = node if (node.won_line or '').split() else None
        if not uci:
            return node, walked, ''
        edge = (Edge.objects.select_related('child')
                .filter(parent=node, move_uci=uci).first())
        if (edge is None and materialise and owner is not None
                and owner.key not in built):
            built.add(owner.key)
            closed = ingest.materialise_won_line(owner)['closed_keys']
            if closed:
                # A chain node closed here may hang from other parents too.
                ingest.backup_cascade(closed)
                ingest.backup_backed_evals(closed)
            edge = (Edge.objects.select_related('child')
                    .filter(parent=node, move_uci=uci).first())
        if edge is None:
            return node, walked, JUMP_INCOMPLETE
        if edge.child.key in seen:
            return node, walked, JUMP_REPETITION
        seen.add(edge.child.key)
        walked.append(uci)
        node = edge.child
    # The cap cut the walk.  A stored line consumed to its last ply is a
    # finished trip even when its length is exactly the cap; anything else
    # here is a witness chain that was still going.
    if line and len(walked) >= len(line):
        return node, walked, ''
    return node, walked, JUMP_INCOMPLETE


def proven_line_end(request, key):
    """Salta al final de la linea probada que esta posicion ensena.

    Lo que este click escribe, y por que puede.  Una linea ganadora se guarda
    como TEXTO y solo se vuelve arbol cuando ``ingest.materialise_won_line``
    la recorre, asi que las lineas mas viejas que ese ayudante llegan aqui a
    medio materializar y el paseo se plantaba en el primer ply que faltaba —
    en un mate en dos, justo antes del mate.  Los plies de una linea PROBADA
    no son una conjetura: son lo que el cierre ya afirma, y crearlos no
    inventa nada.  Se pide la cadena al mismo ayudante del cierre, acotada por
    su propio tope, y es lo unico que este GET escribe; el ``goto`` de al lado
    lleva creando una arista por click desde siempre.

    La ruta de ``?play=`` se revalida entera contra la posicion DE PARTIDA y
    el destino la recibe extendida con los plies caminados, para que el
    visitante aterrice con SU partida y no con un linaje reconstruido.
    """
    try:
        pos = Position.objects.get(key=key)
    except Position.DoesNotExist:
        return render(request, 'atomicdb/missing.html', status=404)
    try:
        route = _validated_play_route(request.GET.get('play'), pos.key)
    except PlayRouteError:
        route = None
    end, walked, outcome = _walk_proven_line(pos, materialise=True)
    ucis = None
    if route is not None:
        _top, _line, play_ucis = route
        ucis = [*play_ucis, *walked]
    # El destino RECHAZA la ruta que se pasa de largo, y una linea de mate
    # larga bajo una partida larga desborda: mejor llegar sin historia que
    # servir una pagina de error desde el propio enlace de la casa.
    if ucis is not None and len(ucis) > PLAY_ROUTE_MAX_PLIES:
        ucis = None
    response = redirect(_jump_landing_url(end.key, ucis, outcome))
    # El final se mueve en cuanto se certifica una linea mas corta o se
    # materializa un ply que faltaba: este 302 no lo cachea nadie.
    response['Cache-Control'] = 'no-store'
    return response


# THE JUMP BEHIND A BORROWED ROW (see _own_line_values), and why it walks no
# chain.  The position a move leads to keeps one number, the last one any
# search wrote into it, and a pass writes into every child its lines name
# exactly the value of the line (see ingest._seed_child_eval).  A borrowed
# number was written that way by ANOTHER parent of that position, which
# reaches it by a different move order, so its writer is one ply up and to
# the side, not somewhere below.  The row cannot tell which parent without
# reading them, and the page pays no query for it; the click does.  Asked for
# by the community's main user on Discord, about the live chip: use it "as a
# button to get to the position that gave that walked value".


def _borrowed_number_writer(edge):
    """The position whose search wrote the number of the child of ``edge``.

    Returns ``(position, outcome)``, with the outcomes of the other jumps
    (see _jump_landing_url).  The writer is the OTHER parent of the child
    whose stored engine lines, current or earlier wider pass alike, give its
    move into the child exactly the child's current number: White-POV, the
    value the row shows, read the way _own_line_values reads this
    position's own lines, because a seed copies its line's value verbatim.
    When several do, the search that spent the most nodes wins, and the key
    settles a tie so the jump always lands in the same place.

    No such parent leaves the trail cold: the number may come from a pass of
    this very position whose lines are not kept, or from no line at all.
    The jump then lands on the child, labelled as a chain that did not reach
    its origin.

    A child whose number is its own (a proof, a search of it, or a backing
    with search under it) borrowed nothing, yet a page painted before the
    move was searched still offers the jump.  The child is the origin then,
    and the jump lands there plainly.

    One statement whatever the number of parents: their lines come with
    their edges.
    """
    child = edge.child
    if child.status != 'UNKNOWN' or not _walked_value(child):
        return child, ''
    value = ingest.best_known_eval(child)
    others = (Edge.objects.filter(child_id=child.key)
              .exclude(parent_id=edge.parent_id)
              .select_related('parent')
              .only('move_uci', 'parent__last_analysis',
                    'parent__nodes_invested'))
    writers = [other.parent for other in others
               if value in _own_line_values(other.parent).get(
                   other.move_uci, ())]
    if not writers:
        return child, JUMP_INCOMPLETE
    return min(writers, key=lambda writer: (-(writer.nodes_invested or 0),
                                            writer.key)), ''


def borrowed_source(request, key, uci):
    """Jumps from a borrowed row to the position whose search wrote it.

    A pure GET, like ``backed_source``: it reads, redirects and writes
    nothing, and answers no other method.  The row's link names this
    position and the move, which is all a table can carry without a query
    (see _borrowed_source_url); the work happens here, in two statements at
    most, three with a route to check (see _borrowed_number_writer).  A 404
    when the position is unknown or the move is not one of its edges.

    The writer reaches the child by another move order, so the visitor's
    route does not lead there and that landing is bare.  A landing on the
    child itself takes the route in ``?play=``, revalidated against THIS
    position and extended by the move, as ``goto`` would; one that does not
    validate, or no longer fits, is dropped.
    """
    if request.method not in ('GET', 'HEAD'):
        return HttpResponseNotAllowed(['GET', 'HEAD'])
    edge = (Edge.objects.select_related('child')
            .filter(parent_id=key, move_uci=uci).first())
    if edge is None:
        return render(request, 'atomicdb/missing.html', status=404)
    writer, outcome = _borrowed_number_writer(edge)
    ucis = None
    if writer.key == edge.child_id:
        try:
            route = _validated_play_route(request.GET.get('play'), key)
        except PlayRouteError:
            route = None
        if route is not None:
            _top, _line, play_ucis = route
            ucis = [*play_ucis, uci]
        if ucis is not None and len(ucis) > PLAY_ROUTE_MAX_PLIES:
            ucis = None
    response = redirect(_jump_landing_url(writer.key, ucis, outcome))
    # Any pass that lands on a parent of the child can write a new number,
    # and with it a new writer: this 302 is not cacheable by anybody.
    response['Cache-Control'] = 'no-store'
    return response


# A truncated breadcrumb keeps its HEAD and its TAIL, with the ellipsis in the
# middle: the head is what identifies the opening ("1. Nf3 f6 2. Nc3") and the
# tail is what says where you are now.  Dropping the head was the bug — it
# produced "… d4 Bc4 Bg7 d3" and left the reader with no idea which line that
# was.
SAN_HEAD_PLIES = 6
SAN_TAIL_PLIES = 8


def _format_san_line(top, line, max_plies=16, keep_head=False):
    """Numbered SAN breadcrumb from the root ("1. Nf3 f6 …").

    THE LINE ALWAYS STARTS AT THE ROOT when the walk reached it.  When it is
    too long, the ellipsis goes in the MIDDLE.

    When the reverse walk could NOT reach the root inside its budget, the
    canonical FEN does not record the absolute ply, so numbering the fragment
    would be inventing a "1..." that may be false.  It says so instead of
    printing a mute tail: a labelled fragment is honest, an unlabelled one
    reads like a bug — and it was reported as one.
    """
    if not line:
        return '' if top.fen == logic.start_fen() else '…'
    from_start = top.fen == logic.start_fen()

    if not from_start:
        # Two different reasons the walk did not reach the root, and only one
        # of them is the reported bug.
        #
        # It ran out of BUDGET — plies, or the node ceiling inside a
        # transposition-heavy component (the walk marks that itself): the
        # line really is deeper than what the walk could cross, and a bare
        # tail reads as broken.  Say how deep it is.
        if (len(line) >= LINEAGE_SEARCH_MAX_PLIES
                or getattr(top, 'lineage_capped', False)):
            tail = ' '.join(st['san'] for st in line[-4:])
            return f'deep line, ply ≥{len(line)} · … {tail}'
        # Or it ran out of ANCESTORS: a short fragment whose link to the root
        # is genuinely missing (a FEN someone pasted, an edge never
        # materialised).  That is not depth and must not claim to be; the page
        # already says "lineage unavailable" beside it.
        return '… ' + ' '.join(st['san'] for st in line)

    parts = []
    n = 1
    for i, st in enumerate(line):
        if st['white']:
            parts.append(f"{n}. {st['san']}")
        else:
            parts.append(f"{n}... {st['san']}" if i == 0 else st['san'])
            n += 1

    if len(parts) <= max_plies:
        return ' '.join(parts)
    if keep_head:
        return ' '.join(parts[:max_plies]) + ' …'
    # Presupuestos cortos (previews de portada): reparto equilibrado.  Con el
    # reparto fijo 6+8, un preview de 10 dejaba UN ply de cabeza; y cortar
    # solo por el final hacia que posiciones distintas de la misma linea
    # profunda pintaran labels IDENTICOS — un worker avanzando por la linea
    # parecia encallado en la misma tarea (incidente 29-jul).
    head = min(SAN_HEAD_PLIES, max(2, (max_plies - 1) // 2))
    tail = max(1, max_plies - head - 1)
    return ' '.join(parts[:head]) + ' … ' + ' '.join(parts[-tail:])


def _walk_lines_to_root(keys, max_plies=LINEAGE_SEARCH_MAX_PLIES):
    """Breadcrumbs from startpos: real-parent pointers first, BFS last.

    With ``ATOMICDB_REAL_PARENT_READ`` on, the keys whose pointer walk
    (stored real parent, else the oldest incoming edge) reaches the root in
    budget are answered from it, in one recursive query per batch
    (§ atomicdb.real_parent).  Everything else, and everything with the flag
    off, goes through the reverse BFS exactly as before.
    """
    keys = list(dict.fromkeys(key for key in keys if key))
    result = {}
    from . import real_parent
    if keys and real_parent.reader_enabled():
        result = _pointer_lines_to_root(keys, max_plies)
    rest = [key for key in keys if key not in result]
    if rest:
        result.update(_bfs_lines_to_root(rest, max_plies=max_plies))
    return result


def _pointer_lines_to_root(keys, max_plies):
    """The keys the pointer walk roots, rendered like the BFS renders."""
    from . import real_parent
    start_key = logic.key_of(logic.start_fen())
    budget = min(max_plies, LINEAGE_SEARCH_MAX_PLIES)
    try:
        walked = real_parent.lines_to_root(keys, start_key, budget)
    except Exception:                    # noqa: BLE001 - the BFS still answers
        logger.exception('real_parent: pointer walk failed')
        return {}
    if not walked:
        return {}
    top = Position.objects.only('key', 'fen', 'status').filter(
        key=start_key).first()
    if top is None:
        return {}
    return {key: (top, _render_lineage(top, ordered))
            for key, (ordered, _hops) in walked.items()}


def _render_lineage(top, ordered):
    """``[{uci, san, key, white}, ...]`` for ``ordered`` moves from ``top``."""
    import pyffish as pf

    ucis = [uci for uci, _child_key in ordered]
    try:
        # One C++ call parses and advances the full line. Calling
        # get_san()+get_fen() for every ply dominated the home page once
        # milestones grew into long PVs (roughly 500 crossings/request).
        sans = list(pf.get_san_moves('atomic', top.fen, ucis))
        if len(sans) != len(ordered):
            raise ValueError('incomplete SAN line')
    except Exception:
        # Preserve the previous per-ply behaviour if this PyFFish build
        # cannot batch a line or returns an incomplete result.
        sans, fen = [], top.fen
        for uci in ucis:
            try:
                sans.append(pf.get_san('atomic', fen, uci))
            except Exception:
                sans.append(uci)
            fen = logic.apply_move(fen, uci)
    white = top.fen.split()[1] == 'w'
    line = []
    for (uci, child_key), san in zip(ordered, sans):
        line.append({
            'uci': uci, 'san': san, 'key': child_key, 'white': white,
        })
        white = not white
    return line


def _bfs_lines_to_root(keys, max_plies=LINEAGE_SEARCH_MAX_PLIES):
    """Resolve canonical minimum-ply breadcrumbs from startpos in batches.

    The home page contains queue rows and milestones with heavily overlapping
    ancestry. Resolving each independently caused hundreds of small queries.
    A single-parent greedy walk is not safe here: reversible moves and
    transpositions can make the lexicographically first parent enter a cycle
    even though another parent leads to startpos. Reverse BFS explores every
    parent at the current distance, remains cycle-safe, and uses one Edge query
    per ply for all requested positions, up to the public-search ceilings.

    This is the expensive half.  Callers go through ``_lines_to_root``, which
    only sends it the keys a short-lived cache could not answer.
    """
    keys = list(dict.fromkeys(key for key in keys if key))
    positions = Position.objects.only('key', 'fen', 'status').in_bulk(keys)
    start_key = logic.key_of(logic.start_fen())
    states = {}
    for key in keys:
        if key not in positions:
            continue
        states[key] = {
            'frontier': {key},
            'seen': {key},
            # For every discovered ancestor: the first edge towards target.
            'toward_target': {},
            'nodes': {key: positions[key]},
            'distance': {key: 0},
            'sources': [],
            'found_start': key == start_key,
        }
    active = {
        key for key, state in states.items() if not state['found_start']
    }

    for _ in range(min(max_plies, LINEAGE_SEARCH_MAX_PLIES)):
        child_ids = set()
        for key in active:
            child_ids.update(states[key]['frontier'])
        if not child_ids:
            break
        parents_by_child = {}
        root_first = Case(
            When(parent_id=start_key, then=Value(0)),
            default=Value(1), output_field=IntegerField(),
        )
        # Entre varios padres transpuestos, el breadcrumb prefiere los NO
        # resueltos: un orden de jugadas que atraviesa un nodo ya solved es
        # un camino muerto y leerlo como "la linea" es absurdo (ubdip,
        # 29-jul).  Preferencia, no exclusion: si TODOS los caminos pasan
        # por nodos resueltos, se ensena el mas corto igual que siempre.
        alive_first = Case(
            When(parent__status='UNKNOWN', then=Value(0)),
            default=Value(1), output_field=IntegerField(),
        )
        edges = (Edge.objects.filter(child_id__in=child_ids)
                 .select_related('parent')
                 .only('child_id', 'move_uci', 'parent__key', 'parent__fen',
                       'parent__status')
                 .annotate(_lineage_rank=Window(
                     expression=RowNumber(),
                     partition_by=[F('child_id')],
                     order_by=(
                         root_first.asc(), alive_first.asc(),
                         F('parent_id').asc(), F('move_uci').asc(),
                     ),
                 ))
                 .filter(_lineage_rank__lte=
                         LINEAGE_SEARCH_MAX_PARENTS_PER_CHILD)
                 # Rank-first ordering gives every frontier child its best
                 # parent before any child receives a second one. The root
                 # edge, when present, is always rank 1.
                 .order_by('_lineage_rank', 'child_id',
                           'parent_id', 'move_uci')
                 [:LINEAGE_SEARCH_MAX_EDGE_ROWS])
        for edge in edges:
            parents_by_child.setdefault(edge.child_id, []).append(edge)
        next_active = set()
        for key in sorted(active):
            state = states[key]
            next_frontier = set()
            # En los puntos de UNION del DAG, el primer hijo que reclama a un
            # padre decide el camino del breadcrumb.  Los nodos vivos van
            # primero para que la linea reconstruida atraviese el arbol
            # abierto y no un orden ya resuelto (la preferencia de arriba
            # solo ordenaba la admision por-hijo, no la eleccion de rama).
            def _alive_then_key(node_key, _nodes=state['nodes']):
                node = _nodes.get(node_key)
                solved = (getattr(node, 'status', 'UNKNOWN') != 'UNKNOWN'
                          if node is not None else False)
                return (1 if solved else 0, node_key)
            for child_key in sorted(state['frontier'], key=_alive_then_key):
                child_parents = parents_by_child.get(child_key, ())
                if not child_parents:
                    state['sources'].append(
                        (state['distance'][child_key], child_key))
                for edge in child_parents:
                    parent_key = edge.parent_id
                    if parent_key in state['seen']:
                        continue
                    # Always admit startpos when it is on this layer. Other
                    # ancestry is bounded so a highly transposed component
                    # cannot turn the public home page into a graph scan.
                    if (parent_key != start_key
                            and (len(state['seen'])
                                 >= LINEAGE_SEARCH_MAX_NODES
                                 or len(next_frontier)
                                 >= LINEAGE_SEARCH_MAX_FRONTIER)):
                        continue
                    state['seen'].add(parent_key)
                    state['nodes'][parent_key] = edge.parent
                    state['distance'][parent_key] = (
                        state['distance'][child_key] + 1)
                    state['toward_target'][parent_key] = (
                        child_key, edge.move_uci)
                    next_frontier.add(parent_key)
            state['frontier'] = next_frontier
            if start_key in state['seen']:
                state['found_start'] = True
                continue
            if next_frontier:
                next_active.add(key)
        active = next_active
        if not active:
            break

    result = {}
    for key, state in states.items():
        if state['found_start']:
            top_key = start_key
        elif state['sources']:
            # Prefer the available boundary that provides the most context.
            _distance, top_key = min(
                state['sources'],
                key=lambda source: (-source[0], source[1]),
            )
        else:
            # A closed cyclic component or a walk ceiling (depth, or the
            # node budget that a transposition-heavy shuffle component
            # exhausts long before reaching startpos): retain the longest
            # acyclic context found, but do not pretend it is move 1.
            top_key = min(
                state['seen'],
                key=lambda node_key: (-state['distance'][node_key], node_key),
            )
            state['capped'] = True

        ordered = []
        cursor = top_key
        while cursor != key:
            step = state['toward_target'].get(cursor)
            if step is None:
                ordered = []
                top_key = key
                break
            child_key, move_uci = step
            ordered.append((move_uci, child_key))
            cursor = child_key

        top = state['nodes'][top_key]
        if state.get('capped'):
            # The walk hit its OWN ceilings without finding a real boundary.
            # The renderer must read this as "deep", never as "unrooted":
            # an endgame shuffle sits in a transposition component that the
            # bounded reverse BFS cannot cross, and painting it as an orphan
            # fragment is exactly the reported head-drop bug again.
            top.lineage_capped = True
        result[key] = (top, _render_lineage(top, ordered))
    return result


class _LineageTop:
    """The part of a top position a breadcrumb actually reads.

    The walk hands back a live ``Position`` with ``lineage_capped`` glued on
    as an attribute, and the renderers downstream read two things from it:
    ``fen`` (is this the root? whose move is it?) and that marker.  ``key``
    is carried too because it names the node the line starts from.  Nothing
    else — an ORM row is not a cache payload, it drags a database identity
    and a row of live state into an entry meant to outlive the request.

    Both the hit and the miss path return one of these, on purpose: if the
    shape only appeared after the first render, the difference would surface
    as a bug that needs traffic and a warm cache to reproduce.
    """

    __slots__ = ('key', 'fen', 'lineage_capped')

    def __init__(self, key, fen, lineage_capped=False):
        self.key = key
        self.fen = fen
        self.lineage_capped = lineage_capped


def _lineage_cache_key(key, max_plies):
    # The ply budget is part of the identity: the explorer walks 64 and the
    # home page walks 96, and the same position can be rooted under one and
    # "deep line" under the other.  One shared entry would let whichever
    # page rendered first decide what the other one says.
    # The reader flag too: flipping ``ATOMICDB_REAL_PARENT_READ`` must not
    # keep serving lines the other walk chose.
    from . import real_parent
    walk = 'rp.' if real_parent.reader_enabled() else ''
    return (f'atomicdb.lineage.v{LINEAGE_CACHE_VERSION}.{walk}{max_plies}.'
            f'{key}')


def _lineage_payload(top, line):
    """Serialisable form of one resolved breadcrumb."""
    return {
        'top_key': top.key,
        'top_fen': top.fen,
        # This marker is why the payload is explicit rather than a pickled
        # object: it is the difference between "deep line, ply ≥96" and a
        # headless "… Bc4 Bd7" fragment, and it travels as an injected
        # attribute that any serialisation would silently drop.
        'capped': bool(getattr(top, 'lineage_capped', False)),
        'line': [
            {'uci': step['uci'], 'san': step['san'],
             'key': step['key'], 'white': step['white']}
            for step in line
        ],
    }


def _lineage_from_payload(payload):
    top = _LineageTop(payload['top_key'], payload['top_fen'])
    if payload['capped']:
        top.lineage_capped = True
    return top, [dict(step) for step in payload['line']]


def _lines_to_root(keys, max_plies=LINEAGE_SEARCH_MAX_PLIES, wait=True):
    """Cached front door to the reverse walk.

    ``wait=False`` answers from the cache only and walks what is missing in
    the background (§ revalidate.resolve_many), so a key with no entry yet
    is absent from the answer; without a cache it answers nothing.

    Everything the explorer shows about the CURRENT position — evals, move
    rows, proof numbers — stays uncached and is read fresh on every render.
    Only the line BACK to the root, which is what actually costs the queries,
    is served from here.

    AL VENCER LA FRESCURA NO SE PASEA EN LA PETICION.  Se sirve la entrada
    vieja tal cual y el paseo se va a un hilo (§ revalidate): esta funcion es
    la que estaba debajo de los picos de 10-26 s, porque el que llegaba justo
    al caducar pagaba hasta 96 plies de joins de ``atomicdb_edge`` compitiendo
    con los lotes de ``UPDATE ... reachable=true`` y con el autovacuum de la
    misma tabla.  Ahora eso lo paga un hilo al que nadie espera.
    """
    keys = list(dict.fromkeys(key for key in keys if key))
    if not keys:
        return {}
    budget = min(max_plies, LINEAGE_SEARCH_MAX_PLIES)
    if LINEAGE_CACHE_SECONDS <= 0:
        if not wait:
            return {}
        return _walk_lines_to_root(keys, max_plies=max_plies)

    def compute(wanted):
        # Las claves que el paseo NO devuelve son posiciones que AtomicDB
        # todavia no tiene, y no guardarlas es deliberado: `goto` materializa
        # posiciones, y un "no existe tal nodo" de dos minutos seria un
        # explorador roto en el clic siguiente a sembrar una.
        return {key: _lineage_payload(top, line)
                for key, (top, line) in _walk_lines_to_root(
                    wanted, max_plies=max_plies).items()}

    payloads = revalidate.resolve_many(
        {key: _lineage_cache_key(key, budget) for key in keys},
        compute,
        fresh_seconds=LINEAGE_CACHE_SECONDS,
        stale_seconds=LINEAGE_STALE_SECONDS,
        ttl_seconds=LINEAGE_CACHE_TTL_SECONDS,
        lock_seconds=LINEAGE_REFRESH_LOCK_SECONDS,
        name='atomicdb-lineage-refresh', wait=wait)

    # Se reconstruye desde el payload TAMBIEN en el fallo, para que un acierto
    # y un fallo sean la misma forma de objeto.
    return {key: _lineage_from_payload(payloads[key])
            for key in keys if key in payloads}


def _opening_name_for_keys(keys, names=None):
    """Last named Atomic opening on an ALREADY replayed line, or ''.

    The same rule the explorer card follows: the catalogue is keyed by
    position, so a transposition still recognises the opening, and a line
    that runs past its last named position keeps that name.  An approved
    community name counts as a name wherever it stands on its position
    (§ ``community_names.in_force``), and the deepest named position wins,
    whichever of the two named it (§ ``_route_community_opening``).  Callers
    hand over the key of every prefix they already walked, which is what
    spares this a second replay (§ ``openings.match_line_keys_object``).

    ``names`` is the community map already resolved: a page that names many
    lines reads it once and passes it to each (§
    ``community_names.approved_map``).

    Anything the catalogue cannot answer is an empty name and nothing else:
    a queue row exists to say what was asked for, and it is not allowed to
    take a page down because a line has no name.
    """
    return _opening_and_credit_for_keys(keys, names=names)[0]


def _opening_and_credit_for_keys(keys, names=None):
    """``(name, named_by)`` for an already replayed line: the name
    ``_opening_name_for_keys`` gives, and who proposed it when it is a
    community name (§ ``community_names.credit``), else ``None``."""
    try:
        match = openings.match_line_keys(keys, community_names.hidden_keys())
    except (openings.InvalidOpeningLine, openings.OpeningCatalogError):
        return '', None
    floor = 0 if match is None else match['matched_ply']
    _ply, entry = community_names.deepest_on_line(keys, names=names,
                                                  floor=floor)
    if entry is not None:
        return str(entry['name']), community_names.credit(entry)
    return ('' if match is None else str(match['name'])), None


def _line_readings_many(keys, preview_plies=10, opening=True, wait=True,
                        credit=False):
    """``{key: (preview, full, opening)}`` from ONE walk per lineage.

    All three come out of the same breadcrumb on purpose.  A row that prints
    its line in one move order and names its opening from another contradicts
    itself, and the inherited name really does depend on the order: two routes
    into the same position can cross differently named ancestors.  Resolving
    them together is also what keeps a page that shows both from paying the
    reverse walk twice.

    ``opening=False`` leaves the name empty.  Naming reads the community map,
    a trip to the shared cache, and a page that only prints the line has no
    reason to pay it.

    ``credit=True`` adds a fourth element: who proposed the name when it is
    a community name, else ``None`` (§ ``_opening_and_credit_for_keys``).
    It comes from the same map read, so it costs no extra query.
    """
    lineages = _lines_to_root(keys, wait=wait)
    names = (community_names.approved_map() if opening and lineages
             else None)
    readings = {}
    for key, (top, line) in lineages.items():
        full = _format_san_line(top, line, max_plies=512, keep_head=True)
        # Preview con elipsis EN MEDIO: la cabeza dice que apertura es y la
        # cola dice DONDE va — dos posiciones distintas de la misma linea
        # profunda nunca deben compartir label.
        preview = _format_san_line(top, line, max_plies=preview_plies)
        name, named_by = (_opening_and_credit_for_keys(
            [top.key, *(step['key'] for step in line)], names=names)
            if opening else ('', None))
        readings[key] = ((preview, full, name, named_by) if credit
                         else (preview, full, name))
    return readings


def _line_labels_many(keys, preview_plies=10, wait=True):
    return {key: reading[:2] for key, reading
            in _line_readings_many(keys, preview_plies,
                                   opening=False, wait=wait).items()}


def _line_labels(key, preview_plies=10):
    """Opening-first preview and full breadcrumb from one batched traversal."""
    return _line_labels_many([key], preview_plies).get(key, ('', ''))


def _route_label_cache_key(route, target_key, preview_plies):
    # La ruta entra HASHEADA: son hasta 64 UCIs separados por coma, y una
    # clave de cache de 400 caracteres es una clave que ningun backend
    # promete tratar bien.  El objetivo y el presupuesto de preview van en
    # claro porque son cortos y porque los tres juntos son la identidad: la
    # misma ruta hacia otra posicion es otra etiqueta.
    #
    # ``ROUTE_LABEL_VERSION`` es SUYO y no el del linaje: el payload gano un
    # tercer campo y las entradas viejas ya no encajan, pero invalidar por
    # eso el linaje entero — que es el paseo caro y el que absorbe las
    # tormentas de F5 — seria pagar un arranque en frio del sitio por un
    # rotulo.
    digest = hashlib.sha256(route.encode('utf-8', 'replace')).hexdigest()[:32]
    return (f'atomicdb.routelabel.v{LINEAGE_CACHE_VERSION}'
            f'.{ROUTE_LABEL_VERSION}'
            f'.{preview_plies}.{target_key}.{digest}')


def _route_labels_many(pairs, preview_plies=10, wait=True):
    """``{(route, target_key): (preview, full, opening)}``, varias de golpe.

    ESTO ERA EL GASTO MAYOR DE LA PORTADA.  Cada fila de "Now analyzing" y de
    "Up next" con ruta declarada rejugaba su linea entera con pyffish —
    ``legal_moves`` + ``get_san`` + ``get_fen`` por ply, hasta 64 plies, cinco
    y cinco filas — solo para escribir un rotulo.  Medido en produccion: 2,05
    s de los 6,2 s de la portada, repetidos tal cual en cada visita que
    fallaba la cache de pagina.

    El resultado es una funcion PURA de (ruta, destino, presupuesto) mas la
    pregunta "siguen materializados todos los prefijos", asi que se cachea con
    los mismos numeros y el mismo argumento que el linaje
    (§ LINEAGE_CACHE_SECONDS): el arbol solo crece, una ruta valida no deja de
    serlo, y nadie mirando una cola necesita ver dos minutos antes que una
    ruta empezo a existir.  Y por lo mismo hereda el mismo trato al vencer:
    la etiqueta vieja se sirve en el acto y se rehace por detras, porque
    rejugar la linea con pyffish es la otra mitad de lo que hacia esperar a
    quien llegaba con la entrada recien caducada.

    Lo que NO se cachea es el fallo.  Una ruta que hoy no llega puede llegar
    en cuanto ``goto`` materialice el prefijo que le falta, y guardar esa
    ausencia seria pintar el linaje canonico durante dos minutos despues de
    que la ruta ya fuera correcta — el mismo razonamiento que en
    ``_lines_to_root``, y por el mismo motivo.
    """
    wanted = [(route, key) for route, key in dict.fromkeys(pairs)
              if route and key]
    if not wanted:
        return {}
    if LINEAGE_CACHE_SECONDS <= 0:
        if not wait:
            return {}
        names = community_names.approved_map()
        return {pair: labels for pair in wanted
                if (labels := _walk_route_labels(*pair, preview_plies,
                                                 names=names))}

    def compute(needed):
        # One read of the community map for the whole batch, and only when
        # something has to be walked: a cached label already carries its name.
        names = community_names.approved_map()
        computed = {}
        for pair in needed:
            labels = _walk_route_labels(*pair, preview_plies, names=names)
            if labels is not None:
                computed[pair] = list(labels)
        return computed

    payloads = revalidate.resolve_many(
        {pair: _route_label_cache_key(*pair, preview_plies)
         for pair in wanted},
        compute,
        fresh_seconds=LINEAGE_CACHE_SECONDS,
        stale_seconds=LINEAGE_STALE_SECONDS,
        ttl_seconds=LINEAGE_CACHE_TTL_SECONDS,
        lock_seconds=LINEAGE_REFRESH_LOCK_SECONDS,
        name='atomicdb-routelabel-refresh', wait=wait)
    return {pair: tuple(payloads[pair]) for pair in wanted
            if pair in payloads}


def _walk_route_labels(route, target_key, preview_plies, names=None):
    """La mitad cara: revalidar la ruta y formatearla.  ``None`` si no vale.

    El nombre de apertura sale del MISMO paseo, y por eso viaja aqui dentro:
    calcularlo aparte costaria un segundo rejuego identico de la misma linea,
    que es justo lo que la cache de este rotulo existe para no pagar.

    El nombre se cachea con el rotulo, nombres comunitarios incluidos: uno
    recien aprobado llega a un rotulo ya cacheado cuando este se renueva, con
    la misma frescura que la linea (§ LINEAGE_CACHE_SECONDS).
    """
    try:
        top, line, _ucis = _validated_play_route(route, target_key)
    except (PlayRouteError, PlayRouteConflict):
        return None
    full = _format_san_line(top, line, max_plies=512, keep_head=True)
    preview = _format_san_line(top, line, max_plies=preview_plies)
    opening = _opening_name_for_keys(
        [top.key, *(step['key'] for step in line)], names=names)
    return preview, full, opening


def _route_labels_full(route, target_key, preview_plies=10):
    """(preview, full, opening) de esa RUTA, o None.

    Una sola lectura para las tres cosas a proposito: son la misma linea
    contada de tres maneras, y pedirlas por separado admite que una entrada
    caduque en medio y la fila acabe con el rotulo de una ruta y el nombre de
    otra."""
    return _route_labels_many([(route, target_key)],
                              preview_plies).get((route, target_key))


def _route_labels(route, target_key, preview_plies=10):
    """(preview, full) desde la RUTA DECLARADA del peticionario, o None.

    El DAG transpone y el linaje canonico puede pintar la peticion en un
    orden de jugadas que su autor no reconoce.  La ruta llego validada al
    guardarse; aqui se re-valida entera (legalidad, llegada al objetivo,
    prefijos materializados) porque el arbol pudo cambiar debajo — ante
    cualquier duda, None y el linaje canonico de siempre."""
    labels = _route_labels_full(route, target_key, preview_plies)
    return None if labels is None else labels[:2]


def _san_line(key, max_plies=16, keep_head=False):
    """Backward-compatible single label helper."""
    try:
        pos = Position.objects.get(key=key)
    except Position.DoesNotExist:
        return ''
    top, line = _line_to_root(pos, max_plies=max(64, max_plies))
    return _format_san_line(top, line, max_plies=max_plies,
                            keep_head=keep_head)


# EL FEED DE LA PORTADA CUENTA LA HISTORIA DEL ARBOL, NO SU TELEMETRIA.
#
# ``DBEvent`` es una sola tabla para dos publicos.  Uno es el visitante, que
# viene a leer que le ha pasado al arbol: una posicion cerro, una campana se
# resolvio, un cierre se cayo, alguien sembro un FEN nuevo.  El otro somos
# nosotros, y lo que registramos para nosotros son guardas que saltaron, cupos
# que se llenaron, brazos que eligieron una rama, submissions rechazadas y
# medidas de coste.  Nada de eso cambia lo que la base AFIRMA sobre ninguna
# posicion, y ``_friendly_events`` no tiene frase para ello: cae a ``e.kind``
# y lo pinta crudo, en mayusculas y con guiones bajos.
#
# El criterio, entonces: se queda lo que cambia el VEREDICTO PUBLICO sobre una
# posicion (status, closure, grado de prueba) o lo que es un acto humano sobre
# el arbol (sembrar una posicion nueva).  Se va todo lo demas.
#
# Caso por caso, y por que cada uno cae del lado que cae:
#
#   * ``SOLVE_GATE_DISAGREE`` — el cuadrante donde motor y estimador no se
#     ponen de acuerdo.  Existe para alimentar un dataset offline; su payload
#     son cuatro numeros de instrumentacion (annoyance, factor) que no
#     significan nada fuera de esa regresion.  Se emite POR CLAVE, ademas, asi
#     que ademas de ruido cada fila arrastraba un ``_line_labels``.
#   * ``BREADTH_SWAP``, ``UNCERTAINTY_EXPAND``, ``WITNESS_REFUTED``,
#     ``DN_REPAIR`` — decisiones internas de los brazos: por donde gasto el
#     explorador su siguiente click o su siguiente ciclo.  Encolan trabajo; no
#     concluyen nada.
#   * ``SUBTREE_REQUEST`` — the receipt of a request that bought searches
#     below a position (§ ``ingest.request_subtree``).  It queues work and
#     concludes nothing, like the breadth swap's.
#   * ``CASCADE_GUARD``, ``BACKED_GUARD``, ``REVOKE_GUARD``, ``PROOF_GUARD`` —
#     topes de recorrido que saltaron.  Son literalmente "esta pasada se paro
#     antes de tiempo": una alarma nuestra, no una noticia.
#   * ``BACKED_SWEEP`` — el recibo de una pasada de ``sweep_stale_backed``:
#     cuantos respaldos encontro viejos y reescribio, y por donde empieza la
#     siguiente.  Mantenimiento con una lista de claves dentro, no una noticia.
#   * ``LANDING_RECHECK`` — the receipt of a landing that, once committed,
#     found a neighbour its own ascents had read before a concurrent landing
#     committed (§ ``ingest.recheck_after_commit``).  A closure it makes comes
#     out as ``NODE_CLOSED``, like any other; the receipt is maintenance.
#   * ``DEBT_ENQUEUED``, ``COVERAGE_ENQUEUED``, ``FRAGILE_ENQUEUED``,
#     ``QUALITY_CONVERGENCE`` — contabilidad de cola (cuantas tareas se
#     mintearon, con que cupo).  Ni siquiera llevan ``key``.
#   * ``IDLE_REPAIR`` — the same accounting for the idle fleet's repairs
#     (§ idle_repair): which searches were bought again, not what they found.
#   * ``AUTOSOLVE95_ENQUEUED`` — and for the solver passes bought for the
#     mates the engine reported (§ autosolve).  What a pass proves comes out
#     as ``NODE_CLOSED`` or ``PROOF_UPGRADED``, like any certificate.
#   * ``SOLVE_LEASE_RECYCLED`` — cuantos arriendos SOLVE muertos devolvio a
#     la cola una pasada del ciclo (§ ``ingest.recycle_stale_solve_leases``).
#     Es higiene de cola, no una noticia sobre el arbol: no lleva ``key``, no
#     concluye nada y hablar de ello en la portada seria contarle al visitante
#     que se nos murio un worker.
#   * ``ARM_RATE_BUDGET`` — el recibo de un brazo del walker que alcanzo su
#     techo de gasto por hora (§ ingest, presupuesto HORARIO de los brazos).
#     Dice que NO se compro nada, que es lo contrario de una noticia sobre el
#     arbol, y tampoco lleva ``key``.
#   * ``SOLVE_REJECTED``, ``TB_REJECTED``, ``SOLVE_DISPUTE_SIGNAL`` — auditoria
#     de lo que llego y no se acepto, con nombre de maquina dentro.  Que una
#     submission no colase no es un hecho sobre la posicion.
#   * ``SOLVE_VERIFIED``, ``SURVIVE_VERIFIED`` — la MEDIDA del coste de
#     verificar (segundos, nodos, bytes del certificado).  Cuando ademas
#     cierran algo, ese cierre ya sale por ``NODE_CLOSED``, asi que dejarlos
#     era contar la misma noticia dos veces.
#   * ``BULK_REQUEST`` — el recibo por IP del boton masivo.  Su propio
#     comentario lo dice: existe como auditoria para poder reintroducir un
#     limite informado.  Un recibo no es una historia, y lleva la IP del
#     visitante.
#   * ``LANE_CAP_HIT`` — the receipt of a request refused because its account
#     already had its allowance waiting (§ ``_queue_full_payload``).  It says
#     nothing about the tree, and it carries the account's name.
#
# Lo que SE QUEDA, por si alguien anade un kind manana: ``NODE_CLOSED``,
# ``CAMPAIGN_CLOSED``, ``CLOSURE_REVOKED``, ``MATE_PROOF_DISPUTED``,
# ``MATE_WITNESS_CERTIFIED``, ``PROOF_UPGRADED`` y ``SEEDED``.
#
# Es una LISTA NEGRA a proposito, y tiene su precio: un kind nuevo entra al
# feed por defecto.  La alternativa — lista blanca — falla al reves y peor,
# escondiendo en silencio una noticia de verdad el dia que se anada una.  Un
# kind instrumental nuevo se ve en la portada a la primera y se anade aqui; una
# noticia que nunca aparece no la echa de menos nadie.
FEED_HIDDEN_KINDS = {
    'ARM_RATE_BUDGET',
    'AUTOSOLVE95_ENQUEUED',
    'BACKED_GUARD',
    'BACKED_SWEEP',
    'BREADTH_SWAP',
    'BULK_REQUEST',
    'CASCADE_CYCLE',
    'CASCADE_GUARD',
    'COVERAGE_ENQUEUED',
    'DEBT_ENQUEUED',
    'DN_REPAIR',
    'FRAGILE_ENQUEUED',
    'IDLE_REPAIR',
    'LANDING_RECHECK',
    'LANE_CAP_HIT',
    'PROOF_GUARD',
    'QUALITY_CONVERGENCE',
    'REVOKE_GUARD',
    'SHARED_ALT',
    'SOLVE_DISPUTE_SIGNAL',
    'SOLVE_GATE_DISAGREE',
    'SOLVE_LEASE_RECYCLED',
    'SOLVE_REJECTED',
    'SOLVE_VERIFIED',
    'SUBTREE_REQUEST',
    'SURVIVE_VERIFIED',
    'SWEEP16_ENQUEUED',
    'TB_REJECTED',
    'UNCERTAINTY_EXPAND',
    'WITNESS_REFUTED',
}


def _friendly_events(events, labels=None):
    out = []
    for e in events:
        pl = e.payload or {}
        key = pl.get('key', '')
        if key:
            san, full = (labels or {}).get(key) or _line_labels(key)
        else:
            san, full = '', ''
        if e.kind == 'NODE_CLOSED':
            txt = f"Solved: {pl.get('status', '?')} via {pl.get('closure', '?')}"
        elif e.kind == 'CAMPAIGN_CLOSED':
            txt = f"Campaign {pl.get('campaign', '?')} SOLVED: {pl.get('status', '?')}"
            key = ''
        else:
            txt = e.kind
        out.append({'ts': e.ts, 'text': txt, 'key': key, 'san': san,
                    'full': full})
    return out


def _human(n):
    """3322 -> '3,322'; 108600000 -> '108.6M'; 2400000000 -> '2.40B'."""
    n = n or 0
    if n >= 1_000_000_000_000:
        return f'{n / 1e12:.2f}T'
    if n >= 1_000_000_000:
        return f'{n / 1e9:.2f}B'
    if n >= 1_000_000:
        return f'{n / 1e6:.1f}M'
    return f'{n:,}'


def _human_seconds(value):
    """4200 -> '1.2h'; 90 -> '1.5m'; 0 -> '0s'. Sin decimales que no informan."""
    value = max(0, int(value or 0))
    if value >= 86_400:
        return f'{value / 86_400:.1f}d'
    if value >= 3_600:
        return f'{value / 3_600:.1f}h'
    if value >= 60:
        return f'{value / 60:.1f}m'
    return f'{value}s'


def _attribution_rows(window):
    """Las cinco procedencias de una ventana, ya con su porcentaje.

    El denominador es lo ETIQUETADO, no todos los cierres: un porcentaje sobre
    un total que incluye eventos anteriores al despliegue de la etiqueta
    sumaria siempre menos de cien y nadie sabria por que.  Lo que falta se
    dice aparte, en claro.
    """
    stamped = window['stamped']
    rows = []
    for name, count in window['sources'].items():
        rows.append({'source': name, 'count': count,
                     'pct': (round(100.0 * count / stamped, 1)
                             if stamped else 0.0)})
    return rows


def _proof_health(now):
    """Los KPIs del paquete adversarial para la portada.

    Las dos cifras del frente y la latencia humana salen de la ULTIMA captura
    horaria, no de una consulta en vivo: la mediana de ``dn`` recorre el
    frente entero y la latencia cruza eventos con peticiones, y ninguna de las
    dos tiene sitio dentro del render de una portada publica.  Una hora de
    retraso en un indicador de tendencia no cambia ninguna decision; un
    segundo extra por visita si.

    Los cierres por procedencia tampoco: eran DOCE ``COUNT`` sobre
    ``atomicdb_dbevent`` filtrando por una clave del payload, casi un segundo
    medido, y se pagaban enteros en cada fallo de la cache de pagina.  Son
    publicos e iguales para todo el mundo, asi que se calculan una vez por
    ciclo y se leen de la cache compartida (§ metrics.attribution_windows).
    Si todavia no los ha medido nadie, el bloque no se pinta: cero no
    significa "nadie ha cerrado nada" y no puede parecerlo.
    """
    snapshot = ProgressSnapshot.objects.order_by('-bucket_start').first()
    windows = metrics.attribution_windows(now=now)
    if windows is None:
        health = {'has_attribution': False, 'has_frontier': False}
    else:
        day, week = windows['day'], windows['week']
        health = {
            'attribution_24h': _attribution_rows(day),
            'attribution_7d': _attribution_rows(week),
            'attribution_stamped_24h': day['stamped'],
            'attribution_total_24h': day['total'],
            'attribution_stamped_7d': week['stamped'],
            'attribution_total_7d': week['total'],
            'has_attribution': bool(week['stamped']),
            'has_frontier': False,
        }
    if snapshot is None:
        return health
    health.update({
        'has_frontier': bool(snapshot.frontier_and_nodes),
        'frontier_and_nodes_h': _human(snapshot.frontier_and_nodes),
        'frontier_dn_median_h': proof.format_number(
            snapshot.frontier_dn_median),
        'frontier_dn_thin_h': _human(snapshot.frontier_dn_thin),
        'frontier_dn_thin_pct': (
            round(100.0 * snapshot.frontier_dn_thin
                  / snapshot.frontier_and_nodes, 1)
            if snapshot.frontier_and_nodes else 0.0),
        # Los abiertos saturados que el frente NO mira, contados aparte
        # (§ proof.saturated_open_count): cero es la salud, y cualquier otra
        # cifra es un ciclo realimentado o un cierre que la cascada debe.
        'frontier_saturated': snapshot.frontier_saturated,
        'dn_repair_floor': ingest.DN_REPAIR_FLOOR,
        'human_close_h': _human_seconds(snapshot.human_close_median_seconds),
        'human_close_samples': snapshot.human_close_samples,
        'has_human_close': bool(snapshot.human_close_samples),
        'proof_health_at': snapshot.bucket_start,
    })
    return health


def _walked_value(pos):
    """El numero que se ensena de ``pos`` NO lo avala ninguna busqueda SUYA.

    UN SOLO PREDICADO para las dos maneras de llegar a un valor sin motor
    debajo, porque para quien mira la pagina son exactamente la misma cosa:

      * respaldo CAMINADO: alguien profundizo la linea a mano y el negamax
        subio sin que nadie buscara en ninguna parte (el viejo
        ``backed_light``);
      * eval SEMBRADA: el hijo la heredo de la linea MultiPV de su padre
        cuando aterrizo un pase (§ ``ingest._seed_child_eval``), asi que es lo
        que el motor dijo de UNA LINEA que pasa por aqui, no de esta posicion.

    La segunda no llevaba marca ninguna y ademas ordenaba como conocimiento de
    motor.  Reporte de comunidad, literal: "walking eval still not fixed ...
    long line without any request analysis ... and pretends to have accurate
    eval ... not even marked as walked".

    El discriminante son los NODOS, no la procedencia del numero: cero busqueda
    propia y cero peso en el respaldo es cero motor mirando AQUI.  Con
    cualquiera de los dos el sitio deja de ser virgen y vuelve a ser
    conocimiento de motor, con su chip normal y su tooltip de own search.
    """
    return not (pos.nodes_invested or 0) and not (pos.backed_nodes or 0)


def _own_search(point, nodes):
    """Que dijo el motor MIRANDO ESA POSICION, para las filas [BACKED].

    Una fila respaldada pinta el negamax del subarbol, asi que la eval propia
    del hijo desaparece de la tabla — y con ella la unica forma que tiene un
    visitante de ver de donde sale el numero.  ``point`` ya viene en la
    perspectiva del que mueve, igual que la celda; el soporte es lo que hace
    honesta la frase, porque "+388" con 2.000 nodos detras y "+388" con 128M
    no son la misma afirmacion.  Sin eval propia se dice, sin adornos.

    Y sin NODOS tampoco se dice "own search": una eval con cero busqueda detras
    esta sembrada de la linea del padre (§ ``ingest._seed_child_eval``), o sea
    que nadie ha buscado aqui.  Llamar a eso busqueda propia es justo lo que el
    reporte de comunidad llama pretender.

    La frase dice ademas COMO llego el numero, porque la siembra se ACUMULA y
    sin eso la tabla parece imposible: cada pase siembra su top-5 en los hijos
    y el escaparate nuevo no borra las siembras del pase anterior, asi que un
    nodo con millones de nodos invertidos acaba con casi toda su lista legal
    sembrada.  Reporte de comunidad, literal: "why there are so many moves
    evaluated if it only has multipv 5".
    """
    if point is None:
        return 'no direct search yet'
    if not nodes:
        return (f'{point:+d} from an engine line (passes seed their top '
                f'moves over time), no direct search yet')
    return f'own search: {point:+d} @ {_human(nodes)} nodes'


def _claim_note(line_no, line_score=None, score=None, borrowed=False):
    """De donde sale un numero que NINGUNA busqueda suya avala.

    Es lo que decia el chip de la fila — ``line N`` cuando la jugada encabeza
    una linea vigente, ``walked`` a secas cuando la siembra ya se quedo sin
    ella — y ahora vive en el ``title`` de la celda del eval, que es justo
    donde se pregunta por el numero.

    El chip decia esto mismo a gritos: una palabra suelta por fila, en una
    tabla de treinta y tantas, repetida veintitantas veces debajo del bloque
    que ya ensena las cinco lineas enteras.  Feedback del reporte, literal:
    "return all the stuff as it was like 2 days ago without stupid captions on
    moves".  La celda se pinta ademas atenuada y en cursiva (§ explore.html),
    asi que la fila se sigue distinguiendo de un vistazo y sin gastar palabras.

    Las dos redacciones son las que ya se habian afinado para el tooltip del
    chip; lo unico que cambia es que ahora son TODO lo que se dice, asi que
    dicen la historia entera y no la mitad que no cabia en dos palabras.

    Una posicion a la que se llega por dos ordenes de jugadas guarda UN solo
    numero: el ultimo que alguien sembro en ella.  Si lo sembro otro padre, la
    fila pinta ese numero y la linea de este nodo dice otro, y "from engine
    line N" atribuiria a esta linea un numero que no es suyo (reporte de
    comunidad del 19-oct-2026: h4 a 809 bajo una linea 2 que decia 589).
    Entonces el aviso dice los dos.  ``line_score`` y ``score`` van desde el
    bando que mueve, como la celda (§ ``_line_value``).

    A BORROWED number (see _own_line_values) is not credited to an earlier
    pass any more.  That was the wording for every number no current line
    names, and for one written by another position's search it made the very
    claim the report of 19-Oct was about: that this node had said it.  Such a
    number tells the story of the ``borrowed`` chip beside it, the link to
    that search (see borrowed_source): whatever a line of this node says of
    the move, the number shown is from another position's search.  The
    earlier-pass wording is left to a number the earlier wider pass of this
    node does give.
    """
    if borrowed:
        if line_no and line_score is not None:
            return (f"engine line {line_no} of this node's current analysis "
                    f'has this move at {line_score}; the number shown is from '
                    "another position's search; no direct search yet")
        return ("no engine line of this node's analysis gives this move this "
                "number; it is from another position's search; no direct "
                'search yet')
    if line_no and line_score is not None and score is not None \
            and line_score != score:
        return (f"engine line {line_no} of this node's current analysis has "
                f"this move at {line_score}; the number shown is the latest "
                'value stored for the resulting position, seeded from another '
                'line or move order; no direct search of it yet')
    if line_no:
        return (f"from engine line {line_no} of this node's current analysis"
                '; no direct search of the resulting position yet')
    return ('seeded by an earlier pass (passes seed their top moves over '
            'time); no direct search yet')


_FLOOR_NOTE = ('nothing has searched this move and only some of the replies '
               'to it are known, so this number is what the side replying '
               'gets at least, not what the move is worth. The search of '
               'this position rated every move outside its lines no better '
               'than the last of them, so it does not use this number until '
               'the move itself is searched')


def _move_css(status, score, win_status):
    """Color RELATIVO AL QUE MUEVE: su victoria en verde, su derrota en rojo."""
    if status == 'DRAW':
        return 'draw'
    if status != 'UNKNOWN':
        return 'won' if status == win_status else 'lost'
    e = abs(score or 0)
    return 'hot' if e >= 500 else ('warm' if e >= 200 else 'cold')


def _proof_numbers_for(keys):
    """{key: (pn, dn)} de la campana activa, en UNA consulta.

    Una fila sin ``ProofNode`` sale AUSENTE del diccionario, no con (1, 1):
    ese 1/1 es la inicializacion de PNS para "no se nada", y pintarlo seria
    afirmar que se midio algo que no se ha medido.
    """
    keys = [key for key in keys if key]
    if not keys:
        return {}
    campaign = ProofCampaign.objects.filter(active=True).order_by('id').first()
    if campaign is None:
        return {}
    return {row[0]: (row[1], row[2]) for row in ProofNode.objects.filter(
        campaign=campaign, position_id__in=keys,
    ).values_list('position_id', 'pn', 'dn')}


def _child_keys(pos, ucis):
    """``{uci: clave del hijo}`` para jugadas legales SIN arista.

    Un hijo materializado ya trae su clave en la arista; estas son las jugadas
    que todavia no son un nodo, y su clave hay que calcularla con el movegen —
    una llamada por jugada, que en una posicion abierta son treinta y tantas y
    el gasto mayor de la pagina despues del rejuego de la ruta (§ ``logic``,
    "cuanto cuesta una pregunta al movegen").

    Por eso se guarda en el almacen compartido.  Y se puede guardar sin
    protocolo de invalidacion ninguno porque el mapa es una funcion PURA de
    (FEN del padre, jugada): el arbol crece por debajo, pero la posicion a la
    que lleva e4 desde aqui es la misma hoy que dentro de un mes.  Una entrada
    vieja no puede estar equivocada, asi que el TTL no acota la frescura sino
    la memoria del almacen (§ CHILD_KEY_CACHE_SECONDS).
    """
    wanted = list(dict.fromkeys(ucis))
    if not wanted:
        return {}
    cache_key = f'atomicdb.childkeys.v{LINEAGE_CACHE_VERSION}.{pos.key}'
    stored = cache.get(cache_key) if CHILD_KEY_CACHE_SECONDS > 0 else None
    keys = dict(stored) if isinstance(stored, dict) else {}
    missing = [uci for uci in wanted if uci not in keys]
    for uci in missing:
        keys[uci] = logic.key_of(logic.apply_move(pos.fen, uci))
    if missing and CHILD_KEY_CACHE_SECONDS > 0:
        cache.set(cache_key, keys, CHILD_KEY_CACHE_SECONDS)
    return {uci: keys[uci] for uci in wanted}


def _relink_on_view(pos, legal_ucis):
    """Link a node that is being shown to the children that already exist.

    Since #287 a node born outside ``expand`` is linked at birth to the
    children already in the tree (§ ``ingest.link_existing_children``).  A
    node born before that, or by a path that does not link, still shows only
    the moves somebody clicked until its first search lands, even when the
    other children exist through a transposition.  Opening it in the explorer
    is the moment someone cares, so the link happens here, on demand, and not
    as a sweep of the whole tree (MoKy, 24-Nov).

    The same rules as at birth: nothing is created that was not there, the
    node stays ``expanded=False`` while a legal move has no edge, a closed or
    expanded node is left alone, and a link to a closed child runs the same
    climb as every other discovery of one (§
    ``ingest.settle_linked_children``).  It costs, at most, one read of the
    node's edges, one indexed lookup of the missing children and one insert;
    the child keys come from the shared cache the move table reads anyway
    (§ ``_child_keys``), so no move generation is paid twice.  A short cache
    entry per node (§ ``RELINK_ON_VIEW_SECONDS``) makes repeated views free.
    A node that has, or is given here, an edge on every legal move is marked
    expanded and climbed (§ ``ingest.mark_expanded_if_complete``), once:
    after that the view leaves it alone like any expanded node.

    Returns ``pos``, read again when the climb ran.
    """
    if (pos.expanded or pos.status != 'UNKNOWN' or not legal_ucis
            or not ingest.link_children_at_creation_enabled()):
        return pos
    cache_key = f'atomicdb.relinked.v1.{pos.key}'
    if RELINK_ON_VIEW_SECONDS > 0 and cache.get(cache_key):
        return pos
    linked = set(Edge.objects.filter(parent=pos)
                 .values_list('move_uci', flat=True))
    missing = [uci for uci in legal_ucis if uci not in linked]
    closed = []
    if not missing:
        # Every legal move already has its edge: the node is complete, and
        # is marked so (§ ``ingest.mark_expanded_if_complete``) and climbed.
        try:
            with atomic():
                closed = ingest.mark_expanded_if_complete(pos, legal_ucis)
        except DatabaseError:
            logger.exception('marking %s expanded on view failed', pos.key)
            return pos
    else:
        keys = _child_keys(pos, missing)
        try:
            with atomic():
                closed = ingest.link_existing_children(
                    pos, [(uci, keys[uci]) for uci in missing])
        except DatabaseError:
            # A view never fails because of this: the page is drawn with the
            # edges there are, and the next view tries again.
            logger.exception('relink on view failed for %s', pos.key)
            return pos
    if RELINK_ON_VIEW_SECONDS > 0:
        cache.set(cache_key, True, RELINK_ON_VIEW_SECONDS)
    if closed:
        parent_keys = list(dict.fromkeys(
            Edge.objects.filter(child=pos)
            .values_list('parent_id', flat=True)))
        pos = ingest.settle_linked_children(pos, parent_keys)
    return pos


def _line_value(pos, line_no, stm_white):
    """Lo que dice de su jugada la linea VIGENTE ``line_no`` de este nodo, en
    centipeones desde el bando que mueve; None si no hay tal linea o si trae
    mate.  Cuenta las lineas igual que ``_line_numbers``: el mismo ordinal."""
    if not line_no:
        return None
    current = [line for line in (pos.last_analysis or [])
               if isinstance(line, dict) and not line.get('prior_pass')]
    if line_no > len(current):
        return None
    line = current[line_no - 1]
    value = line.get('eval_cp')
    if value is None or line.get('mate') is not None:
        return None
    return value if stm_white else -value


def _line_numbers(pos):
    """``{uci: N}`` de la PRIMERA jugada de cada linea VIGENTE, 1-based.

    De donde viene el chip ``walked`` de una fila: de que nadie ha buscado en
    el hijo (§ ``_walked_value``).  Eso es cierto y es todo lo que decia, y por
    eso una jugada que el motor acaba de nombrar en su MultiPV — con su linea
    entera visible unos parrafos mas arriba, en el mismo renglon en que la
    pagina promete cinco — se leia como territorio abandonado.  Reporte de
    comunidad, literal: "why a line that was one of 5 multi-pv is now always
    marked as WALKED? very annoying".

    Las dos cosas son ciertas a la vez y la fila puede decir la mejor: de esta
    jugada el motor SI dijo algo, dijo la linea N, y el numero de la fila es
    justo lo que sembro esa linea al aterrizar el pase.  Lo que no hay es
    busqueda en el hijo, y eso lo sigue diciendo el aviso de la celda
    (§ ``_claim_note``) — que es hoy lo unico que lo dice, porque ni el orden
    ni ninguna palabra en la fila vuelven a hablar de procedencia.

    VIGENTE quiere decir lo mismo que en todas partes (§
    ``solve_estimate.current_line``): sin la marca ``prior_pass``, que es el
    escaparate ancho de un pase ANTERIOR y ya no es el veredicto de ahora.  Una
    siembra de aquel pase se quedo huerfana de linea y conserva su chip pelado,
    que es exactamente lo que es.

    El numero N es la posicion en las lineas vigentes, contando tambien las que
    no traen jugada legible: es el mismo ordinal que ensena el bloque de salida
    cruda del motor, y dos numeraciones para las mismas cinco lineas serian dos
    historias.
    """
    numbers = {}
    current = [line for line in (pos.last_analysis or [])
               if isinstance(line, dict) and not line.get('prior_pass')]
    for index, line in enumerate(current, start=1):
        pv = line.get('pv')
        uci = line.get('move') or (pv[0] if isinstance(pv, list) and pv
                                   else None)
        if uci:
            numbers.setdefault(uci, index)
    return numbers


def _own_line_values(pos):
    """``{uci: {eval_cp, ...}}``: the values this position's own engine lines
    give each move, White-POV, from the current pass and from the earlier
    wider pass alike.  Both are this position's MultiPV, both are printed in
    the raw engine output of the page, and a pass that lands seeds every
    child its lines name with exactly the value of the line
    (see ingest._seed_child_eval).

    What it is for: telling a BORROWED number from one of this position's
    own.  The graph transposes, and the position a move leads to keeps ONE
    number, the last one any search wrote into it.  When the search of
    another position wrote it, the row shows a number this position never
    said, ranked by its value like any other, while the backup does not let
    an unsearched number displace this position's own search (see
    ingest._backed_for), so the header can disagree with the row until the
    move is searched.  Live on 27-Oct-2026, ``1aba372f`` (White to move)
    listed Rh3 at +15.86 and Rh6 at +15.02, both written by the search of
    ``6d08fcfd``, above the header's Rf2 at +12.95 from a fresh 128M search
    of its own, and visitors read the header as wrong.

    So a row is borrowed when nothing has searched its move and its number is
    none of these values (see _child_moves).  Equality is the test because a
    seed copies its line's value verbatim; a value written since by anybody
    else differs from it.  What the rows cannot tell apart is a seed left by
    a pass of this same position whose lines are not kept: an older one, or
    a shallower probe whose lines never took the showcase.  Telling the two
    apart means reading other positions, and the page pays no query for
    this: it reads the column the position already carries.  The label's
    link does that reading on the click (see borrowed_source), and lands on
    the child, saying the trail went cold, when no other position's lines
    give the number.

    Not to be confused with ingest's floor, which ingest also calls a
    borrowed number: that one is a backing borrowed from the replies somebody
    opened, and its row carries its own note (see _FLOOR_NOTE).
    """
    values = {}
    for line in (pos.last_analysis or []):
        if not isinstance(line, dict):
            continue
        pv = line.get('pv')
        uci = line.get('move') or (pv[0] if isinstance(pv, list) and pv
                                   else None)
        value = line.get('eval_cp')
        if uci and value is not None:
            values.setdefault(uci, set()).add(value)
    return values


# ONE BUDGET FOR A REQUEST THAT BUILDS MANY TABLES.  Each table may spend up
# to the backup's own 1 s on its returning moves (ingest.BACKED_CYCLE_MAX_SECONDS),
# and api_principal_variations builds up to 26 of them.  Inside
# ``_line_walk_budget`` they share this many seconds; once spent, the tables
# that remain show stored values, exactly as when one table's budget runs out.
LINE_WALK_REQUEST_SECONDS = 1.5
_line_walk_deadline = contextvars.ContextVar('_line_walk_deadline',
                                             default=None)


@contextlib.contextmanager
def _line_walk_budget(seconds=None):
    """Share one deadline among every line walk made inside the block."""
    token = _line_walk_deadline.set(
        time.monotonic() + (LINE_WALK_REQUEST_SECONDS if seconds is None
                            else seconds))
    try:
        yield
    finally:
        _line_walk_deadline.reset(token)


def _repetition_moves(pos, route_keys=None, detail=None):
    """The moves of this table valued on the line: ``{uci: (value, repeats)}``.

    Un nodo que publica un cero de repeticion tiene que enseñar ese cero en la
    fila de la que sale, o el visitante lee una cabecera a 0 sobre una tabla en
    la que la mejor jugada dice +9 y no hay forma de saber de donde sale
    ninguno de los dos (Wolfram, 12-ago: "0 was propagated from repetition
    somehow but was not displayed at child node").

    The question used to be asked only when the position published exactly
    0.  That left out a returning move the backup values at its way out of
    the loop (+29, say): the row then showed the number its position stores,
    which came round the loop (+1141), tied with the real best move.  So it
    is asked of every open position.

    ``route_keys`` is the line the visitor came by, this position included
    (see _route_prefix_keys).  Without one the line is this position alone,
    as the backup reads it (see ingest.line_moves).  A proven position never
    reads its children, and pays nothing.

    ``detail``, when given, receives where each returning line comes back
    and who leaves it (see ingest.line_moves).
    """
    if pos.status != 'UNKNOWN':
        return {}
    deadline = _line_walk_deadline.get()
    if deadline is not None and time.monotonic() >= deadline:
        return {}             # the request's budget is spent: stored values
    return ingest.line_moves(pos, frozenset(route_keys or ()),
                             deadline=deadline, detail=detail)


# A returning line longer than this is cut in the chip: its head says where
# it goes, its tail what brings it back, and the tooltip has it whole.
RETURNS_CHIP_MAX_PLIES = 6


def _returning_lines(pos, detail):
    """``{uci: {...}}``: the words of each returning row, from ``detail``.

    The chip used to say only "returns", which reads as if the move itself
    repeated, when the line comes back a few plies later (26-Nov-2026: "one
    ply off").  So it says where: "returns after …Bf8 Bh6 Be7", and the
    tooltip says who leaves the loop and with what, the move the backup
    took the value from.

    The positions on the way back are known by key from the walk; their
    FENs, which SAN needs, come in ONE query for the whole table, and only
    when some row returns.
    """
    if not detail:
        return {}
    keys = {key for item in detail.values() for key, _m in item['path']}
    fens = dict(Position.objects.filter(key__in=keys)
                .values_list('key', 'fen'))
    out = {}
    for uci, item in detail.items():
        path = item['path']
        if not all(key in fens for key, _m in path):
            continue
        sans = [move_names.san(fens[key], move) for key, move in path]
        ucis = [move for _k, move in path]
        lead = '…' if fens[path[0][0]].split()[1] == 'b' else ''
        if len(path) > RETURNS_CHIP_MAX_PLIES:
            short_san = sans[:3] + ['…'] + sans[-2:]
            short_uci = ucis[:3] + ['…'] + ucis[-2:]
        else:
            short_san, short_uci = sans, ucis
        exit_info = None
        if item['exit'] is not None:
            index, move, value = item['exit']
            fen = fens[path[index][0]]
            white = fen.split()[1] == 'w'
            exit_info = {
                'index': index, 'uci': move,
                'san': move_names.san(fen, move),
                'side': 'White' if white else 'Black',
                # From the side that leaves, in pawns as the White view of
                # the table prints them.
                'pawns': _signed_pawns(None if value is None else (
                    value if white else -value)),
                'value': value}
        out[uci] = {'ucis': ucis, 'sans': sans, 'lead': lead,
                    'short_san': ' '.join(short_san),
                    'short_uci': ' '.join(short_uci),
                    'full_san': lead + ' '.join(sans),
                    'plies': len(path), 'exit': exit_info}
    return out


def _signed_pawns(cp):
    """``+0.29``, ``−1.50``, ``0.00``: centipawns as the White view prints."""
    if cp is None:
        return ''
    sign = '+' if cp > 0 else '−' if cp < 0 else ''
    return f'{sign}{abs(cp) / 100:.2f}'


def _child_moves(pos, route_keys=None):
    """Tabla de hijos en perspectiva DEL QUE MUEVE (convencion chessdb.cn).

    ``route_keys``, the line the visitor came by (see _route_prefix_keys),
    decides what a move that comes back to it is worth.  A move that lands
    on the line is a repetition, worth 0 (``repetition``); a move whose own
    line comes back to it is worth its value on that line (``returns``,
    ``line_value``).  Without a route the line is this position alone, as
    the backup reads it.  Stored values are never touched: this is what the
    moves are worth BY THIS PATH (invariant 6).

    El almacenamiento interno sigue siendo White-POV; solo la vista voltea —
    exactamente UN cambio de signo por ply mostrado.
    Cada fila muestra el MEJOR CONOCIMIENTO ACTUAL del hijo (status probado >
    backed > eval puntual); ``point`` conserva la eval puntual cruda para que
    el respaldo nunca borre lo que el motor dijo de verdad.

    Orden: UNO solo, y es el VALOR — ``-rank``.  El ``rank`` es el de siempre
    (el score en perspectiva del que mueve, con los desempates de distancia de
    mate dentro de las victorias y de las derrotas) y trae ademas los tres
    centinelas que colocan los EXTREMOS de la tabla: victoria probada arriba
    del todo, derrota probada abajo del todo, y "sin analizar" justo encima de
    la derrota.  Entre esos extremos no hay particiones: una jugada abierta se
    ordena por su mejor valor conocido y da igual de donde salga el numero.
    Rows of equal rank are a tie, and the tie goes to the arrow's move and
    then to the move itself (§ _first_among_equals), never to the order the
    database returns the edges in.

    Hubo una particion por procedencia — un ``tier`` que ponia lo buscado por
    encima de lo sembrado — y duro dos dias.  Rompia la tabla justo donde mas
    se mira: en ``ab19c3e4...`` la linea 2 del propio motor (g7g6, -625) salia
    en el puesto 11, debajo de a8a7 (-1534), d8d6 (-1684) y a6a5 (-1732),
    porque aquellas tres tenian busqueda propia y g7g6 era una siembra.
    Feedback del reporte, literal: "the moves with captions are not sorted in
    correct order with other moves" / "return all the stuff as it was like 2
    days ago without stupid captions on moves and kekega sorting orders".

    Y es que una tabla de jugadas es un TABLERO, no un inventario: se lee de
    arriba abajo preguntando "que es lo mejor aqui", y una fila que vale -625
    no puede ir debajo de una que vale -1732 por muy comprobada que este la
    segunda.  Lo que la particion queria advertir — "de este numero no hay
    busqueda propia detras" — se sigue diciendo entero, pero donde no estorba
    al orden: en la tinta de la celda y en su tooltip (§ ``_claim_note``).
    Ese aviso es el mismo que ya daba el frontier para elegir que comprar
    (§ ``ingest._frontier_rank``), que ordena por valor y solo por valor.

    One provenance does take a word in the row again: ``borrowed``
    (see _own_line_values), a number nothing has searched and no line of
    this position gives, which the header can disagree with until the move
    is searched.  The word sits beside the number and moves no row either.

    ``tier`` sobrevive como DATO de la fila — de que esta hecho el numero — y
    ya no toca la clave de ordenacion:

      4  victoria probada del que mueve
      3  conocimiento de MOTOR: eval propia con nodos detras, respaldo con
         busqueda de verdad debajo, o tablas probadas
      2  valor CAMINADO (``walked``, § ``_walked_value``): nadie ha buscado en
         esta posicion — ni respaldo con peso ni busqueda propia — asi que el
         numero sale de una linea, caminada a mano o sembrada del MultiPV del
         padre
      1  sin analizar
      0  derrota probada"""
    stm_white = pos.fen.split()[1] == 'w'
    win = 'WHITE_WIN' if stm_white else 'BLACK_WIN'
    loss = 'BLACK_WIN' if stm_white else 'WHITE_WIN'
    # A proven position quotes its verdict and never reads its children's
    # values (see ingest._backed_for), so its rows keep theirs.
    on_route = (frozenset(route_keys or ()) if pos.status == 'UNKNOWN'
                else frozenset())
    returning_detail = {}
    on_line = _repetition_moves(pos, route_keys, returning_detail)
    returning = _returning_lines(pos, returning_detail)
    moves = []
    edges = list(Edge.objects.filter(parent=pos).select_related('child'))
    numbers = _proof_numbers_for([edge.child.key for edge in edges])
    # Sale del ``last_analysis`` que la fila de arriba ya trae cargado: ni una
    # consulta mas por una tabla de treinta y tantas filas.
    line_numbers = _line_numbers(pos)
    # And the values those lines give each move, from the same loaded column:
    # what tells this position's own numbers from borrowed ones
    # (see _own_line_values).
    own_values = _own_line_values(pos)
    for e in edges:
        c = e.child
        mate = None
        # Motor MIRANDO ESTA JUGADA, el mismo predicado de la fila caminada
        # leido del derecho (§ _walked_value): busqueda propia o respaldo con
        # peso.  Viaja en la fila porque el resumen de la cabecera cuenta lo
        # mismo que la tabla ordena, y dos predicados serian dos historias.
        searched = not _walked_value(c)
        point = None if c.eval_cp is None else (
            c.eval_cp if stm_white else -c.eval_cp)
        backed_plies = 0
        backed_light = False
        walked = False
        if c.status == win:
            score, rank, tier = 10_000, 10_001, 4
        elif c.status == loss:
            score, rank, tier = -10_000, -10_001, 0
        elif c.status == 'DRAW':
            score, rank, tier = 0, 0, 3   # probado: es conocimiento de motor
        elif c.backed_eval is not None or c.eval_cp is not None:
            known = ingest.best_known_eval(c)
            score = known if stm_white else -known
            # El valor de una jugada ABIERTA ordena DENTRO de la banda abierta.
            # Con un solo criterio de orden, los centinelas de los extremos ya
            # no estan protegidos por ningun tier, y un respaldo de ±10.000
            # existe: es el negamax de un hijo ya probado que todavia no ha
            # cerrado a su padre.  Eso es un numero, no un veredicto, y no
            # puede colarse ni por encima de la victoria PROBADA ni por debajo
            # de la fila que no ha tocado nadie.  El score que se PINTA es el
            # de siempre; lo que se acota es el puesto.
            rank = max(-9_999.0, min(9_999.0, float(score)))
            if c.backed_eval is not None and c.backed_eval != c.eval_cp:
                backed_plies = c.backed_plies
            # Territorio VIRGEN de motor, UN solo predicado (§ _walked_value):
            # ni el respaldo trae peso de busqueda ni el nodo tiene busqueda
            # propia, asi que el valor sale de una linea — caminada a mano o
            # sembrada del MultiPV del padre — y da igual cual de las dos, que
            # nadie ha mirado aqui en ninguno de los dos casos.
            walked = _walked_value(c)
            # ``backed_light`` es ese mismo hecho ACLARANDO EL CHIP DE
            # RESPALDO, asi que solo existe donde hay chip que aclarar; la fila
            # sembrada no tiene respaldo ninguno y lleva su propia marca.
            backed_light = walked and bool(backed_plies)
            tier = 2 if walked else 3
        else:
            # sin analizar: encima de perder, debajo de lo caminado
            score, rank, tier = None, -9_999.5, 1
        seen = on_line.get(e.move_uci)
        # A move that lands on the route repeats whatever the walk says, and
        # a move whose line comes back is a repetition when that line's
        # verdict is the draw.
        repetition = c.key in on_route or (seen is not None and seen[1])
        returns = not repetition and seen is not None
        line_value = None
        if repetition:
            # LA FILA DICE LO QUE EL PADRE USA (§ ingest, el bloque de la
            # repeticion).  Por esta arista el respaldo de arriba no usa el
            # numero del hijo sino las tablas de la repeticion, y la tabla
            # tiene que enseñar ESE numero: la cabecera publicaba un 0 que
            # ninguna fila decia mientras esta pintaba el numero circular del
            # hijo, que es el sintoma (b) del 12-ago.  Pierde ademas el chip
            # de respaldo: ese chip promete una espina que baja hasta un
            # origen, y lo que hay debajo es un bucle que vuelve aqui.  El de
            # repeticion lo dice en su lugar.
            #
            # Y el numero deja de contar como conocimiento de motor (tier 2):
            # de esta jugada el motor habra dicho lo que sea, pero el 0 de la
            # celda no lo ha medido nadie.  ``walked`` se queda en falso — la
            # procedencia de este numero no es una linea sembrada sino una
            # repeticion, y para eso esta su propia marca.
            score, rank, tier = 0, 0.0, 2
            backed_plies, backed_light, walked = 0, False, False
            line_value = 0
        elif returns:
            # THE LINE COMES BACK, AND SOMEBODY ON IT LEAVES THE LOOP
            # (see ingest._resolve_returning_children).  The number the
            # move's position stores went round the loop, through the very
            # position it is being read from; on this line the move is worth
            # the best way out, which is what the backup uses.  The backed
            # chip goes for the reason the repetition row loses it: the chain
            # it would jump down is the loop.
            score = seen[0] if stm_white else -seen[0]
            rank = max(-9_999.0, min(9_999.0, float(score)))
            backed_plies, backed_light, walked = 0, False, False
            line_value = score
        # THE ROW SAYS WHAT THE POSITION DOES WITH IT (see ingest.is_floor).
        # A move nobody searched, valued from the replies somebody opened,
        # holds a floor; when it lies outside this position's current lines
        # and claims to beat the last of them, the backup does not take it,
        # and neither does the arrow.  The number stays where its value puts
        # it, because the table orders by value and by nothing else, and the
        # ink and the tooltip say the rest.
        floor = (line_value is None
                 and ingest.refuses_floor(pos, c, e.move_uci))
        # A NUMBER THIS POSITION NEVER SAID (see _own_line_values).  Nothing
        # has searched the move, the number is the claim the child stores (a
        # backing has its chip, a floor its note, a repetition its zero), and
        # no line of this position gives the move that value.  Like ``walked``
        # it touches neither the order nor the tier.
        #
        foreign = (walked and not backed_plies and not floor
                   and ingest.best_known_eval(c)
                   not in own_values.get(e.move_uci, ()))
        # The CHIP only beside lines of its own.  A position no search has
        # reached has no number of its own to tell a borrowed one from: every
        # row came from another position, all of them took the chip, and the
        # table said nothing the header's summary ("0 searched") does not
        # (e08e2d14, 29-Oct-2026: five rows, five chips, "borrowed scam, i
        # think this is too much").  The tooltip still says where the number
        # is from (``foreign``), and never credits a pass that never ran.
        borrowed = foreign and bool(own_values)
        if c.status in (win, loss) and not repetition:
            # distancia de mate: mate_in propagado por minimax; fallback a la
            # linea verificada. La jugada de la fila cuenta como primer ply.
            plies = None
            if c.mate_in is not None:
                plies = 1 + c.mate_in
            elif c.closure == 'TERMINAL':
                plies = 1
            elif (c.closure == 'MATE_PV' and c.won_line
                  and c.proof != 'TB_LINE'):
                plies = 1 + len(c.won_line.split())
            if plies is not None:
                n = (plies + 1) // 2
                mate = n if c.status == win else -n
                # mates cortos primero al ganar; resistencia larga primero al perder
                rank += ((999 - min(n, 999)) if c.status == win
                         else min(n, 999)) * 1e-3
        pn, dn = numbers.get(c.key, (None, None))
        moves.append({'uci': e.move_uci, 'key': c.key, 'status': c.status,
                      # MISMO predicado que cuenta el boton de la cabecera
                      # (§ ingest.is_unexplored): la fila y el boton tienen
                      # que hablar de la misma poblacion o el numero miente.
                      'unexplored': ingest.is_unexplored(c),
                      'pn_h': None if pn is None else proof.format_number(pn),
                      'dn_h': None if dn is None else proof.format_number(dn),
                      'closure': c.closure, 'score': score, 'rank': rank,
                      # De que esta hecho el numero (§ docstring): el orden
                      # pregunta primero por esto y solo despues por el score.
                      'tier': tier,
                      'mate': mate, 'point': point,
                      'backed_plies': backed_plies,
                      # The move's own backing depth, whatever the chip
                      # shows: ``backed_plies`` above is the chip's (zero
                      # where the backed value is the move's own search, or
                      # the move is solved or a repetition).  None when the
                      # position has no backed value at all (seaside_cliff,
                      # 5-Nov-2026: an API client read the chip's zero as the
                      # node's).
                      'node_backed_plies': (c.backed_plies
                                            if c.backed_eval is not None
                                            else None),
                      'backed': bool(backed_plies),
                      'backed_light': backed_light,
                      # Esta jugada vuelve a la posicion que la esta valorando
                      # (§ _repetition_moves): el numero de la celda son las
                      # tablas que el respaldo de arriba usa por esta arista.
                      'repetition': repetition,
                      # The move's line comes back to this one and the row
                      # shows its value on the line (``line_value``, from the
                      # side to move, also set on a repetition row: 0).
                      # None wherever the row shows what its position stores.
                      'returns': returns,
                      'line_value': line_value,
                      # Where that line comes back and who leaves it (see
                      # _returning_lines), for the chip and its tooltip.
                      # None wherever the walk could not say.
                      'returning': (returning.get(e.move_uci)
                                    if returns else None),
                      # Lo que decide el tier viaja en la fila: la marca que
                      # pinta la plantilla y el orden tienen que salir del
                      # MISMO hecho o la tabla vuelve a decir dos cosas.
                      'walked': walked,
                      # De QUE linea vigente es esta jugada la primera, si lo
                      # es (§ _line_numbers).  No toca ni el tier ni el orden
                      # ni el resumen de la cabecera: solo afina la redaccion
                      # del aviso de abajo.
                      'line_no': line_numbers.get(e.move_uci),
                      # El aviso de "este numero no lo avala ninguna busqueda
                      # suya", para el tooltip de la celda del eval.  Existe
                      # exactamente donde antes iba el chip mudo de la fila:
                      # caminado y sin respaldo que lo explique por su cuenta.
                      'claim': (_FLOOR_NOTE if floor else
                                _claim_note(line_numbers.get(e.move_uci),
                                            _line_value(pos,
                                                        line_numbers.get(e.move_uci),
                                                        stm_white),
                                            score, foreign)
                                if walked and not backed_plies else None),
                      # A floor this position does not take: never the
                      # recommended move (§ _arrow_move), and flagged in the
                      # API so a client that sorts the rows itself can tell.
                      'floor': floor,
                      # The one provenance the row spends a word on: a number
                      # nothing has searched and no line of this position
                      # gives, which the header can disagree with.
                      'borrowed': borrowed,
                      'searched': searched,
                      'own_search': _own_search(point, c.nodes_invested),
                      'mate_str': None if mate is None else
                      # "M3", not "≤M3" (seaside_cliff, 5-Nov-2026): the
                      # distance is an upper bound, which the docs say once
                      # instead of every row.
                      (f'M{mate}' if mate > 0 else f'-M{-mate}'),
                      'visits': c.visits, 'css': _move_css(c.status, score, win)})
    # Value first and nothing else decides the order; what follows only
    # breaks ties (§ _first_among_equals).  Among equal ranks a row the
    # backup refuses goes after the ones it can stand on, and the arrow's
    # move leads the rest, so the top row and the arrow are the same move
    # whenever the top is a tie.
    first = _first_among_equals(moves, pos)
    moves.sort(key=lambda m: (-m['rank'], m['floor'], m['uci'] != first,
                              m['uci']))
    return moves


def _budget_label(nodes):
    """A budget as the depth slider names it: '128M', '512M', '2B'.

    Every budget the tree buys is a whole number of millions, so this is
    ``depth.short_nodes``; anything else gets ``_human``'s form rather than
    eleven digits with commas in a narrow column.
    """
    label = depth.short_nodes(nodes)
    return label if label[-1] in 'MB' else _human(nodes)


def _with_search_depth(moves):
    """Each row's deepest search, read for the whole table in ONE aggregate.

    The last column of the move table was the visit count.  BManBJ,
    29-Oct-2026 in #suggestions: "instead of showing the number of visits, it
    would be more useful to see with which node budget that position was
    analyzed with. Especially with now being able to multi select moves from
    a position I don't want to accidentally queue something for 2B when on
    its first visit it was analyzed at 512M".  So the column shows the budget
    of the deepest search each move's position has had, and the visits move
    to its tooltip.

    THE SOURCE IS THE TASKS THAT RAN (§ ``ingest.searched_budgets``):
    COMPLETED with nodes, at the budget they were bought at.  The other
    candidates each answer a different question:

    * ``ingest.request_ladder_state`` reads every COMPLETED row, absorbed
      ones included, and an absorbed row bought its rung without anybody
      searching (§ ``ingest.absorb_tasks``);
    * the ``_budget`` of the showcase lines and ``Position.analysis_passes``
      hold the nodes a pass reported, which are not its rung (a search
      reports a little more than its budget, or less when it stops early),
      and the passes are kept only since 15-Aug and only the last six;
    * ``nodes_invested`` adds every pass up, so four searches of 128M read as
      one of 512M.

    And it is the same line a chosen depth in the multi-select is held to
    (``only_if_missing``, § ``_request_moves``): a move this column shows at
    512M is a move a 512M request skips, and one it shows lower or not at
    all is a move that request buys.  The page and the button cannot
    disagree.

    Rows of the tree only: an off-tree move has no position to have been
    searched, and its cell says so on its own.  The rows come back with
    ``searched_nodes`` (None when no search has reached the position) and
    its label ``searched_h``.
    """
    deepest = ingest.searched_budgets([move['key'] for move in moves])
    for move in moves:
        nodes = deepest.get(move['key'])
        move['searched_nodes'] = nodes
        move['searched_h'] = None if nodes is None else _budget_label(nodes)
    return moves


def home(request):
    now = timezone.now()
    # Los tres agregados que barrian la tabla entera salen de la instantanea
    # compartida, no de esta peticion (§ metrics, "lo caro de la portada").
    # Siguen siendo conteos EXACTOS; lo unico que cambia es que son de hace un
    # rato, y ese rato viaja con ellos hasta el tooltip.
    totals = metrics.tree_totals(now=now)
    total, closed = totals['total'], totals['closed']
    nodes = totals['nodes']
    # Y estos cuatro TAMBIEN salen de la instantanea compartida desde hoy.  Se
    # quedaron en vivo porque eran "consultas indexadas y baratas", y a 3,5M de
    # filas lo eran; a 12,8M los cuatro recorren (§ metrics, "actividad").
    # Siguen siendo los MISMOS conteos exactos y siguen pintandose igual: lo
    # unico que cambia es que se miden una vez por ciclo del servicio en vez de
    # una vez por visitante.
    activity = metrics.activity_totals(now=now)
    analyses = activity['analyses']
    requested = activity['requested']
    closed_24h = activity['closed_24h']
    nodes_24h = activity['nodes_24h']
    # UNA lectura de la raiz para las dos cosas que la necesitan: la tabla de
    # primeras jugadas y el tablero de abajo.  Eran dos consultas de la misma
    # fila, y ademas dos ramas distintas para "la raiz no existe" — la de aqui
    # pintaba la tabla vacia mientras la de abajo la creaba de todas formas.
    root = ingest.get_or_create_position(logic.start_fen())
    root_key = root.key
    first_moves = _child_moves(root)
    solved_first = sum(1 for m in first_moves if m['status'] != 'UNKNOWN')
    solved_pct = round(100.0 * closed / total, 1) if total else 0.0
    live_cutoff = now - timedelta(seconds=180)
    live_pings = list(WorkerPing.objects.filter(last_seen__gte=live_cutoff)
                      .order_by('machine'))
    lease_cutoff = now - timedelta(minutes=LEASE_MINUTES)
    legacy_display_cutoff = now - timedelta(minutes=LEGACY_DISPLAY_MINUTES)
    candidate_leases = list(AnalysisTask.objects.filter(
        state='LEASED',
    ).filter(
        Q(lease_token='', leased_at__gte=legacy_display_cutoff)
        | Q(lease_token__gt='', lease_heartbeat_at__gte=lease_cutoff)
        | Q(lease_token__gt='', lease_heartbeat_at__isnull=True,
            leased_at__gte=lease_cutoff)
    ).select_related('position').order_by('machine', 'leased_at', 'id'))
    legacy_leases_by_machine = {}
    leases_by_id = {task.id: task for task in candidate_leases}
    for task in candidate_leases:
        if not task.lease_token:
            legacy_leases_by_machine.setdefault(task.machine, task)
    # Prefer the exact task from a fresh worker. Still-valid leases remain a
    # compatibility fallback for the previous worker build, which only touched
    # WorkerPing at lease/submit boundaries.
    leased = []
    selected_ids = set()
    selected_machines = set()
    for ping in live_pings:
        task = leases_by_id.get(ping.current_task_id)
        if task is None:
            # Old workers did not publish an exact task heartbeat. Modern
            # workers deliberately clear current_task_id when engine nodes
            # stop advancing, so falling back for tokenized leases would call
            # a hung engine "Now analyzing" for up to another hour.
            task = legacy_leases_by_machine.get(ping.machine)
        if task is not None:
            leased.append(task)
            selected_ids.add(task.id)
            selected_machines.add(task.machine)
    for task in candidate_leases:
        if task.lease_token:
            continue
        if task.id in selected_ids or task.machine in selected_machines:
            continue
        leased.append(task)
        selected_machines.add(task.machine)
    leased = leased[:5]
    leased_keys = {t.position_id for t in leased}
    # La cima de la cola, y SOLO la clave.  Un ``Position`` entero arrastra la
    # FEN, la ``won_line`` y el ``last_analysis`` — un JSON de MultiPV por
    # fila — y de las cinco filas que se pintan no se usa ni una de esas
    # columnas: solo la clave, para el rotulo y el enlace.  La resuelve el
    # indice de ``priority`` bajando desde arriba y descartando lo cerrado (el
    # compuesto ``atomic_pos_queue`` que se creo para esto lo dejo de escoger
    # el planificador y se borro en la migracion 0075).
    upnext_keys = []
    for key in (Position.objects.filter(status='UNKNOWN', priority__gt=-1e8)
                .order_by('-priority').values_list('key', flat=True)[:12]):
        if key in leased_keys:
            continue
        upnext_keys.append(key)
        if len(upnext_keys) >= 5:
            break
    # The milestones moved to a page of their own (§ milestones_page).
    # Con el nombre de apertura, como las colas (rhaxier, 10-nov-2026): sale
    # de la misma lectura que el rotulo, asi que nombra la linea que se pinta.
    labels = _line_readings_many(
        [task.position_id for task in leased] + upnext_keys)
    pending_meta = {}
    for pid, source, route in (AnalysisTask.objects.filter(
            position_id__in=upnext_keys,
            state=AnalysisTask.TState.PENDING)
            .order_by('position_id', 'generation')
            .values_list('position_id', 'source', 'route')):
        pending_meta.setdefault(pid, (source, route))
    # Las diez rutas de las dos columnas se resuelven de una vez: una sola
    # lectura de la cache compartida en lugar de diez, y las que falten se
    # rejuegan aqui.  Por eso ``pending_meta`` se lee antes de pintar nada —
    # las rutas de "Up next" viven en el, y buscarlas fila a fila era pedirle
    # a la cache diez viajes para contestar lo mismo.
    routes = _route_labels_many(
        [(task.route, task.position_id) for task in leased]
        + [(pending_meta.get(key, ('', ''))[1], key) for key in upnext_keys])
    analyzing = []
    for task in leased:
        preview, full, opening = labels.get(task.position_id, ('', '', ''))
        routed = routes.get((task.route, task.position_id))
        if routed is not None:
            preview, full, opening = routed[:3]
        analyzing.append({'key': task.position_id,
                          'san': preview or 'start position',
                          'full': full or 'start position',
                          'budget': _human(task.budget_nodes),
                          'machine': task.machine,
                          'source': task.source,
                          'opening': opening,
                          'play': task.route if routed is not None else ''})
    upnext = []
    for key in upnext_keys:
        preview, full, opening = labels.get(key, ('', '', ''))
        source, route = pending_meta.get(key, ('', ''))
        routed = routes.get((route, key))
        if routed is not None:
            preview, full, opening = routed[:3]
        upnext.append({'key': key,
                       'san': preview or 'start position',
                       'full': full or 'start position',
                       'source': source,
                       'opening': opening,
                       'play': route if routed is not None else ''})
    root_legal_ucis = logic.legal_moves(root.fen)
    # The first moves in SAN, read off the root with its legal moves: no
    # query and no move generation (§ san).
    root_sans = move_names.sans(root.fen, root_legal_ucis
                                + [m['uci'] for m in first_moves],
                                legal=root_legal_ucis)
    # The name a first move enters, as the explorer prints under its moves
    # (rhaxier, 10-Nov-2026): one read of the approved map for the table.
    names = community_names.approved_map()
    for move in first_moves:
        move['san'] = root_sans.get(move['uci'], move['uci'])
        move['enters_opening'] = _exact_child_opening(
            move['key'], None, names=names)
    compute = worker_metrics()
    root_pn, root_dn = proof.headline_numbers()
    return render(request, 'atomicdb/home.html', {
        **_suggestions_badge(request),
        **_proof_health(now),
        **_campaign_context(request),
        # The contributors leaderboard and the milestones have pages of their
        # own (§ contributors_page, milestones_page).  Home shows the top of
        # both boards again and links to the full page.
        **contributors.leaderboard(
            now=now, limit=contributors.HOME_LEADERBOARD_ROWS),
        'root_pn_h': proof.format_number(root_pn),
        'root_dn_h': proof.format_number(root_dn),
        'has_proof_numbers': root_pn is not None,
        # The start position's value over time, from the shared cache.
        'analyzing': analyzing, 'upnext': upnext,
        'total_h': _human(total), 'closed_h': _human(closed),
        'analyses_h': _human(analyses), 'nodes_h': _human(nodes),
        'requested_h': _human(requested),
        # La hora a la que se contaron los tres de arriba, para el tooltip.
        # Va al lado del numero porque la alternativa — no decirlo — seria
        # dejar que se lea como "ahora mismo", que es lo unico que no es.
        'counters_at': totals['measured_at'],
        'workers_h': _human(compute['workers']),
        'cores_h': _human(compute['cores']),
        'compute_nps_h': _human(compute['nps']),
        'positions_pm_h': (f"{compute['positions_per_minute']:.1f}"
                           if compute['positions_per_minute'] < 100
                           else _human(round(compute['positions_per_minute']))),
        'solved_first': solved_first, 'n_first': len(first_moves),
        'solved_pct': solved_pct,
        'closed_24h_h': _human(closed_24h), 'nodes_24h_h': _human(nodes_24h),
        'first_moves': first_moves,
        'root_key': root_key, 'board': _ctx_board(root.fen),
        'board_fen': root.fen,
        'board_turn': 'white' if root.fen.split()[1] == 'w' else 'black',
        'board_key': root.key, 'best_move': root.best_move, 'board_play': '',
        'legal_ucis': root_legal_ucis,
        'legal_move_links': [
            {'uci': uci, 'san': root_sans.get(uci, uci),
             'url': _goto_url(root.key, uci, [])}
            for uci in root_legal_ucis
        ]})


# How many milestones the page lists: the twelve the home page used to show.
MILESTONES_SHOWN = 12


def contributors_page(request):
    """The contributors leaderboard, the section the home page used to carry.

    It comes from the shared fleet snapshot, with its own one-minute cache,
    so the page costs no query per contributor (§ contributors.leaderboard),
    and the URL adds the same short page cache as the workers page.
    """
    return render(request, 'atomicdb/contributors.html', {
        **_suggestions_badge(request),
        **contributors.leaderboard(
            now=timezone.now(),
            all_time_limit=contributors.FULL_LEADERBOARD_ROWS,
            with_today=True),
        'contrib_shown': contributors.LEADERBOARD_ROWS,
        'contrib_shown_neg': -contributors.LEADERBOARD_ROWS,
        'contrib_shown_slice': f':{contributors.LEADERBOARD_ROWS}',
        'contrib_rest_slice': f'{contributors.LEADERBOARD_ROWS}:',
    })


def clubs_page(request, slug=None):
    """The node clubs and, for one of them, every account in it.

    Built from the shared fleet snapshot plus one read of the small
    worker/account pairs, kept for a minute (§ contributors.clubs); the URL
    adds the same short page cache as the contributors page.
    """
    context = contributors.present_clubs(
        slug=None if slug is None else slug.lower()[:16])
    if context is None:
        return render(request, 'atomicdb/missing.html', {
            'missing_note': 'There is no club with that name.',
        }, status=404)
    return render(request, 'atomicdb/clubs.html', {
        **_suggestions_badge(request), **context})


def milestones_page(request):
    """The latest milestones, the feed the home page used to end with.

    The kinds the feed hides are filtered in the query, not after the cut, so
    a night of internal events does not leave the list short and no label is
    paid for a row that is thrown away (§ FEED_HIDDEN_KINDS).  The labels of
    every row come in one batch (§ _line_labels_many).
    """
    rows = list(DBEvent.objects.exclude(kind__in=FEED_HIDDEN_KINDS)
                .order_by('-ts')[:MILESTONES_SHOWN])
    labels = _line_labels_many(
        [(row.payload or {}).get('key', '') for row in rows])
    return render(request, 'atomicdb/milestones.html', {
        **_suggestions_badge(request),
        'events': _friendly_events(rows, labels),
    })


# Cuatro, cinco o seis campos.  Un FEN pegado de un GUI o de un chat llega a
# menudo con el contador de 50 y sin el numero de jugada, y rechazarlo por eso
# es rechazar al usuario por un detalle que ademas da igual: la identidad
# canonica pone los dos contadores a cero de todas formas.
FEN_SHAPE = re.compile(
    r'^[pnbrqkPNBRQK1-8]+(/[pnbrqkPNBRQK1-8]+){7} [wb]'
    r' (-|[KQkqA-Ha-h]+) (-|[a-h][36])( \d+)?( \d+)?$')


class PublicFenError(ValueError):
    """A public FEN that cannot be turned into a position, and why.

    The reason matters: "this is not a legal atomic position" and "we do not
    have this position yet" are different answers, and answering the first
    with the second is how a visitor concludes the site is broken.
    """

    def __init__(self, reason, detail=''):
        super().__init__(detail or reason)
        self.reason = reason


def _parse_public_fen(raw):
    """Validacion estricta de FEN publica ANTES de pasarla a pyffish."""
    raw = ' '.join(raw.replace('_', ' ').split())
    if not raw:
        raise PublicFenError('empty', 'no FEN given')
    if len(raw) > 100:
        raise PublicFenError('malformed', 'FEN is too long')
    if not FEN_SHAPE.match(raw):
        raise PublicFenError(
            'malformed',
            'expected "board side castling en-passant [halfmove] [fullmove]"')
    board = raw.split()[0]
    if board.count('K') != 1 or board.count('k') != 1:
        raise PublicFenError('kings', 'an atomic position needs exactly one '
                                      'king per side')
    for rank in board.split('/'):
        if sum(int(c) if c.isdigit() else 1 for c in rank) != 8:
            raise PublicFenError('ranks', 'every rank must describe 8 squares')
    fields = raw.split()
    # The canonical identity zeroes both counters anyway, so a missing one is
    # not information we lose: it is information that never mattered.
    while len(fields) < 6:
        fields.append('0' if len(fields) == 4 else '1')
    try:
        fen = logic.canonical_fen(' '.join(fields))
        logic.legal_moves(fen)   # pyffish la acepta
    except PublicFenError:
        raise
    except Exception as error:
        raise PublicFenError('illegal',
                             'the atomic rules reject this position')             from error
    return fen


# El cajetin dice FEN, pero el portapapeles del visitante trae lo que trae:
# la gente pega lineas PGN enteras y "FEN is too long" es responderle al
# formato en vez de a la persona.  Un PGN se reconoce, se camina desde la
# posicion inicial y aterriza en la posicion final de la linea.
PGN_MAX_CHARS = 20_000
PGN_MAX_PLIES = 300
_PGN_RESULTS = {'1-0', '0-1', '1/2-1/2', '*'}
_MOVETEXT_HINT = re.compile(
    r'^\[|(^|\s)\d+\.|(^|\s)[O0]-[O0]'
    r'|^[KQRBN]?[a-h]?[1-8]?x?[a-h][1-8](=[QRBN])?[+#]?(\s|$)')


def _looks_like_movetext(raw):
    return bool(_MOVETEXT_HINT.search(raw.strip()))


def _pgn_tokens(raw):
    """SAN de la linea principal: fuera cabeceras, comentarios, variantes,
    NAGs, numeros de jugada y resultado."""
    text = re.sub(r'\[[^\]]*\]', ' ', raw)
    text = re.sub(r'\{[^}]*\}', ' ', text)
    text = re.sub(r'\$\d+', ' ', text)
    depth, keep = 0, []
    for ch in text:
        if ch == '(':
            depth += 1
        elif ch == ')':
            depth = max(0, depth - 1)
        elif depth == 0:
            keep.append(ch)
    tokens = []
    for item in ''.join(keep).split():
        if item in _PGN_RESULTS:
            continue
        item = re.sub(r'^\d+\.{0,3}', '', item)     # "12.", "12...", "12.Nf3"
        item = item.rstrip('!?+#')
        if item:
            tokens.append(item)
    return tokens


def _uci_for_san(fen, token):
    """La UCI legal cuyo SAN es ``token``, o None.

    La heuristica propia (tablero parseado del FEN) deja 1-3 candidatas y
    solo entonces se le pregunta a pyffish, porque ``get_san`` reconstruye la
    variante en cada llamada y un barrido ciego por ply seria un segundo por
    jugada en el peor caso.
    """
    import pyffish as pf

    legal = logic.legal_moves(fen)
    board, stm = fen.split()[0], fen.split()[1]
    piece_at = {}
    for rank_index, rank in enumerate(board.split('/')):
        file_index = 0
        for ch in rank:
            if ch.isdigit():
                file_index += int(ch)
            else:
                piece_at[chr(ord('a') + file_index) + str(8 - rank_index)] = ch
                file_index += 1

    bare = token.rstrip('+#')
    castle = bare.replace('0', 'O')
    if castle in ('O-O', 'O-O-O'):
        king = 'K' if stm == 'w' else 'k'
        wings = ('g', 'h') if castle == 'O-O' else ('c', 'a')
        # FSF emite el enroque como rey-a-torre o rey-dos-columnas segun la
        # convencion; se aceptan las dos y decide el SAN generado.
        candidates = [uci for uci in legal
                      if piece_at.get(uci[:2]) == king and uci[0] == 'e'
                      and uci[2] in wings]
        bare = castle
    else:
        match = re.match(
            r'^([KQRBN]?)([a-h]?)([1-8]?)x?([a-h][1-8])(=?([QRBN]))?$', bare)
        if match is None:
            return None
        piece, from_file, from_rank, target, _raw_promo, promo = match.groups()
        candidates = []
        for uci in legal:
            src, dst = uci[:2], uci[2:4]
            if dst != target:
                continue
            if piece_at.get(src, '?').upper() != (piece or 'P'):
                continue
            if from_file and src[0] != from_file:
                continue
            if from_rank and src[1] != from_rank:
                continue
            if promo:
                if len(uci) < 5 or uci[4].upper() != promo:
                    continue
            elif len(uci) >= 5:
                continue
            candidates.append(uci)
    if len(candidates) == 1:
        return candidates[0]

    def san_matches(uci):
        try:
            produced = pf.get_san('atomic', fen, uci).rstrip('+#')
        except Exception:
            return False
        return produced == bare or produced.replace('=', '') == \
            bare.replace('=', '')

    matches = [uci for uci in (candidates or legal) if san_matches(uci)]
    return matches[0] if len(matches) == 1 else None


# Una partida que no empieza en la inicial lo dice en su cabecera FEN, y
# caminarla desde la inicial es contestar otra pregunta (cz_eclipsia, 3-nov).
_PGN_FEN_HEADER = re.compile(r'\[\s*FEN\s+"([^"]*)"\s*\]', re.IGNORECASE)


def _pgn_start(raw):
    """La posicion de salida del PGN y su numero de jugada."""
    header = _PGN_FEN_HEADER.search(raw)
    if header is None:
        return logic.start_fen(), 1
    try:
        fen = _parse_public_fen(header.group(1))
    except PublicFenError as error:
        raise PublicFenError(error.reason,
                             f'FEN header: {error}') from error
    fields = header.group(1).split()
    number = int(fields[5]) if len(fields) > 5 and fields[5].isdigit() else 1
    return fen, max(1, number)


def _parse_public_pgn(raw):
    if len(raw) > PGN_MAX_CHARS:
        raise PublicFenError('malformed', 'PGN is too long')
    fen, number = _pgn_start(raw)
    tokens = _pgn_tokens(raw)
    if not tokens:
        if _PGN_FEN_HEADER.search(raw):
            return fen
        raise PublicFenError('empty', 'no moves found in the PGN')
    if len(tokens) > PGN_MAX_PLIES:
        raise PublicFenError('malformed',
                             f'PGN longer than {PGN_MAX_PLIES} plies')
    for token in tokens:
        uci = _uci_for_san(fen, token)
        if uci is None:
            side = 'White' if fen.split()[1] == 'w' else 'Black'
            raise PublicFenError(
                'pgn-move',
                f'move {number} for {side} ("{token}") is not a legal '
                'atomic move at that point of the line')
        if fen.split()[1] == 'b':
            number += 1
        fen = logic.apply_move(fen, uci)
    return logic.canonical_fen(fen)


def _parse_public_position(raw):
    """FEN o PGN: lo que el visitante tenga en el portapapeles."""
    try:
        return _parse_public_fen(raw)
    except PublicFenError as fen_error:
        if not _looks_like_movetext(raw):
            raise fen_error
    return _parse_public_pgn(raw)


def _analysis_line(line, stm_white):
    """Una linea del motor tal y como sale por la API. POV del que mueve.

    Misma convencion que el resto del cuerpo (chessdb.cn) y por el mismo
    motivo: el arbol guarda White-POV, y una respuesta con ``score`` en una
    perspectiva y las lineas en otra es una trampa para el que la lea.  El
    signo se le da la vuelta a las DOS puntuaciones, cp y mate, porque las dos
    salen del mismo sitio y con el mismo criterio (§ engine.analyse).

    ``raw`` viaja tal cual: es literalmente lo que se pidio — la salida cruda
    del motor, como la ensena una GUI — y lo que este bloque anade al lado son
    sus numeros ya leidos, para no obligar a nadie a parsear texto otra vez.
    """
    eval_cp, mate = line.get('eval_cp'), line.get('mate')
    row = {
        'move': line.get('move'),
        'cp': eval_cp if (stm_white or eval_cp is None) else -eval_cp,
        'mate': mate if (stm_white or mate is None) else -mate,
        'pv': line.get('pv') or [],
        # Una PV recortada al guardarla (§ ingest.STORED_PV_MAX_PLIES) se dice,
        # para que nadie lea el ultimo ply como el final de la linea.
        'pv_truncated': bool(line.get('pv_truncated')),
    }
    raw = line.get('raw')
    if isinstance(raw, str) and raw:
        row['raw'] = raw
    row.update(ingest.info_fields(raw))
    return row


def _analysis_block(pos, stm_white):
    """El analisis del motor de una posicion, o ``None`` si no lo hay.

    Peticion de comunidad (Wolfram): "can you add to query result the engine
    output in position ... number of nodes + all PVs from last pass + all PVs
    from earlier wider pass ... and preferably all passes that were done in the
    node, as it is practically useful to know which evaluation engine gave at
    lower depth".  Las tres mitades de esa frase son las tres claves de aqui.

    ``lines`` es el pase VIGENTE y ``previous`` el anterior cuando sobrevive —
    y sobrevive exactamente cuando era mas ancho, que es la politica que ya
    tenia el escaparate desde el 29-jul y que esto no cambia, solo publica.

    ``passes`` es la SERIE: un resumen por pase, del mas nuevo al mas viejo
    (§ Position.analysis_passes).  Se empezo a guardar el 15-ago, asi que en un
    nodo analizado antes de esa fecha la serie empieza en su siguiente pase y
    no antes; ``passes_complete`` lo dice sin que nadie tenga que adivinarlo,
    comparando la serie con las visitas que la posicion lleva acumuladas.

    ``None`` cuando no hay ni lineas ni serie: una clave vacia en un cuerpo que
    ya tiene veinte es ruido, y el resto de este endpoint sigue exactamente
    igual para todo consumidor que existiera antes (§ es ADITIVO).
    """
    stored = [line for line in (pos.last_analysis or [])
              if isinstance(line, dict)]
    passes = [entry for entry in (pos.analysis_passes or [])
              if isinstance(entry, dict)]
    if not stored and not passes:
        return None
    current = [line for line in stored if not line.get('prior_pass')]
    previous = [line for line in stored if line.get('prior_pass')]
    budget = current[0].get('_budget') if current else None
    return {
        'lines': [_analysis_line(line, stm_white) for line in current],
        'previous': [_analysis_line(line, stm_white) for line in previous],
        # El presupuesto del pase que escribio las lineas de arriba, que es lo
        # que las hace comparables con las de ``previous``: un numero de otra
        # profundidad no dice lo mismo aunque este en la misma unidad.
        'budget_nodes': budget if isinstance(budget, int) else None,
        'passes': passes,
        'passes_complete': len(passes) >= (pos.visits or 0),
        'visits': pos.visits,
        'nodes': pos.nodes_invested,
        'seconds': pos.time_invested,
    }


def api_query(request):
    """API publica de consulta por FEN. Scores en perspectiva del que mueve
    (convencion chessdb.cn); el arbol interno almacena White-POV."""
    try:
        fen = _parse_public_fen(request.GET.get('fen', ''))
    except Exception:
        return JsonResponse({'error': 'invalid fen'}, status=400)
    try:
        pos = Position.objects.get(key=logic.key_of(fen))
    except Position.DoesNotExist:
        return JsonResponse({'error': 'unknown position'}, status=404)
    block = _query_block(pos)
    # Opt-in, ``?opening=1``: the last named Atomic opening on the canonical
    # line to this position, ``null`` when the line crosses no named position
    # or is not walkable (rhaxier, 11-nov), and who proposed it when it is a
    # community name.  Naming walks the line back to the root, which costs
    # 200-300 ms cold on a position 40 plies deep against ~10-40 ms for the
    # rest of this view, and bots poll this endpoint many times a second
    # (torom, 11-nov).  So the plain query stays cheap and the walk is paid
    # only by whoever asks for the name.
    if request.GET.get('opening') == '1':
        reading = _line_readings_many([pos.key], credit=True).get(pos.key)
        block['opening'] = (reading[2] or None) if reading else None
        block['opening_named_by'] = (reading[3] if reading and reading[2]
                                     else None)
    return JsonResponse(block)


def _api_returns_line(row):
    """``returns_line`` of an API move row (see _query_block)."""
    returning = row.get('returning')
    return list(returning['ucis']) if returning else None


def _api_returns_exit(row, stm_white):
    """``returns_exit`` of an API move row (see _query_block)."""
    returning = row.get('returning')
    found = returning and returning['exit']
    if not found:
        return None
    value = found['value']
    return {'index': found['index'], 'uci': found['uci'],
            'score': None if value is None else (
                value if stm_white else -value)}


def _query_block(pos):
    """The body of ``api_query`` for one position, as a dict.

    Shared with ``api_principal_variations``, whose root is exactly what a
    query of that position returns.
    """
    stm_white = pos.fen.split()[1] == 'w'
    # ``score`` es el mejor conocimiento actual (status probado > respaldado >
    # eval puntual), el MISMO helper que titula la cabecera del explore y la
    # fila del padre: un nodo decidido puntuaba aqui su eval cruda de antes
    # del cierre, y era el ultimo sitio donde un mismo nodo titulaba dos
    # numeros segun la vista.  ``point`` conserva la eval puntual cruda.
    known = ingest.best_known_eval(pos)
    score = None if known is None else (known if stm_white else -known)
    point = None if pos.eval_cp is None else (
        pos.eval_cp if stm_white else -pos.eval_cp)
    children = _with_search_depth(_child_moves(pos))
    # ``searched_nodes`` sits beside ``visits`` and does not replace it: the
    # page moved the visits into a tooltip, but a client may count on them,
    # and the explorer's own poller reads them (§ explore.html).
    moves = [{'uci': m['uci'], 'status': m['status'], 'closure': m['closure'],
              'score': m['score'], 'point': m['point'], 'mate': m['mate'],
              'backed_plies': m['backed_plies'],
              'node_backed_plies': m['node_backed_plies'],
              'visits': m['visits'],
              'searched_nodes': m['searched_nodes'], 'floor': m['floor'],
              # The explorer's ``borrowed`` chip (§ _child_moves): a number
              # another position's search wrote.  Additive, after the rest.
              'borrowed': m['borrowed'],
              # The move's value comes back to this position: ``repetition``
              # when it is worth the draw (0), ``returns`` when it is worth
              # its way out of the loop.  ``score`` already is that value.
              # Additive, after the rest.
              'repetition': m['repetition'], 'returns': m['returns'],
              # Where a returning move's line comes back: the moves after
              # this one, in UCI, until the line is on a position it has
              # been through; and the way out the value comes from, as the
              # index in ``returns_line`` of the position that leaves, its
              # move, and that move's ``score`` from this position's side
              # to move.  None unless ``returns``.  Additive.
              'returns_line': _api_returns_line(m),
              'returns_exit': _api_returns_exit(m, stm_white)}
             for m in children]
    # ``best_move`` sale del TOP de la MISMA lista que ``moves``, no del
    # ``pos.best_move`` de la ultima busqueda propia: ``score`` titula el
    # mejor conocimiento (backed incluido) y emparejarlo con la PV directa
    # entrega pares incoherentes — un cliente jugo la segunda mejor creyendo
    # que llevaba el score de la primera (reporte del propietario, 13-ago;
    # misma leccion de la flecha del explore, 29-jul).
    # The top row yields to the move ``score`` comes from (§ _arrow_move).
    return {
        'fen': pos.fen, 'key': pos.key, 'status': pos.status,
        'closure': pos.closure, 'score': score, 'point': point,
        'backed_plies': pos.backed_plies,
        'best_move': (None if pos.closure == 'TERMINAL'
                      else _arrow_move(children, pos)),
        'tier': 'PRACTICAL', 'trust': _trust_for(pos),
        'history_scope': 'COUNTERS_AND_REPETITION_IGNORED',
        'visits': pos.visits, 'nodes': pos.nodes_invested, 'moves': moves,
        # ADITIVO: una clave mas al final, ``null`` en las posiciones que
        # ningun motor ha mirado.  Nada de lo de arriba cambia de forma ni de
        # nombre, asi que un consumidor anterior no se entera de que existe.
        'analysis': _analysis_block(pos, stm_white)}


# The most lines and plies one call of ``api_principal_variations`` walks.
PV_API_MAX_LINES = 5
PV_API_MAX_PLIES = 5


def _bounded_int(raw, default, top):
    """``raw`` as an int between 1 and ``top``; ``default`` when unreadable."""
    try:
        value = int(raw)
    except (TypeError, ValueError):
        return default
    return max(1, min(top, value))


def api_principal_variations(request):
    """The root of a position and its best lines, in one call.

    A site that shows a panel of candidate moves with a short continuation
    for each used to query the root and then every position along every
    line: 20 to 25 calls for one panel (seaside_cliff, for Atomic Puzzles,
    4-Nov-2026).  This walks them here.

    ``position`` is what ``/api/query`` returns for the root.  Its first
    ``line_count`` moves (at most 5) each start a line, and every line then
    follows the ``best_move`` of the position it reached, the move the
    board arrow shows, until it holds ``ply_count`` moves (at most 5), the
    tree has no such move, or the game is over.  A line the tree cannot
    continue is returned as far as it got.  ``positions`` holds, by FEN,
    every position the lines reach: its key, status, score from the side to
    move and best move, without the move list.
    """
    try:
        fen = _parse_public_fen(request.GET.get('fen', ''))
    except Exception:
        return JsonResponse({'error': 'invalid fen'}, status=400)
    try:
        root = Position.objects.get(key=logic.key_of(fen))
    except Position.DoesNotExist:
        return JsonResponse({'error': 'unknown position'}, status=404)
    line_count = _bounded_int(request.GET.get('line_count'),
                              PV_API_MAX_LINES, PV_API_MAX_LINES)
    ply_count = _bounded_int(request.GET.get('ply_count'),
                             PV_API_MAX_PLIES, PV_API_MAX_PLIES)
    # Up to 26 move tables in one call, each of which may walk the
    # repetition (§ _repetition_moves): they share ONE budget, and the
    # tables past it show stored values.
    with _line_walk_budget():
        return _principal_variations(root, line_count, ply_count)


def _principal_variations(root, line_count, ply_count):
    """The reply of ``api_principal_variations`` for ``root``."""
    block = _query_block(root)
    lines, positions, known = {}, {}, {}

    def step(parent_key, uci):
        """The position ``uci`` leads to from ``parent_key``, or None."""
        edge = (Edge.objects.filter(parent_id=parent_key, move_uci=uci)
                .select_related('child').first())
        return edge.child if edge else None

    def entry(pos):
        """The compact record of ``pos``, read once per call."""
        if pos.key not in known:
            stm_white = pos.fen.split()[1] == 'w'
            score = ingest.best_known_eval(pos)
            best = (None if pos.closure == 'TERMINAL'
                    else _arrow_move(_child_moves(pos), pos))
            known[pos.key] = {
                'key': pos.key, 'status': pos.status,
                'closure': pos.closure,
                'score': (None if score is None
                          else (score if stm_white else -score)),
                'best_move': best}
        return known[pos.key]

    for move in block['moves'][:line_count]:
        line = [move['uci']]
        current = step(root.key, move['uci'])
        while current is not None:
            record = entry(current)
            positions[current.fen] = record
            if len(line) >= ply_count or not record['best_move']:
                break
            line.append(record['best_move'])
            current = step(current.key, record['best_move'])
        lines[move['uci']] = line
    return JsonResponse({'position': block, 'lines': lines,
                         'positions': positions,
                         'line_count': line_count, 'ply_count': ply_count})


def _compact_record(pos):
    """Key, FEN, status and scores of ``pos``, from its side to move."""
    stm_white = pos.fen.split()[1] == 'w'
    known = ingest.best_known_eval(pos)
    return {'fen': pos.fen, 'key': pos.key, 'status': pos.status,
            'closure': pos.closure,
            'score': None if known is None else (known if stm_white else -known),
            'point': None if pos.eval_cp is None else (
                pos.eval_cp if stm_white else -pos.eval_cp),
            'visits': pos.visits, 'nodes': pos.nodes_invested}


def api_backed_source(request):
    """Where a position's value comes from, in one call.

    The JSON twin of the explorer's "backed value" button (§ backed_source):
    a script that wants the analysis behind a number used to walk the tree
    down ``backed_move`` itself (BManBJ, 15-Nov-2026).  ``position`` is the
    asked position, ``origin`` the position whose own search or proof the
    value comes from, with its ``analysis`` block as ``/api/query`` returns
    it, and ``moves`` the UCI moves from one to the other.  ``end`` is
    ``origin`` when the chain ended normally, ``repetition`` when it closed
    on itself and ``incomplete`` when it broke off; then ``origin`` is the
    last position reached.
    """
    try:
        fen = _parse_public_fen(request.GET.get('fen', ''))
    except Exception:
        return JsonResponse({'error': 'invalid fen'}, status=400)
    try:
        pos = Position.objects.get(key=logic.key_of(fen))
    except Position.DoesNotExist:
        return JsonResponse({'error': 'unknown position'}, status=404)
    origin, walked, outcome = _walk_backed_spine(pos)
    origin_record = _compact_record(origin)
    origin_record['analysis'] = _analysis_block(
        origin, origin.fen.split()[1] == 'w')
    return JsonResponse({'position': _compact_record(pos),
                         'origin': origin_record,
                         'moves': list(walked), 'plies': len(walked),
                         'end': outcome or 'origin'})


def api_frontier(request, key):
    """What a click bought BELOW this position, for the explorer's poller.

    Once the ladder is spent the work no longer lands on the position the
    visitor clicked, so watching that row alone says nothing for six minutes.
    This reports the level underneath instead: visitor tasks running, waiting
    and finished on the direct children, plus how many of those children the
    tree has already closed.

    Deliberately two statements and no more.  The level is folded into ONE
    aggregate because a position can have sixty children and this is polled
    every ten seconds; a query per child would make the page cost grow with
    the width of the tree.
    """
    status = (Position.objects.filter(key=key)
              .values_list('status', flat=True).first())
    if status is None:
        return JsonResponse({'error': 'unknown position'}, status=404)
    requested = Q(child__analysistask__source=AnalysisTask.Source.USER)

    def tasks_in(state):
        return Count('child__analysistask',
                     filter=requested & Q(child__analysistask__state=state))

    level = Edge.objects.filter(parent_id=key).aggregate(
        children_total=Count('child', distinct=True),
        children_solved=Count('child', distinct=True,
                              filter=~Q(child__status='UNKNOWN')),
        running=tasks_in(AnalysisTask.TState.LEASED),
        queued=tasks_in(AnalysisTask.TState.PENDING),
        done=tasks_in(AnalysisTask.TState.COMPLETED))
    return JsonResponse({'key': key, 'status': status, **level})


def api_live_request(request, key):
    """En que va la peticion viva de esta posicion, para la linea de estado.

    Devuelve el texto YA compuesto por ``live_request.summary``: la pagina lo
    pinta al cargar y esto lo devuelve identico, asi que la redaccion — y sobre
    todo la decision de si se puede prometer un tiempo — vive en un solo sitio.

    ``live: false`` significa "aqui ya no hay nada en vuelo", y es la senal con
    la que el sondeo del explorador se para solo.  Una posicion que no existe
    es 404 y no un ``live: false``: no es lo mismo "termino" que "no hay tal
    cosa", y el que pregunta merece poder distinguirlo.
    """
    pos = Position.objects.filter(key=key).only('key', 'status').first()
    if pos is None:
        return JsonResponse({'error': 'unknown position'}, status=404)
    # El mismo texto que pinta la pagina, con el mismo visitante: la linea
    # dice "N of them yours" solo a quien de verdad las tiene en cola, asi que
    # el sondeo tiene que saber quien pregunta o devolveria otra frase.
    row = live_request.summary(
        pos, username=(request.user.username
                       if request.user.is_authenticated else ''))
    if row is None:
        return JsonResponse({'live': False})
    return JsonResponse({'live': True, **row})


def _trust_for(pos):
    # SOLVE joins TERMINAL and TB: a certificate that the server replayed in
    # full, with its own move generator, is verified evidence in the same
    # sense they are — not a witness someone else vouched for.
    if pos.closure in ('TERMINAL', 'TB', 'SOLVE'):
        return 'VERIFIED'
    if pos.proof:
        return pos.proof
    if pos.closure in ('MATE_PV', 'MINIMAX'):
        return 'UNCLASSIFIED'
    return 'UNPROVEN'


# Un nombre de apertura en el cajetin: "the best way to navigate to an
# opening is to go the roots page and ctrl+f it" (cz_eclipsia, 3-nov).  Un
# FEN siempre lleva '/', asi que un texto sin barra puede ser un nombre; si
# ninguno casa, sigue el camino de siempre (PGN o FEN) con su error de siempre.
OPENING_QUERY_MAX_CHARS = 80
OPENING_RESULTS_MAX = 40


def _opening_matches(query):
    """[(key, fen, name, also, line)] de las aperturas cuyo nombre casa con
    ``query``: ``also`` es el otro nombre que caso cuando el que se ensena no
    lo contiene, y ``line`` la linea de referencia, que separa dos posiciones
    con el mismo nombre.

    Nombre del catalogo, sus otros nombres y alias, y el nombre de comunidad
    aprobado, que es el que se ensena cuando lo hay.  Un nombre igual (sin
    mayusculas) gana a los que solo lo contienen; estos van del mas corto al
    mas largo, que es casi siempre de lo general a la variante.
    """
    wanted = ' '.join(query.lower().split())
    if not wanted:
        return []
    entries = {}
    hidden = community_names.hidden_keys()
    for key, opening in openings.load_catalog().items():
        if key in hidden:
            continue
        entries[key] = [opening.fen, opening.name,
                        [opening.name, *opening.names, *opening.aliases],
                        opening.reference_line_san]
    for key, row in community_names.approved_map().items():
        fen, _name, names, line = entries.get(key, [None, None, [], ''])
        entries[key] = [fen, row['name'], [row['name'], *names], line]

    def folded(text):
        return ' '.join(text.lower().split())

    exact, partial = [], []
    for key, (fen, name, names, line) in entries.items():
        hits = [n for n in names if n and wanted in folded(n)]
        if not hits:
            continue
        also = '' if wanted in folded(name) else hits[0]
        row = (key, fen, name, also, line)
        if any(folded(n) == wanted for n in hits):
            exact.append(row)
        else:
            partial.append(row)
    if exact:
        return sorted(exact, key=lambda row: row[2].lower())
    return sorted(partial, key=lambda row: (len(row[2]), row[2].lower()))


def _opening_jump(request, raw):
    """La respuesta a un nombre de apertura, o None si no es uno."""
    raw = raw.strip()
    if '/' in raw or len(raw) > OPENING_QUERY_MAX_CHARS:
        return None
    try:
        found = _opening_matches(raw)
    except Exception:
        return None
    if not found:
        return None
    if len(found) == 1:
        key, fen = found[0][:2]
        if fen and not Position.objects.filter(key=key).exists():
            pos, closed_below = ingest.get_or_create_position_linked(fen)
            if closed_below:
                ingest.settle_linked_children(pos)
        return redirect(_opening_result_urls([key])[key])
    shown = found[:OPENING_RESULTS_MAX]
    urls = _opening_result_urls([row[0] for row in shown])
    declared = opening_routes.routes()
    results = []
    for key, fen, name, also, line in shown:
        if not line and key in declared:
            line = opening_routes.san_text(declared[key])
        results.append((key, fen, name, also, line, urls[key]))
    return render(request, 'atomicdb/opening_search.html', {
        'query': raw, 'results': results,
        'more': max(0, len(found) - OPENING_RESULTS_MAX)})


def _opening_result_urls(keys):
    """``{key: url}`` of named positions: each through its declared line, or
    its catalogue line (§ opening_routes), where the explorer can open that
    line as it is; else the bare position, as before."""
    declared = opening_routes.routes()
    lines = {key: opening_routes.route_for(
        key, opening_routes.catalogue_line(key), declared) for key in keys}
    openable = opening_routes.openable(lines.items())
    return {key: opening_routes.explore_url(key, openable.get(key))
            for key in keys}


def fen_jump(request):
    """Cajetin de posicion: FEN, PGN o nombre de apertura; salta a la
    posicion y si no existe la crea como semilla."""
    if request.method != 'POST':
        return redirect('/atomicdb/')
    # An empty box means "start from the beginning".
    if not request.POST.get('fen', '').strip():
        return redirect(f'/atomicdb/explore/{ingest.root_key()}/')
    by_name = _opening_jump(request, request.POST.get('fen', ''))
    if by_name is not None:
        return by_name
    try:
        fen = _parse_public_position(request.POST.get('fen', ''))
    except PublicFenError as error:
        # "Not a legal atomic position" is not the same answer as "we do not
        # have this position yet", and saying the second when the first is
        # true is how a visitor concludes the explorer is broken.
        raw = request.POST.get('fen', '').strip()
        if error.reason == 'malformed' and '/' not in raw                 and not _looks_like_movetext(raw):
            # Sin barra ni jugadas: lo que se tecleo era un nombre.
            return render(request, 'atomicdb/missing.html', {
                'missing_note': f'No opening is called "{raw}" yet, and it '
                                'is not a FEN or a PGN either.'}, status=400)
        return render(request, 'atomicdb/missing.html',
                      {'fen_error': str(error)}, status=400)
    except Exception:
        return render(request, 'atomicdb/missing.html',
                      {'fen_error': 'that FEN could not be read'}, status=400)
    key = logic.key_of(fen)
    if not Position.objects.filter(key=key).exists():
        # Seeding a position the tree does not have yet.  It is a
        # counter-zero instance like every other node and it starts with NO
        # path to the root, so `refresh_priorities` gives it
        # DISCONNECTED_REGRET and the pn descent never reaches it from a
        # campaign root: only the visitor ladder works it, until something
        # expands a parent that reaches it and the ordinary edges connect it.
        ip = _client_ip(request)
        pos, closed_below = ingest.get_or_create_position_linked(fen)
        RequestLog.objects.create(ip=ip, position=pos)
        DBEvent.objects.create(kind='SEEDED', payload={
            'key': pos.key, 'fen': pos.fen, 'ip': ip})
        if closed_below:
            ingest.settle_linked_children(pos)
    return redirect(f'/atomicdb/explore/{key}/')


def _line_to_root(pos, max_plies=64):
    """Single-position wrapper around the shared cycle-safe reconstruction."""
    return _lines_to_root([pos.key], max_plies=max_plies)[pos.key]


def _numbered_line(top, line, route_ucis=None, opening_match=None,
                   route_ply=None):
    """Explorer breadcrumbs with route- or anchor-preserving destinations."""
    from_start = top.fen == logic.start_fen()
    numbered, n = [], 1
    for i, step in enumerate(line):
        if not from_start:
            number = ''
        elif step['white']:
            number = f'{n}.'
        else:
            number = f'{n}...' if i == 0 else ''
            n += 1
        token = {
            'num': number, 'san': step['san'], 'key': step['key'],
            'uci': step.get('uci', ''),
        }
        if route_ucis is not None:
            token['url'] = _explore_url(step['key'], route_ucis[:i + 1])
        elif opening_match is not None and route_ply is not None:
            breadcrumb_ply = route_ply - (len(line) - i - 1)
            anchor = _signed_opening_anchor(
                step['key'], opening_match, breadcrumb_ply)
            if anchor is not None:
                token['url'] = _explore_url(
                    step['key'], opening_anchor=anchor)
        numbered.append(token)
    return numbered


def _opening_for_template(match):
    """Add presentation-only URL safety without changing catalog records."""
    if match is None:
        return None
    result = dict(match)
    result['aliases'] = list(match.get('aliases', ()))
    result['sources'] = []
    provenance_labels = {
        'source_line_number': 'Source line',
        'source_row': 'Source row',
        'same_atomix_position': 'ATOMIX matches',
        'same_eao_position': 'EAO match',
    }

    def provenance_value(value):
        if isinstance(value, dict):
            label = value.get('name') or value.get('label') or value.get('id')
            qualifier = value.get('code') or (
                value.get('id') if value.get('id') != label else None)
            if label and qualifier:
                return f'{label} ({qualifier})'
            if label:
                return str(label)
            return ', '.join(
                f'{key}: {provenance_value(item)}'
                for key, item in value.items()
                if item not in (None, '', [], {})
            )
        if isinstance(value, list):
            return '; '.join(provenance_value(item) for item in value)
        if isinstance(value, bool):
            return 'yes' if value else 'no'
        return str(value)

    for raw_source in match.get('sources', ()):
        source = dict(raw_source)
        source['evidence'] = []
        for raw_evidence in raw_source.get('evidence', ()):
            evidence = dict(raw_evidence)
            try:
                parsed = urlsplit(str(evidence.get('url', '')))
                evidence['safe_url'] = (
                    evidence['url']
                    if parsed.scheme in ('http', 'https') and parsed.netloc
                    else ''
                )
            except (TypeError, ValueError):
                evidence['safe_url'] = ''
            source['evidence'].append(evidence)
        source['provenance_rows'] = []
        for field, value in raw_source.get('provenance', {}).items():
            if value is None or value == '' or value == [] or value == {}:
                continue
            source['provenance_rows'].append({
                'label': provenance_labels.get(
                    field, field.replace('_', ' ').title()),
                'value': provenance_value(value),
            })
        result['sources'].append(source)
    return result


def _named_right_here(position_key, names=None):
    """El nombre que lleva EXACTAMENTE esta posicion, o ``None``.

    Una sola fuente para las tres preguntas que se hacen lo mismo: que pinta
    la ficha, que etiqueta la jugada del padre, y contra que nombre se propone
    una correccion.  El orden es el de ``community_names``: la capa comunitaria
    solo devuelve algo cuando de verdad manda (una correccion aprobada), asi
    que preguntarle primero no le da precedencia que no tenga.

    Un nombre HEREDADO de un ancestro no cuenta: aqui se responde por esta
    posicion exacta, igual que hacia el catalogo.

    ``names`` es el mapa comunitario ya resuelto (§ ``community_names``): lo
    pasa quien pregunta por una lista entera de posiciones para no pedir el
    mismo diccionario una vez por fila.
    """
    name = community_names.name_for(position_key, names=names)
    if name is not None:
        return name
    match = openings.lookup_key(position_key, community_names.hidden_keys())
    return None if match is None else match['name']


def _exact_child_opening(child_key, current_opening, names=None):
    name = _named_right_here(child_key, names=names)
    if name is None:
        return None
    if current_opening is not None and name == current_opening['name']:
        return None
    return name


def _route_community_opening(top, line, ucis, route_keys, catalog_match,
                             names):
    """The approved community name a position inherits from its route.

    A position with no name of its own shows the name of the DEEPEST named
    position of the active route, and an approved community name is a name
    wherever ``community_names.in_force`` lets it stand: a NEW name never
    replaces the catalogue on the same position, an approved EDIT does.
    Depth decides between the two.  ``catalog_match`` is already the deepest
    catalogued prefix, so only a community name at its ply or below it can
    win, and then the page reads it as inherited, with the route's own way
    into the named position as its reference line.

    ``None`` when the catalogue's answer stands, and always without route
    keys.  Past the replay limit the route travels as a signed anchor, which
    names a catalogued opening and nothing else, and the canonical lineage
    that anchor overrides may be another move order.  The position itself is
    not asked here: its own community name is ``community_names.opening_for``.
    """
    if route_keys is None or ucis is None:
        return None
    floor = 0 if catalog_match is None else catalog_match['matched_ply']
    ply, entry = community_names.deepest_on_line(
        route_keys[:-1], names=names, floor=floor)
    if entry is None:
        return None
    return community_names.inherited_opening(
        route_keys[ply], entry,
        current_key=route_keys[-1],
        matched_ply=ply,
        line_uci=ucis[:ply],
        line_san=_format_san_line(top, line[:ply], max_plies=512,
                                  keep_head=True))


# ---------------- nombres de apertura de la comunidad ----------------

SUGGESTION_MESSAGES = {
    'ok': 'Thanks: your name is queued for review.',
    'duplicate': 'You already have a pending suggestion for this position.',
    'updated': 'Thanks: your pending suggestion is updated.',
    'rate-limited': 'Daily suggestion limit reached, try again tomorrow.',
    'invalid': (f'A name is {SUGGESTION_NAME_MIN_CHARS} to '
                f'{SUGGESTION_NAME_MAX_CHARS} characters of ordinary text.'),
    'unchanged': 'That is already the name this position shows.',
    'hide-ok': 'Thanks: your request to leave this position unnamed is '
               'queued for review.',
    'hide-why': 'To leave this position unnamed, say why in the comment.',
    'hide-unnamed': 'This position has no name of its own to hide.',
    'line-invalid': 'The line has to be the moves from the start position '
                    'to this one, in SAN or UCI, without repeating a '
                    'position.',
}


def _suggestion_return_url(request, pos, outcome):
    """Vuelve a la MISMA pagina de exploracion, ruta incluida.

    La ruta se revalida entera (no se confia en lo que venga en el POST), asi
    que esto no puede convertirse en un redirect abierto ni materializar una
    linea nombrandola.
    """
    ucis, anchor = None, None
    try:
        route = _validated_play_route(request.POST.get('play') or None,
                                      pos.key)
    except PlayRouteError:
        route = None
    if route is not None:
        ucis = route[2]
    else:
        candidate = request.POST.get('opening') or ''
        match, _ply = _validated_opening_anchor(candidate, pos.key)
        if match is not None:
            anchor = candidate
    url = _explore_url(pos.key, ucis, anchor)
    return f"{url}{'&' if '?' in url else '?'}suggested={outcome}"


def suggest_opening_name(request, key):
    """Propuesta publica de nombre, sin cuenta.

    Dos formas por el MISMO formulario y el mismo endpoint: si la posicion no
    tiene nombre se propone uno nuevo; si lo tiene, esto es una correccion de
    ese nombre y la fila lo dice (``kind=EDIT``) y congela cual era
    (``previous_name``).  Ese nombre se lee AQUI, no se acepta del POST: si
    viniera del cliente, la cola de moderacion pintaria un "actual" que
    cualquiera podria escribir.

    Anti-spam: exactamente el mismo, y por eso vale para las dos formas — una
    sola propuesta pendiente por IP y posicion, tope diario por IP, longitud y
    alfabeto validados.  Lo unico que se anade es que una "correccion" que no
    corrige nada no llega a la cola.

    Re-sending while one's OWN suggestion here is still pending edits that
    row (``suggested=updated``) instead of bouncing; see
    ``_own_pending_suggestions`` for who counts as the author.  The edit goes
    through every check above, and ``previous_name`` is frozen again at the
    edit: it is what the proposer is looking at when writing the new text.
    """
    try:
        pos = Position.objects.get(key=key)
    except Position.DoesNotExist:
        return render(request, 'atomicdb/missing.html', status=404)
    if request.method != 'POST':
        return redirect(_explore_url(pos.key))

    def back(outcome):
        return redirect(_suggestion_return_url(request, pos, outcome))

    name = ' '.join((request.POST.get('name') or '').split())
    comment = ' '.join((request.POST.get('comment') or '').split())
    if len(comment) > SUGGESTION_COMMENT_MAX_CHARS:
        return back('invalid')
    current = _named_right_here(pos.key)
    if not name:
        # An EMPTY name asks for the position to have none (math_god,
        # 18-Nov-2026): a HIDE, and only with a reason, which is what the
        # approver reads in the queue.  It hides whatever the position shows,
        # catalogue or community (§ community_names).
        if current is None:
            return back('hide-unnamed')
        if not comment:
            return back('hide-why')
        kind = OpeningNameSuggestion.SKind.HIDE
        ok = 'hide-ok'
    else:
        if (len(name) < SUGGESTION_NAME_MIN_CHARS
                or len(name) > SUGGESTION_NAME_MAX_CHARS
                or not SUGGESTION_NAME_RE.fullmatch(name)):
            return back('invalid')
        if current == name:
            return back('unchanged')
        kind = (OpeningNameSuggestion.SKind.NEW if current is None
                else OpeningNameSuggestion.SKind.EDIT)
        ok = 'ok'
    # The move order the name is played by, optional and only with a name:
    # replayed here, so the queue only ever holds lines that end on this
    # position (§ opening_routes).
    line = ''
    if kind != OpeningNameSuggestion.SKind.HIDE:
        try:
            ucis = opening_routes.parse(request.POST.get('line'))
            if ucis:
                opening_routes.validate(ucis, pos.key)
                line = ','.join(ucis)
        except opening_routes.LineError:
            return back('line-invalid')

    ip = _client_ip(request)
    # The fields the proposer writes, all decided above exactly as for a new
    # row: ``kind`` and ``previous_name`` are read here, never from the POST.
    written = dict(proposed_name=name, comment=comment, kind=kind,
                   previous_name=current or '', line=line)
    # The proposer's OWN pending suggestion here is edited instead of
    # bouncing as a duplicate (BManBJ, 27-Nov-2026: "I prematurely submitted
    # one and would like to modify it more").  Locked and re-read as PENDING
    # inside the transaction, so an approver deciding at the same moment
    # either sees the old text and resolves it (and this files a new row) or
    # waits and sees the new one.  No row is created, so the daily cap,
    # which bounds rows in the queue, is not charged again.
    with atomic():
        own = (_own_pending_suggestions(request, pos, ip)
               .select_for_update().first())
        if own is not None:
            for field, value in written.items():
                setattr(own, field, value)
            own.save(update_fields=list(written))
            return back('updated')
    if OpeningNameSuggestion.objects.filter(
            ip=ip, position=pos,
            status=OpeningNameSuggestion.SState.PENDING).exists():
        return back('duplicate')
    day_ago = timezone.now() - timedelta(days=1)
    if OpeningNameSuggestion.objects.filter(
            ip=ip, created__gte=day_ago).count() >= SUGGESTIONS_PER_IP_DAY:
        return back('rate-limited')
    OpeningNameSuggestion.objects.create(
        position=pos, ip=ip,
        suggested_by=(request.user.username
                      if request.user.is_authenticated else ''),
        **written)
    return back(ok)


def _own_pending_suggestions(request, pos, ip):
    """The viewer's own PENDING suggestions on ``pos``, newest first.

    Signed in: the rows filed under the account, from any address.  Without
    an account it is strict: the same address AND no account on the row, so
    an anonymous visitor never reaches a row somebody filed while signed in.
    Anybody else's pending row on the same address still bounces as a
    duplicate, as before.
    """
    rows = OpeningNameSuggestion.objects.filter(
        position=pos, status=OpeningNameSuggestion.SState.PENDING)
    if request.user.is_authenticated:
        rows = rows.filter(suggested_by=request.user.username)
    else:
        rows = rows.filter(ip=ip, suggested_by='')
    return rows.order_by('-created', '-id')


def _suggest_pending_context(request, pos):
    """What the suggestion box prefills with: the viewer's own pending row
    on ``pos`` (§ _own_pending_suggestions), or ``None``.

    Per viewer: it only belongs on a page rendered per request, as the
    explorer is (no ``cache_page`` in § urls).  Putting the explorer behind a
    shared cache would show one visitor's pending text to another.
    """
    try:
        row = _own_pending_suggestions(request, pos, _client_ip(request)).only(
            'proposed_name', 'comment', 'line').first()
    except Exception:
        # Fail open like the community-name layer: the page lives without
        # the prefill, and the endpoint still edits on send.
        logger.exception('pending suggestion unavailable for %s', pos.key)
        return None
    if row is None:
        return None
    line = ''
    if row.line:
        ucis = row.line.split(',')
        try:
            line = opening_routes.san_text(ucis)
        except Exception:
            line = ''
        line = line or ' '.join(ucis)
    return {'name': row.proposed_name, 'comment': row.comment, 'line': line}


def _suggestions_badge(request):
    """Contexto del enlace de moderacion, SOLO para approvers.

    Se devuelve como diccionario para fusionar en el contexto de una vista
    concreta, no como context processor global.  Hoy ya no es obligatorio —
    desde la cabecera de identidad, ``map`` y ``method`` tambien varian por
    cookie (§ urls) y un render de approver alli ya no se le serviria a otro —
    pero se queda como esta porque el enlace de moderacion NO es de todas las
    paginas: aparece donde la vista lo pasa a proposito, ``home`` y
    ``explore``.  Donde no se pasa, la plantilla no lo pinta.
    """
    user = getattr(request, 'user', None)
    if user is None or not user.is_authenticated:
        return {}
    from OpenBench.models import Profile
    if not Profile.objects.filter(user=user, approver=True).exists():
        return {}
    return {'suggestions_pending': OpeningNameSuggestion.objects.filter(
        status=OpeningNameSuggestion.SState.PENDING).count()}


def _approver_gate(request):
    """Mismo criterio que /networks/: login, y Profile.approver."""
    # Import local: mantiene a AtomicDB importable sin arrastrar OpenBench.
    from OpenBench.models import Profile
    if not request.user.is_authenticated:
        return redirect('/login/')
    if not Profile.objects.filter(user=request.user, approver=True).exists():
        return redirect('/index/')
    return None


# Seconds of propagation delay the queue page leaves unsaid.
PROPAGATION_LAG_SHOWN = 120


def queue_page(request):
    """The queue by account, so fairness can be checked and not believed.

    A share of the fleet that nobody can see is a promise, and this page is
    what turns it into a measurement: who is waiting, how much they have
    charged, and what fraction of the last hour each account actually
    received.  The columns are read from the same predicates the ordering
    uses (§ ``lanes.measure_queue``), so a disagreement between this table
    and the queue is a bug in one place rather than a difference of opinion
    between two.

    Public and cached like the rest of the read views: the numbers behind it
    are two GROUP BY, and one visitor should not pay them for everybody.
    A signed-in visitor skips both caches and reads the table live (0.05 s
    warm, seaside_cliff 6-Nov-2026); § ``urls._live_for_members``.
    """
    table = (lanes.measure_queue(timezone.now())
             if request.user.is_authenticated else lanes.queue_table())
    rows = []
    for row in table['rows']:
        rows.append({
            **row,
            'name': row['account'] or 'Anonymous',
            'named': bool(row['account']),
            'nodes_h': _human(row['nodes']),
            'served_h': _human(row['served']),
            'waited': (_ago_text(row['oldest']) if row['oldest'] else ''),
        })
    # The write backlog rides in the same snapshot (§ lanes._write_backlog).
    # None (a snapshot built before this field existed) shows nothing rather
    # than a reassuring "stored as they arrive".
    waiting_writes = table.get('waiting_writes')
    oldest_write = table.get('oldest_write') if waiting_writes else None
    # The climb through the ancestors rides in it too (§
    # lanes._propagation_backlog): said only once the oldest waiting climb
    # is older than PROPAGATION_LAG_SHOWN, so a normal second or two of
    # drain shows nothing.
    oldest_climb = table.get('oldest_propagation')
    propagation_lag = ''
    if (table.get('waiting_propagation') and oldest_climb is not None
            and (timezone.now() - oldest_climb).total_seconds()
            > PROPAGATION_LAG_SHOWN):
        propagation_lag = _ago_text(oldest_climb)
    return render(request, 'atomicdb/queue.html', {
        'account_rows': rows,
        'propagation_lag': propagation_lag,
        'waiting_propagation': table.get('waiting_propagation') or 0,
        'served_minutes': table['served_minutes'],
        'has_served': bool(table['served_total']),
        'fleet_hour_nodes_h': _human(lanes.fleet_nodes_last_hour()),
        'waiting_writes': waiting_writes,
        'oldest_write': (_ago_text(oldest_write) if oldest_write else '').replace('just now', ''),
    })


def queue_anonymous(request):
    """The requests made without an account, listed like a profile's queue.

    Public and the same for everybody, cached like the queue page (§ urls).
    """
    return render(request, 'atomicdb/queue_anonymous.html',
                  contributors.present_anonymous())


def queue_user(request, username):
    """One account's requests only: running, waiting and served.

    Public like the profile it comes from, and cached like the anonymous page
    (§ urls).  A name in another case goes to the account's own spelling, and
    a name with no requests gets the same page as a missing profile.
    """
    if not contributors.has_activity(username):
        canonical = _account_named_any_case(username)
        if canonical and canonical != username:
            return redirect('/atomicdb/queue/%s/' % canonical)
        return render(request, 'atomicdb/missing.html', {
            'missing_note': 'No AtomicDB requests under that name (yet).',
        }, status=404)
    return render(request, 'atomicdb/queue_user.html',
                  contributors.present_queue(
                      username, live=request.user.is_authenticated))


def queue_user_redirect(request, username):
    """``/user/<name>/queue/`` is the same page as ``/queue/<name>/``."""
    from urllib.parse import quote
    return redirect('/atomicdb/queue/%s/' % quote(username), permanent=True)


def _ago_text(moment):
    """"3 hours" for a queue age, in ONE unit.  Same shape the profile uses."""
    from django.utils.timesince import timesince
    text = timesince(moment, now=timezone.now(), depth=1)
    return 'just now' if text.split()[:1] == ['0'] else text


def suggestions(request):
    """Moderacion de nombres propuestos. Solo para approvers."""
    denied = _approver_gate(request)
    if denied is not None:
        return denied

    if request.method == 'POST':
        decisions = {'approve': OpeningNameSuggestion.SState.APPROVED,
                     'reject': OpeningNameSuggestion.SState.REJECTED}
        decision = decisions.get(request.POST.get('action', ''))
        try:
            suggestion_id = int(request.POST.get('suggestion', ''))
        except (TypeError, ValueError):
            suggestion_id = None
        if decision is not None and suggestion_id is not None:
            with atomic():
                row = (OpeningNameSuggestion.objects.select_for_update()
                       .filter(id=suggestion_id,
                               status=OpeningNameSuggestion.SState.PENDING)
                       .first())
                if row is not None:
                    # One approval path for the queue and for the review
                    # actions of the opening-name votes, so both leave the
                    # same trail (§ name_votes.resolve_suggestion).
                    name_votes.resolve_suggestion(row, decision,
                                                  request.user.username)
        name_votes.invalidate_names()
        return redirect('/atomicdb/suggestions/')

    pending = list(OpeningNameSuggestion.objects
                   .filter(status=OpeningNameSuggestion.SState.PENDING)
                   .select_related('position')
                   .order_by('created')[:SUGGESTION_MODERATION_PAGE])
    resolved = list(OpeningNameSuggestion.objects
                    .exclude(status=OpeningNameSuggestion.SState.PENDING)
                    .select_related('position')
                    .order_by('-resolved_at')[:20])
    labels = _line_labels_many([row.position_id for row in pending + resolved])

    def presented(row, live=False):
        preview, full = labels.get(row.position_id, ('', ''))
        item = {'row': row, 'san': preview or 'start position',
                'full': full or 'start position', 'drifted': '',
                # The move order the suggestion carries, as it will read.
                'line_san': (opening_routes.san_text(row.line.split(','))
                             if row.line else '')}
        # El "actual" de la fila es el de CUANDO se propuso.  Si el nombre se
        # movio mientras esperaba, el moderador tiene que verlo: aprobar esto
        # sustituye lo que hay HOY, no lo que habia entonces.
        if live and row.kind in (OpeningNameSuggestion.SKind.EDIT,
                                 OpeningNameSuggestion.SKind.HIDE):
            current = _named_right_here(row.position_id)
            if (current or '') != row.previous_name:
                item['drifted'] = current or '(no name)'
        return item

    rows = [presented(row, live=True) for row in pending]
    history = [presented(row) for row in resolved]
    from . import name_vote_views
    return render(request, 'atomicdb/suggestions.html', {
        'pending': rows, 'history': history,
        'pending_total': OpeningNameSuggestion.objects.filter(
            status=OpeningNameSuggestion.SState.PENDING).count(),
        'review_outcome': request.GET.get('review', ''),
        'hide_outcome': request.GET.get('hide', ''),
        'line_outcome': request.GET.get('line', ''),
        'suggest_name_max': SUGGESTION_NAME_MAX_CHARS,
        **name_vote_views.flags_context(),
        **name_vote_views.hidden_context(),
        **name_vote_views.routes_context(),
    })


def notifications_page(request):
    """La lista completa de avisos, y el POST del boton Mark all read.

    LEIDA = VISITADA.  Lo que apaga un aviso es llegar a su posicion (la
    vista de explore lo marca en cada carga con sesion), no abrir el panel ni
    esta pagina: quien mira su lista y no visita nada conserva sus negritas.
    El POST es el unico atajo — el boton explicito de marcar todo — y con
    ``back`` vuelve a la pagina de la que salio el click.
    """
    if not request.user.is_authenticated:
        return redirect(f'/login/?next={quote("/atomicdb/notifications/")}')
    if request.method == 'POST':
        seen = notifications.mark_seen(request.user.username)
        back = request.POST.get('back', '')
        if back:
            return redirect(back if back.startswith('/atomicdb/')
                            else '/atomicdb/notifications/')
        return JsonResponse({'ok': True, 'seen': seen})
    rows = notifications.presented(request.user.username,
                                   limit=notifications.PAGE_ROWS)
    return render(request, 'atomicdb/notifications.html', {'rows': rows})


# ---------------- pagina de contribuidor ----------------

def api_queue_bump(request, task_id):
    """Adelanta UNA peticion propia al frente de la cola PROPIA.

    Peticion de comunidad (Wolfram): "some checkmark to push smth to the front
    of my own queue, not to the back, would be nice".  Quien pide cinco cosas
    seguidas descubre a menudo, con la cuarta ya encolada, que la que de verdad
    quiere ver es esa; hasta hoy la unica forma de adelantarla era esperar a
    las tres de delante.

    LO QUE ESTO NO ES: un adelantamiento en la cola de nadie mas.  La fila se
    coloca en el sitio que la PRIMERA peticion pendiente de esta misma cuenta
    ya ocupaba (§ ``ingest.front_of_own_queue``), asi que lo que cambia es cual
    de las tuyas cobra en tu turno.  Las bandas, el estrato nombrado y el
    reparto justo entre cuentas no se tocan, y lo que ya esta corriendo a tu
    nombre sigue contando por delante de todo lo que esperas.

    EL MATIZ, PORQUE EL REPARTO CUENTA NODOS Y NO FILAS: con peticiones del
    mismo peldano — que es como llega casi todo — la secuencia de cuentas
    servidas es literalmente la misma antes y despues.  Con peldanos
    distintos, adelantar una barata por delante de una cara adelanta tambien
    al resto de tu cola, porque ahora tu segunda peticion arranca detras de
    128M en vez de detras de 10B.  No es una excepcion a tu favor: es la misma
    regla de siempre leida sobre tu nuevo orden, y lo unico que puede
    conseguir es servirte lo barato antes y lo caro despues.  Tu deuda total
    de nodos no se mueve, asi que tu parte del pool tampoco.

    LA CUENTA TIENE QUE SER LA TUYA, y se comprueba aqui: el boton solo sale en
    la pagina de una posicion que tu has pedido, pero esconder un control no es
    negarlo.  Sin sesion, al login de OpenBench, que es lo que hace el resto de
    las paginas personales.

    DE DONDE SE PULSA.  Desde el 15-ago, de la pagina de la POSICION y no de
    la lista de la cola (§ ``live_request.bump_control``), asi que la vuelta
    ya no puede ser un destino fijo: ``back`` trae la pagina desde la que se
    pincho y se acepta solo si es una ruta de este sitio, con la pagina de la
    cuenta como suelo.  Misma guarda que el boton de marcar avisos vistos.

    SIN ``csrf_exempt``, por lo mismo que ``api_request``: esto lo manda un
    formulario del explorador, que lleva su token.  Exenta, una pagina de
    terceros podria reordenar la cola de quien la visitara con sesion abierta.
    """
    if request.method != 'POST':
        return JsonResponse({'error': 'POST only'}, status=405)
    if not request.user.is_authenticated:
        return redirect(f'/login/?next={quote("/atomicdb/me/")}')
    with atomic():
        task = (AnalysisTask.objects.select_for_update()
                .filter(pk=task_id, source=AnalysisTask.Source.USER,
                        requested_by=request.user.username,
                        state=AnalysisTask.TState.PENDING).first())
        if task is None:
            # No es tuya, ya se sirvio o no existe.  Las tres se responden
            # igual a proposito: contestar distinto a "no es tuya" y a "no
            # existe" convierte esta ruta en un contador de tareas ajenas.
            status, moved = 'not-yours', False
        else:
            seq = ingest.front_of_own_queue(task)
            if seq is None:
                status, moved = 'already-first', False
            else:
                AnalysisTask.objects.filter(pk=task.pk).update(queue_seq=seq)
                status, moved = 'moved', True
    if moved:
        live_request.invalidate_queue_ahead(task_id)
    back = request.POST.get('back') or ''
    if back:
        own_page = f'/atomicdb/user/{quote(request.user.username, safe="")}/'
        return redirect(back if back.startswith('/atomicdb/') else own_page)
    return JsonResponse({'status': status, 'moved': moved})


def _own_queue_page(request, query=''):
    """A donde vuelve un boton de la cola, con el recibo de lo que hizo.

    DOS SITIOS DESDE LOS QUE SE PULSA, uno solo al que volver: la lista de la
    cola y la pagina de una posicion (§ ``live_request.withdraw_control``).  El
    formulario dice de cual viene en ``back`` y aqui se acepta SOLO si es una
    ruta de este sitio, con la pagina de la cuenta como suelo — la misma guarda
    que ``api_queue_bump`` desde que se mudo, y por lo mismo: lo que llega del
    cliente es una pista, no un destino.

    El recibo viaja en la query pase lo que pase.  Quien retira desde la
    posicion vuelve a ella, que es donde estaba mirando, y la pagina cuenta
    ahi lo que acaba de hacer.
    """
    own_page = f'/atomicdb/user/{quote(request.user.username, safe="")}/'
    back = request.POST.get('back') or ''
    if not back.startswith('/atomicdb/'):
        back = own_page
    joiner = '&' if '?' in back else '?'
    return redirect(back + (joiner + query.lstrip('?') if query else ''))


def api_queue_cancel(request, task_id):
    """Retira UNA peticion propia de la cola, o la devuelve a ella.

    Peticion de comunidad (asfault): "is there a way to cancel requests before
    they have started - for when you accidentally request analysis for some
    already deeply analysed line".  El caso es literalmente ese: te das cuenta
    del error justo despues de pedirlo, y hasta hoy no habia salida — la unica
    forma de sacar algo de la cola era esperar a que un motor lo buscase, o
    sea gastar exactamente lo que te acabas de dar cuenta de que sobra.

    PENDING Y SOLO PENDING.  Lo ARRENDADO no se cancela y no es una limitacion
    tecnica: ahi ya hay un motor buscando, los nodos ya se estan gastando, y
    lo unico que conseguiria cerrar la fila es tirar el trabajo hecho y perder
    su resultado.  El propio texto de la peticion lo dice — "before they have
    started" — y esa frontera es exactamente el estado de la fila.

    SIN CONFIRMACION Y CON DESHACER, que es la pareja que hace segura una
    accion destructiva de UNA fila: el error se arregla con otro click, y lo
    que vuelve es la misma peticion con su presupuesto y su sitio
    (§ ``ingest.restore_cancelled``).  Lo que si lleva confirmacion es vaciar
    la cola entera (§ ``api_queue_clear``), porque eso no se deshace fila a
    fila.

    LA CUENTA TIENE QUE SER LA TUYA y se comprueba aqui, igual que al
    adelantar: el boton solo sale donde la peticion es tuya, pero esconder un
    control no es negarlo.  "No es tuya", "ya se sirvio" y "no existe"
    contestan lo mismo a proposito, para que esta ruta no sea un contador de
    tareas ajenas.

    SIN PETICIONES ANONIMAS.  Una peticion sin nombre no es de nadie — es lo
    que ya decide el reparto justo con la marea sin sesion — y sin identidad no
    hay forma de decir que esa fila es tuya y no la de otro visitante que
    pincho la misma posicion.  Sin sesion, al login, que es lo que hacen todas
    las paginas personales.

    DE DONDE SE PULSA: de la lista de la cola y de la pagina de la POSICION,
    igual que el boton de adelantar desde el 15-ago
    (§ ``live_request.withdraw_control``).  Por eso la vuelta no es un destino
    fijo: ``back`` trae la pagina desde la que se pincho y solo se acepta si es
    una ruta de este sitio (§ ``_own_queue_page``).

    SIN ``csrf_exempt``, por lo mismo que ``api_request`` y que el boton de
    adelantar: esto lo manda un formulario del sitio, que lleva su token.
    Exenta, una pagina de terceros podria vaciarle la cola a quien la visitara
    con la sesion iniciada.
    """
    if request.method != 'POST':
        return JsonResponse({'error': 'POST only'}, status=405)
    if not request.user.is_authenticated:
        return redirect(f'/login/?next={quote("/atomicdb/me/")}')
    mine = AnalysisTask.objects.filter(pk=task_id,
                                       source=AnalysisTask.Source.USER,
                                       requested_by=request.user.username)
    undo = request.POST.get('undo') == '1'
    key = ''
    with atomic():
        if undo:
            # Aqui la posicion SI se bloquea, a diferencia de los arriendos:
            # ``restore_cancelled`` mira su estado antes de revivir la fila, y
            # el candado impide que un cierre (que absorbe las PENDING) se
            # cuele entre las dos cosas y deje un zombi.
            task = (mine.select_for_update().select_related('position')
                    .filter(state=AnalysisTask.TState.CANCELLED).first())
            if task is None:
                status = 'nothing-to-undo'
            else:
                key = task.position_id
                status = ('restored' if ingest.restore_cancelled(task)
                          else 'cannot-restore')
        else:
            task = (mine.select_for_update()
                    .filter(state=AnalysisTask.TState.PENDING).first())
            if task is None:
                status = 'not-yours'
            else:
                key = task.position_id
                status = ingest.withdraw_requester(task)
    if request.POST.get('back'):
        # El recibo viaja en la query y lo pinta la propia pagina: cancelar y
        # volver a una lista con una fila menos y sin una palabra es
        # exactamente como se siente un click que no se sabe si conto.
        return _own_queue_page(request, f'?{status}={task_id}')
    return JsonResponse({'status': status, 'task': task_id, 'key': key})


def api_queue_clear(request):
    """Vacia de golpe TODO lo que esta cuenta tiene esperando.

    Peticion de comunidad (Eclipsia, dos veces).  Cancelar de una en una
    resuelve el click equivocado; no resuelve el otro caso, que es el que de
    verdad duele: una racha larga que ya no se quiere.  El 6-ago una sola
    cuenta encolo 1.562 peticiones en una hora — deshacer eso con el boton de
    una fila son 1.562 clicks.

    MISMA SEMANTICA POR FILA que el boton de una (§ ``ingest.clear_own_queue``,
    § ``ingest.withdraw_requester``): lo que otra persona tambien pidio cambia
    de dueno y SIGUE en la cola, y solo sale lo que no esperaba nadie mas.
    Vaciar la cola propia no puede vaciarle la suya a nadie.

    CON CONFIRMACION, y es la unica de las dos que la lleva.  Una fila se
    deshace con un click; doscientas no — el deshacer de una en una existe
    porque la fila sabe cual era, y despues de un vaciado no queda ninguna
    pagina que sepa que habia.  El paso extra lo pone la plantilla (un
    desplegable que hay que abrir para llegar al boton, sin dialogo y sin
    depender de JS) y lo EXIGE esta vista: un POST sin ``confirm`` no vacia
    nada, porque esconder el boton detras de un desplegable no es negarlo.

    IDEMPOTENTE: a la segunda vez no queda ninguna pendiente y se contesta
    cero, que es la verdad y no un error.
    """
    if request.method != 'POST':
        return JsonResponse({'error': 'POST only'}, status=405)
    if not request.user.is_authenticated:
        return redirect(f'/login/?next={quote("/atomicdb/me/")}')
    if request.POST.get('confirm') != '1':
        return JsonResponse({'status': 'confirm-required',
                             'cancelled': 0, 'handed_over': 0}, status=400)
    with atomic():
        cancelled, handed = ingest.clear_own_queue(request.user.username)
    if request.POST.get('back'):
        return _own_queue_page(request,
                               f'?cleared={cancelled}&handed={handed}')
    return JsonResponse({'status': 'cleared', 'cancelled': cancelled,
                         'handed_over': handed})


def contributor_me(request):
    """Atajo a tu propia pagina. Sin sesion, al login de OpenBench.

    El enlace de la cabecera apunta AQUI y no a ``/atomicdb/user/<yo>/``: asi
    el chrome de todas las paginas sigue siendo el mismo HTML para cualquier
    visitante con sesion, y una copia cacheada no puede llevar el nombre de
    nadie en el destino del enlace (§ urls, por que map y method varian por
    cookie).  El ``next`` se compone con la ruta literal, no con nada que
    venga del cliente.
    """
    if not request.user.is_authenticated:
        return redirect(f'/login/?next={quote("/atomicdb/me/")}')
    return redirect(
        f'/atomicdb/user/{quote(request.user.username, safe="")}/')


def _account_named_any_case(username):
    """The one account whose name matches ``username`` ignoring case, or ''."""
    from django.contrib.auth import get_user_model
    names = list(get_user_model().objects.filter(username__iexact=username)
                 .values_list('username', flat=True)[:2])
    return names[0] if len(names) == 1 else ''


def contributor(request, username):
    """La pagina publica de una cuenta con actividad en AtomicDB.

    404 si no la tiene: una pagina vacia por cada nombre que alguien teclee
    seria afirmar que esa cuenta contribuye.  Lo que decide es actividad
    REAL — workers, peticiones o nombres propuestos — y no la existencia de
    la cuenta en OpenBench, que es otra base y otra pregunta.

    CON UNA EXCEPCION: la TUYA.  El enlace de la cabecera lleva aqui, asi que
    con la regla a secas todo el que estrena cuenta y pincha su propio nombre
    aterrizaba en un 404 — la primera respuesta del sitio a alguien que acaba
    de llegar.  Su pagina existe porque existe el, con los estados vacios
    diciendole que hacer; lo que sigue sin existir es la pagina publica de un
    nombre que no ha hecho nada, que es lo que protege esta regla.
    """
    username = (username or '')[:64]
    viewer = (request.user.username if request.user.is_authenticated else '')
    if viewer != username and not contributors.has_activity(username):
        # A name typed in another case goes to the real page (seaside_cliff,
        # 2-Nov-2026).  Only when exactly one account matches: two accounts
        # that differ only by case would each keep their own exact URL.
        canonical = _account_named_any_case(username)
        if canonical and canonical != username:
            return redirect('/atomicdb/user/%s/' % canonical)
        return render(request, 'atomicdb/missing.html', {
            'missing_note': 'No AtomicDB activity under that name (yet).',
        }, status=404)
    context = contributors.present(
        username, every_worker=request.GET.get('workers') == 'all')
    context.update({
        **_suggestions_badge(request),
        **_queue_receipt(request, viewer == username),
        'is_self': viewer == username,
        # Los titulos hablan de la persona que se esta mirando: "Your queue"
        # cuando eres tu, "alice's queue" cuando no.  La pagina es publica y
        # tutear al visitante sobre la cola de otro seria mentirle.
        'owner_label': 'Your' if viewer == username else f'{username}’s',
    })
    return render(request, 'atomicdb/contributor.html', context)


def contributor_workers(request, username):
    """Every worker of an account, as the bare table: the profile's "Show all".

    The profile shows the most recently seen machines only
    (§ ``contributors.WORKER_ROWS``); this loads the rest on click.
    """
    username = (username or '')[:64]
    if not contributors.has_activity(username):
        return HttpResponse(status=404)
    return render(request, 'atomicdb/_contributor_workers.html',
                  contributors.all_workers(username))


# Lo que se le dice a quien acaba de tocar su cola, por estado.  ``undo`` marca
# el unico que ofrece deshacer: retirar UNA fila es lo unico que la pagina
# siguiente sigue sabiendo reconstruir — despues de un vaciado ya no queda
# ninguna pagina que sepa que habia, y un traspaso no se puede deshacer sin
# quitarle a otra persona una peticion que ahora es suya.
QUEUE_RECEIPTS = {
    'cancelled': ('Request withdrawn. It is out of the queue and nothing was '
                  'spent on it.', True),
    'handed-over': ('You are off that request. Somebody else asked for the '
                    'same position, so it stays in the queue under them.',
                    False),
    'restored': ('Request back in the queue, with the same budget and the '
                 'same place it had.', False),
    'cannot-restore': ('That request could not go back: the position already '
                       'has a verdict.', False),
    'nothing-to-undo': ('Nothing to put back there.', False),
    'not-yours': ('Nothing to withdraw: that request is no longer waiting.',
                  False),
}


def _queue_receipt(request, is_self, back=''):
    """La frase de lo que acaba de pasarle a la cola propia, o ``{}``.

    Vuelve en la query porque el POST vuelve con un redirect (§ el boton de
    adelantar, mismo patron): cancelar y aterrizar en una lista con una fila
    menos y ni una palabra es exactamente como se siente un click del que no se
    sabe si conto.

    LO PINTAN LAS DOS PAGINAS DESDE LAS QUE SE RETIRA, la lista de la cola y la
    POSICION, porque el click vuelve a la que lo mando (§ ``_own_queue_page``).
    Sin esto, retirar desde una posicion dejaba la linea de estado en blanco y
    ni una palabra — y es justamente ahi donde el deshacer tiene que estar, que
    es lo que sostiene que retirar sea un click sin confirmacion.

    SOLO PARA QUIEN PUEDE HABERLO HECHO.  La pagina de una cuenta es publica, y
    una frase en segunda persona sobre una cola ajena — colgada ademas de un
    parametro que cualquiera puede escribir en un enlace — seria contarle a un
    visitante algo que no ha hecho.  En la pagina de la cuenta eso es "es la
    tuya"; en la posicion, que haya sesion.

    ``back`` es a donde vuelve el deshacer, y lo compone la pagina: la posicion
    quiere volver a si misma con su ruta, no a la lista de la cola.

    El identificador viaja para poder ofrecer deshacer, y no se comprueba aqui:
    quien decide si esa fila es tuya y si sigue retirada es el endpoint, que lo
    mira otra vez de todas formas.  Lo unico que se exige es que SEA un numero,
    para que la query no pueda meter nada raro en el formulario.
    """
    if not is_self:
        return {}
    cleared = request.GET.get('cleared')
    if cleared is not None and cleared.isdigit():
        count, handed = int(cleared), request.GET.get('handed', '')
        handed = int(handed) if handed.isdigit() else 0
        if not count and not handed:
            return {'queue_receipt': 'Nothing was waiting, so nothing '
                                     'changed.'}
        parts = []
        if count:
            plural = '' if count == 1 else 's'
            parts.append(f'Withdrew {count} waiting request{plural}.')
        if handed:
            those = 'that position' if handed == 1 else 'those positions'
            parts.append(f'{handed} of them stayed in the queue: somebody '
                         f'else had asked for {those} too.')
        return {'queue_receipt': ' '.join(parts)}
    for status, (text, undo) in QUEUE_RECEIPTS.items():
        task_id = request.GET.get(status)
        if task_id is None:
            continue
        receipt = {'queue_receipt': text}
        if undo and task_id.isdigit():
            receipt['queue_undo_task'] = task_id
            receipt['queue_undo_back'] = back
        return receipt
    return {}


# ---------------- campanas de exploracion ----------------
#
# QUIEN PUEDE QUE.  Proponer y votar es publico y sin cuenta, igual que el
# buzon de nombres; ACTIVAR es del propietario y de nadie mas.  Esa frontera
# es el producto entero, asi que esta escrita en un solo sitio (``is_staff``
# en ``campaign_state``) y no se deduce en ninguna plantilla: la portada
# esconde los botones por cortesia, el endpoint es quien dice que no.
#
# CSRF.  Mismo patron que el buzon de sugerencias: vistas normales, sin
# ``csrf_exempt``, y el token en el formulario.  Lo que se exime aqui es el
# protocolo de workers, que no tiene navegador detras; esto si lo tiene.

CAMPAIGN_MESSAGES = {
    'ok': 'Thanks: your line is on the board and open to votes.',
    'exists': 'That line was already proposed. Your vote counts on its row.',
    'rate-limited': 'Daily proposal limit reached, try again tomorrow.',
    'unknown-position': 'That position is not in the tree yet.',
    'name-taken': 'That title is already in use. Pick another one.',
    'voted': 'Vote counted.',
    'already': 'You had already voted for that campaign.',
    'activated': 'Campaign activated.',
    'paused': 'Campaign paused.',
    'done': 'Campaign closed.',
}


def _voter_token(request):
    """``(token, recien_creado)`` del visitante que propone o vota.

    Una cookie que no encaje en la forma esperada se DESCARTA y se sustituye
    en vez de rechazarse: lo que llega en un ``Cookie:`` lo escribe cualquiera,
    y el unico papel de este valor es agrupar los actos de una misma persona.
    Tratarlo como un dato de confianza seria darle un poder que no tiene.
    """
    raw = (request.COOKIES.get(CAMPAIGN_VOTER_COOKIE) or '').strip()
    if CAMPAIGN_VOTER_RE.fullmatch(raw):
        return raw, False
    return secrets.token_urlsafe(CAMPAIGN_VOTER_BYTES), True


def _campaign_reply(request, payload, status=200, token=None, minted=False):
    """JSON por defecto; vuelta a la portada si el POST vino de un boton.

    Los tres endpoints tienen contrato JSON porque son utiles fuera del
    navegador, pero los botones de la portada son formularios normales y sin
    JS — y aterrizar en una pagina de JSON crudo despues de votar es una web
    rota.  El campo ``back`` lo pide el formulario a proposito; quien no lo
    manda recibe el JSON tal cual estaba especificado.
    """
    back = request.POST.get('back')
    if back:
        # ``back=campaigns``: el boton vive en la lista completa, y volver a
        # la portada desde alli seria perder la pagina desde la que se voto.
        page = '/atomicdb/campaigns/' if back == 'campaigns' else '/atomicdb/'
        response = redirect(f"{page}?campaign={payload['status']}#campaigns")
    else:
        response = JsonResponse(payload, status=status)
    if token is not None and minted:
        response.set_cookie(CAMPAIGN_VOTER_COOKIE, token,
                            max_age=CAMPAIGN_VOTER_COOKIE_SECONDS,
                            samesite='Lax', httponly=True)
    return response


def _campaign_line_san(key):
    """El rotulo de una campana, generado del linaje de su raiz.

    Se autogenera y NO se acepta del cliente: es lo que la portada pinta como
    titulo de la tarjeta, y un titulo que escribe quien propone es un sitio
    donde escribir cualquier cosa.  La raiz manda; el texto es una lectura de
    la raiz.
    """
    preview, _full = _line_labels(key, preview_plies=CAMPAIGN_LINE_PLIES)
    return preview or 'start position'


def _campaign_name_for(pos, line_san):
    """Un nombre unico y legible para una campana recien propuesta.

    ``Campaign.name`` es unico desde el primer dia y no hay ningun sitio donde
    escribirlo a mano, asi que se deriva de la linea.  Chocar solo es posible
    contra una campana ya ``DONE`` sobre la misma raiz — el dedup cubre todo
    lo demas — asi que un sufijo corto basta, y si aun asi choca manda la
    clave, que es unica por construccion.
    """
    base = (line_san or '').strip()[:56].strip() or f'line-{pos.key[:12]}'
    name = base
    for suffix in range(2, 12):
        if not Campaign.objects.filter(name=name).exists():
            return name
        name = f'{base} #{suffix}'[:64]
    return f'line-{pos.key[:16]}-{secrets.token_hex(4)}'[:64]


def _tag_campaign_subtree(campaign, cap=CAMPAIGN_TAG_MAX_NODES,
                          batch=CAMPAIGN_TAG_BATCH):
    """Adopta de una vez el subarbol que YA existia bajo la raiz.

    Sin esto una campana recien activada solo puntuaria sobre lo que naciera a
    partir de ahora (§ ``ingest.expand``), y lo que la comunidad pide explorar
    es justo una linea que normalmente ya tiene medio arbol debajo.

    Dos reglas y las dos importan:

    * Solo se adopta lo que no tiene dueno.  Una posicion que ya pertenece a
      otra campana se queda donde esta: por transposicion los subarboles se
      solapan, y "el ultimo en activar se lo lleva todo" convertiria cada
      activacion en un robo silencioso.
    * Hay tope.  Esto corre dentro de un POST, y un BFS sin techo sobre un
      grafo de millones de nodos no es una operacion interactiva.  Se recorren
      como mucho ``cap`` nodos y se dice cuantos; lo que quede fuera lo
      recogera la herencia segun el arbol crezca.

    Se escribe con ``update`` por lotes y no con ``bulk_update``: todas las
    filas reciben EL MISMO valor, asi que cargar cincuenta mil instancias para
    escribir una columna identica en todas seria trabajo puro.
    """
    seen = {campaign.root_id}
    order = [campaign.root_id]
    frontier = [campaign.root_id]
    while frontier and len(seen) < cap:
        children = []
        for start in range(0, len(frontier), batch):
            children.extend(Edge.objects.filter(
                parent_id__in=frontier[start:start + batch],
            ).values_list('child_id', flat=True))
        nxt = []
        for child in children:
            if child in seen:
                continue
            seen.add(child)
            order.append(child)
            nxt.append(child)
            if len(seen) >= cap:
                break
        frontier = nxt
    tagged = 0
    for start in range(0, len(order), batch):
        # ``updated`` A MANO, y no es cosmetico.  Un ``update`` de queryset no
        # dispara ``auto_now``, y adoptar una posicion CAMBIA su prioridad —
        # el bono de campana es un termino de la formula del selector.  Con la
        # marca quieta, la pasada incremental (§ ingest, modo delta) no veria
        # moverse nada aqui y el subarbol adoptado se quedaria con su precio de
        # huerfano hasta que alguien lo tocara por otro motivo.  Mismo gesto
        # que ya hacen los cierres y la siembra de eval del padre.
        tagged += Position.objects.filter(
            key__in=order[start:start + batch], campaign__isnull=True,
        ).update(campaign=campaign, updated=timezone.now())
    return tagged, len(seen)


def _campaign_credit(request):
    """Quien firma la propuesta.

    Con sesion iniciada manda el usuario y el campo libre se IGNORA: si se
    aceptase, cualquiera podria firmar con su cuenta el nombre de otro, y un
    credito que se puede escribir a mano no es un credito.  Sin sesion queda
    el campo libre, que no afirma identidad ninguna y se pinta como lo que es.
    """
    user = getattr(request, 'user', None)
    if user is not None and user.is_authenticated:
        return user.username[:CAMPAIGN_PROPOSER_MAX_CHARS]
    return ' '.join((request.POST.get('name') or '').split())[
        :CAMPAIGN_PROPOSER_MAX_CHARS]


def campaign_propose(request):
    """Propuesta publica de campana, sin cuenta: ``key=<clave de posicion>``.

    Del visitante se acepta QUE posicion, con que TITULO llamarla y, si es
    anonimo, con que nombre firmarla.  El estado nace ``PROPOSED``: proponer
    no enciende nada, solo pone la linea en la lista.

    TITULO Y LINEA SON COSAS DISTINTAS.  ``line_san`` sale siempre del linaje
    y es la IDENTIDAD de la campana — lo que de verdad se va a explorar — asi
    que no se acepta del cliente ni cuando trae titulo.  El titulo es solo el
    rotulo: si viene, es el nombre; si no, se deriva de la linea.  Como el
    nombre es unico en la tabla, un titulo ya usado se rechaza SIN crear nada,
    para que quien propone elija otro en vez de encontrarse con una campana
    llamada "lo mismo #2".

    Anti-spam en dos capas, ninguna de ellas un captcha: el dedup por raiz
    (proponer una linea ya propuesta devuelve la que hay, para que la gente
    vote en vez de duplicar) y un tope diario por cookie.
    """
    if request.method != 'POST':
        return JsonResponse({'error': 'POST only'}, status=405)
    token, minted = _voter_token(request)

    def reply(payload, status=200):
        return _campaign_reply(request, payload, status, token, minted)

    # La clave se recorta al ancho de la columna antes de consultar: no cambia
    # ninguna respuesta (nada mas largo puede existir) y evita mandar a la
    # base una cadena arbitraria del cliente.
    key = (request.POST.get('key') or '').strip()[:64]
    if not Position.objects.filter(key=key).exists():
        return reply({'status': 'unknown-position', 'id': None}, 404)
    title = ' '.join((request.POST.get('title') or '').split())[
        :CAMPAIGN_TITLE_MAX_CHARS]
    proposed_by = _campaign_credit(request)
    # Se guarda SOLO en las propuestas sin cookie: es lo unico que las agrupa,
    # y en las demas seria un dato personal que no hace falta para nada.
    client_ip = _client_ip(request) if minted else ''
    day_ago = timezone.now() - timedelta(days=1)
    with atomic():
        # El bloqueo sobre la RAIZ serializa las propuestas de esa linea: sin
        # el, dos envios simultaneos pasan los dos el dedup y la linea acaba
        # con dos campanas abiertas que nadie sabe cual es.
        pos = Position.objects.select_for_update().get(key=key)
        existing = (Campaign.objects
                    .filter(root=pos, state__in=Campaign.OPEN_STATES)
                    .order_by('id').first())
        if existing is not None:
            return reply({'status': 'exists', 'id': existing.id})
        if Campaign.objects.filter(
                proposed_token=token,
                created__gte=day_ago).count() \
                >= CAMPAIGN_PROPOSALS_PER_VOTER_DAY:
            return reply({'status': 'rate-limited', 'id': None}, 429)
        # Sin cookie previa el token es NUEVO, asi que su contador vale cero
        # por construccion y el tope de arriba no acota nada: bastaba con no
        # devolver la cookie para proponer sin limite, y cada propuesta cuesta
        # un recorrido de linaje entero.  A esas — y solo a esas — se les
        # cuenta por direccion, como a las sugerencias de nombre.  El CGNAT
        # sigue protegido: quien devuelve su cookie no entra aqui jamas.
        if minted and Campaign.objects.filter(
                proposed_ip=client_ip,
                created__gte=day_ago).count() \
                >= CAMPAIGN_PROPOSALS_PER_VOTER_DAY:
            return reply({'status': 'rate-limited', 'id': None}, 429)
        line_san = _campaign_line_san(pos.key)
        if title and Campaign.objects.filter(name=title).exists():
            return reply({'status': 'name-taken', 'id': None}, 409)
        try:
            # ``atomic`` anidado = savepoint: si la unicidad salta por una
            # carrera con otra propuesta, se deshace SOLO esto y la
            # transaccion de fuera sigue viva para poder contestar.
            with atomic():
                campaign = Campaign.objects.create(
                    name=title or _campaign_name_for(pos, line_san),
                    root=pos, line_san=line_san,
                    state=Campaign.CState.PROPOSED,
                    # El espejo deprecado se escribe a mano en el unico sitio
                    # que no pasa por ``apply_state``: una propuesta NO esta
                    # activa, y el default del campo (heredado de cuando el
                    # booleano mandaba) dice que si.
                    active=False,
                    proposed_by=proposed_by,
                    proposed_token=token,
                    proposed_ip=client_ip)
        except IntegrityError:
            return reply({'status': 'name-taken', 'id': None}, 409)
    return reply({'status': 'ok', 'id': campaign.id})


def campaign_vote(request, campaign_id):
    """Un voto por campana y por cookie. Repetirlo no suma.

    El recuento cacheado se reescribe con el ``COUNT`` real en la misma
    transaccion que el voto, nunca con un ``+1``: un incremento pierde una
    carrera y deja la portada mintiendo hasta que alguien lo note.

    Pero un ``COUNT`` sin bloquear la campana pierde EXACTAMENTE la misma
    carrera: dos votantes cuentan a la vez, los dos ven el mismo total y el
    segundo lo reescribe con el numero del primero.  Aqui no hay nada que lo
    repare despues — la desviacion es permanente y alimenta CAMPAIGN_BONUS —
    asi que la campana se bloquea antes de contar y los votos concurrentes
    hacen cola.
    """
    if request.method != 'POST':
        return JsonResponse({'error': 'POST only'}, status=405)
    token, minted = _voter_token(request)

    def reply(payload, status=200):
        return _campaign_reply(request, payload, status, token, minted)

    try:
        campaign = Campaign.objects.get(id=campaign_id)
    except Campaign.DoesNotExist:
        return reply({'status': 'unknown-campaign', 'votes': 0}, 404)
    name = ' '.join((request.POST.get('name') or '').split())
    with atomic():
        # El bloqueo va PRIMERO y sobre la campana, que es la fila cuyo
        # recuento se va a reescribir: serializa a los votantes de ESTA
        # campana y a nadie mas.
        locked = (Campaign.objects.select_for_update()
                  .filter(id=campaign.id).first())
        if locked is None:
            return reply({'status': 'unknown-campaign', 'votes': 0}, 404)
        _row, created = CampaignVote.objects.get_or_create(
            campaign=locked, token=token,
            defaults={'name': name[:CAMPAIGN_PROPOSER_MAX_CHARS]})
        votes = _recount_campaign_votes(locked.id)
    return reply({'status': 'voted' if created else 'already', 'votes': votes})


def _recount_campaign_votes(campaign_id):
    """Reescribe la cache de votos con el COUNT que ve LA BASE.

    Contar en Python y guardar despues deja una ventana entre las dos cosas, y
    un voto que commitee justo ahi se pierde para siempre: no hay ninguna
    pasada posterior que recalcule esta columna, y de ella come CAMPAIGN_BONUS.
    Con el COUNT dentro del mismo UPDATE no hay ventana que perder.

    Devuelve lo que quedo escrito, que es lo unico que se le puede contar al
    votante sin volver a mentirle.
    """
    counted = Subquery(
        CampaignVote.objects.filter(campaign=OuterRef('pk'))
        .order_by().values('campaign').annotate(n=Count('pk')).values('n'),
        output_field=IntegerField())
    Campaign.objects.filter(id=campaign_id).update(
        votes=Coalesce(counted, Value(0)))
    return (Campaign.objects.filter(id=campaign_id)
            .values_list('votes', flat=True).first() or 0)


def campaign_state(request, campaign_id):
    """Activar, pausar o cerrar una campana. SOLO el propietario.

    Aqui es donde vive la unica asimetria del diseno: los votos ordenan la
    lista y no deciden nada.  ``is_staff`` es el criterio — el mismo que
    distingue al propietario en el Django de este sitio — y responde 403 a
    todo lo demas, este quien este mirando la portada.

    ``pause`` y ``done`` NO desetiquetan nada.  Las etiquetas son de la
    posicion, no del turno: una campana pausada que se reactiva tiene que
    recuperar su subarbol, y borrar cincuenta mil etiquetas para volver a
    escribirlas manana es trabajo a cambio de nada.  El estado ya basta para
    que el selector deje de puntuarla.
    """
    if request.method != 'POST':
        return JsonResponse({'error': 'POST only'}, status=405)
    user = getattr(request, 'user', None)
    if user is None or not user.is_authenticated or not user.is_staff:
        return JsonResponse({'status': 'forbidden'}, status=403)
    try:
        campaign = Campaign.objects.get(id=campaign_id)
    except Campaign.DoesNotExist:
        return JsonResponse({'status': 'unknown-campaign'}, status=404)
    action = (request.POST.get('action') or '').strip().lower()
    if action == 'activate':
        with atomic():
            campaign.apply_state(Campaign.CState.ACTIVE)
            tagged, visited = _tag_campaign_subtree(campaign)
        return _campaign_reply(request, {'status': 'activated',
                                         'id': campaign.id,
                                         'tagged': tagged,
                                         'visited': visited})
    if action in ('pause', 'done'):
        campaign.apply_state(Campaign.CState.PAUSED if action == 'pause'
                             else Campaign.CState.DONE)
        return _campaign_reply(request, {
            'status': 'paused' if action == 'pause' else 'done',
            'id': campaign.id})
    return JsonResponse({'status': 'bad-action'}, status=400)


def _campaign_identity(campaign):
    """Titulo, linea y credito de una campana, tal y como se pintan.

    La linea solo baja a subtitulo cuando DICE algo que el titulo no dice ya:
    sin titulo propio el nombre ES la linea, y repetirla debajo de si misma no
    informa a nadie.  El credito nunca queda en blanco — una propuesta sin
    firma es anonima, y decirlo es mas honesto que dejar un hueco.
    """
    return {
        'id': campaign.id, 'title': campaign.name,
        'line_san': campaign.line_san,
        'line_shown': ('' if campaign.line_san == campaign.name
                       else campaign.line_san),
        'root_key': campaign.root_id, 'votes': campaign.votes,
        'proposed_by': campaign.proposed_by,
        'proposed_by_h': campaign.proposed_by or 'anonymous',
    }


def _campaign_context(request):
    """Lo que la portada pinta de campanas: la activa arriba y el buzon.

    Los conteos de progreso salen de UNA consulta agrupada para todas las
    campanas activas, no de tres por campana — y desde hoy esa consulta la
    paga el ciclo del servicio, no el visitante.  La cache de pagina de 15 s
    no bastaba: varia por cookie, asi que cada visitante distinto pagaba su
    propio recorrido de las posiciones etiquetadas, y una campana popular
    etiqueta cientos de miles (§ metrics.campaign_progress).  Lo que se cede
    es lo mismo que ceden los contadores de arriba: la edad de la medida, no
    su exactitud.

    Los botones de propietario se calculan aqui y no en la plantilla por la
    misma razon que el enlace de moderacion (§ ``_suggestions_badge``): la
    portada varia por cookie, asi que su render de staff no se le sirve a
    nadie mas.
    """
    active = list(Campaign.objects.filter(state=Campaign.CState.ACTIVE)
                  .order_by('-votes', 'id')[:HOME_ACTIVE_CAMPAIGNS])
    totals = metrics.campaign_progress([c.id for c in active]) if active else {}
    cards = []
    for campaign in active:
        row = totals.get(campaign.id, {})
        total = row.get('total', 0)
        resolved = row.get('resolved', 0)
        cards.append({
            **_campaign_identity(campaign),
            'total': total, 'total_h': _human(total),
            'explored': row.get('explored', 0),
            'explored_h': _human(row.get('explored', 0)),
            'resolved': resolved, 'resolved_h': _human(resolved),
            'solved_pct': round(100.0 * resolved / total, 1) if total else 0.0,
        })
    # Una sola consulta (la lista es corta): el recorte se hace aqui, y lo
    # que se queda fuera se cuenta para que la portada lo diga y enlace la
    # lista entera — una propuesta nueva tiene cero votos y sin ese enlace no
    # aparecia en ningun sitio.
    # PAUSED too: a campaign that lost the lead is still open and can win it
    # back on votes (§ community_campaign), so it has to stay where people vote.
    waiting = list(Campaign.objects.filter(state__in=WAITING_CAMPAIGN_STATES)
                   .order_by('-votes', '-created'))
    proposed = [_campaign_identity(campaign)
                for campaign in waiting[:HOME_PROPOSED_CAMPAIGNS]]
    proposed_total = len(waiting)
    user = getattr(request, 'user', None)
    is_owner = bool(user is not None and user.is_authenticated
                    and user.is_staff)
    outcome = request.GET.get('campaign', '')
    return {'campaign_cards': cards, 'campaigns_proposed': proposed,
            'campaigns_proposed_total': proposed_total,
            'campaign_owner': is_owner,
            'campaign_message': CAMPAIGN_MESSAGES.get(outcome, '')}


def _proposed_reach(row):
    """The stored reach of a proposed line, formatted like the home card.

    ``None`` when it has not been measured yet: the row then shows nothing
    rather than zeros.  Measured by a timer (§ proposed_campaigns), never here.
    """
    if not row:
        return None
    total = row.get('total', 0)
    resolved = row.get('resolved', 0)
    return {
        'total_h': _human(total),
        'explored_h': _human(row.get('explored', 0)),
        'resolved_h': _human(resolved),
        'solved_pct': round(100.0 * resolved / total, 1) if total else 0.0,
        'capped': bool(row.get('capped')),
        'measured_at': row.get('measured_at'),
    }


def _campaign_proof_numbers(root_keys):
    """Proof and disproof numbers of each line's root, in one query.

    "How many positions would we need to solve to prove it's a win for White"
    (BManBJ, 8-Nov-2026) is exactly the proof number the default proof
    campaign already keeps for every position: the fewest unsolved positions
    whose solving would prove a White win, along the cheapest lines.  The
    disproof number is the same count for showing White cannot win.
    """
    campaign = proof.default_campaign(create=False)
    if campaign is None:
        return {}
    keys = [key for key in root_keys if key]
    if not keys:
        return {}
    out = {}
    for row in (ProofNode.objects.filter(campaign=campaign,
                                         position_id__in=keys)
                .values('position_id', 'pn', 'dn')):
        pn, dn = row['pn'], row['dn']
        out[row['position_id']] = {
            'proven': pn == 0,
            'refuted': dn == 0,
            'pn_h': proof.format_number(pn),
            'dn_h': proof.format_number(dn),
        }
    return out


def campaigns(request):
    """La lista ENTERA de campanas propuestas, con los mismos botones.

    La portada recorta el buzon a ``HOME_PROPOSED_CAMPAIGNS`` para no crecer
    con cada propuesta, y el aviso de Discord mandaba a la portada: una
    propuesta recien puesta, con cero votos, no salia en ningun sitio y nadie
    podia llegar a ella para votarla.  Aqui estan todas, mas votadas primero
    y a igualdad la mas nueva, sin recorte y sin cache (es una consulta).
    """
    reach = proposed_campaigns.stored()
    proposed = list(Campaign.objects
                    .filter(state__in=WAITING_CAMPAIGN_STATES)
                    .order_by('-votes', '-created'))
    proofs = _campaign_proof_numbers(campaign.root_id for campaign in proposed)
    rows = [{**_campaign_identity(campaign),
             'reach': _proposed_reach(reach.get(campaign.id)),
             'proof': proofs.get(campaign.root_id)}
            for campaign in proposed]
    user = getattr(request, 'user', None)
    is_owner = bool(user is not None and user.is_authenticated
                    and user.is_staff)
    outcome = request.GET.get('campaign', '')
    return render(request, 'atomicdb/campaigns.html', {
        'campaigns_proposed': rows, 'campaign_owner': is_owner,
        'campaign_message': CAMPAIGN_MESSAGES.get(outcome, ''),
        'home_limit': HOME_PROPOSED_CAMPAIGNS})


# Por debajo de esto no hay linea que verificar: son la jugada y su respuesta,
# y para eso ya esta el boton de al lado.
PV_VERIFY_MIN_PLIES = 4


def _pv_verify_plies(pos):
    """Plies verificables de la PV vigente, o 0 si el boton no procede.

    Cuenta SIN tocar la base — el mismo ``current_line`` que usa el helper que
    encolara — y no promete legalidad: la PV puede estar rota y el helper corta
    donde toque.  Lo que decide es si hay algo que ofrecer.
    """
    if pos.status != 'UNKNOWN':
        return 0
    line = solve_estimate.current_line(pos)
    pv = (line or {}).get('pv')
    if not isinstance(pv, list) or len(pv) < PV_VERIFY_MIN_PLIES:
        return 0
    return min(len(pv), ingest.PV_VERIFY_MAX_PLIES)


def _pv_verify_lines(pos):
    """Que lineas puede elegir el boton aqui: numero, jugada y procedencia.

    LO QUE ARREGLA (Wolfram, 14-ago): "verify PV still completely useless for
    requesting other lines in PV than second - it always tries to request first
    line".  El boton caia por la lista y paraba en el primer hueco, asi que
    mientras la 1 tuviera algo que comprar no habia click que llegara a la 3.
    Faltaba la mitad de arriba del camino: un sitio donde decir cual.

    LOS NUMEROS SON LOS DEL PASEO, no los de un bucle de plantilla: salen de
    ``ingest.verify_candidates``, que es la misma lista que caminara el click.
    Contarlas aqui por separado seria volver a lo mismo por otra puerta: elegir
    la 3 de una lista y comprar la 3 de otra.

    Y CADA UNA SE NOMBRA POR SU JUGADA, no solo por su numero: en el escaparate
    de arriba las lineas se leen por lo que juegan, y un desplegable de "1, 2,
    3" obligaria a contar filas para saber cual es cual.  Las que salen del
    arbol lo dicen, con las mismas palabras que el recibo (§ _pv_verify_line):
    no son lo que el motor sostiene hoy sino una jugada que un pase ancho dejo
    sembrada.
    """
    offered = []
    for index, pv, from_tree in ingest.verify_candidates(pos):
        san = _move_san(pos.fen, pv[0])
        offered.append({
            'index': index, 'san': san, 'from_tree': from_tree,
            'label': f'{san} (from the tree)' if from_tree else san})
    return offered


def _queued_children(moves):
    """Cuantos de estos hijos tienen analisis EN VUELO, en UNA consulta.

    Es la unica de las tres cifras del resumen que no viaja ya en la fila, y
    entra por un ``IN`` sobre claves indexadas — no por una pregunta por hijo:
    una tabla abierta son treinta y tantas filas, y ese patron es exactamente
    el que convierte una pagina publica en treinta viajes a la base.

    "En vuelo" es lo MISMO que llama vivo la linea de estado de esta posicion
    (§ live_request): esperando en la cola o ya arrendado a un worker.  Dos
    definiciones de vivo en la misma pagina son dos numeros que se contradicen.
    """
    return sum(1 for states in _pending_children(moves).values()
               if states & {'queued', 'running'})


# What each pending state of a row means, in the words of its marker's
# tooltip.  The info panel above the table says the same thing.
PENDING_MARKS = {
    'writing': ('writing', 'a search of this move has finished and its result '
                'is waiting to be written into the tree'),
    'running': ('running', 'a worker is searching this move right now'),
    'queued': ('queued', 'analysis of this move is requested and waiting for '
               'a worker'),
}
# One marker per row, the one closest to changing the number first.
PENDING_ORDER = ('writing', 'running', 'queued')


def _pending_children(moves):
    """``{child key: set of states}`` for the rows with work in flight, in ONE
    statement.

    ``queued`` and ``running`` are the task states ``_queued_children``
    always counted (PENDING and LEASED, § live_request).  ``writing`` is a
    task a worker already delivered whose ``IngestJob`` the writers have not
    applied yet (PENDING or PROCESSING): the submit marks the task COMPLETED
    and leaves the result in that queue (§ api_submit, ingest_queue), so
    between the two the row would otherwise say nothing.  A FAILED job is
    left out: nothing is about to land.  Keys only, through the same indexed
    ``IN`` as before, plus the one-to-one join to the job.
    """
    keys = [move['key'] for move in moves if move.get('key')]
    if not keys:
        return {}
    states = {}
    rows = (AnalysisTask.objects
            .filter(position_id__in=keys)
            .filter(Q(state__in=(AnalysisTask.TState.PENDING,
                                 AnalysisTask.TState.LEASED))
                    | Q(state=AnalysisTask.TState.COMPLETED,
                        ingest_job__state__in=(
                            IngestJob.JState.PENDING,
                            IngestJob.JState.PROCESSING)))
            .values_list('position_id', 'state'))
    for key, state in rows:
        states.setdefault(key, set()).add(
            'queued' if state == AnalysisTask.TState.PENDING
            else 'running' if state == AnalysisTask.TState.LEASED
            else 'writing')
    return states


def _open_claims(moves):
    """``{child key: kind}`` of the open rows with an unconfirmed closing
    line, in ONE statement.

    A line that ends in mate (or a tablebase win) the server could not prove,
    delivered by an account that is not trusted, is kept as an open
    ``PendingClaim`` and changes nothing in the tree (§ ingest, the trust
    gate).  It is resolved when the position closes or an exhaustive search
    refutes the line.  Only open rows ask: a closed one has its claims
    resolved by the closure itself.
    """
    keys = [move['key'] for move in moves
            if move.get('key') and move.get('status') == 'UNKNOWN']
    if not keys:
        return {}
    claims = {}
    for key, kind in (PendingClaim.objects
                      .filter(position_key__in=keys, resolved__isnull=True)
                      .values_list('position_key', 'kind')):
        # A mate claim says more than a tablebase one; one mark per row.
        if claims.get(key) != PendingClaim.Kind.MATE:
            claims[key] = kind
    return claims


def _with_pending_marks(moves):
    """Each row's marker for work in flight, and an unconfirmed claim.

    Two statements for the whole table (§ _pending_children,
    § _open_claims), never one per row.  Rows come back with ``pending``
    (a ``(label, tooltip)`` pair or None), ``pending_state``, ``claim_mark``
    (the same pair or None) and ``in_flight`` (queued or running, what the
    header's summary counts).
    """
    pending = _pending_children(moves)
    claims = _open_claims(moves)
    for move in moves:
        states = pending.get(move.get('key'), set())
        state = next((s for s in PENDING_ORDER if s in states), None)
        move['pending_state'] = state
        move['pending'] = PENDING_MARKS[state] if state else None
        move['in_flight'] = bool(states & {'queued', 'running'})
        kind = claims.get(move.get('key'))
        move['claim_mark'] = None if kind is None else (
            ('unconfirmed mate', 'a worker reported a forced mate from this '
             'position that the server could not prove, from an account '
             'whose unproven lines are not used. The position stays open '
             'until it is closed another way or the line is refuted')
            if kind == PendingClaim.Kind.MATE else
            ('unconfirmed win', 'a worker reported a line from this position '
             'that ends in a tablebase win the server could not prove, from '
             'an account whose unproven lines are not used. The position '
             'stays open until it is closed another way or the line is '
             'refuted'))
    return moves


def _header_move(pos):
    """The move the header's number comes from, or None.

    An open position quotes its backed value, which comes through
    ``backed_move``, or its own search when the backup settled there
    (§ ingest._backed_for returns no move then), which is ``best_move``.
    A proven position quotes its verdict, not a backed value, so a backed
    move left over from before the closure names nothing, and neither does
    a backed value that is not the own search's and has no move behind it.
    """
    if pos.status != 'UNKNOWN' or pos.backed_eval is None:
        return None
    return pos.backed_move or (
        pos.best_move if pos.backed_eval == pos.eval_cp else None)


def _first_among_equals(moves, pos):
    """The move that goes first among rows of the same rank.

    The table orders by value, and rows of equal value are a tie it still
    has to break.  It used to be broken by the order the edges came back in,
    which on PostgreSQL is physical storage order: on a tie the top row was
    whichever edge happened to be read first, and the arrow, which names the
    header's move, pointed somewhere else.  Live on 26-Oct, Black to move in
    ``rnb1k1nr/2p2p1p/4p1p1/3p4/p3B3/N1P2P2/1P1P1bPP/R1BQ1K1R``: four moves
    at 0.00, the arrow and ``best_move`` on c8a6, the top row h7h5.

    So the tie goes to the move ``_arrow_move`` picks for this position: the
    header's move when it is a row the backup can stand on, otherwise the
    position's own ``best_move``, which is where the arrow falls when no row
    carries a number.  Any other tie is broken by the move itself, so the
    order no longer depends on how the database stores the edges.
    """
    header = _header_move(pos)
    if header is not None and any(
            move['uci'] == header and not move.get('floor')
            for move in moves):
        return header
    return pos.best_move


def _arrow_move(moves, pos):
    """The move of the board arrow: the one the header's number comes from.

    An open position quotes its backed value, which comes through
    ``backed_move``, or its own search when the backup settled there
    (§ _header_move).  The top row need not be that move: an unsearched
    claim can top the table and still be vetoed by the backup (1bbe0b3e,
    14-Oct: the arrow on g4h5, seeded at 1179, under a header of 1224
    through g8h8).  The rule below decides when there is no such move (a
    proven position, nothing backed yet) or it is blocked, a refused floor
    or not a row.  On a tie of value the table puts this same move first
    (§ _first_among_equals), so the arrow and the top row agree.

    Mismo contrato que tenia el inline de ``explore`` — la primera fila con
    valor manda, y sin valor manda ``pos.best_move``.

    A REPETITION IS A MOVE TOO (owner, 26-Nov-2026).  A move that lands on
    the line the visitor came by is worth 0 (see _child_moves) and stays a
    candidate: when the draw is the best the side to move has, which is the
    defender's case, the arrow points at it, labelled as the repetition it
    is.  The arrow used to pass over it, and on a loop of the Sicilian
    family the defender was shown castling into -1160 instead of the draw
    that repeating gives him.  An attacker's repetition loses to any move
    worth more than 0 the ordinary way.  Only when no row carries a number
    does a blocked ``best_move`` keep the arrow quiet, as before.

    A row valued on the line (``line_value``: a repetition, or a move whose
    line comes back) is not what the header's number was worked out from,
    so the header's move gives way to the table's order wherever such a row
    sits at or above it.

    A floor the position does not take (§ ingest.refuses_floor) is passed
    over the same way: the arrow goes to the first row the backup can stand
    on, so the move recommended and the number quoted are one pair.
    """
    blocked = {m['uci'] for m in moves if m.get('blocked')}
    header_move = _header_move(pos)
    for move in moves:
        if move.get('line_value') is not None:
            break             # the line, not the header, decides from here
        if move['uci'] == header_move and not move.get('floor'):
            return header_move
    for move in moves:
        if move.get('floor'):
            continue
        if move.get('score') is not None or move.get('mate') is not None:
            return move['uci']
        break
    return None if pos.best_move in blocked else pos.best_move


def _line_note(moves, arrow, eval_stm, route_keys):
    """Whether the page says that its rows follow the line, not the header.

    The value a position stores is a fact about the position, worked out
    with that position alone as the line (invariant 6).  The rows are what
    the moves are worth by the route the visitor came by, and on a route
    that a move repeats they can disagree: on the Sicilian loop, Black's
    page quotes -1141 for a position where Bf8 repeats and is worth 0.
    True only on a route where some row is valued on that line and the best
    row's number is not the header's.
    """
    if route_keys is None or eval_stm is None or arrow is None:
        return False
    if not any(move.get('line_value') is not None for move in moves):
        return False
    best = next((move for move in moves if move['uci'] == arrow), None)
    return (best is not None and best.get('score') is not None
            and best.get('mate') is None and best['score'] != eval_stm)


def _pv_cut_at_repetition(pos, line):
    """La linea tal y como se ENSEÑA: cortada en su primer cruce consigo
    misma (invariante 6 de docs/value-semantics.md).

    El motor tiene derecho a UNA vuelta gratis dentro de su PV — la primera
    reentrada a la raiz de su busqueda no puntua tablas por la regla
    ``repetition < ply``, y el caso Eclipsia (6-ago) es literalmente eso:
    ocho plies de lanzadera de alfil y despues el plan de verdad.  Enseñar
    esa vuelta como "mejor linea" es enseñar una repeticion como si fuera
    progreso.  El corte INCLUYE la jugada que cierra el bucle — asi el chip
    de repeticion de al lado es verificable a ojo: la ultima jugada mostrada
    vuelve a una posicion por la que la linea ya paso — y tira lo de detras,
    que no es continuacion de esta linea sino la linea de la posicion
    repetida otra vez.

    Solo RENDER: el JSON almacenado no se toca (ni la verificacion de PV ni
    la siembra leen esta copia).  Una PV que no se deja replicar — jugada
    ilegal, tokens rotos — se enseña tal cual: este corte adjudica
    repeticiones, no legalidad.
    """
    pv = line.get('pv')
    if not isinstance(pv, list) or len(pv) < 4:
        # Un ciclo necesita 4 plies como minimo (cada bando ha de deshacer
        # lo suyo); por debajo no hay nada que caminar.
        return line
    seen = {pos.key}
    fen = pos.fen
    for index, uci in enumerate(pv):
        if not isinstance(uci, str):
            return line
        try:
            fen = logic.apply_move(fen, uci)
        except Exception:
            return line
        key = logic.key_of(fen)
        if key in seen:
            kept = pv[:index + 1]
            shown = dict(line, pv=kept, pv_repetition=True)
            raw = line.get('raw')
            if isinstance(raw, str) and ' pv ' in raw:
                shown['raw'] = raw.split(' pv ')[0] + ' pv ' + ' '.join(kept)
            return shown
        seen.add(key)
    return line


def _analysis_lines_for_display(pos):
    """Las lineas de ``last_analysis`` listas para la plantilla.

    Una copia por linea cuando hay corte y la misma referencia cuando no:
    cero escrituras, y el ``last_analysis`` del modelo queda intacto para
    todos los consumidores que RAZONAN con el (verificacion, siembra,
    distancia de mate reclamada).
    """
    return [_pv_cut_at_repetition(pos, line)
            for line in (pos.last_analysis or [])
            if isinstance(line, dict)]


def _moves_summary(moves):
    """De que esta hecha la tabla de abajo, en una linea de cabecera.

    Reporte de comunidad sobre un nodo con cinco lineas vigentes y 136 MILLONES
    de nodos invertidos: "here I can request remaining moves while no analysis
    is done in the node ... and just a bunch of walked evals ... feels wrong
    idk".  El nodo tenia analisis de sobra; lo que no tenia era una frase que
    dijera cuanto de esa lista es motor mirando ESA jugada y cuanto es una
    siembra de las lineas de aqui.  Sin ella la unica lectura posible era la
    peor: veintitantas filas con numero y ni una busqueda detras.

    Los dos primeros numeros salen del MISMO predicado que ordena la tabla
    (§ _walked_value), asi que el resumen y el orden no pueden discrepar.  Lo
    que no suma al total de hijos son las jugadas sin valor de ningun tipo, y
    esas las cuenta el boton de anchura, que es ademas lo unico que se puede
    hacer con ellas.
    """
    if not moves:
        return ''
    searched = sum(1 for move in moves if move['searched'])
    walked = sum(1 for move in moves if move['walked'])
    # Rows that already carry their marks (§ _with_pending_marks) are counted
    # from them: the same statement, read once for the table and the summary.
    if all('in_flight' in move for move in moves):
        queued = sum(1 for move in moves if move['in_flight'])
    else:
        queued = _queued_children(moves)
    # El primero se dice SIEMPRE, cero incluido: "0 searched" es justo la
    # historia del nodo del reporte, y callarlo la deja sin contar.
    parts = [f'{searched} searched']
    if walked:
        parts.append(f'{walked} from lines only')
    if queued:
        parts.append(f'{queued} queued')
    return 'Moves here: ' + ' · '.join(parts)


def _node_story(pos):
    """Lo que ESTA posicion tiene detras, dicho por la cabecera.

    La pagina ensenaba los nodos invertidos en una linea gris debajo del FEN,
    junto a las visitas y los segundos, y el visitante del reporte leyo la
    cabecera entera como "no analysis is done in the node".  Con busqueda
    propia el nodo lo dice arriba y con sus dos numeros: cuanto se busco y en
    cuantos pases, que es ademas la explicacion de por que la tabla de abajo
    tiene mas jugadas con valor que lineas tiene un pase (§ _own_search).

    Sin nodos no hay frase: el caso sembrado ya lo cuenta su chip ``walked``, y
    repetirlo aqui seria decir dos veces lo mismo con dos redacciones.
    """
    nodes = pos.nodes_invested or 0
    if nodes <= 0:
        return ''
    passes = pos.visits or 0
    if passes <= 0:
        return f'This position: analysed ({_human(nodes)} nodes)'
    return (f'This position: analysed ({_human(nodes)} nodes across '
            f'{passes} pass{"" if passes == 1 else "es"})')


# How many parents of a proven position the provenance line reads.  The one
# whose search closed it carries a stored line, and a position has few such
# parents; the cap keeps a page on a crossroads of transpositions to one
# bounded read.
PROVENANCE_MAX_PARENTS = 8


def _join_moves(ucis, shown=3):
    """``a``, ``a and b``, ``a, b and c``, ``a, b, c and 2 more``."""
    if len(ucis) <= 1:
        return ''.join(ucis)
    if len(ucis) <= shown:
        return ', '.join(ucis[:-1]) + ' and ' + ucis[-1]
    return ', '.join(ucis[:shown]) + f' and {len(ucis) - shown} more'


def _mate_pv_provenance(pos, active_ucis=None, route_keys=None):
    """Which search produced this MATE_PV closure, when the page can show it.

    A MATE_PV page printed its winning line and nothing about where it came
    from.  The line is the PV of a search one ply up: the ingest closes the
    child the line enters and materialises the rest of it as a chain, every
    link closed by the line's suffix (§ ingest.ingest_analysis,
    ingest.materialise_won_line).  So the evidence is checked, not assumed:
    a parent whose CURRENT stored lines (not an earlier wider pass) contain
    exactly the move into this position plus this position's winning line
    is the search that proved it.  A parent searched again since may no
    longer show that line, and then nothing is claimed.

    A link deeper in a chain has no such parent: the link above it is
    closed by the same line and was never searched.  That parent is named
    instead, by the same equality on its winning line, so a visitor can
    climb the chain to the search a link at a time.

    One query, bounded by ``PROVENANCE_MAX_PARENTS``.  The move is named in
    SAN from the parent's FEN, which the same query brings (§ san).
    """
    line = (pos.won_line or '').split()
    if not line:
        return None
    rows = (Edge.objects.filter(child=pos)
            .filter(Q(parent__last_analysis__isnull=False)
                    | Q(parent__closure='MATE_PV'))
            .order_by('parent_id', 'move_uci')
            .values_list('parent_id', 'move_uci', 'parent__last_analysis',
                         'parent__closure', 'parent__won_line', 'parent__fen')
            [:PROVENANCE_MAX_PARENTS])
    searched = chained = None
    for parent_key, uci, analysis, closure, won_line, fen in rows:
        wanted = [uci, *line]
        stored = analysis if isinstance(analysis, list) else []
        if searched is None and any(
                isinstance(entry, dict) and not entry.get('prior_pass')
                and entry.get('pv') == wanted for entry in stored):
            searched = (parent_key, uci, fen)
        if (chained is None and closure == 'MATE_PV'
                and (won_line or '').split() == wanted):
            chained = (parent_key, uci, fen)
    parent_key, uci, fen = searched or chained or (None, None, None)
    if parent_key is None:
        return None
    # The parent the visitor came from keeps the visitor's route, one ply
    # shorter; any other parent is linked bare.
    on_route = bool(active_ucis and route_keys is not None
                    and len(route_keys) >= 2
                    and route_keys[-2] == parent_key
                    and active_ucis[-1] == uci)
    return {
        'text': ('proven by the search of' if searched
                 else 'proven as part of the winning line of'),
        'link_text': f'the position before {move_names.san(fen, uci)}',
        'url': _explore_url(parent_key,
                            active_ucis[:-1] if on_route else None),
    }


def _minimax_provenance(pos, moves):
    """What proves a MINIMAX closure: the replies, named from the table.

    A closure by minimax can land at any moment, for instance when a
    visitor steps into a child that was already proven and the parent is
    re-derived on the spot (§ goto).  On the page it looked like any other
    verdict, which read as a closure out of nowhere.  The line says what
    carries it: the winning replies, the drawing ones, or all of them when
    every reply loses.

    It is read from the rows the table already loaded, so it costs nothing.
    """
    stm_white = pos.fen.split()[1] == 'w'
    win = 'WHITE_WIN' if stm_white else 'BLACK_WIN'
    loss = 'BLACK_WIN' if stm_white else 'WHITE_WIN'
    lead = 'proven by minimax from its replies'
    # Named in SAN when the explorer has named the rows (§ explore).
    named = {move['uci']: move.get('san') or move['uci'] for move in moves}
    if pos.status == win:
        winners = [move['uci'] for move in moves if move['status'] == win]
        if pos.best_move in winners:
            # The witness the closure exports goes first.
            winners.remove(pos.best_move)
            winners.insert(0, pos.best_move)
        if winners:
            verb = 'wins' if len(winners) == 1 else 'win'
            return {'text': f'{lead}: '
                            f'{_join_moves([named[uci] for uci in winners])} '
                            f'{verb}'}
    elif pos.status == 'DRAW':
        draws = [named[move['uci']] for move in moves
                 if move['status'] == 'DRAW']
        if draws:
            verb = 'draws' if len(draws) == 1 else 'draw'
            return {'text': f'{lead}: {_join_moves(draws)} {verb}, '
                            'none wins'}
    elif moves and all(move['status'] == loss for move in moves):
        if len(moves) == 1:
            return {'text': f"{lead}: its only reply, "
                            f"{named[moves[0]['uci']]}, loses"}
        return {'text': f'{lead}: all {len(moves)} lose'}
    return {'text': lead}


def _provenance(pos, moves, active_ucis=None, route_keys=None):
    """The short line under a verdict saying where the proof came from.

    ``None`` for an open position and for the closures that already say it
    themselves (a terminal position, a tablebase, a certificate).
    """
    if pos.status == 'UNKNOWN':
        return None
    if pos.closure == 'MATE_PV':
        return _mate_pv_provenance(pos, active_ucis, route_keys)
    if pos.closure == 'MINIMAX':
        return _minimax_provenance(pos, moves)
    return None


def _reference_on_the_line(reference_san, line, from_root):
    """Whether the opening's reference line is already the line printed above.

    The name line under the moves repeats the reference only where it says
    something the page does not: a position reached by another order, or one
    whose printed line does not start at the root.
    """
    def plies(text):
        tokens = (re.sub(r'^\d+\.+', '', token).rstrip('+#')
                  for token in text.split())
        return [token for token in tokens if token]
    wanted = plies(reference_san or '')
    shown = [step['san'].rstrip('+#') for step in line or ()]
    return bool(from_root and wanted and shown[:len(wanted)] == wanted)


def _opening_name_url(opening, pos_key, active_ucis, route_keys):
    """Where the opening's name links: the position that bears the name.

    None on that position itself.  Reached along the page's route, the link
    keeps that route up to the named ply, so the move line above it reads as
    it did; otherwise it takes the name's declared line, else the opening's
    reference line (§ opening_routes; the declared lines are one cached
    read, made only when the link leaves the route).
    """
    named_key = (opening or {}).get('position_key')
    if not named_key or named_key == pos_key:
        return None
    ply = opening.get('matched_ply')
    if (active_ucis is not None and route_keys is not None
            and isinstance(ply, int) and 0 <= ply < len(route_keys)
            and route_keys[ply] == named_key):
        return _explore_url(named_key, active_ucis[:ply])
    route = opening_routes.route_for(
        named_key, opening.get('reference_line_uci') or ())
    return _explore_url(named_key, list(route) if route else None)


def _playline(pos, moves, arrow_move):
    """What the explorer's "Play best line" / "Play random line" read here.

    Display only, like the rest of the page.  The player walks the page's own
    links one position at a time (explore.html), and on each page it needs:

      * ``open``: False on a closed or terminal position, where it stops;
      * ``best``: the arrow's move (§ _arrow_move), the move the best line
        plays, which is the top row of the table bar its tie rules;
      * ``rows``: the stored moves a click can follow, in table order, with
        the link the row itself carries and its value from the side to move.
        A row blocked by repetition has no link and is left out, as are the
        legal moves not in the tree (the player only walks stored moves).
    """
    return {
        'key': pos.key,
        'open': pos.status == 'UNKNOWN' and pos.closure != 'TERMINAL',
        'best': arrow_move,
        'rows': [{'uci': m['uci'], 'key': m['key'], 'url': m['url'],
                  'score': m['score']}
                 for m in moves if not m.get('blocked') and m.get('url')],
    }


def explore(request, key):
    try:
        pos = Position.objects.get(key=key)
    except Position.DoesNotExist:
        # Un PGN legal hacia territorio sin materializar no es un enlace
        # roto: se aterriza en el prefijo mas profundo que el arbol conoce,
        # con la historia truncada ahi, y desde alli cada /goto/ construye
        # (§ _deepest_materialized_landing).
        landing = _deepest_materialized_landing(request.GET.get('play'))
        if landing is not None:
            at_key, at_ucis = landing
            response = redirect(_explore_url(at_key, at_ucis))
            response['Cache-Control'] = 'no-store'
            return response
        return render(request, 'atomicdb/missing.html', status=404)
    viewer = (request.user.username if request.user.is_authenticated else '')
    if viewer:
        # Leida = VISITADA: lo que apaga un aviso es llegar a su posicion —
        # desde el propio aviso o por su pie — no abrir el panel.
        notifications.mark_position_seen(viewer, pos.key)
    # tambien en posiciones resueltas: se puede explorar la winning line
    legal_ucis = ([] if pos.closure == 'TERMINAL'
                  else logic.legal_moves(pos.fen))
    # An unexpanded node is linked here to the children that already exist,
    # before its table is read, so the page shows them without a request
    # (§ _relink_on_view).  Only the node being shown: a ``?play=`` route
    # materialises nothing, and this node already exists.
    pos = _relink_on_view(pos, legal_ucis)
    # The parent's FEN rides on the same query, so the page names each move in
    # SAN without a read per parent (§ san).  Only shown with two or more.
    parents = [{'key': parent_key, 'uci': uci, 'fen': parent_fen}
               for parent_key, uci, parent_fen in Edge.objects.filter(
                   child=pos).values_list('parent_id', 'move_uci',
                                          'parent__fen')[:8]]
    if len(parents) > 1:
        for parent in parents:
            parent['san'] = move_names.san(parent['fen'], parent['uci'])
    raw_play = request.GET.get('play')
    try:
        explicit_route = _validated_play_route(raw_play, pos.key)
    except PlayRouteLoop as exc:
        # La ruta trae una reentrada: se aterriza en el primer cruce con la
        # historia truncada ahi (§ PlayRouteLoop).  Un enlace viejo con un
        # bucle dentro deja de poder reproducirlo.
        response = redirect(_explore_url(exc.end_key, exc.ucis))
        response['Cache-Control'] = 'no-store'
        return response
    except PlayRouteConflict as exc:
        # La posicion EXISTE pero la ruta pincha en un prefijo sin
        # materializar: mismo trato que arriba — aterrizar donde el arbol
        # llega, no una pagina de error sobre un PGN perfectamente legal.
        # El conflicto "la ruta no llega a esta posicion" con todo
        # materializado se queda con su error explicito: ahi el enlace SI
        # esta roto, y decirlo es mejor que enmascararlo.
        landing = _deepest_materialized_landing(raw_play)
        if landing is not None and len(landing[1]) < len(
                (raw_play or '').split(',')):
            at_key, at_ucis = landing
            response = redirect(_explore_url(at_key, at_ucis))
            response['Cache-Control'] = 'no-store'
            return response
        return _play_route_error_response(exc)
    except PlayRouteError as exc:
        return _play_route_error_response(exc)
    if explicit_route is None:
        top, line, active_ucis = _canonical_route(pos)
    else:
        top, line, active_ucis = explicit_route
    current_opening_match, route_ply, active_ucis = _navigation_opening(
        active_ucis,
        request.GET.get(OPENING_ANCHOR_PARAM),
        pos.key,
        explicit_play=explicit_route is not None,
        route_keys=_route_prefix_keys(top, line, active_ucis),
    )
    current_anchor = (
        None if active_ucis is not None
        else _signed_opening_anchor(
            pos.key, current_opening_match, route_ply)
    )
    current_opening = _opening_for_template(current_opening_match)
    # El mapa de nombres comunitarios, UNA vez: esta pagina pregunta por la
    # posicion y por cada una de sus jugadas, y con el almacen compartido cada
    # pregunta suelta es un viaje a Redis (§ community_names.approved_map).
    community_map = community_names.approved_map()
    # The keys of the active route, one per ply, or None without one.  The
    # name below, the values of the table and the repetition guard further
    # down read the same line.
    route_keys = _route_prefix_keys(top, line, active_ucis)
    # The table, valued on that line (§ _child_moves): a move that repeats
    # it is worth 0 and a move whose line comes back is worth its value on
    # the line.  The depth column of the table, one aggregate for every row
    # (§ _with_search_depth), and the marks of work in flight on each row,
    # two more statements for the whole table (§ _with_pending_marks).
    moves = _with_pending_marks(_with_search_depth(
        _child_moves(pos, route_keys)))
    known = {m['uci'] for m in moves}
    # Un nombre comunitario aprobado solo puede aparecer donde el catalogo
    # auditado calla sobre ESTA posicion, y gana a un nombre heredado de un
    # ancestro. La navegacion (anclas firmadas) sigue anclada al catalogo.
    # A position with no name of its own inherits the deepest named position
    # of its route, and a community name counts there as one more name
    # (§ _route_community_opening).
    community = community_names.opening_for(pos.key, pos.fen,
                                            names=community_map)
    if community is None:
        community = _route_community_opening(
            top, line, active_ucis, route_keys, current_opening_match,
            community_map)
    if community is not None:
        current_opening = _opening_for_template(community)

    # REPETICIONES DESACTIVADAS (propietario, 6-ago; invariante 6): una
    # jugada cuyo hijo ya esta EN LA LINEA ACTUAL no se puede navegar.  La
    # linea actual son las claves de la ruta activa — explicita o el linaje
    # canonico replayable, que es exactamente lo que la miga de pan enseña y
    # lo que ``goto`` extiende.  Sin ruta activa no hay linea, y sin linea no
    # hay repeticion que bloquear: cada pagina suelta empieza de cero.
    blocked_keys = None if route_keys is None else set(route_keys)

    for move in moves:
        if blocked_keys is not None and move['key'] in blocked_keys:
            # La fila se queda — status, eval, pn/dn siguen contando — pero
            # sin enlace ninguno: ni navegar ni saltar al origen.  El chip
            # de la plantilla dice por que.
            move['blocked'] = True
            move['url'] = None
            move['backed_url'] = None
            move['borrowed_url'] = None
            move['enters_opening'] = None
            continue
        move['blocked'] = False
        child_route, child_anchor = _child_navigation_state(
            active_ucis, current_opening_match, route_ply,
            move['key'], move['uci'],
        )
        move['url'] = _explore_url(
            move['key'], child_route, child_anchor)
        # Salto al origen del respaldo de ESTA fila: misma ruta que su enlace
        # de navegacion, ya construida arriba.  Solo se pinta cuando la fila
        # lleva chip; aqui es una cadena, no una consulta — el paseo por la
        # espina se paga al pinchar, nunca al pintar la tabla.
        move['backed_url'] = _backed_source_url(move['key'], child_route)
        # And to the writer of a borrowed number: this position, the move and
        # the route that reached it, again a string and not a query.
        move['borrowed_url'] = _borrowed_source_url(pos.key, move['uci'],
                                                    active_ucis)
        move['enters_opening'] = _exact_child_opening(
            move['key'], current_opening, names=community_map)
    # FUERA DEL ARBOL: jugadas legales que no tienen ni arista.  No son "sin
    # explorar" — sin explorar esta una respuesta que EXISTE y a la que nadie
    # ha mirado, y esa se etiqueta en su propia fila (§ ingest.is_unexplored)
    # — sino jugadas que todavia no son un nodo.  Pincharlas las crea.
    offtree_ucis = [uci for uci in legal_ucis if uci not in known]
    offtree_keys = _child_keys(pos, offtree_ucis)
    offtree = []
    for uci in offtree_ucis:
        if blocked_keys is not None and offtree_keys[uci] in blocked_keys:
            # Pinchar una jugada asi CREARIA la arista del bucle: bloqueada
            # igual que sus hermanas materializadas.
            offtree.append(
                {'uci': uci, 'blocked': True, 'url': None,
                 'enters_opening': None})
            continue
        offtree.append({
            'uci': uci,
            'blocked': False,
            'url': _goto_url(
                pos.key, uci, active_ucis, current_anchor),
            'enters_opening': _exact_child_opening(
                offtree_keys[uci], current_opening, names=community_map),
        })
    # Every move the page names, in SAN, read off this position with the
    # legal moves already at hand: no query and no move generation (§ san).
    # The rows keep their UCI for the links and the boxes.
    sans = move_names.sans(
        pos.fen, [m['uci'] for m in moves] + offtree_ucis + [pos.best_move],
        legal=legal_ucis or None)
    for move in moves + offtree:
        move['san'] = sans.get(move['uci'], move['uci'])
    # JUMP TO THE END OF THE PROVEN LINE.  Offered when the first ply of that
    # line can really be travelled, which is one of two things: the ply is
    # already an edge of the table below, or the closure can build its chain
    # on the click (``ingest.won_line_materialisable``, the very rule the
    # builder applies, asked and not copied).  Being in the tree stopped being
    # the only condition on 15-ago: an old closure whose chain was never
    # materialised has a line to walk all the same, and the plies it names are
    # what the closure already asserts.
    #
    # What the ban on a BLOCKED first move protects is the other side, and it
    # stays: a move this page refuses to make from every other control cannot
    # be made from this one either.
    #
    # Not one statement is spent here.  The walk is paid on the click, and how
    # far it goes is said by the line printed beside the chip.
    proven_first = _proven_next_move(pos)
    proven_first_key, proven_first_walkable = None, False
    if proven_first:
        in_tree = [move['key'] for move in moves
                   if move['uci'] == proven_first]
        proven_first_key = (in_tree[0] if in_tree
                            else offtree_keys.get(proven_first))
        proven_first_walkable = bool(
            in_tree or ingest.won_line_materialisable(pos))
    proven_end_url = (
        _proven_line_end_url(pos.key, active_ucis)
        if proven_first_walkable and proven_first_key is not None
        and not (blocked_keys is not None and proven_first_key in blocked_keys)
        else None)
    numbered = _numbered_line(
        top,
        line,
        active_ucis,
        current_opening_match if current_anchor else None,
        route_ply,
    )
    board_play = (
        ','.join(active_ucis)
        if active_ucis is not None
        else (
            OPENING_ANCHOR_PLAY_PREFIX + current_anchor
            if current_anchor else ''
        )
    )
    # El tablero obedece el mismo bloqueo que la tabla: una jugada que
    # reentra en la linea no es clicable ni desde las casillas.  ``moves``
    # trae la clave de todo hijo materializado y ``offtree_keys`` la del
    # resto, asi que esto no cuesta ni una consulta.
    if blocked_keys is None:
        playable_ucis = legal_ucis
    else:
        child_key_by_uci = {m['uci']: m['key'] for m in moves}
        child_key_by_uci.update(offtree_keys)
        playable_ucis = [
            uci for uci in legal_ucis
            if child_key_by_uci.get(uci) not in blocked_keys]
    legal_move_links = [
        {
            'uci': uci,
            'san': sans.get(uci, uci),
            'url': _goto_url(
                pos.key, uci, active_ucis, current_anchor),
        }
        for uci in playable_ucis
    ]
    stm_white = pos.fen.split()[1] == 'w'
    win = 'WHITE_WIN' if stm_white else 'BLACK_WIN'
    # Cabecera: el valor RESPALDADO (lo que el subarbol ya sabe) con caida
    # limpia a la eval puntual. Un solo flip a la perspectiva del que mueve.
    # UNA sola fuente en todo el render: exactamente la misma llamada que usa
    # la fila de este nodo en la pagina de su padre.  Dos aggregaciones — una
    # almacenada y otra recalculada al pintar — es como la cabecera de una
    # pagina acaba discrepando de la fila que la enlaza.
    known = None if pos.status != 'UNKNOWN' else ingest.best_known_eval(pos)
    eval_stm = None if known is None else (known if stm_white else -known)
    point_stm = None if pos.eval_cp is None else (
        pos.eval_cp if stm_white else -pos.eval_cp)
    eval_backed = (known is not None and known != pos.eval_cp
                   and pos.status == 'UNKNOWN')
    # Y si NADIE ha buscado aqui, la cabecera lo dice — con respaldo o sin el.
    # Sin respaldo no habia chip ninguno, asi que una posicion en mitad de una
    # linea caminada ensenaba su eval sembrada tan segura como una de 512M
    # (§ _walked_value).  Mismo predicado que ordena la tabla de abajo.
    eval_walked = eval_stm is not None and _walked_value(pos)
    arrow_move = (None if pos.closure == 'TERMINAL'
                  else _arrow_move(moves, pos))
    # The win / draw / loss bar of each row, from the side to move, read off
    # what the row already shows (§ wdl): display only.
    loss = 'BLACK_WIN' if stm_white else 'WHITE_WIN'
    for move in moves:
        move['wdl'] = wdl_bars.row_wdl(move, win, loss)
    # El boton de verificar y su selector se deciden JUNTOS y en este orden:
    # sin plies que ofrecer no hay boton, y sin boton no hay por que preguntar
    # al arbol que candidatos tiene (§ _pv_verify_lines cuesta una consulta
    # cuando las lineas vigentes no llenan el tope).
    pv_plies = _pv_verify_plies(pos)
    # The boxes of the move list and the button that requests every ticked
    # move (§ api_request_moves): for a signed-in visitor, on a position the
    # page offers to request at all.
    multi_request = bool(viewer) and pos.status == 'UNKNOWN'
    # Who may choose a rung, asked ONCE for the two controls that offer one
    # under that rule: the slider of the Request button and the depth choice
    # of the bar under the table (§ depth.may_choose).  Only an open position
    # offers either, so a solved one asks nothing, as before.
    chooser = pos.status == 'UNKNOWN' and depth.may_choose(request.user)
    return render(request, 'atomicdb/explore.html', {
        **_suggestions_badge(request),
        # Selector de profundidad del boton de peticion: vacio — y por tanto
        # invisible, sin hueco ni pista — para quien no puede elegir peldano
        # (§ depth.context).  Esta pagina no lleva cache (§ urls), asi que un
        # render con selector no se le sirve a nadie mas.
        **depth.context(request, pos, chooser=chooser),
        # And the depth choice of the bar, which reads no slider: every rung
        # of the ladder, whatever this position's own depth
        # (§ depth.bar_context).  Empty without the bar or the right.
        **(depth.bar_context(chooser) if multi_request else {}),
        # En que va la peticion viva de ESTA posicion: esperando en la cola, o
        # buscandose ahora y cuanto falta.  Y, junto a esa linea, lo que TU
        # puedes hacer con tu peticion de aqui: adelantarla
        # (§ live_request.bump_control) o retirarla
        # (§ live_request.withdraw_control), que es donde de verdad hacen
        # falta las dos.  Vacio cuando no hay tarea viva, y entonces la
        # plantilla no pinta ni el hueco.
        **live_request.context(
            pos,
            username=viewer,
            back=_explore_url(pos.key, active_ucis, current_anchor)),
        # Y lo que ese boton acaba de hacer, si se acaba de pulsar: el click
        # vuelve AQUI, asi que el recibo y su deshacer se pintan aqui
        # (§ _queue_receipt).  Con sesion basta — el endpoint vuelve a
        # comprobar de quien es la fila antes de deshacer nada.
        **_queue_receipt(request, bool(viewer),
                         back=_explore_url(pos.key, active_ucis,
                                           current_anchor)),
        'pos': pos, 'moves': moves, 'parents': parents,
        # Las lineas del motor listas para ENSEÑAR: cortadas en su primer
        # cruce consigo mismas (§ _analysis_lines_for_display).  El JSON
        # almacenado no se toca; quien razona con la PV entera la sigue
        # leyendo del modelo.
        'analysis_lines': _analysis_lines_for_display(pos),
        # La historia del conocimiento de este nodo, arriba y en claro: que se
        # busco AQUI y de que esta hecha la tabla de abajo.  Las dos frases las
        # compone el servidor, como la linea de peticion viva, para que lo que
        # se cuenta y lo que se pinta salgan del mismo sitio.
        'node_story': _node_story(pos),
        'moves_summary': _moves_summary(moves),
        'line': numbered, 'line_from_root': top.fen == logic.start_fen(),
        # Where the "…" before a line that does not start at the start
        # position leads: the position the line starts from, whose page
        # shows the moves before it (midbored, 5-Nov-2026).
        'line_top_key': top.key,
        'active_play': active_ucis, 'board_play': board_play,
        'opening': current_opening,
        'opening_url': _opening_name_url(current_opening, pos.key,
                                         active_ucis, route_keys),
        'opening_reference_shown': bool(
            current_opening and current_opening.get('reference_line_san')
            and not _reference_on_the_line(
                current_opening['reference_line_san'], numbered,
                top.fen == logic.start_fen())),
        # El tablero recibe SOLO lo navegable: las jugadas bloqueadas por
        # repeticion no existen para el click (§ blocked_keys, arriba).
        'board_key': pos.key, 'legal_ucis': playable_ucis,
        'legal_move_links': legal_move_links,
        'board_fen': pos.fen, 'board_turn': 'white' if stm_white else 'black',
        'board': _ctx_board(pos.fen),
        'unexplored_count': (len(ingest.unexplored_children(pos))
                             if pos.status == 'UNKNOWN' else 0),
        # Cuantos plies de la PV VIGENTE se pueden verificar de un click, ya
        # acotados por el tope del helper.  Cero apaga el boton, y por eso se
        # cuenta aqui y no en la plantilla: con menos de cuatro plies no hay
        # linea que contrastar — es la jugada y su respuesta, que es
        # exactamente lo que el boton de al lado ya compra.
        'pv_verify_plies': pv_plies,
        # Y CUALES, para que el click pueda nombrar una: sin esta lista el
        # boton solo sabe caer por la suya y la linea 3 es inalcanzable
        # (§ _pv_verify_lines).  Con un solo candidato no hay nada que elegir
        # y la plantilla no pinta el control.
        'pv_verify_lines': _pv_verify_lines(pos) if pv_plies else [],
        # La flecha apunta al TOP de la misma lista que pinta la tabla (mejor
        # conocimiento, backed incluido), no al best_move de la ultima
        # busqueda propia: cuando un respaldo adelanta, tabla y flecha deben
        # moverse JUNTAS o el tablero contradice a su propia columna (bug
        # reportado 29-jul; misma leccion de la fuente unica de verdad).
        # A row blocked by repetition is worth 0 and may be the arrow when
        # that draw is the best move (owner, 26-Nov-2026; § _arrow_move).
        # The top row yields to the move the header's number comes from
        # (§ _arrow_move).
        'best_move': arrow_move,
        # What "Play best line" / "Play random line" read on this page to pick
        # the next step (§ _playline): the rows a click can follow.
        'playline': _playline(pos, moves, arrow_move),
        # The rows follow the line the visitor came by and the header does
        # not (§ _line_note): said once, under the table's own heading.
        'line_note': _line_note(moves, arrow_move, eval_stm, route_keys),
        'stm': 'White' if stm_white else 'Black',
        # ``w`` or ``b``: the side every number on this page is measured
        # from, for the cog's "White, in pawns" view (§ base.html).
        'stm_char': 'w' if stm_white else 'b',
        'eval_stm': eval_stm,
        'eval_stm_str': None if eval_stm is None else f'{eval_stm:+d}cp',
        'eval_backed': eval_backed,
        'eval_backed_plies': pos.backed_plies,
        # Salto al origen del respaldo de la CABECERA, con la ruta que el
        # visitante trae puesta para que la espina la extienda.
        'backed_source_url': _backed_source_url(pos.key, active_ucis),
        # Y si el salto acabo dando la vuelta, se dice: el visitante pincho
        # buscando de donde sale el numero y lo que hay es una repeticion.
        'backed_repetition': bool(request.GET.get(BACKED_REPETITION_PARAM)),
        # Y si acabo antes de tiempo, tambien: la cadena se rompio y esto no
        # es el final que el control prometia.  Lo dicen los dos saltos por
        # igual (§ _jump_landing_url).
        'jump_incomplete': bool(request.GET.get(JUMP_INCOMPLETE_PARAM)),
        # El salto al final de la linea probada, o None cuando no hay linea
        # que recorrer y entonces la plantilla no pinta control ninguno.
        'proven_end_url': proven_end_url,
        # CUANTOS PLIES viaja ese salto, dichos ANTES del click.  Es la
        # longitud de la linea que se imprime justo al lado, que es la unica
        # cifra que no puede contradecir a la pagina: el control promete
        # exactamente lo que la pagina enseña.  Sin linea impresa (un cierre
        # MINIMAX solo guarda el testigo de cada nodo) no hay longitud que
        # prometer y el chip no la inventa.
        'proven_end_plies': len((pos.won_line or '').split()) or None,
        # The two lines above the jump, as a person reads them: the winning
        # line in one move generation for the whole line, the witness from
        # the names above.  Without a name the page keeps the stored UCI.
        'won_line_san': ' '.join(
            _batched_sans(pos.fen, (pos.won_line or '').split()) or ()),
        'best_move_san': sans.get(pos.best_move),
        # Where the proof of a closed position came from: the search whose
        # line it is, or the replies minimax closed it from
        # (§ _provenance).  None on an open page, at no cost there.
        'provenance': _provenance(pos, moves, active_ucis, route_keys),
        # Respaldo SIN peso de busqueda en territorio SIN busqueda propia: el
        # valor subio por una linea que un visitante camino, asi que es una
        # cota sin verificar, no un veredicto del motor.  El chip lo dice.
        'eval_backed_light': eval_backed and eval_walked,
        # Y sin respaldo que aclarar, la marca va sola: el numero es de una
        # linea que pasa por aqui, no de una busqueda de aqui.
        'eval_walked': eval_walked,
        'eval_point_str': None if point_stm is None else f'{point_stm:+d}cp',
        # Propuesta de nombre: en TODAS las posiciones desde el 28-jul.  Donde
        # no hay nombre se propone uno; donde lo hay, la misma caja propone una
        # correccion de ese nombre, que es lo que aqui se pasa a la plantilla.
        'suggest_current_name': _named_right_here(
            pos.key, names=community_map) or '',
        'suggest_play': '' if active_ucis is None else ','.join(active_ucis),
        'suggest_anchor': current_anchor or '',
        'suggest_name_max': SUGGESTION_NAME_MAX_CHARS,
        'suggest_comment_max': SUGGESTION_COMMENT_MAX_CHARS,
        'suggest_message': SUGGESTION_MESSAGES.get(
            request.GET.get('suggested', '')),
        'suggest_ok': request.GET.get('suggested') in ('ok', 'hide-ok',
                                                       'updated'),
        # The viewer's own pending suggestion here, if any: the box opens on
        # its text and sends an edit of it (§ suggest_opening_name).
        'suggest_pending': _suggest_pending_context(request, pos),
        # Proponer una campana se hace desde la posicion que se esta mirando:
        # la raiz de la campana ES esta posicion, y pedirle a alguien que
        # copie una clave de 64 hex en otra pagina es pedirle que no lo haga.
        'campaign_name_max': CAMPAIGN_PROPOSER_MAX_CHARS,
        'campaign_title_max': CAMPAIGN_TITLE_MAX_CHARS,
        # Con sesion iniciada el credito ya esta decidido, asi que la caja no
        # ofrece un campo que el endpoint va a ignorar: dice con que nombre va
        # a salir.  El calculo es el MISMO que usa el endpoint.
        'campaign_credit': _campaign_credit(request),
        'nodes_h': _human(pos.nodes_invested),
        'time_str': f'{pos.time_invested:,.1f}s',
        'offtree': offtree,
        # The boxes and the bar, decided above.  Without them the table is
        # the one it has always been.
        'multi_request': multi_request,
        'multi_request_cap': MULTI_REQUEST_CAP,
        # Spent ladder: a click here lands below, so the page shows the
        # cascade underneath from the first render, before any click, and
        # the button says what it will buy there.
        'frontier_exhausted': ingest.ladder_exhausted(pos),
        # What the button buys when nothing is chosen, named on it and sent
        # back as ``expect`` (§ _api_request_once).
        'request_due_nodes': ingest.request_ladder_state(pos)[1],
        'request_due_label': _human(ingest.request_ladder_state(pos)[1]),
        'subtree_cap': ingest.SUBTREE_TASK_CAP,
        'verdict_mate': (f'M{(pos.mate_in + 1) // 2}'
                         if pos.status != 'UNKNOWN' and pos.mate_in
                         else None),
        'verdict_css': _move_css(pos.status, eval_stm, win)})


def method(request):
    # The method page is one of the docs pages now; old links land there, and
    # a fragment such as #api survives the redirect in the browser.
    return redirect('/atomicdb/docs/method/', permanent=True)


# The docs pages, in sidebar order: (slug, title).  Each one is the template
# ``atomicdb/docs/<slug>.html``; the index is ``atomicdb/docs.html``.
DOCS_PAGES = (
    ('method', 'Method'),
    ('rows', 'Position rows'),
    ('backing', 'Backed values'),
    ('repetition', 'Repetition'),
    ('queue', 'The queue'),
    ('contributing', 'Contributing'),
    ('api', 'API'),
    ('reading', 'The position page'),
)


def _docs_context(current=''):
    """Sidebar, pager and the constants the pages quote."""
    pages = [{'slug': slug, 'title': title, 'current': slug == current}
             for slug, title in DOCS_PAGES]
    context = {
        'doc_pages': pages,
        'doc_current': current,
        'queue_cap': f'{REQUEST_QUEUE_MAX:,}',
        'subtree_cap': ingest.SUBTREE_TASK_CAP,
        'multi_request_cap': MULTI_REQUEST_CAP,
        'children_cap': CHILDREN_REQUEST_CAP,
    }
    slugs = [slug for slug, _ in DOCS_PAGES]
    if current in slugs:
        at = slugs.index(current)
        context['doc_prev'] = pages[at - 1] if at else None
        context['doc_next'] = pages[at + 1] if at + 1 < len(pages) else None
    return context


def docs_page(request, page):
    """One page of the docs.  Static like the index, and cached the same way."""
    if page not in dict(DOCS_PAGES):
        return render(request, 'atomicdb/missing.html', {
            'missing_note': 'No documentation page by that name.',
        }, status=404)
    return render(request, f'atomicdb/docs/{page}.html', _docs_context(page))


def docs(request):
    """Que significa cada numero del explorador: el indice de la documentacion,
    con una pagina por seccion (§ ``docs_page``).

    Peticion de comunidad: "wish there was more verbose documentation".  Lo
    que faltaba no era el dato sino el sitio: las reglas de respaldo estan en
    los tooltips de los chips, la repeticion en un comentario de ``ingest``, el
    reparto de la cola en la cabecera de ``lanes``, y quien no las conoce no
    sabe que existen para buscarlas.  ``method`` cuenta que CIERRA una
    posicion; esta cuenta que VALE un numero abierto, que es la mitad que se
    lee todos los dias.

    El limite que la pagina cita sale de la constante que lo aplica de verdad
    (§ ``REQUEST_QUEUE_MAX``), por lo mismo que la tabla de la cola lee los
    predicados del orden: una documentacion que copia un numero a mano es una
    documentacion que miente en cuanto alguien cambia el numero, y encima con
    cara de verdad.  El resto del texto es prosa y vive en la plantilla.

    Publica y cacheada como las demas vistas de LECTURA (§ urls): no toca la
    base y no tiene nada de nadie dentro, asi que lo unico que la cache absorbe
    aqui son las tormentas de F5 sobre un HTML que no cambia.
    """
    return render(request, 'atomicdb/docs.html', _docs_context())


def conquest_map(request):
    """Public shell for the snapshot-backed Atomic move tree.

    Rendering this page never walks or mutates the solver graph.  The
    versioned map endpoint supplies the bounded display-tree projection.
    """
    root_fen = logic.start_fen()
    return render(request, 'atomicdb/map.html', {
        'root_key': logic.key_of(root_fen),
        'root_fen': root_fen,
    })


# Un sitemap de verdad (cz_eclipsia, 3-nov: "is atomicdb SEO optimized?").
# El robots.txt apuntaba a la portada, que es HTML.  Aqui van las paginas
# fijas y una URL por posicion con nombre de apertura: lo que alguien busca
# por su nombre.  Las posiciones sin nombre las encuentra el rastreador
# siguiendo enlaces, al ritmo de su Crawl-delay.
SITEMAP_PAGES = ('', 'docs/', 'roots/', 'map/', 'contributors/',
                 'milestones/', 'queue/', 'workers/', 'campaigns/')


def sitemap(request):
    base = f'{request.scheme}://{request.get_host()}/atomicdb/'
    paths = list(SITEMAP_PAGES)
    paths += [f'docs/{slug}/' for slug, _title in DOCS_PAGES]
    keys = set(openings.load_catalog())
    try:
        keys |= set(community_names.approved_map())
        keys -= community_names.hidden_keys()
    except Exception:
        pass
    # Solo las que el arbol tiene: una URL que contesta "not in the tree" no
    # es una pagina que indexar.
    present = Position.objects.filter(key__in=keys).values_list('key',
                                                                flat=True)
    paths += [f'explore/{key}/' for key in sorted(present)]
    body = ['<?xml version="1.0" encoding="UTF-8"?>',
            '<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">']
    body += [f'<url><loc>{base}{path}</loc></url>' for path in paths]
    body.append('</urlset>')
    return HttpResponse('\n'.join(body) + '\n',
                        content_type='application/xml; charset=utf-8')
