import { createResource } from "solid-js";
import { isApiError, type ApiClient } from "../api/client";
import type { BoardSummary } from "../api/types";

const pending = new WeakMap<object, Promise<BoardSummary[]>>();

export function allBoards(client: Pick<ApiClient, "rpc">, signal?: AbortSignal): Promise<BoardSummary[]> {
  if (signal) return list(client, signal);
  const current = pending.get(client);
  if (current) return current;
  const request = list(client).finally(() => pending.delete(client));
  pending.set(client, request);
  return request;
}

export function boardResource(props: { client: ApiClient; onUnauthorized: () => void }, enabled = () => true) {
  return createResource(enabled, async () => {
    try {
      return await allBoards(props.client);
    } catch (error) {
      if (isApiError(error) && error.code === "unauthorized") props.onUnauthorized();
      throw error;
    }
  });
}

const MAX_PAGES = 20;

/**
 * Every board `list_boards` returns (the boards the viewer can read), in its
 * order: the picker, the unified view and the item panel's dependency board
 * select.
 */
async function list(client: Pick<ApiClient, "rpc">, signal?: AbortSignal): Promise<BoardSummary[]> {
  const boards: BoardSummary[] = [];
  let after: string | undefined;
  for (let page = 0; page < MAX_PAGES; page += 1) {
    signal?.throwIfAborted();
    const result = await client.rpc("list_boards", { limit: 500, after }, signal);
    boards.push(...result.items);
    if (!result.next) break;
    after = result.next;
  }
  return boards;
}
