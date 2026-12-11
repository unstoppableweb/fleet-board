# PostgreSQL workspace schema

This crate migrates and validates the PostgreSQL workspace schema for the
store. It does not connect the PostgreSQL backend to `boardd`. It requires
PostgreSQL 17 and a UTF8 database. Version 3 has 19 tables that match SQLite
schema 43, except for four board slug triggers deferred to a later migration.
An upgrade from version 1 or 2 checks the existing schema and preserves its
store ID and rows.

The schema owner (the migrating role) is trusted. The verifier detects
accidental schema changes that would break the store at runtime. It does not
defend against a hostile owner. Rules, policies, table access method, and
inheritance are controlled by the owner.

`open_runtime` uses the same verifier in a read-only transaction. It checks
one explicit workspace and returns its stored identity. The runtime role
needs read access to the workspace tables. The verifier takes `ACCESS SHARE`
locks on those tables before it reads the catalog and metadata, so it sees
changes from any `ACCESS EXCLUSIVE` lock holder it had to wait for. It does
not run migrations or require access to the migration lock table.
