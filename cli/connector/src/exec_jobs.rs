// SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
// SPDX-License-Identifier: AGPL-3.0-only

use crate::api::{
    AbortJobRequest, CommentJobRequest, ExecJobLog, ExecJobOutputView, ExecJobPullRequestView,
    ExecJobResponse, ExecJobSummary,
};
use crate::http::io_error;
use crate::{Client, ConnectorError, http};
use futures::{SinkExt, Stream, StreamExt};
use reqwest::Method;
use serde::Deserialize;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

pub struct ExecJobsApi<'a>(pub(crate) &'a Client);

impl ExecJobsApi<'_> {
    pub async fn of_evaluation(
        &self,
        evaluation: &str,
    ) -> Result<Vec<ExecJobSummary>, ConnectorError> {
        self.get_json(&["evals", evaluation, "exec"]).await
    }

    pub async fn get(&self, job: &str) -> Result<ExecJobResponse, ConnectorError> {
        self.get_json(&["exec", job]).await
    }

    pub async fn log(&self, job: &str, offset: usize) -> Result<ExecJobLog, ConnectorError> {
        let req = self
            .0
            .unauthenticated_request(Method::GET, &["exec", job, "log"])?
            .query(&[("offset", offset)]);
        http::decode(req.send().await?).await
    }

    pub async fn abort(&self, job: &str, force: bool) -> Result<String, ConnectorError> {
        let req = self
            .0
            .request(Method::POST, &["exec", job, "abort"])?
            .json(&AbortJobRequest { force });
        http::decode(req.send().await?).await
    }

    pub async fn attach_program_terminal(&self, job: &str) -> Result<GuestSocket, ConnectorError> {
        self.open_guest_socket(&["exec", job, "shell"], &[("attach", "true".to_owned())])
            .await
    }

    pub async fn open_port_forward(
        &self,
        job: &str,
        port: u16,
    ) -> Result<GuestSocket, ConnectorError> {
        self.open_guest_socket(&["exec", job, "forward"], &[("port", port.to_string())])
            .await
    }

    pub async fn list_output_files(
        &self,
        job: &str,
        node: Option<u32>,
    ) -> Result<Vec<ExecJobOutputView>, ConnectorError> {
        let req = self
            .0
            .request(Method::GET, &["exec", job, "outputs"])?
            .query(&node.map(|node| vec![("node", node)]).unwrap_or_default());
        http::decode(req.send().await?).await
    }

    pub async fn download_job_output_file_from_node(
        &self,
        job: &str,
        path: &str,
        node: Option<u32>,
    ) -> Result<impl Stream<Item = Result<bytes::Bytes, ConnectorError>> + use<>, ConnectorError>
    {
        let query = node.map(|node| ("node", node));
        let res = self
            .0
            .authenticated_request_without_time_limit(Method::GET, &["exec", job, "outputs", path])?
            .query(query.as_slice())
            .send()
            .await?;
        let res = http::check_success(res).await?;
        Ok(res
            .bytes_stream()
            .map(|chunk| chunk.map_err(ConnectorError::from)))
    }

    pub async fn set_vm_keep_running(
        &self,
        job: &str,
        keep: bool,
    ) -> Result<String, ConnectorError> {
        let method = if keep { Method::POST } else { Method::DELETE };
        self.0
            .send_authenticated_request(method, &["exec", job, "keep-vm-running"], None::<&()>)
            .await
    }

    pub async fn set_comment(&self, job: &str, text: String) -> Result<String, ConnectorError> {
        self.0
            .send_authenticated_request(
                Method::PUT,
                &["exec", job, "comment"],
                Some(&CommentJobRequest { text }),
            )
            .await
    }

    pub async fn get_exec_job_pull_requests(
        &self,
        job: &str,
    ) -> Result<Vec<ExecJobPullRequestView>, ConnectorError> {
        self.0
            .send_authenticated_request(Method::GET, &["exec", job, "pull-requests"], None::<&()>)
            .await
    }

    pub async fn open_job_serial_console_socket(
        &self,
        job: &str,
        node: Option<u32>,
    ) -> Result<GuestSocket, ConnectorError> {
        let query = node.map(|node| ("node", node.to_string()));
        self.open_guest_socket(&["exec", job, "console"], query.as_slice())
            .await
    }

    async fn open_guest_socket(
        &self,
        path_segments: &[&str],
        query: &[(&str, String)],
    ) -> Result<GuestSocket, ConnectorError> {
        self.0.token().ok_or(ConnectorError::Unauthorized(None))?;
        let socket = http::open_api_websocket(self.0, path_segments, query).await?;
        Ok(GuestSocket { socket })
    }

    async fn get_json<T: serde::de::DeserializeOwned>(
        &self,
        path_segments: &[&str],
    ) -> Result<T, ConnectorError> {
        let req = self.0.unauthenticated_request(Method::GET, path_segments)?;
        http::decode(req.send().await?).await
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum GuestEvent {
    Output(Vec<u8>),
    Closed {
        exit_code: Option<i32>,
        message: Option<String>,
    },
}

pub struct GuestSocket {
    socket: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl GuestSocket {
    pub async fn send_bytes(&mut self, bytes: Vec<u8>) -> Result<(), ConnectorError> {
        self.socket
            .send(Message::Binary(bytes.into()))
            .await
            .map_err(io_error)
    }

    pub async fn resize(&mut self, cols: u16, rows: u16) -> Result<(), ConnectorError> {
        let frame = serde_json::json!({"type": "resize", "cols": cols, "rows": rows});
        self.socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .map_err(io_error)
    }

    pub async fn next_event(&mut self) -> Option<GuestEvent> {
        while let Some(Ok(message)) = self.socket.next().await {
            match message {
                Message::Binary(bytes) => return Some(GuestEvent::Output(bytes.to_vec())),
                Message::Text(text) => {
                    if let Some(closed) = closed_frame(&text) {
                        return Some(closed);
                    }
                }
                Message::Close(_) => return None,
                _ => {}
            }
        }
        None
    }
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ServerFrame {
    Closed {
        exit_code: Option<i32>,
        message: Option<String>,
    },
}

fn closed_frame(text: &str) -> Option<GuestEvent> {
    match serde_json::from_str(text).ok()? {
        ServerFrame::Closed { exit_code, message } => {
            Some(GuestEvent::Closed { exit_code, message })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_closed_frame_ends_the_terminal() {
        assert_eq!(
            closed_frame(r#"{"type":"closed","exit_code":3,"message":null}"#),
            Some(GuestEvent::Closed {
                exit_code: Some(3),
                message: None
            })
        );
        assert_eq!(closed_frame(r#"{"type":"resize","cols":1,"rows":1}"#), None);
    }
}
