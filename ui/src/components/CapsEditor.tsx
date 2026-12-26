// What a managed device may do (docs/CAPABILITIES.md): Basic toggles,
// and Advanced for ports, Accept (who gets which) and SSH. Both edit the
// same capabilities, so what's chosen under Basic shows under Advanced.

import { useEffect, useState } from "react";
import type { Caps, Desktop, Devices, Entry, Gets, Names, Who } from "../types";
import { Seg } from "./Bits";
import { ANY_PORT, namesText, parseNames, parsePorts, portsText } from "../lib/caps";

type Flag = "receive" | "send" | "browse";
const FLAGS: [Flag, string][] = [["receive", "Receive"], ["send", "Send"], ["browse", "Browse"]];

const DESKTOP: [Desktop, string][] = [["none", "None"], ["view", "View"], ["control", "Control"]];

/** Remote Desktop's levels up to `max` (an entry gets no more than the
 *  device has). */
function desktopUpTo(max: Desktop | undefined): [Desktop, string][] {
  const n = DESKTOP.findIndex(([d]) => d === (max ?? "none"));
  return DESKTOP.slice(0, n + 1);
}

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
  // Changed elsewhere (Basic): shown here. A Selection still being typed
  // (nothing in it yet) stays a Selection.
  useEffect(() => {
    if (!(chosen === "selection" && mode === "none")) setChosen(mode);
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
          // A Selection is what's typed: nothing yet is no ports.
          else set(typeof parsed === "string" ? [] : parsed);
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

type NamesKey = "services" | "topics" | "commands";
const NAMES: [NamesKey, string, string][] = [
  ["services", "Services", "nasd-link"],
  ["topics", "Topics", "gps/, temp/"],
  ["commands", "Commands", "camera/"],
];

function NamesField({ label, value, set, placeholder }: { label: string; value: Names | undefined; set: (v: Names) => void; placeholder: string }) {
  const shown = namesText(value);
  const mode = shown === "" ? "none" : shown === "any" ? "any" : "selection";
  const [chosen, setChosen] = useState<"none" | "any" | "selection">(mode);
  const [text, setText] = useState(mode === "selection" ? shown : "");
  useEffect(() => {
    if (!(chosen === "selection" && mode === "none")) setChosen(mode);
    if (mode === "selection") setText(shown);
  }, [shown]); // eslint-disable-line react-hooks/exhaustive-deps
  const parsed = parseNames(text);
  return (
    <div className="field">{label}
      <Seg value={chosen} options={[["none", "None"], ["any", "Any"], ["selection", "Selection"]]} label={label}
        set={(m) => {
          setChosen(m);
          if (m === "none") set("none");
          else if (m === "any") set("any");
          else set("names" in parsed && typeof parsed.names === "object" ? parsed.names : "none");
        }} />
      {chosen === "selection" && <>
        <input value={text} placeholder={placeholder} aria-label={label} className={"error" in parsed ? "invalid" : ""}
          onChange={(e) => {
            setText(e.target.value);
            const p = parseNames(e.target.value);
            if ("names" in p && typeof p.names === "object") set(p.names);
          }} />
        {"error" in parsed && <span className="faint">{parsed.error}</span>}
      </>}
    </div>
  );
}

const given = (n: Names | undefined) => (n ?? "none") !== "none";

/** Someone to pick: a person (account) or a device. */
export interface Pickable { who: Who; name: string }

const same = (a: Who, b: Who) => JSON.stringify(a) === JSON.stringify(b);

/** One Accept entry: who, and the part it gets (within the device's). */
function EntryRow({ entry, name, caps, set, remove, collaborator }: {
  entry: Entry; name: string; caps: Caps; set: (g: Gets) => void; remove: () => void;
  /** A collaborator: nothing given is nothing at all (not even shown it). */
  collaborator: boolean;
}) {
  const g = entry.gets;
  const flag = (k: Flag, label: string) =>
    caps[k] ? <Chip key={k} on={!!g[k]} set={(v) => set({ ...g, [k]: v })}>{label}</Chip> : null;
  const ports = (k: "tunnel" | "listen", label: string) =>
    caps[k]?.length ? <Chip key={k} on={!!g[k]?.length} set={(v) => set({ ...g, [k]: v ? [ANY_PORT] : [] })}>{label}</Chip> : null;
  const names = (k: NamesKey, label: string) =>
    given(caps[k]) ? <Chip key={k} on={given(g[k])} set={(v) => set({ ...g, [k]: v ? "any" : "none" })}>{label}</Chip> : null;
  return (
    <div className="entry">
      <div className="entry-head"><span className="nm">{name}{collaborator && !Object.values(g).some((v) => Array.isArray(v) ? v.length : v) && <span className="faint"> · Nothing given</span>}</span>
        <button type="button" className="btn small" onClick={remove}>Remove</button></div>
      <div className="chips">
        {FLAGS.map(([k, label]) => flag(k, label))}
        {ports("tunnel", "Listening Ports")}
        {ports("listen", "Incoming Ports")}
        {caps.stream_in && <Chip on={!!g.stream_in} set={(v) => set({ ...g, stream_in: v })}>Stream In</Chip>}
        {NAMES.map(([k, label]) => names(k, label))}
      </div>
      {(caps.desktop ?? "none") !== "none" && (
        <div className="field">Remote Desktop
          <Seg value={desktopUpTo(caps.desktop).some(([d]) => d === g.desktop) ? (g.desktop ?? "none") : "none"}
            options={desktopUpTo(caps.desktop)} label="Remote Desktop" set={(desktop) => set({ ...g, desktop })} />
        </div>
      )}
    </div>
  );
}

export function CapsEditor({ caps, set, devices, people, cliDevices }: {
  caps: Caps;
  set: (c: Caps) => void;
  /** The account's other devices, for SSH Out. */
  devices: { id: string; name: string }[];
  /** The sponsor and its collaborators (accounts), for Accept and SSH In. */
  people: { id: number; name: string; sponsor: boolean }[];
  /** The sponsor's other managed devices, for Accept. */
  cliDevices: { id: string; name: string }[];
}) {
  const [mode, setMode] = useState<"basic" | "advanced">("basic");
  const sshOut: Devices = caps.ssh_out ?? "none";
  const sshOutMode = typeof sshOut === "string" ? sshOut : "some";
  const accept = caps.accept ?? "any";
  const entries = typeof accept === "string" ? null : accept.selection;
  const pickable: Pickable[] = [
    ...people.map((p) => ({ who: { person: p.id }, name: p.name })),
    ...cliDevices.map((d) => ({ who: { device: d.id }, name: d.name })),
  ];
  const nameOf = (w: Who) => pickable.find((p) => same(p.who, w))?.name ?? ("device" in w ? w.device.slice(0, 8) : `#${w.person}`);
  const setEntries = (es: Entry[]) => set({ ...caps, accept: { selection: es } });
  const collaborators = people.filter((p) => !p.sponsor);
  const sshIn = caps.ssh_in ?? [];
  return (
    <div className="caps">
      <Seg value={mode} options={[["basic", "Basic"], ["advanced", "Advanced"]]} set={setMode} label="Detail" />
      <div className="chips">
        {FLAGS.map(([k, label]) => <Chip key={k} on={!!caps[k]} set={(v) => set({ ...caps, [k]: v })}>{label}</Chip>)}
        {mode === "basic" && <>
          <Chip on={sshOut !== "none"} set={(v) => set({ ...caps, ssh_out: v ? "any" : "none" })}>SSH Out</Chip>
          <Chip on={!!caps.tunnel?.length} set={(v) => set({ ...caps, tunnel: v ? [ANY_PORT] : [] })}>Listening Ports</Chip>
        </>}
        <Chip on={!!caps.stream_in} set={(v) => set({ ...caps, stream_in: v })}>Stream In</Chip>
        {mode === "basic" && <>
          <Chip on={given(caps.topics)} set={(v) => set({ ...caps, topics: v ? "any" : "none" })}>Topics</Chip>
          <Chip on={given(caps.commands)} set={(v) => set({ ...caps, commands: v ? "any" : "none" })}>Commands</Chip>
        </>}
        <Chip on={!!caps.manage} set={(v) => set({ ...caps, manage: v })}>Manage</Chip>
        {mode === "basic" && (
          <Chip on={(caps.desktop ?? "none") !== "none"} set={(v) => set({ ...caps, desktop: v ? "control" : "none" })}>Remote Desktop</Chip>
        )}
      </div>
      {mode === "advanced" && <>
        <div className="field">Remote Desktop
          <Seg value={caps.desktop ?? "none"} options={DESKTOP} label="Remote Desktop" set={(desktop) => set({ ...caps, desktop })} />
        </div>
        <PortsField label="Listening Ports" value={caps.tunnel} set={(tunnel) => set({ ...caps, tunnel })} />
        <PortsField label="Incoming Ports" value={caps.listen} set={(listen) => set({ ...caps, listen })} />
        {NAMES.map(([k, label, placeholder]) => (
          <NamesField key={k} label={label} value={caps[k]} placeholder={placeholder} set={(v) => set({ ...caps, [k]: v })} />
        ))}
        <div className="field">SSH Out
          <Seg value={sshOutMode} options={[["none", "None"], ["any", "Any"], ["some", "Selection"]]} label="SSH Out"
            set={(m) => set({ ...caps, ssh_out: m === "some" ? { only: typeof sshOut === "object" ? sshOut.only : [] } : m })} />
          {typeof sshOut === "object" && <Pick ids={sshOut.only} devices={devices} set={(only) => set({ ...caps, ssh_out: { only } })} />}
        </div>
        <div className="field">Accept
          <Seg value={entries ? "some" : "any"} options={[["any", "Any"], ["some", "Selection"]]} label="Accept"
            set={(m) => set({ ...caps, accept: m === "some" ? { selection: entries ?? [] } : "any" })} />
          {entries && <>
            {entries.map((e, i) => (
              <EntryRow key={JSON.stringify(e.who)} entry={e} name={nameOf(e.who)} caps={caps}
                collaborator={"person" in e.who && !people.some((p) => p.sponsor && p.id === (e.who as { person: number }).person)}
                set={(gets) => setEntries(entries.map((x, j) => (j === i ? { ...x, gets } : x)))}
                remove={() => setEntries(entries.filter((_, j) => j !== i))} />
            ))}
            {people.some((p) => p.sponsor) && !entries.some((e) => "person" in e.who && people.some((p) => p.sponsor && p.id === (e.who as { person: number }).person)) && (
              <span className="faint">{people.find((p) => p.sponsor)!.name === "My devices" ? "My devices are not accepted." : `${people.find((p) => p.sponsor)!.name} is not accepted.`}</span>
            )}
            <div className="chips">
              {pickable.filter((p) => !entries.some((e) => same(e.who, p.who))).map((p) => (
                <button key={JSON.stringify(p.who)} type="button" className="chip add" onClick={() => setEntries([...entries, { who: p.who, gets: {} }])}>+ {p.name}</button>
              ))}
            </div>
          </>}
        </div>
        <div className="field">SSH In
          {collaborators.length === 0 && sshIn.length === 0 ? <span className="faint">No collaborators</span> : (
            <div className="chips">
              {collaborators.map((p) => (
                <Chip key={p.id} on={sshIn.includes(p.id)} set={(on) => set({ ...caps, ssh_in: on ? [...sshIn, p.id] : sshIn.filter((x) => x !== p.id) })}>{p.name}</Chip>
              ))}
              {/* No longer collaborators: shown, to take off. */}
              {sshIn.filter((id) => !collaborators.some((p) => p.id === id)).map((id) => (
                <Chip key={id} on set={() => set({ ...caps, ssh_in: sshIn.filter((x) => x !== id) })}>{`#${id}`}</Chip>
              ))}
            </div>
          )}
        </div>
      </>}
    </div>
  );
}
