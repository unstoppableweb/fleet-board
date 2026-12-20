// RPC for the e2e harness, without the `board` CLI: the local administrator
// over the Unix socket (no token) and agents over loopback TCP (their token).
// Tokens never reach an error message, a log line or a URL.
import { request } from "node:http";

export const PROTOCOL = "4";

/** The human agent global setup registers; the UI signs in as it. */
export const E2E_HUMAN = "e2e-human";

/**
 * The baseline global setup seeds (as the human agent, one call at a time, so
 * item numbers are fixed). Tests only read it; a test that writes makes its
 * own board.
 */
export const SEED = {
  board: "e2e",
  /** Agents that own and subscribe to the seeded items (auto-joined by that). */
  builder: "e2e-builder",
  reviewer: "e2e-reviewer",
  instructions: "# How we work\n\nClaim a task before you edit it.\nMove it to In Review with a message.\n\n<b>raw html stays text</b>",
  labels: { bug: "#d64545", feature: "#2f86d6", ui: "#7c5cdb" },
} as const;

export interface AgentRef {
  id: string;
  name: string;
  kind: string;
  display_name?: string;
}

/** An agent registered by the harness. The token lives only in memory or the 0600 state file. */
export interface Credential {
  agent: AgentRef;
  token: string;
}

/** A failed call: the method, HTTP status and error code (never the request headers). */
export class RpcError extends Error {
  constructor(
    readonly method: string,
    readonly status: number,
    readonly code: string,
    message: string,
  ) {
    super(`${method} failed (${status} ${code}): ${message}`);
    this.name = "RpcError";
  }
}

interface Envelope {
  ok?: boolean;
  result?: unknown;
  error?: { code?: string; message?: string };
}

function unwrap(method: string, status: number, text: string): unknown {
  let body: Envelope | null = null;
  try {
    body = JSON.parse(text) as Envelope;
  } catch {
    body = null;
  }
  if (status >= 200 && status < 300 && body?.ok === true) return body.result;
  throw new RpcError(method, status, body?.error?.code ?? "unknown", body?.error?.message ?? "unexpected RPC response");
}

function unixRpc(
  socket: string,
  method: string,
  params: Record<string, unknown>,
  token?: string,
): Promise<any> {
  const payload = JSON.stringify({ method, params });
  const headers: Record<string, string | number> = {
    "Board-Protocol": PROTOCOL,
    "Content-Type": "application/json",
    "Content-Length": Buffer.byteLength(payload),
  };
  if (token !== undefined) headers.Authorization = `Bearer ${token}`;
  return new Promise((resolve, reject) => {
    const req = request(
      {
        socketPath: socket,
        path: "/api/v1/rpc",
        method: "POST",
        headers,
        timeout: 15_000,
      },
      (res) => {
        const chunks: Buffer[] = [];
        res.on("data", (chunk: Buffer) => chunks.push(chunk));
        res.on("end", () => {
          try {
            resolve(unwrap(method, res.statusCode ?? 0, Buffer.concat(chunks).toString("utf8")));
          } catch (error) {
            reject(error);
          }
        });
        res.on("error", reject);
      },
    );
    req.on("timeout", () => req.destroy(new Error(`${method} over the Unix socket timed out`)));
    req.on("error", (error) => reject(new Error(`${method} over the Unix socket failed: ${error.message}`)));
    req.end(payload);
  });
}

/**
 * Calls `method` as the local administrator: over the Unix socket with no
 * Authorization header (ARCHITECTURE §4 access matrix, §9).
 */
export function adminRpc(socket: string, method: string, params: Record<string, unknown> = {}): Promise<any> {
  return unixRpc(socket, method, params);
}

/**
 * Calls `method` as an authenticated agent over the Unix socket (unthrottled
 * local CLI path, ARCHITECTURE §4).
 */
export function unixAgentRpc(
  socket: string,
  token: string,
  method: string,
  params: Record<string, unknown> = {},
): Promise<any> {
  return unixRpc(socket, method, params, token);
}

/** Registers an agent as the local administrator; the token is returned once. */
export async function registerAgent(
  socket: string,
  name: string,
  kind: "human" | "agent",
  displayName?: string,
): Promise<Credential> {
  const params: Record<string, unknown> = { name, kind };
  if (displayName) params.display_name = displayName;
  const result = (await adminRpc(socket, "register_agent", params)) as { agent?: AgentRef; token?: string };
  if (!result.agent || typeof result.token !== "string" || !result.token.startsWith("bat_")) {
    throw new Error("register_agent answered without an agent or a token");
  }
  return { agent: result.agent, token: result.token };
}

/**
 * Uploads a file as the agent holding `token` (`PUT /api/v1/attachments`,
 * the raw bytes as the body); resolves to `{ attachment, cursor, replayed }`.
 */
export async function agentUpload(
  httpUrl: string,
  token: string,
  meta: { item: string; name: string; type?: string; comment?: string },
  bytes: Uint8Array,
): Promise<any> {
  const headers: Record<string, string> = {
    Authorization: `Bearer ${token}`,
    "Board-Protocol": PROTOCOL,
    "X-Board-Item": meta.item,
    "X-Board-Attachment-Name": encodeURIComponent(meta.name),
  };
  if (meta.type) headers["Content-Type"] = meta.type;
  if (meta.comment) headers["X-Board-Comment"] = meta.comment;
  const response = await fetch(`${httpUrl}/api/v1/attachments`, { method: "PUT", headers, body: bytes });
  return unwrap("upload", response.status, await response.text());
}

/** Calls `method` as the agent holding `token`, over loopback TCP. */
export async function agentRpc(httpUrl: string, token: string, method: string, params: Record<string, unknown>): Promise<any> {
  const response = await fetch(`${httpUrl}/api/v1/rpc`, {
    method: "POST",
    headers: {
      Authorization: `Bearer ${token}`,
      "Board-Protocol": PROTOCOL,
      "Content-Type": "application/json",
    },
    body: JSON.stringify({ method, params }),
  });
  return unwrap(method, response.status, await response.text());
}
