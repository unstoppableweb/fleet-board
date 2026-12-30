import type { ItemCard } from "../api/types";

export type ClearWaitTarget = { wait?: string; version?: number; force?: true };

export function waitClearAction(
  row: ItemCard | undefined,
  self: string | null,
  features: readonly string[] | undefined,
  clear: (target: ClearWaitTarget, verb?: "withdraw") => void,
  confirm: ((apply: () => void) => void) | undefined,
): { label: string; run: () => void } | undefined {
  if (!row?.waiting_on || !self) return;
  const multi = features?.includes("wait.multi");
  const wait = multi || features?.includes("wait.identity") ? row.wait_id : undefined;
  if (multi && !wait) return;
  const target = { wait, version: row.version };
  if (row.waiting_on.id === self) return { label: "Clear", run: () => clear(target) };
  if (row.waiting_by?.id === self) return { label: "Withdraw", run: () => clear(target, "withdraw") };
  if (confirm && wait && features?.includes("wait.guard")) {
    return { label: "Clear…", run: () => confirm(() => clear({ ...target, force: true })) };
  }
}
