"""Agregados caros: UNO a la vez en todo el sitio, y con reloj.

QUE PASO (30-nov-2026).  Durante el pg_dump nocturno, con la maquina a carga
45-50, el agregado de los contadores de portada (``COUNT``/``SUM`` sobre los
227M de filas de ``atomicdb_position``) dejo de terminar en minutos.  Se
apilaron 28 copias, de 20 a 108 minutos cada una, todas esperando en
``LWLock BufferMapping``, y dejaron sin disco a la ingesta, al drenador de
propagacion (29k semillas, 95 min de retraso) y a la web.  De donde salian:

* el calentador de portada (timer de 5 min) lo lanzaba y systemd lo mataba a
  los 180 s; Postgres no se entera de que el cliente ha muerto hasta que
  intenta responder, asi que el ``SELECT`` seguia una hora mas.  Una copia
  nueva cada cinco minutos;
* la web, con las entradas ya caducadas, media en la peticion; el cerrojo de
  cache duraba 60 s y la medida una hora, asi que el cerrojo no protegia nada;
* la captura horaria va por cron, sin ``flock``: la de las 05:05 tardo dos
  horas y las de las 06:05 y 07:05 arrancaron encima con su ``GROUP BY``.

QUE GARANTIZA ESTO.  Dos cosas, las dos en el SERVIDOR, que es el unico sitio
que sigue vivo cuando el proceso que pregunto ya no lo esta:

* ``pg_try_advisory_xact_lock``: un nombre, un medidor en TODA la base —
  gunicorn, selector, calentador y captura, cualquier proceso.  Quien no
  coge el turno recibe ``Busy`` al instante y sirve lo que hubiera.  El
  cerrojo es de transaccion: muere con ella, tambien si el cliente muere;
* ``statement_timeout`` local a la transaccion: una medida que no termina en
  su plazo FALLA, en vez de seguir horas como huerfana.

En SQLite (desarrollo y parte de los tests) no hay ni lo uno ni lo otro, ni
hace falta: es un solo proceso.  Ahi esto no ejecuta nada.
"""

import zlib
from contextlib import contextmanager

from django.db import connections, transaction

from .database import current_alias


# Primer entero de la pareja de ``pg_*_advisory_xact_lock(int, int)``: el
# espacio de nombres de estos turnos ('ADB1').  El segundo sale del nombre.
# ``sweep_stale_backed`` usa la forma de UN entero (bigint), que vive en otro
# espacio de claves de Postgres: no pueden chocar.
LOCK_NAMESPACE = 0x41444231


class Busy(Exception):
    """Otro proceso ya esta midiendo esto: sirve lo que tengas."""


def lock_id(name):
    """El segundo entero del cerrojo: crc32 del nombre, como int4 con signo."""
    value = zlib.crc32(name.encode('utf-8'))
    return value - (1 << 32) if value >= (1 << 31) else value


@contextmanager
def single_flight(name, *, timeout_ms, wait=False):
    """Un medidor a la vez para ``name``, cada sentencia con ``timeout_ms``.

    ``wait=False`` (lo normal): si otro proceso tiene el turno, ``Busy`` sin
    esperar.  ``wait=True``: espera el turno, acotado por el mismo plazo — es
    para quien no tiene NADA que servir y prefiere esperar al que ya esta
    midiendo antes que lanzar el mismo barrido otra vez.

    El plazo es POR SENTENCIA (es lo que mide ``statement_timeout``).  Vale
    para todo lo que se ejecute dentro del bloque y se deshace al salir: si
    el bloque abrio la transaccion, muere con su ``COMMIT``; si ya habia una
    (la captura horaria, los tests), se repone el valor anterior.
    """
    alias = current_alias()
    connection = connections[alias]
    if connection.vendor != 'postgresql':
        yield
        return
    nested = connection.in_atomic_block
    timeout = str(int(timeout_ms))
    key = (LOCK_NAMESPACE, lock_id(name))
    with transaction.atomic(using=alias):
        with connection.cursor() as cursor:
            if wait:
                cursor.execute(
                    "SELECT current_setting('statement_timeout'), "
                    "set_config('statement_timeout', %s, true)", [timeout])
                previous = cursor.fetchone()[0]
                # Una sentencia aparte: el plazo de una sentencia se fija al
                # empezar, asi que la espera tiene que ser la SIGUIENTE.
                cursor.execute('SELECT pg_advisory_xact_lock(%s, %s)', key)
            else:
                # El valor anterior se lee en un subselect que no se puede
                # aplanar (OFFSET 0), para que sea el de ANTES del set_config.
                cursor.execute(
                    'SELECT s.previous, pg_try_advisory_xact_lock(%s, %s), '
                    "set_config('statement_timeout', %s, true) "
                    "FROM (SELECT current_setting('statement_timeout') "
                    'AS previous OFFSET 0) s', [*key, timeout])
                previous, acquired, _ = cursor.fetchone()
                if not acquired:
                    raise Busy(name)
        yield
        if nested:
            with connection.cursor() as cursor:
                cursor.execute(
                    "SELECT set_config('statement_timeout', %s, true)",
                    [previous])
