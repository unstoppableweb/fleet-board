// For the maps that live as long as the page. Only views that load on use import this.
import { kept } from "./access";

/**
 * At each known end of a board, drops the ending agent's entries of it from
 * `map` (their keys start `${agent}\n`) and hands each one to `drop`.
 */
export function onBoardEnd<V>(map: Map<string, V>, boardOf: (value: V) => string | undefined, drop: (value: V, key: string) => void): void {
  kept.push((board, agent) => {
    for (const [key, value] of map) {
      if (boardOf(value) !== board || !key.startsWith(`${agent}\n`)) continue;
      map.delete(key);
      drop(value, key);
    }
  });
}
