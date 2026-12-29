// How to sign in, shown by the header's "Not signed in" chip (`SignedIn.tsx`).
// Loaded for sign-in help and link previews.
import { createSignal, type JSX } from "solid-js";
import { PROTOCOL } from "../api/client";
import type { Welcome } from "../api/types";
import { writeClipboard } from "../egress";
import "../styles/sign-in-help.css";

export const SIGN_IN_COMMAND = "board web --as <your human agent>";

export async function previewAgent(token: string) {
  const response = await fetch("/api/v1/hello", {
    headers: { Authorization: `Bearer ${token}`, "Board-Protocol": PROTOCOL, "Board-Client": "web" }, cache: "no-store", credentials: "omit" });
  if (response.status === 401) return false;
  if (!response.ok) throw new Error("Sign-in check failed");
  const { agent, protocol } = await response.json() as Welcome;
  if (typeof protocol !== "number") throw new Error("Invalid sign-in reply");
  return agent?.kind === "human" ? agent : false;
}
export default function SignInHelp(): JSX.Element {
  const [copied, setCopied] = createSignal<string | null>(null);
  const copy = (): void => {
    writeClipboard(SIGN_IN_COMMAND).then(
      () => setCopied("Copied."),
      () => setCopied("Select the command to copy it."),
    );
  };
  return (
    <>
      <p>This tab doesn't know who you are, so it can't show what waits on you or let you answer.</p>
      <p>Run this in a terminal, with your human agent's name, then open the link it prints:</p>
      <div class="sign-in-command">
        <code data-testid="sign-in-command">{SIGN_IN_COMMAND}</code>
        <button type="button" class="tool" data-testid="sign-in-copy" onClick={copy}>
          Copy
        </button>
      </div>
      <p class="muted" role="status" data-testid="sign-in-copied">
        {copied() ?? ""}
      </p>
    </>
  );
}
