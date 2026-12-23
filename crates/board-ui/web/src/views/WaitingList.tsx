// The "Waiting on you" dropdown's list (loaded lazily, `lazy.tsx`): each item
// waiting on the signed-in agent, linking to its panel on its board. The
// feed and the header's count live in the main bundle (`Waiting.tsx`). A
// structured wait also offers "Answer", which opens its
// question form (a lazy chunk) under the row.
//
// A typed answer is never lost here: the open forms (and, in `draftStore`,
// their drafts) outlive the dropdown, so closing it (Esc, a click outside,
// the row's link) and opening it again brings them back; a form whose wait
// is replaced, answered elsewhere or cleared stays, closed and read-only,
// with its draft and why, until dismissed.
import { createMemo, createSignal, For, onCleanup, Show, type Accessor, type JSX } from "solid-js";
import { recipientIds, type Agent, type ItemCard, type WaitQuestion } from "../api/types";
import { listAgents } from "../store/agents";
import { itemHash } from "../route";
import { askedBy } from "../store/waiting";
import { forRecipient } from "../store/selectedWait";
import { ago } from "./Inbox";
import { minuteNow } from "./clock";
import type { MentionDirectory } from "./MentionField";
import { lazyPanel } from "./lazy";
import type { QuestionGroupFormProps } from "./QuestionGroupForm";
import type { WaitingUi } from "./Waiting";
import { redactText } from "../safeLinks";

/**
 * The question form, loaded (with its stylesheet: per-chunk CSS, `lazyPanel`)
 * only where a wait has questions; declared here (dynamic imports only) so this chunk shares
 * no module with the item panel's: a shared chunk would be another name in the entry's
 * preload map.
 */
let dropDraft: ((key: string) => void) | undefined;
const QuestionForm = lazyPanel<QuestionGroupFormProps>(() => import("./QuestionGroupForm").then((module) => {
  dropDraft = module.dropDraft;
  return module.default;
}), "the questions");
const questionCount = (n: number): string => (n === 1 ? "1 question" : `${n} questions`);

/** An open answer form: its group as it was when opened, and its item's last card (to keep the row when the wait goes). */
interface OpenForm {
  waitId: string | undefined;
  questions: WaitQuestion[];
  card: ItemCard;
}

// For the page's life (this module stays loaded once the dropdown has opened): by agent and
// item, so an identity never sees another's open forms (an access link used in the same tab).
const [openForms, setOpenForms] = createSignal<ReadonlyMap<string, OpenForm>>(new Map());
const formKey = (agent: string, item: string): string => `${agent}\n${item}`;
// The open forms holding something typed or picked (by `formKey`): only those keep their row
// once the wait goes; an untouched form just goes with it.
const [typedForms, setTypedForms] = createSignal<ReadonlySet<string>>(new Set());
const markTyped = (key: string, typed: boolean): void => {
  if (typedForms().has(key) === typed) return;
  const next = new Set(typedForms());
  if (typed) next.add(key);
  else next.delete(key);
  setTypedForms(next);
};
const keepForm = (key: string, form: OpenForm | null): void => {
  const next = new Map(openForms());
  if (form === null) next.delete(key);
  else next.set(key, form);
  setOpenForms(next);
};

