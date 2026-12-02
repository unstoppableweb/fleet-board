// The actor of a feed row: who wrote it and through
// what, all as visible text (no native title: docs/design/interaction.md). A
// person or agent badge (the agent's `kind`), "delegate of @orch" (the row's
// recorded parent, else the agent's own), "on codex" (the agent's harness)
// and the client surface ("via web", `surface`). The row's presence dot sits
// before the name. Names are redacted: an agent can be named in a token's shape.
//
// A known agent's tag is a button that opens its hover card (`ActorCard`, as
// Linear's user card): a preview after a short hover, or a dialog on Enter,
// Space or a click. The card's code loads on the first hover or focus of any
// badge, so opening a task does not load it.
import { createEffect, createSignal, onCleanup, Show, type Component, type JSX } from "solid-js";
import type { Agent, AgentId, AgentRef } from "../api/types";
import { withStyles } from "../lazyStyles";
import { delegateText } from "../presenceText";
import { redactText } from "../safeLinks";
import { Badge } from "../ui/Marker";
import type { ActorCardProps } from "./ActorCard";
import type { PresenceUi } from "./Presence";
import "../styles/feed-groups.css";

let card: Component<ActorCardProps> | undefined;
let pending: Promise<Component<ActorCardProps> | undefined> | undefined;
/** Loads the card's chunk once, for every badge. A failure is forgotten: the next hover tries again. */
function loadCard(): Promise<Component<ActorCardProps> | undefined> {
  pending ??= withStyles(() => import("./ActorCard")).then(
    (module) => (card = module.default),
    () => {
      pending = undefined;
      return undefined;
    },
  );
  return pending;
}
/** A hover opens the card after this long (a pointer passing over does not), and leaving closes it after this long (the pointer can cross onto it). */
const HOVER_OPEN_MS = 400;
const HOVER_CLOSE_MS = 150;

export function ActorTag(p: { agent: Agent | undefined; parent?: AgentRef | AgentId; surface?: string; presence?: PresenceUi | null }): JSX.Element {
  const kind = (): string | undefined => (p.agent === undefined ? undefined : p.agent.kind === "human" ? "person" : "agent");
  const delegate = (): string | null => delegateText(p.parent ?? p.agent?.parent);
  const content = (): JSX.Element => (
    <>
      <Show when={kind()}>{(k) => <span class="actor-kind" data-kind={k()}><Badge>{k()}</Badge></span>}</Show>
      <Show when={delegate()}>{(d) => <span class="actor-meta">{redactText(d())}</span>}</Show>
      <Show when={p.agent?.harness}>{(h) => <span class="actor-meta" data-testid="actor-harness">{redactText(`on ${h()}`)}</span>}</Show>
      <Show when={p.surface}>{(s) => <span class="actor-meta" data-testid="actor-via">via {s()}</span>}</Show>
    </>
  );

  const [mode, setMode] = createSignal<"hover" | "pin" | null>(null);
  const [loaded, setLoaded] = createSignal<Component<ActorCardProps> | undefined>(card);
  let button: HTMLButtonElement | undefined;
  let timer = 0;
  /** Bumped by every close: a press waiting for the card's code opens it only while its ticket is current. */
  let ticket = 0;
  const load = (): void => {
    if (loaded() === undefined) void loadCard().then((c) => c && setLoaded(() => c));
  };
  const close = (): void => {
    clearTimeout(timer);
    ticket += 1;
    setMode(null);
  };
  const hover = (): void => {
    clearTimeout(timer);
    load();
    timer = window.setTimeout(() => setMode((m) => m ?? "hover"), HOVER_OPEN_MS);
  };
  const leave = (): void => {
    clearTimeout(timer);
    if (mode() === "hover") timer = window.setTimeout(() => mode() === "hover" && setMode(null), HOVER_CLOSE_MS);
  };
  const toggle = (): void => {
    clearTimeout(timer);
    if (loaded() !== undefined) {
      setMode((m) => (m === "pin" ? null : "pin"));
      return;
    }
    // The card's code is not here yet: open it when the code arrives, only
    // if nothing closed it meanwhile (Esc) and focus has not moved since the
    // press (the dialog takes focus).
    const opener = document.activeElement;
    const mine = ++ticket;
    void loadCard().then((c) => {
      if (c === undefined) return;
      setLoaded(() => c);
      if (mine === ticket && document.activeElement === opener) setMode("pin");
    });
  };
  // A hover card holds no focus, so Esc reaches it here: it closes the card and goes no further.
  createEffect(() => {
    if (mode() !== "hover") return;
    const onKey = (e: KeyboardEvent): void => {
      if (e.key !== "Escape") return;
      e.preventDefault();
      e.stopPropagation();
      close();
    };
    window.addEventListener("keydown", onKey, true);
    onCleanup(() => window.removeEventListener("keydown", onKey, true));
  });
  onCleanup(() => clearTimeout(timer));

  return (
    <Show when={p.agent} fallback={<span class="actor-tag" data-testid="actor-tag">{content()}</span>}>
      {(agent) => (
        <>
          <button ref={button} type="button" class="actor-tag" data-testid="actor-tag" aria-haspopup="dialog" aria-expanded={mode() !== null} onPointerEnter={hover} onPointerLeave={leave} onFocus={load} onClick={toggle} onKeyDown={(e) => e.key === "Escape" && (ticket += 1)}>
            {content()}
          </button>
          <Show when={loaded()}>
            {(component) => {
              // A plain component call (Solid's `Dynamic` would pull ~6 KB into the first load).
              const Card = component();
              return (
                // Keyed: a hover card the user then clicks opens again as a dialog (focus moves in).
                <Show when={mode()} keyed>
                  {(m) => <Card mode={m} anchor={() => button} onClose={close} onPointer={(inside) => (inside ? clearTimeout(timer) : leave())} agent={agent()} parent={p.parent} surface={p.surface} presence={p.presence ?? null} />}
                </Show>
              );
            }}
          </Show>
        </>
      )}
    </Show>
  );
}
