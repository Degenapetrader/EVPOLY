use alloy_primitives::Address;
use alloy_signer::Signer;
use alloy_signer_local::LocalSigner;
use chrono::Utc;
use polymarket_client_sdk_v2::clob::types::request::OrdersRequest;
use polymarket_client_sdk_v2::clob::types::response::OpenOrderResponse;
use polymarket_client_sdk_v2::clob::types::{OrderStatusType, SignatureType};
use polymarket_client_sdk_v2::clob::{Client, Config};
use polymarket_client_sdk_v2::POLYGON;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::str::FromStr;
use std::time::Duration;

// Data API v1 (/value, /positions, /activity) was retired on 2 Nov 2026 and now
// answers HTTP 410. These reads use the v2 routes: every response is wrapped in
// `data`, list routes page with `pagination.next_cursor`, and fields are snake_case.
const DATA_API_BASE: &str = "https://data-api.polymarket.com";
const DATA_API_USER_AGENT: &str = "api-client/1.0";
const DATA_API_MAX_PAGES: usize = 5;
const REQUEST_TIMEOUT_SECS: u64 = 10;
const TERMINAL_CURSOR: &str = "LTE=";

/// `GET /v2/value` payload: `{ "data": { "proxy_wallet": "0x..", "value": 12.3 } }`.
#[derive(Clone, Debug, Deserialize)]
pub struct PortfolioValueRow {
    #[serde(default)]
    pub proxy_wallet: Option<String>,
    #[serde(default)]
    pub value: f64,
}

/// One `GET /v2/positions` row. Field names keep their v1-era Rust names; the
/// serde names are the v2 snake_case keys (`token_id`, `current_size`, ...).
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct PositionRow {
    #[serde(default)]
    pub proxy_wallet: Option<String>,
    #[serde(default)]
    pub condition_id: Option<String>,
    #[serde(default, rename = "token_id")]
    pub asset: Option<String>,
    #[serde(default, rename = "current_size")]
    pub size: Option<f64>,
    #[serde(default)]
    pub avg_price: Option<f64>,
    #[serde(default, rename = "entry_cost_usdc")]
    pub initial_value: Option<f64>,
    #[serde(default)]
    pub current_value: Option<f64>,
    #[serde(default, rename = "unrealized_pnl")]
    pub cash_pnl: Option<f64>,
    #[serde(default)]
    pub percent_pnl: Option<f64>,
    #[serde(default, rename = "total_size")]
    pub total_bought: Option<f64>,
    #[serde(default)]
    pub realized_pnl: Option<f64>,
    #[serde(default)]
    pub percent_realized_pnl: Option<f64>,
    #[serde(default)]
    pub current_price: Option<f64>,
    #[serde(default)]
    pub redeemable: Option<bool>,
    #[serde(default)]
    pub mergeable: Option<bool>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub event_id: Option<String>,
    #[serde(default)]
    pub event_slug: Option<String>,
    #[serde(default)]
    pub outcome: Option<String>,
    #[serde(default)]
    pub outcome_index: Option<u64>,
    #[serde(default)]
    pub opposite_outcome: Option<String>,
    #[serde(default, rename = "opposite_token_id")]
    pub opposite_asset: Option<String>,
    #[serde(default)]
    pub end_date: Option<String>,
    #[serde(default)]
    pub negative_risk: Option<bool>,
}

/// One `GET /v2/activity` row (snake_case v2 keys; `token_id` maps to `asset`).
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ActivityRow {
    #[serde(default)]
    pub proxy_wallet: Option<String>,
    #[serde(default)]
    pub timestamp: Option<i64>,
    #[serde(default)]
    pub condition_id: Option<String>,
    #[serde(default, rename = "type")]
    pub activity_type: Option<String>,
    #[serde(default)]
    pub size: Option<f64>,
    #[serde(default)]
    pub usdc_size: Option<f64>,
    #[serde(default)]
    pub transaction_hash: Option<String>,
    #[serde(default)]
    pub price: Option<f64>,
    #[serde(default, rename = "token_id")]
    pub asset: Option<String>,
    #[serde(default)]
    pub side: Option<String>,
    #[serde(default)]
    pub outcome_index: Option<i64>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub slug: Option<String>,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub event_slug: Option<String>,
    #[serde(default)]
    pub outcome: Option<String>,
}

#[derive(Deserialize)]
struct DataApiPage<T> {
    #[serde(default = "Option::default")]
    data: Option<Vec<T>>,
    #[serde(default)]
    pagination: Option<DataApiPagination>,
}

