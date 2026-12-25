use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::de::DeserializeOwned;
use serde::Serialize;
use serde_json::Value;
use thiserror::Error;
use tokio::sync::watch;
use tokio_tungstenite::tungstenite::Message;
use url::Url;

use crate::models::{
    CommandResponse, PreferencesDto, ShellSettingsDto, ShellSettingsPatchDto, StateSnapshot,
    UpdateInfoDto,
};

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("invalid kernel URL: {0}")]
    InvalidUrl(String),
    #[error("kernel request failed: {0}")]
    Request(#[from] reqwest::Error),
    #[error("kernel returned HTTP {status}: {body}")]
    Http { status: u16, body: String },
    #[error("kernel response could not be decoded: {0}")]
    Decode(#[from] serde_json::Error),
}

#[derive(Clone)]
pub struct KernelApiClient {
    base_url: Url,
    token: String,
    http: reqwest::Client,
}

impl KernelApiClient {
    pub fn new(base_url: &str, token: impl Into<String>) -> Result<Self, ClientError> {
        let mut base_url =
            Url::parse(base_url).map_err(|error| ClientError::InvalidUrl(error.to_string()))?;
        if !matches!(base_url.scheme(), "http" | "https")
            || base_url.host_str().is_none()
            || !base_url.username().is_empty()
            || base_url.password().is_some()
        {
            return Err(ClientError::InvalidUrl(
                "expected an HTTP(S) origin without embedded credentials".to_string(),
            ));
        }
        base_url.set_path("");
        base_url.set_query(None);
        base_url.set_fragment(None);
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()?;
        Ok(Self {
            base_url,
            token: token.into(),
            http,
        })
    }

    pub fn websocket_url(&self) -> Result<Url, ClientError> {
        let mut url = self.endpoint("/api/v1/events")?;
        url.set_scheme(if url.scheme() == "https" { "wss" } else { "ws" })
            .map_err(|_| ClientError::InvalidUrl("unsupported WebSocket scheme".into()))?;
        url.query_pairs_mut().append_pair("token", &self.token);
        Ok(url)
    }

    pub async fn state(&self) -> Result<StateSnapshot, ClientError> {
        self.get("/api/v1/state").await
    }

    pub async fn preferences(&self) -> Result<PreferencesDto, ClientError> {
        self.get("/api/v1/preferences").await
    }

    pub async fn shell_settings(&self) -> Result<ShellSettingsDto, ClientError> {
        self.get("/api/v1/shell/settings").await
    }

    pub async fn update_shell_settings(
        &self,
        patch: &ShellSettingsPatchDto,
    ) -> Result<ShellSettingsDto, ClientError> {
        self.post("/api/v1/shell/settings", patch).await
    }

    pub async fn update_info(&self) -> Result<UpdateInfoDto, ClientError> {
        self.get("/api/v1/shell/update").await
    }

    pub async fn check_updates(&self) -> Result<UpdateInfoDto, ClientError> {
        self.post("/api/v1/shell/update/check", &Value::Null).await
    }

    pub async fn install_update(&self) -> Result<Value, ClientError> {
        self.post("/api/v1/shell/update/install", &Value::Null)
            .await
    }

    pub async fn command<T: DeserializeOwned>(
        &self,
        command: &Value,
    ) -> Result<CommandResponse<T>, ClientError> {
        self.post("/api/v1/command", command).await
    }

    pub async fn run_event_loop<F>(&self, mut on_event: F, mut stop: watch::Receiver<bool>)
    where
        F: FnMut(Value) + Send,
    {
        loop {
            if *stop.borrow() {
                return;
            }
            let ws_url = match self.websocket_url() {
                Ok(url) => url,
                Err(_) => {
                    tokio::time::sleep(Duration::from_secs(5)).await;
                    continue;
                }
            };
            let connected = match tokio_tungstenite::connect_async(ws_url.as_str()).await {
                Ok((mut socket, _)) => {
                    loop {
                        tokio::select! {
                            changed = stop.changed() => {
                                if changed.is_err() || *stop.borrow() {
                                    return;
                                }
                            }
                            message = socket.next() => match message {
                                Some(Ok(Message::Text(text))) => {
                                    if let Ok(value) = serde_json::from_str::<Value>(&text) {
                                        on_event(value);
                                    }
                                }
                                Some(Ok(Message::Ping(payload))) => {
                                    if socket.send(Message::Pong(payload)).await.is_err() {
                                        break;
                                    }
                                }
                                Some(Ok(Message::Close(_))) | Some(Err(_)) | None => break,
                                _ => {}
                            }
                        }
                    }
                    true
                }
                Err(_) => false,
            };
            if connected {
                continue;
            }
            tokio::select! {
                changed = stop.changed() => {
                    if changed.is_err() || *stop.borrow() {
                        return;
                    }
                }
                _ = tokio::time::sleep(Duration::from_secs(5)) => {
                    if let Ok(snapshot) = self.state().await {
                        if let Ok(value) = serde_json::to_value(snapshot) {
                            on_event(value);
                        }
                    }
                }
            }
        }
    }

    fn endpoint(&self, path: &str) -> Result<Url, ClientError> {
        self.base_url
            .join(path)
            .map_err(|error| ClientError::InvalidUrl(error.to_string()))
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ClientError> {
        let url = self.endpoint(path)?;
        let response = self.http.get(url).bearer_auth(&self.token).send().await?;
        decode_response(response).await
    }

    async fn post<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T, ClientError> {
        let url = self.endpoint(path)?;
        let response = self
            .http
            .post(url)
            .bearer_auth(&self.token)
            .json(body)
            .send()
            .await?;
        decode_response(response).await
    }
}

async fn decode_response<T: DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, ClientError> {
    let status = response.status();
    let body = response.bytes().await?;
    if !status.is_success() {
        return Err(ClientError::Http {
            status: status.as_u16(),
            body: String::from_utf8_lossy(&body).into_owned(),
        });
    }
    serde_json::from_slice(&body).map_err(ClientError::Decode)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_authorized_loopback_event_url_without_leaking_token_to_http_origin() {
        let client = KernelApiClient::new("http://127.0.0.1:64222/", "private-token").unwrap();
        let ws = client.websocket_url().unwrap();
        assert_eq!(ws.scheme(), "ws");
        assert_eq!(ws.path(), "/api/v1/events");
        assert_eq!(
            ws.query_pairs().find(|(key, _)| key == "token").unwrap().1,
            "private-token"
        );
        assert!(KernelApiClient::new("file:///tmp/kernel", "token").is_err());
        assert!(KernelApiClient::new("http://user:pass@127.0.0.1", "token").is_err());
    }
}
