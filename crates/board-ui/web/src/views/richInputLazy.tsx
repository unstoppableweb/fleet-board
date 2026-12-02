// The rich comment input (`RichInput.tsx`) as a lazy chunk: the comment box and the "Waiting
// on you" quick reply load it on first render, so neither the first load nor the item panel's
// chunk carries it. If the chunk can't load (a network failure, a tab left open across an
// upgrade), the box is a plain textarea on the same value instead of an error, so nobody is
// kept from commenting; Retry tries the rich editor again (#56 gate, Low).
import { createSignal, onCleanup, Show, untrack, type JSX } from "solid-js";
import { withStyles } from "../lazyStyles";
import type { RichInputProps } from "./RichInput";
import { redactText } from "../safeLinks";

let loaded: ((props: RichInputProps) => JSX.Element) | undefined;

export function LazyRichInput(props: RichInputProps): JSX.Element {
  const [component, setComponent] = createSignal(loaded);
  const [failed, setFailed] = createSignal(false);
  let alive = true;
  onCleanup(() => (alive = false));
  /** When the fallback's last input-method composition ended, for Safari's commit Enter. */
  let compositionEnded = Number.NEGATIVE_INFINITY;
  const attempt = (): void => {
    setFailed(false);
    // Through `withStyles`: a retry first relinks a stylesheet that failed (per-chunk CSS).
    withStyles(() => import("./RichInput")).then(
      (m) => {
        loaded = m.default;
        if (alive) setComponent(() => m.default);
      },
      () => {
        if (alive) setFailed(true);
      },
    );
  };
  if (loaded === undefined) attempt();
  return (
    <Show
      when={component()}
      fallback={
        <Show
          when={failed()}
          fallback={
            <p class="muted lazy-loading" role="status" data-testid="lazy-loading">
              Loading the comment box…
            </p>
          }
        >
          <textarea
            class="editor"
            data-testid={props.testid}
            data-fallback="true"
            aria-label={redactText(props.label)}
            placeholder={props.placeholder === undefined ? undefined : redactText(props.placeholder)}
            rows={props.size === "reply" ? 2 : 3}
            readOnly={props.readOnly}
            value={props.value}
            onInput={(e) => props.onInput(e.currentTarget.value)}
            onCompositionEnd={() => (compositionEnded = performance.now())}
            onKeyDown={(e) => {
              // The input method's keys are its own (as in the rich editor): none posts or picks,
              // nor does Safari's commit Enter just after the composition ends.
              if (e.isComposing || e.keyCode === 229) return;
              if (e.key === "Enter" && performance.now() - compositionEnded < 500) return;
              props.onKeyDown?.(e);
            }}
          />
          <p class="muted" role="status" data-testid="rich-input-fallback">
            The rich editor didn't load: this is a plain text box (no @ suggestions).{" "}
            <button type="button" class="tool" data-testid="rich-input-retry" onClick={attempt}>
              Retry
            </button>
          </p>
        </Show>
      }
    >
      {(c) => untrack(() => c()(props))}
    </Show>
  );
}
