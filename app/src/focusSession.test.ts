import assert from "node:assert/strict";
import { test } from "node:test";
import { focusSession } from "./focusSession.ts";

/** A tab's content, as far as focusSession looks at it. */
function tab({ input = true, promptFocused = false } = {}) {
  const t = {
    focused: 0,
    input,
    el: {
      querySelector(selector: string) {
        if (selector.includes(":focus")) return promptFocused ? {} : null;
        return t.input ? { focus: () => t.focused++ } : null;
      },
    } as unknown as ParentNode,
  };
  return t;
}

/** Collects what was scheduled, to run it when the test says. */
function later() {
  const queue: (() => void)[] = [];
  return { schedule: (run: () => void) => void queue.push(run), run: () => queue.forEach((f) => f()) };
}

test("a new tab's session takes the keyboard once it has rendered", () => {
  const t = tab();
  let rendered = false;
  const l = later();
  focusSession(() => (rendered ? t.el : undefined), l.schedule);
  assert.equal(t.focused, 0, "not before the tab is there");
  rendered = true;
  l.run();
  assert.equal(t.focused, 1);
});

test("a prompt that has the keyboard keeps it", () => {
  const t = tab({ promptFocused: true });
  const l = later();
  focusSession(() => t.el, l.schedule);
  l.run();
  assert.equal(t.focused, 0);
});

test("a tab with nothing to type into is left alone", () => {
  const t = tab({ input: false });
  const l = later();
  focusSession(() => t.el, l.schedule);
  assert.doesNotThrow(l.run);
  assert.equal(t.focused, 0);
});
