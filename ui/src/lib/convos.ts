// Conversations: one per person (contacts grouped on this device, see
// config::Person) and one per ungrouped device. A person's conversation
// key is `person:<id>`; a device's is its ID. The backend resolves keys
// to devices, merges their messages and sends to all of them.

import type { Peer, Person, Snapshot } from "../types";

export interface Convo {
  key: string;
  name: string;
  person: Person | null;
  devices: Peer[];
  online: boolean;
}

export function conversations(snap: Snapshot): Convo[] {
  const grouped = new Set(snap.people.flatMap((p) => p.devices));
  const people = snap.people
    .map((p) => ({ key: `person:${p.id}`, name: p.name, person: p, devices: snap.peers.filter((d) => p.devices.includes(d.id)) }))
    .filter((c) => c.devices.length > 0);
  const singles = snap.peers
    .filter((d) => !grouped.has(d.id))
    .map((d) => ({ key: d.id, name: d.name, person: null, devices: [d] }));
  return [...people, ...singles].map((c) => ({ ...c, online: c.devices.some((d) => d.online) }));
}

/** The conversation a device's messages belong to. */
export function convoOf(snap: Snapshot | null, device: string): string {
  const p = snap?.people.find((p) => p.devices.includes(device));
  return p ? `person:${p.id}` : device;
}

/** Unread count and latest message across a conversation's devices. */
export function summary(snap: Snapshot, c: Convo) {
  const chats = snap.chats.filter((x) => c.devices.some((d) => d.id === x.peer));
  const unread = chats.reduce((n, x) => n + x.unread, 0);
  const last = chats.map((x) => x.last).filter((l) => l != null).sort((a, b) => b!.ts - a!.ts)[0] ?? null;
  return { unread, last };
}
