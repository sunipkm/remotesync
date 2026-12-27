// The Settings tab: your profile (which opens Account), then the sections,
// each a page of its own.

import { type ReactNode } from "react";
import { BellIcon, CaretRightIcon, ChatCircleIcon, FolderSimpleIcon, GearSixIcon, InfoIcon, MonitorIcon, MouseIcon, PhoneIcon, ShareNetworkIcon, TerminalWindowIcon, WifiHighIcon } from "@phosphor-icons/react";
import type { Shell } from "../../App";
import { isOwner } from "../../components/AdminBadge";
import { Avatar } from "../../components/Avatar";
import { plural } from "../../lib/format";
import { About } from "./About";
import { Account } from "./Account";
import { Calls } from "./Calls";
import { Chat } from "./Chat";
import { Folders } from "./Folders";
import { General } from "./General";
import { KeyboardMouse } from "./KeyboardMouse";
import { ManagedDevices } from "./ManagedDevices";
import { Network } from "./Network";
import { Notifications, notificationsSummary } from "./Notifications";
import { Organization } from "./Organization";
import { RemoteAccess } from "./RemoteAccess";
import { RemoteDesktop } from "./RemoteDesktop";

export type SettingsPage = "account" | `org:${number}` | "general" | "notifications" | "calls" | "chat" | "network" | "remote" | "desktop" | "input" | "folders" | "managed" | "about";

export function SettingsList({ shell, current }: { shell: Shell; current: SettingsPage | null }) {
  const { snap } = shell;
  const a = snap.account;
  const online = a.status === "online";
  const sections: [SettingsPage, string, string, ReactNode][] = [
    ["general", "General", "Name, downloads, theme", <GearSixIcon size={18} />],
    ["notifications", "Notifications", notificationsSummary(snap.settings.notifications), <BellIcon size={18} />],
    ...(snap.calls ? [["calls", "Calls", "Microphone, speakers, camera", <PhoneIcon size={18} />] as [SettingsPage, string, string, ReactNode]] : []),
    ["chat", "Chat", "Read receipts, history", <ChatCircleIcon size={18} />],
    ["network", "Network", "Port, connection", <WifiHighIcon size={18} />],
    ["remote", "Remote Access", "Control, SSH and tunnels", <ShareNetworkIcon size={18} />],
    // Macs only view for now.
    ...(snap.remoteDesktop ? [["desktop", "Remote Desktop", "Control, bitrates, frame rate", <MonitorIcon size={18} />] as [SettingsPage, string, string, ReactNode]] : []),
    ["input", "Keyboard and Mouse", "Shared with your devices", <MouseIcon size={18} />],
    ["folders", "Shared Folders", plural(snap.settings.shares.length, "folder") + " shared", <FolderSimpleIcon size={18} />],
    ...(a.id !== null && isOwner(a, Number(a.id)) ? [["managed", "Managed Devices", plural(a.managed.length, "device"), <TerminalWindowIcon size={18} />] as [SettingsPage, string, string, ReactNode]] : []),
    ["about", "About", "Version, server", <InfoIcon size={18} />],
  ];
  return (
    <>
      <div className="list-top" data-tauri-drag-region><h1>Settings</h1></div>
      <div className="list-scroll">
        <div className={`profile-card ${current === "account" || current?.startsWith("org:") ? "sel" : ""}`}
          onClick={() => shell.open({ kind: "settings", page: "account" })}>
          <Avatar id={a.id} login={a.login ?? "?"} online={online} size={52} />
          <div className="grow">
            <div style={{ fontWeight: 600 }}>{a.name ?? (a.login ? `@${a.login}` : snap.me.name)}</div>
            <div className="faint truncate">@{a.login} · {online ? "online" : a.status === "connecting" ? "connecting" : "offline"} · {a.server?.replace(/^https?:\/\//, "")}</div>
          </div>
          <CaretRightIcon size={15} color="var(--faint)" />
        </div>
        {sections.map(([id, label, desc, icon]) => (
          <div key={id} className={`set clickable ${current === id ? "sel" : ""}`} style={current === id ? { background: "var(--accent-soft)" } : undefined}
            onClick={() => shell.open({ kind: "settings", page: id })}>
            <span className="ico">{icon}</span>
            <div className="lbl"><div style={{ fontWeight: 500 }}>{label}</div><div className="faint">{desc}</div></div>
            <CaretRightIcon size={15} color="var(--faint)" />
          </div>
        ))}
      </div>
    </>
  );
}

export function SettingsPageView({ shell, page }: { shell: Shell; page: SettingsPage }) {
  if (page.startsWith("org:")) return <Organization shell={shell} id={Number(page.slice(4))} />;
  switch (page) {
    case "general": return <General shell={shell} />;
    case "account": return <Account shell={shell} />;
    case "notifications": return <Notifications shell={shell} />;
    case "calls": return <Calls shell={shell} />;
    case "chat": return <Chat shell={shell} />;
    case "network": return <Network shell={shell} />;
    case "remote": return <RemoteAccess shell={shell} />;
    case "desktop": return <RemoteDesktop shell={shell} />;
    case "input": return <KeyboardMouse shell={shell} />;
    case "folders": return <Folders shell={shell} />;
    case "managed": return <ManagedDevices shell={shell} />;
    case "about": return <About shell={shell} />;
  }
}
