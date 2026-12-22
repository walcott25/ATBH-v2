use axum::{
    body::Bytes,
    extract::{Query, State},
    http::{HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use chrono::{DateTime, Utc};
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::Sha512;
use sqlx::{postgres::PgPoolOptions, PgPool, Row};
use std::{net::SocketAddr, sync::Arc, time::Duration};
use tokio::sync::Mutex;
use tower_http::cors::{Any, CorsLayer};
use tracing::{error, info, warn};

type HmacSha512 = Hmac<Sha512>;

#[derive(Clone)]
struct AppState {
    db: Option<PgPool>,
    http: reqwest::Client,
    groq_api_key: Option<String>,
    paystack_secret_key: Option<String>,
    paystack_webhook_secret: Option<String>,
    booking_webhook_url: Option<String>,
    openweather_api_key: Option<String>,
    push_subs: Arc<Mutex<Vec<PushSub>>>,
    page_views: Arc<Mutex<Vec<PageVisit>>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PushSub { endpoint: String, keys: Value }

#[derive(Debug, Clone)]
struct PageVisit { path: String, timestamp_ms: i64, day: String }

#[derive(Debug, Serialize)]
struct ApiError { error: String, #[serde(skip_serializing_if = "Option::is_none")] detail: Option<String> }

fn err(status: StatusCode, msg: impl Into<String>) -> Response { (status, Json(ApiError { error: msg.into(), detail: None })).into_response() }
fn err_detail(status: StatusCode, msg: impl Into<String>, detail: impl Into<String>) -> Response { (status, Json(ApiError { error: msg.into(), detail: Some(detail.into()) })).into_response() }

#[tokio::main]
async fn main() {
    dotenvy::dotenv().ok();
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info,sqlx=warn".into()))
        .init();

    let database_url = std::env::var("DATABASE_URL").ok().or_else(|| std::env::var("POSTGRES_URL").ok());
    let db = match database_url {
        Some(url) => match PgPoolOptions::new().max_connections(10).acquire_timeout(Duration::from_secs(5)).connect(&url).await {
            Ok(pool) => { if let Err(e) = ensure_schema(&pool).await { error!("failed to ensure schema: {e}"); } else { info!("database connected and schema ensured"); } Some(pool) }
            Err(e) => { error!("database connection failed, continuing without DB: {e}"); None }
        },
        None => { warn!("DATABASE_URL/POSTGRES_URL not set; donation endpoints will run in degraded mode"); None }
    };

    let http = reqwest::Client::builder().timeout(Duration::from_secs(60)).build().expect("http client");
    let state = AppState {
        db,
        http,
        groq_api_key: std::env::var("GROQ_API_KEY").ok(),
        paystack_secret_key: std::env::var("PAYSTACK_SECRET_KEY").ok(),
        paystack_webhook_secret: std::env::var("PAYSTACK_WEBHOOK_SECRET").ok(),
        booking_webhook_url: std::env::var("BOOKING_WEBHOOK_URL").ok(),
        openweather_api_key: std::env::var("OPENWEATHER_API_KEY").ok(),
        push_subs: Arc::new(Mutex::new(Vec::new())),
        page_views: Arc::new(Mutex::new(Vec::new())),
    };

    let cors = CorsLayer::new().allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS]).allow_origin(Any).allow_headers(Any);
    let app = Router::new()
        .route("/api/health", get(health))
        .route("/api/nvidia/chat", post(groq_chat))
        .route("/api/paystack/verify", post(paystack_verify))
        .route("/api/paystack/webhook", post(paystack_webhook))
        .route("/api/donations/record", post(donations_record))
        .route("/api/donations/history", get(donations_history))
        .route("/api/donations/stats", get(donations_stats))
        .route("/api/admin/analytics", get(admin_analytics))
        .route("/api/analytics/pageview", post(analytics_pageview))
        .route("/api/bookings", post(bookings))
        .route("/api/weather", get(weather))
        .route("/api/push-subscribe", post(push_subscribe).delete(push_unsubscribe).get(push_test))
        .with_state(state)
        .layer(cors);

    let port: u16 = std::env::var("PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(3001);
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    info!("Rust backend listening on http://{addr}");
    let listener = tokio::net::TcpListener::bind(addr).await.expect("bind");
    axum::serve(listener, app).await.expect("server");
}

async fn ensure_schema(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query(r#"
        CREATE TABLE IF NOT EXISTS donations (
            id SERIAL PRIMARY KEY,
            reference TEXT UNIQUE NOT NULL,
            amount DOUBLE PRECISION NOT NULL,
            currency TEXT NOT NULL DEFAULT 'GHS',
            channel TEXT,
            donor_name TEXT NOT NULL,
            donor_email TEXT NOT NULL,
            purpose TEXT DEFAULT 'general',
            message TEXT DEFAULT '',
            status TEXT NOT NULL DEFAULT 'completed',
            paid_at TEXT,
            created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
        )
    "#).execute(pool).await?;
    Ok(())
}

async fn health(State(state): State<AppState>) -> impl IntoResponse {
    let donation_count: i64 = if let Some(db) = &state.db { sqlx::query_scalar("SELECT COUNT(*) FROM donations").fetch_one(db).await.unwrap_or(0) } else { 0 };
    Json(json!({"status":"ok","groqConfigured":state.groq_api_key.is_some(),"paystackConfigured":state.paystack_secret_key.is_some(),"webhookConfigured":state.paystack_webhook_secret.is_some(),"dbConnected":state.db.is_some(),"donationCount":donation_count,"backend":"rust"}))
}

async fn groq_chat(State(state): State<AppState>, Json(body): Json<Value>) -> Response {
    let Some(api_key) = &state.groq_api_key else { return err(StatusCode::INTERNAL_SERVER_ERROR, "API key not configured on server"); };
    let resp = match state.http.post("https://api.groq.com/openai/v1/chat/completions").bearer_auth(api_key).json(&body).send().await {
        Ok(r) => r,
        Err(e) => { error!("groq proxy error: {e}"); return err(StatusCode::BAD_GATEWAY, "Failed to proxy request to AI API"); }
    };
    let status = StatusCode::from_u16(resp.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
    let content_type = resp.headers().get(reqwest::header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let bytes = match resp.bytes().await { Ok(b) => b, Err(e) => return err_detail(StatusCode::BAD_GATEWAY, "Failed to read AI response", e.to_string()) };
    if content_type.contains("application/json") {
        match serde_json::from_slice::<Value>(&bytes) {
            Ok(v) => (status, Json(v)).into_response(),
            Err(_) => err_detail(status, "Unexpected response from AI API", String::from_utf8_lossy(&bytes).chars().take(500).collect::<String>()),
        }
    } else {
        err_detail(status, format!("Unexpected response ({})", status.as_u16()), String::from_utf8_lossy(&bytes).chars().take(500).collect::<String>())
    }
}

#[derive(Deserialize)] struct VerifyReq { reference: String }
async fn paystack_verify(State(state): State<AppState>, Json(body): Json<VerifyReq>) -> Response {
    if body.reference.trim().is_empty() { return (StatusCode::BAD_REQUEST, Json(json!({"verified": false, "error": "Missing transaction reference"}))).into_response(); }
    let Some(secret) = &state.paystack_secret_key else { return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"verified": false, "error": "Payment gateway not configured"}))).into_response(); };
    let url = format!("https://api.paystack.co/transaction/verify/{}", urlencoding(&body.reference));
    let resp = match state.http.get(&url).bearer_auth(secret).send().await { Ok(r) => r, Err(e) => { error!("paystack verify error: {e}"); return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"verified": false, "error": "Failed to verify transaction"}))).into_response(); } };
    let status = resp.status();
    let data: Value = match resp.json().await { Ok(v) => v, Err(_) => return (StatusCode::BAD_GATEWAY, Json(json!({"verified": false, "error": "Invalid response from Paystack"}))).into_response() };
    if !status.is_success() { return (StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY), Json(json!({"verified": false, "error": data.get("message").and_then(|m| m.as_str()).unwrap_or("Verification failed")}))).into_response(); }
    let ok = data.get("status").and_then(|v| v.as_bool()).unwrap_or(false) && data.pointer("/data/status").and_then(|v| v.as_str()) == Some("success");
    if ok {
        let d = &data["data"];
        let txn = json!({
            "reference": d.get("reference").and_then(|v| v.as_str()).unwrap_or(""),
            "amount": d.get("amount").and_then(|v| v.as_f64()).unwrap_or(0.0) / 100.0,
            "currency": d.get("currency").and_then(|v| v.as_str()).unwrap_or("GHS"),
            "paidAt": d.get("paid_at").cloned().unwrap_or(Value::Null),
            "channel": d.get("channel").cloned().unwrap_or(Value::Null),
            "customer": {"email": d.pointer("/customer/email").cloned().unwrap_or(Value::Null), "name": format!("{} {}", d.pointer("/customer/first_name").and_then(|v| v.as_str()).unwrap_or(""), d.pointer("/customer/last_name").and_then(|v| v.as_str()).unwrap_or("")).trim().to_string()}
        });
        return Json(json!({"verified": true, "transaction": txn})).into_response();
    }
    Json(json!({"verified": false, "error": "Transaction was not successful"})).into_response()
}

