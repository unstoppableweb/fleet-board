// The two questions App asks (docs/agents/web.md, "CSP and security
// constraints"): whether a `#token=` link may switch who the tab is signed in
// as, and whether to discard unsaved drafts. One lazy chunk, out of the first
// load: App starts fetching it as soon as a link is being checked or a draft
// blocks a move, and nothing is adopted or left while it loads (a failed fetch
// shows Retry, and the link stays unadopted).
export { DropMessage } from "./DropMessage";
export { TokenSwitch } from "./TokenSwitch";
export { UnsavedPrompt } from "./UnsavedPrompt";
