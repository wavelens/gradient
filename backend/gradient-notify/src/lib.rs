/*
 * SPDX-FileCopyrightText: 2026 Wavelens GmbH <info@wavelens.io>
 *
 * SPDX-License-Identifier: AGPL-3.0-only
 */

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use gradient_types::EmailConfig;
use lettre::message::header::ContentType;
use lettre::transport::smtp::SUBMISSIONS_PORT;
use lettre::transport::smtp::authentication::Credentials;
use lettre::transport::smtp::client::{Tls, TlsParameters};
use lettre::transport::smtp::response::Response;
use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
use std::time::Duration;
use thiserror::Error;
use tokio::fs;
use tracing::info;

const EMAIL_SEND_TIMEOUT: Duration = Duration::from_secs(60);

#[async_trait]
pub trait EmailSender: Send + Sync + std::fmt::Debug + 'static {
    fn is_enabled(&self) -> bool;

    async fn send_verification_email(
        &self,
        to_email: &str,
        to_name: &str,
        verification_url: &str,
    ) -> Result<()>;

    async fn send_password_reset_email(
        &self,
        to_email: &str,
        to_name: &str,
        reset_token: &str,
        base_url: &str,
    ) -> Result<()>;

    async fn send_action_mail(
        &self,
        to: &[String],
        subject: &str,
        body: &str,
        message_id: Option<&str>,
    ) -> Result<MailDeliveryResult>;

    async fn send_invitation_email(
        &self,
        to_email: &str,
        to_name: &str,
        invite: &InvitationMail<'_>,
    ) -> Result<()>;

    async fn send_subscription_mail(
        &self,
        to: &[String],
        mail: &SubscriptionMail<'_>,
    ) -> Result<()>;
}

#[derive(Clone, Debug)]
pub struct MailDeliveryResult {
    pub status_code: i32,
    pub server_response: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InviteScope {
    Project,
    Cache,
    Team,
}

impl InviteScope {
    fn label(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Cache => "cache",
            Self::Team => "team",
        }
    }
}

#[derive(Clone, Debug)]
pub struct InvitationMail<'a> {
    pub scope: InviteScope,
    pub scope_display_name: &'a str,
    pub role: &'a str,
    pub inviter: &'a str,
    pub accept_url: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubscriptionEvent {
    Requested,
    Approved,
    Denied,
}

#[derive(Clone, Debug)]
pub struct SubscriptionMail<'a> {
    pub event: SubscriptionEvent,
    pub project_display_name: &'a str,
    pub cache_display_name: &'a str,
    pub mode: &'a str,
    pub actor: &'a str,
    pub link: String,
}

#[derive(Debug, Error, Clone, Copy, PartialEq, Eq)]
pub enum EmailError {
    #[error("SMTP is not configured on this server")]
    SmtpNotConfigured,
}

#[derive(Debug)]
pub struct EmailService {
    transport: Option<AsyncSmtpTransport<Tokio1Executor>>,
    from_address: String,
    from_name: String,
}

impl EmailService {
    pub async fn new(config: Option<EmailConfig>) -> Result<Self> {
        let Some(config) = config else {
            return Ok(Self {
                transport: None,
                from_address: String::new(),
                from_name: String::new(),
            });
        };

        let smtp_password = fs::read_to_string(&config.smtp_password_file)
            .await
            .context("read SMTP password file")?
            .trim()
            .to_string();

        let credentials = Credentials::new(config.smtp_username.clone(), smtp_password);

        let transport = if !config.enable_tls {
            let tls =
                TlsParameters::new(config.smtp_host.clone()).context("create SMTP transport")?;
            AsyncSmtpTransport::<Tokio1Executor>::builder_dangerous(&config.smtp_host)
                .tls(Tls::Opportunistic(tls))
                .credentials(credentials)
                .port(config.smtp_port)
                .build()
        } else {
            let builder = match config.smtp_port {
                SUBMISSIONS_PORT => AsyncSmtpTransport::<Tokio1Executor>::relay(&config.smtp_host),
                _ => AsyncSmtpTransport::<Tokio1Executor>::starttls_relay(&config.smtp_host),
            };
            builder
                .context("create SMTP transport")?
                .credentials(credentials)
                .port(config.smtp_port)
                .build()
        };

        Ok(Self {
            transport: Some(transport),
            from_address: config.from_address.clone(),
            from_name: config.from_name.clone(),
        })
    }

