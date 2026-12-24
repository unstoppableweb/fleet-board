import { createMemo, createSignal, For, onCleanup, Show, type JSX } from "solid-js";
import { registerDraft } from "../navGuard";
import { Button } from "./Button";
import { EntityIcon } from "./EntityIcon";
import drawings from "./entityDrawings";
import { Popover } from "./Popover";
import "./icon-color-picker.css";

export interface Appearance {
  icon?: string;
  color?: string;
}

interface Props {
  value: Appearance;
  anchor: HTMLElement;
  fallback: string;
  busy: boolean;
  onReady(): void;
  onApply(initial: Appearance, value: Appearance): void;
  onCancel(): void;
}

const { presets } = EntityIcon.choices;
const iconNames = ["kanban", ...EntityIcon.choices.iconNames];
EntityIcon.choices.setDrawings(drawings);

const label = (name: string) => name[0]!.toUpperCase() + name.slice(1).replaceAll("-", " ");
const colorNames = ["Gray", "Red", "Orange", "Yellow", "Green", "Teal", "Blue", "Indigo", "Pink"];
const groups = ["Work", "Technology", "Nature", "Symbols"];
const fallbackColor = "#3976cb";
type HSV = [hue: number, saturation: number, brightness: number];

function parseHex(text: string): string | undefined {
  const hex = text.trim().toLowerCase();
  if (!/^#(?:[0-9a-f]{3}){1,2}$/.test(hex)) return;
  return hex.length === 7 ? hex : "#" + [...hex.slice(1)].map((digit) => digit.repeat(2)).join("");
}

function toHSV(hex: string): HSV {
  const [r, g, b] = [1, 3, 5].map((offset) => Number.parseInt(hex.slice(offset, offset + 2), 16) / 255) as HSV;
  const v = Math.max(r, g, b);
  const d = v - Math.min(r, g, b);
  const h = d === 0 ? 0 : v === r ? (g - b) / d : v === g ? (b - r) / d + 2 : (r - g) / d + 4;
  return [Math.round(h * 60 + 360) % 360, v === 0 ? 0 : d / v, v];
}

function toHex([h, s, v]: HSV): string {
  return "#" + [5, 3, 1].map((n) => {
    const k = (n + h / 60) % 6;
    const channel = v - v * s * Math.max(0, Math.min(k, 4 - k, 1));
    return Math.round(channel * 255).toString(16).padStart(2, "0");
  }).join("");
}

const clamp = (value: number) => Math.min(1, Math.max(0, value));
const arrows: Record<string, [number, number]> = {
  ArrowLeft: [-1, 0], ArrowRight: [1, 0], ArrowUp: [0, -1], ArrowDown: [0, 1],
};

export default function IconColorPicker(props: Props): JSX.Element {
  props.onReady();
  const initial = props.value;
  const [icon, setIcon] = createSignal(initial.icon);
  const [search, setSearch] = createSignal("");
  const [custom, setCustom] = createSignal(false);
  const [submitted, setSubmitted] = createSignal(false);
  const [hex, setHex] = createSignal(initial.color);
  const color = createMemo(() => parseHex(hex() ?? ""));
  const badHex = () => hex() !== undefined && color() === undefined;
  const invalid = () => submitted() && badHex();
  const [hsv, setHSV] = createSignal(toHSV(color() ?? fallbackColor));
  let customToggle: HTMLButtonElement | undefined;

  const selectColor = (text?: string) => {
    setHex(text);
    const value = color();
    if (value || text === undefined) setHSV(toHSV(value ?? fallbackColor));
  };
  const selectHSV = (value: HSV) => {
    setHSV(value);
    setHex(toHex(value));
  };
  const apply = () => {
    if (badHex()) {
      setCustom(true);
      setSubmitted(true);
      return;
    }
    props.onApply(initial, { icon: icon(), color: color() });
  };
  const matches = createMemo(() => {
    const query = search().trim().toLowerCase().replaceAll("-", " ");
    return groups.map((name, index) => ({
      name,
      icons: iconNames.slice(index * 15, (index + 1) * 15).filter((icon) => icon.replaceAll("-", " ").includes(query)),
    })).filter((group) => group.icons.length);
  });

  const choices = (group: string, values: readonly string[], swatches = false) => {
    const selected = swatches ? color : () => icon() ?? "kanban";
    return <div class="appearance-choices" classList={{ "appearance-colors": swatches }} role="group" aria-label={group} onFocusIn={(event) => {
      const previous = event.currentTarget.querySelector<HTMLElement>('[tabindex="0"]');
      if (previous) previous.tabIndex = -1;
      (event.target as HTMLElement).tabIndex = 0;
    }} onKeyDown={(event) => {
      const delta = arrows[event.key];
      if (!delta) return;
      event.preventDefault();
      const grid = event.currentTarget;
      const columns = getComputedStyle(grid).gridTemplateColumns.split(" ").length;
      const buttons = Array.from(grid.children) as HTMLButtonElement[];
      const next = buttons.indexOf(event.target as HTMLButtonElement) + delta[0] + delta[1] * columns;
      buttons[next]?.focus();
    }}>
      <For each={values}>{(value, index) => {
        const name = swatches ? colorNames[index()] : label(value);
        return <button type="button" class="ui-button ui-icon-button" data-variant="ghost"
          aria-label={name} title={name} aria-pressed={selected() === value}
          tabIndex={index() === 0 ? 0 : -1}
          style={swatches ? { "--swatch-color": value } : undefined}
          onClick={() => swatches ? selectColor(value) : setIcon(value)}
        >
          {!swatches && <EntityIcon icon={value} color={color()} size={20} fallback={props.fallback} />}
        </button>;
      }}</For>
      {swatches && <button type="button" class="ui-button ui-icon-button" data-variant="ghost"
        ref={customToggle} title="Custom color" aria-label="Custom color" aria-expanded={custom()}
        tabIndex={-1} onClick={() => setCustom(!custom())}>+</button>}
    </div>;
  };

  onCleanup(registerDraft("Board icon and color", () => icon() !== initial.icon || color() !== initial.color || badHex()));

  return <Popover
    open anchor={() => props.anchor} opener={props.anchor} role="dialog" label="Board icon and color"
    class="appearance-picker"
    onClose={(reason) => {
      if (reason === "escape" && custom()) {
        setCustom(false);
        customToggle?.focus();
      } else props.onCancel();
    }}
  >
    <div class="appearance-scroll">
      <fieldset>
        <label><span class="sr-only">Search icons</span>
          <input class="editor" type="search" placeholder="Search icons…" onInput={(event) => setSearch(event.currentTarget.value)} />
        </label>
        {choices("Preset colors", presets, true)}
        <Show when={custom()}>
          <div class="appearance-custom">
            <button
              type="button" class="appearance-plane" aria-label="Saturation and brightness"
              aria-description="Use arrow keys to adjust."
              style={{
                "--picker-hue": `hsl(${hsv()[0]} 100% 50%)`,
                "--picker-white": "#fff",
                "--picker-black": "#000",
              }}
              onPointerDown={pickPoint}
              onPointerMove={(event) => { if (event.buttons === 1) pickPoint(event); }}
              onKeyDown={(event) => {
                const delta = arrows[event.key];
                if (!delta) return;
                event.preventDefault();
                const [h, s, v] = hsv();
                selectHSV([h, clamp(s + delta[0] / 100), clamp(v - delta[1] / 100)]);
              }}
            />
            <label>Hue <input type="range" min="0" max="359" value={hsv()[0]}
              onInput={(event) => selectHSV([event.currentTarget.valueAsNumber, hsv()[1], hsv()[2]])} /></label>
            <label>Hex
              <input class="editor" value={hex() ?? fallbackColor} aria-invalid={invalid()} aria-describedby={invalid() ? "appearance-invalid" : undefined}
                onInput={(event) => selectColor(event.currentTarget.value)} />
            </label>
            <Show when={invalid()}><p id="appearance-invalid" class="notice error" role="alert">Enter a color like #3976cb.</p></Show>
          </div>
        </Show>
        <For each={matches()} fallback={<p role="status">No matching icons.</p>}>{(group) => <>
          <div class="muted">{group.name}</div>
          {choices(group.name, group.icons)}
        </>}</For>
      </fieldset>
    </div>
    <div class="editor-actions">
      <Button size="sm" variant="ghost" onClick={() => { setIcon(undefined); selectColor(); }}>Reset</Button>
      <span class="spacer" />
      <Button size="sm" onClick={props.onCancel}>Cancel</Button>
      <Button size="sm" variant="primary" disabled={props.busy} onClick={apply}>Apply</Button>
    </div>
  </Popover>;

  function pickPoint(event: PointerEvent & { currentTarget: HTMLButtonElement }) {
    const { left, top, width, height } = event.currentTarget.getBoundingClientRect();
    selectHSV([hsv()[0], clamp((event.clientX - left) / width), clamp(1 - (event.clientY - top) / height)]);
  }
}
