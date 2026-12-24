import { createSignal, type JSX } from "solid-js";
import "./entity-icon.css";

// Non-default names in the order of board-core's allowlist and the path table.
const names = "folder box flag target briefcase calendar clipboard-list book-open bookmark library " +
  "files pencil archive notebook code terminal database cpu cloud settings monitor laptop radio server git-branch " +
  "workflow braces bug circuit-board tree-pine leaf sun moon mountain flame waves snowflake flower-2 sprout wind " +
  "bird fish shell cloud-rain star heart zap rocket shield compass anchor gem lightbulb trophy puzzle key music camera map";
const iconNames = names.split(" ");
const kanban = ["M6 5v11M12 5v6M18 5v14"];
const [drawings, setDrawings] = createSignal<readonly (readonly string[])[]>();
let loading: Promise<unknown> | undefined;

// Gray, red, orange, yellow, green, teal, blue, indigo, pink.
const presets = ["#71717a", "#dc2626", "#ea580c", "#ca8a04", "#16a34a", "#0d9488", "#2563eb", "#4f46e5", "#db2777"];

function preset(id: string): string {
  let hash = 0;
  for (let i = 0; i < id.length; i++) hash = (hash * 31 + id.charCodeAt(i)) | 0;
  return presets[(hash >>> 0) % presets.length]!;
}

export function EntityIcon(props: {
  icon?: string;
  color?: string;
  size?: 14 | 16 | 20;
  /** Stable entity ID used to choose a preset when there is no valid color. */
  fallback: string;
}): JSX.Element {
  const color = () => {
    const input = props.color;
    return typeof input === "string" && input.length === 7 && /^#[0-9a-f]{6}$/i.test(input) ? input : preset(props.fallback);
  };
  const paths = () => {
    const index = iconNames.indexOf(props.icon ?? "");
    if (index < 0) return kanban;
    loading ??= import("./entityDrawings").then((module) => setDrawings(module.default), () => { loading = undefined; });
    return drawings()?.[index] ?? kanban;
  };
  const size = () => props.size ?? 14;
  return <svg class="entity-icon" width={size()} height={size()} viewBox="0 0 24 24" aria-hidden="true"
    fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"
    style={{ "--entity-color": color() }}>
    {paths().map((path) => <path d={path} />)}
  </svg>;
}

// The lazy picker shares the board glyph inventory.
EntityIcon.choices = { iconNames, presets, setDrawings };