fn urlencoding(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() { match b { b'A'..=b'Z'|b'a'..=b'z'|b'0'..=b'9'|b'-'|b'_'|b'.' => out.push(b as char), _ => out.push_str(&format!("%{:02X}", b)) } }
    out
}

async fn paystack_webhook(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Response {
    let Some(secret) = &state.paystack_webhook_secret else { warn!("PAYSTACK_WEBHOOK_SECRET not configured"); return err(StatusCode::UNAUTHORIZED, "Webhook secret not configured"); };
    let Some(sig) = headers.get("x-paystack-signature").and_then(|v| v.to_str().ok()) else { return err(StatusCode::UNAUTHORIZED, "Missing signature"); };
    let mut mac = match HmacSha512::new_from_slice(secret.as_bytes()) { Ok(m) => m, Err(_) => return err(StatusCode::INTERNAL_SERVER_ERROR, "Invalid webhook secret") };
    mac.update(&body);
    let expected = hex::encode(mac.finalize().into_bytes());
    if !constant_time_eq(sig, &expected) { return err(StatusCode::UNAUTHORIZED, "Invalid signature"); }
    let event: Value = match serde_json::from_slice(&body) { Ok(v) => v, Err(_) => return err(StatusCode::BAD_REQUEST, "Invalid JSON body") };
    let event_type = event.get("event").and_then(|v| v.as_str()).unwrap_or("");
    if event_type != "charge.success" { return Json(json!({"status":"ignored"})).into_response(); }
    let Some(db) = &state.db else { return err(StatusCode::INTERNAL_SERVER_ERROR, "Database not configured"); };
    let data = &event["data"];
    let reference = data.get("reference").and_then(|v| v.as_str()).unwrap_or("").to_string();
    if reference.is_empty() { return err(StatusCode::BAD_REQUEST, "Missing reference"); }
    let amount = data.get("amount").and_then(|v| v.as_f64()).unwrap_or(0.0) / 100.0;
    let currency = data.get("currency").and_then(|v| v.as_str()).unwrap_or("GHS");
    let channel = data.get("channel").and_then(|v| v.as_str());
    let paid_at = data.get("paid_at").and_then(|v| v.as_str());
    let customer_email = data.pointer("/customer/email").and_then(|v| v.as_str()).unwrap_or("");
    let customer_name = { let f = data.pointer("/customer/first_name").and_then(|v| v.as_str()).unwrap_or(""); let l = data.pointer("/customer/last_name").and_then(|v| v.as_str()).unwrap_or(""); format!("{} {}", f, l).trim().to_string() };
    let custom_fields = data.pointer("/metadata/custom_fields").and_then(|v| v.as_array());
    let get_field = |name: &str| -> Option<String> { custom_fields.and_then(|arr| arr.iter().find(|f| f.get("variable_name").and_then(|v| v.as_str()) == Some(name)).and_then(|f| f.get("value").and_then(|v| v.as_str())).map(|s| s.to_string())) };
    let donor_name = get_field("donor_name").filter(|s| !s.is_empty()).unwrap_or_else(|| if customer_name.is_empty() { "N/A".into() } else { customer_name.clone() });
    let donor_email = get_field("donor_email").filter(|s| !s.is_empty()).unwrap_or_else(|| customer_email.to_string());
    let purpose = get_field("donation_reason").unwrap_or_else(|| "general".into());
    let message = get_field("donation_message").unwrap_or_default();

    let exists: Option<i32> = sqlx::query_scalar("SELECT id FROM donations WHERE reference = $1").bind(&reference).fetch_optional(db).await.unwrap_or(None);
    if exists.is_some() { return Json(json!({"status":"duplicate"})).into_response(); }
    let res = sqlx::query("INSERT INTO donations (reference, amount, currency, channel, donor_name, donor_email, purpose, message, paid_at, status) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,'completed')")
        .bind(&reference).bind(amount).bind(currency).bind(channel).bind(&donor_name).bind(&donor_email).bind(&purpose).bind(&message).bind(paid_at)
        .execute(db).await;
    match res {
        Ok(_) => { info!("donation recorded via webhook: {} amount {}", reference, amount); Json(json!({"status":"success"})).into_response() }
        Err(e) => { error!("webhook db insert error: {e}"); err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to record donation") }
    }
}

fn constant_time_eq(a: &str, b: &str) -> bool { if a.len() != b.len() { return false; } let mut diff: u8 = 0; for (x,y) in a.bytes().zip(b.bytes()) { diff |= x ^ y; } diff == 0 }

#[derive(Deserialize)] #[serde(rename_all = "camelCase")]
struct RecordDonationReq { reference: String, amount: f64, currency: Option<String>, channel: Option<String>, donor_name: String, donor_email: String, purpose: Option<String>, message: Option<String>, paid_at: Option<String> }
async fn donations_record(State(state): State<AppState>, Json(body): Json<RecordDonationReq>) -> Response {
    if body.reference.trim().is_empty() || body.donor_name.trim().is_empty() || body.donor_email.trim().is_empty() { return err(StatusCode::BAD_REQUEST, "Missing required fields"); }
    let Some(db) = &state.db else { return err(StatusCode::INTERNAL_SERVER_ERROR, "Database not configured"); };
    let exists: Option<i32> = sqlx::query_scalar("SELECT id FROM donations WHERE reference = $1").bind(&body.reference).fetch_optional(db).await.unwrap_or(None);
    if exists.is_some() { return Json(json!({"saved": true, "message": "Donation already recorded"})).into_response(); }
    let r = sqlx::query("INSERT INTO donations (reference, amount, currency, channel, donor_name, donor_email, purpose, message, paid_at, status) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,'completed')")
        .bind(&body.reference).bind(body.amount).bind(body.currency.unwrap_or_else(||"GHS".into())).bind(body.channel.unwrap_or_else(||"card".into()))
        .bind(&body.donor_name).bind(&body.donor_email).bind(body.purpose.unwrap_or_else(||"general".into())).bind(body.message.unwrap_or_default()).bind(body.paid_at)
        .execute(db).await;
    match r { Ok(_) => Json(json!({"saved": true})).into_response(), Err(e) => { error!("record donation error: {e}"); err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to record donation") } }
}

#[derive(Deserialize)] struct HistoryQuery { email: Option<String> }
async fn donations_history(State(state): State<AppState>, Query(q): Query<HistoryQuery>) -> Response {
    let Some(email) = q.email.filter(|e| !e.trim().is_empty()) else { return err(StatusCode::BAD_REQUEST, "Email parameter is required"); };
    let Some(db) = &state.db else { return err(StatusCode::INTERNAL_SERVER_ERROR, "Database not configured"); };
    let rows = sqlx::query("SELECT reference, amount, currency, channel, donor_name, donor_email, purpose, message, status, paid_at, created_at FROM donations WHERE donor_email = $1 ORDER BY created_at DESC")
        .bind(&email).fetch_all(db).await;
    match rows {
        Ok(rows) => {
            let donations: Vec<Value> = rows.into_iter().map(|r| {
                let created_at: DateTime<Utc> = r.try_get("created_at").unwrap_or_else(|_| Utc::now());
                json!({"reference":r.try_get::<String,_>("reference").unwrap_or_default(),"amount":r.try_get::<f64,_>("amount").unwrap_or(0.0),"currency":r.try_get::<String,_>("currency").unwrap_or_else(|_|"GHS".into()),"channel":r.try_get::<Option<String>,_>("channel").ok().flatten(),"donor_name":r.try_get::<String,_>("donor_name").unwrap_or_default(),"donor_email":r.try_get::<String,_>("donor_email").unwrap_or_default(),"purpose":r.try_get::<Option<String>,_>("purpose").ok().flatten(),"message":r.try_get::<Option<String>,_>("message").ok().flatten(),"status":r.try_get::<String,_>("status").unwrap_or_else(|_|"completed".into()),"paid_at":r.try_get::<Option<String>,_>("paid_at").ok().flatten(),"created_at":created_at.to_rfc3339()})
            }).collect();
            Json(json!({"donations": donations})).into_response()
        }
        Err(e) => { error!("donations history error: {e}"); err(StatusCode::INTERNAL_SERVER_ERROR, "Failed to fetch donation history") }
    }
}

async fn donations_stats(State(state): State<AppState>) -> Response {
    let Some(db) = &state.db else { return Json(json!({"totalRaised":0,"donorCount":0,"projectsFunded":0,"monthlyRaised":0,"monthlyGoal":50000,"recentDonors":[]})).into_response(); };
    let total: f64 = sqlx::query_scalar("SELECT COALESCE(SUM(amount),0) FROM donations WHERE status='completed'").fetch_one(db).await.unwrap_or(0.0);
    let donor_count: i64 = sqlx::query_scalar("SELECT COUNT(DISTINCT donor_email) FROM donations WHERE status='completed'").fetch_one(db).await.unwrap_or(0);
    let projects_count: i64 = sqlx::query_scalar("SELECT COUNT(DISTINCT purpose) FROM donations WHERE status='completed' AND purpose IS NOT NULL AND purpose <> '' AND purpose <> 'general'").fetch_one(db).await.unwrap_or(0);
    let monthly: f64 = sqlx::query_scalar("SELECT COALESCE(SUM(amount),0) FROM donations WHERE status='completed' AND date_trunc('month', created_at)=date_trunc('month', NOW())").fetch_one(db).await.unwrap_or(0.0);
    let rows = sqlx::query("SELECT donor_name, amount, purpose, created_at FROM donations WHERE status='completed' ORDER BY created_at DESC LIMIT 10").fetch_all(db).await.unwrap_or_default();
    let recent: Vec<Value> = rows.into_iter().map(|r| {
        let created_at: DateTime<Utc> = r.try_get("created_at").unwrap_or_else(|_| Utc::now());
        let diff = Utc::now() - created_at;
        let time = if diff.num_minutes() < 1 { "Just now".into() } else if diff.num_minutes() < 60 { format!("{}m ago", diff.num_minutes()) } else if diff.num_hours() < 24 { format!("{}h ago", diff.num_hours()) } else if diff.num_days() < 7 { format!("{}d ago", diff.num_days()) } else { created_at.format("%Y-%m-%d").to_string() };
        json!({"name": r.try_get::<String,_>("donor_name").unwrap_or_default(),"amount": (r.try_get::<f64,_>("amount").unwrap_or(0.0)).round() as i64, "purpose": r.try_get::<Option<String>,_>("purpose").ok().flatten().unwrap_or_else(|| "General".into()), "time": time})
    }).collect();
    Json(json!({"totalRaised": total, "donorCount": donor_count, "projectsFunded": projects_count.max(1), "monthlyRaised": monthly, "monthlyGoal": 50000, "recentDonors": recent})).into_response()
}

async fn admin_analytics(State(state): State<AppState>) -> Response {
    let Some(db) = &state.db else {
        let traffic = traffic_snapshot(&state).await;
        return Json(json!({"donations":{"totalRaised":0,"donorCount":0,"donationCount":0,"monthlyRaised":0,"monthlyDonations":0,"monthlyDonors":0,"monthlyGoal":50000,"prevMonthRaised":0,"byDay":[],"byPurpose":[],"recentDonations":[]},"traffic":traffic,"health":{"groqConfigured":state.groq_api_key.is_some(),"paystackConfigured":state.paystack_secret_key.is_some(),"webhookConfigured":state.paystack_webhook_secret.is_some()}})).into_response();
    };
    let total: f64 = sqlx::query_scalar("SELECT COALESCE(SUM(amount),0) FROM donations WHERE status='completed'").fetch_one(db).await.unwrap_or(0.0);
    let donation_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM donations WHERE status='completed'").fetch_one(db).await.unwrap_or(0);
    let donor_count: i64 = sqlx::query_scalar("SELECT COUNT(DISTINCT donor_email) FROM donations WHERE status='completed'").fetch_one(db).await.unwrap_or(0);
    let monthly: f64 = sqlx::query_scalar("SELECT COALESCE(SUM(amount),0) FROM donations WHERE status='completed' AND date_trunc('month', created_at)=date_trunc('month', NOW())").fetch_one(db).await.unwrap_or(0.0);
    let monthly_count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM donations WHERE status='completed' AND date_trunc('month', created_at)=date_trunc('month', NOW())").fetch_one(db).await.unwrap_or(0);
    let monthly_donors: i64 = sqlx::query_scalar("SELECT COUNT(DISTINCT donor_email) FROM donations WHERE status='completed' AND date_trunc('month', created_at)=date_trunc('month', NOW())").fetch_one(db).await.unwrap_or(0);
    let prev_month: f64 = sqlx::query_scalar("SELECT COALESCE(SUM(amount),0) FROM donations WHERE status='completed' AND date_trunc('month', created_at)=date_trunc('month', NOW() - interval '1 month')").fetch_one(db).await.unwrap_or(0.0);
    let by_day_rows = sqlx::query("SELECT to_char(date_trunc('day', created_at), 'YYYY-MM-DD') as day, COALESCE(SUM(amount),0) as total, COUNT(*) as count FROM donations WHERE status='completed' AND created_at >= NOW() - interval '30 days' GROUP BY 1 ORDER BY 1 ASC").fetch_all(db).await.unwrap_or_default();
    let by_day: Vec<Value> = by_day_rows.into_iter().map(|r| json!({"day": r.try_get::<String,_>("day").unwrap_or_default(), "total": r.try_get::<f64,_>("total").unwrap_or(0.0), "count": r.try_get::<i64,_>("count").unwrap_or(0)})).collect();
    let by_purpose_rows = sqlx::query("SELECT COALESCE(NULLIF(purpose,''),'General') as purpose, COALESCE(SUM(amount),0) as total, COUNT(*) as count FROM donations WHERE status='completed' GROUP BY 1 ORDER BY total DESC LIMIT 8").fetch_all(db).await.unwrap_or_default();
    let by_purpose: Vec<Value> = by_purpose_rows.into_iter().map(|r| json!({"purpose": r.try_get::<String,_>("purpose").unwrap_or_else(|_| "General".into()), "total": r.try_get::<f64,_>("total").unwrap_or(0.0), "count": r.try_get::<i64,_>("count").unwrap_or(0)})).collect();
    let recent_rows = sqlx::query("SELECT donor_name, donor_email, amount, purpose, created_at FROM donations WHERE status='completed' ORDER BY created_at DESC LIMIT 10").fetch_all(db).await.unwrap_or_default();
    let recent: Vec<Value> = recent_rows.into_iter().map(|r| { let created_at: DateTime<Utc> = r.try_get("created_at").unwrap_or_else(|_| Utc::now()); json!({"donor_name": r.try_get::<String,_>("donor_name").unwrap_or_default(), "donor_email": r.try_get::<String,_>("donor_email").unwrap_or_default(), "amount": r.try_get::<f64,_>("amount").unwrap_or(0.0), "purpose": r.try_get::<Option<String>,_>("purpose").ok().flatten().unwrap_or_else(|| "General".into()), "created_at": created_at.to_rfc3339()}) }).collect();
    let traffic = traffic_snapshot(&state).await;
    Json(json!({
        "donations":{"totalRaised":total,"donorCount":donor_count,"donationCount":donation_count,"monthlyRaised":monthly,"monthlyDonations":monthly_count,"monthlyDonors":monthly_donors,"monthlyGoal":50000,"prevMonthRaised":prev_month,"byDay":by_day,"byPurpose":by_purpose,"recentDonations":recent},
        "traffic": traffic,
        "health":{"groqConfigured":state.groq_api_key.is_some(),"paystackConfigured":state.paystack_secret_key.is_some(),"webhookConfigured":state.paystack_webhook_secret.is_some()}
    })).into_response()
}

#[derive(Deserialize)] struct PageViewReq { path: Option<String> }
async fn analytics_pageview(State(state): State<AppState>, Json(body): Json<PageViewReq>) -> Response {
    let Some(path) = body.path.filter(|p| !p.trim().is_empty()) else { return err(StatusCode::BAD_REQUEST, "Path required"); };
    let now = Utc::now();
    let mut views = state.page_views.lock().await;
    views.push(PageVisit { path, timestamp_ms: now.timestamp_millis(), day: now.format("%Y-%m-%d").to_string() });
    // keep last 30 days
    let cutoff = now.timestamp_millis() - 30 * 24 * 60 * 60 * 1000;
    views.retain(|v| v.timestamp_ms >= cutoff);
    Json(json!({"logged": true})).into_response()
}

async fn traffic_snapshot(state: &AppState) -> Value {
    let views = state.page_views.lock().await;
    let now = Utc::now();
    let today = now.format("%Y-%m-%d").to_string();
    let week_cutoff = now.timestamp_millis() - 7 * 24 * 60 * 60 * 1000;
    let visits_today = views.iter().filter(|v| v.day == today).count();
    let visits_this_week = views.iter().filter(|v| v.timestamp_ms > week_cutoff).count();
    // top pages
    let mut counts: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
    for v in views.iter() { *counts.entry(v.path.clone()).or_insert(0) += 1; }
    let mut top_pages: Vec<(String, i64)> = counts.into_iter().collect();
    top_pages.sort_by(|a,b| b.1.cmp(&a.1));
    let top_pages: Vec<Value> = top_pages.into_iter().take(10).map(|(path,count)| json!({"path":path,"count":count})).collect();
    // visits by day last 30
    let mut by_day: Vec<Value> = Vec::new();
    for i in (0..30).rev() {
        let day = (now - chrono::Duration::days(i)).format("%Y-%m-%d").to_string();
        let count = views.iter().filter(|v| v.day == day).count();
        by_day.push(json!({"day": day, "count": count}));
    }
    json!({"visitsToday": visits_today, "visitsThisWeek": visits_this_week, "totalVisits": views.len(), "topPages": top_pages, "visitsByDay": by_day})
}

#[derive(Deserialize)] #[serde(rename_all = "camelCase")]
struct BookingReq { item_name: String, item_type: Option<String>, name: String, email: String, phone: Option<String>, date: String, guests: Option<i64>, notes: Option<String> }
async fn bookings(State(state): State<AppState>, Json(body): Json<BookingReq>) -> Response {
    if body.item_name.trim().is_empty() || body.name.trim().is_empty() || body.email.trim().is_empty() || body.date.trim().is_empty() {
        return err(StatusCode::BAD_REQUEST, "Missing required fields");
    }
    let payload = json!({"itemName":body.item_name,"itemType":body.item_type.unwrap_or_default(),"name":body.name,"email":body.email,"phone":body.phone.unwrap_or_default(),"date":body.date,"guests":body.guests.unwrap_or(1),"notes":body.notes.unwrap_or_default(),"createdAt":Utc::now().to_rfc3339()});
    if let Some(url) = &state.booking_webhook_url {
        let _ = state.http.post(url).json(&payload).send().await;
    }
    info!("booking received: {}", payload);
    Json(json!({"success": true})).into_response()
}

async fn weather(State(state): State<AppState>) -> Response {
    let Some(key) = &state.openweather_api_key else { return Json(json!({"temp":28,"condition":"partly-cloudy","icon":"02d","humidity":70})).into_response(); };
    let url = format!("https://api.openweathermap.org/data/2.5/weather?lat=6.2667&lon=0.0667&units=metric&appid={}", key);
    let resp = match state.http.get(&url).send().await { Ok(r) => r, Err(_) => return Json(json!({"temp":28,"condition":"partly-cloudy","icon":"02d","humidity":70})).into_response() };
    if !resp.status().is_success() { return Json(json!({"temp":28,"condition":"partly-cloudy","icon":"02d","humidity":70})).into_response(); }
    let data: Value = match resp.json().await { Ok(v) => v, Err(_) => return Json(json!({"temp":28,"condition":"partly-cloudy","icon":"02d","humidity":70})).into_response() };
    let main = data.pointer("/weather/0/main").and_then(|v| v.as_str()).unwrap_or("clear").to_lowercase();
    let condition = match main.as_str() { "thunderstorm"=>"thunderstorm","drizzle"=>"drizzle","rain"=>"rain","snow"=>"snow","mist"=>"mist","fog"=>"fog","haze"=>"mist","clear"=>"clear","clouds"=>"cloud", _=>"partly-cloudy" };
    Json(json!({"temp": data.pointer("/main/temp").and_then(|v| v.as_f64()).unwrap_or(28.0).round() as i64, "condition": condition, "icon": data.pointer("/weather/0/icon").and_then(|v| v.as_str()).unwrap_or("02d"), "humidity": data.pointer("/main/humidity").and_then(|v| v.as_i64()).unwrap_or(70)})).into_response()
}

#[derive(Deserialize)] struct PushReq { endpoint: String, #[serde(default)] keys: Option<Value> }
async fn push_subscribe(State(state): State<AppState>, Json(body): Json<PushReq>) -> Response {
    if body.endpoint.trim().is_empty() || body.keys.is_none() { return err(StatusCode::BAD_REQUEST, "Missing subscription"); }
    let mut subs = state.push_subs.lock().await;
    subs.retain(|s| s.endpoint != body.endpoint);
    subs.push(PushSub { endpoint: body.endpoint, keys: body.keys.unwrap_or(Value::Null) });
    Json(json!({"success": true})).into_response()
}
async fn push_unsubscribe(State(state): State<AppState>, Json(body): Json<PushReq>) -> Response {
    let mut subs = state.push_subs.lock().await;
    subs.retain(|s| s.endpoint != body.endpoint);
    Json(json!({"success": true})).into_response()
}
async fn push_test(State(state): State<AppState>) -> Response {
    let subs = state.push_subs.lock().await;
    // Web push sending requires VAPID signing; this Rust port keeps subscription storage compatible
    // but does not attempt to send encrypted push payloads without the web-push crypto stack.
    if subs.is_empty() { return (StatusCode::NOT_FOUND, Json(json!({"error":"No subscribers"}))).into_response(); }
    Json(json!({"sent": 0, "subscribers": subs.len(), "note": "Subscriptions stored. Configure web-push sending (VAPID+encryption) to deliver."})).into_response()
}
