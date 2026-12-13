import { useEffect, useRef, useState, type ReactNode } from "react";

export interface MenuItem {
  label: string;
  onClick: () => void;
  danger?: boolean;
}

/** A button that opens a small dropdown menu. `label` names it (tooltip
 *  and screen readers): "More", unless said otherwise. */
export function Menu({ button, items, label = "More", text = false }: {
  button: ReactNode;
  items: MenuItem[];
  label?: string;
  /** The button shows text (not just an icon). */
  text?: boolean;
}) {
  const [open, setOpen] = useState(false);
  const ref = useRef<HTMLDivElement>(null);
  useEffect(() => {
    if (!open) return;
    const close = (e: MouseEvent) => { if (!ref.current?.contains(e.target as Node)) setOpen(false); };
    window.addEventListener("mousedown", close);
    return () => window.removeEventListener("mousedown", close);
  }, [open]);
  return (
    <div ref={ref} style={{ position: "relative" }}>
      <button className={text ? "btn" : "btn ghost icon"} title={label} aria-label={label} aria-haspopup="menu" aria-expanded={open}
        onClick={() => setOpen(!open)}>{button}</button>
      {open && <PopupList items={items} close={() => setOpen(false)} style={{ right: 0, top: 32 }} />}
    </div>
  );
}

/** A right-click menu at the pointer. */
export function ContextMenu({ at, items, close }: { at: { x: number; y: number }; items: MenuItem[]; close: () => void }) {
  useEffect(() => {
    const c = () => close();
    window.addEventListener("mousedown", c);
    window.addEventListener("blur", c);
    return () => { window.removeEventListener("mousedown", c); window.removeEventListener("blur", c); };
  }, [close]);
  return <PopupList items={items} close={close} style={{ position: "fixed", left: at.x, top: at.y }} />;
}

function PopupList({ items, close, style }: { items: MenuItem[]; close: () => void; style: React.CSSProperties }) {
  return (
    <div
      role="menu"
      onMouseDown={(e) => e.stopPropagation()}
      style={{
        position: "absolute", zIndex: 60, minWidth: 160, padding: 5, borderRadius: 8,
        background: "var(--raised)", border: "1px solid var(--border)", boxShadow: "0 10px 30px var(--shadow)", ...style,
      }}
    >
      {items.map((it) => (
        <button
          key={it.label}
          role="menuitem"
          className={`btn ghost ${it.danger ? "danger-text" : ""}`}
          style={{ width: "100%", justifyContent: "flex-start", color: it.danger ? "var(--danger)" : "var(--text)" }}
          onClick={() => { close(); it.onClick(); }}
        >
          {it.label}
        </button>
      ))}
    </div>
  );
}
