import { expect, it } from "vitest";
import type { Topic } from "../api/types";
import { inboxHeading, inboxSubject } from "./inboxSubject";

it("redacts both the opened subject and the separately displayed item title", () => {
  const sample = `bat_${"x".repeat(52)}`;
  const message = {
    kind: "notification", topic: "waiting_on", ref: { item: "tsk_a" }, subject: `ops#42 Short title: Waiting on @${sample}`,
  } as const;
  const heading = inboxHeading(message, `Full title with ${sample}`);
  expect(JSON.stringify(heading).includes(sample)).toBe(false);
  expect(heading).toEqual({
    subject: "ops#42 Short title: Waiting on @bat_…",
    itemTitle: "Full title with bat_…",
  });
  expect(inboxSubject(message)).toEqual({
    subject: heading.subject,
    text: "Short title: Waiting on @bat_…",
    ref: { slug: "ops", number: "#42" },
  });
});

function heading(topic: Topic, subject: string, title?: string) {
  return inboxHeading({ kind: "notification", topic, subject, ref: { item: "tsk_a" } }, title);
}

it.each(["status", "owner", "waiting_on", "deps_cleared", "subscribe", "reaction", "duplicate", "board", "item_created"])(
  "marks a legacy %s subject clipped before the action", (topic) => {
    const subject = `work#3 ${"x".repeat(190)}`;
    expect(heading(topic as Topic, subject).subject).toBe(subject + "…");
  },
);

it("marks an incomplete status transition and preserves a complete board watch notice", () => {
  const incomplete = "work#3 Fix: crash: Todo →";
  expect(heading("status", incomplete).subject).toBe(incomplete + "…");
  const subject = "work#3 Fix: crash: Moved into a done status";
  expect(heading("status", subject).subject, "a complete board watch notice stays intact").toBe(subject);
});

it("keeps a separate title when a custom status makes the title boundary ambiguous", () => {
  const subject = "work#3 Fix: Todo → Review: ready";
  const title = "Fix: Todo → Review";
  expect(heading("status", subject, title)).toEqual({ subject, itemTitle: title });
  const unambiguous = "work#3 Fix: Todo → Review";
  expect(heading("status", unambiguous, "Fix")).toEqual({ subject: unambiguous });
});

it.each([
  ["comment", "@alice commented on work#3 "],
  ["mentioned", "@alice mentioned you in task work#3 "],
] as const)("preserves colons in a %s title", (topic, prefix) => {
  const title = "Fix: crash";
  const subject = prefix + title;
  expect(heading(topic, subject, title)).toEqual({ subject });
});
