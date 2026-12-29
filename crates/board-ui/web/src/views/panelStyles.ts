// The lazy panels' stylesheets (docs/agents/web.md, "Bundle budget"): kept
// out of the first load and loaded with the first panel that needs them. Each
// lazy panel that draws these surfaces imports this module; the bundler puts
// it in one shared chunk, so its CSS loads once, and Vite's preload waits for
// it before the panel renders (no unstyled flash).
import "../styles/item-panel.css";
import "../styles/panel-shell.css";
import "../styles/rich-input.css";
import "../styles/activity.css";
import "../styles/attachments.css";
import "../styles/markdown.css";
import "../styles/mentions.css";
import "../styles/item-prs.css";
import "../styles/item-detail.css";
