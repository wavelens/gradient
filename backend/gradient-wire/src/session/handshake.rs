/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::Context;
use gradient_secret::SecretString;

use crate::auth::ANY_PEER_ID;
use crate::error::HandshakeError;
use crate::messages::{
    ClientMessage, FailedPeer, GradientCapabilities, JOB_PROXY_WORKERS_TOTALS_SINCE,
    MIN_WORKER_PROTO_VERSION_ALL_TOKENS, ServerMessage,
};
use crate::rejection::Rejection;
use crate::session::frame::{ProtoSocket, recv_server_msg, send_client_msg};
use crate::traits::{
    AuthOutcome, CapabilitiesProvider, DialerAuthority, DialerVerifier, PeerAuthority, PeerIdentity,
};

#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub struct Opening;

#[derive(Debug, PartialEq, Clone)]
pub struct Greeted {
    pub peer_id: String,
    pub client_capabilities: GradientCapabilities,
}

#[derive(Debug, PartialEq, Clone)]
pub struct Authenticated {
    pub peer_id: String,
    pub negotiated: GradientCapabilities,
}

#[derive(Debug, PartialEq, Clone)]
pub struct Registered {
    pub peer_id: String,
    pub negotiated: GradientCapabilities,
}

impl From<Authenticated> for Registered {
    fn from(auth: Authenticated) -> Self {
        Self {
            peer_id: auth.peer_id,
            negotiated: auth.negotiated,
        }
    }
}

#[derive(Debug, PartialEq, Clone)]
pub enum Intent {
    Send(Box<ServerMessage>),
    Advance,
    Reject(Rejection),
}

pub fn on_init_connection(_: Opening, msg: ClientMessage) -> Result<Greeted, Intent> {
    let ClientMessage::InitConnection { capabilities, id } = msg else {
        return Err(Intent::Reject(Rejection::ExpectedInitConnection));
    };

    Ok(Greeted {
        peer_id: id,
        client_capabilities: capabilities,
    })
}

/// The caller must validate the token plaintexts against the stored argon2 hash before this call.
/// `negotiated` is the intersection of advertised and authorized capabilities.
pub fn on_auth_response(
    greeted: Greeted,
    msg: ClientMessage,
    negotiated: GradientCapabilities,
) -> Result<Authenticated, Intent> {
    let ClientMessage::AuthResponse { .. } = msg else {
        return Err(Intent::Reject(Rejection::ExpectedAuthResponse));
    };
    Ok(Authenticated {
        peer_id: greeted.peer_id,
        negotiated,
    })
}

#[derive(Debug, Clone)]
pub struct HandshakeResult {
    pub peer_id: String,
    pub advertised: GradientCapabilities,
    pub negotiated: GradientCapabilities,
    pub authorized_peers: Vec<String>,
    pub failed_peers: Vec<FailedPeer>,
    pub user_url_destination_allowlist: Vec<String>,
    pub version: u16,
}

fn agreed_version(socket: &ProtoSocket) -> u16 {
    socket
        .version()
        .expect("a handshake message was exchanged, so the version is agreed")
}

fn disable_federate_for_old_version(
    advertised: GradientCapabilities,
    version: u16,
) -> GradientCapabilities {
    GradientCapabilities {
        federate: advertised.federate && version >= JOB_PROXY_WORKERS_TOTALS_SINCE,
        ..advertised
    }
}

