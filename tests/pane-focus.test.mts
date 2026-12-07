import assert from 'node:assert/strict'
import test from 'node:test'
import { resolvePointerPane, type PaneSlotElementLike } from '../app/frontend/src/pane-focus.ts'

function slotElement(paneSlot?: string): PaneSlotElementLike {
  const slot: PaneSlotElementLike = {
    dataset: paneSlot === undefined ? {} : { paneSlot },
    closest: (selector) => (selector === '[data-pane-slot]' && paneSlot ? slot : null),
  }
  return slot
}

function childInside(slot: PaneSlotElementLike): PaneSlotElementLike {
  return {
    closest: (selector) => slot.closest?.(selector) ?? null,
  }
}

test('left-clicking inside a reparented pane host resolves its pane even when already active', () => {
  const panes = [{ id: 'pane-1', key: 'pane-1' }, { id: 'pane-2', key: 'pane-2' }]
  const terminalCanvas = childInside(slotElement('pane-1'))
  assert.deepEqual(resolvePointerPane(0, terminalCanvas, panes), panes[0])
})

test('non-primary mouse buttons do not steal focus or clear unread attention', () => {
  const panes = [{ id: 'pane-1' }]
  const target = childInside(slotElement('pane-1'))
  assert.equal(resolvePointerPane(2, target, panes), undefined)
  assert.equal(resolvePointerPane(1, target, panes), undefined)
})

test('clicks outside pane slots or on stale slot ids return undefined', () => {
  const panes = [{ id: 'pane-1' }]
  assert.equal(resolvePointerPane(0, slotElement(undefined), panes), undefined)
  assert.equal(resolvePointerPane(0, childInside(slotElement('removed-pane')), panes), undefined)
  assert.equal(resolvePointerPane(0, null, panes), undefined)
})