#[derive(Deserialize)]
struct DataApiPagination {
    #[serde(default)]
    next_cursor: Option<String>,
}

#[derive(Deserialize)]
struct DataApiValueEnvelope {
    #[serde(default)]
    data: Option<PortfolioValueRow>,
}

#[derive(Clone)]
pub struct AuthenticatedClobQuery {
    pub private_key: String,
    pub maker_address: String,
    pub signature_type: u8,
}

fn body_preview(raw: &str) -> String {
    let condensed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = condensed.chars();
    let preview: String = chars.by_ref().take(160).collect();
    if chars.next().is_some() {
        format!("{preview}...")
    } else {
        preview
    }
}

async fn get_json(path: &str, query: &[(&str, String)]) -> Result<Value, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS))
        .user_agent(DATA_API_USER_AGENT)
        .build()
        .map_err(|e| format!("portfolio client: {e}"))?;
    let url = format!("{DATA_API_BASE}{path}");
    let response = client
        .get(url)
        .query(query)
        .send()
        .await
        .map_err(|e| format!("portfolio request: {e}"))?;
    let status = response.status();
    let body = response
        .text()
        .await
        .map_err(|e| format!("portfolio response read: {e}"))?;
    if !status.is_success() {
        return Err(format!(
            "portfolio http status {}: {}",
            status.as_u16(),
            body_preview(&body)
        ));
    }
    serde_json::from_str(&body)
        .map_err(|e| format!("portfolio parse: {e}; body={}", body_preview(&body)))
}

/// Decodes one Data API v2 list page into its rows and the cursor of the next
/// page (`None` when this was the last page). A missing or null `data` is an
/// empty page, as documented for v2.
fn decode_data_api_page<T: DeserializeOwned>(
    payload: Value,
    label: &str,
) -> Result<(Vec<T>, Option<String>), String> {
    let page: DataApiPage<T> =
        serde_json::from_value(payload).map_err(|e| format!("portfolio {label} decode: {e}"))?;
    let next_cursor = page
        .pagination
        .and_then(|pagination| pagination.next_cursor)
        .map(|cursor| cursor.trim().to_string())
        .filter(|cursor| !cursor.is_empty());
    Ok((page.data.unwrap_or_default(), next_cursor))
}

/// Decodes `GET /v2/value`. `data: null` (documented miss) yields `None`.
fn decode_portfolio_value(payload: Value) -> Result<Option<PortfolioValueRow>, String> {
    let envelope: DataApiValueEnvelope =
        serde_json::from_value(payload).map_err(|e| format!("portfolio value decode: {e}"))?;
    Ok(envelope.data)
}

fn portfolio_value_matches_wallet(row: &PortfolioValueRow, wallet_address: &str) -> bool {
    row.proxy_wallet
        .as_deref()
        .map(str::trim)
        .filter(|wallet| !wallet.is_empty())
        .map(|wallet| wallet.eq_ignore_ascii_case(wallet_address.trim()))
        .unwrap_or(true)
}

