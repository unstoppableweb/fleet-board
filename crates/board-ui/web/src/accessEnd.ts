import { replaceAddress } from "./egress";
import type { Rpc } from "./api/types";

export const ACCESS_END_NOTICE = "A board is no longer available to you. Reload the page to continue.";

let showNotice = (): void => {};
/** Each client owns its RPC function. Only the active hosted client can end access. */
export let hostedRpc: Rpc | false | null | undefined;
export const setHostedRpc = (rpc?: typeof hostedRpc) => hostedRpc = rpc;
export function setAccessEndView(show: () => void): void {
  showNotice = show;
}

export function reloadOnAccessEnd(rpc: Rpc): void {
  if (rpc !== hostedRpc) return;
  showNotice();
  try {
    const now = Date.now();
    if (now - +sessionStorage.boardAccessEnd < 60_000) return;
    replaceAddress({ boardAccessEnd: true }, "");
    sessionStorage.boardAccessEnd = String(now);
    location.reload();
  } catch {
    // Show the notice if the tab does not record the reload.
  }
}

/** Show the notice once, after the new page checks the session with the server. */
export function showAccessEndAfterHello(signedIn: boolean): boolean {
  if (!history.state?.boardAccessEnd) return false;
  if (signedIn) showNotice();
  try { replaceAddress(null); } catch { /* The page already shows the notice. */ }
  return signedIn;
}
