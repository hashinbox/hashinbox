use std::{io::ErrorKind, net};

use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::{TcpListener, TcpStream},
    time::timeout,
};

use super::{Config, Duration, Pool};

async fn accept_ssl_request(listener: &TcpListener) -> TcpStream {
    let (mut stream, _) = listener.accept().await.unwrap();
    let mut request = [0; 8];
    stream.read_exact(&mut request).await.unwrap();
    assert_eq!(request, [0, 0, 0, 8, 4, 210, 22, 47]); // PostgreSQL SSLRequest
    stream
}

#[tokio::test]
async fn default_prefer_starts_tls_when_the_server_accepts() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let pool = Pool::open(Config::new(format!("postgresql://test@{addr}/test"))).unwrap();
    let server = async {
        let mut stream = accept_ssl_request(&listener).await;
        stream.write_all(b"S").await.unwrap();
        let mut header = [0; 5];
        stream.read_exact(&mut header).await.unwrap();
        assert_eq!(&header[..2], &[22, 3]); // TLS handshake record
        assert!(u16::from_be_bytes([header[3], header[4]]) > 0);
        assert_eq!(stream.read_u8().await.unwrap(), 1); // ClientHello
    };
    let (result, ()) = timeout(Duration::from_secs(5), async {
        tokio::join!(pool.conn(), server)
    })
    .await
    .expect("the client did not start TLS");
    assert!(result.is_err(), "test server cannot complete TLS");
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
