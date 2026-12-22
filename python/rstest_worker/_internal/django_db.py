"""`shared-fixtures = ["django_db_setup"]`: migrate once, clone per worker.

pytest-django's `django_db_setup` runs `migrate` in every worker, each into its
own `test_<name>_gwN`. Listed in `shared-fixtures`, it is replaced: one worker
builds a migrated template per database alias (through the shared-fixture
lock), and every worker clones it with Django's own `clone_test_db` (Postgres
`CREATE DATABASE ... TEMPLATE`, a file copy for SQLite) and points its
connection at the clone.

The template is named `<test name>_tpl<hash>`, the hash covering the migration
files, the Django version and the alias's settings. It is kept after the run:
the next run whose hash matches skips `migrate` altogether. It is built under
`<name>_building` and renamed when done, so a crash mid-migrate never leaves a
template to reuse. `--create-db` and `--nomigrations` rebuild it every run
(the schema then comes from models, which the hash does not cover).

Postgres and file-backed SQLite only. Any other engine, an in-memory SQLite,
a `TEST: {"MIRROR": ...}` alias or two aliases on one database: pytest-django's
own setup runs, with a one-line note.
"""

from __future__ import annotations

import contextlib
import glob
import hashlib
import os
import sys
from pathlib import Path
from typing import Any

import pytest

_ENGINES = ("django.db.backends.postgresql", "django.db.backends.sqlite3")


def migrations_hash(files: list[tuple[str, str, bytes]], extra: str) -> str:
    """8 hex chars over `(app, migration name, file bytes)` in sorted order,
    plus `extra` (Django version, the alias's settings)."""
    h = hashlib.sha256(extra.encode())
    for app, name, data in sorted(files):
        h.update(f"\0{app}\0{name}\0".encode())
        h.update(data)
    return h.hexdigest()[:8]


def template_name(test_name: str, digest: str, sqlite: bool) -> str:
    """`<test name>_tpl<digest>`; for SQLite, before the file extension."""
    root, ext = os.path.splitext(test_name) if sqlite else (test_name, "")
    return f"{root}_tpl{digest}{ext}"


def _migration_files() -> list[tuple[str, str, bytes]]:
    from django.db.migrations.loader import MigrationLoader  # ty: ignore[unresolved-import]

    files = []
    for (app, name), migration in MigrationLoader(
        None, ignore_no_migrations=True
    ).disk_migrations.items():
        path = getattr(sys.modules.get(type(migration).__module__), "__file__", None)
        files.append((app, name, Path(path).read_bytes() if path else b""))
    return files


def _unsupported(aliases: set[str]) -> str | None:
    """Why these aliases can't be cloned, or None."""
    from django.db import connections  # ty: ignore[unresolved-import]

    names = set()
    for alias in sorted(aliases):
        sd = connections[alias].settings_dict
        if not sd["ENGINE"].startswith(_ENGINES):
            return f"alias {alias!r} uses {sd['ENGINE']}"
        if sd["TEST"].get("MIRROR"):
            return f"alias {alias!r} is a test mirror"
        creation = connections[alias].creation
        test_name = creation._get_test_db_name()
        if connections[alias].vendor == "sqlite" and creation.is_in_memory_db(test_name):
            return f"alias {alias!r} is an in-memory SQLite database"
        name = (sd["ENGINE"], sd.get("HOST"), sd.get("PORT"), test_name)
        if name in names:
            return f"alias {alias!r} shares its database with another alias"
        names.add(name)
    return None


def _exists(conn: Any, name: str) -> bool:
    if conn.vendor == "sqlite":
        return os.path.exists(name)
    with conn.creation._nodb_cursor() as cursor:
        cursor.execute("SELECT 1 FROM pg_database WHERE datname = %s", [name])
        return cursor.fetchone() is not None


def _drop(conn: Any, name: str) -> None:
    if conn.vendor == "sqlite":
        with contextlib.suppress(FileNotFoundError):
            os.remove(name)
        return
    with conn.creation._nodb_cursor() as cursor:
        cursor.execute(f"DROP DATABASE IF EXISTS {conn.ops.quote_name(name)}")


def _rename(conn: Any, old: str, new: str) -> None:
    if conn.vendor == "sqlite":
        os.replace(old, new)
        return
    q = conn.ops.quote_name
    with conn.creation._nodb_cursor() as cursor:
        cursor.execute(f"ALTER DATABASE {q(old)} RENAME TO {q(new)}")


def _drop_stale(conn: Any, base: str, keep: str) -> None:
    """Older templates of this database and their clones (best effort: one
    still in use by another run stays)."""
    if conn.vendor == "sqlite":
        root, ext = os.path.splitext(base)
        keep_root = os.path.splitext(keep)[0]
        pattern = f"{glob.escape(os.path.basename(root))}_tpl*{ext}"
        stale = [
            str(p) for p in Path(root).parent.glob(pattern) if not str(p).startswith(keep_root)
        ]
    else:
        with conn.creation._nodb_cursor() as cursor:
            cursor.execute(
                "SELECT datname FROM pg_database WHERE starts_with(datname, %s)", [f"{base}_tpl"]
            )
            stale = [r[0] for r in cursor.fetchall() if not r[0].startswith(keep)]
    for name in stale:
        with contextlib.suppress(Exception):
            _drop(conn, name)


