use std::net::IpAddr;

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header::AUTHORIZATION};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use ipnet::IpNet;
use serde::Deserialize;
use serde_json::{Value, json};
use stellaris_routing::{ApplyResult, RouteView};
use stellaris_types::{NodeId, RouteChange, RouteId, Scope};

use crate::policy::{Policy, PolicyFile};
use crate::{AgentState, PeerState};

#[derive(Debug)]
pub struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "INVALID_ARGUMENT", message)
    }

    fn unauthorized() -> Self {
        Self::new(
            StatusCode::UNAUTHORIZED,
            "UNAUTHENTICATED",
            "missing or invalid token",
        )
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "INTERNAL", message)
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(json!({
                "code": self.code,
                "message": self.message,
            })),
        )
            .into_response()
    }
}

fn bearer(headers: &HeaderMap) -> Result<&str, ApiError> {
    let value = headers
        .get(AUTHORIZATION)
        .ok_or_else(ApiError::unauthorized)?;
    let value = value.to_str().map_err(|_| ApiError::unauthorized())?;
    value
        .strip_prefix("Bearer ")
        .ok_or_else(ApiError::unauthorized)
}

fn token_allowed(state: &AgentState, token: &str) -> bool {
    state.config.api.token.as_deref() == Some(token)
        || state.config.api.previous_tokens.iter().any(|t| t == token)
}

fn authorize_write(state: &AgentState, headers: &HeaderMap) -> Result<(), ApiError> {
    if state.config.api.token.is_none() && state.config.api.previous_tokens.is_empty() {
        return Ok(());
    }
    if token_allowed(state, bearer(headers)?) {
        Ok(())
    } else {
        Err(ApiError::unauthorized())
    }
}

fn authorize_read(state: &AgentState, headers: &HeaderMap) -> Result<(), ApiError> {
    if state.config.api.token.is_none()
        && state.config.api.previous_tokens.is_empty()
        && state.config.api.read_token.is_none()
    {
        return Ok(());
    }
    let token = bearer(headers)?;
    if token_allowed(state, token) || state.config.api.read_token.as_deref() == Some(token) {
        return Ok(());
    }
    Err(ApiError::unauthorized())
}

pub fn router(state: AgentState) -> Router {
    Router::new()
        .route("/", get(ui))
        .route("/ui", get(ui))
        .route("/healthz", get(healthz))
        .route("/v1/status", get(status))
        .route("/metrics", get(metrics))
        .route("/v1/peers", get(peers))
        .route("/v1/routes", get(routes).post(apply))
        .route("/v1/routes/lookup", get(lookup))
        .route("/v1/routes/explain", get(explain))
        .route("/v1/routes/pin", post(pin))
        .route("/v1/routes/unpin", post(unpin))
        .route("/v1/routes/drain", post(drain))
        .route("/v1/routes/reset", post(reset))
        .route("/v1/routes/{id}", delete(delete_route))
        .route("/v1/policy", get(get_policy).put(put_policy))
        .with_state(state)
}

async fn ui() -> Html<&'static str> {
    Html(include_str!("../static/index.html"))
}

async fn healthz() -> &'static str {
    "ok"
}

async fn get_policy(
    State(state): State<AgentState>,
    headers: HeaderMap,
) -> Result<Json<PolicyFile>, ApiError> {
    authorize_read(&state, &headers)?;
    let file = state
        .policy
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .file();
    Ok(Json(file))
}

async fn put_policy(
    State(state): State<AgentState>,
    headers: HeaderMap,
    Json(file): Json<PolicyFile>,
) -> Result<Json<PolicyFile>, ApiError> {
    authorize_write(&state, &headers)?;
    file.validate().map_err(ApiError::bad_request)?;
    let policy = Policy::from_file(file.clone());
    let path = state.policy_path();
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "IO",
                format!("create {}: {e}", parent.display()),
            )
        })?;
    }
    let bytes = serde_json::to_vec_pretty(&file).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "SERIALIZE",
            e.to_string(),
        )
    })?;
    crate::fsutil::write_atomic(&path, &bytes).map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "IO",
            format!("write {}: {e}", path.display()),
        )
    })?;
    *state.policy.write().unwrap_or_else(|e| e.into_inner()) = policy;
    Ok(Json(file))
}

