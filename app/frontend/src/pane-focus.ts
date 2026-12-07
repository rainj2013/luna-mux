// Pure helpers for resolving pointer focus targets across reparented pane hosts.
// Pane content is mounted into detached hosts and moved into `[data-pane-slot]` containers,
// so React events no longer bubble through MuxLayout. Resolving via DOM ancestry ensures
// clicking inside an already-active unread pane still triggers focus and clears unread state.

export interface PaneSlotElementLike {
  dataset?: { paneSlot?: string }
  closest?(selector: string): PaneSlotElementLike | null
}

export function resolvePointerPane<T extends { id: string }>(
  button: number,
  target: PaneSlotElementLike | null | undefined,
  panes: readonly T[],
): T | undefined {
  if (button !== 0 || !target || typeof target.closest !== 'function') return undefined
  const paneId = target.closest('[data-pane-slot]')?.dataset?.paneSlot
  if (!paneId) return undefined
  return panes.find((item) => item.id === paneId)
}
