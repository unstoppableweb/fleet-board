// The "description edited" diff (loaded lazily with `diff.ts`, `lazy.tsx`):
// one description revision against the previous one, read on demand, with
// the purge action.
import { createSignal, For, Match, onCleanup, Show, Switch, type JSX } from "solid-js";
import { isApiError } from "../api/client";
import { foldDiff, lineDiff, type DiffLine, type DiffSkip } from "../diff";
import type { RevisionSource } from "./Activity";
import { redactText } from "../safeLinks";
import "./panelStyles";

/**
 * The diff of one description revision against the previous one, read on
 * demand, with a purge action (two steps). A purged revision is gone:
 * `not_found` says so.
 */
export function RevisionDiff(props: {
  source: RevisionSource;
  revision: number;
  close: () => void;
  /** Runs the purge with the panel's write rules (busy flag, error notice). */
  purge: (run: () => Promise<void>, busy: (value: boolean) => void) => Promise<boolean>;
  /** Whether to offer the purge (hidden for a known non-member). */
  canPurge: boolean;
  /** Restores this revision's text as a new revision (Linear's "restore this version"); absent: not offered. */
  restore?: ((text: string, busy: (value: boolean) => void) => Promise<boolean>) | undefined;
  /** The description as held now: restore is offered only for other text. */
  current?: () => string;
  frozen: boolean;
}): JSX.Element {
  type State = { s: "loading" } | { s: "error"; gone: boolean } | { s: "ready"; lines: Array<DiffLine | DiffSkip>; changed: boolean; hidden: boolean; text: string };
  const [state, setState] = createSignal<State>({ s: "loading" });
  const [confirming, setConfirming] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [purged, setPurged] = createSignal(false);
  let alive = true;
  onCleanup(() => (alive = false));
  const load = (): void => {
    setState({ s: "loading" });
    props.source.descriptionRevision(props.revision).then(
      (found) => {
        if (!alive) return;
        // Diffed as shown (PR #106 gate): a token wrapped across two lines
        // is redacted whole before the texts are split into rows; the raw
        // text stays for the restore. Redaction is deterministic, so an
        // unchanged line stays equal.
        const diff = lineDiff(redactText(found.previous), redactText(found.text));
        const changed = diff.some((line) => line.op !== " ");
        // The raw texts differ though the shown ones don't: only a hidden token changed (Opus N1).
        // Compared with line endings unified, as the diff reads them: a CRLF-to-LF change is no change (PR #127 review run 1).
        const unified = (text: string): string => text.replace(/\r\n?/g, "\n");
        const hidden = !changed && unified(found.previous) !== unified(found.text);
        setState({ s: "ready", lines: foldDiff(diff), changed, hidden, text: found.text });
      },
      (error: unknown) => {
        if (alive) setState({ s: "error", gone: isApiError(error) && error.code === "not_found" });
      },
    );
  };
  load();
  const [restoring, setRestoring] = createSignal(false);
  const [restored, setRestored] = createSignal(false);
  /** This revision's text, when it is not the description now (so restoring would change it). */
  const restorable = (): string | null => {
    const now = state();
    if (now.s !== "ready" || props.restore === undefined) return null;
    return props.current?.() === now.text ? null : now.text;
  };
  const restore = (): void => {
    const text = restorable();
    if (text === null || props.restore === undefined) return;
    void props.restore(text, setRestoring).then((ok) => {
      if (alive && ok) setRestored(true);
    });
  };
  const purge = (): void => {
    void props.purge(() => props.source.purgeDescriptionRevisions(), setBusy).then((ok) => {
      if (!alive) return;
      setConfirming(false);
      if (ok) setPurged(true);
    });
  };
  return (
    <div class="revision-diff" data-testid="revision-diff" data-revision={props.revision}>
      <div class="revision-head">
        <span>Revision {props.revision}</span>
        <span class="spacer" />
        <button type="button" class="tool" data-testid="revision-close" onClick={() => props.close()}>
          Hide
        </button>
      </div>
      <Switch>
        <Match when={state().s === "loading"}>
          <p class="muted">Loading…</p>
        </Match>
        <Match when={state().s === "error" && state()}>
          {(failed) => (
            <p class="muted" data-testid="revision-error">
              {(failed() as { gone: boolean }).gone ? "This revision is no longer kept." : "Could not load this revision."}{" "}
              <Show when={!(failed() as { gone: boolean }).gone}>
                <button type="button" class="tool" onClick={load}>
                  Retry
                </button>
              </Show>
            </p>
          )}
        </Match>
        <Match when={state().s === "ready" && state()}>
          {(ready) => {
            const r = ready() as { lines: Array<DiffLine | DiffSkip>; changed: boolean; hidden: boolean };
            return (
              <Show
                when={r.changed}
                fallback={
                  <p class="muted" data-testid="diff-unchanged" data-hidden={r.hidden ? "true" : "false"}>
                    {r.hidden ? "Only a hidden sign-in token changed." : "No text changed."}
                  </p>
                }
              >
                <pre class="diff" data-testid="diff">
                  <For each={r.lines}>
                    {(line) =>
                      line.op === "skip" ? (
                        <span class="diff-skip">{`… ${(line as DiffSkip).count} unchanged line${(line as DiffSkip).count === 1 ? "" : "s"}`}</span>
                      ) : (
                        <span class="diff-line" data-op={line.op === "+" ? "add" : line.op === "-" ? "del" : "same"} data-testid="diff-line">
                          {`${line.op === "+" ? "+" : line.op === "-" ? "−" : " "} ${redactText((line as DiffLine).text)}`}
                        </span>
                      )
                    }
                  </For>
                </pre>
              </Show>
            );
          }}
        </Match>
      </Switch>
      <Show when={restored() || restorable() !== null}>
        <div class="revision-actions">
          <Show
            when={!restored()}
            fallback={
              <span class="muted" role="status" data-testid="revision-restored">
                Restored as the current description.
              </span>
            }
          >
            <button type="button" class="tool" data-testid="revision-restore" disabled={restoring() || props.frozen} onClick={restore}>
              {restoring() ? "Restoring…" : "Restore this version"}
            </button>
          </Show>
        </div>
      </Show>
      <Show when={props.canPurge}>
        <div class="revision-actions">
          <Show
            when={!purged()}
            fallback={
              <span class="muted" role="status" data-testid="revisions-purged">
                Older revisions purged.
              </span>
            }
          >
            <Show
              when={confirming()}
              fallback={
                <button type="button" class="tool" data-testid="revisions-purge" disabled={props.frozen} onClick={() => setConfirming(true)}>
                  Purge older revisions…
                </button>
              }
            >
              <span>Remove every stored revision but the current text?</span>
              <button type="button" class="primary danger" data-testid="revisions-purge-confirm" disabled={busy() || props.frozen} onClick={purge}>
                {busy() ? "Purging…" : "Purge"}
              </button>
              <button type="button" class="tool" disabled={busy()} onClick={() => setConfirming(false)}>
                Cancel
              </button>
            </Show>
          </Show>
        </div>
      </Show>
    </div>
  );
}


export default RevisionDiff;
