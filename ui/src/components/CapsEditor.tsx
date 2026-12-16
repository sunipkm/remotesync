// What a command-line device may do (docs/cli-devices.md): Basic toggles,
// and Advanced for ports and devices. Both edit the same capabilities, so
// what's chosen under Basic shows under Advanced.

import { useEffect, useState } from "react";
import type { Caps, Devices } from "../types";
import { Seg } from "./Bits";
import { ANY_PORT, parsePorts, portsText } from "../lib/caps";

type Flag = "receive" | "send" | "browse" | "ssh_in";
const FLAGS: [Flag, string][] = [["receive", "Receive"], ["send", "Send"], ["browse", "Browse"], ["ssh_in", "SSH In"]];

function Chip({ on, set, children }: { on: boolean; set: (v: boolean) => void; children: string }) {
  return <button type="button" className={`chip ${on ? "on" : ""}`} aria-pressed={on} onClick={() => set(!on)}>{children}</button>;
}

/** Devices to pick from, by name. */
function Pick({ ids, set, devices }: { ids: string[]; set: (ids: string[]) => void; devices: { id: string; name: string }[] }) {
  return (
    <div className="chips">
      {devices.map((d) => (
        <Chip key={d.id} on={ids.includes(d.id)} set={(on) => set(on ? [...ids, d.id] : ids.filter((x) => x !== d.id))}>{d.name}</Chip>
      ))}
    </div>
  );
}

function PortsField({ label, value, set }: { label: string; value: Caps["tunnel"]; set: (v: Caps["tunnel"]) => void }) {
  const shown = portsText(value);
  const mode = shown === "" ? "none" : shown === "any" ? "any" : "selection";
  const [chosen, setChosen] = useState<"none" | "any" | "selection">(mode);
  const [text, setText] = useState(mode === "selection" ? shown : "");
  // Changed elsewhere (Basic): shown here.
  useEffect(() => {
    setChosen(mode);
    if (mode === "selection") setText(shown);
  }, [shown]); // eslint-disable-line react-hooks/exhaustive-deps
  const parsed = parsePorts(text);
  return (
    <div className="field">{label}
      <Seg value={chosen} options={[["none", "None"], ["any", "Any"], ["selection", "Selection"]]} label={label}
        set={(m) => {
          setChosen(m);
          if (m === "none") set([]);
          else if (m === "any") set([ANY_PORT]);
          else if (typeof parsed !== "string" && parsed.length) set(parsed);
        }} />
      {chosen === "selection" && <>
        <input value={text} placeholder="22, 8000-8100" aria-label={label} className={typeof parsed === "string" ? "invalid" : ""}
          onChange={(e) => {
            setText(e.target.value);
            const p = parsePorts(e.target.value);
            if (typeof p !== "string") set(p);
          }} />
        {typeof parsed === "string" && <span className="faint">{parsed}</span>}
      </>}
    </div>
  );
}

export function CapsEditor({ caps, set, devices }: {
  caps: Caps;
  set: (c: Caps) => void;
  /** The account's other devices, for "SSH out" and "Reached by". */
  devices: { id: string; name: string }[];
}) {
  const [mode, setMode] = useState<"basic" | "advanced">("basic");
  const sshOut: Devices = caps.ssh_out ?? "none";
  const sshOutMode = typeof sshOut === "string" ? sshOut : "some";
  return (
    <div className="caps">
      <Seg value={mode} options={[["basic", "Basic"], ["advanced", "Advanced"]]} set={setMode} label="Detail" />
      <div className="chips">
        {FLAGS.map(([k, label]) => <Chip key={k} on={!!caps[k]} set={(v) => set({ ...caps, [k]: v })}>{label}</Chip>)}
        {mode === "basic" && <>
          <Chip on={sshOut !== "none"} set={(v) => set({ ...caps, ssh_out: v ? "any" : "none" })}>SSH Out</Chip>
          <Chip on={!!caps.tunnel?.length} set={(v) => set({ ...caps, tunnel: v ? [ANY_PORT] : [] })}>Listening Ports</Chip>
        </>}
      </div>
      {mode === "advanced" && <>
        <PortsField label="Listening Ports" value={caps.tunnel} set={(tunnel) => set({ ...caps, tunnel })} />
        <PortsField label="Incoming Ports" value={caps.listen} set={(listen) => set({ ...caps, listen })} />
        <div className="field">SSH Out
          <Seg value={sshOutMode} options={[["none", "None"], ["any", "Any"], ["some", "Selection"]]} label="SSH Out"
            set={(m) => set({ ...caps, ssh_out: m === "some" ? { only: typeof sshOut === "object" ? sshOut.only : [] } : m })} />
          {typeof sshOut === "object" && <Pick ids={sshOut.only} devices={devices} set={(only) => set({ ...caps, ssh_out: { only } })} />}
        </div>
        <div className="field">Reached By
          <Seg value={caps.from ? "some" : "any"} options={[["any", "Any"], ["some", "Selection"]]} label="Reached By"
            set={(m) => set({ ...caps, from: m === "some" ? caps.from ?? [] : null })} />
          {caps.from && <Pick ids={caps.from} devices={devices} set={(from) => set({ ...caps, from })} />}
        </div>
      </>}
    </div>
  );
}
