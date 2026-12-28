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
import { isComposing, wrapTab } from "../ui/layers";

export interface LazyModal {
  cancel(): void;
  hidden?: boolean;
  restoreFocus?(): void;
}

/**
 * A component whose code is `load()`ed the first time it renders; later
 * renders use the loaded one at once. `label` names it in the placeholder
 * and the error ("Loading the board activity…"). `preload()` starts the load
 * early, so the first render has the component at once.
 */
export function lazyPanel<P extends object>(load: () => Promise<Component<P>>, label: string, onFailure?: () => void, loadError?: (props: P) => string | undefined, modal?: (props: P) => LazyModal): ((props: P) => JSX.Element) & { preload: () => void } {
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
    const m = modal?.(props);
    let box: HTMLDivElement | undefined;
    const dismiss = (): void => { m?.cancel(); m?.restoreFocus?.(); };
    if (m !== undefined) {
      const top = (): boolean => !document.querySelector(".modal-question");
      createEffect(() => {
        if (component() !== undefined || m.hidden) return;
        failures();
        if (top() && box && !box.contains(document.activeElement)) box.focus();
        const onKey = (e: KeyboardEvent): void => {
          if (isComposing(e) || !top()) return;
          if (e.key === "Escape") { e.preventDefault(); e.stopImmediatePropagation(); dismiss(); }
          else if (!box?.contains(document.activeElement)) { e.preventDefault(); e.stopImmediatePropagation(); box?.focus(); }
          else if (e.key === "Tab" && box) { e.stopImmediatePropagation(); wrapTab(e, box); }
          else if (e.key.length === 1 && !e.altKey && !e.ctrlKey && !e.metaKey) {
            if (e.key === " " && document.activeElement === box) e.preventDefault();
            e.stopImmediatePropagation();
          }
        };
        window.addEventListener("keydown", onKey, true);
        onCleanup(() => window.removeEventListener("keydown", onKey, true));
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
    const fallback = (
      <Switch fallback={
        <p class="muted lazy-loading" role="status" data-testid={shown() ? "lazy-loading" : undefined}>
          {shown() ? (
            <>
              {`Loading ${label}…`}
              {m ? <>{" "}<button type="button" class="tool" data-testid="lazy-cancel" onClick={dismiss}>Cancel</button></> : null}
            </>
          ) : ""}
        </p>
      }>
        <Match when={failures() > 0}>
          <p ref={() => onFailure?.()} class="notice error lazy-error" role="alert" data-testid="lazy-error">
            {loadError?.(props) ?? `Could not load ${label}.`}{" "}
            <button type="button" class="tool" data-testid="lazy-retry" onClick={attempt}>
              Retry
            </button>
            {m ? <>{" "}<button type="button" class="tool" data-testid="lazy-cancel" onClick={dismiss}>Cancel</button></> : null}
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
    return (
      <Switch fallback={m ? (
        <div class="dialog-backdrop" hidden={m.hidden} inert={m.hidden}>
          <div ref={box} tabindex="-1" class={shown() || failures() > 0 ? "dialog" : "sr-only"} role="dialog" aria-modal={m.hidden ? undefined : "true"} aria-label={label}>
            {fallback}
          </div>
        </div>
      ) : fallback}>
        {/* Called as Solid's createComponent does (untracked, the same props
            object): `Dynamic` and a props spread would pull more of the
            runtime into the first-load bundle than these panels weigh. */}
        <Match when={component()}>{(c) => untrack(() => c()(props))}</Match>
      </Switch>
    );
  };
  // From a pointer over or focus on the control that opens it: no "Loading …" frame then.
  panel.preload = (): void => void get().catch(() => undefined);
  return panel;
}