pub async fn as_peer<I, C>(
    socket: &mut ProtoSocket,
    identity: &I,
    capabilities: &C,
) -> anyhow::Result<HandshakeResult>
where
    I: PeerIdentity + ?Sized,
    C: CapabilitiesProvider + ?Sized,
{
    let caps = capabilities.capabilities().await;
    send_client_msg(
        socket,
        &ClientMessage::InitConnection {
            capabilities: caps.clone(),
            id: identity.peer_id(),
        },
    )
    .await?;

    let challenge = recv_server_msg(socket).await?;
    let challenged = match challenge {
        ServerMessage::AuthChallenge { peers } => peers,
        ServerMessage::Reject { code, reason } => {
            anyhow::bail!(HandshakeError::ServerRejected { code, reason });
        }
        other => anyhow::bail!("expected AuthChallenge, got: {}", other.variant_name()),
    };

    let tokens = identity.tokens_for(&challenged).await?;
    send_client_msg(socket, &ClientMessage::AuthResponse { tokens }).await?;

    let ack = recv_server_msg(socket).await?;
    let ServerMessage::InitAck {
        capabilities: negotiated,
        authorized_peers,
        failed_peers,
        user_url_destination_allowlist,
    } = ack
    else {
        if let ServerMessage::Reject { code, reason } = ack {
            anyhow::bail!(HandshakeError::ServerRejected { code, reason });
        }
        anyhow::bail!("expected InitAck, got: {}", ack.variant_name());
    };

    Ok(HandshakeResult {
        peer_id: identity.peer_id(),
        advertised: caps,
        negotiated,
        authorized_peers,
        failed_peers,
        user_url_destination_allowlist,
        version: agreed_version(socket),
    })
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("handshake rejected ({code}): {reason}")]
pub struct Rejected {
    pub code: u16,
    pub reason: String,
    pub claimed: Option<String>,
}

#[derive(Clone)]
pub struct DialerCredentials {
    pub worker_id: String,
    pub tokens: Vec<(String, SecretString)>,
}

pub struct DialerClaim {
    pub worker_id: String,
    pub tokens: Vec<(String, SecretString)>,
}

pub fn on_authenticate(msg: ServerMessage) -> Result<DialerClaim, Intent> {
    let ServerMessage::Authenticate { worker_id, tokens } = msg else {
        return Err(Intent::Reject(Rejection::ExpectedAuthenticate));
    };

    Ok(DialerClaim { worker_id, tokens })
}

async fn reject_peer(
    socket: &mut ProtoSocket,
    rejection: Rejection,
    claimed: Option<String>,
) -> anyhow::Error {
    socket.send_reject(rejection).await;
    Rejected {
        code: rejection.code(),
        reason: rejection.to_string(),
        claimed,
    }
    .into()
}

pub async fn reject_dialer(socket: &mut ProtoSocket, rejection: Rejection) -> anyhow::Error {
    let _ = socket.send_client_msg(&rejection.into()).await;
    Rejected {
        code: rejection.code(),
        reason: rejection.to_string(),
        claimed: None,
    }
    .into()
}

pub async fn as_authority<A>(
    socket: &mut ProtoSocket,
    authority: &A,
) -> anyhow::Result<HandshakeResult>
where
    A: PeerAuthority + ?Sized,
{
    let greeting = socket
        .recv_msg()
        .await
        .ok_or(HandshakeError::ClosedBeforeInitConnection)?;
    as_authority_with_greeting(socket, greeting, authority).await
}

