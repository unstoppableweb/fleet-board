import { createEffect, createSignal, Show, type JSX } from "solid-js";
import type { Agent } from "../api/types";
import type { Identity } from "../session";
import { redactText } from "../safeLinks";
import { lazyPanel } from "./lazy";
import { dismissOutside } from "../ui/dismiss";

/** How to sign in (`SignInHelp.tsx`), loaded the first time the chip opens. */
const SignInHelp = lazyPanel(() => import("./SignInHelp").then((m) => m.default), "how to sign in");

/** Up to two letters for a name: the first of its first two words (`e2e-human` → `EH`). */
export function initials(name: string): string {
  const words = name.split(/[^\p{L}\p{N}]+/u).filter(Boolean);
  return (words.length > 1 ? `${words[0]?.[0] ?? ""}${words[1]?.[0] ?? ""}` : (words[0] ?? name).slice(0, 2)).toUpperCase();
}

/**
 * Who the tab is signed in as: the agent `hello` resolved the token to.
 * Without one, "Reconnecting…" while hello is retried, or a "Not signed in"
 * chip that opens how to sign in.
 */
export function SignedIn(props: { agent: Agent | null; identity: Identity; activity?: boolean; toggle: () => void }): JSX.Element {
  return (
    <Show
      when={props.agent}
      fallback={
        <Show when={props.identity === "reconnecting"} fallback={<NotSignedIn />}>
          <span class="signed-out" data-testid="signed-out" data-state="reconnecting" role="status" title="Waiting for the daemon to say who this tab is signed in as">
            Reconnecting…
          </span>
        </Show>
      }
    >
      {(agent) => {
        const title = (): string => redactText(`Signed in as ${agent().name} (${agent().kind})`);
        const content = () => (
          <>
            <span class="signed-in-initials" aria-hidden="true">{initials(agent().display_name || agent().name)}</span>
            <span class="signed-in-name">{redactText(agent().display_name || agent().name)}</span>
            <span class="signed-in-kind">{agent().kind}</span>
          </>
        );
        return (
          <Show when={props.activity !== undefined} fallback={<span class="signed-in" data-testid="signed-in" data-kind={agent().kind} title={title()}>{content()}</span>}>
            <button type="button" class="signed-in" data-testid="signed-in" data-kind={agent().kind}
              title={`${title()} · My Activity`} aria-label="My Activity" aria-description={title()} aria-expanded={props.activity} aria-controls="activity-panel"
              onClick={props.toggle} onKeyDown={(e) => {
                if (e.key !== "Escape" || !props.activity) return;
                e.preventDefault();
                e.stopPropagation();
                props.toggle();
              }}>
              {content()}
            </button>
          </Show>
        );
      }}
    </Show>
  );
}

/** The "Not signed in" chip and its dropdown. */
function NotSignedIn(): JSX.Element {
  const [open, setOpen] = createSignal(false);
  let root: HTMLDivElement | undefined;
  let chip: HTMLButtonElement | undefined;
  createEffect(() => {
    if (!open()) return;
    dismissOutside(root, () => setOpen(false));
  });
  return (
    <div
      class="settings"
      ref={root}
      onKeyDown={(e) => {
        // From the chip or inside the help: Esc closes it and focus goes back to the chip.
        if (e.key === "Escape" && open()) {
          e.preventDefault();
          e.stopPropagation();
          setOpen(false);
          chip?.focus();
        }
      }}
    >
      <button
        ref={chip}
        type="button"
        class="signed-out"
        data-testid="signed-out"
        data-state="signed-out"
        aria-expanded={open()}
        aria-controls="sign-in-panel"
        onClick={() => setOpen(!open())}
      >
        Not signed in
      </button>
      <Show when={open()}>
        <div
          class="settings-menu sign-in-menu"
          id="sign-in-panel"
          role="dialog"
          aria-label="Sign in"
          data-testid="sign-in-panel"
        >
          <SignInHelp />
        </div>
      </Show>
    </div>
  );
}
