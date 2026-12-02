// Presence for agents and humans (phase 14): the session's presence cache as
// Solid signals (one per agent id, so a frame re-renders only that agent's
// dots), the presence dot and its texts. Names are agent-written: text only.
import { createEffect, createSignal, onCleanup, Show, type JSX } from "solid-js";
import type { ApiClient } from "../api/client";
import type { StreamHandlers } from "../api/sse";
import { PRESENCE_FEATURE, type AgentId, type AgentRef, type Manifest, type Presence } from "../api/types";
import { PresenceCache } from "../store/presence";
import { delegateText, presenceText } from "../presenceText";
import { minuteNow } from "./clock";
import { redactText } from "../safeLinks";

export { delegateText, presenceText };

export function hasPresence(manifest: Manifest | null): boolean {
  return manifest?.features.includes(PRESENCE_FEATURE) ?? false;
}

export interface PresenceUi {
  cache: PresenceCache;
  /** The agent's presence as the cache knows it. Tracked per id. */
  get(id: AgentId): Presence | undefined;
  /** The handlers the session's presence stream adds (frames, connections). */
  handlers: Required<Pick<StreamHandlers, "presence" | "connected">>;
}

/** The session's presence cache; null when the daemon has no `presence`. Disposed with its owner. */
export function createPresence(client: ApiClient): PresenceUi | null {
  if (!hasPresence(client.manifest)) return null;
  const cache = new PresenceCache(client.rpc);
  const signals = new Map<AgentId, [() => number, (v: number) => void]>();
  const off = cache.subscribe((ids) => {
    for (const id of ids) signals.get(id)?.[1](0);
  });
  onCleanup(() => {
    off();
    cache.dispose();
  });
  return {
    cache,
    get: (id) => {
      let signal = signals.get(id);
      if (signal === undefined) {
        signal = createSignal(0, { equals: false });
        signals.set(id, signal);
      }
      signal[0]();
      return cache.get(id);
    },
    handlers: {
      presence: (frame) => cache.frame(frame),
      connected: () => cache.resync(),
    },
  };
}

/** The dot's state class: an unknown state shows as inactive. */
function stateOf(presence: Presence): string {
  return presence.state === "active" || presence.state === "disabled" || presence.state === "expired" ? presence.state : "inactive";
}

/**
 * A presence dot before an agent's name. The cache decides; presence carried
 * by the read only seeds an id the cache does not know yet (and shows until
 * the cache answers). Accessible: the text is the title and the aria-label,
 * never the color alone. Nothing without the `presence` feature.
 */
export function PresenceDot(props: { ui: PresenceUi | null; agent: Pick<AgentRef, "id" | "name" | "presence" | "parent"> }): JSX.Element {
  createEffect(() => props.ui?.cache.seed([{ id: props.agent.id, presence: props.agent.presence }]));
  const presence = (): Presence | undefined => props.ui?.get(props.agent.id) ?? (props.ui ? props.agent.presence : undefined);
  const text = (p: Presence): string => {
    const delegate = delegateText(props.agent.parent);
    const state = presenceText(p, minuteNow());
    // A delegate's parent is agent-written (its name may hold a token): redacted for the title too.
    return redactText(delegate ? `${state} · ${delegate}` : state);
  };
  return (
    <Show when={presence()}>
      {(p) => (
        <span
          class="presence-dot"
          data-testid="presence-dot"
          data-agent={props.agent.id}
          data-state={stateOf(p())}
          role="img"
          aria-label={redactText(`@${props.agent.name}: ${text(p())}`)}
          title={text(p())}
        />
      )}
    </Show>
  );
}

/**
 * A picker option's title ("active", "last seen 3h ago"); undefined while
 * unknown. An option holds text only, and its text stays the agent's name.
 * Tracked.
 */
export function presenceTitle(ui: PresenceUi | null, agent: Pick<AgentRef, "id" | "presence">): string | undefined {
  if (!ui) return undefined;
  const presence = ui.get(agent.id) ?? agent.presence;
  return presence ? presenceText(presence, minuteNow()) : undefined;
}
