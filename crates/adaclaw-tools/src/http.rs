use crate::shell::truncate_output;
use adaclaw_core::tool::{Tool, ToolAnnotations, ToolContext, ToolResult};
use adaclaw_security::context::{SecurityContext, wrap_untrusted_content};
use adaclaw_security::ssrf::{
    check_ssrf_url_with_allowlist, parse_and_validate_url, resolve_and_verify_host,
};
use anyhow::{Result, anyhow};
use async_trait::async_trait;
use futures_util::StreamExt;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::{Client, Method, redirect};
use serde_json::Value;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

const MAX_TIMEOUT_SECS: u64 = 120;
const MAX_HTTP_BODY_BYTES: usize = 1024 * 1024; // 1 MiB hard cap

/// Connect-time DNS resolver that validates every resolved IP through
/// `adaclaw_security::ssrf::resolve_and_verify_host`, eliminating DNS rebinding
/// (TOCTOU) and redirect-to-internal-IP attacks.
struct SsrfDnsResolver;

impl Resolve for SsrfDnsResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = resolve_and_verify_host(&host, 0)
                .await
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e))?;
            let iter: Addrs = Box::new(addrs.into_iter());
            Ok(iter)
        })
    }
}

pub struct HttpRequestTool {
    client: Client,
    security: Option<Arc<SecurityContext>>,
}

impl Default for HttpRequestTool {
    fn default() -> Self {
        Self::new()
    }
}

impl HttpRequestTool {
    pub fn new() -> Self {
        Self::build(None)
    }

    pub fn with_security(security: Arc<SecurityContext>) -> Self {
        Self::build(Some(security))
    }

    fn build(security: Option<Arc<SecurityContext>>) -> Self {
        let allowlist = security
            .as_ref()
            .map(|s| s.egress_allowlist.clone())
            .unwrap_or_default();

        // Validate every redirect hop (max 5 hops) against scheme, userinfo, and egress allowlist.
        // Connect-time IP validation is enforced for every hop by `SsrfDnsResolver`.
        let redirect_policy = redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("Too many HTTP redirects (max 5)");
            }
            let next_url = attempt.url().as_str();
            match parse_and_validate_url(next_url) {
                Ok((_u, host, _port)) => {
                    if let Err(e) =
                        adaclaw_security::ssrf::check_egress_allowlist(&host, &allowlist)
                    {
                        return attempt.error(e.to_string());
                    }
                    attempt.follow()
                }
                Err(e) => attempt.error(e.to_string()),
            }
        });

        let client = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .redirect(redirect_policy)
            .dns_resolver(Arc::new(SsrfDnsResolver))
            .user_agent("AdaClaw/0.2")
            .build()
            .unwrap_or_else(|_| Client::new());

        Self { client, security }
    }
}

#[async_trait]
impl Tool for HttpRequestTool {
    fn name(&self) -> &str {
        "http_request"
    }

    fn description(&self) -> &str {
        "Make an SSRF-protected HTTP request to a public URL. Returns status code and bounded response body."
    }

    fn annotations(&self) -> ToolAnnotations {
        ToolAnnotations {
            read_only: false,
            destructive: false,
            concurrency_safe: false,
            open_world: true,
        }
    }

    fn parameters_schema(&self) -> Value {
        serde_json::json!({
            "type": "object",
            "properties": {
                "url": {
                    "type": "string",
                    "description": "The public http:// or https:// URL to request"
                },
                "method": {
                    "type": "string",
                    "description": "HTTP method (GET, POST, PUT, DELETE, PATCH, HEAD). Default: GET",
                    "enum": ["GET", "POST", "PUT", "DELETE", "PATCH", "HEAD"],
                    "default": "GET"
                },
                "headers": {
                    "type": "object",
                    "description": "Optional HTTP headers as key-value pairs",
                    "additionalProperties": { "type": "string" }
                },
                "body": {
                    "type": "string",
                    "description": "Optional raw string request body (for POST/PUT/PATCH)"
                },
                "json": {
                    "type": "object",
                    "description": "Optional JSON body (sets Content-Type: application/json automatically)"
                },
                "timeout_secs": {
                    "type": "integer",
                    "description": "Request timeout in seconds (1–120, default: 30)",
                    "minimum": 1,
                    "maximum": 120,
                    "default": 30
                }
            },
            "required": ["url"]
        })
    }

    async fn execute(&self, args: Value) -> Result<ToolResult> {
        self.execute_with_context(args, &ToolContext::default())
            .await
    }

