import { createMemo, onCleanup, Show, untrack, type JSX } from "solid-js";
import type { EventEnvelope } from "../api/types";
import { actorLabel } from "../store/activity";
import type { ActivityActors } from "../store/activityActors";
import { Badge } from "../ui/Marker";

export function ActivityActor(p: { event: EventEnvelope; actors: ActivityActors }): JSX.Element {
  const id = p.event.actor;
  const display = id ? untrack(() => p.actors.watch(id)) : undefined;
  if (id) onCleanup(() => p.actors.unwatch(id));
  const label = createMemo(() => actorLabel(p.event, display?.()));
  return (
    <>
      <span class="history-actor">
        <Show when={label().display} fallback={label().handle}>
          {(displayName) => (
            <>
              <bdi>{displayName()}</bdi>{" "}
              <bdi class="muted">{label().handle}</bdi>
            </>
          )}
        </Show>
      </span>
      <Show when={p.event.via === "local_admin"}>
        <Badge testid="activity-local-admin">As local admin</Badge>
      </Show>
    </>
  );
}