async fn fetch_user_pages<T: DeserializeOwned>(
    path: &str,
    wallet_address: &str,
    limit: usize,
    label: &str,
) -> Result<Vec<T>, String> {
    let mut rows: Vec<T> = Vec::new();
    let mut cursor: Option<String> = None;
    for _ in 0..DATA_API_MAX_PAGES {
        let mut query = vec![("user", wallet_address.to_string())];
        match cursor.take() {
            Some(next) => query.push(("cursor", next)),
            None => query.push(("limit", limit.to_string())),
        }
        let payload = get_json(path, &query).await?;
        let (page_rows, next_cursor) = decode_data_api_page::<T>(payload, label)?;
        rows.extend(page_rows);
        if rows.len() >= limit {
            break;
        }
        match next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    rows.truncate(limit);
    Ok(rows)
}

fn parse_signature_type(raw: u8) -> Result<SignatureType, String> {
    match raw {
        0 => Ok(SignatureType::Eoa),
        1 => Ok(SignatureType::Proxy),
        2 => Ok(SignatureType::GnosisSafe),
        3 => Ok(SignatureType::Poly1271),
        _ => Err(format!("unsupported POLY_SIGNATURE_TYPE={raw}")),
    }
}

pub async fn fetch_portfolio_value(
    wallet_address: &str,
) -> Result<Option<PortfolioValueRow>, String> {
    let payload = get_json("/v2/value", &[("user", wallet_address.to_string())]).await?;
    decode_portfolio_value(payload)
}

/// Open positions (`status` defaults to `OPEN`, which includes settled but not
/// yet redeemed winners, flagged `redeemable`).
pub async fn fetch_positions(
    wallet_address: &str,
    limit: usize,
) -> Result<Vec<PositionRow>, String> {
    fetch_user_pages(
        "/v2/positions",
        wallet_address,
        limit.clamp(1, 500),
        "positions",
    )
    .await
}

pub async fn fetch_activity(
    wallet_address: &str,
    limit: usize,
) -> Result<Vec<ActivityRow>, String> {
    fetch_user_pages(
        "/v2/activity",
        wallet_address,
        limit.clamp(1, 1000),
        "activity",
    )
    .await
}

pub async fn fetch_open_orders(
    query: &AuthenticatedClobQuery,
    limit: usize,
) -> Result<Vec<OpenOrderResponse>, String> {
    let signature_type = parse_signature_type(query.signature_type)?;
    let signer = LocalSigner::from_str(&query.private_key)
        .map_err(|e| format!("portfolio open orders signer: {e}"))?
        .with_chain_id(Some(POLYGON));
    let maker_address = Address::from_str(&query.maker_address)
        .map_err(|e| format!("portfolio maker address: {e}"))?;

    let config = Config::builder().use_server_time(true).build();
    let auth_builder = Client::new("https://clob.polymarket.com", config)
        .map_err(|e| format!("portfolio clob client: {e}"))?
        .authentication_builder(&signer);
    let client = match signature_type {
        SignatureType::Eoa => tokio::time::timeout(
            Duration::from_secs(REQUEST_TIMEOUT_SECS),
            auth_builder.signature_type(signature_type).authenticate(),
        )
        .await
        .map_err(|_| "portfolio clob auth timed out".to_string())?
        .map_err(|e| format!("portfolio clob auth: {e}"))?,
        SignatureType::Proxy | SignatureType::GnosisSafe | SignatureType::Poly1271 => {
            tokio::time::timeout(
                Duration::from_secs(REQUEST_TIMEOUT_SECS),
                auth_builder
                    .funder(maker_address)
                    .signature_type(signature_type)
                    .authenticate(),
            )
            .await
            .map_err(|_| "portfolio clob auth timed out".to_string())?
            .map_err(|e| format!("portfolio clob auth: {e}"))?
        }
        _ => return Err("unsupported signature type".to_string()),
    };

    let mut cursor = None;
    let mut rows = Vec::new();
    let page_limit = limit.clamp(1, 200);

    loop {
        let page = tokio::time::timeout(
            Duration::from_secs(REQUEST_TIMEOUT_SECS),
            client.orders(&OrdersRequest::default(), cursor.clone()),
        )
        .await
        .map_err(|_| "portfolio open orders fetch timed out".to_string())?
        .map_err(|e| format!("portfolio open orders fetch: {e}"))?;
        let now = Utc::now();
        rows.extend(page.data.into_iter().filter(|order| {
            order.status == OrderStatusType::Live
                && order.expiration > now
                && order.original_size > order.size_matched
        }));
        if rows.len() >= page_limit || page.next_cursor == TERMINAL_CURSOR {
            break;
        }
        cursor = Some(page.next_cursor);
    }

    rows.truncate(page_limit);
    Ok(rows)
}

pub async fn fetch_portfolio_value_with_fallback(
    wallet_address: &str,
) -> Result<(f64, &'static str), String> {
    if let Ok(Some(row)) = fetch_portfolio_value(wallet_address).await {
        if portfolio_value_matches_wallet(&row, wallet_address) && row.value.is_finite() {
            return Ok((row.value.max(0.0), "value"));
        }
    }

    let positions = fetch_positions(wallet_address, 500).await?;
    let fallback_sum = positions
        .into_iter()
        .filter_map(|row| row.current_value)
        .sum::<f64>()
        .max(0.0);
    Ok((fallback_sum, "positions"))
}

#[cfg(test)]
mod tests {
    use super::{
        decode_data_api_page, decode_portfolio_value, portfolio_value_matches_wallet, ActivityRow,
        PositionRow,
    };

    #[test]
    fn decodes_v2_value_envelope() {
        let payload = serde_json::json!({
            "data": { "proxy_wallet": "0xabc", "value": 42.5 }
        });
        let row = decode_portfolio_value(payload)
            .expect("decode portfolio value")
            .expect("value row");
        assert_eq!(row.proxy_wallet.as_deref(), Some("0xabc"));
        assert!((row.value - 42.5).abs() < f64::EPSILON);
        assert!(portfolio_value_matches_wallet(&row, "0xABC"));
        assert!(!portfolio_value_matches_wallet(&row, "0xdef"));
    }

    #[test]
    fn v2_value_null_data_is_a_miss_not_an_error() {
        let row =
            decode_portfolio_value(serde_json::json!({ "data": null })).expect("decode null value");
        assert!(row.is_none());
    }

    #[test]
    fn decodes_v2_position_page() {
        let payload = serde_json::json!({
            "data": [{
                "proxy_wallet": "0xabc",
                "token_id": "token",
                "condition_id": "0xcond",
                "current_size": 2.0,
                "total_size": 3.0,
                "avg_price": 0.61,
                "entry_cost_usdc": 1.22,
                "entry_fees_usdc": 0.0,
                "total_cost_usdc": 1.22,
                "current_price": 0.7,
                "current_value": 1.4,
                "realized_pnl": 0.5,
                "unrealized_pnl": 0.18,
                "total_pnl": 0.68,
                "percent_pnl": 14.75,
                "status": "OPEN",
                "redeemable": false,
                "mergeable": false,
                "negative_risk": false,
                "title": "Example market",
                "slug": "example-market",
                "icon": "https://example.com/icon.png",
                "event_id": "123",
                "event_slug": "example-event",
                "outcome": "Yes",
                "outcome_index": 0,
                "opposite_outcome": "No",
                "opposite_token_id": "other-token",
                "end_date": "2026-12-01"
            }],
            "pagination": { "limit": 1, "offset": 0, "has_more": true, "next_cursor": "abc123" }
        });
        let (rows, next_cursor) =
            decode_data_api_page::<PositionRow>(payload, "positions").expect("decode positions");
        assert_eq!(next_cursor.as_deref(), Some("abc123"));
        let row = &rows[0];
        assert_eq!(row.asset.as_deref(), Some("token"));
        assert_eq!(row.condition_id.as_deref(), Some("0xcond"));
        assert_eq!(row.size, Some(2.0));
        assert_eq!(row.total_bought, Some(3.0));
        assert_eq!(row.avg_price, Some(0.61));
        assert_eq!(row.initial_value, Some(1.22));
        assert_eq!(row.current_value, Some(1.4));
        assert_eq!(row.cash_pnl, Some(0.18));
        assert_eq!(row.realized_pnl, Some(0.5));
        assert_eq!(row.current_price, Some(0.7));
        assert_eq!(row.redeemable, Some(false));
        assert_eq!(row.opposite_asset.as_deref(), Some("other-token"));
        assert_eq!(row.end_date.as_deref(), Some("2026-12-01"));
        assert_eq!(row.title.as_deref(), Some("Example market"));
    }

    #[test]
    fn decodes_v2_activity_last_page() {
        let payload = serde_json::json!({
            "data": [{
                "proxy_wallet": "0xabc",
                "timestamp": 1775733901,
                "condition_id": "0xcond",
                "type": "TRADE",
                "size": 9.01351,
                "usdc_size": 8.9298,
                "transaction_hash": "0xtx",
                "price": 0.99,
                "token_id": "123",
                "side": "BUY",
                "outcome_index": 1,
                "title": "Example activity market",
                "slug": "example-activity-market",
                "icon": "https://example.com/icon.png",
                "event_slug": "example-event",
                "outcome": "Down"
            }],
            "pagination": { "limit": 1, "offset": 0, "has_more": false, "next_cursor": null }
        });
        let (rows, next_cursor) =
            decode_data_api_page::<ActivityRow>(payload, "activity").expect("decode activity");
        assert!(next_cursor.is_none());
        let row = &rows[0];
        assert_eq!(row.timestamp, Some(1775733901));
        assert_eq!(row.condition_id.as_deref(), Some("0xcond"));
        assert_eq!(row.activity_type.as_deref(), Some("TRADE"));
        assert_eq!(row.usdc_size, Some(8.9298));
        assert_eq!(row.asset.as_deref(), Some("123"));
        assert_eq!(row.side.as_deref(), Some("BUY"));
        assert_eq!(row.transaction_hash.as_deref(), Some("0xtx"));
        assert_eq!(row.outcome.as_deref(), Some("Down"));
    }

    #[test]
    fn v2_empty_or_null_pages_decode_to_no_rows() {
        let (rows, next_cursor) = decode_data_api_page::<ActivityRow>(
            serde_json::json!({ "data": null, "pagination": { "next_cursor": "" } }),
            "activity",
        )
        .expect("decode null page");
        assert!(rows.is_empty());
        assert!(next_cursor.is_none());

        let (rows, _) =
            decode_data_api_page::<PositionRow>(serde_json::json!({ "data": [] }), "positions")
                .expect("decode empty page");
        assert!(rows.is_empty());
    }
}
