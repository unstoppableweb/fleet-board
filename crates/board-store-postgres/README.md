# PostgreSQL workspace schema

This crate migrates and validates the PostgreSQL workspace schema for the
store. It does not connect the PostgreSQL backend to `boardd`. It requires
PostgreSQL 17 and a UTF8 database.

The schema owner (the migrating role) is trusted. The v1 verifier detects
accidental schema changes that would break the store at runtime. It does not
defend against a hostile owner. Rules, policies, table access method, and
inheritance are controlled by the owner.

`open_runtime` uses the same verifier in a read-only transaction. It checks
one explicit workspace and returns its stored identity. It does not run
migrations or require access to the migration lock table.