async fn status(
    State(state): State<AgentState>,
    headers: HeaderMap,
) -> Result<Json<Value>, ApiError> {
    authorize_read(&state, &headers)?;
    let credential = state.credential().map(|signed| {
        json!({
            "issuer": signed.issuer.to_string(),
            "revision": signed.credential.revision,
            "issued_at": signed.credential.issued_at,
            "not_after": signed.credential.not_after,
            "overlay_ip": signed.credential.overlay_ip.map(|ip| ip.to_string()),
            "prefixes": signed.credential.prefixes.iter().map(ToString::to_string).collect::<Vec<_>>(),
            "capabilities": signed.credential.capabilities,
        })
    });
    let control_mode = if state.config.network.auth.mode == stellaris_types::AuthMode::Controller {
        "controller"
    } else {
        "none"
    };
    Ok(Json(json!({
        "node_id": state.node_id.to_string(),
        "node_name": state.config.node.name,
        "zone": state.config.node.zone,
        "acl_rules": state.policy.read().unwrap_or_else(|e| e.into_inner()).acl_rules(),
        "acl_hits": state.policy.read().unwrap_or_else(|e| e.into_inner()).acl_hits(),
        "qos_classes": state.policy.read().unwrap_or_else(|e| e.into_inner()).qos_classes(),
        "stats": state.stats.snapshot(),
        "relays": state
            .relay_health
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .clone(),
        "network_id": state.network.to_string(),
        "network_name": state.config.network.name,
        "cidr": state.config.network.cidr.to_string(),
        "role": "member",
        "control_mode": control_mode,
        "credential": credential,
        "rib_mode": state.config.routing.rib_mode,
        "generation": state.routes.generation(),
        "uptime_secs": state.started_at.elapsed().as_secs(),
        "peers": {
            "total": state.peers.total(),
            "connected": state.peers.connected_count(),
        },
        "routes": {
            "fib": state.routes.fib_view().len(),
            "intents": state.routes.intent_count(),
            "rebuilds": state.routes.rebuild_metrics().0,
            "last_rebuild_micros": state.routes.rebuild_metrics().1,
        },
        "dataplane": {
            "enabled": state.config.dataplane.enabled,
            "tun_name": state.config.dataplane.tun_name,
            "mtu": state.config.dataplane.mtu,
        },
        "multicast": multicast_status(&state),
    })))
}

fn multicast_status(state: &AgentState) -> Value {
    let config = &state.config.multicast;
    let remote: serde_json::Map<String, Value> = state
        .multicast
        .remote_groups()
        .into_iter()
        .map(|(group, nodes)| {
            (
                group.to_string(),
                Value::Array(
                    nodes
                        .iter()
                        .map(|node| Value::String(node.to_string()))
                        .collect(),
                ),
            )
        })
        .collect();
    json!({
        "enabled": config.enabled,
        "snooping": config.snooping,
        "max_fanout": config.max_fanout,
        "relay_recipients": config.relay_recipients,
        "local_rate_pps": config.local_rate_pps,
        "local_rate_bps": config.local_rate_bps,
        "peer_rate_pps": config.peer_rate_pps,
        "peer_rate_bps": config.peer_rate_bps,
        "querier": config.querier,
        "query_interval_secs": config.query_interval_secs,
        "max_groups": config.max_groups,
        "local_groups": state
            .multicast
            .local_groups()
            .into_iter()
            .map(|group| group.to_string())
            .collect::<Vec<_>>(),
        "remote": remote,
    })
}

