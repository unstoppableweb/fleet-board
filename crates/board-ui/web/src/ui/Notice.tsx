// Notice (docs/design/feedback.md): a state to know while working. One
// neutral surface for every intent; the leading glyph's ink carries the
// meaning. The state leads, the explanation follows on the same line, and
// `sm` actions sit at the end (their own row on a narrow host). A warning
// or a danger is an alert; information and success are a status.
import { Match, Show, Switch, type JSX } from "solid-js";
import { InfoIcon, SuccessIcon, WarningIcon } from "./icons";
import "./notice.css";

export function Notice(props: { intent?: "info" | "success" | "warning" | "danger"; children: JSX.Element; actions?: JSX.Element; testid?: string }): JSX.Element {
  const intent = (): string => props.intent ?? "info";
  return (
    <div class="ui-notice" data-intent={intent()} role={intent() === "warning" || intent() === "danger" ? "alert" : "status"} data-testid={props.testid}>
      <span class="ui-notice-glyph" aria-hidden="true">
        <Switch fallback={<InfoIcon />}>
          <Match when={intent() === "success"}>
            <SuccessIcon />
          </Match>
          <Match when={intent() === "warning" || intent() === "danger"}>
            <WarningIcon />
          </Match>
        </Switch>
      </span>
      <div class="ui-notice-text">{props.children}</div>
      <Show when={props.actions}>
        <div class="ui-notice-actions">{props.actions}</div>
      </Show>
    </div>
  );
}
