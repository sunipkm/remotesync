// Small pieces the screens share.

import type { ReactNode } from "react";
import { DesktopIcon, LaptopIcon, MagnifyingGlassIcon, HardDrivesIcon, TerminalWindowIcon } from "@phosphor-icons/react";
import type { Peer, Role } from "../types";

/** "Sends only" / "Receives only" next to a device that can't do both. */
export function RoleBadge({ role }: { role: Role }) {
  if (role === "both") return null;
  return (
    <span className="role-badge" title={role === "sender" ? "Sends only" : "Receives only"}>
      {role === "sender" ? "Sends only" : "Receives only"}
    </span>
  );
}

/** A device's icon, with its online dot. */
export function DevIcon({ p, size = 38, server = false }: { p: { online: boolean; away?: boolean; name?: string; cli?: boolean }; size?: number; server?: boolean }) {
  const Icon = p.cli ? TerminalWindowIcon : server ? HardDrivesIcon : /mbp|book|laptop/i.test(p.name ?? "") ? LaptopIcon : DesktopIcon;
  return (
    <div className="devicon" style={{ width: size, height: size }}>
      <Icon size={Math.round(size * 0.5)} />
      <span className={`d ${p.online ? (p.away ? "st-away" : "st-active") : "st-offline"}`} />
    </div>
  );
}

export const isServerLike = (p: Peer) => p.role !== "both";

export function Switch({ on, set, label, disabled }: { on: boolean; set: (v: boolean) => void; label: string; disabled?: boolean }) {
  return <button className={`switch ${on ? "on" : ""}`} role="switch" aria-checked={on} aria-label={label} disabled={disabled} onClick={() => set(!on)} />;
}

export function Seg<T extends string | number>({ value, options, set, label }: {
  value: T;
  options: [T, string][];
  set: (v: T) => void;
  label: string;
}) {
  return (
    <div className="seg" role="group" aria-label={label}>
      {options.map(([v, text]) => (
        <button key={String(v)} className={v === value ? "on" : ""} aria-pressed={v === value} onClick={() => set(v)}>{text}</button>
      ))}
    </div>
  );
}

export function SearchBox({ value, set, placeholder }: { value: string; set: (v: string) => void; placeholder: string }) {
  return (
    <label className="search">
      <MagnifyingGlassIcon size={15} />
      <input value={value} placeholder={placeholder} aria-label={placeholder} onChange={(e) => set(e.target.value)}
        onKeyDown={(e) => e.key === "Escape" && set("")} />
    </label>
  );
}

/** A labelled row of a settings-style page. */
export function SetRow({ label, children, onClick }: { label: ReactNode; children?: ReactNode; onClick?: () => void }) {
  return (
    <div className={`set ${onClick ? "clickable" : ""}`} onClick={onClick}>
      <div className="lbl">{label}</div>
      {children !== undefined && <div className="val">{children}</div>}
    </div>
  );
}

/** Case-insensitive match of a search box against some text. */
export const matches = (q: string, ...texts: (string | null | undefined)[]) =>
  !q.trim() || texts.some((t) => t?.toLowerCase().includes(q.trim().toLowerCase()));
