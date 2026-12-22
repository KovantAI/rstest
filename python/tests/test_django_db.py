"""`shared-fixtures = ["django_db_setup"]`: the template's name and the
migration hash that decides when it is rebuilt. No Django needed; the build and
clone themselves are covered by the `django_db_clone` e2e gate."""

from __future__ import annotations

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
