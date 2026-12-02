// A count of the Markdown parser's and the redaction's loop steps, for tests
// only: the linearity tests assert how the count grows
// with the input, which is deterministic where wall-clock time is not. Off
// in the app (one property check per step).

export const work = { on: false, steps: 0 };

/** Counts the steps `run` takes. */
export function countWork(run: () => void): number {
  work.on = true;
  work.steps = 0;
  try {
    run();
    return work.steps;
  } finally {
    work.on = false;
  }
}
