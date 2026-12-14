// Empty-filter banner for the board view, loaded only when filters hide every item.
import type { JSX } from "solid-js";
import { redactText } from "../safeLinks";
import { Button } from "../ui/Button";

export interface NoMatchesProps {
  noun: string;
  inert: boolean;
  query?: string;
  label?: string;
  project?: string;
  category?: string;
  pr?: string;
  stale?: string;
  onClear: () => void;
}

export function NoMatches(props: NoMatchesProps): JSX.Element {
  const text = (): string => {
    const p: string[] = [];
    const add = (k: string, v?: string, q = true): void => {
      if (!v) return;
      const safe = redactText(v);
      p.push(q ? `${k} “${safe}”` : `${k} ${safe}`);
    };
    add("search", props.query);
    add("label", props.label);
    add("project", props.project);
    add("category", props.category, false);
    add("PR", props.pr, false);
    add("stale", props.stale, false);
    const s = p.join(", ");
    return redactText(s ? `${s[0]!.toUpperCase()}${s.slice(1)} ${p.length === 1 ? "hides" : "hide"} every ${props.noun}.` : `Current filters hide every ${props.noun}.`);
  };
  return (
    <div class="board-empty" role="status" data-testid="no-matches" inert={props.inert}>
      <span class="board-empty-text">
        <strong>No matches.</strong> {text()}
      </span>
      <Button variant="link" size="sm" testid="no-matches-clear" onClick={() => props.onClear()}>
        Clear filters
      </Button>
    </div>
  );
}
