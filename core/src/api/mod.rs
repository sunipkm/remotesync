//! What a front end (the app, the CLI, later a TUI) asks of the engine, as
//! one interface: a command's name and its arguments as JSON in, its
//! result as JSON out ([`call`]), plus the state to show ([`dto::snapshot`])
//! and the events to act on (see [`events`]). The app runs it in-process
//! against its own node, or through the user's `remotesync daemon` over the
//! local control socket ([`client`]); either way the same code answers.
//!
//! Arguments come as the frontend sends them: an object with camelCase
//! names. Errors come back as one plain sentence.

mod access;
mod account;
mod chats;
pub mod client;
mod desks;
mod desktop;
mod devices;
pub mod dto;
pub mod events;
mod orgs;
mod settings;
mod transfers;

pub use chats::{ChatStorageDto, message_file};

use std::sync::Arc;

use serde::Deserialize;
use serde_json::Value;

use crate::node::Node;
use access::{
    device_guests, give_access, remove_access, set_tunnel_allow, set_tunnel_ports, write_ssh_config,
};
use account::{
    account_answer, account_approve, account_block, account_clear_new_key, account_create_key,
    account_invite, account_remove, account_rename, account_revoke_key, account_set_name,
    account_sign_in, account_sign_in_url, account_sign_out, account_unblock, account_uncontact,
    set_away_minutes, set_busy, set_device_caps, take_over_device,
};
use chats::{
    chat_accept_file, chat_decline_file, chat_delete, chat_delete_chat, chat_delete_range,
    chat_fetch_copy, chat_file, chat_mark_read, chat_messages, chat_mute, chat_retry,
    chat_send_files, chat_send_pasted, chat_send_text, chat_storage,
};
use desks::{
    delete_desk, disconnect_desks, new_desk, place_screen, rename_desk, request_input_access,
    save_desk_as, set_keep_screens_on, set_keyboard_mouse, use_desk,
};
use desktop::{
    request_remote_desktop_access, set_call_device, set_remote_desktop,
    set_remote_desktop_bitrates, set_remote_desktop_frame_rate,
};
use devices::{speed_cancel, speed_progress, speed_test, sync_now, test_connection};
use dto::{OrgSettingsDto, Settings, TargetDto};
use orgs::{org_converse, org_decide, org_directory, org_invite, org_set_role, set_org_settings};
use settings::{refresh, save_settings};
use transfers::{
    answer_prompt, cancel_transfer, clear_finished, discard_transfer, list_dir, pull,
    resume_transfer, search, send_files, transfer_place,
};

pub type Res<T> = Result<T, String>;

/// Runs `fut` on the node's runtime and turns failures into a sentence.
async fn on_node<T: Send + 'static>(
    node: &Arc<Node>,
    who: String,
    fut: impl std::future::Future<Output = anyhow::Result<T>> + Send + 'static,
) -> Res<T> {
    match node.rt.spawn(fut).await {
        Ok(Ok(v)) => Ok(v),
        Ok(Err(e)) => Err(crate::node::describe_failure(&e, &who)),
        Err(e) => Err(e.to_string()),
    }
}

fn plain(e: anyhow::Error) -> String {
    format!("{e:#}")
}

/// The app's desktop session (its display variables), for a daemon to
/// share the keyboard and mouse there: whether it restarts to take it on.
fn desktop_session(node: &Arc<Node>, env: std::collections::BTreeMap<String, String>) -> Res<bool> {
    Ok(crate::desktop::adopt(node, env))
}

fn get_state(node: &Arc<Node>) -> Res<dto::Snapshot> {
    Ok(dto::snapshot(node))
}

/// The commands, by name: `name(arg: Type, …)`, with `.await` for the
/// asynchronous ones. Arguments are read from a JSON object with camelCase
/// names (as the frontend sends them).
macro_rules! commands {
    ($node:ident, $cmd:ident, $args:ident; $( $name:literal => $f:ident ( $( $arg:ident : $ty:ty ),* ) $( . $aw:ident )? ; )*) => {
        match $cmd {
            $(
                $name => {
                    #[derive(Deserialize)]
                    #[serde(rename_all = "camelCase")]
                    #[allow(dead_code)]
                    struct Args { $( $arg: $ty ),* }
                    let Args { $( $arg ),* } = if $args.is_null() {
                        serde_json::from_value::<Args>(Value::Object(Default::default()))
                    } else {
                        serde_json::from_value::<Args>($args)
                    }
                    .map_err(|e| format!("{}: {e}", $name))?;
                    let r = $f($node, $( $arg ),*) $( . $aw )?;
                    serde_json::to_value(r?).map_err(|e| e.to_string())
                }
            )*
            other => Err(format!("no command {other:?}")),
        }
    };
}

