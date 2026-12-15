import type { JSX } from "solid-js";
import "./static-chip.css";

export interface StaticChipProps {
  children: JSX.Element;
  label: string;
  icon?: () => JSX.Element;
}

export function ChipBody(props: StaticChipProps): JSX.Element {
  return (
    <span class="ui-chip-body" title={props.label}>
      {props.icon?.()}
      <span class="ui-chip-text">{props.children}</span>
    </span>
  );
}

export function StaticChip(props: StaticChipProps): JSX.Element {
  return <span class="ui-chip"><ChipBody {...props} /></span>;
}
