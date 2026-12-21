use axum::{
    extract::RawQuery,
    http::StatusCode,
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};
use tokenswitch_validator::router_client::RouterClient;

#[tokio::test]
async fn saved_route_and_market_are_separate_evidence() {
    let calls = Arc::new(AtomicUsize::new(0));
    let counter = calls.clone();
    let mock=Router::new()
 .route("/v1/me/model-routing",get(||async{Json(json!({"testCapabilities":{"savedRoute":true,"revisionCheck":true},"eligibleShares":[{"shareId":"B","access":"shared","appCapabilities":[]}]}))}))
 .route("/v1/me/model-routing/resolve",post(|Json(body):Json<Value>|async move {
 assert_eq!(body,json!({"appType":"codex","model":"test","agentKey":"codex"}));
 Json(json!({"revision":7,"matched":true,"routeId":"r","matchedLayer":"agent","ruleModel":"*","candidates":[{"targetShareId":"A","status":"offline"},{"targetShareId":"B","status":"eligible"}]}))
 }))
 .route("/v1/me/model-routing/test",post(move|Json(body):Json<Value>|async move{
 assert_eq!(body,json!({"appType":"codex","requestedModel":"test","mode":"saved_route","expectedRevision":7,"agentKey":"codex"}));
 let i=counter.fetch_add(1,Ordering::SeqCst);
 let status=match i {3=>StatusCode::CONFLICT,4=>StatusCode::TOO_MANY_REQUESTS,_=>StatusCode::OK};
 (status,Json(json!({"mode":"saved_route","appType":"codex","requestedModel":"test","routeId":"r","success":true,"revision":if i==1{8}else{7},"targetShareId":if i==2{"A"}else{"B"},"curl":"PRIVATE","attempts":[{}]})))
 }))
 .route("/v1/share-market/subscriptions/abc/value-usage",get(||async{Json(json!({"subscriptionId":"abc","valueUsedMicros":456,"partial":true,"pricedCoveragePercent":70}))}))
 .route("/v1/share-market/me/subscriptions",get(|RawQuery(q):RawQuery|async move{
 if q.unwrap_or_default().contains("cursor=more"){Json(json!({"subscriptions":[{"id":"abc","shareId":"B","status":"active","expiresAt":"2000-01-01T01:00:00Z","tokenLimit":123,"email":"PRIVATE"}]}))}
 else{Json(json!({"nextCursor":"more","subscriptions":[]}))}
 }));
    let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = RouterClient::new(&format!("http://{}", socket.local_addr().unwrap())).unwrap();
    let task = tokio::spawn(async move { axum::serve(socket, mock).await.unwrap() });
    let check = |share, live| client.diagnostics("PRIVATE", share, "codex", "test", "codex", live);
    assert!(check("B", false).await.unwrap().contains("仅解析"));
    assert!(check("A", true).await.is_err());
    let market = client.market_report("PRIVATE", "B").await.unwrap();
    assert!(
        market.contains("已过期")
            && market.contains("123")
            && market.contains("456")
            && market.contains("部分数据")
            && !market.contains("PRIVATE")
    );
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    for expected in ["命中所选卡", "未确认", "未确认", "409", "429"] {
        let result = check("B", true).await.unwrap_or_else(|e| e.to_string());
        assert!(
            result.contains(expected) && !result.contains("PRIVATE"),
            "{result}"
        );
    }
    assert_eq!(calls.load(Ordering::SeqCst), 5);
    task.abort();
}
