// The question a `#token=` link asks before it changes who a signed-in tab
// is: "Sign in as @other? You're signed in as @current."
// In the lazy prompts chunk (`prompts.ts`): App shows it once the chunk and
// the link token's `hello` are both in, and nothing is adopted meanwhile. The
// safe choice is the default and the primary button (Linear's convention for
// a risky confirmation): focus starts on Stay, and Escape or a click outside
// stays. Only a person confirms, and not by accident: a click that page
// script made (untrusted) and a held key's repeat are ignored, and so is any
// activation in the first ARM_MS after the question appears (a click already
// on its way when it opened). It names the link's agent as the header names
// the tab's (display name, @name, and its kind); a link for anyone but a
// human agent (`board web` issues human links only) gets the "isn't valid"
// notice instead. The token itself is never shown. It is portalled onto the
// modal layer after any dialog already open, so it is
// drawn on top, and it takes the keys first (a window capture listener runs
// before a dialog's document one).
import { createSignal, onCleanup, onMount, Show, type JSX } from "solid-js";
import { Portal } from "solid-js/web";
import { enterModal, focusUnderlyingModal, isTopModal } from "./modalStack";
import type { Agent } from "../api/types";
import { redactText } from "../safeLinks";
import { agentLabel } from "../store/agents";

/** How long Confirm ignores activation after the question appears, in ms. */
export const ARM_MS = 400;

const who = (agent: Agent | null): string => (agent ? agentLabel(agent) : "a session without an agent");
/** A button's short name for an agent, redacted (a token-shaped handle shows no token). */
const handle = (agent: Agent | null): string => (agent ? redactText(`@${agent.name}`) : "a session without an agent");

export function TokenSwitch(props: {
  /** A human agent, false for an invalid link, or null for a failed check. */
  agent: Agent | false | null;
  retry?: () => void;
  /** Who the tab is signed in as now. */
  current: Agent | null;
  stay: () => void;
  confirm: () => void;
}): JSX.Element {
  let box: HTMLDivElement | undefined;
  const opener = document.activeElement;
  const trigger = opener?.querySelector(".preview-info") && document.querySelector<HTMLElement>('.preview [aria-expanded="true"]');
  onCleanup(() => {
    const target = opener instanceof HTMLElement && opener !== document.body && opener.isConnected ? opener : trigger;
    if (document.activeElement !== document.body && !box?.contains(document.activeElement)) return;
    if (target?.isConnected) target.focus({ preventScroll: true });
    else focusUnderlyingModal(box);
  });
  const [armed, setArmed] = createSignal(false);
  const arming = setTimeout(() => setArmed(true), ARM_MS);
  onCleanup(() => clearTimeout(arming));
  onMount(() => box?.querySelector<HTMLElement>("[data-testid=token-switch-stay]")?.focus());
  // While it is open no key reaches what is under it: Escape stays, Tab keeps
  // focus inside, and single-key shortcuts stop here (Enter and Space still
  // press the focused button).
  // Keys belong to the topmost question only (one may open over the other).
  const me = {};
  onCleanup(enterModal(me));
  const onKey = (e: KeyboardEvent): void => {
    if (!isTopModal(me)) return;
    if (e.key === "Escape") {
      e.preventDefault();
      e.stopImmediatePropagation();
      props.stay();
    } else if (e.key === "Tab" && box) {
      e.preventDefault();
      e.stopImmediatePropagation();
      const buttons = [...box.querySelectorAll<HTMLElement>("button")];
      const at = buttons.indexOf(document.activeElement as HTMLElement);
      const step = e.shiftKey ? buttons.length - 1 : 1;
      buttons[at < 0 ? (e.shiftKey ? buttons.length - 1 : 0) : (at + step) % buttons.length]?.focus();
    } else if (e.repeat && (e.key === "Enter" || e.key === " ")) {
      // A held key is not a decision: its repeat presses nothing here.
      e.preventDefault();
      e.stopImmediatePropagation();
    } else if (e.key.length === 1 && !e.altKey && !e.ctrlKey && !e.metaKey) {
      e.stopImmediatePropagation();
    }
  };
  window.addEventListener("keydown", onKey, true);
  onCleanup(() => window.removeEventListener("keydown", onKey, true));
  return (
    <Portal>
      <div class="dialog-backdrop token-switch-backdrop" onClick={(e) => e.target === e.currentTarget && props.stay()}>
        <div ref={box} class="dialog modal-question" role="dialog" aria-modal="true" aria-labelledby="token-switch-title" data-testid="token-switch">
          <Show
            when={props.agent}
            fallback={
              <>
                <h2 id="token-switch-title">{props.agent === null ? "Could not check this link" : "This sign-in link isn't valid"}</h2>
                <p>{props.agent === false && "Its sign-in token can't be used here: not accepted, not a human agent's, malformed, or more than one. "}You stay signed in as {who(props.current)}.</p>
              </>
            }
          >
            {(agent) => (
              <>
                <h2 id="token-switch-title">Sign in as {agentLabel(agent())}?</h2>
                <p>
                  You're signed in as {who(props.current)}. This link would sign this tab in as {agentLabel(agent())}{" "}
                  <span class="signed-in-kind" data-testid="token-switch-kind">
                    {agent().kind}
                  </span>
                  , and what you do here would be done as that agent.
                </p>
              </>
            )}
          </Show>
          <div class="editor-actions">
            <span class="spacer" />
            <button type="button" class="primary" data-testid="token-switch-stay" onClick={() => props.stay()}>
              {props.agent ? `Stay as ${handle(props.current)}` : "OK"}
            </button>
            <Show when={props.agent === null}>
              <button type="button" class="tool" onClick={props.retry}>Try again</button>
            </Show>
            <Show when={props.agent}>
              {(agent) => (
                <button
                  type="button"
                  class="tool"
                  data-testid="token-switch-confirm"
                  data-armed={armed() ? "true" : "false"}
                  aria-disabled={armed() ? undefined : "true"}
                  onClick={(e) => e.isTrusted && armed() && props.confirm()}
                >
                  Sign in as {handle(agent())}
                </button>
              )}
            </Show>
          </div>
        </div>
      </div>
    </Portal>
  );
}
