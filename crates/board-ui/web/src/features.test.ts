import { describe, expect, it } from "vitest";
import { hasDeleteBoard, hasFindItems, hasTitleSearch } from "./features";
import type { Manifest } from "./api/types";

function manifest(methods: string[], features: string[] = []): Manifest {
  return { methods, features, events: [] };
}

describe("hasDeleteBoard", () => {
  it("is true when delete_board is in methods", () => {
    expect(hasDeleteBoard(manifest(["get_board", "delete_board"]))).toBe(true);
  });

  it("is false when delete_board is absent from methods", () => {
    expect(hasDeleteBoard(manifest(["get_board", "list_boards"]))).toBe(false);
  });

  it("is false for a null manifest", () => {
    expect(hasDeleteBoard(null)).toBe(false);
  });
});

describe("hasFindItems", () => {
  it("is true when find_items is in methods", () => {
    expect(hasFindItems(manifest(["get_board", "find_items"]))).toBe(true);
  });

  it("is false when find_items is absent from methods", () => {
    expect(hasFindItems(manifest(["get_board", "list_boards"]))).toBe(false);
  });

  it("is false for a null manifest", () => {
    expect(hasFindItems(null)).toBe(false);
  });
});

describe("hasTitleSearch", () => {
  it("is true when item.title_search and find_items are present", () => {
    expect(hasTitleSearch(manifest(["find_items"], ["item.title_search"]))).toBe(true);
  });

  it("is false when item.title_search is absent from features", () => {
    expect(hasTitleSearch(manifest(["find_items"], ["item.waiting"]))).toBe(false);
  });

  it("is false when find_items is absent from methods", () => {
    expect(hasTitleSearch(manifest(["get_board"], ["item.title_search"]))).toBe(false);
  });

  it("is false for a null manifest", () => {
    expect(hasTitleSearch(null)).toBe(false);
  });
});
