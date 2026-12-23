import { replaceAddress } from "./egress";

export const ACCESS_END_NOTICE = "A board is no longer available to you. Reload the page to continue.";

let showNotice: (() => void) | undefined;
export function setAccessEndView(show: () => void): void {
  showNotice = show;
}

export function reloadOnAccessEnd(known: boolean): void {
  if (!known || !showNotice || history.state?.boardAccessEnd) return;
  // The address can contain text from the board search.
  replaceAddress({ boardAccessEnd: true }, "");
  showNotice();
  try {
    const now = Date.now();
    if (!(now - Number(sessionStorage.boardAccessEnd) < 60_000)) {
      sessionStorage.boardAccessEnd = String(now);
      location.reload();
      return;
    }
  } catch {
    // Show the notice if the tab does not record the reload.
  }
  replaceAddress(null);
}

/** Show the notice once, after the new page checks the session with the server. */
export function showAccessEndAfterHello(signedIn: boolean): boolean {
  if (!history.state?.boardAccessEnd) return false;
  replaceAddress(null);
  if (signedIn) showNotice?.();
  return signedIn;
}
