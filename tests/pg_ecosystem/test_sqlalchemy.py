# Copyright (c) 2026 OceanBase.
#
# Licensed under the Apache License, Version 2.0 (the "License");
# you may not use this file except in compliance with the License.
# You may obtain a copy of the License at
#
#     http://www.apache.org/licenses/LICENSE-2.0
#
# Unless required by applicable law or agreed to in writing, software
# distributed under the License is distributed on an "AS IS" BASIS,
# WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
# See the License for the specific language governing permissions and
# limitations under the License.

"""Real SQLAlchemy 2.x DDL, Catalog Inspector reflection, ORM session, and pool tests."""

import datetime
import decimal
import os
import re
import uuid

import pytest
from sqlalchemy import (
    CheckConstraint,
    Column,
    DateTime,
    Enum as SAEnum,
    ForeignKey,
    Index,
    Integer,
    MetaData,
    Numeric,
    String,
    Table,
    UniqueConstraint,
    create_engine,
    delete,
    inspect,
    select,
    text,
    update,
)
from sqlalchemy.dialects.postgresql import ARRAY, JSONB
from sqlalchemy.exc import IntegrityError
from sqlalchemy.orm import DeclarativeBase, Session, joinedload, relationship, selectinload


def _sa_url() -> str:
    dsn = os.environ.get("DATABASE_URL", "").strip()
    if not dsn:
        pytest.skip("DATABASE_URL is not set")
    return re.sub(r"^postgres(?:ql)?://", "postgresql+psycopg://", dsn)


@pytest.fixture(scope="module")
def engine():
    eng = create_engine(_sa_url(), pool_size=4, max_overflow=2, pool_pre_ping=True)
    yield eng
    eng.dispose()


@pytest.fixture()
def schema_name(engine):
    name = f"eco_sa_{uuid.uuid4().hex[:10]}"
    with engine.begin() as conn:
        conn.execute(text(f'CREATE SCHEMA "{name}"'))
    yield name
    with engine.begin() as conn:
        conn.execute(text(f'DROP SCHEMA IF EXISTS "{name}" CASCADE'))


def test_metadata_ddl_and_inspector_reflection(engine, schema_name):
    meta = MetaData(schema=schema_name)
    status_enum = SAEnum("draft", "published", name="eco_status", schema=schema_name)

    parent = Table(
        "orgs",
        meta,
        Column("id", Integer, primary_key=True, autoincrement=True),
        Column("code", String(32), nullable=False),
        Column("budget", Numeric(12, 2), nullable=False, server_default=text("0.00")),
        Column("meta", JSONB, nullable=True),
        Column("tags", ARRAY(String), nullable=True),
        Column("status", status_enum, nullable=False, server_default=text("'draft'")),
        Column("created_at", DateTime(timezone=True), nullable=False, server_default=text("now()")),
        UniqueConstraint("code", name="uq_orgs_code"),
        CheckConstraint("budget >= 0", name="ck_orgs_budget"),
    )
    child = Table(
        "members",
        meta,
        Column("id", Integer, primary_key=True, autoincrement=True),
        Column("org_id", Integer, ForeignKey(f"{schema_name}.orgs.id", ondelete="CASCADE"), nullable=False),
        Column("email", String(128), nullable=False),
        Index("ix_members_org_email", "org_id", "email"),
    )
    meta.create_all(engine)

    with engine.begin() as conn:
        conn.execute(text(f'CREATE VIEW "{schema_name}".active_orgs AS SELECT id, code FROM "{schema_name}".orgs'))

    insp = inspect(engine)
    assert schema_name in insp.get_schema_names()
    assert set(insp.get_table_names(schema=schema_name)) >= {"orgs", "members"}
    assert insp.has_table("orgs", schema=schema_name)
    assert "active_orgs" in insp.get_view_names(schema=schema_name)

    cols = {c["name"]: c for c in insp.get_columns("orgs", schema=schema_name)}
    assert set(cols.keys()) == {"id", "code", "budget", "meta", "tags", "status", "created_at"}
    assert cols["code"]["nullable"] is False
    assert cols["meta"]["nullable"] is True
    assert cols["budget"]["default"] is not None

    pk = insp.get_pk_constraint("orgs", schema=schema_name)
    assert pk["constrained_columns"] == ["id"]

    fks = insp.get_foreign_keys("members", schema=schema_name)
    assert len(fks) == 1
    assert fks[0]["referred_table"] == "orgs"
    assert fks[0]["constrained_columns"] == ["org_id"]
    assert fks[0]["referred_columns"] == ["id"]

    indexes = insp.get_indexes("members", schema=schema_name)
    assert any(ix["name"] == "ix_members_org_email" and ix["column_names"] == ["org_id", "email"] for ix in indexes)

    uqs = insp.get_unique_constraints("orgs", schema=schema_name)
    assert any(uq["column_names"] == ["code"] for uq in uqs)

    cks = insp.get_check_constraints("orgs", schema=schema_name)
    assert any("budget" in (ck.get("sqltext") or "") for ck in cks)

    # Full Table autoload_with reflection.
    reflected_meta = MetaData()
    reflected_orgs = Table("orgs", reflected_meta, schema=schema_name, autoload_with=engine)
    reflected_members = Table("members", reflected_meta, schema=schema_name, autoload_with=engine)
    assert list(reflected_orgs.c.keys()) == list(parent.c.keys())
    assert list(reflected_members.c.keys()) == list(child.c.keys())