    fn transport(&self) -> Result<&AsyncSmtpTransport<Tokio1Executor>, EmailError> {
        self.transport.as_ref().ok_or(EmailError::SmtpNotConfigured)
    }

    async fn send_smtp_email_with_timeout(&self, email: Message) -> Result<Response> {
        tokio::time::timeout(EMAIL_SEND_TIMEOUT, self.transport()?.send(email))
            .await
            .context("The mail server did not answer within 60 seconds.")?
            .context("send email")
    }
}

#[async_trait]
impl EmailSender for EmailService {
    fn is_enabled(&self) -> bool {
        self.transport.is_some()
    }

    async fn send_verification_email(
        &self,
        to_email: &str,
        to_name: &str,
        verification_url: &str,
    ) -> Result<()> {
        let email_body = verification_email_html(to_name, verification_url);

        let email = Message::builder()
            .from(
                format!("{} <{}>", self.from_name, self.from_address)
                    .parse()
                    .context("invalid from address")?,
            )
            .to(format!("{} <{}>", to_name, to_email)
                .parse()
                .context("invalid to address")?)
            .subject("Verify your email address - Gradient")
            .header(ContentType::TEXT_HTML)
            .body(email_body)
            .context("build email")?;

        self.send_smtp_email_with_timeout(email).await?;

        info!(to = to_email, "Verification email sent");
        Ok(())
    }

    async fn send_password_reset_email(
        &self,
        to_email: &str,
        to_name: &str,
        reset_token: &str,
        base_url: &str,
    ) -> Result<()> {
        let reset_url = format!("{}/reset-password?token={}", base_url, reset_token);

        let email_body = password_reset_email_html(to_name, &reset_url);

        let email = Message::builder()
            .from(
                format!("{} <{}>", self.from_name, self.from_address)
                    .parse()
                    .context("invalid from address")?,
            )
            .to(format!("{} <{}>", to_name, to_email)
                .parse()
                .context("invalid to address")?)
            .subject("Reset your password - Gradient")
            .header(ContentType::TEXT_HTML)
            .body(email_body)
            .context("build email")?;

        self.send_smtp_email_with_timeout(email).await?;

        info!(to = to_email, "Password reset email sent");
        Ok(())
    }

    async fn send_action_mail(
        &self,
        to: &[String],
        subject: &str,
        body: &str,
        message_id: Option<&str>,
    ) -> Result<MailDeliveryResult> {
        if to.is_empty() {
            bail!("send_action_mail: no recipients");
        }

        let from = format!("{} <{}>", self.from_name, self.from_address);
        let mut builder = Message::builder()
            .from(from.parse().context("invalid from address")?)
            .subject(subject);
        if let Some(id) = message_id {
            let domain = self.from_address.rsplit('@').next().unwrap_or_default();
            builder = builder.message_id(Some(format!("<{id}@{domain}>")));
        }
        for addr in to {
            builder = builder.bcc(addr.parse().context("invalid recipient")?);
        }
        let msg = builder
            .header(ContentType::TEXT_PLAIN)
            .body(body.to_string())
            .context("build email message")?;
        let response = self.send_smtp_email_with_timeout(msg).await?;
        Ok(MailDeliveryResult {
            status_code: u16::from(response.code()) as i32,
            server_response: response.message().collect::<Vec<_>>().join(" "),
        })
    }
    async fn send_invitation_email(
        &self,
        to_email: &str,
        to_name: &str,
        invite: &InvitationMail<'_>,
    ) -> Result<()> {
        let subject = format!(
            "You have been invited to the {} {} - Gradient",
            invite.scope_display_name,
            invite.scope.label()
        );

        let email = Message::builder()
            .from(
                format!("{} <{}>", self.from_name, self.from_address)
                    .parse()
                    .context("invalid from address")?,
            )
            .to(format!("{} <{}>", to_name, to_email)
                .parse()
                .context("invalid to address")?)
            .subject(subject)
            .header(ContentType::TEXT_HTML)
            .body(invitation_email_html(to_name, invite))
            .context("build email")?;

        self.send_smtp_email_with_timeout(email).await?;

        info!(to = to_email, "Invitation email sent");
        Ok(())
    }

