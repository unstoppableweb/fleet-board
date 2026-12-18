import { Show, type JSX } from "solid-js";
import type { Rpc } from "../api/types";
import { navigationMenu } from "../ui/dismiss";
import { SearchIcon } from "../ui/icons";
import { lazyPanel } from "./lazy";
import type { FindState } from "./FindPrMenu";

export interface FindMemory {
  query: string;
  state: FindState;
}

const FindPrMenu = lazyPanel(() => import("./FindPrMenu").then((m) => m.FindPrMenu), "Find PR");

export function FindPr(props: { rpc: Rpc; onUnauthorized: () => void }): JSX.Element {
  const memory: FindMemory = { query: "", state: { phase: "idle" } };
  const menu = navigationMenu();
  return (
    <div class="settings find-pr" ref={menu.ref} onKeyDown={menu.keydown}>
      <button
        type="button"
        class="tool"
        data-testid="find-pr-toggle"
        title="Find PR"
        aria-expanded={menu.open()}
        aria-controls="find-pr"
        onClick={menu.toggle}
      >
        <span class="topbar-icon" aria-hidden="true">
          <SearchIcon />
        </span>
        <span class="topbar-label">Find PR</span>
      </button>
      <Show when={menu.open()}>
        <div
          class="settings-menu find-pr-menu"
          id="find-pr"
          role="dialog"
          aria-label="Find tasks by pull request"
          data-testid="find-pr"
        >
          <FindPrMenu rpc={props.rpc} onUnauthorized={props.onUnauthorized} close={menu.close} memory={memory} />
        </div>
      </Show>
    </div>
  );
}
