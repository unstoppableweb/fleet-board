import { describe, expect, it } from "vitest";
import { mapStatus, statusParam } from "./moveBoard";
import type { Status } from "./api/types";

const status = (id: string, name: string, category: Status["category"], position: number, role?: Status["role"]): Status => ({
  id,
  board_id: "brd_target",
  kind: "task",
  name,
  category,
  position,
  ...(role ? { role } : {}),
});

const dupRole: Status = status("st_dup", "Duplicate", "done", 3, "duplicate");
const doneOrd: Status = status("st_done", "Done", "done", 2);
const backlog: Status = status("st_back", "Backlog", "backlog", 1);

describe("mapStatus and statusParam duplicate rules", () => {
  it("keeps Duplicate when the task has a canonical target", () => {
    const mapped = mapStatus({ category: "done", role: "duplicate" }, [backlog, doneOrd, dupRole], true, false);
    expect(mapped).toEqual({ kind: "duplicate", status: dupRole });
    expect(statusParam(mapped, "st_back")).toBeUndefined();
    expect(statusParam(mapped, "")).toBeUndefined();
  });

  it("maps an orphaned local Duplicate-role task to an ordinary Done status", () => {
    const mapped = mapStatus({ category: "done", role: "duplicate" }, [backlog, doneOrd, dupRole], false, false);
    expect(mapped).toEqual({ kind: "status", status: doneOrd });
    expect(statusParam(mapped, "")).toBeUndefined();
    expect(statusParam(mapped, "st_back")).toBe("st_back");
  });

  it("returns none for an orphaned local Duplicate-role task when the destination has no ordinary Done status", () => {
    const mapped = mapStatus({ category: "done", role: "duplicate" }, [backlog, dupRole], false, false);
    expect(mapped).toEqual({ kind: "none", category: "done" });
    expect(statusParam(mapped, "")).toBeUndefined();
    expect(statusParam(mapped, "st_back")).toBe("st_back");
  });

  it("uses duplicate_unknown in hosted mode when duplicate_of is omitted", () => {
    const withDone = mapStatus({ category: "done", role: "duplicate" }, [backlog, doneOrd, dupRole], false, true);
    expect(withDone).toEqual({ kind: "duplicate_unknown", fallback: doneOrd, category: "done" });
    expect(statusParam(withDone, "")).toBeUndefined();
    expect(statusParam(withDone, "st_back")).toBe("st_back");

    const noDone = mapStatus({ category: "done", role: "duplicate" }, [backlog, dupRole], false, true);
    expect(noDone).toEqual({ kind: "duplicate_unknown", category: "done" });
    expect(statusParam(noDone, "")).toBeUndefined();
    expect(statusParam(noDone, "st_back")).toBe("st_back");
  });
});
