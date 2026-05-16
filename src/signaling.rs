use anyhow::{anyhow, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::Value;
use tokio::net::TcpStream;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{client::IntoClientRequest, http::Request, protocol::Message},
    MaybeTlsStream, WebSocketStream,
};
use tracing::debug;

use crate::room::Credentials;

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct SignalingClient {
    ws: WsStream,
}

impl SignalingClient {
    pub async fn connect_host(signal_base: &str, creds: &Credentials) -> Result<Self> {
        let ws_base = signal_base
            .replace("https://", "wss://")
            .replace("http://", "ws://");
        let url = format!(
            "{}/api/signal/{}?role=host",
            ws_base.trim_end_matches('/'),
            creds.room
        );
        debug!(%url, "connecting signaling");
        let mut req: Request<()> = url
            .as_str()
            .into_client_request()
            .context("invalid signaling URL")?;
        req.headers_mut().insert(
            "X-Join-Token-Hash",
            creds.join_token_hash.parse().expect("ascii hash"),
        );
        let (ws, resp) = connect_async(req).await.context("signaling ws connect")?;
        if resp.status() != 101 {
            return Err(anyhow!("signaling refused: status={}", resp.status()));
        }
        Ok(Self { ws })
    }

    pub async fn send_json(&mut self, v: &Value) -> Result<()> {
        let txt = serde_json::to_string(v)?;
        self.ws
            .send(Message::Text(txt))
            .await
            .context("signaling send")?;
        Ok(())
    }

    pub async fn recv(&mut self) -> Result<Option<Value>> {
        loop {
            match self.ws.next().await {
                None => return Ok(None),
                Some(Err(e)) => return Err(anyhow!("signaling recv: {e}")),
                Some(Ok(Message::Text(t))) => {
                    let v: Value = serde_json::from_str(&t).context("signaling json")?;
                    return Ok(Some(v));
                }
                Some(Ok(Message::Close(_))) => return Ok(None),
                Some(Ok(Message::Ping(p))) => {
                    self.ws.send(Message::Pong(p)).await.ok();
                }
                Some(Ok(_)) => continue,
            }
        }
    }

    pub async fn close(mut self) -> Result<()> {
        self.ws.close(None).await.ok();
        Ok(())
    }
}
