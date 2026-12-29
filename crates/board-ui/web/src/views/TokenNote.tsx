// The one-line note under an editor whose text hides sign-in tokens
// (P1-3; `tokenProjection.ts`): field help, as the
// primitives show it (docs/design/forms.md). The control names it with
// `aria-describedby`, so its accessible description says what each
// `‹token hidden N›` marker stands for. Imported only by the lazy editors.
import { Show, type JSX } from "solid-js";
import { hiddenNote } from "../tokenProjection";
import "../ui/form-field.css";

/** The note for `hidden` tokens, with `id` for the control's `aria-describedby`; nothing when none is hidden. */
export function TokenNote(props: { id: string; hidden: number }): JSX.Element {
  return (
    <Show when={props.hidden > 0}>
      <p class="ui-field-help" id={props.id} data-testid="tokens-hidden">
        {hiddenNote(props.hidden)}
      </p>
    </Show>
  );
}
