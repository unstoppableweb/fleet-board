import type { JSX } from "solid-js";

const glyph = (path: string) => (): JSX.Element => (
  <svg class="ui-icon" width="16" height="16" viewBox="0 0 16 16" aria-hidden="true">
    <path d={path} fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" />
  </svg>
);

export const DownloadIcon = glyph("M8 2v8m-3-3 3 3 3-3M3 11v2h10v-2");
export const RawIcon = glyph("M3 4h10M3 8h7M3 12h9");
export const RenderIcon = glyph("M3 3h10v10H3zM3 6h10M6 6v7");
export const FullIcon = glyph("M2 6V2h4m4 0h4v4m0 4v4h-4m-4 0H2v-4");
export const FitIcon = glyph("M6 2v4H2m12 0h-4V2m0 12v-4h4M2 10h4v4");
