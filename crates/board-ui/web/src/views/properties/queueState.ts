import { createSignal } from "solid-js";
import type { ItemQueue } from "./queue";

export const [queues, setQueues] = createSignal(new Map<string, ItemQueue>(), { equals: false });
