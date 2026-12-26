import { EntityIcon } from "../ui/EntityIcon";
export const boardMark = (board?: { id: string; icon?: string; color?: string } | null) =>
  board && <EntityIcon icon={board.icon} color={board.color} fallback={board.id} />;
