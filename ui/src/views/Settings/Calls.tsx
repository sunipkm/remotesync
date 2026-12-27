// The Calls page.

import { Fragment, useEffect, useState } from "react";
import { api } from "../../api";
import type { Shell } from "../../App";
import type { CallDevices } from "../../types";
import { CallDeviceLists } from "../../components/CallDevices";
import { CameraTest } from "../../components/CameraTest";
import { meter } from "../../lib/callDevices";
import { Page, Row } from "./Page";

/** What calls use on this device, and tests of the microphone and the camera. */
export function Calls({ shell }: { shell: Shell }) {
  const [devices, setDevices] = useState<CallDevices | null>(null);
  const [testing, setTesting] = useState(false);
  const [level, setLevel] = useState(0);
  // Devices come and go while the page is open.
  useEffect(() => {
    let gone = false;
    const load = () => { api.calls.devices().then((d) => { if (!gone) setDevices(d); }).catch(() => {}); };
    load();
    const t = setInterval(load, 3000);
    return () => { gone = true; clearInterval(t); };
  }, []);
  // The microphone closes with the page, and after half a minute.
  useEffect(() => {
    if (!testing) return;
    api.calls.testMicrophone(setLevel).catch((e) => { shell.fail(e); setTesting(false); });
    const t = setTimeout(() => setTesting(false), 30000);
    return () => { clearTimeout(t); setLevel(0); api.calls.stopTest().catch(() => {}); };
  }, [testing]); // eslint-disable-line react-hooks/exhaustive-deps
  const none = devices !== null && devices.microphones.length === 0;
  return (
    <Page shell={shell} title="Calls">
      {devices && (
        <CallDeviceLists choice={shell.snap.calls ?? {}} devices={devices} fail={shell.fail}
          row={(label, control, kind) => (
            <Fragment key={kind}>
              <Row label={label} hint={devices[({ microphone: "microphones", speakers: "speakers", camera: "cameras" } as const)[kind]].length === 0 ? "No device is connected." : undefined}>{control}</Row>
              {kind === "microphone" && (
                <Row label="Microphone Test" hint="The bar shows the level of the microphone.">
                  {testing && <div className="call-meter" role="meter" aria-label="Microphone Level" aria-valuemin={0} aria-valuemax={100} aria-valuenow={Math.round(meter(level) * 100)}>
                    <div style={{ width: `${meter(level) * 100}%` }} />
                  </div>}
                  <button className="btn" disabled={none && !testing} onClick={() => setTesting(!testing)}>{testing ? "Stop" : "Test"}</button>
                </Row>
              )}
              {kind === "camera" && (
                <CameraTest none={devices.cameras.length === 0} fail={shell.fail}
                  row={(button) => <Row label="Camera Test" hint="The picture is shown on this device only.">{button}</Row>} />
              )}
            </Fragment>
          )} />
      )}
      <div className="hint">While a chosen device is not connected, calls use the system's default.</div>
    </Page>
  );
}
