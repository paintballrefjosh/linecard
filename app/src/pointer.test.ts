import { test } from "node:test";
import assert from "node:assert/strict";
import { buttonsOf, isSideButton } from "./pointer.ts";

test("each browser button maps to the remote one", () => {
  assert.equal(buttonsOf(0), 0);
  assert.equal(buttonsOf(1), 1, "left");
  assert.equal(buttonsOf(4), 2, "middle");
  assert.equal(buttonsOf(2), 4, "right");
  assert.equal(buttonsOf(8), 8, "back");
  assert.equal(buttonsOf(16), 16, "forward");
});

test("held buttons combine, and unknown ones are dropped", () => {
  assert.equal(buttonsOf(1 | 8), 1 | 8);
  assert.equal(buttonsOf(31), 31);
  assert.equal(buttonsOf(32), 0, "pen eraser");
});

test("only back and forward are side buttons", () => {
  assert.deepEqual([0, 1, 2, 3, 4, 5].filter(isSideButton), [3, 4]);
});
