import type { JSX } from "solid-js";
import { Menu, type MenuItem } from "../ui/Menu";
import { navIcon, svg } from "../ui/icons";
import { ChevronRightIcon, LinkIcon } from "../ui/panelIcons";
import type { ItemAction } from "./itemActions";
import type { CopyAction } from "./TaskPage";

const HashIcon = (): JSX.Element => svg(<path d="M6.25 2.5l-1.5 11M11.25 2.5l-1.5 11M3 6h10.5M2.5 10h10.5" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" />);
const BranchIcon = (): JSX.Element => svg(<><circle cx="4.5" cy="3.75" r="1.5" fill="none" stroke="currentColor" stroke-width="1.4" /><circle cx="4.5" cy="12.25" r="1.5" fill="none" stroke="currentColor" stroke-width="1.4" /><circle cx="11.5" cy="5.25" r="1.5" fill="none" stroke="currentColor" stroke-width="1.4" /><path d="M4.5 5.25v5.5M11.5 6.75c0 2.5-2.5 2.75-7 4" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" /></>);

const actions: (MenuItem & { id: ItemAction | CopyAction })[] = [
  { id: "parent", label: "Set parent", group: "task", icon: () => navIcon("M6 3v6a2 2 0 0 0 2 2h5M3 6l3-3 3 3") },
  { id: "prs", label: "Add pull request", group: "task", icon: BranchIcon },
  { id: "deps", label: "Add dependency (blocked by)", group: "relations", icon: () => navIcon("M3 3v4a2 2 0 0 0 2 2h8m-3-3 3 3-3 3") },
  { id: "relate", label: "Relate", group: "relations", icon: () => navIcon("M2 5h11l-3-3m4 9H3l3 3") },
  { id: "duplicate", label: "Mark as duplicate", group: "relations", icon: () => navIcon("M5 5h8v8H5ZM3 10H2V2h8v1") },
  { id: "fields", label: "Add field", group: "metadata", icon: () => navIcon("M2 3h12v10H2ZM2 7h12m-8-4v10") },
  { id: "links", label: "Add link", group: "metadata", icon: LinkIcon },
  { id: "move", label: "Move to board…", group: "move", icon: () => navIcon("M2 8h11m-4-4 4 4-4 4") },
  { id: "copy-ref", label: "Copy ID", group: "copy", icon: HashIcon, shortcut: "Mod+." },
  { id: "copy-branch", label: "Copy branch name", group: "copy", icon: BranchIcon, shortcut: "Mod+Shift+." },
  { id: "copy-link", label: "Copy link", group: "copy", icon: LinkIcon, shortcut: "Mod+Shift+," },
];

export default function ItemActionsMenu(p: {
  anchor: () => HTMLElement;
  close: () => void;
  parentWaiting: () => boolean;
  available: (id: ItemAction) => boolean;
  act: (id: ItemAction) => void;
  copy?: (id: CopyAction) => void;
}): JSX.Element {
  return <Menu open anchor={p.anchor} returnFocus={p.anchor} label="More actions" testid="item-actions-menu"
    autoFocus="first" filter="none" items={actions.filter((row) => row.group === "copy" ? p.copy : p.available(row.id as ItemAction)).map((row) => ({
      ...row, testid: `${row.group === "copy" ? "page" : "action"}-${row.id}`,
      disabled: row.id === "parent" && p.parentWaiting(),
      count: row.id === "parent" && p.parentWaiting() ? "Saving…" : row.group === "relations" || row.id === "parent" ? <ChevronRightIcon /> : undefined,
    }))} onOpenChange={p.close} onSelect={(row) => {
      if (row.group === "copy") p.copy?.(row.id as CopyAction);
      else queueMicrotask(() => p.act(row.id as ItemAction));
    }} />;
}
