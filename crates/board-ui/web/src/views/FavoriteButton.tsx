import { createSignal, onCleanup, Show, type JSX } from "solid-js";
import type { ItemId } from "../api/types";
import { Favorites, type Star } from "../store/favorites";
import { Button, IconButton } from "../ui/Button";
import { StarIcon } from "../ui/icons";
import { registerShortcut } from "../ui/shortcuts";
import type { InboxUi } from "./Inbox";

export function sessionFavorites(inbox: InboxUi): Favorites {
  return inbox.favorites ??= new Favorites(inbox, inbox.rpc, inbox.onUnauthorized);
}

export default function FavoriteButton(props: {
  item: ItemId;
  inbox: InboxUi;
  disabled: boolean;
  notify: (text: string) => void;
}): JSX.Element {
  const favorites = sessionFavorites(props.inbox);
  const [star, setStar] = createSignal<Star>({});
  onCleanup(favorites.watch(props.item, (state) => {
    setStar(state);
    if (state.writeFailed) props.notify("Could not update favorite.");
  }));
  let button: HTMLButtonElement | undefined;
  const disabled = () => props.disabled || star().value === undefined;
  const available = () => !disabled() && !star().busy && button?.closest("[hidden], [inert]") === null &&
    !document.querySelector('[aria-modal="true"], [role="menu"]');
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
