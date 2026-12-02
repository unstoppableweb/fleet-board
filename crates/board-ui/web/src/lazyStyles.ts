// A lazy chunk's stylesheets load with it (per-chunk CSS, `vite.config.ts`):
// Vite's preload adds a `<link rel="stylesheet">` and fails the import when
// the stylesheet fails, but it skips any stylesheet already linked, the failed
// link included. So every dynamic import that retries after a failure goes
// through `withStyles`, which first links each failed stylesheet again and
// waits for it; otherwise the retried chunk would render unstyled for the rest
// of the session (docs/agents/web.md, "Build shape").

/** Stylesheet links that failed to load (an `error` event, which does not bubble, caught on the way down). */
const failedSheets = new Set<HTMLLinkElement>();
if (typeof document !== "undefined") {
  document.addEventListener(
    "error",
    (event) => {
      const link = event.target;
      if (link instanceof HTMLLinkElement && link.rel === "stylesheet") failedSheets.add(link);
    },
    true,
  );
}

/** The relink in flight: every caller waits for the same one, so none renders before its stylesheet is back. */
let relinking: Promise<void> | undefined;

/** Links each failed stylesheet again, in its place; rejects if one fails again (its new link is then recorded). */
function relinkFailedSheets(): Promise<void> {
  if (relinking !== undefined) return relinking;
  if (failedSheets.size === 0) return Promise.resolve();
  const failed = [...failedSheets];
  relinking = Promise.all(
    failed.map(
      (old) =>
        new Promise<void>((resolve, reject) => {
          const link = document.createElement("link");
          link.rel = "stylesheet";
          if (old.crossOrigin !== null) link.crossOrigin = old.crossOrigin;
          link.href = old.href;
          // The old link leaves the record only once its replacement has settled.
          link.addEventListener(
            "load",
            () => {
              failedSheets.delete(old);
              resolve();
            },
            { once: true },
          );
          link.addEventListener(
            "error",
            () => {
              failedSheets.delete(old);
              reject(new Error("stylesheet failed"));
            },
            { once: true },
          );
          old.replaceWith(link);
        }),
    ),
  )
    .then(() => undefined)
    .finally(() => {
      relinking = undefined;
    });
  return relinking;
}

/** `load()` (a dynamic import) once every stylesheet that failed before is linked again. */
export function withStyles<T>(load: () => Promise<T>): Promise<T> {
  return relinkFailedSheets().then(load);
}
