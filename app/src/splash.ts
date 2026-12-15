/** The splash in index.html covers the window until the app has its first real state. */

/** Fades the splash out and removes it. */
export function hideSplash() {
  const el = document.getElementById("splash");
  if (!el) return;
  el.classList.add("done");
  window.setTimeout(() => el.remove(), 200);
}

/** Startup failed: say why on the splash instead of leaving it spinning. */
export function splashError(message: string) {
  const err = document.getElementById("splash-error");
  if (err) {
    err.textContent = message;
    err.hidden = false;
  }
  const bar = document.getElementById("splash-bar");
  if (bar) bar.hidden = true;
  const text = document.getElementById("splash-text");
  if (text) text.textContent = "Linecard could not start";
}
