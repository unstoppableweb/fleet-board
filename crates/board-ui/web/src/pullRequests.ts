// Pull-request references (ARCHITECTURE §3 "Pull-request references"): the
// client-side parser for the canonical form, the GitHub URL built from it,
// and the board's PR filter. The rules mirror `board-core`'s `refs.rs`: the
// server stays the authority (writes send what the user typed and show the
// server's `invalid_request`); the client parses only to link a card's
// reference and to filter loaded cards. Framework-agnostic and unit-tested.

/** A GitHub repository, lowercased (GitHub names are case-insensitive). */
export interface RepoRef {
  owner: string;
  repo: string;
  /** `owner/repo`. */
  canonical: string;
}

/** A GitHub pull request: its repository and a number in 1..2^31−1. */
export interface PullRequestRef extends RepoRef {
  number: number;
  /** `owner/repo#123`. */
  canonical: string;
}

const MAX_NUMBER = 2_147_483_647;
const OWNER = /^[A-Za-z0-9](?:[A-Za-z0-9]|-(?=[A-Za-z0-9])){0,38}$/;
const REPO = /^[A-Za-z0-9._-]{1,100}$/;
const DIGITS = /^[0-9]+$/;
// Rust's `char::is_whitespace` or `char::is_control`.
const SPACE_OR_CONTROL = /[\s\p{Cc}]/u;

function repoOf(owner: string, repo: string): RepoRef | null {
  if (!OWNER.test(owner) || owner.length > 39) return null;
  if (!REPO.test(repo) || repo === "." || repo === "..") return null;
  const o = owner.toLowerCase();
  const r = repo.toLowerCase();
  return { owner: o, repo: r, canonical: `${o}/${r}` };
}

function withNumber(repo: RepoRef, raw: string): PullRequestRef | null {
  if (!DIGITS.test(raw)) return null;
  // Leading zeros are allowed (`#007` is 7); anything past 2^31−1 is not.
  const digits = raw.replace(/^0+(?=.)/, "");
  if (digits.length > 10) return null;
  const number = Number(digits);
  if (number < 1 || number > MAX_NUMBER) return null;
  return { owner: repo.owner, repo: repo.repo, number, canonical: `${repo.canonical}#${number}` };
}

/** Parses `owner/repo` (case-insensitive) to its canonical form, or null. */
export function parseRepo(raw: string): RepoRef | null {
  const slash = raw.indexOf("/");
  if (slash < 0) return null;
  return repoOf(raw.slice(0, slash), raw.slice(slash + 1));
}

function parseUrl(raw: string): PullRequestRef | null {
  const sep = raw.indexOf("://");
  if (raw.slice(0, sep).toLowerCase() !== "https") return null;
  const rest = raw.slice(sep + 3);
  const authorityEnd = rest.search(/[/?#]/);
  const authority = authorityEnd < 0 ? rest : rest.slice(0, authorityEnd);
  if (authority.toLowerCase() !== "github.com" || authorityEnd < 0 || rest[authorityEnd] !== "/") return null;
  const suffix = rest.slice(authorityEnd);
  const pathEnd = suffix.search(/[?#]/);
  const path = suffix.slice(1, pathEnd < 0 ? suffix.length : pathEnd);
  const segments = path.split("/");
  if (segments.some((segment) => segment === "." || segment === "..")) return null;
  const [owner, repo, pull, number] = segments;
  if (owner === undefined || repo === undefined || pull !== "pull" || number === undefined) return null;
  const parsed = repoOf(owner, repo);
  return parsed === null ? null : withNumber(parsed, number);
}

/**
 * Parses `owner/repo#123` or `https://github.com/owner/repo/pull/123` (with an
 * optional trailing path, query or fragment) to its canonical form, or null.
 * Owner and repo are lowercased; no surrounding whitespace is accepted.
 */
export function parsePullRequest(raw: string): PullRequestRef | null {
  if (SPACE_OR_CONTROL.test(raw)) return null;
  if (raw.includes("://")) return parseUrl(raw);
  const hash = raw.indexOf("#");
  if (hash < 0 || raw.indexOf("#", hash + 1) >= 0) return null;
  const repo = parseRepo(raw.slice(0, hash));
  return repo === null ? null : withNumber(repo, raw.slice(hash + 1));
}

/**
 * The pull request's GitHub address, built only from the parsed parts
 * (validated owner, repo and number), never from the raw string.
 */
export function pullRequestUrl(ref: PullRequestRef): string {
  return `https://github.com/${ref.owner}/${ref.repo}/pull/${ref.number}`;
}

/** What the board's PR filter narrows to: one reference, or any in a repository. */
export type PrFilter = { kind: "pr"; ref: PullRequestRef } | { kind: "repo"; repo: RepoRef };

/**
 * The PR filter's input: a reference (either form) filters to tasks carrying
 * it, `owner/repo` to tasks with any reference in that repository. Surrounding
 * whitespace is ignored; anything else invalid is null (no filter).
 */
export function parsePrFilter(raw: string): PrFilter | null {
  const text = raw.trim();
  if (text === "") return null;
  if (text.includes("#") || text.includes("://")) {
    const ref = parsePullRequest(text);
    return ref === null ? null : { kind: "pr", ref };
  }
  if (SPACE_OR_CONTROL.test(text)) return null;
  const repo = parseRepo(text);
  return repo === null ? null : { kind: "repo", repo };
}

/** Whether a card's references (canonical strings, as the wire carries them) match the filter. */
export function matchesPrFilter(refs: readonly string[] | undefined, filter: PrFilter): boolean {
  if (refs === undefined || refs.length === 0) return false;
  if (filter.kind === "pr") return refs.includes(filter.ref.canonical);
  const prefix = `${filter.repo.canonical}#`;
  // Canonical strings: the repository is everything before the `#`.
  return refs.some((ref) => ref.startsWith(prefix));
}

/** The references a card shows (the first `max`, default two) and how many more it has. */
export function compactRefs(refs: readonly string[] | undefined, max = 2): { shown: readonly string[]; more: number } {
  const all = refs ?? [];
  return { shown: all.slice(0, max), more: Math.max(0, all.length - max) };
}