async fn metrics(
    State(state): State<AgentState>,
    headers: HeaderMap,
) -> Result<impl IntoResponse, ApiError> {
    authorize_read(&state, &headers)?;
    let stats = &state.stats;
    let load = |c: &std::sync::atomic::AtomicU64| c.load(std::sync::atomic::Ordering::Relaxed);
    let body = format!(
        "# HELP stellaris_acl_denied_total ACL denied packets\n\
# TYPE stellaris_acl_denied_total counter\n\
stellaris_acl_denied_total {}\n\
# TYPE stellaris_qos_rate_limited_total counter\n\
stellaris_qos_rate_limited_total {}\n\
# TYPE stellaris_queue_dropped_total counter\n\
stellaris_queue_dropped_total {}\n\
# TYPE stellaris_delivered_total counter\n\
stellaris_delivered_total {}\n\
# TYPE stellaris_forwarded_total counter\n\
stellaris_forwarded_total {}\n\
# TYPE stellaris_fib_routes gauge\n\
stellaris_fib_routes {}\n\
# TYPE stellaris_peers gauge\n\
stellaris_peers_total {}\n\
stellaris_peers_connected {}\n\
# TYPE stellaris_peer_path_changes_total counter\n\
stellaris_peer_path_changes_total {}\n\
# TYPE stellaris_acl_rejected_total counter\n\
stellaris_acl_rejected_total {}\n\
# TYPE stellaris_spoof_dropped_total counter\n\
stellaris_spoof_dropped_total {}\n\
# TYPE stellaris_frag_reassembled_total counter\n\
stellaris_frag_reassembled_total {}\n\
# TYPE stellaris_frag_dropped_total counter\n\
stellaris_frag_dropped_total {}\n\
# TYPE stellaris_reassembly_entries gauge\n\
stellaris_reassembly_entries {}\n",
        load(&stats.acl_denied),
        load(&stats.qos_rate_limited),
        load(&stats.queue_dropped),
        load(&stats.delivered),
        load(&stats.forwarded),
        state.routes.fib_view().len(),
        state.peers.total(),
        state.peers.connected_count(),
        state
            .peers
            .list()
            .iter()
            .map(|peer| peer.path_changes)
            .sum::<u64>(),
        load(&stats.acl_rejected),
        load(&stats.spoof_dropped),
        load(&stats.frag_reassembled),
        load(&stats.frag_dropped),
        state
            .reassembly
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len(),
    );
    let (relay_total, relay_down) = {
        let relays = state.relay_health.read().unwrap_or_else(|e| e.into_inner());
        (
            relays.len(),
            relays.values().filter(|healthy| !**healthy).count(),
        )
    };
    let body = format!(
        "{body}# TYPE stellaris_relay_total gauge\nstellaris_relay_total {relay_total}\n# TYPE stellaris_relay_down gauge\nstellaris_relay_down {relay_down}\n# TYPE stellaris_relay_probe_failures_total counter\nstellaris_relay_probe_failures_total {}\n# TYPE stellaris_relay_down_events_total counter\nstellaris_relay_down_events_total {}\n# TYPE stellaris_relay_connect_failures_total counter\nstellaris_relay_connect_failures_total {}\n# TYPE stellaris_route_persist_failures_total counter\nstellaris_route_persist_failures_total {}\n\
# TYPE stellaris_mcast_replicated_total counter\n\
stellaris_mcast_replicated_total {}\n\
# TYPE stellaris_mcast_copies_total counter\n\
stellaris_mcast_copies_total {}\n\
# TYPE stellaris_mcast_bytes_total counter\n\
stellaris_mcast_bytes_total {}\n\
# TYPE stellaris_mcast_delivered_total counter\n\
stellaris_mcast_delivered_total {}\n\
# TYPE stellaris_mcast_local_limited_total counter\n\
stellaris_mcast_local_limited_total {}\n\
# TYPE stellaris_mcast_peer_limited_total counter\n\
stellaris_mcast_peer_limited_total {}\n\
# TYPE stellaris_mcast_fanout_capped_total counter\n\
stellaris_mcast_fanout_capped_total {}\n\
# TYPE stellaris_mcast_skipped_control_total counter\n\
stellaris_mcast_skipped_control_total {}\n\
# TYPE stellaris_mcast_malformed_control_total counter\n\
stellaris_mcast_malformed_control_total {}\n\
# TYPE stellaris_mcast_skipped_scope_total counter\n\
stellaris_mcast_skipped_scope_total {}\n\
# TYPE stellaris_mcast_no_recipients_total counter\n\
stellaris_mcast_no_recipients_total {}\n\
# TYPE stellaris_mcast_bad_destination_total counter\n\
stellaris_mcast_bad_destination_total {}\n",
        load(&stats.relay_probe_failures),
        load(&stats.relay_down_events),
        load(&stats.relay_connect_failures),
        load(&stats.route_persist_failures),
        load(&stats.mcast_replicated),
        load(&stats.mcast_copies),
        load(&stats.mcast_bytes),
        load(&stats.mcast_delivered),
        load(&stats.mcast_local_limited),
        load(&stats.mcast_peer_limited),
        load(&stats.mcast_fanout_capped),
        load(&stats.mcast_skipped_control),
        load(&stats.mcast_malformed_control),
        load(&stats.mcast_skipped_scope),
        load(&stats.mcast_no_recipients),
        load(&stats.mcast_bad_destination),
    );
    let (route_rebuilds, route_last_rebuild_micros) = state.routes.rebuild_metrics();
    let body = format!(
        "{body}# TYPE stellaris_route_intents gauge\nstellaris_route_intents {}\n# TYPE stellaris_route_rebuilds_total counter\nstellaris_route_rebuilds_total {route_rebuilds}\n# TYPE stellaris_route_last_rebuild_seconds gauge\nstellaris_route_last_rebuild_seconds {}\n",
        state.routes.intent_count(),
        route_last_rebuild_micros as f64 / 1_000_000.0,
    );
    let revision = state
        .credential()
        .map(|signed| signed.credential.revision)
        .unwrap_or(0);
    let expires_at = state
        .credential()
        .map(|signed| signed.credential.not_after)
        .unwrap_or(0);
    let body = format!(
        "{body}# TYPE stellaris_credential_revision gauge\n\
stellaris_credential_revision {revision}\n\
# TYPE stellaris_credential_expires_at_seconds gauge\n\
stellaris_credential_expires_at_seconds {expires_at}\n"
    );
    Ok((
        [(
            axum::http::header::CONTENT_TYPE,
            "text/plain; version=0.0.4",
        )],
        body,
    ))
}

