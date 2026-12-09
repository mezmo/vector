use std::collections::BTreeMap;
use std::sync::Arc;

use azure_core::error::Error as AzureCoreError;

use crate::mezmo::user_trace::UserLoggingResponse;
use crate::sinks::azure_common::connection_string::{Auth, ParsedConnectionString};
use crate::sinks::azure_common::query_normalization_policy::QueryNormalizationPolicy;
use crate::sinks::azure_common::shared_key_policy::SharedKeyAuthorizationPolicy;
use azure_core::http::Url;
use azure_storage_blob::{BlobContainerClient, BlobContainerClientOptions};

use azure_core::http::StatusCode;
use bytes::Bytes;
use futures::FutureExt;
use mezmo::{user_log_error, user_trace::MezmoUserLog};
use snafu::Snafu;
use vector_lib::{
    json_size::JsonSize,
    request_metadata::{GroupedCountByteSize, MetaDescriptive, RequestMetadata},
    stream::DriverResponse,
};
use vrl::value::Value;

use super::guard::{self, GuardedTransport, ProxyHosts};
use crate::{
    config::{ProxyConfig, SinkContext},
    event::{EventFinalizers, EventStatus, Finalizable},
    sinks::{Healthcheck, util::retries::RetryLogic},
    ssrf::{self, BlockedAddressError, GuardMode, GuardedResolver},
};

#[derive(Debug, Clone)]
pub struct AzureBlobRequest {
    pub blob_data: Bytes,
    pub content_encoding: Option<&'static str>,
    pub content_type: &'static str,
    pub metadata: AzureBlobMetadata,
    pub request_metadata: RequestMetadata,
    pub tags: Option<BTreeMap<String, String>>,
}

impl Finalizable for AzureBlobRequest {
    fn take_finalizers(&mut self) -> EventFinalizers {
        std::mem::take(&mut self.metadata.finalizers)
    }
}

impl MetaDescriptive for AzureBlobRequest {
    fn get_metadata(&self) -> &RequestMetadata {
        &self.request_metadata
    }

    fn metadata_mut(&mut self) -> &mut RequestMetadata {
        &mut self.request_metadata
    }
}

#[derive(Clone, Debug)]
pub struct AzureBlobMetadata {
    pub partition_key: String,
    pub count: usize,
    pub byte_size: JsonSize,
    pub finalizers: EventFinalizers,
}

#[derive(Debug, Clone)]
pub struct AzureBlobRetryLogic;

impl RetryLogic for AzureBlobRetryLogic {
    type Error = AzureCoreError;
    type Request = AzureBlobRequest;
    type Response = AzureBlobResponse;

    fn is_retriable_error(&self, error: &Self::Error) -> bool {
        match error.http_status() {
            Some(code) => code.is_server_error() || code == StatusCode::TooManyRequests,
            None => false,
        }
    }
}

#[derive(Debug)]
pub struct AzureBlobResponse {
    pub events_byte_size: GroupedCountByteSize,
    pub byte_size: usize,
}

impl DriverResponse for AzureBlobResponse {
    fn event_status(&self) -> EventStatus {
        EventStatus::Delivered
    }

    fn events_sent(&self) -> &GroupedCountByteSize {
        &self.events_byte_size
    }

    fn bytes_sent(&self) -> Option<usize> {
        Some(self.byte_size)
    }
}

impl UserLoggingResponse for AzureBlobResponse {}

#[derive(Debug, Snafu)]
pub enum HealthcheckError {
    #[snafu(display("Invalid connection string specified"))]
    InvalidCredentials,
    #[snafu(display("Container: {:?} not found", container))]
    UnknownContainer { container: String },
    #[snafu(display("Unknown status code: {}", status))]
    Unknown { status: StatusCode },
}

pub fn build_healthcheck(
    container_name: String,
    client: Option<Arc<BlobContainerClient>>,
    cx: SinkContext,
) -> crate::Result<Healthcheck> {
    let healthcheck = async move {
        let resp: crate::Result<()> = match &client {
            None => {
                // The client could not be built due to invalid credentials earlier in the
                // lifecycle. This is already logged for the user at the time the topology is built so just
                // return a generic error for the system logs.
                Err(Box::new(HealthcheckError::InvalidCredentials) as _)
            }
            Some(client) => match client.get_properties(None).await {
                Ok(_) => Ok(()),
                Err(error) => {
                    let code = error.http_status();
                    Err(match code {
                        Some(StatusCode::Forbidden) => {
                            let res = Box::new(HealthcheckError::InvalidCredentials);
                            user_log_error!(cx.mezmo_ctx, Value::from(format!("{res}")));
                            res as _
                        }
                        Some(StatusCode::NotFound) => {
                            let res = Box::new(HealthcheckError::UnknownContainer {
                                container: container_name,
                            });
                            user_log_error!(cx.mezmo_ctx, Value::from(format!("{res}")));
                            res as _
                        }
                        Some(status) => {
                            let res = Box::new(HealthcheckError::Unknown { status });
                            user_log_error!(cx.mezmo_ctx, Value::from(format!("{res}")));
                            res as _
                        }
                        None => match BlockedAddressError::find_in(&error) {
                            Some(blocked) => {
                                let msg = blocked.to_string();
                                user_log_error!(cx.mezmo_ctx, Value::from(msg.clone()));
                                msg.into()
                            }
                            None => {
                                let msg = "unknown status code";
                                user_log_error!(cx.mezmo_ctx, Value::from(msg));
                                msg.into()
                            }
                        },
                    })
                }
            },
        };
        resp
    };

    Ok(healthcheck.boxed())
}