    async fn send_subscription_mail(
        &self,
        to: &[String],
        mail: &SubscriptionMail<'_>,
    ) -> Result<()> {
        if to.is_empty() {
            return Ok(());
        }

        let subject = match mail.event {
            SubscriptionEvent::Requested => format!(
                "{} requests access to the {} cache - Gradient",
                mail.project_display_name, mail.cache_display_name
            ),
            SubscriptionEvent::Approved => format!(
                "{} may now use the {} cache - Gradient",
                mail.project_display_name, mail.cache_display_name
            ),
            SubscriptionEvent::Denied => format!(
                "Cache request for {} was declined - Gradient",
                mail.project_display_name
            ),
        };

        let mut builder = Message::builder()
            .from(
                format!("{} <{}>", self.from_name, self.from_address)
                    .parse()
                    .context("invalid from address")?,
            )
            .subject(subject);
        for addr in to {
            builder = builder.bcc(addr.parse().context("invalid recipient")?);
        }

        let msg = builder
            .header(ContentType::TEXT_HTML)
            .body(subscription_email_html(mail))
            .context("build email")?;

        self.send_smtp_email_with_timeout(msg).await?;

        Ok(())
    }
}

fn verification_email_html(name: &str, verification_url: &str) -> String {
    let name = escape_html_special_characters(name);
    let verification_url = escape_html_special_characters(verification_url);
    format!(
        r#"
<!DOCTYPE html>
<html>
<head>
    <meta charset="utf-8">
    <title>Verify your email address</title>
</head>
<body style="font-family: Arial, sans-serif; line-height: 1.6; color: #333;">
    <div style="max-width: 600px; margin: 0 auto; padding: 20px;">
        <h1 style="color: #2c3e50;">Welcome to Gradient!</h1>
        
        <p>Hello {name},</p>
        
        <p>Thank you for registering with Gradient. To complete your registration and activate your account, please verify your email address by clicking the button below:</p>
        
        <div style="text-align: center; margin: 30px 0;">
            <a href="{verification_url}" 
               style="background-color: #3498db; color: white; padding: 12px 30px; text-decoration: none; border-radius: 5px; display: inline-block; font-weight: bold;">
                Verify Email Address
            </a>
        </div>
        
        <p>If the button above doesn't work, you can also copy and paste the following link into your browser:</p>
        <p style="word-break: break-all; background-color: #f8f9fa; padding: 10px; border-radius: 3px;">
            {verification_url}
        </p>
        
        <p>This verification link will expire in 24 hours for security reasons.</p>
        
        <p>If you didn't create an account with Gradient, you can safely ignore this email.</p>
        
        <hr style="border: none; border-top: 1px solid #eee; margin: 30px 0;">
        
        <p style="font-size: 12px; color: #666;">
            This email was sent by Gradient. If you have any questions, please contact your system administrator.
        </p>
    </div>
</body>
</html>
"#
    )
}

fn password_reset_email_html(name: &str, reset_url: &str) -> String {
    let name = escape_html_special_characters(name);
    let reset_url = escape_html_special_characters(reset_url);
    format!(
        r#"
<!DOCTYPE html>
<html>
<head>
    <meta charset="utf-8">
    <title>Reset your password</title>
</head>
<body style="font-family: Arial, sans-serif; line-height: 1.6; color: #333;">
    <div style="max-width: 600px; margin: 0 auto; padding: 20px;">
        <h1 style="color: #2c3e50;">Password Reset Request</h1>
        
        <p>Hello {name},</p>
        
        <p>We received a request to reset your password for your Gradient account. If you made this request, click the button below to reset your password:</p>
        
        <div style="text-align: center; margin: 30px 0;">
            <a href="{reset_url}" 
               style="background-color: #e74c3c; color: white; padding: 12px 30px; text-decoration: none; border-radius: 5px; display: inline-block; font-weight: bold;">
                Reset Password
            </a>
        </div>
        
        <p>If the button above doesn't work, you can also copy and paste the following link into your browser:</p>
        <p style="word-break: break-all; background-color: #f8f9fa; padding: 10px; border-radius: 3px;">
            {reset_url}
        </p>
        
        <p>This password reset link will expire in 1 hour for security reasons.</p>
        
        <p><strong>If you didn't request a password reset, you can safely ignore this email.</strong> Your password will remain unchanged.</p>
        
        <hr style="border: none; border-top: 1px solid #eee; margin: 30px 0;">
        
        <p style="font-size: 12px; color: #666;">
            This email was sent by Gradient. If you have any questions, please contact your system administrator.
        </p>
    </div>
</body>
</html>
"#
    )
}

