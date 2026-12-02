// The actor hover card: who a feed row's
// actor is, as Linear's user card. Loaded on demand (`ActorTag` imports it
// on the first hover or focus of a badge), so a task opens without it.
//
// Two modes (docs/design/overlays.md):
// - `hover`: a preview. It never takes focus (a pointer passing over a badge
//   must not pull focus out of the comment box); the pointer can move onto it
//   (WCAG 1.4.13), and Esc or leaving closes it.
// - `pin` (Enter, Space or a click on the badge): a `Popover` dialog named by
//   the actor, with a Close button. Focus moves to it, Tab stays inside, Esc,
//   Close or an outside press closes it, and focus goes back to the badge.
//
// Every name is agent-written text: redacted (an agent can be named in a
// token's shape), never markup.
import { createEffect, onCleanup, Show, type JSX } from "solid-js";
import type { Agent, AgentId, AgentRef } from "../api/types";
import { presenceText } from "../presenceText";
import { redactText } from "../safeLinks";
import { Button } from "../ui/Button";
import { Badge } from "../ui/Marker";
import { Popover, type CloseReason } from "../ui/Popover";
import { minuteNow } from "./clock";
import { PresenceDot, type PresenceUi } from "./Presence";
import "../styles/actor-card.css";

export interface ActorCardProps {
  mode: "hover" | "pin";
  anchor: () => Element | undefined;
  onClose: (reason: CloseReason) => void;
  /** The pointer is on the card (keep a hover card open) or has left it. */
  onPointer: (inside: boolean) => void;
  agent: Agent;
  /** The row's recorded parent (a delegate), else the agent's own. */
  parent?: AgentRef | AgentId;
  /** The client surface of this row. */
  surface?: string;
  presence: PresenceUi | null;
}

export default function ActorCard(p: ActorCardProps): JSX.Element {
  const handle = (): string => `@${p.agent.name}`;
  const title = (): string => p.agent.display_name || handle();
  const presence = () => p.presence?.get(p.agent.id) ?? p.agent.presence;
  /** A delegate's parent: its handle, else the recorded id. */
  const parent = (): string | null => {
    const ref = p.parent ?? p.agent.parent;
    if (ref === undefined || ref === "") return null;
    return typeof ref === "string" ? ref : ref.name ? `@${ref.name}` : null;
  };
  // A hover card stays open while the pointer is over it (its padding too)
  // or over its badge; anywhere else starts the close.
  createEffect(() => {
    if (p.mode !== "hover") return;
    const onOver = (e: PointerEvent): void => {
      const target = e.target instanceof Element ? e.target : null;
      const anchor = p.anchor();
      p.onPointer(target !== null && (target.closest(".actor-card") !== null || (anchor?.contains(target) ?? false)));
    };
    document.addEventListener("pointerover", onOver);
    onCleanup(() => document.removeEventListener("pointerover", onOver));
  });
  return (
    <Popover
      open
      anchor={p.anchor}
      placement="bottom-start"
      onClose={p.onClose}
      role={p.mode === "pin" ? "dialog" : undefined}
      label={redactText(title())}
      class="actor-card"
      testid="actor-card"
    >
      <div class="actor-card-body" data-mode={p.mode}>
        <div class="actor-card-head">
          <PresenceDot ui={p.presence} agent={{ id: p.agent.id, name: p.agent.name, presence: p.agent.presence }} />
          <span class="actor-card-name">{redactText(title())}</span>
          <Badge>{p.agent.kind === "human" ? "person" : "agent"}</Badge>
          {/* The dialog's one control: it keeps Tab inside the card, so Esc still reaches it. */}
          <Show when={p.mode === "pin"}>
            {/* A text button, not an IconButton: its tooltip would take the first Esc. */}
            <Button variant="ghost" size="sm" class="actor-card-close" onClick={() => p.onClose("select")} testid="actor-card-close">
              Close
            </Button>
          </Show>
        </div>
        <Show when={p.agent.display_name}>
          <div class="actor-card-handle">{redactText(handle())}</div>
        </Show>
        <dl class="actor-card-facts">
          <Show when={presence()}>
            {(state) => (
              <>
                <dt>Presence</dt>
                <dd data-testid="actor-card-presence">{presenceText(state(), minuteNow())}</dd>
              </>
            )}
          </Show>
          <Show when={p.agent.harness}>
            {(harness) => (
              <>
                <dt>Harness</dt>
                <dd data-testid="actor-card-harness">{redactText(harness())}</dd>
              </>
            )}
          </Show>
          <Show when={parent()}>
            {(text) => (
              <>
                <dt>Delegate of</dt>
                <dd data-testid="actor-card-parent">{redactText(text())}</dd>
              </>
            )}
          </Show>
          <Show when={p.surface}>
            {(surface) => (
              <>
                <dt>Via</dt>
                <dd data-testid="actor-card-via">{surface()}</dd>
              </>
            )}
          </Show>
        </dl>
      </div>
    </Popover>
  );
}
