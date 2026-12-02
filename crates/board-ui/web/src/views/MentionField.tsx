// The `@` autocomplete around a text field (phase 15). The caller renders the
// field (a textarea or an input, with its own `onInput`, or a kit `TextArea`
// around one) as the only child;
// this wrapper, in the entry chunk, only waits for the first `@` and then
// loads the list (`MentionMenu.tsx`) with a dynamic `import()`
// (docs/agents/web.md, "Bundle budget"). The loaded list listens to the
// field itself and makes it a combobox. Until it loads, or if it cannot, the
// field is a plain input and typing works; a failed load is retried on the
// next `@`. The daemon parses mentions from the saved text, so nothing else
// is sent.
import { createSignal, onCleanup, Show, untrack, type Accessor, type JSX } from "solid-js";
import type { Agent, AgentRef, Presence, Rpc } from "../api/types";
import { withStyles } from "../lazyStyles";

/** Who the autocomplete may suggest. */
export interface MentionDirectory {
  /** Every registered agent (`list_agents`); undefined while loading. */
  agents: Accessor<Agent[] | undefined>;
  /** Reads the board's members (ranked first), once the list is first used. */
  rpc: Rpc;
  boardId: string;
  /**
   * The agent's presence badge (phase 14's `PresenceDot`, from the session's
   * presence cache), shown after its name in each suggestion; absent without
   * the `presence` feature.
   */
  presence?: (agent: Agent) => JSX.Element;
  /**
   * The agent's presence from the same cache, as data (tracked): the rich
   * input's chips show it live. Absent without the `presence` feature.
   */
  presenceOf?: (agent: Pick<AgentRef, "id" | "presence">) => Presence | undefined;
}

/**
 * What the lazily loaded list gets: the field it serves and who to suggest.
 * A pick writes the field's value and dispatches an `input` event, so the
 * caller's own `onInput` sees it like typing.
 */
export interface MentionMenuHost {
  field: HTMLTextAreaElement | HTMLInputElement;
  directory: MentionDirectory;
}

type MenuModule = { MentionMenu: (host: MentionMenuHost) => JSX.Element };

let menuModule: MenuModule | undefined;
let pending: Promise<MenuModule> | undefined;

/** Loads the list once; a failed load is forgotten, so the next `@` imports again. */
function loadMenu(): Promise<MenuModule> {
  pending ??= withStyles(() => import("./MentionMenu")).then(
    (module) => {
      menuModule = module;
      return module;
    },
    (error: unknown) => {
      pending = undefined;
      throw error;
    },
  );
  return pending;
}

export function MentionField(props: {
  /** Without one the field stays plain. */
  directory?: MentionDirectory;
  /** The field: one textarea or input element, or a kit field (`TextArea`) that holds one. */
  children: JSX.Element;
}): JSX.Element {
  // Read once: the child is created here, under this component.
  const child = props.children as HTMLElement;
  const field = (child instanceof HTMLTextAreaElement || child instanceof HTMLInputElement ? child : child.querySelector("textarea, input")) as HTMLTextAreaElement | HTMLInputElement;
  // A field closed while the list loads ignores the answer.
  let alive = true;
  onCleanup(() => (alive = false));
  const [menu, setMenu] = createSignal<MenuModule | undefined>(menuModule);
  // The first `@` starts loading the list; typing never waits for it.
  field.addEventListener("input", () => {
    if (menu() !== undefined || props.directory === undefined || !field.value.includes("@")) return;
    loadMenu().then(
      (module) => {
        if (alive) setMenu(() => module);
      },
      () => {
        // The field stays a plain input; the next `@` tries again.
      },
    );
  });
  return (
    <div class="mention-field">
      {child}
      <Show when={props.directory !== undefined ? menu() : undefined} keyed>
        {(module) => {
          const directory = props.directory;
          // Called as Solid's createComponent does (untracked), without
          // `Dynamic`, which would pull more of the runtime into the entry.
          return directory === undefined ? null : untrack(() => module.MentionMenu({ field, directory }));
        }}
      </Show>
    </div>
  );
}
