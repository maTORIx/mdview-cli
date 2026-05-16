use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot, Mutex, Notify};
use tracing::{debug, info, warn};

use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice_transport::ice_candidate::{RTCIceCandidate, RTCIceCandidateInit};
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;

use crate::signaling::SignalingClient;

pub struct HostPeer {
    pc: Arc<RTCPeerConnection>,
    local_candidates: Arc<Mutex<mpsc::UnboundedReceiver<Option<RTCIceCandidate>>>>,
}

pub struct ChannelHandle {
    dc: Arc<RTCDataChannel>,
    open_notify: Arc<Notify>,
    close_notify: Arc<Notify>,
    incoming: Arc<Mutex<mpsc::UnboundedReceiver<DataChannelMessage>>>,
}

impl Clone for ChannelHandle {
    fn clone(&self) -> Self {
        Self {
            dc: self.dc.clone(),
            open_notify: self.open_notify.clone(),
            close_notify: self.close_notify.clone(),
            incoming: self.incoming.clone(),
        }
    }
}

impl ChannelHandle {
    pub async fn wait_open(&self) -> Result<()> {
        use webrtc::data_channel::data_channel_state::RTCDataChannelState;
        // notify_one stored a permit if on_open already fired; this returns
        // immediately in that case.
        if self.dc.ready_state() == RTCDataChannelState::Open {
            return Ok(());
        }
        self.open_notify.notified().await;
        if self.dc.ready_state() != RTCDataChannelState::Open {
            return Err(anyhow!("data channel did not reach open state"));
        }
        Ok(())
    }
    pub async fn wait_close(&self) {
        use webrtc::data_channel::data_channel_state::RTCDataChannelState;
        if matches!(
            self.dc.ready_state(),
            RTCDataChannelState::Closed | RTCDataChannelState::Closing
        ) {
            return;
        }
        self.close_notify.notified().await;
    }
    pub async fn recv(&self) -> Option<DataChannelMessage> {
        self.incoming.lock().await.recv().await
    }
    pub async fn send_text(&self, s: String) -> Result<()> {
        self.dc
            .send_text(s)
            .await
            .map(|_| ())
            .map_err(|e| anyhow!("dc send_text: {e}"))
    }
    pub async fn send_binary(&self, b: bytes::Bytes) -> Result<()> {
        self.dc
            .send(&b)
            .await
            .map(|_| ())
            .map_err(|e| anyhow!("dc send: {e}"))
    }
}

impl HostPeer {
    pub async fn new() -> Result<Self> {
        let api = APIBuilder::new().build();
        let cfg = RTCConfiguration {
            ice_servers: vec![RTCIceServer {
                urls: vec![
                    "stun:stun.cloudflare.com:3478".to_owned(),
                    "stun:stun.l.google.com:19302".to_owned(),
                ],
                ..Default::default()
            }],
            ..Default::default()
        };
        let pc = Arc::new(
            api.new_peer_connection(cfg)
                .await
                .context("create peer connection")?,
        );

        let (cand_tx, cand_rx) = mpsc::unbounded_channel::<Option<RTCIceCandidate>>();
        pc.on_ice_candidate(Box::new(move |c| {
            let tx = cand_tx.clone();
            Box::pin(async move {
                let _ = tx.send(c);
            })
        }));

        pc.on_peer_connection_state_change(Box::new(|s: RTCPeerConnectionState| {
            Box::pin(async move {
                debug!(?s, "peer connection state");
            })
        }));

        Ok(Self {
            pc,
            local_candidates: Arc::new(Mutex::new(cand_rx)),
        })
    }

    pub async fn create_data_channel(&self) -> Result<ChannelHandle> {
        let dc = self
            .pc
            .create_data_channel("mdview", None)
            .await
            .context("create data channel")?;
        let open_notify = Arc::new(Notify::new());
        let close_notify = Arc::new(Notify::new());
        let (tx, rx) = mpsc::unbounded_channel::<DataChannelMessage>();

        {
            let n = open_notify.clone();
            dc.on_open(Box::new(move || {
                let n = n.clone();
                Box::pin(async move {
                    info!("data channel opened");
                    // notify_one stores a permit so awaiters that arrive
                    // after the callback fired still see it.
                    n.notify_one();
                })
            }));
        }
        {
            let n = close_notify.clone();
            dc.on_close(Box::new(move || {
                let n = n.clone();
                Box::pin(async move {
                    info!("data channel closed");
                    n.notify_one();
                })
            }));
        }
        {
            let tx = tx.clone();
            dc.on_message(Box::new(move |msg| {
                let tx = tx.clone();
                Box::pin(async move {
                    let _ = tx.send(msg);
                })
            }));
        }
        Ok(ChannelHandle {
            dc,
            open_notify,
            close_notify,
            incoming: Arc::new(Mutex::new(rx)),
        })
    }

