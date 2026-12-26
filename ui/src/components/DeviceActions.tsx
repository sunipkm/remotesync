// What this device may do with another: browse it, send to it.

import type { Shell } from "../App";
import type { Peer } from "../types";
import { granted } from "../lib/caps";

/** A device with capabilities: what it gives this one (its Accept). */
const grant = (shell: Shell, p: Peer) => granted(p.caps!, p.person, shell.snap.account.id);
/** Whether this device may browse `p` (it gives files out, this one takes them). */
export const canBrowse = (shell: Shell, p: Peer) => p.caps
  ? !!grant(shell, p)?.browse && !!grant(shell, p)?.send && shell.snap.me.role !== "sender"
  : !p.contact && shell.snap.me.role !== "sender" && p.role !== "receiver";
/** Whether this device may send to `p`. */
export const canSendTo = (shell: Shell, p: Peer) => p.caps
  ? !!grant(shell, p)?.receive && shell.snap.me.role !== "receiver"
  : shell.snap.me.role !== "receiver" && p.role !== "sender";
/** Whether this device may view `p`'s screen: one of your own devices with
 *  a screen, or a host device, which its sponsor's devices always control
 *  and others as its Remote Desktop gives. */
export const canViewScreen = (shell: Shell, p: Peer) => p.host
  ? p.person === shell.snap.account.id || (!!p.caps && (grant(shell, p)?.desktop ?? "none") !== "none")
  : !p.contact && !p.caps && !p.cli;
