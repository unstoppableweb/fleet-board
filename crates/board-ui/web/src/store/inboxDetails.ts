import { kindOfId, type MessageRef } from "../api/types";
import { boardHash, itemHash } from "../route";
import type { InboxController } from "./inboxController";

/** The board link of a message's `ref`. */
interface RefLink {
  href: string;
  label: string;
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
  const links = new Map<string, Promise<RefLink | null>>();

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

  /** The board link of a message's `ref` (`slug#n` for an item), or null without a board. */
  function refLink(ref: MessageRef | undefined): Promise<RefLink | null> {
    if (!ref?.board) return Promise.resolve(null);
    const key = `${ref.board} ${ref.item ?? ""}`;
    let link = links.get(key);
    if (!link) {
      link = resolveLink(ref.board, ref.item);
      links.set(key, link);
    }
    return link;
  }

  async function resolveLink(board: string, item: string | undefined): Promise<RefLink | null> {
    const kind = (item && kindOfId(item)) || "task";
    // The item is read by its stable id and linked on the board it is on now:
    // a task moved since the message (phase 17) is on another board, with
    // that board's number, so the message's board never names it.
    let found: { board_id?: string; number: number } | undefined;
    if (item) {
      try {
        found = (await controller.call("get_item", { item })).item;
      } catch {
        // The item is gone: the message's board is still worth a link.
      }
    }
    const home = found?.board_id ?? board;
    let slug = home;
    try {
      slug = (await controller.call("get_board", { board: home })).board.slug;
    } catch {
      // A deleted board, or no access: link by id; the board view says what happened.
    }
    // The item's detail panel, over its board's view of its kind.
    if (found) return { href: itemHash(slug, kind, found.number), label: `${slug}#${found.number}` };
    return { href: boardHash(slug, kind), label: slug };
  }

  return { senderName, refLink };
}
