import type { ItemCard, ItemDetail, WaitEntry } from "../api/types";

export const questionCount = (count: number): string => count === 1 ? "1 question" : `${count} questions`;

export function withWait(card: ItemCard, wait: WaitEntry, details?: ItemDetail["active_waits"]): ItemCard {
  const full = details?.find((entry) => entry.wait_id === wait.wait_id);
  const first = card.wait_id === wait.wait_id;
  return { ...card, wait_id: wait.wait_id, waiting_on: wait.agent, waiting_by: wait.asker, waiting_since: wait.since,
    waiting_question: full?.question ?? (first ? card.waiting_question : undefined) ?? wait.question_preview,
    waiting_questions: full?.questions ?? (first ? card.waiting_questions : undefined), question_count: wait.question_count };
}

export function forRecipient(card: ItemCard, self: string): ItemCard {
  const mine = card.waits?.find((wait) => wait.agent.id === self);
  return mine ? withWait(card, mine) : card;
}
