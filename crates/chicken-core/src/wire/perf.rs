//! Offline loopback timings. No authentication, DNS, TLS or inference.
use super::*;
use tokio::net::TcpListener;
use tokio_tungstenite::accept_async;

#[tokio::test]
#[ignore]
async fn perf_websocket() {
    let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("ws://{}", server.local_addr().unwrap());
    let mut connects = vec![];
    let mut pings = vec![];
    let mut deltas = vec![];
    let client = CodexModel::new(reqwest::Client::new());
    let cfg = RequestConfig {
        model: "offline".into(),
        effort: ReasoningEffort::High,
        summary_mode: ReasoningSummaryMode::Off,
        fast_tier: false,
        session_id: "bench".into(),
        tools: vec![],
        tool_choice: None,
    };
    *client.session_id.lock().await = Some(cfg.session_id.clone());
    // Invalid headers also prevent any outbound request on an unexpected fallback.
    let creds = AuthCredentials {
        access_token: "\n".into(),
        account_id: "\n".into(),
        plan_type: None,
    };
    let mut history = vec![
        HistoryItem::Developer {
            text: "x".repeat(1024)
        };
        1024
    ];
    history.push(HistoryItem::Developer {
        text: "tail".into(),
    });
    for _ in 0..300 {
        let accept = async {
            accept_async(server.accept().await.unwrap().0)
                .await
                .unwrap()
        };
        let t = Instant::now();
        let (socket, mut peer) = tokio::join!(connect_async(&url), accept);
        let (mut stream, _) = socket.unwrap();
        connects.push(t.elapsed().as_nanos());
        let reply = tokio::spawn(async move {
            while let Some(Ok(msg)) = peer.next().await {
                if let WsMessage::Text(body) = msg {
                    let body: Value = serde_json::from_str(&body).unwrap();
                    assert_eq!(body["previous_response_id"], "prev");
                    assert_eq!(body["input"].as_array().unwrap().len(), 1);
                    assert_eq!(body["input"][0]["content"][0]["text"], "tail");
                    peer.send(WsMessage::text(
                        r#"{"type":"response.completed","response":{"id":"next"}}"#,
                    ))
                    .await
                    .unwrap();
                    return;
                }
            }
            panic!("no request");
        });
        let t = Instant::now();
        assert!(answers_ping(&mut stream).await);
        pings.push(t.elapsed().as_nanos());
        let now = Instant::now();
        *client.ws.lock().await = Some(WsState {
            stream,
            connected_at: now,
            last_used: now,
            last_response_id: Some("prev".into()),
            last_input_len: history.len() - 1,
            last_static_fingerprint: CodexModel::static_fingerprint(&cfg),
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        let (_cancel, rx) = watch::channel(false);
        let t = Instant::now();
        let turn = client
            .stream_turn_with_creds(&creds, &cfg, &history, tx, rx)
            .await
            .unwrap();
        deltas.push(t.elapsed().as_nanos());
        assert_eq!(turn.response_id.as_deref(), Some("next"));
        reply.await.unwrap();
    }
    println!("PERF ws_connect {connects:?}");
    println!("PERF ws_ping {pings:?}");
    println!("PERF ws_delta_1MiB {deltas:?}");
}
