import assert from "node:assert/strict";
import { test } from "node:test";
import { compileProfile, findMatches, type HighlightRule } from "./highlight.ts";

const rule = (text: string, regex = false, color = "red"): HighlightRule => ({ text, color, regex });
const matching = (matchCase: boolean, line: string, ...rules: HighlightRule[]) =>
  findMatches(line, compileProfile({ id: "p", name: "p", matchCase, rules })).map(([at, len, color]) => [
    line.slice(at, at + len),
    color,
  ]);
const colored = (line: string, ...rules: HighlightRule[]) => matching(true, line, ...rules);

test("match case applies to words and regular expressions", () => {
  assert.deepEqual(colored("Up up UP", rule("up")), [["up", "red"]]);
  assert.deepEqual(colored("Off off", rule("Off", true)), [["Off", "red"]]);
  assert.equal(matching(false, "Up up UP", rule("up")).length, 3);
  assert.equal(matching(false, "Off off", rule("Off", true)).length, 2);
});

test("a regular expression starting with (?i) ignores case", () => {
  assert.deepEqual(colored("Off off", rule("(?i)off", true)), [
    ["Off", "red"],
    ["off", "red"],
  ]);
  assert.deepEqual(colored("(?i)", rule("(?i)")), [["(?i)", "red"]], "a plain word is taken literally");
  assert.deepEqual(colored("anything", rule("(?i)", true)), []);
});

test("a later rule colors what an earlier one left of its match", () => {
  const speed = rule("auto", false, "blue");
  const rest = rule("not.*|initializing.?|Off|1024|768|des|des56.*", true);
  assert.deepEqual(colored("notconnect 20 auto x", speed, rest), [
    ["notconnect 20 ", "red"],
    ["auto", "blue"],
    [" x", "red"],
  ]);
});
