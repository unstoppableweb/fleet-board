// A panel section split in two (the ItemPanel headroom): a
// light shell in the item panel's chunk draws the section's empty state (its
// heading and "Add" button, the same markup and test ids), and the full
// section is a lazy chunk, loaded when the shell needs it (content to show,
// or the viewer chose "Add"). Pointing at or focusing the shell's button
// starts the load, so the full section usually takes over at once.
//
// The shell keeps its place until the chunk has settled: the full section
// then renders in the same task (the module is cached, so `lazyPanel`'s
// import resolves in microtasks, before a paint), and no "Loading …" line
// replaces the heading. A failed load renders the full section anyway, which
// is `lazyPanel`'s error with Retry. Once shown, the full section stays for
// the item, so a draft in it is never dropped.
import { createMemo, createSignal, type Accessor, type Component, type JSX } from "solid-js";
import { withStyles } from "../lazyStyles";
import { lazyPanel } from "./lazy";

export interface LazySection<P extends object> {
  /** The full section (`lazyPanel`: its placeholder and its error with Retry). */
  Full: (props: P) => JSX.Element;
  /** Starts the chunk's load (at most one in flight; a failure is forgotten, so a later call tries again). */
  preload: () => void;
  /** The last load has settled (loaded or failed): the full section can render now. */
  settled: Accessor<boolean>;
}

export function lazySection<P extends object>(load: () => Promise<Component<P>>, label: string): LazySection<P> {
  const [settled, setSettled] = createSignal(false);
  let pending: Promise<void> | undefined;
  const preload = (): void => {
    pending ??= withStyles(load).then(
      () => void setSettled(true),
      () => {
        pending = undefined;
        setSettled(true);
      },
    );
  };
  return { Full: lazyPanel(load, label), preload, settled };
}

/** What a shell tells `showFull`: when it needs the full section, for which item, and its button. */
export interface ShellNeeds {
  /** Content to show or a form chosen: the full section must load. */
  needed: () => boolean;
  /** The item shown (the full section stays for it once shown). */
  item: () => string | null;
  /** The shell's button, focused or not when the full section takes over. */
  button: () => HTMLElement | undefined;
  /** The test id of the same button in the full section, which gets the focus back. */
  buttonTestid: string;
}

/**
 * Whether a shell shows its full section now. A focused shell button (say,
 * content arrived by a live event while the viewer was on "Add") hands the
 * focus to the full section's button; a button the viewer chose instead
 * leaves the focus to the full section's form.
 */
export function showFull<P extends object>(section: LazySection<P>, shell: ShellNeeds, chosen: () => boolean): Accessor<boolean> {
  let shownFor: string | null | undefined;
  return createMemo((): boolean => {
    const id = shell.item();
    if (shownFor !== undefined && shownFor === id) return true;
    if (!shell.needed()) return false;
    section.preload();
    if (!section.settled()) return false;
    shownFor = id;
    const button = shell.button();
    const host = button?.closest(".item-section")?.parentElement;
    if (button !== undefined && host && document.activeElement === button && !chosen()) handOff(host, shell.buttonTestid);
    return true;
  });
}

/**
 * Focuses the full section's button once it has rendered: `lazyPanel` mounts
 * it a few microtasks after the swap, so this looks again on each frame (before
 * its paint), a few times at most. Never takes the focus from where the viewer
 * has moved it meanwhile.
 */
function handOff(host: Element, testid: string, tries = 10): void {
  requestAnimationFrame(() => {
    const target = host.querySelector<HTMLElement>(`[data-testid="${testid}"]`);
    if (target === null) {
      if (tries > 1) handOff(host, testid, tries - 1);
    } else if (document.activeElement === null || document.activeElement === document.body) {
      target.focus();
    }
  });
}
