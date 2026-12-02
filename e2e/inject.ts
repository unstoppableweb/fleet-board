// Token-shaped text for the display-redaction cases. boardd
// refuses to store a token (`bat_` and 52 base32 characters) in caller text,
// so a case that checks how the page shows one stores a stand-in (a seed)
// instead, and the page receives the token text in the daemon's real
// responses: RPC results through route interception (`route.fetch`, then
// `route.fulfill`), the event streams through a `fetch` wrapper in the page
// (`route.fulfill` cannot stream). The token text never reaches the daemon;
// a write the page sends has the text turned back into its seed, unless the
// case wants the daemon to see it (`conceal: false`).
import { randomBytes } from "node:crypto";
import type { BrowserContext, Page } from "@playwright/test";

/**
 * A seed: `zqx`, six hex digits of the run, a three-digit count, then `q`s
 * up to its text's UTF-8 length, so positions the daemon reports in stored
 * text (a mention's occurrence) still fit the shown text. Valid in agent
 * names, field keys and labels; never token-shaped.
 */
const SEED = /zqx[0-9a-f]{6}[0-9]{3}q+/g;

/** `text` as it stands inside a JSON string (no quotes). */
function inJson(text: string): string {
  return JSON.stringify(text).slice(1, -1);
}

export class Shown {
  private readonly run = randomBytes(3).toString("hex");
  private readonly texts = new Map<string, string>();

  /** A stand-in the daemon stores, which the page shows as `text`. Make every seed before `install`. */
  seed(text: string): string {
    const head = `zqx${this.run}${String(this.texts.size).padStart(3, "0")}`;
    const seed = head + "q".repeat(Math.max(1, Buffer.byteLength(text) - head.length));
    this.texts.set(seed, text);
    return seed;
  }

  /** `value` (plain text) with each seed replaced by its text: for what a test reads over the API. */
  reveal(value: string): string {
    return value.replace(SEED, (seed) => this.texts.get(seed) ?? seed);
  }

  /** A JSON body with each seed replaced by its text. */
  revealJson(body: string): string {
    return body.replace(SEED, (seed) => {
      const text = this.texts.get(seed);
      return text === undefined ? seed : inJson(text);
    });
  }

  /** A JSON body with each shown text replaced by its seed (longest first). */
  concealJson(body: string): string {
    let out = body;
    for (const [seed, text] of [...this.texts].sort((a, b) => b[1].length - a[1].length)) out = out.split(inJson(text)).join(seed);
    return out;
  }

  /**
   * Shows the seeds' texts on `target`'s pages: RPC results, attachment
   * downloads' headers and the event streams. A write the page sends has
   * each text turned back into its seed, unless `conceal` is false.
   */
  async install(target: Page | BrowserContext, options: { conceal?: boolean } = {}): Promise<void> {
    const conceal = options.conceal ?? true;
    await target.route("**/api/v1/rpc", async (route) => {
      const sent = route.request().postData();
      const response = await route.fetch(conceal && sent !== null ? { postData: this.concealJson(sent) } : undefined);
      await route.fulfill({ response, body: this.revealJson(await response.text()) });
    });
    await target.route("**/api/v1/attachments/*/content", async (route) => {
      const response = await route.fetch();
      const headers = Object.fromEntries(Object.entries(response.headers()).map(([name, value]) => [name, this.reveal(value)]));
      await route.fulfill({ response, headers, body: await response.body() });
    });
    await target.addInitScript((pairs: Array<[string, string]>) => {
      const texts = new Map(pairs);
      const seed = /zqx[0-9a-f]{6}[0-9]{3}q+/g;
      const reveal = (chunk: string): string => chunk.replace(seed, (s) => (texts.has(s) ? JSON.stringify(texts.get(s)).slice(1, -1) : s));
      const original = window.fetch.bind(window);
      window.fetch = async (input: RequestInfo | URL, init?: RequestInit): Promise<Response> => {
        const response = await original(input, init);
        const url = typeof input === "string" ? input : input instanceof URL ? input.href : input.url;
        if (!/\/api\/v1\/(inbox\/)?events/.test(url) || response.body === null) return response;
        // Line by line, so a seed split across two chunks is still whole.
        let rest = "";
        const lines = new TransformStream<string, string>({
          transform(chunk, controller) {
            rest += chunk;
            const end = rest.lastIndexOf("\n");
            if (end < 0) return;
            controller.enqueue(reveal(rest.slice(0, end + 1)));
            rest = rest.slice(end + 1);
          },
          flush(controller) {
            if (rest !== "") controller.enqueue(reveal(rest));
          },
        });
        const body = response.body.pipeThrough(new TextDecoderStream()).pipeThrough(lines).pipeThrough(new TextEncoderStream());
        return new Response(body, { status: response.status, statusText: response.statusText, headers: response.headers });
      };
    }, [...this.texts]);
  }
}
