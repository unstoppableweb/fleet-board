// The top bar's "More actions" menu (lazy, loaded on its first open): P1b's
// `Menu` with the view's actions as rows (a synchronous source). A checkbox
// row (a viewer setting) keeps it open; any other pick closes it and gives
// focus back to ⋯, as do Esc and Tab.
import type { JSX } from "solid-js";
import { Menu } from "../ui/Menu";
import type { TopbarMoreMenuProps } from "./Topbar";

export default function TopbarMoreMenu(p: TopbarMoreMenuProps): JSX.Element {
  return (
    <Menu
      open
      onOpenChange={(open) => {
        if (!open) p.closed();
      }}
      anchor={p.anchor}
      placement="bottom-end"
      items={p.items}
      label="More actions"
      autoFocus={p.autoFocus}
      returnFocus={p.anchor}
      onSelect={p.onSelect}
      testid="topbar-more-menu"
    />
  );
}
