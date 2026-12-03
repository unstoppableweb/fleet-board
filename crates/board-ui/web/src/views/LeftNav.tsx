// The left nav lists views and readable boards. Its toggle, drawer and peek
// load with it, not on a direct task link.
import { createResource, createSignal, For, onCleanup, onMount, Show, type JSX } from "solid-js";
import { isApiError, type ApiClient } from "../api/client";
import { boardHash, parseRouteKey, UNIFIED_HASH } from "../route";
import { redactText } from "../safeLinks";
import { keyLabel, registerShortcut } from "../ui/shortcuts";
import { allBoards } from "./BoardPicker";
import "../styles/left-nav.css";

/** The views across boards, each with App's view key: a new page adds its row here. */
const VIEWS: readonly { href: string; label: string; view: string }[] = [{ href: UNIFIED_HASH, label: "Unified", view: "unified" }];

const KEY = "board.nav";

function readCollapsed(): boolean {
  try {
    return globalThis.localStorage?.getItem(KEY) === "collapsed";
  } catch {
    return false;
  }
}

function writeCollapsed(collapsed: boolean): void {
  try {
    globalThis.localStorage?.setItem(KEY, collapsed ? "collapsed" : "open");
  } catch {
    // Storage unavailable: the choice lasts for this tab only.
  }
}

