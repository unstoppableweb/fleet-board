import { createSignal, onCleanup, Show, type JSX } from "solid-js";
import type { ItemId, Rpc } from "../api/types";
import { sessionFavorites, type Star } from "../store/favorites";
import { Button, IconButton } from "../ui/Button";
import { StarIcon } from "../ui/icons";
import { registerShortcut } from "../ui/shortcuts";
import type { InboxUi } from "./Inbox";

export default function FavoriteButton(props: {
  item: ItemId;
  inbox: InboxUi;
  rpc: Rpc;
  onUnauthorized: () => void;
  disabled: boolean;
  notify: (text: string) => void;
}): JSX.Element {
  const favorites = sessionFavorites(props.inbox, props.rpc, props.onUnauthorized);
  const [star, setStar] = createSignal<Star>({});
  onCleanup(favorites.watch(props.item, (state) => {
    setStar(state);
    if (state.writeFailed) props.notify("Could not update favorite.");
  }));
  let button: HTMLButtonElement | undefined;
  const disabled = () => props.disabled || star().value === undefined;
  const available = () => !disabled() && !star().busy && button?.closest("[hidden], [inert]") === null &&
    !document.querySelector('[aria-modal="true"], [role="menu"], [role="listbox"]');
  const toggle = () => { if (available()) void favorites.toggle(props.item); };
  onCleanup(registerShortcut({ id: "item.favorite", key: "Alt+f", scope: "panel", label: "Favorite", when: available, run: toggle }));
  return (
    <>
      <Show when={star().failed}>
        <span role="alert">Could not load favorite. <Button variant="link" onClick={() => favorites.invalidate()}>Retry</Button></span>
      </Show>
      <IconButton size="sm" label="Favorite" testid="favorite-toggle" shortcut="item.favorite"
        ref={(element) => { button = element; }} icon={() => StarIcon(star().value === true)}
        aria-pressed={star().value} aria-keyshortcuts="Alt+F" disabled={disabled()} busy={star().busy} onClick={toggle} />
    </>
  );
}
