import { Show, type JSX } from "solid-js";
import { askForDropMessage, setDropMessage } from "../settings";
import { navigationMenu } from "../ui/dismiss";

export function SettingsMenu(): JSX.Element {
  const menu = navigationMenu();
  return (
    <div class="settings" ref={menu.ref} onKeyDown={menu.keydown}>
      <button
        type="button"
        class="tool"
        data-testid="settings-toggle"
        aria-expanded={menu.open()}
        aria-controls="settings-menu"
        onClick={menu.toggle}
      >
        Preferences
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
