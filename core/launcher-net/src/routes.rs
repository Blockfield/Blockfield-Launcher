//! Multi-route server selection (direct UA + RU relay) with parallel probing
//! and 24-hour remembered automatic fallback.
use crate::pack::ServerRoute;
use crate::status;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// Explicit or implicit automatic route selection.
pub const AUTO_ROUTE_ID: &str = "auto";
/// How long an automatically selected non-primary route stays remembered.
pub const ROUTE_TTL_SECS: u64 = 24 * 3600;
/// Fallback Drasl host used when the primary `skins.blockfield.pro` cannot be reached.
pub const RU_SKINS_FALLBACK: &str = "https://skins-ru.blockfield.pro";
const STATE_FILE: &str = "route_state.json";

pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

pub fn is_auto(selected: &str) -> bool {
    let trimmed = selected.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case(AUTO_ROUTE_ID)
}

/// Live probe result for one route in `launcher.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteProbe {
    pub id: String,
    pub label: String,
    pub server: String,
    pub skins: Option<String>,
    pub online: bool,
    pub latency_ms: Option<u64>,
}

impl RouteProbe {
    pub fn to_route(&self) -> ServerRoute {
        ServerRoute {
            id: self.id.clone(),
            label: self.label.clone(),
            server: self.server.clone(),
            skins: self.skins.clone(),
        }
    }
}

/// Remembered automatic fallback route, persisted in app data for 24 hours.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RouteState {
    #[serde(default)]
    pub route_id: String,
    #[serde(default)]
    pub updated_at: u64,
}

impl RouteState {
    pub fn load(app_data_dir: &Path) -> Self {
        let data = std::fs::read(app_data_dir.join(STATE_FILE)).unwrap_or_default();
        serde_json::from_slice(&data).unwrap_or_default()
    }

    pub fn save(&self, app_data_dir: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(app_data_dir)?;
        std::fs::write(
            app_data_dir.join(STATE_FILE),
            serde_json::to_vec(self).unwrap_or_default(),
        )
    }

    pub fn clear(app_data_dir: &Path) {
        let _ = std::fs::remove_file(app_data_dir.join(STATE_FILE));
    }

    pub fn fresh_route(&self, now: u64) -> Option<&str> {
        if self.route_id.trim().is_empty() || self.updated_at == 0 {
            return None;
        }
        (now.saturating_sub(self.updated_at) < ROUTE_TTL_SECS).then_some(self.route_id.as_str())
    }

    pub fn remember(app_data_dir: &Path, route_id: &str, now: u64) -> std::io::Result<()> {
        let state = Self {
            route_id: route_id.to_string(),
            updated_at: now,
        };
        state.save(app_data_dir)
    }
}

/// Probe all routes concurrently via TCP SLP (same end-to-end path through the relay to Velocity).
pub async fn probe_routes(routes: Vec<ServerRoute>) -> Vec<RouteProbe> {
    let tasks: Vec<_> = routes
        .into_iter()
        .map(|route| {
            tokio::task::spawn_blocking(move || {
                let (host, port) = status::split_host_port(&route.server);
                let result = status::ping(&host, port);
                RouteProbe {
                    id: route.id,
                    label: route.label,
                    server: route.server,
                    skins: route.skins,
                    online: result.online,
                    latency_ms: result.online.then_some(result.server_latency_ms).flatten(),
                }
            })
        })
        .collect();
    let mut out = Vec::with_capacity(tasks.len());
    for task in tasks {
        if let Ok(probe) = task.await {
            out.push(probe);
        }
    }
    out
}

/// Automatic route policy: prefer the primary (first / direct) route whenever it answers;
/// otherwise pick the reachable fallback with the lowest measured latency.
pub fn choose_auto_route(probes: &[RouteProbe]) -> Option<&RouteProbe> {
    if let Some(primary) = probes.first() {
        if primary.online {
            return Some(primary);
        }
    }
    probes
        .iter()
        .skip(1)
        .filter(|probe| probe.online)
        .min_by_key(|probe| probe.latency_ms.unwrap_or(u64::MAX))
        .or_else(|| probes.first())
}