/** One waiting item: its reference and title, who asked and when, and the question. */
function WaitingRow(p: { waiting: WaitingUi; item: ItemCard; gone: boolean; now: Accessor<number>; close: () => void; directory: (board: string) => MentionDirectory | undefined }): JSX.Element {
  const slug = createMemo(() => {
    p.waiting.tick();
    return p.waiting.feed.slug(p.item.board_id);
  });
  const ref = () => `${redactText(slug() ?? "")}#${p.item.number}`;
  const self = p.waiting.feed.self;
  const key = formKey(self, p.item.id);
  const answering = (): OpenForm | undefined => openForms().get(key);
  const questions = () => (!p.gone && p.item.waiting_questions !== undefined && p.item.waiting_questions.length > 0 ? p.item.waiting_questions : undefined);
  const count = () => p.gone ? 0 : p.item.question_count ?? questions()?.length ?? 0;
  const [loading, setLoading] = createSignal(false);
  const [failed, setFailed] = createSignal(false);
  let disposed = false;
  onCleanup(() => { disposed = true; });
  const open = async (): Promise<void> => {
    const card = p.item;
    const waitId = card.wait_id;
    let group = questions();
    if (!group) {
      setFailed(false);
      setLoading(true);
      try {
        const { item } = await p.waiting.feed.rpc("get_item", { item: card.id });
        if (disposed || p.gone || waitId !== p.item.wait_id) return;
        group = item.active_waits?.find((wait) => wait.wait_id === waitId)?.questions;
        if (!group) void p.waiting.feed.load();
      } catch {
        setFailed(true);
      } finally {
        setLoading(false);
      }
    }
    if (group) keepForm(key, { waitId, questions: group, card });
  };
  const dismiss = (): void => {
    keepForm(key, null);
    markTyped(key, false);
  };
  return (
    <li data-questions={count() ? "true" : undefined} data-gone={p.gone ? "true" : undefined}>
      {/* A blank line separates each block in the row text. */}
      {"\n\n"}
      <a href={itemHash(slug() ?? p.item.board_id, p.item.kind, p.item.number)} class="waiting-entry" data-testid="waiting-entry" data-ref={ref()} onClick={() => p.close()}>
        <span class="waiting-head">
          <span class="find-ref">{ref()}</span>{" · "}
          <span class="waiting-title">{redactText(p.item.title)}</span>
        </span>
        {"\n\n"}
        <span class="waiting-meta muted">
          {askedBy(p.item) === null ? "asked" : redactText(`@${askedBy(p.item)} asked`)}
          <Show when={p.item.waiting_since}>{(since) => <> · {ago(since(), p.now())}</>}</Show>
        </span>
        {"\n\n"}
        <span class="waiting-question" data-testid="waiting-question">
          {count() ? `${questionCount(count())}: ` : ""}{redactText(questions()?.map((entry) => entry.header).join(" · ") ?? p.item.waiting_question ?? "")}
        </span>
      </a>
      {"\n\n"}
      <Show when={failed()}><p role="alert">Could not load the questions. Try again.</p></Show>
      <Show when={count() && answering() === undefined}>
        <button type="button" class="tool" data-testid="waiting-answer" disabled={loading()} onClick={open}>
          Answer {questionCount(count())}
        </button>
      </Show>
      {/* Keyed by the open group: a list refresh, or the dropdown closing and opening, keeps it. */}
      <Show when={answering()} keyed>
        {(group) => {
          const why = (): string | null => {
            if (p.gone) return "No longer waiting on you (answered elsewhere, or cleared): your draft stays here, read-only.";
            if (p.item.wait_id !== group.waitId) return "The questions were replaced: your draft stays here, read-only.";
            return null;
          };
          return (
            <>
              <QuestionForm
                testid="waiting-entry-form"
                questions={group.questions}
                waitId={group.waitId}
                asker={askedBy(group.card) ?? undefined}
                closed={why}
                directory={p.directory(p.item.board_id)}
                waitingOn={() => recipientIds(p.item)}
                // `draftKey(agent, "list", item, wait)` in questions.ts, spelled out here.
                storeKey={`${self}\nlist\n${p.item.id}\n${group.waitId ?? ""}`}
                onDraft={(typed) => markTyped(key, typed)}
                submit={async (answers, idempotency) => {
                  // Sent from this lazy chunk, so the entry's feed carries no answer code.
                  // Always pinned to the group on screen: the form never sends without its id.
                  if (group.waitId === undefined) throw new Error("These questions have no wait id.");
                  const params = { item: p.item.id, wait: group.waitId, answers };
                  await p.waiting.feed.rpc("answer_wait", params, undefined, { idempotency_key: idempotency });
                  keepForm(key, null);
                  markTyped(key, false);
                  void p.waiting.feed.load();
                }}
              />
              {"\n\n"}
              <Show when={why() !== null}>
                <Show
                  when={count()}
                  fallback={
                    <button type="button" class="tool" data-testid="waiting-answer-dismiss" onClick={dismiss}>
                      Dismiss the old questions
                    </button>
                  }
                >
                  <button type="button" class="tool" data-testid="waiting-answer-new" disabled={loading()} onClick={open}>
                    Answer the new questions
                  </button>
                </Show>
              </Show>
            </>
          );
        }}
      </Show>
      {"\n\n"}
    </li>
  );
}

