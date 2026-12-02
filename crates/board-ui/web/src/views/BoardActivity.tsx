// The board activity panel (loaded lazily with its feed, `lazy.tsx`): the
// board's recent activity, newest first, with a kind filter and paging.
import { createEffect, createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import { isApiError } from "../api/client";
import type { ActivityKind, EventEnvelope, ItemKind, Rpc, StatusCategory } from "../api/types";
import { describeEvent, withoutSubscriberPairs, type Described } from "../history";
import { ACTIVITY_FILTERS, ActivityFeed, eventItemId, itemLink } from "../store/activity";
import { MoreRows, Row, type PartContext } from "./Activity";
import { ago } from "./Inbox";
import { Markdown } from "./Markdown";
import { markdownText } from "../markdown";
import { redactText } from "../safeLinks";
import "./panelStyles";

const EXCERPT = 280;

/**
 * A plain-text excerpt of a Markdown body: the text the body shows once
 * rendered (`markdownText`, redacted as the renderer redacts it), not its
 * source, so a token the renderer hides is hidden here too.
 * Redacted again once flat, and before the cut, so the cut never splits a
 * token.
 */
function excerpt(body: string): string {
  const flat = redactText(markdownText(body).replace(/\s+/g, " ").trim());
  return flat.length > EXCERPT ? `${flat.slice(0, EXCERPT - 1)}…` : flat;
}

/**
 * The board's recent activity (`activity`), newest first, with a kind
 * filter and "Older" paging; live from the board stream, read again after
 * a board reload. Same placement as the inbox and instructions panels.
 */
export function BoardActivityPanel(props: {
  rpc: Rpc;
  /** The board's `brd_…` id. */
  boardId: string;
  slug: () => string;
  /** The board view's kind (links to related items stay in it). */
  kind: ItemKind;
  status: (id: string) => { name: string; category: StatusCategory } | undefined;
  tap: (fn: (event: EventEnvelope) => void) => () => void;
  onReload: (fn: () => void) => () => void;
  close: () => void;
  onUnauthorized: () => void;
  /** The daemon's manifest features: a filter needing one it lacks is not offered. */
  features?: readonly string[];
  /** Whether the daemon has the `attachments` feature (the Files filter). */
  attachments?: boolean;
  /** Other boards' slugs (links to related tasks there). */
  boardSlug?: (board: string) => string | undefined;
}): JSX.Element {
  const feed = new ActivityFeed(props.rpc, props.boardId);
  const filters = ACTIVITY_FILTERS.filter((filter) => filter.kind !== "attachments" || props.attachments === true);
  const [tick, setTick] = createSignal(0, { equals: false });
  const [now, setNow] = createSignal(Date.now());
  const track = (): void => void tick();
  const offFeed = feed.subscribe(() => setTick(0));
  const offTap = props.tap((event) => feed.applyEvent(event));
  const offReload = props.onReload(() => void feed.reload());
  const timer = setInterval(() => setNow(Date.now()), 30_000);
  onCleanup(() => {
    offFeed();
    offTap();
    offReload();
    clearInterval(timer);
    feed.dispose();
  });
  void feed.load();
  createEffect(() => {
    track();
    if (isApiError(feed.error) && feed.error.code === "unauthorized") props.onUnauthorized();
  });

  const items = (): EventEnvelope[] => {
    track();
    // A subscription with its level shows once (its write's `subscribers_changed` is left out).
    return withoutSubscriberPairs(feed.items);
  };
  const kinds = (): readonly ActivityKind[] => {
    track();
    return feed.kinds;
  };
  const toggle = (kind: ActivityKind): void => {
    const current = feed.kinds;
    void feed.setKinds(current.includes(kind) ? current.filter((k) => k !== kind) : [...current, kind]);
  };
  const ctx: PartContext = { slug: props.slug, boardId: () => props.boardId, ...(props.boardSlug ? { boardSlug: props.boardSlug } : {}) };
  const describe = (event: EventEnvelope): Described => describeEvent(event, { status: props.status }, props.kind);

  return (
    <aside class="panel" id="activity-panel" data-testid="activity-panel" aria-labelledby="activity-title">
      <header class="panel-head">
        <h2 id="activity-title">Activity</h2>
        <span class="spacer" />
        <button type="button" class="tool" aria-label="Close activity" data-testid="activity-close" onClick={() => props.close()}>
          Close
        </button>
      </header>
      <div class="activity-filters" role="group" aria-label="Show" data-testid="activity-filters">
        <button type="button" class="filter-chip" data-testid="activity-filter" data-kind="all" aria-pressed={kinds().length === 0} onClick={() => void feed.setKinds([])}>
          All
        </button>
        <For each={filters.filter((filter) => filter.feature === undefined || (props.features ?? []).includes(filter.feature))}>
          {(filter) => (
            <button type="button" class="filter-chip" data-testid="activity-filter" data-kind={filter.kind} aria-pressed={kinds().includes(filter.kind)} onClick={() => toggle(filter.kind)}>
              {filter.label}
            </button>
          )}
        </For>
      </div>
      <div class="panel-body" data-testid="activity-body" data-loaded={(track(), feed.loaded) ? "true" : "false"}>
        <Show
          when={items().length > 0}
          fallback={
            <Show when={(track(), feed.error === null)}>
              <p class="muted" data-testid="activity-empty">
                {(track(), feed.loaded) ? "No activity yet." : "Loading…"}
              </p>
            </Show>
          }
        >
          <ol class="history activity-list" data-testid="activity-list">
            <For each={items()}>
              {(event) => {
                const described = describe(event);
                const id = eventItemId(event);
                const info = () => {
                  track();
                  return id === undefined ? undefined : feed.item(id);
                };
                createEffect(() => {
                  if (id !== undefined && info() === undefined) feed.resolve(id);
                });
                return (
                  <li class="history-entry activity-entry" data-testid="activity-entry" data-kind={event.kind} data-seq={event.seq} data-item={id} data-scope={id === undefined ? "board" : "item"}>
                    <div class="activity-item">
                      <Show when={id !== undefined} fallback={<span data-testid="activity-board">the board</span>}>
                        <Show when={info()} fallback={<span class="muted">an item</span>}>
                          {(found) => (
                            <Show when={!found().gone} fallback={<span class="muted">a deleted item</span>}>
                              {/* A task moved to another board links there (phase 17). */}
                              <a href={itemLink(found(), props.boardId, props.slug()).href} data-testid="activity-item">
                                {redactText(itemLink(found(), props.boardId, props.slug()).label)}
                              </a>
                            </Show>
                          )}
                        </Show>
                      </Show>
                      <span class="spacer" />
                      <time dateTime={new Date(event.at).toISOString()}>{ago(event.at, now())}</time>
                    </div>
                    <div class="history-line">
                      <Show when={!described.actorless}>
                        <span class="history-actor">
                          {redactText(event.actor_name || "administrator")}
                          {event.via === "local_admin" ? " (as local admin)" : ""}
                        </span>{" "}
                      </Show>
                      <span class="history-text">
                        <Row parts={described.rows[0] ?? []} ctx={ctx} />
                      </span>
                    </div>
                    <MoreRows described={described} ctx={ctx} />
                    <Show when={described.comment}>
                      {(comment) => (
                        <p class="activity-comment" data-testid="activity-comment">
                          {excerpt(comment().body)}
                        </p>
                      )}
                    </Show>
                    {/* A wait's question, excerpted like a comment's body: a text node. */}
                    <Show when={described.question}>
                      {(question) => (
                        <p class="activity-comment" data-testid="activity-question">
                          {excerpt(question())}
                        </p>
                      )}
                    </Show>
                    <Show when={described.message}>{(message) => <Markdown text={message()} class="history-message" testid="history-message" />}</Show>
                  </li>
                );
              }}
            </For>
          </ol>
        </Show>
        <Show
          when={(track(), feed.error !== null)}
          fallback={
            <Show when={(track(), feed.more)}>
              <button type="button" class="tool more" data-testid="activity-more" disabled={(track(), feed.loading)} onClick={() => void feed.loadMore()}>
                {(track(), feed.loading) ? "Loading…" : "Older"}
              </button>
            </Show>
          }
        >
          <p class="notice error page-error" role="alert" data-testid="activity-error">
            <span>Could not load the activity.</span>
            <button type="button" class="tool" data-testid="activity-error-retry" disabled={(track(), feed.loading)} onClick={() => void feed.retry()}>
              Retry
            </button>
          </p>
        </Show>
      </div>
    </aside>
  );
}

export default BoardActivityPanel;