async fn peers(
    State(state): State<AgentState>,
    headers: HeaderMap,
) -> Result<Json<Vec<PeerState>>, ApiError> {
    authorize_read(&state, &headers)?;
    Ok(Json(state.peers.list()))
}

#[derive(Debug, Deserialize)]
struct RoutesQuery {
    #[serde(default)]
    view: Option<String>,
    /// RIB output hides routes whose known next hop is disconnected by
    /// default; pass true for troubleshooting.
    #[serde(default)]
    include_disconnected: bool,
}

async fn routes(
    State(state): State<AgentState>,
    headers: HeaderMap,
    Query(query): Query<RoutesQuery>,
) -> Result<Json<Value>, ApiError> {
    authorize_read(&state, &headers)?;
    let generation = state.routes.generation();
    let view = match query.view.as_deref().unwrap_or("rib") {
        "intent" => RouteView::Intent,
        "rib" => RouteView::Rib,
        "fib" => {
            return Ok(Json(json!({
                "generation": state.routes.generation(),
                "view": "fib",
                "routes": state.routes.fib_view(),
            })));
        }
        other => return Err(ApiError::bad_request(format!("unknown view: {other}"))),
    };
    let mut routes = state.routes.routes(view);
    let mut disconnected = 0usize;
    if view == RouteView::Rib && !query.include_disconnected {
        routes.retain(|route| {
            let visible = route.next_hop == state.node_id
                || state
                    .peers
                    .get(&route.next_hop)
                    .is_none_or(|peer| peer.connected);
            disconnected += usize::from(!visible);
            visible
        });
    }
    Ok(Json(json!({
        "generation": generation,
        "view": if view == RouteView::Intent { "intent" } else { "rib" },
        "disconnected_hidden": disconnected,
        "routes": routes,
    })))
}

#[derive(Debug, Deserialize)]
struct DstQuery {
    dst: String,
}

fn parse_dst(query: &DstQuery) -> Result<IpAddr, ApiError> {
    query
        .dst
        .parse()
        .map_err(|e| ApiError::bad_request(format!("invalid dst {}: {e}", query.dst)))
}

async fn lookup(
    State(state): State<AgentState>,
    headers: HeaderMap,
    Query(query): Query<DstQuery>,
) -> Result<Json<Value>, ApiError> {
    authorize_read(&state, &headers)?;
    let dst = parse_dst(&query)?;
    let entry = state.routes.lookup(dst);
    Ok(Json(json!({
        "dst": dst.to_string(),
        "matched": entry.is_some(),
        "entry": entry,
        "generation": state.routes.generation(),
    })))
}

async fn explain(
    State(state): State<AgentState>,
    headers: HeaderMap,
    Query(query): Query<DstQuery>,
) -> Result<Json<Value>, ApiError> {
    authorize_read(&state, &headers)?;
    let dst = parse_dst(&query)?;
    Ok(Json(
        serde_json::to_value(state.routes.explain(dst))
            .map_err(|e| ApiError::internal(e.to_string()))?,
    ))
}

#[derive(Debug, Deserialize)]
struct ApplyRequest {
    change: RouteChange,
    #[serde(default)]
    scope: Scope,
    #[serde(default)]
    dry_run: bool,
    #[serde(default)]
    reason: String,
}