fn invitation_email_html(name: &str, invite: &InvitationMail<'_>) -> String {
    let name = escape_html_special_characters(name);
    let scope = invite.scope.label();
    let scope_name = escape_html_special_characters(invite.scope_display_name);
    let role = escape_html_special_characters(invite.role);
    let inviter = escape_html_special_characters(invite.inviter);
    let accept_url = escape_html_special_characters(&invite.accept_url);
    format!(
        r#"
<!DOCTYPE html>
<html>
<head>
    <meta charset="utf-8">
    <title>You have been invited</title>
</head>
<body style="font-family: Arial, sans-serif; line-height: 1.6; color: #333;">
    <div style="max-width: 600px; margin: 0 auto; padding: 20px;">
        <h1 style="color: #2c3e50;">You have been invited</h1>

        <p>Hello {name},</p>

        <p>{inviter} invited you to the <strong>{scope_name}</strong> {scope} on Gradient as <strong>{role}</strong>.</p>

        <div style="text-align: center; margin: 30px 0;">
            <a href="{accept_url}"
               style="background-color: #3498db; color: white; padding: 12px 30px; text-decoration: none; border-radius: 5px; display: inline-block; font-weight: bold;">
                Review Invitation
            </a>
        </div>

        <p>If the button above doesn't work, you can also copy and paste the following link into your browser:</p>
        <p style="word-break: break-all; background-color: #f8f9fa; padding: 10px; border-radius: 3px;">
            {accept_url}
        </p>

        <p>You need to be signed in as the invited account to accept. The invitation expires in 7 days, and you can also find it under Settings, My Invites.</p>

        <p>If you were not expecting this invitation, you can safely ignore this email.</p>

        <hr style="border: none; border-top: 1px solid #eee; margin: 30px 0;">

        <p style="font-size: 12px; color: #666;">
            This email was sent by Gradient. If you have any questions, please contact your system administrator.
        </p>
    </div>
</body>
</html>
"#
    )
}

fn subscription_email_html(mail: &SubscriptionMail<'_>) -> String {
    let project = escape_html_special_characters(mail.project_display_name);
    let cache = escape_html_special_characters(mail.cache_display_name);
    let mode = escape_html_special_characters(mail.mode);
    let actor = escape_html_special_characters(mail.actor);
    let link = escape_html_special_characters(&mail.link);
    let (heading, body) = match mail.event {
        SubscriptionEvent::Requested => (
            "Cache subscription requested",
            format!(
                "{actor} asked to subscribe the <strong>{project}</strong> project to the <strong>{cache}</strong> cache in <strong>{mode}</strong> mode."
            ),
        ),
        SubscriptionEvent::Approved => (
            "Cache subscription approved",
            format!(
                "{actor} approved the <strong>{project}</strong> project's subscription to the <strong>{cache}</strong> cache in <strong>{mode}</strong> mode."
            ),
        ),
        SubscriptionEvent::Denied => (
            "Cache subscription declined",
            format!(
                "{actor} declined the <strong>{project}</strong> project's request to subscribe to the <strong>{cache}</strong> cache."
            ),
        ),
    };

    format!(
        r#"
<!DOCTYPE html>
<html>
<head>
    <meta charset="utf-8">
    <title>{heading}</title>
</head>
<body style="font-family: Arial, sans-serif; line-height: 1.6; color: #333;">
    <div style="max-width: 600px; margin: 0 auto; padding: 20px;">
        <h1 style="color: #2c3e50;">{heading}</h1>

        <p>{body}</p>

        <div style="text-align: center; margin: 30px 0;">
            <a href="{link}"
               style="background-color: #3498db; color: white; padding: 12px 30px; text-decoration: none; border-radius: 5px; display: inline-block; font-weight: bold;">
                Open in Gradient
            </a>
        </div>

        <hr style="border: none; border-top: 1px solid #eee; margin: 30px 0;">

        <p style="font-size: 12px; color: #666;">
            This email was sent by Gradient. If you have any questions, please contact your system administrator.
        </p>
    </div>
</body>
</html>
"#
    )
}

