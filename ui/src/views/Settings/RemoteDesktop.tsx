// The Remote Desktop page.

import { api } from "../../api";
import type { Shell } from "../../App";
import { Seg, Switch } from "../../components/Bits";
import { Page, Row } from "./Page";

/** The bitrates offered, with the one set (in config.toml) if it's another. */
function bitrates(offered: number[], now: number, text: (kbps: number) => string): [number, string][] {
  const all = offered.includes(now) ? offered : [...offered, now].sort((a, b) => a - b);
  return all.map((k) => [k, text(k)]);
}

/** This screen, viewed and controlled from the account's other devices, and
 *  what this device asks of the ones it controls. */
export function RemoteDesktop({ shell }: { shell: Shell }) {
  const r = shell.snap.remoteDesktop ?? { allow: true, lockOnDisconnect: true };
  const set = (allow: boolean, lock: boolean) => { api.setRemoteDesktop(allow, lock).catch(shell.fail); };
  const bitrate = (video: number, audio: number) => { api.setRemoteDesktopBitrates(video, audio).catch(shell.fail); };
  return (
    <Page shell={shell} title="Remote Desktop">
      <div className="sect">This Screen</div>
      <Row label="Allow Remote Desktop" hint="The account's other devices may view and control this screen.">
        <Switch on={r.allow} label="Allow Remote Desktop" set={(v) => set(v, r.lockOnDisconnect)} />
      </Row>
      {r.allow && (
        <Row label="Lock on Disconnect" hint="The screen locks when remote control ends.">
          <Switch on={r.lockOnDisconnect} label="Lock on Disconnect" set={(v) => set(r.allow, v)} />
        </Row>
      )}
      {r.allow && r.permitted === false && (
        <Row label="Permission" hint="Requires Screen Recording and Accessibility, and a restart of RemoteSync.">
          <button className="btn" onClick={() => api.requestRemoteDesktopAccess().catch(shell.fail)}>Allow…</button>
        </Row>
      )}
      {r.videoKbps !== undefined && r.audioKbps !== undefined && <>
        <div className="sect">Control of Other Devices</div>
        <Row label="Video Bitrate" hint="In Mbit/s. Takes effect with the next session.">
          <Seg<number> value={r.videoKbps} label="Video Bitrate" options={bitrates([5000, 10000, 20000, 50000], r.videoKbps, (k) => String(k / 1000))}
            set={(v) => bitrate(v, r.audioKbps ?? 128)} />
        </Row>
        {r.fps !== undefined && (
          <Row label="Frame Rate" hint="In frames per second. Takes effect with the next session.">
            <Seg<number> value={r.fps} label="Frame Rate" options={bitrates([30, 60, 120], r.fps, String)}
              set={(v) => api.setRemoteDesktopFrameRate(v).catch(shell.fail)} />
          </Row>
        )}
        <Row label="Sound Bitrate" hint="In kbit/s. Windows devices send uncompressed sound over direct connections.">
          <Seg<number> value={r.audioKbps} label="Sound Bitrate" options={bitrates([64, 128, 256], r.audioKbps, String)}
            set={(v) => bitrate(r.videoKbps ?? 20000, v)} />
        </Row>
      </>}
    </Page>
  );
}