/** The list, with its loading, error and empty states. */
export default function WaitingList(props: { waiting: WaitingUi; close: () => void }): JSX.Element {
  const feed = () => {
    props.waiting.tick();
    return props.waiting.feed;
  };
  // The answer form's `@` autocomplete, as in the panel: every agent (read once, when a form
  // first asks) and the item's board for its members. (A daemon that doesn't parse mentions
  // keeps the text as typed; the list carries no manifest, to keep the entry as it was.)
  const [agents, setAgents] = createSignal<Agent[] | undefined>(undefined);
  let asked = false;
  const directory = (board: string): MentionDirectory | undefined => {
    if (!asked) {
      asked = true;
      listAgents(props.waiting.feed.rpc).then(setAgents, () => setAgents([]));
    }
    return { agents, rpc: props.waiting.feed.rpc, boardId: board };
  };
  // Rows keyed by item id: a refresh (a new array of new cards) keeps each row, its open form
  // and its draft. An item with an open form that left the list (answered elsewhere, cleared)
  // keeps its row, from its last card, until the form is dismissed, but only when it holds a
  // typed draft (nothing to keep otherwise: an untouched form just goes) and the list is
  // complete (an item past the page shown may still be waiting).
  const self = (): string => props.waiting.feed.self;
  const owner = self();
  props.waiting.feed.forgetBoard = (board) => {
    for (const [key, form] of openForms()) {
      if (form.card.board_id !== board || key !== formKey(owner, form.card.id)) continue;
      keepForm(key, null);
      markTyped(key, false);
      dropDraft?.(`${owner}\nlist\n${form.card.id}\n${form.waitId ?? ""}`);
    }
  };
  const live = createMemo(() => new Map(feed().items.map((item) => forRecipient(item, self()))
    .sort((left, right) => (right.waiting_since ?? 0) - (left.waiting_since ?? 0)).map((item) => [item.id, item])));
  const kept = createMemo(() => {
    const out = new Map<string, OpenForm>();
    const prefix = formKey(self(), "");
    for (const [key, form] of openForms()) {
      if (!key.startsWith(prefix)) continue;
      const id = key.slice(prefix.length);
      if (live().has(id)) continue;
      if (feed().more || !typedForms().has(key)) continue;
      out.set(id, form);
    }
    return out;
  });
  const ids = createMemo(() => [...live().keys(), ...kept().keys()]);
  const cardOf = (id: string): ItemCard | undefined => live().get(id) ?? kept().get(id)?.card;
  return (
    <div class="settings-menu waiting-menu" id="waiting-panel" role="dialog" aria-label="Waiting on me" data-testid="waiting-panel">
    <Show when={feed().loaded} fallback={<p class="muted">{feed().error ? "Could not load what waits on you." : "Loading…"}</p>}>
      <Show when={ids().length > 0} fallback={<p class="muted" data-testid="waiting-empty">Nothing is waiting on you.</p>}>
        <ul class="waiting-list" data-testid="waiting-list">
          <For each={ids()}>
            {(id) => <Show when={cardOf(id)}>{(item) => <WaitingRow waiting={props.waiting} item={item()} gone={!live().has(id) && kept().has(id)} now={minuteNow} close={props.close} directory={directory} />}</Show>}
          </For>
        </ul>
        <Show when={feed().more}>
          <p class="muted">More items wait on you than are shown here.</p>
        </Show>
      </Show>
    </Show>
    </div>
  );
}
