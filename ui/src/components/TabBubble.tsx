// The tabs, floating at the bottom of the list column. With the list
// snapped to avatars, one button that opens them sideways; they close on a
// choice, a click elsewhere, Escape, or after a few idle seconds.

import { useEffect, useRef, useState } from "react";
import { ArrowsDownUpIcon, ChatCircleIcon, DevicesIcon, GearSixIcon, UsersIcon } from "@phosphor-icons/react";
import type { Tab } from "../App";

const TABS: [Tab, string, typeof ChatCircleIcon][] = [
  ["chats", "Chats", ChatCircleIcon],
  ["people", "People", UsersIcon],
  ["devices", "Devices", DevicesIcon],
  ["transfers", "Transfers", ArrowsDownUpIcon],
  ["settings", "Settings", GearSixIcon],
];
/** How long the opened bubble waits for a choice (paused while pointed at). */
const IDLE_MS = 4000;

export function TabBubble({ tab, go, badges, narrow, compact }: {
  tab: Tab;
  go: (t: Tab) => void;
  badges: Partial<Record<Tab, number>>;
  /** The list is snapped to avatars. */
  narrow: boolean;
  /** Too narrow for labels. */
  compact: boolean;
}) {
  const [open, setOpen] = useState(false);
  const [hover, setHover] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => { if (!narrow) setOpen(false); }, [narrow]);
  useEffect(() => {
    if (!open) return;
    const t = hover ? null : setTimeout(() => setOpen(false), IDLE_MS);
    const away = (e: MouseEvent) => { if (!ref.current?.contains(e.target as Node)) setOpen(false); };
    const esc = (e: KeyboardEvent) => { if (e.key === "Escape") setOpen(false); };
    window.addEventListener("mousedown", away);
    window.addEventListener("keydown", esc);
    return () => {
      if (t) clearTimeout(t);
      window.removeEventListener("mousedown", away);
      window.removeEventListener("keydown", esc);
    };
  }, [open, hover]);

  const total = Object.values(badges).reduce((a, b) => a + (b ?? 0), 0);
  const choose = (t: Tab) => { go(t); setOpen(false); };
  const bubble = (cls: string) => (
    <div className={`tabs-bubble ${cls}`} role="tablist" aria-label="Sections"
      onMouseEnter={() => setHover(true)} onMouseLeave={() => setHover(false)}
      // The bubble floats over the list: scrolling on it scrolls the list.
      onWheel={(e) => ref.current?.closest(".list-col")?.querySelector(".list-scroll")?.scrollBy({ top: e.deltaY })}
      onKeyDown={(e) => {
        if (e.key !== "ArrowLeft" && e.key !== "ArrowRight") return;
        const i = TABS.findIndex(([k]) => k === tab);
        const next = TABS[(i + (e.key === "ArrowRight" ? 1 : TABS.length - 1)) % TABS.length][0];
        go(next);
        (e.currentTarget.querySelectorAll("button")[TABS.findIndex(([k]) => k === next)] as HTMLButtonElement | undefined)?.focus();
      }}>
      {TABS.map(([id, label, Icon]) => {
        const n = badges[id] ?? 0;
        return (
          <button key={id} role="tab" aria-selected={tab === id} className={`tab-btn ${tab === id ? "on" : ""}`}
            title={label} aria-label={n ? `${label} (${n})` : label} onClick={() => choose(id)}>
            <Icon size={19} weight={tab === id ? "fill" : "regular"} />
            <span className="tab-label">{label}</span>
            {n > 0 && <span className="count">{n > 99 ? "99+" : n}</span>}
          </button>
        );
      })}
    </div>
  );

  if (!narrow) return <div ref={ref}>{bubble(compact ? "compact" : "")}</div>;
  const Current = TABS.find(([k]) => k === tab)?.[2] ?? ChatCircleIcon;
  return (
    <div ref={ref}>
      {open ? bubble("floating") : (
        <button className="tabs-dot" title="Sections" aria-label="Sections" aria-expanded={false} onClick={() => setOpen(true)}>
          <Current size={20} weight="fill" />
          {total > 0 && <span className="count">{total > 99 ? "99+" : total}</span>}
        </button>
      )}
    </div>
  );
}
