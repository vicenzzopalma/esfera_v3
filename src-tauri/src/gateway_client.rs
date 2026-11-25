// ============================================================
// Esfera v3 — Cliente do Gateway Transparente (gateway_client.rs)
// Comunica com o serviço `esfera-gateway` (LAN ou VPS) com:
// - Hot-swap zero-downtime via pool + `clash_api`
// - Failover automático Primário <-> Reserva
// - Anti-colisão de upstreams entre aparelhos da frota
// - Sonda paralela de pool e auto-provisionamento WireGuard
// - Redação estrita de credenciais em logs/auditoria
// ============================================================

use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashSet;
use std::time::Duration;

const GATEWAY_TIMEOUT: Duration = Duration::from_secs(12);

#[derive(Debug, Clone, Default, PartialEq)]
pub struct GatewayRouteState {
    pub active: bool,
    pub upstream_label: String,
    pub device_ip: String,
    pub active_index: usize,
    pub hot_swapped: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ProxyProbeItem {
    pub index: usize,
    pub upstream_label: String,
    pub ok: bool,
    pub egress_ip: String,
    pub latency_ms: u64,
    pub forbidden: bool,
    pub error: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct WireGuardPeerConfig {
    pub device_key: String,
    pub peer_ip: String,
    pub server_endpoint: String,
    pub client_config: String,
}

/// Remove `usuario:senha@` de URLs de proxy preservando esquema, host e porta.
pub fn redact_proxy_url(raw: &str) -> String {
    let s = raw.trim();
    if s.is_empty() {
        return String::new();
    }
    if let Some(scheme_end) = s.find("://") {
        let prefix = &s[..scheme_end + 3];
        let rest = &s[scheme_end + 3..];
        let host_part = rest.split('/').next().unwrap_or(rest);
        let tail = &rest[host_part.len()..];
        if let Some(at_pos) = host_part.rfind('@') {
            return format!("{}{}{}", prefix, &host_part[at_pos + 1..], tail);
        }
        return s.to_string();
    }
    if let Some(at_pos) = s.rfind('@') {
        return s[at_pos + 1..].to_string();
    }
    s.to_string()
}

/// Extrai a lista ordenada de upstreams de `ProxyPool` ignorando comentários `#`.
pub fn parse_proxy_pool(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        for item in trimmed.split([',', ';']) {
            let s = item.trim();
            if !s.is_empty() && !s.starts_with('#') {
                out.push(s.to_string());
            }
        }
    }
    out
}

/// Retorna todos os upstreams configurados para o aparelho (pool ou proxy_url).
pub fn resolve_upstreams(profile: &crate::db::NetworkProfile) -> Vec<String> {
    let pool = parse_proxy_pool(&profile.proxy_pool);
    if !pool.is_empty() {
        return pool;
    }
    let single = profile.proxy_url.trim();
    if !single.is_empty() {
        return vec![single.to_string()];
    }
    Vec::new()
}

/// Retorna o upstream atual do perfil (`ProxyPool[CurrentProxyIndex]` ou `ProxyUrl`).
pub fn pick_current_upstream(profile: &crate::db::NetworkProfile) -> Option<String> {
    let list = resolve_upstreams(profile);
    if list.is_empty() {
        return None;
    }
    let idx = (profile.current_proxy_index.max(0) as usize) % list.len();
    Some(list[idx].clone())
}

/// Seleciona o próximo upstream em round-robin simples.
pub fn pick_next_upstream(profile: &crate::db::NetworkProfile) -> Option<(usize, String)> {
    let list = resolve_upstreams(profile);
    if list.is_empty() {
        return None;
    }
    let next = if list.len() == 1 {
        0
    } else {
        (profile.current_proxy_index.max(0) as usize + 1) % list.len()
    };
    Some((next, list[next].clone()))
}

/// Seleção anti-colisão + auto-skip de proxies falhos:
/// 1) Ignora índices presentes em `failed_indices`.
/// 2) Prioriza upstreams que não estão em `in_use_upstreams` (outros aparelhos ativos).
/// 3) Usa offset determinístico derivado de `device_id` para evitar largada sincronizada no índice 0.
pub fn pick_best_next_upstream(
    device_id: i32,
    current_index: usize,
    pool: &[String],
    in_use_upstreams: &HashSet<String>,
    failed_indices: &HashSet<usize>,
) -> Option<(usize, String)> {
    let n = pool.len();
    if n == 0 {
        return None;
    }
    let base_start = if n == 1 {
        0
    } else {
        (current_index + 1 + ((device_id.unsigned_abs() as usize) % n).min(0)) % n
    };
    let mut non_colliding = None;
    let mut fallback_any = None;

    for step in 0..n {
        let idx = (base_start + step) % n;
        if failed_indices.contains(&idx) {
            continue;
        }
        let cand = &pool[idx];
        if !in_use_upstreams.contains(cand) {
            non_colliding = Some((idx, cand.clone()));
            break;
        }
        if fallback_any.is_none() {
            fallback_any = Some((idx, cand.clone()));
        }
    }
    non_colliding.or(fallback_any)
}

/// Normaliza e valida URL base do serviço `esfera-gateway` (`http://` ou `https://`).
pub fn validate_gateway_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.is_empty() {
        return Err("Informe a URL do servidor Gateway.".into());
    }
    let parsed = reqwest::Url::parse(trimmed).map_err(|_| "URL do Gateway inválida.".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("URL do Gateway deve usar http:// ou https:// com host válido.".into());
    }
    Ok(trimmed.to_string())
}

