//! Loopback transport comparison. No discovery, relays or application data.
use iroh::{Endpoint, EndpointAddr, endpoint::presets};
use noq::{crypto::rustls::HandshakeData, rustls::NamedGroup};
use std::time::{Duration, Instant};

const ALPN: &[u8] = b"forwiroh-bench/1";

async fn endpoint() -> Endpoint {
    Endpoint::builder(presets::Minimal)
        .alpns(vec![ALPN.to_vec()])
        .clear_ip_transports()
        .bind_addr("127.0.0.1:0")
        .unwrap()
        .bind()
        .await
        .unwrap()
}

async fn measure() {
    let server = endpoint().await;
    let addr = EndpointAddr::new(server.id()).with_ip_addr(server.bound_sockets()[0]);
    let mut setup = Vec::new();
    let mut rates = Vec::new();
    let block = vec![42; 65536];
    for run in 0..31 {
        // Fresh client identities avoid session resumption and cached paths.
        let client = endpoint().await;
        let start = Instant::now();
        let (tx, rx) = tokio::join!(client.connect(addr.clone(), ALPN), async {
            server.accept().await.unwrap().await.unwrap()
        });
        let elapsed = start.elapsed().as_micros();
        let tx = tx.unwrap();
        for conn in [&tx, &rx] {
            let data = conn
                .handshake_data()
                .unwrap()
                .downcast::<HandshakeData>()
                .unwrap();
            assert_eq!(
                data.negotiated_key_exchange_group,
                Some(NamedGroup::X25519MLKEM768)
            );
        }
        if run > 0 {
            setup.push(elapsed);
        }
        if run % 5 == 0 {
            let start = Instant::now();
            let (_, bytes) = tokio::join!(
                async {
                    let mut stream = tx.open_uni().await.unwrap();
                    for _ in 0..256 {
                        stream.write_all(&block).await.unwrap();
                    }
                    stream.finish().unwrap();
                },
                async {
                    let mut stream = rx.accept_uni().await.unwrap();
                    let mut len = 0;
                    while let Some(chunk) = stream.read_chunk(65536).await.unwrap() {
                        len += chunk.len();
                    }
                    len
                }
            );
            assert_eq!(bytes, 16 * 1024 * 1024);
            if run > 0 {
                rates.push(16.0 / start.elapsed().as_secs_f64());
            }
        }
        tx.close(0u32.into(), b"done");
        rx.closed().await;
        client.close().await;
    }
    server.close().await;
    setup.sort_unstable();
    rates.sort_by(f64::total_cmp);
    println!(
        "hybrid setup p50={} us p95={} us, median={:.1} MiB/s",
        (setup[14] + setup[15]) / 2,
        setup[28],
        (rates[2] + rates[3]) / 2.0
    );
}

#[tokio::main(worker_threads = 2)]
async fn main() {
    tokio::time::timeout(Duration::from_secs(120), measure())
        .await
        .unwrap();
}
