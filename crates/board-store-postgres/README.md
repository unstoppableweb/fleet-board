# PostgreSQL workspace schema

This crate migrates the PostgreSQL workspace schema for the store. It does not
connect the PostgreSQL backend to `boardd`. It requires PostgreSQL 17 and a
UTF8 database. Version 4 has 19 tables and four board slug triggers that match
SQLite schema 43. An upgrade from version 1, 2, or 3 checks the existing schema
and preserves its store ID and rows. An upgrade refuses a slug that is both a
board's current slug and another board's alias. The upgrade seeds a private
lock table with existing slugs. The table serializes concurrent writes to the
same ASCII-folded slug. The slug triggers report a cross-board conflict with
SQLSTATE `FB001` (`slug_reserved`).

The schema owner (the migrating role) is trusted. The verifier detects
accidental schema changes that would break the store at runtime. It does not
defend against a hostile owner. Rules, policies, table access method, and
inheritance are controlled by the owner.
