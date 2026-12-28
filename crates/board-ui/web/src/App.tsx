import { batch, createEffect, createMemo, createSignal, Match, onCleanup, Show, Switch, type JSX } from "solid-js";
import { ApiClient, forgetToken, keepTokenIf, storedToken, stripToken, type LinkToken } from "./api/client";
import { BOARD_ACCESS_ENDED, setHostedRpc, showAccessEndAfterHello } from "./accessEnd";
import { ADMIN_REQUIRED, type Agent } from "./api/types";
import { SessionManager, type Identity, type SessionState } from "./session";
import { captureScroll, restoreScroll } from "./scrollKeep";
import { allowsBoardSelfJoin, hasFavoritesView } from "./features";
import { parseListedRoute, parseRoute, routeKey, type BoardRoute, type ListedView } from "./route";
import { loadBoardsOnFailure, Shell } from "./views/Navigation";
import { BoardView } from "./views/BoardView";
import { createInbox } from "./views/Inbox";
import { createPresence } from "./views/Presence";
import { createWaiting } from "./views/Waiting";
import { createToast } from "./views/Topbar";
import { lazyPanel } from "./views/lazy";
import { arrivedAt, guardMark, historyIndex, indexedState, navigateAnyway, navigationBlocked, setLeavePrompt, setRelocator, traverseAnyway, unsavedOnUnload, unsavedPlaces, type Leave } from "./navGuard";
import { pushAddress, replaceAddress } from "./egress";

/** The inbox panel (`views/InboxPanel.tsx`), loaded the first time the inbox opens; the button and its badge stay here. */
const InboxPanel = lazyPanel(() => import("./views/InboxPanel").then((m) => m.InboxPanel), "the inbox");
/** The unified view (`#/unified`), loaded the first time it opens: only the switcher's entry is in the first load. */
const loadLists = () => import("./views/UnifiedView");
const UnifiedView = lazyPanel(() => loadLists().then((module) => module.default), "the unified view", loadBoardsOnFailure);
const FavoritesView = lazyPanel(() => loadLists().then((module) => module.loadFavoritesView()), "favorites", loadBoardsOnFailure);
const BoardPicker = lazyPanel(() => import("./views/BoardPicker").then((m) => m.BoardPicker), "the board list", undefined,
  (p) => "retry" in p ? "The board check is paused. Could not load its screen." : undefined);
/** The "Waiting on you" view (`#/waiting`), loaded the first time it opens. */
const WaitingView = lazyPanel(() => import("./views/WaitingView").then((m) => m.default), "what waits on you");

/**
 * The switch question and the unsaved-changes question (`views/prompts.ts`):
 * one lazy chunk, fetched when a link is first checked or a draft first
 * blocks a move. Until it is in, nothing is adopted or left; a failed fetch
 * shows Retry and is fetched afresh.
 */
const loadPrompts = () => import("./views/prompts");
const TokenSwitch = lazyPanel(() => loadPrompts().then((m) => m.TokenSwitch), "the sign-in question");
const UnsavedPrompt = lazyPanel(() => loadPrompts().then((m) => m.UnsavedPrompt), "the unsaved-changes question");

type Route = ReturnType<typeof route>;

function sameItem(left: Route["unifiedItem"], right: Route["unifiedItem"]): boolean {
  return left?.slug === right?.slug && left?.number === right?.number;
}

/** Whether two routes show the same thing (the view, its item, its settings section, the unified item). */
function sameRoute(a: Route, b: Route): boolean {
  return a.view === b.view && a.item === b.item && a.settings === b.settings && sameItem(a.unifiedItem, b.unifiedItem);
}

function route(hash: string, boardId?: string): {
  view: string | null;
  board?: Pick<BoardRoute, "slug" | "kind"> & { id?: string };
  item: number | null;
  settings: string | null;
  unifiedItem: { slug: string; number: number; boardId?: string } | null;
} {
  const listed = parseListedRoute(hash);
  if (listed !== null) return { view: listed.view, item: null, settings: null, unifiedItem: listed.item ?? null };
  const parsed = parseRoute(hash);
  const board = parsed ? { slug: parsed.slug, kind: parsed.kind, id: boardId } : undefined;
  return { view: routeKey(parsed), board, item: parsed?.item ?? null, settings: parsed?.settings ?? null, unifiedItem: null };
}

