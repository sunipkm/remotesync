// The window's layout, after Telegram Desktop's: one column below the
// chat list's and the conversation's minimum widths together, two above,
// and the info panel as a third column when there's room for it too.

import { useEffect, useState } from "react";

/** The chat list's narrowest (unless snapped to avatars) and widest. */
export const LIST_MIN = 260;
export const LIST_MAX = 540;
/** The conversation's narrowest. */
export const MAIN_MIN = 380;
/** The info panel as a third column. */
export const THIRD_MIN = 292;
/** Dragging the list's edge below this snaps it to a column of avatars. */
export const SNAP_BELOW = LIST_MIN / 2;

export type Columns = "one" | "two";

export function columnsFor(width: number): Columns {
  return width < LIST_MIN + MAIN_MIN ? "one" : "two";
}

/** The window's width, as it changes. */
export function useWindowWidth(): number {
  const [w, setW] = useState(() => window.innerWidth);
  useEffect(() => {
    const on = () => setW(window.innerWidth);
    window.addEventListener("resize", on);
    return () => window.removeEventListener("resize", on);
  }, []);
  return w;
}
