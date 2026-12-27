import { anySignal, isApiError } from "../api/client";
import { kindOfId, type ItemDetail, type Message, type MessageId, type MessageRef } from "../api/types";
import { boardHash, itemHash, parseRoute } from "../route";
import type { InboxController } from "./inboxController";

/** The board link of a message's `ref`. */
interface RefLink {
  href: string;
  label: string;
  title?: string;
}

const sessions = new WeakMap<InboxController, ReturnType<typeof createDetails>>();

export function inboxDetails(controller: InboxController) {
  let details = sessions.get(controller);
  if (!details) {
    details = createDetails(controller);
    sessions.set(controller, details);
  }
  return details;
}

function createDetails(controller: InboxController) {
  const names = new Map<string, string | undefined>();
  const deniedBoards = new Set<string>();

  function senderName(sender: string): string | undefined {
    if (sender === "system") return sender;
    if (names.has(sender) || controller.isDisposed) return names.get(sender);
    names.set(sender, undefined);
    const finish = (name: string) => {
      if (controller.isDisposed) return;
      names.set(sender, name);
      controller.store.changed();
    };
    controller.call("get_agent", { agent: sender }).then(
      (result) => finish(`@${result.agent.name}`),
      () => finish(sender),
    );
    return undefined;
  }

  /** Resolve a message link and its current item title for this open. */
  async function refLink(ref: MessageRef | undefined, signal?: AbortSignal): Promise<RefLink | null> {
    const startEpoch = controller.accessEpoch;
    const request = anySignal(signal, controller.signal);
    const stale = () => request.aborted || controller.isDisposed || startEpoch !== controller.accessEpoch;
    if (stale()) return null;
    const item = ref?.item;
    const kind = (item && kindOfId(item)) || "task";
    // The item is read by its stable id and linked on the board it is on now:
    // a task moved since the message (phase 17) is on another board, with
    // that board's number, so the message's board never names it.
    let found: ItemDetail | undefined;
    if (item) {
      try {
        found = (await controller.call("get_item", { item }, request)).item;
      } catch {
        // The item is gone: the message's board is still worth a link.
      }
    }
    const home = found?.board_id ?? ref?.board;
    if (!home || stale()) return null;
    let slug = home;
    let title: string | undefined;
    try {
      slug = (await controller.call("get_board", { board: home }, request)).board.slug;
      title = found?.title;
    } catch (error) {
      // Keep the link by board ID when the board lookup fails.
      if (!stale() && isApiError(error) && (error.code === "not_found" || error.code === "forbidden")) deniedBoards.add(home);
    }
    // The item's detail panel, over its board's view of its kind.
    if (stale()) return null;
    const addr = typeof location !== "undefined" && slug && parseRoute(location.hash)?.slug === slug ? slug : home;
    return found ? { href: itemHash(addr, kind, found.number), label: `${slug}#${found.number}`, title } : { href: boardHash(addr, kind), label: slug };
  }

  /** The full message, once `open` has read it. */
  function message(id: MessageId): Message | undefined {
    if (!controller.store.isRemoved(id)) return controller.bodies.get(id);
  }

  /** Opens a message: `read_messages` returns it whole and marks it read. */
  async function open(id: MessageId): Promise<Message | undefined> {
    if (controller.isDisposed) return undefined;
    const accessEpoch = controller.accessEpoch;
    const result = await controller.call("read_messages", { ids: [id] }).catch((error: unknown) => {
      if (accessEpoch === controller.accessEpoch && isMissingOrDenied(error) && controller.bodies.delete(id)) controller.store.changed();
      throw error;
    });
    if (controller.isDisposed || accessEpoch !== controller.accessEpoch) return undefined;
    const message = result.messages.find((m) => m.id === id);
    if (message && !controller.store.isRemoved(id)) controller.bodies.set(id, message);
    else controller.bodies.delete(id);
    // `inbox_cursor` is present only when the read changed something: an
    // already read message is not counted down again.
    if (result.inbox_cursor !== undefined) {
      const newly = result.messages.filter((m) => !controller.store.isRead(m.id)).map((m) => m.id);
      controller.store.markRead(newly, message?.read_at ?? controller.now());
    }
    controller.store.changed();
    return message;
  }

  /** "Mark all read": `mark_read { all: true }`. */
  async function markAllRead(): Promise<void> {
    if (controller.isDisposed) return;
    const epoch = controller.snapshotEpoch;
    const result = await controller.call("mark_read", { all: true });
    if (epoch !== controller.snapshotEpoch) return;
    controller.store.markRead(result.ids, controller.now());
  }

  return { senderName, refLink, message, open, markAllRead, deniedBoards };
}

function isMissingOrDenied(error: unknown): boolean {
  return isApiError(error) && (error.code === "forbidden" || error.code === "not_found" || error.code === "unauthorized");
}
