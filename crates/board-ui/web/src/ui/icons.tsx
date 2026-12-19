// The primitives' few line icons (docs/design/icons.md): 16 px, drawn in
// `currentColor`, hidden from assistive technology (the control names the
// action). Only modules that use one pull it in.
import type { JSX } from "solid-js";

const svg = (path: JSX.Element, size = 16): JSX.Element => (
  <svg class="ui-icon" width={size} height={size} viewBox="0 0 16 16" aria-hidden="true">
    {path}
  </svg>
);

export const CheckIcon = (): JSX.Element => svg(<path d="M3.5 8.5l3 3 6-7" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" />);
export const ChevronLeftIcon = (): JSX.Element => svg(<path d="M10 3.5L5.5 8l4.5 4.5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" />);
export const ChevronRightIcon = (): JSX.Element => svg(<path d="M6 3.5l4.5 4.5L6 12.5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" />);
export const ChevronDownIcon = (): JSX.Element => svg(<path d="M3.5 6l4.5 4.5L12.5 6" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" />);
export const CloseIcon = (): JSX.Element => svg(<path d="M4.5 4.5l7 7m0-7l-7 7" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" />);
export const PlusIcon = (): JSX.Element => svg(<path d="M8 3.5v9M3.5 8h9" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" />);
/** The notice glyphs: one per intent, the ink carries the meaning (docs/design/feedback.md). */
export const InfoIcon = (): JSX.Element => svg(<><circle cx="8" cy="8" r="6.25" fill="none" stroke="currentColor" stroke-width="1.5" /><path d="M8 7.25v4M8 4.75v.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" /></>);
export const WarningIcon = (): JSX.Element => svg(<><path d="M8 2.25l6 10.5H2z" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round" /><path d="M8 6.5v3M8 11.25v.25" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" /></>);
export const SuccessIcon = (): JSX.Element => svg(<><circle cx="8" cy="8" r="6.25" fill="none" stroke="currentColor" stroke-width="1.5" /><path d="M5.25 8.25l2 2 3.5-4" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" /></>);

/** The top bar's compact controls (P2a): more actions, the inbox, what waits on you, Find PR, all boards. */
export const MoreIcon = (): JSX.Element => svg(<><circle cx="3.5" cy="8" r="1.25" fill="currentColor" /><circle cx="8" cy="8" r="1.25" fill="currentColor" /><circle cx="12.5" cy="8" r="1.25" fill="currentColor" /></>);
export const InboxIcon = (): JSX.Element => svg(<path d="M2.25 9.5l1.6-5.25h8.3l1.6 5.25v3.25h-11.5zM2.25 9.5h3.5l.75 1.5h3l.75-1.5h3.5" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" />);
export const WaitingIcon = (): JSX.Element => svg(<><circle cx="8" cy="8" r="6" fill="none" stroke="currentColor" stroke-width="1.4" /><path d="M8 4.75V8l2.25 1.5" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" /></>);
export const SearchIcon = (): JSX.Element => svg(<><circle cx="7" cy="7" r="4.25" fill="none" stroke="currentColor" stroke-width="1.4" /><path d="M10.25 10.25l3.25 3.25" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" /></>);
export const GearIcon = (): JSX.Element => svg(<g fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"><circle cx="8" cy="8" r="2.2" /><circle cx="8" cy="8" r="4.6" /><path d="M8 1.5v1.8m0 9.4v1.8M1.5 8h1.8m9.4 0h1.8M3.4 3.4l1.3 1.3m6.6 6.6l1.3 1.3m0-9.2l-1.3 1.3m-6.6 6.6l-1.3 1.3" /></g>, 14);
export const BoardsIcon = (): JSX.Element => svg(<><rect x="2.25" y="2.25" width="4.5" height="11.5" rx="1" fill="none" stroke="currentColor" stroke-width="1.4" /><rect x="9.25" y="2.25" width="4.5" height="7" rx="1" fill="none" stroke="currentColor" stroke-width="1.4" /></>);

/** The task page's header: previous and next, and the copy actions. */
export const ChevronUpIcon = (): JSX.Element => svg(<path d="M3.5 10l4.5-4.5 4.5 4.5" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" />);
export const HashIcon = (): JSX.Element => svg(<path d="M6.25 2.5l-1.5 11M11.25 2.5l-1.5 11M3 6h10.5M2.5 10h10.5" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" />);
export const BranchIcon = (): JSX.Element => svg(<><circle cx="4.5" cy="3.75" r="1.5" fill="none" stroke="currentColor" stroke-width="1.4" /><circle cx="4.5" cy="12.25" r="1.5" fill="none" stroke="currentColor" stroke-width="1.4" /><circle cx="11.5" cy="5.25" r="1.5" fill="none" stroke="currentColor" stroke-width="1.4" /><path d="M4.5 5.25v5.5M11.5 6.75c0 2.5-2.5 2.75-7 4" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" /></>);
export const LinkIcon = (): JSX.Element => svg(<path d="M6.75 9.25a2.5 2.5 0 003.5 0l2.25-2.25a2.5 2.5 0 00-3.5-3.5l-1 1M9.25 6.75a2.5 2.5 0 00-3.5 0L3.5 9a2.5 2.5 0 003.5 3.5l1-1" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" />);

export const StarIcon = (filled: boolean): JSX.Element => svg(
  <path d="M8 1.3l2.1 4.3 4.7.7-3.4 3.3.8 4.7L8 12.1l-4.2 2.2.8-4.7-3.4-3.3 4.7-.7Z" fill={filled ? "currentColor" : "none"} stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" />,
);