fn escape_html_special_characters(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            c => escaped.push(c),
        }
    }
    escaped
}

pub fn generate_token() -> String {
    let token: [u8; 32] = rand::random();
    hex::encode(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

    #[tokio::test]
    async fn the_default_port_starts_in_plain_text_and_sends_no_login_without_starttls() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let smtp_port = listener.local_addr().unwrap().port();
        let password_file =
            std::env::temp_dir().join(format!("gradient-smtp-password-{smtp_port}"));
        std::fs::write(&password_file, "secret").unwrap();
        let service = EmailService::new(Some(EmailConfig {
            smtp_host: "127.0.0.1".into(),
            smtp_port,
            smtp_username: "gradient".into(),
            smtp_password_file: password_file.to_string_lossy().into_owned(),
            from_address: "gradient@example.com".into(),
            from_name: "Gradient".into(),
            enable_tls: true,
            require_verification: false,
            unregistered_recipient_domains: Vec::new(),
        }))
        .await
        .unwrap();
        std::fs::remove_file(&password_file).unwrap();

        let mail_server = async {
            let (stream, _) = listener.accept().await.unwrap();
            let (read, mut write) = stream.into_split();
            write.write_all(b"220 mail ready\r\n").await.unwrap();
            let mut lines = tokio::io::BufReader::new(read).lines();
            let mut received = Vec::new();
            while let Ok(Some(line)) = lines.next_line().await {
                let answer: &[u8] = match line.starts_with("EHLO") {
                    true => b"250-mail\r\n250 AUTH PLAIN LOGIN\r\n",
                    false => b"221 bye\r\n",
                };
                received.push(line);
                if write.write_all(answer).await.is_err() {
                    break;
                }
            }
            received
        };
        let recipients = ["bob@example.com".to_owned()];
        let (sent, received) = tokio::join!(
            async {
                let sent = service.send_action_mail(&recipients, "s", "b", None).await;
                drop(service);
                sent
            },
            mail_server
        );

        assert!(sent.is_err());
        assert!(received[0].starts_with("EHLO"), "{received:?}");
        assert!(
            !received.iter().any(|line| line.starts_with("AUTH")),
            "{received:?}"
        );
    }

    #[test]
    fn names_and_links_are_escaped_in_html_mails() {
        let html = verification_email_html("<b>Eve</b>", "https://ci.example/v?a=1&b=\"x\"");
        assert!(html.contains("Hello &lt;b&gt;Eve&lt;/b&gt;,"));
        assert!(html.contains("href=\"https://ci.example/v?a=1&amp;b=&quot;x&quot;\""));
        assert!(!html.contains("<b>Eve</b>"));

        let html = invitation_email_html(
            "Bob",
            &InvitationMail {
                scope: InviteScope::Team,
                scope_display_name: "<script>x</script>",
                role: "Admin",
                inviter: "Mallory & Co",
                accept_url: "https://ci.example/invite".into(),
            },
        );
        assert!(html.contains("<strong>&lt;script&gt;x&lt;/script&gt;</strong> team"));
        assert!(html.contains("Mallory &amp; Co invited you"));

        let html = subscription_email_html(&SubscriptionMail {
            event: SubscriptionEvent::Requested,
            project_display_name: "web\"app",
            cache_display_name: "main",
            mode: "read",
            actor: "<i>Al</i>",
            link: "https://ci.example/cache".into(),
        });
        assert!(html.contains("&lt;i&gt;Al&lt;/i&gt; asked"));
        assert!(html.contains("<strong>web&quot;app</strong>"));
    }

    #[test]
    fn a_token_is_64_hex_characters() {
        let token = generate_token();
        assert_eq!(token.len(), 64);
        assert!(token.chars().all(|c| c.is_ascii_hexdigit()));
        assert_ne!(token, generate_token());
    }
}