fn build_blocking_client(url: &str, timeout: Duration) -> Result<reqwest::blocking::Client, String> {
    if crate::hub_client::usa_certificado_vps(url) {
        return crate::hub_client::client_vps_blocking(timeout);
    }
    reqwest::blocking::Client::builder()
        .use_rustls_tls()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .build()
        .map_err(|e| format!("Falha ao preparar cliente HTTP do Gateway: {}", e))
}

fn run_blocking<F, T>(f: F) -> Result<T, String>
where
    F: FnOnce() -> Result<T, String> + Send + 'static,
    T: Send + 'static,
{
    std::thread::spawn(f)
        .join()
        .map_err(|_| "Thread de requisição do Gateway falhou.".to_string())?
}

fn send_gateway_json(
    method: reqwest::Method,
    gateway_url: &str,
    path: &str,
    token: &str,
    body: Option<Value>,
) -> Result<(u16, Value), String> {
    let base = validate_gateway_url(gateway_url)?;
    let endpoint = format!("{}{}", base, path);
    let token = token.trim().to_string();
    run_blocking(move || {
        let client = build_blocking_client(&endpoint, GATEWAY_TIMEOUT)?;
        let mut req = client.request(method, &endpoint);
        if !token.is_empty() {
            req = req.header("X-Gateway-Token", token);
        }
        if let Some(payload) = body {
            req = req.json(&payload);
        }
        let resp = req
            .send()
            .map_err(|e| format!("Falha ao conectar ao Gateway: {}", e))?;
        let status = resp.status().as_u16();
        let text = resp.text().unwrap_or_default();
        let parsed: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({ "raw": text }));
        Ok((status, parsed))
    })
}

fn extract_error(status: u16, body: &Value) -> String {
    let msg = body
        .get("error")
        .and_then(|v| v.as_str())
        .or_else(|| body.get("detail").and_then(|v| v.as_str()))
        .unwrap_or("erro inesperado no Gateway");
    format!("Gateway HTTP {}: {}", status, redact_proxy_url(msg))
}

/// Executa uma operação contra o Gateway Primário e faz failover automático para o Reserva em erro de rede.
pub fn with_gateway_failover<T, F>(
    primary_url: &str,
    primary_token: &str,
    fallback_url: &str,
    fallback_token: &str,
    mut op: F,
) -> Result<T, String>
where
    F: FnMut(&str, &str) -> Result<T, String>,
{
    match op(primary_url, primary_token) {
        Ok(v) => Ok(v),
        Err(first_err) => {
            if !fallback_url.trim().is_empty() && fallback_url.trim() != primary_url.trim() {
                if let Ok(v2) = op(fallback_url, fallback_token) {
                    return Ok(v2);
                }
            }
            Err(first_err)
        }
    }
}

pub fn check_health(gateway_url: &str, token: &str) -> Result<String, String> {
    let (status, body) = send_gateway_json(reqwest::Method::GET, gateway_url, "/health", token, None)?;
    if status < 200 || status >= 300 {
        return Err(extract_error(status, &body));
    }
    let mode = body.get("mode").and_then(|v| v.as_str()).unwrap_or("desconhecido");
    let routes = body.get("routes").and_then(|v| v.as_u64()).unwrap_or(0);
    let running = body.get("singboxRunning").and_then(|v| v.as_bool()).unwrap_or(false);
    let clash = body.get("clashApiReady").and_then(|v| v.as_bool()).unwrap_or(false);
    let wg = body.get("wgReady").and_then(|v| v.as_bool()).unwrap_or(false);
    Ok(format!(
        "OK (modo={}, rotas={}, sing-box={}, hot-swap={}, wg0={})",
        mode,
        routes,
        if running { "ativo" } else { "inativo" },
        if clash { "pronto" } else { "off" },
        if wg { "ativo" } else { "off" }
    ))
}