pub async fn as_authority_with_greeting<A>(
    socket: &mut ProtoSocket,
    greeting: ClientMessage,
    authority: &A,
) -> anyhow::Result<HandshakeResult>
where
    A: PeerAuthority + ?Sized,
{
    let greeted = match on_init_connection(Opening, greeting) {
        Ok(g) => g,
        Err(Intent::Reject(rejection)) => {
            return Err(reject_peer(socket, rejection, None).await);
        }
        Err(intent) => anyhow::bail!(HandshakeError::UnexpectedIntentDuringInit { intent }),
    };

    let (challenge, registered_peers) = authority
        .challenge(&greeted.peer_id)
        .await
        .context("challenge")?;
    let challenge_peers = if authority.hide_registered_projects()
        && agreed_version(socket) >= MIN_WORKER_PROTO_VERSION_ALL_TOKENS
    {
        vec![ANY_PEER_ID.to_owned()]
    } else {
        registered_peers
    };
    socket
        .send_msg(&ServerMessage::AuthChallenge {
            peers: challenge_peers,
        })
        .await
        .map_err(|_| anyhow::anyhow!("send AuthChallenge"))?;

    let auth_response = socket
        .recv_msg()
        .await
        .ok_or_else(|| anyhow::anyhow!("connection closed before AuthResponse"))?;
    let ClientMessage::AuthResponse { tokens } = &auth_response else {
        let claimed = Some(greeted.peer_id.clone());
        return Err(reject_peer(socket, Rejection::ExpectedAuthResponse, claimed).await);
    };
    let tokens = tokens.clone();
    let advertised = disable_federate_for_old_version(
        greeted.client_capabilities.clone(),
        agreed_version(socket),
    );
    let (authorized_peers, failed_peers, negotiated, user_url_destination_allowlist) =
        match authority
            .authorize(&greeted.peer_id, challenge, &tokens, advertised.clone())
            .await
            .context("authorize")?
        {
            AuthOutcome::Accept {
                authorized_peers,
                failed_peers,
                granted_capabilities,
                user_url_destination_allowlist,
            } => (
                authorized_peers,
                failed_peers,
                granted_capabilities,
                user_url_destination_allowlist,
            ),
            AuthOutcome::Reject(rejection) => {
                return Err(reject_peer(socket, rejection, Some(greeted.peer_id.clone())).await);
            }
        };

    let claimed = Some(greeted.peer_id.clone());
    let authenticated = match on_auth_response(greeted, auth_response, negotiated.clone()) {
        Ok(a) => a,
        Err(Intent::Reject(rejection)) => {
            return Err(reject_peer(socket, rejection, claimed).await);
        }
        Err(other) => anyhow::bail!("unexpected intent during auth: {other:?}"),
    };

    socket
        .send_msg(&ServerMessage::InitAck {
            capabilities: negotiated.clone(),
            authorized_peers: authorized_peers.clone(),
            failed_peers: failed_peers.clone(),
            user_url_destination_allowlist: user_url_destination_allowlist.clone(),
        })
        .await
        .map_err(|_| HandshakeError::InitAckNotSent)?;

    let registered = Registered::from(authenticated);
    Ok(HandshakeResult {
        peer_id: registered.peer_id,
        advertised,
        negotiated: registered.negotiated,
        authorized_peers,
        failed_peers,
        user_url_destination_allowlist,
        version: agreed_version(socket),
    })
}

pub async fn as_dialer<A>(
    socket: &mut ProtoSocket,
    credentials: &DialerCredentials,
    authority: &A,
) -> anyhow::Result<HandshakeResult>
where
    A: DialerAuthority + ?Sized,
{
    socket
        .send_msg(&ServerMessage::Authenticate {
            worker_id: credentials.worker_id.clone(),
            tokens: credentials.tokens.clone(),
        })
        .await
        .map_err(|_| match socket.refusal() {
            Some(reason) => anyhow::anyhow!("{reason}"),
            None => anyhow::anyhow!("send Authenticate"),
        })?;

    let greeted = greet_dialed_worker(socket, &credentials.worker_id).await?;
    let advertised =
        disable_federate_for_old_version(greeted.client_capabilities, agreed_version(socket));
    let (authorized_peers, failed_peers, negotiated, user_url_destination_allowlist) =
        match authority
            .admit(&credentials.worker_id, advertised.clone())
            .await
            .context("admit")?
        {
            AuthOutcome::Accept {
                authorized_peers,
                failed_peers,
                granted_capabilities,
                user_url_destination_allowlist,
            } => (
                authorized_peers,
                failed_peers,
                granted_capabilities,
                user_url_destination_allowlist,
            ),
            AuthOutcome::Reject(rejection) => {
                return Err(reject_peer(socket, rejection, None).await);
            }
        };

    socket
        .send_msg(&ServerMessage::InitAck {
            capabilities: negotiated.clone(),
            authorized_peers: authorized_peers.clone(),
            failed_peers: failed_peers.clone(),
            user_url_destination_allowlist: user_url_destination_allowlist.clone(),
        })
        .await
        .map_err(|_| HandshakeError::InitAckNotSent)?;

    Ok(HandshakeResult {
        peer_id: credentials.worker_id.clone(),
        advertised,
        negotiated,
        authorized_peers,
        failed_peers,
        user_url_destination_allowlist,
        version: agreed_version(socket),
    })
}

