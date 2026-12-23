//! A private, short-lived HTTP fixture. No upstream server or model is involved.
use axum::{
    Json, Router,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
};
use serde_json::Value;
use std::{
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};
use tokio::task::JoinHandle;

const PARTIAL: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"1\"}}]}\n\n";

fn stream(done: bool) -> Response {
    let mut body = PARTIAL.to_owned();
    if done {
        body.push_str("data: [DONE]\n\n");
    }
    ([("content-type", "text/event-stream")], body).into_response()
}

pub struct Server {
    pub port: u16,
    handled: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Server {
    pub fn handled(&self) -> usize {
        self.handled.load(Ordering::SeqCst)
    }

    pub async fn start(timeout: Duration, restore_delay: Duration) -> Result<Self, &'static str> {
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .map_err(|_| "cannot bind local test server")?;
        let port = socket
            .local_addr()
            .map_err(|_| "cannot read local test port")?
            .port();
        let handled = Arc::new(AtomicUsize::new(0));
        let count = handled.clone();
        let app = Router::new().route(
            "/v1/chat/completions",
            post(move |Json(body): Json<Value>| {
                let count = count.clone();
                async move {
                    count.fetch_add(1, Ordering::SeqCst);
                    match body["model"].as_str() {
                        Some("healthy") => stream(true),
                        Some("restored") => {
                            if !restore_delay.is_zero() {
                                tokio::time::sleep(restore_delay).await;
                            }
                            stream(true)
                        }
                        Some("timeout") => {
                            tokio::time::sleep(timeout + Duration::from_millis(100)).await;
                            stream(true)
                        }
                        Some("rate-limit") => StatusCode::TOO_MANY_REQUESTS.into_response(),
                        Some("server-error") => StatusCode::SERVICE_UNAVAILABLE.into_response(),
                        Some("interrupted") => stream(false),
                        _ => StatusCode::BAD_REQUEST.into_response(),
                    }
                }
            }),
        );
        let task = tokio::spawn(async move {
            let _ = axum::serve(socket, app).await;
        });
        Ok(Self {
            port,
            handled,
            task,
        })
    }
}