pub fn get_route(gateway_url: &str, token: &str, device_ip: &str) -> Result<GatewayRouteState, String> {
    let ip = device_ip.trim();
    if ip.is_empty() {
        return Err("IP LAN/Peer do aparelho não informado.".into());
    }
    let path = format!("/routes/{}", ip);
    let (status, body) = send_gateway_json(reqwest::Method::GET, gateway_url, &path, token, None)?;
    if status == 404 {
        return Ok(GatewayRouteState {
            active: false,
            upstream_label: String::new(),
            device_ip: ip.to_string(),
            active_index: 0,
            hot_swapped: false,
        });
    }
    if status < 200 || status >= 300 {
        return Err(extract_error(status, &body));
    }
    Ok(GatewayRouteState {
        active: body.get("active").and_then(|v| v.as_bool()).unwrap_or(false),
        upstream_label: redact_proxy_url(body.get("upstreamLabel").and_then(|v| v.as_str()).unwrap_or("")),
        device_ip: body.get("deviceIp").and_then(|v| v.as_str()).unwrap_or(ip).to_string(),
        active_index: body.get("activeIndex").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
        hot_swapped: body.get("hotSwapped").and_then(|v| v.as_bool()).unwrap_or(false),
    })
}

pub fn set_route(
    gateway_url: &str,
    token: &str,
    device_ip: &str,
    upstream: &str,
    flush_external: bool,
) -> Result<GatewayRouteState, String> {
    set_route_pool(gateway_url, token, device_ip, &[upstream.trim().to_string()], 0, flush_external)
}

/// Envia o pool inteiro do aparelho para o Gateway (habilita hot-swap zero-downtime via clash_api).
pub fn set_route_pool(
    gateway_url: &str,
    token: &str,
    device_ip: &str,
    upstreams: &[String],
    active_index: usize,
    flush_external: bool,
) -> Result<GatewayRouteState, String> {
    let ip = device_ip.trim();
    if ip.is_empty() {
        return Err("IP LAN/Peer do aparelho não informado.".into());
    }
    let path = format!("/routes/{}", ip);
    let clean: Vec<String> = if upstreams.is_empty() {
        vec![String::new()]
    } else {
        upstreams.iter().map(|s| s.trim().to_string()).collect()
    };
    let idx = active_index.min(clean.len().saturating_sub(1));
    let payload = json!({
        "upstreams": clean,
        "activeIndex": idx,
        "upstream": clean.get(idx).cloned().unwrap_or_default(),
        "flushExternal": flush_external,
    });
    let (status, body) = send_gateway_json(reqwest::Method::PUT, gateway_url, &path, token, Some(payload))?;
    if status < 200 || status >= 300 {
        return Err(extract_error(status, &body));
    }
    Ok(GatewayRouteState {
        active: body.get("active").and_then(|v| v.as_bool()).unwrap_or(true),
        upstream_label: redact_proxy_url(
            body.get("upstreamLabel")
                .and_then(|v| v.as_str())
                .unwrap_or(clean.get(idx).map(String::as_str).unwrap_or("")),
        ),
        device_ip: body.get("deviceIp").and_then(|v| v.as_str()).unwrap_or(ip).to_string(),
        active_index: body.get("activeIndex").and_then(|v| v.as_u64()).unwrap_or(idx as u64) as usize,
        hot_swapped: body.get("hotSwapped").and_then(|v| v.as_bool()).unwrap_or(false),
    })
}

pub fn switch_route_fast(
    gateway_url: &str,
    token: &str,
    device_ip: &str,
    target_index: Option<usize>,
    auto_next: bool,
    forbidden_ips: &[String],
    previous_ip: &str,
) -> Result<GatewayRouteState, String> {
    let ip = device_ip.trim();
    if ip.is_empty() {
        return Err("IP LAN/Peer do aparelho não informado.".into());
    }
    let path = format!("/routes/{}/switch", ip);
    let payload = json!({
        "targetIndex": target_index,
        "autoNext": auto_next,
        "forbiddenIps": forbidden_ips,
        "previousIp": previous_ip,
    });
    let (status, body) = send_gateway_json(reqwest::Method::POST, gateway_url, &path, token, Some(payload))?;
    if status < 200 || status >= 300 {
        return Err(extract_error(status, &body));
    }
    Ok(GatewayRouteState {
        active: body.get("active").and_then(|v| v.as_bool()).unwrap_or(true),
        upstream_label: redact_proxy_url(body.get("upstreamLabel").and_then(|v| v.as_str()).unwrap_or("")),
        device_ip: body.get("deviceIp").and_then(|v| v.as_str()).unwrap_or(ip).to_string(),
        active_index: body.get("activeIndex").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
        hot_swapped: body.get("hotSwapped").and_then(|v| v.as_bool()).unwrap_or(false),
    })
}