def test_orm_crud_relationships_returning_and_savepoints(engine, schema_name):
    class Base(DeclarativeBase):
        metadata = MetaData(schema=schema_name)

    class Author(Base):
        __tablename__ = "authors"
        id = Column(Integer, primary_key=True, autoincrement=True)
        name = Column(String(64), nullable=False, unique=True)
        books = relationship("Book", back_populates="author", cascade="all, delete-orphan")

    class Book(Base):
        __tablename__ = "books"
        id = Column(Integer, primary_key=True, autoincrement=True)
        author_id = Column(Integer, ForeignKey(f"{schema_name}.authors.id"), nullable=False)
        title = Column(String(128), nullable=False)
        price = Column(Numeric(8, 2), nullable=False)
        published_at = Column(DateTime(timezone=True), nullable=True)
        author = relationship("Author", back_populates="books")

    Base.metadata.create_all(engine)

    with Session(engine) as session:
        a = Author(
            name="Alice",
            books=[
                Book(
                    title="Rust DB",
                    price=decimal.Decimal("49.50"),
                    published_at=datetime.datetime(2026, 1, 1, tzinfo=datetime.timezone.utc),
                ),
                Book(title="PG Internals", price=decimal.Decimal("59.00")),
            ],
        )
        session.add(a)
        session.commit()
        assert isinstance(a.id, int)

    with Session(engine) as session:
        stmt = select(Author).options(selectinload(Author.books)).where(Author.name == "Alice")
        alice = session.execute(stmt).scalar_one()
        assert sorted(b.title for b in alice.books) == ["PG Internals", "Rust DB"]

        # joinedload check
        joined_alice = (
            session.execute(select(Author).options(joinedload(Author.books)).where(Author.name == "Alice"))
            .unique()
            .scalar_one()
        )
        assert len(joined_alice.books) == 2

        # UPDATE ... RETURNING
        updated_prices = session.execute(
            update(Book)
            .where(Book.title == "Rust DB")
            .values(price=decimal.Decimal("55.00"))
            .returning(Book.price)
        ).scalars().all()
        assert updated_prices == [decimal.Decimal("55.00")]

        # Nested savepoint rollback on duplicate unique key.
        with pytest.raises(IntegrityError):
            with session.begin_nested():
                session.add(Author(name="Alice"))
                session.flush()
        session.add(Author(name="Bob"))
        session.commit()

        # DELETE ... RETURNING
        deleted = session.execute(delete(Author).where(Author.name == "Bob").returning(Author.name)).scalars().all()
        assert deleted == ["Bob"]
        session.commit()
