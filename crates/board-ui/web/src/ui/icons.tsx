// The primitives' few line icons (docs/design/icons.md): 16 px, drawn in
// `currentColor`, hidden from assistive technology (the control names the
// action). Keep drawings used only by a lazy view in that view.
import type { JSX } from "solid-js";

export const svg = (path: JSX.Element): JSX.Element => (
  <svg class="ui-icon" width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
    {path}
  </svg>
);

export const ChevronDownIcon = (): JSX.Element => svg(<path d="M3.5 6l4.5 4.5L12.5 6" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" />);
export const NavTriangle = () => <svg class="nav-disclosure" viewBox="0 0 8 8" aria-hidden="true"><path d="M0 2h8L4 7Z" fill="currentColor" /></svg>;
export const CloseIcon = (): JSX.Element => svg(<path d="M4.5 4.5l7 7m0-7l-7 7" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" />);
/** The notice glyphs: one per intent, the ink carries the meaning (docs/design/feedback.md). */
export const InfoIcon = (): JSX.Element => svg(<><circle cx="8" cy="8" r="6.25" fill="none" stroke="currentColor" stroke-width="1.5" /><path d="M8 7.25v4M8 4.75v.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" /></>);
export const WarningIcon = (): JSX.Element => svg(<><path d="M8 2.25l6 10.5H2z" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linejoin="round" /><path d="M8 6.5v3M8 11.25v.25" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" /></>);
export const SuccessIcon = (): JSX.Element => svg(<><circle cx="8" cy="8" r="6.25" fill="none" stroke="currentColor" stroke-width="1.5" /><path d="M5.25 8.25l2 2 3.5-4" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" /></>);

/** The top bar's compact controls (P2a): more actions, the inbox, what waits on you, Find PR, all boards. */
export const MoreIcon = (): JSX.Element => svg(<><circle cx="3.5" cy="8" r="1.25" fill="currentColor" /><circle cx="8" cy="8" r="1.25" fill="currentColor" /><circle cx="12.5" cy="8" r="1.25" fill="currentColor" /></>);
export const InboxIcon = (): JSX.Element => svg(<path d="M2.25 9.5l1.6-5.25h8.3l1.6 5.25v3.25h-11.5zM2.25 9.5h3.5l.75 1.5h3l.75-1.5h3.5" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" />);
export const WaitingIcon = (): JSX.Element => svg(<><circle cx="8" cy="8" r="6" fill="none" stroke="currentColor" stroke-width="1.4" /><path d="M8 4.75V8l2.25 1.5" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" /></>);
export const SearchIcon = (): JSX.Element => svg(<><circle cx="7" cy="7" r="4.25" fill="none" stroke="currentColor" stroke-width="1.4" /><path d="M10.25 10.25l3.25 3.25" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" /></>);

export const navIcon = (d: string): JSX.Element => svg(
  <path d={d} fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" />,
);

export const BoardsIcon = (): JSX.Element => navIcon("M3 2.5h10a1 1 0 0 1 1 1v9a1 1 0 0 1-1 1H3a1 1 0 0 1-1-1v-9a1 1 0 0 1 1-1ZM7 2.5v11");
export const MyTasksIcon = (): JSX.Element => navIcon("M8.5 4.75a2.5 2.5 0 1 1-5 0 2.5 2.5 0 0 1 5 0ZM2 14v-1.5A2.5 2.5 0 0 1 4.5 10h3a2.5 2.5 0 0 1 2.5 2.5V14m.5-6.5L12 9l2.75-3");
export const AllTasksIcon = (): JSX.Element => navIcon("M2 4v8h3M2 8h3m2-4h7M7 8h7m-7 4h7");
export const PreferencesIcon = (): JSX.Element => navIcon("M2 3h6m3 0h3M9.5 1.5v3M2 8h2m3 0h7M5.5 6.5v3M2 13h7m3 0h2m-3.5-1.5v3");
export const ActivityIcon = (): JSX.Element => navIcon("M1.5 8H4l2-5.75 3 11.5L11 8h3.5");
export const SignInIcon = (): JSX.Element => navIcon("M10.5 2.5h2.75v11H10.5M2 8h7m-3-3 3 3-3 3");

export const StarIcon = (filled: boolean): JSX.Element => svg(
  <path d="M8 1.3l2.1 4.3 4.7.7-3.4 3.3.8 4.7L8 12.1l-4.2 2.2.8-4.7-3.4-3.3 4.7-.7Z" fill={filled ? "currentColor" : "none"} stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" />,
);

export const MilestoneIcon = (filled = false): JSX.Element => svg(
  <path d="M8 2 14 8 8 14 2 8Z" fill={filled ? "currentColor" : "none"} stroke="currentColor" stroke-width="1.4" stroke-linejoin="round" />,
);
