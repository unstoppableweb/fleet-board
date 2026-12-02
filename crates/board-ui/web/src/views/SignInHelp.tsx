// How to sign in, shown by the header's "Not signed in" chip (`SignedIn.tsx`).
// Loaded lazily (`lazy.tsx`): a signed-in tab never needs it.
import { createSignal, type JSX } from "solid-js";
import { writeClipboard } from "../egress";

export const SIGN_IN_COMMAND = "board web --as <your human agent>";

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
