import { expect, it } from "vitest";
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
