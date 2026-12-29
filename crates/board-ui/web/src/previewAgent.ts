// Previews which human agent a sign-in link token authenticates as.
import { PROTOCOL } from "./api/client";
import type { Welcome } from "./api/types";

export async function previewAgent(token: string) {
  const response = await fetch("/api/v1/hello", {
    headers: { Authorization: `Bearer ${token}`, "Board-Protocol": PROTOCOL, "Board-Client": "web" },
    cache: "no-store",
    credentials: "omit",
  });
  if (response.status === 401) return false;
  if (!response.ok) throw new Error("Sign-in check failed");
  const { agent, protocol } = await response.json() as Welcome;
  if (typeof protocol !== "number") throw new Error("Invalid sign-in reply");
  return agent?.kind === "human" ? agent : false;
}
