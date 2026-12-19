import { newIdempotencyKey } from "../api/client";
import type { ItemId, MutationAck, Rpc } from "../api/types";

export function writeFavorite(rpc: Rpc, item: ItemId, on: boolean): Promise<MutationAck> {
  return rpc(on ? "favorite" : "unfavorite", { item }, undefined, { idempotency_key: newIdempotencyKey() });
}
