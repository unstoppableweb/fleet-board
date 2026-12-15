# fleet-board plan

## Hosted storage

[Hosted Phase 02](decisions/0004-hosted-federation.md) defines the storage
foundation for fleet-board Phase 15. Phase 02 storage must pass its
readiness checks before Phase 03a staging rollout.

The Internal MVP uses one restricted workspace, one board, two invited
people, and one linked local daemon. Phase 03a staging rollout comes
before the Phase 07 direct API slice. The Phase 04 paired daemon slice
follows the direct API slice. The full phases follow their separate release
plan.

Staging acceptance checks restore after Phase 03a, direct token access
after the Phase 07 slice, and device access after the Phase 04 slice.
After a restore, keep admission and authenticated access closed until
reconciliation establishes current authority. After admission reopens,
check that the service rejects a recovered invitation.
