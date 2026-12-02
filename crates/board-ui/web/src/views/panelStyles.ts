// The lazy panels' stylesheets (docs/agents/web.md, "Bundle budget"): kept
// out of the first load and loaded with the first panel that needs them. Each
// lazy panel that draws these surfaces imports this module; the bundler puts
// it in one shared chunk, so its CSS loads once, and Vite's preload waits for
// it before the panel renders (no unstyled flash).
import "../styles/activity.css";
import "../styles/attachments.css";
import "../styles/inbox-panel.css";
import "../styles/board-settings-page.css";
import "../styles/item-prs.css";
import "../styles/item-detail.css";
import "../styles/create-form.css";