export default function LeftNav(props: { client: ApiClient; view: () => string | null; onUnauthorized: () => void }): JSX.Element {
  let root: HTMLElement | undefined;
  let edge: HTMLDivElement | undefined;
  const desktop = matchMedia("(min-width: 768px)");
  const [wide, setWide] = createSignal(desktop.matches);
  const [collapsed, setCollapsed] = createSignal(readCollapsed());
  const [drawer, setDrawer] = createSignal(false);
  const [peeking, setPeeking] = createSignal(false);
  const expanded = (): boolean => wide() ? !collapsed() || peeking() : drawer();
  const label = (): string => (wide() ? !collapsed() : drawer()) ? "Hide navigation" : "Show navigation";
  const focusNav = (): void => {
    (root?.querySelector<HTMLElement>("[aria-current=page]") ?? root?.querySelector<HTMLElement>("a"))?.focus();
  };
  const closeOverlay = (restoreFocus: boolean): void => {
    if (restoreFocus) button.focus();
    setDrawer(false);
    setPeeking(false);
  };
  const toggle = (): void => {
    if (!wide()) {
      if (drawer()) closeOverlay(true);
      else {
        setDrawer(true);
        queueMicrotask(focusNav);
      }
      return;
    }
    const next = !collapsed();
    if (next && root?.contains(document.activeElement)) button.focus();
    setCollapsed(next);
    setPeeking(false);
    writeCollapsed(next);
  };
  const showPeek = (): void => {
    if (wide() && collapsed()) setPeeking(true);
  };
  const pointerEnter = (event: PointerEvent): void => {
    if (event.pointerType === "mouse") showPeek();
  };
  const inNav = (target: EventTarget | null): boolean => target instanceof Node && (
    button.contains(target) || root?.contains(target) === true || edge?.contains(target) === true
  );
  const pointerLeave = (event: PointerEvent): void => {
    if (peeking() && !inNav(event.relatedTarget) && !root?.contains(document.activeElement)) setPeeking(false);
  };
  const focusOut = (event: FocusEvent): void => {
    if (inNav(event.relatedTarget)) return;
    if (drawer() || (peeking() && !root?.matches(":hover") && !button.matches(":hover") && !edge?.matches(":hover"))) closeOverlay(false);
  };
  const links = (): HTMLElement[] => Array.from(root?.querySelectorAll<HTMLElement>("a[href], button") ?? []);
  const shortcut = "Mod+b";
  const button = (
    <button type="button" class="tool nav-toggle" aria-label={label()} title={`${label()} ([, ${keyLabel(shortcut)})`} aria-controls="left-nav" aria-expanded={expanded()}
      onClick={() => {
        if (wide() && collapsed()) queueMicrotask(focusNav);
        toggle();
      }} on:pointerenter={pointerEnter} on:pointerleave={pointerLeave} onFocusOut={focusOut}
      onFocus={() => { if (button.matches(":focus-visible")) showPeek(); }}
      onKeyDown={(event) => {
        if (peeking() && event.key === "Tab" && !event.shiftKey) {
          event.preventDefault();
          links()[0]?.focus();
        }
      }}>
      <svg class="ui-icon" width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
        <path d="M2.5 4h11M2.5 8h11M2.5 12h11" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" />
      </svg>
    </button>
  ) as HTMLButtonElement;
  onMount(() => {
    const shell = root?.closest(".shell");
    if (!shell) return;
    const placeButton = (): void => {
      const bar = shell.querySelector(":scope > .app > .topbar");
      if (bar && button.parentElement !== bar) {
        closeOverlay(false);
        bar.prepend(button);
      }
    };
    const resize = (): void => {
      closeOverlay(false);
      setWide(desktop.matches);
    };
    const escape = (event: KeyboardEvent): void => {
      if (event.key !== "Escape" || event.defaultPrevented || !(peeking() || drawer()) || !available()) return;
      event.preventDefault();
      event.stopPropagation();
      closeOverlay(true);
    };
    const observer = new MutationObserver(placeButton);
    observer.observe(shell, { childList: true });
    desktop.addEventListener("change", resize);
    document.addEventListener("keydown", escape, true);
    placeButton();
    onCleanup(() => {
      observer.disconnect();
      desktop.removeEventListener("change", resize);
      document.removeEventListener("keydown", escape, true);
      button.remove();
    });
  });
  const available = (): boolean => button.isConnected && document.querySelector(".item-page") === null;
  for (const [id, key] of [["nav.toggle", "["], ["nav.toggle.mod", shortcut]] as const) {
    onCleanup(registerShortcut({ id, key, scope: "global", label: "Toggle navigation", when: available, run: toggle }));
  }
  const [boards, { refetch }] = createResource(async () => {
    try {
      return await allBoards(props.client);
    } catch (e) {
      if (isApiError(e) && e.code === "unauthorized") props.onUnauthorized();
      throw e;
    }
  });
  const slug = (): string | null => {
    const view = props.view();
    return view === null || view === "unified" ? null : parseRouteKey(view).slug;
  };
  return (
    <>
      <Show when={drawer()}>
        <div class="nav-scrim" aria-hidden="true" onClick={() => closeOverlay(false)} />
      </Show>
      <Show when={wide() && collapsed()}>
        <div ref={edge} class="nav-edge" aria-hidden="true" on:pointerenter={pointerEnter} on:pointerleave={pointerLeave} />
      </Show>
      <nav
        ref={root}
        id="left-nav"
        class="left-nav"
        classList={{ collapsed: collapsed(), open: drawer(), peeking: peeking() }}
        aria-label="Boards and views"
        aria-hidden={!expanded() || undefined}
        inert={!expanded()}
        data-testid="left-nav"
        on:pointerleave={pointerLeave}
        onFocusOut={focusOut}
        onKeyDown={(e) => {
          if (e.key === "Tab" && peeking()) {
            const items = links();
            if (e.shiftKey ? e.target === items[0] : e.target === items.at(-1)) {
              e.preventDefault();
              if (e.shiftKey) button.focus();
              else (button.nextElementSibling as HTMLElement | null)?.focus();
            }
          }
        }}
        onClick={(e) => {
          if (e.target instanceof Element && e.target.closest("a") !== null) closeOverlay(false);
        }}
      >
        <ul class="nav-list">
          <For each={VIEWS}>
            {(v) => (
              <li>
                <a class="nav-row" href={v.href} aria-current={props.view() === v.view ? "page" : undefined} data-testid="nav-view">
                  {v.label}
                </a>
              </li>
            )}
          </For>
        </ul>
        <h2 class="nav-heading">Boards</h2>
        <Show when={!boards.error} fallback={<p class="nav-note">Could not load boards. <button type="button" class="tool" onClick={() => void refetch()}>Retry</button></p>}>
          <Show when={boards()}>
            {(list) => (
              <ul class="nav-list">
                <For each={list()} fallback={<li class="nav-note">No boards yet. <a href="#/">Board list</a></li>}>
                  {(b) => (
                    <li>
                      <a class="nav-row" href={boardHash(b.slug, "task")} title={redactText(b.name)} aria-current={slug() === b.slug ? "page" : undefined} data-testid="nav-board" data-slug={b.slug}>
                        {redactText(b.name)}
                      </a>
                    </li>
                  )}
                </For>
              </ul>
            )}
          </Show>
        </Show>
      </nav>
    </>
  );
}
