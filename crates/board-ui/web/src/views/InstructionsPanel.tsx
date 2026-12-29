import { Show, type JSX } from "solid-js";
import { settingsHash } from "../route";
import "./panelStyles";

export default function InstructionsPanel(props: {
  version: number;
  updating: boolean;
  admin: boolean | null;
  member: boolean | null;
  slug: string;
  close: () => void;
  children: JSX.Element;
}): JSX.Element {
  return (
    <aside class="panel" id="instructions-panel" data-testid="instructions-panel" aria-labelledby="instructions-title">
      <header class="panel-head">
        <h2 id="instructions-title">Instructions</h2>
        <span class="version" data-testid="instructions-version">Version {props.version}</span>
        <Show when={props.updating}>
          <span class="muted" data-testid="instructions-stale">updating…</span>
        </Show>
        <Show when={props.admin}>
          <span class="role-chip" data-testid="viewer-role" title="You are an admin of this board">admin</span>
        </Show>
        <span class="spacer" />
        <Show when={props.member !== false && props.admin !== false}>
          <a class="tool" data-testid="instructions-edit" href={settingsHash(props.slug, "instructions")} onClick={props.close}>
            Edit
          </a>
        </Show>
        <button type="button" class="tool" aria-label="Close instructions" onClick={props.close}>
          Close
        </button>
      </header>
      <div class="panel-body">{props.children}</div>
    </aside>
  );
}