export function Unauthorized(): JSX.Element {
  showAccessEndAfterHello(false);
  return (
    <div class="app">
      <main class="gate" data-testid="unauthorized">
        <h1>fleet-board</h1>
        <p>
          <strong>Not signed in.</strong> This page needs a fresh access link: its token is missing, rotated or disabled.
        </p>
        <p>
          Run <code>board web --as &lt;your human agent&gt;</code> for a new link.
        </p>
      </main>
    </div>
  );
}

function Connecting(props: { retrying?: boolean; retry?: () => void }): JSX.Element {
  return (
    <div class="app">
      <main class="gate" data-testid="connecting" data-state={props.retrying ? "reconnecting" : "connecting"}>
        {props.retry ? <BoardPicker retry={props.retry} /> : <p class="muted">{props.retrying ? "Reconnecting…" : "Connecting…"}</p>}
      </main>
    </div>
  );
}

/**
 * A `#token=` link waiting for the viewer's choice: its
 * token (stripped from the address, never stored or shown), the address it
 * pointed to, and who it signs in as (undefined while `hello` is asked with
 * it, false when the token was not accepted or isn't a human agent's).
 */
interface LinkSignIn {
  /** Null for a link that carried no usable token (several, malformed, another spelling): nothing to adopt. */
  token: string | null;
  to: string;
  agent?: Agent | false | null;
  retry?: () => void;
  /** The adoption generation it belongs to: anything later (an adoption, another link, Stay) voids it. */
  generation: number;
  /**
   * The tab's session when it arrived. `checking` (the first load, its
   * stored token still being checked) becomes `ready` once that session is
   * confirmed; if it is rejected instead, the link is adopted without asking
   * when storage holds nothing else. `unauthorized`: the tab was signed out
   * but another tab's token was stored, so it asks.
   */
  under: SessionState;
  /** The edit count (navGuard's, across every registered editor) when the viewer chose Discard for this link (null: no consent given). */
  consent: number | null;
}

/** The history entry the tab last moved to (`popstate`), until App has routed it or found nothing to route. */
interface Arrival {
  /** Its position (`navGuard.ts`'s `{ i }`). */
  at: number;
  /** Its address as the browser moved to it, before any token was stripped: what its `hashchange` names as `newURL`. */
  url: string;
  /** The token it carried, already stripped from it. */
  link: LinkToken;
  /** A new entry (a pasted link, a typed address, `location.hash =`), not Back or Forward. */
  pushed: boolean;
  /** Routed, or nothing to route: a later event naming it is skipped. */
  done: boolean;
}