    pub async fn run_signaling(&self, signaling: &mut SignalingClient) -> Result<()> {
        // Create the offer.
        let offer = self.pc.create_offer(None).await.context("create_offer")?;
        self.pc
            .set_local_description(offer.clone())
            .await
            .context("set_local")?;
        signaling
            .send_json(&json!({"type": "sdp", "sdp": &offer}))
            .await?;

        // Drive ICE candidate forwarding in parallel with answer/remote ICE intake.
        let (answer_tx, answer_rx) = oneshot::channel::<RTCSessionDescription>();
        let pc = self.pc.clone();
        let local_cands = self.local_candidates.clone();
        let stop = Arc::new(Notify::new());
        let stop_send = stop.clone();

        // Forwarder for local ICE candidates.
        let candidate_forwarder = {
            let stop = stop_send.clone();
            async move {
                let mut rx = local_cands.lock().await;
                loop {
                    tokio::select! {
                        _ = stop.notified() => break,
                        c = rx.recv() => match c {
                            None => break,
                            Some(c) => {
                                let value = match c {
                                    Some(c) => match c.to_json() {
                                        Ok(init) => serde_json::to_value(&init).ok(),
                                        Err(_) => None,
                                    },
                                    None => Some(Value::Null),
                                };
                                if let Some(v) = value {
                                    yield_candidate(v).await;
                                }
                            }
                        }
                    }
                }
            }
        };
        // We can't actually call signaling.send from inside the task above
        // because SignalingClient isn't Send across .await safely here.
        // Drive everything from this function instead:
        drop(candidate_forwarder);

        // Drive a loop that polls local candidates AND signaling concurrently.
        let mut answer_tx = Some(answer_tx);
        loop {
            tokio::select! {
                // Inbound from viewer
                m = signaling.recv() => {
                    let msg = m?.ok_or_else(|| anyhow!("signaling closed before answer"))?;
                    match msg.get("type").and_then(|v| v.as_str()) {
                        Some("sdp") => {
                            let sdp_val = msg.get("sdp").cloned()
                                .ok_or_else(|| anyhow!("sdp message missing sdp"))?;
                            let desc: RTCSessionDescription = serde_json::from_value(sdp_val)
                                .context("parse remote sdp")?;
                            pc.set_remote_description(desc.clone()).await
                                .context("set_remote_description")?;
                            if let Some(tx) = answer_tx.take() {
                                let _ = tx.send(desc);
                            }
                            // Once we have the answer, we can keep relaying ICE for a bit
                            // but break out as soon as the data channel is open.
                            // Wait for either ICE complete or peer connected.
                            wait_connected_or_timeout(pc.clone()).await;
                            stop.notify_waiters();
                            break;
                        }
                        Some("ice") => {
                            if let Some(cand) = msg.get("candidate").cloned() {
                                if !cand.is_null() {
                                    let init: RTCIceCandidateInit = serde_json::from_value(cand)
                                        .context("parse ice candidate")?;
                                    pc.add_ice_candidate(init).await.ok();
                                }
                            }
                        }
                        Some("peer-left") => return Err(anyhow!("viewer left before connecting")),
                        other => debug!(?other, "unhandled signaling message"),
                    }
                }
                // Outbound local candidate
                c = async {
                    let mut rx = self.local_candidates.lock().await;
                    rx.recv().await
                } => {
                    match c {
                        None => continue,
                        Some(opt) => {
                            let body = match opt {
                                Some(c) => match c.to_json() {
                                    Ok(init) => serde_json::to_value(&init).ok().map(|v| json!({"type":"ice","candidate": v})),
                                    Err(_) => None,
                                },
                                None => Some(json!({"type":"ice","candidate": Value::Null})),
                            };
                            if let Some(b) = body {
                                signaling.send_json(&b).await.ok();
                            }
                        }
                    }
                }
            }
        }
        drop(answer_rx);
        Ok(())
    }

    pub async fn close(&self) {
        let _ = self.pc.close().await;
    }
}

async fn wait_connected_or_timeout(pc: Arc<RTCPeerConnection>) {
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
    loop {
        match pc.connection_state() {
            RTCPeerConnectionState::Connected => return,
            RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed => return,
            _ => {}
        }
        if tokio::time::Instant::now() >= deadline {
            warn!("ICE didn't complete within 15s; proceeding anyway");
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
}

async fn yield_candidate(_: Value) {
    // unused placeholder kept for clarity; signaling forwarding is done inline
    // in run_signaling above to avoid sharing the WebSocket sink across tasks.
}
