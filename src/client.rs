//! Talks to the hub.

use crate::config::Config;
use crate::hub::{
    Ack, Deliveries, ErrorBody, Inbox, MemoryRequest, Nudges, PostMessage, ReadTopic, Registered,
    SessionEvent, Waiter,
};
use crate::memory::{Action, Outcome};
use crate::store::{Agent, Event, Posted, Registration, Topic, Unread};
use anyhow::{Context, Result, bail};
use serde::{Serialize, de::DeserializeOwned};
use std::time::Duration;

#[derive(Clone)]
pub struct Client {
    http: reqwest::Client,
    url: String,
    token: Option<String>,
    /// Allowed on top of the time a request asks the hub to wait.
    patience: Duration,
}

impl Client {
    pub fn new(config: &Config, patience: Duration) -> Result<Self> {
        Ok(Self {
            http: reqwest::Client::builder()
                .connect_timeout(patience)
                .build()?,
            url: config.url().into(),
            token: config.token.clone(),
            patience,
        })
    }

    async fn send<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
        wait_s: u64,
    ) -> Result<T> {
        let mut request = request.timeout(self.patience + Duration::from_secs(wait_s));
        if let Some(token) = &self.token {
            request = request.bearer_auth(token);
        }
        let response = request.send().await.with_context(|| {
            format!(
                "cannot reach the Gossip hub at {}; is `gossip serve` running?",
                self.url
            )
        })?;
        let status = response.status();
        if !status.is_success() {
            match response.json::<ErrorBody>().await {
                Ok(body) => bail!(body.error),
                Err(_) => bail!("the Gossip hub at {} answered {status}", self.url),
            }
        }
        response
            .json()
            .await
            .context("the Gossip hub sent an unexpected answer")
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T> {
        self.send(self.http.get(format!("{}/v1/{path}", self.url)), 0)
            .await
    }

    async fn post<T: DeserializeOwned>(
        &self,
        path: &str,
        body: &impl Serialize,
        wait_s: u64,
    ) -> Result<T> {
        self.send(
            self.http.post(format!("{}/v1/{path}", self.url)).json(body),
            wait_s,
        )
        .await
    }

    pub async fn register(&self, new: &Registration) -> Result<Registered> {
        self.post("register", new, 0).await
    }

    pub async fn event(&self, session: &str, event: Event) -> Result<()> {
        self.post(
            "event",
            &SessionEvent {
                session: session.into(),
                event,
            },
            0,
        )
        .await
    }

    pub async fn waiter(&self, session: &str, waiter: &str) -> Result<()> {
        let body = Waiter {
            session: session.into(),
            waiter: waiter.into(),
        };
        self.post("waiter", &body, 0).await
    }

    pub async fn inbox(&self, ask: &Inbox) -> Result<Deliveries> {
        self.post("inbox", ask, ask.wait_s).await
    }

    pub async fn ack(&self, session: &str, ids: &[i64]) -> Result<()> {
        self.post(
            "ack",
            &Ack {
                session: session.into(),
                ids: ids.into(),
            },
            0,
        )
        .await
    }

    pub async fn nudges(&self, ask: &Nudges) -> Result<Vec<String>> {
        self.post("nudges", ask, ask.wait_s).await
    }

    pub async fn topics(&self) -> Result<Vec<Topic>> {
        self.get("topics").await
    }

    pub async fn agents(&self) -> Result<Vec<Agent>> {
        self.get("agents").await
    }

    pub async fn memory(&self, request: &MemoryRequest) -> Result<Outcome> {
        self.post("memory", request, 0).await
    }

    pub async fn user_memory(&self, action: &Action) -> Result<Outcome> {
        let url = reqwest::Url::parse(&format!("{}/v1/user/memory", self.url))?;
        if !matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")) {
            bail!("manage memory on the hub machine using its local URL");
        }
        let key = std::fs::read_to_string(crate::config::dir()?.join("user-key"))
            .context("cannot read the local hub's user-key")?;
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        self.send(
            http.post(url)
                .header("gossip-user-key", key.trim())
                .json(action),
            0,
        )
        .await
    }

    pub async fn post_message(&self, message: &PostMessage) -> Result<Posted> {
        self.post("post", message, 0).await
    }

    pub async fn read(&self, ask: &ReadTopic) -> Result<Unread> {
        self.post("read", ask, ask.wait_s).await
    }
}
