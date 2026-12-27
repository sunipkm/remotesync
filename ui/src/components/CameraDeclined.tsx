// macOS asks for the camera once. After it was declined, only System
// Settings permits it: this says so, and opens them there. Shown in the call
// window and under Settings → Calls.

import { VideoCameraSlashIcon } from "@phosphor-icons/react";
import { api } from "../api";

export function CameraDeclined({ fail }: { fail: (e: unknown) => void }) {
  return (
    <div className="call-notice" role="alert">
      <VideoCameraSlashIcon size={18} aria-hidden />
      <div className="grow">macOS does not permit RemoteSync to use the camera.</div>
      <div className="call-notice-actions">
        <button className="btn small" onClick={() => api.calls.cameraSettings().catch(fail)}>Open System Settings</button>
      </div>
    </div>
  );
}