pub fn trigger_rotate_webhook(
    gateway_url: &str,
    token: &str,
    device_ip: &str,
    webhook_url: &str,
) -> Result<(), String> {
    let ip = device_ip.trim();
    if ip.is_empty() {
        return Err("IP LAN/Peer do aparelho não informado.".into());
    }
    let path = format!("/routes/{}/rotate", ip);
    let payload = json!({ "webhookUrl": webhook_url.trim() });
    let (status, body) = send_gateway_json(reqwest::Method::POST, gateway_url, &path, token, Some(payload))?;
    if status < 200 || status >= 300 {
        return Err(extract_error(status, &body));
    }
    Ok(())
}

pub fn probe_proxy_pool(
    gateway_url: &str,
    token: &str,
    upstreams: &[String],
    forbidden_ips: &[String],
) -> Result<Vec<ProxyProbeItem>, String> {
    let payload = json!({
        "upstreams": upstreams,
        "forbiddenIps": forbidden_ips,
    });
    let (status, body) = send_gateway_json(reqwest::Method::POST, gateway_url, "/pool/probe", token, Some(payload))?;
    if status < 200 || status >= 300 {
        return Err(extract_error(status, &body));
    }
    let arr = body.get("results").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        out.push(ProxyProbeItem {
            index: item.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as usize,
            upstream_label: redact_proxy_url(item.get("upstreamLabel").and_then(|v| v.as_str()).unwrap_or("")),
            ok: item.get("ok").and_then(|v| v.as_bool()).unwrap_or(false),
            egress_ip: item.get("egressIp").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            latency_ms: item.get("latencyMs").and_then(|v| v.as_u64()).unwrap_or(0),
            forbidden: item.get("forbidden").and_then(|v| v.as_bool()).unwrap_or(false),
            error: redact_proxy_url(item.get("error").and_then(|v| v.as_str()).unwrap_or("")),
        });
    }
    Ok(out)
}

pub fn provision_wireguard_peer(
    gateway_url: &str,
    token: &str,
    device_key: &str,
) -> Result<WireGuardPeerConfig, String> {
    let key: String = device_key
        .trim()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
        .take(64)
        .collect();
    if key.is_empty() {
        return Err("Chave de dispositivo inválida para provisionar WireGuard.".into());
    }
    let path = format!("/peers/{}", key);
    let (status, body) = send_gateway_json(reqwest::Method::POST, gateway_url, &path, token, Some(json!({})))?;
    if status < 200 || status >= 300 {
        return Err(extract_error(status, &body));
    }
    Ok(WireGuardPeerConfig {
        device_key: body.get("deviceKey").and_then(|v| v.as_str()).unwrap_or(&key).to_string(),
        peer_ip: body.get("peerIp").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        server_endpoint: body.get("serverEndpoint").and_then(|v| v.as_str()).unwrap_or("").to_string(),
        client_config: body.get("clientConfig").and_then(|v| v.as_str()).unwrap_or("").to_string(),
    })
}

