import { ApiError, newIdempotencyKey } from "./client";
import type { UploadMeta } from "./types";

export function uploadHeaders(meta: UploadMeta, file: Blob, limit?: number): Record<string, string> {
  if (typeof limit === "number" && Number.isFinite(limit) && limit > 0 && file.size > limit) {
    throw new ApiError({ code: "invalid_request", message: "the file is too large", details: { reason: "too_large", limit }, retryable: false }, 0);
  }
  const extra: Record<string, string> = {
    "X-Board-Item": meta.item,
    "X-Board-Attachment-Name": encodeURIComponent(meta.name),
    "X-Board-Idempotency-Key": meta.idempotency_key ?? newIdempotencyKey(),
  };
  if (meta.comment !== undefined) extra["X-Board-Comment"] = meta.comment;
  const type = meta.content_type ?? file.type;
  if (type) extra["Content-Type"] = type;
  if (meta.if_owner !== undefined) extra["X-Board-If-Owner"] = meta.if_owner ?? "none";
  return extra;
}
