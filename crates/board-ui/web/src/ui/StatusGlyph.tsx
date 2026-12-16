// StatusGlyph (docs/design/markers.md), after Linear's: the glyph follows the
// status category (never the status's name); a status's own color, when set,
// inks it (`color`, a data-driven custom property); the shape keeps telling
// the category apart. An image named in words, for the tooltip and assistive
// technology. Its own module (re-exported by Glyph.tsx): the entry loads
// PriorityIcon for the cards, and only lazy chunks draw status glyphs.
import { Match, Switch, type JSX } from "solid-js";
import "./glyph.css";

/** fleet-board's status categories, plus the protected Duplicate status and a category this build does not know. */
export type StatusCategory = "backlog" | "queued" | "active" | "review" | "blocked" | "done" | "duplicate" | "unknown";

export function StatusGlyph(props: { category: StatusCategory | string; label?: string; size?: "sm" | "md"; color?: string; testid?: string }): JSX.Element {
  const known = (): StatusCategory | "closed" => {
    const category = props.category;
    return category === "backlog" || category === "queued" || category === "active" || category === "review" || category === "blocked"
      || category === "done" || category === "duplicate" || category === "closed" ? category : "unknown";
  };
  const px = (): number => (props.size === "md" ? 16 : 14);
  return (
    <svg
      class="ui-status-glyph"
      data-category={known()}
      data-testid={props.testid}
      width={px()}
      height={px()}
      viewBox="0 0 14 14"
      role={props.label ? "img" : undefined}
      aria-label={props.label}
      aria-hidden={props.label ? undefined : "true"}
      // A status's own color (data-driven, docs/design/colors.md "the layer rule").
      style={props.color ? { "--glyph-ink": props.color } : undefined}
    >
      <Switch fallback={<circle cx="7" cy="7" r="6.5" fill="currentColor" />}>
        <Match when={known() === "backlog" || known() === "unknown"}>
          <circle cx="7" cy="7" r="5.75" fill="none" stroke="currentColor" stroke-width="1.5" stroke-dasharray="2.2 1.8" />
        </Match>
        <Match when={known() === "queued"}>
          <circle cx="7" cy="7" r="5.75" fill="none" stroke="currentColor" stroke-width="1.5" />
        </Match>
        <Match when={known() === "active" || known() === "review"}>
          <circle cx="7" cy="7" r="5.75" fill="none" stroke="currentColor" stroke-width="1.5" />
          {/* A pie of the inner circle: half for active, three quarters for review. */}
          <path d={known() === "active" ? "M7 7V3.25A3.75 3.75 0 0 1 7 10.75z" : "M7 7V3.25A3.75 3.75 0 1 1 3.25 7z"} fill="currentColor" />
        </Match>
        <Match when={known() === "done"}>
          <circle cx="7" cy="7" r="6.5" fill="currentColor" />
          <path d="M4.25 7.25l1.9 1.9 3.6-4" fill="none" class="ui-glyph-cut" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" />
        </Match>
        <Match when={known() === "duplicate"}>
          <circle cx="7" cy="7" r="6.5" fill="currentColor" />
          <path d="M4.75 4.75l4.5 4.5m0-4.5l-4.5 4.5" fill="none" class="ui-glyph-cut" stroke-width="1.5" stroke-linecap="round" />
        </Match>
        <Match when={known() === "blocked"}>
          <circle cx="7" cy="7" r="6.5" fill="currentColor" />
          <path d="M4 7h6" fill="none" class="ui-glyph-cut" stroke-width="1.75" stroke-linecap="round" />
        </Match>
      </Switch>
    </svg>
  );
}