/// Runs the command `cmd` with `args` (a JSON object) against `node`.
pub async fn call(node: &Arc<Node>, cmd: &str, args: Value) -> Res<Value> {
    commands! { node, cmd, args;
        "get_state" => get_state();
        "test_connection" => test_connection(device_id: String).await;
        "speed_test" => speed_test(device_id: String, mb: u64).await;
        "speed_progress" => speed_progress(device_id: String);
        "speed_cancel" => speed_cancel(device_id: String);
        "set_away_minutes" => set_away_minutes(minutes: u32);
        "account_set_name" => account_set_name(name: Option<String>);
        "org_directory" => org_directory(org: u64, query: String, page: u32).await;
        "set_org_settings" => set_org_settings(org: u64, settings: OrgSettingsDto);
        "org_converse" => org_converse(account: u64, org: u64).await;
        "org_invite" => org_invite(org: u64, invitee: String).await;
        "org_decide" => org_decide(request: u64, approve: bool).await;
        "org_set_role" => org_set_role(org: u64, account: u64, role: Option<String>);
        "set_busy" => set_busy(minutes: Option<u32>, reason: Option<String>);
        "sync_now" => sync_now().await;
        "send_files" => send_files(target: TargetDto, paths: Vec<String>, dest: Option<String>, delete: bool, include_ignored: bool);
        "pull" => pull(peer: String, paths: Vec<String>, dest: String, delete: bool, include_ignored: bool);
        "cancel_transfer" => cancel_transfer(id: u64);
        "resume_transfer" => resume_transfer(id: u64);
        "discard_transfer" => discard_transfer(id: u64);
        "transfer_place" => transfer_place(id: u64);
        "clear_finished" => clear_finished();
        "answer_prompt" => answer_prompt(id: u64, accept: bool, dest: Option<String>);
        "list_dir" => list_dir(peer: String, path: String).await;
        "search" => search(peer: String, path: String, query: String, hidden: bool).await;
        "chat_messages" => chat_messages(peer: String);
        "chat_send_text" => chat_send_text(peer: String, text: String);
        "chat_send_files" => chat_send_files(peer: String, paths: Vec<String>);
        "chat_send_pasted" => chat_send_pasted(peer: String, name: String, data: String);
        "chat_retry" => chat_retry(peer: String, id: String);
        "chat_delete" => chat_delete(peer: String, id: String);
        "chat_delete_chat" => chat_delete_chat(peer: String);
        "chat_delete_range" => chat_delete_range(peer: String, from: i64, to: i64);
        "chat_mark_read" => chat_mark_read(peer: String);
        "chat_mute" => chat_mute(convo: String, until: Option<i64>);
        "chat_file" => chat_file(peer: String, id: String);
        "chat_accept_file" => chat_accept_file(peer: String, id: String).await;
        "chat_decline_file" => chat_decline_file(peer: String, id: String).await;
        "chat_fetch_copy" => chat_fetch_copy(peer: String, id: String).await;
        "chat_storage" => chat_storage();
        "save_settings" => save_settings(settings: Settings);
        "refresh" => refresh();
        "account_sign_in" => account_sign_in(server: String);
        "account_sign_out" => account_sign_out();
        "account_sign_in_url" => account_sign_in_url();
        "account_remove" => account_remove(key: String);
        "account_approve" => account_approve(key: String);
        "account_rename" => account_rename(key: String, name: String).await;
        "account_invite" => account_invite(login: String);
        "account_answer" => account_answer(account_id: u64, accept: bool);
        "account_uncontact" => account_uncontact(account_id: u64);
        "account_block" => account_block(account_id: u64);
        "account_unblock" => account_unblock(account_id: u64);
        "account_create_key" => account_create_key(name: String, hours: u32, caps: remotesync_coord::caps::Caps);
        "set_device_caps" => set_device_caps(key: String, caps: remotesync_coord::caps::Caps);
        "take_over_device" => take_over_device(key: String);
        "account_revoke_key" => account_revoke_key(id: String);
        "account_clear_new_key" => account_clear_new_key();
        "place_screen" => place_screen(device: String, x: Option<i32>, y: Option<i32>, desk: Option<String>);
        "save_desk_as" => save_desk_as(name: String);
        "new_desk" => new_desk(name: String);
        "rename_desk" => rename_desk(id: String, name: String);
        "use_desk" => use_desk(id: String);
        "disconnect_desks" => disconnect_desks();
        "delete_desk" => delete_desk(id: String);
        "set_keyboard_mouse" => set_keyboard_mouse(allow_control: bool, natural_mouse: bool, natural_trackpad: bool);
        "set_keep_screens_on" => set_keep_screens_on(on: bool);
        "request_remote_desktop_access" => request_remote_desktop_access();
        "set_remote_desktop_bitrates" => set_remote_desktop_bitrates(video_kbps: u32, audio_kbps: u32);
        "set_remote_desktop_frame_rate" => set_remote_desktop_frame_rate(fps: u32);
        "set_call_device" => set_call_device(kind: String, id: Option<String>, name: Option<String>);
        "set_remote_desktop" => set_remote_desktop(allow: bool, lock_on_disconnect: bool);
        "request_input_access" => request_input_access();
        "write_ssh_config" => write_ssh_config();
        "set_tunnel_allow" => set_tunnel_allow(allow: bool);
        "set_tunnel_ports" => set_tunnel_ports(listen: bool, ports: String);
        "device_guests" => device_guests(device: String).await;
        "give_access" => give_access(device: String, account_id: u64, ssh: bool, ports: String).await;
        "remove_access" => remove_access(device: String, account_id: u64).await;
        "desktop_session" => desktop_session(env: std::collections::BTreeMap<String, String>);
    }
}
