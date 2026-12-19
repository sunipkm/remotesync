# Live Topics and Commands

This document is intended for developers of programs that show or control a device over RemoteSync, such as an instrument and its dashboard.
It defines how a program offers live topics and commands to other devices, who may use them, and the protocol.

A **topic** is a named value that changes, for example `temp/temperature`.
A **command** is a named operation with arguments and one result, for example `camera/start`.
RemoteSync carries both, and interprets neither.

## Overview

- **The provider** is the program that offers the topics and commands of a device.
  A device has at most one provider at a time.
- **A client** is a program that follows the topics of another device, and calls its commands.
- Both communicate with the RemoteSync daemon of their device over its stream socket, and the daemons with each other.

Only the latest value of each topic is sent.
A value that another replaces before it is sent is not sent at all, so a slow connection shows the present state and not a backlog.
Data that must not be lost is sent as a stream ([STREAMS.md](STREAMS.md)).

## Rates

- The client states how often it wants a topic at most, between 100 ms and one minute.
- A value with data, such as a preview image, is sent at most every 5 seconds.
- The provider is told which topics are followed, and provides only those.
  While nobody follows a device, its topics cause no work and no traffic.
- When the topics followed change, the provider sends the latest value of each, so a new client receives the present state immediately.

## Permissions

The device that is reached decides, for every value and every call ([CAPABILITIES.md](CAPABILITIES.md)).

- **A managed device** gives what its Accept entry for the caller contains: Topics and Commands.
  Both match by prefix: `gps/` covers `gps/fix`.
- **A user device** gives all topics and commands to the user devices of its account, and none to managed devices.
- Collaborators have no access.
- A client that follows more than it may receives the permitted part.
  A call that is not permitted is answered with the reason.
- A caller without any topic and command is rejected, with the reason.
- A change of the capabilities takes effect on an open connection within two seconds.

The provider receives with each call the name of the calling device, which RemoteSync states, and the name of the person or program, which the calling program states.
The second is suited for a record of changes, and not for a decision on access.

## Calls

- Every call is answered: with its result, with the provider's reason for rejecting it, or with the fault that prevented it.
- The calls of one client reach the provider in the order in which they were made.
  Their answers may arrive in another order.
- A call is answered within 30 seconds.
- When the connection is lost during a call, the client is told that the result is unknown.
  RemoteSync does not repeat the call.
- Arguments and results are at most 48 KiB of JSON, and at most 32 calls of one client are in progress.

## Programs

The library is `remotesync_stream::bus` (Rust, Linux and macOS).

```rust
use remotesync_stream::bus::{Client, Update};

let mut client = Client::open("instrument", &["temp/", "camera/state"], 1000)?;
client.caller().call("camera/stop", serde_json::json!({}), "admin")?;
while let Some(update) = client.receive()? {
    if let Update::Value(v) = update {
        println!("{}: {}", v.topic, String::from_utf8_lossy(&v.value));
    }
}
```

- `Provider::open` registers the provider.
  `Provider::receive` returns the topics that are followed, and the calls.
  `Offer` sends values and answers, from any thread.
- `Client::receive` returns values, answers, and the state: whether the device is connected, and whether it has a provider.
  The daemon connects again by itself, after at most 30 seconds.

## Protocol

The service is `remotesync.bus/1` ([PROTOCOL.md](PROTOCOL.md#services)).
Each message is JSON, preceded by its length (u32, big-endian).
A value's JSON and data follow its message.

| Message  | From                                   | Content                                                                        |
| -------- | -------------------------------------- | ------------------------------------------------------------------------------ |
| `follow` | The calling device, first              | The beginnings of topic names (the empty text: all), and the shortest interval |
| `state`  | The device reached, first and on change | Whether a provider is present, or why the caller is rejected                   |
| `value`  | The device reached                     | Topic, time, and the lengths of the JSON and the data that follow              |
| `call`   | The calling device                     | Number, command, arguments, and who asks                                       |
| `result` | The device reached                     | The number of the call, and its result or the reason it failed                 |

On the stream socket, a provider sends `provide` and a client `follow`, with the version of the protocol (`PROTOCOL` in `stream/src/proto.rs`), and both receive `bus`.
The messages above follow, and the provider also receives `wanted`, the topics that are followed.
A value is at most 16 MiB.