async fn greet_dialed_worker(socket: &mut ProtoSocket, worker_id: &str) -> anyhow::Result<Greeted> {
    let init = match socket.recv_msg().await {
        None => anyhow::bail!(HandshakeError::ClosedBeforeInitConnection),
        Some(ClientMessage::Reject { code, reason }) => {
            return Err(Rejected {
                code,
                reason,
                claimed: None,
            }
            .into());
        }
        Some(init) => init,
    };
    let greeted = match on_init_connection(Opening, init) {
        Ok(greeted) => greeted,
        Err(Intent::Reject(rejection)) => {
            return Err(reject_peer(socket, rejection, None).await);
        }
        Err(intent) => anyhow::bail!(HandshakeError::UnexpectedIntentDuringInit { intent }),
    };
    if greeted.peer_id != worker_id {
        let reason = format!("dialed worker answered as {}", greeted.peer_id);
        let _ = socket
            .send_msg(&ServerMessage::Reject {
                code: 400,
                reason: reason.clone(),
            })
            .await;

        return Err(Rejected {
            code: 400,
            reason,
            claimed: None,
        }
        .into());
    }

    Ok(greeted)
}

pub async fn as_dialed<I, C, V>(
    socket: &mut ProtoSocket,
    identity: &I,
    capabilities: &C,
    verifier: &V,
) -> anyhow::Result<HandshakeResult>
where
    I: PeerIdentity + ?Sized,
    C: CapabilitiesProvider + ?Sized,
    V: DialerVerifier + ?Sized,
{
    let first = recv_server_msg(socket).await?;
    let claim = match on_authenticate(first) {
        Ok(claim) => claim,
        Err(Intent::Reject(rejection)) => {
            return Err(reject_dialer(socket, rejection).await);
        }
        Err(other) => anyhow::bail!("unexpected intent during Authenticate: {other:?}"),
    };
    let known = claim.worker_id == identity.peer_id();
    if !known || !verifier.verify(&claim.worker_id, &claim.tokens).await {
        return Err(reject_dialer(socket, Rejection::UnknownWorkerOrWrongToken).await);
    }

    answer_dialer(socket, identity, capabilities).await
}

