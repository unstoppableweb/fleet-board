import { expect, it } from "vitest";
import { inboxHeading } from "./inboxSubject";

it("redacts both the opened subject and the separately displayed item title", () => {
  const sample = `bat_${"x".repeat(52)}`;
  const heading = inboxHeading(
    { kind: "notification", topic: "waiting_on", ref: { item: "tsk_a" }, subject: `ops#42 Short title: Waiting on @${sample}` },
    `Full title with ${sample}`,
  );
  expect(JSON.stringify(heading).includes(sample)).toBe(false);
  expect(heading).toEqual({
    subject: "ops#42 Short title: Waiting on @bat_…",
    itemTitle: "Full title with bat_…",
  });
});
