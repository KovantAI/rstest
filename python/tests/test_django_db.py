"""`shared-fixtures = ["django_db_setup"]`: the template's name and the
migration hash that decides when it is rebuilt (no Django needed), then the
build, clone and replacement fixture against a real Django on SQLite files
(skipped without django and pytest-django). Postgres is the `django_db_clone`
e2e gate."""

from __future__ import annotations

import contextlib
import os
from pathlib import Path
from types import SimpleNamespace

import pytest
from rstest_worker._internal import django_db
from rstest_worker._internal.django_db import migrations_hash, template_name

FILES = [("app", "0001_initial", b"create"), ("app", "0002_more", b"alter")]


def test_hash_is_stable_and_ignores_file_order():
    assert migrations_hash(FILES, "6.1") == migrations_hash(FILES[::-1], "6.1")
    assert len(migrations_hash(FILES, "6.1")) == 8


def test_hash_changes_with_one_migrations_bytes_or_the_settings():
    edited = [FILES[0], ("app", "0002_more", b"alter!")]
    assert migrations_hash(edited, "6.1") != migrations_hash(FILES, "6.1")
    assert migrations_hash(FILES, "6.0") != migrations_hash(FILES, "6.1")
    # A byte moving from name to contents is still a different hash.
    assert migrations_hash([("a", "b", b"c")], "") != migrations_hash([("a", "bc", b"")], "")


def test_template_name_keeps_the_sqlite_extension():
    assert template_name("test_app", "ab12cd34", sqlite=False) == "test_app_tplab12cd34"
    assert (
        template_name("/x/test.sqlite3", "ab12cd34", sqlite=True) == "/x/test_tplab12cd34.sqlite3"
    )


# --- Build and clone against a real Django on file-backed SQLite. ----------
# Postgres runs the same code paths except the SQL in _exists/_drop/_rename/
# _drop_stale, checked below against a recording cursor; the real thing is the
# `django_db_clone` e2e gate.


@pytest.fixture
def db(tmp_path, monkeypatch):
    """`default` and `other` on SQLite files in tmp_path, TEST NAMEs suffixed
    `_gw0` the way pytest-django's xdist hook leaves them."""
    django = pytest.importorskip("django")
    pytest.importorskip("pytest_django")
    from django.conf import settings  # ty: ignore[unresolved-import]
    from django.db import connections  # ty: ignore[unresolved-import]

    if not settings.configured:
        sqlite = {"ENGINE": "django.db.backends.sqlite3", "NAME": "", "TEST": {}}
        settings.configure(
            DATABASES={"default": dict(sqlite), "other": {**sqlite, "TEST": {}}},
            INSTALLED_APPS=["django.contrib.contenttypes"],
            USE_TZ=True,
        )
        django.setup()
    for alias in ("default", "other"):
        sd = connections[alias].settings_dict
        name = str(tmp_path / f"{alias}.sqlite3")
        monkeypatch.setitem(sd, "ENGINE", "django.db.backends.sqlite3")
        monkeypatch.setitem(sd, "NAME", name)
        monkeypatch.setitem(sd["TEST"], "NAME", f"{name}_gw0")
        monkeypatch.setitem(settings.DATABASES, alias, sd)
    yield connections
    for alias in ("default", "other"):
        connections[alias].close()


@pytest.fixture
def builds(db, monkeypatch):
    """Every `create_test_db` call's TEST NAME."""
    creation = type(db["default"].creation)
    real = creation.create_test_db
    seen = []

    def spy(self, *args, **kwargs):
        seen.append(self.connection.settings_dict["TEST"]["NAME"])
        return real(self, *args, **kwargs)

    monkeypatch.setattr(creation, "create_test_db", spy)
    return seen


def test_migration_files_reads_each_migrations_source(db):
    files = {(app, name): data for app, name, data in django_db._migration_files()}
    assert b"ContentType" in files["contenttypes", "0001_initial"]


def test_build_migrates_once_then_reuses_the_template(db, builds, tmp_path):
    real_name = db["default"].settings_dict["NAME"]
    tpl = django_db._build("gw0", ["default"], force=False, verbosity=0)["default"]

    assert tpl.startswith(str(tmp_path / "default_tpl")) and tpl.endswith(".sqlite3")
    assert os.path.exists(tpl) and not os.path.exists(f"{tpl}_building")
    assert builds == [f"{tpl}_building"]
    # The alias is left pointing at the real database, not the template.
    assert db["default"].settings_dict["NAME"] == real_name
    assert db["default"].settings_dict["TEST"]["NAME"] == f"{real_name}_gw0"

    assert django_db._build("gw0", ["default"], force=False, verbosity=0)["default"] == tpl
    assert len(builds) == 1  # reused, no migrate

    assert django_db._build("gw0", ["default"], force=True, verbosity=0)["default"] == tpl
    assert len(builds) == 2  # --create-db / --nomigrations rebuild


