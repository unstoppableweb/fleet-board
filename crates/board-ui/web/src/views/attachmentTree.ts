import { attachmentPath, type Attachment } from "../api/types";
import { redactText } from "../safeLinks";

export function attachmentSearchLimit(count: number): string {
  return count >= 1000 ? `Showing the first ${count} files; refine the search` : "";
}

function fold(text: string): string {
  return text.toLowerCase().replaceAll("ς", "σ");
}

export function attachmentIndex(files: readonly Attachment[], paths?: boolean) {
  return files.map(file => {
    const full = attachmentPath(file, paths);
    const path = fold(redactText(full ?? file.name));
    const parts = full?.split("/") ?? [];
    const folders: string[] = [];
    if (parts.length <= 8 && parts.at(-1) === file.name && !parts.some(part => !part || /^\.+$|\\/.test(part))) {
      let parent = "";
      for (const part of parts.slice(0, -1)) {
        parent = parent ? `${parent}/${part}` : part;
        folders.push(parent);
      }
    }
    return { file, path, folders };
  });
}

export function attachmentGroups(index: ReturnType<typeof attachmentIndex>, query: string) {
  const groups = new Map<string, (string | Attachment)[]>();
  const match = fold(query);
  for (const { file, path, folders } of index) {
    if (!path.includes(match)) continue;
    let parent = "";
    if (!groups.has(parent)) groups.set(parent, []);
    for (const folder of folders) {
      if (!groups.has(folder)) {
        groups.get(parent)!.push(folder);
        groups.set(folder, []);
      }
      parent = folder;
    }
    groups.get(parent)!.push(file);
  }
  for (const children of groups.values()) {
    children.sort((left, right) => typeof left === "string"
      ? typeof right === "string" ? redactText(left).localeCompare(redactText(right)) : -1
      : typeof right === "string" ? 1 : 0);
  }
  return groups;
}