export function App(): JSX.Element {
  // Every token in the address leaves it before anything else reads it.
  const link = stripToken();
  // This entry's position in the tab's history (`navGuard.ts`): kept over a
  // reload, else the first; every entry the tab arrives on later gets its own.
  let position = historyIndex(history.state) ?? 0;
  replaceAddress(indexedState(history.state, position));
  /** The browser's current entry's position: popstate keeps it, also between two entries with one address (where no hashchange fires). `position` is the entry the view shows. */
  let latest = position;
  let arrival: Arrival | null = null;
  /**
   * The entry an undo of a refused move must end on, while its
   * `history.go` is in flight: arriving there is not a navigation. One
   * traversal at a time (PR #93 gate): a move refused meanwhile issues no
   * second `history.go` (its distance, from the entry shown, would apply
   * after the first and overshoot); the landing aims again from where it
   * really arrived, by the entry's own `{ i }`, until it is there.
   */
  let undoing: number | null = null;
  /**
   * What the viewer confirmed (Discard, Sign in) while an undo was in
   * flight: it runs once that undo lands, from the entry the tab is really
   * on, never as a second traversal beside it (PR #93 gate re-check). An
   * undo that ends elsewhere, or a move that goes ahead, drops it.
   */
  let queued: (() => void) | null = null;
  const whenSettled = (run: () => void): void => {
    if (undoing === null) run();
    else queued = run;
  };
  /**
   * `whenSettled` for what the viewer consented to leave drafts for (Discard,
   * Sign in): the edit count is taken at the consent, and an edit made
   * before the queued action runs (typed while the undo was in flight) asks
   * again first (PR #93 gate re-check 2).
   */
  const whenSettledAsking = (to: string, run: () => void, focusOnCancel?: Leave["focusOnCancel"]): void => {
    const consent = guardMark();
    whenSettled(() => {
      if (consent !== guardMark() && unsavedPlaces().length > 0) askLeave({ to, proceed: run, focusOnCancel });
      else run();
    });
  };
  /** Aims left for the undo in flight: a landing that never reaches its entry (a distance out of range) gives up, and the next move is the viewer's own. */
  let aims = 0;
  // A new object on every session change, so a session that heals (hello
  // answering after a failure) remounts its views signed in.
  const [mounted, setMounted] = createSignal<{ client: ApiClient; identity: Identity } | null>(null);
  const [session, setSession] = createSignal<SessionState>("unauthorized");
  /** Hello failed some other way (the daemon unreachable) and is asked again: the reconnecting screen, with no views. */
  const [retrying, setRetrying] = createSignal(false);
  const [current, setCurrent] = createSignal(route(location.hash));
  // Its own signal, so opening or closing an item never remounts the board view.
  const item = createMemo(() => current().item);
  // The board settings page shares the task view's key: opening it keeps the view mounted.
  const settings = createMemo(() => current().settings);
  const unifiedItem = createMemo(() => current().unifiedItem, null, {
    equals: (a, b) => sameItem(a, b) && a?.boardId === b?.boardId,
  });
  const { notify, dispose: disposeToast, view: toast } = createToast("alert", true, "forbidden");
  onCleanup(disposeToast);
  /** Where the viewer asked to go while drafts were unsaved: the unsaved-changes question is open. */
  const [leaving, setLeaving] = createSignal<Leave | null>(null);

  let stopRestoring = (): void => undefined;
  onCleanup(() => stopRestoring());
  // Each token gets its own client; keyed rendering below remounts (and so
  // disposes) the views, and a new token re-runs hello and the board load.
  const sessions = new SessionManager<ApiClient>(
    (token) => {
      const created = new ApiClient(token);
      // A 403 leaves the session intact: the agent is known, only this action is refused.
      created.onForbidden = (reason) => {
        if (sessions.client !== created) return;
        notify(reason === ADMIN_REQUIRED ? "Only board admins can do that on this board." : "Not allowed: this agent may not do that.");
      };
      // A stream (re)connecting means the daemon is back: ask hello again if it never answered.
      created.onStreamConnected = () => {
        if (sessions.client === created) sessions.recheck();
      };
      return created;
    },
    (next, state) => {
      setHostedRpc(next && !allowsBoardSelfJoin(next.manifest?.features) && next.rpc,
        next?.manifest?.events.includes(BOARD_ACCESS_ENDED));
      // Every session, from any source (a link, the stored token, a reload),
      // signs in as a human agent or not at all (`board web` issues human
      // links only; an older build stored any agent's token): once its hello
      // names the agent, anything else is rolled back, the token forgotten
      // (only while it is still the stored one), and the tab signed out with
      // the "isn't valid" notice (PR #93 gate re-check). A
      // link that arrived under that first-load session goes on instead, as
      // under any stale stored token (the effect below), and is vetted too.
      // A link's token is vetted before any view mounts with it, and stored
      // only once that hello names a human (PR #93 review run 1): a reload,
      // the same link again or another tab never meets an unvetted token in
      // storage. Until then, a hello that failed some other way (the daemon
      // unreachable) leaves the tab checking, with no views, so nothing else
      // is ever sent with the unvetted token.
      // A hello that names no agent (a daemon before the field) is no
      // agent of another kind: such a session stays, signed out ("Not signed
      // in"); a link's token must name a human, though.
      const known = state === "ready" && sessions.identity !== "reconnecting";
      // No view mounts, and no board data request goes out, until a hello
      // has answered (PR #93 gate re-check 2): checking, or a hello that
      // failed some other way and is asked again (the reconnecting screen),
      // shows no views, whatever the token's source.
      if (next !== null && !known) {
        batch(() => {
          setSession("checking");
          setRetrying(state === "ready");
          setMounted(null);
          setLeaving(null);
        });
        return;
      }
      setRetrying(false);
      const notHuman = next !== null && (next.token === vetting ? next.agent?.kind !== "human" : next.agent != null && next.agent.kind !== "human");
      if (next !== null && known && notHuman) {
        if (next.token === vetting) vetting = null;
        const held = linkSignIn();
        const linkWaits = held !== null && held.token !== null && held.under === "checking" && held.generation === generation;
        sessions.unauthorizedFor(next)();
        if (!linkWaits) refuse(location.hash);
        return;
      }
      if (next !== null && next.token === vetting) {
        vetting = null;
        // Compare-and-set (PR #93 review run 2): stored only if storage
        // still holds what it held when the adoption was decided, so a token
        // another tab stored meanwhile is never overwritten.
        keepTokenIf(vettingFrom, next.token);
      }
      if (showAccessEndAfterHello(next !== null)) return;
      // A heal remounts the same client's views: keep where the viewer had scrolled.
      const healing = state === "ready" && next !== null && mounted()?.client === next;
      const scrolled = healing ? captureScroll(document.documentElement) : [];
      // State first: no view may mount with a new client before hello answers.
      // An open unsaved-changes question belonged to the views being
      // replaced: it closes, and what it would have done never runs (a
      // pasted link it held is dropped unadopted, as on Keep editing).
      batch(() => {
        setSession(state);
        setMounted(next ? { client: next, identity: sessions.identity } : null);
        setLeaving(null);
      });
      stopRestoring();
      if (scrolled.length > 0) stopRestoring = restoreScroll(document.documentElement, scrolled);
    },
    (rejected) => forgetToken(rejected.token),
  );
  // A `#token=` link is adopted silently only when nothing is at stake: the
  // link carries the tab's own session token, or the tab has no session (or
  // the daemon rejected it) and storage holds no other token. Otherwise the
  // tab keeps who it is and asks first; anyone who can post a link could
  // otherwise sign a human in as their own agent. A signed-in
  // tab's own session decides, not storage (another tab may have stored
  // another token meanwhile); a signed-out tab also keeps another tab's
  // stored token from being overwritten unasked.
  const [linkSignIn, setLinkSignIn] = createSignal<LinkSignIn | null>(null);
  /**
   * A link's token whose session's hello has not named its agent yet. Every
   * session a link starts is vetted, the tab's own token and the stored one
   * included: storage proves nothing (a build before PR #93 stored any
   * agent's token), so a non-human agent's link is never adopted (PR #93
   * gate).
   */
  let vetting: string | null = null;
  /**
   * What the vetted token may be stored over, besides nothing and itself:
   * the token stored when the viewer confirmed the switch, or null (an
   * adoption without asking never replaces another token, another tab's
   * newer one included; PR #93 gate).
   */
  let vettingFrom: string | null = null;
  /**
   * Bumped by every adoption, every link that arrives, Stay and Confirm:
   * each voids the pending candidate, so a late `hello` answer, a late
   * Discard or a later rejection of the session acts only for the
   * generation it was started in (PR #80 review run 1).
   */
  let generation = 0;
  const supersede = (): number => {
    generation += 1;
    setLinkSignIn(null);
    return generation;
  };
  /** Whether storage holds nothing a link would overwrite: no token, or `token` itself. */
  const storeFree = (token: string): boolean => {
    const kept = storedToken();
    return kept === null || kept === token;
  };
  /** Whether adopting `token` is safe without asking. */
  const quiet = (token: string): boolean => {
    const client = sessions.client;
    if (client !== null && client.token === token) return true;
    if (client !== null && session() !== "unauthorized") return false;
    // No session here, but another tab's stored token may still be at stake.
    return storeFree(token);
  };
  /**
   * Shows `to` (where an adopted link pointed) and routes to it. The tab is
   * usually still in the link's own entry, which names `to` already. After
   * the link was refused for a while (the viewer chose Discard, or Sign in,
   * later) the tab is back where it was, with the link's entry ahead as
   * Forward: `to` then becomes the entry after this one, which replaces that
   * one, so no entry is added, none is duplicated and the page it was on
   * stays in the history.
   */
  const show = (to: string, boardId?: string): void => {
    if (location.hash !== to) {
      latest += 1;
      position = latest;
      pushAddress(indexedState(null, latest), location.search + to);
      arrival = { at: latest, url: location.href, link: null, pushed: true, done: true };
    }
    moveTo(to, boardId);
  };
  /**
   * The view moves to `to`: a navigation went through, so a leave the
   * unsaved-changes question still holds is moot, and is dropped rather than
   * carried out late by a prompt that loads after it (PR #93 review run 2).
   */
  const moveTo = (to: string, boardId?: string): void =>
    batch(() => {
      queued = null;
      setLeaving(null);
      const next = boardId ? route(to, boardId) : resolveRoute(to);
      if (boardId || next.view !== current().view) setRenamed(undefined);
      else next.board = current().board;
      setCurrent(next);
    });
  /**
   * Adopts a link's token: its session is vetted (above) and the token is
   * stored only once its hello names a human, compare-and-set. `confirmed`:
   * the viewer chose Sign in, so the token stored then may be replaced;
   * otherwise only nothing or the same token is (the tab's own link never
   * writes over another tab's newer token; PR #93 gate).
   */
  const adoptLink = (token: string, to: string, confirmed = false): void =>
    batch(() => {
      supersede();
      if (token !== vetting || confirmed) {
        vettingFrom = confirmed ? storedToken() : null;
        vetting = token;
      }
      sessions.adopt(token);
      show(to);
    });
  /** Asks about `token`: who it signs in as comes from `hello` with it, on a client that is never the session's. */
  const ask = (token: string, to: string, consent: number | null = null): void => {
    const current = supersede();
    let checking: Promise<void> | undefined;
    const answer = (agent: Agent | false | null): void => {
      if (current !== generation) return;
      setLinkSignIn((held) => (held !== null && held.generation === current ? { ...held, agent } : held));
    };
    const retry = (): void => {
      if (current !== generation) return;
      checking ??= import("./views/SignInHelp").then(({ previewAgent }) => previewAgent(token))
        .then(answer, () => answer(null)).finally(() => { checking = undefined; });
    };
    setLinkSignIn({ token, to, generation: current, under: session(), consent, retry });
    TokenSwitch.preload();
    retry();
  };
  /** A link that carried no usable token: say so, and keep who the tab is. */
  const refuse = (to: string): void => {
    TokenSwitch.preload();
    const current = supersede();
    setLinkSignIn({ token: null, to, agent: false, generation: current, under: session(), consent: null });
  };
  // The first load: the session this tab is about to start is the stored
  // token's, so a link with that same token (or with nothing stored) is
  // adopted; any other asks once that session is up. Either way it is
  // vetted by its own hello (above), the stored token's too, and stored
  // only over nothing or itself.
  const stored = storedToken();
  if (link !== null && link !== "invalid" && (stored === null || stored === link.token)) {
    vetting = link.token;
    vettingFrom = null;
    sessions.adopt(link.token);
  } else {
    sessions.adopt(stored);
    if (link === "invalid") refuse(location.hash);
    else if (link !== null) ask(link.token, location.hash);
  }
  createEffect(() => {
    const pending = linkSignIn();
    const state = session();
    if (pending === null) return;
    // The session it arrived under is confirmed now: from here on only the viewer decides.
    if (state === "ready" && pending.under === "checking") setLinkSignIn({ ...pending, under: "ready" });
    if (state !== "unauthorized" || pending.under === "unauthorized") return;
    // That session was rejected before it was ever confirmed (the first
    // load's stale stored token): no identity of this tab's was at stake when
    // the link arrived, so it is adopted unless storage holds another tab's
    // token, when it asks instead. A link asked about under a session that
    // was confirmed and then rejected is dropped.
    if (pending.generation !== generation || pending.under !== "checking" || pending.token === null) supersede();
    else if (storeFree(pending.token)) adoptLink(pending.token, pending.to);
    else setLinkSignIn({ ...pending, under: "unauthorized" });
  });
  const onFocus = (): void => sessions.recheck();
  window.addEventListener("focus", onFocus);
  onCleanup(() => {
    window.removeEventListener("focus", onFocus);
    sessions.dispose();
    setHostedRpc();
  });

  /**
   * A board view that followed a rename keeps the key it mounted under: the
   * address names the new slug now, and routing to it (a section, Back, the
   * gear) must not remount the view with a new controller, stream and
   * snapshot. Dropped once another view is routed to, so a later visit
   * resolves the slug afresh.
   */
  const [renamed, setRenamed] = createSignal<string>();
  const resolveRoute = (hash: string): Route => {
    const next = route(hash);
    const board = current().board;
    if (next.view === renamed() || (next.board && next.board.kind === board?.kind && next.board.slug === board.id)) next.view = current().view;
    return next;
  };
  const isCurrent = (hash: string) => sameRoute(resolveRoute(hash), current());
  const onRenamed = (board: NonNullable<Route["board"]>, slug: string, id: string): void => {
    if (current().board !== board) return;
    board.id = id;
    const from = routeKey({ kind: board.kind, slug });
    setRenamed(from && from !== current().view ? from : undefined);
  };

  /**
   * The tab moved to another history entry: a new one (a pasted link, a
   * typed address, `location.hash =`) or Back and Forward. popstate fires
   * before hashchange, also between two entries with one address (where no
   * hashchange fires), and for a new entry inside the assignment that makes
   * it (the HTML standard's fragment navigation; hashchange is queued). So
   * every token leaves each entry while that entry is the current one, and
   * each entry gets its position here, once: several links set in one go
   * (two `location.hash =` before any hashchange) leave no entry holding a
   * token for Back to find later, and only the newest link is decided on.
   * The decision itself waits for hashchange, after the
   * script that moved has finished.
   */
  const onPop = (): void => {
    const url = location.href;
    const found = stripToken();
    const known = historyIndex(history.state);
    const at = known ?? latest + 1;
    if (known === null) replaceAddress(indexedState(history.state, at));
    latest = at;
    const now: Arrival = { at, url, link: found, pushed: known === null, done: false };
    arrival = now;
    // The landing of an undo of a refused move (below): back where it was
    // going, nothing to route or ask; anywhere else (a move refused while it
    // was in flight), it goes on from here to there. Only a new entry, which
    // is decided on as usual, is not its landing.
    if (found === null && undoing !== null && known !== null) {
      if (at === undoing) {
        undoing = null;
        position = at;
        now.done = true;
        const run = queued;
        queued = null;
        run?.();
        return;
      }
      if (aims > 0) {
        aims -= 1;
        now.done = true;
        history.go(undoing - at);
        return;
      }
    }
    // A traversal elsewhere ends that undo (and drops what waited for it);
    // a new entry made while it is in flight does not (its landing is still
    // to come).
    if (known !== null) {
      undoing = null;
      queued = null;
    }
    // The address names the view already shown (an entry with the same
    // address, which gets no hashchange, or another spelling of it): nothing
    // to route or ask.
    if (found === null && isCurrent(location.hash)) {
      arrivedAt(location.hash);
      position = at;
      now.done = true;
    }
  };
  window.addEventListener("popstate", onPop);
  onCleanup(() => window.removeEventListener("popstate", onPop));

  // A `board web` link pasted into an open tab is only a fragment change: its
  // token left the address at once (above). Unsaved changes on the page are
  // asked about first (Keep editing drops the token, never
  // stored); then the token is adopted when nothing is at stake, or, when
  // another identity is, the tab stays where it was and asks
  // (a declined token is never stored either).
  const onHash = (event: HashChangeEvent): void => {
    // A browser that fired no popstate for this move: take it as one now.
    if (arrival === null || (arrival.done && arrival.url !== event.newURL)) onPop();
    const now = arrival;
    // Only the newest move is routed, and only once. An older event of
    // several moves in one go names an entry already left: the views (an
    // item panel following its attachment in the address) don't see it
    // either. A move already settled (the view it names is shown, or an undo
    // came back) they do see.
    if (now === null || now.url !== event.newURL) {
      event.stopImmediatePropagation();
      return;
    }
    if (now.done) return;
    now.done = true;
    const { at, link } = now;
    const to = location.hash;
    const from = position;
    const entered = (): void => {
      position = at;
      // An undo still in flight now ends here, on the move that went ahead.
      if (undoing !== null) undoing = at;
    };
    // Unsaved changes, or a link refused or being asked about: the move is
    // undone while the tab asks, so the history is as it was.
    // Back or Forward goes back by its distance (and Discard redoes it).
    // A new entry, a refused link's too, stays ahead as Forward (with no
    // token in it), so no copy of the page's address is left behind:
    // Discard goes to its address afresh, and an adoption
    // later shows where the link pointed in its place.
    const undo = (): void => {
      // Not a move for the views: App's listener runs first (it was added
      // before any view's), and they see the address again when the undo
      // brings it back. (A move to the entry shown, `at === from`, found
      // that view shown already, above, and a link always comes in a new
      // entry; `history.go(0)` would reload.)
      event.stopImmediatePropagation();
      if (at === from) return;
      // An undo in flight already: its landing goes on to `from` (above).
      const inFlight = undoing !== null;
      undoing = from;
      if (inFlight) return;
      aims = 2;
      history.go(from - at);
    };
    if (link === null) {
      // The address names the view already shown: nothing to route or ask.
      if (isCurrent(to)) {
        entered();
        return;
      }
      const redo = now.pushed ? undefined : (): void => (position === from ? traverseAnyway(at - from, to) : navigateAnyway(to));
      if (navigationBlocked(to, redo)) {
        undo();
        return;
      }
      entered();
      moveTo(to);
      return;
    }
    if (link === "invalid") {
      undo();
      refuse(to);
      return;
    }
    // A new link voids any older candidate; a late Discard acts only if no newer link came meanwhile.
    const arrived = supersede();
    const decide = (consent: number | null): void => {
      if (arrived !== generation) return;
      if (quiet(link.token)) adoptLink(link.token, to);
      else ask(link.token, to, consent);
    };
    // Discard there is consent to leave unsaved changes, for this link.
    if (navigationBlocked(to, () => decide(guardMark()))) {
      undo();
      return;
    }
    // Asking: the tab stays where it was until the viewer chooses.
    if (quiet(link.token)) entered();
    else undo();
    decide(null);
  };
  window.addEventListener("hashchange", onHash);
  onCleanup(() => window.removeEventListener("hashchange", onHash));

  // Unsaved drafts (`navGuard.ts`): any registered editor's. One question for
  // all of them, App's (the lazy `UnsavedPrompt`, which also lets the leave go
  // ahead once nothing is left unsaved): a refused hash change (above), a
  // refused in-app link (below), or Confirm on the switch question with
  // drafts open.
  const askLeave = (leave: Leave): void => {
    UnsavedPrompt.preload();
    // Discard goes on only once an undo in flight has landed (above).
    const proceed = leave.proceed ?? ((): void => navigateAnyway(leave.to));
    setLeaving({ ...leave, proceed: () => whenSettledAsking(leave.to, proceed, leave.focusOnCancel) });
  };
  onCleanup(setLeavePrompt(askLeave));
  /**
   * An open item moved to another board (`navGuard.ts`'s `relocate`): its
   * address replaces this entry's once the move goes ahead (unsaved drafts
   * ask first), keeping the entry's position, with no event.
   */
  const relocateTo = (to: string): void => {
    if (to === location.hash) return;
    const go = (): void => {
      replaceAddress(history.state, location.search + to);
      moveTo(to);
    };
    if (!navigationBlocked(to, go)) go();
  };
  onCleanup(setRelocator(relocateTo));
  /** In-app links (a settings section, a card, Back to the board): asked here, before the address changes, so a refused click adds no history entry. */
  const onLinkClick = (e: MouseEvent): void => {
    if (e.defaultPrevented || e.button !== 0 || e.metaKey || e.ctrlKey || e.shiftKey || e.altKey) return;
    const anchor = e.target instanceof Element ? e.target.closest<HTMLAnchorElement>("a[href^='#']") : null;
    if (anchor === null || anchor.target === "_blank") return;
    // As `location.hash` will read it (percent-encoded), which the guard's
    // confirmed address is compared with.
    const to = anchor.hash;
    const id = anchor.dataset.navBoard;
    const proceed = id && id !== current().board?.id ? () => show(to, id) : undefined;
    const dirty = unsavedPlaces().length;
    if (!proceed && (!dirty || to === location.hash)) return;
    e.preventDefault();
    e.stopPropagation();
    if (dirty) askLeave({ to, proceed });
    else proceed?.();
  };
  document.addEventListener("click", onLinkClick, true);
  onCleanup(() => document.removeEventListener("click", onLinkClick, true));
  /** Closing or reloading the tab with unsaved drafts gets the browser's warning. */
  const onBeforeUnload = (e: BeforeUnloadEvent): void => {
    if (!unsavedOnUnload()) return;
    e.preventDefault();
    e.returnValue = "";
  };
  window.addEventListener("beforeunload", onBeforeUnload);
  onCleanup(() => window.removeEventListener("beforeunload", onBeforeUnload));
  /** The link to ask about now: once who it signs in as is known, under a ready session or a signed-out tab. */
  const asking = (): LinkSignIn | null => {
    const pending = linkSignIn();
    if (pending === null || pending.agent === undefined) return null;
    return session() === "ready" || (session() === "unauthorized" && pending.under === "unauthorized") ? pending : null;
  };
  /** The question on screen, one per generation: another link mounts a fresh one, whose Confirm is armed afresh. */
  const question = createMemo(asking, null, { equals: (a, b) => a?.generation === b?.generation && a?.agent === b?.agent });

  return (
    <>
    <Switch>
      <Match when={session() === "unauthorized"}>
        <Unauthorized />
      </Match>
      <Match when={session() === "checking"}>
        <Connecting retrying={retrying()} />
      </Match>
      <Match when={mounted()} keyed>
        {({ client: c, identity }) => {
          // Bound to this view's client: a late 401 from it cannot end a newer session.
          const unauthorized = sessions.unauthorizedFor(c);
          // One inbox per session, kept across navigation (a daemon without
          // the inbox feature gets none).
          // One presence cache per session (manifest feature `presence`), fed
          // by the inbox stream when there is one, else by the board's.
          const presence = createPresence(c);
          const inbox = c.manifest && !c.manifest.features.includes("inbox") ? null : createInbox(c, unauthorized, presence);
          // "Waiting on you": one feed per session too (manifest `item.waiting`).
          const waiting = createWaiting(c, inbox, unauthorized);
          const canList = (view: string | null): view is Exclude<ListedView, "waiting"> =>
            view === "unified" || !!c.agent && (view === "mine" ||
              (view === "favorites" || view === "favorites/projects") && !!inbox && hasFavoritesView(c.manifest));
          const shared = { client: c, identity, item: unifiedItem, inbox, presence, waiting, onUnauthorized: unauthorized };
          const picker = () => BoardPicker(shared);
          return (
            <Show when={inbox?.ready() ?? true} fallback={<Connecting retry={inbox?.retryBoardCheck()} />}>
            <Shell client={c} identity={identity} inbox={inbox} waiting={waiting} route={current()} alias={renamed()}
              notify={(text) => { if (sessions.client === c) notify(text); }}
              listedItem={!!unifiedItem() && canList(current().view)} isCurrent={isCurrent} onUnauthorized={unauthorized}>
              <Show when={current().board ?? current().view} keyed fallback={picker()}>
                {(view) => {
                  if (typeof view !== "string") {
                    return BoardView({
                      ...shared, slug: view.slug, boardId: view.id, kind: view.kind, item, settings,
                      onSlug: (slug, id) => onRenamed(view, slug, id),
                    });
                  }
                  if (view === "waiting") return waiting?.ordered ? WaitingView({ ...shared, waiting }) : picker();
                  if (!canList(view)) return picker();
                  const View = view === "mine" || view === "unified" ? UnifiedView : FavoritesView;
                  return View({
                    ...shared, scope: view,
                    replaceItem(hash, boardId) {
                      replaceAddress(history.state, location.search + hash);
                      const next = route(hash);
                      if (next.unifiedItem) next.unifiedItem.boardId = boardId;
                      setCurrent(next);
                    },
                  });
                }}
              </Show>
              <Show when={inbox}>{(i) => <Show when={i().open()}>
                <InboxPanel inbox={i()} presence={presence} activeBoard={current().board?.id} />
              </Show>}</Show>
            </Shell>
            </Show>
          );
        }}
      </Match>
    </Switch>
    <Show when={question()} keyed>
      {(pending) => (
        <div class="prompt-host">
          <TokenSwitch
            agent={pending.agent ?? null}
            retry={pending.retry}
            current={mounted()?.client.agent ?? null}
            stay={() => supersede()}
            confirm={() => {
              if (pending.generation !== generation) return;
              const { token, to, consent } = pending;
              const confirmed = supersede();
              if (token === null) return;
              // Unsaved changes are asked about again unless the viewer already
              // chose Discard for this link and nothing was edited since (a
              // draft typed while the link was being checked asks): Keep
              // editing keeps the session and the draft, and the token is
              // dropped unstored; Discard (with nothing newer) adopts.
              const go = (): void =>
                whenSettledAsking(to, () => {
                  if (confirmed === generation) adoptLink(token, to, true);
                });
              if ((consent !== null && consent === guardMark()) || !navigationBlocked(to, go)) go();
            }}
          />
        </div>
      )}
    </Show>
    <Show when={leaving()}>
      {(pending) => (
        <div class="prompt-host">
          <UnsavedPrompt leave={pending()} close={() => setLeaving(null)} />
        </div>
      )}
    </Show>
    {toast()}
    </>
  );
}
