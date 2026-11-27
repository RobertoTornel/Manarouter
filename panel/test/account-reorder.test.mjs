// Pins the account routing-order contract of the providers view.
//
// The relay walks a provider's candidates by ascending numeric priority after filtering for
// eligibility and moving billed accounts behind free ones. What is pinned here:
//
//   * effective order is priority-first, with configuration order as the stable tiebreak;
//   * dragging one row before/after another produces exactly that new order from the visible
//     effective order, never from the config file's authored order;
//   * priorities renumber contiguously from zero, because the snapshot sorts on the number and
//     sparse gaps would let an untouched row keep an old rank;
//   * a drop that does not move anything is a no-op.
//
// Module-level helpers only — no DOM, no backend calls.
//
// Run: node --test panel/test/account-reorder.test.mjs

import test from 'node:test';
import assert from 'node:assert/strict';

import {
  accountPriority,
  orderedAccounts,
  movedAccountOrder,
  accountPrioritiesForOrder,
} from '../view-providers.js';

const acc = (id, priority = 0) => ({ id, priority });

test('accountPriority treats missing and non-numeric as zero', () => {
  assert.equal(accountPriority(undefined), 0);
  assert.equal(accountPriority(null), 0);
  assert.equal(accountPriority({}), 0);
  assert.equal(accountPriority({ priority: 'x' }), 0);
  assert.equal(accountPriority({ priority: 3 }), 3);
  assert.equal(accountPriority({ priority: -2 }), -2);
});

test('orderedAccounts is stable priority-first order', () => {
  const input = [
    acc('b', 2),
    acc('a', 0),
    acc('c', 1),
    acc('d'), // defaults to 0, ties keep authored order
  ];
  assert.deepEqual(orderedAccounts(input).map((a) => a.id), ['a', 'd', 'c', 'b']);
});

test('orderedAccounts tolerates a non-array input', () => {
  assert.deepEqual(orderedAccounts(null), []);
  assert.deepEqual(orderedAccounts(undefined), []);
});

test('movedAccountOrder moves a row before its target', () => {
  assert.deepEqual(movedAccountOrder(['a', 'b', 'c', 'd'], 'd', 'b'), ['a', 'd', 'b', 'c']);
  assert.deepEqual(movedAccountOrder(['a', 'b', 'c'], 'a', 'c'), ['b', 'a', 'c']);
});

test('movedAccountOrder moves a row after its target', () => {
  assert.deepEqual(movedAccountOrder(['a', 'b', 'c', 'd'], 'a', 'b', true), ['b', 'a', 'c', 'd']);
  assert.deepEqual(movedAccountOrder(['a', 'b', 'c'], 'c', 'a', true), ['a', 'c', 'b']);
});

test('movedAccountOrder is a no-op for missing, equal, or out-of-list ids', () => {
  const base = ['a', 'b', 'c'];
  assert.deepEqual(movedAccountOrder(base, 'a', 'a'), base);
  assert.deepEqual(movedAccountOrder(base, 'nope', 'a'), base);
  assert.deepEqual(movedAccountOrder(base, 'a', 'nope'), base);
});

test('accountPrioritiesForOrder renumbers contiguously from zero', () => {
  assert.deepEqual(accountPrioritiesForOrder(['c', 'a', 'b']), [
    { id: 'c', priority: 0 },
    { id: 'a', priority: 1 },
    { id: 'b', priority: 2 },
  ]);
});

test('a dragged order round-trips to a contiguous priority set', () => {
  const start = ['a', 'b', 'c', 'd'];
  const afterDrag = movedAccountOrder(start, 'd', 'b');
  const ranked = accountPrioritiesForOrder(afterDrag);
  assert.deepEqual(ranked.map((r) => r.id), ['a', 'd', 'b', 'c']);
  assert.deepEqual(ranked.map((r) => r.priority), [0, 1, 2, 3]);
});
