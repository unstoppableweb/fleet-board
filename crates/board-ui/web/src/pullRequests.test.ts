import { describe, expect, it } from "vitest";
import { matchesPrFilter, parsePrFilter, parsePullRequest, parseRepo, pullRequestUrl } from "./pullRequests";

describe("parsePullRequest", () => {
  it("parses both forms to the canonical lowercase reference (the server's cases)", () => {
    const cases: Array<[string, string, string]> = [
      ["Owner/Repo#123", "owner/repo#123", "https://github.com/owner/repo/pull/123"],
      ["OWNER/REPO#000123", "owner/repo#123", "https://github.com/owner/repo/pull/123"],
      ["owner/...#1", "owner/...#1", "https://github.com/owner/.../pull/1"],
      ["owner/repo#2147483647", "owner/repo#2147483647", "https://github.com/owner/repo/pull/2147483647"],
      ["https://github.com/Owner/Repo/pull/123/files?diff=split#top", "owner/repo#123", "https://github.com/owner/repo/pull/123"],
      ["https://GITHUB.COM/Owner/Repo/pull/123", "owner/repo#123", "https://github.com/owner/repo/pull/123"],
      ["HTTPS://github.com/o/r/pull/9", "o/r#9", "https://github.com/o/r/pull/9"],
      ["https://github.com/Owner/Repo/pull/123?tab=files", "owner/repo#123", "https://github.com/owner/repo/pull/123"],
      ["https://github.com/Owner/Repo/pull/123#discussion", "owner/repo#123", "https://github.com/owner/repo/pull/123"],
      ["https://github.com/fleet-org/fleet_board.v2/pull/7/", "fleet-org/fleet_board.v2#7", "https://github.com/fleet-org/fleet_board.v2/pull/7"],
    ];
    for (const [raw, canonical, url] of cases) {
      const ref = parsePullRequest(raw);
      expect(ref?.canonical, raw).toBe(canonical);
      expect(ref && pullRequestUrl(ref), raw).toBe(url);
    }
    expect(parsePullRequest("Owner/Repo#42")).toEqual({ owner: "owner", repo: "repo", number: 42, canonical: "owner/repo#42" });
  });

  it("accepts the owner and repository length bounds and rejects past them", () => {
    const owner39 = `${"a".repeat(38)}x`;
    const repo100 = `${"a".repeat(99)}x`;
    expect(parsePullRequest(`${owner39}/repo#1`)).not.toBeNull();
    expect(parsePullRequest(`${owner39}a/repo#1`)).toBeNull();
    expect(parsePullRequest(`owner/${repo100}#1`)).not.toBeNull();
    expect(parsePullRequest(`owner/${repo100}a#1`)).toBeNull();
    expect(parsePullRequest("a-b-c/repo#1")).not.toBeNull();
  });

  it("rejects every invalid form the server rejects", () => {
    const invalid = [
      "",
      "owner/repo",
      "/repo#1",
      "owner/#1",
      "owner/repo#",
      "owner/repo#0",
      "owner/repo#000",
      "owner/repo#2147483648",
      "owner/repo#4294967296",
      "owner/repo#999999999999999999999999999999999",
      "owner/repo#-1",
      "owner/repo#+1",
      "owner/repo#1x",
      "owner/repo#1.0",
      "owner/repo#1e3",
      "owner/repo#1#2",
      " owner/repo#1",
      "owner/repo#1 ",
      "owner /repo#1",
      "owner/repo #1",
      "owner/repo#1\t",
      "owner/repo#1 ",
      "owner/repo#1\u0085",
      "-owner/repo#1",
      "owner-/repo#1",
      "owner--name/repo#1",
      "own_er/repo#1",
      "owner/repo name#1",
      "owner/..#1",
      "owner/.#1",
      "owner/repo/extra#1",
      "owner/repo#1/files",
      "http://github.com/owner/repo/pull/1",
      "javascript://github.com/owner/repo/pull/1",
      "https://github.com.evil/owner/repo/pull/1",
      "https://www.github.com/owner/repo/pull/1",
      "https://github.com./owner/repo/pull/1",
      "https://github.com:443/owner/repo/pull/1",
      "https://github.com:444/owner/repo/pull/1",
      "https://user@github.com/owner/repo/pull/1",
      "https://github.com@evil.example/owner/repo/pull/1",
      "https://example.com/owner/repo/pull/1",
      "https://github.com",
      "https://github.com?owner/repo/pull/1",
      "https://github.com//repo/pull/1",
      "https://github.com/owner//pull/1",
      "https://github.com/owner/../repo/pull/1",
      "https://github.com/a/./pull/1",
      "https://github.com/owner/repo/pull/1/../files",
      "https://github.com/owner/repo/pull/1 with-space",
      "https://github.com/owner/repo/pull/1?q=with space",
      "https://github.com/owner/repo/pull/1#with space",
      "https://github.com/owner/repo/pull/1/files\0",
      "https://github.com/owner/repo/pull/1?tab=\u0007",
      "https://github.com/owner/repo/issues/1",
      "https://github.com/owner/repo/pull/",
      "https://github.com/owner/repo/pull/0",
      "https://github.com/owner/repo/pull/2147483648",
      "https://github.com/owner/repo/pull/1x",
      "https://github.com/%6Fwner/repo/pull/1",
    ];
    for (const raw of invalid) expect(parsePullRequest(raw), JSON.stringify(raw)).toBeNull();
  });
});

