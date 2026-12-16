# My Devices as a Group Conversation

This document is a proposal, not yet implemented.
It is intended for developers working on RemoteSync.

## Current Behavior

- A message sent to "My devices" is queued separately to each of the account's other devices under one message ID (`chat_send_text`).
  The sending device retries each copy until that device accepts it.
- Each receiving device stores the message under the sending device's ID; the UI merges these into one "My devices" conversation.
- Replication (`copy_chat`, `chat_page`, `catch_up_chat`) covers conversations with collaborators only (`Relation::Contact`).

## Limitations

1. A device that is offline when a message is sent receives it only when the sending device is online at the same time.
   Devices that already hold the message cannot forward it.
2. A newly signed-in device receives no earlier "My devices" history.
3. Deletions follow the rules for collaborator conversations, which do not define which devices remove what.

## Proposal

- **One conversation.**
  Every device stores "My devices" under one key (for example `me`); each message records its author device and keeps a single ID.
- **Replication.**
  "My devices" joins the replication used for collaborator conversations:
  - messages are copied to the account's other devices once they settle, with attachments up to 2 MB;
  - catch-up after each sync exchange gives devices that were offline, and new devices, the full history;
  - larger attachments are fetched on first open from any device that holds them.
- **Status.**
  A message is Delivered once at least one other device holds it.
  There are no read receipts.
- **Deletions** apply on all devices of the account, with deletion records that prevent copies from restoring deleted messages.
- **Migration.**
  On first start, existing per-device "My devices" messages are merged into the single conversation, de-duplicated by message ID.
- **Protocol.**
  Each message gains an author device field, a protocol 1.2 addition.
  Older apps ignore it and do not replicate.

This also delivers messages waiting on other devices of the account: any device that holds a message can forward it.