def test_build_drops_older_templates_and_their_clones_only(db, tmp_path):
    stale = [tmp_path / "default_tpldeadbeef.sqlite3", tmp_path / "default_tpldeadbeef_gw1.sqlite3"]
    unrelated = tmp_path / "other_tpldeadbeef.sqlite3"
    for p in [*stale, unrelated]:
        p.write_bytes(b"")
    tpl = django_db._build("gw0", ["default"], force=False, verbosity=0)["default"]
    own_clone = tpl.replace(".sqlite3", "_gw1.sqlite3")
    Path(own_clone).write_bytes(b"")

    django_db._build("gw0", ["default"], force=True, verbosity=0)

    assert not any(p.exists() for p in stale)
    assert unrelated.exists() and os.path.exists(own_clone) and os.path.exists(tpl)


def test_template_hash_covers_the_alias_test_settings(db, monkeypatch):
    first = django_db._build("gw0", ["default"], force=False, verbosity=0)["default"]
    monkeypatch.setitem(db["default"].settings_dict["TEST"], "CHARSET", "UTF8")
    second = django_db._build("gw0", ["default"], force=False, verbosity=0)["default"]
    assert first != second


def test_failed_migrate_leaves_no_template_and_restores_the_names(db, monkeypatch):
    sd = db["default"].settings_dict
    before = (sd["NAME"], sd["TEST"]["NAME"])

    def boom(self, *args, **kwargs):
        raise RuntimeError("migration 0042 broke")

    monkeypatch.setattr(type(db["default"].creation), "create_test_db", boom)
    with pytest.raises(RuntimeError, match="0042"):
        django_db._build("gw0", ["default"], force=False, verbosity=0)
    assert (sd["NAME"], sd["TEST"]["NAME"]) == before
    assert not list(Path(sd["NAME"]).parent.glob("default_tpl*"))


def test_clone_points_the_alias_at_its_own_copy(db):
    from django.conf import settings  # ty: ignore[unresolved-import]

    real_name = db["default"].settings_dict["NAME"]
    templates = django_db._build("gw0", ["default"], force=False, verbosity=0)

    real = django_db._clone(templates, "gw3", verbosity=0)

    clone = db["default"].settings_dict["NAME"]
    assert real == {"default": real_name}
    assert clone == templates["default"].replace(".sqlite3", "_gw3.sqlite3")
    assert settings.DATABASES["default"]["NAME"] == clone
    with db["default"].cursor() as cursor:  # migrated schema came along
        cursor.execute("SELECT count(*) FROM django_content_type")


def test_failed_clone_restores_the_name(db, monkeypatch):
    real_name = db["default"].settings_dict["NAME"]

    def boom(self, *args, **kwargs):
        raise OSError("disk full")

    monkeypatch.setattr(type(db["default"].creation), "clone_test_db", boom)
    with pytest.raises(OSError, match="disk full"):
        django_db._clone({"default": "/nowhere_tpl1.sqlite3"}, "gw0", verbosity=0)
    assert db["default"].settings_dict["NAME"] == real_name


def test_unsupported_names_the_alias_that_cannot_be_cloned(db, monkeypatch):
    assert django_db._unsupported({"default", "other"}) is None

    other = db["other"].settings_dict
    monkeypatch.setitem(other["TEST"], "NAME", db["default"].settings_dict["TEST"]["NAME"])
    assert "shares its database" in (django_db._unsupported({"default", "other"}) or "")

    monkeypatch.setitem(other["TEST"], "NAME", ":memory:")
    assert "in-memory SQLite" in (django_db._unsupported({"other"}) or "")

    monkeypatch.setitem(other["TEST"], "MIRROR", "default")
    assert "test mirror" in (django_db._unsupported({"other"}) or "")

    monkeypatch.setitem(other, "ENGINE", "django.db.backends.mysql")
    assert django_db._unsupported({"other"}) == "alias 'other' uses django.db.backends.mysql"


class _Cursor:
    def __init__(self, rows):
        self.rows, self.sql = rows, []

    def execute(self, sql, params=()):
        self.sql.append((sql, list(params)))

    def fetchone(self):
        return self.rows[0] if self.rows else None

    def fetchall(self):
        return self.rows


def _pg(rows=()):
    cursor = _Cursor(list(rows))
    conn = SimpleNamespace(
        vendor="postgresql",
        creation=SimpleNamespace(_nodb_cursor=lambda: contextlib.nullcontext(cursor)),
        ops=SimpleNamespace(quote_name=lambda n: f'"{n}"'),
    )
    return conn, cursor