describe("parseRepo", () => {
  it("parses owner/repo case-insensitively and rejects invalid names", () => {
    expect(parseRepo("Owner/Some_Repo.v2")).toEqual({ owner: "owner", repo: "some_repo.v2", canonical: "owner/some_repo.v2" });
    for (const raw of ["owner", "/repo", "owner/", "owner/..", "-o/r", "o/r/x", "o/r#1", "o r/x"]) expect(parseRepo(raw), raw).toBeNull();
  });
});

describe("the PR filter", () => {
  const refs = ["acme/api#7", "acme/api#12", "acme/web#3"];

  it("parses a reference (either form) or a repository; trims; invalid is no filter", () => {
    expect(parsePrFilter("  ACME/Api#12 ")).toMatchObject({ kind: "pr", ref: { canonical: "acme/api#12" } });
    expect(parsePrFilter("https://github.com/Acme/API/pull/7/files")).toMatchObject({ kind: "pr", ref: { canonical: "acme/api#7" } });
    expect(parsePrFilter("Acme/Web")).toMatchObject({ kind: "repo", repo: { canonical: "acme/web" } });
    for (const raw of ["", "   ", "acme", "acme/api#", "acme/api#0", "acme/a b", "https://example.com/acme/api/pull/1", "acme/api/x"]) {
      expect(parsePrFilter(raw), raw).toBeNull();
    }
  });

  it("matches an exact reference, or any reference in the repository", () => {
    const pr = parsePrFilter("Acme/API#12");
    const repo = parsePrFilter("acme/API");
    const web = parsePrFilter("acme/web#4");
    if (!pr || !repo || !web) throw new Error("filters should parse");
    expect(matchesPrFilter(refs, pr)).toBe(true);
    expect(matchesPrFilter(refs, repo)).toBe(true);
    expect(matchesPrFilter(refs, web)).toBe(false);
    expect(matchesPrFilter(["acme/api#1"], parsePrFilter("acme/api#12")!)).toBe(false);
    // A repository is matched whole: `acme/api` is not `acme/api-docs`.
    expect(matchesPrFilter(["acme/api-docs#1"], repo)).toBe(false);
    expect(matchesPrFilter(["acme/ap#1"], repo)).toBe(false);
    expect(matchesPrFilter(undefined, repo)).toBe(false);
    expect(matchesPrFilter([], pr)).toBe(false);
  });
});
