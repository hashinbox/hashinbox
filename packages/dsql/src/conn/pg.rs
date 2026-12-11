use std::error::Error as _;

use diesel::{ConnectionError, ConnectionResult};
use rustls::ClientConfig;
use rustls_platform_verifier::BuilderVerifierExt as _;
use tokio_postgres::{
    Config, NoTls,
    config::{SslMode, SslNegotiation},
};
use tokio_postgres_rustls::MakeRustlsConnect;

use super::Conn;

pub(super) fn tls_connector() -> Result<MakeRustlsConnect, rustls::Error> {
    // TODO: On the next TLS dependency upgrade, revisit provider selection and
    // verifier error handling: Rustls 0.23.48 deprecates ring::default_provider(),
    // and platform-verifier 0.7 has fallible setup.
    let config =
        ClientConfig::builder_with_provider(rustls::crypto::ring::default_provider().into())
            .with_safe_default_protocol_versions()?
            .with_platform_verifier()
            .with_no_client_auth();
    Ok(MakeRustlsConnect::new(config))
}

pub(super) async fn connect(url: &str, tls: MakeRustlsConnect) -> ConnectionResult<Conn> {
    let config = url
        .parse::<Config>()
        .map_err(|error| ConnectionError::BadConnection(error.to_string()))?;
    // Direct TLS requires verifying the negotiated PostgreSQL ALPN protocol.
    if config.get_ssl_negotiation() == SslNegotiation::Direct {
        return Err(ConnectionError::BadConnection(
            "sslnegotiation=direct is not supported; omit it or use sslnegotiation=postgres".into(),
        ));
    }
    if config.get_ssl_mode() == SslMode::Disable {
        // TODO: TLS handoff skips diesel's Start/Finish establishment events,
        // query events remain. Native setup can preserve the callbacks for Disable.
        // Pending decision: use preserving native establishment for `sslmode=disable`
        // or explicitly accept the the loss of its establishment events.
        // TLS-only API context: https://github.com/diesel-rs/diesel_async/discussions/184
        let (client, connection) = config.connect(NoTls).await.map_err(connect_error)?;
        Conn::try_from_client_and_connection(client, connection).await
    } else {
        // tokio-postgres handles `prefer` negotiation. Never retry a failed
        // TLS handshake with NoTls.
        let (client, connection) = config.connect(tls).await.map_err(connect_error)?;
        Conn::try_from_client_and_connection(client, connection).await
    }
}

fn connect_error(error: tokio_postgres::Error) -> ConnectionError {
    let message = match error.source() {
        Some(cause) => format!("{error}: {cause}"),
        None => error.to_string(),
    };
    ConnectionError::BadConnection(message)
}
