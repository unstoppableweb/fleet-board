import { EntityIcon } from "../ui/EntityIcon";
export const boardMark = (board?: { id: string; icon?: string; color?: string } | null, size?: 14 | 16 | 20) =>
  board && <EntityIcon icon={board.icon} color={board.color} size={size} fallback={board.id} />;
