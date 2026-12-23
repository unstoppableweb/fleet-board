import { Show, type JSX } from "solid-js";
import type { Agent } from "../api/types";
import { redactText } from "../safeLinks";
import { ActivityIcon } from "../ui/icons";
/** Up to two letters for a name: the first of its first two words (`e2e-human` → `EH`). */
export function initials(name: string): string {
  const words = name.split(/[^\p{L}\p{N}]+/u).filter(Boolean);
  return (words.length > 1 ? `${words[0]?.[0] ?? ""}${words[1]?.[0] ?? ""}` : (words[0] ?? name).slice(0, 2)).toUpperCase();
}

export function SignedIn(props: { agent: Agent; activity?: boolean; toggle: () => void }): JSX.Element {
  const { name, display_name, kind } = props.agent;
  const title = redactText(`Signed in as ${name} (${kind})`);
  const label = display_name || name;
  const content = () => (
    <>
      <span class="signed-in-initials" aria-hidden="true">{initials(label)}</span>
      <span class="signed-in-name">{redactText(label)}</span>
      <span class="signed-in-kind ui-badge">{kind}</span>
    </>
  );
  return (
    <Show when={props.activity !== undefined} fallback={<span class="nav-row signed-in" data-testid="signed-in" data-kind={kind} title={title}>{content()}</span>}>
      <button type="button" class="nav-row signed-in" data-testid="signed-in" data-kind={kind}
        title={`${title} · My Activity`} aria-label="My Activity" aria-description={title} aria-expanded={props.activity} aria-controls="activity-panel"
        onClick={props.toggle} onKeyDown={(e) => {
          if (e.key !== "Escape" || !props.activity) return;
          e.preventDefault();
          e.stopPropagation();
          props.toggle();
        }}>
        {content()}<ActivityIcon />
      </button>
    </Show>
  );
}
