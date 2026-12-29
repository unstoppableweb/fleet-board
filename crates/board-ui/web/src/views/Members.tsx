// The board's Members panel (phase 14): `list_members` rows with the role
// chip (phase 10), a presence dot and "active" / "last seen …", active first.
// Presence follows the session's cache, so frames re-order the loaded rows.
// A member's push reach (`delivery`) shows as a mark before
// the status, in the row's free space, so it never moves the name or the
// status.
import { createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import { Button } from "../ui/Button";
import type { EventEnvelope, Member, Rpc } from "../api/types";
import { MembersList } from "../store/members";
import { byPresence } from "../store/presence";
import { minuteNow } from "./clock";
import { redactText } from "../safeLinks";
import { delegateText, PresenceDot, presenceText, type PresenceUi } from "./Presence";
import { DeliveryMark } from "./DeliveryMark";
import "./panelStyles";
import "./members.css";

/** The loaded members, active first, re-ordered as presence frames change it (the daemon's order without presence). */
export function presenceOrder(list: MembersList, ui: PresenceUi | null): Member[] {
  const loaded = list.rows;
  if (!ui) return loaded;
  const byId = new Map(loaded.map((member) => [member.agent.id, member]));
  return byPresence(
    loaded.map((member) => ({ id: member.agent.id, name: member.agent.name, member })),
    (id) => ui.get(id) ?? byId.get(id)?.agent.presence,
  ).map((row) => row.member);
}

/** "active" / "last seen …", and whose delegate it is (a name: shown with no sign-in token). */
export function memberStatus(member: Member, ui: PresenceUi | null): string {
  const presence = ui?.get(member.agent.id) ?? member.agent.presence;
  return redactText([presence ? presenceText(presence, minuteNow()) : null, delegateText(member.parent)].filter((part) => part !== null).join(" · "));
}

export function MembersPanel(props: {
  rpc: Rpc;
  boardId: string;
  presence: PresenceUi | null;
  /** Subscribes to the board stream's events; returns the unsubscribe. */
  tap: (fn: (event: EventEnvelope) => void) => () => void;
  /** Subscribes to the board view's reloads; returns the unsubscribe. */
  onReload: (fn: () => void) => () => void;
  close: () => void;
  onUnauthorized: () => void;
}): JSX.Element {
  const list = new MembersList(props.rpc, props.boardId);
  const [tick, setTick] = createSignal(0, { equals: false });
  const offList = list.subscribe(() => setTick(0));
  const offTap = props.tap((event) => list.applyEvent(event));
  const fail = (error: unknown): void => {
    if (typeof error === "object" && error !== null && (error as { code?: unknown }).code === "unauthorized") props.onUnauthorized();
  };
  // A reload may follow a reset that rewound seqs in the same store: the list starts over.
  const offReload = props.onReload(() => void list.reset().catch(fail));
  void list.load().catch(fail);
  onCleanup(() => {
    offList();
    offTap();
    offReload();
  });

  const rows = (): Member[] => {
    tick();
    return presenceOrder(list, props.presence);
  };
  const state = (): { loading: boolean; error: boolean; more: boolean } => {
    tick();
    return { loading: list.loading, error: list.error, more: list.more };
  };
  const status = (member: Member): string => memberStatus(member, props.presence);

  return (
    <aside class="panel" id="members-panel" data-testid="members-panel" aria-labelledby="members-title">
      <header class="panel-head">
        <h2 id="members-title">Members</h2>
        <span class="spacer" />
        <button type="button" class="tool" aria-label="Close members" data-testid="members-close" onClick={() => props.close()}>
          Close
        </button>
      </header>
      <div class="panel-body">
        <Show when={rows().length > 0} fallback={<Show when={!state().error}><p class="muted">{state().loading ? "Loading…" : "No members yet."}</p></Show>}>
          <ol class="members" data-testid="members-list">
            <For each={rows()}>
              {(member) => (
                <li class="member-row" data-testid="member-row" data-agent={member.agent.id} data-name={redactText(member.agent.name)}>
                  <PresenceDot ui={props.presence} agent={member.agent} />
                  <span class="member-name">{redactText(`@${member.agent.name}`)}</span>
                  <Show when={member.role === "admin" || member.role === "member"}>
                    <span class="role-chip" data-testid="member-role" data-role={member.role}>
                      {member.role}
                    </span>
                  </Show>
                  <span class="spacer" />
                  <DeliveryMark delivery={member.delivery} />
                  <span class="member-status" data-testid="member-status">
                    {status(member)}
                  </span>
                </li>
              )}
            </For>
          </ol>
        </Show>
        <Show when={state().error}>
          <p class="notice error page-error" role="alert" data-testid="members-error">
            <span>Could not load the members.</span>
            <Button variant="secondary" size="sm" disabled={state().loading} onClick={() => void list.retry().catch(fail)}>
              Retry
            </Button>
          </p>
        </Show>
        <Show when={state().more && !state().error}>
          <Button variant="secondary" size="sm" class="more" testid="members-more" disabled={state().loading} onClick={() => void list.loadMore().catch(fail)}>
            {state().loading ? "Loading…" : "More"}
          </Button>
        </Show>
      </div>
    </aside>
  );
}
