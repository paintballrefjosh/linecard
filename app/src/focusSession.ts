/** What a session takes the keyboard with: a terminal's input, or a remote
 *  screen. */
const INPUT = "textarea.xterm-helper-textarea, canvas";

/** After the tab has rendered, and again in case that was too soon. */
function justAfter(run: () => void) {
  requestAnimationFrame(run);
  window.setTimeout(run, 60);
}

/** Put the keyboard in a tab's session, given the tab's content once it
 *  exists. Opening or selecting a tab leaves focus where it was (the
 *  connection tree, the tab itself), so this runs just after. A login or host
 *  key prompt that already has the keyboard keeps it. */
export function focusSession(content: () => ParentNode | undefined, schedule = justAfter) {
  schedule(() => {
    const el = content();
    if (!el || el.querySelector(".session-prompt :focus")) return;
    el.querySelector<HTMLElement>(INPUT)?.focus();
  });
}
