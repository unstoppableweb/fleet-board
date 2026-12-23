// For the maps that live as long as the page. Only views that load on use import this.
import { onEnd } from "./access";

/**
 * At each end of a board, drops the signed-in agent's entries of it from `map`
 * (their keys start `${agent}\n`) and hands each one to `drop`.
 */
export function onBoardEnd<V>(map: Map<string, V>, boardOf: (value: V) => string | undefined, drop: (value: V, key: string) => void): void {
  onEnd((board, agent) => {
    if (!board) return;
    for (const [key, value] of map) {
      if (boardOf(value) !== board || !key.startsWith(`${agent}\n`)) continue;
      map.delete(key);
      drop(value, key);
    }
  });
}