pub async fn answer_dialer<I, C>(
    socket: &mut ProtoSocket,
    identity: &I,
    capabilities: &C,
) -> anyhow::Result<HandshakeResult>
where
    I: PeerIdentity + ?Sized,
    C: CapabilitiesProvider + ?Sized,
{
    let advertised = capabilities.capabilities().await;
    send_client_msg(
        socket,
        &ClientMessage::InitConnection {
            capabilities: advertised.clone(),
            id: identity.peer_id(),
        },
    )
    .await?;

    match recv_server_msg(socket).await? {
        ServerMessage::InitAck {
            capabilities: negotiated,
            authorized_peers,
            failed_peers,
            user_url_destination_allowlist,
        } => Ok(HandshakeResult {
            peer_id: identity.peer_id(),
            advertised,
            negotiated,
            authorized_peers,
            failed_peers,
            user_url_destination_allowlist,
            version: agreed_version(socket),
        }),
        ServerMessage::Reject { code, reason } => Err(Rejected {
            code,
            reason,
            claimed: None,
        }
        .into()),
        other => anyhow::bail!("expected InitAck, got {}", other.variant_name()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::agreement::version_frame;
    use crate::session::frame::FirstMessage;
    use crate::testing::{dial_version_limited_worker, loopback, old_worker_dials_server};
    use futures::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    #[test]
    fn opening_accepts_well_formed_init_connection() {
        let result = on_init_connection(
            Opening,
            ClientMessage::InitConnection {
                capabilities: GradientCapabilities::default(),
                id: "peer-1".into(),
            },
        );
        let g = result.expect("expected Greeted");
        assert_eq!(g.peer_id, "peer-1");
    }

    #[test]
    fn opening_rejects_wrong_variant() {
        let result = on_init_connection(Opening, ClientMessage::Draining);
        assert!(matches!(
            result,
            Err(Intent::Reject(Rejection::ExpectedInitConnection))
        ));
    }

    #[test]
    fn greeted_to_authenticated_accepts_valid_auth_response() {
        let greeted = Greeted {
            peer_id: "peer-1".into(),
            client_capabilities: GradientCapabilities {
                build: true,
                ..Default::default()
            },
        };
        let negotiated = GradientCapabilities {
            build: true,
            ..Default::default()
        };
        let result = on_auth_response(
            greeted.clone(),
            ClientMessage::AuthResponse {
                tokens: vec![("peer-1".into(), "plaintext".into())],
            },
            negotiated.clone(),
        );
        let a = result.expect("expected Authenticated");
        assert_eq!(a.peer_id, "peer-1");
        assert_eq!(a.negotiated, negotiated);
    }

    #[test]
    fn greeted_rejects_wrong_message_variant() {
        let greeted = Greeted {
            peer_id: "peer-1".into(),
            client_capabilities: GradientCapabilities::default(),
        };
        let result = on_auth_response(
            greeted,
            ClientMessage::Draining,
            GradientCapabilities::default(),
        );
        assert!(matches!(
            result,
            Err(Intent::Reject(Rejection::ExpectedAuthResponse))
        ));
    }

    struct Admits(Vec<String>);

    #[async_trait::async_trait]
    impl DialerAuthority for Admits {
        async fn admit(
            &self,
            _: &str,
            advertised: GradientCapabilities,
        ) -> anyhow::Result<AuthOutcome> {
            Ok(AuthOutcome::Accept {
                authorized_peers: self.0.clone(),
                failed_peers: vec![],
                granted_capabilities: advertised,
                user_url_destination_allowlist: vec![],
            })
        }
    }

    struct Worker(&'static str);

    #[async_trait::async_trait]
    impl PeerIdentity for Worker {
        fn peer_id(&self) -> String {
            self.0.into()
        }

        async fn tokens_for(&self, _: &[String]) -> anyhow::Result<Vec<(String, SecretString)>> {
            Ok(vec![])
        }
    }

    #[async_trait::async_trait]
    impl CapabilitiesProvider for Worker {
        async fn capabilities(&self) -> GradientCapabilities {
            GradientCapabilities {
                build: true,
                ..Default::default()
            }
        }
    }

    struct Expects(Vec<(String, SecretString)>);

    #[async_trait::async_trait]
    impl DialerVerifier for Expects {
        async fn verify(&self, _: &str, tokens: &[(String, SecretString)]) -> bool {
            tokens == self.0.as_slice()
        }
    }

    fn credentials() -> DialerCredentials {
        DialerCredentials {
            worker_id: "w1".into(),
            tokens: vec![("p1".into(), "s3cret".into())],
        }
    }

    fn rejection(outcome: anyhow::Result<HandshakeResult>) -> Rejected {
        let Err(error) = outcome else {
            panic!("expected a rejection");
        };
        error.downcast::<Rejected>().expect("a Rejected error")
    }

    #[tokio::test]
    async fn a_server_dialed_session_authenticates_with_the_dialers_tokens() {
        let (mut accepted, mut dialing) = loopback().await;
        let (credentials, authority) = (credentials(), Admits(vec!["p1".into()]));
        let verifier = Expects(credentials.tokens.clone());
        let (dialer, dialed) = tokio::join!(
            as_dialer(&mut dialing, &credentials, &authority),
            as_dialed(&mut accepted, &Worker("w1"), &Worker("w1"), &verifier),
        );

        let dialer = dialer.expect("dialer handshake");
        let dialed = dialed.expect("dialed handshake");
        assert_eq!(dialer.peer_id, "w1");
        assert_eq!(dialer.version, *crate::PROTO_VERSIONS.end());
        assert!(dialer.negotiated.build);
        assert_eq!(dialed.authorized_peers, vec!["p1".to_string()]);
    }

    #[tokio::test]
    async fn a_wrong_token_is_answered_with_401_and_nothing_else() {
        let (accepted, mut dialing) = loopback().await;
        let worker = async move {
            let mut accepted = accepted;
            let wrong = Expects(vec![("p1".into(), "other".into())]);
            let outcome = as_dialed(&mut accepted, &Worker("w1"), &Worker("w1"), &wrong).await;
            drop(accepted);
            outcome
        };
        let server = async {
            dialing
                .send_msg(&ServerMessage::Authenticate {
                    worker_id: "w1".into(),
                    tokens: credentials().tokens,
                })
                .await
                .expect("send Authenticate");
            (dialing.recv_msg().await, dialing.recv_msg().await)
        };

        let (outcome, (first, second)) = tokio::join!(worker, server);
        assert_eq!(rejection(outcome).code, 401);
        assert_eq!(
            first,
            Some(ClientMessage::Reject {
                code: 401,
                reason: "unknown worker id or wrong token".into(),
            })
        );
        assert_eq!(second, None);
    }

    #[tokio::test]
    async fn an_out_of_order_server_message_with_tokens_is_reported_by_type_only_without_the_tokens()
     {
        let (mut accepted, mut dialing) = loopback().await;
        let server = async {
            accepted.recv_msg().await.expect("InitConnection");
            accepted
                .send_msg(&ServerMessage::Authenticate {
                    worker_id: "w1".into(),
                    tokens: credentials().tokens,
                })
                .await
                .expect("send Authenticate");
        };

        let (outcome, ()) =
            tokio::join!(as_peer(&mut dialing, &Worker("w1"), &Worker("w1")), server);
        let error = format!("{:#}", outcome.expect_err("out-of-order message"));
        assert!(error.contains("Authenticate"));
        assert!(!error.contains("s3cret"));
    }

    #[tokio::test]
    async fn a_worker_dialed_handshake_fails_with_the_refusal_text_when_server_announces_only_version_66()
     {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let url = format!("ws://{}", listener.local_addr().expect("local addr"));
        let server = async {
            let (tcp, _) = listener.accept().await.expect("accept");
            let mut ws = tokio_tungstenite::accept_async(tcp).await.expect("upgrade");
            ws.send(Message::Binary(version_frame(&(66..=66))))
                .await
                .expect("send the version frame");
            ws.next().await;
            ws.next().await;
        };
        let worker = async {
            let mut socket = crate::client::dial(&url).await.expect("dial");
            let outcome = as_peer(&mut socket, &Worker("w1"), &Worker("w1")).await;
            (outcome.is_err(), socket.refusal().map(str::to_owned))
        };

        let ((), (failed, refusal)) = tokio::join!(server, worker);
        assert!(failed);
        let newest = crate::PROTO_VERSIONS.end();
        let expected = format!("no shared protocol version: ours 67..={newest}, peer 66..=66");
        assert_eq!(refusal, Some(expected));
    }

    #[tokio::test]
    async fn an_unknown_worker_id_is_rejected_with_401() {
        let (mut accepted, mut dialing) = loopback().await;
        let (credentials, authority) = (credentials(), Admits(vec![]));
        let verifier = Expects(credentials.tokens.clone());
        let (dialer, _) = tokio::join!(
            as_dialer(&mut dialing, &credentials, &authority),
            as_dialed(&mut accepted, &Worker("w2"), &Worker("w2"), &verifier),
        );

        assert_eq!(rejection(dialer).code, 401);
    }

    #[tokio::test]
    async fn a_dialed_side_that_checks_the_tokens_itself_answers_the_dialer() {
        let (mut accepted, mut dialing) = loopback().await;
        let dialed = async {
            let Some(FirstMessage::Server(first)) = accepted.recv_first_message().await else {
                panic!("expected Authenticate first");
            };
            let claim = on_authenticate(first).expect("an Authenticate");
            assert_eq!(claim.tokens, credentials().tokens);
            answer_dialer(&mut accepted, &Worker("w1"), &Worker("w1")).await
        };

        let (credentials, authority) = (credentials(), Admits(vec!["p1".into()]));
        let (dialer, dialed) =
            tokio::join!(as_dialer(&mut dialing, &credentials, &authority), dialed);
        assert_eq!(dialer.expect("dialer handshake").peer_id, "w1");
        assert_eq!(
            dialed.expect("dialed handshake").authorized_peers,
            vec!["p1".to_string()]
        );
    }

    struct NoPeerTestAuthority;

    #[async_trait::async_trait]
    impl PeerAuthority for NoPeerTestAuthority {
        type Challenge = ();

        async fn challenge(&self, _: &str) -> anyhow::Result<((), Vec<String>)> {
            Ok(((), vec![]))
        }

        async fn authorize(
            &self,
            _: &str,
            (): (),
            _: &[(String, SecretString)],
            _: GradientCapabilities,
        ) -> anyhow::Result<AuthOutcome> {
            unreachable!()
        }
    }

    fn init_connection() -> ClientMessage {
        ClientMessage::InitConnection {
            capabilities: GradientCapabilities::default(),
            id: "w1".into(),
        }
    }

    #[tokio::test]
    async fn a_worker_at_min_supported_version_passes_the_handshake() {
        use crate::messages::MIN_WORKER_PROTO_VERSION;

        let (mut server, mut worker) = old_worker_dials_server(MIN_WORKER_PROTO_VERSION).await;
        let worker = async move {
            worker.send(init_connection()).await;
            worker.recv().await
        };

        let (_, answer) = tokio::join!(as_authority(&mut server, &NoPeerTestAuthority), worker);
        assert!(matches!(answer, ServerMessage::AuthChallenge { peers } if peers.is_empty()));
        assert_eq!(server.version(), Some(MIN_WORKER_PROTO_VERSION));
    }

    struct HidingAuthority;

    #[async_trait::async_trait]
    impl PeerAuthority for HidingAuthority {
        type Challenge = ();

        fn hide_registered_projects(&self) -> bool {
            true
        }

        async fn challenge(&self, _: &str) -> anyhow::Result<((), Vec<String>)> {
            Ok(((), vec!["private-project".into()]))
        }

        async fn authorize(
            &self,
            _: &str,
            (): (),
            _: &[(String, SecretString)],
            _: GradientCapabilities,
        ) -> anyhow::Result<AuthOutcome> {
            unreachable!()
        }
    }

    #[tokio::test]
    async fn only_workers_that_cannot_send_all_tokens_learn_who_registered_them() {
        for (version, expected) in [
            (MIN_WORKER_PROTO_VERSION_ALL_TOKENS, ANY_PEER_ID),
            (MIN_WORKER_PROTO_VERSION_ALL_TOKENS - 1, "private-project"),
        ] {
            let (mut server, mut worker) = old_worker_dials_server(version).await;
            let worker = async move {
                worker.send(init_connection()).await;
                worker.recv().await
            };
            let (_, answer) = tokio::join!(as_authority(&mut server, &HidingAuthority), worker);
            let ServerMessage::AuthChallenge { peers } = answer else {
                panic!("expected AuthChallenge");
            };
            assert_eq!(peers, [expected], "version {version}");
        }
    }

    #[tokio::test]
    async fn a_dialed_worker_at_min_supported_version_passes_the_handshake() {
        use crate::messages::MIN_WORKER_PROTO_VERSION;

        let (mut server, mut worker) = dial_version_limited_worker(MIN_WORKER_PROTO_VERSION).await;
        let worker = async move {
            let authenticate = worker.recv().await;
            worker.send(init_connection()).await;
            (authenticate, worker.recv().await)
        };

        let (credentials, authority) = (credentials(), Admits(vec!["p1".into()]));
        let (outcome, (authenticate, answer)) =
            tokio::join!(as_dialer(&mut server, &credentials, &authority), worker);
        assert!(matches!(authenticate, ServerMessage::Authenticate { .. }));
        let result = outcome.expect("a worker at the minimum supported version is accepted");
        assert_eq!(result.version, MIN_WORKER_PROTO_VERSION);
        assert!(matches!(answer, ServerMessage::InitAck { .. }));
    }

    #[tokio::test]
    async fn a_worker_below_job_limits_since_passes_the_handshake() {
        use crate::messages::JOB_LIMITS_SINCE;

        let (mut server, mut worker) = old_worker_dials_server(JOB_LIMITS_SINCE - 1).await;
        let worker = async move {
            worker.send(init_connection()).await;
            worker.recv().await
        };

        let (_, answer) = tokio::join!(as_authority(&mut server, &NoPeerTestAuthority), worker);
        assert!(matches!(answer, ServerMessage::AuthChallenge { peers } if peers.is_empty()));
        assert_eq!(server.version(), Some(JOB_LIMITS_SINCE - 1));
    }
}
