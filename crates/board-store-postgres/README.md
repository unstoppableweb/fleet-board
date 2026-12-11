# PostgreSQL workspace schema

This crate migrates the PostgreSQL workspace schema for the store. It does not
connect the PostgreSQL backend to `boardd`. It requires PostgreSQL 17 and a
UTF8 database. Version 2 has 12 tables that match SQLite schema 43. An upgrade
from version 1 checks the existing schema and preserves its store ID and rows.

The schema owner (the migrating role) is trusted. The verifier detects
accidental schema changes that would break the store at runtime. It does not
defend against a hostile owner. Rules, policies, table access method, and
inheritance are controlled by the owner.
