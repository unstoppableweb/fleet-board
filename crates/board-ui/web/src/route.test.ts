import { describe, expect, it } from "vitest";
import { attachmentInHash, boardHash, itemHash, parseRoute, parseRouteKey, parseUnifiedRoute, routeKey, withAttachment } from "./route";

describe("routes", () => {
  it("names a board's task and project views", () => {
    expect(parseRoute("#/b/web")).toEqual({ kind: "task", slug: "web" });
    expect(parseRoute("#/b/web/projects")).toEqual({ kind: "project", slug: "web" });
    expect(parseRoute("#/b/a%20b")).toEqual({ kind: "task", slug: "a b" });
    expect(boardHash("a b", "project")).toBe("#/b/a%20b/projects");
    expect(parseRoute(boardHash("web", "task"))).toEqual({ kind: "task", slug: "web" });
  });

  it("names an item's detail panel over either view, without changing the view's key", () => {
    expect(parseRoute("#/b/web/i/42")).toEqual({ kind: "task", slug: "web", item: 42 });
    expect(parseRoute("#/b/web/projects/i/1")).toEqual({ kind: "project", slug: "web", item: 1 });
    expect(itemHash("a b", "task", 7)).toBe("#/b/a%20b/i/7");
    expect(parseRoute(itemHash("web", "project", 3))).toEqual({ kind: "project", slug: "web", item: 3 });
    expect(routeKey(parseRoute("#/b/web/i/42"))).toBe(routeKey(parseRoute("#/b/web")));
    expect(parseRoute("#/b/web/i/0")).toBeNull();
    expect(parseRoute("#/b/web/i/x")).toBeNull();
    expect(parseRoute("#/b/web/i/")).toBeNull();
    expect(parseRoute("#/b/web/i/99999999999999999")).toBeNull();
  });

  it("names a project page's tab, only on a project, without changing the view's key", () => {
    expect(parseRoute("#/b/web/projects/i/3/activity")).toEqual({ kind: "project", slug: "web", item: 3, tab: "activity" });
    expect(parseRoute("#/b/web/projects/i/3/tasks?q=x")).toEqual({ kind: "project", slug: "web", item: 3, tab: "tasks" });
    expect(parseRoute("#/b/a%20b/projects/i/3/tasks")?.slug).toBe("a b");
    expect(parseRoute(`${itemHash("web", "project", 3)}/activity`)?.tab).toBe("activity");
    expect(parseRoute(itemHash("web", "project", 3))?.tab).toBeUndefined();
    expect(routeKey(parseRoute("#/b/web/projects/i/3/tasks"))).toBe(routeKey(parseRoute("#/b/web/projects")));
    expect(parseRoute("#/b/web/i/3/tasks")).toBeNull();
    expect(parseRoute("#/b/web/projects/i/3/overview")).toBeNull();
    expect(parseRoute("#/b/web/projects/i/3/a/att_1/tasks")).toBeNull();
    expect(parseRoute("#/b/web/projects/tasks")).toBeNull();
  });

  it("sends anything else to the board picker", () => {
    expect(parseRoute("")).toBeNull();
    expect(parseRoute("#/")).toBeNull();
    expect(parseRoute("#/p/web")).toBeNull();
    expect(parseRoute("#/b/web/tasks")).toBeNull();
    expect(parseRoute("#/b/%E0%A4%A")).toBeNull();
  });

  it("names the Waiting on you view and its selected item", () => {
    const parseWaitingRoute = (hash: string) => parseUnifiedRoute(hash, "waiting");
    expect(parseWaitingRoute("#/waiting")).toEqual({});
    expect(parseWaitingRoute("#/waiting/")).toEqual({});
    expect(parseWaitingRoute("#/waiting/b/web/i/7")).toEqual({ item: { slug: "web", number: 7 } });
    expect(parseWaitingRoute("#/waiting/b/web/i/7?q=x")).toEqual({ item: { slug: "web", number: 7 } });
    expect(parseWaitingRoute("#/waiting/b/a%20b/i/3")).toEqual({ item: { slug: "a b", number: 3 } });
    expect(parseWaitingRoute("#/waiting/b/%E0%A4%A/i/7")).toEqual({});
    // An attachment previewed over the item, as on the unified view: a reload reopens it.
    expect(parseWaitingRoute("#/waiting/b/web/i/7/a/att_1")).toEqual({ item: { slug: "web", number: 7, attachment: "att_1" } });
    expect(parseWaitingRoute("#/waiting/b/web/i/7/a/att_06abcXYZ?q=x")).toEqual({ item: { slug: "web", number: 7, attachment: "att_06abcXYZ" } });
    expect(attachmentInHash("#/waiting/b/web/i/7/a/att_2")).toBe("att_2");
    expect(withAttachment("#/waiting/b/web/i/7", "att_3")).toBe("#/waiting/b/web/i/7/a/att_3");
    for (const bad of ["#/waiting/b/web", "#/waiting/b/web/i/0", "#/waiting/b/web/i/x", "#/waiting/i/7", "#/waitingx", "#/b/web", "#/waiting/b/web/a/att_1", "#/waiting/b/web/i/7/a/javascript:alert(1)"]) {
      expect(parseWaitingRoute(bad)).toBeNull();
    }
    // The board routes never take it, and each view parses only its own address.
    expect(parseRoute("#/waiting")).toBeNull();
    expect(parseUnifiedRoute("#/waiting")).toBeNull();
    expect(parseWaitingRoute("#/unified")).toBeNull();
  });
});