def test_postgres_exists_drop_and_rename_sql():
    conn, cursor = _pg([(1,)])
    assert django_db._exists(conn, "t_tpl1")
    assert cursor.sql == [("SELECT 1 FROM pg_database WHERE datname = %s", ["t_tpl1"])]
    assert not django_db._exists(_pg()[0], "t_tpl1")

    conn, cursor = _pg()
    django_db._drop(conn, "t_tpl1")
    django_db._rename(conn, "t_tpl1_building", "t_tpl1")
    assert [s for s, _ in cursor.sql] == [
        'DROP DATABASE IF EXISTS "t_tpl1"',
        'ALTER DATABASE "t_tpl1_building" RENAME TO "t_tpl1"',
    ]


def test_postgres_drop_stale_keeps_the_current_template_and_its_clones():
    rows = [("t_tplold",), ("t_tplold_gw0",), ("t_tplnew",), ("t_tplnew_gw0",)]
    conn, cursor = _pg(rows)
    django_db._drop_stale(conn, "t", "t_tplnew")
    assert cursor.sql[0][1] == ["t_tpl"]
    assert [s for s, _ in cursor.sql[1:]] == [
        'DROP DATABASE IF EXISTS "t_tplold"',
        'DROP DATABASE IF EXISTS "t_tplold_gw0"',
    ]


# --- clone_fixture: the replacement django_db_setup, end to end. ------------


def _kwargs(warnings, use_migrations=True):
    return {
        "request": SimpleNamespace(
            session=SimpleNamespace(items=[]),
            config=SimpleNamespace(option=SimpleNamespace(verbose=0)),
            node=SimpleNamespace(warn=warnings.append),
        ),
        "django_db_blocker": SimpleNamespace(unblock=contextlib.nullcontext),
        "django_db_use_migrations": use_migrations,
        "django_db_createdb": False,
    }


@pytest.fixture
def aliases(db, monkeypatch):
    """What `_get_databases_for_setup` reports: (aliases, serialized)."""
    from pytest_django import fixtures  # ty: ignore[unresolved-import]

    found = [{"default"}, {"default"}]
    monkeypatch.setattr(fixtures, "_get_databases_for_setup", lambda items: tuple(found))
    return found


def _original():
    calls = []

    def original(**kwargs):
        calls.append("setup")
        yield
        calls.append("teardown")

    return original, calls


def test_setup_clones_serializes_and_drops_the_clone_on_teardown(db, aliases, tmp_path):
    original, calls = _original()
    setup = django_db.clone_fixture(original, tmp_path / "shared", "gw0", os.getpid())
    assert setup._rstest_shared
    warnings = []

    gen = setup(**_kwargs(warnings))
    next(gen)
    clone = db["default"].settings_dict["NAME"]
    assert "_tpl" in clone and clone.endswith("_gw0.sqlite3") and os.path.exists(clone)
    assert "contenttypes" in db["default"]._test_serialized_contents
    with pytest.raises(StopIteration):
        next(gen)

    assert not os.path.exists(clone)
    assert list(tmp_path.glob("default_tpl*.sqlite3"))  # the template is the cache
    assert calls == [] and warnings == []


def test_setup_without_migrations_rebuilds_from_models(db, aliases, builds, tmp_path, monkeypatch):
    from django.conf import settings  # ty: ignore[unresolved-import]
    from django.core.management.commands import migrate  # ty: ignore[unresolved-import]

    # _disable_migrations patches both globally; put them back after.
    monkeypatch.setattr(settings, "MIGRATION_MODULES", {}, raising=False)
    monkeypatch.setattr(migrate, "Command", migrate.Command)
    setup = django_db.clone_fixture(_original()[0], tmp_path / "shared", "gw0", os.getpid())
    for _ in setup(**_kwargs([], use_migrations=False)):
        pass
    setup = django_db.clone_fixture(_original()[0], tmp_path / "shared2", "gw0", os.getpid())
    for _ in setup(**_kwargs([], use_migrations=False)):
        pass
    assert len(builds) == 2  # forced: the template exists but is not reused


def test_unsupported_alias_falls_back_to_pytest_djangos_setup(db, aliases, tmp_path, monkeypatch):
    monkeypatch.setitem(db["default"].settings_dict["TEST"], "NAME", ":memory:")
    original, calls = _original()
    warnings = []
    setup = django_db.clone_fixture(original, tmp_path / "shared", "gw0", os.getpid())

    for _ in setup(**_kwargs(warnings)):
        assert calls == ["setup"]

    assert calls == ["setup", "teardown"]
    assert "in-memory SQLite" in str(warnings[0])
    assert not (tmp_path / "shared").exists()


def test_worker_needing_an_alias_the_builder_did_not_fails(db, aliases, tmp_path):
    home = tmp_path / "shared"
    owner = django_db.clone_fixture(_original()[0], home, "gw0", os.getpid())(**_kwargs([]))
    next(owner)  # gw0 built `default` and still holds the shared value

    aliases[0] = {"default", "other"}
    late = django_db.clone_fixture(_original()[0], home, "gw1", os.getpid())(**_kwargs([]))
    with pytest.raises(pytest.fail.Exception, match=r"no template for \['other'\]"):
        next(late)
    late.close()
    owner.close()
