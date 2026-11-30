/** Mouse input for the remote screen of a VNC or RDP session. */

/** `MouseEvent.buttons` (left 1, right 2, middle 4, back 8, forward 16) → ours
 *  (left 1, middle 2, right 4, back 8, forward 16). */
export const buttonsOf = (b: number) => (b & 1) | ((b & 4) >> 1) | ((b & 2) << 1) | (b & 24);

/** Whether `MouseEvent.button` is a side button (3 back, 4 forward), which the
 *  webview would otherwise use to move through its history. */
export const isSideButton = (button: number) => button === 3 || button === 4;
