// Rarely opened panels load on demand (a dynamic `import()`, its own chunk),
// so they stay out of the first-load bundle (docs/agents/web.md, "Bundle
// budget"). While the chunk loads a small placeholder shows; a failed load
// shows an inline error with Retry, which calls the factory again: a fresh
// `import()`, never a cached rejected promise. (Solid's `lazy` keeps its
// first promise, so a failure there could not be retried without a reload.)
// Once a retry has failed too, the error also offers Reload: a tab left open
// across a boardd upgrade asks for chunk names the new build no longer
// serves, and only reloading the page fetches the new entry.
import { createEffect, createSignal, Match, onCleanup, Switch, untrack, type Component, type JSX } from "solid-js";

/**
 * A component whose code is `load()`ed the first time it renders; later
 * renders use the loaded one at once. `label` names it in the placeholder
 * and the error ("Loading the board activity…"). `preload()` starts the load
 * early, so the first render has the component at once.
 */
export function lazyPanel<P extends object>(load: () => Promise<Component<P>>, label: string, onFailure?: () => void, loadError?: (props: P) => string | undefined, onCancel?: (props: P) => (() => void) | undefined): ((props: P) => JSX.Element) & { preload: () => void } {
  let loaded: Component<P> | undefined;
  let pending: Promise<Component<P>> | undefined;
  const get = (): Promise<Component<P>> => {
    pending ??= load().then(
      (component) => {
        loaded = component;
        return component;
      },
      (error: unknown) => {
        // Forget the failure: the next attempt imports again.
        pending = undefined;
        throw error;
      },
    );
    return pending;
  };
  const panel = (props: P): JSX.Element => {
    const [component, setComponent] = createSignal<Component<P> | undefined>(loaded);
    const [shown, setShown] = createSignal(false);
    // Failed attempts in this panel; from the second on, Reload is offered.
    const [failures, setFailures] = createSignal(0);
    // A panel closed while its chunk loads ignores the answer.
    let alive = true;
    onCleanup(() => (alive = false));
    const cancel = onCancel?.(props);
    if (cancel !== undefined) {
      createEffect(() => {
        if (component() !== undefined) return;
        const onKey = (e: KeyboardEvent): void => {
          if (e.key === "Escape" && !e.defaultPrevented && !e.isComposing) {
            e.preventDefault();
            e.stopPropagation();
            cancel();
          }
        };
        document.addEventListener("keydown", onKey, true);
        onCleanup(() => document.removeEventListener("keydown", onKey, true));
      });
    }
    // A retry keeps the error and its Retry button until the answer: the
    // button keeps the focus (a dialog popover keeps its keys), and a second
    // failure adds Reload beside it.
    const attempt = (): void => {
      get().then(
        (c) => {
          if (alive) setComponent(() => c);
        },
        () => {
          if (alive) setFailures((n) => n + 1);
        },
      );
    };
    if (loaded === undefined) {
      // Reserve space for the first 200 ms without showing or announcing text (docs/design/feedback.md).
      const timer = setTimeout(() => setShown(true), 200);
      onCleanup(() => clearTimeout(timer));
      attempt();
    }
    return (
      <Switch fallback={
        <p class="muted lazy-loading" role="status" data-testid={shown() ? "lazy-loading" : undefined}>
          {shown() ? (
            <>
              {`Loading ${label}…`}
              {cancel ? (
                <>
                  {" "}
                  <button type="button" class="tool" data-testid="lazy-cancel" onClick={cancel}>
                    Cancel
                  </button>
                </>
              ) : null}
            </>
          ) : ""}
        </p>
      }>
        {/* Called as Solid's createComponent does (untracked, the same props
            object): `Dynamic` and a props spread would pull more of the
            runtime into the first-load bundle than these panels weigh. */}
        <Match when={component()}>{(c) => untrack(() => c()(props))}</Match>
        <Match when={failures() > 0}>
          <p ref={() => onFailure?.()} class="notice error lazy-error" role="alert" data-testid="lazy-error">
            {loadError?.(props) ?? `Could not load ${label}.`}{" "}
            <button type="button" class="tool" data-testid="lazy-retry" onClick={attempt}>
              Retry
            </button>
            {cancel ? (
              <>
                {" "}
                <button type="button" class="tool" data-testid="lazy-cancel" onClick={cancel}>
                  Cancel
                </button>
              </>
            ) : null}
            {failures() > 1 ? (
              <>
                {" "}The web UI may have been updated.{" "}
                <button type="button" class="tool" data-testid="lazy-reload" onClick={() => location.reload()}>
                  Reload
                </button>
              </>
            ) : null}
          </p>
        </Match>
      </Switch>
    );
  };
  // From a pointer over or focus on the control that opens it: no "Loading …" frame then.
  panel.preload = (): void => void get().catch(() => undefined);
  return panel;
}
