// The microphone, speakers and camera calls use: a list each, with the
// system's default first. Shown under Settings → Calls and in the call
// window, where a choice takes effect at once.

import type { ReactNode } from "react";
import { api } from "../api";
import { deviceOptions } from "../lib/callDevices";
import type { CallChoice, CallDeviceKind, CallDevices } from "../types";

const KINDS: [CallDeviceKind, keyof Pick<CallDevices, "microphones" | "speakers" | "cameras">, string][] = [
  ["microphone", "microphones", "Microphone"],
  ["speakers", "speakers", "Speakers"],
  ["camera", "cameras", "Camera"],
];

export function CallDeviceLists({ choice, devices, changed, fail, row }: {
  choice: CallChoice;
  devices: CallDevices;
  /** After a choice was saved. */
  changed?: () => void;
  fail: (e: unknown) => void;
  row: (label: string, control: ReactNode, kind: CallDeviceKind) => ReactNode;
}) {
  return (
    <>
      {KINDS.map(([kind, list, label]) => {
        const options = deviceOptions(choice[kind], devices[list]);
        return row(label, (
          <select value={choice[kind]?.id ?? ""} aria-label={label} className="call-device"
            onChange={(e) => {
              const id = e.target.value;
              const device = options.find((o) => o.id === id);
              api.calls.setDevice(kind, id && device ? { id, name: device.name } : null).then(changed).catch(fail);
            }}>
            <option value="">System Default</option>
            {options.map((o) => <option key={o.id} value={o.id}>{o.connected ? o.name : `${o.name} (Not Connected)`}</option>)}
          </select>
        ), kind);
      })}
    </>
  );
}
