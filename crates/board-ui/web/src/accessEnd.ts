import type { BoardId, Rpc } from "./api/types";

export const ACCESS_END_NOTICE = "A board is no longer available to you. Reload the page to continue.";
export const BOARD_ACCESS_ENDED = "board_access_ended";

let showNotice: () => void;
let delayReload = false;
/** Each client owns its RPC function. Only the active hosted client can end access. */
export let hostedRpc: Rpc | false | null | undefined;
export const setHostedRpc = (rpc?: typeof hostedRpc, accessSignals = false) => {
  hostedRpc = rpc;
  delayReload = accessSignals;
};
export const setAccessEndView = (show: () => void) => { showNotice = show; };

export const shownBoards = new WeakMap<Rpc, Set<BoardId>>();

export function reloadOnAccessEnd(rpc: Rpc): void {
  if (rpc !== hostedRpc) return;
  const delayed = delayReload;
  showNotice();
  try {
    const now = Date.now();
    if (now - +sessionStorage.boardAccessEnd < 60_000) return;
    sessionStorage.boardAccessEnd = String(now);
    sessionStorage.boardAccessEndPending = "1";
    if (delayed) setTimeout(() => location.reload(), Math.random() * 3_000);
    else location.reload();
  } catch {
    // Show the notice if the tab does not record the reload.
  }
}

/** Show the notice one time, after the new page checks the session with the server. */
export function showAccessEndAfterHello(signedIn: boolean): boolean {
  let pending = false;
  try {
    pending = sessionStorage.boardAccessEndPending === "1";
    if (pending) sessionStorage.removeItem("boardAccessEndPending");
  } catch { /* Storage is optional. */ }
  if (pending && signedIn) showNotice();
  return pending && signedIn;
}
