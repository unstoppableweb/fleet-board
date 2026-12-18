import { createEffect, createSignal, Show, type JSX } from "solid-js";
import type { Rpc } from "../api/types";
import { dismissOutside } from "../ui/dismiss";
import { SearchIcon } from "../ui/icons";
import { lazyPanel } from "./lazy";
import type { FindState } from "./FindPrMenu";

export interface FindMemory {
  query: string;
  state: FindState;
}

const FindPrMenu = lazyPanel(() => import("./FindPrMenu").then((m) => m.FindPrMenu), "Find PR");

export function FindPr(props: { rpc: Rpc; onUnauthorized: () => void }): JSX.Element {
  const [open, setOpen] = createSignal(false);
  const memory: FindMemory = { query: "", state: { phase: "idle" } };
  let root: HTMLDivElement | undefined;
  createEffect(() => {
    if (open()) dismissOutside(root, () => setOpen(false));
  });
  return (
    <div
      class="settings find-pr"
      ref={root}
      onKeyDown={(e) => {
        if (e.key === "Escape" && open()) {
          e.preventDefault();
          e.stopPropagation();
          setOpen(false);
          root?.querySelector("button")?.focus();
        }
      }}
    >
      <button
        type="button"
        class="tool"
        data-testid="find-pr-toggle"
        title="Find PR"
        aria-expanded={open()}
        aria-controls="find-pr"
        onClick={() => setOpen(!open())}
      >
        <span class="topbar-icon" aria-hidden="true">
          <SearchIcon />
        </span>
        <span class="topbar-label">Find PR</span>
      </button>
      <Show when={open()}>
        <div
          class="settings-menu find-pr-menu"
          id="find-pr"
          role="dialog"
          aria-label="Find tasks by pull request"
          data-testid="find-pr"
        >
          <FindPrMenu rpc={props.rpc} onUnauthorized={props.onUnauthorized} close={() => setOpen(false)} memory={memory} />
        </div>
      </Show>
    </div>
  );
}
