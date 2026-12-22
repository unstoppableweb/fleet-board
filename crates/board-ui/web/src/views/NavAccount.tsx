import { Show, type JSX } from "solid-js";
import { askForDropMessage, setDropMessage } from "../settings";
import { navigationMenu } from "../ui/dismiss";
import { PreferencesIcon, SignInIcon } from "../ui/icons";
import { lazyPanel } from "./lazy";

const SignInHelp = lazyPanel(() => import("./SignInHelp").then((module) => module.default), "how to sign in");

export function SettingsMenu(): JSX.Element {
  const menu = navigationMenu();
  return (
    <div class="nav-footer" ref={menu.ref} onKeyDown={menu.keydown}>
      <button
        type="button"
        class="nav-row"
        data-testid="settings-toggle"
        aria-expanded={menu.open()}
        aria-controls="settings-menu"
        onClick={menu.toggle}
      >
        <PreferencesIcon />Preferences
      </button>
      <Show when={menu.open()}>
        <div class="settings-menu" id="settings-menu" role="group" aria-label="Preferences" data-testid="settings-menu">
          <label class="setting">
            <input
              type="checkbox"
              data-testid="setting-drop-message"
              checked={askForDropMessage()}
              onChange={(e) => setDropMessage(e.currentTarget.checked)}
            />
            <span>Ask for a message when I move a card to another column</span>
          </label>
        </div>
      </Show>
    </div>
  );
}

export function SignedOut(props: { reconnecting: boolean }): JSX.Element {
  return (
    <Show when={props.reconnecting} fallback={<NotSignedIn />}>
      <span class="nav-row signed-out" data-testid="signed-out" data-state="reconnecting" role="status" title="Waiting for the daemon to say who this tab is signed in as">
        Reconnecting…
      </span>
    </Show>
  );
}

function NotSignedIn(): JSX.Element {
  const menu = navigationMenu();
  return (
    <div ref={menu.ref} onKeyDown={menu.keydown}>
      <button
        type="button"
        class="nav-row signed-out"
        data-testid="signed-out"
        data-state="signed-out"
        aria-expanded={menu.open()}
        aria-controls="sign-in-panel"
        onClick={menu.toggle}
      >
        <SignInIcon />Not signed in
      </button>
      <Show when={menu.open()}>
        <div
          class="settings-menu sign-in-menu"
          id="sign-in-panel"
          role="dialog"
          aria-label="Sign in"
          data-testid="sign-in-panel"
        >
          <SignInHelp />
        </div>
      </Show>
    </div>
  );
}
