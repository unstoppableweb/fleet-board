# 0003 — Neutral integration boundary

- **Status:** accepted (2026-11-30)
- **Context:** [Architecture](../ARCHITECTURE.md), §§1–2 and 8

## Applicability

This decision applies to any authorized integration with fleet-board.

## Decision

fleet-board serves any authorized integration through its general-purpose
interfaces. It does not call Canopy directly. It does not depend on Canopy's
session routing, tools, identity service, or release. Canopy can use the same
interfaces within their existing scope. Canopy owns its adapter.

## Current and later interfaces

The existing `board` CLI, HTTP RPC, and MCP interfaces follow the same
boundary. [ADR 0002](0002-mcp-interface.md) defines the MCP contract. Future
interfaces remain undecided.

## Consequences

- fleet-board keeps its integration boundary independent of Canopy.
- Canopy can build and maintain its adapter without a fleet-board dependency
  on Canopy.
- Any later fleet-board interface must serve integrations through the same
  general-purpose boundary.
- This decision does not choose an API, authorization rule, or delivery policy.