/// Builds a client whose guard runs in `guard_mode`, or [`GuardMode::Off`] on a
/// local-deploy agent. See [`ssrf::process_mode`].
pub fn build_client(
    connection_string: String,
    container_name: String,
    guard_mode: GuardMode,
    proxy: &ProxyConfig,
) -> crate::Result<Arc<BlobContainerClient>> {
    build_client_with_resolver(
        connection_string,
        container_name,
        proxy,
        GuardedResolver::new(ssrf::process_mode(guard_mode)),
    )
}

/// Builds a client on `resolver`, whose mode is used as given.
pub(crate) fn build_client_with_resolver(
    connection_string: String,
    container_name: String,
    proxy: &ProxyConfig,
    resolver: GuardedResolver,
) -> crate::Result<Arc<BlobContainerClient>> {
    // Parse connection string without legacy SDK
    let parsed = ParsedConnectionString::parse(&connection_string)
        .map_err(|e| format!("Invalid connection string: {e}"))?;
    // Compose container URL (SAS appended if present)
    let container_url = parsed
        .container_url(&container_name)
        .map_err(|e| format!("Failed to build container URL: {e}"))?;
    let url = Url::parse(&container_url).map_err(|e| format!("Invalid container URL: {e}"))?;

    // Prepare options; attach Shared Key policy if needed
    let mut options = BlobContainerClientOptions::default();
    // MEZMO: normalize request URLs before any signing policy sees them
    options
        .client_options
        .per_call_policies
        .push(Arc::new(QueryNormalizationPolicy));
    match parsed.auth() {
        Auth::Sas { .. } | Auth::None => {
            // No extra policy; SAS is in the URL already (or anonymous)
        }
        Auth::SharedKey {
            account_name,
            account_key,
        } => {
            let policy = SharedKeyAuthorizationPolicy::new(
                account_name,
                account_key,
                // Use an Azurite-supported storage service version
                String::from("2025-11-05"),
            )
            .map_err(|e| format!("Failed to create SharedKey policy: {e}"))?;
            options
                .client_options
                .per_call_policies
                .push(Arc::new(policy));
        }
    }

    let policy = resolver.policy().clone();
    // Use reqwest v0.12 since Azure SDK only implements HttpClient for reqwest::Client v0.12
    let mut reqwest_builder = reqwest_12::ClientBuilder::new();
    if policy.mode() != GuardMode::Off {
        // The transport checks only the proxies in `proxy`, so a guarded client never
        // auto-detects a system proxy.
        reqwest_builder = reqwest_builder.no_proxy();
    }
    // Blob Storage does not redirect in normal operation, and a redirect could reach an
    // internal target or switch scheme, and with it the proxy. Enforce returns the 3xx
    // instead, which the SDK does not retry.
    reqwest_builder = match policy.mode() {
        GuardMode::Enforce => reqwest_builder.redirect(reqwest_12::redirect::Policy::none()),
        GuardMode::Shadow => reqwest_builder.redirect(guard::shadow_redirect_policy()),
        GuardMode::Off => reqwest_builder,
    };
    let bypass_proxy = {
        let host = url.host_str().unwrap_or("");
        let port = url.port();
        proxy.no_proxy.matches(host)
            || port
                .map(|p| proxy.no_proxy.matches(&format!("{}:{}", host, p)))
                .unwrap_or(false)
    };
    let proxy_hosts = if bypass_proxy || !proxy.enabled {
        // Ensure no proxy (and disable any potential system proxy auto-detection)
        reqwest_builder = reqwest_builder.no_proxy();
        ProxyHosts::default()
    } else {
        if let Some(http) = &proxy.http {
            let p = reqwest_12::Proxy::http(http)
                .map_err(|e| format!("Invalid HTTP proxy URL: {e}"))?;
            // If credentials are embedded in the proxy URL, reqwest will handle them.
            reqwest_builder = reqwest_builder.proxy(p);
        }
        if let Some(https) = &proxy.https {
            let p = reqwest_12::Proxy::https(https)
                .map_err(|e| format!("Invalid HTTPS proxy URL: {e}"))?;
            // If credentials are embedded in the proxy URL, reqwest will handle them.
            reqwest_builder = reqwest_builder.proxy(p);
        }
        ProxyHosts::from(proxy)
    };
    let client = reqwest_builder
        .dns_resolver(Arc::new(resolver))
        .build()
        .map_err(|e| format!("Failed to build reqwest client: {e}"))?;
    options.client_options.transport = Some(azure_core::http::Transport::new(Arc::new(
        GuardedTransport::new(client, policy, proxy_hosts),
    )));
    let client =
        BlobContainerClient::from_url(url, None, Some(options)).map_err(|e| format!("{e}"))?;
    Ok(Arc::new(client))
}