    async fn execute_with_context(&self, args: Value, ctx: &ToolContext) -> Result<ToolResult> {
        let url = args["url"]
            .as_str()
            .ok_or_else(|| anyhow!("Missing 'url' argument"))?;

        // 1. Validate URL + Estop NetworkKill/DomainBlock + SSRF + Egress allowlist
        let preflight = if let Some(sec) = &self.security {
            sec.authorize_outbound_url(url).await
        } else {
            check_ssrf_url_with_allowlist(url, &[]).await
        };
        if let Err(err) = preflight {
            tracing::warn!(url = %url, error = %err, "http_request blocked by security filter");
            return Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(err.to_string()),
            });
        }

        // 2. Strict method validation (never silently default typos to GET)
        let method_str = match args.get("method") {
            None | Some(Value::Null) => "GET".to_string(),
            Some(Value::String(s)) => s.trim().to_uppercase(),
            Some(other) => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some(format!(
                        "Invalid 'method' argument: expected string, got {other}"
                    )),
                });
            }
        };
        if !matches!(
            method_str.as_str(),
            "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD"
        ) {
            return Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!("Unsupported HTTP method '{}'", method_str)),
            });
        }
        let method = Method::from_str(&method_str)
            .map_err(|_| anyhow!("Invalid HTTP method '{}'", method_str))?;

        // 3. Strict timeout validation & cap
        let timeout_secs = match args.get("timeout_secs") {
            None | Some(Value::Null) => 30u64,
            Some(v) => match v.as_u64() {
                Some(n) => n.clamp(1, MAX_TIMEOUT_SECS),
                None => {
                    return Ok(ToolResult {
                        success: false,
                        output: String::new(),
                        error: Some("Invalid 'timeout_secs': must be a positive integer".into()),
                    });
                }
            },
        };

        let mut req_builder = self
            .client
            .request(method, url)
            .timeout(Duration::from_secs(timeout_secs));

        if let Some(headers) = args["headers"].as_object() {
            for (key, val) in headers {
                if let Some(v) = val.as_str() {
                    req_builder = req_builder.header(key.as_str(), v);
                }
            }
        }

        if !args["json"].is_null() {
            req_builder = req_builder.json(&args["json"]);
        } else if let Some(body_str) = args["body"].as_str() {
            req_builder = req_builder.body(body_str.to_string());
        }

        let resp_res = tokio::select! {
            _ = ctx.cancel.cancelled() => {
                return Ok(ToolResult {
                    success: false,
                    output: String::new(),
                    error: Some("HTTP request cancelled".into()),
                });
            }
            r = req_builder.send() => r,
        };

        match resp_res {
            Ok(resp) => {
                let status = resp.status();
                let status_code = status.as_u16();

                // Stream response body with a hard 1 MiB byte cap to prevent OOM.
                let mut stream = resp.bytes_stream();
                let mut buf = Vec::new();
                let mut truncated_bytes = false;

                while let Some(chunk_res) = tokio::select! {
                    _ = ctx.cancel.cancelled() => {
                        return Ok(ToolResult {
                            success: false,
                            output: String::new(),
                            error: Some("HTTP response read cancelled".into()),
                        });
                    }
                    c = stream.next() => c,
                } {
                    match chunk_res {
                        Ok(chunk) => {
                            let remaining = MAX_HTTP_BODY_BYTES.saturating_sub(buf.len());
                            if chunk.len() > remaining {
                                buf.extend_from_slice(&chunk[..remaining]);
                                truncated_bytes = true;
                                break;
                            }
                            buf.extend_from_slice(&chunk);
                        }
                        Err(e) => {
                            return Ok(ToolResult {
                                success: false,
                                output: String::new(),
                                error: Some(format!("Failed reading HTTP response body: {}", e)),
                            });
                        }
                    }
                }

                let mut body = String::from_utf8_lossy(&buf).into_owned();
                if truncated_bytes {
                    body.push_str("\n... [HTTP body truncated at 1 MiB limit]");
                }
                let bounded = truncate_output(&body);
                let framed = wrap_untrusted_content("http_request", &bounded);

                Ok(ToolResult {
                    success: status.is_success(),
                    output: format!("HTTP {}\n{}", status_code, framed),
                    error: if status.is_success() {
                        None
                    } else {
                        Some(format!("HTTP error {}", status_code))
                    },
                })
            }
            Err(e) => Ok(ToolResult {
                success: false,
                output: String::new(),
                error: Some(format!("Request failed: {}", e)),
            }),
        }
    }
}
