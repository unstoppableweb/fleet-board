import { kindOfId, type ItemDetail, type MessageRef } from "../api/types";
import { boardHash, itemHash } from "../route";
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
    const request = signal && typeof AbortSignal.any === "function"
      ? AbortSignal.any([signal, controller.signal])
      : signal ?? controller.signal;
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
    } catch {
      // Keep the link by board ID when the board lookup fails.
    }
    // The item's detail panel, over its board's view of its kind.
    if (stale()) return null;
    if (found) return { href: itemHash(slug, kind, found.number), label: `${slug}#${found.number}`, title };
    return { href: boardHash(slug, kind), label: slug };
  }

  return { senderName, refLink };
}