def _build(worker: str, aliases: list[str], force: bool, verbosity: int) -> dict[str, str]:
    """Each alias's migrated template (built here unless it exists), by alias.
    Runs once per run, in whichever worker gets the shared lock first."""
    import django  # ty: ignore[unresolved-import]
    from django.conf import settings  # ty: ignore[unresolved-import]
    from django.db import connections  # ty: ignore[unresolved-import]

    files = _migration_files()
    templates = {}
    for alias in aliases:
        conn = connections[alias]
        sd = conn.settings_dict
        sqlite = conn.vendor == "sqlite"
        # pytest-django appended `_<worker>` to TEST NAME; the template is per run.
        base = conn.creation._get_test_db_name().removesuffix(f"_{worker}")
        test = {k: v for k, v in sd["TEST"].items() if k != "NAME"}
        extra = repr((django.__version__, sd["ENGINE"], sorted(test.items())))
        tpl = template_name(base, migrations_hash(files, extra), sqlite)
        templates[alias] = tpl
        if not force and _exists(conn, tpl):
            continue
        building = f"{tpl}_building"
        real_name, real_test = sd["NAME"], sd["TEST"].get("NAME")
        sd["TEST"]["NAME"] = building
        try:
            conn.creation.create_test_db(verbosity=verbosity, autoclobber=True)
        finally:
            conn.close()
            sd["NAME"] = settings.DATABASES[alias]["NAME"] = real_name
            sd["TEST"]["NAME"] = real_test
        _drop(conn, tpl)
        _rename(conn, building, tpl)
        _drop_stale(conn, base, tpl)
    return templates


def _clone(templates: dict[str, str], worker: str, verbosity: int) -> dict[str, str]:
    """Point each alias at its own clone of its template; the real NAMEs, by
    alias, for teardown."""
    from django.conf import settings  # ty: ignore[unresolved-import]
    from django.db import connections  # ty: ignore[unresolved-import]

    real = {}
    for alias, tpl in templates.items():
        conn = connections[alias]
        conn.close()
        real[alias] = conn.settings_dict["NAME"]
        conn.settings_dict["NAME"] = tpl
        try:
            conn.creation.clone_test_db(suffix=worker, verbosity=verbosity)
        except BaseException:
            conn.settings_dict["NAME"] = real.pop(alias)
            raise
        conn.settings_dict.update(conn.creation.get_test_db_clone_settings(worker))
        settings.DATABASES[alias]["NAME"] = conn.settings_dict["NAME"]
    return real


def clone_fixture(original: Any, home: Path, worker: str, pid: int) -> Any:
    """pytest-django's `django_db_setup` function, replaced by build-once,
    clone-per-worker."""
    from rstest_worker._internal.shared import _mutex, shared_fixture

    def build(**kwargs: Any) -> dict[str, str]:
        from pytest_django.fixtures import _disable_migrations  # ty: ignore[unresolved-import]

        use_migrations = kwargs["django_db_use_migrations"]
        if not use_migrations:
            _disable_migrations()
        with kwargs["django_db_blocker"].unblock():
            return _build(
                worker,
                kwargs["_rstest_aliases"],
                force=kwargs["django_db_createdb"] or not use_migrations,
                verbosity=kwargs["request"].config.option.verbose,
            )

    shared_build = shared_fixture(build, "django_db_setup", home, worker, pid)

    def django_db_setup(**kwargs: Any) -> Any:
        from django.db import connections  # ty: ignore[unresolved-import]
        from pytest_django.fixtures import _get_databases_for_setup  # ty: ignore[unresolved-import]

        request = kwargs["request"]
        aliases, serialized = _get_databases_for_setup(request.session.items)
        problem = _unsupported(aliases)
        if problem:
            request.node.warn(
                pytest.PytestWarning(
                    f"rstest: django_db_setup in shared-fixtures: {problem}; "
                    "each worker migrates its own test database instead"
                )
            )
            yield from original(**kwargs)
            return
        verbosity = request.config.option.verbose
        blocker = kwargs["django_db_blocker"]
        shared = shared_build(**kwargs, _rstest_aliases=sorted(aliases))
        templates = next(shared)
        if missing := aliases - templates.keys():
            pytest.fail(
                f"django_db_setup: no template for {sorted(missing)} (this worker collected "
                "different tests from the one that built the templates)",
                pytrace=False,
            )
        real: dict[str, str] = {}
        try:
            # ponytail: one clone at a time across workers (Postgres refuses a
            # TEMPLATE in use; a big template times many workers adds up).
            # Drop the lock once concurrent clones are shown to be safe.
            with blocker.unblock(), _mutex(home / "clone.lock"):
                real = _clone({a: templates[a] for a in aliases}, worker, verbosity)
            with blocker.unblock():
                for alias in serialized & real.keys():
                    conn = connections[alias]
                    conn._test_serialized_contents = conn.creation.serialize_db_to_string()
            yield
        finally:
            with blocker.unblock():
                for alias, name in real.items():
                    # Always dropped, even with --reuse-db: the template is the cache.
                    connections[alias].creation.destroy_test_db(name, verbosity)
            for _ in shared:  # the shared fixture's own teardown
                pass

    django_db_setup._rstest_shared = True  # ty: ignore[unresolved-attribute]
    return django_db_setup
