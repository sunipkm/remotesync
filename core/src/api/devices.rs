//! Commands on devices: testing their connection and speed, and the sync.

use std::sync::Arc;

use super::{Res, plain};
use crate::node::Node;

/// Which ways this device can reach `device_id` (LAN UDP/TCP, internet
/// direct or relay). Ends within 20 s; refused within a minute of the last
/// test of the same device.
pub(super) async fn test_connection(
    node: &Arc<Node>,
    device_id: String,
) -> Res<crate::conntest::ConnTest> {
    node.test_connection(&device_id).await.map_err(plain)
}

/// The speed test running to `device_id`, if one is.
pub(super) fn speed_progress(
    _node: &Arc<Node>,
    device_id: String,
) -> Res<Option<crate::speed::Progress>> {
    Ok(crate::speed::progress(&device_id))
}

/// Cancels the speed test running to `device_id`.
pub(super) fn speed_cancel(_node: &Arc<Node>, device_id: String) -> Res<()> {
    crate::speed::cancel(&device_id);
    Ok(())
}

/// Speed and latency to one of the account's devices, `mb` each way.
pub(super) async fn speed_test(
    node: &Arc<Node>,
    device_id: String,
    mb: u64,
) -> Res<crate::speed::SpeedTest> {
    node.speed_test(&device_id, mb.clamp(1, 4096) << 20)
        .await
        .map_err(plain)
}

/// Checks every known device now; (reachable, known).
pub(super) async fn sync_now(node: &Arc<Node>) -> Res<(usize, usize)> {
    let n = node.clone();
    node.rt
        .spawn(async move { n.sync_all().await })
        .await
        .map_err(|e| e.to_string())
}