fn persist_routes(state: &AgentState) -> Result<(), ApiError> {
    state.save_routes().map_err(|e| {
        ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "PERSISTENCE",
            format!("route change applied but not persisted: {e}"),
        )
    })
}

async fn apply(
    State(state): State<AgentState>,
    headers: HeaderMap,
    Json(req): Json<ApplyRequest>,
) -> Result<Json<ApplyResult>, ApiError> {
    authorize_write(&state, &headers)?;
    if req.scope == Scope::Network {
        return Err(ApiError::bad_request(
            "scope=network requires a controller; MVP supports local scope only",
        ));
    }
    let result = state
        .routes
        .apply(req.change, req.scope, req.reason, "api".into(), req.dry_run)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    if !req.dry_run {
        persist_routes(&state)?;
    }
    Ok(Json(result))
}

async fn delete_route(
    State(state): State<AgentState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<ApplyResult>, ApiError> {
    authorize_write(&state, &headers)?;
    let id: RouteId = id
        .parse()
        .map_err(|e| ApiError::bad_request(format!("invalid route id: {e}")))?;
    let result = state
        .routes
        .delete(id, false)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    persist_routes(&state)?;
    Ok(Json(result))
}

#[derive(Debug, Deserialize)]
struct PinRequest {
    prefix: String,
    next_hop: String,
    ttl_secs: Option<u64>,
    #[serde(default)]
    dry_run: bool,
}

async fn pin(
    State(state): State<AgentState>,
    headers: HeaderMap,
    Json(req): Json<PinRequest>,
) -> Result<Json<ApplyResult>, ApiError> {
    authorize_write(&state, &headers)?;
    let prefix: IpNet = req
        .prefix
        .parse()
        .map_err(|e| ApiError::bad_request(format!("invalid prefix: {e}")))?;
    let next_hop: NodeId = req
        .next_hop
        .parse()
        .map_err(|e| ApiError::bad_request(format!("invalid next_hop: {e}")))?;
    let result = state
        .routes
        .pin(prefix, next_hop, req.ttl_secs, req.dry_run)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    if !req.dry_run {
        persist_routes(&state)?;
    }
    Ok(Json(result))
}

#[derive(Debug, Deserialize)]
struct PrefixRequest {
    prefix: String,
    #[serde(default)]
    dry_run: bool,
}

async fn unpin(
    State(state): State<AgentState>,
    headers: HeaderMap,
    Json(req): Json<PrefixRequest>,
) -> Result<Json<ApplyResult>, ApiError> {
    authorize_write(&state, &headers)?;
    let prefix: IpNet = req
        .prefix
        .parse()
        .map_err(|e| ApiError::bad_request(format!("invalid prefix: {e}")))?;
    let result = state
        .routes
        .unpin(prefix, req.dry_run)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    if !req.dry_run {
        persist_routes(&state)?;
    }
    Ok(Json(result))
}

#[derive(Debug, Deserialize)]
struct DrainRequest {
    node: String,
    #[serde(default = "default_grace")]
    grace_secs: u64,
    #[serde(default)]
    dry_run: bool,
}

fn default_grace() -> u64 {
    0
}

async fn drain(
    State(state): State<AgentState>,
    headers: HeaderMap,
    Json(req): Json<DrainRequest>,
) -> Result<Json<ApplyResult>, ApiError> {
    authorize_write(&state, &headers)?;
    let node: NodeId = req
        .node
        .parse()
        .map_err(|e| ApiError::bad_request(format!("invalid node: {e}")))?;
    let result = state
        .routes
        .drain_deferred(node, req.grace_secs, req.dry_run)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    if !req.dry_run {
        persist_routes(&state)?;
    }
    Ok(Json(result))
}

#[derive(Debug, Deserialize)]
struct ResetRequest {
    prefix: Option<String>,
    #[serde(default)]
    dry_run: bool,
}

async fn reset(
    State(state): State<AgentState>,
    headers: HeaderMap,
    Json(req): Json<ResetRequest>,
) -> Result<Json<ApplyResult>, ApiError> {
    authorize_write(&state, &headers)?;
    let prefix = match req.prefix {
        Some(p) => Some(
            p.parse()
                .map_err(|e| ApiError::bad_request(format!("invalid prefix: {e}")))?,
        ),
        None => None,
    };
    let result = state
        .routes
        .apply(
            RouteChange::Reset { prefix },
            Scope::Local,
            "reset".into(),
            "api".into(),
            req.dry_run,
        )
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    if !req.dry_run {
        persist_routes(&state)?;
    }
    Ok(Json(result))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use http_body_util::BodyExt;
    use stellaris_types::Config;
    use tower::ServiceExt;

    fn state(token: Option<&str>) -> AgentState {
        let dir = std::env::temp_dir().join(format!("stellaris-api-test-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let token_line = token
            .map(|t| format!("token = \"{t}\""))
            .unwrap_or_default();
        let toml = format!(
            r#"
[node]
name = "a"
state_dir = "{}"
overlay_ip = "10.7.0.1"

[network]
name = "demo"
cidr = "10.7.0.0/16"

[api]
bind = "127.0.0.1:0"
{}
"#,
            dir.display(),
            token_line
        );
        AgentState::build(Config::from_toml(&toml).unwrap()).unwrap()
    }

    fn state_with_tokens(admin: &str, read: &str) -> AgentState {
        let dir = std::env::temp_dir().join(format!("stellaris-api-test-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let toml = format!(
            r#"
[node]
name = "a"
state_dir = "{}"
overlay_ip = "10.7.0.1"

[network]
name = "demo"
cidr = "10.7.0.0/16"

[api]
bind = "127.0.0.1:0"
token = "{}"
read_token = "{}"
"#,
            dir.display(),
            admin,
            read
        );
        AgentState::build(Config::from_toml(&toml).unwrap()).unwrap()
    }

    fn state_with_rotation() -> AgentState {
        let dir = std::env::temp_dir().join(format!("stellaris-api-test-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let toml = format!(
            r#"
[node]
name = "a"
state_dir = "{}"
overlay_ip = "10.7.0.1"

[network]
name = "demo"
cidr = "10.7.0.0/16"

[api]
bind = "127.0.0.1:0"
token = "new"
previous_tokens = ["old"]
"#,
            dir.display()
        );
        AgentState::build(Config::from_toml(&toml).unwrap()).unwrap()
    }

    async fn body_json(response: axum::response::Response) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[tokio::test]
    async fn status_ok() {
        let app = router(state(None));
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let json = body_json(response).await;
        assert_eq!(json["network_name"], "demo");
        assert_eq!(json["multicast"]["enabled"], true);
        assert_eq!(json["multicast"]["snooping"], false);
        assert!(
            json["multicast"]["local_groups"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }

    #[tokio::test]
    async fn previous_api_token_is_accepted() {
        let app = router(state_with_rotation());
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/status")
                    .header("authorization", "Bearer old")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn read_token_cannot_mutate() {
        let app = router(state_with_tokens("admin", "read"));
        let read_status = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/status")
                    .header("authorization", "Bearer read")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(read_status.status(), StatusCode::OK);

        let body = serde_json::json!({
            "acl": {"default_action": "allow", "rules": []},
            "qos": {"enabled": false, "classes": []}
        });
        let read_write = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/v1/policy")
                    .header("authorization", "Bearer read")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(read_write.status(), StatusCode::UNAUTHORIZED);

        let admin_write = app
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/v1/policy")
                    .header("authorization", "Bearer admin")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(admin_write.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn rib_view_hides_disconnected_next_hops_by_default() {
        let dir = std::env::temp_dir().join(format!("stellaris-api-rib-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let peer = "0202020202020202020202020202020202020202020202020202020202020202";
        let toml = format!(
            r#"
[node]
name = "a"
state_dir = "{}"
overlay_ip = "10.7.0.1"
[network]
name = "demo"
cidr = "10.7.0.0/16"
[api]
bind = "127.0.0.1:0"
[[peers]]
name = "b"
endpoint_id = "{peer}"
overlay_ip = "10.7.0.2"
"#,
            dir.display()
        );
        let state = AgentState::build(Config::from_toml(&toml).unwrap()).unwrap();
        let node: NodeId = peer.parse().unwrap();
        state
            .routes
            .add_static(
                "192.168.91.0/24".parse().unwrap(),
                node,
                None,
                Some(10),
                None,
                false,
                None,
                "test",
            )
            .unwrap();
        let app = router(state);
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/routes?view=rib")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            value["disconnected_hidden"].as_u64().unwrap() >= 1,
            "{value}"
        );
        assert!(
            !value["routes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|route| route["prefix"] == "192.168.91.0/24"),
            "{value}"
        );
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/routes?view=rib&include_disconnected=true")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert!(
            value["routes"]
                .as_array()
                .unwrap()
                .iter()
                .any(|route| route["prefix"] == "192.168.91.0/24"),
            "{value}"
        );
    }

    #[tokio::test]
    async fn metrics_endpoint_exposes_counters() {
        let app = router(state(None));
        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = axum::body::to_bytes(response.into_body(), 64 * 1024)
            .await
            .unwrap();
        let text = String::from_utf8(body.to_vec()).unwrap();
        assert!(text.contains("stellaris_acl_denied_total"));
        assert!(text.contains("stellaris_fib_routes"));
        assert!(text.contains("stellaris_acl_rejected_total"));
        assert!(text.contains("stellaris_frag_reassembled_total"));
        assert!(text.contains("stellaris_reassembly_entries"));
        assert!(text.contains("stellaris_mcast_replicated_total"));
        assert!(text.contains("stellaris_mcast_delivered_total"));
    }

    #[tokio::test]
    async fn policy_api_replaces_policy() {
        let app = router(state(None));
        let body = serde_json::json!({
            "acl": {
                "default_action": "allow",
                "rules": [{
                    "name": "deny-ssh",
                    "action": "deny",
                    "direction": "inbound",
                    "protocol": 6,
                    "dst_port": 22
                }]
            },
            "qos": {
                "enabled": true,
                "classes": [{
                    "name": "https",
                    "dscp": 46,
                    "rate_pps": 10,
                    "burst": 2
                }]
            }
        });
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("PUT")
                    .uri("/v1/policy")
                    .header("content-type", "application/json")
                    .body(Body::from(body.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/policy")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let json = body_json(response).await;
        assert_eq!(json["acl"]["rules"].as_array().unwrap().len(), 1);
        assert_eq!(json["qos"]["classes"].as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn route_endpoints_handle_lookup_pin_drain_reset_delete() {
        let state = state(Some("tok"));
        let via = NodeId::new([2u8; 32]);
        let prefix: IpNet = "192.168.90.0/24".parse().unwrap();
        state
            .routes
            .add_static(prefix, via, None, None, None, false, None, "test")
            .unwrap();
        let readd = state.clone();
        let app = router(state);

        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/routes/lookup?dst=192.168.90.5")
                    .header("authorization", "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let value: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(value["matched"], true);
        // Route ids are only exposed by the RIB view.
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/routes?view=rib")
                    .header("authorization", "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let rib: serde_json::Value = serde_json::from_slice(&body).unwrap();
        let id = rib["routes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|route| route["prefix"] == "192.168.90.0/24")
            .and_then(|route| route["id"].as_str())
            .unwrap()
            .to_string();

        for uri in ["/v1/routes/explain?dst=192.168.90.5"] {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .uri(uri)
                        .header("authorization", "Bearer tok")
                        .body(Body::empty())
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
        }
        // Unauthenticated reads are rejected when a token is configured.
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/routes/lookup?dst=192.168.90.5")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // Delete by id first (later drain/reset remove the route).
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .method("DELETE")
                    .uri(format!("/v1/routes/{id}"))
                    .header("authorization", "Bearer tok")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        // Re-add the route for the remaining mutations.
        readd
            .routes
            .add_static(prefix, via, None, None, None, false, None, "test")
            .unwrap();
        for (uri, body) in [
            (
                "/v1/routes/pin",
                json!({"prefix": "192.168.90.0/24", "next_hop": via.to_string()}),
            ),
            ("/v1/routes/unpin", json!({"prefix": "192.168.90.0/24"})),
            (
                "/v1/routes/drain",
                json!({"node": via.to_string(), "grace_secs": 0}),
            ),
            ("/v1/routes/reset", json!({"prefix": null})),
        ] {
            let response = app
                .clone()
                .oneshot(
                    axum::http::Request::builder()
                        .method("POST")
                        .uri(uri)
                        .header("authorization", "Bearer tok")
                        .header("content-type", "application/json")
                        .body(Body::from(body.to_string()))
                        .unwrap(),
                )
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
        }
    }

    #[tokio::test]
    async fn auth_required_when_token_set() {
        let app = router(state(Some("secret")));
        let response = app
            .clone()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/status")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        let response = app
            .oneshot(
                axum::http::Request::builder()
                    .uri("/v1/status")
                    .header("authorization", "Bearer secret")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}