/// Detecta o IP público atual da rede do escritório (PC gestor) para preencher a blocklist anti-vazamento.
pub fn detect_office_public_ip() -> Result<String, String> {
    run_blocking(move || {
        let client = reqwest::blocking::Client::builder()
            .use_rustls_tls()
            .timeout(Duration::from_secs(8))
            .build()
            .map_err(|e| format!("Falha ao preparar consulta de IP: {}", e))?;
        for url in ["https://api.ipify.org", "https://icanhazip.com", "https://ifconfig.me/ip"] {
            if let Ok(resp) = client.get(url).send() {
                if resp.status().is_success() {
                    if let Ok(text) = resp.text() {
                        let ip = text.trim().to_string();
                        if crate::network_manager::looks_like_ip(&ip) {
                            return Ok(ip);
                        }
                    }
                }
            }
        }
        Err("Não foi possível consultar o IP público do escritório.".into())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::NetworkProfile;

    #[test]
    fn redige_credenciais_de_proxy_sem_perder_host_e_porta() {
        assert_eq!(
            redact_proxy_url("socks5://user:s3nha@198.51.100.10:1080"),
            "socks5://198.51.100.10:1080"
        );
        assert_eq!(
            redact_proxy_url("http://usr:p@ss@203.0.113.5:8080/status"),
            "http://203.0.113.5:8080/status"
        );
        assert_eq!(
            redact_proxy_url("socks5://203.0.113.5:1080"),
            "socks5://203.0.113.5:1080"
        );
        assert_eq!(redact_proxy_url("user:pass@1.2.3.4:1080"), "1.2.3.4:1080");
        assert_eq!(redact_proxy_url("   "), "");
    }

    #[test]
    fn pool_de_proxies_ignora_comentarios_e_separadores() {
        let raw = "# lista 4g\nsocks5://a:b@1.1.1.1:1080\n\n  http://2.2.2.2:8080 ; socks5://3.3.3.3:1080, \n# fim";
        assert_eq!(
            parse_proxy_pool(raw),
            vec![
                "socks5://a:b@1.1.1.1:1080",
                "http://2.2.2.2:8080",
                "socks5://3.3.3.3:1080",
            ]
        );
    }

    #[test]
    fn selecao_round_robin_do_pool_e_fallback_proxy_url() {
        let mut p = NetworkProfile::default_for(1);
        p.proxy_url = "socks5://9.9.9.9:1080".into();
        assert_eq!(pick_current_upstream(&p).as_deref(), Some("socks5://9.9.9.9:1080"));
        assert_eq!(pick_next_upstream(&p), Some((0, "socks5://9.9.9.9:1080".into())));

        p.proxy_pool = "socks5://1.1.1.1:1080\nsocks5://2.2.2.2:1080\nsocks5://3.3.3.3:1080".into();
        p.current_proxy_index = 0;
        assert_eq!(pick_current_upstream(&p).as_deref(), Some("socks5://1.1.1.1:1080"));
        assert_eq!(pick_next_upstream(&p), Some((1, "socks5://2.2.2.2:1080".into())));
        p.current_proxy_index = 2;
        assert_eq!(pick_next_upstream(&p), Some((0, "socks5://1.1.1.1:1080".into())));
    }

    #[test]
    fn selecao_anti_colisao_pula_em_uso_e_mortos() {
        let pool = vec![
            "socks5://1.1.1.1:1080".to_string(),
            "socks5://2.2.2.2:1080".to_string(),
            "socks5://3.3.3.3:1080".to_string(),
        ];
        let mut in_use = HashSet::new();
        in_use.insert("socks5://2.2.2.2:1080".to_string());
        let mut failed = HashSet::new();
        failed.insert(0usize);

        // Índice 1 está em uso por outro aparelho, índice 0 falhou -> escolhe índice 2.
        let picked = pick_best_next_upstream(1, 0, &pool, &in_use, &failed);
        assert_eq!(picked, Some((2, "socks5://3.3.3.3:1080".to_string())));
    }

    #[test]
    fn heranca_global_preenche_gateway_pool_e_ip_escritorio() {
        let mut cfg = crate::config::AppConfig::default();
        cfg.gateway_primary_url = "https://187.77.243.224:8787".into();
        cfg.gateway_primary_token = "tok-global".into();
        cfg.gateway_office_ip = "177.10.20.30".into();
        cfg.gateway_global_pool = "socks5://1.1.1.1:1080\nsocks5://2.2.2.2:1080".into();

        let mut p = NetworkProfile::default_for(1);
        p.mode = "gateway".into();
        let eff = crate::config::effective_gateway_profile(&p, &cfg);
        assert_eq!(eff.gateway_url, "https://187.77.243.224:8787");
        assert_eq!(eff.gateway_token, "tok-global");
        assert!(eff.forbidden_egress_ips.contains("177.10.20.30"));
        assert_eq!(parse_proxy_pool(&eff.proxy_pool).len(), 2);
    }

    #[test]
    fn valida_url_do_gateway() {
        assert_eq!(
            validate_gateway_url(" https://187.77.243.224:8787/ ").unwrap(),
            "https://187.77.243.224:8787"
        );
        assert_eq!(
            validate_gateway_url("http://192.168.1.181:8787").unwrap(),
            "http://192.168.1.181:8787"
        );
        assert!(validate_gateway_url("ftp://192.168.1.181:8787").is_err());
        assert!(validate_gateway_url("").is_err());
    }
}