describe("attachment previews in the address", () => {
  it("parses an attachment over an item, on a board or the unified view", () => {
    expect(parseRoute("#/b/web/i/12/a/att_06abcXYZ")).toEqual({ kind: "task", slug: "web", item: 12, attachment: "att_06abcXYZ" });
    expect(parseRoute("#/b/web/projects/i/3/a/att_1")).toEqual({ kind: "project", slug: "web", item: 3, attachment: "att_1" });
    expect(parseUnifiedRoute("#/unified/b/web/i/12/a/att_9")).toEqual({ item: { slug: "web", number: 12, attachment: "att_9" } });
    expect(parseRoute("#/b/web/a/att_1")).toBeNull();
    expect(parseRoute("#/b/web/i/12/a/javascript:alert(1)")).toBeNull();
  });

  it("adds, replaces and removes the suffix, and leaves other addresses alone", () => {
    expect(itemHash("web", "task", 12, undefined, "att_1")).toBe("#/b/web/i/12/a/att_1");
    expect(itemHash("web", "project", 3, undefined, "att_1")).toBe("#/b/web/projects/i/3/a/att_1");
    expect(withAttachment("#/b/web/i/12", "att_1")).toBe("#/b/web/i/12/a/att_1");
    expect(withAttachment("#/b/web/i/12/a/att_1", "att_2")).toBe("#/b/web/i/12/a/att_2");
    expect(withAttachment("#/b/web/i/12/a/att_1", null)).toBe("#/b/web/i/12");
    expect(withAttachment("#/unified/b/web/i/12", "att_3")).toBe("#/unified/b/web/i/12/a/att_3");
    expect(withAttachment("#/b/web", "att_1")).toBe("#/b/web");
    expect(attachmentInHash("#/b/web/i/12/a/att_7")).toBe("att_7");
    expect(attachmentInHash("#/b/web/i/12")).toBeNull();
  });

  it.each(["activity", "tasks"])("keeps the project's %s tab with an attachment preview", (tab) => {
    const hash = `#/b/web/projects/i/3/${tab}`;
    const preview = `${hash}/a/att_1?q=x`;
    expect(withAttachment(`${hash}?q=x`, "att_1")).toBe(preview);
    expect(parseRoute(preview)).toEqual({ kind: "project", slug: "web", item: 3, tab, attachment: "att_1" });
    const shown = parseRoute(preview);
    expect(itemHash("renamed", "project", 3, shown?.tab, shown?.attachment)).toBe(`#/b/renamed/projects/i/3/${tab}/a/att_1`);
    expect(attachmentInHash(preview)).toBe("att_1");
    expect(withAttachment(preview, "att_2")).toBe(`${hash}/a/att_2?q=x`);
    expect(withAttachment(preview, null)).toBe(`${hash}?q=x`);
    expect(parseRoute(`#/b/web/i/3/${tab}/a/att_1`)).toBeNull();
  });
});
