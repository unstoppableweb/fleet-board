import { Show, type JSX } from "solid-js";
import type { Rpc } from "../api/types";
import { navigationMenu } from "../ui/dismiss";
import { SearchIcon } from "../ui/icons";
import { lazyPanel } from "./lazy";
import type { FindState } from "./FindPrMenu";
import type { Access } from "../store/access";

export interface FindMemory {
  query?: string;
  state?: FindState;
}

const FindPrMenu = lazyPanel(() => import("./FindPrMenu").then((m) => m.FindPrMenu), "Find PR");

export function FindPr(props: { rpc: Rpc; access: Access; remember: boolean; onUnauthorized: () => void }): JSX.Element {
  const memory: FindMemory | undefined = props.remember ? {} : undefined;
  const menu = navigationMenu();
  return (
    <div ref={menu.ref} onKeyDown={menu.keydown}>
      <button
        type="button"
        class="nav-row"
        data-testid="find-pr-toggle"
        title="Find PR"
        aria-expanded={menu.open()}
        aria-controls="find-pr"
        onClick={menu.toggle}
      >
        <SearchIcon />Find PR
      </button>
      <Show when={menu.open()}>
        <div
          class="settings-menu find-pr-menu"
          id="find-pr"
          role="dialog"
          aria-label="Find tasks by pull request"
          data-testid="find-pr"
        >
          <FindPrMenu rpc={props.rpc} access={props.access} onUnauthorized={props.onUnauthorized} close={menu.close} memory={memory} />
        </div>
      </Show>
    </div>
  );
}
