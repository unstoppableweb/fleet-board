import { type ApiClient, ApiError, newIdempotencyKey } from "./client";
import type { UploadMeta } from "./types";

export function uploadRequest(client: ApiClient, meta: UploadMeta, file: Blob, signal?: AbortSignal): RequestInit {
  const limit = client.manifest?.limits?.attachment_max_bytes;
  if (typeof limit === "number" && Number.isFinite(limit) && limit > 0 && file.size > limit) {
    throw new ApiError({ code: "invalid_request", message: "the file is too large", details: { reason: "too_large", limit }, retryable: false }, 0);
  }
  const extra: Record<string, string> = {
    "X-Board-Item": meta.item,
    "X-Board-Attachment-Name": encodeURIComponent(meta.name),
    "X-Board-Idempotency-Key": meta.idempotency_key ?? newIdempotencyKey(),
  };
  if (meta.comment !== undefined) extra["X-Board-Comment"] = meta.comment;
  const csv = /\.csv$/i.test(meta.name) && ["", "application/vnd.ms-excel", "application/octet-stream", "text/plain"].includes(file.type);
  const type = meta.content_type ?? (csv ? "text/csv" : file.type);
  if (type) extra["Content-Type"] = type;
  if (meta.if_owner !== undefined) extra["X-Board-If-Owner"] = meta.if_owner ?? "none";
  if (meta.if_board?.startsWith("brd_")) extra["X-Board-If-Board"] = meta.if_board;
  return { method: "PUT", headers: client.headers(extra), body: file, signal };
}
