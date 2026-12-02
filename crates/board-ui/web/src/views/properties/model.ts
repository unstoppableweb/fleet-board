// The property pickers' model: which rows each
// property menu shows and what a pick changes. Pure and framework-agnostic
// (the rows' icons are added by the menu), so the label rules are tested
// without a browser.
import type { Label, Priority } from "../../api/types";

/** The properties a picker edits. */
export type PropertyKind = "status" | "priority" | "owner" | "labels" | "project" | "parent";

/** Linear's order; `0`–`4` pick by index (0 none, 1 urgent … 4 low). */
export const PRIORITY_ORDER: readonly Priority[] = ["none", "urgent", "high", "medium", "low"];

/** The id of the "No owner", "No project" and "No parent" rows. */
export const NONE = "\u0000none";
/** The id of "Assign to me". */
export const ME = "\u0000me";

/** A label's color for its dot: agent-written, so a checked CSS hex color only (else the quiet default). */
export function labelColor(label: Label): string | undefined {
  return label.color && /^#[0-9a-fA-F]{3,8}$/.test(label.color) ? label.color : undefined;
}

/** A label group: a parent label and its children (a parent with no children is an ordinary label). */
export interface LabelGroup {
  group: Label;
  children: Label[];
}

/** The catalog split for the menu: ungrouped labels, then the groups, each by name. */
export function labelTree(catalog: readonly Label[], kind: "task" | "project"): { loose: Label[]; groups: LabelGroup[] } {
  const usable = (label: Label): boolean => label.applies_to === "any" || label.applies_to === kind || label.applies_to === "unknown";
  const byName = (a: Label, b: Label): number => a.name.localeCompare(b.name, undefined, { sensitivity: "base" });
  const children = new Map<string, Label[]>();
  for (const label of catalog) {
    if (label.group === undefined || !usable(label)) continue;
    const list = children.get(label.group) ?? [];
    list.push(label);
    children.set(label.group, list);
  }
  const groups: LabelGroup[] = [];
  const loose: Label[] = [];
  // A group shows for its usable labels even when the group label itself applies elsewhere.
  for (const label of catalog) {
    if (label.group !== undefined) continue;
    const kids = children.get(label.id);
    if (kids && kids.length > 0) groups.push({ group: label, children: kids.sort(byName) });
    else if (usable(label)) loose.push(label);
  }
  return { loose: loose.sort(byName), groups: groups.sort((a, b) => byName(a.group, b.group)) };
}

/**
 * What picking `label` changes on an item carrying `applied`: a checked label
 * is removed; an unchecked one is added (the daemon swaps out another label of
 * its group, so nothing else is sent).
 */
export function toggleLabel(applied: readonly string[], label: Label): { add: string[]; remove: string[] } {
  return applied.includes(label.id) ? { add: [], remove: [label.id] } : { add: [label.id], remove: [] };
}

/** A label typed to be created: `Name`, or `Group/Name` (one level). */
export interface NewLabel {
  name: string;
  group?: string;
}
/** `text` as a label to create; null when not a valid name. */
export function parseNewLabel(text: string): NewLabel | null {
  const trimmed = text.trim();
  const valid = (name: string): boolean => name.length >= 1 && name.length <= 64 && !/[\n\r,]/.test(name);
  const slash = trimmed.indexOf("/");
  if (slash < 0) return valid(trimmed) ? { name: trimmed } : null;
  const group = trimmed.slice(0, slash).trim();
  const name = trimmed.slice(slash + 1).trim();
  return valid(group) && valid(name) && !name.includes("/") ? { name, group } : null;
}

/** A catalog label by name, ignoring case (names are unique per board that way). */
export function labelByName(catalog: readonly Label[], name: string): Label | undefined {
  const lower = name.toLowerCase();
  return catalog.find((label) => label.name.toLowerCase() === lower);
}
