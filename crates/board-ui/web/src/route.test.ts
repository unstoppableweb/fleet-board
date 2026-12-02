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

  it("sends anything else to the board picker", () => {
    expect(parseRoute("")).toBeNull();
    expect(parseRoute("#/")).toBeNull();
    expect(parseRoute("#/p/web")).toBeNull();
    expect(parseRoute("#/b/web/tasks")).toBeNull();
    expect(parseRoute("#/b/%E0%A4%A")).toBeNull();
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
    expect(withAttachment("#/b/web/i/12", "att_1")).toBe("#/b/web/i/12/a/att_1");
    expect(withAttachment("#/b/web/i/12/a/att_1", "att_2")).toBe("#/b/web/i/12/a/att_2");
    expect(withAttachment("#/b/web/i/12/a/att_1", null)).toBe("#/b/web/i/12");
    expect(withAttachment("#/unified/b/web/i/12", "att_3")).toBe("#/unified/b/web/i/12/a/att_3");
    expect(withAttachment("#/b/web", "att_1")).toBe("#/b/web");
    expect(attachmentInHash("#/b/web/i/12/a/att_7")).toBe("att_7");
    expect(attachmentInHash("#/b/web/i/12")).toBeNull();
  });
});