/// Resolve the active route without network I/O from explicit selection or a fresh remembered fallback.
pub fn resolve_route(
    routes: &[ServerRoute],
    selected: &str,
    remembered: Option<&str>,
) -> Option<ServerRoute> {
    if routes.is_empty() {
        return None;
    }
    if !is_auto(selected) {
        if let Some(found) = routes
            .iter()
            .find(|route| route.id.eq_ignore_ascii_case(selected.trim()))
        {
            return Some(found.clone());
        }
    }
    if let Some(id) = remembered {
        if let Some(found) = routes
            .iter()
            .find(|route| route.id.eq_ignore_ascii_case(id))
        {
            return Some(found.clone());
        }
    }
    routes.first().cloned()
}

/// True when `route` is a non-primary fallback route (so Auto should remember it for 24h).
pub fn is_fallback_route(routes: &[ServerRoute], route_id: &str) -> bool {
    routes
        .first()
        .is_some_and(|primary| !primary.id.eq_ignore_ascii_case(route_id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_routes() -> Vec<ServerRoute> {
        vec![
            ServerRoute {
                id: "ua".into(),
                label: "UA".into(),
                server: "raknet;play.blockfield.pro:25566".into(),
                skins: Some("https://skins.blockfield.pro".into()),
            },
            ServerRoute {
                id: "ru".into(),
                label: "RU".into(),
                server: "raknet;ru.blockfield.pro:25566".into(),
                skins: Some("https://skins-ru.blockfield.pro".into()),
            },
        ]
    }

    fn probe(id: &str, online: bool, latency_ms: Option<u64>) -> RouteProbe {
        RouteProbe {
            id: id.into(),
            label: id.to_uppercase(),
            server: format!("raknet;{id}.example:25566"),
            skins: None,
            online,
            latency_ms,
        }
    }

    #[test]
    fn auto_prefers_primary_when_reachable_even_if_fallback_is_faster() {
        let probes = vec![probe("ua", true, Some(45)), probe("ru", true, Some(20))];
        assert_eq!(
            choose_auto_route(&probes).map(|p| p.id.as_str()),
            Some("ua")
        );
    }

    #[test]
    fn auto_picks_fastest_reachable_fallback_when_primary_is_down() {
        let probes = vec![
            probe("ua", false, None),
            probe("ru", true, Some(88)),
            probe("eu", true, Some(60)),
        ];
        assert_eq!(
            choose_auto_route(&probes).map(|p| p.id.as_str()),
            Some("eu")
        );
    }

    #[test]
    fn auto_falls_back_to_primary_when_all_routes_are_down() {
        let probes = vec![probe("ua", false, None), probe("ru", false, None)];
        assert_eq!(
            choose_auto_route(&probes).map(|p| p.id.as_str()),
            Some("ua")
        );
    }

    #[test]
    fn explicit_route_overrides_remembered_auto_fallback() {
        let routes = sample_routes();
        let picked = resolve_route(&routes, "ua", Some("ru")).unwrap();
        assert_eq!(picked.id, "ua");
        let auto_picked = resolve_route(&routes, "auto", Some("ru")).unwrap();
        assert_eq!(auto_picked.id, "ru");
        let unknown_falls_back = resolve_route(&routes, "deleted", Some("ru")).unwrap();
        assert_eq!(unknown_falls_back.id, "ru");
    }

    #[test]
    fn route_state_persists_and_expires_after_24_hours() {
        let dir = std::env::temp_dir().join(format!(
            "bf-route-state-test-{}-{}",
            std::process::id(),
            now_secs()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        RouteState::remember(&dir, "ru", 10_000).unwrap();
        let loaded = RouteState::load(&dir);
        assert_eq!(loaded.fresh_route(10_000 + ROUTE_TTL_SECS - 1), Some("ru"));
        assert_eq!(loaded.fresh_route(10_000 + ROUTE_TTL_SECS), None);
        RouteState::clear(&dir);
        assert_eq!(RouteState::load(&dir).fresh_route(10_000), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
