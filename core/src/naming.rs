//! Device names. A device's name is its own: it's set on the device, which
//! tells the account server (the server only takes a device's name from
//! the device itself) and announces it on the LAN. Renaming a device from
//! another one asks it, over `remotesync.rename/1` (own devices only), so
//! that only works while it's online.
//!
//! On the wire: the asker sends the name (u32 length, big-endian, then
//! UTF-8); the device answers one byte, 1 for done, or 0 and the reason
//! (u32 length and UTF-8).

use std::sync::Arc;

use anyhow::{Result, anyhow, bail};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::Locked;
use crate::account::clean_name;
use crate::node::Node;
use crate::service::{Flow, ServiceConn, Who};

pub const SERVICE: &str = "remotesync.rename/1";
const NAME_MAX: usize = 1024;

async fn write_text<W: AsyncWrite + Unpin>(w: &mut W, t: &str) -> Result<()> {
    w.write_u32(t.len() as u32).await?;
    w.write_all(t.as_bytes()).await?;
    w.flush().await?;
    Ok(())
}

async fn read_text<R: AsyncRead + Unpin>(r: &mut R) -> Result<String> {
    let len = r.read_u32().await? as usize;
    if len > NAME_MAX {
        bail!("{len} bytes for a name");
    }
    let mut buf = vec![0; len];
    r.read_exact(&mut buf).await?;
    Ok(String::from_utf8(buf)?)
}

impl Node {
    /// Answers renames from the account's other devices.
    pub fn start_renames(self: &Arc<Self>) {
        let me = Arc::downgrade(self);
        self.register_service(SERVICE, Flow::Any, Who::Own, move |conn| {
            let me = me.clone();
            async move {
                if let Some(node) = me.upgrade()
                    && let Err(e) = node.answer_rename(conn).await
                {
                    log::info!("rename: {e:#}");
                }
            }
        });
    }

    async fn answer_rename(self: Arc<Self>, conn: ServiceConn) -> Result<()> {
        let who = conn.peer_name.clone();
        let mut s = conn.stream;
        let name = read_text(&mut s).await?;
        match self.rename_self(&name) {
            Ok(()) => {
                log::info!("renamed by {who}");
                s.write_u8(1).await?;
            }
            Err(e) => {
                s.write_u8(0).await?;
                write_text(&mut s, &format!("{e:#}")).await?;
            }
        }
        s.flush().await?;
        s.finish().await;
        Ok(())
    }

    /// Renames this device: its own name, on the LAN and on the account.
    pub fn rename_self(self: &Arc<Self>, name: &str) -> Result<()> {
        if name.trim().is_empty() {
            bail!("A device name must not be empty");
        }
        let name = clean_name(name);
        let old = {
            let mut cfg = self.config.locked();
            std::mem::replace(&mut cfg.name, name.clone())
        };
        if old == name {
            return Ok(());
        }
        self.save_config()?;
        crate::discovery::readvertise(self, &old);
        self.publish_name(&name);
        self.log(format!(
            "This device is now called \"{name}\" (was \"{old}\")"
        ));
        self.notify();
        Ok(())
    }

    /// Renames one of the account's devices (by its account key): this one
    /// here, another by asking it, which needs it online.
    pub async fn rename_device(self: &Arc<Self>, key: &str, name: &str) -> Result<()> {
        if key == crate::account::my_key(self) {
            return self.rename_self(name);
        }
        let (id, current) = {
            let cfg = self.config.locked();
            let p = cfg
                .peers
                .iter()
                .find(|p| p.key.as_deref() == Some(key))
                .ok_or_else(|| anyhow!("no such device on your account"))?;
            (p.id.clone(), p.name.clone())
        };
        let mut s = self
            .open_service(&id, SERVICE, Flow::Any)
            .await
            .map_err(|e| match e.downcast_ref::<crate::service::Rejected>() {
                Some(r) if r.no_service() => {
                    anyhow!(
                        "{current} requires an update of RemoteSync to be renamed from this device"
                    )
                }
                _ => {
                    log::info!("renaming {current}: {e:#}");
                    anyhow!("{current} is not online. Rename it when it is online.")
                }
            })?;
        write_text(&mut s, name).await?;
        match s.read_u8().await? {
            1 => Ok(()),
            _ => bail!("{}", read_text(&mut s).await?),
        }
    }
}
