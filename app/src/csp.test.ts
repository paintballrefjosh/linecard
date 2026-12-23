import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

// Tauri gives an inline <style> a nonce, and a nonce in the CSP turns off
// 'unsafe-inline', which xterm.js needs for the styles it creates at runtime.
test("index.html has no inline styles", () => {
  const html = readFileSync(new URL("../index.html", import.meta.url), "utf8").replace(/<!--.*?-->/gs, "");
  assert.doesNotMatch(html, /<style|\sstyle=/i);
});
