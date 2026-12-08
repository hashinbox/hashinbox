use std::{io::ErrorKind, net};

use deadpool::managed::{PoolError, TimeoutType};
use diesel_async::pooled_connection::PoolError as DieselPoolError;
use tokio::{
    io::{self, AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    time::timeout,
};

use super::{Config, Duration, Pool, Pooled};

const CREATE_TIMEOUT: Duration = Duration::from_millis(500);

async fn accept_ssl_request(listener: &TcpListener) -> TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut request = [0; 8];
    stream.read_exact(&mut request).await.unwrap();
    assert_eq!(request, [0, 0, 0, 8, 4, 210, 22, 47]); // PostgreSQL SSLRequest
    stream
}

fn assert_creation_timeout(result: error::Result<Pooled>) {
    let Err(error) = result else {
        panic!("a stalled connection was lent from the pool");
    };
    assert_eq!(error.kind, error::Kind::Unavailable);
    assert_eq!(
        error.to_string(),
        format!("could not create a connection within {CREATE_TIMEOUT:?}")
    );
    assert!(matches!(
        error.find::<PoolError<DieselPoolError>>(),
        Some(PoolError::Timeout(TimeoutType::Create))
    ));
}

#[tokio::test]
async fn stalled_tls_times_out_and_releases_the_pool_slot() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = Config::new(format!("postgresql://test@{addr}/test"));
    config.max_size = 1;
    config.wait_timeout = Duration::from_secs(2);
    config.create_timeout = CREATE_TIMEOUT;
    let pool = Pool::open(config).unwrap();
    let server = async {
        let mut stream = accept_ssl_request(&listener).await;
        stream.write_all(b"S").await.unwrap();
        let mut header = [0; 5];
        stream.read_exact(&mut header).await.unwrap();
        assert_eq!(&header[..2], &[22, 3]); // TLS handshake record
        assert!(u16::from_be_bytes([header[3], header[4]]) > 0);
        assert_eq!(stream.read_u8().await.unwrap(), 1); // ClientHello
        // Leave the ClientHello unanswered and wait for the client to close.
        io::copy(&mut stream, &mut io::sink()).await.unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(pool.conn(), server)
    })
    .await
    .expect("stalled TLS did not time out and close");
    assert_creation_timeout(result);

    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(pool.conn(), async {
            // A new socket received the SSLRequest. Close it without replying.
            drop(accept_ssl_request(&listener).await);
        })
    })
    .await
    .expect("the next borrower did not open a new connection");
    let Err(error) = result else {
        panic!("an incomplete connection was lent from the pool");
    };
    assert!(
        matches!(
            error.find::<PoolError<DieselPoolError>>(),
            Some(PoolError::Backend(DieselPoolError::ConnectionError(_)))
        ),
        "{error}"
    );
}

#[tokio::test]
async fn stalled_session_setup_times_out_and_closes_the_connection() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mut config = Config::new(format!("postgresql://test@{addr}/test?sslmode=disable"));
    config.create_timeout = CREATE_TIMEOUT;
    let pool = Pool::open(config).unwrap();
    let server = async {
        let (mut stream, _) = listener.accept().await.unwrap();
        let len = stream.read_u32().await.unwrap() as usize;
        let mut startup = vec![0; len - 4];
        stream.read_exact(&mut startup).await.unwrap();
        assert_eq!(&startup[..4], &196_608_u32.to_be_bytes()); // protocol 3.0
        // AuthenticationOk followed by ReadyForQuery (idle).
        stream
            .write_all(b"R\0\0\0\x08\0\0\0\0Z\0\0\0\x05I")
            .await
            .unwrap();
        // No borrower has a connection yet, so this SQL request is session setup.
        assert!(
            matches!(stream.read_u8().await.unwrap(), b'P' | b'Q'),
            "expected a session setup query"
        );
        // TCP and authentication completed. Stall the setup query until EOF.
        io::copy(&mut stream, &mut io::sink()).await.unwrap();
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(pool.conn(), server)
    })
    .await
    .expect("stalled session setup did not time out and close");
    assert_creation_timeout(result);
}

#[tokio::test]
async fn require_rejects_server_that_refuses_tls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let pool = Pool::open(Config::new(format!(
        "postgresql://test@{addr}/test?sslmode=require"
    )))
    .unwrap();
    let server = async {
        let mut stream = accept_ssl_request(&listener).await;
        stream.write_all(b"N").await.unwrap();
        // The client must close without sending a plaintext startup message.
        assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(pool.conn(), server)
    })
    .await
    .expect("TLS refusal did not close the connection");
    let Err(error) = result else {
        panic!("sslmode=require accepted plaintext");
    };
    assert!(error.to_string().contains("server does not support TLS"));
}

#[tokio::test]
async fn direct_negotiation_is_rejected_before_connecting() {
    let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    for mode in ["require", "prefer", "disable"] {
        let pool = Pool::open(Config::new(format!(
            "postgresql://test@{addr}/test?sslmode={mode}&sslnegotiation=direct"
        )))
        .unwrap();
        let result = timeout(Duration::from_secs(5), pool.conn())
            .await
            .expect("direct negotiation did not fail promptly");
        let Err(error) = result else {
            panic!("accepted sslnegotiation=direct with sslmode={mode}");
        };
        assert!(
            error
                .to_string()
                .contains("sslnegotiation=direct is not supported"),
            "{error}"
        );
        assert_eq!(listener.accept().unwrap_err().kind(), ErrorKind::WouldBlock);
    }
}
