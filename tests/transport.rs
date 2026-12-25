use proxi::transport::{Profile, client};
use tokio::io::AsyncReadExt;

async fn hello(profile: Profile) -> Vec<u8> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let request = tokio::spawn(async move {
        client(profile).unwrap().get(format!("https://localhost:{}", address.port())).send().await
    });
    let captured = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut header = [0; 5];
        socket.read_exact(&mut header).await.unwrap();
        assert_eq!(header[0], 22);
        let size = u16::from_be_bytes([header[3], header[4]]) as usize;
        assert!(size < 65536);
        let mut body = vec![0; size];
        socket.read_exact(&mut body).await.unwrap();
        body
    })
    .await
    .unwrap();
    let result = request.await.unwrap();
    assert!(result.is_err());
    captured
}
fn ciphers(hello: &[u8]) -> Vec<u16> {
    assert_eq!(hello[0], 1);
    let session_size = hello[38] as usize;
    let at = 39 + session_size;
    let size = u16::from_be_bytes([hello[at], hello[at + 1]]) as usize;
    hello[at + 2..at + 2 + size].as_chunks::<2>().0.iter().copied().map(u16::from_be_bytes).collect()
}
#[tokio::test]
async fn provider_tls_profiles_emit_distinct_client_hellos() {
    let node = hello(Profile::Node).await;
    let chrome = hello(Profile::Chrome).await;
    let expected =
        [4865, 4866, 4867, 49195, 49199, 49196, 49200, 52393, 52392, 49161, 49171, 49162, 49172, 156, 157, 47, 53];
    assert_eq!(ciphers(&node), expected);
    // signature_algorithms, extension length, vector length and all fourteen schemes in wire order.
    let signatures = [
        13u16, 30, 28, 0x0905, 0x0906, 0x0904, 0x0403, 0x0804, 0x0401, 0x0503, 0x0805, 0x0501, 0x0806, 0x0601, 0x0807,
        0x0603, 0x0201,
    ]
    .into_iter()
    .flat_map(u16::to_be_bytes)
    .collect::<Vec<_>>();
    assert!(node.windows(signatures.len()).any(|window| window == signatures));
    assert!(node.windows(b"http/1.1".len()).any(|window| window == b"http/1.1"));
    assert!(!node.windows(3).any(|window| window == b"\x02h2"));
    assert!(ciphers(&chrome).iter().any(|cipher| cipher & 0x0f0f == 0x0a0a));
    assert_ne!(ciphers(&node), ciphers(&chrome));
    let http1 = hello(Profile::Http1).await;
    assert!(http1.windows(b"http/1.1".len()).any(|window| window == b"http/1.1"));
    assert!(!http1.windows(3).any(|window| window == b"\x02h2"));
}
