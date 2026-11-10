//! Bounded HTTPS requests, fixed destinations, no redirects or mutation retries.
use crate::{
    Environment, Result, Venue,
    auth::{Credentials, form, kraken_signature},
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, time::Duration};
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Response {
    #[serde(default)]
    pub continuation_token: Option<String>,
    pub complete: bool,
    pub status: u16,
    pub body: Vec<u8>,
    pub retry_after_seconds: Option<u64>,
}
#[derive(Debug, Clone, Copy, Serialize, Deserialize, clap::ValueEnum)]
#[serde(rename_all = "snake_case")]
pub enum Query {
    Instruments,
    Book,
    Account,
    Positions,
    OpenOrders,
    Fills,
    Order,
    Mark,
}
#[derive(Clone)]
pub struct Client {
    pub venue: Venue,
    pub environment: Environment,
    timeout: Duration,
    maximum_body: usize,
    agent: ureq::Agent,
}
impl Client {
    pub fn new(
        venue: Venue,
        environment: Environment,
        timeout: Duration,
        maximum_body: usize,
    ) -> Result<Self> {
        if timeout.is_zero() || maximum_body == 0 {
            return Err("invalid HTTP bounds".into());
        }
        let config = ureq::Agent::config_builder()
            .timeout_global(Some(timeout))
            .max_redirects(0)
            .http_status_as_error(false)
            .tls_config(
                ureq::tls::TlsConfig::builder()
                    .unversioned_rustls_crypto_provider(std::sync::Arc::new(
                        rustls::crypto::aws_lc_rs::default_provider(),
                    ))
                    .build(),
            )
            .build();
        Ok(Self {
            venue,
            environment,
            timeout,
            maximum_body,
            agent: ureq::Agent::new_with_config(config),
        })
    }
    /// Session management only; never submits, changes or cancels orders.
    pub fn binance_listen_key(&self, c: &Credentials, existing: Option<&str>) -> Result<String> {
        if self.venue != Venue::Binance {
            return Err("wrong listen-key venue".into());
        }
        let url = format!(
            "https://{}/fapi/v1/listenKey",
            self.venue.rest_host(self.environment)
        );
        let response = if existing.is_some() {
            self.agent
                .put(&url)
                .header("X-MBX-APIKEY", &c.key)
                .send_empty()
        } else {
            self.agent
                .post(&url)
                .header("X-MBX-APIKEY", &c.key)
                .send_empty()
        };
        let mut response = response.map_err(|_| "listen-key transport failed")?;
        if response.status().as_u16() != 200 {
            return Err(format!("listen-key HTTP {}", response.status().as_u16()));
        }
        let raw = response
            .body_mut()
            .with_config()
            .limit(self.maximum_body as u64)
            .read_to_vec()
            .map_err(|_| "incomplete listen-key response")?;
        let v: serde_json::Value =
            serde_json::from_slice(&raw).map_err(|_| "invalid listen-key response")?;
        let key = v["listenKey"]
            .as_str()
            .or(existing)
            .ok_or("missing listen key")?;
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        {
            return Err("invalid listen key".into());
        }
        Ok(key.into())
    }
    pub fn timeout(&self) -> Duration {
        self.timeout
    }
    pub fn query(
        &self,
        query: Query,
        symbol: &str,
        credentials: Option<&Credentials>,
        timestamp_ms: u64,
        client_id: Option<&str>,
    ) -> Result<Response> {
        let (wire, private) = self.query_wire(query, symbol, client_id)?;
        let credentials = if private {
            Some(credentials.ok_or("private query requires credentials")?)
        } else {
            None
        };
        self.request(
            &wire.method,
            &wire.path,
            &wire.parameters,
            credentials,
            timestamp_ms,
        )
    }
    pub fn query_wire(
        &self,
        query: Query,
        symbol: &str,
        client_id: Option<&str>,
    ) -> Result<(crate::execution::WireRequest, bool)> {
        crate::validate_symbol(symbol)?;
        let mut params = BTreeMap::new();
        let (method, path, private) = match (self.venue, query) {
            (Venue::Kraken, Query::Mark) => ("GET", "/derivatives/api/v3/tickers", false),
            (Venue::Binance, Query::Mark) => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v1/premiumIndex", false)
            }
            (Venue::Kraken, Query::Instruments) => {
                ("GET", "/derivatives/api/v3/instruments", false)
            }
            (Venue::Kraken, Query::Book) => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/derivatives/api/v3/orderbook", false)
            }
            (Venue::Kraken, Query::Account) => ("GET", "/derivatives/api/v3/accounts", true),
            (Venue::Kraken, Query::Positions) => ("GET", "/derivatives/api/v3/openpositions", true),
            (Venue::Kraken, Query::OpenOrders) => ("GET", "/derivatives/api/v3/openorders", true),
            (Venue::Kraken, Query::Fills) => ("GET", "/derivatives/api/v3/fills", true),
            (Venue::Kraken, Query::Order) => {
                params.insert(
                    "cliOrdIds".into(),
                    serde_json::to_string(&[client_id.ok_or("missing client order id")?])
                        .map_err(|e| e.to_string())?,
                );
                ("POST", "/derivatives/api/v3/orders/status", true)
            }
            (Venue::Binance, Query::Instruments) => ("GET", "/fapi/v1/exchangeInfo", false),
            (Venue::Binance, Query::Book) => {
                params.insert("symbol".into(), symbol.into());
                params.insert("limit".into(), "1000".into());
                ("GET", "/fapi/v1/depth", false)
            }
            (Venue::Binance, Query::Account) => ("GET", "/fapi/v3/account", true),
            (Venue::Binance, Query::Positions) => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v3/positionRisk", true)
            }
            (Venue::Binance, Query::OpenOrders) => {
                params.insert("symbol".into(), symbol.into());
                ("GET", "/fapi/v1/openOrders", true)
            }
            (Venue::Binance, Query::Fills) => {
                params.insert("symbol".into(), symbol.into());
                params.insert("limit".into(), "1000".into());
                ("GET", "/fapi/v1/userTrades", true)
            }
            (Venue::Binance, Query::Order) => {
                params.insert("symbol".into(), symbol.into());
                params.insert(
                    "origClientOrderId".into(),
                    client_id.ok_or("missing client order id")?.into(),
                );
                ("GET", "/fapi/v1/order", true)
            }
        };
        Ok((
            crate::execution::WireRequest {
                method: method.into(),
                path: path.into(),
                parameters: params,
            },
            private,
        ))
    }
    pub(crate) fn request(
        &self,
        method: &str,
        path: &str,
        params: &BTreeMap<String, String>,
        credentials: Option<&Credentials>,
        timestamp_ms: u64,
    ) -> Result<Response> {
        let mut params = params.clone();
        let encoded = if credentials.is_some() && self.venue == Venue::Binance {
            params.insert("timestamp".into(), timestamp_ms.to_string());
            params.insert("recvWindow".into(), "5000".into());
            binance_protocol::signed_query(
                &params,
                &credentials.ok_or("missing credentials")?.secret,
            )?
        } else {
            form(&params)
        };
        let url = format!(
            "https://{}{}{}{}",
            self.venue.rest_host(self.environment),
            path,
            if encoded.is_empty() { "" } else { "?" },
            encoded
        );
        let mut headers = Vec::new();
        if let Some(c) = credentials {
            if self.venue == Venue::Binance {
                headers.push(("X-MBX-APIKEY", c.key.clone()));
            } else {
                headers.push(("APIKey", c.key.clone()));
                headers.push((
                    "Authent",
                    kraken_signature(
                        &c.secret,
                        &encoded,
                        "",
                        path.strip_prefix("/derivatives").unwrap_or(path),
                    )?,
                ));
            }
        }
        // Do not propagate HTTP library errors: they may contain signed URLs.
        let response = match method {
            "GET" => {
                let mut r = self.agent.get(&url);
                for (k, v) in &headers {
                    r = r.header(*k, v);
                }
                r.call()
            }
            "DELETE" => {
                let mut r = self.agent.delete(&url);
                for (k, v) in &headers {
                    r = r.header(*k, v);
                }
                r.call()
            }
            "POST" => {
                let mut r = self.agent.post(&url);
                for (k, v) in &headers {
                    r = r.header(*k, v);
                }
                r.send_empty()
            }
            "PUT" => {
                let mut r = self.agent.put(&url);
                for (k, v) in &headers {
                    r = r.header(*k, v);
                }
                r.send_empty()
            }
            _ => return Err("unsupported HTTP method".into()),
        };
        let mut response =
            response.map_err(|_| "REST transport failed; mutation outcome unknown")?;
        let status = response.status().as_u16();
        let continuation_token = response
            .headers()
            .get("next-continuation-token")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let retry_after_seconds = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse().ok());
        let body = response
            .body_mut()
            .with_config()
            .limit(self.maximum_body as u64)
            .read_to_vec();
        let complete = body.is_ok();
        Ok(Response {
            continuation_token,
            complete,
            status,
            body: body.unwrap_or_default(),
            retry_after_seconds,
        })
    }
}
