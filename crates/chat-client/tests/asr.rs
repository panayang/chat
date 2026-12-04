//! Offline loopback protocol test; no credentials or provider calls.
use chat_client::{AsrOptions, DevelopmentClient};
use std::{
    io::{Read, Write},
    net::TcpListener,
};
use uuid::Uuid;
use zeroize::Zeroizing;

#[tokio::test]
async fn asr_quotes_and_audio_envelope_round_trip() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let quote_id = Uuid::new_v4();
    let request_id = Uuid::new_v4();
    let server = std::thread::spawn(move || {
        for step in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(std::time::Duration::from_secs(10)))
                .unwrap();
            let mut request = Vec::new();
            let end = loop {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).unwrap();
                assert!(n > 0);
                request.extend_from_slice(&buf[..n]);
                if let Some(i) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break i + 4;
                }
            };
            let header = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
            let length = header
                .lines()
                .find_map(|line| line.strip_prefix("content-length: "))
                .unwrap_or("0")
                .parse::<usize>()
                .unwrap();
            while request.len() - end < length {
                let mut buf = [0; 4096];
                let n = socket.read(&mut buf).unwrap();
                assert!(n > 0);
                request.extend_from_slice(&buf[..n]);
            }
            assert!(header.contains("authorization: bearer session-test"));
            let body=if step == 0 {
                assert!(header.starts_with("get /api/audio/models "));
                serde_json::json!({"usages":[{"usage":"transcription","capability":"asr","name":"Mock ASR","model_id":"gpt-transcribe","protocol":"openai_transcription","quote_id":quote_id,"reservation_microusd":500,"settlement":"auto"}]})
            } else {
                assert!(header.starts_with("post /api/audio/transcriptions "));
                assert!(header.contains("content-type: application/octet-stream"));
                let body=&request[end..]; assert_eq!(&body[..8],b"CHATASR1");
                let n=u32::from_le_bytes(body[8..12].try_into().unwrap()) as usize;
                let metadata:serde_json::Value=serde_json::from_slice(&body[12..12+n]).unwrap();
                assert_eq!(metadata["usage"],"transcription"); assert_eq!(metadata["options"]["format"],"wav");
                assert_eq!(metadata["options"]["prompt"],"meeting"); assert_eq!(&body[12+n..],b"fake audio");
                serde_json::json!({"request_id":request_id,"text":"hello","duration_ms":null,"languages":["en"],"usage":{"seconds":1},"provider_request_id":null,"settlement":"auto","actual_microusd":120,"reserved_microusd":500})
            }.to_string();
            write!(socket,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",body.len(),body).unwrap();
        }
    });
    let client = DevelopmentClient::new(port).unwrap();
    let quote = client
        .asr_usages("session-test")
        .await
        .unwrap()
        .pop()
        .unwrap();
    let output = client
        .transcribe(
            "session-test",
            request_id,
            Zeroizing::new(b"fake audio".to_vec()),
            &AsrOptions {
                format: "wav".into(),
                prompt: Some("meeting".into()),
                ..Default::default()
            },
            &quote,
        )
        .await
        .unwrap();
    assert_eq!(output.text, "hello");
    assert_eq!(output.languages, ["en"]);
    assert_eq!(output.reserved_microusd, 500);
    assert_eq!(output.actual_microusd, Some(120));
    server.join().unwrap();
}
