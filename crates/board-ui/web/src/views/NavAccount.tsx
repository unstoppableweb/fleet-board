import { createEffect, createSignal, Show, type JSX } from "solid-js";
import { askForDropMessage, setDropMessage } from "../settings";
import { dismissOutside } from "../ui/dismiss";

export function SettingsMenu(): JSX.Element {
  const [open, setOpen] = createSignal(false);
  let root: HTMLDivElement | undefined;
  let toggle: HTMLButtonElement | undefined;
  createEffect(() => {
    if (!open()) return;
    dismissOutside(root, () => setOpen(false));
  });
  return (
    <div
      class="settings"
      ref={root}
      onKeyDown={(e) => {
        if (e.key === "Escape" && open()) {
          e.preventDefault();
          e.stopPropagation();
          setOpen(false);
          toggle?.focus();
        }
      }}
    >
      <button
        ref={toggle}
        type="button"
        class="tool"
        data-testid="settings-toggle"
        aria-expanded={open()}
        aria-controls="settings-menu"
        onClick={() => setOpen(!open())}
      >
        Preferences
      </button>
      <Show when={open()}>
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
