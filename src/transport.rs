use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use bytes::{BufMut, BytesMut};
use serde::Deserialize;
use serde_json::json;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};
use webrtc::data_channel::data_channel_message::DataChannelMessage;

use crate::peer::ChannelHandle;
use crate::refs;
use crate::watcher::FileWatcher;
use crate::whitelist::{resolve_against, Whitelist};

const CHUNK_BYTES: usize = 16 * 1024 - 4; // leave room for 4-byte id prefix

#[derive(Clone)]
pub struct FileServer {
    initial: PathBuf,
    whitelist: Arc<Mutex<Whitelist>>,
    watcher: Option<FileWatcher>,
}

#[derive(Deserialize)]
struct GetReq {
    id: u32,
    #[serde(rename = "type")]
    _type: String,
    path: String,
}

impl FileServer {
    pub fn new(
        initial: PathBuf,
        whitelist: Arc<Mutex<Whitelist>>,
        watcher: Option<FileWatcher>,
    ) -> Self {
        Self {
            initial,
            whitelist,
            watcher,
        }
    }

    pub async fn run(&self, dc: ChannelHandle) -> Result<()> {
        self.wait_viewer_ready(&dc).await;

        // Announce the entry path so the browser knows what to render first.
        dc.send_text(serde_json::to_string(&json!({
            "type": "init",
            "path": path_to_posix(&self.initial),
        }))?)
        .await?;
        info!("sent init for {}", self.initial.display());

        // Pre-expand whitelist from the initial markdown.
        if let Err(e) = self.expand_for(&self.initial).await {
            warn!("ref-expansion failed for entry: {e}");
        }

        while let Some(msg) = dc.recv().await {
            self.handle(&dc, msg).await;
        }
        Ok(())
    }

    async fn wait_viewer_ready(&self, dc: &ChannelHandle) {
        let timeout = tokio::time::sleep(std::time::Duration::from_secs(5));
        tokio::pin!(timeout);
        loop {
            tokio::select! {
                _ = &mut timeout => {
                    debug!("viewer-ready not received; sending init anyway");
                    return;
                }
                msg = dc.recv() => {
                    let Some(msg) = msg else { return };
                    if !msg.is_string {
                        continue;
                    }
                    let text = match std::str::from_utf8(&msg.data) {
                        Ok(s) => s,
                        Err(_) => continue,
                    };
                    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
                        continue;
                    };
                    if value.get("type").and_then(|v| v.as_str()) == Some("viewer-ready") {
                        return;
                    }
                    debug!("ignoring message before viewer-ready");
                }
            }
        }
    }

    async fn handle(&self, dc: &ChannelHandle, msg: DataChannelMessage) {
        // Control messages arrive as UTF-8 strings (is_string=true); binary is unused
        // from the viewer.
        if !msg.is_string {
            return;
        }
        let text = match std::str::from_utf8(&msg.data) {
            Ok(s) => s,
            Err(_) => return,
        };
        let req: GetReq = match serde_json::from_str(text) {
            Ok(r) => r,
            Err(e) => {
                debug!("bad request: {e}");
                return;
            }
        };

        if let Err(e) = self.serve(dc, &req).await {
            // Transport-level errors (data channel send failure, etc.) are
            // logged but never reflected to the viewer — see forbid() for the
            // unified denied-or-missing response.
            debug!("request {} aborted: {e}", req.id);
        }
    }

    async fn serve(&self, dc: &ChannelHandle, req: &GetReq) -> Result<()> {
        // Canonicalize the requested path. Any failure (missing file, bad
        // path, permission denied) is treated identically to "not in
        // whitelist" so the viewer cannot probe the host filesystem for
        // file existence.
        let abs = match resolve_against(&self.initial, &req.path) {
            Ok(p) => p,
            Err(e) => {
                debug!("resolve {} failed: {e}", req.path);
                return forbid(dc, req.id).await;
            }
        };

        let allowed = self.whitelist.lock().await.contains(&abs);
        if !allowed {
            debug!("denied (not in whitelist): {}", abs.display());
            return forbid(dc, req.id).await;
        }

        let data = match tokio::fs::read(&abs).await {
            Ok(d) => d,
            Err(e) => {
                // File was whitelisted but reading now fails — treat as denied
                // for the same reason. Don't surface the OS error to the viewer.
                debug!("read {} failed: {e}", abs.display());
                return forbid(dc, req.id).await;
            }
        };
        let mime = mime_guess::from_path(&abs)
            .first_or_octet_stream()
            .to_string();
        let size = data.len();
        send_head(dc, req.id, 200, &mime, size).await?;

        // Stream the bytes.
        for chunk in data.chunks(CHUNK_BYTES) {
            let mut buf = BytesMut::with_capacity(4 + chunk.len());
            buf.put_u32_le(req.id);
            buf.put_slice(chunk);
            dc.send_binary(buf.freeze()).await?;
        }
        send_eof(dc, req.id).await?;

        // If this was a markdown document, expand the whitelist for its refs.
        if is_markdown(&abs) {
            if let Err(e) = self.expand_for(&abs).await {
                debug!("ref-expansion: {e}");
            }
        }
        Ok(())
    }

    async fn expand_for(&self, md_path: &PathBuf) -> Result<()> {
        let src = tokio::fs::read_to_string(md_path).await?;
        let raw_refs = refs::extract(&src);
        let mut added: Vec<PathBuf> = Vec::new();
        {
            let mut wl = self.whitelist.lock().await;
            for r in raw_refs {
                match resolve_against(md_path, &r) {
                    Ok(p) => {
                        debug!("whitelist += {}", p.display());
                        wl.add(p.clone());
                        added.push(p);
                    }
                    Err(_) => continue,
                }
            }
        }
        if let Some(w) = &self.watcher {
            for p in added {
                w.watch(&p).await;
            }
        }
        Ok(())
    }
}

async fn send_head(
    dc: &ChannelHandle,
    id: u32,
    status: u16,
    mime: &str,
    size: usize,
) -> Result<()> {
    let msg = json!({
        "id": id, "type": "head", "status": status, "mime": mime, "size": size,
    });
    dc.send_text(serde_json::to_string(&msg)?).await
}

/// Single denied-or-missing response. Sends a 403 head with no body so the
/// caller cannot distinguish "file doesn't exist" from "exists but not in
/// the reference graph".
async fn forbid(dc: &ChannelHandle, id: u32) -> Result<()> {
    send_head(dc, id, 403, "text/plain", 0).await?;
    send_eof(dc, id).await
}

async fn send_eof(dc: &ChannelHandle, id: u32) -> Result<()> {
    let mut buf = BytesMut::with_capacity(4);
    buf.put_u32_le(id);
    dc.send_binary(buf.freeze()).await
}

fn is_markdown(p: &std::path::Path) -> bool {
    matches!(
        p.extension()
            .and_then(|s| s.to_str())
            .map(str::to_ascii_lowercase)
            .as_deref(),
        Some("md" | "markdown" | "mkd" | "mdown")
    )
}

fn path_to_posix(p: &std::path::Path) -> String {
    // The browser treats paths as POSIX absolute. On Windows, we replace backslashes.
    let s = p.to_string_lossy().to_string();
    s.replace('\\', "/")
}
