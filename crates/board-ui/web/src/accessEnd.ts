import { replaceAddress, replaceHash } from "./egress";
import { pathOf } from "./route";
import type { Rpc } from "./api/types";

export const ACCESS_END_NOTICE = "A board is no longer available to you. Reload the page to continue.";

let showNotice: () => void;
/** Each client owns its RPC function. Only the active hosted client can end access. */
export let hostedRpc: Rpc | false | null | undefined;
export function setHostedRpc(rpc?: typeof hostedRpc): void {
  hostedRpc = rpc;
  if (rpc || history.state?.boardAccessEnd) addEventListener("popstate", stripSearch);
  if (rpc) addEventListener("storage", onAccessEndMark);
  else removeEventListener("storage", onAccessEndMark);
}

function onAccessEndMark(event: StorageEvent): void {
  try {
    if (hostedRpc && event.key === "boardAccessEnd" && event.newValue && event.storageArea === localStorage) reloadOnAccessEnd(hostedRpc);
  } catch { /* Storage can be unavailable. */ }
}

function stripSearch(): void {
  replaceHash(pathOf(location.hash));
}

export const setAccessEndView = (show: () => void) => { showNotice = show; };

export function reloadOnAccessEnd(rpc: Rpc, selfRemoval = false): void {
  if (rpc !== hostedRpc) return;
  showNotice();
  if (selfRemoval) {
    try { localStorage.setItem("boardAccessEnd", String(Date.now())); } catch { /* Storage is optional. */ }
  }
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

/** Show the notice one time, after the new page checks the session with the server. */
export function showAccessEndAfterHello(signedIn: boolean): boolean {
  if (!history.state?.boardAccessEnd) return false;
  if (signedIn) showNotice();
  try { replaceAddress(null); } catch { /* The page already shows the notice. */ }
  return signedIn;
}
