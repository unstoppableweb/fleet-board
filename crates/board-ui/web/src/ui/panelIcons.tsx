// Line icons used only by lazy menus and panels (docs/design/icons.md).
import type { JSX } from "solid-js";
import { svg } from "./icons";

export const CheckIcon = (): JSX.Element => svg(<path d="M3.5 8.5l3 3 6-7" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" />);
export const ChevronRightIcon = (): JSX.Element => svg(<path d="M6 3.5l4.5 4.5L6 12.5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" />);
export const PlusIcon = (): JSX.Element => svg(<path d="M8 3.5v9M3.5 8h9" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" />);
export const LinkIcon = (): JSX.Element => svg(<path d="M6.75 9.25a2.5 2.5 0 003.5 0l2.25-2.25a2.5 2.5 0 00-3.5-3.5l-1 1M9.25 6.75a2.5 2.5 0 00-3.5 0L3.5 9a2.5 2.5 0 003.5 3.5l1-1" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" />);
