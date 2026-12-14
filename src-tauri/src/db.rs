

// ============================================================
// Esfera v3 — Camada de Banco de Dados (SQLite Local)
// Mapeamento 1:1 das tabelas ESF_* do Esfera v2
// Fase 1: WAL, Soft Delete, 4 tabelas novas, Hash SHA-256
// ============================================================

use rusqlite::{params, Connection, OptionalExtension, Result, Transaction};
use std::sync::Mutex;
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use serde::{Deserialize, Serialize};
use sha2::{Sha256, Digest};
use std::time::Duration;

// ============================================================
// STRUCTS
// ============================================================

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Company {
    pub id: i32,
    pub name: String,
    pub device_limit: i32,
    pub user_limit: i32,
    pub device_count: i32,
    pub user_count: i32,
    pub is_active: bool,
    pub status: String,
    pub created_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct User {
    pub id: i32,
    pub username: String,
    pub display_name: String,
    pub role: String,
    pub company_id: Option<i32>,
    pub is_active: bool,
}

const REPLY_SAMPLE: usize = 30;
const REPLY_WAIT_HOURS: i64 = 2;
const REPLY_SLOW_PERCENT: i64 = 5;

/// Fontes do número de um WhatsApp (`ESF_WaIdentity.Source`), da menos para a mais confiável.
/// Só `cadastro` (o número digitado no chip, `ESF_Chip`) não é detecção automática.
const WA_IDENTITY_SOURCES: [&str; 4] = ["cadastro", "veritas", "perfil", "notificacao"];

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkChipStatus { pub chip_id: i32, pub device_id: i32, pub device_name: String, pub reply_rate: Option<f64>, pub sample: usize, pub state: String, pub reason: String, pub cooldown_seconds: u64 }
/// `attempts_*` são as tentativas que o teto conta (cada parte extra soma uma); `sent_*`, só as enviadas.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkStatus { pub hourly: i64, pub daily: i64, pub sent_last_hour: i64, pub sent_today: i64, pub attempts_last_hour: i64, pub attempts_today: i64, pub wait_seconds: u64, pub chips: Vec<NetworkChipStatus> }

/// Ritmo do disparo guardado em ESF_DispatchPace. `typing_scale_pct` multiplica cada intervalo entre teclas
/// do modelo humano (100 = original, 73 ≈ 259 → 190 ms por letra), mantendo a variação entre teclas.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DispatchPace {
    pub typing_scale_pct: i64,
    pub break_every: i64,
    pub break_min_sec: i64,
    pub break_max_sec: i64,
    pub start_spacing_min_sec: i64,
    pub start_spacing_max_sec: i64,
}

impl DispatchPace {
    /// Trava valores absurdos: digitação entre 50% e 150% do modelo, descanso a cada 1 a 100 envios,
    /// faixas sempre com mínimo <= máximo.
    pub fn sane(self) -> Self {
        let break_min = self.break_min_sec.clamp(0, 3600);
        let spacing_min = self.start_spacing_min_sec.clamp(0, 120);
        DispatchPace {
            typing_scale_pct: self.typing_scale_pct.clamp(50, 150),
            break_every: self.break_every.clamp(1, 100),
            break_min_sec: break_min,
            break_max_sec: self.break_max_sec.clamp(break_min, 3600),
            start_spacing_min_sec: spacing_min,
            start_spacing_max_sec: self.start_spacing_max_sec.clamp(spacing_min, 120),
        }
    }
}

/// Ritmo real de uma campanha: envios confirmados de cada aparelho na última hora, por hora de
/// trabalho dele; `per_hour` soma só os aparelhos ativos (tentativa nos últimos 15 min).
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceSendRate { pub device_id: i32, pub sent: i64, pub per_hour: f64, pub active: bool }

/// Último envio confirmado de um aparelho numa campanha (painel da Régua Ao Vivo).
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceLastSent { pub device_id: i32, pub last_sent_at: i64, pub total_sent: i64 }

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct CampaignSendRate { pub per_hour: f64, pub active_devices: usize, pub devices: Vec<DeviceSendRate> }

const RATE_WINDOW_SECS: i64 = 3600;
const RATE_ACTIVE_SECS: i64 = 900;
/// Aparelho que começou há pouco: a conta usa no mínimo 15 min, para 2 envios em 3 min não virarem 40/h.
const RATE_MIN_SPAN_SECS: i64 = 900;

/// `rows`: (aparelho, segundos desde a época da tentativa, enviada?) da última hora, de uma campanha.
pub(crate) fn campaign_send_rate_from(rows: &[(i32, i64, bool)], now: i64) -> CampaignSendRate {
    let mut by_device: std::collections::BTreeMap<i32, (i64, i64, i64)> = std::collections::BTreeMap::new();
    for &(device, at, sent) in rows.iter().filter(|r| r.1 > now - RATE_WINDOW_SECS && r.1 <= now) {
        let entry = by_device.entry(device).or_insert((0, at, at));
        if sent { entry.0 += 1; }
        entry.1 = entry.1.min(at);
        entry.2 = entry.2.max(at);
    }
    let devices: Vec<DeviceSendRate> = by_device.into_iter().map(|(device_id, (sent, first, last))| {
        let span = (now - first).clamp(RATE_MIN_SPAN_SECS, RATE_WINDOW_SECS);
        DeviceSendRate { device_id, sent, per_hour: sent as f64 * 3600.0 / span as f64, active: now - last <= RATE_ACTIVE_SECS }
    }).collect();
    let active: Vec<&DeviceSendRate> = devices.iter().filter(|d| d.active).collect();
    CampaignSendRate { per_hour: active.iter().map(|d| d.per_hour).sum(), active_devices: active.len(), devices }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NetworkProfile {
    pub device_id: i32,
    pub mode: String,
    pub proxy_url: String,
    pub allowed_egress_ips: String,
    pub batch_size: i32,
    pub status: String,
    pub pause_reason: String,
    pub vpn_package: String,
    pub vpn_tunnel: String,
    pub lockdown: bool,
    pub last_egress_ip: String,
    pub last_egress_at: String,
    pub last_egress_result: String,
    pub consecutive_failures: i64,
    pub proxy_pool: String,
    pub current_proxy_index: i32,
    pub gateway_url: String,
    pub gateway_token: String,
    pub device_lan_ip: String,
    pub rotate_webhook_url: String,
    pub rotation_policy: String,
    pub forbidden_egress_ips: String,
}

/// Parâmetros editáveis do perfil de rede do aparelho.
#[derive(Debug, Clone)]
pub struct NetworkProfileInput<'a> {
    pub mode: &'a str,
    pub proxy_url: &'a str,
    pub allowed_egress_ips: &'a str,
    pub batch_size: i32,
    pub vpn_package: &'a str,
    pub vpn_tunnel: &'a str,
    pub lockdown: bool,
    pub proxy_pool: &'a str,
    pub gateway_url: &'a str,
    pub gateway_token: &'a str,
    pub device_lan_ip: &'a str,
    pub rotate_webhook_url: &'a str,
    pub rotation_policy: &'a str,
    pub forbidden_egress_ips: &'a str,
}

/// Lote de auditoria: a verificação de rota acontece a cada 10 envios CONFIRMADOS nos modos legados.
pub const DEFAULT_BATCH_SIZE: i32 = 10;
/// Lote padrão do modo gateway: troca automática de IP a cada 5 envios confirmados.
pub const DEFAULT_GATEWAY_BATCH_SIZE: i32 = 5;
/// Pacote padrão do app WireGuard (open source) usado no modo always-on.
pub const DEFAULT_VPN_PACKAGE: &str = "com.wireguard.android";

impl NetworkProfile {
    pub fn default_for(device_id: i32) -> Self {
        Self { device_id, mode: "direto".into(), proxy_url: String::new(),
            allowed_egress_ips: String::new(), batch_size: DEFAULT_BATCH_SIZE,
            status: "ativo".into(), pause_reason: String::new(),
            vpn_package: DEFAULT_VPN_PACKAGE.into(), vpn_tunnel: String::new(), lockdown: true,
            last_egress_ip: String::new(), last_egress_at: String::new(), last_egress_result: String::new(),
            consecutive_failures: 0,
            proxy_pool: String::new(), current_proxy_index: 0,
            gateway_url: String::new(), gateway_token: String::new(),
            device_lan_ip: String::new(), rotate_webhook_url: String::new(),
            rotation_policy: "manual".into(), forbidden_egress_ips: String::new() }
    }
    /// O isolamento exige uma rota própria configurada; 'direto' (ou vazio) usa o portão compartilhado.
    pub fn is_isolated(&self) -> bool {
        matches!(self.mode.as_str(), "wireguard" | "gateway" | "socks5")
    }
    /// Roteamento transparente fora do Android (gateway LAN ou VPS WireGuard).
    pub fn uses_gateway(&self) -> bool {
        self.mode == "gateway"
    }
    /// Só o modo VPN captura todo o tráfego do Android. O SOCKS5 depende de o app honrar
    /// o proxy do sistema — o WhatsApp não honra —, então ele nunca é tratado como prova de rota.
    pub fn captures_all_traffic(&self) -> bool {
        self.mode == "wireguard"
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EgressCheckRow {
    pub check_id: i64,
    pub checked_at: String,
    pub observed_ip: String,
    pub expected_ips: String,
    pub mode: String,
    pub applied_route: String,
    /// Em que momento a verificação rodou: 'pre_lote', 'fim_lote', 'manual' ou 'rotacao'.
    pub phase: String,
    pub result: String,
    pub detail: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FleetDeviceNetworkSummary {
    pub device_id: i32,
    pub mode: String,
    pub status: String,
    pub pause_reason: String,
    pub last_egress_ip: String,
    pub last_egress_result: String,
    pub batch_confirmed: i64,
    pub batch_target: i32,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SendBatchRow {
    pub batch_id: i64,
    pub started_at: String,
    pub closed_at: String,
    pub confirmed: i64,
    pub failed: i64,
    pub uncertain: i64,
    pub egress_ip: String,
    pub verification: String,
    pub company_id: i32,
}

const REPLY_REASON_SLOW: &str = "Ritmo reduzido por poucas respostas";
const REPLY_REASON_NONE_YET: &str = "Nenhuma resposta captada ainda neste aparelho; confira se as notificações do WhatsApp chegam ao celular";
const REPLY_REASON_UNAVAILABLE: &str = "Taxa de resposta indisponível neste aparelho";

/// Freio por resposta: (estado, motivo). Disponível = leitura de notificações ativa no aparelho.
/// Aparelho que nunca captou resposta, com a amostra cheia, só reduz o ritmo (sem pausa): pode ser
/// notificação que não chega ao celular. Com respostas já captadas valem os limiares normais.
fn reply_state(available: bool, ever_replied: bool, sample: usize, replies: usize) -> (&'static str, &'static str) {
    if !available { ("indisponivel", REPLY_REASON_UNAVAILABLE) }
    else if sample < REPLY_SAMPLE { ("normal", "") }
    else if !ever_replied { ("reduzido", REPLY_REASON_NONE_YET) }
    // Sem pausa por poucas respostas (decisão do dono, 05/11): no máximo reduz o ritmo.
    else if (replies as i64) * 100 < (sample as i64) * REPLY_SLOW_PERCENT { ("reduzido", REPLY_REASON_SLOW) }
    else { ("normal", "") }
}

/// Data/hora UTC no formato de `datetime('now')`, usado em CreatedAt.
fn sql_utc(t: chrono::DateTime<chrono::Utc>) -> String {
    t.format("%Y-%m-%d %H:%M:%S").to_string()
}

/// Início do dia local e do dia seguinte (relógio do Windows, Brasília), em UTC. O teto da rede e o
/// limite diário do chip contam o dia pelo mesmo critério da janela de envio (`chrono::Local`).
fn local_day_bounds(now: chrono::DateTime<chrono::Utc>) -> (chrono::DateTime<chrono::Utc>, chrono::DateTime<chrono::Utc>) {
    use chrono::{Local, Offset, TimeZone};
    let local = now.with_timezone(&Local);
    let offset = chrono::TimeDelta::try_seconds(local.offset().fix().local_minus_utc() as i64).unwrap_or_default();
    let start = |date: chrono::NaiveDate| {
        // Meia-noite inexistente (horário de verão) cai no primeiro horário válido do dia.
        (0..3).find_map(|h| Local.from_local_datetime(&date.and_hms_opt(h, 0, 0)?).earliest())
            .map(|t| t.with_timezone(&chrono::Utc))
            .unwrap_or_else(|| (date.and_time(chrono::NaiveTime::MIN) - offset).and_utc())
    };
    let today = local.date_naive();
    (start(today), start(today.succ_opt().unwrap_or(today)))
}

/// Espera até caber `required` tentativas: (tentativas na hora, no dia, espera da hora, espera do dia).
fn network_wait(hourly: i64, daily: i64, usage: (i64, i64, i64, i64), required: i64) -> u64 {
    let (hour_count, day_count, hour_wait, day_wait) = usage;
    (if hour_count.saturating_add(required) > hourly { hour_wait } else { 0 })
        .max(if day_count.saturating_add(required) > daily { day_wait } else { 0 }) as u64
}

/// Segundos de descanso restantes do chip (0 = livre). A subconsulta garante uma linha: o chip
/// que nunca descansou não tem linha em ESF_ChipCooldown (sem ela a consulta falhava).
const CHIP_COOLDOWN_SQL: &str = "SELECT coalesce((SELECT max(0, CAST(strftime('%s',NextAt) AS INTEGER)-CAST(strftime('%s','now') AS INTEGER)) FROM ESF_ChipCooldown WHERE ChipId=?1),0)";

/// Zera o freio de falhas e SAIR do chip: passam a contar só as tentativas feitas daqui em diante.
const CHIP_BRAKE_RESET_SQL: &str = "INSERT INTO ESF_ChipBrakeReset(ChipId,AfterAttemptId)
     VALUES (?1, coalesce((SELECT max(AttemptId) FROM ESF_ChipAttempt WHERE ChipId=?1),0))
     ON CONFLICT(ChipId) DO UPDATE SET AfterAttemptId=excluded.AfterAttemptId";

/// Descanso do freio de falhas pela vez no dia: 30, 60 e 120 min; da 4ª em diante, até o dia
/// seguinte (meia-noite local, pelo mesmo critério do limite diário do chip).
fn brake_rest_secs(count: u32, now: chrono::DateTime<chrono::Utc>) -> u64 {
    match count {
        0 | 1 => 30 * 60,
        2 => 60 * 60,
        3 => 120 * 60,
        _ => (local_day_bounds(now).1 - now).num_seconds().max(1) as u64,
    }
}

/// IP que identifica um único aparelho na rede local (Wi-Fi). Loopback (túnel / `adb reverse`)
/// e vazio são compartilhados por vários aparelhos e nunca servem para desvincular ninguém.
pub(crate) fn lan_ip_of(addr_or_ip: &str) -> String {
    let raw = addr_or_ip.trim();
    let host = match raw.rsplit_once(':') {
        Some((h, p)) if raw.contains('.') && p.parse::<u16>().is_ok() => h,
        _ => raw,
    };
    match host.parse::<std::net::Ipv4Addr>() {
        Ok(ip) if !ip.is_loopback() && !ip.is_unspecified() => ip.to_string(),
        _ => String::new(),
    }
}

/// Item #40: o endereço `ip:porta` (e o IP) passa a ser SÓ do aparelho de ID físico confirmado.
/// Qualquer OUTRO cadastro que ainda apontava para o mesmo endereço/IP perde o vínculo velho
/// (DHCP entregou o IP a outro celular) e fica offline sem bateria. Devolve quantos foram soltos.
pub(crate) fn release_address_conflicts(conn: &Connection, keep_rowids: &[i64], adb_address: &str, ip: &str) -> rusqlite::Result<usize> {
    let addr = adb_address.trim();
    let lan_ip = { let from_ip = lan_ip_of(ip); if from_ip.is_empty() { lan_ip_of(addr) } else { from_ip } };
    if addr.is_empty() && lan_ip.is_empty() { return Ok(0); }
    let keep = if keep_rowids.is_empty() { "-1".to_string() } else { keep_rowids.iter().map(|r| r.to_string()).collect::<Vec<_>>().join(",") };
    let lan_addr_prefix = if lan_ip.is_empty() { String::new() } else { format!("{}:", lan_ip) };
    let sql = format!(
        "UPDATE ESF_Device SET
            CurrentAdbAddress = CASE WHEN (?1 != '' AND CurrentAdbAddress = ?1) OR (?3 != '' AND substr(CurrentAdbAddress, 1, length(?3)) = ?3) THEN NULL ELSE CurrentAdbAddress END,
            DeviceIp = CASE WHEN ?2 != '' AND DeviceIp = ?2 THEN '' ELSE DeviceIp END,
            Status = 'offline',
            BatteryLevel = 0
         WHERE rowid NOT IN ({keep})
           AND ((?1 != '' AND (CurrentAdbAddress = ?1 OR AdbDeviceId = ?1))
                OR (?2 != '' AND DeviceIp = ?2)
                OR (?3 != '' AND substr(CurrentAdbAddress, 1, length(?3)) = ?3))"
    );
    conn.execute(&sql, params![addr, lan_ip, lan_addr_prefix])
}

fn rowids_of_identity(conn: &Connection, esfera_id: &str) -> rusqlite::Result<Vec<i64>> {
    let mut stmt = conn.prepare("SELECT rowid FROM ESF_Device WHERE EsferaDeviceId IS NOT NULL AND UPPER(EsferaDeviceId) = UPPER(?1)")?;
    let rows = stmt.query_map(params![esfera_id.trim()], |r| r.get::<_, i64>(0))?;
    rows.collect()
}

/// Descanso do freio em curso do chip em `now` (não encerrado e com o prazo no futuro).
fn active_brake_rest(conn: &Connection, chip_id: i32, now: chrono::DateTime<chrono::Utc>) -> rusqlite::Result<Option<BrakeRest>> {
    let row: Option<(u32, String)> = conn.query_row(
        "SELECT Count,UntilAt FROM ESF_ChipBrakeRest WHERE ChipId=?1 AND Released=0 AND UntilAt>?2 ORDER BY UntilAt DESC LIMIT 1",
        params![chip_id, sql_utc(now)], |r| Ok((r.get(0)?, r.get(1)?))).optional()?;
    Ok(row.map(|(count, until)| {
        let until = chrono::NaiveDateTime::parse_from_str(&until, "%Y-%m-%d %H:%M:%S").map(|t| t.and_utc()).unwrap_or(now);
        BrakeRest { count, seconds: (until - now).num_seconds().max(1) as u64 }
    }))
}

/// Limite do chip por variável de ambiente (do chip ou geral); sem valor válido, o padrão.
fn chip_config(chip_id: i32, suffix: &str, default: i64) -> i64 {
    std::env::var(format!("ESFERA_CHIP_{}_{}", chip_id, suffix)).ok()
        .or_else(|| std::env::var(format!("ESFERA_CHIP_{}", suffix)).ok())
        .and_then(|v| v.parse::<i64>().ok()).filter(|v| *v > 0).unwrap_or(default)
}

/// Limites do chip em `now`: (por hora, do dia com aquecimento, segundos até caber mais uma
/// tentativa; 0 = livre). A hora libera quando a tentativa mais antiga da última hora sai da
/// janela; o dia, na meia-noite local, pelo mesmo critério do teto da rede.
fn chip_limit_at(conn: &Connection, chip: &Chip, now: chrono::DateTime<chrono::Utc>) -> std::result::Result<(i64, i64, u64), String> {
    // 19/11/2026: triplicado (era 10/h e 60/dia) depois da digitação tecla a tecla mais rápida.
    let hour_limit = chip_config(chip.id, "HOURLY_LIMIT", 30);
    let day_limit = chip_config(chip.id, "DAILY_LIMIT", 180);
    let (day_start, next_day) = local_day_bounds(now);
    let (hour, day, hour_wait): (i64, i64, i64) = conn.query_row(
        // Só envios (e o que está em andamento) ocupam o limite: número que falhou não conta,
        // mesmo critério do teto da rede.
        "SELECT (SELECT count(*) FROM ESF_ChipAttempt WHERE ChipId=?1 AND Outcome IN ('enviado','iniciado') AND CreatedAt >= ?2),
                (SELECT count(*) FROM ESF_ChipAttempt WHERE ChipId=?1 AND Outcome IN ('enviado','iniciado') AND CreatedAt >= ?3),
                coalesce((SELECT max(1, CAST(strftime('%s',min(CreatedAt)) AS INTEGER)+3601-CAST(strftime('%s',?4) AS INTEGER)) FROM ESF_ChipAttempt WHERE ChipId=?1 AND Outcome IN ('enviado','iniciado') AND CreatedAt >= ?2),3600)",
        params![chip.id, sql_utc(now - chrono::TimeDelta::hours(1)), sql_utc(day_start), sql_utc(now)],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(|e| e.to_string())?;
    // Sem rampa de aquecimento: os números vêm do CRM do VERITAS e já estão aquecidos.
    let warm_limit = day_limit;
    let hour_wait = if hour >= hour_limit { hour_wait.max(1) as u64 } else { 0 };
    let day_wait = if day >= warm_limit { (next_day - now).num_seconds().max(1) as u64 } else { 0 };
    Ok((hour_limit, warm_limit, hour_wait.max(day_wait)))
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub id: i32,
    pub serial: String,
    pub name: String,
    pub brand: String,
    pub model: String,
    pub ip: String,
    pub port: i32,
    pub status: String,
    pub battery: i32,
    pub company_id: i32,
    pub device_number: i32,
    pub sector: String,
    pub esfera_device_id: Option<String>,
    pub current_adb_address: Option<String>,
    pub last_seen_utc: Option<String>,
    /// true quando o device está acessível via Túnel Reverso (conexão iniciada pelo celular),
    /// e não por um endpoint ADB direto (IP:porta volátil). Usado para priorizar rota e UI.
    pub via_tunnel: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Campaign {
    pub id: i32,
    pub name: String,
    pub greeting: String,
    pub message: String,
    pub closing: String,
    pub delay_min: i32,
    pub delay_max: i32,
    pub use_spintax: bool,
    #[serde(alias = "useAI")]
    pub use_ai: bool,
    pub ai_model: String,
    #[serde(default)]
    pub ai_provider: String,
    pub ai_prompt: String,
    #[serde(default)]
    pub device_ids: Vec<String>,
    #[serde(default)]
    pub return_number: String,
    pub status: String,
    pub contacts_count: i32,
    pub sent_count: i32,
    pub failed_count: i32,
    pub company_id: i32,
    pub updated_at: String,
    /// Motivo da pausa automática (TRAVA, conta restrita, link, partes demais...), com o aparelho
    /// quando houver. Some ao iniciar de novo; ausente quando a pausa não foi do sistema.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_reason: Option<String>,
}

/// Publicação explícita de autorizações de retorno; nunca usa a lista geral de conectados.
#[derive(Debug, Serialize)]
pub struct VeritasDispatchSnapshot {
    pub schema: i32,
    pub empresas: Vec<i32>,
    pub atualizado_em: i64,
    pub telefones: Vec<String>,
    pub vinculos: Vec<VeritasDispatchLink>,
}

#[derive(Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct VeritasDispatchLink {
    pub empresa_id: i32,
    pub campanha_id: i32,
    pub numero_disparo: String,
    pub telefone: String,
    pub enviado_em: i64,
}

fn normalize_brazil_phone(raw: &str) -> Option<String> {
    let digits: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    let digits = if matches!(digits.len(), 10 | 11) { format!("55{}", digits) } else { digits };
    (matches!(digits.len(), 12 | 13) && digits.starts_with("55") && digits.as_bytes()[2] != b'0').then_some(digits)
}

pub(crate) fn same_dispatch_number(a: &str, b: &str) -> bool {
    let (Some(a), Some(b)) = (normalize_brazil_phone(a), normalize_brazil_phone(b)) else { return false };
    if a == b { return true; }
    let (long, short) = if a.len() > b.len() { (&a, &b) } else { (&b, &a) };
    long.len() == 13 && short.len() == 12 && long.as_bytes()[4] == b'9'
        && format!("{}{}", &long[..4], &long[5..]) == *short
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AutomationRule {
    pub id: i32,
    pub name: String,
    pub keyword: String,
    pub response: String,
    pub active: bool,
    pub triggered_count: i32,
    pub company_id: i32,
    pub trigger_type: String,
    pub action_type: String,
    pub trigger_config: String,
    pub action_config: String,
    pub sector: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AuditLog {
    pub id: i32,
    pub timestamp: String,
    pub log_type: String,
    pub source: String,
    pub message: String,
    pub company_id: i32,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Chip {
    pub id: i32,
    pub device_id: i32,
    pub phone_number: String,
    pub chip_name: String,
    pub status: String,
    pub restricted_until: Option<String>,
    pub created_at: String,
}

/// Descanso do aparelho pelo freio de falhas: vez no dia local (1, 2, 3, 4+) e segundos que faltam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrakeRest {
    pub count: u32,
    pub seconds: u64,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Contact {
    pub id: i32,
    pub campaign_id: i32,
    pub contact_name: String,
    pub phone: String,
    pub status: String,
    pub sent_at: Option<String>,
    /// Colunas extras da planilha (nome original da coluna -> valor), para os marcadores do corpo.
    #[serde(default)]
    pub extra_fields: std::collections::HashMap<String, String>,
}

/// Lê o JSON de colunas extras; vazio, NULL ou inválido vira mapa vazio.
fn parse_extra_fields(json: Option<String>) -> std::collections::HashMap<String, String> {
    json.and_then(|j| serde_json::from_str(&j).ok()).unwrap_or_default()
}

/// Linha do relatório de enviados (planilha).
#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SentReportRow {
    pub name: String,
    pub phone: String,
    pub document: String,
    pub message: String,
    pub sent_at: Option<String>,
    /// "Enviado", "Recusou (pediu SAIR)" ou "Recusou antes do envio".
    pub situation: String,
    pub refused_at: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DevicePackage {
    pub device_id: i32,
    pub package_name: String,
    pub status: String,
    pub updated_at: String,
}

// --- Novos structs Fase 1 ---

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SentHistory {
    pub phone: String,
    pub campaign_id: i32,
    pub sent_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DeviceStatus {
    pub device_id: String,
    pub package_name: String,
    pub campaign_id: i32,
    pub status: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DevicePrefs {
    pub device_id: String,
    pub campaign_id: i32,
    pub preferred_package: String,
    pub unlock_pin: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct AiConfig {
    #[serde(alias = "company_id")]
    pub company_id: i32,
    pub provider: String,
    pub model: String,
    pub temperature: f64,
    #[serde(alias = "system_prompt")]
    pub system_prompt: String,
    #[serde(alias = "api_key")]
    pub api_key: String,
    pub endpoint: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Permission {
    pub user_id: i32,
    pub permission_key: String,
    pub enabled: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SectorPermission {
    pub user_id: i32,
    pub sector: String,
    pub can_view: bool,
    pub can_configure: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAssignment {
    pub assignment_id: i32,
    pub adb_device_id: String,
    pub user_id: i32,
    pub created_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DeviceAssignmentInfo {
    pub assignment_id: i32,
    pub adb_device_id: String,
    pub user_id: i32,
    pub user_name: Option<String>,
    pub user_display_name: Option<String>,
    pub device_name: Option<String>,
    pub device_number: Option<i32>,
    pub model: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DevicePermissionRequest {
    pub request_id: i32,
    pub adb_device_id: String,
    pub user_id: i32,
    pub user_name: Option<String>,
    pub user_display_name: Option<String>,
    pub status: String,
    pub requested_reason: Option<String>,
    pub requested_at: String,
    pub approved_by: Option<i32>,
    pub approved_by_name: Option<String>,
    pub approved_at: Option<String>,
    pub ended_at: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct DeviceWithActiveUser {
    pub id: i32,
    pub serial: String,
    pub name: String,
    pub brand: String,
    pub model: String,
    pub ip: String,
    pub port: i32,
    pub status: String,
    pub battery: i32,
    pub company_id: i32,
    pub device_number: i32,
    pub sector: String,
    pub esfera_device_id: Option<String>,
    pub current_adb_address: Option<String>,
    pub last_seen_utc: Option<String>,
    pub via_tunnel: bool,
    pub active_user_id: Option<i32>,
    pub active_user_name: Option<String>,
    pub active_user_display_name: Option<String>,
    pub permission_request_id: Option<i32>,
    pub assigned_user_id: Option<i32>,
    pub assigned_user_name: Option<String>,
}

/// Resultado da gravação durável de um pedido de descadastro recebido por API.
#[derive(Debug, Clone)]
pub struct OptOutRecordOutcome {
    /// "recorded" (gravado agora) ou "duplicate" (EventId já conhecido; nada mudou).
    pub status: &'static str,
    pub phone_key: String,
    pub suppressed: usize,
    /// Em duplicata: se o evento já gravado pertence à mesma empresa do pedido atual.
    pub same_company: bool,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OptOutReview {
    pub id: i32,
    pub company_id: i32,
    pub title: String,
    pub text: String,
    pub device: String,
    pub status: String,
    pub resolved_phone: Option<String>,
    pub resolved_by: Option<String>,
    pub resolved_at: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct OptOutAuditEntry {
    pub id: i32,
    pub company_id: i32,
    pub phone: String,
    pub action: String,
    pub actor_name: String,
    pub actor_role: String,
    pub detail: String,
    pub created_at: String,
}

// ============================================================
// DATABASE TRANSACTION RAII
// ============================================================

pub struct DatabaseTransaction<'a> {
    tx: Option<Transaction<'a>>,
    #[allow(dead_code)]
    conn: &'a Connection,
}

impl<'a> DatabaseTransaction<'a> {
    pub fn new(_db: &'a Database) -> Result<Self> {
        Err(rusqlite::Error::InvalidParameterName("DatabaseTransaction requires pool refactor".into()))
    }

    pub fn commit(mut self) -> Result<()> {
        if let Some(tx) = self.tx.take() {
            tx.commit()?;
        }
        Ok(())
    }

    pub fn execute(&self, sql: &str, params: impl rusqlite::Params) -> Result<usize> {
        if let Some(ref tx) = self.tx {
            tx.execute(sql, params)
        } else {
            Err(rusqlite::Error::ExecuteReturnedResults)
        }
    }
}

impl<'a> Drop for DatabaseTransaction<'a> {
    fn drop(&mut self) {
        if let Some(tx) = self.tx.take() {
            let _ = tx.rollback();
        }
    }
}

// ============================================================
// HASH SHA-256
// ============================================================

pub fn hash_password(password: &str) -> String {
    let salt = "esfera_v3_salt_2026";
    let mut hasher = Sha256::new();
    hasher.update(format!("{}:{}", salt, password).as_bytes());
    let result = hasher.finalize();
    hex::encode(result)
}

/// Verifica senha APENAS via hash SHA-256 com salt.
/// NUNCA aceita o plaintext igual ao hash (elimina o fallback inseguro).
pub fn verify_password(password: &str, hash: &str) -> bool {
    if hash.is_empty() || password.is_empty() {
        return false;
    }
    hash_password(password) == hash
}

// ============================================================
// DATABASE
// ============================================================

pub struct Database {
    pool: Pool<SqliteConnectionManager>,
    cached: Mutex<Option<r2d2::PooledConnection<SqliteConnectionManager>>>,
    write_queue: Mutex<Option<std::sync::Arc<crate::write_queue::WriteQueue>>>,
}

// Wrapper para MutexGuard que implementa Deref<Target=Connection>
pub struct ConnGuard<'a>(std::sync::MutexGuard<'a, Option<r2d2::PooledConnection<SqliteConnectionManager>>>);

impl<'a> std::ops::Deref for ConnGuard<'a> {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.0.as_ref().unwrap()
    }
}

fn db_log(msg: &str) {
    use std::io::Write;
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open("D:/Novo/Esfera v3/esfera_runtime_debug.log") {
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        let _ = writeln!(f, "[{}] DB: {}", ts, msg);
    }
}

impl Database {
    pub fn init(db_path: &str) -> Result<Self> {
        db_log(&format!("Iniciando DB em path: {}", db_path));
        if let Some(parent) = std::path::Path::new(db_path).parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let manager = SqliteConnectionManager::file(db_path).with_init(|conn| {
            let _ = conn.execute_batch(
                "PRAGMA busy_timeout=10000;
                 PRAGMA synchronous=NORMAL;
                 PRAGMA foreign_keys=ON;"
            );
            Ok(())
        });
        db_log("Criando pool de conexões SQLite");
        let pool = match Pool::builder().max_size(16).min_idle(Some(0)).build(manager) {
            Ok(p) => p,
            Err(e) => {
                db_log(&format!("FATAL: Falha ao construir r2d2 pool: {:?}", e));
                return Err(rusqlite::Error::ToSqlConversionFailure(Box::new(e)));
            }
        };
        db_log("Pool criado com sucesso. Obtendo conexão para WAL...");
        match pool.get() {
            Ok(conn) => {
                db_log("Conexão obtida. Executando PRAGMA journal_mode=WAL...");
                match conn.execute_batch("PRAGMA journal_mode=WAL;") {
                    Ok(_) => db_log("WAL aplicado com sucesso."),
                    Err(e) => db_log(&format!("Erro ao aplicar WAL: {:?}", e)),
                }
            }
            Err(e) => {
                db_log(&format!("Erro ao obter conexão do pool: {:?}", e));
            }
        }
        db_log("PRAGMAs aplicados.");

        let db = Database {
            pool,
            cached: Mutex::new(None),
            write_queue: Mutex::new(None),
        };
        db_log("Criando tabelas...");
        db.create_tables()?;
        db_log("Migrando tabelas...");
        db.migrate_existing_tables()?;
        db_log("Seeding data...");
        db.seed_data()?;
        db_log("Auditando e curando identidades nativas de dispositivos...");
        db.audit_and_heal_device_identities()?;
        db_log("DB init concluído com SUCESSO!");
        Ok(db)
    }

    fn conn(&self) -> ConnGuard<'_> {
        let mut guard = match self.cached.lock() {
            Ok(g) => g,
            Err(e) => {
                // Mutex envenenada — tenta recuperar os dados
                db_log(&format!("AVISO CRITICO: db conn mutex envenenada, tentando recuperar: {:?}", e));
                e.into_inner()
            }
        };
        if guard.is_none() {
            // Tenta obter do pool com retry (até 3x) para não crashar em picos de contenção
            let mut attempts = 0;
            loop {
                match self.pool.get() {
                    Ok(c) => { *guard = Some(c); break; }
                    Err(e) => {
                        attempts += 1;
                        db_log(&format!("AVISO: r2d2 pool.get() falhou (tentativa {}/3): {:?}", attempts, e));
                        if attempts >= 3 {
                            panic!("r2d2 pool exhausted após 3 tentativas (max_size=8)");
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50 * attempts));
                    }
                }
            }
        }
        ConnGuard(guard)
    }

    /// Obtém uma conexão dedicada do pool (usada pela thread única de escrita)
    pub(crate) fn pooled_conn(&self) -> Result<r2d2::PooledConnection<SqliteConnectionManager>> {
        self.pool.get().map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))
    }

    /// Executa uma operação com retry em caso de SQLITE_BUSY (contenção de escrita WAL),
    /// aplicando exponential backoff com desvio estocástico (jitter).
    pub(crate) fn with_busy_retry<T>(f: impl Fn() -> rusqlite::Result<T>) -> rusqlite::Result<T> {
        let mut attempt = 0u32;
        loop {
            match f() {
                Ok(v) => return Ok(v),
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if err.code == rusqlite::ErrorCode::DatabaseBusy =>
                {
                    attempt += 1;
                    if attempt >= 3 {
                        return Err(rusqlite::Error::SqliteFailure(err, None));
                    }
                    let base_ms = 25u64 * (1 << attempt);
                    let jitter_ms = rand::random::<u64>() % 25;
                    std::thread::sleep(Duration::from_millis(base_ms + jitter_ms));
                }
                Err(e) => return Err(e),
            }
        }
    }

    /// Executa um INSERT/UPDATE/DELETE com retry de contenção (SQLITE_BUSY)
    fn exec_retry(&self, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Result<usize> {
        let conn = self.conn();
        let c: &Connection = &conn;
        Self::with_busy_retry(|| c.execute(sql, params))
    }

    /// Conecta a Fila Única de Escrita Assíncrona (MPSC) ao banco
    pub fn attach_write_queue(&self, queue: std::sync::Arc<crate::write_queue::WriteQueue>) {
        *self.write_queue.lock().unwrap() = Some(queue);
    }

    /// Enfileira uma operação de escrita; retorna false se a fila não estiver ativa
    fn enqueue(&self, op: crate::write_queue::WriteOp) -> bool {
        match self.write_queue.lock() {
            Ok(guard) => guard.as_ref().map(|q| q.enqueue(op)).unwrap_or(false),
            Err(_) => false,
        }
    }

    /// Log de auditoria assíncrono via fila única de escrita (fire-and-forget com fallback síncrono)
    pub fn queue_add_log(&self, company_id: i32, log_type: &str, source: &str, message: &str) {
        if !self.enqueue(crate::write_queue::WriteOp::Log {
            company_id,
            log_type: log_type.to_string(),
            source: source.to_string(),
            message: message.to_string(),
        }) {
            let _ = self.add_log(company_id, log_type, source, message);
        }
    }

    /// Marca envio concluído de forma ATÔMICA — 3 escritas em 1 transação loteada na fila
    pub fn queue_send_completed(&self, phone: &str, campaign_id: i32, contact_id: i32) {
        if !self.enqueue(crate::write_queue::WriteOp::SendCompleted {
            phone: phone.to_string(),
            campaign_id,
            contact_id,
        }) {
            let _ = self.mark_as_sent(phone, campaign_id);
            let _ = self.update_contact_status(contact_id, "sent");
            let _ = self.increment_campaign_sent_count(campaign_id);
        }
    }

    /// Confirma o envio antes da pausa, com gravação síncrona e idempotente.
    pub fn complete_send_now(&self, phone: &str, campaign_id: i32, contact_id: i32) -> Result<(), String> {
        let conn = self.conn();
        Self::with_busy_retry(|| conn.execute_batch("BEGIN IMMEDIATE")).map_err(|e|e.to_string())?;
        let result = (|| -> rusqlite::Result<()> {
            let changed = conn.execute("UPDATE ESF_Contact SET Status='sent',SentAt=datetime('now') WHERE ContactId=?1 AND CampaignId=?2 AND Status<>'sent'", params![contact_id,campaign_id])?;
            if changed > 0 {
                conn.execute("INSERT OR REPLACE INTO ESF_SentHistory(Phone,CampaignId,SentAt) VALUES(?1,?2,datetime('now'))", params![phone,campaign_id])?;
                conn.execute("UPDATE ESF_Campaign SET SentContacts=SentContacts+1,UpdatedAt=datetime('now') WHERE CampaignId=?1", params![campaign_id])?;
            }
            Ok(())
        })();
        match result { Ok(()) => conn.execute_batch("COMMIT").map_err(|e|e.to_string()), Err(e) => { let _ = conn.execute_batch("ROLLBACK"); Err(e.to_string()) } }
    }

    /// Aplica um lote de operações de escrita em UMA transação (single-writer batch)
    pub(crate) fn apply_write_batch(&self, conn: &Connection, ops: &[crate::write_queue::WriteOp]) -> Result<()> {
        if ops.is_empty() {
            return Ok(());
        }
        Self::with_busy_retry(|| conn.execute_batch("BEGIN IMMEDIATE;"))?;
        let result = ops.iter().try_for_each(|op| self.execute_write_op(conn, op));
        match result {
            Ok(()) => match Self::with_busy_retry(|| conn.execute_batch("COMMIT;")) {
                Ok(()) => Ok(()),
                Err(e) => {
                    let _ = conn.execute_batch("ROLLBACK;");
                    Err(e)
                }
            },
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(e)
            }
        }
    }

    fn execute_write_op(&self, conn: &Connection, op: &crate::write_queue::WriteOp) -> Result<()> {
        use crate::write_queue::WriteOp::*;
        match op {
            Log { company_id, log_type, source, message } => {
                conn.execute(
                    "INSERT INTO ESF_AuditLog (CompanyId, LogType, Source, Message) VALUES (?1, ?2, ?3, ?4);",
                    params![company_id, log_type, source, message],
                )?;
            }
            MarkSent { phone, campaign_id } => {
                conn.execute(
                    "INSERT OR REPLACE INTO ESF_SentHistory (Phone, CampaignId, SentAt) VALUES (?1, ?2, datetime('now'));",
                    params![phone, campaign_id],
                )?;
            }
            ContactStatus { contact_id, status } => {
                conn.execute(
                    "UPDATE ESF_Contact SET Status=?1, SentAt=datetime('now') WHERE ContactId=?2;",
                    params![status, contact_id],
                )?;
            }
            IncrementSent { campaign_id } => {
                conn.execute(
                    "UPDATE ESF_Campaign SET SentContacts = SentContacts + 1, UpdatedAt = datetime('now') WHERE CampaignId = ?1;",
                    params![campaign_id],
                )?;
            }
            SendCompleted { phone, campaign_id, contact_id } => {
                conn.execute(
                    "INSERT OR REPLACE INTO ESF_SentHistory (Phone, CampaignId, SentAt) VALUES (?1, ?2, datetime('now'));",
                    params![phone, campaign_id],
                )?;
                conn.execute(
                    "UPDATE ESF_Contact SET Status='sent', SentAt=datetime('now') WHERE ContactId=?1;",
                    params![contact_id],
                )?;
                conn.execute(
                    "UPDATE ESF_Campaign SET SentContacts = SentContacts + 1, UpdatedAt = datetime('now') WHERE CampaignId = ?1;",
                    params![campaign_id],
                )?;
            }
            DeviceCheckin { device_id, adb_address, ip, port, now } => {
                // Item #40: casa SÓ pelo ID (nunca por IP/endereço velho) e solta o endereço dos outros.
                let upper_id = device_id.to_uppercase();
                let owners: Vec<i64> = {
                    let mut stmt = conn.prepare("SELECT rowid FROM ESF_Device WHERE UPPER(EsferaDeviceId) = ?1 OR UPPER(AdbDeviceId) = ?1")?;
                    let rows = stmt.query_map(params![upper_id], |r| r.get::<_, i64>(0))?;
                    rows.collect::<rusqlite::Result<Vec<i64>>>()?
                };
                for rowid in &owners {
                    conn.execute(
                        "UPDATE ESF_Device SET
                            CurrentAdbAddress = ?1,
                            Status = 'online',
                            LastSeenUTC = ?2,
                            DeviceIp = ?3,
                            DevicePort = ?4,
                            EsferaDeviceId = COALESCE(EsferaDeviceId, ?5)
                         WHERE rowid = ?6",
                        params![adb_address, now, ip, port, device_id, rowid],
                    )?;
                }
                release_address_conflicts(conn, &owners, adb_address.as_str(), ip.as_str())?;
            }
            MarkDeviceOnline { rowid, adb_addr } => {
                conn.execute(
                    "UPDATE ESF_Device SET Status = 'online', CurrentAdbAddress = ?1 WHERE rowid = ?2",
                    params![adb_addr, rowid],
                )?;
                release_address_conflicts(conn, &[i64::from(*rowid)], adb_addr.as_str(), "")?;
            }
        }
        Ok(())
    }

    fn create_tables(&self) -> Result<()> {
        // 1. ESF_Company
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_Company (
                CompanyId INTEGER PRIMARY KEY AUTOINCREMENT,
                CompanyName TEXT NOT NULL,
                DeviceLimit INTEGER NOT NULL DEFAULT 50,
                UserLimit INTEGER NOT NULL DEFAULT 10,
                IsActive INTEGER NOT NULL DEFAULT 1,
                CreatedAt TEXT NOT NULL DEFAULT (datetime('now'))
            );",
            [],
        )?;

        // 2. ESF_User
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_User (
                UserId INTEGER PRIMARY KEY AUTOINCREMENT,
                Username TEXT NOT NULL UNIQUE,
                PasswordHash TEXT NOT NULL,
                DisplayName TEXT NOT NULL,
                Role TEXT NOT NULL DEFAULT 'colaborador',
                CompanyId INTEGER REFERENCES ESF_Company(CompanyId),
                IsActive INTEGER NOT NULL DEFAULT 1,
                CreatedAt TEXT NOT NULL DEFAULT (datetime('now'))
            );",
            [],
        )?;

        // 3. ESF_Device
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_Device (
                AdbDeviceId TEXT PRIMARY KEY,
                DeviceName TEXT NOT NULL,
                Brand TEXT NOT NULL DEFAULT 'Android',
                Model TEXT NOT NULL DEFAULT 'Smartphone',
                DeviceIp TEXT NOT NULL DEFAULT '',
                DevicePort INTEGER NOT NULL DEFAULT 5555,
                Status TEXT NOT NULL DEFAULT 'offline',
                BatteryLevel INTEGER NOT NULL DEFAULT 0,
                CompanyId INTEGER NOT NULL REFERENCES ESF_Company(CompanyId),
                DeviceNumber INTEGER NOT NULL DEFAULT 1,
                Sector TEXT NOT NULL DEFAULT 'junior'
            );",
            [],
        )?;

        // Mantém a necessidade de restaurar serviços caso a instalação seja interrompida.
        self.conn().execute_batch("CREATE TABLE IF NOT EXISTS ESF_AgentRestorePending (DeviceId INTEGER PRIMARY KEY);")?;

        // 4. ESF_Campaign (com SelectedDevices e ExcluidoEm)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_Campaign (
                CampaignId INTEGER PRIMARY KEY AUTOINCREMENT,
                CampaignName TEXT NOT NULL,
                MessageGreeting TEXT DEFAULT '',
                MessageBody TEXT DEFAULT '',
                MessageClosing TEXT DEFAULT '',
                DelayMin INTEGER NOT NULL DEFAULT 30,
                DelayMax INTEGER NOT NULL DEFAULT 90,
                UseSpintax INTEGER NOT NULL DEFAULT 0,
                UseAI INTEGER NOT NULL DEFAULT 0,
                AiModel TEXT DEFAULT 'gpt-4o-mini',
                AiProvider TEXT DEFAULT '',
                AiPrompt TEXT DEFAULT '',
                Status TEXT NOT NULL DEFAULT 'draft',
                TotalContacts INTEGER NOT NULL DEFAULT 0,
                SentContacts INTEGER NOT NULL DEFAULT 0,
                FailedContacts INTEGER NOT NULL DEFAULT 0,
                CompanyId INTEGER NOT NULL REFERENCES ESF_Company(CompanyId),
                SelectedDevices TEXT DEFAULT '',
                UpdatedAt TEXT NOT NULL DEFAULT (datetime('now')),
                ExcluidoEm TEXT DEFAULT NULL
            );",
            [],
        )?;

        // 5. ESF_AutomationRule (com ExcluidoEm)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_AutomationRule (
                RuleId INTEGER PRIMARY KEY AUTOINCREMENT,
                RuleName TEXT NOT NULL,
                Keyword TEXT NOT NULL,
                ResponseText TEXT NOT NULL,
                IsActive INTEGER NOT NULL DEFAULT 1,
                TriggeredCount INTEGER NOT NULL DEFAULT 0,
                CompanyId INTEGER NOT NULL REFERENCES ESF_Company(CompanyId),
                ExcluidoEm TEXT DEFAULT NULL
            );",
            [],
        )?;

        // 6. ESF_AuditLog (com ExcluidoEm)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_AuditLog (
                LogId INTEGER PRIMARY KEY AUTOINCREMENT,
                Timestamp TEXT NOT NULL DEFAULT (datetime('now')),
                LogType TEXT NOT NULL DEFAULT 'info',
                Source TEXT NOT NULL DEFAULT 'Sistema',
                Message TEXT NOT NULL,
                CompanyId INTEGER NOT NULL REFERENCES ESF_Company(CompanyId),
                ExcluidoEm TEXT DEFAULT NULL
            );",
            [],
        )?;

        // 7. ESF_Chip (com 6 status, holder, is_reserve, linked_chip_id)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_Chip (
                ChipId INTEGER PRIMARY KEY AUTOINCREMENT,
                DeviceId INTEGER NOT NULL,
                PhoneNumber TEXT NOT NULL,
                ChipName TEXT DEFAULT '',
                Status TEXT NOT NULL DEFAULT 'livre',
                Holder TEXT DEFAULT '',
                IsReserve INTEGER NOT NULL DEFAULT 0,
                LinkedChipId INTEGER DEFAULT NULL,
                RestrictedUntil TEXT,
                ExcluidoEm TEXT DEFAULT NULL,
                CreatedAt TEXT NOT NULL DEFAULT (datetime('now'))
            );",
            [],
        )?;

        // Tentativas são vinculadas ao chip e persistem mesmo após reiniciar o app.
        self.conn().execute_batch("CREATE TABLE IF NOT EXISTS ESF_ChipAttempt (
            AttemptId INTEGER PRIMARY KEY AUTOINCREMENT, ChipId INTEGER NOT NULL,
            CompanyId INTEGER NOT NULL, CampaignId INTEGER NOT NULL, PhoneDigits TEXT NOT NULL,
            Outcome TEXT NOT NULL DEFAULT 'iniciado', CreatedAt TEXT NOT NULL DEFAULT (datetime('now'))
        ); CREATE INDEX IF NOT EXISTS idx_chip_attempt ON ESF_ChipAttempt(ChipId, AttemptId DESC);
        CREATE TABLE IF NOT EXISTS ESF_ChipCooldown (ChipId INTEGER PRIMARY KEY, NextAt TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS ESF_ChipBrakeReset (ChipId INTEGER PRIMARY KEY, AfterAttemptId INTEGER NOT NULL);")?;
        // Freio de falhas vira descanso do aparelho (a campanha não pausa): vezes no dia local de cada
        // chip e fim do descanso (UTC). Released=1: descanso encerrado e freio zerado.
        self.conn().execute_batch("CREATE TABLE IF NOT EXISTS ESF_ChipBrakeRest (
            ChipId INTEGER NOT NULL, Day TEXT NOT NULL, Count INTEGER NOT NULL, UntilAt TEXT NOT NULL,
            Released INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (ChipId, Day));")?;

        let _ = self.conn().execute("ALTER TABLE ESF_Campaign ADD COLUMN ReturnNumber TEXT NOT NULL DEFAULT ''", []);
        let _ = self.conn().execute("ALTER TABLE ESF_ChipAttempt ADD COLUMN Purpose TEXT NOT NULL DEFAULT 'campaign'", []);
        // Sem backfill: o chip atual não prova qual número/aparelho fez um envio antigo.
        let _ = self.conn().execute("ALTER TABLE ESF_ChipAttempt ADD COLUMN SourceNumber TEXT NOT NULL DEFAULT ''", []);
        let _ = self.conn().execute("ALTER TABLE ESF_ChipAttempt ADD COLUMN SourceDeviceId INTEGER", []);
        let _ = self.conn().execute("ALTER TABLE ESF_ChipAttempt ADD COLUMN TargetNumber TEXT NOT NULL DEFAULT ''", []);
        let _ = self.conn().execute("ALTER TABLE ESF_ChipAttempt ADD COLUMN CompletedAt TEXT DEFAULT NULL", []);
        // WhatsApp por onde o envio saiu (pacote e usuário Android), gravado por `set_attempt_source`.
        // Sem backfill: envio antigo fica ''/0.
        let _ = self.conn().execute("ALTER TABLE ESF_ChipAttempt ADD COLUMN SourcePackage TEXT NOT NULL DEFAULT ''", []);
        let _ = self.conn().execute("ALTER TABLE ESF_ChipAttempt ADD COLUMN SourceUser INTEGER NOT NULL DEFAULT 0", []);
        // Motivo da falha que condena o número (ex.: 'conversa_nao_abriu'); vazio nas demais.
        let _ = self.conn().execute("ALTER TABLE ESF_ChipAttempt ADD COLUMN FailReason TEXT NOT NULL DEFAULT ''", []);
        // A tela de respostas detectadas consulta a cada 30 s por aparelho, telefone e horário.
        let _ = self.conn().execute("CREATE INDEX IF NOT EXISTS idx_chip_attempt_detector ON ESF_ChipAttempt(SourceDeviceId, PhoneDigits, CreatedAt)", []);
        self.conn().execute_batch("CREATE TABLE IF NOT EXISTS ESF_NetworkLimits (
            Id INTEGER PRIMARY KEY CHECK(Id=1), Hourly INTEGER NOT NULL, Daily INTEGER NOT NULL
        ); INSERT OR IGNORE INTO ESF_NetworkLimits(Id,Hourly,Daily) VALUES(1,40,200);")?;
        // Ritmo do disparo em configuração (dono 03/12): digitação, descanso a cada N envios do chip e
        // espaçamento entre inícios de aparelhos. Valores iniciais = decisão do dono de 03/12.
        self.conn().execute_batch("CREATE TABLE IF NOT EXISTS ESF_DispatchPace (
            Id INTEGER PRIMARY KEY CHECK (Id = 1),
            TypingScalePct INTEGER NOT NULL DEFAULT 73,
            BreakEvery INTEGER NOT NULL DEFAULT 10,
            BreakMinSec INTEGER NOT NULL DEFAULT 90,
            BreakMaxSec INTEGER NOT NULL DEFAULT 240,
            StartSpacingMinSec INTEGER NOT NULL DEFAULT 0,
            StartSpacingMaxSec INTEGER NOT NULL DEFAULT 0,
            UpdatedAt TEXT NOT NULL DEFAULT (datetime('now'))
        ); INSERT OR IGNORE INTO ESF_DispatchPace(Id) VALUES(1);")?;
        // Dono 14/12: banimento por WhatsApp (pacote + usuário Android) do aparelho, não do aparelho todo.
        self.conn().execute_batch("CREATE TABLE IF NOT EXISTS ESF_WaBan (
            DeviceId INTEGER NOT NULL, Package TEXT NOT NULL, User INTEGER NOT NULL,
            UntilAt TEXT NOT NULL, Reason TEXT NOT NULL DEFAULT '', CreatedAt TEXT NOT NULL DEFAULT (datetime('now')),
            PRIMARY KEY (DeviceId, Package, User)
        );")?;
        self.conn().execute_batch("CREATE TABLE IF NOT EXISTS ESF_ReplyInbound (
            EventId TEXT PRIMARY KEY, DeviceId INTEGER NOT NULL, PhoneDigits TEXT NOT NULL, ReceivedAt TEXT NOT NULL
        ); CREATE INDEX IF NOT EXISTS idx_reply_device_phone ON ESF_ReplyInbound(DeviceId,PhoneDigits,ReceivedAt);
        CREATE TABLE IF NOT EXISTS ESF_ReplyBrake (ChipId INTEGER PRIMARY KEY, UntilAt TEXT NOT NULL);
        CREATE TABLE IF NOT EXISTS ESF_ChipAutoBan (ChipId INTEGER PRIMARY KEY, UntilAt TEXT NOT NULL, CreatedAt TEXT NOT NULL DEFAULT (datetime('now')));
        CREATE TABLE IF NOT EXISTS ESF_ReplyCapture (DeviceId INTEGER PRIMARY KEY, Available INTEGER NOT NULL);
        CREATE TABLE IF NOT EXISTS ESF_NetworkExtra (AttemptId INTEGER PRIMARY KEY, Extra INTEGER NOT NULL, CreatedAt TEXT NOT NULL DEFAULT (datetime('now')));")?;
        // Texto da resposta (notificação do WhatsApp): base do "WhatsApp retorno" ao negociador.
        let _ = self.conn().execute("ALTER TABLE ESF_ReplyInbound ADD COLUMN Text TEXT NOT NULL DEFAULT ''", []);
        // WhatsApp que recebeu a resposta (pacote e usuário Android) e o tipo ('text' ou 'media').
        let _ = self.conn().execute("ALTER TABLE ESF_ReplyInbound ADD COLUMN Package TEXT NOT NULL DEFAULT ''", []);
        let _ = self.conn().execute("ALTER TABLE ESF_ReplyInbound ADD COLUMN User INTEGER NOT NULL DEFAULT 0", []);
        let _ = self.conn().execute("ALTER TABLE ESF_ReplyInbound ADD COLUMN Kind TEXT NOT NULL DEFAULT 'text'", []);
        // Número de cada WhatsApp (pacote + usuário Android) de cada aparelho pela identidade do Esfera
        // (DeviceId = ESF_Device.rowid, nunca o IP) e os períodos de cada número: chip trocado fecha
        // o período do anterior ("From" até Until; Until NULL = número atual).
        self.conn().execute_batch(r#"CREATE TABLE IF NOT EXISTS ESF_WaIdentity (
            DeviceId INTEGER NOT NULL, Package TEXT NOT NULL, User INTEGER NOT NULL, Phone TEXT NOT NULL,
            Source TEXT NOT NULL, SeenAt TEXT NOT NULL DEFAULT (datetime('now')),
            PRIMARY KEY (DeviceId, Package, User)
        );
        CREATE TABLE IF NOT EXISTS ESF_WaIdentityHistory (
            DeviceId INTEGER NOT NULL, Package TEXT NOT NULL, User INTEGER NOT NULL, Phone TEXT NOT NULL,
            Source TEXT NOT NULL, "From" TEXT NOT NULL, Until TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_wa_identity_history ON ESF_WaIdentityHistory(DeviceId, Package, User, "From");"#)?;
        // Um caso por devedor e campanha: nunca encaminhado duas vezes (UNIQUE + estado antes do envio).
        self.conn().execute_batch("CREATE TABLE IF NOT EXISTS ESF_ReturnCase (
            CaseId INTEGER PRIMARY KEY AUTOINCREMENT, CompanyId INTEGER NOT NULL, CampaignId INTEGER NOT NULL,
            PhoneKey TEXT NOT NULL, Phone TEXT NOT NULL, Channel TEXT NOT NULL, SourceNumber TEXT NOT NULL DEFAULT '',
            DeviceId INTEGER NOT NULL DEFAULT 0, FirstReplyAt TEXT NOT NULL, LastReplyAt TEXT NOT NULL,
            Conversa TEXT NOT NULL DEFAULT '[]', Status TEXT NOT NULL DEFAULT 'aguardando',
            Destino TEXT NOT NULL DEFAULT '', Pessoa TEXT NOT NULL DEFAULT '', Numeros TEXT NOT NULL DEFAULT '',
            Processos TEXT NOT NULL DEFAULT '', Mensagem TEXT NOT NULL DEFAULT '', MensagemIds TEXT NOT NULL DEFAULT '',
            Interno TEXT NOT NULL DEFAULT '', Externo TEXT NOT NULL DEFAULT '', Gravados TEXT NOT NULL DEFAULT '',
            Erro TEXT NOT NULL DEFAULT '', Tentativas INTEGER NOT NULL DEFAULT 0, ProximaTentativa TEXT NOT NULL DEFAULT '1970-01-01',
            CreatedAt TEXT NOT NULL DEFAULT (datetime('now')), UpdatedAt TEXT NOT NULL DEFAULT (datetime('now')),
            UNIQUE(CompanyId, CampaignId, PhoneKey)
        );
        CREATE TABLE IF NOT EXISTS ESF_ReturnRotation (Chave TEXT PRIMARY KEY, Proximo INTEGER NOT NULL);")?;

        // Banco de variações da IA por versão do texto da campanha: sobrevive ao reinício do app.
        self.conn().execute_batch("CREATE TABLE IF NOT EXISTS ESF_AiVariant (
            CampaignId INTEGER NOT NULL, Fingerprint TEXT NOT NULL, PartIndex INTEGER NOT NULL, Text TEXT NOT NULL,
            CreatedAt TEXT NOT NULL DEFAULT (datetime('now')),
            PRIMARY KEY (CampaignId, Fingerprint, PartIndex, Text)
        );")?;

        // Isolamento de rede por aparelho: perfil próprio por dispositivo, lotes auditáveis de
        // envio confirmados e histórico de verificação de IP de saída (egresso).
        self.conn().execute_batch("CREATE TABLE IF NOT EXISTS ESF_NetworkProfile (
            DeviceId INTEGER PRIMARY KEY,
            Mode TEXT NOT NULL DEFAULT 'direto',
            ProxyUrl TEXT NOT NULL DEFAULT '',
            ProxyPool TEXT NOT NULL DEFAULT '',
            AllowedEgressIps TEXT NOT NULL DEFAULT '',
            RotateOnBatch INTEGER NOT NULL DEFAULT 0,
            BatchSize INTEGER NOT NULL DEFAULT 10,
            Status TEXT NOT NULL DEFAULT 'ativo',
            PauseReason TEXT NOT NULL DEFAULT '',
            CurrentProxyIndex INTEGER NOT NULL DEFAULT 0,
            VpnPackage TEXT NOT NULL DEFAULT 'com.wireguard.android',
            VpnTunnel TEXT NOT NULL DEFAULT '',
            Lockdown INTEGER NOT NULL DEFAULT 1,
            LastEgressIp TEXT NOT NULL DEFAULT '',
            LastEgressAt TEXT NOT NULL DEFAULT '',
            LastEgressResult TEXT NOT NULL DEFAULT '',
            ConsecutiveFailures INTEGER NOT NULL DEFAULT 0,
            GatewayUrl TEXT NOT NULL DEFAULT '',
            GatewayToken TEXT NOT NULL DEFAULT '',
            DeviceLanIp TEXT NOT NULL DEFAULT '',
            RotateWebhookUrl TEXT NOT NULL DEFAULT '',
            RotationPolicy TEXT NOT NULL DEFAULT 'manual',
            ForbiddenEgressIps TEXT NOT NULL DEFAULT '',
            UpdatedAt TEXT NOT NULL DEFAULT (datetime('now'))
        );
        CREATE TABLE IF NOT EXISTS ESF_SendBatch (
            BatchId INTEGER PRIMARY KEY AUTOINCREMENT,
            DeviceId INTEGER NOT NULL,
            CompanyId INTEGER NOT NULL DEFAULT 0,
            StartAttemptId INTEGER NOT NULL DEFAULT 0,
            StartAt TEXT NOT NULL DEFAULT (datetime('now')),
            ClosedAt TEXT,
            Confirmed INTEGER NOT NULL DEFAULT 0,
            Failed INTEGER NOT NULL DEFAULT 0,
            Uncertain INTEGER NOT NULL DEFAULT 0,
            EgressIp TEXT NOT NULL DEFAULT '',
            Verification TEXT NOT NULL DEFAULT 'pendente'
        );
        CREATE INDEX IF NOT EXISTS idx_send_batch_device ON ESF_SendBatch(DeviceId, BatchId DESC);
        CREATE TABLE IF NOT EXISTS ESF_EgressCheck (
            CheckId INTEGER PRIMARY KEY AUTOINCREMENT,
            DeviceId INTEGER NOT NULL,
            CheckedAt TEXT NOT NULL DEFAULT (datetime('now')),
            ObservedIp TEXT NOT NULL DEFAULT '',
            ExpectedIps TEXT NOT NULL DEFAULT '',
            Mode TEXT NOT NULL DEFAULT '',
            AppliedRoute TEXT NOT NULL DEFAULT '',
            Result TEXT NOT NULL,
            Detail TEXT NOT NULL DEFAULT '',
            Phase TEXT NOT NULL DEFAULT 'manual',
            Reported INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_egress_check_device ON ESF_EgressCheck(DeviceId, CheckId DESC);")?;

        // Colunas acrescentadas depois da primeira versão da tabela (bancos já existentes).
        for alter in [
            "ALTER TABLE ESF_NetworkProfile ADD COLUMN ProxyPool TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE ESF_NetworkProfile ADD COLUMN RotateOnBatch INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE ESF_NetworkProfile ADD COLUMN CurrentProxyIndex INTEGER NOT NULL DEFAULT 0",
            "ALTER TABLE ESF_NetworkProfile ADD COLUMN VpnPackage TEXT NOT NULL DEFAULT 'com.wireguard.android'",
            "ALTER TABLE ESF_NetworkProfile ADD COLUMN VpnTunnel TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE ESF_NetworkProfile ADD COLUMN Lockdown INTEGER NOT NULL DEFAULT 1",
            "ALTER TABLE ESF_NetworkProfile ADD COLUMN GatewayUrl TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE ESF_NetworkProfile ADD COLUMN GatewayToken TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE ESF_NetworkProfile ADD COLUMN DeviceLanIp TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE ESF_NetworkProfile ADD COLUMN RotateWebhookUrl TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE ESF_NetworkProfile ADD COLUMN RotationPolicy TEXT NOT NULL DEFAULT 'manual'",
            "ALTER TABLE ESF_NetworkProfile ADD COLUMN ForbiddenEgressIps TEXT NOT NULL DEFAULT ''",
            "ALTER TABLE ESF_EgressCheck ADD COLUMN Phase TEXT NOT NULL DEFAULT 'manual'",
            "ALTER TABLE ESF_EgressCheck ADD COLUMN Reported INTEGER NOT NULL DEFAULT 0",
        ] {
            let _ = self.conn().execute(alter, []);
        }

        // 8. ESF_Contact (com custom_message, device_id, retry_count, excluido_em)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_Contact (
                ContactId INTEGER PRIMARY KEY AUTOINCREMENT,
                CampaignId INTEGER NOT NULL,
                ContactName TEXT DEFAULT '',
                Phone TEXT NOT NULL,
                Status TEXT NOT NULL DEFAULT 'pending',
                DeviceId TEXT DEFAULT '',
                RetryCount INTEGER NOT NULL DEFAULT 0,
                CustomMessage TEXT DEFAULT '',
                SentAt TEXT,
                ExcluidoEm TEXT DEFAULT NULL,
                ExtraFieldsJson TEXT DEFAULT '{}',
                CreatedAt TEXT NOT NULL DEFAULT (datetime('now'))
            );",
            [],
        )?;

        // 9. ESF_DevicePackage
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_DevicePackage (
                DeviceId INTEGER NOT NULL,
                PackageName TEXT NOT NULL,
                Status TEXT NOT NULL DEFAULT 'active',
                UpdatedAt TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (DeviceId, PackageName)
            );",
            [],
        )?;

        // 10. ESF_SentHistory (dedup de envios)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_SentHistory (
                Phone TEXT NOT NULL,
                CampaignId INTEGER NOT NULL,
                SentAt TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (Phone, CampaignId)
            );",
            [],
        )?;

        // 10b. ESF_OptOut (descadastro: quem pediu para não receber mais mensagens).
        // Números sem WhatsApp: nunca são tentados de novo em nenhuma campanha da empresa
        // (tentar abrir conversa com número inexistente é sinal de disparo em massa).
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_NoWhatsApp (
                CompanyId INTEGER NOT NULL,
                PhoneDigits TEXT NOT NULL,
                Reason TEXT NOT NULL DEFAULT '',
                CreatedAt TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (CompanyId, PhoneDigits)
            );",
            [],
        )?;
        // Política do WhatsApp: pedidos de bloqueio/descadastro devem ser respeitados sempre.
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_OptOut (
                CompanyId INTEGER NOT NULL,
                PhoneDigits TEXT NOT NULL,
                Reason TEXT NOT NULL DEFAULT '',
                CreatedAt TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (CompanyId, PhoneDigits)
            );",
            [],
        )?;

        // Fila durável de confirmação por empresa e número. Compatível com o banco já existente.
        self.conn().execute_batch("CREATE TABLE IF NOT EXISTS ESF_OptOutConfirm (
            CompanyId INTEGER NOT NULL, PhoneDigits TEXT NOT NULL, Phone TEXT NOT NULL,
            Serial TEXT NOT NULL, Status TEXT NOT NULL DEFAULT 'pending',
            Attempts INTEGER NOT NULL DEFAULT 0, LastError TEXT NOT NULL DEFAULT '',
            CreatedAt TEXT NOT NULL DEFAULT (datetime('now')), SentAt TEXT,
            PRIMARY KEY (CompanyId, PhoneDigits)
        );")?;

        self.conn().execute_batch("CREATE TABLE IF NOT EXISTS ESF_DeviceInbound (
            EventId TEXT PRIMARY KEY, CompanyId INTEGER NOT NULL, PhoneDigits TEXT NOT NULL,
            Phone TEXT NOT NULL, Serial TEXT NOT NULL, CampaignId INTEGER, ConfirmationText TEXT NOT NULL DEFAULT ''
        );")?;
        self.conn().execute_batch("CREATE TABLE IF NOT EXISTS ESF_DeviceOutbox (
            EventId TEXT PRIMARY KEY, CompanyId INTEGER NOT NULL, Serial TEXT NOT NULL,
            Line TEXT NOT NULL, Delivered INTEGER NOT NULL DEFAULT 0, NextAt TEXT NOT NULL DEFAULT '1970-01-01',
            CreatedAt TEXT NOT NULL DEFAULT (datetime('now'))
        ); CREATE INDEX IF NOT EXISTS idx_device_outbox_pending ON ESF_DeviceOutbox(Delivered,CreatedAt);")?;
        let _ = self.conn().execute("ALTER TABLE ESF_DeviceOutbox ADD COLUMN NextAt TEXT NOT NULL DEFAULT '1970-01-01'", []);
        // Item 124: resposta do retorno_ia (VPS) ao cliente que respondeu no aparelho do disparo. Sai só pelo
        // MESMO aparelho, pacote e usuário que disparou para o número; desligada até o dono aprovar (Live=0).
        self.conn().execute_batch("CREATE TABLE IF NOT EXISTS ESF_AutoReply (
            ActionId INTEGER PRIMARY KEY, CompanyId INTEGER NOT NULL, EventId TEXT NOT NULL, DeviceId INTEGER NOT NULL,
            Package TEXT NOT NULL, User INTEGER NOT NULL, Phone TEXT NOT NULL, Text TEXT NOT NULL,
            Status TEXT NOT NULL DEFAULT 'pendente', Error TEXT NOT NULL DEFAULT '',
            CreatedAt TEXT NOT NULL DEFAULT (datetime('now')), FinishedAt TEXT
        ); CREATE INDEX IF NOT EXISTS idx_auto_reply_status ON ESF_AutoReply(Status,ActionId);
        CREATE TABLE IF NOT EXISTS ESF_AutoReplyConfig (Id INTEGER PRIMARY KEY CHECK(Id=1), Live INTEGER NOT NULL DEFAULT 0);
        INSERT OR IGNORE INTO ESF_AutoReplyConfig(Id,Live) VALUES(1,0);")?;
        // Campos adicionados ao banco já existente sem recriar a fila nem alterar seus registros.
        let _ = self.conn().execute("ALTER TABLE ESF_OptOutConfirm ADD COLUMN CampaignId INTEGER", []);
        let _ = self.conn().execute("ALTER TABLE ESF_OptOutConfirm ADD COLUMN ConfirmationText TEXT NOT NULL DEFAULT ''", []);

        // 10c. ESF_OptOutEvent (descadastro central: cada pedido recebido por API, ex.: VEXOR,
        // é gravado UMA vez pelo seu EventId estável; reenvios/retries viram "duplicate").
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_OptOutEvent (
                EventId TEXT PRIMARY KEY,
                CompanyId INTEGER NOT NULL,
                PhoneDigits TEXT NOT NULL,
                PhoneE164 TEXT NOT NULL DEFAULT '',
                Source TEXT NOT NULL DEFAULT '',
                Reason TEXT NOT NULL DEFAULT '',
                ReceivedAt TEXT NOT NULL DEFAULT '',
                RecordedAt TEXT NOT NULL DEFAULT (datetime('now'))
            );",
            [],
        )?;
        self.conn().execute(
            "CREATE INDEX IF NOT EXISTS idx_optout_event_company ON ESF_OptOutEvent(CompanyId, RecordedAt);",
            [],
        )?;

        // 10d. ESF_OptOutReview (pedidos de SAIR sem número identificável no título para revisão humana)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_OptOutReview (
                ReviewId INTEGER PRIMARY KEY AUTOINCREMENT,
                CompanyId INTEGER NOT NULL DEFAULT 1,
                Title TEXT NOT NULL DEFAULT '',
                Text TEXT NOT NULL DEFAULT '',
                Device TEXT NOT NULL DEFAULT '',
                Status TEXT NOT NULL DEFAULT 'pending',
                ResolvedPhone TEXT DEFAULT NULL,
                ResolvedBy TEXT DEFAULT NULL,
                ResolvedAt TEXT DEFAULT NULL,
                CreatedAt TEXT NOT NULL DEFAULT (datetime('now'))
            );",
            [],
        )?;
        self.conn().execute(
            "CREATE INDEX IF NOT EXISTS idx_optout_review_company ON ESF_OptOutReview(CompanyId, Status, ReviewId DESC);",
            [],
        )?;

        // 10e. ESF_OptOutAudit (auditoria de quem adicionou ou removeu números da lista de descadastro)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_OptOutAudit (
                AuditId INTEGER PRIMARY KEY AUTOINCREMENT,
                CompanyId INTEGER NOT NULL DEFAULT 1,
                PhoneDigits TEXT NOT NULL,
                Action TEXT NOT NULL,
                ActorName TEXT NOT NULL DEFAULT '',
                ActorRole TEXT NOT NULL DEFAULT '',
                Detail TEXT NOT NULL DEFAULT '',
                CreatedAt TEXT NOT NULL DEFAULT (datetime('now'))
            );",
            [],
        )?;
        self.conn().execute(
            "CREATE INDEX IF NOT EXISTS idx_optout_audit_company ON ESF_OptOutAudit(CompanyId, AuditId DESC);",
            [],
        )?;

        // 11. ESF_DeviceStatus (bans por pacote por campanha)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_DeviceStatus (
                DeviceId TEXT NOT NULL,
                PackageName TEXT NOT NULL,
                CampaignId INTEGER NOT NULL,
                Status TEXT NOT NULL DEFAULT 'active',
                ExcluidoEm TEXT DEFAULT NULL,
                PRIMARY KEY (DeviceId, PackageName, CampaignId)
            );",
            [],
        )?;

        // 12. ESF_DevicePrefs (preferências por dispositivo por campanha)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_DevicePrefs (
                DeviceId TEXT NOT NULL,
                CampaignId INTEGER NOT NULL,
                PreferredPackage TEXT DEFAULT 'com.whatsapp',
                UnlockPin TEXT DEFAULT '',
                ExcluidoEm TEXT DEFAULT NULL,
                PRIMARY KEY (DeviceId, CampaignId)
            );",
            [],
        )?;

        // 13. ESF_AiConfig (configurações de IA por empresa)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_AiConfig (
                CompanyId INTEGER NOT NULL PRIMARY KEY,
                Provider TEXT DEFAULT 'ollama_local',
                Model TEXT DEFAULT 'qwen2.5:1.5b',
                Temperature REAL DEFAULT 0.95,
                SystemPrompt TEXT DEFAULT '',
                ApiKey TEXT DEFAULT '',
                Endpoint TEXT DEFAULT 'http://localhost:11434'
            );",
            [],
        )?;

        // 13b. ESF_AiProviderKey (registro persistente de chaves e endpoints por provedor por empresa)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_AiProviderKey (
                CompanyId INTEGER NOT NULL,
                Provider TEXT NOT NULL,
                ApiKey TEXT DEFAULT '',
                Endpoint TEXT DEFAULT '',
                Model TEXT DEFAULT '',
                UpdatedAt TEXT NOT NULL DEFAULT (datetime('now')),
                PRIMARY KEY (CompanyId, Provider)
            );",
            [],
        )?;

        // 14. ESF_Permission (permissões granulares por usuário)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_Permission (
                UserId INTEGER NOT NULL,
                PermissionKey TEXT NOT NULL,
                Enabled INTEGER NOT NULL DEFAULT 1,
                PRIMARY KEY (UserId, PermissionKey)
            );",
            [],
        )?;

        // 15. ESF_SectorPermission (permissões por setor)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_SectorPermission (
                UserId INTEGER NOT NULL,
                Sector TEXT NOT NULL,
                CanView INTEGER NOT NULL DEFAULT 1,
                CanConfigure INTEGER NOT NULL DEFAULT 0,
                PRIMARY KEY (UserId, Sector)
            );",
            [],
        )?;

        // 16. ESF_DeviceAssignment (vínculo celular-colaborador)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_DeviceAssignment (
                AssignmentId INTEGER PRIMARY KEY AUTOINCREMENT,
                AdbDeviceId TEXT NOT NULL,
                UserId INTEGER NOT NULL,
                CreatedAt TEXT NOT NULL DEFAULT (datetime('now')),
                UNIQUE(AdbDeviceId, UserId)
            );",
            [],
        )?;

        // 17. ESF_DevicePermissionRequest (pedidos de permissão para celulares)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_DevicePermissionRequest (
                RequestId INTEGER PRIMARY KEY AUTOINCREMENT,
                AdbDeviceId TEXT NOT NULL,
                UserId INTEGER NOT NULL,
                Status TEXT NOT NULL DEFAULT 'pending',
                RequestedReason TEXT DEFAULT '',
                RequestedAt TEXT NOT NULL DEFAULT (datetime('now')),
                ApprovedBy INTEGER DEFAULT NULL,
                ApprovedAt TEXT DEFAULT NULL,
                EndedAt TEXT DEFAULT NULL
            );",
            [],
        )?;

        // 17.5 ESF_CompanyToken (autenticação company-scoped do hub local — sem credencial global)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_CompanyToken (
                CompanyId INTEGER PRIMARY KEY,
                TokenHash TEXT NOT NULL,
                Role TEXT NOT NULL DEFAULT 'empresa',
                CreatedAt TEXT NOT NULL DEFAULT (datetime('now'))
            );",
            [],
        )?;

        // 17.6 ESF_DeviceIdentity (Vínculo permanente de Nome, Setor e Número ao Hardware ID EsferaDeviceId)
        self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_DeviceIdentity (
                EsferaDeviceId TEXT PRIMARY KEY,
                CustomName TEXT NOT NULL,
                Sector TEXT NOT NULL DEFAULT 'junior',
                DeviceNumber INTEGER NOT NULL DEFAULT 1,
                Model TEXT DEFAULT '',
                UpdatedAt TEXT NOT NULL
            );",
            [],
        )?;

        // 17.7 Cópia de segurança dos contatos de cada aparelho. NUNCA é apagada pelo app:
        // só acrescenta e atualiza. Contato que some do aparelho fica com a data em VanishedAt.
        // DeviceKey = EsferaDeviceId (ou "serial:<serial>" quando o aparelho não tem identidade).
        self.conn().execute_batch(
            "CREATE TABLE IF NOT EXISTS ESF_DeviceContactBackup (
                BackupId INTEGER PRIMARY KEY AUTOINCREMENT,
                DeviceKey TEXT NOT NULL,
                ContactKey TEXT NOT NULL,
                CompanyId INTEGER NOT NULL DEFAULT 0,
                LastSerial TEXT NOT NULL DEFAULT '',
                DisplayName TEXT NOT NULL DEFAULT '',
                PhonesJson TEXT NOT NULL DEFAULT '[]',
                PhoneDigits TEXT NOT NULL DEFAULT '',
                AccountName TEXT NOT NULL DEFAULT '',
                AccountType TEXT NOT NULL DEFAULT '',
                RawContactId INTEGER,
                FirstSeenAt TEXT NOT NULL,
                LastSeenAt TEXT NOT NULL,
                VanishedAt TEXT,
                RestoredAt TEXT,
                UNIQUE(DeviceKey, ContactKey)
            );
            CREATE INDEX IF NOT EXISTS idx_contact_backup_device ON ESF_DeviceContactBackup (DeviceKey, VanishedAt);
            CREATE TABLE IF NOT EXISTS ESF_DeviceContactSnapshot (
                SnapshotId INTEGER PRIMARY KEY AUTOINCREMENT,
                DeviceKey TEXT NOT NULL,
                Serial TEXT NOT NULL DEFAULT '',
                Reason TEXT NOT NULL DEFAULT '',
                TakenAt TEXT NOT NULL,
                Total INTEGER NOT NULL DEFAULT 0,
                Added INTEGER NOT NULL DEFAULT 0,
                Vanished INTEGER NOT NULL DEFAULT 0,
                Returned INTEGER NOT NULL DEFAULT 0
            );
            CREATE INDEX IF NOT EXISTS idx_contact_snapshot_device ON ESF_DeviceContactSnapshot (DeviceKey, SnapshotId);",
        )?;

        // 18. Performance Indexes (Microsecond Lookups)
        self.conn().execute_batch("
            CREATE INDEX IF NOT EXISTS idx_device_company ON ESF_Device (CompanyId);
            CREATE INDEX IF NOT EXISTS idx_device_status ON ESF_Device (Status, CompanyId);
            CREATE INDEX IF NOT EXISTS idx_campaign_company ON ESF_Campaign (CompanyId, ExcluidoEm);
            CREATE INDEX IF NOT EXISTS idx_contact_campaign ON ESF_Contact (CampaignId, Status, ExcluidoEm, ContactId);
            CREATE INDEX IF NOT EXISTS idx_chip_device ON ESF_Chip (DeviceId, ExcluidoEm);
            CREATE INDEX IF NOT EXISTS idx_audit_log_company ON ESF_AuditLog (CompanyId, LogId DESC);
            CREATE INDEX IF NOT EXISTS idx_automation_company ON ESF_AutomationRule (CompanyId, ExcluidoEm);
            CREATE INDEX IF NOT EXISTS idx_sent_history ON ESF_SentHistory (Phone, CampaignId);
            CREATE INDEX IF NOT EXISTS idx_dev_perm_user ON ESF_DevicePermissionRequest (UserId, Status);
            CREATE INDEX IF NOT EXISTS idx_dev_perm_device ON ESF_DevicePermissionRequest (AdbDeviceId, Status);
            CREATE INDEX IF NOT EXISTS idx_dev_assign_user ON ESF_DeviceAssignment (UserId, AdbDeviceId);
        ")?;

        // Seed do token master (CompanyId = 0) a partir de env HUB_MASTER_TOKEN.
        // Sem isso o hub local não aceita nenhum master. Espelha o hub-standalone.
        if let Ok(token) = std::env::var("HUB_MASTER_TOKEN") {
            let token = token.trim();
            if !token.is_empty() {
                self.upsert_company_token(0, token, "master")?;
            }
        }

        Ok(())
    }

    /// Migra tabelas existentes que não tinham as colunas novas
    fn migrate_existing_tables(&self) -> Result<()> {
        self.pooled_conn()?.execute_batch(crate::typing_quality::SCHEMA)?;
        // Garantir tabelas de revisão e auditoria de descadastro em bancos já existentes
        let _ = self.conn().execute_batch("
            CREATE TABLE IF NOT EXISTS ESF_OptOutReview (
                ReviewId INTEGER PRIMARY KEY AUTOINCREMENT,
                CompanyId INTEGER NOT NULL DEFAULT 1,
                Title TEXT NOT NULL DEFAULT '',
                Text TEXT NOT NULL DEFAULT '',
                Device TEXT NOT NULL DEFAULT '',
                Status TEXT NOT NULL DEFAULT 'pending',
                ResolvedPhone TEXT DEFAULT NULL,
                ResolvedBy TEXT DEFAULT NULL,
                ResolvedAt TEXT DEFAULT NULL,
                CreatedAt TEXT NOT NULL DEFAULT (datetime('now'))
            );
            CREATE INDEX IF NOT EXISTS idx_optout_review_company ON ESF_OptOutReview(CompanyId, Status, ReviewId DESC);
            CREATE TABLE IF NOT EXISTS ESF_OptOutAudit (
                AuditId INTEGER PRIMARY KEY AUTOINCREMENT,
                CompanyId INTEGER NOT NULL DEFAULT 1,
                PhoneDigits TEXT NOT NULL,
                Action TEXT NOT NULL,
                ActorName TEXT NOT NULL DEFAULT '',
                ActorRole TEXT NOT NULL DEFAULT '',
                Detail TEXT NOT NULL DEFAULT '',
                CreatedAt TEXT NOT NULL DEFAULT (datetime('now'))
            );
            CREATE INDEX IF NOT EXISTS idx_optout_audit_company ON ESF_OptOutAudit(CompanyId, AuditId DESC);
        ");

        // Tabela permanente de identidade vinculada ao Hardware ID
        let _ = self.conn().execute(
            "CREATE TABLE IF NOT EXISTS ESF_DeviceIdentity (
                EsferaDeviceId TEXT PRIMARY KEY,
                CustomName TEXT NOT NULL,
                Sector TEXT NOT NULL DEFAULT 'junior',
                DeviceNumber INTEGER NOT NULL DEFAULT 1,
                Model TEXT DEFAULT '',
                UpdatedAt TEXT NOT NULL
            );",
            [],
        );

        // ESF_Device
        let _ = self.conn().execute("ALTER TABLE ESF_Device ADD COLUMN DeviceNumber INTEGER DEFAULT 1;", []);
        let _ = self.conn().execute("ALTER TABLE ESF_Device ADD COLUMN Sector TEXT DEFAULT 'junior';", []);
        let _ = self.conn().execute("ALTER TABLE ESF_Device ADD COLUMN EsferaDeviceId TEXT;", []);
        let _ = self.conn().execute("ALTER TABLE ESF_Device ADD COLUMN CurrentAdbAddress TEXT;", []);
        let _ = self.conn().execute("ALTER TABLE ESF_Device ADD COLUMN LastSeenUTC TEXT;", []);
        // Identidade legada estável e sem colisão entre empresas.
        let _ = self.conn().execute(
            "UPDATE ESF_Device
             SET EsferaDeviceId = 'ESF-LEGACY-' || CompanyId || '-' || rowid
             WHERE EsferaDeviceId IS NULL OR TRIM(EsferaDeviceId) = '';",
            [],
        );
        let _ = self.conn().execute("DROP INDEX IF EXISTS idx_device_esfera_id;", []);
        let _ = self.conn().execute(
            "CREATE UNIQUE INDEX IF NOT EXISTS idx_device_company_esfera_id
             ON ESF_Device(CompanyId, EsferaDeviceId)
             WHERE EsferaDeviceId IS NOT NULL AND TRIM(EsferaDeviceId) != '';",
            [],
        );

        // ESF_Campaign
        let _ = self.conn().execute("ALTER TABLE ESF_Campaign ADD COLUMN SelectedDevices TEXT DEFAULT '';", []);
        let _ = self.conn().execute("ALTER TABLE ESF_Campaign ADD COLUMN AiProvider TEXT DEFAULT '';", []);
        let _ = self.conn().execute("ALTER TABLE ESF_Campaign ADD COLUMN ExcluidoEm TEXT DEFAULT NULL;", []);
        // Motivo da última pausa automática; vazio quando a campanha não foi pausada pelo sistema.
        let _ = self.conn().execute("ALTER TABLE ESF_Campaign ADD COLUMN PauseReason TEXT NOT NULL DEFAULT '';", []);

        // ESF_AutomationRule
        let _ = self.conn().execute("ALTER TABLE ESF_AutomationRule ADD COLUMN ExcluidoEm TEXT DEFAULT NULL;", []);
        let _ = self.conn().execute("ALTER TABLE ESF_AutomationRule ADD COLUMN TriggerType TEXT DEFAULT 'keyword';", []);
        let _ = self.conn().execute("ALTER TABLE ESF_AutomationRule ADD COLUMN ActionType TEXT DEFAULT 'send_response';", []);
        let _ = self.conn().execute("ALTER TABLE ESF_AutomationRule ADD COLUMN TriggerConfig TEXT DEFAULT '{}';", []);
        let _ = self.conn().execute("ALTER TABLE ESF_AutomationRule ADD COLUMN ActionConfig TEXT DEFAULT '{}';", []);
        let _ = self.conn().execute("ALTER TABLE ESF_AutomationRule ADD COLUMN Sector TEXT DEFAULT 'junior';", []);

        // ESF_AuditLog
        let _ = self.conn().execute("ALTER TABLE ESF_AuditLog ADD COLUMN ExcluidoEm TEXT DEFAULT NULL;", []);

        // ESF_Chip - novas colunas
        let _ = self.conn().execute("ALTER TABLE ESF_Chip ADD COLUMN Holder TEXT DEFAULT '';", []);
        let _ = self.conn().execute("ALTER TABLE ESF_Chip ADD COLUMN IsReserve INTEGER DEFAULT 0;", []);
        let _ = self.conn().execute("ALTER TABLE ESF_Chip ADD COLUMN LinkedChipId INTEGER DEFAULT NULL;", []);
        let _ = self.conn().execute("ALTER TABLE ESF_Chip ADD COLUMN ExcluidoEm TEXT DEFAULT NULL;", []);

        // ESF_Contact - novas colunas
        let _ = self.conn().execute("ALTER TABLE ESF_Contact ADD COLUMN DeviceId TEXT DEFAULT '';", []);
        let _ = self.conn().execute("ALTER TABLE ESF_Contact ADD COLUMN RetryCount INTEGER DEFAULT 0;", []);
        let _ = self.conn().execute("ALTER TABLE ESF_Contact ADD COLUMN CustomMessage TEXT DEFAULT '';", []);
        let _ = self.conn().execute("ALTER TABLE ESF_Contact ADD COLUMN ExcluidoEm TEXT DEFAULT NULL;", []);
        // CNPJ/documento da planilha e o texto que saiu, para o relatório de enviados.
        let _ = self.conn().execute("ALTER TABLE ESF_Contact ADD COLUMN Document TEXT DEFAULT '';", []);
        let _ = self.conn().execute("ALTER TABLE ESF_Contact ADD COLUMN SentMessage TEXT DEFAULT '';", []);
        // Histórico do WhatsApp do disparo -> Konfiansa: mensagens recebidas da Evolution, o
        // registro de prova de cada gravação e o ponto até onde já foi lido.
        let _ = self.conn().execute_batch(
            "CREATE TABLE IF NOT EXISTS ESF_WaMessage (
                MsgId TEXT PRIMARY KEY, Ts INTEGER NOT NULL, PhoneKey TEXT NOT NULL, Phone TEXT NOT NULL,
                FromMe INTEGER NOT NULL, PushName TEXT NOT NULL DEFAULT '', Text TEXT NOT NULL,
                CampaignId INTEGER NOT NULL DEFAULT 0, HistoryId INTEGER, CreatedAt TEXT NOT NULL DEFAULT (datetime('now')));
             CREATE INDEX IF NOT EXISTS idx_wa_message_phone ON ESF_WaMessage(PhoneKey, HistoryId, Ts);
             CREATE TABLE IF NOT EXISTS ESF_KonfiansaHistory (
                HistoryId INTEGER PRIMARY KEY AUTOINCREMENT, PhoneKey TEXT NOT NULL, Phone TEXT NOT NULL,
                CampaignId INTEGER NOT NULL DEFAULT 0, Motivo TEXT NOT NULL, FirstTs INTEGER NOT NULL, LastTs INTEGER NOT NULL,
                Mensagens INTEGER NOT NULL DEFAULT 0, Texto TEXT NOT NULL, Status TEXT NOT NULL DEFAULT 'pendente',
                Processos TEXT NOT NULL DEFAULT '', Erro TEXT NOT NULL DEFAULT '', Tentativas INTEGER NOT NULL DEFAULT 0,
                ProximaTentativa TEXT, CreatedAt TEXT NOT NULL DEFAULT (datetime('now')), GravadoEm TEXT);
             CREATE INDEX IF NOT EXISTS idx_konfiansa_history_status ON ESF_KonfiansaHistory(Status, ProximaTentativa);
             CREATE TABLE IF NOT EXISTS ESF_EvoCursor (Id INTEGER PRIMARY KEY CHECK (Id = 1), LastTs INTEGER NOT NULL);");
        let _ = self.conn().execute("ALTER TABLE ESF_Campaign ADD COLUMN KonfiansaCredor INTEGER NOT NULL DEFAULT 0;", []);
        // Número do WhatsApp que fez o disparo daquela conversa (vai no título do histórico).
        let _ = self.conn().execute("ALTER TABLE ESF_WaMessage ADD COLUMN Owner TEXT NOT NULL DEFAULT '';", []);
        // Histórico externo (visível ao credor): texto formal do resultado e o tipo do Konfiansa.
        let _ = self.conn().execute("ALTER TABLE ESF_KonfiansaHistory ADD COLUMN TextoExterno TEXT NOT NULL DEFAULT '';", []);
        let _ = self.conn().execute("ALTER TABLE ESF_KonfiansaHistory ADD COLUMN TipoExterno INTEGER NOT NULL DEFAULT 0;", []);
        let _ = self.conn().execute("ALTER TABLE ESF_Contact ADD COLUMN ExtraFieldsJson TEXT DEFAULT '{}';", []);
        // Item 223 (09/12): partes da sequência que chegaram num envio cortado ("incomplete").
        let _ = self.conn().execute("ALTER TABLE ESF_Contact ADD COLUMN PartesEnviadas INTEGER DEFAULT NULL;", []);
        // Limpeza APENAS de dispositivos mockados de testes 'adb-dev-%' (NUNCA deletar conexões reais Wi-Fi/IP)
        let _ = self.conn().execute("DELETE FROM ESF_Device WHERE AdbDeviceId LIKE 'adb-dev-%';", []);
        let _ = self.conn().execute("DELETE FROM ESF_AuditLog WHERE Message LIKE '%adb-dev-%';", []);

        // Garante que a empresa #1 seja REALESS e que nenhuma informação seja perdida
        let _ = self.conn().execute("UPDATE ESF_Company SET CompanyName='REALESS' WHERE CompanyId=1 AND (CompanyName='Empresa Principal' OR CompanyName='');", []);

        // Atualização automática de modelos de IA descontinuados/obsoletos do OpenRouter
        let _ = self.conn().execute(
            "UPDATE ESF_Campaign SET AiModel = 'openrouter/free' WHERE AiModel IN ('qwen/qwen-2.5-72b-instruct:free', 'qwen/qwen-2.5-72b-instruct', 'meta-llama/llama-3.3-70b-instruct:free') OR AiModel LIKE '%qwen%72b%';",
            [],
        );
        let _ = self.conn().execute(
            "UPDATE ESF_AiConfig SET Model = 'openrouter/free' WHERE Model IN ('qwen/qwen-2.5-72b-instruct:free', 'qwen/qwen-2.5-72b-instruct', 'meta-llama/llama-3.3-70b-instruct:free') OR Model LIKE '%qwen%72b%';",
            [],
        );
        let _ = self.conn().execute(
            "UPDATE ESF_AiProviderKey SET Model = 'openrouter/free' WHERE Model IN ('qwen/qwen-2.5-72b-instruct:free', 'qwen/qwen-2.5-72b-instruct', 'meta-llama/llama-3.3-70b-instruct:free') OR Model LIKE '%qwen%72b%';",
            [],
        );

        // Performance indexes em tabelas existentes
        let _ = self.conn().execute("CREATE INDEX IF NOT EXISTS idx_contact_campaign_v2 ON ESF_Contact (CampaignId, Status, ExcluidoEm, ContactId);", []);
        let _ = self.conn().execute("CREATE INDEX IF NOT EXISTS idx_device_status ON ESF_Device (Status, CompanyId);", []);

        Ok(())
    }

    fn seed_data(&self) -> Result<()> {
        let conn = self.conn();
        let count: i32 = conn.query_row("SELECT COUNT(*) FROM ESF_Company", [], |r| r.get(0))?;
        if count == 0 {
            conn.execute(
                "INSERT INTO ESF_Company (CompanyId, CompanyName, DeviceLimit, UserLimit) VALUES (1, 'REALESS', 100, 50);",
                [],
            )?;
        }

        // Provisionamento explícito; contas existentes mantêm suas senhas e permissões.
        for (username, display_name, role, company_id, env_key) in [
            ("vicenzzo.master", "Vicenzzo Master", "master", None, "ESFERA_MASTER_PASSWORD"),
            ("vicenzzo.mastronikolis", "Vicenzzo Mastronikolis", "gestor", Some(1), "ESFERA_GESTOR_PASSWORD"),
        ] {
            let password = match std::env::var(env_key).ok().filter(|value| !value.trim().is_empty()) {
                Some(value) => value,
                None => continue,
            };
            let inserted = conn.execute(
                "INSERT OR IGNORE INTO ESF_User (Username, PasswordHash, DisplayName, Role, CompanyId) VALUES (?1, ?2, ?3, ?4, ?5);",
                params![username, hash_password(&password), display_name, role, company_id],
            )?;
            if inserted == 0 || role != "gestor" {
                continue;
            }
            let user_id = conn.last_insert_rowid();
            conn.execute(
                "INSERT INTO ESF_Permission (UserId, PermissionKey, Enabled) VALUES
                (?1, 'allow_all_tabs', 1),
                (?1, 'allow_edit_devices', 1),
                (?1, 'allow_manage_users', 0),
                (?1, 'allow_dashboard', 1),
                (?1, 'is_active', 1);",
                params![user_id],
            )?;
            conn.execute(
                "INSERT INTO ESF_SectorPermission (UserId, Sector, CanView, CanConfigure) VALUES
                (?1, 'junior', 1, 1),
                (?1, 'senior', 1, 1),
                (?1, 'pesquisa', 1, 0),
                (?1, 'pa_fixa_1', 1, 0),
                (?1, 'pa_fixa_2', 1, 0);",
                params![user_id],
            )?;
        }
        Ok(())
    }

    /// Executa a auditoria e cura nativa automática dos 11 dispositivos oficiais.
    /// Exclui qualquer registro fantasma/legado e assegura a soberania de nomes do operador.
    pub fn audit_and_heal_device_identities(&self) -> Result<()> {
        let conn = self.conn();
        
        // 1. Limpa IDs fantasmas/legados/temporários
        let _ = conn.execute("DELETE FROM ESF_DeviceIdentity WHERE EsferaDeviceId LIKE 'ESFERA_DEV_%' OR EsferaDeviceId LIKE 'ESF-LEGACY-%';", []);
        let _ = conn.execute("DELETE FROM ESF_Device WHERE EsferaDeviceId LIKE 'ESFERA_DEV_%' OR EsferaDeviceId LIKE 'ESF-LEGACY-%' OR EsferaDeviceId IS NULL;", []);
        
        // 2. Tabela de Mapeamento Nativo dos 11 Aparelhos
        let devices_map = [
            ("ESF-MMULT000", "1", 1, "MMULT0003016521", "192.168.1.41:5555", "192.168.1.41", "Multilaser"),
            ("ESF-52005950", "2", 2, "192.168.1.75:5555", "192.168.1.75:5555", "192.168.1.75", "Samsung"),
            ("ESF-42000D48", "3", 3, "42000d4801386585", "192.168.1.56:5555", "192.168.1.56", "Samsung"),
            ("ESF-1P924A80", "4", 4, "1P924A802201272", "192.168.1.42:5555", "192.168.1.42", "Multilaser"),
            ("ESF-420012CA", "5", 5, "420012cad28ca5c7", "192.168.1.73:5555", "192.168.1.73", "Samsung"),
            ("ESF-5A323K71", "6", 6, "5A323K71N", "192.168.1.63:5555", "192.168.1.63", "Positivo"),
            ("ESF-4200DA85", "7", 7, "192.168.1.151:5555", "192.168.1.151:5555", "192.168.1.151", "Samsung"),
            ("ESF-5A337TP0", "9", 9, "5A337TP07", "192.168.1.63:5555", "192.168.1.63", "Positivo"),
            ("ESF-00829256", "10", 10, "192.168.1.83:5555", "192.168.1.83:5555", "192.168.1.83", "Motorola"),
            ("ESF-0N14619I", "11", 11, "0N14619I241030D7", "192.168.1.100:5555", "192.168.1.100", "Realme"),
            ("ESF-EH428L00", "12", 12, "192.168.1.82:5555", "192.168.1.82:5555", "192.168.1.82", "Redmi"),
        ];

        let now = chrono::Utc::now().to_rfc3339();

        // Item #40: o endereço/IP da tabela é só referência histórica (6 e 9 têm o MESMO 192.168.1.63).
        // IP é volátil (DHCP): a semente não grava endereço nem marca online; quem liga o aparelho
        // é a sincronização que lê o ID físico.
        for (esf_id, default_name, num, usb_serial, _adb_addr_historico, _ip_historico, model) in devices_map {
            // Garante que o ESF_DeviceIdentity exista (respeitando o CustomName caso já tenha sido personalizado pelo operador)
            let _ = conn.execute(
                "INSERT INTO ESF_DeviceIdentity (EsferaDeviceId, CustomName, Sector, DeviceNumber, Model, UpdatedAt)
                 VALUES (?1, ?2, 'junior', ?3, ?4, ?5)
                 ON CONFLICT(EsferaDeviceId) DO UPDATE SET
                    DeviceNumber = excluded.DeviceNumber,
                    Model = CASE WHEN ESF_DeviceIdentity.Model IS NULL OR ESF_DeviceIdentity.Model = '' THEN excluded.Model ELSE ESF_DeviceIdentity.Model END,
                    UpdatedAt = excluded.UpdatedAt;",
                params![esf_id, default_name, num, model, now],
            );

            // Garante que a linha ESF_Device esteja cadastrada com a chave primária oficial AdbDeviceId
            let _ = conn.execute(
                "INSERT INTO ESF_Device (AdbDeviceId, DeviceName, Brand, Model, DeviceIp, DevicePort, Status, BatteryLevel, CompanyId, DeviceNumber, Sector, EsferaDeviceId, CurrentAdbAddress, LastSeenUTC)
                 VALUES (?1, ?2, 'Android', ?3, '', 5555, 'offline', 0, 1, ?4, 'junior', ?5, NULL, ?6)
                 ON CONFLICT(AdbDeviceId) DO UPDATE SET
                    DeviceNumber = excluded.DeviceNumber,
                    EsferaDeviceId = excluded.EsferaDeviceId;",
                params![usb_serial, default_name, model, num, esf_id, now],
            );
        }
        drop(conn);

        // Item #40: dois cadastros no mesmo ip:porta/IP (ex.: Aparelho 2 e Aparelho 6 em 192.168.1.63)
        // não ficam online sem prova do ID físico.
        let soltos = self.sanitize_address_collisions().unwrap_or(0);
        if soltos > 0 {
            db_log(&format!("Item #40: {} cadastro(s) dividiam o mesmo endereço; ficaram offline até o ID físico confirmar o dono.", soltos));
        }

        Ok(())
    }


    // ============================================================
    // AUTENTICAÇÃO (com hash)
    // ============================================================

    pub fn authenticate(&self, user_name: &str, pass: &str) -> Option<User> {
        // Busca o hash armazenado
        let stored_hash: String = self.conn().query_row(
            "SELECT PasswordHash FROM ESF_User WHERE Username = ?1 AND IsActive = 1",
            params![user_name],
            |row| row.get(0),
        ).ok()?;

        // Verifica o hash
        if !verify_password(pass, &stored_hash) {
            return None;
        }

        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT UserId, Username, DisplayName, Role, CompanyId, IsActive FROM ESF_User WHERE Username = ?1 AND IsActive = 1"
        ).ok()?;

        stmt.query_row(params![user_name], |row| {
            Ok(User {
                id: row.get(0)?,
                username: row.get(1)?,
                display_name: row.get(2)?,
                role: row.get(3)?,
                company_id: row.get(4)?,
                is_active: row.get(5)?,
            })
        }).ok()
    }

    // ============================================================
    // EMPRESAS
    // ============================================================

    pub fn get_companies(&self) -> Vec<Company> {
        let conn = self.conn();
        let mut stmt = match conn.prepare_cached(
            "SELECT c.CompanyId, c.CompanyName, c.DeviceLimit, c.UserLimit, c.IsActive, c.CreatedAt,
                    (SELECT COUNT(*) FROM ESF_Device d WHERE d.CompanyId = c.CompanyId) AS DeviceCount,
                    (SELECT COUNT(*) FROM ESF_User u WHERE u.CompanyId = c.CompanyId) AS UserCount
             FROM ESF_Company c"
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map([], |row| {
            let is_act: bool = row.get::<_, i32>(4)? == 1;
            Ok(Company {
                id: row.get(0)?,
                name: row.get(1)?,
                device_limit: row.get(2)?,
                user_limit: row.get(3)?,
                is_active: is_act,
                status: if is_act { "active".to_string() } else { "inactive".to_string() },
                created_at: row.get(5)?,
                device_count: row.get(6).unwrap_or(0),
                user_count: row.get(7).unwrap_or(0),
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    pub fn create_company(&self, name: &str, device_limit: i32) -> Result<Company, String> {
        self.create_company_with_user_limit(name, device_limit, 10)
    }

    /// Cria a empresa já com o limite de usuários; o id é lido na mesma conexão do INSERT.
    pub fn create_company_with_user_limit(&self, name: &str, device_limit: i32, user_limit: i32) -> Result<Company, String> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO ESF_Company (CompanyName, DeviceLimit, UserLimit) VALUES (?1, ?2, ?3)",
            params![name, device_limit, user_limit],
        )
        .map_err(|e| e.to_string())?;
        let last_id = conn.last_insert_rowid() as i32;
        drop(conn);
        Ok(Company {
            id: last_id,
            name: name.to_string(),
            device_limit,
            user_limit,
            device_count: 0,
            user_count: 1,
            is_active: true,
            status: "active".to_string(),
            created_at: chrono::Utc::now().format("%Y-%m-%d").to_string(),
        })
    }

    pub fn update_company(&self, id: i32, name: &str, device_limit: i32, user_limit: i32, is_active: bool) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_Company SET CompanyName=?1, DeviceLimit=?2, UserLimit=?3, IsActive=?4 WHERE CompanyId=?5;",
            params![name, device_limit, user_limit, if is_active { 1 } else { 0 }, id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    // ============================================================
    // DISPOSITIVOS
    // ============================================================

    pub fn get_devices(&self, company_id: i32) -> Vec<Device> {
        let sql = if company_id > 0 {
            "SELECT rowid, AdbDeviceId, DeviceName, Brand, Model, DeviceIp, DevicePort, Status, BatteryLevel, CompanyId, DeviceNumber, Sector, EsferaDeviceId, CurrentAdbAddress, LastSeenUTC FROM ESF_Device WHERE CompanyId = ?1"
        } else {
            "SELECT rowid, AdbDeviceId, DeviceName, Brand, Model, DeviceIp, DevicePort, Status, BatteryLevel, CompanyId, DeviceNumber, Sector, EsferaDeviceId, CurrentAdbAddress, LastSeenUTC FROM ESF_Device"
        };

        let conn = match self.pooled_conn() {
            Ok(conn) => conn,
            Err(_) => return vec![],
        };
        let mut stmt = match conn.prepare_cached(sql) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let mapper = |row: &rusqlite::Row| {
            Ok(Device {
                id: row.get(0)?,
                serial: row.get(1)?,
                name: row.get(2)?,
                brand: row.get(3)?,
                model: row.get(4)?,
                ip: row.get(5)?,
                port: row.get(6)?,
                status: row.get(7)?,
                battery: row.get(8)?,
                company_id: row.get(9)?,
                device_number: row.get(10)?,
                sector: row.get(11)?,
                esfera_device_id: row.get(12)?,
                current_adb_address: row.get(13)?,
                last_seen_utc: row.get(14)?,
                via_tunnel: false,
            })
        };

        let rows = if company_id > 0 {
            stmt.query_map(params![company_id], mapper)
        } else {
            stmt.query_map([], mapper)
        };
        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    /// Salva o vínculo permanente do Nome, Setor e Número ao Hardware ID (EsferaDeviceId)
    pub fn save_device_identity(&self, esfera_id: &str, name: &str, sector: &str, num: i32, model: &str) -> Result<(), String> {
        if esfera_id.trim().is_empty() { return Ok(()); }
        let now = chrono::Utc::now().to_rfc3339();
        self.exec_retry(
            "INSERT INTO ESF_DeviceIdentity (EsferaDeviceId, CustomName, Sector, DeviceNumber, Model, UpdatedAt)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(EsferaDeviceId) DO UPDATE SET
                CustomName = CASE WHEN ?2 != '' THEN ?2 ELSE ESF_DeviceIdentity.CustomName END,
                Sector = CASE WHEN ?3 != '' THEN ?3 ELSE ESF_DeviceIdentity.Sector END,
                DeviceNumber = CASE WHEN ?4 > 0 THEN ?4 ELSE ESF_DeviceIdentity.DeviceNumber END,
                Model = CASE WHEN ?5 != '' THEN ?5 ELSE ESF_DeviceIdentity.Model END,
                UpdatedAt = ?6;",
            params![esfera_id, name, sector, num, model, now],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Obtém os dados de identidade permanente ancorados ao Hardware ID
    pub fn get_device_identity(&self, esfera_id: &str) -> Option<(String, String, i32, String)> {
        if esfera_id.trim().is_empty() { return None; }
        let conn = self.conn();
        conn.query_row(
            "SELECT CustomName, Sector, DeviceNumber, Model FROM ESF_DeviceIdentity WHERE EsferaDeviceId = ?1",
            params![esfera_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        ).ok()
    }

    /// Gera o menor número sequencial único global disponível (1, 2, 3...) para evitar saltos ou duplicatas
    pub fn get_next_device_number(&self) -> i32 {
        let conn = self.conn();
        let mut used = std::collections::HashSet::new();
        if let Ok(mut stmt) = conn.prepare("SELECT DeviceNumber FROM ESF_DeviceIdentity WHERE DeviceNumber > 0 UNION SELECT DeviceNumber FROM ESF_Device WHERE DeviceNumber > 0") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, i32>(0)) {
                for r in rows.flatten() {
                    used.insert(r);
                }
            }
        }
        for n in 1..=999 {
            if !used.contains(&n) {
                return n;
            }
        }
        1
    }

    pub fn update_device_config(&self, device: &Device) -> Result<(), String> {
        let target_comp = if device.company_id <= 0 { 1 } else { device.company_id };
        let serial = &device.serial;
        let esfera_id = device.esfera_device_id.as_deref().unwrap_or("");
        let adb_addr = device.current_adb_address.as_deref().unwrap_or("");

        // Ancora permanentemente na tabela ESF_DeviceIdentity para nunca perder o nome
        if !esfera_id.is_empty() {
            let _ = self.save_device_identity(esfera_id, &device.name, &device.sector, device.device_number, &device.model);
        }

        self.exec_retry(
            "UPDATE ESF_Device SET
                DeviceName = ?1,
                Model = ?2,
                Sector = ?3,
                DeviceNumber = ?4,
                EsferaDeviceId = CASE WHEN ?6 != '' THEN ?6 ELSE EsferaDeviceId END
             WHERE (CASE WHEN ?6 != ''
                        -- Item #40: com ID físico, só o cadastro desse ID (endereço velho de outro não conta)
                        THEN UPPER(EsferaDeviceId) = UPPER(?6)
                        ELSE (AdbDeviceId = ?5 OR CurrentAdbAddress = ?5 OR (?7 != '' AND CurrentAdbAddress = ?7))
                    END)
               AND CompanyId = ?8",
            params![
                device.name,
                device.model,
                device.sector,
                device.device_number,
                serial,
                esfera_id,
                adb_addr,
                target_comp,
            ],
        ).map_err(|e| e.to_string())?;

        Ok(())
    }

    pub fn upsert_device(&self, device: &Device) -> Result<(), String> {
        let target_comp = if device.company_id <= 0 { 1 } else { device.company_id };

        // Se existir identidade permanente na ESF_DeviceIdentity para este Hardware ID, sincroniza
        let (final_name, final_sector, final_num) = if let Some(ref esfera_id) = device.esfera_device_id {
            if let Some((saved_name, saved_sec, saved_num, _)) = self.get_device_identity(esfera_id) {
                // SOBERANIA DO OPERADOR: Nome existente é 100% IMUTÁVEL e PERPÉTUO
                (saved_name, saved_sec, saved_num)
            } else if !device.name.is_empty() && device.name != "Aparelho 1" && !device.name.starts_with("Aparelho ") {
                let _ = self.save_device_identity(esfera_id, &device.name, &device.sector, device.device_number, &device.model);
                (device.name.clone(), device.sector.clone(), device.device_number)
            } else {
                let next_num = self.get_next_device_number();
                let clean_id = esfera_id.replace("ESF-", "").to_uppercase().replace(':', "").replace('.', "");
                let gen_name = format!("Celular {}", if clean_id.is_empty() { next_num.to_string() } else { clean_id.chars().take(8).collect() });
                let _ = self.save_device_identity(esfera_id, &gen_name, &device.sector, next_num, &device.model);
                (gen_name, device.sector.clone(), next_num)
            }
        } else {
            (device.name.clone(), device.sector.clone(), device.device_number)
        };

        // EsferaDeviceId identifica o aparelho; IP:porta/USB são somente transporte.
        if let Some(ref esfera_id) = device.esfera_device_id {
            if !esfera_id.trim().is_empty() {
                let affected = self.exec_retry(
                    "UPDATE ESF_Device SET
                        DeviceName = CASE 
                            WHEN ?2 IS NOT NULL AND ?2 != '' THEN ?2 
                            WHEN ESF_Device.DeviceName IS NOT NULL AND ESF_Device.DeviceName != '' THEN ESF_Device.DeviceName
                            ELSE ?2 
                        END,
                        Brand=?1, Model=?3, DeviceIp=?4,
                        DevicePort=?5, Status=?6, BatteryLevel=?7,
                        CurrentAdbAddress=?8, LastSeenUTC=?9,
                        Sector=?12, DeviceNumber=?13
                     WHERE CompanyId=?10 AND EsferaDeviceId=?11",
                    params![device.brand, final_name, device.model, device.ip, device.port,
                        device.status, device.battery, device.current_adb_address,
                        device.last_seen_utc, target_comp, esfera_id, final_sector, final_num],
                ).map_err(|e| e.to_string())?;
                if affected > 0 {
                    // Item #40: online por ID confirmado -> o endereço é só deste aparelho.
                    if device.status == "online" {
                        if let Some(addr) = device.current_adb_address.as_deref().filter(|a| !a.trim().is_empty()) {
                            let conn = self.conn();
                            if let Ok(owners) = rowids_of_identity(&conn, esfera_id) {
                                let _ = Self::with_busy_retry(|| release_address_conflicts(&conn, &owners, addr, &device.ip));
                            }
                        }
                    }
                    return Ok(());
                }
            }
        }
        // 1.5. Cadastro antigo SEM ID físico no mesmo transporte exato. Item #40: nunca por DeviceIp
        // (volátil) e nunca um cadastro que já pertence a OUTRO ID físico.
        let target_addr = device.current_adb_address.as_deref().unwrap_or(&device.serial);
        if !target_addr.is_empty() {
            let affected = self.exec_retry(
                "UPDATE ESF_Device SET
                    Status = ?1,
                    BatteryLevel = ?2,
                    CurrentAdbAddress = ?3,
                    LastSeenUTC = ?4,
                    EsferaDeviceId = COALESCE(?5, EsferaDeviceId)
                 WHERE CompanyId = ?6 AND CurrentAdbAddress = ?3
                   AND (EsferaDeviceId IS NULL OR EsferaDeviceId = '')",
                params![
                    device.status,
                    device.battery,
                    target_addr,
                    device.last_seen_utc,
                    device.esfera_device_id,
                    target_comp,
                ],
            ).unwrap_or(0);
            if affected > 0 { return Ok(()); }
        }

        // 2. Se não encontrou linha existente por EsferaDeviceId, insere ou atualiza por AdbDeviceId.
        // Item #40: AdbDeviceId legado "ip:porta" de OUTRO aparelho não é sequestrado; o novo cadastro
        // usa o próprio ID físico como chave.
        let insert_key = match device.esfera_device_id.as_deref().map(str::trim).filter(|e| !e.is_empty()) {
            Some(eid) => {
                let other: Option<String> = self.conn().query_row(
                    "SELECT EsferaDeviceId FROM ESF_Device WHERE AdbDeviceId = ?1 AND COALESCE(EsferaDeviceId, '') != '' AND UPPER(EsferaDeviceId) != UPPER(?2)",
                    params![device.serial, eid], |r| r.get(0),
                ).optional().ok().flatten();
                if other.is_some() { eid.to_string() } else { device.serial.clone() }
            }
            None => device.serial.clone(),
        };
        self.exec_retry(
            "INSERT INTO ESF_Device (AdbDeviceId, DeviceName, Brand, Model, DeviceIp, DevicePort, Status, BatteryLevel, CompanyId, DeviceNumber, Sector, EsferaDeviceId, CurrentAdbAddress, LastSeenUTC)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)
            ON CONFLICT(AdbDeviceId) DO UPDATE SET
            DeviceName=CASE 
                WHEN ?2 IS NOT NULL AND ?2 != '' AND ?2 != 'Aparelho 1' THEN ?2
                WHEN ESF_Device.DeviceName IS NOT NULL AND ESF_Device.DeviceName != '' THEN ESF_Device.DeviceName
                WHEN excluded.DeviceName IS NOT NULL AND excluded.DeviceName != '' THEN excluded.DeviceName 
                ELSE ?2 
            END,
            Brand=excluded.Brand, Model=excluded.Model,
            DeviceIp=excluded.DeviceIp, DevicePort=excluded.DevicePort, Status=excluded.Status,
            BatteryLevel=excluded.BatteryLevel,
            DeviceNumber=CASE WHEN ?10 > 0 THEN ?10 WHEN ESF_Device.DeviceNumber > 0 THEN ESF_Device.DeviceNumber ELSE excluded.DeviceNumber END,
            Sector=CASE WHEN ?11 != '' THEN ?11 WHEN ESF_Device.Sector != '' THEN ESF_Device.Sector ELSE excluded.Sector END,
            EsferaDeviceId=COALESCE(excluded.EsferaDeviceId, ESF_Device.EsferaDeviceId),
            CurrentAdbAddress=excluded.CurrentAdbAddress, LastSeenUTC=excluded.LastSeenUTC;",
            params![
                insert_key,
                final_name,
                device.brand,
                device.model,
                device.ip,
                device.port,
                device.status,
                device.battery,
                target_comp,
                final_num,
                final_sector,
                device.esfera_device_id,
                device.current_adb_address,
                device.last_seen_utc,
            ],
        )
        .map_err(|e| e.to_string())?;
        if device.status == "online" {
            if let (Some(eid), Some(addr)) = (
                device.esfera_device_id.as_deref().filter(|e| !e.trim().is_empty()),
                device.current_adb_address.as_deref().filter(|a| !a.trim().is_empty()),
            ) {
                let conn = self.conn();
                if let Ok(owners) = rowids_of_identity(&conn, eid) {
                    let _ = Self::with_busy_retry(|| release_address_conflicts(&conn, &owners, addr, &device.ip));
                }
            }
        }
        Ok(())
    }

    /// Atualiza exclusivamente o status em tempo real e nível de bateria (ex: ao ficar offline),
    /// preservando 100% intactos o nome, setor, numeração e identidade do aparelho.
    pub fn set_device_runtime_state(
        &self,
        serial: &str,
        esfera_id: Option<&str>,
        company_id: i32,
        status: &str,
        battery: i32,
    ) {
        let target_comp = if company_id <= 0 { 1 } else { company_id };
        let eid = esfera_id.unwrap_or("").trim();
        let _ = self.exec_retry(
            "UPDATE ESF_Device SET Status = ?1, BatteryLevel = ?2
             WHERE CompanyId = ?3
               AND (AdbDeviceId = ?4 OR (?5 != '' AND EsferaDeviceId = ?5))",
            params![status, battery, target_comp, serial, eid],
        );
    }


    /// Atualiza imediatamente o IP volátil e status online de um dispositivo usando o EsferaDeviceId perpétuo como única fonte da verdade
    pub fn update_device_network_by_id(&self, device_id: &str, ip: &str, port: i32) -> Result<(), String> {
        let adb_address = format!("{}:{}", ip, port);
        let upper_id = device_id.to_uppercase();
        let now = chrono::Utc::now().to_rfc3339();

        let _ = self.exec_retry(
            "UPDATE ESF_Device SET
                CurrentAdbAddress = ?1,
                DeviceIp = ?2,
                DevicePort = ?3,
                Status = 'online',
                LastSeenUTC = ?4
             WHERE EsferaDeviceId = ?5 OR UPPER(EsferaDeviceId) = ?6
                OR AdbDeviceId = ?5 OR UPPER(AdbDeviceId) = ?6",
            params![adb_address, ip, port, now, device_id, upper_id],
        );

        let _ = self.exec_retry(
            "UPDATE ESF_DeviceIdentity SET
                CurrentAdbAddress = ?1,
                DeviceIp = ?2,
                DevicePort = ?3,
                Status = 'online',
                LastSeenUTC = ?4
             WHERE EsferaDeviceId = ?5 OR UPPER(EsferaDeviceId) = ?6",
            params![adb_address, ip, port, now, device_id, upper_id],
        );

        // Item #40: o IP é de quem se apresentou com este ID; quem ainda apontava para ele perde o vínculo.
        let conn = self.conn();
        let mut owners = rowids_of_identity(&conn, device_id).map_err(|e| e.to_string())?;
        if let Ok(mut stmt) = conn.prepare("SELECT rowid FROM ESF_Device WHERE UPPER(AdbDeviceId) = ?1") {
            if let Ok(rows) = stmt.query_map(params![upper_id], |r| r.get::<_, i64>(0)) {
                owners.extend(rows.flatten());
            }
        }
        let _ = Self::with_busy_retry(|| release_address_conflicts(&conn, &owners, &adb_address, ip));

        Ok(())
    }

    pub fn get_all_devices(&self) -> Vec<Device> {
        let conn = self.conn();
        let mut stmt = match conn.prepare_cached(
            "SELECT rowid, AdbDeviceId, DeviceName, Brand, Model, DeviceIp, DevicePort, Status, BatteryLevel, CompanyId, DeviceNumber, Sector, EsferaDeviceId, CurrentAdbAddress, LastSeenUTC FROM ESF_Device"
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map([], |row| {
            Ok(Device {
                id: row.get(0)?,
                serial: row.get(1)?,
                name: row.get(2)?,
                brand: row.get(3)?,
                model: row.get(4)?,
                ip: row.get(5)?,
                port: row.get(6)?,
                status: row.get(7)?,
                battery: row.get(8)?,
                company_id: row.get(9)?,
                device_number: row.get(10)?,
                sector: row.get(11)?,
                esfera_device_id: row.get(12)?,
                current_adb_address: row.get(13)?,
                last_seen_utc: row.get(14)?,
                via_tunnel: false,
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }
    pub fn delete_device(&self, serial: &str) -> Result<(), String> {
        let conn = self.conn();
        // Item #40: o endereço só identifica o cadastro quando nenhum casa pelo serial/ID; assim um
        // endereço velho repetido nunca apaga outro aparelho junto.
        let by_id: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM ESF_Device WHERE AdbDeviceId = ?1 OR EsferaDeviceId = ?1)",
            params![serial], |r| r.get(0),
        ).unwrap_or(false);
        let target = if by_id { "AdbDeviceId = ?1 OR EsferaDeviceId = ?1" } else { "CurrentAdbAddress = ?1" };
        let _ = conn.execute(
            &format!("DELETE FROM ESF_DeviceIdentity WHERE EsferaDeviceId = ?1 OR EsferaDeviceId IN (SELECT EsferaDeviceId FROM ESF_Device WHERE {target});"),
            params![serial],
        );
        conn.execute(
            &format!("DELETE FROM ESF_Device WHERE {target};"),
            params![serial],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Item #40: `device_id` é o ID físico CONFIRMADO de quem está em `adb_address` (check-in do próprio
    /// aparelho ou leitura do ID nesse endereço). Casa só por ID / serial físico, NUNCA por IP ou endereço
    /// velho, e solta o endereço de qualquer outro cadastro que ainda apontava para ele.
    pub fn process_checkin(&self, device_id: &str, adb_address: &str, ip: &str, port: u16, now: &str, adb_serial: &str) -> Result<usize, String> {
        let upper_id = device_id.trim().to_uppercase();
        let upper_serial = adb_serial.trim().to_uppercase();
        if upper_id.is_empty() && upper_serial.is_empty() { return Ok(0); }
        let conn = self.conn();
        let owners: Vec<i64> = {
            let mut stmt = conn.prepare(
                "SELECT rowid FROM ESF_Device
                 WHERE (?1 != '' AND (UPPER(EsferaDeviceId) = ?1 OR UPPER(AdbDeviceId) = ?1))
                    OR (?2 != '' AND UPPER(AdbDeviceId) = ?2
                        AND (EsferaDeviceId IS NULL OR EsferaDeviceId = '' OR UPPER(EsferaDeviceId) = ?1))"
            ).map_err(|e| e.to_string())?;
            let rows = stmt.query_map(params![upper_id, upper_serial], |r| r.get::<_, i64>(0)).map_err(|e| e.to_string())?;
            rows.collect::<rusqlite::Result<Vec<i64>>>().map_err(|e| e.to_string())?
        };
        if owners.is_empty() { return Ok(0); }
        for rowid in &owners {
            Self::with_busy_retry(|| conn.execute(
                "UPDATE ESF_Device SET
                    CurrentAdbAddress = ?1,
                    Status = 'online',
                    LastSeenUTC = ?2,
                    DeviceIp = ?3,
                    DevicePort = ?4,
                    EsferaDeviceId = COALESCE(NULLIF(EsferaDeviceId, ''), ?5)
                 WHERE rowid = ?6",
                params![adb_address, now, ip, port, device_id, rowid],
            )).map_err(|e| e.to_string())?;
        }
        Self::with_busy_retry(|| release_address_conflicts(&conn, &owners, adb_address, ip)).map_err(|e| e.to_string())?;
        Ok(owners.len())
    }

    /// Check-in de um ID que o banco ainda não conhece: NUNCA herda o cadastro de outro aparelho só
    /// porque o IP/endereço bate (Item #40). Casa por ID/serial físico; senão cria pelo ID, com nome
    /// derivado do ID (o IP é volátil e não nomeia aparelho).
    pub fn insert_unknown_device(&self, device_id: &str, adb_address: &str, ip: &str, port: u16, now: &str, adb_serial: &str) -> Result<usize, String> {
        let affected = self.process_checkin(device_id, adb_address, ip, port, now, adb_serial)?;
        if affected > 0 {
            return Ok(affected);
        }
        if device_id.trim().is_empty() { return Ok(0); }

        let final_adb_id = if !adb_serial.is_empty() { adb_serial.to_string() } else { device_id.to_string() };
        let name = format!("Celular {}", device_id.trim().trim_start_matches("ESF-").chars().take(8).collect::<String>().to_uppercase());
        let inserted = self.exec_retry(
            "INSERT INTO ESF_Device (AdbDeviceId, EsferaDeviceId, DeviceName, Brand, Model, DeviceIp, DevicePort, Status, BatteryLevel, CompanyId, DeviceNumber, Sector, CurrentAdbAddress, LastSeenUTC)
             VALUES (?1, ?2, ?3, 'Android', 'Smartphone', ?4, ?5, 'online', 100, 1, 0, 'junior', ?6, ?7)",
            params![final_adb_id, device_id, name, ip, port, adb_address, now],
        ).map_err(|e| e.to_string())?;
        let conn = self.conn();
        let owners = rowids_of_identity(&conn, device_id).map_err(|e| e.to_string())?;
        let _ = Self::with_busy_retry(|| release_address_conflicts(&conn, &owners, adb_address, ip));
        Ok(inserted)
    }

    /// Marca online o cadastro `rowid` em `adb_addr`. Chamar SÓ depois de confirmar que o ID físico
    /// lido nesse endereço é o deste cadastro (Item #40); os outros cadastros perdem o endereço.
    pub fn mark_device_online(&self, rowid: i32, adb_addr: &str) -> Result<(), String> {
        let ip = lan_ip_of(adb_addr);
        let conn = self.conn();
        Self::with_busy_retry(|| conn.execute(
            "UPDATE ESF_Device SET Status = 'online', CurrentAdbAddress = ?1,
                DeviceIp = CASE WHEN ?2 != '' THEN ?2 ELSE DeviceIp END
             WHERE rowid = ?3",
            params![adb_addr, ip, rowid],
        )).map_err(|e| e.to_string())?;
        let mut owners = vec![i64::from(rowid)];
        let own_id: Option<String> = conn.query_row("SELECT EsferaDeviceId FROM ESF_Device WHERE rowid = ?1", params![rowid], |r| r.get(0)).optional().ok().flatten().flatten();
        if let Some(eid) = own_id.filter(|e| !e.trim().is_empty()) {
            owners.extend(rowids_of_identity(&conn, &eid).unwrap_or_default());
        }
        Self::with_busy_retry(|| release_address_conflicts(&conn, &owners, adb_addr, &ip)).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Item #40: o aparelho de ID físico `esfera_id` foi CONFIRMADO em `adb_address` (USB ou `ip:porta`).
    /// Só o cadastro dele recebe endereço, IP, online, bateria e visto-em; qualquer outro cadastro que
    /// apontava para o mesmo `ip:porta`/IP fica offline e sem o vínculo velho. Devolve quantos
    /// cadastros são do aparelho (0 = ainda não cadastrado, mas os outros já foram soltos).
    pub fn bind_verified_address(&self, esfera_id: &str, adb_address: &str, battery: Option<i32>, now: &str) -> Result<usize, String> {
        let id = esfera_id.trim();
        let addr = adb_address.trim();
        if id.is_empty() || addr.is_empty() { return Err("ID físico ausente: nada foi vinculado".into()); }
        let ip = lan_ip_of(addr);
        let port: Option<i32> = if ip.is_empty() { None } else { addr.rsplit_once(':').and_then(|(_, p)| p.parse::<i32>().ok()) };
        let conn = self.conn();
        let owners = rowids_of_identity(&conn, id).map_err(|e| e.to_string())?;
        for rowid in &owners {
            Self::with_busy_retry(|| conn.execute(
                "UPDATE ESF_Device SET
                    CurrentAdbAddress = ?1,
                    DeviceIp = CASE WHEN ?2 != '' THEN ?2 ELSE DeviceIp END,
                    DevicePort = COALESCE(?3, DevicePort),
                    Status = 'online',
                    BatteryLevel = COALESCE(?4, BatteryLevel),
                    LastSeenUTC = ?5
                 WHERE rowid = ?6",
                params![addr, ip, port, battery, now, rowid],
            )).map_err(|e| e.to_string())?;
        }
        Self::with_busy_retry(|| release_address_conflicts(&conn, &owners, addr, &ip)).map_err(|e| e.to_string())?;
        Ok(owners.len())
    }

    /// Item #40: o ID físico lido em `adb_address` NÃO é o do cadastro `rowid` (DHCP deu o IP a outro
    /// aparelho): o cadastro perde o vínculo velho e fica offline sem bateria.
    pub fn release_stale_address(&self, rowid: i32, adb_address: &str) -> Result<usize, String> {
        let addr = adb_address.trim();
        let ip = lan_ip_of(addr);
        let prefix = if ip.is_empty() { String::new() } else { format!("{}:", ip) };
        self.exec_retry(
            "UPDATE ESF_Device SET
                CurrentAdbAddress = CASE WHEN CurrentAdbAddress = ?1 OR (?3 != '' AND substr(CurrentAdbAddress, 1, length(?3)) = ?3) THEN NULL ELSE CurrentAdbAddress END,
                DeviceIp = CASE WHEN ?2 != '' AND DeviceIp = ?2 THEN '' ELSE DeviceIp END,
                Status = 'offline',
                BatteryLevel = 0
             WHERE rowid = ?4",
            params![addr, ip, prefix, rowid],
        ).map_err(|e| e.to_string())
    }

    /// Item #40, saneamento de boot: cadastros de aparelhos DIFERENTES que dividem o mesmo
    /// `CurrentAdbAddress` ou o mesmo IP de rede local não ficam online sem prova. Todos voltam a
    /// offline sem bateria; a sincronização pelo ID físico religa só o dono verdadeiro e solta o
    /// vínculo velho dos outros.
    pub fn sanitize_address_collisions(&self) -> Result<usize, String> {
        self.exec_retry(
            "UPDATE ESF_Device SET Status = 'offline', BatteryLevel = 0
             WHERE rowid IN (
                SELECT d.rowid FROM ESF_Device d
                WHERE EXISTS (
                    SELECT 1 FROM ESF_Device o
                    WHERE o.rowid != d.rowid
                      AND COALESCE(NULLIF(UPPER(o.EsferaDeviceId), ''), '#' || o.rowid) != COALESCE(NULLIF(UPPER(d.EsferaDeviceId), ''), '#' || d.rowid)
                      AND ((COALESCE(d.CurrentAdbAddress, '') != '' AND o.CurrentAdbAddress = d.CurrentAdbAddress)
                        OR (COALESCE(d.DeviceIp, '') != '' AND d.DeviceIp NOT LIKE '127.%' AND d.DeviceIp != '0.0.0.0' AND o.DeviceIp = d.DeviceIp))
                )
             )",
            &[],
        ).map_err(|e| e.to_string())
    }

    pub fn update_device_esfera_id(&self, serial_or_address: &str, esfera_id: &str) -> Result<(), String> {
        // Item #40: só o cadastro deste transporte que ainda NÃO tem outro ID físico recebe o ID lido;
        // um endereço velho de outro aparelho nunca troca a identidade dele.
        self.conn().execute(
            "UPDATE ESF_Device SET EsferaDeviceId = ?1
             WHERE (AdbDeviceId = ?2 OR CurrentAdbAddress = ?2)
               AND (EsferaDeviceId IS NULL OR EsferaDeviceId = '' OR UPPER(EsferaDeviceId) = UPPER(?1))",
            params![esfera_id, serial_or_address],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn mark_stale_devices_offline(&self, timeout_seconds: i32) -> Result<usize, String> {
        let sql = format!(
            "UPDATE ESF_Device SET Status = 'offline'
             WHERE EsferaDeviceId IS NOT NULL
             AND Status = 'online'
             AND LastSeenUTC IS NOT NULL
             AND datetime(LastSeenUTC) < datetime('now', '-{} seconds')",
            timeout_seconds
        );
        self.exec_retry(&sql, &[]).map_err(|e| e.to_string())
    }

    pub fn get_device_by_esfera_id(&self, esfera_device_id: &str) -> Option<Device> {
        let conn = self.conn();
        let mut stmt = conn.prepare_cached(
            "SELECT rowid, AdbDeviceId, DeviceName, Brand, Model, DeviceIp, DevicePort, Status, BatteryLevel, CompanyId, DeviceNumber, Sector, EsferaDeviceId, CurrentAdbAddress, LastSeenUTC
             FROM ESF_Device WHERE EsferaDeviceId = ?1"
        ).ok()?;

        stmt.query_row(params![esfera_device_id], |row| {
            Ok(Device {
                id: row.get(0)?,
                serial: row.get(1)?,
                name: row.get(2)?,
                brand: row.get(3)?,
                model: row.get(4)?,
                ip: row.get(5)?,
                port: row.get(6)?,
                status: row.get(7)?,
                battery: row.get(8)?,
                company_id: row.get(9)?,
                device_number: row.get(10)?,
                sector: row.get(11)?,
                esfera_device_id: row.get(12)?,
                current_adb_address: row.get(13)?,
                last_seen_utc: row.get(14)?,
                via_tunnel: false,
            })
        }).ok()
    }

    // ============================================================
    // CAMPANHAS (com soft delete)
    // ============================================================

    /// Aparelhos do disparo: os selecionados em campanha rodando ou pausada (não excluída), pelo
    /// `AdbDeviceId` (a chave da tela ligada) e pelo id do Esfera. Eles ficam sempre com a tela acesa,
    /// inclusive com o Esfera fechado (dono 03/12).
    pub fn dispatch_device_keys(&self) -> Result<std::collections::HashSet<String>, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT SelectedDevices FROM ESF_Campaign WHERE Status IN ('running','paused') AND ExcluidoEm IS NULL")
            .map_err(|e| e.to_string())?;
        let lists: Vec<String> = stmt.query_map([], |r| r.get::<_, Option<String>>(0))
            .map_err(|e| e.to_string())?
            .filter_map(|r| r.ok().flatten()).collect();
        let ids: std::collections::HashSet<String> = lists.iter()
            .flat_map(|raw| serde_json::from_str::<Vec<String>>(raw).unwrap_or_default())
            .map(|id| id.trim().to_string()).filter(|id| !id.is_empty()).collect();
        let mut keys = ids.clone();
        let mut dev = conn.prepare("SELECT AdbDeviceId, coalesce(EsferaDeviceId,'') FROM ESF_Device").map_err(|e| e.to_string())?;
        let rows = dev.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map_err(|e| e.to_string())?;
        for (serial, esfera) in rows.flatten() {
            if ids.contains(&serial) || (!esfera.is_empty() && ids.contains(&esfera)) { keys.insert(serial); }
        }
        Ok(keys)
    }

    pub fn get_campaigns(&self, company_id: i32) -> Vec<Campaign> {
        let conn = self.conn();
        let mut stmt = match conn.prepare_cached(
            "SELECT CampaignId, CampaignName, MessageGreeting, MessageBody, MessageClosing, DelayMin, DelayMax, UseSpintax, UseAI, AiModel, AiPrompt, Status, TotalContacts, SentContacts, FailedContacts, CompanyId, UpdatedAt, SelectedDevices, AiProvider, PauseReason, ReturnNumber
             FROM ESF_Campaign WHERE CompanyId = ?1 AND ExcluidoEm IS NULL"
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![company_id], |row| {
            Ok(Campaign {
                id: row.get(0)?,
                name: row.get(1)?,
                greeting: row.get(2)?,
                message: row.get(3)?,
                closing: row.get(4)?,
                delay_min: row.get(5)?,
                delay_max: row.get(6)?,
                use_spintax: row.get::<_, i32>(7)? == 1,
                use_ai: row.get::<_, i32>(8)? == 1,
                ai_model: row.get(9)?,
                ai_provider: row.get(18)?,
                ai_prompt: row.get(10)?,
                device_ids: serde_json::from_str(&row.get::<_, String>(17)?).unwrap_or_default(),
                status: row.get(11)?,
                contacts_count: row.get(12)?,
                sent_count: row.get(13)?,
                failed_count: row.get(14)?,
                company_id: row.get(15)?,
                updated_at: row.get(16)?,
                pause_reason: row.get::<_, Option<String>>(19)?.filter(|r| !r.trim().is_empty()),
                return_number: row.get(20)?,
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    pub fn device_has_open_campaign(&self, company: i32, serial: &str, esfera_id: Option<&str>) -> Result<bool, String> {
        let conn = self.conn();
        let mut q = conn.prepare("SELECT SelectedDevices FROM ESF_Campaign WHERE CompanyId=?1 AND ExcluidoEm IS NULL AND Status IN ('running','paused')").map_err(|e|e.to_string())?;
        let rows = q.query_map(params![company], |r|r.get::<_,String>(0)).map_err(|e|e.to_string())?;
        for row in rows {
            let text = row.map_err(|e|e.to_string())?;
            let ids: Vec<String> = serde_json::from_str(&text).map_err(|e|e.to_string())?;
            if ids.iter().any(|id| id == serial || esfera_id == Some(id.as_str())) { return Ok(true); }
        }
        Ok(false)
    }

    pub fn get_campaign_company_id(&self, campaign_id: i32) -> Option<i32> {
        self.conn().query_row(
            "SELECT CompanyId FROM ESF_Campaign WHERE CampaignId=?1 AND ExcluidoEm IS NULL",
            params![campaign_id], |row| row.get(0),
        ).ok()
    }

    fn validate_campaign_return_number(&self, c: &Campaign) -> Result<(), String> {
        if c.return_number.is_empty() { return Ok(()); }
        if c.return_number == "*" {
            return if c.device_ids.is_empty() {
                Err("Selecione ao menos um aparelho para ativar o retorno da campanha.".into())
            } else { Ok(()) };
        }
        if !c.return_number.chars().all(|v| v.is_ascii_digit())
            || !matches!(c.return_number.len(), 12 | 13) || !c.return_number.starts_with("55")
            || c.return_number.as_bytes()[2] == b'0' {
            return Err("Selecione um número brasileiro de retorno com DDI 55 e somente dígitos.".into());
        }
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT chip.PhoneNumber,d.AdbDeviceId,d.EsferaDeviceId
            FROM ESF_Chip chip JOIN ESF_Device d ON d.rowid=chip.DeviceId
            JOIN ESF_Company empresa ON empresa.CompanyId=d.CompanyId AND empresa.IsActive=1
            WHERE d.CompanyId=?1 AND chip.ExcluidoEm IS NULL").map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![c.company_id], |r| Ok((r.get::<_,String>(0)?,r.get::<_,String>(1)?,r.get::<_,Option<String>>(2)?))).map_err(|e| e.to_string())?;
        for row in rows {
            let (phone, serial, identity) = row.map_err(|e| e.to_string())?;
            if same_dispatch_number(&phone, &c.return_number)
                && c.device_ids.iter().any(|id| id == &serial || identity.as_ref() == Some(id)) {
                return Ok(());
            }
        }
        Err("O número de retorno deve pertencer a um aparelho selecionado nesta empresa.".into())
    }

    pub fn veritas_dispatch_snapshot(&self) -> Result<VeritasDispatchSnapshot, String> {
        use std::collections::HashMap;
        let conn = self.conn();
        let empresas = {
            // Inclui empresas sem vínculo e desativadas para revogar a publicação anterior.
            let mut stmt = conn.prepare("SELECT CompanyId FROM ESF_Company WHERE CompanyId>0 ORDER BY CompanyId").map_err(|e| e.to_string())?;
            let rows = stmt.query_map([], |r| r.get::<_,i32>(0)).map_err(|e| e.to_string())?;
            rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e| e.to_string())?
        };
        // Guarda somente a tentativa enviada mais recente de cada campanha e chave de telefone.
        let mut attempts = HashMap::new();
        {
            let mut stmt = conn.prepare("SELECT a.CompanyId,a.CampaignId,a.PhoneDigits,a.SourceNumber,
                    chip.PhoneNumber,CAST(strftime('%s',a.CreatedAt) AS INTEGER)
                FROM ESF_ChipAttempt a LEFT JOIN ESF_Chip chip ON chip.ChipId=a.ChipId
                WHERE a.Purpose='campaign' AND a.Outcome='enviado'
                ORDER BY a.CreatedAt DESC,a.AttemptId DESC").map_err(|e| e.to_string())?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_,i32>(0)?,r.get::<_,i32>(1)?,
                r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,Option<String>>(4)?,
                r.get::<_,Option<i64>>(5)?))).map_err(|e| e.to_string())?;
            for row in rows {
                let (company, campaign, phone, source, chip_phone, created) = row.map_err(|e| e.to_string())?;
                attempts.entry((company,campaign,phone)).or_insert((source,chip_phone,created));
            }
        }
        // O envio antigo sem origem só pode usar o aparelho único da campanha, na mesma empresa.
        let mut device_numbers = HashMap::new();
        {
            let mut stmt = conn.prepare("SELECT d.CompanyId,d.AdbDeviceId,d.EsferaDeviceId,
                    (SELECT chip.PhoneNumber FROM ESF_Chip chip
                     WHERE chip.DeviceId=d.rowid AND chip.ExcluidoEm IS NULL
                     ORDER BY chip.ChipId DESC LIMIT 1)
                FROM ESF_Device d").map_err(|e| e.to_string())?;
            let rows = stmt.query_map([], |r| Ok((r.get::<_,i32>(0)?,r.get::<_,String>(1)?,
                r.get::<_,Option<String>>(2)?,r.get::<_,Option<String>>(3)?))).map_err(|e| e.to_string())?;
            for row in rows {
                let (company, serial, identity, phone) = row.map_err(|e| e.to_string())?;
                device_numbers.insert((company,serial), phone.clone());
                if let Some(identity) = identity.filter(|id| !id.is_empty()) {
                    device_numbers.insert((company,identity), phone);
                }
            }
        }
        let mut stmt = conn.prepare("SELECT c.CompanyId,c.CampaignId,c.ReturnNumber,c.SelectedDevices,
                contact.Phone,CAST(strftime('%s',contact.SentAt) AS INTEGER)
            FROM ESF_Contact contact JOIN ESF_Campaign c ON c.CampaignId=contact.CampaignId
            JOIN ESF_Company empresa ON empresa.CompanyId=c.CompanyId AND empresa.IsActive=1
            WHERE contact.SentAt IS NOT NULL AND contact.Status IN ('sent','replied','partial','incomplete')
              AND contact.ExcluidoEm IS NULL AND c.ExcluidoEm IS NULL
              AND c.ReturnNumber<>'' AND c.CompanyId>0").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_,i32>(0)?,r.get::<_,i32>(1)?,
            r.get::<_,String>(2)?,r.get::<_,String>(3)?,r.get::<_,String>(4)?,
            r.get::<_,Option<i64>>(5)?))).map_err(|e| e.to_string())?;
        let mut vinculos = Vec::new();
        for row in rows {
            let (company, campaign, return_number, selected, phone, sent_at) = row.map_err(|e| e.to_string())?;
            let Some(telefone) = normalize_brazil_phone(&phone) else { continue };
            let attempt = attempts.get(&(company,campaign,Self::opt_out_key(&phone)));
            let attempt_source = attempt.and_then(|(source, chip_phone, _)| {
                if !source.trim().is_empty() { Some(source.as_str()) }
                else { chip_phone.as_deref().filter(|p| !p.trim().is_empty()) }
            });
            let fallback;
            let source = if let Some(source) = attempt_source { source } else {
                let ids: Vec<String> = serde_json::from_str(&selected).unwrap_or_default();
                if ids.len() != 1 { continue; }
                fallback = device_numbers.get(&(company,ids[0].clone())).and_then(|p| p.as_ref());
                let Some(source) = fallback else { continue };
                source.as_str()
            };
            let Some(numero_disparo) = normalize_brazil_phone(source) else { continue };
            if return_number != "*" && !same_dispatch_number(&numero_disparo, &return_number) { continue; }
            let Some(enviado_em) = (match attempt { Some((_,_,created)) => *created, None => sent_at }) else { continue };
            vinculos.push(VeritasDispatchLink { empresa_id:company, campanha_id:campaign, numero_disparo, telefone, enviado_em });
        }
        vinculos.sort();
        vinculos.dedup();
        if vinculos.len() > 50_000 {
            vinculos.sort_by(|a,b| b.enviado_em.cmp(&a.enviado_em).then_with(|| a.cmp(b)));
            vinculos.truncate(50_000);
            vinculos.sort();
        }
        Ok(VeritasDispatchSnapshot { schema:2, empresas, atualizado_em:chrono::Utc::now().timestamp(), telefones:Vec::new(), vinculos })
    }

    pub fn create_campaign(&self, c: &Campaign) -> Result<i32, String> {
        self.validate_campaign_return_number(c)?;
        // O id é lido na mesma conexão do INSERT (outra gravação no meio trocaria o last_insert_rowid).
        let conn = self.conn();
        conn.execute(
            "INSERT INTO ESF_Campaign (CampaignName, MessageGreeting, MessageBody, MessageClosing, DelayMin, DelayMax, UseSpintax, UseAI, AiModel, AiPrompt, Status, TotalContacts, SentContacts, FailedContacts, CompanyId, SelectedDevices, AiProvider, ReturnNumber)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18);",
            params![
                c.name,
                c.greeting,
                c.message,
                c.closing,
                c.delay_min,
                c.delay_max,
                if c.use_spintax { 1 } else { 0 },
                if c.use_ai { 1 } else { 0 },
                c.ai_model,
                c.ai_prompt,
                c.status,
                c.contacts_count,
                c.sent_count,
                c.failed_count,
                c.company_id,
                serde_json::to_string(&c.device_ids).map_err(|e| e.to_string())?,
                c.ai_provider,
                c.return_number,
            ]
        ).map_err(|e| e.to_string())?;
        Ok(conn.last_insert_rowid() as i32)
    }

    pub fn get_running_campaigns(&self) -> Result<Vec<Campaign>> {
        let conn = self.pooled_conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT CampaignId, CampaignName, MessageGreeting, MessageBody, MessageClosing, DelayMin, DelayMax, UseSpintax, UseAI, AiModel, AiPrompt, Status, TotalContacts, SentContacts, FailedContacts, CompanyId, UpdatedAt, SelectedDevices, AiProvider, PauseReason, ReturnNumber FROM ESF_Campaign WHERE Status = 'running' AND ExcluidoEm IS NULL"
        )?;

        let rows = stmt.query_map([], |row| {
            Ok(Campaign {
                id: row.get(0)?,
                name: row.get(1)?,
                greeting: row.get(2)?,
                message: row.get(3)?,
                closing: row.get(4)?,
                delay_min: row.get(5)?,
                delay_max: row.get(6)?,
                use_spintax: row.get::<_, i32>(7)? == 1,
                use_ai: row.get::<_, i32>(8)? == 1,
                ai_model: row.get(9)?,
                ai_provider: row.get(18)?,
                ai_prompt: row.get(10)?,
                device_ids: serde_json::from_str(&row.get::<_, String>(17)?).unwrap_or_default(),
                status: row.get(11)?,
                contacts_count: row.get(12)?,
                sent_count: row.get(13)?,
                failed_count: row.get(14)?,
                company_id: row.get(15)?,
                updated_at: row.get(16)?,
                pause_reason: row.get::<_, Option<String>>(19)?.filter(|r| !r.trim().is_empty()),
                return_number: row.get(20)?,
            })
        })?;

        Ok(rows.filter_map(|r| r.ok()).collect())
    }

    pub fn increment_campaign_sent_count(&self, campaign_id: i32) -> Result<()> {
        self.exec_retry(
            "UPDATE ESF_Campaign SET SentContacts = SentContacts + 1, UpdatedAt = datetime('now') WHERE CampaignId = ?1",
            params![campaign_id],
        )?;
        Ok(())
    }

    pub fn update_campaign(&self, c: &Campaign) -> Result<(), String> {
        self.validate_campaign_return_number(c)?;
        let updated = self.conn().execute(
            "UPDATE ESF_Campaign SET CampaignName=?1, MessageGreeting=?2, MessageBody=?3, MessageClosing=?4,
             DelayMin=?5, DelayMax=?6, UseSpintax=?7, UseAI=?8, AiModel=?9, AiPrompt=?10,
             SelectedDevices=?11, AiProvider=?12, ReturnNumber=?15, UpdatedAt=datetime('now')
             WHERE CampaignId=?13 AND CompanyId=?14 AND ExcluidoEm IS NULL;",
            params![
                c.name, c.greeting, c.message, c.closing,
                c.delay_min, c.delay_max,
                if c.use_spintax { 1 } else { 0 },
                if c.use_ai { 1 } else { 0 },
                c.ai_model, c.ai_prompt,
                serde_json::to_string(&c.device_ids).map_err(|e| e.to_string())?,
                c.ai_provider,
                c.id,
                c.company_id,
                c.return_number,
            ]
        ).map_err(|e| e.to_string())?;
        if updated == 0 { return Err("Campanha não encontrada nesta empresa.".to_string()); }
        Ok(())
    }

    pub fn soft_delete_campaign(&self, id: i32) -> Result<(), String> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE;").map_err(|e| e.to_string())?;
        let result = (|| -> Result<(), String> {
            let changed = conn.execute(
                "UPDATE ESF_Campaign SET ExcluidoEm=datetime('now'), Status='stopped' WHERE CampaignId=?1 AND ExcluidoEm IS NULL AND Status != 'running';",
                params![id],
            ).map_err(|e| e.to_string())?;
            if changed == 0 {
                return Err("Campanha não encontrada ou em andamento. Pare a campanha antes de excluí-la.".to_string());
            }
            conn.execute(
                "UPDATE ESF_Contact SET ExcluidoEm=datetime('now') WHERE CampaignId=?1 AND ExcluidoEm IS NULL;",
                params![id],
            ).map_err(|e| e.to_string())?;
            Ok(())
        })();
        match result {
            Ok(()) => conn.execute_batch("COMMIT;").map_err(|e| { let _ = conn.execute_batch("ROLLBACK;"); e.to_string() }),
            Err(e) => { let _ = conn.execute_batch("ROLLBACK;"); Err(e) }
        }
    }

    /// Muda o status pela ação do operador ou do motor (iniciar, pausar, parar, concluir) e apaga o
    /// motivo de pausa automática anterior.
    /// Motivo gravado nas campanhas que estavam rodando quando o Esfera reabriu.
    pub const PAUSA_ABERTURA: &'static str = "Esfera reaberto: a campanha não volta sozinha. Confira e retome.";

    /// Item 223 (09/12): na abertura do Esfera, toda campanha "running" vira "paused" com o motivo.
    /// Régua ("system"), pausadas e concluídas não mudam. Devolve quantas pausou.
    pub fn pause_running_campaigns_on_start(&self) -> Result<usize, String> {
        self.conn().execute(
            "UPDATE ESF_Campaign SET Status='paused', PauseReason=?1, UpdatedAt=datetime('now') WHERE Status='running' AND ExcluidoEm IS NULL",
            params![Self::PAUSA_ABERTURA],
        ).map_err(|e| e.to_string())
    }

    pub fn set_campaign_status(&self, id: i32, status: &str) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_Campaign SET Status=?1, PauseReason='', UpdatedAt=datetime('now') WHERE CampaignId=?2 AND ExcluidoEm IS NULL;",
            params![status, id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Pausa automática do motor com o motivo, só se a campanha ainda estiver rodando (não passa por
    /// cima de uma pausa ou parada do operador). Devolve se pausou.
    pub fn pause_campaign_auto(&self, id: i32, reason: &str) -> Result<bool, String> {
        let reason: String = reason.trim().chars().take(500).collect();
        self.conn().execute(
            "UPDATE ESF_Campaign SET Status='paused', PauseReason=?2, UpdatedAt=datetime('now') WHERE CampaignId=?1 AND Status='running' AND ExcluidoEm IS NULL;",
            params![id, reason],
        ).map(|n| n > 0).map_err(|e| e.to_string())
    }

    // ============================================================
    // AUTOMAÇÕES (com soft delete)
    // ============================================================

    pub fn get_automations(&self, company_id: i32) -> Vec<AutomationRule> {
        let conn = self.conn();
        let mut stmt = match conn.prepare_cached(
            "SELECT RuleId, RuleName, Keyword, ResponseText, IsActive, TriggeredCount, CompanyId,
             COALESCE(TriggerType,'keyword'), COALESCE(ActionType,'send_response'),
             COALESCE(TriggerConfig,'{}'), COALESCE(ActionConfig,'{}'), COALESCE(Sector,'junior')
             FROM ESF_AutomationRule WHERE CompanyId = ?1 AND ExcluidoEm IS NULL"
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![company_id], |row| {
            Ok(AutomationRule {
                id: row.get(0)?,
                name: row.get(1)?,
                keyword: row.get(2)?,
                response: row.get(3)?,
                active: row.get::<_, i32>(4)? == 1,
                triggered_count: row.get(5)?,
                company_id: row.get(6)?,
                trigger_type: row.get(7)?,
                action_type: row.get(8)?,
                trigger_config: row.get(9)?,
                action_config: row.get(10)?,
                sector: row.get(11)?,
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    pub fn create_automation(&self, a: &AutomationRule) -> Result<i32, String> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO ESF_AutomationRule (RuleName, Keyword, ResponseText, IsActive, TriggeredCount, CompanyId,
             TriggerType, ActionType, TriggerConfig, ActionConfig, Sector)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11);",
            params![
                a.name,
                a.keyword,
                a.response,
                if a.active { 1 } else { 0 },
                a.triggered_count,
                a.company_id,
                a.trigger_type,
                a.action_type,
                a.trigger_config,
                a.action_config,
                a.sector,
            ]
        ).map_err(|e| e.to_string())?;
        Ok(conn.last_insert_rowid() as i32)
    }

    pub fn update_automation(&self, a: &AutomationRule) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_AutomationRule SET RuleName=?1, Keyword=?2, ResponseText=?3, IsActive=?4,
             TriggerType=?5, ActionType=?6, TriggerConfig=?7, ActionConfig=?8, Sector=?9
             WHERE RuleId=?10 AND ExcluidoEm IS NULL;",
            params![a.name, a.keyword, a.response, if a.active { 1 } else { 0 },
                    a.trigger_type, a.action_type, a.trigger_config, a.action_config, a.sector, a.id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn soft_delete_automation(&self, id: i32) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_AutomationRule SET ExcluidoEm=datetime('now') WHERE RuleId=?1;",
            params![id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    // ============================================================
    // LOGS (com soft delete)
    // ============================================================

    pub fn get_logs(&self, company_id: i32) -> Vec<AuditLog> {
        self.get_logs_page(company_id, 100, None)
    }

    /// Logs da empresa, do mais novo para o mais antigo, até `limit` (no máximo 1000). Com
    /// `before_id`, continua de onde a página anterior parou ("carregar mais").
    pub fn get_logs_page(&self, company_id: i32, limit: u32, before_id: Option<i32>) -> Vec<AuditLog> {
        let conn = self.conn();
        let mut stmt = match conn.prepare_cached(
            "SELECT LogId, Timestamp, LogType, Source, Message, CompanyId
             FROM ESF_AuditLog WHERE CompanyId = ?1 AND ExcluidoEm IS NULL AND (?2 IS NULL OR LogId < ?2)
             ORDER BY LogId DESC LIMIT ?3"
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![company_id, before_id, limit.clamp(1, 1000) as i64], |row| {
            Ok(AuditLog {
                id: row.get(0)?,
                timestamp: row.get(1)?,
                log_type: row.get(2)?,
                source: row.get(3)?,
                message: row.get(4)?,
                company_id: row.get(5)?,
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    /// Log de todas as empresas depois de `after_id` (mais antigos primeiro): alimenta o log ao vivo
    /// da API de controle (control_api.rs).
    pub fn get_logs_after(&self, after_id: i32, limit: u32) -> Vec<AuditLog> {
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare_cached(
            "SELECT LogId, Timestamp, LogType, Source, Message, CompanyId
             FROM ESF_AuditLog WHERE LogId > ?1 AND ExcluidoEm IS NULL ORDER BY LogId ASC LIMIT ?2"
        ) else { return vec![] };
        let rows = stmt.query_map(params![after_id, limit.clamp(1, 1000) as i64], |row| Ok(AuditLog {
            id: row.get(0)?, timestamp: row.get(1)?, log_type: row.get(2)?,
            source: row.get(3)?, message: row.get(4)?, company_id: row.get(5)?,
        }));
        match rows { Ok(iter) => iter.filter_map(|r| r.ok()).collect(), Err(_) => vec![] }
    }

    /// Maior LogId atual (o log ao vivo começa daqui, sem reenviar o histórico).
    pub fn max_log_id(&self) -> i32 {
        self.conn().query_row("SELECT coalesce(max(LogId),0) FROM ESF_AuditLog", [], |r| r.get(0)).unwrap_or(0)
    }

    /// Auditoria da API de controle: cada escrita com quem, quando, antes e depois.
    pub fn control_audit_ensure(&self) -> Result<(), String> {
        self.conn().execute_batch(
            "CREATE TABLE IF NOT EXISTS ESF_ControlAudit (
                AuditId INTEGER PRIMARY KEY AUTOINCREMENT,
                CreatedAt TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
                Actor TEXT NOT NULL, Scope TEXT NOT NULL, Action TEXT NOT NULL, Target TEXT NOT NULL,
                BeforeJson TEXT, AfterJson TEXT, Ok INTEGER NOT NULL, Error TEXT);
             CREATE INDEX IF NOT EXISTS IX_ControlAudit_Created ON ESF_ControlAudit(AuditId DESC);"
        ).map_err(|e| e.to_string())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn control_audit_insert(&self, actor: &str, scope: &str, action: &str, target: &str,
        before: Option<&str>, after: Option<&str>, ok: bool, error: Option<&str>) -> Result<i64, String> {
        self.control_audit_ensure()?;
        let conn = self.conn();
        conn.execute(
            "INSERT INTO ESF_ControlAudit(Actor,Scope,Action,Target,BeforeJson,AfterJson,Ok,Error) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![actor, scope, action, target, before, after, ok as i32, error],
        ).map_err(|e| e.to_string())?;
        Ok(conn.last_insert_rowid())
    }

    /// Últimas linhas da auditoria (mais novas primeiro), como JSON pronto para a API.
    pub fn control_audit_list(&self, limit: u32) -> Vec<serde_json::Value> {
        if self.control_audit_ensure().is_err() { return vec![]; }
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare(
            "SELECT AuditId,CreatedAt,Actor,Scope,Action,Target,BeforeJson,AfterJson,Ok,Error FROM ESF_ControlAudit ORDER BY AuditId DESC LIMIT ?1"
        ) else { return vec![] };
        let parse = |s: Option<String>| s.and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok()).unwrap_or(serde_json::Value::Null);
        let rows = stmt.query_map(params![limit.clamp(1, 1000) as i64], |r| Ok(serde_json::json!({
            "id": r.get::<_, i64>(0)?, "quando": r.get::<_, String>(1)?, "quem": r.get::<_, String>(2)?,
            "escopo": r.get::<_, String>(3)?, "acao": r.get::<_, String>(4)?, "alvo": r.get::<_, String>(5)?,
            "antes": parse(r.get(6)?), "depois": parse(r.get(7)?), "ok": r.get::<_, i32>(8)? != 0,
            "erro": r.get::<_, Option<String>>(9)?,
        })));
        match rows { Ok(iter) => iter.filter_map(|r| r.ok()).collect(), Err(_) => vec![] }
    }

    pub fn add_log(&self, company_id: i32, log_type: &str, source: &str, message: &str) -> Result<(), String> {
        self.exec_retry(
            "INSERT INTO ESF_AuditLog (CompanyId, LogType, Source, Message) VALUES (?1, ?2, ?3, ?4);",
            params![company_id, log_type, source, message],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn clear_logs(&self, company_id: i32) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_AuditLog SET ExcluidoEm=datetime('now') WHERE CompanyId=?1 AND ExcluidoEm IS NULL;",
            params![company_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    // ============================================================
    // CHIPS (com 6 status, holder, reservas)
    // ============================================================

    pub fn agent_restore_pending(&self, device_id: i32) -> Result<bool, String> {
        self.conn().query_row("SELECT EXISTS(SELECT 1 FROM ESF_AgentRestorePending WHERE DeviceId=?1)", params![device_id], |r| r.get(0)).map_err(|e| e.to_string())
    }

    pub fn set_agent_restore_pending(&self, device_id: i32, pending: bool) -> Result<(), String> {
        if pending { self.conn().execute("INSERT OR IGNORE INTO ESF_AgentRestorePending(DeviceId) VALUES(?1)", params![device_id]) }
        else { self.conn().execute("DELETE FROM ESF_AgentRestorePending WHERE DeviceId=?1", params![device_id]) }
            .map(|_| ()).map_err(|e| e.to_string())
    }

    /// Linha de envio do aparelho: o registro interno que conta limites, descanso, freios e
    /// conta restrita. Não há gestão de chips no Esfera (os números ficam no CRM do VERITAS):
    /// todo aparelho tem exatamente uma, criada sozinha; com cadastros antigos repetidos,
    /// vale o mais recente.
    pub fn get_chips(&self, device_id: i32) -> Vec<Chip> {
        if device_id <= 0 { return vec![]; }
        let conn = self.conn();
        let _ = conn.execute(
            "INSERT INTO ESF_Chip (DeviceId, PhoneNumber, ChipName, Status)
             SELECT ?1, '', 'Linha do aparelho', 'livre'
             WHERE NOT EXISTS (SELECT 1 FROM ESF_Chip WHERE DeviceId = ?1 AND ExcluidoEm IS NULL)",
            params![device_id],
        );
        let mut stmt = match conn.prepare_cached(
            "SELECT ChipId, DeviceId, PhoneNumber, ChipName, Status, RestrictedUntil, CreatedAt
             FROM ESF_Chip WHERE DeviceId = ?1 AND ExcluidoEm IS NULL ORDER BY ChipId DESC LIMIT 1"
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![device_id], |row| {
            Ok(Chip {
                id: row.get(0)?,
                device_id: row.get(1)?,
                phone_number: row.get(2)?,
                chip_name: row.get(3)?,
                status: row.get(4)?,
                restricted_until: row.get(5)?,
                created_at: row.get(6)?,
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    pub fn add_chip(&self, device_id: i32, phone: &str, name: &str) -> Result<i32, String> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO ESF_Chip (DeviceId, PhoneNumber, ChipName, Status) VALUES (?1, ?2, ?3, 'livre');",
            params![device_id, phone, name],
        ).map_err(|e| e.to_string())?;
        Ok(conn.last_insert_rowid() as i32)
    }

    pub fn chip_owner(&self, chip_id: i32) -> Result<(i32, i32, String, Option<String>), String> {
        self.conn().query_row("SELECT d.rowid,d.CompanyId,d.AdbDeviceId,d.EsferaDeviceId FROM ESF_Chip c JOIN ESF_Device d ON d.rowid=c.DeviceId WHERE c.ChipId=?1 AND c.ExcluidoEm IS NULL", params![chip_id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?)))
            .map_err(|e| if matches!(e, rusqlite::Error::QueryReturnedNoRows) { "Chip não encontrado.".to_string() } else { e.to_string() })
    }

    pub fn remove_device_chip(&self, chip_id: i32, device_id: i32) -> Result<(), String> {
        let n = self.conn().execute("UPDATE ESF_Chip SET ExcluidoEm=datetime('now') WHERE ChipId=?1 AND DeviceId=?2 AND ExcluidoEm IS NULL", params![chip_id,device_id]).map_err(|e|e.to_string())?;
        if n == 0 { return Err("Chip não encontrado ou mudou de aparelho.".into()); }
        Ok(())
    }

    pub fn update_device_chip(&self, chip_id: i32, device_id: i32, phone: &str, name: &str) -> Result<(), String> {
        let n = self.conn().execute("UPDATE ESF_Chip SET PhoneNumber=?1,ChipName=?2 WHERE ChipId=?3 AND DeviceId=?4 AND ExcluidoEm IS NULL", params![phone,name,chip_id,device_id]).map_err(|e|e.to_string())?;
        if n == 0 { return Err("Chip não encontrado ou mudou de aparelho.".into()); }
        Ok(())
    }

    pub fn get_company_chips(&self, company_id: i32) -> Result<Vec<Chip>, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT c.ChipId,c.DeviceId,c.PhoneNumber,c.ChipName,c.Status,c.RestrictedUntil,c.CreatedAt FROM ESF_Chip c JOIN ESF_Device d ON d.rowid=c.DeviceId WHERE d.CompanyId=?1 AND c.ExcluidoEm IS NULL ORDER BY c.ChipId DESC").map_err(|e|e.to_string())?;
        let rows = stmt.query_map(params![company_id], |r| Ok(Chip { id:r.get(0)?,device_id:r.get(1)?,phone_number:r.get(2)?,chip_name:r.get(3)?,status:r.get(4)?,restricted_until:r.get(5)?,created_at:r.get(6)? })).map_err(|e|e.to_string())?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e|e.to_string())
    }

    pub fn chip_device_has_running_campaign(&self, company_id: i32, serial: &str, esfera_id: Option<&str>) -> Result<bool, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT SelectedDevices FROM ESF_Campaign WHERE CompanyId=?1 AND Status='running' AND ExcluidoEm IS NULL").map_err(|e|e.to_string())?;
        let rows = stmt.query_map(params![company_id], |r|r.get::<_,String>(0)).map_err(|e|e.to_string())?;
        for row in rows {
            let text = row.map_err(|e|e.to_string())?;
            if text.trim().is_empty() { continue; }
            let ids: Vec<String> = serde_json::from_str(&text).map_err(|_| "Não foi possível verificar os aparelhos da campanha ativa.".to_string())?;
            if ids.iter().any(|id| id == serial || esfera_id == Some(id.as_str())) { return Ok(true); }
        }
        Ok(false)
    }

    /// A rede é conservadoramente compartilhada por todos os aparelhos desta instalação.
    /// Ritmo do disparo (ESF_DispatchPace), com os limites de segurança aplicados.
    pub fn dispatch_pace(&self) -> Result<DispatchPace, String> {
        self.conn().query_row(
            "SELECT TypingScalePct, BreakEvery, BreakMinSec, BreakMaxSec, StartSpacingMinSec, StartSpacingMaxSec FROM ESF_DispatchPace WHERE Id=1",
            [], |r| Ok(DispatchPace {
                typing_scale_pct: r.get::<_, i64>(0)?, break_every: r.get(1)?, break_min_sec: r.get(2)?,
                break_max_sec: r.get(3)?, start_spacing_min_sec: r.get(4)?, start_spacing_max_sec: r.get(5)?,
            }.sane())).map_err(|e| e.to_string())
    }

    pub fn network_limits(&self) -> Result<(i64, i64), String> {
        self.conn().query_row("SELECT Hourly, Daily FROM ESF_NetworkLimits WHERE Id=1", [], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| e.to_string())
    }

    pub fn set_network_limits(&self, hourly: i64, daily: i64) -> Result<(), String> {
        if hourly <= 0 || daily <= 0 || hourly > daily { return Err("Informe limites positivos e hora menor ou igual ao dia.".into()); }
        self.conn().execute("UPDATE ESF_NetworkLimits SET Hourly=?1, Daily=?2 WHERE Id=1", params![hourly, daily]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Tentativas iniciadas, inclusive incertas, são contadas para não exceder o teto.
    pub fn network_limit_wait(&self) -> Result<u64, String> { self.network_limit_wait_for(1) }

    pub fn network_limit_wait_for(&self, required: i64) -> Result<u64, String> {
        self.network_limit_wait_at(required, chrono::Utc::now())
    }

    fn network_limit_wait_at(&self, required: i64, now: chrono::DateTime<chrono::Utc>) -> Result<u64, String> {
        let (hourly, daily) = self.network_limits()?;
        Ok(network_wait(hourly, daily, self.network_usage_at(now)?, required))
    }

    /// Uso da rede em `now`: mensagens enviadas (com as partes extras) na última hora e no dia
    /// local, e a espera até cada janela reabrir. Tentativa que falhou não conta; a que ainda está
    /// saindo ('iniciado') conta até terminar, para dois aparelhos não passarem juntos do teto.
    fn network_usage_at(&self, now: chrono::DateTime<chrono::Utc>) -> Result<(i64, i64, i64, i64), String> {
        let (day_start, next_day) = local_day_bounds(now);
        let (hour_count, day_count, hour_wait): (i64, i64, i64) = self.conn().query_row(
            "WITH used AS (
                SELECT CreatedAt, 1 AS n FROM ESF_ChipAttempt WHERE Outcome IN ('enviado','iniciado') AND CreatedAt >= min(?1,?2)
                UNION ALL
                SELECT e.CreatedAt, e.Extra FROM ESF_NetworkExtra e JOIN ESF_ChipAttempt a ON a.AttemptId=e.AttemptId
                 WHERE a.Outcome IN ('enviado','iniciado') AND e.CreatedAt >= min(?1,?2))
             SELECT (SELECT coalesce(sum(n),0) FROM used u WHERE u.CreatedAt >= ?1),
                    (SELECT coalesce(sum(n),0) FROM used u WHERE u.CreatedAt >= ?2),
                    coalesce((SELECT max(1, CAST(strftime('%s',min(CreatedAt)) AS INTEGER)+3601-CAST(strftime('%s',?3) AS INTEGER)) FROM used u WHERE u.CreatedAt >= ?1),3600)",
            params![sql_utc(now - chrono::TimeDelta::hours(1)), sql_utc(day_start), sql_utc(now)],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).map_err(|e| e.to_string())?;
        Ok((hour_count, day_count, hour_wait, (next_day - now).num_seconds().max(1)))
    }

    pub fn reserve_network_extra(&self, attempt_id: i64, parts: usize) -> Result<(), String> {
        if parts > 1 { self.conn().execute("INSERT INTO ESF_NetworkExtra(AttemptId,Extra) VALUES(?1,?2)", params![attempt_id,(parts-1) as i64]).map_err(|e|e.to_string())?; }
        Ok(())
    }

    pub fn set_reply_capture(&self, company: i32, serial: &str, available: bool) -> Result<(), String> {
        self.conn().execute("INSERT INTO ESF_ReplyCapture(DeviceId,Available) SELECT rowid,?1 FROM ESF_Device WHERE CompanyId=?2 AND (AdbDeviceId=?3 OR EsferaDeviceId=?3 OR CurrentAdbAddress=?3) ON CONFLICT(DeviceId) DO UPDATE SET Available=excluded.Available", params![available,company,serial]).map(|_| ()).map_err(|e|e.to_string())
    }

    /// Chave de resposta só para número brasileiro normalizável (DDD + número, 10 dígitos na chave).
    /// Estrangeiro, título de grupo ou dígitos demais devolvem None.
    fn reply_phone_key(phone: &str) -> Option<String> {
        let key = Self::validate_opt_out_phone(phone).ok()?;
        let b = key.as_bytes();
        (key.len() == 10 && b[0] != b'0' && b[1] != b'0').then_some(key)
    }

    /// Número fora do padrão brasileiro é ignorado com Ok: uma linha ruim nunca trava a importação
    /// (e com ela o envio do aparelho); só erro real do banco falha.
    pub fn remember_reply(&self, event_id: &str, company: i32, serial: &str, phone: &str, received_at: &str, text: &str) -> Result<(), String> {
        self.remember_reply_from(event_id, company, serial, phone, received_at, text, "com.whatsapp", 0, "text")
    }

    /// Como `remember_reply`, guardando o WhatsApp que recebeu (pacote e usuário Android) e o tipo
    /// da mensagem ('text' ou 'media').
    #[allow(clippy::too_many_arguments)]
    pub fn remember_reply_from(&self, event_id: &str, company: i32, serial: &str, phone: &str, received_at: &str, text: &str, package: &str, user: u32, kind: &str) -> Result<(), String> {
        let Some(key) = Self::reply_phone_key(phone) else { return Ok(()); };
        self.conn().execute("INSERT OR IGNORE INTO ESF_ReplyInbound(EventId,DeviceId,PhoneDigits,ReceivedAt,Text,Package,User,Kind) SELECT ?1,rowid,?2,?3,?6,?7,?8,?9 FROM ESF_Device WHERE CompanyId=?5 AND (AdbDeviceId=?4 OR EsferaDeviceId=?4 OR CurrentAdbAddress=?4) LIMIT 1", params![event_id,key,received_at,serial,company,text,package,user,kind]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Número de um WhatsApp como fica em `ESF_WaIdentity.Phone`: 55 + DDD + 8 dígitos, sem o nono
    /// dígito (o formato de `ESF_ChipAttempt.SourceNumber`). Aceita o número solto ou o JID da conta
    /// ("5547999254497@s.whatsapp.net", também com ":<aparelho>"); LID, grupo e estrangeiro dão None.
    fn wa_identity_phone(raw: &str) -> Option<String> {
        let user = match raw.trim().split_once('@') {
            Some((user, "s.whatsapp.net")) => user.split(':').next().unwrap_or(user),
            Some(_) => return None,
            None => raw,
        };
        Self::reply_phone_key(user).map(|key| format!("55{}", key))
    }

    /// Grava o número do WhatsApp `package`/`user` do aparelho `device_id` (`ESF_Device.rowid`).
    /// true = a identidade mudou: número novo (fecha o período do anterior em
    /// `ESF_WaIdentityHistory`) ou o mesmo número por fonte mais confiável. Fonte menos confiável
    /// nunca troca nada: o cadastro manual não derruba número detectado. Número que não é telefone
    /// brasileiro é ignorado com Ok(false), como em `remember_reply`; fonte desconhecida é erro.
    pub fn record_wa_identity(&self, device_id: i32, package: &str, user: u32, phone: &str, source: &str) -> Result<bool, String> {
        self.record_wa_identity_at(device_id, package, user, phone, source, chrono::Utc::now())
    }

    /// Como `record_wa_identity`, com a hora da observação (a da notificação que mostrou o número).
    /// Observação mais antiga que a identidade vigente (`SeenAt`) é ignorada com Ok(false): uma
    /// notificação de antes da troca de chip, lida depois, não volta ao número antigo nem abre período.
    pub fn record_wa_identity_at(&self, device_id: i32, package: &str, user: u32, phone: &str, source: &str, now: chrono::DateTime<chrono::Utc>) -> Result<bool, String> {
        let rank = |s: &str| WA_IDENTITY_SOURCES.iter().position(|known| *known == s);
        let new_rank = rank(source).ok_or_else(|| format!("Fonte desconhecida para o número do WhatsApp: '{}'.", source))?;
        let Some(phone) = Self::wa_identity_phone(phone) else { return Ok(false); };
        let now = sql_utc(now);
        let conn = self.conn();
        Self::with_busy_retry(|| conn.execute_batch("BEGIN IMMEDIATE")).map_err(|e| e.to_string())?;
        let result = (|| -> rusqlite::Result<bool> {
            let current: Option<(String, String, String)> = conn.query_row("SELECT Phone,Source,SeenAt FROM ESF_WaIdentity WHERE DeviceId=?1 AND Package=?2 AND User=?3",
                params![device_id, package, user], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()?;
            if let Some((old_phone, old_source, seen_at)) = current {
                if now < seen_at { return Ok(false); }
                let old_rank = rank(&old_source).unwrap_or(0);
                if new_rank < old_rank { return Ok(false); }
                if old_phone == phone {
                    conn.execute("UPDATE ESF_WaIdentity SET Source=?4,SeenAt=?5 WHERE DeviceId=?1 AND Package=?2 AND User=?3", params![device_id, package, user, source, now])?;
                    if new_rank == old_rank { return Ok(false); }
                    // Mesmo número confirmado por fonte melhor: o período dele continua, com a fonte nova.
                    conn.execute("UPDATE ESF_WaIdentityHistory SET Source=?4 WHERE DeviceId=?1 AND Package=?2 AND User=?3 AND Until IS NULL", params![device_id, package, user, source])?;
                    return Ok(true);
                }
                conn.execute("UPDATE ESF_WaIdentityHistory SET Until=?4 WHERE DeviceId=?1 AND Package=?2 AND User=?3 AND Until IS NULL", params![device_id, package, user, now])?;
                conn.execute("UPDATE ESF_WaIdentity SET Phone=?4,Source=?5,SeenAt=?6 WHERE DeviceId=?1 AND Package=?2 AND User=?3", params![device_id, package, user, phone, source, now])?;
            } else {
                conn.execute("INSERT INTO ESF_WaIdentity(DeviceId,Package,User,Phone,Source,SeenAt) VALUES(?1,?2,?3,?4,?5,?6)", params![device_id, package, user, phone, source, now])?;
            }
            conn.execute(r#"INSERT INTO ESF_WaIdentityHistory(DeviceId,Package,User,Phone,Source,"From") VALUES(?1,?2,?3,?4,?5,?6)"#, params![device_id, package, user, phone, source, now])?;
            Ok(true)
        })();
        match result {
            Ok(changed) => conn.execute_batch("COMMIT").map(|_| changed).map_err(|e| { let _ = conn.execute_batch("ROLLBACK"); e.to_string() }),
            Err(e) => { let _ = conn.execute_batch("ROLLBACK"); Err(e.to_string()) }
        }
    }

    /// (número, fonte) do WhatsApp `package`/`user` do aparelho `device_id` (`ESF_Device.rowid`).
    pub fn wa_identity(&self, device_id: i32, package: &str, user: u32) -> Option<(String, String)> {
        self.conn().query_row("SELECT Phone,Source FROM ESF_WaIdentity WHERE DeviceId=?1 AND Package=?2 AND User=?3", params![device_id, package, user], |r| Ok((r.get(0)?, r.get(1)?))).ok()
    }

    pub fn reply_status(&self, chip: &Chip, device: &Device) -> Result<NetworkChipStatus, String> {
        let conn = self.conn();
        // Disponível = leitura de notificações ativa; "já respondeu" separa chip novo de chip ignorado.
        let (available, ever_replied): (bool, bool) = conn.query_row("SELECT EXISTS(SELECT 1 FROM ESF_ReplyCapture WHERE DeviceId=?1 AND Available=1), EXISTS(SELECT 1 FROM ESF_ReplyInbound WHERE DeviceId=?1)", params![device.id], |r| Ok((r.get(0)?, r.get(1)?))).map_err(|e| e.to_string())?;
        let (sample,replies): (i64,i64) = conn.query_row("SELECT count(*),coalesce(sum(CASE WHEN EXISTS(SELECT 1 FROM ESF_ReplyInbound r WHERE r.DeviceId=?2 AND r.PhoneDigits=a.PhoneDigits AND r.ReceivedAt>=a.CreatedAt) THEN 1 ELSE 0 END),0) FROM (SELECT PhoneDigits,CreatedAt FROM ESF_ChipAttempt WHERE ChipId=?1 AND Purpose='campaign' AND Outcome='enviado' AND CreatedAt<=datetime('now',?3) AND CreatedAt>coalesce((SELECT UntilAt FROM ESF_ReplyBrake WHERE ChipId=?1),'0000-01-01') ORDER BY AttemptId DESC LIMIT ?4) a", params![chip.id, device.id, format!("-{} hours", REPLY_WAIT_HOURS), REPLY_SAMPLE as i64], |r| Ok((r.get(0)?,r.get(1)?))).map_err(|e| e.to_string())?;
        let (state, reason) = reply_state(available, ever_replied, sample as usize, replies as usize);
        Ok(NetworkChipStatus { chip_id: chip.id, device_id: device.id, device_name: device.name.clone(), reply_rate: if available && sample > 0 { Some(replies as f64 * 100.0 / sample as f64) } else { None }, sample: sample as usize, state: state.into(), reason: reason.into(), cooldown_seconds: conn.query_row(CHIP_COOLDOWN_SQL, params![chip.id], |r| r.get(0)).map_err(|e|e.to_string())? })
    }

    /// Freio por respostas: só reduz o ritmo, nunca pausa. A pausa de 24 h deixada por versões
    /// antigas é liberada na hora (chip volta a 'livre' e a amostra recomeça a partir de agora).
    pub fn apply_reply_brake(&self, chip: &Chip, device: &Device) -> Result<NetworkChipStatus, String> {
        let conn = self.conn();
        conn.execute("UPDATE ESF_Chip SET Status='livre',RestrictedUntil=NULL WHERE ChipId=?1 AND Status='pausado' AND RestrictedUntil=(SELECT UntilAt FROM ESF_ReplyBrake WHERE ChipId=?1)", params![chip.id]).map_err(|e|e.to_string())?;
        conn.execute("UPDATE ESF_ReplyBrake SET UntilAt=datetime('now') WHERE ChipId=?1 AND UntilAt>datetime('now')", params![chip.id]).map_err(|e|e.to_string())?;
        drop(conn);
        self.reply_status(chip, device)
    }

    /// Ritmo real da campanha na última hora, somando os aparelhos ativos (ver `campaign_send_rate_from`).
    pub fn campaign_send_rate(&self, campaign_id: i32) -> Result<CampaignSendRate, String> {
        let now = chrono::Utc::now();
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT coalesce(a.SourceDeviceId,(SELECT c.DeviceId FROM ESF_Chip c WHERE c.ChipId=a.ChipId),0),
                    CAST(strftime('%s',a.CreatedAt) AS INTEGER), a.Outcome='enviado'
               FROM ESF_ChipAttempt a
              WHERE a.CampaignId=?1 AND a.Purpose='campaign' AND a.CreatedAt>=?2").map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![campaign_id, sql_utc(now - chrono::TimeDelta::seconds(RATE_WINDOW_SECS))],
            |r| Ok((r.get::<_, i32>(0)?, r.get::<_, i64>(1)?, r.get::<_, bool>(2)?)))
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>().map_err(|e| e.to_string())?;
        Ok(campaign_send_rate_from(&rows, now.timestamp()))
    }

    pub fn network_status(&self, company: Option<i32>) -> Result<NetworkStatus, String> {
        let now = chrono::Utc::now();
        let (hourly,daily) = self.network_limits()?;
        let usage = self.network_usage_at(now)?;
        let (sent_last_hour,sent_today): (i64,i64) = self.conn().query_row("SELECT (SELECT count(*) FROM ESF_ChipAttempt WHERE Outcome='enviado' AND CreatedAt>=?1) + (SELECT coalesce(sum(e.Extra),0) FROM ESF_NetworkExtra e JOIN ESF_ChipAttempt a ON a.AttemptId=e.AttemptId WHERE a.Outcome='enviado' AND e.CreatedAt>=?1), (SELECT count(*) FROM ESF_ChipAttempt WHERE Outcome='enviado' AND CreatedAt>=?2) + (SELECT coalesce(sum(e.Extra),0) FROM ESF_NetworkExtra e JOIN ESF_ChipAttempt a ON a.AttemptId=e.AttemptId WHERE a.Outcome='enviado' AND e.CreatedAt>=?2)", params![sql_utc(now - chrono::TimeDelta::hours(1)), sql_utc(local_day_bounds(now).0)], |r| Ok((r.get(0)?,r.get(1)?))).map_err(|e|e.to_string())?;
        let mut chips = Vec::new();
        for d in self.get_all_devices().into_iter().filter(|d| company.map_or(true, |id| d.company_id == id)) {
            for chip in self.get_chips(d.id) { chips.push(self.reply_status(&chip,&d)?); }
        }
        Ok(NetworkStatus { hourly,daily,sent_last_hour,sent_today,attempts_last_hour:usage.0,attempts_today:usage.1,wait_seconds:network_wait(hourly,daily,usage,1),chips })
    }

    /// Reserva uma tentativa antes de tocar no WhatsApp. Tentativas interrompidas contam como falha.
    pub fn reserve_chip_attempt(&self, chip: &Chip, company_id: i32, campaign_id: i32, phone: &str, confirmation: bool) -> Result<i64, String> {
        self.reserve_attempt(chip, company_id, campaign_id, phone, if confirmation { "confirmation" } else { "campaign" }, chrono::Utc::now())
    }

    /// Envio manual: conta nos limites do chip e no teto da rede, fora da amostra de respostas da campanha.
    pub fn reserve_manual_attempt(&self, chip: &Chip, company_id: i32, phone: &str) -> Result<i64, String> {
        self.reserve_attempt(chip, company_id, 0, phone, "manual", chrono::Utc::now())
    }

    /// Segundos até o chip voltar a caber nos limites por hora e por dia (aquecimento); 0 = livre.
    pub fn chip_limit_wait_seconds(&self, chip: &Chip) -> Result<u64, String> {
        let conn = self.conn();
        Ok(chip_limit_at(&conn, chip, chrono::Utc::now())?.2)
    }

    fn reserve_attempt(&self, chip: &Chip, company_id: i32, campaign_id: i32, phone: &str, purpose: &str, now: chrono::DateTime<chrono::Utc>) -> Result<i64, String> {
        let confirmation = purpose == "confirmation";
        if chip.status != "livre" || chip.restricted_until.is_some() {
            return Err("Chip restrito ou indisponível. Verifique o aparelho antes de retomar.".into());
        }
        // Descanso do freio já vencido: encerra e zera o freio aqui também (envio manual, campanha concluída).
        let _ = self.chip_brake_rest_at(chip.id, now);
        // Lido antes de pegar a conexão (a conexão do banco é uma só, presa durante a transação).
        let pace = self.dispatch_pace().unwrap_or(DispatchPace { typing_scale_pct: 100, break_every: 10, break_min_sec: 90, break_max_sec: 240, start_spacing_min_sec: 0, start_spacing_max_sec: 0 });
        let conn = self.conn();
        // Conferir os limites e gravar a tentativa numa transação só: com aparelhos em paralelo, nada
        // entra no meio, e uma falha no descanso não deixa tentativa "iniciado" contando no teto.
        Self::with_busy_retry(|| conn.execute_batch("BEGIN IMMEDIATE")).map_err(|e| e.to_string())?;
        let result = (|| -> Result<i64, String> {
            let (hour_limit, warm_limit, limit_wait) = chip_limit_at(&conn, chip, now)?;
            if limit_wait > 0 {
                return Err(format!("Limite do chip atingido: {} por hora e {} por dia.", hour_limit, warm_limit));
            }
            let (count, failed, optouts): (i64, i64, i64) = conn.query_row(
                "SELECT count(*), coalesce(sum(CASE WHEN a.Outcome != 'enviado' THEN 1 ELSE 0 END),0),
                        coalesce(sum(CASE WHEN EXISTS(SELECT 1 FROM ESF_OptOut o WHERE o.CompanyId=a.CompanyId AND o.PhoneDigits=a.PhoneDigits) THEN 1 ELSE 0 END),0)
                 FROM (SELECT CompanyId,PhoneDigits,Outcome FROM ESF_ChipAttempt WHERE ChipId=?1 AND Purpose='campaign' AND Outcome<>'descartado'
                         AND AttemptId > coalesce((SELECT AfterAttemptId FROM ESF_ChipBrakeReset WHERE ChipId=?1),0)
                       ORDER BY AttemptId DESC LIMIT 20) a",
                params![chip.id], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(|e| e.to_string())?;
            if !confirmation && count >= 20 && (failed * 100 > count * 15 || optouts * 100 > count * 10) {
                return Err(format!("Freio automático: nas últimas {} tentativas, {} falhas e {} pedidos de SAIR.", count, failed, optouts));
            }
            conn.execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Purpose,SourceNumber,SourceDeviceId,TargetNumber) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)", params![chip.id,company_id,campaign_id,Self::opt_out_key(phone),purpose,normalize_brazil_phone(&chip.phone_number).unwrap_or_default(),chip.device_id,normalize_brazil_phone(phone).unwrap_or_default()]).map_err(|e| e.to_string())?;
            let id = conn.last_insert_rowid();
            let n = chip_config(chip.id, "BREAK_EVERY", pace.break_every);
            let total: i64 = conn.query_row("SELECT count(*) FROM ESF_ChipAttempt WHERE ChipId=?1 AND Outcome<>'descartado'", params![chip.id], |r| r.get(0)).map_err(|e| e.to_string())?;
            if total % n == 0 {
                use rand::Rng;
                let seconds = rand::thread_rng().gen_range(pace.break_min_sec..=pace.break_max_sec);
                conn.execute("INSERT INTO ESF_ChipCooldown(ChipId,NextAt) VALUES (?1,datetime('now',?2)) ON CONFLICT(ChipId) DO UPDATE SET NextAt=excluded.NextAt",
                    params![chip.id, format!("+{} seconds", seconds)]).map_err(|e| e.to_string())?;
            }
            Ok(id)
        })();
        match result {
            Ok(id) => match conn.execute_batch("COMMIT") {
                Ok(()) => Ok(id),
                Err(e) => { let _ = conn.execute_batch("ROLLBACK"); Err(e.to_string()) }
            },
            Err(e) => { let _ = conn.execute_batch("ROLLBACK"); Err(e) }
        }
    }

    /// O operador revisou e retomou: o freio de falhas e SAIR passa a contar só as tentativas
    /// feitas daqui em diante. Sem isso, as 20 últimas nunca mudam (o freio barra tentativas
    /// novas) e o aparelho fica travado para sempre.
    pub fn reset_chip_brake(&self, chip_id: i32) -> Result<(), String> {
        // O descanso do freio em curso não acaba aqui (iniciar outra campanha não pode encurtá-lo): ele
        // vale até o prazo, e o fim dele zera o freio de novo.
        self.conn().execute(CHIP_BRAKE_RESET_SQL, params![chip_id]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Freio de falhas acionado: o aparelho descansa em vez de pausar a campanha. 30 min na 1ª vez do
    /// dia local, 60 na 2ª, 120 na 3ª e, da 4ª em diante, até o dia seguinte. A vez e o fim do
    /// descanso ficam no banco (valem depois de reiniciar o app). Com um descanso ainda em curso
    /// (outra campanha no mesmo aparelho acionou junto), não conta de novo e devolve o que falta.
    pub fn start_chip_brake_rest(&self, chip_id: i32) -> Result<BrakeRest, String> {
        self.start_chip_brake_rest_at(chip_id, chrono::Utc::now())
    }

    fn start_chip_brake_rest_at(&self, chip_id: i32, now: chrono::DateTime<chrono::Utc>) -> Result<BrakeRest, String> {
        let conn = self.conn();
        Self::with_busy_retry(|| conn.execute_batch("BEGIN IMMEDIATE")).map_err(|e| e.to_string())?;
        let result = (|| -> rusqlite::Result<BrakeRest> {
            if let Some(rest) = active_brake_rest(&conn, chip_id, now)? { return Ok(rest); }
            let day = now.with_timezone(&chrono::Local).date_naive().format("%Y-%m-%d").to_string();
            let count: u32 = conn.query_row("SELECT coalesce((SELECT Count FROM ESF_ChipBrakeRest WHERE ChipId=?1 AND Day=?2),0)+1",
                params![chip_id, day], |r| r.get(0))?;
            let seconds = brake_rest_secs(count, now);
            let until = now + chrono::TimeDelta::try_seconds(seconds as i64).unwrap_or_default();
            conn.execute("INSERT INTO ESF_ChipBrakeRest(ChipId,Day,Count,UntilAt,Released) VALUES(?1,?2,?3,?4,0)
                 ON CONFLICT(ChipId,Day) DO UPDATE SET Count=excluded.Count,UntilAt=excluded.UntilAt,Released=0",
                params![chip_id, day, count, sql_utc(until)])?;
            Ok(BrakeRest { count, seconds })
        })();
        match result {
            Ok(rest) => conn.execute_batch("COMMIT").map(|_| rest).map_err(|e| { let _ = conn.execute_batch("ROLLBACK"); e.to_string() }),
            Err(e) => { let _ = conn.execute_batch("ROLLBACK"); Err(e.to_string()) }
        }
    }

    /// Descanso do freio em curso do chip (None = livre). Terminado o prazo, zera o freio do chip
    /// uma única vez (como `reset_chip_brake`): o aparelho volta sozinho e só falhas novas contam.
    pub fn chip_brake_rest(&self, chip_id: i32) -> Result<Option<BrakeRest>, String> {
        self.chip_brake_rest_at(chip_id, chrono::Utc::now())
    }

    fn chip_brake_rest_at(&self, chip_id: i32, now: chrono::DateTime<chrono::Utc>) -> Result<Option<BrakeRest>, String> {
        let conn = self.conn();
        let pending: Option<String> = conn.query_row("SELECT max(UntilAt) FROM ESF_ChipBrakeRest WHERE ChipId=?1 AND Released=0",
            params![chip_id], |r| r.get(0)).map_err(|e| e.to_string())?;
        let Some(until) = pending else { return Ok(None); };
        if until > sql_utc(now) {
            return active_brake_rest(&conn, chip_id, now).map_err(|e| e.to_string());
        }
        // Só quem encerra o descanso zera o freio: duas campanhas no mesmo aparelho não zeram duas vezes.
        Self::with_busy_retry(|| conn.execute_batch("BEGIN IMMEDIATE")).map_err(|e| e.to_string())?;
        let result = (|| -> rusqlite::Result<()> {
            if conn.execute("UPDATE ESF_ChipBrakeRest SET Released=1 WHERE ChipId=?1 AND Released=0 AND UntilAt<=?2", params![chip_id, sql_utc(now)])? > 0 {
                conn.execute(CHIP_BRAKE_RESET_SQL, params![chip_id])?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => conn.execute_batch("COMMIT").map(|_| None).map_err(|e| { let _ = conn.execute_batch("ROLLBACK"); e.to_string() }),
            Err(e) => { let _ = conn.execute_batch("ROLLBACK"); Err(e.to_string()) }
        }
    }

    /// WhatsApp com restrição temporária (contagem na tela, Ap2 03/12): o chip descansa até ela acabar,
    /// sem contar uma vez do freio. Um descanso maior já em curso fica como está.
    pub fn rest_chip_for_restriction(&self, chip_id: i32, seconds: u64) -> Result<(), String> {
        let now = chrono::Utc::now();
        let day = now.with_timezone(&chrono::Local).date_naive().format("%Y-%m-%d").to_string();
        let until = sql_utc(now + chrono::TimeDelta::try_seconds(seconds as i64).unwrap_or_default());
        self.conn().execute("INSERT INTO ESF_ChipBrakeRest(ChipId,Day,Count,UntilAt,Released) VALUES(?1,?2,0,?3,0)
             ON CONFLICT(ChipId,Day) DO UPDATE SET UntilAt=CASE WHEN Released=0 AND UntilAt>excluded.UntilAt THEN UntilAt ELSE excluded.UntilAt END,Released=0",
            params![chip_id, day, until]).map(|_| ()).map_err(|e| e.to_string())
    }

    pub fn extend_chip_cooldown(&self, chip_id: i32, seconds: u64) -> Result<(), String> {
        self.conn().execute("INSERT INTO ESF_ChipCooldown(ChipId,NextAt) VALUES(?1,datetime('now',?2)) ON CONFLICT(ChipId) DO UPDATE SET NextAt=max(NextAt,excluded.NextAt)", params![chip_id,format!("+{} seconds",seconds)]).map(|_| ()).map_err(|e|e.to_string())
    }

    pub fn chip_cooldown_seconds(&self, chip_id: i32) -> Result<u64, String> {
        let seconds: i64 = self.conn().query_row(CHIP_COOLDOWN_SQL, params![chip_id], |r| r.get(0)).map_err(|e| e.to_string())?;
        Ok(seconds as u64)
    }

    /// Item 78 (02/12): tentativa em que nada saiu do aparelho ("APARELHO:", ex.: tela bloqueada) some do
    /// registro. Gravada como "falhou", ela entrava no freio do chip (Ap4: 20 "falhas" de trava falsa e
    /// 30 min de descanso). A reserva de rede da tentativa sai junto.
    pub fn discard_chip_attempt(&self, attempt_id: i64) -> Result<(), String> {
        let conn = self.conn();
        conn.execute("DELETE FROM ESF_NetworkExtra WHERE AttemptId=?1", params![attempt_id]).map_err(|e| e.to_string())?;
        // 03/12: fica no registro como "descartado" (a medição por aparelho enxerga), fora do freio,
        // dos limites do chip, do teto da rede e do descanso a cada N tentativas.
        conn.execute("UPDATE ESF_ChipAttempt SET Outcome='descartado', CompletedAt=datetime('now') WHERE AttemptId=?1 AND Outcome='iniciado'", params![attempt_id]).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Grava o motivo da falha da tentativa (ver `devices_where_chat_never_opened`).
    pub fn set_chip_attempt_fail_reason(&self, attempt_id: i64, reason: &str) -> Result<(), String> {
        self.conn().execute("UPDATE ESF_ChipAttempt SET FailReason=?2 WHERE AttemptId=?1", params![attempt_id, reason])
            .map(|_| ()).map_err(|e| e.to_string())
    }

    /// Quantos aparelhos saudáveis diferentes falharam com o número pelo `reason` nos últimos 7 dias.
    /// Saudável = o mesmo aparelho enviou a pelo menos 2 OUTROS números até 90 min antes ou depois da
    /// falha: aparelho que não abre conversa nenhuma (Ap2 e Ap11, 03/12) não condena o número.
    pub fn devices_where_chat_never_opened(&self, company_id: i32, phone: &str, reason: &str) -> Result<i64, String> {
        let key = Self::opt_out_key(phone);
        if key.is_empty() || reason.is_empty() { return Ok(0); }
        self.conn().query_row(
            "SELECT COUNT(DISTINCT a.SourceDeviceId) FROM ESF_ChipAttempt a
             WHERE a.CompanyId=?1 AND a.PhoneDigits=?2 AND a.FailReason=?3 AND a.SourceDeviceId IS NOT NULL
               AND a.CreatedAt >= datetime('now','-7 days')
               AND (SELECT COUNT(*) FROM ESF_ChipAttempt b WHERE b.SourceDeviceId=a.SourceDeviceId AND b.Outcome='enviado'
                    AND b.PhoneDigits<>a.PhoneDigits
                    AND b.CreatedAt BETWEEN datetime(a.CreatedAt,'-90 minutes') AND datetime(a.CreatedAt,'+90 minutes')) >= 2",
            params![company_id, key, reason], |r| r.get(0)).map_err(|e| e.to_string())
    }

    pub fn finish_chip_attempt(&self, attempt_id: i64, sent: bool) -> Result<(), String> {
        self.conn().execute("UPDATE ESF_ChipAttempt SET Outcome=?1,CompletedAt=coalesce(CompletedAt,datetime('now')) WHERE AttemptId=?2", params![if sent { "enviado" } else { "falhou" }, attempt_id]).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Grava por qual WhatsApp (pacote e usuário Android) a tentativa saiu. Com o número desse
    /// WhatsApp do aparelho (`SourceDeviceId`) conhecido por fonte automática, ele passa a ser a
    /// origem do envio no lugar do cadastro do chip; só com o cadastro, fica o número do chip.
    pub fn set_attempt_source(&self, attempt_id: i64, package: &str, user: u32) -> Result<(), String> {
        self.conn().execute("UPDATE ESF_ChipAttempt SET SourcePackage=?2,SourceUser=?3,
                SourceNumber=coalesce((SELECT w.Phone FROM ESF_WaIdentity w WHERE w.DeviceId=ESF_ChipAttempt.SourceDeviceId
                    AND w.Package=?2 AND w.User=?3 AND w.Source<>'cadastro'),SourceNumber)
             WHERE AttemptId=?1", params![attempt_id, package, user]).map(|_| ()).map_err(|e| e.to_string())
    }

    // ============================================================
    // Isolamento de rede por aparelho — perfis, lotes e egresso
    // ============================================================

    /// Perfil de rede do aparelho. Sem linha na tabela, modo 'direto' com portão compartilhado
    /// (comportamento antigo): nada muda para quem não configurou isolamento.
    pub fn get_network_profile(&self, device_id: i32) -> NetworkProfile {
        self.conn().query_row(
            "SELECT Mode, ProxyUrl, AllowedEgressIps, BatchSize, Status, PauseReason,
                    VpnPackage, VpnTunnel, Lockdown,
                    LastEgressIp, LastEgressAt, LastEgressResult, ConsecutiveFailures,
                    ProxyPool, CurrentProxyIndex, GatewayUrl, GatewayToken,
                    DeviceLanIp, RotateWebhookUrl, RotationPolicy, ForbiddenEgressIps
             FROM ESF_NetworkProfile WHERE DeviceId=?1",
            params![device_id],
            |r| Ok(NetworkProfile {
                device_id,
                mode: r.get(0)?, proxy_url: r.get(1)?, allowed_egress_ips: r.get(2)?,
                batch_size: r.get::<_, i64>(3)?.max(1) as i32,
                status: r.get(4)?, pause_reason: r.get(5)?,
                vpn_package: r.get(6)?, vpn_tunnel: r.get(7)?, lockdown: r.get::<_, i64>(8)? != 0,
                last_egress_ip: r.get(9)?, last_egress_at: r.get(10)?, last_egress_result: r.get(11)?,
                consecutive_failures: r.get(12)?,
                proxy_pool: r.get(13)?, current_proxy_index: r.get::<_, i64>(14)?.max(0) as i32,
                gateway_url: r.get(15)?, gateway_token: r.get(16)?,
                device_lan_ip: r.get(17)?, rotate_webhook_url: r.get(18)?,
                rotation_policy: r.get(19)?, forbidden_egress_ips: r.get(20)?,
            }),
        ).unwrap_or_else(|_| NetworkProfile::default_for(device_id))
    }

    /// Grava o perfil completo e mantém o estado de pausa/última verificação.
    pub fn upsert_network_profile_full(&self, device_id: i32, input: &NetworkProfileInput<'_>) -> Result<(), String> {
        let batch_size = input.batch_size.clamp(1, 1000);
        let vpn_package = if input.vpn_package.trim().is_empty() { DEFAULT_VPN_PACKAGE } else { input.vpn_package.trim() };
        let rotation_policy = if input.rotation_policy.trim().is_empty() { "manual" } else { input.rotation_policy.trim() };
        let rotate_on_batch = if rotation_policy == "on_batch" { 1i64 } else { 0i64 };
        self.conn().execute(
            "INSERT INTO ESF_NetworkProfile (
                DeviceId, Mode, ProxyUrl, AllowedEgressIps, BatchSize, VpnPackage, VpnTunnel, Lockdown,
                ProxyPool, RotateOnBatch, GatewayUrl, GatewayToken, DeviceLanIp, RotateWebhookUrl, RotationPolicy, ForbiddenEgressIps, UpdatedAt
             )
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,?13,?14,?15,?16,datetime('now'))
             ON CONFLICT(DeviceId) DO UPDATE SET
                Mode=excluded.Mode, ProxyUrl=excluded.ProxyUrl,
                AllowedEgressIps=excluded.AllowedEgressIps, BatchSize=excluded.BatchSize,
                VpnPackage=excluded.VpnPackage, VpnTunnel=excluded.VpnTunnel, Lockdown=excluded.Lockdown,
                ProxyPool=excluded.ProxyPool, RotateOnBatch=excluded.RotateOnBatch,
                GatewayUrl=excluded.GatewayUrl, GatewayToken=excluded.GatewayToken,
                DeviceLanIp=excluded.DeviceLanIp, RotateWebhookUrl=excluded.RotateWebhookUrl,
                RotationPolicy=excluded.RotationPolicy, ForbiddenEgressIps=excluded.ForbiddenEgressIps,
                UpdatedAt=datetime('now')",
            params![
                device_id, input.mode, input.proxy_url.trim(), input.allowed_egress_ips.trim(), batch_size,
                vpn_package, input.vpn_tunnel.trim(), input.lockdown as i64,
                input.proxy_pool.trim(), rotate_on_batch, input.gateway_url.trim(), input.gateway_token.trim(),
                input.device_lan_ip.trim(), input.rotate_webhook_url.trim(), rotation_policy, input.forbidden_egress_ips.trim()
            ],
        ).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Grava o perfil e mantém o estado de pausa/última verificação (compatibilidade com chamadas legadas).
    pub fn upsert_network_profile(&self, device_id: i32, mode: &str, proxy_url: &str, allowed_egress_ips: &str, batch_size: i32, vpn_package: &str, vpn_tunnel: &str, lockdown: bool) -> Result<(), String> {
        self.upsert_network_profile_full(device_id, &NetworkProfileInput {
            mode, proxy_url, allowed_egress_ips, batch_size, vpn_package, vpn_tunnel, lockdown,
            proxy_pool: "", gateway_url: "", gateway_token: "", device_lan_ip: "",
            rotate_webhook_url: "", rotation_policy: "manual", forbidden_egress_ips: "",
        })
    }

    /// Atualiza o índice ativo no pool de proxies após uma rotação confirmada.
    pub fn advance_proxy_index(&self, device_id: i32, next_index: i32) -> Result<(), String> {
        let idx = next_index.max(0);
        self.conn().execute(
            "INSERT INTO ESF_NetworkProfile (DeviceId, CurrentProxyIndex, UpdatedAt) VALUES (?1,?2,datetime('now'))
             ON CONFLICT(DeviceId) DO UPDATE SET CurrentProxyIndex=?2, UpdatedAt=datetime('now')",
            params![device_id, idx],
        ).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Retorna upstreams e IPs de egresso atualmente em uso pelos demais aparelhos ativos em modo gateway
    /// (anti-colisão global da frota).
    pub fn active_gateway_in_use(
        &self,
        exclude_device_id: i32,
    ) -> (std::collections::HashSet<String>, std::collections::HashSet<String>) {
        let mut upstreams = std::collections::HashSet::new();
        let mut ips = std::collections::HashSet::new();
        let rows: Vec<(String, String, i32, String)> = {
            let conn = self.conn();
            let mut stmt = match conn.prepare(
                "SELECT ProxyPool, ProxyUrl, CurrentProxyIndex, LastEgressIp
                 FROM ESF_NetworkProfile
                 WHERE DeviceId != ?1 AND Mode = 'gateway' AND Status = 'ativo'",
            ) {
                Ok(s) => s,
                Err(_) => return (upstreams, ips),
            };
            stmt.query_map(params![exclude_device_id], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?.max(0) as i32,
                    r.get::<_, String>(3)?,
                ))
            })
            .map(|it| it.filter_map(Result::ok).collect())
            .unwrap_or_default()
        };
        for (pool_raw, proxy_url, idx, last_ip) in rows {
            let pool = crate::gateway_client::parse_proxy_pool(&pool_raw);
            if !pool.is_empty() {
                upstreams.insert(pool[(idx as usize) % pool.len()].clone());
            } else if !proxy_url.trim().is_empty() {
                upstreams.insert(proxy_url.trim().to_string());
            }
            if !last_ip.trim().is_empty() {
                ips.insert(last_ip.trim().to_string());
            }
        }
        (upstreams, ips)
    }

    /// Resumo leve de rede + progresso do lote aberto para todos os aparelhos isolados (cards ao vivo).
    pub fn fleet_network_summaries(&self) -> Vec<FleetDeviceNetworkSummary> {
        let profiles: Vec<(i32, String, String, String, String, String, i32)> = {
            let conn = self.conn();
            let mut stmt = match conn.prepare(
                "SELECT DeviceId, Mode, Status, PauseReason, LastEgressIp, LastEgressResult, BatchSize
                 FROM ESF_NetworkProfile WHERE Mode != 'direto'",
            ) {
                Ok(s) => s,
                Err(_) => return Vec::new(),
            };
            stmt.query_map([], |r| {
                Ok((
                    r.get::<_, i32>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, i64>(6)?.max(1) as i32,
                ))
            })
            .map(|it| it.filter_map(Result::ok).collect())
            .unwrap_or_default()
        };
        let mut out = Vec::with_capacity(profiles.len());
        for (device_id, mode, status, pause_reason, last_egress_ip, last_egress_result, batch_target) in profiles {
            let batch_confirmed = self
                .peek_open_send_batch(device_id)
                .map(|(_, start)| self.batch_progress(device_id, start).0)
                .unwrap_or(0);
            out.push(FleetDeviceNetworkSummary {
                device_id,
                mode,
                status,
                pause_reason,
                last_egress_ip,
                last_egress_result,
                batch_confirmed,
                batch_target,
            });
        }
        out
    }

    pub fn set_network_profile_status(&self, device_id: i32, status: &str, reason: &str) -> Result<(), String> {
        self.conn().execute(
            "INSERT INTO ESF_NetworkProfile (DeviceId, Status, PauseReason, UpdatedAt) VALUES (?1,?2,?3,datetime('now'))
             ON CONFLICT(DeviceId) DO UPDATE SET Status=?2, PauseReason=?3, UpdatedAt=datetime('now')",
            params![device_id, status, reason],
        ).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Segundos decorridos desde um instante gravado no banco ('YYYY-MM-DD HH:MM:SS', UTC).
    /// None quando o valor está vazio ou ilegível — tratado como "sem verificação".
    pub fn seconds_since(&self, stamp: &str) -> Option<i64> {
        if stamp.trim().is_empty() { return None; }
        self.conn().query_row(
            "SELECT CAST(strftime('%s','now') AS INTEGER) - CAST(strftime('%s',?1) AS INTEGER)",
            params![stamp], |r| r.get::<_, Option<i64>>(0),
        ).ok().flatten()
    }

    /// Motivo que bloqueia novos envios neste aparelho (pausa manual ou por vazamento); None = livre.
    pub fn network_send_block_reason(&self, device_id: i32) -> Option<String> {
        let p = self.get_network_profile(device_id);
        match p.status.as_str() {
            "ativo" => None,
            "pausado_vazamento" => Some(p.pause_reason.clone()),
            "pausado_manual" => Some(p.pause_reason.clone()),
            other => Some(format!("estado de rede desconhecido: {}", other)),
        }
    }

    pub fn set_profile_egress_result(&self, device_id: i32, observed_ip: &str, result: &str, failures: i64) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_NetworkProfile SET LastEgressIp=?1, LastEgressAt=datetime('now'), LastEgressResult=?2, ConsecutiveFailures=?3, UpdatedAt=datetime('now') WHERE DeviceId=?4",
            params![observed_ip, result, failures, device_id],
        ).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Maior AttemptId já registrado no chip deste aparelho (0 se não há); marca de corte do lote.
    pub fn device_max_attempt_id(&self, device_id: i32) -> i64 {
        self.conn().query_row(
            "SELECT coalesce(max(a.AttemptId),0) FROM ESF_ChipAttempt a JOIN ESF_Chip c ON c.ChipId=a.ChipId WHERE c.DeviceId=?1",
            params![device_id], |r| r.get(0)).unwrap_or(0)
    }

    /// Lote aberto do aparelho; cria um começando na marca atual de tentativas. Assim o progresso
    /// vive nos ESF_ChipAttempt já persistidos: restart não duplica nem perde contagem.
    pub fn open_send_batch(&self, device_id: i32, company_id: i32) -> (i64, i64, i64) {
        // O perfil é lido ANTES de qualquer consulta: conn() guarda a conexão em cache atrás
        // de um Mutex não reentrante, e um guard vivo no corpo de um `if let` travaria o banco
        // inteiro ao chamar outro método que também abre conexão.
        let batch_size = self.get_network_profile(device_id).batch_size as i64;
        let start = self.device_max_attempt_id(device_id);
        // Leitura, gravação e id na mesma conexão: com aparelhos em paralelo, outra gravação no meio
        // trocaria o last_insert_rowid. O NOT EXISTS impede dois lotes abertos no mesmo aparelho.
        let conn = self.conn();
        let open = || conn.query_row(
            "SELECT BatchId, StartAttemptId FROM ESF_SendBatch WHERE DeviceId=?1 AND ClosedAt IS NULL ORDER BY BatchId DESC LIMIT 1",
            params![device_id], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        ).optional().ok().flatten();
        if let Some((batch_id, start_attempt)) = open() {
            return (batch_id, start_attempt, batch_size);
        }
        match conn.execute(
            "INSERT INTO ESF_SendBatch (DeviceId, CompanyId, StartAttemptId)
             SELECT ?1,?2,?3 WHERE NOT EXISTS (SELECT 1 FROM ESF_SendBatch WHERE DeviceId=?1 AND ClosedAt IS NULL)",
            params![device_id, company_id, start],
        ) {
            Ok(1) => (conn.last_insert_rowid(), start, batch_size),
            Ok(_) => open().map_or((0, 0, batch_size), |(batch_id, start_attempt)| (batch_id, start_attempt, batch_size)),
            Err(_) => (0, 0, batch_size),
        }
    }

    /// Lote aberto do aparelho, sem criar linha (para telas de status).
    pub fn peek_open_send_batch(&self, device_id: i32) -> Option<(i64, i64)> {
        self.conn().query_row(
            "SELECT BatchId, StartAttemptId FROM ESF_SendBatch WHERE DeviceId=?1 AND ClosedAt IS NULL ORDER BY BatchId DESC LIMIT 1",
            params![device_id], |r| Ok((r.get(0)?, r.get(1)?)),
        ).optional().ok().flatten()
    }

    /// Progresso do lote derivado das tentativas persistidas desde a marca de corte.
    pub fn batch_progress(&self, device_id: i32, start_attempt_id: i64) -> (i64, i64, i64) {
        self.conn().query_row(
            "SELECT coalesce(sum(CASE WHEN a.Outcome='enviado' THEN 1 ELSE 0 END),0),
                    coalesce(sum(CASE WHEN a.Outcome='falhou' THEN 1 ELSE 0 END),0),
                    coalesce(sum(CASE WHEN a.Outcome='iniciado' THEN 1 ELSE 0 END),0)
             FROM ESF_ChipAttempt a JOIN ESF_Chip c ON c.ChipId=a.ChipId
             WHERE c.DeviceId=?1 AND a.AttemptId>?2",
            params![device_id, start_attempt_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        ).unwrap_or((0, 0, 0))
    }

    /// Fecha o lote com o balanço do momento e o resultado da verificação de rota.
    pub fn close_send_batch(&self, batch_id: i64, egress_ip: &str, verification: &str) -> Result<(), String> {
        let device_id: i32 = self.conn().query_row("SELECT DeviceId FROM ESF_SendBatch WHERE BatchId=?1", params![batch_id], |r| r.get(0)).optional().map_err(|e| e.to_string())?.unwrap_or(0);
        let start: i64 = self.conn().query_row("SELECT StartAttemptId FROM ESF_SendBatch WHERE BatchId=?1", params![batch_id], |r| r.get(0)).optional().map_err(|e| e.to_string())?.unwrap_or(0);
        let (confirmed, failed, uncertain) = self.batch_progress(device_id, start);
        self.conn().execute(
            "UPDATE ESF_SendBatch SET ClosedAt=datetime('now'), Confirmed=?1, Failed=?2, Uncertain=?3, EgressIp=?4, Verification=?5 WHERE BatchId=?6 AND ClosedAt IS NULL",
            params![confirmed, failed, uncertain, egress_ip, verification, batch_id],
        ).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Grava a verificação de rota. `phase` diz quando ela rodou: 'pre_lote' (antes de liberar
    /// o lote seguinte), 'fim_lote' (no fechamento) ou 'manual' (botão da tela).
    pub fn record_egress_check(&self, device_id: i32, observed_ip: &str, expected_ips: &str, mode: &str, applied_route: &str, phase: &str, result: &str, detail: &str) -> i64 {
        let conn = self.conn();
        let ok = conn.execute(
            "INSERT INTO ESF_EgressCheck (DeviceId, ObservedIp, ExpectedIps, Mode, AppliedRoute, Phase, Result, Detail) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![device_id, observed_ip, expected_ips, mode, applied_route, phase, result, detail],
        ).is_ok();
        if ok { conn.last_insert_rowid() } else { 0 }
    }

    pub fn last_egress_check(&self, device_id: i32) -> Option<EgressCheckRow> {
        self.conn().query_row(
            "SELECT CheckId, CheckedAt, ObservedIp, ExpectedIps, Mode, AppliedRoute, Phase, Result, Detail
             FROM ESF_EgressCheck WHERE DeviceId=?1 ORDER BY CheckId DESC LIMIT 1",
            params![device_id],
            |r| Ok(EgressCheckRow {
                check_id: r.get(0)?, checked_at: r.get(1)?, observed_ip: r.get(2)?, expected_ips: r.get(3)?,
                mode: r.get(4)?, applied_route: r.get(5)?, phase: r.get(6)?, result: r.get(7)?, detail: r.get(8)?,
            }),
        ).optional().ok().flatten()
    }

    /// Verificações ainda não enviadas ao hub VPS (o hub é o registro central da auditoria).
    /// Nenhum dado de contato entra aqui: só aparelho, IP de saída, modo e veredito.
    pub fn unreported_egress_checks(&self, limit: i64) -> Vec<(i64, i32, EgressCheckRow)> {
        let conn = self.conn();
        let mut stmt = match conn.prepare(
            "SELECT CheckId, DeviceId, CheckedAt, ObservedIp, ExpectedIps, Mode, AppliedRoute, Phase, Result, Detail
             FROM ESF_EgressCheck WHERE Reported=0 ORDER BY CheckId ASC LIMIT ?1",
        ) { Ok(s) => s, Err(_) => return vec![] };
        stmt.query_map(params![limit], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i32>(1)?, EgressCheckRow {
            check_id: r.get(0)?, checked_at: r.get(2)?, observed_ip: r.get(3)?, expected_ips: r.get(4)?,
            mode: r.get(5)?, applied_route: r.get(6)?, phase: r.get(7)?, result: r.get(8)?, detail: r.get(9)?,
        }))).map(|rows| rows.filter_map(Result::ok).collect()).unwrap_or_default()
    }

    pub fn mark_egress_check_reported(&self, check_id: i64) {
        let _ = self.conn().execute("UPDATE ESF_EgressCheck SET Reported=1 WHERE CheckId=?1", params![check_id]);
    }

    /// Histórico de verificações do aparelho, para a auditoria na tela.
    pub fn recent_egress_checks(&self, device_id: i32, limit: i64) -> Vec<EgressCheckRow> {
        let conn = self.conn();
        let mut stmt = match conn.prepare(
            "SELECT CheckId, CheckedAt, ObservedIp, ExpectedIps, Mode, AppliedRoute, Phase, Result, Detail
             FROM ESF_EgressCheck WHERE DeviceId=?1 ORDER BY CheckId DESC LIMIT ?2",
        ) { Ok(s) => s, Err(_) => return vec![] };
        stmt.query_map(params![device_id, limit], |r| Ok(EgressCheckRow {
            check_id: r.get(0)?, checked_at: r.get(1)?, observed_ip: r.get(2)?, expected_ips: r.get(3)?,
            mode: r.get(4)?, applied_route: r.get(5)?, phase: r.get(6)?, result: r.get(7)?, detail: r.get(8)?,
        })).map(|rows| rows.filter_map(Result::ok).collect()).unwrap_or_default()
    }

    /// Últimos lotes fechados do aparelho, para auditoria na tela.
    pub fn recent_send_batches(&self, device_id: i32, limit: i64) -> Vec<SendBatchRow> {
        let conn = self.conn();
        let mut stmt = match conn.prepare(
            "SELECT BatchId, StartAt, coalesce(ClosedAt,''), Confirmed, Failed, Uncertain, EgressIp, Verification, CompanyId
             FROM ESF_SendBatch WHERE DeviceId=?1 ORDER BY BatchId DESC LIMIT ?2",
        ) { Ok(s) => s, Err(_) => return vec![] };
        stmt.query_map(params![device_id, limit], |r| Ok(SendBatchRow {
            batch_id: r.get(0)?, started_at: r.get(1)?, closed_at: r.get(2)?,
            confirmed: r.get(3)?, failed: r.get(4)?, uncertain: r.get(5)?,
            egress_ip: r.get(6)?, verification: r.get(7)?, company_id: r.get(8)?,
        })).map(|rows| rows.filter_map(Result::ok).collect()).unwrap_or_default()
    }

    /// Marca um WhatsApp do aparelho (pacote + usuário) como restrito/banido por `hours`.
    pub fn ban_whatsapp(&self, device_id: i32, package: &str, user: u32, hours: i64, reason: &str) -> Result<(), String> {
        self.conn().execute(
            "INSERT INTO ESF_WaBan(DeviceId,Package,User,UntilAt,Reason) VALUES (?1,?2,?3,datetime('now',?4),?5)
             ON CONFLICT(DeviceId,Package,User) DO UPDATE SET UntilAt=excluded.UntilAt, Reason=excluded.Reason, CreatedAt=datetime('now')",
            params![device_id, package, user, format!("{:+} hours", hours), reason]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// WhatsApp do aparelho ainda banidos (prazo não vencido).
    pub fn banned_whatsapps(&self, device_id: i32) -> Vec<(String, u32)> {
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare("SELECT Package, User FROM ESF_WaBan WHERE DeviceId=?1 AND UntilAt>datetime('now')") else { return Vec::new(); };
        stmt.query_map(params![device_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)))
            .map(|rows| rows.filter_map(Result::ok).collect()).unwrap_or_default()
    }

    /// Liberar o chip na tela Aparelhos também libera os WhatsApp do aparelho.
    pub fn clear_whatsapp_bans_of_chip(&self, chip_id: i32) -> Result<(), String> {
        self.conn().execute("DELETE FROM ESF_WaBan WHERE DeviceId=(SELECT DeviceId FROM ESF_Chip WHERE ChipId=?1)", params![chip_id])
            .map(|_| ()).map_err(|e| e.to_string())
    }

    pub fn update_chip_status(&self, chip_id: i32, status: &str) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_Chip SET Status = ?1 WHERE ChipId = ?2 AND ExcluidoEm IS NULL;",
            params![status, chip_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn set_chip_restriction(&self, chip_id: i32, status: &str, restricted_until: &str) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_Chip SET Status=?1, RestrictedUntil=?2 WHERE ChipId=?3 AND ExcluidoEm IS NULL;",
            params![status, restricted_until, chip_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn confirm_chip_release(&self, chip_id: i32) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_Chip SET Status='livre', RestrictedUntil=NULL WHERE ChipId=?1 AND ExcluidoEm IS NULL;",
            params![chip_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Item 223 (10/12): banimento automático (tela de conta restrita no envio) vale `hours` horas, não
    /// para sempre; o prazo fica em `ESF_ChipAutoBan` para separar do banimento manual, que nunca é
    /// tocado aqui (chip já banido à mão ou restrito por outro motivo continua como está).
    pub fn auto_ban_chip(&self, chip_id: i32, hours: i64) -> Result<(), String> {
        let conn = self.conn();
        let until: String = conn.query_row("SELECT datetime('now',?1)", params![format!("+{} hours", hours)], |r| r.get(0)).map_err(|e| e.to_string())?;
        let changed = conn.execute(
            "UPDATE ESF_Chip SET Status='banido', RestrictedUntil=?1 WHERE ChipId=?2 AND ExcluidoEm IS NULL
               AND ((Status='livre' AND RestrictedUntil IS NULL)
                    OR (Status='banido' AND RestrictedUntil=(SELECT UntilAt FROM ESF_ChipAutoBan WHERE ChipId=?2)))",
            params![until, chip_id],
        ).map_err(|e| e.to_string())?;
        if changed > 0 {
            conn.execute("INSERT INTO ESF_ChipAutoBan(ChipId,UntilAt) VALUES (?1,?2) ON CONFLICT(ChipId) DO UPDATE SET UntilAt=excluded.UntilAt, CreatedAt=datetime('now')",
                params![chip_id, until]).map_err(|e| e.to_string())?;
            return Ok(());
        }
        // Já fora do envio por outra marca (manual): continua fora, nada a gravar.
        let out: bool = conn.query_row("SELECT EXISTS(SELECT 1 FROM ESF_Chip WHERE ChipId=?1 AND ExcluidoEm IS NULL AND (Status<>'livre' OR RestrictedUntil IS NOT NULL))",
            params![chip_id], |r| r.get(0)).map_err(|e| e.to_string())?;
        if out { Ok(()) } else { Err("chip não encontrado".into()) }
    }

    /// Banimento automático vencido (o prazo passou e a marca do chip ainda é a automática)?
    pub fn auto_ban_due(&self, chip_id: i32) -> bool {
        self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM ESF_Chip c JOIN ESF_ChipAutoBan b ON b.ChipId=c.ChipId
              WHERE c.ChipId=?1 AND c.Status='banido' AND c.RestrictedUntil=b.UntilAt AND b.UntilAt<=datetime('now'))",
            params![chip_id], |r| r.get(0)).unwrap_or(false)
    }

    /// Libera o chip de um banimento automático vencido (só a marca automática; manual nunca).
    pub fn release_auto_ban(&self, chip_id: i32) -> Result<bool, String> {
        let conn = self.conn();
        let changed = conn.execute(
            "UPDATE ESF_Chip SET Status='livre', RestrictedUntil=NULL WHERE ChipId=?1 AND Status='banido'
               AND RestrictedUntil=(SELECT UntilAt FROM ESF_ChipAutoBan WHERE ChipId=?1)",
            params![chip_id]).map_err(|e| e.to_string())?;
        conn.execute("DELETE FROM ESF_ChipAutoBan WHERE ChipId=?1", params![chip_id]).map_err(|e| e.to_string())?;
        Ok(changed > 0)
    }

    pub fn move_chip(&self, chip_id: i32, target_device_id: i32) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_Chip SET DeviceId=?1 WHERE ChipId=?2 AND ExcluidoEm IS NULL;",
            params![target_device_id, chip_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn set_chip_holder(&self, chip_id: i32, holder: &str) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_Chip SET Holder=?1 WHERE ChipId=?2 AND ExcluidoEm IS NULL;",
            params![holder, chip_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn mark_chip_reserve(&self, chip_id: i32, is_reserve: bool) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_Chip SET IsReserve=?1 WHERE ChipId=?2 AND ExcluidoEm IS NULL;",
            params![if is_reserve { 1 } else { 0 }, chip_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn get_restricted_chips_without_reserve(&self, company_id: i32) -> Vec<Chip> {
        let conn = self.conn();
        let mut stmt = match conn.prepare_cached(
            "SELECT c.ChipId, c.DeviceId, c.PhoneNumber, c.ChipName, c.Status, c.RestrictedUntil, c.CreatedAt
             FROM ESF_Chip c
             JOIN ESF_Device d ON c.DeviceId = d.rowid
             WHERE d.CompanyId = ?1
             AND c.ExcluidoEm IS NULL
             AND c.Status IN ('banido', 'restrito_24h', 'restrito_7d', 'restrito_custom')
             AND c.IsReserve = 0
             AND c.LinkedChipId IS NULL
             ORDER BY c.DeviceId, c.ChipName"
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![company_id], |row| {
            Ok(Chip {
                id: row.get(0)?,
                device_id: row.get(1)?,
                phone_number: row.get(2)?,
                chip_name: row.get(3)?,
                status: row.get(4)?,
                restricted_until: row.get(5)?,
                created_at: row.get(6)?,
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    // ============================================================
    // CONTATOS (com soft delete, retry, custom_message)
    // ============================================================

    pub fn get_contacts(&self, campaign_id: i32) -> Vec<Contact> {
        let conn = self.conn();
        let mut stmt = match conn.prepare_cached(
            "SELECT ContactId, CampaignId, ContactName, Phone, Status, SentAt, ExtraFieldsJson
             FROM ESF_Contact WHERE CampaignId = ?1 AND ExcluidoEm IS NULL ORDER BY ContactId ASC"
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![campaign_id], |row| {
            Ok(Contact {
                id: row.get(0)?,
                campaign_id: row.get(1)?,
                contact_name: row.get(2)?,
                phone: row.get(3)?,
                status: row.get(4)?,
                sent_at: row.get(5)?,
                extra_fields: parse_extra_fields(row.get(6)?),
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    pub fn get_pending_contacts(&self, campaign_id: i32, limit: i32) -> Vec<Contact> {
        let conn = self.conn();
        let mut stmt = match conn.prepare_cached(
            "SELECT ContactId, CampaignId, ContactName, Phone, Status, SentAt, ExtraFieldsJson
             FROM ESF_Contact WHERE CampaignId = ?1 AND Status = 'pending' AND ExcluidoEm IS NULL
             ORDER BY ContactId ASC LIMIT ?2"
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![campaign_id, limit], |row| {
            Ok(Contact {
                id: row.get(0)?,
                campaign_id: row.get(1)?,
                contact_name: row.get(2)?,
                phone: row.get(3)?,
                status: row.get(4)?,
                sent_at: row.get(5)?,
                extra_fields: parse_extra_fields(row.get(6)?),
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    pub fn import_contacts(&self, campaign_id: i32, contacts_list: Vec<(String, String)>) -> Result<(), String> {
        self.import_contacts_full(campaign_id, contacts_list.into_iter().map(|(n, p)| (n, p, String::new(), std::collections::HashMap::new())).collect())
    }

    /// Importa (nome, telefone, CNPJ/documento). Documento vazio herda o que o mesmo número já
    /// tinha nesta campanha: somar contatos reenvia a fila pendente sem o documento.
    pub fn import_contacts_with_documents(&self, campaign_id: i32, contacts_list: Vec<(String, String, String)>) -> Result<(), String> {
        self.import_contacts_full(campaign_id, contacts_list.into_iter().map(|(n, p, d)| (n, p, d, std::collections::HashMap::new())).collect())
    }

    /// Importa os contatos com as colunas extras da planilha (nome, telefone, colunas).
    pub fn import_contacts_with_fields(
        &self,
        campaign_id: i32,
        contacts_list: Vec<(String, String, std::collections::HashMap<String, String>)>,
    ) -> Result<(), String> {
        self.import_contacts_full(campaign_id, contacts_list.into_iter().map(|(n, p, f)| (n, p, String::new(), f)).collect())
    }

    /// Importa (nome, telefone, CNPJ/documento, colunas extras da planilha).
    pub fn import_contacts_full(
        &self,
        campaign_id: i32,
        contacts_list: Vec<(String, String, String, std::collections::HashMap<String, String>)>,
    ) -> Result<(), String> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE;").map_err(|e| e.to_string())?;
        let result = (|| -> Result<()> {
            conn.execute(
                "UPDATE ESF_Contact SET ExcluidoEm=datetime('now') WHERE CampaignId=?1 AND Status='pending' AND ExcluidoEm IS NULL;",
                params![campaign_id],
            )?;
            for (name, phone, document, fields) in contacts_list {
                let fields: std::collections::HashMap<String, String> = fields
                    .into_iter()
                    .filter(|(k, _)| !k.trim().is_empty())
                    .map(|(k, v)| (k.trim().to_string(), v))
                    .collect();
                let json = serde_json::to_string(&fields).unwrap_or_else(|_| "{}".to_string());
                conn.execute(
                    "INSERT INTO ESF_Contact (CampaignId, ContactName, Phone, Status, Document, ExtraFieldsJson) VALUES (?1, ?2, ?3, 'pending',
                        coalesce(nullif(trim(?4),''), (SELECT Document FROM ESF_Contact WHERE CampaignId=?1 AND Phone=?3 AND Document<>'' ORDER BY ContactId DESC LIMIT 1), ''), ?5);",
                    params![campaign_id, name, phone, document, json],
                )?;
            }
            // Reimportação não ressuscita descadastrados: aplica a lista da empresa na hora.
            Self::suppress_campaign_opt_outs_on(&conn, campaign_id)?;
            conn.execute(
                "UPDATE ESF_Campaign SET TotalContacts=(SELECT COUNT(*) FROM ESF_Contact WHERE CampaignId=?1 AND ExcluidoEm IS NULL), UpdatedAt=datetime('now') WHERE CampaignId=?1;",
                params![campaign_id],
            )?;
            Ok(())
        })();
        match result {
            Ok(()) => conn.execute_batch("COMMIT;").map_err(|e| e.to_string()),
            Err(e) => { let _ = conn.execute_batch("ROLLBACK;"); Err(e.to_string()) }
        }
    }

    /// Texto exato que saiu para o contato (com o nome e a variação da IA), para o relatório.
    pub fn set_sent_message(&self, contact_id: i32, message: &str) -> Result<(), String> {
        self.exec_retry("UPDATE ESF_Contact SET SentMessage=?1 WHERE ContactId=?2;", params![message, contact_id])
            .map(|_| ()).map_err(|e| e.to_string())
    }

    /// Relatório da campanha: enviados e quem recusou, com número, nome, CNPJ/documento e a
    /// mensagem que saiu. "Recusou (pediu SAIR)" = recebeu e está no descadastro da empresa;
    /// "Recusou antes do envio" = já estava descadastrado e não recebeu nada.
    pub fn sent_report(&self, campaign_id: i32) -> Result<Vec<SentReportRow>, String> {
        let conn = self.conn();
        let company: i32 = conn.query_row("SELECT CompanyId FROM ESF_Campaign WHERE CampaignId=?1", params![campaign_id], |r| r.get(0))
            .map_err(|e| e.to_string())?;
        let mut stmt = conn.prepare("SELECT PhoneDigits, CreatedAt FROM ESF_OptOut WHERE CompanyId=?1").map_err(|e| e.to_string())?;
        let refused: std::collections::HashMap<String, String> = stmt.query_map(params![company], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| e.to_string())?
            .filter_map(|r| r.ok())
            .map(|(digits, at)| (Self::opt_out_key(&digits), at))
            .collect();
        let mut stmt = conn.prepare(
            "SELECT ContactName, Phone, coalesce(Document,''), coalesce(SentMessage,''), SentAt, Status FROM ESF_Contact
             WHERE CampaignId=?1 AND Status IN ('sent','replied','opt_out') AND ExcluidoEm IS NULL ORDER BY SentAt, ContactId").map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![campaign_id], |r| Ok((
            r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?,
            r.get::<_, Option<String>>(4)?, r.get::<_, String>(5)?,
        ))).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        for row in rows {
            let (name, phone, document, message, sent_at, status) = row.map_err(|e| e.to_string())?;
            let refused_at = refused.get(&Self::opt_out_key(&phone)).cloned();
            let row = if status == "opt_out" {
                // Bloqueado antes do envio: nada saiu (a data do status não é envio).
                SentReportRow { name, phone, document, message: String::new(), sent_at: None, situation: "Recusou antes do envio".into(), refused_at }
            } else if refused_at.is_some() {
                SentReportRow { name, phone, document, message, sent_at, situation: "Recusou (pediu SAIR)".into(), refused_at }
            } else {
                SentReportRow { name, phone, document, message, sent_at, situation: "Enviado".into(), refused_at: None }
            };
            out.push(row);
        }
        Ok(out)
    }

    /// Colunas da planilha presentes nos contatos ativos da campanha (união, em ordem alfabética).
    pub fn campaign_sheet_columns(&self, campaign_id: i32) -> Result<Vec<String>, String> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT ExtraFieldsJson FROM ESF_Contact WHERE CampaignId=?1 AND ExcluidoEm IS NULL")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![campaign_id], |r| r.get::<_, Option<String>>(0))
            .map_err(|e| e.to_string())?;
        let mut cols = std::collections::BTreeSet::new();
        for row in rows {
            cols.extend(parse_extra_fields(row.map_err(|e| e.to_string())?).into_keys());
        }
        Ok(cols.into_iter().collect())
    }

    /// Trava final do corpo: o contato sai da fila como 'blocked_missing_var' (motivo em
    /// CustomMessage), sem passar pelo chip. Só age em contato ainda pendente.
    pub fn mark_contact_blocked_missing_var(&self, contact_id: i32, campaign_id: i32, reason: &str) -> Result<(), String> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE;").map_err(|e| e.to_string())?;
        let result = (|| -> Result<()> {
            conn.execute(
                "UPDATE ESF_Contact SET Status='blocked_missing_var', CustomMessage=?1, SentAt=datetime('now')
                 WHERE ContactId=?2 AND CampaignId=?3 AND Status='pending' AND ExcluidoEm IS NULL",
                params![reason, contact_id, campaign_id],
            )?;
            conn.execute("UPDATE ESF_Campaign SET UpdatedAt=datetime('now') WHERE CampaignId=?1", params![campaign_id])?;
            Ok(())
        })();
        match result {
            Ok(()) => conn.execute_batch("COMMIT;").map_err(|e| e.to_string()),
            Err(e) => { let _ = conn.execute_batch("ROLLBACK;"); Err(e.to_string()) }
        }
    }

    pub fn update_contact_status(&self, contact_id: i32, status: &str) -> Result<(), String> {
        self.exec_retry(
            "UPDATE ESF_Contact SET Status=?1, SentAt=datetime('now') WHERE ContactId=?2;",
            params![status, contact_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Sequência cortada depois de `parts` partes entregues: "incomplete" (nunca "enviado"; o restante
    /// sai depois pelo mesmo chip, pela onda de reenvio). O contador SentContacts não muda.
    pub fn mark_contact_incomplete(&self, contact_id: i32, parts: u32) -> Result<(), String> {
        self.exec_retry(
            "UPDATE ESF_Contact SET Status='incomplete', PartesEnviadas=?1, SentAt=datetime('now') WHERE ContactId=?2;",
            params![parts as i64, contact_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn record_contact_send_failure(&self, campaign_id: i32, contact_id: i32) -> Result<(), String> {
        let conn = self.conn();
        conn.execute(
            "UPDATE ESF_Contact SET RetryCount=RetryCount+1,
             Status=CASE WHEN RetryCount+1 >= 3 THEN 'failed' ELSE 'pending' END, SentAt=datetime('now')
             WHERE ContactId=?1 AND CampaignId=?2 AND Status='pending' AND ExcluidoEm IS NULL",
            params![contact_id, campaign_id],
        ).map_err(|e| e.to_string())?;
        conn.execute(
            "UPDATE ESF_Campaign SET FailedContacts=(SELECT COUNT(*) FROM ESF_Contact WHERE CampaignId=?1 AND Status='failed' AND ExcluidoEm IS NULL)
             WHERE CampaignId=?1",
            params![campaign_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn retry_failed_contacts(&self, campaign_id: i32) -> Result<usize, String> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE;").map_err(|e| e.to_string())?;
        let result = (|| -> Result<usize> {
            let count = conn.execute(
                "UPDATE ESF_Contact SET Status='pending', RetryCount=0 WHERE CampaignId=?1 AND Status='failed' AND ExcluidoEm IS NULL",
                params![campaign_id],
            )?;
            conn.execute(
                "UPDATE ESF_Campaign SET FailedContacts=0, Status='paused', UpdatedAt=datetime('now') WHERE CampaignId=?1",
                params![campaign_id],
            )?;
            Ok(count)
        })();
        match result {
            Ok(count) => { conn.execute_batch("COMMIT;").map_err(|e| e.to_string())?; Ok(count) }
            Err(e) => { let _ = conn.execute_batch("ROLLBACK;"); Err(e.to_string()) }
        }
    }

    /// Reseta todos os contatos da campanha para 'pending' e zera contadores para permitir novo disparo completo
    pub fn reset_campaign_contacts(&self, campaign_id: i32) -> Result<usize, String> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE;").map_err(|e| e.to_string())?;
        let result = (|| -> Result<usize> {
            let count = conn.execute(
                "UPDATE ESF_Contact SET Status='pending', RetryCount=0 WHERE CampaignId=?1 AND ExcluidoEm IS NULL",
                params![campaign_id],
            )?;
            // Reiniciar a fila não desfaz um descadastro.
            Self::suppress_campaign_opt_outs_on(&conn, campaign_id)?;
            conn.execute(
                "UPDATE ESF_Campaign SET SentContacts=0, FailedContacts=0, Status='draft', UpdatedAt=datetime('now') WHERE CampaignId=?1",
                params![campaign_id],
            )?;
            Ok(count)
        })();
        match result {
            Ok(count) => { conn.execute_batch("COMMIT;").map_err(|e| e.to_string())?; Ok(count) }
            Err(e) => { let _ = conn.execute_batch("ROLLBACK;"); Err(e.to_string()) }
        }
    }

    pub fn set_contact_custom_message(&self, contact_id: i32, message: &str) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_Contact SET CustomMessage=?1 WHERE ContactId=?2;",
            params![message, contact_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn get_next_pending_contact(&self, campaign_id: i32) -> Option<Contact> {
        self.try_get_next_pending_contact(campaign_id).ok().flatten()
    }

    /// Próximo contato pendente com id maior que `after_id` (pré-carregamento da mensagem).
    pub fn try_get_pending_contact_after(&self, campaign_id: i32, after_id: i32) -> Result<Option<Contact>> {
        self.pooled_conn()?.query_row(
            "SELECT ContactId, CampaignId, ContactName, Phone, Status, SentAt, ExtraFieldsJson
             FROM ESF_Contact WHERE CampaignId = ?1 AND Status = 'pending' AND ExcluidoEm IS NULL AND ContactId > ?2
             ORDER BY ContactId ASC LIMIT 1",
            params![campaign_id, after_id],
            |row| {
                Ok(Contact {
                    id: row.get(0)?,
                    campaign_id: row.get(1)?,
                    contact_name: row.get(2)?,
                    phone: row.get(3)?,
                    status: row.get(4)?,
                    sent_at: row.get(5)?,
                    extra_fields: parse_extra_fields(row.get(6)?),
                })
            },
        ).optional()
    }

    pub fn try_get_next_pending_contact(&self, campaign_id: i32) -> Result<Option<Contact>> {
        self.pooled_conn()?.query_row(
            "SELECT ContactId, CampaignId, ContactName, Phone, Status, SentAt, ExtraFieldsJson
             FROM ESF_Contact WHERE CampaignId = ?1 AND Status = 'pending' AND ExcluidoEm IS NULL
             ORDER BY ContactId ASC LIMIT 1",
            params![campaign_id],
            |row| {
                Ok(Contact {
                    id: row.get(0)?,
                    campaign_id: row.get(1)?,
                    contact_name: row.get(2)?,
                    phone: row.get(3)?,
                    status: row.get(4)?,
                    sent_at: row.get(5)?,
                    extra_fields: parse_extra_fields(row.get(6)?),
                })
            },
        ).optional()
    }

    /// Até `limit` contatos pendentes, do mais antigo ao mais novo. Com aparelhos em paralelo, cada um
    /// pega o primeiro que nenhum outro esteja enviando.
    pub fn try_get_pending_contacts(&self, campaign_id: i32, limit: i64) -> Result<Vec<Contact>> {
        let conn = self.pooled_conn()?;
        let mut stmt = conn.prepare_cached(
            "SELECT ContactId, CampaignId, ContactName, Phone, Status, SentAt, ExtraFieldsJson
             FROM ESF_Contact WHERE CampaignId = ?1 AND Status = 'pending' AND ExcluidoEm IS NULL
             ORDER BY ContactId ASC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![campaign_id, limit], |row| {
            Ok(Contact {
                id: row.get(0)?,
                campaign_id: row.get(1)?,
                // Item 223: sem CNPJ/número na frente do nome (IA, {nome} e trava de valores).
                contact_name: crate::body_vars::strip_document_prefix(&row.get::<_, String>(2)?),
                phone: row.get(3)?,
                status: row.get(4)?,
                sent_at: row.get(5)?,
                extra_fields: parse_extra_fields(row.get(6)?),
            })
        })?;
        rows.collect()
    }

    /// Enviados da campanha agora: com aparelhos em paralelo, a foto carregada no início do ciclo envelhece.
    pub fn campaign_sent_count(&self, campaign_id: i32) -> Result<i32> {
        self.pooled_conn()?.query_row("SELECT SentContacts FROM ESF_Campaign WHERE CampaignId = ?1", params![campaign_id], |row| row.get(0))
    }

    pub fn has_pending_contact(&self, campaign_id: i32) -> bool {
        let Ok(conn) = self.pooled_conn() else { return false; };
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM ESF_Contact WHERE CampaignId = ?1 AND Status = 'pending' AND ExcluidoEm IS NULL LIMIT 1)",
            params![campaign_id],
            |row| row.get::<_, bool>(0),
        ).unwrap_or(false)
    }

    // ============================================================
    // SENT HISTORY (dedup)
    // ============================================================

    pub fn was_already_sent(&self, phone: &str, campaign_id: i32) -> bool {
        self.try_was_already_sent(phone, campaign_id).unwrap_or(false)
    }

    // ============================================================
    // DESCADASTRO (opt-out)
    // ============================================================

    /// Chave do descadastro: só dígitos, sem o 9º dígito do celular BR, para casar
    /// "+55 75 98805-2539" com "557588052539" (como o WhatsApp mostra).
    pub fn opt_out_key(phone: &str) -> String {
        let d: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
        let d = d.trim_start_matches('0').to_string();
        // Só remove o DDI 55 quando ele está presente (12-13 dígitos): o DDD 55 (RS) também existe.
        let local = if (d.len() == 12 || d.len() == 13) && d.starts_with("55") { &d[2..] } else { &d[..] };
        let core = if local.len() == 11 && local.as_bytes()[2] == b'9' {
            format!("{}{}", &local[..2], &local[3..])
        } else {
            local.to_string()
        };
        core
    }

    /// Número na lista "não disparar" por não ter WhatsApp.
    pub fn is_no_whatsapp(&self, company_id: i32, phone: &str) -> bool {
        let key = Self::opt_out_key(phone);
        if key.is_empty() {
            return false;
        }
        self.conn()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM ESF_NoWhatsApp WHERE CompanyId = ?1 AND PhoneDigits = ?2);",
                params![company_id, key],
                |row| row.get(0),
            )
            .unwrap_or(false)
    }

    /// Põe o número na lista "não disparar" e marca como 'no_whatsapp' os contatos dele ainda não
    /// enviados em todas as campanhas da empresa.
    pub fn add_no_whatsapp(&self, company_id: i32, phone: &str, reason: &str) -> Result<(), String> {
        let key = Self::opt_out_key(phone);
        if key.is_empty() {
            return Err("número inválido".to_string());
        }
        let conn = self.conn();
        conn.execute(
            "INSERT OR IGNORE INTO ESF_NoWhatsApp (CompanyId, PhoneDigits, Reason) VALUES (?1, ?2, ?3);",
            params![company_id, key, reason],
        )
        .map_err(|e| e.to_string())?;
        let mut stmt = conn
            .prepare(
                "SELECT c.ContactId, c.Phone, c.CampaignId FROM ESF_Contact c JOIN ESF_Campaign k ON k.CampaignId = c.CampaignId
                 WHERE k.CompanyId = ?1 AND c.Status IN ('pending', 'failed') AND c.ExcluidoEm IS NULL;",
            )
            .map_err(|e| e.to_string())?;
        let rows: Vec<(i32, String, i32)> = stmt
            .query_map(params![company_id], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, String>(1)?, r.get::<_, i32>(2)?)))
            .map_err(|e| e.to_string())?
            .filter_map(|r| r.ok())
            .filter(|(_, p, _)| Self::opt_out_key(p) == key)
            .collect();
        drop(stmt);
        for (contact_id, _, campaign_id) in rows {
            let _ = conn.execute("UPDATE ESF_Contact SET Status='no_whatsapp' WHERE ContactId=?1;", params![contact_id]);
            let _ = conn.execute(
                "UPDATE ESF_Campaign SET FailedContacts=(SELECT COUNT(*) FROM ESF_Contact WHERE CampaignId=?1 AND Status='failed' AND ExcluidoEm IS NULL)
                 WHERE CampaignId=?1",
                params![campaign_id],
            );
        }
        Ok(())
    }

    /// Falha fechada: se a consulta der erro, trata como descadastrado (não envia).
    pub fn is_opted_out(&self, company_id: i32, phone: &str) -> bool {
        let key = Self::opt_out_key(phone);
        if key.is_empty() {
            return false;
        }
        self.conn()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM ESF_OptOut WHERE CompanyId = ?1 AND PhoneDigits = ?2);",
                params![company_id, key],
                |row| row.get(0),
            )
            .unwrap_or(true)
    }

    /// Descadastrado em QUALQUER empresa do Esfera (régua ao vivo). Falha fechada: erro na
    /// consulta conta como descadastrado.
    pub fn is_opted_out_any_company(&self, phone: &str) -> bool {
        let key = Self::opt_out_key(phone);
        if key.is_empty() {
            return false;
        }
        self.conn()
            .query_row("SELECT EXISTS(SELECT 1 FROM ESF_OptOut WHERE PhoneDigits = ?1);", params![key], |row| row.get(0))
            .unwrap_or(true)
    }

    /// Marca como 'opt_out' os contatos ainda não enviados (pendentes ou com falha) desse número
    /// em TODAS as campanhas da empresa. Só a empresa do pedido é afetada.
    pub fn suppress_pending_for_opt_out(&self, company_id: i32, phone: &str) -> usize {
        let key = Self::opt_out_key(phone);
        let conn = self.conn();
        Self::suppress_company_contacts_on(&conn, company_id, &key)
    }

    /// Versão sobre uma conexão já aberta (uso dentro de transações). Não chama `self.conn()`
    /// porque o guard do banco não é reentrante.
    fn suppress_company_contacts_on(conn: &Connection, company_id: i32, key: &str) -> usize {
        if key.is_empty() {
            return 0;
        }
        let mut stmt = match conn.prepare(
            "SELECT c.ContactId, c.Phone FROM ESF_Contact c JOIN ESF_Campaign k ON k.CampaignId = c.CampaignId
             WHERE k.CompanyId = ?1 AND c.Status IN ('pending', 'failed') AND c.ExcluidoEm IS NULL;",
        ) {
            Ok(s) => s,
            Err(_) => return 0,
        };
        let ids: Vec<i32> = stmt
            .query_map(params![company_id], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, String>(1)?)))
            .map(|rows| rows.filter_map(|r| r.ok()).filter(|(_, p)| Self::opt_out_key(p) == key).map(|(id, _)| id).collect())
            .unwrap_or_default();
        drop(stmt);
        for id in &ids {
            let _ = conn.execute("UPDATE ESF_Contact SET Status = 'opt_out' WHERE ContactId = ?1;", params![id]);
        }
        ids.len()
    }

    /// Reaplica a lista de descadastrados da empresa sobre uma campanha (usado ao importar ou
    /// reiniciar a fila): quem pediu SAIR nunca volta a 'pending', mesmo numa reimportação.
    fn suppress_campaign_opt_outs_on(conn: &Connection, campaign_id: i32) -> rusqlite::Result<usize> {
        let company_id: i32 = match conn
            .query_row("SELECT CompanyId FROM ESF_Campaign WHERE CampaignId = ?1;", params![campaign_id], |r| r.get(0))
            .optional()?
        {
            Some(id) => id,
            None => return Ok(0),
        };
        let keys: std::collections::HashSet<String> = {
            let mut stmt = conn.prepare("SELECT PhoneDigits FROM ESF_OptOut WHERE CompanyId = ?1;")?;
            let rows = stmt.query_map(params![company_id], |r| r.get::<_, String>(0))?;
            rows.filter_map(|r| r.ok()).collect()
        };
        if keys.is_empty() {
            return Ok(0);
        }
        let ids: Vec<i32> = {
            let mut stmt = conn.prepare(
                "SELECT ContactId, Phone FROM ESF_Contact WHERE CampaignId = ?1 AND Status IN ('pending', 'failed') AND ExcluidoEm IS NULL;",
            )?;
            let rows = stmt.query_map(params![campaign_id], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, String>(1)?)))?;
            rows.filter_map(|r| r.ok()).filter(|(_, p)| keys.contains(&Self::opt_out_key(p))).map(|(id, _)| id).collect()
        };
        for id in &ids {
            conn.execute("UPDATE ESF_Contact SET Status = 'opt_out' WHERE ContactId = ?1;", params![id])?;
        }
        Ok(ids.len())
    }

    /// Grava um pedido de descadastro vindo por API (ex.: VEXOR) de forma durável e idempotente.
    /// Tudo numa única transação: evento (chave estável), ESF_OptOut e supressão nas campanhas
    /// da empresa. Só retorna Ok depois do COMMIT com `synchronous=FULL` (fsync), que é o que
    /// autoriza o ACK ao remetente. Reenvio do mesmo EventId devolve "duplicate" sem alterar nada.
    pub fn record_opt_out_event(
        &self,
        event_id: &str,
        company_id: i32,
        phone: &str,
        source: &str,
        reason: &str,
        received_at: &str,
    ) -> std::result::Result<OptOutRecordOutcome, String> {
        let key = Self::opt_out_key(phone);
        if key.len() < 8 {
            return Err("Número inválido.".to_string());
        }
        if event_id.trim().is_empty() || event_id.len() > 200 {
            return Err("EventId inválido.".to_string());
        }
        let conn = self.conn();
        let _ = conn.execute_batch("PRAGMA synchronous=FULL;");
        conn.execute_batch("BEGIN IMMEDIATE;").map_err(|e| e.to_string())?;
        let result = (|| -> Result<OptOutRecordOutcome> {
            let existing: Option<(i32, String)> = conn
                .query_row(
                    "SELECT CompanyId, PhoneDigits FROM ESF_OptOutEvent WHERE EventId = ?1;",
                    params![event_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            if let Some((existing_company, existing_key)) = existing {
                if existing_company == company_id && existing_key == key {
                    conn.execute("INSERT OR IGNORE INTO ESF_OptOutConfirm (CompanyId,PhoneDigits,Phone,Serial,CampaignId,ConfirmationText) SELECT CompanyId,PhoneDigits,Phone,Serial,CampaignId,ConfirmationText FROM ESF_DeviceInbound WHERE EventId=?1 AND CompanyId=?2 AND PhoneDigits=?3", params![event_id,company_id,key])?;
                }
                return Ok(OptOutRecordOutcome {
                    status: "duplicate",
                    phone_key: existing_key,
                    suppressed: 0,
                    same_company: existing_company == company_id,
                });
            }
            conn.execute(
                "INSERT INTO ESF_OptOutEvent (EventId, CompanyId, PhoneDigits, PhoneE164, Source, Reason, ReceivedAt)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
                params![event_id, company_id, key, phone.trim(), source, reason, received_at],
            )?;
            conn.execute(
                "INSERT OR REPLACE INTO ESF_OptOut (CompanyId, PhoneDigits, Reason, CreatedAt) VALUES (?1, ?2, ?3, datetime('now'));",
                params![company_id, key, reason],
            )?;
            let suppressed = Self::suppress_company_contacts_on(&conn, company_id, &key);
            // Revisões aprovadas no VEXOR retornam pelo mesmo eventId do aparelho.
            conn.execute("INSERT OR IGNORE INTO ESF_OptOutConfirm
                (CompanyId, PhoneDigits, Phone, Serial, CampaignId, ConfirmationText)
                SELECT CompanyId, PhoneDigits, Phone, Serial, CampaignId, ConfirmationText
                FROM ESF_DeviceInbound WHERE EventId=?1 AND CompanyId=?2 AND PhoneDigits=?3",
                params![event_id, company_id, key])?;
            Ok(OptOutRecordOutcome { status: "recorded", phone_key: key.clone(), suppressed, same_company: true })
        })();
        let outcome = match result {
            Ok(o) => conn.execute_batch("COMMIT;").map(|_| o).map_err(|e| e.to_string()),
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK;");
                Err(e.to_string())
            }
        };
        let _ = conn.execute_batch("PRAGMA synchronous=NORMAL;");
        outcome
    }

    /// O lote só é persistido quando todas as linhas são JSON válido.
    pub fn enqueue_device_batch(&self, company: i32, serial: &str, lines: &str) -> Result<(), String> {
        use sha2::{Digest, Sha256};
        let mut rows = Vec::new();
        for line in lines.lines().map(str::trim).filter(|l| !l.is_empty()) {
            let value: serde_json::Value = serde_json::from_str(line).map_err(|_| "Linha de resposta inválida".to_string())?;
            if !value.is_object() { return Err("Linha de resposta inválida".into()); }
            let id = hex::encode(Sha256::digest(format!("{}|{}|{}", company, serial, line).as_bytes()));
            rows.push((id, line));
        }
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE").map_err(|e|e.to_string())?;
        let result = (|| -> rusqlite::Result<()> {
            for (id,line) in rows { conn.execute("INSERT OR IGNORE INTO ESF_DeviceOutbox(EventId,CompanyId,Serial,Line) VALUES(?1,?2,?3,?4)", params![id,company,serial,line])?; }
            Ok(())
        })();
        match result { Ok(()) => conn.execute_batch("COMMIT").map_err(|e|e.to_string()), Err(e) => { let _ = conn.execute_batch("ROLLBACK"); Err(e.to_string()) } }
    }

    pub fn pending_device_messages(&self) -> Result<Vec<(String,i32,String,String)>, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT EventId,CompanyId,Serial,Line FROM ESF_DeviceOutbox WHERE Delivered=0 AND NextAt<=datetime('now') ORDER BY rowid LIMIT 100").map_err(|e|e.to_string())?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?))).map_err(|e|e.to_string())?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e|e.to_string())
    }

    pub fn defer_device_message(&self, id: &str) -> Result<(), String> {
        self.conn().execute("UPDATE ESF_DeviceOutbox SET NextAt=datetime('now','+60 seconds') WHERE EventId=?1 AND Delivered=0", params![id]).map(|_| ()).map_err(|e|e.to_string())
    }

    pub fn acknowledge_device_message(&self, id: &str) -> Result<(), String> {
        self.conn().execute("UPDATE ESF_DeviceOutbox SET Delivered=1,Line='' WHERE EventId=?1", params![id]).map(|_| ()).map_err(|e|e.to_string())
    }

    /// Item 124: chave geral das respostas do retorno_ia pelos aparelhos (desligada até o dono aprovar).
    pub fn auto_reply_live(&self) -> bool {
        self.conn().query_row("SELECT Live FROM ESF_AutoReplyConfig WHERE Id=1", [], |r| r.get::<_, i64>(0)).unwrap_or(0) == 1
    }

    pub fn set_auto_reply_live(&self, live: bool) -> Result<(), String> {
        self.conn().execute("UPDATE ESF_AutoReplyConfig SET Live=?1 WHERE Id=1", params![live as i64]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Item 124: põe na fila a resposta do retorno_ia a um cliente que respondeu no aparelho. Só aceita o canal que
    /// disparou: o evento existe neste aparelho, pacote e usuário, o número é o da resposta e houve disparo de
    /// campanha desse canal para esse número antes dela. Idempotente pelo ActionId (devolve o estado atual).
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_auto_reply(&self, company: i32, action_id: i64, event_id: &str, device: &str, package: &str, user: u32, phone: &str, text: &str) -> Result<String, String> {
        if let Some((status, _)) = self.auto_reply_status(company, action_id) { return Ok(status); }
        if !self.auto_reply_live() { return Err("desligado".into()); }
        let text = text.trim();
        if action_id <= 0 || text.is_empty() || text.chars().count() > 1000 || text.to_lowercase().contains("http") {
            return Err("texto_invalido".into());
        }
        if !crate::adb_manager::AdbManager::WHATSAPP_PACKAGES.contains(&package) { return Err("pacote_invalido".into()); }
        let key = Self::reply_phone_key(phone).ok_or("telefone_invalido")?;
        let target = normalize_brazil_phone(phone).ok_or("telefone_invalido")?;
        if self.auto_reply_opted_out(company, phone) { return Err("descadastrado".into()); }
        let conn = self.conn();
        let device_id: i64 = conn.query_row(
            "SELECT rowid FROM ESF_Device WHERE CompanyId=?1 AND (EsferaDeviceId=?2 OR AdbDeviceId=?2) LIMIT 1",
            params![company, device], |r| r.get(0)).map_err(|_| "aparelho_desconhecido".to_string())?;
        let same_channel: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM ESF_ReplyInbound r WHERE r.EventId=?1 AND r.DeviceId=?2 AND r.Package=?3 AND r.User=?4
               AND r.PhoneDigits=?5 AND EXISTS(SELECT 1 FROM ESF_ChipAttempt a WHERE a.PhoneDigits=r.PhoneDigits
                 AND a.SourceDeviceId=r.DeviceId AND (CASE WHEN a.SourcePackage='' THEN 'com.whatsapp' ELSE a.SourcePackage END)=r.Package
                 AND a.SourceUser=r.User AND a.Purpose='campaign' AND a.Outcome='enviado' AND a.CreatedAt<r.ReceivedAt))",
            params![event_id, device_id, package, user, key], |r| r.get(0)).map_err(|e| e.to_string())?;
        if !same_channel { return Err("canal_diferente_do_disparo".into()); }
        conn.execute("INSERT OR IGNORE INTO ESF_AutoReply(ActionId,CompanyId,EventId,DeviceId,Package,User,Phone,Text) VALUES(?1,?2,?3,?4,?5,?6,?7,?8)",
            params![action_id, company, event_id, device_id, package, user, target, text]).map_err(|e| e.to_string())?;
        Ok("pendente".into())
    }

    pub fn auto_reply_status(&self, company: i32, action_id: i64) -> Option<(String, String)> {
        self.conn().query_row("SELECT Status,Error FROM ESF_AutoReply WHERE ActionId=?1 AND CompanyId=?2",
            params![action_id, company], |r| Ok((r.get(0)?, r.get(1)?))).ok()
    }

    fn auto_reply_opted_out(&self, company: i32, phone: &str) -> bool {
        self.conn().query_row("SELECT EXISTS(SELECT 1 FROM ESF_OptOut WHERE CompanyId=?1 AND PhoneDigits=?2)",
            params![company, Self::opt_out_key(phone)], |r| r.get::<_, bool>(0)).unwrap_or(true)
    }

    /// Respostas prontas para sair. Com a chave desligada, nenhuma; pendente com mais de 30 min expira (a conversa
    /// andou) e número descadastrado depois da fila é bloqueado.
    pub fn pending_auto_replies(&self) -> Result<Vec<AutoReply>, String> {
        if !self.auto_reply_live() { return Ok(Vec::new()); }
        let conn = self.conn();
        conn.execute("UPDATE ESF_AutoReply SET Status='expirada',Error='resposta velha não é enviada',FinishedAt=datetime('now')
                      WHERE Status='pendente' AND CreatedAt<datetime('now','-30 minutes')", []).map_err(|e| e.to_string())?;
        let mut stmt = conn.prepare("SELECT ActionId,CompanyId,DeviceId,Package,User,Phone,Text FROM ESF_AutoReply
                                     WHERE Status='pendente' ORDER BY ActionId LIMIT 20").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| Ok(AutoReply {
            action_id: r.get(0)?, company_id: r.get(1)?, device_id: r.get(2)?, package: r.get(3)?, user: r.get(4)?,
            phone: r.get(5)?, text: r.get(6)?,
        })).map_err(|e| e.to_string())?;
        let all = rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e| e.to_string())?;
        drop(stmt);
        drop(conn);
        let mut out = Vec::new();
        for r in all {
            if self.auto_reply_opted_out(r.company_id, &r.phone) {
                let _ = self.finish_auto_reply(r.action_id, "bloqueada", "descadastrado depois da fila");
            } else {
                out.push(r);
            }
        }
        Ok(out)
    }

    /// pendente -> enviando, uma vez só (outra rodada não pega a mesma resposta).
    pub fn claim_auto_reply(&self, action_id: i64) -> Result<bool, String> {
        self.conn().execute("UPDATE ESF_AutoReply SET Status='enviando' WHERE ActionId=?1 AND Status='pendente'", params![action_id])
            .map(|n| n == 1).map_err(|e| e.to_string())
    }

    pub fn finish_auto_reply(&self, action_id: i64, status: &str, error: &str) -> Result<(), String> {
        self.conn().execute("UPDATE ESF_AutoReply SET Status=?2,Error=?3,FinishedAt=datetime('now') WHERE ActionId=?1",
            params![action_id, status, error.chars().take(200).collect::<String>()]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Resposta ao cliente: conta nos limites do chip e no teto da rede, fora da amostra da campanha.
    pub fn reserve_auto_reply_attempt(&self, chip: &Chip, company_id: i32, phone: &str) -> Result<i64, String> {
        self.reserve_attempt(chip, company_id, 0, phone, "resposta", chrono::Utc::now())
    }

    /// Guarda a origem antes de enviar ao VEXOR; assim uma revisão posterior volta ao aparelho certo.
    pub fn remember_device_inbound(&self, event_id: &str, company: i32, phone: &str, serial: &str, text: &str) -> Result<(), String> {
        let key = Self::validate_opt_out_phone(phone)?;
        let conn = self.conn();
        let campaign: Option<i32> = conn.query_row(
            "SELECT a.CampaignId FROM ESF_ChipAttempt a JOIN ESF_Chip c ON c.ChipId=a.ChipId JOIN ESF_Device d ON d.rowid=c.DeviceId WHERE a.CompanyId=?1 AND a.PhoneDigits=?2 AND a.Purpose='campaign' AND (d.AdbDeviceId=?3 OR d.EsferaDeviceId=?3 OR d.CurrentAdbAddress=?3) ORDER BY a.AttemptId DESC LIMIT 1",
            params![company, key, serial], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
        conn.execute("INSERT OR IGNORE INTO ESF_DeviceInbound(EventId, CompanyId, PhoneDigits, Phone, Serial, CampaignId, ConfirmationText) VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![event_id, company, key, phone, serial, campaign, text]).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn confirmation_counts(&self, company: i32, campaign: i32) -> Result<(i64,i64,i64), String> {
        self.conn().query_row("SELECT COALESCE(SUM(CASE WHEN Status='pending' THEN 1 ELSE 0 END),0), COALESCE(SUM(CASE WHEN Status='sent' THEN 1 ELSE 0 END),0), COALESCE(SUM(CASE WHEN Status IN ('sending','uncertain') THEN 1 ELSE 0 END),0) FROM ESF_OptOutConfirm WHERE CompanyId=?1 AND CampaignId=?2", params![company,campaign], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?))).map_err(|e| e.to_string())
    }

    /// Lista somente itens pendentes: um envio iniciado e interrompido não é repetido automaticamente.
    pub fn pending_confirmations(&self) -> Vec<(i32,String,String,String,String)> {
        let conn = self.conn();
        let mut q = match conn.prepare("SELECT CompanyId,PhoneDigits,Phone,Serial,ConfirmationText FROM ESF_OptOutConfirm WHERE Status='pending' ORDER BY CreatedAt LIMIT 100") { Ok(q) => q, Err(_) => return vec![] };
        q.query_map([], |r| Ok((r.get(0)?,r.get(1)?,r.get(2)?,r.get(3)?,r.get(4)?))).map(|v| v.filter_map(|x| x.ok()).collect()).unwrap_or_default()
    }

    pub fn claim_confirmation(&self, company: i32, key: &str) -> Result<bool, String> {
        self.conn().execute("UPDATE ESF_OptOutConfirm SET Status='sending',Attempts=Attempts+1 WHERE CompanyId=?1 AND PhoneDigits=?2 AND Status='pending'", params![company,key]).map(|n| n==1).map_err(|e| e.to_string())
    }
    pub fn finish_confirmation(&self, company: i32, key: &str, sent: bool, error: &str) -> Result<(), String> {
        self.conn().execute("UPDATE ESF_OptOutConfirm SET Status=?1, LastError=?2, SentAt=CASE WHEN ?3 THEN datetime('now') ELSE NULL END WHERE CompanyId=?4 AND PhoneDigits=?5 AND Status='sending'", params![if sent {"sent"} else if error.starts_with("CANCELADO:") || error.starts_with("CONTA_RESTRITA:") {"pending"} else {"uncertain"},error,sent,company,key]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Lista os eventos de descadastro recebidos por API para auditoria (sem conversas).
    pub fn list_opt_out_events(&self, company_id: i32, limit: i32) -> Vec<(String, String, String, String, String)> {
        let conn = self.conn();
        let mut stmt = match conn.prepare(
            "SELECT EventId, PhoneDigits, Source, Reason, RecordedAt FROM ESF_OptOutEvent WHERE CompanyId = ?1 ORDER BY RecordedAt DESC LIMIT ?2;",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![company_id, limit], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .map(|rows| rows.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    /// Valida que o telefone para descadastro possui DDD (10 ou 11 dígitos locais, ou 12-13 com DDI 55).
    /// Rejeita números de 8 ou 9 dígitos sem DDD com mensagem clara.
    pub fn validate_opt_out_phone(phone: &str) -> std::result::Result<String, String> {
        let d: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
        let d = d.trim_start_matches('0').to_string();
        if d.is_empty() {
            return Err("Número inválido: informe DDD + número.".to_string());
        }
        if d.len() == 8 || d.len() == 9 {
            return Err(format!(
                "Número '{}' está sem DDD. Informe o DDD com 2 dígitos + número (ex.: 75988052539).",
                phone.trim()
            ));
        }
        let key = Self::opt_out_key(phone);
        if key.len() < 10 {
            return Err(format!(
                "Número '{}' inválido ou sem DDD. Informe o DDD com 2 dígitos + número.",
                phone.trim()
            ));
        }
        if key.len() > 11 {
            return Err(format!("Número '{}' inválido (dígitos em excesso).", phone.trim()));
        }
        Ok(key)
    }

    pub fn add_opt_out(&self, company_id: i32, phone: &str, reason: &str) -> Result<(), String> {
        let key = Self::validate_opt_out_phone(phone)?;
        self.conn()
            .execute(
                "INSERT OR REPLACE INTO ESF_OptOut (CompanyId, PhoneDigits, Reason, CreatedAt) VALUES (?1, ?2, ?3, datetime('now'));",
                params![company_id, key, reason],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn remove_opt_out(&self, company_id: i32, phone_digits: &str) -> Result<(), String> {
        self.conn()
            .execute(
                "DELETE FROM ESF_OptOut WHERE CompanyId = ?1 AND PhoneDigits = ?2;",
                params![company_id, Self::opt_out_key(phone_digits)],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    pub fn list_opt_outs(&self, company_id: i32) -> Vec<(String, String, String)> {
        let conn = self.conn();
        let mut stmt = match conn.prepare(
            "SELECT PhoneDigits, Reason, CreatedAt FROM ESF_OptOut WHERE CompanyId = ?1 ORDER BY CreatedAt DESC;",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![company_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .map(|rows| rows.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    /// Registra auditoria de adição ou remoção no descadastro (quem, quando, número, ação).
    pub fn record_opt_out_audit(
        &self,
        company_id: i32,
        phone: &str,
        action: &str,
        actor_name: &str,
        actor_role: &str,
        detail: &str,
    ) -> std::result::Result<(), String> {
        let key = Self::opt_out_key(phone);
        let phone_stored = if key.is_empty() { phone.trim().to_string() } else { key };
        self.conn()
            .execute(
                "INSERT INTO ESF_OptOutAudit (CompanyId, PhoneDigits, Action, ActorName, ActorRole, Detail, CreatedAt)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, datetime('now'));",
                params![company_id, phone_stored, action, actor_name, actor_role, detail],
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Lista registros de auditoria de descadastro da empresa.
    pub fn list_opt_out_audit(&self, company_id: i32, limit: i32) -> Vec<OptOutAuditEntry> {
        let conn = self.conn();
        let mut stmt = match conn.prepare(
            "SELECT AuditId, CompanyId, PhoneDigits, Action, ActorName, ActorRole, Detail, CreatedAt
             FROM ESF_OptOutAudit
             WHERE CompanyId = ?1
             ORDER BY AuditId DESC
             LIMIT ?2;",
        ) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        stmt.query_map(params![company_id, limit], |r| {
            Ok(OptOutAuditEntry {
                id: r.get(0)?,
                company_id: r.get(1)?,
                phone: r.get(2)?,
                action: r.get(3)?,
                actor_name: r.get(4)?,
                actor_role: r.get(5)?,
                detail: r.get(6)?,
                created_at: r.get(7)?,
            })
        })
        .map(|rows| rows.filter_map(|r| r.ok()).collect())
        .unwrap_or_default()
    }

    /// Salva pedido de SAIR sem número identificável para revisão manual no banco.
    pub fn add_opt_out_review(
        &self,
        company_id: i32,
        title: &str,
        text: &str,
        device: &str,
    ) -> std::result::Result<i32, String> {
        let conn = self.conn();
        if let Ok(Some(existing_id)) = conn
            .query_row(
                "SELECT ReviewId FROM ESF_OptOutReview
                 WHERE CompanyId = ?1 AND Title = ?2 AND Text = ?3 AND Device = ?4 AND Status = 'pending'
                 LIMIT 1;",
                params![company_id, title.trim(), text.trim(), device.trim()],
                |r| r.get::<_, i32>(0),
            )
            .optional()
        {
            return Ok(existing_id);
        }
        conn.execute(
            "INSERT INTO ESF_OptOutReview (CompanyId, Title, Text, Device, Status, CreatedAt)
             VALUES (?1, ?2, ?3, ?4, 'pending', datetime('now'));",
            params![company_id, title.trim(), text.trim(), device.trim()],
        )
        .map_err(|e| e.to_string())?;
        Ok(conn.last_insert_rowid() as i32)
    }

    /// Lista itens de descadastro para revisão (por padrão todos ou filtrados por status).
    pub fn list_opt_out_reviews(&self, company_id: i32, status_filter: Option<&str>) -> Vec<OptOutReview> {
        let conn = self.conn();
        let sql = if status_filter.is_some() {
            "SELECT ReviewId, CompanyId, Title, Text, Device, Status, ResolvedPhone, ResolvedBy, ResolvedAt, CreatedAt
             FROM ESF_OptOutReview
             WHERE CompanyId = ?1 AND Status = ?2
             ORDER BY ReviewId DESC;"
        } else {
            "SELECT ReviewId, CompanyId, Title, Text, Device, Status, ResolvedPhone, ResolvedBy, ResolvedAt, CreatedAt
             FROM ESF_OptOutReview
             WHERE CompanyId = ?1
             ORDER BY ReviewId DESC;"
        };
        let mut stmt = match conn.prepare(sql) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<OptOutReview> {
            Ok(OptOutReview {
                id: r.get(0)?,
                company_id: r.get(1)?,
                title: r.get(2)?,
                text: r.get(3)?,
                device: r.get(4)?,
                status: r.get(5)?,
                resolved_phone: r.get(6)?,
                resolved_by: r.get(7)?,
                resolved_at: r.get(8)?,
                created_at: r.get(9)?,
            })
        };
        if let Some(st) = status_filter {
            stmt.query_map(params![company_id, st], map_row)
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
                .unwrap_or_default()
        } else {
            stmt.query_map(params![company_id], map_row)
                .map(|rows| rows.filter_map(|r| r.ok()).collect())
                .unwrap_or_default()
        }
    }

    /// Resolve um item de revisão descadastrando o número informado, cancelando envios pendentes e auditando.
    pub fn resolve_opt_out_review(
        &self,
        company_id: i32,
        review_id: i32,
        phone: &str,
        actor_name: &str,
        actor_role: &str,
    ) -> std::result::Result<usize, String> {
        let key = Self::validate_opt_out_phone(phone)?;
        let (title, text): (String, String) = self
            .conn()
            .query_row(
                "SELECT Title, Text FROM ESF_OptOutReview WHERE ReviewId = ?1 AND CompanyId = ?2;",
                params![review_id, company_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .map_err(|_| "Item de revisão não encontrado.".to_string())?;
        let snippet: String = text.chars().take(40).collect();
        let reason = if title.is_empty() {
            format!("Revisão manual (\"{}\") por {}", snippet, actor_name)
        } else {
            format!("Revisão de '{}' (\"{}\") por {}", title, snippet, actor_name)
        };
        self.add_opt_out(company_id, &key, &reason)?;
        let suppressed = self.suppress_pending_for_opt_out(company_id, &key);
        self.conn()
            .execute(
                "UPDATE ESF_OptOutReview
                 SET Status = 'resolved', ResolvedPhone = ?1, ResolvedBy = ?2, ResolvedAt = datetime('now')
                 WHERE ReviewId = ?3 AND CompanyId = ?4;",
                params![key, actor_name, review_id, company_id],
            )
            .map_err(|e| e.to_string())?;
        let _ = self.record_opt_out_audit(company_id, &key, "add", actor_name, actor_role, &reason);
        Ok(suppressed)
    }

    /// Descarta um item de revisão sem descadastrar número.
    pub fn discard_opt_out_review(
        &self,
        company_id: i32,
        review_id: i32,
        actor_name: &str,
    ) -> std::result::Result<(), String> {
        let changed = self
            .conn()
            .execute(
                "UPDATE ESF_OptOutReview
                 SET Status = 'discarded', ResolvedBy = ?1, ResolvedAt = datetime('now')
                 WHERE ReviewId = ?2 AND CompanyId = ?3;",
                params![actor_name, review_id, company_id],
            )
            .map_err(|e| e.to_string())?;
        if changed == 0 {
            return Err("Item de revisão não encontrado.".to_string());
        }
        Ok(())
    }

    pub fn try_was_already_sent(&self, phone: &str, campaign_id: i32) -> Result<bool> {
        let conn = self.pooled_conn()?;
        conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM ESF_SentHistory WHERE Phone = ?1 AND CampaignId = ?2 LIMIT 1);",
            params![phone, campaign_id],
            |row| row.get(0),
        )
    }

    pub fn mark_as_sent(&self, phone: &str, campaign_id: i32) -> Result<(), String> {
        self.exec_retry(
            "INSERT OR REPLACE INTO ESF_SentHistory (Phone, CampaignId, SentAt) VALUES (?1, ?2, datetime('now'));",
            params![phone, campaign_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    // ============================================================
    // DEVICE STATUS (bans por pacote)
    // ============================================================

    pub fn is_device_banned(&self, device_id: &str, package_name: &str, campaign_id: i32) -> bool {
        let count: i32 = self.conn().query_row(
            "SELECT COUNT(*) FROM ESF_DeviceStatus WHERE DeviceId=?1 AND PackageName=?2 AND CampaignId=?3 AND Status='banned' AND ExcluidoEm IS NULL;",
            params![device_id, package_name, campaign_id],
            |row| row.get(0),
        ).unwrap_or(0);
        count > 0
    }

    pub fn set_device_banned(&self, device_id: &str, package_name: &str, campaign_id: i32) -> Result<(), String> {
        self.conn().execute(
            "INSERT INTO ESF_DeviceStatus (DeviceId, PackageName, CampaignId, Status) VALUES (?1, ?2, ?3, 'banned')
             ON CONFLICT(DeviceId, PackageName, CampaignId) DO UPDATE SET Status='banned', ExcluidoEm=NULL;",
            params![device_id, package_name, campaign_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    // ============================================================
    // DEVICE PREFERENCES
    // ============================================================

    pub fn get_device_prefs(&self, device_id: &str, campaign_id: i32) -> Option<DevicePrefs> {
        self.conn().query_row(
            "SELECT DeviceId, CampaignId, PreferredPackage, UnlockPin
             FROM ESF_DevicePrefs WHERE DeviceId=?1 AND CampaignId=?2 AND ExcluidoEm IS NULL;",
            params![device_id, campaign_id],
            |row| {
                Ok(DevicePrefs {
                    device_id: row.get(0)?,
                    campaign_id: row.get(1)?,
                    preferred_package: row.get(2)?,
                    unlock_pin: row.get(3)?,
                })
            },
        ).ok()
    }

    pub fn set_device_prefs(&self, device_id: &str, campaign_id: i32, preferred_package: &str, unlock_pin: &str) -> Result<(), String> {
        self.conn().execute(
            "INSERT INTO ESF_DevicePrefs (DeviceId, CampaignId, PreferredPackage, UnlockPin) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(DeviceId, CampaignId) DO UPDATE SET PreferredPackage=excluded.PreferredPackage, UnlockPin=excluded.UnlockPin, ExcluidoEm=NULL;",
            params![device_id, campaign_id, preferred_package, unlock_pin],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    // ============================================================
    // DEVICE PACKAGES
    // ============================================================

    pub fn get_package_statuses(&self, device_id: i32) -> Vec<DevicePackage> {
        let conn = self.conn();
        let mut stmt = match conn.prepare_cached(
            "SELECT DeviceId, PackageName, Status, UpdatedAt FROM ESF_DevicePackage WHERE DeviceId = ?1"
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![device_id], |row| {
            Ok(DevicePackage {
                device_id: row.get(0)?,
                package_name: row.get(1)?,
                status: row.get(2)?,
                updated_at: row.get(3)?,
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    pub fn update_package_status(&self, device_id: i32, pkg_name: &str, status: &str) -> Result<(), String> {
        self.conn().execute(
            "INSERT INTO ESF_DevicePackage (DeviceId, PackageName, Status, UpdatedAt) VALUES (?1, ?2, ?3, datetime('now'))
             ON CONFLICT(DeviceId, PackageName) DO UPDATE SET Status = excluded.Status, UpdatedAt = excluded.UpdatedAt;",
            params![device_id, pkg_name, status],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    // ============================================================
    // AI CONFIG
    // ============================================================

    pub fn get_ai_config(&self, company_id: i32) -> Option<AiConfig> {
        self.conn().query_row(
            "SELECT CompanyId, Provider, Model, Temperature, SystemPrompt, ApiKey, Endpoint
             FROM ESF_AiConfig WHERE CompanyId=?1;",
            params![company_id],
            |row| {
                Ok(AiConfig {
                    company_id: row.get(0)?,
                    provider: row.get(1)?,
                    model: row.get(2)?,
                    temperature: row.get(3)?,
                    system_prompt: row.get(4)?,
                    api_key: row.get(5)?,
                    endpoint: row.get(6)?,
                })
            },
        ).ok()
    }

    pub fn save_ai_config(&self, config: &AiConfig) -> Result<(), String> {
        self.conn().execute(
            "INSERT INTO ESF_AiConfig (CompanyId, Provider, Model, Temperature, SystemPrompt, ApiKey, Endpoint)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(CompanyId) DO UPDATE SET
             Provider=excluded.Provider, Model=excluded.Model, Temperature=excluded.Temperature,
             SystemPrompt=excluded.SystemPrompt, ApiKey=excluded.ApiKey, Endpoint=excluded.Endpoint;",
            params![
                config.company_id, config.provider, config.model, config.temperature,
                config.system_prompt, config.api_key, config.endpoint,
            ],
        ).map_err(|e| e.to_string())?;

        // Também salva/atualiza o registro persistente por provedor
        if !config.provider.is_empty() {
            let _ = self.save_ai_provider_key(
                config.company_id,
                &config.provider,
                &config.api_key,
                &config.endpoint,
                &config.model,
            );
        }
        Ok(())
    }

    pub fn get_ai_provider_key(&self, company_id: i32, provider: &str) -> Option<(String, String, String)> {
        self.conn().query_row(
            "SELECT ApiKey, Endpoint, Model FROM ESF_AiProviderKey WHERE CompanyId = ?1 AND Provider = ?2;",
            params![company_id, provider.to_lowercase()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        ).ok().map(|(key, endpoint, model): (String, String, String)| {
            let endpoint = if provider.eq_ignore_ascii_case("vps_ia") { crate::hub_client::endpoint_vps_https(&endpoint) } else { endpoint };
            (key, endpoint, model)
        })
    }

    pub fn save_ai_provider_key(&self, company_id: i32, provider: &str, api_key: &str, endpoint: &str, model: &str) -> Result<(), String> {
        self.conn().execute(
            "INSERT INTO ESF_AiProviderKey (CompanyId, Provider, ApiKey, Endpoint, Model)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(CompanyId, Provider) DO UPDATE SET
             ApiKey=excluded.ApiKey, Endpoint=excluded.Endpoint, Model=excluded.Model, UpdatedAt=datetime('now');",
            params![company_id, provider.to_lowercase(), api_key, endpoint, model],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn delete_ai_provider_key(&self, company_id: i32, provider: &str) -> Result<(), String> {
        self.conn().execute("DELETE FROM ESF_AiProviderKey WHERE CompanyId = ?1 AND Provider = ?2", params![company_id, provider.to_lowercase()]).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Guarda as versões de uma rodada da IA (uma por parte) para a versão `fingerprint` do texto
    /// da campanha. Versão repetida não duplica.
    pub fn save_ai_variants(&self, campaign_id: i32, fingerprint: u64, parts: &[String]) -> Result<(), String> {
        let conn = self.conn();
        let fingerprint = format!("{:016x}", fingerprint);
        for (index, text) in parts.iter().enumerate() {
            conn.execute(
                "INSERT OR IGNORE INTO ESF_AiVariant (CampaignId, Fingerprint, PartIndex, Text) VALUES (?1, ?2, ?3, ?4)",
                params![campaign_id, fingerprint, index as i64, text],
            ).map_err(|e| e.to_string())?;
        }
        Ok(())
    }

    /// Versões guardadas por parte, na ordem em que a IA as gerou, no máximo `per_part` por parte.
    /// Vazio quando nada foi guardado para essa versão do texto da campanha.
    pub fn load_ai_variants(&self, campaign_id: i32, fingerprint: u64, per_part: usize) -> Result<Vec<Vec<String>>, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT PartIndex, Text FROM ESF_AiVariant WHERE CampaignId = ?1 AND Fingerprint = ?2 ORDER BY PartIndex, rowid",
        ).map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![campaign_id, format!("{:016x}", fingerprint)], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        }).map_err(|e| e.to_string())?;
        let mut parts: Vec<Vec<String>> = Vec::new();
        for row in rows {
            let (index, text) = row.map_err(|e| e.to_string())?;
            let index = index.max(0) as usize;
            if parts.len() <= index {
                parts.resize(index + 1, Vec::new());
            }
            if parts[index].len() < per_part {
                parts[index].push(text);
            }
        }
        Ok(parts)
    }

    /// Aplica atualizacoes do hub somente enquanto a configuracao local coincide
    /// com a ultima versao importada. Edicoes ou remocoes locais prevalecem.
    pub fn sync_vps_ia_from_hub(&self, company_id: i32, incoming: Option<(&str, &str, &str)>) -> Result<bool, String> {
        let conn = self.conn();
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        tx.execute("CREATE TABLE IF NOT EXISTS ESF_VpsIaSync (CompanyId INTEGER PRIMARY KEY, ConfigHash TEXT NOT NULL)", []).map_err(|e| e.to_string())?;
        let local: Option<(String, String, String)> = tx.query_row(
            "SELECT ApiKey, Endpoint, Model FROM ESF_AiProviderKey WHERE CompanyId=?1 AND Provider='vps_ia'", params![company_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional().map_err(|e| e.to_string())?;
        let previous: Option<String> = tx.query_row("SELECT ConfigHash FROM ESF_VpsIaSync WHERE CompanyId=?1", params![company_id], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
        let hash = |value: Option<(&str, &str, &str)>| -> String {
            match value {
                None => String::new(),
                Some((key, endpoint, model)) => {
                    let mut h = Sha256::new();
                    for part in [key, endpoint, model] { h.update((part.len() as u64).to_be_bytes()); h.update(part.as_bytes()); }
                    hex::encode(h.finalize())
                }
            }
        };
        let local_hash = hash(local.as_ref().map(|(k,e,m)| (k.as_str(),e.as_str(),m.as_str())));
        if match previous { Some(ref prior) => *prior != local_hash, None => local.is_some() } {
            return Ok(false);
        }
        match incoming {
            Some((key, endpoint, model)) => { tx.execute(
                "INSERT INTO ESF_AiProviderKey (CompanyId,Provider,ApiKey,Endpoint,Model) VALUES (?1,'vps_ia',?2,?3,?4) ON CONFLICT(CompanyId,Provider) DO UPDATE SET ApiKey=excluded.ApiKey,Endpoint=excluded.Endpoint,Model=excluded.Model,UpdatedAt=datetime('now')",
                params![company_id,key,endpoint,model]).map_err(|e| e.to_string())?; },
            None => { tx.execute("DELETE FROM ESF_AiProviderKey WHERE CompanyId=?1 AND Provider='vps_ia'",params![company_id]).map_err(|e| e.to_string())?; }
        }
        tx.execute("INSERT INTO ESF_VpsIaSync (CompanyId,ConfigHash) VALUES (?1,?2) ON CONFLICT(CompanyId) DO UPDATE SET ConfigHash=excluded.ConfigHash", params![company_id,hash(incoming)]).map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())?;
        Ok(true)
    }

    pub fn get_all_ai_provider_keys(&self, company_id: i32) -> std::collections::HashMap<String, serde_json::Value> {
        let mut map = std::collections::HashMap::new();
        let conn = self.conn();
        let mut stmt = match conn.prepare_cached("SELECT Provider, ApiKey, Endpoint, Model FROM ESF_AiProviderKey WHERE CompanyId = ?1") {
            Ok(s) => s,
            Err(_) => return map,
        };
        let rows = stmt.query_map(params![company_id], |row| {
            let prov: String = row.get(0)?;
            let key: String = row.get(1)?;
            let ep: String = row.get(2)?;
            let mdl: String = row.get(3)?;
            Ok((prov, serde_json::json!({
                "apiKey": key,
                "endpoint": ep,
                "model": mdl
            })))
        });
        if let Ok(iter) = rows {
            for item in iter.flatten() {
                map.insert(item.0, item.1);
            }
        }
        map
    }

    // ============================================================
    // PERMISSIONS
    // ============================================================

    /// Retorna o CompanyId de um usuário (para checagem de isolamento de permissões).
    pub fn user_company_id(&self, user_id: i32) -> Option<i32> {
        self.conn()
            .query_row(
                "SELECT CompanyId FROM ESF_User WHERE UserId = ?1",
                params![user_id],
                |r| r.get(0),
            )
            .ok()
    }

    pub fn get_user_permissions(&self, user_id: i32) -> Vec<Permission> {
        let conn = self.conn();
        let mut stmt = match conn.prepare_cached(
            "SELECT UserId, PermissionKey, Enabled FROM ESF_Permission WHERE UserId = ?1"
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![user_id], |row| {
            Ok(Permission {
                user_id: row.get(0)?,
                permission_key: row.get(1)?,
                enabled: row.get::<_, i32>(2)? == 1,
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    pub fn update_user_permission(&self, user_id: i32, key: &str, enabled: bool) -> Result<(), String> {
        self.conn().execute(
            "INSERT INTO ESF_Permission (UserId, PermissionKey, Enabled) VALUES (?1, ?2, ?3)
             ON CONFLICT(UserId, PermissionKey) DO UPDATE SET Enabled=excluded.Enabled;",
            params![user_id, key, if enabled { 1 } else { 0 }],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn get_sector_permissions(&self, user_id: i32) -> Vec<SectorPermission> {
        let conn = self.conn();
        let mut stmt = match conn.prepare_cached(
            "SELECT UserId, Sector, CanView, CanConfigure FROM ESF_SectorPermission WHERE UserId = ?1"
        ) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![user_id], |row| {
            Ok(SectorPermission {
                user_id: row.get(0)?,
                sector: row.get(1)?,
                can_view: row.get::<_, i32>(2)? == 1,
                can_configure: row.get::<_, i32>(3)? == 1,
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    pub fn update_sector_permission(&self, user_id: i32, sector: &str, can_view: bool, can_configure: bool) -> Result<(), String> {
        self.conn().execute(
            "INSERT INTO ESF_SectorPermission (UserId, Sector, CanView, CanConfigure) VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(UserId, Sector) DO UPDATE SET CanView=excluded.CanView, CanConfigure=excluded.CanConfigure;",
            params![user_id, sector, if can_view { 1 } else { 0 }, if can_configure { 1 } else { 0 }],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    // ============================================================
    // DASHBOARD KPIs
    // ============================================================

    pub fn get_dashboard_kpis(&self, company_id: i32) -> Result<serde_json::Value, String> {
        let conn = self.conn();
        let count = |sql: &str| -> Result<i64, String> { conn.query_row(sql, params![company_id], |r| r.get(0)).map_err(|e|e.to_string()) };
        let blocked = count("SELECT count(*) FROM ESF_Chip c JOIN ESF_Device d ON c.DeviceId=d.rowid WHERE d.CompanyId=?1 AND c.ExcluidoEm IS NULL AND c.Status IN ('banido','restrito_24h','restrito_7d','restrito_custom')")?;
        let configs = count("SELECT count(*) FROM ESF_AuditLog WHERE CompanyId=?1 AND ExcluidoEm IS NULL AND date(Timestamp,'localtime')=date('now','localtime')")?;
        let sent = count("SELECT count(*) FROM ESF_Contact c JOIN ESF_Campaign cam ON c.CampaignId=cam.CampaignId WHERE cam.CompanyId=?1 AND c.Status='sent' AND c.ExcluidoEm IS NULL AND date(c.SentAt,'localtime')=date('now','localtime')")?;
        let pending = count("SELECT count(*) FROM ESF_Contact c JOIN ESF_Campaign cam ON c.CampaignId=cam.CampaignId WHERE cam.CompanyId=?1 AND c.Status='pending' AND c.ExcluidoEm IS NULL")?;
        let failed = count("SELECT count(*) FROM ESF_Contact c JOIN ESF_Campaign cam ON c.CampaignId=cam.CampaignId WHERE cam.CompanyId=?1 AND c.Status='failed' AND c.ExcluidoEm IS NULL AND date(c.SentAt,'localtime')=date('now','localtime')")?;
        let optouts = count("SELECT count(*) FROM ESF_OptOut WHERE CompanyId=?1 AND date(CreatedAt,'localtime')=date('now','localtime')")?;
        let cooling = count("SELECT count(*) FROM ESF_Chip c JOIN ESF_Device d ON c.DeviceId=d.rowid JOIN ESF_ChipCooldown cd ON cd.ChipId=c.ChipId WHERE d.CompanyId=?1 AND c.ExcluidoEm IS NULL AND cd.NextAt>datetime('now')")?;
        Ok(serde_json::json!({"blockedChips":blocked,"configChangesToday":configs,"sentToday":sent,"pendingContacts":pending,"failedToday":failed,"optOutsToday":optouts,"chipsCoolingDown":cooling,"blocked_chips":blocked,"config_changes_today":configs,"sent_today":sent,"pending_contacts":pending}))
    }

    // ============================================================
    // CAMPAIGN DISPATCH
    // ============================================================

    pub fn send_campaign_next_batch(&self, campaign_id: i32) -> Result<serde_json::Value, String> {
        let conn = self.conn();
        let c: &Connection = &conn;

        // Get next 5 pending contacts
        let mut stmt = c.prepare_cached(
            "SELECT ContactId, ContactName, Phone FROM ESF_Contact
             WHERE CampaignId=?1 AND Status='pending' AND ExcluidoEm IS NULL
             ORDER BY ContactId LIMIT 5;"
        ).map_err(|e| e.to_string())?;

        let contacts: Vec<(i32, String, String)> = stmt.query_map(params![campaign_id], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })
        .map_err(|e| e.to_string())?
        .filter_map(|r| r.ok())
        .collect();

        let total_sent = contacts.len() as i32;

        // Executa o lote inteiro em UMA transação atômica (Rollback em qualquer falha)
        Self::with_busy_retry(|| c.execute_batch("BEGIN IMMEDIATE;"))
            .map_err(|e| format!("Falha ao iniciar transação de envio: {}", e))?;

        let batch_result: Result<(i32, bool)> = (|| {
            for (contact_id, _name, _phone) in &contacts {
                // Check dedup via SentHistory
                let already: bool = c.query_row(
                    "SELECT COUNT(*) > 0 FROM ESF_SentHistory
                     WHERE CampaignId=?1 AND Phone=(SELECT Phone FROM ESF_Contact WHERE ContactId=?2);",
                    params![campaign_id, contact_id],
                    |row| row.get(0),
                ).unwrap_or(false);

                if !already {
                    // Mark as sent
                    c.execute(
                        "UPDATE ESF_Contact SET Status='sent', SentAt=datetime('now')
                         WHERE ContactId=?1;",
                        params![contact_id],
                    )?;

                    // Record in sent history
                    c.execute(
                        "INSERT INTO ESF_SentHistory (CampaignId, Phone, SentAt)
                         SELECT ?1, Phone, datetime('now') FROM ESF_Contact WHERE ContactId=?2;",
                        params![campaign_id, contact_id],
                    )?;
                } else {
                    // Already sent - mark as skipped
                    c.execute(
                        "UPDATE ESF_Contact SET Status='sent' WHERE ContactId=?1;",
                        params![contact_id],
                    )?;
                }
            }

            // Update campaign counters
            c.execute(
                "UPDATE ESF_Campaign SET
                 SentContacts = (SELECT COUNT(*) FROM ESF_Contact WHERE CampaignId=?1 AND Status='sent' AND ExcluidoEm IS NULL)
                 WHERE CampaignId=?1;",
                params![campaign_id],
            )?;

            // Check if campaign is complete
            let remaining: i32 = c.query_row(
                "SELECT COUNT(*) FROM ESF_Contact
                 WHERE CampaignId=?1 AND Status='pending' AND ExcluidoEm IS NULL;",
                params![campaign_id],
                |row| row.get(0),
            ).unwrap_or(0);

            if remaining == 0 {
                c.execute(
                    "UPDATE ESF_Campaign SET Status='completed' WHERE CampaignId=?1;",
                    params![campaign_id],
                )?;
            }

            Ok((remaining, remaining == 0))
        })();

        let (remaining, campaign_complete) = match batch_result {
            Ok(v) => {
                Self::with_busy_retry(|| c.execute_batch("COMMIT;"))
                    .map_err(|e| format!("Falha no commit do lote de envio: {}", e))?;
                v
            }
            Err(e) => {
                let _ = c.execute_batch("ROLLBACK;");
                return Err(format!("Falha no lote de envio (transação revertida): {}", e));
            }
        };

        Ok(serde_json::json!({
            "sent_in_batch": total_sent,
            "remaining": remaining,
            "campaign_complete": campaign_complete,
        }))
    }

    // ============================================================
    // GESTÃO DE USUÁRIOS E ROLES (Colaborador, Supervisor, Gestor)
    // ============================================================

    pub fn get_users_by_company(&self, company_id: i32) -> Vec<User> {
        self.get_users_by_company_with(company_id, false)
    }

    /// Usuários da empresa; com `include_inactive`, também os desativados (para reativar).
    pub fn get_users_by_company_with(&self, company_id: i32, include_inactive: bool) -> Vec<User> {
        let conn = self.conn();
        let sql = match (company_id > 0, include_inactive) {
            (true, false) => "SELECT UserId, Username, DisplayName, Role, CompanyId, IsActive FROM ESF_User WHERE CompanyId = ?1 AND IsActive = 1 ORDER BY DisplayName ASC",
            (true, true) => "SELECT UserId, Username, DisplayName, Role, CompanyId, IsActive FROM ESF_User WHERE CompanyId = ?1 ORDER BY IsActive DESC, DisplayName ASC",
            (false, false) => "SELECT UserId, Username, DisplayName, Role, CompanyId, IsActive FROM ESF_User WHERE IsActive = 1 ORDER BY DisplayName ASC",
            (false, true) => "SELECT UserId, Username, DisplayName, Role, CompanyId, IsActive FROM ESF_User ORDER BY IsActive DESC, DisplayName ASC",
        };

        let mut stmt = match conn.prepare_cached(sql) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let mapper = |row: &rusqlite::Row| {
            Ok(User {
                id: row.get(0)?,
                username: row.get(1)?,
                display_name: row.get(2)?,
                role: row.get(3)?,
                company_id: row.get(4)?,
                is_active: row.get(5)?,
            })
        };

        let rows = if company_id > 0 {
            stmt.query_map(params![company_id], mapper)
        } else {
            stmt.query_map([], mapper)
        };

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    /// Permissões padrão de cada função, iguais a `src/hooks/usePermissions.ts` (ROLE_DEFAULTS):
    /// gestor tudo; supervisor só o Dashboard; colaborador nada. Todos começam ativos.
    fn role_default_permissions(role: &str) -> [(&'static str, bool); 5] {
        let (all, dashboard) = match role { "master" | "gestor" => (true, true), "supervisor" => (false, true), _ => (false, false) };
        [("allow_all_tabs", all), ("allow_edit_devices", all), ("allow_manage_users", all), ("allow_dashboard", dashboard), ("is_active", true)]
    }

    pub fn create_user_with_role(
        &self,
        user_name: &str,
        pass: &str,
        display_name: &str,
        role: &str,
        company_id: i32,
    ) -> Result<User, String> {
        let valid_role = match role.to_lowercase().as_str() {
            "master" => "master",
            "gestor" => "gestor",
            "supervisor" => "supervisor",
            _ => "colaborador",
        };

        let hash = hash_password(pass);
        // Usuário e permissões padrão da função numa transação, com o id lido na mesma conexão.
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE;").map_err(|e| format!("Erro ao criar usuário: {}", e))?;
        let created = (|| -> std::result::Result<i32, String> {
            conn.execute(
                "INSERT INTO ESF_User (Username, PasswordHash, DisplayName, Role, CompanyId, IsActive)
                 VALUES (?1, ?2, ?3, ?4, ?5, 1);",
                params![user_name, hash, display_name, valid_role, company_id],
            ).map_err(|e| format!("Erro ao criar usuário: {}", e))?;
            let user_id = conn.last_insert_rowid() as i32;
            for (key, enabled) in Self::role_default_permissions(valid_role) {
                conn.execute(
                    "INSERT INTO ESF_Permission (UserId, PermissionKey, Enabled) VALUES (?1, ?2, ?3)
                     ON CONFLICT(UserId, PermissionKey) DO UPDATE SET Enabled=excluded.Enabled;",
                    params![user_id, key, if enabled { 1 } else { 0 }],
                ).map_err(|e| format!("Erro ao gravar as permissões do usuário: {}", e))?;
            }
            Ok(user_id)
        })();
        let user_id = match created {
            Ok(id) => { conn.execute_batch("COMMIT;").map_err(|e| { let _ = conn.execute_batch("ROLLBACK;"); format!("Erro ao criar usuário: {}", e) })?; id }
            Err(e) => { let _ = conn.execute_batch("ROLLBACK;"); return Err(e); }
        };
        drop(conn);

        Ok(User {
            id: user_id,
            username: user_name.to_string(),
            display_name: display_name.to_string(),
            role: valid_role.to_string(),
            company_id: Some(company_id),
            is_active: true,
        })
    }

    /// Função e empresa de um usuário (para as travas da gestão de usuários).
    pub fn user_role_company(&self, user_id: i32) -> Option<(String, Option<i32>)> {
        self.conn()
            .query_row("SELECT Role, CompanyId FROM ESF_User WHERE UserId = ?1", params![user_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .ok()
    }

    /// Ativa ou desativa o acesso (o login só aceita usuário ativo).
    pub fn set_user_active(&self, user_id: i32, active: bool) -> Result<(), String> {
        let n = self.conn()
            .execute("UPDATE ESF_User SET IsActive = ?1 WHERE UserId = ?2", params![if active { 1 } else { 0 }, user_id])
            .map_err(|e| e.to_string())?;
        if n == 0 { return Err("Usuário não encontrado.".into()); }
        Ok(())
    }

    /// Troca a senha (guardada só como hash).
    pub fn reset_user_password(&self, user_id: i32, new_password: &str) -> Result<(), String> {
        let n = self.conn()
            .execute("UPDATE ESF_User SET PasswordHash = ?1 WHERE UserId = ?2", params![hash_password(new_password), user_id])
            .map_err(|e| e.to_string())?;
        if n == 0 { return Err("Usuário não encontrado.".into()); }
        Ok(())
    }

    /// Troca a função e regrava as permissões padrão da nova função (as da função antiga deixariam
    /// um colaborador promovido sem acesso), tudo numa transação.
    pub fn update_user_role(&self, user_id: i32, role: &str) -> Result<(), String> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE;").map_err(|e| e.to_string())?;
        let result = (|| -> std::result::Result<(), String> {
            let n = conn.execute("UPDATE ESF_User SET Role = ?1 WHERE UserId = ?2", params![role, user_id]).map_err(|e| e.to_string())?;
            if n == 0 { return Err("Usuário não encontrado.".into()); }
            for (key, enabled) in Self::role_default_permissions(role) {
                conn.execute(
                    "INSERT INTO ESF_Permission (UserId, PermissionKey, Enabled) VALUES (?1, ?2, ?3)
                     ON CONFLICT(UserId, PermissionKey) DO UPDATE SET Enabled=excluded.Enabled;",
                    params![user_id, key, if enabled { 1 } else { 0 }],
                ).map_err(|e| e.to_string())?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => conn.execute_batch("COMMIT;").map_err(|e| { let _ = conn.execute_batch("ROLLBACK;"); e.to_string() }),
            Err(e) => { let _ = conn.execute_batch("ROLLBACK;"); Err(e) }
        }
    }

    // ============================================================
    // VÍNCULO E PERMISSÃO DE CELULARES (Colaborador, Supervisor, Gestor)
    // ============================================================

    pub fn assign_device_to_user(&self, device_serial: &str, user_id: i32) -> Result<(), String> {
        self.conn().execute(
            "INSERT INTO ESF_DeviceAssignment (AdbDeviceId, UserId)
             VALUES (?1, ?2)
             ON CONFLICT(AdbDeviceId, UserId) DO NOTHING;",
            params![device_serial, user_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn unassign_device_from_user(&self, device_serial: &str, user_id: i32) -> Result<(), String> {
        self.conn().execute(
            "DELETE FROM ESF_DeviceAssignment WHERE (AdbDeviceId = ?1 OR AdbDeviceId IN (
                SELECT AdbDeviceId FROM ESF_Device WHERE EsferaDeviceId = ?1 OR CurrentAdbAddress = ?1
             )) AND UserId = ?2;",
            params![device_serial, user_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn get_assigned_devices_for_user(&self, user_id: i32, company_id: i32) -> Vec<Device> {
        let conn = self.conn();
        let sql = "SELECT d.rowid, d.AdbDeviceId, d.DeviceName, d.Brand, d.Model, d.DeviceIp, d.DevicePort, d.Status, d.BatteryLevel, d.CompanyId, d.DeviceNumber, d.Sector,
                          d.EsferaDeviceId, d.CurrentAdbAddress, d.LastSeenUTC
                   FROM ESF_Device d
                   INNER JOIN ESF_DeviceAssignment da ON (
                       d.AdbDeviceId = da.AdbDeviceId
                       OR (d.EsferaDeviceId IS NOT NULL AND d.EsferaDeviceId = da.AdbDeviceId)
                       OR (d.CurrentAdbAddress IS NOT NULL AND d.CurrentAdbAddress = da.AdbDeviceId)
                   )
                   WHERE da.UserId = ?1 AND (d.CompanyId = ?2 OR ?2 <= 0)
                   GROUP BY COALESCE(d.EsferaDeviceId, d.AdbDeviceId);";

        let mut stmt = match conn.prepare_cached(sql) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![user_id, company_id], |row| {
            Ok(Device {
                id: row.get(0)?,
                serial: row.get(1)?,
                name: row.get(2)?,
                brand: row.get(3)?,
                model: row.get(4)?,
                ip: row.get(5)?,
                port: row.get(6)?,
                status: row.get(7)?,
                battery: row.get(8)?,
                company_id: row.get(9)?,
                device_number: row.get(10)?,
                sector: row.get(11)?,
                esfera_device_id: row.get(12)?,
                current_adb_address: row.get(13)?,
                last_seen_utc: row.get(14)?,
                via_tunnel: false,
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    pub fn get_all_device_assignments(&self, company_id: i32) -> Vec<DeviceAssignmentInfo> {
        let conn = self.conn();
        let sql = "SELECT da.AssignmentId, da.AdbDeviceId, da.UserId, u.Username, u.DisplayName,
                          d.DeviceName, d.DeviceNumber, d.Model, da.CreatedAt
                   FROM ESF_DeviceAssignment da
                   INNER JOIN ESF_User u ON da.UserId = u.UserId
                   LEFT JOIN ESF_Device d ON (da.AdbDeviceId = d.AdbDeviceId OR da.AdbDeviceId = d.EsferaDeviceId OR da.AdbDeviceId = d.CurrentAdbAddress)
                   WHERE (u.CompanyId = ?1 OR ?1 <= 0)
                   GROUP BY da.AssignmentId
                   ORDER BY da.AssignmentId DESC;";

        let mut stmt = match conn.prepare_cached(sql) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![company_id], |row| {
            Ok(DeviceAssignmentInfo {
                assignment_id: row.get(0)?,
                adb_device_id: row.get(1)?,
                user_id: row.get(2)?,
                user_name: row.get(3)?,
                user_display_name: row.get(4)?,
                device_name: row.get(5)?,
                device_number: row.get(6)?,
                model: row.get(7)?,
                created_at: row.get(8)?,
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    pub fn request_device_permission(
        &self,
        user_id: i32,
        device_serial: &str,
        reason: &str,
    ) -> Result<i32, String> {
        // Cancela qualquer pedido pendente anterior deste mesmo usuário/dispositivo
        let _ = self.conn().execute(
            "UPDATE ESF_DevicePermissionRequest SET Status = 'ended', EndedAt = datetime('now')
             WHERE UserId = ?1 AND AdbDeviceId = ?2 AND Status IN ('pending', 'approved', 'active');",
            params![user_id, device_serial],
        );

        let conn = self.conn();
        conn.execute(
            "INSERT INTO ESF_DevicePermissionRequest (AdbDeviceId, UserId, Status, RequestedReason, RequestedAt)
             VALUES (?1, ?2, 'pending', ?3, datetime('now'));",
            params![device_serial, user_id, reason],
        ).map_err(|e| format!("Erro ao registrar pedido de permissão: {}", e))?;

        Ok(conn.last_insert_rowid() as i32)
    }

    pub fn get_permission_requests(&self, company_id: i32) -> Vec<DevicePermissionRequest> {
        let conn = self.conn();
        let sql = "SELECT pr.RequestId, pr.AdbDeviceId, pr.UserId, u.Username, u.DisplayName, pr.Status, pr.RequestedReason, pr.RequestedAt, pr.ApprovedBy, ab.DisplayName, pr.ApprovedAt, pr.EndedAt
                   FROM ESF_DevicePermissionRequest pr
                   JOIN ESF_User u ON pr.UserId = u.UserId
                   LEFT JOIN ESF_User ab ON pr.ApprovedBy = ab.UserId
                   WHERE (u.CompanyId = ?1 OR ?1 <= 0 OR u.CompanyId IS NULL)
                   ORDER BY pr.RequestId DESC LIMIT 100;";

        let mut stmt = match conn.prepare_cached(sql) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![company_id], |row| {
            Ok(DevicePermissionRequest {
                request_id: row.get(0)?,
                adb_device_id: row.get(1)?,
                user_id: row.get(2)?,
                user_name: row.get(3)?,
                user_display_name: row.get(4)?,
                status: row.get(5)?,
                requested_reason: row.get(6)?,
                requested_at: row.get(7)?,
                approved_by: row.get(8)?,
                approved_by_name: row.get(9)?,
                approved_at: row.get(10)?,
                ended_at: row.get(11)?,
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    pub fn approve_permission_request(&self, request_id: i32, approved_by: i32) -> Result<(), String> {
        // Encerra qualquer outra sessão ativa para este mesmo celular
        let target_device: String = self.conn().query_row(
            "SELECT AdbDeviceId FROM ESF_DevicePermissionRequest WHERE RequestId = ?1;",
            params![request_id],
            |row| row.get(0),
        ).map_err(|_| "Solicitação não encontrada.".to_string())?;

        let _ = self.conn().execute(
            "UPDATE ESF_DevicePermissionRequest SET Status = 'ended', EndedAt = datetime('now')
             WHERE AdbDeviceId = ?1 AND Status IN ('approved', 'active') AND RequestId != ?2;",
            params![target_device, request_id],
        );

        self.conn().execute(
            "UPDATE ESF_DevicePermissionRequest SET Status = 'approved', ApprovedBy = ?1, ApprovedAt = datetime('now')
             WHERE RequestId = ?2;",
            params![approved_by, request_id],
        ).map_err(|e| e.to_string())?;

        Ok(())
    }

    pub fn reject_permission_request(&self, request_id: i32) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_DevicePermissionRequest SET Status = 'rejected', EndedAt = datetime('now')
             WHERE RequestId = ?1;",
            params![request_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn end_permission_session(&self, request_id: i32) -> Result<(), String> {
        self.conn().execute(
            "UPDATE ESF_DevicePermissionRequest SET Status = 'ended', EndedAt = datetime('now')
             WHERE RequestId = ?1;",
            params![request_id],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    pub fn get_devices_with_active_user_map(&self, company_id: i32) -> Vec<DeviceWithActiveUser> {
        let conn = self.conn();
        let sql = "SELECT d.rowid, d.AdbDeviceId, d.DeviceName, d.Brand, d.Model, d.DeviceIp, d.DevicePort, 
                          d.Status, d.BatteryLevel, d.CompanyId, d.DeviceNumber, d.Sector, d.EsferaDeviceId, 
                          d.CurrentAdbAddress, d.LastSeenUTC,
                          u.UserId, u.Username, u.DisplayName, pr.RequestId,
                          da.UserId, au.DisplayName
                   FROM ESF_Device d
                   LEFT JOIN ESF_DevicePermissionRequest pr ON (d.AdbDeviceId = pr.AdbDeviceId OR d.EsferaDeviceId = pr.AdbDeviceId) AND pr.Status IN ('approved', 'active')
                   LEFT JOIN ESF_User u ON pr.UserId = u.UserId
                   LEFT JOIN ESF_DeviceAssignment da ON (d.AdbDeviceId = da.AdbDeviceId OR d.EsferaDeviceId = da.AdbDeviceId)
                   LEFT JOIN ESF_User au ON da.UserId = au.UserId
                   WHERE (d.CompanyId = ?1 OR ?1 <= 0)
                   GROUP BY COALESCE(d.EsferaDeviceId, d.AdbDeviceId)
                   ORDER BY CASE WHEN d.Status = 'online' THEN 0 ELSE 1 END, d.DeviceNumber ASC;";

        let mut stmt = match conn.prepare_cached(sql) {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = stmt.query_map(params![company_id], |row| {
            Ok(DeviceWithActiveUser {
                id: row.get(0)?,
                serial: row.get(1)?,
                name: row.get(2)?,
                brand: row.get(3)?,
                model: row.get(4)?,
                ip: row.get(5)?,
                port: row.get(6)?,
                status: row.get(7)?,
                battery: row.get(8)?,
                company_id: row.get(9)?,
                device_number: row.get(10)?,
                sector: row.get(11)?,
                esfera_device_id: row.get(12)?,
                current_adb_address: row.get(13)?,
                last_seen_utc: row.get(14)?,
                via_tunnel: false,
                active_user_id: row.get(15)?,
                active_user_name: row.get(16)?,
                active_user_display_name: row.get(17)?,
                permission_request_id: row.get(18)?,
                assigned_user_id: row.get(19)?,
                assigned_user_name: row.get(20)?,
            })
        });

        match rows {
            Ok(iter) => iter.filter_map(|r| r.ok()).collect(),
            Err(_) => vec![],
        }
    }

    /// Valida um token de empresa contra ESF_CompanyToken.
    /// Retorna (CompanyId, Role) ou None se inválido/vazio.
    /// Sem credencial global em código — espelha o hub-standalone.
    pub fn validate_token(&self, token: &str) -> Option<(i32, String)> {
        if token.is_empty() {
            return None;
        }
        let hash = hash_password(token);
        self.conn()
            .query_row(
                "SELECT CompanyId, Role FROM ESF_CompanyToken WHERE TokenHash = ?1",
                params![hash],
                |r| Ok((r.get::<_, i32>(0)?, r.get::<_, String>(1)?)),
            )
            .ok()
    }

    /// Gera/atualiza o token de uma empresa (CompanyId = 0 é o master).
    pub fn upsert_company_token(&self, company_id: i32, token: &str, role: &str) -> Result<(), rusqlite::Error> {
        let hash = hash_password(token);
        self.conn()
            .execute(
                "INSERT INTO ESF_CompanyToken (CompanyId, TokenHash, Role) VALUES (?1, ?2, ?3)
                 ON CONFLICT(CompanyId) DO UPDATE SET TokenHash=excluded.TokenHash, Role=excluded.Role",
                params![company_id, hash, role],
            )
            .map(|_| ())
    }

    /// Gera (ou devolve) um token de empresa forte e o persiste, retornando o
    /// plaintext. O hub valida por hash, então devolver o plaintext aqui é o
    /// que o cliente precisa para autenticar.
    pub fn issue_hub_token(&self, company_id: i32, role: &str) -> Result<String, String> {
        let raw: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
        let token = hex::encode(raw);
        self.upsert_company_token(company_id, &token, role)
            .map_err(|e| format!("Falha ao emitir token de hub: {}", e))?;
        Ok(token)
    }

    /// Existência da empresa, ativa ou não (sem depender de colunas calculadas).
    /// Usada pela API de descadastro e pela configuração do VEXOR: o SAIR é sempre aceito,
    /// mesmo com a empresa inativa, porque o descadastro é falha fechada.
    pub fn company_exists(&self, company_id: i32) -> bool {
        self.conn()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM ESF_Company WHERE CompanyId = ?1);",
                params![company_id],
                |r| r.get::<_, bool>(0),
            )
            .unwrap_or(false)
    }

    /// Busca empresa por ID (para obter o nome no Register do hub). Contagens e status calculados
    /// como em `get_companies`: a tabela não tem essas colunas e pedi-las fazia a busca falhar.
    pub fn get_company_by_id(&self, company_id: i32) -> Option<Company> {
        self.conn()
            .query_row(
                "SELECT c.CompanyId, c.CompanyName, c.DeviceLimit, c.UserLimit, c.IsActive, c.CreatedAt,
                        (SELECT COUNT(*) FROM ESF_Device d WHERE d.CompanyId = c.CompanyId),
                        (SELECT COUNT(*) FROM ESF_User u WHERE u.CompanyId = c.CompanyId)
                 FROM ESF_Company c WHERE c.CompanyId = ?1",
                params![company_id],
                |r| {
                    let is_active = r.get::<_, i32>(4)? == 1;
                    Ok(Company {
                        id: r.get(0)?,
                        name: r.get(1)?,
                        device_limit: r.get(2)?,
                        user_limit: r.get(3)?,
                        is_active,
                        status: if is_active { "active".to_string() } else { "inactive".to_string() },
                        created_at: r.get(5)?,
                        device_count: r.get(6)?,
                        user_count: r.get(7)?,
                    })
                },
            )
            .ok()
    }
}

// ============================================================
// CÓPIA DE SEGURANÇA DOS CONTATOS DOS APARELHOS
// Só acrescenta e atualiza: nenhuma rotina apaga linhas destas tabelas.
// ============================================================

/// Um contato guardado na cópia de segurança de um aparelho.
#[derive(Debug, Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct ContactBackupRow {
    pub id: i64,
    pub device_key: String,
    pub display_name: String,
    /// Telefones como estavam no aparelho.
    pub phones: Vec<String>,
    /// Os mesmos telefones, só dígitos.
    pub phone_digits: Vec<String>,
    pub account_name: String,
    pub account_type: String,
    pub account_label: String,
    pub first_seen_at: String,
    pub last_seen_at: String,
    /// "Sumiu do aparelho em": preenchido quando uma cópia nova não traz mais o contato.
    pub vanished_at: Option<String>,
    pub restored_at: Option<String>,
    /// Só nos que sumiram: nome de um contato ainda no aparelho com o mesmo número.
    pub same_phone_on_device: Option<String>,
}

/// Resultado de uma cópia dos contatos de um aparelho.
#[derive(Debug, Serialize, Clone, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ContactSnapshotSummary {
    pub device_key: String,
    pub taken_at: String,
    pub total: usize,
    pub added: usize,
    pub vanished: usize,
    pub returned: usize,
}

impl Database {
    /// Grava uma cópia: atualiza os que vieram, acrescenta os novos e marca como "sumiu" os que
    /// estavam no aparelho e não vieram desta vez. Nunca apaga linha.
    #[allow(clippy::too_many_arguments)]
    pub fn apply_contact_snapshot(
        &self,
        device_key: &str,
        legacy_key: &str,
        company_id: i32,
        serial: &str,
        reason: &str,
        contacts: &[crate::contact_backup::DeviceContact],
        now: &str,
    ) -> Result<ContactSnapshotSummary, String> {
        let err = |e: rusqlite::Error| e.to_string();
        if device_key.trim().is_empty() { return Err("Aparelho sem identificação para a cópia dos contatos".into()); }
        let conn = self.conn();
        let tx = conn.unchecked_transaction().map_err(err)?;
        if !legacy_key.is_empty() && legacy_key != device_key {
            // Cópia feita antes de o aparelho ter identidade passa para a identidade dele.
            tx.execute("UPDATE OR IGNORE ESF_DeviceContactBackup SET DeviceKey=?1 WHERE DeviceKey=?2", params![device_key, legacy_key]).map_err(err)?;
        }
        let mut existing: std::collections::HashMap<String, (i64, bool)> = std::collections::HashMap::new();
        {
            let mut stmt = tx.prepare("SELECT BackupId, ContactKey, VanishedAt IS NOT NULL FROM ESF_DeviceContactBackup WHERE DeviceKey=?1").map_err(err)?;
            let rows = stmt.query_map(params![device_key], |r| Ok((r.get::<_, String>(1)?, (r.get::<_, i64>(0)?, r.get::<_, bool>(2)?)))).map_err(err)?;
            for row in rows {
                let (key, value) = row.map_err(err)?;
                existing.insert(key, value);
            }
        }
        let mut summary = ContactSnapshotSummary { device_key: device_key.into(), taken_at: now.into(), ..Default::default() };
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for c in contacts {
            let key = c.key();
            if !seen.insert(key.clone()) { continue; }
            let phones = serde_json::to_string(&c.phones).unwrap_or_else(|_| "[]".into());
            let digits = c.phone_digits.join(",");
            match existing.get(&key) {
                Some(&(id, vanished)) => {
                    tx.execute(
                        "UPDATE ESF_DeviceContactBackup SET CompanyId=?2, LastSerial=?3, DisplayName=?4, PhonesJson=?5, PhoneDigits=?6,
                            AccountName=?7, AccountType=?8, RawContactId=?9, LastSeenAt=?10, VanishedAt=NULL WHERE BackupId=?1",
                        params![id, company_id, serial, c.display_name, phones, digits, c.account_name, c.account_type, c.raw_contact_id, now],
                    ).map_err(err)?;
                    if vanished { summary.returned += 1; }
                }
                None => {
                    tx.execute(
                        "INSERT INTO ESF_DeviceContactBackup (DeviceKey, ContactKey, CompanyId, LastSerial, DisplayName, PhonesJson, PhoneDigits,
                            AccountName, AccountType, RawContactId, FirstSeenAt, LastSeenAt) VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?11)",
                        params![device_key, key, company_id, serial, c.display_name, phones, digits, c.account_name, c.account_type, c.raw_contact_id, now],
                    ).map_err(err)?;
                    summary.added += 1;
                }
            }
        }
        summary.total = seen.len();
        // Estava no aparelho e não veio nesta cópia: sumiu agora (a linha fica guardada).
        for (key, &(id, vanished)) in &existing {
            if !vanished && !seen.contains(key) {
                tx.execute("UPDATE ESF_DeviceContactBackup SET VanishedAt=?2 WHERE BackupId=?1", params![id, now]).map_err(err)?;
                summary.vanished += 1;
            }
        }
        tx.execute(
            "INSERT INTO ESF_DeviceContactSnapshot (DeviceKey, Serial, Reason, TakenAt, Total, Added, Vanished, Returned) VALUES (?1,?2,?3,?4,?5,?6,?7,?8)",
            params![device_key, serial, reason, now, summary.total as i64, summary.added as i64, summary.vanished as i64, summary.returned as i64],
        ).map_err(err)?;
        tx.commit().map_err(err)?;
        Ok(summary)
    }

    /// Todos os contatos guardados de um aparelho (por qualquer uma das chaves dele):
    /// primeiro os que sumiram (mais recentes antes), depois os presentes por nome.
    pub fn list_contact_backup(&self, device_keys: &[String]) -> Result<Vec<ContactBackupRow>, String> {
        let keys: Vec<&String> = device_keys.iter().filter(|k| !k.trim().is_empty()).collect();
        if keys.is_empty() { return Ok(vec![]); }
        let marks = (1..=keys.len()).map(|i| format!("?{}", i)).collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT BackupId, DeviceKey, DisplayName, PhonesJson, PhoneDigits, AccountName, AccountType, FirstSeenAt, LastSeenAt, VanishedAt, RestoredAt
             FROM ESF_DeviceContactBackup WHERE DeviceKey IN ({})
             ORDER BY (VanishedAt IS NULL), VanishedAt DESC, DisplayName COLLATE NOCASE, BackupId",
            marks
        );
        let conn = self.conn();
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        let rows = stmt.query_map(rusqlite::params_from_iter(keys.iter()), |r| {
            let phones_json: String = r.get(3)?;
            let digits: String = r.get(4)?;
            let account_name: String = r.get(5)?;
            let account_type: String = r.get(6)?;
            Ok(ContactBackupRow {
                id: r.get(0)?,
                device_key: r.get(1)?,
                display_name: r.get(2)?,
                phones: serde_json::from_str(&phones_json).unwrap_or_default(),
                phone_digits: digits.split(',').filter(|d| !d.is_empty()).map(String::from).collect(),
                account_label: crate::contact_backup::account_label(&account_name, &account_type),
                account_name,
                account_type,
                first_seen_at: r.get(7)?,
                last_seen_at: r.get(8)?,
                vanished_at: r.get(9)?,
                restored_at: r.get(10)?,
                same_phone_on_device: None,
            })
        }).map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e| e.to_string())
    }

    /// Anota quando o contato foi recriado no aparelho pela restauração.
    pub fn mark_contact_restored(&self, backup_id: i64, now: &str) -> Result<(), String> {
        self.exec_retry("UPDATE ESF_DeviceContactBackup SET RestoredAt=?2 WHERE BackupId=?1", params![backup_id, now])
            .map(|_| ()).map_err(|e| e.to_string())
    }

    /// Última cópia do aparelho: (quando, motivo, total).
    pub fn last_contact_snapshot(&self, device_keys: &[String]) -> Option<(String, String, i64)> {
        let keys: Vec<&String> = device_keys.iter().filter(|k| !k.trim().is_empty()).collect();
        if keys.is_empty() { return None; }
        let marks = (1..=keys.len()).map(|i| format!("?{}", i)).collect::<Vec<_>>().join(",");
        let sql = format!("SELECT TakenAt, Reason, Total FROM ESF_DeviceContactSnapshot WHERE DeviceKey IN ({}) ORDER BY SnapshotId DESC LIMIT 1", marks);
        self.conn().query_row(&sql, rusqlite::params_from_iter(keys.iter()), |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).ok()
    }
}







#[cfg(test)]
mod tela_do_disparo_db_tests {
    use super::*;

    #[test]
    fn whatsapp_banido_fica_no_banco_e_sai_ao_liberar_o_chip() {
        let path = std::env::temp_dir().join(format!("esfera_waban_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId) VALUES('usb-w','W',1)", []).unwrap();
        let dev: i32 = db.conn().query_row("SELECT rowid FROM ESF_Device WHERE AdbDeviceId='usb-w'", [], |r| r.get(0)).unwrap();
        db.conn().execute("INSERT INTO ESF_Chip(DeviceId,PhoneNumber,ChipName,Status) VALUES(?1,'11999990000','c','livre')", params![dev]).unwrap();
        let chip: i32 = db.conn().query_row("SELECT ChipId FROM ESF_Chip WHERE DeviceId=?1", params![dev], |r| r.get(0)).unwrap();
        db.ban_whatsapp(dev, "com.whatsapp", 0, 24, "teste").unwrap();
        assert_eq!(db.banned_whatsapps(dev), vec![("com.whatsapp".to_string(), 0)]);
        db.ban_whatsapp(dev, "com.whatsapp.w4b", 0, -1, "vencido").unwrap();
        assert_eq!(db.banned_whatsapps(dev).len(), 1, "prazo vencido não conta");
        db.clear_whatsapp_bans_of_chip(chip).unwrap();
        assert!(db.banned_whatsapps(dev).is_empty());
    }

    #[test]
    fn aparelhos_do_disparo_sao_os_de_campanha_rodando_ou_pausada() {
        let path = std::env::temp_dir().join(format!("esfera_tela_disparo_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId) VALUES('usb-a','A',1,'ESF-A')", []).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId) VALUES('usb-b','B',1,'ESF-B')", []).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId) VALUES('usb-c','C',1,'ESF-C')", []).unwrap();
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status,SelectedDevices) VALUES('R','Oi',1,'running','[\"ESF-A\"]')", []).unwrap();
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status,SelectedDevices) VALUES('P','Oi',1,'paused','[\"usb-b\"]')", []).unwrap();
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status,SelectedDevices) VALUES('F','Oi',1,'completed','[\"ESF-C\"]')", []).unwrap();
        let keys = db.dispatch_device_keys().unwrap();
        assert!(keys.contains("usb-a") && keys.contains("usb-b"), "{:?}", keys);
        assert!(!keys.contains("usb-c"), "campanha concluída não segura a tela: {:?}", keys);
    }
}

#[cfg(test)]
mod ritmo_real_tests {
    use super::campaign_send_rate_from;

    #[test]
    fn soma_os_aparelhos_ativos_e_nao_a_taxa_global() {
        let now = 1_000_000;
        // Três aparelhos em paralelo, cada um enviando a cada 3 min a hora toda: 20/h cada, 60/h somados.
        let mut rows = Vec::new();
        for device in [12, 21, 25] {
            for i in 0..20 { rows.push((device, now - 3590 + i * 180, true)); }
        }
        let rate = campaign_send_rate_from(&rows, now);
        assert_eq!(rate.active_devices, 3);
        assert!((rate.per_hour - 60.0).abs() < 1.0, "{}", rate.per_hour);
    }

    #[test]
    fn aparelho_parado_fica_fora_da_soma_e_falha_nao_conta_envio() {
        let now = 1_000_000;
        let rows = vec![
            (12, now - 3000, true), (12, now - 2000, true), (12, now - 60, true),
            // Só falhas: ativo, mas 0/h.
            (25, now - 600, false), (25, now - 300, false),
            // Parou há 40 min: não entra na soma.
            (20, now - 3500, true), (20, now - 2400, true),
            // Fora da janela: ignorado.
            (21, now - 4000, true),
        ];
        let rate = campaign_send_rate_from(&rows, now);
        assert_eq!(rate.active_devices, 2);
        assert_eq!(rate.devices.len(), 3);
        let d12 = rate.devices.iter().find(|d| d.device_id == 12).unwrap();
        assert!((d12.per_hour - 3.0 * 3600.0 / 3000.0).abs() < 0.01);
        assert_eq!(rate.devices.iter().find(|d| d.device_id == 25).unwrap().per_hour, 0.0);
        assert!(!rate.devices.iter().find(|d| d.device_id == 20).unwrap().active);
        assert!((rate.per_hour - d12.per_hour).abs() < 0.01);
    }

    #[test]
    fn aparelho_que_acabou_de_entrar_nao_dispara_a_conta() {
        let now = 1_000_000;
        let rows = vec![(8, now - 120, true), (8, now - 10, true)];
        let rate = campaign_send_rate_from(&rows, now);
        assert!((rate.per_hour - 8.0).abs() < 0.01, "{}", rate.per_hour);
    }
}

#[cfg(test)]
mod opt_out_event_tests {
    use super::Database;

    fn temp_db(tag: &str) -> Database {
        let path = std::env::temp_dir().join(format!("esfera_optout_db_{}_{}.db", tag, std::process::id()));
        let _ = std::fs::remove_file(&path);
        Database::init(path.to_string_lossy().as_ref()).expect("db")
    }

    #[test]
    fn evento_duravel_idempotente_e_isolado_por_empresa() {
        let db = temp_db("event");
        let other = db.create_company("Outra", 5).unwrap();
        let first = db.record_opt_out_event("whatsapp:c:1", 1, "+5575988052539", "vexor", "SAIR", "2026-10-27T12:00:00Z").unwrap();
        assert_eq!(first.status, "recorded");
        assert_eq!(first.phone_key, "7588052539");
        assert!(db.is_opted_out(1, "5575988052539"));
        assert!(!db.is_opted_out(other.id, "5575988052539"));
        let again = db.record_opt_out_event("whatsapp:c:1", 1, "+5575988052539", "vexor", "SAIR", "").unwrap();
        assert_eq!(again.status, "duplicate");
        assert!(again.same_company);
        let stolen = db.record_opt_out_event("whatsapp:c:1", other.id, "+5575988052539", "vexor", "SAIR", "").unwrap();
        assert_eq!(stolen.status, "duplicate");
        assert!(!stolen.same_company);
        assert!(!db.is_opted_out(other.id, "5575988052539"));
        assert_eq!(db.list_opt_out_events(1, 10).len(), 1);
        assert!(db.record_opt_out_event("whatsapp:c:2", 1, "123", "vexor", "", "").is_err());
        assert!(db.record_opt_out_event("", 1, "+5575988052539", "vexor", "", "").is_err());
        // Após rollback/erro a conexão segue utilizável.
        assert_eq!(db.record_opt_out_event("whatsapp:c:3", 1, "5575911112222", "vexor", "", "").unwrap().status, "recorded");
    }
}

#[cfg(test)]
mod ai_variant_tests {
    use super::Database;

    fn temp_db(tag: &str) -> Database {
        let path = std::env::temp_dir().join(format!("esfera_ai_variant_db_{}_{}.db", tag, std::process::id()));
        let _ = std::fs::remove_file(&path);
        Database::init(path.to_string_lossy().as_ref()).expect("db")
    }

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn variacoes_voltam_por_parte_e_so_da_mesma_versao_da_campanha() {
        let db = temp_db("pool");
        db.save_ai_variants(7, 0xabc, &v(&["Oi {nome}", "Corpo A"])).unwrap();
        // Corpo repetido na segunda rodada não duplica.
        db.save_ai_variants(7, 0xabc, &v(&["Olá {nome}", "Corpo A"])).unwrap();
        // Texto da campanha editado (outra versão) e outra campanha ficam separados.
        db.save_ai_variants(7, 0xdef, &v(&["Versão antiga", "Corpo antigo"])).unwrap();
        db.save_ai_variants(8, 0xabc, &v(&["Outra campanha", "Corpo X"])).unwrap();

        assert_eq!(
            db.load_ai_variants(7, 0xabc, 12).unwrap(),
            vec![v(&["Oi {nome}", "Olá {nome}"]), v(&["Corpo A"])]
        );
        // Teto por parte: fica com as primeiras, na ordem em que a IA gerou.
        assert_eq!(db.load_ai_variants(7, 0xabc, 1).unwrap(), vec![v(&["Oi {nome}"]), v(&["Corpo A"])]);
        assert!(db.load_ai_variants(9, 0xabc, 12).unwrap().is_empty());
    }
}

#[cfg(test)]
mod opt_out_key_tests {
    use super::Database;
    #[test]
    fn mesmo_numero_mesma_chave() {
        let k = Database::opt_out_key("+55 75 98805-2539");
        assert_eq!(k, "7588052539");
        assert_eq!(Database::opt_out_key("5575988052539"), k);
        assert_eq!(Database::opt_out_key("557588052539"), k);
        assert_eq!(Database::opt_out_key("(75) 98805-2539"), k);
        assert_eq!(Database::opt_out_key("075988052539"), k);
        // DDD 55 (RS) sem DDI e com DDI devem dar a mesma chave
        assert_eq!(Database::opt_out_key("55999998888"), Database::opt_out_key("+55 55 99999-8888"));
        assert_eq!(Database::opt_out_key("55999998888"), "5599998888");
    }

    #[test]
    fn revisao_auditoria_e_validacao_ddd_descadastro() {
        let path = std::env::temp_dir().join(format!("esfera_optout_rev_audit_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).expect("db");

        // 1. Rejeita número sem DDD com mensagem clara
        let err_8 = db.add_opt_out(1, "3333-4444", "Manual").unwrap_err();
        assert!(err_8.contains("sem DDD"), "esperava erro de sem DDD, veio: {}", err_8);
        let err_9 = db.add_opt_out(1, "98805-2539", "Manual").unwrap_err();
        assert!(err_9.contains("sem DDD"), "esperava erro de sem DDD, veio: {}", err_9);

        // 2. Revisão de descadastro sem número identificável
        let rev_id = db.add_opt_out_review(1, "Maria Loja", "SAIR por favor", "192.168.1.50:5555").unwrap();
        // Idempotente enquanto pendente
        let rev_id_dup = db.add_opt_out_review(1, "Maria Loja", "SAIR por favor", "192.168.1.50:5555").unwrap();
        assert_eq!(rev_id, rev_id_dup);

        let pendentes = db.list_opt_out_reviews(1, Some("pending"));
        assert_eq!(pendentes.len(), 1);
        assert_eq!(pendentes[0].title, "Maria Loja");
        assert_eq!(pendentes[0].device, "192.168.1.50:5555");

        // Tentar resolver sem DDD deve falhar
        assert!(db.resolve_opt_out_review(1, rev_id, "988052539", "Gestor Ana", "gestor").is_err());

        // Resolver com DDD válido descadastra, resolve revisão e grava auditoria
        db.resolve_opt_out_review(1, rev_id, "(75) 98805-2539", "Gestor Ana", "gestor").unwrap();
        assert!(db.is_opted_out(1, "5575988052539"));
        assert_eq!(db.list_opt_out_reviews(1, Some("pending")).len(), 0);
        let resolvidos = db.list_opt_out_reviews(1, Some("resolved"));
        assert_eq!(resolvidos.len(), 1);
        assert_eq!(resolvidos[0].resolved_phone.as_deref(), Some("7588052539"));

        // Descartar revisão
        let rev2 = db.add_opt_out_review(1, "Grupo Vendas", "sair", "USB-01").unwrap();
        db.discard_opt_out_review(1, rev2, "Gestor Ana").unwrap();
        assert_eq!(db.list_opt_out_reviews(1, Some("pending")).len(), 0);
        assert_eq!(db.list_opt_out_reviews(1, Some("discarded")).len(), 1);

        // 3. Auditoria de remoção
        db.remove_opt_out(1, "7588052539").unwrap();
        db.record_opt_out_audit(1, "7588052539", "remove", "Master Carlos", "master", "Removido manualmente").unwrap();
        let logs = db.list_opt_out_audit(1, 10);
        assert_eq!(logs.len(), 2);
        assert_eq!(logs[0].action, "remove");
        assert_eq!(logs[0].actor_name, "Master Carlos");
        assert_eq!(logs[0].phone, "7588052539");
    }
}

#[cfg(test)]
mod antiban_tests {
    use super::{Chip, Database};
    use rusqlite::params;
    /// Horário local (relógio do Windows) convertido para UTC.
    fn local_utc(text: &str) -> chrono::DateTime<chrono::Utc> {
        use chrono::TimeZone;
        let naive = chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").unwrap();
        chrono::Local.from_local_datetime(&naive).earliest().unwrap().with_timezone(&chrono::Utc)
    }
    #[test]
    fn limites_de_resposta_e_dados_indisponiveis() {
        use super::reply_state;
        assert_eq!(reply_state(false,true,30,0).0, "indisponivel");
        assert_eq!(reply_state(false,false,30,0).0, "indisponivel");
        assert_eq!(reply_state(true,true,29,0).0, "normal");
        // Sem pausa por poucas respostas: no máximo reduz o ritmo.
        assert_eq!(reply_state(true,true,30,0).0, "reduzido");
        assert_eq!(reply_state(true,true,30,1).0, "reduzido");
        assert_eq!(reply_state(true,true,100,2).0, "reduzido");
        assert_eq!(reply_state(true,true,100,5).0, "normal");
        // Listener ativo e nenhuma resposta captada desde sempre: reduz com a amostra cheia, sem pausar.
        assert_eq!(reply_state(true,false,29,0).0, "normal");
        assert_eq!(reply_state(true,false,30,0), ("reduzido", super::REPLY_REASON_NONE_YET));
    }
    #[test]
    fn resposta_idempotente_e_amostra_recomeca_apos_pausa() {
        let path = std::env::temp_dir().join(format!("esfera_resposta_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId) VALUES('usb1','Teste',1)", []).unwrap();
        let device = db.get_all_devices().into_iter().find(|d| d.serial == "usb1").unwrap();
        let chip_id = db.add_chip(device.id, "11999999999", "Teste").unwrap();
        let chip = db.get_chips(device.id).into_iter().find(|c|c.id == chip_id).unwrap();
        for i in 0..30 {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(?1,1,1,?2,'enviado',datetime('now','-3 hours'))", params![chip_id,format!("1199999{:04}",i)]).unwrap();
        }
        assert_eq!(db.reply_status(&chip,&device).unwrap().state,"indisponivel");
        db.set_reply_capture(1,"usb1",true).unwrap();
        // Chip novo: 30 envios sem nenhuma resposta captada reduz o ritmo, sem pausar o chip.
        let fresh = db.apply_reply_brake(&chip,&device).unwrap();
        assert_eq!((fresh.state.as_str(), fresh.reason.as_str(), fresh.reply_rate), ("reduzido", super::REPLY_REASON_NONE_YET, Some(0.0)));
        assert_eq!(db.get_chips(device.id)[0].status, "livre");
        // Número estrangeiro ou título com dígitos demais é ignorado sem erro (não trava a importação).
        for (id, title) in [("ext1", "+1 415 555 1234"), ("ext2", "+44 7911 123456"), ("grupo", "Grupo 2024 11 98888-7777 bloco 12")] {
            db.remember_reply(id,1,"usb1",title,"2020-01-01 00:00:00","oi").unwrap();
        }
        let n: i64 = db.conn().query_row("SELECT count(*) FROM ESF_ReplyInbound", [], |r|r.get(0)).unwrap();
        assert_eq!(n,0);
        db.remember_reply("evento",1,"usb1","11988888888","2020-01-01 00:00:00","oi").unwrap();
        db.remember_reply("evento",1,"usb1","11988888888","2020-01-01 00:00:00","oi").unwrap();
        let n: i64 = db.conn().query_row("SELECT count(*) FROM ESF_ReplyInbound", [], |r|r.get(0)).unwrap();
        assert_eq!(n,1);
        db.set_reply_capture(1,"usb1",false).unwrap();
        assert_eq!(db.reply_status(&chip,&device).unwrap().state,"indisponivel");
        db.set_reply_capture(1,"usb1",true).unwrap();
        // Poucas respostas só reduzem o ritmo: o chip continua livre.
        assert_eq!(db.apply_reply_brake(&chip,&device).unwrap().state,"reduzido");
        assert_eq!(db.get_chips(device.id)[0].status,"livre");
        // Pausa de 24 h deixada pela versão antiga é liberada na hora e a amostra recomeça.
        db.conn().execute("INSERT INTO ESF_ReplyBrake(ChipId,UntilAt) VALUES(?1,datetime('now','+20 hours')) ON CONFLICT(ChipId) DO UPDATE SET UntilAt=excluded.UntilAt",params![chip_id]).unwrap();
        db.conn().execute("UPDATE ESF_Chip SET Status='pausado',RestrictedUntil=(SELECT UntilAt FROM ESF_ReplyBrake WHERE ChipId=?1) WHERE ChipId=?1",params![chip_id]).unwrap();
        let paused = db.get_chips(device.id).pop().unwrap();
        assert_eq!(db.apply_reply_brake(&paused,&device).unwrap().state,"normal");
        let chip_agora = db.get_chips(device.id).pop().unwrap();
        assert_eq!((chip_agora.status.as_str(), chip_agora.restricted_until.is_none()), ("livre", true));
    }
    #[test]
    fn teto_rede_soma_aparelhos_e_reabre_janela() {
        let path = std::env::temp_dir().join(format!("esfera_rede_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.set_network_limits(2, 3).unwrap();
        for chip in [1, 2] {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,CreatedAt) VALUES(?1,?1,?1,'11999999999',datetime('now'))", params![chip]).unwrap();
        }
        assert!(db.network_limit_wait().unwrap() > 0);
        db.conn().execute("DELETE FROM ESF_ChipAttempt WHERE ChipId=2", []).unwrap();
        assert_eq!(db.network_limit_wait().unwrap(), 0);
        assert!(db.network_limit_wait_for(2).unwrap() > 0);
        db.reserve_network_extra(1, 2).unwrap();
        assert!(db.network_limit_wait().unwrap() > 0);
        db.conn().execute("DELETE FROM ESF_NetworkExtra", []).unwrap();
        db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,CreatedAt) VALUES(2,2,2,'11999999999',datetime('now'))", []).unwrap();
        db.conn().execute("UPDATE ESF_ChipAttempt SET CreatedAt=datetime('now','-2 hours')", []).unwrap();
        assert_eq!(db.network_limit_wait().unwrap(), 0);
        db.set_network_limits(3, 3).unwrap();
        db.conn().execute("UPDATE ESF_ChipAttempt SET CreatedAt=datetime('now')", []).unwrap();
        db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,CreatedAt) VALUES(3,1,1,'11999999999',datetime('now'))", []).unwrap();
        assert!(db.network_limit_wait().unwrap() > 0);
    }
    #[test]
    fn dia_local_comeca_na_meia_noite() {
        let (start, end) = super::local_day_bounds(local_utc("2026-06-15 23:59:59"));
        assert_eq!((start, end), (local_utc("2026-06-15 00:00:00"), local_utc("2026-06-16 00:00:00")));
        assert_eq!(super::local_day_bounds(local_utc("2026-06-16 00:00:01")).0, local_utc("2026-06-16 00:00:00"));
    }
    #[test]
    fn teto_diario_da_rede_vira_na_meia_noite_local() {
        let path = std::env::temp_dir().join(format!("esfera_rede_meia_noite_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.set_network_limits(2, 2).unwrap();
        for at in ["2026-06-14 23:30:00", "2026-06-15 00:01:00", "2026-06-15 23:30:00"] {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(1,1,1,'1199999999','enviado',?1)", params![super::sql_utc(local_utc(at))]).unwrap();
        }
        // 23:59:30: duas tentativas hoje (a de ontem não conta); a próxima só cabe na meia-noite local.
        assert_eq!(db.network_limit_wait_at(1, local_utc("2026-06-15 23:59:30")).unwrap(), 30);
        // 00:00:30: dia novo; a das 23:30 ainda ocupa a última hora (1 de 2), então cabe só mais uma.
        assert_eq!(db.network_limit_wait_at(1, local_utc("2026-06-16 00:00:30")).unwrap(), 0);
        assert!(db.network_limit_wait_at(2, local_utc("2026-06-16 00:00:30")).unwrap() > 0);
    }
    #[test]
    fn limite_diario_do_chip_vira_na_meia_noite_local() {
        let path = std::env::temp_dir().join(format!("esfera_chip_meia_noite_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let chip = Chip { id: 7, device_id: 1, phone_number: "".into(), chip_name: "".into(), status: "livre".into(), restricted_until: None, created_at: "2020-01-01 00:00:00".into() };
        let noon = super::sql_utc(local_utc("2026-06-15 12:00:00"));
        for i in 0..180 {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(7,1,1,?1,'enviado',?2)", params![format!("1199{:06}", i), noon]).unwrap();
        }
        // Mesmo critério do teto da rede: 180 envios no dia local esgotam o chip até a meia-noite.
        let error = db.reserve_attempt(&chip, 1, 1, "11999990000", "campaign", local_utc("2026-06-15 23:59:30")).unwrap_err();
        assert!(error.contains("Limite do chip"));
        assert!(db.reserve_attempt(&chip, 1, 1, "11999990000", "campaign", local_utc("2026-06-16 00:00:30")).is_ok());
    }
    #[test]
    fn limite_do_chip_informa_quando_libera() {
        let path = std::env::temp_dir().join(format!("esfera_chip_libera_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let chip = Chip { id: 8, device_id: 1, phone_number: "".into(), chip_name: "".into(), status: "livre".into(), restricted_until: None, created_at: "2020-01-01 00:00:00".into() };
        let now = local_utc("2026-06-15 12:00:00");
        assert_eq!(super::chip_limit_at(&db.conn(), &chip, now).unwrap(), (30, 180, 0));
        // 30 envios na última hora, o mais antigo às 11:20: libera às 12:20 (+1 s de folga).
        for minute in 20..50 {
            let at = super::sql_utc(local_utc(&format!("2026-06-15 11:{}:00", minute)));
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(8,1,1,'1199999999','enviado',?1)", params![at]).unwrap();
        }
        assert_eq!(super::chip_limit_at(&db.conn(), &chip, now).unwrap().2, 1201);
        // Com o dia também esgotado, vale a espera maior: a meia-noite local.
        let early = super::sql_utc(local_utc("2026-06-15 02:00:00"));
        for _ in 0..150 {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(8,1,1,'1199999999','enviado',?1)", params![early]).unwrap();
        }
        // Falhas não ocupam o limite do chip: mesmo muitas, a espera continua a da meia-noite.
        for _ in 0..40 {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(8,1,1,'1199999999','falhou',?1)", params![super::sql_utc(local_utc("2026-06-15 11:55:00"))]).unwrap();
        }
        let midnight = (local_utc("2026-06-16 00:00:00") - now).num_seconds() as u64;
        assert_eq!(super::chip_limit_at(&db.conn(), &chip, now).unwrap().2, midnight);
    }
    #[test]
    fn falha_nao_ocupa_o_limite_do_chip() {
        let path = std::env::temp_dir().join(format!("esfera_chip_falha_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let chip = Chip { id: 9, device_id: 1, phone_number: "".into(), chip_name: "".into(), status: "livre".into(), restricted_until: None, created_at: "2020-01-01 00:00:00".into() };
        let now = local_utc("2026-06-15 12:00:00");
        let at = super::sql_utc(local_utc("2026-06-15 11:40:00"));
        for _ in 0..100 {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(9,1,1,'1199999999','falhou',?1)", params![at]).unwrap();
        }
        assert_eq!(super::chip_limit_at(&db.conn(), &chip, now).unwrap().2, 0, "100 falhas na hora não travam o chip");
        for _ in 0..30 {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(9,1,1,'1199999999','enviado',?1)", params![at]).unwrap();
        }
        assert!(super::chip_limit_at(&db.conn(), &chip, now).unwrap().2 > 0, "30 envios na hora travam");
    }
    #[test]
    fn chip_que_nunca_descansou_esta_livre() {
        let path = std::env::temp_dir().join(format!("esfera_chip_sem_descanso_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId) VALUES('usb-novo','Novo',1)", []).unwrap();
        let device = db.get_all_devices().into_iter().find(|d| d.serial == "usb-novo").unwrap();
        let chip_id = db.add_chip(device.id, "75988052539", "Novo").unwrap();
        let chip = db.get_chips(device.id).into_iter().find(|c| c.id == chip_id).unwrap();
        // Sem linha em ESF_ChipCooldown: livre (antes a consulta falhava e o chip novo nunca enviava).
        assert_eq!(db.chip_cooldown_seconds(chip_id).unwrap(), 0);
        assert_eq!(db.reply_status(&chip, &device).unwrap().cooldown_seconds, 0);
        assert!(db.network_status(Some(1)).is_ok());
        db.extend_chip_cooldown(chip_id, 120).unwrap();
        assert!((110..=120).contains(&db.chip_cooldown_seconds(chip_id).unwrap()));
    }
    #[test]
    fn freio_janela_e_limites_persistentes() {
        let path = std::env::temp_dir().join(format!("esfera_antiban_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let chip = Chip { id: 1, device_id: 1, phone_number: "".into(), chip_name: "".into(), status: "livre".into(), restricted_until: None, created_at: "2020-01-01 00:00:00".into() };
        for i in 0..20 {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId, CompanyId, CampaignId, PhoneDigits, Outcome, CreatedAt) VALUES(1, 1, 1, ?1, ?2, datetime('now','-2 days'))", params![Database::opt_out_key(&format!("1199999{:04}",i)), if i < 4 {"falhou"} else {"enviado"}]).unwrap();
        }
        let error = db.reserve_chip_attempt(&chip, 1, 1, "11999990000", false).unwrap_err();
        assert!(error.contains("Freio automático"));
        assert!(db.reserve_chip_attempt(&chip, 1, 1, "11999990000", true).is_ok());
        db.conn().execute("UPDATE ESF_ChipAttempt SET Outcome='enviado'", []).unwrap();
        for i in 0..3 {
            db.add_opt_out(1, &format!("1199999{:04}", i), "SAIR").unwrap();
        }
        assert!(db.reserve_chip_attempt(&chip, 1, 1, "11999990000", false).unwrap_err().contains("3 pedidos de SAIR"));
        db.conn().execute("DELETE FROM ESF_OptOut", []).unwrap();
        let id = db.reserve_chip_attempt(&chip, 1, 1, "11999990000", false).unwrap();
        db.finish_chip_attempt(id, true).unwrap();
        assert!(db.reserve_chip_attempt(&Chip { status: "banido".into(), ..chip }, 1, 1, "11999990000", false).is_err());
    }

    #[test]
    fn tentativa_sem_envio_pelo_aparelho_nao_entra_no_freio() {
        let path = std::env::temp_dir().join(format!("esfera_descarte_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let chip = Chip { id: 1, device_id: 1, phone_number: "".into(), chip_name: "".into(), status: "livre".into(), restricted_until: None, created_at: "2020-01-01 00:00:00".into() };
        for i in 0..20 {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId, CompanyId, CampaignId, PhoneDigits, Outcome, CreatedAt) VALUES(1, 1, 1, ?1, 'enviado', datetime('now','-2 days'))", params![Database::opt_out_key(&format!("1199999{:04}",i))]).unwrap();
        }
        // Ap4 02/12: 20 tentativas paradas por "tela bloqueada" seguidas. Descartadas, o freio não dispara.
        for _ in 0..20 {
            let id = db.reserve_chip_attempt(&chip, 1, 1, "11999990000", false).unwrap();
            db.reserve_network_extra(id, 3).unwrap();
            db.discard_chip_attempt(id).unwrap();
            let rest: i64 = db.conn().query_row("SELECT (SELECT count(*) FROM ESF_ChipAttempt WHERE AttemptId=?1 AND Outcome<>'descartado')+(SELECT count(*) FROM ESF_NetworkExtra WHERE AttemptId=?1)", params![id], |r| r.get(0)).unwrap();
            assert_eq!(rest, 0);
        }
        let id = db.reserve_chip_attempt(&chip, 1, 1, "11999990000", false).unwrap();
        // Tentativa já concluída não é apagada pelo descarte.
        db.finish_chip_attempt(id, true).unwrap();
        db.discard_chip_attempt(id).unwrap();
        let outcome: String = db.conn().query_row("SELECT Outcome FROM ESF_ChipAttempt WHERE AttemptId=?1", params![id], |r| r.get(0)).unwrap();
        assert_eq!(outcome, "enviado");
    }

    #[test]
    fn restricao_temporaria_descansa_o_chip_ate_acabar() {
        let path = std::env::temp_dir().join(format!("esfera_restrita_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.rest_chip_for_restriction(8, 5 * 3600).unwrap();
        let rest = db.chip_brake_rest(8).unwrap().expect("chip descansando");
        assert!(rest.seconds > 5 * 3600 - 60 && rest.seconds <= 5 * 3600, "{}", rest.seconds);
        // Uma leitura com menos tempo não encurta o descanso.
        db.rest_chip_for_restriction(8, 600).unwrap();
        assert!(db.chip_brake_rest(8).unwrap().unwrap().seconds > 5 * 3600 - 60);
        // Não conta uma vez do freio.
        let count: i64 = db.conn().query_row("SELECT Count FROM ESF_ChipBrakeRest WHERE ChipId=8", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn numero_so_e_condenado_por_aparelhos_saudaveis_diferentes() {
        let path = std::env::temp_dir().join(format!("esfera_conversa_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let chip = |id: i32| Chip { id, device_id: id, phone_number: "".into(), chip_name: "".into(), status: "livre".into(), restricted_until: None, created_at: "2020-01-01 00:00:00".into() };
        let alvo = "+5547988441745";
        let falha = |aparelho: i32| {
            let id = db.reserve_chip_attempt(&chip(aparelho), 1, 24, alvo, false).unwrap();
            db.finish_chip_attempt(id, false).unwrap();
            db.set_chip_attempt_fail_reason(id, "conversa_nao_abriu").unwrap();
        };
        let envios = |aparelho: i32, n: i32| for i in 0..n {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,SourceDeviceId,CreatedAt) VALUES(?1,1,24,?2,'enviado',?1,datetime('now','-10 minutes'))",
                params![aparelho, format!("11977{:06}", aparelho * 100 + i)]).unwrap();
        };
        // Ap2 e Ap11 (03/12): falham com todo mundo, não contam.
        falha(20); falha(8);
        assert_eq!(db.devices_where_chat_never_opened(1, alvo, "conversa_nao_abriu").unwrap(), 0);
        // Aparelho com só 1 envio confirmado no período ainda não é prova.
        envios(25, 1); falha(25);
        assert_eq!(db.devices_where_chat_never_opened(1, alvo, "conversa_nao_abriu").unwrap(), 0);
        envios(25, 1); envios(21, 2); envios(12, 3);
        falha(25); falha(21);
        assert_eq!(db.devices_where_chat_never_opened(1, alvo, "conversa_nao_abriu").unwrap(), 2);
        falha(12);
        assert_eq!(db.devices_where_chat_never_opened(1, alvo, "conversa_nao_abriu").unwrap(), 3);
        // Outra empresa ou outro motivo não somam.
        assert_eq!(db.devices_where_chat_never_opened(2, alvo, "conversa_nao_abriu").unwrap(), 0);
        assert_eq!(db.devices_where_chat_never_opened(1, alvo, "outro").unwrap(), 0);
        // Envio ao próprio número não prova que o aparelho está saudável.
        assert_eq!(db.devices_where_chat_never_opened(1, "+5511900000000", "conversa_nao_abriu").unwrap(), 0);
    }
}

#[cfg(test)]
mod confirmation_queue_tests {
    use super::Database;
    #[test]
    fn revisao_confirmada_enfileira_uma_vez_e_envio_incerto_nao_repete() {
        let path = std::env::temp_dir().join(format!("esfera_confirm_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let event = "device:celular:evento123";
        db.remember_device_inbound(event, 1, "+5575988052539", "celular", "texto aprovado").unwrap();
        assert!(db.pending_confirmations().is_empty());
        db.record_opt_out_event(event,1,"+5575988052539","vexor","revisão aprovada","").unwrap();
        assert!(db.is_opted_out(1,"75988052539"));
        assert_eq!(db.pending_confirmations().len(),1);
        db.record_opt_out_event(event,1,"+5575988052539","vexor","revisão aprovada","").unwrap();
        assert_eq!(db.pending_confirmations().len(),1);
        let key = Database::opt_out_key("75988052539");
        assert!(db.claim_confirmation(1,&key).unwrap());
        assert!(!db.claim_confirmation(1,&key).unwrap());
        db.finish_confirmation(1,&key,false,"INCERTO: sem confirmação").unwrap();
        assert!(db.pending_confirmations().is_empty());
        db.record_opt_out_event(event,1,"+5575988052539","vexor","revisão aprovada","").unwrap();
        assert!(db.pending_confirmations().is_empty());
    }
}

#[cfg(test)]
mod agent_restore_tests {
    use super::Database;
    #[test]
    fn restauracao_pendente_sobrevive_a_reabertura() {
        let path=std::env::temp_dir().join(format!("esfera_agent_restore_{}.db",std::process::id()));
        let _=std::fs::remove_file(&path);
        {
            let db=Database::init(path.to_string_lossy().as_ref()).unwrap();
            assert!(!db.agent_restore_pending(17).unwrap());
            db.set_agent_restore_pending(17,true).unwrap();
        }
        let db=Database::init(path.to_string_lossy().as_ref()).unwrap();
        assert!(db.agent_restore_pending(17).unwrap());
        assert!(!db.agent_restore_pending(18).unwrap());
        db.set_agent_restore_pending(17,false).unwrap();
        assert!(!db.agent_restore_pending(17).unwrap());
    }
}

#[cfg(test)]
mod vps_ia_sync_tests {
    use super::Database;
    #[test]
    fn leitura_migra_http_sem_impedir_sincronizacao() {
        let path = std::env::temp_dir().join(format!("esfera_vps_https_{}.db", uuid::Uuid::new_v4()));
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let antiga = ("token", "http://187.77.243.224:11435/v1/chat/completions", "model");
        assert!(db.sync_vps_ia_from_hub(1, Some(antiga)).unwrap());
        assert_eq!(db.get_ai_provider_key(1, "vps_ia").unwrap().1, "https://187.77.243.224:11435/v1/chat/completions");
        assert!(db.sync_vps_ia_from_hub(1, Some(("novo", antiga.1, "model"))).unwrap());
        assert_eq!(db.get_ai_provider_key(1, "vps_ia").unwrap().0, "novo");
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn sincroniza_rotacao_e_remocao_preservando_edicao_local() {
        let path = std::env::temp_dir().join(format!("esfera_vps_sync_{}.db", uuid::Uuid::new_v4()));
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let first = ("secret1", "https://one", "model1");
        let second = ("secret2", "https://two", "model2");
        assert!(db.sync_vps_ia_from_hub(1, Some(first)).unwrap());
        assert_eq!(db.get_ai_provider_key(1, "vps_ia").unwrap().0, "secret1");
        assert!(db.sync_vps_ia_from_hub(1, Some(second)).unwrap());
        assert_eq!(db.get_ai_provider_key(1, "vps_ia").unwrap().0, "secret2");
        assert!(db.sync_vps_ia_from_hub(1, None).unwrap());
        assert!(db.get_ai_provider_key(1, "vps_ia").is_none());
        assert!(db.sync_vps_ia_from_hub(1, Some(first)).unwrap());
        db.save_ai_provider_key(1, "vps_ia", "manual", "https://local", "local").unwrap();
        assert!(!db.sync_vps_ia_from_hub(1, Some(second)).unwrap());
        assert!(!db.sync_vps_ia_from_hub(1, None).unwrap());
        assert_eq!(db.get_ai_provider_key(1, "vps_ia").unwrap().0, "manual");
        assert!(db.sync_vps_ia_from_hub(2, Some(second)).unwrap());
        db.delete_ai_provider_key(2, "vps_ia").unwrap();
        assert!(!db.sync_vps_ia_from_hub(2, Some(first)).unwrap());
        assert!(db.get_ai_provider_key(2, "vps_ia").is_none());
    }
}

#[cfg(test)]
mod dashboard_network_regression_tests {
    use super::*;
    #[test]
    fn listas_suprimem_apenas_a_empresa_e_reimportacao_respeita_sair() {
        let path=std::env::temp_dir().join(format!("esfera_suprime_{}.db",std::process::id()));
        let _=std::fs::remove_file(&path);
        let db=Database::init(path.to_string_lossy().as_ref()).unwrap();
        let other=db.create_company("Outra",5).unwrap();
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId) VALUES('A','Oi',1)",[]).unwrap();
        let a: i32=db.conn().query_row("SELECT max(CampaignId) FROM ESF_Campaign",[],|r|r.get(0)).unwrap();
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId) VALUES('B','Oi',?1)",params![other.id]).unwrap();
        let b: i32=db.conn().query_row("SELECT max(CampaignId) FROM ESF_Campaign",[],|r|r.get(0)).unwrap();
        for id in [a,b] { db.import_contacts(id,vec![("Contato".into(),"11999990001".into())]).unwrap(); }
        db.add_no_whatsapp(1,"11999990001","Sem conta").unwrap();
        assert!(db.is_no_whatsapp(1,"11999990001"));
        assert!(!db.is_no_whatsapp(other.id,"11999990001"));
        assert_eq!(db.get_contacts(a)[0].status,"no_whatsapp");
        assert_eq!(db.get_contacts(b)[0].status,"pending");
        db.add_opt_out(1,"11999990002","SAIR").unwrap();
        db.import_contacts(a,vec![("Contato".into(),"11999990002".into())]).unwrap();
        assert!(db.get_contacts(a).iter().any(|c|c.phone=="11999990002" && c.status=="opt_out"));
    }

    #[test]
    fn descadastro_falha_fechado_e_confirmacao_restrita_volta_a_fila() {
        let path=std::env::temp_dir().join(format!("esfera_fechado_{}.db",std::process::id()));
        let _=std::fs::remove_file(&path);
        let db=Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.pooled_conn().unwrap().execute("INSERT INTO ESF_OptOutConfirm(CompanyId,PhoneDigits,Phone,Serial,Status) VALUES(1,'11999990001','11999990001','device','sending')",[]).unwrap();
        db.finish_confirmation(1,"11999990001",false,"CONTA_RESTRITA: teste").unwrap();
        assert_eq!(db.pending_confirmations().len(),1);
        db.pooled_conn().unwrap().execute("DROP TABLE ESF_OptOut",[]).unwrap();
        assert!(db.is_opted_out(1,"11999990001"));
    }

    #[test]
    fn indicadores_isolam_empresa_e_refletem_descanso_e_envio_atomico() {
        let path = std::env::temp_dir().join(format!("esfera_dashboard_rede_{}.db",std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId) VALUES('dashboard-usb','Teste',1)",[]).unwrap();
        let device=db.get_devices(1).into_iter().find(|d| d.serial=="dashboard-usb").unwrap();
        let chip=db.add_chip(device.id,"11999999999","Teste").unwrap();
        db.set_chip_restriction(chip,"banido","9999-12-31 23:59:59").unwrap();
        db.extend_chip_cooldown(chip,300).unwrap();
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId) VALUES('Teste','Oi',1)",[]).unwrap();
        let campaign: i32=db.conn().query_row("SELECT max(CampaignId) FROM ESF_Campaign",[],|r|r.get(0)).unwrap();
        db.import_contacts(campaign,vec![("Um".into(),"11999990001".into()),("Dois".into(),"11999990002".into())]).unwrap();
        let contacts=db.get_contacts(campaign);
        let first=contacts.iter().find(|c|c.phone=="11999990001").unwrap();
        let second=contacts.iter().find(|c|c.phone=="11999990002").unwrap();
        db.complete_send_now(&first.phone,campaign,first.id).unwrap();
        db.complete_send_now(&first.phone,campaign,first.id).unwrap();
        for _ in 0..3 { db.record_contact_send_failure(campaign,second.id).unwrap(); }
        db.add_opt_out(1,"11999990003","SAIR").unwrap();
        let k=db.get_dashboard_kpis(1).unwrap();
        assert_eq!(k["sentToday"],1); assert_eq!(k["failedToday"],1); assert_eq!(k["blockedChips"],1);
        assert_eq!(k["chipsCoolingDown"],1); assert_eq!(k["optOutsToday"],1);
        let state=db.network_status(Some(1)).unwrap();
        assert!(state.chips.iter().any(|c|c.chip_id==chip && c.cooldown_seconds>0));
        let sent: i32=db.conn().query_row("SELECT SentContacts FROM ESF_Campaign WHERE CampaignId=?1",params![campaign],|r|r.get(0)).unwrap();
        assert_eq!(sent,1);
    }
}

#[cfg(test)]
mod gerenciamento_de_chips_tests {
    use super::*;
    #[test]
    fn gerenciamento_de_chips_respeita_empresa_e_exclusao_logica() {
        let path=std::env::temp_dir().join(format!("esfera_chips_{}.db",std::process::id()));
        let _=std::fs::remove_file(&path);
        let db=Database::init(path.to_string_lossy().as_ref()).unwrap();
        let other=db.create_company("Outra",5).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId) VALUES('chip-usb-a','A',1)",[]).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId) VALUES('chip-usb-b','B',?1)",params![other.id]).unwrap();
        let a=db.get_devices(1).into_iter().find(|d|d.serial=="chip-usb-a").unwrap();
        let b=db.get_devices(other.id).into_iter().find(|d|d.serial=="chip-usb-b").unwrap();
        let id=db.add_chip(a.id,"11999990001","Antigo").unwrap();
        let other_id=db.add_chip(b.id,"11999990002","Outro").unwrap();
        assert_ne!(id,other_id);
        db.set_chip_restriction(id,"banido","9999-12-31 23:59:59").unwrap();
        assert!(db.update_device_chip(id,b.id,"erro","Erro").is_err());
        db.update_device_chip(id,a.id,"11999990003","Corrigido").unwrap();
        let list=db.get_company_chips(1).unwrap();
        let c=list.iter().find(|c|c.id==id).unwrap();
        assert_eq!(c.phone_number,"11999990003"); assert_eq!(c.chip_name,"Corrigido"); assert_eq!(c.status,"banido");
        assert!(!list.iter().any(|c|c.id==other_id));
        assert!(db.remove_device_chip(id,b.id).is_err());
        db.remove_device_chip(id,a.id).unwrap();
        assert!(db.chip_owner(id).is_err());
        assert!(db.update_device_chip(id,a.id,"novo","Novo").is_err());
        assert!(!db.get_company_chips(1).unwrap().iter().any(|c|c.id==id));
        assert_eq!(db.get_company_chips(other.id).unwrap()[0].id,other_id);
        let archived: i32=db.conn().query_row("SELECT count(*) FROM ESF_Chip WHERE ChipId=?1 AND ExcluidoEm IS NOT NULL",params![id],|r|r.get(0)).unwrap();
        assert_eq!(archived,1);
    }

    #[test]
    fn gerenciamento_de_chips_detecta_campanha_ativa_e_trava_de_envio() {
        let path=std::env::temp_dir().join(format!("esfera_chips_trava_{}.db",std::process::id()));
        let _=std::fs::remove_file(&path);
        let db=Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status,SelectedDevices) VALUES('C','Oi',1,'running',?1)",params![serde_json::json!(["usb-teste"]).to_string()]).unwrap();
        assert!(db.chip_device_has_running_campaign(1,"usb-teste",None).unwrap());
        assert!(!db.chip_device_has_running_campaign(1,"outro",None).unwrap());
        db.conn().execute("UPDATE ESF_Campaign SET Status='paused'",[]).unwrap();
        assert!(!db.chip_device_has_running_campaign(1,"usb-teste",None).unwrap());
        let lock=crate::dispatcher::device_operation_lock_for_id(987654);
        let guard=lock.try_lock().unwrap();
        assert!(crate::dispatcher::device_operation_lock_for_id(987654).try_lock().is_err());
        drop(guard);
        assert!(crate::dispatcher::device_operation_lock_for_id(987654).try_lock().is_ok());
    }
}

#[cfg(test)]
mod pausa_automatica_tests {
    use super::{Campaign, Database};
    #[test]
    fn item223_abertura_pausa_campanha_rodando_e_nao_toca_nas_outras() {
        let path = std::env::temp_dir().join(format!("esfera_abertura_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        for (id, st) in [(9301, "running"), (9302, "paused"), (9303, "system"), (9304, "completed")] {
            db.conn().execute("INSERT INTO ESF_Campaign(CampaignId,CampaignName,CompanyId,Status,SelectedDevices) VALUES(?1,'t',1,?2,'[]')", rusqlite::params![id, st]).unwrap();
        }
        assert_eq!(db.pause_running_campaigns_on_start().unwrap(), 1);
        let st = |id: i32| db.conn().query_row("SELECT Status, coalesce(PauseReason,'') FROM ESF_Campaign WHERE CampaignId=?1", [id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).unwrap();
        assert_eq!(st(9301), ("paused".to_string(), Database::PAUSA_ABERTURA.to_string()));
        assert_eq!(st(9302).0, "paused");
        assert_eq!(st(9303).0, "system");
        assert_eq!(st(9304).0, "completed");
        // Segunda abertura: nada mais para pausar.
        assert_eq!(db.pause_running_campaigns_on_start().unwrap(), 0);
        drop(db);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn motivo_da_pausa_fica_gravado_e_some_ao_iniciar() {
        let path = std::env::temp_dir().join(format!("esfera_pausa_motivo_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let id = db.create_campaign(&Campaign { id: 0, name: "Teste".into(), greeting: "Olá".into(), message: "Corpo".into(), closing: "SAIR".into(), delay_min: 30, delay_max: 60, use_spintax: false, use_ai: false, ai_model: String::new(), ai_provider: String::new(), ai_prompt: String::new(), device_ids: vec![], return_number: String::new(), status: "draft".into(), contacts_count: 0, sent_count: 0, failed_count: 0, company_id: 1, updated_at: String::new(), pause_reason: None }).unwrap();
        let campaign = |db: &Database| db.get_campaigns(1).into_iter().find(|c| c.id == id).unwrap();
        // Só pausa campanha rodando: nunca passa por cima de uma pausa ou parada do operador.
        assert!(!db.pause_campaign_auto(id, "TRAVA: teste").unwrap());
        assert_eq!(campaign(&db).pause_reason, None);
        db.set_campaign_status(id, "running").unwrap();
        assert!(db.pause_campaign_auto(id, "TRAVA: Cadastre exatamente um chip (aparelho Celular 1)").unwrap());
        let paused = campaign(&db);
        assert_eq!((paused.status.as_str(), paused.pause_reason.as_deref()), ("paused", Some("TRAVA: Cadastre exatamente um chip (aparelho Celular 1)")));
        assert_eq!(serde_json::to_value(&paused).unwrap()["pauseReason"], "TRAVA: Cadastre exatamente um chip (aparelho Celular 1)");
        // Iniciar de novo limpa o motivo; sem motivo, o campo nem aparece.
        db.set_campaign_status(id, "running").unwrap();
        let running = campaign(&db);
        assert_eq!(running.pause_reason, None);
        assert!(serde_json::to_value(&running).unwrap().get("pauseReason").is_none());
        assert!(db.get_running_campaigns().unwrap().iter().any(|c| c.id == id && c.pause_reason.is_none()));
    }
}

#[cfg(test)]
mod usuarios_tests {
    use super::Database;
    #[test]
    fn permissoes_padrao_funcao_senha_e_desativacao() {
        let path = std::env::temp_dir().join(format!("esfera_usuarios_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let perms = |id: i32| db.get_user_permissions(id).into_iter().map(|p| (p.permission_key, p.enabled)).collect::<std::collections::HashMap<_, _>>();
        // Padrão de cada função, igual ao de usePermissions.ts.
        let gestor = db.create_user_with_role("g.teste", "123456", "Gestor", "gestor", 1).unwrap();
        let supervisor = db.create_user_with_role("s.teste", "123456", "Supervisor", "supervisor", 1).unwrap();
        let colab = db.create_user_with_role("c.teste", "123456", "Colaborador", "colaborador", 1).unwrap();
        let g = perms(gestor.id);
        assert_eq!(g.len(), 5);
        assert!(g.values().all(|on| *on), "gestor: tudo");
        let s = perms(supervisor.id);
        assert_eq!((s["allow_dashboard"], s["allow_all_tabs"], s["allow_edit_devices"], s["allow_manage_users"]), (true, false, false, false), "supervisor: só o Dashboard");
        let c = perms(colab.id);
        assert_eq!((c["allow_dashboard"], c["allow_all_tabs"], c["is_active"]), (false, false, true), "colaborador: nada");
        // Promovido: permissões da nova função, não as da antiga.
        db.update_user_role(colab.id, "gestor").unwrap();
        assert!(perms(colab.id).values().all(|on| *on));
        assert_eq!(db.user_role_company(colab.id), Some(("gestor".to_string(), Some(1))));
        // Senha nova e desativação valem no login.
        db.reset_user_password(colab.id, "nova-senha").unwrap();
        assert!(db.authenticate("c.teste", "123456").is_none());
        assert!(db.authenticate("c.teste", "nova-senha").is_some());
        db.set_user_active(colab.id, false).unwrap();
        assert!(db.authenticate("c.teste", "nova-senha").is_none());
        assert!(db.get_users_by_company(1).iter().all(|u| u.id != colab.id));
        assert!(db.get_users_by_company_with(1, true).iter().any(|u| u.id == colab.id && !u.is_active), "desativado aparece para reativar");
        assert!(db.set_user_active(999_999, true).is_err());
    }
}

#[cfg(test)]
mod logs_tests {
    use super::Database;
    #[test]
    fn logs_paginados_do_mais_novo_ao_mais_antigo() {
        let path = std::env::temp_dir().join(format!("esfera_logs_pagina_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let outra = db.create_company("Outra", 5).unwrap();
        for i in 0..5 { db.add_log(outra.id, "info", "Teste", &format!("evento {}", i)).unwrap(); }
        db.add_log(1, "info", "Teste", "empresa 1").unwrap();
        let messages = |logs: Vec<super::AuditLog>| logs.into_iter().map(|l| l.message).collect::<Vec<_>>();
        let first = db.get_logs_page(outra.id, 2, None);
        let last_id = first[1].id;
        assert_eq!(messages(first), ["evento 4", "evento 3"]);
        assert_eq!(messages(db.get_logs_page(outra.id, 2, Some(last_id))), ["evento 2", "evento 1"]);
        assert_eq!(db.get_logs_page(outra.id, 5000, None).len(), 5, "teto de 1000 e só a empresa pedida");
        assert_eq!(db.get_logs_page(outra.id, 0, None).len(), 1);
    }

    #[test]
    fn empresa_criada_com_limite_de_usuarios() {
        let path = std::env::temp_dir().join(format!("esfera_empresa_limite_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let created = db.create_company_with_user_limit("Com Limite", 3, 25).unwrap();
        let saved = db.get_company_by_id(created.id).unwrap();
        assert_eq!((saved.name.as_str(), saved.device_limit, saved.user_limit), ("Com Limite", 3, 25));
        assert_eq!(db.get_company_by_id(db.create_company("Padrão", 2).unwrap().id).unwrap().user_limit, 10);
    }
}

#[cfg(test)]
mod linha_do_aparelho_tests {
    use super::*;

    fn db(nome: &str) -> Database {
        let path = std::env::temp_dir().join(format!("esfera_linha_{}_{}.db", nome, std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId) VALUES('linha1','Teste',1)", []).unwrap();
        db
    }

    #[test]
    fn aparelho_sem_chip_ganha_uma_linha_propria_e_sempre_a_mesma() {
        let db = db("sem_chip");
        let device = db.get_all_devices().into_iter().find(|d| d.serial == "linha1").unwrap();
        let first = db.get_chips(device.id);
        assert_eq!(first.len(), 1);
        assert_eq!((first[0].status.as_str(), first[0].restricted_until.is_none()), ("livre", true));
        assert_eq!(db.get_chips(device.id)[0].id, first[0].id);
    }

    #[test]
    fn aparelho_com_varios_chips_antigos_usa_um_so() {
        let db = db("varios");
        let device = db.get_all_devices().into_iter().find(|d| d.serial == "linha1").unwrap();
        db.add_chip(device.id, "11999990001", "A").unwrap();
        let newest = db.add_chip(device.id, "11999990002", "B").unwrap();
        let chips = db.get_chips(device.id);
        assert_eq!(chips.len(), 1);
        assert_eq!(chips[0].id, newest);
    }

    #[test]
    fn linha_nova_ja_tem_o_limite_cheio_sem_aquecimento() {
        let db = db("aquecido");
        let device = db.get_all_devices().into_iter().find(|d| d.serial == "linha1").unwrap();
        let chip = db.get_chips(device.id).remove(0);
        // 15 tentativas espalhadas no dia (fora da última hora): antes travava no 1º dia.
        for i in 0..15 {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(?1,1,1,?2,'enviado',?3)",
                params![chip.id, format!("1199{:06}", i), sql_utc(chrono::Utc::now() - chrono::TimeDelta::minutes(61 + i))]).unwrap();
        }
        let (hora, dia, espera) = chip_limit_at(&db.conn(), &chip, chrono::Utc::now()).unwrap();
        assert_eq!((hora, dia), (30, 180));
        // Pode falhar só perto da meia-noite local (tentativas do dia anterior não contam).
        assert_eq!(espera, 0);
    }
}

#[cfg(test)]
mod freio_retomada_tests {
    use super::*;

    #[test]
    fn retomar_zera_o_freio_e_so_falhas_novas_voltam_a_travar() {
        let path = std::env::temp_dir().join(format!("esfera_freio_retomada_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let chip = Chip { id: 1, device_id: 1, phone_number: "".into(), chip_name: "".into(), status: "livre".into(), restricted_until: None, created_at: "2020-01-01 00:00:00".into() };
        let add = |n: usize, outcome: &str| for i in 0..n {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(1,1,1,?1,?2,datetime('now','-2 days'))",
                params![format!("1198{:03}{:04}", n, i), outcome]).unwrap();
        };
        add(6, "falhou");
        add(14, "enviado");
        assert!(db.reserve_chip_attempt(&chip, 1, 1, "11999990000", false).unwrap_err().contains("Freio automático"));
        // O operador revisou e retomou: as tentativas antigas saem da conta.
        db.reset_chip_brake(1).unwrap();
        let id = db.reserve_chip_attempt(&chip, 1, 1, "11999990000", false).unwrap();
        db.finish_chip_attempt(id, true).unwrap();
        // Falhas novas demais voltam a acionar o freio.
        db.conn().execute("DELETE FROM ESF_ChipCooldown", []).unwrap();
        for i in 0..20 {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(1,1,1,?1,?2,datetime('now','-2 days'))",
                params![format!("1197{:06}", i), if i < 5 { "falhou" } else { "enviado" }]).unwrap();
        }
        assert!(db.reserve_chip_attempt(&chip, 1, 1, "11999990000", false).unwrap_err().contains("Freio automático"));
    }
}

#[cfg(test)]
mod freio_descanso_tests {
    use super::*;

    /// Horário local do PC (o dia do freio conta pelo relógio local, como o limite diário do chip).
    fn local(s: &str) -> chrono::DateTime<chrono::Utc> {
        use chrono::TimeZone;
        chrono::Local.from_local_datetime(&chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap())
            .earliest().unwrap().with_timezone(&chrono::Utc)
    }

    fn banco(nome: &str) -> (std::path::PathBuf, Database) {
        let path = std::env::temp_dir().join(format!("esfera_{}_{}.db", nome, std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        (path, db)
    }

    #[test]
    fn descanso_escala_30_60_120_min_e_depois_fora_ate_amanha() {
        let (_, db) = banco("freio_escala");
        let min = |m: i64| chrono::TimeDelta::minutes(m);
        let t = local("2026-11-18 09:00:00");
        assert_eq!(db.start_chip_brake_rest_at(7, t).unwrap(), BrakeRest { count: 1, seconds: 30 * 60 }, "1ª vez do dia: 30 min");
        // Outra campanha no mesmo aparelho aciona durante o descanso: não conta de novo, devolve o que falta.
        assert_eq!(db.start_chip_brake_rest_at(7, t + min(10)).unwrap(), BrakeRest { count: 1, seconds: 20 * 60 });
        assert_eq!(db.chip_brake_rest_at(7, t + min(10)).unwrap(), Some(BrakeRest { count: 1, seconds: 20 * 60 }));
        let t2 = t + min(31);
        assert_eq!(db.chip_brake_rest_at(7, t2).unwrap(), None, "descanso acabou");
        assert_eq!(db.start_chip_brake_rest_at(7, t2).unwrap(), BrakeRest { count: 2, seconds: 60 * 60 }, "2ª vez: 60 min");
        let t3 = t2 + min(61);
        assert_eq!(db.chip_brake_rest_at(7, t3).unwrap(), None);
        assert_eq!(db.start_chip_brake_rest_at(7, t3).unwrap(), BrakeRest { count: 3, seconds: 120 * 60 }, "3ª vez: 120 min");
        let t4 = t3 + min(121);
        assert_eq!(db.chip_brake_rest_at(7, t4).unwrap(), None);
        // 4ª vez: fora até o dia seguinte (meia-noite local).
        let meia_noite = local("2026-11-19 00:00:00");
        assert_eq!(db.start_chip_brake_rest_at(7, t4).unwrap(), BrakeRest { count: 4, seconds: (meia_noite - t4).num_seconds() as u64 });
        assert_eq!(db.chip_brake_rest_at(7, meia_noite - chrono::TimeDelta::seconds(1)).unwrap(), Some(BrakeRest { count: 4, seconds: 1 }));
        // No dia seguinte o aparelho volta e a contagem recomeça; cada chip conta o seu.
        let amanha = local("2026-11-19 09:00:00");
        assert_eq!(db.chip_brake_rest_at(7, meia_noite).unwrap(), None);
        assert_eq!(db.start_chip_brake_rest_at(7, amanha).unwrap(), BrakeRest { count: 1, seconds: 30 * 60 });
        assert_eq!(db.start_chip_brake_rest_at(8, amanha).unwrap(), BrakeRest { count: 1, seconds: 30 * 60 });
    }

    #[test]
    fn fim_do_descanso_zera_o_freio_uma_vez_so() {
        let (_, db) = banco("freio_fim_descanso");
        let chip = Chip { id: 1, device_id: 1, phone_number: "".into(), chip_name: "".into(), status: "livre".into(), restricted_until: None, created_at: "2020-01-01 00:00:00".into() };
        for i in 0..20 {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(1,1,1,?1,?2,datetime('now','-2 days'))",
                params![format!("1196{:06}", i), if i < 5 { "falhou" } else { "enviado" }]).unwrap();
        }
        assert!(db.reserve_chip_attempt(&chip, 1, 1, "11999990000", false).unwrap_err().starts_with("Freio automático"));
        let agora = chrono::Utc::now();
        assert_eq!(db.start_chip_brake_rest_at(1, agora).unwrap().count, 1);
        // Durante o descanso o freio continua valendo.
        assert!(db.chip_brake_rest_at(1, agora + chrono::TimeDelta::minutes(29)).unwrap().is_some());
        assert!(db.reserve_chip_attempt(&chip, 1, 1, "11999990000", false).unwrap_err().starts_with("Freio automático"));
        // Acabou o descanso: o freio zera sozinho e o chip volta a enviar.
        assert_eq!(db.chip_brake_rest_at(1, agora + chrono::TimeDelta::minutes(31)).unwrap(), None);
        let id = db.reserve_chip_attempt(&chip, 1, 1, "11999990000", false).unwrap();
        db.finish_chip_attempt(id, false).unwrap();
        // Conferir de novo não zera outra vez: a falha nova continua na conta do freio.
        assert_eq!(db.chip_brake_rest_at(1, agora + chrono::TimeDelta::minutes(32)).unwrap(), None);
        let after: i64 = db.conn().query_row("SELECT AfterAttemptId FROM ESF_ChipBrakeReset WHERE ChipId=1", [], |r| r.get(0)).unwrap();
        assert_eq!(after, id - 1, "o freio foi zerado antes da tentativa nova, uma vez só");
    }

    #[test]
    fn descanso_vale_depois_de_reiniciar_e_de_iniciar_ou_retomar() {
        let (path, db) = banco("freio_reinicio");
        let t = local("2026-11-18 10:00:00");
        assert_eq!(db.start_chip_brake_rest_at(3, t).unwrap(), BrakeRest { count: 1, seconds: 30 * 60 });
        drop(db);
        // App reiniciado: o descanso continua e a vez do dia não se perde.
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        assert_eq!(db.chip_brake_rest_at(3, t + chrono::TimeDelta::minutes(1)).unwrap(), Some(BrakeRest { count: 1, seconds: 29 * 60 }));
        // Iniciar/Retomar (de qualquer campanha com o aparelho) zera o freio, mas o descanso vale até o prazo.
        db.reset_chip_brake(3).unwrap();
        assert_eq!(db.chip_brake_rest_at(3, t + chrono::TimeDelta::minutes(2)).unwrap(), Some(BrakeRest { count: 1, seconds: 28 * 60 }));
        assert_eq!(db.chip_brake_rest_at(3, t + chrono::TimeDelta::minutes(31)).unwrap(), None);
        assert_eq!(db.start_chip_brake_rest_at(3, t + chrono::TimeDelta::minutes(31)).unwrap(), BrakeRest { count: 2, seconds: 60 * 60 });
    }

    #[test]
    fn reserva_depois_do_descanso_ja_encontra_o_freio_zerado() {
        let (_, db) = banco("freio_reserva_vencida");
        let chip = Chip { id: 1, device_id: 1, phone_number: "".into(), chip_name: "".into(), status: "livre".into(), restricted_until: None, created_at: "2020-01-01 00:00:00".into() };
        for i in 0..20 {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(1,1,1,?1,?2,datetime('now','-2 days'))",
                params![format!("1194{:06}", i), if i < 5 { "falhou" } else { "enviado" }]).unwrap();
        }
        assert!(db.reserve_manual_attempt(&chip, 1, "11999990000").unwrap_err().starts_with("Freio automático"));
        // Descanso que já acabou sem nenhuma campanha conferir a fila (ex.: a campanha concluiu pelos outros
        // aparelhos): a própria reserva encerra o descanso vencido e zera o freio, também no envio manual.
        db.start_chip_brake_rest_at(1, chrono::Utc::now() - chrono::TimeDelta::minutes(31)).unwrap();
        assert!(db.reserve_manual_attempt(&chip, 1, "11999990000").is_ok());
    }
}

#[cfg(test)]
mod relatorio_envios_tests {
    use super::*;

    #[test]
    fn relatorio_tem_numero_nome_cnpj_e_mensagem_so_dos_enviados() {
        let path = std::env::temp_dir().join(format!("esfera_relatorio_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status) VALUES('C','Oi',1,'paused')", []).unwrap();
        let campaign: i32 = db.conn().query_row("SELECT max(CampaignId) FROM ESF_Campaign", [], |r| r.get(0)).unwrap();
        db.import_contacts_with_documents(campaign, vec![
            ("Ana".into(), "11999990001".into(), "12.345.678/0001-90".into()),
            ("Bia".into(), "11999990002".into(), "".into()),
        ]).unwrap();
        // Reimportar somando (a fila pendente volta sem documento) não perde o CNPJ já lido.
        db.import_contacts(campaign, vec![("Ana".into(), "11999990001".into()), ("Bia".into(), "11999990002".into())]).unwrap();
        let ana = db.get_contacts(campaign).into_iter().find(|c| c.phone == "11999990001").unwrap();
        db.complete_send_now("11999990001", campaign, ana.id).unwrap();
        db.set_sent_message(ana.id, "Oi Ana, tudo bem?\n\nCorpo.").unwrap();
        let rows = db.sent_report(campaign).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].name.as_str(), rows[0].phone.as_str(), rows[0].document.as_str(), rows[0].message.as_str()),
            ("Ana", "11999990001", "12.345.678/0001-90", "Oi Ana, tudo bem?\n\nCorpo."));
        assert!(rows[0].sent_at.is_some());
        assert_eq!((rows[0].situation.as_str(), rows[0].refused_at.is_none()), ("Enviado", true));
    }

    #[test]
    fn relatorio_separa_enviados_de_quem_recusou() {
        let path = std::env::temp_dir().join(format!("esfera_relatorio_recusa_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status) VALUES('C','Oi',1,'paused')", []).unwrap();
        let campaign: i32 = db.conn().query_row("SELECT max(CampaignId) FROM ESF_Campaign", [], |r| r.get(0)).unwrap();
        // Carla já tinha pedido SAIR antes: entra como descadastrada e não recebe nada.
        db.add_opt_out(1, "11999990003", "SAIR").unwrap();
        db.import_contacts(campaign, vec![("Ana".into(), "11999990001".into()), ("Bia".into(), "5511999990002".into()), ("Carla".into(), "11999990003".into())]).unwrap();
        for c in db.get_contacts(campaign).into_iter().filter(|c| c.status == "pending") {
            db.complete_send_now(&c.phone, campaign, c.id).unwrap();
            db.set_sent_message(c.id, &format!("Oi {}", c.contact_name)).unwrap();
        }
        // Bia recebeu e respondeu SAIR depois (o número vem em outro formato).
        db.add_opt_out(1, "(11) 99999-0002", "SAIR").unwrap();
        let rows = db.sent_report(campaign).unwrap();
        let get = |name: &str| rows.iter().find(|r| r.name == name).unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(get("Ana").situation, "Enviado");
        assert_eq!((get("Bia").situation.as_str(), get("Bia").message.as_str()), ("Recusou (pediu SAIR)", "Oi Bia"));
        assert!(get("Bia").refused_at.is_some());
        assert_eq!((get("Carla").situation.as_str(), get("Carla").message.as_str()), ("Recusou antes do envio", ""));
    }
}

#[cfg(test)]
mod teto_por_envios_tests {
    use super::*;

    #[test]
    fn teto_da_rede_conta_envios_e_nao_tentativas_que_falharam() {
        let path = std::env::temp_dir().join(format!("esfera_teto_envios_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.set_network_limits(4, 100).unwrap();
        let add = |outcome: &str, extra: i64| {
            db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(1,1,1,'1199999999',?1,datetime('now','-10 minutes'))", params![outcome]).unwrap();
            let id = db.conn().last_insert_rowid();
            if extra > 0 {
                db.conn().execute("INSERT INTO ESF_NetworkExtra(AttemptId,Extra,CreatedAt) VALUES(?1,?2,datetime('now','-10 minutes'))", params![id, extra]).unwrap();
            }
        };
        // Muitas falhas (com as partes que não saíram) não ocupam o teto.
        for _ in 0..10 { add("falhou", 3); }
        assert_eq!(db.network_limit_wait().unwrap(), 0);
        // Um envio de 4 partes enche o teto de 4 por hora.
        add("enviado", 3);
        assert!(db.network_limit_wait().unwrap() > 0);
        let status = db.network_status(None).unwrap();
        assert_eq!(status.attempts_last_hour, 4);
    }

    #[test]
    fn envio_em_andamento_ocupa_o_teto_ate_terminar() {
        let path = std::env::temp_dir().join(format!("esfera_teto_andamento_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.set_network_limits(1, 100).unwrap();
        db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits) VALUES(1,1,1,'1199999999')", []).unwrap();
        let id = db.conn().last_insert_rowid();
        // Outro aparelho não pode passar do teto enquanto este envio está saindo.
        assert!(db.network_limit_wait().unwrap() > 0);
        // Falhou: a vaga volta.
        db.finish_chip_attempt(id, false).unwrap();
        assert_eq!(db.network_limit_wait().unwrap(), 0);
    }
}

// ============================================================
// Histórico do WhatsApp do disparo -> Konfiansa (registro de prova)
// ============================================================

/// Mensagem da Evolution guardada para o histórico (só de contatos disparados pelo Esfera).
#[derive(Debug, Clone, PartialEq)]
pub struct WaMessageRow {
    pub msg_id: String,
    pub ts: i64,
    pub phone_key: String,
    pub phone: String,
    pub from_me: bool,
    pub push_name: String,
    pub text: String,
    pub campaign_id: i32,
    /// Número do WhatsApp de disparo que trocou a mensagem ('' = desconhecido).
    pub owner: String,
}

/// Uma conversa enviada (ou a enviar) ao Konfiansa e o que aconteceu com ela.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KonfiansaHistoryRow {
    pub history_id: i64,
    pub phone_key: String,
    pub phone: String,
    pub campaign_id: i32,
    /// "silencio" (1 h sem mensagens) ou "recusa" (pediu SAIR).
    pub motivo: String,
    pub first_ts: i64,
    pub last_ts: i64,
    pub mensagens: i64,
    pub texto: String,
    /// pendente | gravado | erro | sem_processo
    pub status: String,
    /// "CodProcesso#CodHistorico" separados por ";".
    pub processos: String,
    pub erro: String,
    pub tentativas: i64,
    pub created_at: String,
    pub gravado_em: Option<String>,
    /// Histórico externo formal ('' = não gravar) e o tipo dele no Konfiansa.
    pub texto_externo: String,
    pub tipo_externo: i32,
}

/// Envio confirmado do disparo e o aparelho/WhatsApp que enviou (histórico do disparo no Konfiansa).
#[derive(Debug, Clone, PartialEq)]
pub struct SentDispatch {
    pub contact_id: i64,
    pub campaign_id: i32,
    pub phone: String,
    pub sent_ts: i64,
    pub message: String,
    pub name: String,
    /// rowid do ESF_Device que enviou (0 = desconhecido: conversa só com o envio).
    pub device_id: i64,
    pub package: String,
    pub user: i64,
    /// Número do chip que enviou ('' = desconhecido).
    pub origem: String,
}

/// Contato já disparado: campanha mais recente, nome, telefone e primeiro envio (unix).
#[derive(Debug, Clone, PartialEq)]
pub struct DispatchedContact {
    pub campaign_id: i32,
    pub name: String,
    pub phone: String,
    pub first_sent_ts: i64,
}

const KONFIANSA_HISTORY_COLS: &str = "HistoryId,PhoneKey,Phone,CampaignId,Motivo,FirstTs,LastTs,Mensagens,Texto,Status,Processos,Erro,Tentativas,CreatedAt,GravadoEm,TextoExterno,TipoExterno";

impl Database {
    pub fn evo_cursor(&self) -> Option<i64> {
        self.conn().query_row("SELECT LastTs FROM ESF_EvoCursor WHERE Id=1", [], |r| r.get(0)).ok()
    }

    pub fn set_evo_cursor(&self, ts: i64) -> Result<(), String> {
        self.conn().execute("INSERT INTO ESF_EvoCursor(Id,LastTs) VALUES(1,?1) ON CONFLICT(Id) DO UPDATE SET LastTs=excluded.LastTs", params![ts])
            .map(|_| ()).map_err(|e| e.to_string())
    }

    /// Contatos que o Esfera de fato enviou, pela chave do telefone (DDD + 8 dígitos).
    pub fn dispatched_contacts(&self) -> Result<std::collections::HashMap<String, DispatchedContact>, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT CampaignId, ContactName, Phone, CAST(strftime('%s', SentAt) AS INTEGER) FROM ESF_Contact
             WHERE ExcluidoEm IS NULL AND SentAt IS NOT NULL AND Status IN ('sent','replied','partial','incomplete') ORDER BY SentAt").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, i32>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, i64>(3)?)))
            .map_err(|e| e.to_string())?;
        let mut map: std::collections::HashMap<String, DispatchedContact> = std::collections::HashMap::new();
        for row in rows {
            let (campaign_id, name, phone, ts) = row.map_err(|e| e.to_string())?;
            let key = Self::opt_out_key(&phone);
            if key.len() < 10 { continue; }
            // Ordenado por envio: vale a campanha mais recente; o primeiro envio é o mais antigo.
            let first = map.get(&key).map(|c| c.first_sent_ts).unwrap_or(ts);
            map.insert(key, DispatchedContact { campaign_id, name, phone, first_sent_ts: first.min(ts) });
        }
        Ok(map)
    }

    /// Guarda as mensagens (a mesma mensagem nunca entra duas vezes). Devolve quantas eram novas.
    pub fn store_wa_messages(&self, msgs: &[WaMessageRow]) -> Result<usize, String> {
        let conn = self.conn();
        let mut n = 0;
        for m in msgs {
            n += conn.execute(
                "INSERT OR IGNORE INTO ESF_WaMessage(MsgId,Ts,PhoneKey,Phone,FromMe,PushName,Text,CampaignId,Owner) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                params![m.msg_id, m.ts, m.phone_key, m.phone, m.from_me, m.push_name, m.text, m.campaign_id, m.owner]).map_err(|e| e.to_string())?;
        }
        Ok(n)
    }

    /// Conversas com mensagens ainda fora de um histórico: (chave, telefone, campanha, 1ª, última, quantidade).
    pub fn open_wa_conversations(&self) -> Result<Vec<(String, String, i32, i64, i64, i64)>, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT PhoneKey, max(Phone), max(CampaignId), min(Ts), max(Ts), count(*) FROM ESF_WaMessage
             WHERE HistoryId IS NULL GROUP BY PhoneKey").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))).map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>>>().map_err(|e| e.to_string())
    }

    /// O número pediu SAIR depois de `since_ts` (unix)?
    pub fn opted_out_since(&self, phone_key: &str, since_ts: i64) -> bool {
        self.conn().query_row(
            "SELECT 1 FROM ESF_OptOut WHERE PhoneDigits=?1 AND CAST(strftime('%s', CreatedAt) AS INTEGER) >= ?2 LIMIT 1",
            params![phone_key, since_ts], |_| Ok(())).is_ok()
    }

    pub fn open_wa_messages(&self, phone_key: &str) -> Result<Vec<WaMessageRow>, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT MsgId,Ts,PhoneKey,Phone,FromMe,PushName,Text,CampaignId,Owner FROM ESF_WaMessage
             WHERE PhoneKey=?1 AND HistoryId IS NULL ORDER BY Ts, MsgId").map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![phone_key], |r| Ok(WaMessageRow {
            msg_id: r.get(0)?, ts: r.get(1)?, phone_key: r.get(2)?, phone: r.get(3)?, from_me: r.get(4)?,
            push_name: r.get(5)?, text: r.get(6)?, campaign_id: r.get(7)?, owner: r.get(8)?,
        })).map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>>>().map_err(|e| e.to_string())
    }

    /// Fecha a conversa num histórico pendente e liga a ele exatamente estas mensagens.
    pub fn create_konfiansa_history(&self, msgs: &[WaMessageRow], motivo: &str, texto: &str) -> Result<i64, String> {
        self.create_konfiansa_history_full(msgs, motivo, texto, "", 0)
    }

    /// Como `create_konfiansa_history`, com o histórico externo formal junto.
    pub fn create_konfiansa_history_full(&self, msgs: &[WaMessageRow], motivo: &str, texto: &str, texto_externo: &str, tipo_externo: i32) -> Result<i64, String> {
        let first = msgs.first().ok_or("conversa sem mensagens")?;
        let last = msgs.last().unwrap();
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE").map_err(|e| e.to_string())?;
        let result = (|| -> Result<i64> {
            conn.execute(
                "INSERT INTO ESF_KonfiansaHistory(PhoneKey,Phone,CampaignId,Motivo,FirstTs,LastTs,Mensagens,Texto,TextoExterno,TipoExterno) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![first.phone_key, first.phone, last.campaign_id, motivo, first.ts, last.ts, msgs.len() as i64, texto, texto_externo, tipo_externo])?;
            let id = conn.last_insert_rowid();
            for m in msgs {
                conn.execute("UPDATE ESF_WaMessage SET HistoryId=?1 WHERE MsgId=?2 AND HistoryId IS NULL", params![id, m.msg_id])?;
            }
            Ok(id)
        })();
        match result {
            Ok(id) => { conn.execute_batch("COMMIT").map_err(|e| e.to_string())?; Ok(id) }
            Err(e) => { let _ = conn.execute_batch("ROLLBACK"); Err(e.to_string()) }
        }
    }

    fn konfiansa_history_rows(&self, sql: &str, params: &[&dyn rusqlite::ToSql]) -> Result<Vec<KonfiansaHistoryRow>, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare(sql).map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params, |r| Ok(KonfiansaHistoryRow {
            history_id: r.get(0)?, phone_key: r.get(1)?, phone: r.get(2)?, campaign_id: r.get(3)?, motivo: r.get(4)?,
            first_ts: r.get(5)?, last_ts: r.get(6)?, mensagens: r.get(7)?, texto: r.get(8)?, status: r.get(9)?,
            processos: r.get(10)?, erro: r.get(11)?, tentativas: r.get(12)?, created_at: r.get(13)?, gravado_em: r.get(14)?,
            texto_externo: r.get(15)?, tipo_externo: r.get(16)?,
        })).map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>>>().map_err(|e| e.to_string())
    }

    /// Históricos a gravar agora: pendentes e erros cuja nova tentativa já venceu.
    pub fn konfiansa_histories_due(&self) -> Result<Vec<KonfiansaHistoryRow>, String> {
        self.konfiansa_history_rows(&format!(
            "SELECT {} FROM ESF_KonfiansaHistory WHERE Status IN ('pendente','erro') AND Tentativas < 20
             AND (ProximaTentativa IS NULL OR ProximaTentativa <= datetime('now')) ORDER BY HistoryId LIMIT 20", KONFIANSA_HISTORY_COLS), &[])
    }

    pub fn list_konfiansa_histories(&self, limit: i64) -> Result<Vec<KonfiansaHistoryRow>, String> {
        self.konfiansa_history_rows(&format!("SELECT {} FROM ESF_KonfiansaHistory ORDER BY HistoryId DESC LIMIT ?1", KONFIANSA_HISTORY_COLS), &[&limit])
    }

    /// Resultado da gravação. Erro volta a tentar com espera crescente (2, 4, 8... até 60 min).
    pub fn finish_konfiansa_history(&self, id: i64, status: &str, processos: &str, erro: &str) -> Result<(), String> {
        let erro: String = erro.chars().take(1000).collect();
        let sql = if status == "erro" {
            "UPDATE ESF_KonfiansaHistory SET Status=?2, Processos=?3, Erro=?4, Tentativas=Tentativas+1,
               ProximaTentativa=datetime('now', '+' || min(60, 2 << min(Tentativas, 5)) || ' minutes') WHERE HistoryId=?1"
        } else {
            "UPDATE ESF_KonfiansaHistory SET Status=?2, Processos=?3, Erro=?4, Tentativas=Tentativas+1, ProximaTentativa=NULL,
               GravadoEm=CASE WHEN ?2='gravado' THEN datetime('now') ELSE GravadoEm END WHERE HistoryId=?1"
        };
        self.conn().execute(sql, params![id, status, processos, erro]).map(|_| ()).map_err(|e| e.to_string())
    }

    pub fn campaign_konfiansa_credor(&self, campaign_id: i32) -> i32 {
        self.conn().query_row("SELECT KonfiansaCredor FROM ESF_Campaign WHERE CampaignId=?1", params![campaign_id], |r| r.get(0)).unwrap_or(0)
    }

    pub fn set_campaign_konfiansa_credor(&self, campaign_id: i32, credor: i32) -> Result<(), String> {
        self.conn().execute("UPDATE ESF_Campaign SET KonfiansaCredor=?2 WHERE CampaignId=?1", params![campaign_id, credor])
            .map(|_| ()).map_err(|e| e.to_string())
    }

    /// Telefones já enviados da campanha (amostra para descobrir o credor no Konfiansa).
    pub fn campaign_sent_phones(&self, campaign_id: i32, limit: i64) -> Vec<String> {
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare("SELECT Phone FROM ESF_Contact WHERE CampaignId=?1 AND ExcluidoEm IS NULL AND Status IN ('sent','replied','partial','incomplete') ORDER BY SentAt DESC LIMIT ?2") else { return vec![]; };
        stmt.query_map(params![campaign_id, limit], |r| r.get::<_, String>(0)).map(|rows| rows.filter_map(|r| r.ok()).collect()).unwrap_or_default()
    }

    /// Disparos confirmados (sent/replied) enviados entre `desde` (UTC, como SentAt) e `ate_ts` (unix),
    /// com o aparelho e o WhatsApp que enviaram (para ler as respostas só daquela conversa).
    /// Envio incerto (partial) fica de fora.
    pub fn sent_dispatches_between(&self, desde: &str, ate_ts: i64) -> Result<Vec<SentDispatch>, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT ContactId, CampaignId, Phone, CAST(strftime('%s', SentAt) AS INTEGER), COALESCE(SentMessage,''), COALESCE(ContactName,'') FROM ESF_Contact
             WHERE ExcluidoEm IS NULL AND SentAt IS NOT NULL AND Status IN ('sent','replied') AND SentAt >= ?1
               AND CAST(strftime('%s', SentAt) AS INTEGER) <= ?2 ORDER BY SentAt, ContactId").map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![desde, ate_ts], |r| Ok(SentDispatch {
            contact_id: r.get(0)?, campaign_id: r.get(1)?, phone: r.get(2)?, sent_ts: r.get(3)?, message: r.get(4)?, name: r.get(5)?,
            device_id: 0, package: String::new(), user: 0, origem: String::new(),
        })).map_err(|e| e.to_string())?;
        let mut out = rows.collect::<Result<Vec<_>>>().map_err(|e| e.to_string())?;
        let mut origem = conn.prepare(
            "SELECT a.SourceDeviceId, a.SourcePackage, a.SourceUser, COALESCE(NULLIF(a.SourceNumber,''), c.PhoneNumber, '')
             FROM ESF_ChipAttempt a LEFT JOIN ESF_Chip c ON c.ChipId=a.ChipId
             WHERE a.CampaignId=?1 AND a.PhoneDigits=?2 AND a.Outcome='enviado' AND a.SourceDeviceId IS NOT NULL
             ORDER BY a.AttemptId DESC LIMIT 1").map_err(|e| e.to_string())?;
        for e in out.iter_mut() {
            let key = Self::opt_out_key(&e.phone);
            if let Ok((dev, pkg, user, num)) = origem.query_row(params![e.campaign_id, key], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, String>(3)?))) {
                e.device_id = dev;
                e.package = pkg;
                e.user = user;
                e.origem = num;
            }
        }
        Ok(out)
    }

    /// Respostas capturadas no aparelho `device_id`, no WhatsApp (pacote e usuário Android) que
    /// enviou, SÓ do telefone `phone_key`, a partir de `since_ts` (unix): (EventId, unix, chave, texto, tipo).
    pub fn device_replies(&self, device_id: i64, package: &str, user: i64, phone_key: &str, since_ts: i64) -> Result<Vec<(String, i64, String, String, String)>, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT EventId, CAST(strftime('%s', ReceivedAt) AS INTEGER), PhoneDigits, Text, Kind FROM ESF_ReplyInbound
             WHERE DeviceId=?1 AND Package=?2 AND User=?3 AND PhoneDigits=?4 AND CAST(strftime('%s', ReceivedAt) AS INTEGER) >= ?5
             ORDER BY ReceivedAt, EventId").map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![device_id, package, user, phone_key, since_ts], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>>>().map_err(|e| e.to_string())
    }

    fn ensure_audio_transcript_table(&self) -> Result<(), String> {
        self.conn().execute_batch(
            "CREATE TABLE IF NOT EXISTS ESF_AudioTranscript (EventId TEXT PRIMARY KEY, Texto TEXT NOT NULL,
               Fonte TEXT NOT NULL DEFAULT '', CreatedAt TEXT NOT NULL DEFAULT (datetime('now')))").map_err(|e| e.to_string())
    }

    /// Transcrições já feitas das notas de voz (EventId da resposta capturada -> texto).
    pub fn audio_transcripts(&self, event_ids: &[String]) -> Result<std::collections::HashMap<String, String>, String> {
        self.ensure_audio_transcript_table()?;
        let conn = self.conn();
        let mut out = std::collections::HashMap::new();
        let mut stmt = conn.prepare("SELECT Texto FROM ESF_AudioTranscript WHERE EventId=?1").map_err(|e| e.to_string())?;
        for id in event_ids {
            if let Ok(t) = stmt.query_row(params![id], |r| r.get::<_, String>(0)) { out.insert(id.clone(), t); }
        }
        Ok(out)
    }

    /// Guarda a transcrição de uma nota de voz (uma vez só por EventId).
    pub fn save_audio_transcript(&self, event_id: &str, texto: &str, fonte: &str) -> Result<(), String> {
        self.ensure_audio_transcript_table()?;
        self.conn().execute("INSERT OR IGNORE INTO ESF_AudioTranscript(EventId,Texto,Fonte) VALUES(?1,?2,?3)", params![event_id, texto, fonte])
            .map(|_| ()).map_err(|e| e.to_string())
    }

    /// Notas de voz (de qualquer contato) recebidas no mesmo WhatsApp do aparelho a até `janela_s` do horário:
    /// (chave do telefone, unix), em ordem de chegada.
    pub fn voice_replies_near(&self, device_id: i64, package: &str, user: i64, ts: i64, janela_s: i64) -> Vec<(String, i64)> {
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare(
            "SELECT PhoneDigits, CAST(strftime('%s', ReceivedAt) AS INTEGER) FROM ESF_ReplyInbound WHERE DeviceId=?1 AND Package=?2 AND User=?3
               AND lower(Text) LIKE '%mensagem de voz%' AND abs(CAST(strftime('%s', ReceivedAt) AS INTEGER) - ?4) <= ?5 ORDER BY ReceivedAt, EventId")
            else { return vec![] };
        stmt.query_map(params![device_id, package, user, ts, janela_s], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))
            .map(|rows| rows.filter_map(|r| r.ok()).collect()).unwrap_or_default()
    }

    /// Endereço ADB do aparelho (rowid do ESF_Device).
    pub fn device_serial(&self, device_id: i64) -> Option<String> {
        self.conn().query_row("SELECT COALESCE(NULLIF(CurrentAdbAddress,''), AdbDeviceId) FROM ESF_Device WHERE rowid=?1",
            params![device_id], |r| r.get::<_, Option<String>>(0)).ok().flatten().filter(|s| !s.trim().is_empty())
    }

    /// (PhoneKey, CampaignId) que já têm histórico do Konfiansa (de conversa ou de disparo).
    pub fn konfiansa_history_keys(&self) -> Result<std::collections::HashSet<(String, i32)>, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT PhoneKey, CampaignId FROM ESF_KonfiansaHistory").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i32>(1)?))).map_err(|e| e.to_string())?;
        rows.collect::<Result<std::collections::HashSet<_>>>().map_err(|e| e.to_string())
    }

    /// Números nossos (chips, número de retorno, WhatsApp de disparo da Evolution e origens dos envios),
    /// pela chave do telefone: histórico nunca cita um deles como telefone do devedor.
    pub fn team_phone_keys(&self) -> std::collections::HashSet<String> {
        let conn = self.conn();
        let mut out = std::collections::HashSet::new();
        for sql in [
            "SELECT PhoneNumber FROM ESF_Chip WHERE PhoneNumber<>''",
            "SELECT ReturnNumber FROM ESF_Campaign WHERE ReturnNumber<>''",
            "SELECT DISTINCT Owner FROM ESF_WaMessage WHERE Owner<>''",
            "SELECT DISTINCT SourceNumber FROM ESF_ChipAttempt WHERE SourceNumber<>''",
        ] {
            let Ok(mut stmt) = conn.prepare(sql) else { continue };
            let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) else { continue };
            for n in rows.flatten() {
                // ReturnNumber pode ser lista ("*" = qualquer): vale cada número com dígitos suficientes.
                for parte in n.split(|c: char| matches!(c, ',' | ';' | ' ' | '|')) {
                    let key = Self::opt_out_key(parte);
                    if key.len() >= 10 { out.insert(key); }
                }
            }
        }
        out
    }

    /// Histórico pendente de um disparo, uma vez só por (telefone, campanha). None = já existia.
    pub fn create_dispatch_history(&self, phone_key: &str, phone: &str, campaign_id: i32, sent_ts: i64, texto: &str, texto_externo: &str, tipo_externo: i32) -> Result<Option<i64>, String> {
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE").map_err(|e| e.to_string())?;
        let result = (|| -> Result<Option<i64>> {
            let existe: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM ESF_KonfiansaHistory WHERE PhoneKey=?1 AND CampaignId=?2)",
                params![phone_key, campaign_id], |r| r.get(0))?;
            if existe { return Ok(None); }
            conn.execute(
                "INSERT INTO ESF_KonfiansaHistory(PhoneKey,Phone,CampaignId,Motivo,FirstTs,LastTs,Mensagens,Texto,TextoExterno,TipoExterno) VALUES(?1,?2,?3,'disparo',?4,?4,0,?5,?6,?7)",
                params![phone_key, phone, campaign_id, sent_ts, texto, texto_externo, tipo_externo])?;
            Ok(Some(conn.last_insert_rowid()))
        })();
        match result {
            Ok(id) => { conn.execute_batch("COMMIT").map_err(|e| e.to_string())?; Ok(id) }
            Err(e) => { let _ = conn.execute_batch("ROLLBACK"); Err(e.to_string()) }
        }
    }

    /// Linha do tempo local de um devedor (aba Central): envios do disparo, SAIR/descadastro,
    /// respostas no WhatsApp do disparo e históricos do Konfiansa. Busca por telefone (chave do
    /// descadastro: sem DDI e sem 9º dígito) e/ou documento (CPF/CNPJ, só dígitos). `company`
    /// None = todas as empresas (master). Mais novo primeiro, no máximo `limit`.
    pub fn central_devedor_eventos(&self, phone_key: Option<&str>, document: Option<&str>, company: Option<i32>, limit: usize) -> Result<Vec<CentralEventoLocal>, String> {
        let digits = |s: &str| -> String { s.chars().filter(|c| c.is_ascii_digit()).collect() };
        let doc = document.map(digits).filter(|d| d.len() == 11 || d.len() == 14).unwrap_or_default();
        let key = phone_key.map(Self::opt_out_key).filter(|k| k.len() >= 10).unwrap_or_default();
        if doc.is_empty() && key.is_empty() { return Ok(Vec::new()); }
        let tail = if key.len() >= 8 { key[key.len() - 8..].to_string() } else { String::new() };
        let conn = self.conn();
        let mut out = Vec::new();
        let mut keys: Vec<String> = if key.is_empty() { Vec::new() } else { vec![key.clone()] };

        // 1) Contatos das campanhas (o LIKE só pré-filtra; a chave confere no Rust).
        let mut stmt = conn.prepare(
            "SELECT c.Phone, coalesce(c.Document,''), c.Status, CAST(strftime('%s', coalesce(c.SentAt, c.CreatedAt)) AS INTEGER),
                    coalesce(c.SentMessage,''), coalesce(k.CampaignName,''), c.SentAt IS NOT NULL
             FROM ESF_Contact c LEFT JOIN ESF_Campaign k ON k.CampaignId=c.CampaignId
             WHERE c.ExcluidoEm IS NULL AND (?3 IS NULL OR k.CompanyId=?3)
               AND ((?1<>'' AND replace(replace(replace(replace(replace(replace(c.Phone,' ',''),'-',''),'(',''),')',''),'+',''),'.','') LIKE '%' || ?1)
                 OR (?2<>'' AND replace(replace(replace(replace(coalesce(c.Document,''),'.',''),'-',''),'/',''),' ','')=?2))
             ORDER BY c.ContactId DESC LIMIT 1000").map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![tail, doc, company], |r| Ok((
            r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?, r.get::<_, Option<i64>>(3)?,
            r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, bool>(6)?,
        ))).map_err(|e| e.to_string())?;
        for row in rows {
            let (phone, document, status, ts, message, campaign, sent) = row.map_err(|e| e.to_string())?;
            let pkey = Self::opt_out_key(&phone);
            let by_phone = !key.is_empty() && pkey == key;
            let by_doc = !doc.is_empty() && digits(&document) == doc;
            if !by_phone && !by_doc { continue; }
            if by_doc && pkey.len() >= 10 && !keys.contains(&pkey) { keys.push(pkey); }
            let campanha = if campaign.is_empty() { "campanha".to_string() } else { format!("campanha \"{}\"", campaign) };
            let (titulo, detalhe) = match status.as_str() {
                "sent" | "replied" if sent => ("Mensagem do disparo enviada".to_string(),
                    format!("Para {} ({}). {}", phone, campanha, central_resumo(&message, 200)).trim().to_string()),
                // Item 223 (09/12): sequência cortada nunca aparece como enviada.
                "incomplete" if sent => ("Disparo incompleto: falta parte da mensagem (reenviar o restante)".to_string(),
                    format!("Para {} ({}).", phone, campanha)),
                "partial" if sent => ("Disparo com envio incerto (conferir a conversa)".to_string(),
                    format!("Para {} ({}).", phone, campanha)),
                "failed" => ("Envio do disparo falhou".to_string(), format!("Para {} ({}).", phone, campanha)),
                "opt_out" => ("Disparo não enviado: já tinha pedido SAIR".to_string(), format!("Para {} ({}).", phone, campanha)),
                _ => continue,
            };
            out.push(CentralEventoLocal { ts: ts.unwrap_or(0), origem: "disparo", titulo, detalhe });
        }
        drop(stmt);

        for k in &keys {
            // 2) Descadastro (SAIR) da empresa e a origem de cada pedido.
            let mut stmt = conn.prepare("SELECT Reason, CAST(strftime('%s', CreatedAt) AS INTEGER) FROM ESF_OptOut WHERE PhoneDigits=?1 AND (?2 IS NULL OR CompanyId=?2)").map_err(|e| e.to_string())?;
            let rows = stmt.query_map(params![k, company], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<i64>>(1)?))).map_err(|e| e.to_string())?;
            for row in rows {
                let (reason, ts) = row.map_err(|e| e.to_string())?;
                out.push(CentralEventoLocal { ts: ts.unwrap_or(0), origem: "disparo", titulo: "Descadastrado (não recebe mais disparo)".into(),
                    detalhe: if reason.trim().is_empty() { "Pediu SAIR.".into() } else { central_resumo(&reason, 200) } });
            }
            drop(stmt);
            let mut stmt = conn.prepare("SELECT Source, Reason, CAST(strftime('%s', RecordedAt) AS INTEGER) FROM ESF_OptOutEvent WHERE PhoneDigits=?1 AND (?2 IS NULL OR CompanyId=?2) ORDER BY RecordedAt DESC LIMIT 50").map_err(|e| e.to_string())?;
            let rows = stmt.query_map(params![k, company], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<i64>>(2)?))).map_err(|e| e.to_string())?;
            for row in rows {
                let (source, reason, ts) = row.map_err(|e| e.to_string())?;
                let titulo = if source.trim().is_empty() { "Pedido de SAIR recebido".to_string() } else { format!("Pedido de SAIR recebido ({})", source.trim()) };
                out.push(CentralEventoLocal { ts: ts.unwrap_or(0), origem: "disparo", titulo, detalhe: central_resumo(&reason, 200) });
            }
            drop(stmt);

            // 3) Respostas no WhatsApp do disparo (Evolution), já guardadas para o Konfiansa.
            let mut stmt = conn.prepare(
                "SELECT m.Ts, m.Text FROM ESF_WaMessage m LEFT JOIN ESF_Campaign k ON k.CampaignId=m.CampaignId
                 WHERE m.PhoneKey=?1 AND m.FromMe=0 AND (?2 IS NULL OR k.CompanyId=?2) ORDER BY m.Ts DESC LIMIT 100").map_err(|e| e.to_string())?;
            let rows = stmt.query_map(params![k, company], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))).map_err(|e| e.to_string())?;
            for row in rows {
                let (ts, text) = row.map_err(|e| e.to_string())?;
                out.push(CentralEventoLocal { ts, origem: "disparo", titulo: "Respondeu no WhatsApp do disparo".into(), detalhe: central_resumo(&text, 200) });
            }
            drop(stmt);

            // 4) Históricos do Konfiansa (registro de prova).
            let mut stmt = conn.prepare(
                "SELECT h.Motivo, h.Mensagens, h.Status, h.Processos, h.Erro, CAST(strftime('%s', coalesce(h.GravadoEm, h.CreatedAt)) AS INTEGER)
                 FROM ESF_KonfiansaHistory h LEFT JOIN ESF_Campaign k ON k.CampaignId=h.CampaignId
                 WHERE h.PhoneKey=?1 AND (?2 IS NULL OR k.CompanyId=?2) ORDER BY h.HistoryId DESC LIMIT 50").map_err(|e| e.to_string())?;
            let rows = stmt.query_map(params![k, company], |r| Ok((
                r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, String>(4)?, r.get::<_, Option<i64>>(5)?,
            ))).map_err(|e| e.to_string())?;
            for row in rows {
                let (motivo, mensagens, status, processos, erro, ts) = row.map_err(|e| e.to_string())?;
                let conversa = format!("Conversa com {} mensagem(ns){}.", mensagens, if motivo == "recusa" { ", após pedir SAIR" } else { "" });
                let (titulo, detalhe) = match status.as_str() {
                    "gravado" => ("Histórico gravado no Konfiansa", format!("{} Processo(s): {}.", conversa, processos.replace(';', ", "))),
                    "sem_processo" => ("Histórico não gravado: sem processo no Konfiansa", conversa),
                    "erro" => ("Histórico com erro no Konfiansa", format!("{} {}", conversa, central_resumo(&erro, 160))),
                    _ => ("Histórico aguardando gravação no Konfiansa", conversa),
                };
                out.push(CentralEventoLocal { ts: ts.unwrap_or(0), origem: "konfiansa_hist", titulo: titulo.into(), detalhe });
            }
        }
        out.sort_by(|a, b| b.ts.cmp(&a.ts));
        out.truncate(limit);
        Ok(out)
    }
}

/// Evento local da linha do tempo do devedor (a tela recebe `quando` em ISO).
#[derive(Debug, Clone, PartialEq)]
pub struct CentralEventoLocal {
    pub ts: i64,
    pub origem: &'static str,
    pub titulo: String,
    pub detalhe: String,
}

/// Uma linha, no máximo `max` caracteres (com "…").
pub fn central_resumo(s: &str, max: usize) -> String {
    let linha = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if linha.chars().count() <= max { linha } else { format!("{}…", linha.chars().take(max).collect::<String>()) }
}

#[cfg(test)]
mod historico_konfiansa_db_tests {
    use super::*;

    fn msg(id: &str, ts: i64, from_me: bool, text: &str) -> WaMessageRow {
        WaMessageRow { msg_id: id.into(), ts, phone_key: "1191703561".into(), phone: "5511991703561".into(), from_me,
            push_name: if from_me { "Realess".into() } else { "Mel".into() }, text: text.into(), campaign_id: 16, owner: String::new() }
    }

    #[test]
    fn mensagens_sem_duplicar_e_historico_com_prova() {
        let path = std::env::temp_dir().join(format!("esfera_hist_konf_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        assert_eq!(db.store_wa_messages(&[msg("a", 100, true, "Oi"), msg("b", 160, false, "Olá")]).unwrap(), 2);
        assert_eq!(db.store_wa_messages(&[msg("a", 100, true, "Oi")]).unwrap(), 0);
        let open = db.open_wa_conversations().unwrap();
        assert_eq!(open.len(), 1);
        assert_eq!((open[0].3, open[0].4, open[0].5), (100, 160, 2));
        let msgs = db.open_wa_messages("1191703561").unwrap();
        let id = db.create_konfiansa_history(&msgs, "silencio", "texto").unwrap();
        assert!(db.open_wa_conversations().unwrap().is_empty());
        assert_eq!(db.konfiansa_histories_due().unwrap().len(), 1);
        db.finish_konfiansa_history(id, "erro", "", "Konfiansa fora do ar").unwrap();
        // Erro espera a próxima tentativa; não volta na hora.
        assert!(db.konfiansa_histories_due().unwrap().is_empty());
        db.finish_konfiansa_history(id, "gravado", "2600064762#6", "").unwrap();
        let row = &db.list_konfiansa_histories(10).unwrap()[0];
        assert_eq!((row.status.as_str(), row.processos.as_str(), row.tentativas), ("gravado", "2600064762#6", 2));
        assert!(row.gravado_em.is_some());
        // Mensagem nova depois do histórico abre outra conversa.
        db.store_wa_messages(&[msg("c", 9000, false, "Ok")]).unwrap();
        assert_eq!(db.open_wa_messages("1191703561").unwrap().len(), 1);
    }

    #[test]
    fn disparo_vira_historico_uma_vez_so_e_so_envio_confirmado_desde_o_corte() {
        let path = std::env::temp_dir().join(format!("esfera_hist_disparo_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        {
            let conn = db.conn();
            for (fone, status, quando) in [
                ("+5521999990001", "sent", "2026-11-27 14:00:00"),
                ("+5521999990002", "partial", "2026-11-27 14:01:00"),   // envio incerto: fora
                ("+5521999990003", "failed", "2026-11-27 14:02:00"),    // falhou: fora
                ("+5521999990004", "sent", "2026-11-25 14:00:00"),      // antes do corte: fora
                ("+5521999990005", "replied", "2026-11-27 15:00:00"),
            ] {
                conn.execute("INSERT INTO ESF_Contact(CampaignId,ContactName,Phone,Status,SentAt,SentMessage) VALUES(22,'X',?1,?2,?3,'Oi')",
                    params![fone, status, quando]).unwrap();
            }
            conn.execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,SourceNumber,SourceDeviceId,SourcePackage,SourceUser) VALUES(1,1,22,'2199990001','enviado','5547996271722',7,'com.whatsapp.w4b',0)", []).unwrap();
            // Respostas no aparelho 7: só a do mesmo telefone, no mesmo WhatsApp, depois do envio entra.
            for (ev, fone, quando, pacote) in [
                ("r1", "2199990001", "2026-11-27 14:03:00", "com.whatsapp.w4b"),
                ("r2", "2199990009", "2026-11-27 14:04:00", "com.whatsapp.w4b"),  // outro devedor
                ("r3", "2199990001", "2026-11-27 14:05:00", "com.whatsapp"),      // outro WhatsApp do aparelho
                ("r4", "2199990001", "2026-11-27 13:00:00", "com.whatsapp.w4b"),  // antes do envio
            ] {
                conn.execute("INSERT INTO ESF_ReplyInbound(EventId,DeviceId,PhoneDigits,ReceivedAt,Text,Package,User,Kind) VALUES(?1,7,?2,?3,'Quem fala?',?4,0,'text')",
                    params![ev, fone, quando, pacote]).unwrap();
            }
        }
        let ate = chrono::NaiveDate::from_ymd_opt(2026, 11, 28).unwrap().and_hms_opt(0, 0, 0).unwrap().and_utc().timestamp();
        let envios = db.sent_dispatches_between("2026-11-26 00:00:00", ate).unwrap();
        let fones: Vec<&str> = envios.iter().map(|e| e.phone.as_str()).collect();
        assert_eq!(fones, vec!["+5521999990001", "+5521999990005"]);
        let e = &envios[0];
        assert_eq!((e.device_id, e.package.as_str(), e.user, e.origem.as_str(), e.message.as_str()), (7, "com.whatsapp.w4b", 0, "5547996271722", "Oi"));
        assert_eq!(envios[1].device_id, 0, "sem tentativa registrada: aparelho desconhecido");
        let r = db.device_replies(e.device_id, &e.package, e.user, &Database::opt_out_key(&e.phone), e.sent_ts - 60).unwrap();
        assert_eq!(r.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), vec!["r1"]);
        // Transcrição da nota de voz: guardada uma vez só por EventId.
        assert!(db.audio_transcripts(&["v1".into()]).unwrap().is_empty());
        db.save_audio_transcript("v1", "Olha, como eu verifiquei", "veritas+midia").unwrap();
        db.save_audio_transcript("v1", "outro texto", "adb").unwrap();
        assert_eq!(db.audio_transcripts(&["v1".into(), "v2".into()]).unwrap().get("v1").map(String::as_str), Some("Olha, como eu verifiquei"));
        // Notas de voz perto do horário no mesmo WhatsApp (de qualquer contato) — prova do arquivo.
        {
            let conn = db.conn();
            for (ev, fone, quando) in [("n1", "2199990001", "2026-11-27 14:10:00"), ("n2", "2199990009", "2026-11-27 14:14:00"), ("n3", "2199990001", "2026-11-27 18:00:00")] {
                conn.execute("INSERT INTO ESF_ReplyInbound(EventId,DeviceId,PhoneDigits,ReceivedAt,Text,Package,User,Kind) VALUES(?1,7,?2,?3,'\u{1F3A4} Mensagem de voz (0:08)','com.whatsapp.w4b',0,'media')",
                    params![ev, fone, quando]).unwrap();
            }
        }
        let t = chrono::NaiveDate::from_ymd_opt(2026, 11, 27).unwrap().and_hms_opt(14, 10, 0).unwrap().and_utc().timestamp();
        let perto = db.voice_replies_near(7, "com.whatsapp.w4b", 0, t, 600);
        assert_eq!(perto.iter().map(|x| x.0.as_str()).collect::<Vec<_>>(), vec!["2199990001", "2199990009"], "a do outro devedor 4 min depois aparece");
        assert_eq!(db.voice_replies_near(7, "com.whatsapp.w4b", 0, t + 4 * 3600 - 600, 600).len(), 1);
        assert!(db.team_phone_keys().contains(&Database::opt_out_key("5547996271722")));
        let key = Database::opt_out_key("+5521999990001");
        assert!(db.create_dispatch_history(&key, "+5521999990001", 22, 1, "interno", "externo", 63).unwrap().is_some());
        assert!(db.create_dispatch_history(&key, "+5521999990001", 22, 1, "interno", "externo", 63).unwrap().is_none(), "nunca duplica");
        assert!(db.konfiansa_history_keys().unwrap().contains(&(key, 22)));
        let row = &db.konfiansa_histories_due().unwrap()[0];
        assert_eq!((row.motivo.as_str(), row.mensagens, row.status.as_str()), ("disparo", 0, "pendente"));
    }

    #[test]
    fn contatos_disparados_pela_chave_do_telefone() {
        let path = std::env::temp_dir().join(format!("esfera_hist_disp_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status) VALUES('C','Oi',1,'running')", []).unwrap();
        let c: i32 = db.conn().query_row("SELECT max(CampaignId) FROM ESF_Campaign", [], |r| r.get(0)).unwrap();
        db.import_contacts(c, vec![("Ana".into(), "+5511991703561".into()), ("Bia".into(), "+5511999990002".into())]).unwrap();
        let ana = db.get_contacts(c).into_iter().find(|x| x.contact_name == "Ana").unwrap();
        db.complete_send_now(&ana.phone, c, ana.id).unwrap();
        let map = db.dispatched_contacts().unwrap();
        assert_eq!(map.len(), 1);
        assert_eq!(map["1191703561"].name, "Ana");
        db.add_opt_out(1, "11991703561", "SAIR").unwrap();
        assert!(db.opted_out_since("1191703561", 0));
        assert!(!db.opted_out_since("1191703561", i64::MAX));
        db.set_campaign_konfiansa_credor(c, 598).unwrap();
        assert_eq!(db.campaign_konfiansa_credor(c), 598);
    }

    #[test]
    fn linha_do_tempo_do_devedor_por_telefone_e_documento() {
        let path = std::env::temp_dir().join(format!("esfera_central_dev_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status) VALUES('Cobra','Oi',1,'running')", []).unwrap();
        let c: i32 = db.conn().query_row("SELECT max(CampaignId) FROM ESF_Campaign", [], |r| r.get(0)).unwrap();
        db.import_contacts_with_documents(c, vec![
            ("Ana".into(), "(11) 99170-3561".into(), "12.345.678/0001-99".into()),
            ("Bia".into(), "+5511999990002".into(), "".into()),
        ]).unwrap();
        let ana = db.get_contacts(c).into_iter().find(|x| x.contact_name == "Ana").unwrap();
        db.complete_send_now(&ana.phone, c, ana.id).unwrap();
        db.set_sent_message(ana.id, "Olá Ana,\n tudo bem?").unwrap();
        db.add_opt_out(1, "11991703561", "SAIR").unwrap();
        db.store_wa_messages(&[msg("r1", 2_000_000_000, false, "SAIR")]).unwrap();
        let msgs = db.open_wa_messages("1191703561").unwrap();
        let h = db.create_konfiansa_history(&msgs, "recusa", "texto").unwrap();
        db.finish_konfiansa_history(h, "gravado", "1#2", "").unwrap();

        // Telefone com 55 e 9º dígito acha o mesmo devedor.
        let ev = db.central_devedor_eventos(Some("5511991703561"), None, None, 200).unwrap();
        let titulos: Vec<&str> = ev.iter().map(|e| e.titulo.as_str()).collect();
        assert!(titulos.contains(&"Mensagem do disparo enviada"));
        assert!(titulos.contains(&"Descadastrado (não recebe mais disparo)"));
        assert!(titulos.contains(&"Respondeu no WhatsApp do disparo"));
        assert!(titulos.contains(&"Histórico gravado no Konfiansa"));
        assert!(ev.windows(2).all(|w| w[0].ts >= w[1].ts));
        assert!(ev.iter().any(|e| e.detalhe.contains("Olá Ana, tudo bem?")));
        assert!(ev.iter().all(|e| !e.detalhe.contains("Bia")));
        // Sem 9º dígito e sem 55 também.
        assert_eq!(db.central_devedor_eventos(Some("1191703561"), None, None, 200).unwrap().len(), ev.len());
        // CNPJ acha o contato e, pelo telefone dele, o resto.
        assert_eq!(db.central_devedor_eventos(None, Some("12345678000199"), None, 200).unwrap().len(), ev.len());
        // Outra empresa não vê.
        assert!(db.central_devedor_eventos(Some("11991703561"), None, Some(2), 200).unwrap().is_empty());
        assert!(db.central_devedor_eventos(Some("123"), None, None, 200).unwrap().is_empty());
        assert_eq!(central_resumo("a\n  b", 10), "a b");
        assert_eq!(central_resumo("abcdef", 3), "abc…");
    }
}

#[cfg(test)]
mod veritas_campaign_tests {
    use super::*;

    fn fixture(name: &str) -> Database {
        let path = std::env::temp_dir().join(format!("esfera_veritas_{}_{}.db", name, std::process::id()));
        let _ = std::fs::remove_file(&path);
        Database::init(path.to_string_lossy().as_ref()).unwrap()
    }

    #[test]
    fn campaign_return_number_and_attempt_snapshot_have_disabled_defaults() {
        let db = fixture("migration");
        let campaign_columns: Vec<String> = db.conn().prepare("PRAGMA table_info(ESF_Campaign)").unwrap()
            .query_map([], |r| r.get(1)).unwrap().map(Result::unwrap).collect();
        assert!(campaign_columns.contains(&"ReturnNumber".to_string()));
        let attempt_columns: Vec<String> = db.conn().prepare("PRAGMA table_info(ESF_ChipAttempt)").unwrap()
            .query_map([], |r| r.get(1)).unwrap().map(Result::unwrap).collect();
        assert!(attempt_columns.contains(&"SourceNumber".to_string()));
        assert!(attempt_columns.contains(&"SourceDeviceId".to_string()));
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId) VALUES('Legacy','Oi',1)", []).unwrap();
        assert_eq!(db.get_campaigns(1)[0].return_number, "");
        assert!(db.veritas_dispatch_snapshot().unwrap().vinculos.is_empty());
    }
    fn sending_fixture(name: &str) -> (Database, Chip, i32) {
        let db = fixture(name);
        db.conn().execute("INSERT INTO ESF_Company(CompanyId,CompanyName) VALUES(2,'Outra')", []).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId) VALUES('veritas-usb','Teste',1,'veritas-device')", []).unwrap();
        let device = db.get_all_devices().into_iter().find(|d| d.serial == "veritas-usb").unwrap();
        let chip_id = db.add_chip(device.id, "11999990001", "Teste").unwrap();
        let chip = db.get_chips(device.id).into_iter().find(|c| c.id == chip_id).unwrap();
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status,SelectedDevices,ReturnNumber) VALUES('Teste','Oi',1,'running','[\"veritas-device\"]','5511999990001')", []).unwrap();
        let id = db.conn().last_insert_rowid() as i32;
        (db, chip, id)
    }

    fn sent_contact(db: &Database, campaign: i32, phone: &str) {
        db.conn().execute("INSERT INTO ESF_Contact(CampaignId,Phone,Status,SentAt) VALUES(?1,?2,'sent','2026-09-01 10:00:00')", params![campaign,phone]).unwrap();
    }

    fn sent_attempt(db: &Database, chip: &Chip, campaign: i32, phone: &str, source: &str) -> i64 {
        db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,SourceNumber,Purpose,Outcome,CreatedAt) VALUES(?1,1,?2,?3,?4,'campaign','enviado','2026-09-01 09:59:00')", params![chip.id,campaign,Database::opt_out_key(phone),source]).unwrap();
        db.conn().last_insert_rowid()
    }

    fn second_device(db: &Database, campaign: i32) -> Chip {
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId) VALUES('segundo-usb','Segundo',1,'segundo-device')", []).unwrap();
        let device = db.get_all_devices().into_iter().find(|d| d.serial == "segundo-usb").unwrap();
        let id = db.add_chip(device.id, "47996834632", "Segundo").unwrap();
        db.conn().execute("UPDATE ESF_Campaign SET SelectedDevices='[\"veritas-device\",\"segundo-device\"]' WHERE CampaignId=?1", params![campaign]).unwrap();
        db.get_chips(device.id).into_iter().find(|c| c.id == id).unwrap()
    }

    #[test]
    fn return_selection_validates_modes_company_devices_and_ninth_digit() {
        let (db, chip, id) = sending_fixture("validation");
        let mut c = db.get_campaigns(1).into_iter().find(|c| c.id == id).unwrap();
        for number in ["", "*", "5511999990001", "551199990001"] {
            c.return_number = number.into();
            assert!(db.validate_campaign_return_number(&c).is_ok(), "{}", number);
        }
        db.conn().execute("UPDATE ESF_Chip SET PhoneNumber='1199990001' WHERE ChipId=?1", params![chip.id]).unwrap();
        c.return_number = "5511999990001".into();
        assert!(db.validate_campaign_return_number(&c).is_ok());
        c.device_ids = vec!["veritas-usb".into()];
        assert!(db.validate_campaign_return_number(&c).is_ok());
        for number in ["+5511999990001", "11999990001", "5501999990001", "5511999990002"] {
            c.return_number = number.into();
            assert!(db.validate_campaign_return_number(&c).is_err(), "{}", number);
        }
        c.return_number = "*".into();
        c.device_ids.clear();
        assert!(db.validate_campaign_return_number(&c).is_err());
        c.return_number = "5511999990001".into();
        c.device_ids = vec!["outro".into()];
        assert!(db.validate_campaign_return_number(&c).is_err());
        c.device_ids = vec!["veritas-device".into()];
        c.company_id = 2;
        assert!(db.create_campaign(&c).is_err());
        c.return_number.clear();
        assert!(db.validate_campaign_return_number(&c).is_ok());
    }

    #[test]
    fn all_devices_exports_two_origins_and_specific_number_filters_with_or_without_nine() {
        let (db, chip, id) = sending_fixture("two_origins");
        let other = second_device(&db, id);
        sent_contact(&db, id, "11988880001");
        sent_contact(&db, id, "47988880002");
        sent_attempt(&db, &chip, id, "11988880001", "5511999990001");
        let attempt = sent_attempt(&db, &other, id, "47988880002", "5547996834632");
        db.conn().execute("UPDATE ESF_Campaign SET ReturnNumber='*' WHERE CampaignId=?1", params![id]).unwrap();
        let snapshot = db.veritas_dispatch_snapshot().unwrap();
        assert_eq!(snapshot.schema, 2);
        assert_eq!(snapshot.empresas, vec![1,2]);
        assert!(snapshot.telefones.is_empty());
        assert_eq!(snapshot.vinculos.iter().map(|v| v.numero_disparo.as_str()).collect::<Vec<_>>(), vec!["5511999990001", "5547996834632"]);
        db.conn().execute("UPDATE ESF_Campaign SET ReturnNumber='554796834632' WHERE CampaignId=?1", params![id]).unwrap();
        let links = db.veritas_dispatch_snapshot().unwrap().vinculos;
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].numero_disparo, "5547996834632");
        assert_eq!(links[0].telefone, "5547988880002");
        db.conn().execute("UPDATE ESF_ChipAttempt SET SourceNumber='554796834632' WHERE AttemptId=?1", params![attempt]).unwrap();
        db.conn().execute("UPDATE ESF_Campaign SET ReturnNumber='5547996834632' WHERE CampaignId=?1", params![id]).unwrap();
        assert_eq!(db.veritas_dispatch_snapshot().unwrap().vinculos[0].numero_disparo, "554796834632");
    }

    #[test]
    fn source_number_precedes_current_chip_and_chip_fills_empty_source() {
        let (db, chip, id) = sending_fixture("origin_priority");
        sent_contact(&db, id, "11988880001");
        let attempt = sent_attempt(&db, &chip, id, "11988880001", "+55 (11) 99999-0001");
        db.conn().execute("UPDATE ESF_Chip SET PhoneNumber='47996834632' WHERE ChipId=?1", params![chip.id]).unwrap();
        assert_eq!(db.veritas_dispatch_snapshot().unwrap().vinculos[0].numero_disparo, "5511999990001");
        db.conn().execute("UPDATE ESF_ChipAttempt SET SourceNumber='' WHERE AttemptId=?1", params![attempt]).unwrap();
        db.conn().execute("UPDATE ESF_Campaign SET ReturnNumber='*' WHERE CampaignId=?1", params![id]).unwrap();
        assert_eq!(db.veritas_dispatch_snapshot().unwrap().vinculos[0].numero_disparo, "5547996834632");
        db.conn().execute("UPDATE ESF_ChipAttempt SET SourceNumber='invalido' WHERE AttemptId=?1", params![attempt]).unwrap();
        assert!(db.veritas_dispatch_snapshot().unwrap().vinculos.is_empty());
    }

    #[test]
    fn single_selected_device_uses_latest_chip_by_either_identity_in_same_company() {
        let (db, chip, id) = sending_fixture("legacy_device");
        sent_contact(&db, id, "11988880001");
        db.add_chip(chip.device_id, "47996834632", "Atual").unwrap();
        for selected in ["[\"veritas-usb\"]", "[\"veritas-device\"]"] {
            db.conn().execute("UPDATE ESF_Campaign SET ReturnNumber='*',SelectedDevices=?2 WHERE CampaignId=?1", params![id,selected]).unwrap();
            let links = db.veritas_dispatch_snapshot().unwrap().vinculos;
            assert_eq!(links.len(), 1);
            assert_eq!(links[0].numero_disparo, "5547996834632");
            assert_eq!(links[0].enviado_em, 1788256800);
        }
        db.conn().execute("UPDATE ESF_Device SET CompanyId=2 WHERE rowid=?1", params![chip.device_id]).unwrap();
        assert!(db.veritas_dispatch_snapshot().unwrap().vinculos.is_empty());
    }

    #[test]
    fn two_selected_devices_without_attempt_have_no_link() {
        let (db, _chip, id) = sending_fixture("ambiguous_legacy");
        second_device(&db, id);
        sent_contact(&db, id, "11988880001");
        db.conn().execute("UPDATE ESF_Campaign SET ReturnNumber='*' WHERE CampaignId=?1", params![id]).unwrap();
        assert!(db.veritas_dispatch_snapshot().unwrap().vinculos.is_empty());
    }

    #[test]
    fn attempt_without_chip_number_falls_back_to_single_campaign_device() {
        let (db, chip, id) = sending_fixture("attempt_fallback");
        sent_contact(&db, id, "11988880001");
        let attempt = sent_attempt(&db, &chip, id, "11988880001", "");
        db.conn().execute("UPDATE ESF_ChipAttempt SET ChipId=-1 WHERE AttemptId=?1", params![attempt]).unwrap();
        let links = db.veritas_dispatch_snapshot().unwrap().vinculos;
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].enviado_em, 1788256740);
    }

    #[test]
    fn sixty_day_old_contact_uses_attempt_start_without_completion_in_any_campaign_status() {
        let (db, chip, id) = sending_fixture("old_start");
        sent_contact(&db, id, "11988880001");
        let attempt = sent_attempt(&db, &chip, id, "11988880001", "5511999990001");
        db.conn().execute("UPDATE ESF_Contact SET SentAt=datetime('now','-60 days') WHERE CampaignId=?1", params![id]).unwrap();
        db.conn().execute("UPDATE ESF_ChipAttempt SET CreatedAt=datetime('now','-60 days','-5 minutes'),CompletedAt=datetime('now','-60 days') WHERE AttemptId=?1", params![attempt]).unwrap();
        let start: i64 = db.conn().query_row("SELECT CAST(strftime('%s',CreatedAt) AS INTEGER) FROM ESF_ChipAttempt WHERE AttemptId=?1", params![attempt], |r| r.get(0)).unwrap();
        for status in ["draft", "running", "paused", "completed", "stopped", "outro"] {
            db.set_campaign_status(id, status).unwrap();
            let links = db.veritas_dispatch_snapshot().unwrap().vinculos;
            assert_eq!(links.len(), 1, "{}", status);
            assert_eq!(links[0].enviado_em, start);
        }
        db.conn().execute("UPDATE ESF_ChipAttempt SET CompletedAt=NULL WHERE AttemptId=?1", params![attempt]).unwrap();
        assert_eq!(db.veritas_dispatch_snapshot().unwrap().vinculos[0].enviado_em, start);
    }

    #[test]
    fn latest_success_matches_contact_key_and_ignores_other_purposes_and_campaigns() {
        let (db, chip, id) = sending_fixture("latest_success");
        sent_contact(&db, id, "+55 (11) 98888-0001");
        db.conn().execute("UPDATE ESF_Campaign SET ReturnNumber='*' WHERE CampaignId=?1", params![id]).unwrap();
        sent_attempt(&db, &chip, id, "11988880001", "5511999990001");
        let latest = sent_attempt(&db, &chip, id, "11988880001", "5547996834632");
        db.conn().execute("UPDATE ESF_ChipAttempt SET CreatedAt='2026-09-01 10:01:00' WHERE AttemptId=?1", params![latest]).unwrap();
        for (purpose, outcome, campaign) in [("manual", "enviado", id), ("confirmation", "enviado", id), ("campaign", "falhou", id), ("campaign", "enviado", id+1)] {
            let ignored = sent_attempt(&db, &chip, id, "11988880001", "5511999990002");
            db.conn().execute("UPDATE ESF_ChipAttempt SET Purpose=?2,Outcome=?3,CampaignId=?4,CreatedAt='2026-09-02 10:00:00' WHERE AttemptId=?1", params![ignored,purpose,outcome,campaign]).unwrap();
        }
        let links = db.veritas_dispatch_snapshot().unwrap().vinculos;
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].numero_disparo, "5547996834632");
        assert_eq!(links[0].enviado_em, 1788256860);
    }

    #[test]
    fn only_sent_active_contacts_and_campaigns_export_but_all_companies_remain() {
        let (db, chip, id) = sending_fixture("eligibility");
        sent_contact(&db, id, "11988880001");
        sent_attempt(&db, &chip, id, "11988880001", "5511999990001");
        for status in ["sent", "replied", "partial", "incomplete"] {
            db.conn().execute("UPDATE ESF_Contact SET Status=?2 WHERE CampaignId=?1", params![id,status]).unwrap();
            assert_eq!(db.veritas_dispatch_snapshot().unwrap().vinculos.len(), 1);
        }
        for update in ["UPDATE ESF_Contact SET Status='pending'", "UPDATE ESF_Contact SET SentAt=NULL", "UPDATE ESF_Contact SET ExcluidoEm=datetime('now')", "UPDATE ESF_Campaign SET ReturnNumber=''", "UPDATE ESF_Campaign SET ExcluidoEm=datetime('now')", "UPDATE ESF_Company SET IsActive=0 WHERE CompanyId=1"] {
            db.conn().execute(update, []).unwrap();
            let snapshot = db.veritas_dispatch_snapshot().unwrap();
            assert!(snapshot.vinculos.is_empty(), "{}", update);
            assert_eq!(snapshot.empresas, vec![1,2]);
            db.conn().execute_batch("UPDATE ESF_Contact SET Status='sent',SentAt='2026-09-01 10:00:00',ExcluidoEm=NULL; UPDATE ESF_Campaign SET ReturnNumber='5511999990001',ExcluidoEm=NULL; UPDATE ESF_Company SET IsActive=1;").unwrap();
        }
    }

    #[test]
    fn invalid_phones_are_skipped_and_identical_links_are_deduplicated() {
        let (db, chip, id) = sending_fixture("invalid_duplicates");
        for phone in ["11988880001", "+55 (11) 98888-0001", "01988880002", "123"] {
            sent_contact(&db, id, phone);
        }
        sent_attempt(&db, &chip, id, "11988880001", "5511999990001");
        let links = db.veritas_dispatch_snapshot().unwrap().vinculos;
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].telefone, "5511988880001");
        for raw in ["5501999990001", "01999990001", "+55 (01) 99999-0001", "550199990001"] {
            assert_eq!(normalize_brazil_phone(raw), None);
        }
    }

    #[test]
    fn snapshot_keeps_only_fifty_thousand_most_recent_unique_links() {
        let (db, _chip, id) = sending_fixture("limit");
        let conn = db.conn();
        let tx = conn.unchecked_transaction().unwrap();
        for n in 0..50_002 {
            tx.execute("INSERT INTO ESF_Contact(CampaignId,Phone,Status,SentAt) VALUES(?1,?2,'sent',datetime('2026-09-01',?3))", params![id,format!("551198{:07}", n),format!("+{} seconds", n)]).unwrap();
        }
        tx.commit().unwrap();
        drop(conn);
        let links = db.veritas_dispatch_snapshot().unwrap().vinculos;
        assert_eq!(links.len(), 50_000);
        assert!(!links.iter().any(|v| v.telefone == "5511980000000" || v.telefone == "5511980000001"));
        assert!(links.iter().any(|v| v.telefone == "5511980050001"));
        assert!(links.windows(2).all(|w| w[0] < w[1]));
    }
}

// ------------------------------------------------------------------
// "WhatsApp retorno": respostas ao disparo -> negociador / grupo da equipe -> Konfiansa
// ------------------------------------------------------------------

/// Uma resposta do devedor a um disparo de campanha com retorno ligado.
#[derive(Debug, Clone, PartialEq)]
pub struct ReturnReply {
    pub company_id: i32,
    pub campaign_id: i32,
    pub phone_key: String,
    pub phone: String,
    /// "celular" (notificação do aparelho ADB) ou "evolution".
    pub channel: String,
    pub device_id: i64,
    /// Número que fez o disparo (o número do retorno).
    pub source: String,
    /// Horário UTC "AAAA-MM-DD HH:MM:SS".
    pub received_at: String,
    pub text: String,
}

/// Um caso de retorno e o que já foi feito com ele.
#[derive(Debug, Clone, PartialEq)]
pub struct ReturnCase {
    pub case_id: i64,
    pub company_id: i32,
    pub campaign_id: i32,
    pub phone_key: String,
    pub phone: String,
    pub channel: String,
    pub source: String,
    pub first_reply_at: String,
    pub last_reply_at: String,
    /// JSON: [["AAAA-MM-DD HH:MM:SS","texto"], ...] (UTC).
    pub conversa: String,
    /// aguardando | enviando | encaminhado | gravado | sair | sem_processo | revisar | sem_destino | incerto
    pub status: String,
    pub destino: String,
    pub pessoa: String,
    pub processos: String,
    pub mensagem: String,
    pub interno: String,
    pub externo: String,
    pub gravados: String,
    pub erro: String,
}

const RETURN_CASE_COLS: &str = "CaseId,CompanyId,CampaignId,PhoneKey,Phone,Channel,SourceNumber,FirstReplyAt,LastReplyAt,Conversa,Status,Destino,Pessoa,Processos,Mensagem,Interno,Externo,Gravados,Erro";

fn return_case_row(r: &rusqlite::Row) -> rusqlite::Result<ReturnCase> {
    Ok(ReturnCase {
        case_id: r.get(0)?, company_id: r.get(1)?, campaign_id: r.get(2)?, phone_key: r.get(3)?, phone: r.get(4)?,
        channel: r.get(5)?, source: r.get(6)?, first_reply_at: r.get(7)?, last_reply_at: r.get(8)?, conversa: r.get(9)?,
        status: r.get(10)?, destino: r.get(11)?, pessoa: r.get(12)?, processos: r.get(13)?, mensagem: r.get(14)?,
        interno: r.get(15)?, externo: r.get(16)?, gravados: r.get(17)?, erro: r.get(18)?,
    })
}

impl Database {
    /// Respostas recebidas desde `since` (UTC) a disparos de campanhas com retorno ligado.
    /// O retorno é da CAMPANHA, não do aparelho (um aparelho roda várias campanhas): a resposta só
    /// conta para a campanha X se o número consta como ENVIADO na X (chave sem o 9, então com e sem o
    /// 9), a resposta chegou no mesmo aparelho que enviou, depois do envio (folga de 15 min) e até 30
    /// dias depois. Número enviado por mais de uma campanha da empresa não entra em nenhuma (não dá
    /// para saber a qual ela responde), exceto quando todas são do mesmo credor do Konfiansa
    /// (`KonfiansaCredor > 0`, ex.: régua 15d e depois 30d): aí vale o envio mais recente.
    /// O número do disparo precisa ser o escolhido ("*" = todos).
    pub fn return_replies(&self, since: &str) -> Result<Vec<ReturnReply>, String> {
        let conn = self.conn();
        let mut out = Vec::new();
        let mut stmt = conn.prepare(
            "SELECT a.CompanyId, a.CampaignId, r.PhoneDigits, a.TargetNumber, r.DeviceId,
                    COALESCE(NULLIF(a.SourceNumber,''), ch.PhoneNumber, ''), c.ReturnNumber, r.ReceivedAt,
                    COALESCE(NULLIF(r.Text,''), CASE WHEN json_valid(o.Line) THEN json_extract(o.Line,'$.text') END, ''),
                    (SELECT count(DISTINCT CASE WHEN yc.KonfiansaCredor > 0 THEN 'k' || yc.KonfiansaCredor ELSE 'c' || y.CampaignId END)
                        FROM ESF_ChipAttempt y LEFT JOIN ESF_Campaign yc ON yc.CampaignId=y.CampaignId
                        WHERE y.CompanyId=a.CompanyId AND y.PhoneDigits=r.PhoneDigits AND y.Purpose='campaign' AND y.Outcome='enviado')
             FROM ESF_ReplyInbound r
             JOIN ESF_ChipAttempt a ON a.AttemptId = (SELECT max(x.AttemptId) FROM ESF_ChipAttempt x
                    WHERE x.PhoneDigits=r.PhoneDigits AND x.SourceDeviceId=r.DeviceId AND x.Purpose='campaign'
                      AND x.Outcome='enviado' AND x.CreatedAt <= datetime(r.ReceivedAt,'+15 minutes'))
             JOIN ESF_Campaign c ON c.CampaignId=a.CampaignId AND c.ExcluidoEm IS NULL AND c.ReturnNumber<>''
             LEFT JOIN ESF_Chip ch ON ch.ChipId=a.ChipId
             LEFT JOIN ESF_DeviceOutbox o ON o.EventId=r.EventId
             WHERE r.ReceivedAt >= ?1 AND r.ReceivedAt <= datetime(a.CreatedAt,'+30 days')
             ORDER BY r.ReceivedAt, r.EventId").map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![since], |r| Ok((
            r.get::<_, i32>(0)?, r.get::<_, i32>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?, r.get::<_, i64>(4)?,
            r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, String>(7)?, r.get::<_, String>(8)?, r.get::<_, i64>(9)?,
        ))).map_err(|e| e.to_string())?;
        for row in rows {
            let (company, campaign, key, target, device, source, ret, at, text, campanhas) = row.map_err(|e| e.to_string())?;
            if campanhas != 1 { continue; }
            if ret != "*" && !same_dispatch_number(&source, &ret) { continue; }
            let phone = normalize_brazil_phone(&target).unwrap_or_else(|| format!("55{}", key));
            out.push(ReturnReply { company_id: company, campaign_id: campaign, phone_key: key, phone, channel: "celular".into(),
                device_id: device, source, received_at: at, text });
        }
        // Evolution: as mensagens do devedor já guardadas para o histórico (já ligadas à campanha).
        let mut stmt = conn.prepare(
            "SELECT c.CompanyId, m.CampaignId, m.PhoneKey, m.Phone, m.Owner, c.ReturnNumber, datetime(m.Ts,'unixepoch'), m.Text
             FROM ESF_WaMessage m JOIN ESF_Campaign c ON c.CampaignId=m.CampaignId AND c.ExcluidoEm IS NULL AND c.ReturnNumber<>''
             WHERE m.FromMe=0 AND datetime(m.Ts,'unixepoch') >= ?1 ORDER BY m.Ts, m.MsgId").map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![since], |r| Ok((
            r.get::<_, i32>(0)?, r.get::<_, i32>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?,
            r.get::<_, String>(4)?, r.get::<_, String>(5)?, r.get::<_, String>(6)?, r.get::<_, String>(7)?,
        ))).map_err(|e| e.to_string())?;
        for row in rows {
            let (company, campaign, key, phone, owner, ret, at, text) = row.map_err(|e| e.to_string())?;
            if ret != "*" && !same_dispatch_number(&owner, &ret) { continue; }
            out.push(ReturnReply { company_id: company, campaign_id: campaign, phone_key: key, phone, channel: "evolution".into(),
                device_id: 0, source: owner, received_at: at, text });
        }
        Ok(out)
    }

    /// Cria o caso (uma vez) e, enquanto ele ainda aguarda, atualiza a conversa com as respostas.
    pub fn return_case_upsert(&self, first: &ReturnReply, last_at: &str, conversa_json: &str) -> Result<(), String> {
        let conn = self.conn();
        conn.execute("INSERT OR IGNORE INTO ESF_ReturnCase(CompanyId,CampaignId,PhoneKey,Phone,Channel,SourceNumber,DeviceId,FirstReplyAt,LastReplyAt,Conversa)
                      VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
            params![first.company_id, first.campaign_id, first.phone_key, first.phone, first.channel, first.source, first.device_id,
                    first.received_at, last_at, conversa_json]).map_err(|e| e.to_string())?;
        conn.execute("UPDATE ESF_ReturnCase SET LastReplyAt=?4, Conversa=?5, UpdatedAt=datetime('now')
                      WHERE CompanyId=?1 AND CampaignId=?2 AND PhoneKey=?3 AND Status='aguardando' AND Conversa<>?5",
            params![first.company_id, first.campaign_id, first.phone_key, last_at, conversa_json]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Casos com algo a fazer: aguardando há `quiet_secs` sem resposta nova, ou já encaminhados
    /// com histórico pendente. Respeita a próxima tentativa depois de um erro.
    pub fn return_cases_due(&self, quiet_secs: i64) -> Result<Vec<ReturnCase>, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM ESF_ReturnCase WHERE ProximaTentativa <= datetime('now')
               AND ((Status='aguardando' AND LastReplyAt <= datetime('now', ?1)) OR Status='encaminhado')
             ORDER BY CaseId LIMIT 20", RETURN_CASE_COLS)).map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![format!("-{} seconds", quiet_secs)], return_case_row).map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e| e.to_string())
    }

    pub fn return_case(&self, case_id: i64) -> Result<ReturnCase, String> {
        self.conn().query_row(&format!("SELECT {} FROM ESF_ReturnCase WHERE CaseId=?1", RETURN_CASE_COLS), params![case_id], return_case_row)
            .map_err(|e| e.to_string())
    }

    /// Fim de linha sem envio (SAIR, sem processo, sem destino, revisar) ou resultado final.
    pub fn return_case_finish(&self, case_id: i64, status: &str, erro: &str) -> Result<(), String> {
        self.conn().execute("UPDATE ESF_ReturnCase SET Status=?2, Erro=?3, UpdatedAt=datetime('now') WHERE CaseId=?1",
            params![case_id, status, erro]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Erro passageiro (Konfiansa, CRM, IA fora): tenta de novo em alguns minutos, sem mudar o estado.
    pub fn return_case_retry(&self, case_id: i64, erro: &str) -> Result<(), String> {
        self.conn().execute("UPDATE ESF_ReturnCase SET Erro=?2, Tentativas=Tentativas+1,
                ProximaTentativa=datetime('now', '+' || min(60, 5 * (Tentativas+1)) || ' minutes'), UpdatedAt=datetime('now') WHERE CaseId=?1",
            params![case_id, erro]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Marca "enviando" ANTES do envio: se o Esfera cair no meio, o caso fica "incerto" e nunca é
    /// reenviado sozinho. Só passa de "aguardando"; devolve false se outro já pegou.
    pub fn return_case_claim(&self, case_id: i64, destino: &str, pessoa: &str, numeros: &str, processos: &str, mensagem: &str) -> Result<bool, String> {
        self.conn().execute("UPDATE ESF_ReturnCase SET Status='enviando', Destino=?2, Pessoa=?3, Numeros=?4, Processos=?5, Mensagem=?6,
                Erro='', UpdatedAt=datetime('now') WHERE CaseId=?1 AND Status='aguardando'",
            params![case_id, destino, pessoa, numeros, processos, mensagem]).map(|n| n == 1).map_err(|e| e.to_string())
    }

    pub fn return_case_sent(&self, case_id: i64, ids: &str, interno: &str) -> Result<(), String> {
        self.conn().execute("UPDATE ESF_ReturnCase SET Status='encaminhado', MensagemIds=?2, Interno=?3, Erro='', UpdatedAt=datetime('now')
                WHERE CaseId=?1 AND Status='enviando'", params![case_id, ids, interno]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// Guarda o que já foi gravado no Konfiansa (e o externo escrito pela IA), para não repetir.
    pub fn return_case_history(&self, case_id: i64, externo: &str, gravados: &str, status: &str) -> Result<(), String> {
        self.conn().execute("UPDATE ESF_ReturnCase SET Externo=?2, Gravados=?3, Status=?4, Erro='', UpdatedAt=datetime('now') WHERE CaseId=?1",
            params![case_id, externo, gravados, status]).map(|_| ()).map_err(|e| e.to_string())
    }

    /// "enviando" que sobrou de um envio interrompido vira "incerto" (para o operador conferir).
    pub fn return_cases_mark_uncertain(&self) -> Result<usize, String> {
        self.conn().execute("UPDATE ESF_ReturnCase SET Status='incerto', Erro='Envio interrompido: confira se o aviso chegou antes de repetir.',
                UpdatedAt=datetime('now') WHERE Status='enviando' AND UpdatedAt <= datetime('now','-10 minutes')", [])
            .map_err(|e| e.to_string())
    }

    /// Há caso de retorno encaminhado para este telefone? (o histórico da Evolution não grava externo em dobro)
    pub fn return_case_exists(&self, phone_key: &str) -> bool {
        self.conn().query_row("SELECT 1 FROM ESF_ReturnCase WHERE PhoneKey=?1 AND Status IN ('enviando','encaminhado','gravado','incerto') LIMIT 1",
            params![phone_key], |_| Ok(())).is_ok()
    }

    /// Próxima pessoa do rodízio (posição de 0 a n-1) e avança a fila, numa transação.
    pub fn return_rotation_next(&self, chave: &str, n: usize) -> Result<usize, String> {
        if n == 0 { return Err("Rodízio vazio.".into()); }
        let conn = self.conn();
        conn.execute_batch("BEGIN IMMEDIATE").map_err(|e| e.to_string())?;
        let r = (|| -> rusqlite::Result<usize> {
            let atual: i64 = conn.query_row("SELECT Proximo FROM ESF_ReturnRotation WHERE Chave=?1", params![chave], |r| r.get(0)).unwrap_or(0);
            let pos = (atual.max(0) as usize) % n;
            conn.execute("INSERT INTO ESF_ReturnRotation(Chave,Proximo) VALUES(?1,?2) ON CONFLICT(Chave) DO UPDATE SET Proximo=excluded.Proximo",
                params![chave, ((pos + 1) % n) as i64])?;
            Ok(pos)
        })();
        match r {
            Ok(pos) => { conn.execute_batch("COMMIT").map_err(|e| e.to_string())?; Ok(pos) }
            Err(e) => { let _ = conn.execute_batch("ROLLBACK"); Err(e.to_string()) }
        }
    }

    /// Nome do contato importado na campanha (ajuda a escolher o devedor quando o telefone é de dois).
    pub fn campaign_contact_name(&self, campaign_id: i32, phone_key: &str) -> String {
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare("SELECT ContactName, Phone FROM ESF_Contact WHERE CampaignId=?1 AND ExcluidoEm IS NULL") else { return String::new() };
        let Ok(rows) = stmt.query_map(params![campaign_id], |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, String>(1)?))) else { return String::new() };
        let nome = rows.flatten().find(|(_, p)| Self::opt_out_key(p) == phone_key).and_then(|(n, _)| n).unwrap_or_default();
        nome
    }
}

// ------------------------------------------------------------------
// Detector do WhatsApp do disparo: respostas de quem o MESMO WhatsApp disparou (fase 1, só mostra)
// ------------------------------------------------------------------

/// Item 124: resposta do retorno_ia na fila, presa ao canal (aparelho, pacote, usuário) que disparou.
#[derive(Debug, Clone, PartialEq)]
pub struct AutoReply {
    pub action_id: i64, pub company_id: i32, pub device_id: i32, pub package: String, pub user: u32,
    pub phone: String, pub text: String,
}

/// Resposta de um devedor a um disparo de campanha feito pelo mesmo WhatsApp (aparelho, pacote e
/// usuário Android) que recebeu a resposta. Sai em snake_case: é como a aba Aparelhos lê.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct DetectedReply {
    pub event_id: String,
    /// `ESF_Device.rowid` do aparelho que disparou e recebeu.
    pub device_id: i32,
    /// Nome dado pelo operador (só leitura).
    pub device_name: String,
    /// `com.whatsapp` ou `com.whatsapp.w4b`; envio ou resposta sem pacote (antes desta versão) vale `com.whatsapp`.
    pub package: String,
    /// Usuário Android: 0 = principal; clone do Dual App = outro (10, 999...).
    pub user: u32,
    /// Número do WhatsApp no horário do disparo (histórico da identidade); sem período naquele
    /// horário, o número gravado no envio.
    pub source_number: String,
    /// Fonte desse número: notificacao, perfil, veritas ou cadastro.
    pub source_kind: String,
    pub campaign_id: i32,
    pub campaign_name: String,
    /// Telefone do devedor com 55.
    pub phone: String,
    /// CNPJ/CPF do contato na campanha; '' se não houver.
    pub document: String,
    /// Início do envio, UTC "AAAA-MM-DD HH:MM:SS".
    pub sent_at: String,
    /// Chegada da resposta, UTC "AAAA-MM-DD HH:MM:SS".
    pub received_at: String,
    pub text: String,
    /// 'text' ou 'media'.
    pub kind: String,
}

/// Número atual de um WhatsApp de um aparelho (`ESF_WaIdentity`), para a aba Aparelhos.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct WaIdentityRow {
    pub device_id: i32,
    pub device_name: String,
    pub esfera_device_id: String,
    pub package: String,
    pub user: u32,
    pub phone: String,
    /// notificacao, perfil, veritas ou cadastro.
    pub source: String,
    /// UTC "AAAA-MM-DD HH:MM:SS".
    pub seen_at: String,
}

impl Database {
    /// Respostas recebidas desde `since` (UTC) de quem uma campanha disparou pelo MESMO WhatsApp:
    /// mesmo aparelho, pacote e usuário Android do envio; envio de campanha ('campaign') com
    /// 'enviado'; resposta depois do início do envio, sem folga, e até 30 dias depois. Vale o envio
    /// mais recente daquele WhatsApp para o número antes da resposta: se a campanha dele foi
    /// excluída ou tem aviso ao negociador (`ReturnNumber`, fluxo de `return_replies`), a resposta
    /// fica fora. Envio ou resposta sem pacote (antes desta versão, sempre usuário 0) vale `com.whatsapp`/0.
    /// O número é o do período do histórico que cobre o envio; se o WhatsApp hoje tem outro número
    /// (chip trocado), a resposta fica fora. Sem período no envio (antes da primeira detecção),
    /// entra como 'cadastro' com o número gravado no envio, sem contar como troca.
    pub fn detected_replies(&self, since: &str) -> Result<Vec<DetectedReply>, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare(r#"
            SELECT r.EventId, r.DeviceId, coalesce(d.DeviceName,''), r.Pkg, r.User, r.PhoneDigits, r.ReceivedAt,
                   coalesce(nullif(r.Text,''), CASE WHEN json_valid(o.Line) THEN json_extract(o.Line,'$.text') END, ''), r.Kind,
                   a.CampaignId, c.CampaignName, a.TargetNumber, a.SourceNumber, a.CreatedAt, h.Phone, h.Source, w.Phone
            FROM (SELECT EventId, DeviceId, PhoneDigits, ReceivedAt, Text, Kind, User,
                         CASE WHEN Package='' THEN 'com.whatsapp' ELSE Package END AS Pkg
                  FROM ESF_ReplyInbound WHERE ReceivedAt >= ?1) r
            JOIN ESF_ChipAttempt a ON a.AttemptId = (SELECT x.AttemptId FROM ESF_ChipAttempt x
                   WHERE x.PhoneDigits=r.PhoneDigits AND x.SourceDeviceId=r.DeviceId
                     AND (CASE WHEN x.SourcePackage='' THEN 'com.whatsapp' ELSE x.SourcePackage END)=r.Pkg AND x.SourceUser=r.User
                     AND x.Purpose='campaign' AND x.Outcome='enviado' AND x.CreatedAt < r.ReceivedAt
                   ORDER BY x.CreatedAt DESC, x.AttemptId DESC LIMIT 1)
            JOIN ESF_Campaign c ON c.CampaignId=a.CampaignId AND c.ExcluidoEm IS NULL AND c.ReturnNumber=''
            LEFT JOIN ESF_Device d ON d.rowid=r.DeviceId
            LEFT JOIN ESF_WaIdentityHistory h ON h.rowid = (SELECT y.rowid FROM ESF_WaIdentityHistory y
                   WHERE y.DeviceId=r.DeviceId AND y.Package=r.Pkg AND y.User=r.User
                     AND y."From" <= a.CreatedAt AND (y.Until IS NULL OR a.CreatedAt < y.Until)
                   ORDER BY y."From" DESC, y.rowid DESC LIMIT 1)
            LEFT JOIN ESF_WaIdentity w ON w.DeviceId=r.DeviceId AND w.Package=r.Pkg AND w.User=r.User
            LEFT JOIN ESF_DeviceOutbox o ON o.EventId=r.EventId
            WHERE r.ReceivedAt <= datetime(a.CreatedAt,'+30 days')
            ORDER BY r.ReceivedAt, r.EventId"#).map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![since], |r| Ok((
            DetectedReply {
                event_id: r.get(0)?, device_id: r.get(1)?, device_name: r.get(2)?, package: r.get(3)?, user: r.get(4)?,
                source_number: r.get(12)?, source_kind: "cadastro".into(), campaign_id: r.get(9)?, campaign_name: r.get(10)?,
                phone: String::new(), document: String::new(), sent_at: r.get(13)?, received_at: r.get(6)?, text: r.get(7)?, kind: r.get(8)?,
            },
            r.get::<_, String>(5)?, r.get::<_, String>(11)?,
            r.get::<_, Option<String>>(14)?, r.get::<_, Option<String>>(15)?, r.get::<_, Option<String>>(16)?,
        ))).map_err(|e| e.to_string())?;
        let mut out = Vec::new();
        let mut documents: std::collections::HashMap<i32, std::collections::HashMap<String, String>> = std::collections::HashMap::new();
        for row in rows {
            let (mut reply, key, target, period_phone, period_source, current) = row.map_err(|e| e.to_string())?;
            if let (Some(phone), Some(source)) = (period_phone, period_source) {
                // Chip trocado depois do envio: o WhatsApp não é mais o número que disparou.
                if current.is_some_and(|now| !same_dispatch_number(&now, &phone)) { continue; }
                reply.source_number = phone;
                reply.source_kind = source;
            }
            reply.phone = normalize_brazil_phone(&target).unwrap_or_else(|| format!("55{}", key));
            if !documents.contains_key(&reply.campaign_id) {
                documents.insert(reply.campaign_id, Self::campaign_documents(&conn, reply.campaign_id)?);
            }
            reply.document = documents[&reply.campaign_id].get(&key).cloned().unwrap_or_default();
            out.push(reply);
        }
        Ok(out)
    }

    /// CNPJ/CPF de cada telefone (chave do descadastro) entre os contatos da campanha; com mais de
    /// um contato com documento para o mesmo número, vale o mais novo.
    fn campaign_documents(conn: &Connection, campaign_id: i32) -> Result<std::collections::HashMap<String, String>, String> {
        let mut stmt = conn.prepare("SELECT Phone, trim(Document) FROM ESF_Contact
             WHERE CampaignId=?1 AND ExcluidoEm IS NULL AND trim(coalesce(Document,''))<>'' ORDER BY ContactId DESC").map_err(|e| e.to_string())?;
        let rows = stmt.query_map(params![campaign_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))).map_err(|e| e.to_string())?;
        let mut documents = std::collections::HashMap::new();
        for row in rows {
            let (phone, document) = row.map_err(|e| e.to_string())?;
            documents.entry(Self::opt_out_key(&phone)).or_insert(document);
        }
        Ok(documents)
    }

    /// Número atual de cada WhatsApp (pacote e usuário Android) dos aparelhos cadastrados.
    pub fn wa_identities(&self) -> Result<Vec<WaIdentityRow>, String> {
        let conn = self.conn();
        let mut stmt = conn.prepare("SELECT w.DeviceId, d.DeviceName, coalesce(d.EsferaDeviceId,''), w.Package, w.User, w.Phone, w.Source, w.SeenAt
             FROM ESF_WaIdentity w JOIN ESF_Device d ON d.rowid=w.DeviceId ORDER BY w.DeviceId, w.Package, w.User").map_err(|e| e.to_string())?;
        let rows = stmt.query_map([], |r| Ok(WaIdentityRow {
            device_id: r.get(0)?, device_name: r.get(1)?, esfera_device_id: r.get(2)?, package: r.get(3)?,
            user: r.get(4)?, phone: r.get(5)?, source: r.get(6)?, seen_at: r.get(7)?,
        })).map_err(|e| e.to_string())?;
        rows.collect::<rusqlite::Result<Vec<_>>>().map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod retorno_db_tests {
    use super::*;

    /// Aparelho 22 (chip RESERVA 0366) e aparelho 11 (chip 7654); campanha 19 (Tecnoponto) nos dois e
    /// campanha 20 (outro credor) no aparelho 11, as duas com retorno ligado.
    struct Fx { db: Database, c19: i32, c20: i32, chip22: i64, chip11: i64, dev22: i32, dev11: i32 }

    fn fixture(nome: &str) -> Fx {
        let path = std::env::temp_dir().join(format!("esfera_retorno_{}_{}.db", nome, std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId) VALUES('usb22','10',1,'ESF-22')", []).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId) VALUES('usb11','11',1,'ESF-11')", []).unwrap();
        let devs = db.get_all_devices();
        let dev22 = devs.iter().find(|d| d.serial == "usb22").unwrap().id;
        let dev11 = devs.iter().find(|d| d.serial == "usb11").unwrap().id;
        let chip22 = db.add_chip(dev22, "4799990366", "RESERVA 0366").unwrap() as i64;
        let chip11 = db.add_chip(dev11, "4796977654", "RESERVA 7654").unwrap() as i64;
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status,SelectedDevices,ReturnNumber) VALUES('TECNOPONTO','Oi',1,'running','[\"ESF-22\",\"ESF-11\"]','*')", []).unwrap();
        let c19 = db.conn().last_insert_rowid() as i32;
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status,SelectedDevices,ReturnNumber) VALUES('OUTRO CREDOR','Oi',1,'running','[\"ESF-11\"]','*')", []).unwrap();
        let c20 = db.conn().last_insert_rowid() as i32;
        let fx = Fx { db, c19, c20, chip22, chip11, dev22, dev11 };
        // Caso real: campanha 19, enviado em 11/11 09:24 (12:24 UTC) pelo chip 554799990366.
        sent(&fx, fx.c19, fx.chip22, fx.dev22, "+5527999990001", "ALFA CAES DE SEGURANCA", "2026-11-11 12:24:06", "554799990366");
        fx
    }

    fn sent(fx: &Fx, campaign: i32, chip: i64, device: i32, phone: &str, nome: &str, at: &str, source: &str) {
        fx.db.conn().execute("INSERT INTO ESF_Contact(CampaignId,ContactName,Phone,Status,SentAt) VALUES(?1,?2,?3,'sent',?4)", params![campaign, nome, phone, at]).unwrap();
        fx.db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt,SourceNumber,SourceDeviceId,TargetNumber,CompletedAt)
            VALUES(?1,1,?2,?3,'enviado',?4,?5,?6,?7,?4)",
            params![chip, campaign, Database::opt_out_key(phone), at, source, device, normalize_brazil_phone(phone).unwrap()]).unwrap();
    }

    /// Item 124: resposta do retorno_ia só pelo canal (aparelho, pacote, usuário) que disparou para o número.
    #[test]
    fn resposta_automatica_so_pelo_canal_do_disparo_e_com_a_chave_ligada() {
        let fx = fixture("auto_reply");
        let db = &fx.db;
        db.remember_reply("e1", 1, "usb22", "Esfera 5527999990001", "2026-11-11 12:27:23", "Manda o boleto").unwrap();
        let enfileira = |id: i64, ev: &str, dev: &str, pkg: &str, user: u32, text: &str|
            db.enqueue_auto_reply(1, id, ev, dev, pkg, user, "5527999990001", text);
        // Desligada por padrão: nada entra na fila.
        assert_eq!(enfileira(1, "e1", "ESF-22", "com.whatsapp", 0, "Bom dia!"), Err("desligado".into()));
        assert!(db.auto_reply_status(1, 1).is_none());
        db.set_auto_reply_live(true).unwrap();
        // Outro pacote, outro usuário, outro aparelho ou evento inexistente: nunca por outro número.
        assert_eq!(enfileira(2, "e1", "ESF-22", "com.whatsapp.w4b", 0, "Bom dia!"), Err("canal_diferente_do_disparo".into()));
        assert_eq!(enfileira(3, "e1", "ESF-22", "com.whatsapp", 10, "Bom dia!"), Err("canal_diferente_do_disparo".into()));
        assert_eq!(enfileira(4, "e1", "ESF-11", "com.whatsapp", 0, "Bom dia!"), Err("canal_diferente_do_disparo".into()));
        assert_eq!(enfileira(5, "nao-existe", "ESF-22", "com.whatsapp", 0, "Bom dia!"), Err("canal_diferente_do_disparo".into()));
        assert_eq!(enfileira(6, "e1", "ESF-22", "com.whatsapp", 0, "veja http://x"), Err("texto_invalido".into()));
        // Canal certo: entra uma vez (idempotente pelo ActionId) e sai uma vez.
        assert_eq!(enfileira(7, "e1", "ESF-22", "com.whatsapp", 0, "Bom dia!"), Ok("pendente".into()));
        assert_eq!(enfileira(7, "e1", "ESF-22", "com.whatsapp", 0, "outro texto"), Ok("pendente".into()));
        let p = db.pending_auto_replies().unwrap();
        assert_eq!(p, vec![AutoReply { action_id: 7, company_id: 1, device_id: fx.dev22, package: "com.whatsapp".into(), user: 0,
            phone: "5527999990001".into(), text: "Bom dia!".into() }]);
        assert!(db.claim_auto_reply(7).unwrap());
        assert!(!db.claim_auto_reply(7).unwrap());
        db.finish_auto_reply(7, "enviado", "").unwrap();
        assert_eq!(db.auto_reply_status(1, 7), Some(("enviado".into(), String::new())));
        // Chave desligada depois da fila: nada sai.
        assert_eq!(enfileira(8, "e1", "ESF-22", "com.whatsapp", 0, "Mais uma"), Ok("pendente".into()));
        db.set_auto_reply_live(false).unwrap();
        assert!(db.pending_auto_replies().unwrap().is_empty());
        db.set_auto_reply_live(true).unwrap();
        // Velha (30 min) expira; descadastrado depois da fila é bloqueado.
        db.conn().execute("UPDATE ESF_AutoReply SET CreatedAt=datetime('now','-31 minutes') WHERE ActionId=8", []).unwrap();
        assert!(db.pending_auto_replies().unwrap().is_empty());
        assert_eq!(db.auto_reply_status(1, 8).unwrap().0, "expirada");
        assert_eq!(enfileira(9, "e1", "ESF-22", "com.whatsapp", 0, "Outra"), Ok("pendente".into()));
        db.conn().execute("INSERT INTO ESF_OptOut(CompanyId,PhoneDigits) VALUES(1,?1)", params![Database::opt_out_key("5527999990001")]).unwrap();
        assert!(db.pending_auto_replies().unwrap().is_empty());
        assert_eq!(db.auto_reply_status(1, 9).unwrap().0, "bloqueada");
        assert_eq!(enfileira(10, "e1", "ESF-22", "com.whatsapp", 0, "Oi"), Err("descadastrado".into()));
    }

    #[test]
    fn caso_real_resposta_no_aparelho_que_enviou_vira_retorno_com_texto() {
        let fx = fixture("real");
        fx.db.remember_reply("e1", 1, "usb22", "Esfera 5527999990001", "2026-11-11 12:27:23", "De onde").unwrap();
        fx.db.remember_reply("e2", 1, "usb22", "Esfera 5527999990001", "2026-11-11 12:27:36", "Qual empresa vcs representam").unwrap();
        let r = fx.db.return_replies("2026-11-11 00:00:00").unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!((r[0].campaign_id, r[0].phone_key.as_str(), r[0].phone.as_str(), r[0].source.as_str(), r[0].channel.as_str()),
                   (fx.c19, "2799990001", "5527999990001", "554799990366", "celular"));
        assert_eq!(r[1].text, "Qual empresa vcs representam");
        // Antes do "desde" não entra (respostas já tratadas à mão).
        assert!(fx.db.return_replies("2026-11-11 12:28:00").unwrap().is_empty());
        assert_eq!(fx.db.campaign_contact_name(fx.c19, "2799990001"), "ALFA CAES DE SEGURANCA");
    }

    #[test]
    fn retorno_e_da_campanha_nao_do_aparelho() {
        let fx = fixture("campanhas");
        // Aparelho 11 roda as campanhas 19 e 20. O número da 20 responde no aparelho 11.
        sent(&fx, fx.c20, fx.chip11, fx.dev11, "+5514999990002", "HELIO", "2026-11-11 14:00:00", "554796977654");
        sent(&fx, fx.c19, fx.chip11, fx.dev11, "+5511999990003", "OUTRO TECNOPONTO", "2026-11-11 13:00:00", "554796977654");
        fx.db.remember_reply("h1", 1, "usb11", "+55 14 99999-0002", "2026-11-11 14:22:25", "Bom dia, tudo certo?").unwrap();
        fx.db.remember_reply("b1", 1, "usb22", "Esfera 5527999990001", "2026-11-11 12:27:23", "De onde").unwrap();
        let r = fx.db.return_replies("2026-11-11").unwrap();
        let da19: Vec<&str> = r.iter().filter(|x| x.campaign_id == fx.c19).map(|x| x.phone_key.as_str()).collect();
        let da20: Vec<&str> = r.iter().filter(|x| x.campaign_id == fx.c20).map(|x| x.phone_key.as_str()).collect();
        assert_eq!(da19, vec!["2799990001"], "número da campanha 20 não entra no retorno da 19");
        assert_eq!(da20, vec!["1499990002"]);
        // Número enviado pelas duas campanhas: não entra em nenhuma.
        sent(&fx, fx.c20, fx.chip11, fx.dev11, "+5511999990003", "OUTRO TECNOPONTO", "2026-11-11 13:30:00", "554796977654");
        fx.db.remember_reply("o1", 1, "usb11", "+55 11 99999-0003", "2026-11-11 14:32:33", "oi").unwrap();
        assert!(fx.db.return_replies("2026-11-11").unwrap().iter().all(|x| x.phone_key != "1199990003"));
        // Resposta antes do envio (mais de 15 min) não é retorno.
        sent(&fx, fx.c19, fx.chip11, fx.dev11, "+5571999990004", "GAMA", "2026-11-11 15:00:00", "554796977654");
        fx.db.remember_reply("l1", 1, "usb11", "+55 71 99999-0004", "2026-11-11 14:34:56", "Olá").unwrap();
        assert!(fx.db.return_replies("2026-11-11").unwrap().iter().all(|x| x.phone_key != "7199990004"));
    }

    #[test]
    fn texto_antigo_vem_da_fila_do_aparelho_e_retorno_desligado_nao_entra() {
        let fx = fixture("fila");
        // Resposta gravada antes da coluna Text: o texto vem da linha guardada na fila do aparelho.
        fx.db.conn().execute("INSERT INTO ESF_ReplyInbound(EventId,DeviceId,PhoneDigits,ReceivedAt) VALUES('ev',?1,'2799990001','2026-11-11 12:27:23')", params![fx.dev22]).unwrap();
        fx.db.conn().execute("INSERT INTO ESF_DeviceOutbox(EventId,CompanyId,Serial,Line) VALUES('ev',1,'ESF-22','{\"title\":\"Esfera 5527999990001\",\"text\":\"De onde\",\"ts\":1}')", []).unwrap();
        assert_eq!(fx.db.return_replies("2026-11-01").unwrap()[0].text, "De onde");
        // Resposta do mesmo número em OUTRO aparelho não é retorno deste disparo.
        fx.db.remember_reply("outro", 1, "usb11", "5527999990001", "2026-11-11 12:30:00", "oi").unwrap();
        assert_eq!(fx.db.return_replies("2026-11-01").unwrap().len(), 1);
        // Número do retorno diferente do que disparou, ou retorno desligado: nada.
        fx.db.conn().execute("UPDATE ESF_Campaign SET ReturnNumber='5547996271722' WHERE CampaignId=?1", params![fx.c19]).unwrap();
        assert!(fx.db.return_replies("2026-11-01").unwrap().is_empty());
        fx.db.conn().execute("UPDATE ESF_Campaign SET ReturnNumber='5547999990366' WHERE CampaignId=?1", params![fx.c19]).unwrap();
        assert_eq!(fx.db.return_replies("2026-11-01").unwrap().len(), 1, "com e sem o 9");
        fx.db.conn().execute("UPDATE ESF_Campaign SET ReturnNumber='' WHERE CampaignId=?1", params![fx.c19]).unwrap();
        assert!(fx.db.return_replies("2026-11-01").unwrap().is_empty());
    }

    #[test]
    fn caso_unico_nunca_enviado_duas_vezes_e_rodizio_avanca() {
        let fx = fixture("caso");
        let db = &fx.db;
        db.remember_reply("e1", 1, "usb22", "Esfera 5527999990001", "2026-11-11 12:27:23", "De onde").unwrap();
        let r = db.return_replies("2026-11-01").unwrap();
        db.return_case_upsert(&r[0], "2026-11-11 12:27:36", "[[\"a\"]]").unwrap();
        db.return_case_upsert(&r[0], "2026-11-11 12:27:36", "[[\"a\"]]").unwrap();
        let due = db.return_cases_due(180).unwrap();
        assert_eq!(due.len(), 1);
        let id = due[0].case_id;
        assert!(db.return_case_claim(id, "equipe", "Pessoa A", "grupo", "2400000001", "msg").unwrap());
        assert!(!db.return_case_claim(id, "equipe", "Pessoa B", "grupo", "2400000001", "msg").unwrap(), "segundo pedido não pega");
        assert!(db.return_cases_due(180).unwrap().is_empty(), "enviando não volta à fila");
        db.return_case_upsert(&r[0], "2026-11-11 13:00:00", "[[\"b\"]]").unwrap();
        assert_eq!(db.return_case(id).unwrap().conversa, "[[\"a\"]]", "caso já encaminhado não muda");
        db.return_case_sent(id, "MSG1", "interno").unwrap();
        assert_eq!(db.return_case(id).unwrap().status, "encaminhado");
        assert!(db.return_case_exists("2799990001"));
        let pos: Vec<usize> = (0..4).map(|_| db.return_rotation_next("598", 3).unwrap()).collect();
        assert_eq!(pos, vec![0, 1, 2, 0]);
    }
}

#[cfg(test)]
mod wa_identity_tests {
    use super::*;

    fn utc(text: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").unwrap().and_utc()
    }

    fn temp_path(tag: &str) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("esfera_wa_identity_{}_{}.db", tag, std::process::id()));
        let _ = std::fs::remove_file(&path);
        path
    }

    fn temp_db(tag: &str) -> Database {
        Database::init(temp_path(tag).to_string_lossy().as_ref()).unwrap()
    }

    /// Aparelho "10" (ESF-22, ligado como usb22) com o chip cadastrado à mão como 0366.
    fn aparelho(db: &Database) -> Chip {
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId) VALUES('usb22','10',1,'ESF-22')", []).unwrap();
        let device = db.get_all_devices().into_iter().find(|d| d.serial == "usb22").unwrap();
        let chip = db.add_chip(device.id, "4799200366", "RESERVA 0366").unwrap();
        db.get_chips(device.id).into_iter().find(|c| c.id == chip).unwrap()
    }

    fn id(phone: &str, source: &str) -> Option<(String, String)> {
        Some((phone.to_string(), source.to_string()))
    }

    /// Períodos do histórico: (número, fonte, de, até).
    fn periodos(db: &Database, device: i32, package: &str, user: u32) -> Vec<(String, String, String, Option<String>)> {
        db.conn().prepare(r#"SELECT Phone,Source,"From",Until FROM ESF_WaIdentityHistory WHERE DeviceId=?1 AND Package=?2 AND User=?3 ORDER BY rowid"#).unwrap()
            .query_map(params![device, package, user], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap()
            .map(Result::unwrap).collect()
    }

    fn respostas(db: &Database) -> Vec<(String, i32, String, String, String, u32, String)> {
        db.conn().prepare("SELECT EventId,DeviceId,PhoneDigits,Text,Package,User,Kind FROM ESF_ReplyInbound ORDER BY EventId").unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?, r.get(6)?))).unwrap()
            .map(Result::unwrap).collect()
    }

    #[test]
    fn observacao_mais_antiga_que_a_vigente_e_ignorada() {
        let db = temp_db("antiga");
        assert!(db.record_wa_identity_at(22, "com.whatsapp.w4b", 0, "5547999200366", "notificacao", utc("2026-11-18 15:00:00")).unwrap());
        // Notificação de antes da troca de chip lida depois: não volta ao número antigo.
        assert!(!db.record_wa_identity_at(22, "com.whatsapp.w4b", 0, "5547999254497", "notificacao", utc("2026-11-18 10:00:00")).unwrap());
        assert_eq!(db.wa_identity(22, "com.whatsapp.w4b", 0), id("554799200366", "notificacao"));
        assert_eq!(periodos(&db, 22, "com.whatsapp.w4b", 0), vec![("554799200366".to_string(), "notificacao".to_string(), "2026-11-18 15:00:00".to_string(), None)]);
        // Mesmo número com hora antiga também não recua o SeenAt.
        assert!(!db.record_wa_identity_at(22, "com.whatsapp.w4b", 0, "5547999200366", "notificacao", utc("2026-11-18 09:00:00")).unwrap());
        let seen: String = db.conn().query_row("SELECT SeenAt FROM ESF_WaIdentity WHERE DeviceId=22", [], |r| r.get(0)).unwrap();
        assert_eq!(seen, "2026-11-18 15:00:00");
    }

    #[test]
    fn identidade_nova_grava_e_troca_de_numero_fecha_periodo() {
        let db = temp_db("troca");
        // JID do dono da conta na notificação, com o nono dígito: fica no formato de SourceNumber.
        assert!(db.record_wa_identity_at(22, "com.whatsapp.w4b", 0, "5547999254497@s.whatsapp.net", "notificacao", utc("2026-11-18 10:00:00")).unwrap());
        assert_eq!(db.wa_identity(22, "com.whatsapp.w4b", 0), id("554799254497", "notificacao"));
        // Mesmo número de novo (também como JID de aparelho vinculado): nada muda, o período segue aberto.
        assert!(!db.record_wa_identity_at(22, "com.whatsapp.w4b", 0, "5547999254497:12@s.whatsapp.net", "notificacao", utc("2026-11-18 11:00:00")).unwrap());
        // WhatsApp normal, clone do usuário 10 e outro aparelho são outras identidades.
        assert_eq!(db.wa_identity(22, "com.whatsapp", 0), None);
        assert_eq!(db.wa_identity(22, "com.whatsapp.w4b", 10), None);
        assert_eq!(db.wa_identity(23, "com.whatsapp.w4b", 0), None);
        // Chip trocado: número novo da mesma fonte troca e fecha o período do anterior.
        assert!(db.record_wa_identity_at(22, "com.whatsapp.w4b", 0, "47 99920-0366", "notificacao", utc("2026-11-18 15:00:00")).unwrap());
        assert_eq!(db.wa_identity(22, "com.whatsapp.w4b", 0), id("554799200366", "notificacao"));
        assert_eq!(periodos(&db, 22, "com.whatsapp.w4b", 0), vec![
            ("554799254497".to_string(), "notificacao".to_string(), "2026-11-18 10:00:00".to_string(), Some("2026-11-18 15:00:00".to_string())),
            ("554799200366".to_string(), "notificacao".to_string(), "2026-11-18 15:00:00".to_string(), None),
        ]);
        let seen: String = db.conn().query_row("SELECT SeenAt FROM ESF_WaIdentity WHERE DeviceId=22 AND Package='com.whatsapp.w4b' AND User=0", [], |r| r.get(0)).unwrap();
        assert_eq!(seen, "2026-11-18 15:00:00");
        // LID, grupo, número estrangeiro ou vazio é ignorado sem erro; fonte desconhecida é erro. Nada muda.
        for bad in ["203248761552982@lid", "120363025246125244@g.us", "+1 415 555 1234", ""] {
            assert!(!db.record_wa_identity(22, "com.whatsapp.w4b", 0, bad, "notificacao").unwrap(), "{}", bad);
        }
        assert!(db.record_wa_identity(22, "com.whatsapp.w4b", 0, "554799254497", "chute").is_err());
        assert_eq!(db.wa_identity(22, "com.whatsapp.w4b", 0), id("554799200366", "notificacao"));
        assert_eq!(periodos(&db, 22, "com.whatsapp.w4b", 0).len(), 2);
    }

    #[test]
    fn cadastro_nao_sobrescreve_notificacao() {
        let db = temp_db("cadastro");
        assert!(db.record_wa_identity(22, "com.whatsapp.w4b", 0, "554799254497", "notificacao").unwrap());
        // Cadastro manual do chip (ESF_Chip) com outro número não derruba o número detectado.
        assert!(!db.record_wa_identity(22, "com.whatsapp.w4b", 0, "554799200366", "cadastro").unwrap());
        assert_eq!(db.wa_identity(22, "com.whatsapp.w4b", 0), id("554799254497", "notificacao"));
        // Nem as outras fontes, menos confiáveis que a notificação.
        for source in ["perfil", "veritas"] {
            assert!(!db.record_wa_identity(22, "com.whatsapp.w4b", 0, "554799200366", source).unwrap(), "{}", source);
        }
        assert_eq!(db.wa_identity(22, "com.whatsapp.w4b", 0), id("554799254497", "notificacao"));
        assert_eq!(periodos(&db, 22, "com.whatsapp.w4b", 0).len(), 1);
        // Ao contrário, fonte automática troca o número do cadastro e fecha o período dele.
        assert!(db.record_wa_identity(22, "com.whatsapp", 0, "4799200366", "cadastro").unwrap());
        assert!(db.record_wa_identity(22, "com.whatsapp", 0, "5547999254497", "veritas").unwrap());
        assert_eq!(db.wa_identity(22, "com.whatsapp", 0), id("554799254497", "veritas"));
        let resumo = |p: Vec<(String, String, String, Option<String>)>| p.into_iter().map(|x| (x.0, x.1, x.3.is_some())).collect::<Vec<_>>();
        assert_eq!(resumo(periodos(&db, 22, "com.whatsapp", 0)),
                   vec![("554799200366".to_string(), "cadastro".to_string(), true), ("554799254497".to_string(), "veritas".to_string(), false)]);
        // Mesmo número por fonte mais confiável: só sobe a fonte, o período do número continua.
        assert!(db.record_wa_identity(22, "com.whatsapp", 0, "554799254497", "notificacao").unwrap());
        assert_eq!(db.wa_identity(22, "com.whatsapp", 0), id("554799254497", "notificacao"));
        assert_eq!(resumo(periodos(&db, 22, "com.whatsapp", 0)),
                   vec![("554799200366".to_string(), "cadastro".to_string(), true), ("554799254497".to_string(), "notificacao".to_string(), false)]);
    }

    #[test]
    fn envio_grava_pacote_usuario_e_numero_detectado() {
        let db = temp_db("envio");
        let chip = aparelho(&db);
        let origem = |attempt: i64| -> (String, u32, String) {
            db.conn().query_row("SELECT SourcePackage,SourceUser,SourceNumber FROM ESF_ChipAttempt WHERE AttemptId=?1", params![attempt], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
        };
        let attempt = db.reserve_chip_attempt(&chip, 1, 19, "+5511999990001", false).unwrap();
        // Reservado: a origem ainda é o cadastro do chip, sem pacote (como nos envios antigos).
        assert_eq!(origem(attempt), (String::new(), 0, "554799200366".to_string()));
        db.record_wa_identity(chip.device_id, "com.whatsapp.w4b", 0, "5547999254497@s.whatsapp.net", "notificacao").unwrap();
        db.set_attempt_source(attempt, "com.whatsapp.w4b", 0).unwrap();
        assert_eq!(origem(attempt), ("com.whatsapp.w4b".to_string(), 0, "554799254497".to_string()));
        // WhatsApp só com o cadastro, ou detectado em outro aparelho: grava pacote/usuário e fica o número do chip.
        db.record_wa_identity(chip.device_id, "com.whatsapp", 10, "4799111111", "cadastro").unwrap();
        db.record_wa_identity(chip.device_id + 1, "com.whatsapp", 10, "4799333333", "notificacao").unwrap();
        let clone = db.reserve_chip_attempt(&chip, 1, 19, "+5511999990002", false).unwrap();
        db.set_attempt_source(clone, "com.whatsapp", 10).unwrap();
        assert_eq!(origem(clone), ("com.whatsapp".to_string(), 10, "554799200366".to_string()));
    }

    #[test]
    fn resposta_guarda_pacote_usuario_e_tipo() {
        let path = temp_path("resposta");
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let chip = aparelho(&db);
        db.remember_reply_from("b1", 1, "usb22", "Esfera 5511999990001", "2026-11-18 12:00:00", "📷 Foto", "com.whatsapp.w4b", 10, "media").unwrap();
        // Caminho antigo (linha sem pacote): WhatsApp normal, usuário 0, texto.
        db.remember_reply("n1", 1, "usb22", "+55 11 99999-0002", "2026-11-18 12:01:00", "oi").unwrap();
        // Resposta gravada antes desta versão: pacote vazio, usuário 0, texto.
        db.conn().execute("INSERT INTO ESF_ReplyInbound(EventId,DeviceId,PhoneDigits,ReceivedAt,Text) VALUES('velho',?1,'1199990003','2026-11-17 12:00:00','bom dia')", params![chip.device_id]).unwrap();
        let esperado = vec![
            ("b1".to_string(), chip.device_id, "1199990001".to_string(), "📷 Foto".to_string(), "com.whatsapp.w4b".to_string(), 10, "media".to_string()),
            ("n1".to_string(), chip.device_id, "1199990002".to_string(), "oi".to_string(), "com.whatsapp".to_string(), 0, "text".to_string()),
            ("velho".to_string(), chip.device_id, "1199990003".to_string(), "bom dia".to_string(), String::new(), 0, "text".to_string()),
        ];
        assert_eq!(respostas(&db), esperado);
        db.record_wa_identity(chip.device_id, "com.whatsapp.w4b", 10, "554799254497", "notificacao").unwrap();
        // Reabrir o banco roda as migrações de novo: nada é apagado nem reescrito.
        drop(db);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        assert_eq!(respostas(&db), esperado);
        assert_eq!(db.wa_identity(chip.device_id, "com.whatsapp.w4b", 10), id("554799254497", "notificacao"));
        assert_eq!(periodos(&db, chip.device_id, "com.whatsapp.w4b", 10).len(), 1);
    }
}

#[cfg(test)]
mod detector_tests {
    use super::*;

    const W: &str = "com.whatsapp";
    const W4B: &str = "com.whatsapp.w4b";

    fn utc(text: &str) -> chrono::DateTime<chrono::Utc> {
        chrono::NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").unwrap().and_utc()
    }

    /// Aparelho "10" (ESF-22, ligado como usb22, chip cadastrado à mão como 0366), aparelho "12"
    /// (ESF-23, usb23) e a campanha TECNOPONTO sem aviso ao negociador (a do detector).
    struct Fx { db: Database, dev22: i32, dev23: i32, chip22: i32, chip23: i32, c19: i32 }

    fn fixture(tag: &str) -> Fx {
        let path = std::env::temp_dir().join(format!("esfera_detector_{}_{}.db", tag, std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId) VALUES('usb22','10',1,'ESF-22')", []).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId) VALUES('usb23','12',1,'ESF-23')", []).unwrap();
        let devs = db.get_all_devices();
        let dev22 = devs.iter().find(|d| d.serial == "usb22").unwrap().id;
        let dev23 = devs.iter().find(|d| d.serial == "usb23").unwrap().id;
        let chip22 = db.add_chip(dev22, "4799200366", "RESERVA 0366").unwrap();
        let chip23 = db.add_chip(dev23, "4796977654", "RESERVA 7654").unwrap();
        let c19 = campanha(&db, "TECNOPONTO", "");
        Fx { db, dev22, dev23, chip22, chip23, c19 }
    }

    fn campanha(db: &Database, nome: &str, retorno: &str) -> i32 {
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status,ReturnNumber) VALUES(?1,'Oi',1,'running',?2)", params![nome, retorno]).unwrap();
        db.conn().last_insert_rowid() as i32
    }

    fn contato(db: &Database, campaign: i32, nome: &str, phone: &str, document: &str) {
        db.conn().execute("INSERT INTO ESF_Contact(CampaignId,ContactName,Phone,Status,SentAt,Document) VALUES(?1,?2,?3,'sent','2026-11-01 12:00:00',?4)",
            params![campaign, nome, phone, document]).unwrap();
    }

    /// Disparo de campanha como `reserve_attempt`, `set_attempt_source` e `finish_chip_attempt` o
    /// deixam, no horário escolhido. `wa` = (aparelho, pacote, usuário); pacote '' = envio de antes desta versão.
    fn enviado(fx: &Fx, campaign: i32, wa: (i32, &str, u32), phone: &str, at: &str, source: &str) -> i64 {
        let chip = if wa.0 == fx.dev22 { fx.chip22 } else { fx.chip23 };
        fx.db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt,CompletedAt,SourceNumber,SourceDeviceId,TargetNumber,SourcePackage,SourceUser)
            VALUES(?1,1,?2,?3,'enviado',?4,?4,?5,?6,?7,?8,?9)",
            params![chip, campaign, Database::opt_out_key(phone), at, source, wa.0, normalize_brazil_phone(phone).unwrap(), wa.1, wa.2]).unwrap();
        fx.db.conn().last_insert_rowid()
    }

    /// Resposta de texto captada pela notificação do WhatsApp `wa` = (pacote, usuário) do aparelho `serial`.
    fn resposta(fx: &Fx, id: &str, serial: &str, phone: &str, at: &str, wa: (&str, u32)) {
        fx.db.remember_reply_from(id, 1, serial, phone, at, "oi", wa.0, wa.1, "text").unwrap();
    }

    fn ids(db: &Database, since: &str) -> Vec<String> {
        db.detected_replies(since).unwrap().into_iter().map(|r| r.event_id).collect()
    }

    fn chaves(v: serde_json::Value) -> Vec<String> {
        let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
        k.sort();
        k
    }

    #[test]
    fn resposta_do_mesmo_whatsapp_e_detectada() {
        let fx = fixture("mesmo");
        let db = &fx.db;
        // Business do aparelho 10 detectado pela notificação antes do disparo.
        db.record_wa_identity_at(fx.dev22, W4B, 0, "5547999254497@s.whatsapp.net", "notificacao", utc("2026-11-18 09:00:00")).unwrap();
        contato(db, fx.c19, "ALFA CAES DE SEGURANCA", "+5527999990001", "12.345.678/0001-90");
        enviado(&fx, fx.c19, (fx.dev22, W4B, 0), "+5527999990001", "2026-11-18 12:00:00", "554799254497");
        db.remember_reply_from("e1", 1, "usb22", "Esfera 5527999990001", "2026-11-18 12:03:00", "Quero o boleto", W4B, 0, "text").unwrap();
        db.remember_reply_from("e2", 1, "ESF-22", "+55 27 99999-0001", "2026-11-18 12:04:00", "📷 Foto", W4B, 0, "media").unwrap();
        // Mensagem de quem a campanha não disparou (conversa pessoal no mesmo WhatsApp) nunca entra.
        resposta(&fx, "pessoal", "usb22", "+55 11 98888-7777", "2026-11-18 12:05:00", (W4B, 0));
        let r = db.detected_replies("2026-11-18 00:00:00").unwrap();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0], DetectedReply {
            event_id: "e1".into(), device_id: fx.dev22, device_name: "10".into(), package: W4B.into(), user: 0,
            source_number: "554799254497".into(), source_kind: "notificacao".into(), campaign_id: fx.c19,
            campaign_name: "TECNOPONTO".into(), phone: "5527999990001".into(), document: "12.345.678/0001-90".into(),
            sent_at: "2026-11-18 12:00:00".into(), received_at: "2026-11-18 12:03:00".into(),
            text: "Quero o boleto".into(), kind: "text".into(),
        });
        assert_eq!((r[1].event_id.as_str(), r[1].text.as_str(), r[1].kind.as_str()), ("e2", "📷 Foto", "media"));
        // Só a partir do "desde".
        assert_eq!(ids(db, "2026-11-18 12:03:30"), vec!["e2"]);
        // Tentativa que falhou, envio manual e confirmação de descadastro não são disparo de campanha.
        for (n, ajuste) in [(2, "Outcome='falhou'"), (3, "Purpose='manual'"), (4, "Purpose='confirmation'")] {
            let phone = format!("+552799999000{}", n);
            let attempt = enviado(&fx, fx.c19, (fx.dev22, W4B, 0), &phone, "2026-11-18 12:00:00", "554799254497");
            db.conn().execute(&format!("UPDATE ESF_ChipAttempt SET {} WHERE AttemptId=?1", ajuste), params![attempt]).unwrap();
            resposta(&fx, &format!("x{}", n), "usb22", &phone, "2026-11-18 12:10:00", (W4B, 0));
        }
        assert_eq!(ids(db, "2026-11-18"), vec!["e1", "e2"]);
        // A aba Aparelhos lê os campos em snake_case.
        assert_eq!(chaves(serde_json::to_value(&r[0]).unwrap()), vec!["campaign_id", "campaign_name", "device_id", "device_name", "document",
            "event_id", "kind", "package", "phone", "received_at", "sent_at", "source_kind", "source_number", "text", "user"]);
        let w = db.wa_identities().unwrap();
        assert_eq!(w, vec![WaIdentityRow { device_id: fx.dev22, device_name: "10".into(), esfera_device_id: "ESF-22".into(), package: W4B.into(),
            user: 0, phone: "554799254497".into(), source: "notificacao".into(), seen_at: "2026-11-18 09:00:00".into() }]);
        assert_eq!(chaves(serde_json::to_value(&w[0]).unwrap()), vec!["device_id", "device_name", "esfera_device_id", "package", "phone", "seen_at", "source", "user"]);
    }

    #[test]
    fn resposta_no_outro_whatsapp_nao_conta() {
        let fx = fixture("outro");
        // Disparo pelo WhatsApp normal do aparelho 10.
        enviado(&fx, fx.c19, (fx.dev22, W, 0), "+5527999990001", "2026-11-18 12:00:00", "554799200366");
        // O devedor escreve no Business, no clone (usuário 10) e no aparelho 12: nenhum deles disparou para ele.
        resposta(&fx, "business", "usb22", "Esfera 5527999990001", "2026-11-18 12:03:00", (W4B, 0));
        resposta(&fx, "clone", "usb22", "Esfera 5527999990001", "2026-11-18 12:04:00", (W, 10));
        resposta(&fx, "outro_aparelho", "usb23", "Esfera 5527999990001", "2026-11-18 12:05:00", (W, 0));
        assert!(ids(&fx.db, "2026-11-18").is_empty());
        // No WhatsApp que disparou, entra.
        resposta(&fx, "mesmo", "usb22", "Esfera 5527999990001", "2026-11-18 12:06:00", (W, 0));
        assert_eq!(ids(&fx.db, "2026-11-18"), vec!["mesmo"]);
    }

    #[test]
    fn resposta_antes_do_envio_ou_apos_30_dias_nao_conta() {
        let fx = fixture("prazo");
        enviado(&fx, fx.c19, (fx.dev22, W4B, 0), "+5527999990001", "2026-10-01 12:00:00", "554799254497");
        for (id, at) in [("antes", "2026-10-01 11:59:59"), ("no_mesmo_segundo", "2026-10-01 12:00:00"), ("depois", "2026-10-01 12:00:01"),
                         ("30_dias", "2026-10-31 12:00:00"), ("passou_30_dias", "2026-10-31 12:00:01")] {
            resposta(&fx, id, "usb22", "Esfera 5527999990001", at, (W4B, 0));
        }
        assert_eq!(ids(&fx.db, "2026-09-01"), vec!["depois", "30_dias"]);
    }

    #[test]
    fn campanha_com_return_number_fica_fora() {
        let fx = fixture("retorno");
        let db = &fx.db;
        // Campanha com aviso ao negociador (ReturnNumber): a resposta segue só no fluxo antigo.
        let aviso = campanha(db, "AVISO AO NEGOCIADOR", "*");
        enviado(&fx, aviso, (fx.dev22, W, 0), "+5527999990001", "2026-11-18 12:00:00", "554799200366");
        resposta(&fx, "aviso", "usb22", "Esfera 5527999990001", "2026-11-18 12:03:00", (W, 0));
        assert!(ids(db, "2026-11-18").is_empty());
        assert_eq!(db.return_replies("2026-11-18").unwrap().len(), 1, "segue no aviso ao negociador");
        // Disparado pelas duas: vale a campanha do envio mais recente antes da resposta.
        enviado(&fx, fx.c19, (fx.dev22, W, 0), "+5527999990002", "2026-11-18 10:00:00", "554799200366");
        enviado(&fx, aviso, (fx.dev22, W, 0), "+5527999990002", "2026-11-18 11:00:00", "554799200366");
        resposta(&fx, "entre_os_envios", "usb22", "Esfera 5527999990002", "2026-11-18 10:30:00", (W, 0));
        resposta(&fx, "depois_do_aviso", "usb22", "Esfera 5527999990002", "2026-11-18 11:30:00", (W, 0));
        assert_eq!(ids(db, "2026-11-18"), vec!["entre_os_envios"]);
        // Campanha excluída também fica fora.
        db.conn().execute("UPDATE ESF_Campaign SET ExcluidoEm=datetime('now') WHERE CampaignId=?1", params![fx.c19]).unwrap();
        assert!(ids(db, "2026-11-18").is_empty());
    }

    #[test]
    fn numero_em_duas_campanhas_fica_com_a_mais_recente() {
        let fx = fixture("duas");
        let db = &fx.db;
        let c20 = campanha(db, "OUTRO CREDOR", "");
        let c21 = campanha(db, "TERCEIRO", "");
        contato(db, fx.c19, "ALFA", "+5527999990001", "11.111.111/0001-11");
        contato(db, c20, "ALFA", "27 99999-0001", "22.222.222/0001-22");
        enviado(&fx, fx.c19, (fx.dev22, W4B, 0), "+5527999990001", "2026-11-10 12:00:00", "554799254497");
        enviado(&fx, c20, (fx.dev22, W4B, 0), "+5527999990001", "2026-11-15 12:00:00", "554799254497");
        // Disparo mais novo por outro WhatsApp (aparelho 12) não muda as respostas do aparelho 10.
        enviado(&fx, c21, (fx.dev23, W, 0), "+5527999990001", "2026-11-16 12:00:00", "554796977654");
        resposta(&fx, "antes_da_segunda", "usb22", "Esfera 5527999990001", "2026-11-12 09:00:00", (W4B, 0));
        resposta(&fx, "depois_da_segunda", "usb22", "Esfera 5527999990001", "2026-11-17 09:00:00", (W4B, 0));
        let r = db.detected_replies("2026-11-01").unwrap();
        let resumo: Vec<(&str, i32, &str, &str)> = r.iter().map(|x| (x.event_id.as_str(), x.campaign_id, x.sent_at.as_str(), x.document.as_str())).collect();
        assert_eq!(resumo, vec![
            ("antes_da_segunda", fx.c19, "2026-11-10 12:00:00", "11.111.111/0001-11"),
            ("depois_da_segunda", c20, "2026-11-15 12:00:00", "22.222.222/0001-22"),
        ]);
    }

    #[test]
    fn troca_de_numero_invalida_resposta_ao_envio_antigo() {
        let fx = fixture("troca");
        let db = &fx.db;
        // Disparo antes da primeira detecção do Business: só o número do cadastro do chip (com o 9).
        enviado(&fx, fx.c19, (fx.dev22, W4B, 0), "+5527999990003", "2026-11-18 09:00:00", "5547999200366");
        // Business detectado às 10:00 com o 4497, disparo às 11:00, chip trocado às 15:00 (0366).
        db.record_wa_identity_at(fx.dev22, W4B, 0, "5547999254497@s.whatsapp.net", "notificacao", utc("2026-11-18 10:00:00")).unwrap();
        enviado(&fx, fx.c19, (fx.dev22, W4B, 0), "+5527999990001", "2026-11-18 11:00:00", "554799254497");
        db.record_wa_identity_at(fx.dev22, W4B, 0, "5547999200366@s.whatsapp.net", "notificacao", utc("2026-11-18 15:00:00")).unwrap();
        enviado(&fx, fx.c19, (fx.dev22, W4B, 0), "+5527999990002", "2026-11-18 16:00:00", "554799200366");
        resposta(&fx, "envio_pelo_4497", "usb22", "Esfera 5527999990001", "2026-11-18 15:30:00", (W4B, 0));
        resposta(&fx, "envio_pelo_0366", "usb22", "Esfera 5527999990002", "2026-11-18 16:05:00", (W4B, 0));
        resposta(&fx, "envio_sem_deteccao", "usb22", "Esfera 5527999990003", "2026-11-18 16:10:00", (W4B, 0));
        let r = db.detected_replies("2026-11-18").unwrap();
        let resumo: Vec<(&str, &str, &str)> = r.iter().map(|x| (x.event_id.as_str(), x.source_number.as_str(), x.source_kind.as_str())).collect();
        // O Business não é mais o 4497: a resposta ao envio feito por ele não entra. O envio de antes da
        // primeira detecção entra pelo cadastro, com o número gravado no envio (não é troca de número).
        assert_eq!(resumo, vec![("envio_pelo_0366", "554799200366", "notificacao"), ("envio_sem_deteccao", "5547999200366", "cadastro")]);
        // A aba mostra o número atual de cada WhatsApp, não o histórico.
        let atuais: Vec<(String, u32, String)> = db.wa_identities().unwrap().into_iter().map(|w| (w.package, w.user, w.phone)).collect();
        assert_eq!(atuais, vec![(W4B.to_string(), 0, "554799200366".to_string())]);
    }

    #[test]
    fn envio_antigo_sem_pacote_so_casa_com_whatsapp_normal() {
        let fx = fixture("antigo");
        let db = &fx.db;
        // Disparo de antes desta versão: sem pacote nem usuário gravados.
        enviado(&fx, fx.c19, (fx.dev22, "", 0), "+5527999990001", "2026-11-17 12:00:00", "554799200366");
        // Resposta no Business ou no clone não é dele.
        resposta(&fx, "business", "usb22", "Esfera 5527999990001", "2026-11-17 12:01:00", (W4B, 0));
        resposta(&fx, "clone", "usb22", "Esfera 5527999990001", "2026-11-17 12:02:00", (W, 10));
        assert!(ids(db, "2026-11-17").is_empty());
        // No WhatsApp normal entra: pelo caminho antigo (`remember_reply`) e resposta gravada antes desta versão (pacote vazio).
        db.remember_reply("normal", 1, "usb22", "Esfera 5527999990001", "2026-11-17 12:03:00", "boa tarde").unwrap();
        db.conn().execute("INSERT INTO ESF_ReplyInbound(EventId,DeviceId,PhoneDigits,ReceivedAt,Text) VALUES('sem_pacote',?1,'2799990001','2026-11-17 12:04:00','tudo bem')", params![fx.dev22]).unwrap();
        let r = db.detected_replies("2026-11-17").unwrap();
        let resumo: Vec<(&str, &str, u32, &str, &str)> = r.iter().map(|x| (x.event_id.as_str(), x.package.as_str(), x.user, x.source_number.as_str(), x.source_kind.as_str())).collect();
        assert_eq!(resumo, vec![("normal", W, 0, "554799200366", "cadastro"), ("sem_pacote", W, 0, "554799200366", "cadastro")]);
        // Resposta sem pacote também é do WhatsApp normal: não casa com disparo pelo Business.
        enviado(&fx, fx.c19, (fx.dev22, W4B, 0), "+5527999990002", "2026-11-17 12:00:00", "554799254497");
        db.conn().execute("INSERT INTO ESF_ReplyInbound(EventId,DeviceId,PhoneDigits,ReceivedAt,Text) VALUES('sem_pacote_business',?1,'2799990002','2026-11-17 12:05:00','oi')", params![fx.dev22]).unwrap();
        assert_eq!(ids(db, "2026-11-17"), vec!["normal", "sem_pacote"]);
    }
}

#[cfg(test)]
mod network_profile_tests {
    use super::*;

    #[test]
    fn migracao_e_persistencia_completa_do_network_profile_gateway() {
        let path = std::env::temp_dir().join(format!("esfera_netprof_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        // Simula banco legado sem as novas colunas de gateway.
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE ESF_NetworkProfile (
                    DeviceId INTEGER PRIMARY KEY,
                    Mode TEXT NOT NULL DEFAULT 'direto',
                    ProxyUrl TEXT NOT NULL DEFAULT '',
                    AllowedEgressIps TEXT NOT NULL DEFAULT '',
                    BatchSize INTEGER NOT NULL DEFAULT 10,
                    Status TEXT NOT NULL DEFAULT 'ativo',
                    PauseReason TEXT NOT NULL DEFAULT '',
                    LastEgressIp TEXT NOT NULL DEFAULT '',
                    LastEgressAt TEXT NOT NULL DEFAULT '',
                    LastEgressResult TEXT NOT NULL DEFAULT '',
                    ConsecutiveFailures INTEGER NOT NULL DEFAULT 0,
                    UpdatedAt TEXT NOT NULL DEFAULT (datetime('now'))
                );"
            ).unwrap();
        }
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let def = db.get_network_profile(99);
        assert_eq!(def.mode, "direto");
        assert_eq!(def.batch_size, DEFAULT_BATCH_SIZE);
        assert_eq!(DEFAULT_GATEWAY_BATCH_SIZE, 5);
        assert_eq!(def.rotation_policy, "manual");
        assert!(!def.uses_gateway());

        let input = NetworkProfileInput {
            mode: "gateway",
            proxy_url: "socks5://user:pass@1.2.3.4:1080",
            allowed_egress_ips: "",
            batch_size: DEFAULT_GATEWAY_BATCH_SIZE,
            vpn_package: DEFAULT_VPN_PACKAGE,
            vpn_tunnel: "",
            lockdown: true,
            proxy_pool: "socks5://u:p@1.1.1.1:1080\nsocks5://u:p@2.2.2.2:1080",
            gateway_url: "https://187.77.243.224:8787",
            gateway_token: "tok-segredo",
            device_lan_ip: "192.168.1.105",
            rotate_webhook_url: "https://modem.local/rotate",
            rotation_policy: "on_batch",
            forbidden_egress_ips: "177.10.20.30",
        };
        db.upsert_network_profile_full(1, &input).unwrap();
        let loaded = db.get_network_profile(1);
        assert!(loaded.is_isolated());
        assert!(loaded.uses_gateway());
        assert!(!loaded.captures_all_traffic());
        assert_eq!(loaded.batch_size, 5);
        assert_eq!(loaded.gateway_url, "https://187.77.243.224:8787");
        assert_eq!(loaded.gateway_token, "tok-segredo");
        assert_eq!(loaded.device_lan_ip, "192.168.1.105");
        assert_eq!(loaded.rotate_webhook_url, "https://modem.local/rotate");
        assert_eq!(loaded.rotation_policy, "on_batch");
        assert_eq!(loaded.forbidden_egress_ips, "177.10.20.30");
        assert_eq!(loaded.current_proxy_index, 0);

        db.advance_proxy_index(1, 1).unwrap();
        assert_eq!(db.get_network_profile(1).current_proxy_index, 1);

        drop(db);
        let _ = std::fs::remove_file(path);
    }
}

#[cfg(test)]
mod extra_fields_tests {
    use super::{Campaign, Database};
    use rusqlite::params;
    use std::collections::HashMap;

    fn temp_db(tag: &str) -> Database {
        let path = std::env::temp_dir().join(format!("esfera_extra_fields_{}_{}.db", tag, std::process::id()));
        let _ = std::fs::remove_file(&path);
        Database::init(path.to_string_lossy().as_ref()).expect("db")
    }

    fn campanha(db: &Database) -> i32 {
        db.create_campaign(&Campaign { id: 0, return_number: String::new(), name: "Teste".into(), greeting: "Olá".into(), message: "Corpo".into(), closing: "SAIR".into(), delay_min: 30, delay_max: 60, use_spintax: false, use_ai: false, ai_model: String::new(), ai_provider: String::new(), ai_prompt: String::new(), device_ids: vec![], status: "draft".into(), contacts_count: 0, sent_count: 0, failed_count: 0, company_id: 1, updated_at: String::new(), pause_reason: None }).unwrap()
    }

    fn campos(pares: &[(&str, &str)]) -> HashMap<String, String> {
        pares.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect()
    }

    #[test]
    fn extra_fields_migracao_preserva_contatos_antigos() {
        let path = std::env::temp_dir().join(format!("esfera_extra_fields_old_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let conn = rusqlite::Connection::open(&path).unwrap();
            // Esquema da versão anterior: tudo menos ExtraFieldsJson.
            conn.execute_batch("CREATE TABLE ESF_Contact (ContactId INTEGER PRIMARY KEY AUTOINCREMENT, CampaignId INTEGER NOT NULL, ContactName TEXT DEFAULT '', Phone TEXT NOT NULL, Status TEXT NOT NULL DEFAULT 'pending', DeviceId TEXT DEFAULT '', RetryCount INTEGER NOT NULL DEFAULT 0, CustomMessage TEXT DEFAULT '', SentAt TEXT, ExcluidoEm TEXT DEFAULT NULL, CreatedAt TEXT NOT NULL DEFAULT (datetime('now')));
                INSERT INTO ESF_Contact (CampaignId, ContactName, Phone) VALUES (7, 'Contato Antigo', '5500000000001');").unwrap();
        }
        let db = Database::init(path.to_string_lossy().as_ref()).expect("db");
        let contatos = db.get_contacts(7);
        assert_eq!(contatos.len(), 1);
        assert!(contatos[0].extra_fields.is_empty());
        // NULL e texto vazio também viram mapa vazio.
        db.conn().execute("UPDATE ESF_Contact SET ExtraFieldsJson=NULL", []).unwrap();
        assert!(db.get_contacts(7)[0].extra_fields.is_empty());
        db.conn().execute("UPDATE ESF_Contact SET ExtraFieldsJson=''", []).unwrap();
        assert!(db.get_contacts(7)[0].extra_fields.is_empty());
        assert_eq!(db.campaign_sheet_columns(7).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn extra_fields_importa_e_devolve_as_colunas() {
        let db = temp_db("import");
        let id = campanha(&db);
        db.import_contacts_with_fields(id, vec![
            ("Contato A".into(), "5500000000001".into(), campos(&[("Data Convidada", "10/12"), ("Razão Social", "Empresa Teste A")])),
            ("Contato B".into(), "5500000000002".into(), campos(&[("Data Convidada", ""), ("Unidade", "Centro")])),
        ]).unwrap();
        let contatos = db.get_contacts(id);
        assert_eq!(contatos[0].extra_fields.get("Data Convidada").map(String::as_str), Some("10/12"));
        assert_eq!(contatos[1].extra_fields.get("Unidade").map(String::as_str), Some("Centro"));
        assert_eq!(db.try_get_next_pending_contact(id).unwrap().unwrap().extra_fields.get("Razão Social").map(String::as_str), Some("Empresa Teste A"));
        assert_eq!(db.get_pending_contacts(id, 10)[1].extra_fields.len(), 2);
        assert_eq!(db.try_get_pending_contact_after(id, contatos[0].id).unwrap().unwrap().extra_fields.get("Unidade").map(String::as_str), Some("Centro"));
        assert_eq!(db.campaign_sheet_columns(id).unwrap(), vec!["Data Convidada", "Razão Social", "Unidade"]);
        // A importação antiga (nome, telefone) segue funcionando, sem colunas.
        db.import_contacts(id, vec![("Contato C".into(), "5500000000003".into())]).unwrap();
        let pendentes = db.get_pending_contacts(id, 10);
        assert_eq!(pendentes.len(), 1);
        assert!(pendentes[0].extra_fields.is_empty());
        assert_eq!(db.campaign_sheet_columns(id).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn extra_fields_bloqueio_sai_da_fila_sem_gastar_chip() {
        let db = temp_db("blocked");
        let id = campanha(&db);
        db.import_contacts_with_fields(id, vec![
            ("Contato A".into(), "5500000000001".into(), campos(&[("Data Convidada", "")])),
        ]).unwrap();
        let c = db.try_get_next_pending_contact(id).unwrap().unwrap();
        let tentativas = |db: &Database| db.conn().query_row("SELECT COUNT(*) FROM ESF_ChipAttempt", [], |r| r.get::<_, i64>(0)).unwrap();
        let antes = tentativas(&db);
        db.mark_contact_blocked_missing_var(c.id, id, "variável sem valor: [DATA CONVIDADA]").unwrap();
        assert_eq!(tentativas(&db), antes);
        assert!(!db.has_pending_contact(id));
        assert!(db.try_get_next_pending_contact(id).unwrap().is_none());
        let (status, motivo): (String, String) = db.conn().query_row(
            "SELECT Status, CustomMessage FROM ESF_Contact WHERE ContactId=?1", params![c.id], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!(status, "blocked_missing_var");
        assert!(motivo.contains("[DATA CONVIDADA]"));
        // Contato já enviado não é rebaixado.
        db.update_contact_status(c.id, "sent").unwrap();
        db.mark_contact_blocked_missing_var(c.id, id, "outro").unwrap();
        assert_eq!(db.get_contacts(id)[0].status, "sent");
    }
}

#[cfg(test)]
mod regua_retorno_tests {
    use super::*;

    struct Fx { db: Database, chip: i64, dev: i32 }

    fn fixture(nome: &str) -> Fx {
        let path = std::env::temp_dir().join(format!("esfera_regua_ret_{}_{}.db", nome, std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.conn().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId) VALUES('usbR','R',1,'ESF-R')", []).unwrap();
        let dev = db.get_all_devices().into_iter().find(|d| d.serial == "usbR").unwrap().id;
        let chip = db.add_chip(dev, "4799990366", "RESERVA").unwrap() as i64;
        Fx { db, chip, dev }
    }

    fn campanha(fx: &Fx, nome: &str, credor: i32) -> i32 {
        fx.db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status,SelectedDevices,ReturnNumber,KonfiansaCredor) VALUES(?1,'Oi',1,'running','[\"ESF-R\"]','*',?2)",
            params![nome, credor]).unwrap();
        fx.db.conn().last_insert_rowid() as i32
    }

    fn enviado(fx: &Fx, campaign: i32, phone: &str, at: &str) {
        fx.db.conn().execute("INSERT INTO ESF_Contact(CampaignId,ContactName,Phone,Status,SentAt) VALUES(?1,'Cliente',?2,'sent',?3)", params![campaign, phone, at]).unwrap();
        fx.db.conn().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt,SourceNumber,SourceDeviceId,TargetNumber,CompletedAt)
            VALUES(?1,1,?2,?3,'enviado',?4,'554799990366',?5,?6,?4)",
            params![fx.chip, campaign, Database::opt_out_key(phone), at, fx.dev, normalize_brazil_phone(phone).unwrap()]).unwrap();
    }

    #[test]
    fn return_replies_mesmo_credor_roteia_pelo_envio_mais_recente() {
        let fx = fixture("mesmo_credor");
        let c15 = campanha(&fx, "REGUA 15D", 598);
        let c30 = campanha(&fx, "REGUA 30D", 598);
        enviado(&fx, c15, "+5527999990001", "2026-11-10 12:00:00");
        enviado(&fx, c30, "+5527999990001", "2026-11-20 12:00:00");
        fx.db.remember_reply("r1", 1, "usbR", "Esfera 5527999990001", "2026-11-20 12:30:00", "Já paguei").unwrap();
        let r = fx.db.return_replies("2026-11-01").unwrap();
        assert_eq!(r.iter().map(|x| x.campaign_id).collect::<Vec<_>>(), vec![c30], "15d seguido de 30d: vai para o envio mais recente");
    }

    #[test]
    fn return_replies_credores_diferentes_ou_desconhecidos_continuam_descartados() {
        let fx = fixture("credores");
        let tecno = campanha(&fx, "TECNOPONTO", 598);
        let outro = campanha(&fx, "OUTRO", 777);
        enviado(&fx, tecno, "+5527999990002", "2026-11-10 12:00:00");
        enviado(&fx, outro, "+5527999990002", "2026-11-11 12:00:00");
        fx.db.remember_reply("r2", 1, "usbR", "Esfera 5527999990002", "2026-11-11 12:30:00", "oi").unwrap();
        assert!(fx.db.return_replies("2026-11-01").unwrap().is_empty(), "credores diferentes: não dá para saber a qual responde");
        let a = campanha(&fx, "SEM CREDOR A", 0);
        let b = campanha(&fx, "SEM CREDOR B", 0);
        enviado(&fx, a, "+5527999990003", "2026-11-10 12:00:00");
        enviado(&fx, b, "+5527999990003", "2026-11-11 12:00:00");
        fx.db.remember_reply("r3", 1, "usbR", "Esfera 5527999990003", "2026-11-11 12:30:00", "oi").unwrap();
        assert!(fx.db.return_replies("2026-11-01").unwrap().is_empty(), "credor desconhecido (0) não agrupa");
        // Um só envio continua valendo como antes.
        enviado(&fx, a, "+5527999990004", "2026-11-12 12:00:00");
        fx.db.remember_reply("r4", 1, "usbR", "Esfera 5527999990004", "2026-11-12 12:30:00", "oi").unwrap();
        assert_eq!(fx.db.return_replies("2026-11-01").unwrap().iter().map(|x| x.campaign_id).collect::<Vec<_>>(), vec![a]);
    }

    #[test]
    fn is_opted_out_any_company_acha_descadastro_de_outra_empresa() {
        let fx = fixture("optout_global");
        assert!(!fx.db.is_opted_out_any_company("+55 75 98805-2539"));
        fx.db.conn().execute("INSERT INTO ESF_OptOut(CompanyId,PhoneDigits,Reason) VALUES(7,?1,'SAIR')", params![Database::opt_out_key("5575988052539")]).unwrap();
        assert!(fx.db.is_opted_out_any_company("+55 75 98805-2539"), "descadastro em qualquer empresa vale para a régua");
        assert!(fx.db.is_opted_out_any_company("557588052539"), "com e sem o 9");
        assert!(!fx.db.is_opted_out_any_company("5575988050000"));
    }
}

// ============================================================
// RÉGUA AO VIVO 15d/30d (carteira da Marcela): configuração, fila e registro
// ============================================================

/// Configuração da régua (linha única). Padrão seguro: desligada, simulação e 30d com confirmação.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveCadenceConfig {
    pub enabled: bool,
    pub dry_run: bool,
    /// "confirm" (Confirmar lote) ou "auto" (Automático), só para o 30d.
    pub mode_30d: String,
    pub device_ids: Vec<String>,
    pub template_15d: String,
    pub template_30d: String,
    pub company_id: i32,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub updated_by: String,
}

impl Default for LiveCadenceConfig {
    fn default() -> Self {
        LiveCadenceConfig {
            enabled: false,
            dry_run: true,
            mode_30d: "confirm".into(),
            device_ids: vec![],
            template_15d: crate::live_cadence::DEFAULT_TEMPLATE_15D.into(),
            template_30d: crate::live_cadence::DEFAULT_TEMPLATE_30D.into(),
            company_id: 1,
            updated_at: String::new(),
            updated_by: String::new(),
        }
    }
}

/// Item da fila da régua: um processo, um estágio, uma assinatura de títulos.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveCadenceItem {
    pub item_id: i64,
    pub processo: i64,
    pub situacao: i32,
    pub cnpj: String,
    pub empresa: String,
    pub stage: String,
    pub phone: String,
    pub titulos: Vec<String>,
    pub signature: String,
    pub message: String,
    /// dry_run | pending_approval | approved | sent | skipped | sem_whatsapp | failed | incerto | bloqueado
    /// | fora_da_varredura (aberto que a última varredura não achou mais; volta se ela achar de novo)
    pub status: String,
    pub reason: String,
    pub created_at: String,
    pub updated_at: String,
    pub sent_at: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveCadenceLog {
    pub created_at: String,
    pub level: String,
    pub event: String,
    pub detail: String,
}

/// Status que já usaram a assinatura (nunca repetem o envio): enviado ou incerto.
const CADENCE_DONE: [&str; 2] = ["sent", "incerto"];

const CADENCE_ITEM_COLS: &str = "ItemId,Processo,Situacao,Cnpj,Empresa,Stage,Phone,TitulosJson,Signature,Message,Status,Reason,CreatedAt,UpdatedAt,SentAt";

fn cadence_item_row(r: &rusqlite::Row) -> rusqlite::Result<LiveCadenceItem> {
    let titulos: String = r.get(7)?;
    Ok(LiveCadenceItem {
        item_id: r.get(0)?, processo: r.get(1)?, situacao: r.get(2)?, cnpj: r.get(3)?, empresa: r.get(4)?, stage: r.get(5)?,
        phone: r.get(6)?, titulos: serde_json::from_str(&titulos).unwrap_or_default(), signature: r.get(8)?, message: r.get(9)?,
        status: r.get(10)?, reason: r.get(11)?, created_at: r.get(12)?, updated_at: r.get(13)?, sent_at: r.get(14)?,
    })
}

impl Database {
    fn ensure_live_cadence_tables(&self) {
        let _ = self.conn().execute_batch(
            "CREATE TABLE IF NOT EXISTS ESF_LiveCadenceConfig (
                Id INTEGER PRIMARY KEY CHECK (Id = 1), Json TEXT NOT NULL, UpdatedAt TEXT NOT NULL DEFAULT (datetime('now')), UpdatedBy TEXT NOT NULL DEFAULT '');
             CREATE TABLE IF NOT EXISTS ESF_LiveCadenceItem (
                ItemId INTEGER PRIMARY KEY AUTOINCREMENT, Processo INTEGER NOT NULL, Situacao INTEGER NOT NULL DEFAULT 0,
                Cnpj TEXT NOT NULL DEFAULT '', Empresa TEXT NOT NULL DEFAULT '', Stage TEXT NOT NULL, Phone TEXT NOT NULL DEFAULT '',
                TitulosJson TEXT NOT NULL DEFAULT '[]', Signature TEXT NOT NULL, Message TEXT NOT NULL DEFAULT '',
                Status TEXT NOT NULL, Reason TEXT NOT NULL DEFAULT '', CreatedAt TEXT NOT NULL DEFAULT (datetime('now')),
                UpdatedAt TEXT NOT NULL DEFAULT (datetime('now')), SentAt TEXT, ContactId INTEGER, HistoryRef TEXT NOT NULL DEFAULT '');
             CREATE UNIQUE INDEX IF NOT EXISTS idx_live_cadence_item_key ON ESF_LiveCadenceItem(Processo, Stage, Signature);
             CREATE INDEX IF NOT EXISTS idx_live_cadence_item_status ON ESF_LiveCadenceItem(Status, UpdatedAt);
             CREATE TABLE IF NOT EXISTS ESF_LiveCadenceLog (
                LogId INTEGER PRIMARY KEY AUTOINCREMENT, CreatedAt TEXT NOT NULL DEFAULT (datetime('now')),
                Level TEXT NOT NULL, Event TEXT NOT NULL, Detail TEXT NOT NULL DEFAULT '');",
        );
    }

    /// Configuração salva (ou o padrão seguro).
    pub fn live_cadence_config(&self) -> LiveCadenceConfig {
        self.ensure_live_cadence_tables();
        self.conn()
            .query_row("SELECT Json, UpdatedAt, UpdatedBy FROM ESF_LiveCadenceConfig WHERE Id=1", [], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
            })
            .ok()
            .and_then(|(json, at, by)| serde_json::from_str::<LiveCadenceConfig>(&json).ok().map(|mut c| { c.updated_at = at; c.updated_by = by; c }))
            .unwrap_or_default()
    }

    pub fn save_live_cadence_config(&self, cfg: &LiveCadenceConfig, user: &str) -> Result<(), String> {
        self.ensure_live_cadence_tables();
        let json = serde_json::to_string(cfg).map_err(|e| e.to_string())?;
        self.conn().execute(
            "INSERT INTO ESF_LiveCadenceConfig(Id,Json,UpdatedAt,UpdatedBy) VALUES(1,?1,datetime('now'),?2)
             ON CONFLICT(Id) DO UPDATE SET Json=excluded.Json, UpdatedAt=excluded.UpdatedAt, UpdatedBy=excluded.UpdatedBy",
            params![json, user],
        ).map_err(|e| e.to_string())?;
        Ok(())
    }

    /// Registro da régua (sem telefone nem documento no texto).
    pub fn live_cadence_log(&self, level: &str, event: &str, detail: &str) {
        self.ensure_live_cadence_tables();
        let _ = self.conn().execute("INSERT INTO ESF_LiveCadenceLog(Level,Event,Detail) VALUES(?1,?2,?3)", params![level, event, detail]);
    }

    pub fn live_cadence_logs(&self, limit: i64) -> Vec<LiveCadenceLog> {
        self.ensure_live_cadence_tables();
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare("SELECT CreatedAt,Level,Event,Detail FROM ESF_LiveCadenceLog ORDER BY LogId DESC LIMIT ?1") else { return vec![]; };
        stmt.query_map(params![limit], |r| Ok(LiveCadenceLog { created_at: r.get(0)?, level: r.get(1)?, event: r.get(2)?, detail: r.get(3)? }))
            .map(|rows| rows.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    /// (processo, estágio, assinatura) já enviados ou incertos: nunca repetem.
    pub fn live_cadence_sent_signatures(&self) -> std::collections::HashSet<(i64, String, String)> {
        self.ensure_live_cadence_tables();
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare("SELECT Processo, Stage, Signature FROM ESF_LiveCadenceItem WHERE Status IN ('sent','incerto')") else { return Default::default(); };
        stmt.query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?)))
            .map(|rows| rows.filter_map(|r| r.ok()).collect())
            .unwrap_or_default()
    }

    /// Último envio da régua por CNPJ (data local do envio).
    pub fn live_cadence_recent_cnpj_sends(&self) -> std::collections::HashMap<String, chrono::NaiveDate> {
        self.ensure_live_cadence_tables();
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare("SELECT Cnpj, max(date(SentAt,'localtime')) FROM ESF_LiveCadenceItem WHERE Status IN ('sent','incerto') AND SentAt IS NOT NULL GROUP BY Cnpj") else { return Default::default(); };
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .map(|rows| rows.filter_map(|r| r.ok())
                .filter_map(|(c, d)| chrono::NaiveDate::parse_from_str(&d, "%Y-%m-%d").ok().map(|d| (c, d)))
                .collect())
            .unwrap_or_default()
    }

    /// Telefone descartado pela régua: descadastro em qualquer empresa ou sem WhatsApp em
    /// qualquer empresa. Falha fechada.
    pub fn live_cadence_excluded_phone(&self, phone: &str) -> bool {
        let key = Self::opt_out_key(phone);
        if key.is_empty() { return true; }
        self.is_opted_out_any_company(phone)
            || self.conn().query_row("SELECT EXISTS(SELECT 1 FROM ESF_NoWhatsApp WHERE PhoneDigits=?1)", params![key], |r| r.get::<_, bool>(0)).unwrap_or(true)
    }

    pub fn live_cadence_item(&self, item_id: i64) -> Option<LiveCadenceItem> {
        self.ensure_live_cadence_tables();
        self.conn().query_row(&format!("SELECT {} FROM ESF_LiveCadenceItem WHERE ItemId=?1", CADENCE_ITEM_COLS), params![item_id], cadence_item_row).ok()
    }

    pub fn live_cadence_items(&self, limit: i64) -> Vec<LiveCadenceItem> {
        self.ensure_live_cadence_tables();
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare(&format!("SELECT {} FROM ESF_LiveCadenceItem ORDER BY UpdatedAt DESC, ItemId DESC LIMIT ?1", CADENCE_ITEM_COLS)) else { return vec![]; };
        stmt.query_map(params![limit], cadence_item_row).map(|rows| rows.filter_map(|r| r.ok()).collect()).unwrap_or_default()
    }

    pub fn live_cadence_items_with_status(&self, status: &str) -> Vec<LiveCadenceItem> {
        self.ensure_live_cadence_tables();
        let conn = self.conn();
        let Ok(mut stmt) = conn.prepare(&format!("SELECT {} FROM ESF_LiveCadenceItem WHERE Status=?1 ORDER BY ItemId", CADENCE_ITEM_COLS)) else { return vec![]; };
        stmt.query_map(params![status], cadence_item_row).map(|rows| rows.filter_map(|r| r.ok()).collect()).unwrap_or_default()
    }

    /// Grava a decisão na fila. Regras: enviado/incerto/pulado nunca mudam; aprovado só continua
    /// aprovado se o telefone for o mesmo (troca de telefone volta para aprovação quando o novo
    /// status pede aprovação); pendente/simulação/falha/sem WhatsApp recebem o novo estado.
    pub fn live_cadence_upsert_item(
        &self,
        processo: i64,
        situacao: i32,
        cnpj: &str,
        empresa: &str,
        stage: &str,
        phone: &str,
        titulos: &[String],
        signature: &str,
        message: &str,
        status: &str,
    ) -> Result<i64, String> {
        self.ensure_live_cadence_tables();
        let conn = self.conn();
        let titulos_json = serde_json::to_string(titulos).map_err(|e| e.to_string())?;
        let atual: Option<(i64, String, String)> = conn.query_row(
            "SELECT ItemId, Status, Phone FROM ESF_LiveCadenceItem WHERE Processo=?1 AND Stage=?2 AND Signature=?3",
            params![processo, stage, signature], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        ).optional().map_err(|e| e.to_string())?;
        let Some((id, st, fone)) = atual else {
            conn.execute(
                "INSERT INTO ESF_LiveCadenceItem(Processo,Situacao,Cnpj,Empresa,Stage,Phone,TitulosJson,Signature,Message,Status) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
                params![processo, situacao, cnpj, empresa, stage, phone, titulos_json, signature, message, status],
            ).map_err(|e| e.to_string())?;
            return Ok(conn.last_insert_rowid());
        };
        if CADENCE_DONE.contains(&st.as_str()) || st == "skipped" {
            return Ok(id);
        }
        if st == "approved" && fone == phone {
            // Preserva a base aprovada para o fallback na hora do envio.
            conn.execute("UPDATE ESF_LiveCadenceItem SET Situacao=?2, UpdatedAt=datetime('now') WHERE ItemId=?1", params![id, situacao]).map_err(|e| e.to_string())?;
            return Ok(id);
        }
        conn.execute(
            "UPDATE ESF_LiveCadenceItem SET Situacao=?2,Cnpj=?3,Empresa=?4,Phone=?5,TitulosJson=?6,Message=?7,Status=?8,Reason='',UpdatedAt=datetime('now') WHERE ItemId=?1",
            params![id, situacao, cnpj, empresa, phone, titulos_json, message, status],
        ).map_err(|e| e.to_string())?;
        Ok(id)
    }

    /// Muda o status de um item que esteja num dos status `from`. Devolve se mudou.
    pub fn live_cadence_set_status(&self, item_id: i64, from: &[&str], to: &str, reason: &str) -> Result<bool, String> {
        self.ensure_live_cadence_tables();
        let atual: Option<String> = self.conn().query_row("SELECT Status FROM ESF_LiveCadenceItem WHERE ItemId=?1", params![item_id], |r| r.get(0))
            .optional().map_err(|e| e.to_string())?;
        match atual {
            Some(st) if from.contains(&st.as_str()) => {
                let sent = if to == "sent" || to == "incerto" { ", SentAt=datetime('now')" } else { "" };
                self.conn().execute(&format!("UPDATE ESF_LiveCadenceItem SET Status=?2, Reason=?3, UpdatedAt=datetime('now'){} WHERE ItemId=?1", sent),
                    params![item_id, to, reason]).map_err(|e| e.to_string())?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    /// Fim de uma varredura com sucesso: item aberto (aprovado ou aguardando aprovação) cuja chave
    /// (processo, estágio, assinatura) a varredura não achou mais sai da fila como
    /// `fora_da_varredura`, com o motivo dado por `motivo` (ex.: `virou_30d`, `ja_pago`). Se a
    /// varredura voltar a achar a mesma chave, `live_cadence_upsert_item` devolve o item à fila.
    pub fn live_cadence_retire_unseen(
        &self,
        seen: &std::collections::HashSet<(i64, String, String)>,
        motivo: &dyn Fn(i64, &str) -> String,
    ) -> Result<usize, String> {
        self.ensure_live_cadence_tables();
        let conn = self.conn();
        let abertos: Vec<(i64, i64, String, String)> = {
            let mut st = conn.prepare("SELECT ItemId, Processo, Stage, Signature FROM ESF_LiveCadenceItem WHERE Status IN ('approved','pending_approval')")
                .map_err(|e| e.to_string())?;
            let rows = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).map_err(|e| e.to_string())?;
            rows.flatten().collect()
        };
        let mut n = 0;
        for (id, processo, stage, signature) in abertos {
            if seen.contains(&(processo, stage.clone(), signature)) { continue; }
            n += conn.execute(
                "UPDATE ESF_LiveCadenceItem SET Status='fora_da_varredura', Reason=?2, UpdatedAt=datetime('now') WHERE ItemId=?1 AND Status IN ('approved','pending_approval')",
                params![id, motivo(processo, &stage)],
            ).map_err(|e| e.to_string())?;
        }
        Ok(n)
    }

    /// Aprova itens de 30d pendentes. Devolve quantos foram aprovados.
    pub fn live_cadence_approve(&self, item_ids: &[i64], user: &str) -> Result<usize, String> {
        let mut n = 0;
        for id in item_ids {
            if self.live_cadence_set_status(*id, &["pending_approval"], "approved", &format!("aprovado por {}", user))? { n += 1; }
        }
        Ok(n)
    }

    /// Pula um item que ainda não saiu.
    pub fn live_cadence_skip(&self, item_id: i64, user: &str) -> Result<bool, String> {
        self.live_cadence_set_status(item_id, &["dry_run", "pending_approval", "approved", "sem_whatsapp", "failed", "bloqueado"], "skipped", &format!("pulado por {}", user))
    }

    /// Campanha de sistema da régua (credor 598, retorno ligado para todos os números), criada uma vez.
    pub fn ensure_live_cadence_campaign(&self, company_id: i32, stage: &str) -> Result<i32, String> {
        let nome = format!("Régua Ao Vivo {} (Tecnoponto)", stage);
        let conn = self.conn();
        if let Some(id) = conn.query_row("SELECT CampaignId FROM ESF_Campaign WHERE CompanyId=?1 AND CampaignName=?2 AND ExcluidoEm IS NULL",
            params![company_id, nome], |r| r.get::<_, i32>(0)).optional().map_err(|e| e.to_string())? {
            return Ok(id);
        }
        conn.execute(
            "INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status,SelectedDevices,ReturnNumber,KonfiansaCredor) VALUES(?1,'',?2,'system','[]','*',?3)",
            params![nome, company_id, crate::live_cadence::MARCELA_CREDOR],
        ).map_err(|e| e.to_string())?;
        Ok(conn.last_insert_rowid() as i32)
    }

    /// Estágio do último item enviado pela régua (para alternar 15d e 30d).
    pub fn live_cadence_last_sent_stage(&self) -> Option<String> {
        self.ensure_live_cadence_tables();
        self.conn().query_row("SELECT Stage FROM ESF_LiveCadenceItem WHERE Status='sent' ORDER BY SentAt DESC, ItemId DESC LIMIT 1", [], |r| r.get(0)).optional().ok().flatten()
    }

    /// Campanha de sistema do estágio, sem criar (o painel não pode inventar campanha vazia).
    pub fn live_cadence_campaign_id(&self, company_id: i32, stage: &str) -> Option<i32> {
        self.conn().query_row("SELECT CampaignId FROM ESF_Campaign WHERE CompanyId=?1 AND CampaignName=?2 AND ExcluidoEm IS NULL",
            params![company_id, format!("Régua Ao Vivo {} (Tecnoponto)", stage)], |r| r.get::<_, i32>(0)).optional().ok().flatten()
    }

    /// Contagem da fila inteira por estágio e status (o painel não pode olhar só os últimos itens).
    pub fn live_cadence_stage_counts(&self) -> std::collections::BTreeMap<String, std::collections::BTreeMap<String, usize>> {
        self.ensure_live_cadence_tables();
        let mut out: std::collections::BTreeMap<String, std::collections::BTreeMap<String, usize>> = Default::default();
        let conn = self.conn();
        let Ok(mut st) = conn.prepare("SELECT Stage, Status, COUNT(*) FROM ESF_LiveCadenceItem GROUP BY Stage, Status") else { return out };
        if let Ok(rows) = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?))) {
            for (stage, status, n) in rows.flatten() { out.entry(stage).or_default().insert(status, n as usize); }
        }
        out
    }

    /// Último envio confirmado de cada aparelho numa campanha (segundos desde a época, UTC).
    pub fn campaign_device_last_sent(&self, campaign_id: i32) -> Vec<DeviceLastSent> {
        let conn = self.conn();
        let Ok(mut st) = conn.prepare(
            "SELECT coalesce(a.SourceDeviceId,(SELECT c.DeviceId FROM ESF_Chip c WHERE c.ChipId=a.ChipId),0),
                    CAST(strftime('%s',MAX(a.CreatedAt)) AS INTEGER), COUNT(*)
               FROM ESF_ChipAttempt a
              WHERE a.CampaignId=?1 AND a.Purpose='campaign' AND a.Outcome='enviado'
              GROUP BY 1") else { return vec![] };
        st.query_map(params![campaign_id], |r| Ok(DeviceLastSent { device_id: r.get(0)?, last_sent_at: r.get(1)?, total_sent: r.get(2)? }))
            .map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    /// Posse do devedor para a régua (Item 67): aparelho da última resposta recebida dele
    /// (`ESF_ReplyInbound`) e aparelho do último envio confirmado a ele (`ESF_ChipAttempt`).
    pub fn cadence_debtor_posse(&self, phone: &str) -> crate::live_cadence::DebtorPosse {
        let key = Self::opt_out_key(phone);
        if key.is_empty() { return Default::default(); }
        let conn = self.conn();
        let conversation_device = conn.query_row(
            "SELECT DeviceId FROM ESF_ReplyInbound WHERE PhoneDigits=?1 ORDER BY ReceivedAt DESC, rowid DESC LIMIT 1",
            params![key], |r| r.get::<_, i32>(0)).optional().ok().flatten();
        let last_send_device = conn.query_row(
            "SELECT SourceDeviceId FROM ESF_ChipAttempt WHERE PhoneDigits=?1 AND Outcome='enviado' AND SourceDeviceId IS NOT NULL ORDER BY AttemptId DESC LIMIT 1",
            params![key], |r| r.get::<_, i32>(0)).optional().ok().flatten();
        crate::live_cadence::DebtorPosse { conversation_device, last_send_device }
    }

    /// Por aparelho da empresa (`rowid`): (negociador com sessão aprovada ou ativa agora,
    /// aparelho vinculado a um colaborador).
    pub fn cadence_negotiator_devices(&self, company_id: i32) -> std::collections::HashMap<i32, (bool, bool)> {
        let conn = self.conn();
        let Ok(mut st) = conn.prepare(
            "SELECT d.rowid,
                    EXISTS(SELECT 1 FROM ESF_DevicePermissionRequest pr WHERE (pr.AdbDeviceId=d.AdbDeviceId OR pr.AdbDeviceId=d.EsferaDeviceId) AND pr.Status IN ('approved','active')),
                    EXISTS(SELECT 1 FROM ESF_DeviceAssignment da WHERE da.AdbDeviceId=d.AdbDeviceId OR da.AdbDeviceId=d.EsferaDeviceId)
             FROM ESF_Device d WHERE d.CompanyId=?1") else { return Default::default() };
        st.query_map(params![company_id], |r| Ok((r.get::<_, i32>(0)?, (r.get::<_, bool>(1)?, r.get::<_, bool>(2)?))))
            .map(|rows| rows.flatten().collect()).unwrap_or_default()
    }

    /// O aparelho recebeu resposta de algum devedor nos últimos `days` dias (conversa humana em curso).
    /// Erro ao ler conta como conversa (falha fechada: aparelho de negociador fica fora).
    pub fn cadence_device_recent_reply(&self, device_id: i32, days: u32) -> bool {
        self.conn().query_row(
            "SELECT EXISTS(SELECT 1 FROM ESF_ReplyInbound WHERE DeviceId=?1 AND ReceivedAt>=datetime('now',?2))",
            params![device_id, format!("-{} days", days)], |r| r.get::<_, bool>(0)).unwrap_or(true)
    }

    /// Avisos da régua tentados hoje (dia local) pelo aparelho, para o rodízio justo.
    pub fn cadence_load_today(&self, device_id: i32) -> i64 {
        self.conn().query_row(
            "SELECT count(*) FROM ESF_ChipAttempt a JOIN ESF_Campaign c ON c.CampaignId=a.CampaignId
             WHERE a.SourceDeviceId=?1 AND c.CampaignName LIKE 'Régua Ao Vivo %' AND c.Status='system'
               AND date(a.CreatedAt,'localtime')=date('now','localtime')",
            params![device_id], |r| r.get(0)).unwrap_or(0)
    }

    /// Envio confirmado: contato enviado na campanha de sistema (para retornos e relatório) e item fechado.
    pub fn live_cadence_mark_sent(&self, item_id: i64, campaign_id: i32, message: &str) -> Result<(), String> {
        let item = self.live_cadence_item(item_id).ok_or("item da régua não encontrado")?;
        let conn = self.conn();
        let tx = conn.unchecked_transaction().map_err(|e| e.to_string())?;
        tx.execute(
            "INSERT INTO ESF_Contact(CampaignId,ContactName,Phone,Status,SentAt,Document,SentMessage) VALUES(?1,?2,?3,'sent',datetime('now'),?4,?5)",
            params![campaign_id, item.empresa, item.phone, item.cnpj, message],
        ).map_err(|e| e.to_string())?;
        let contact = tx.last_insert_rowid();
        tx.execute(
            "UPDATE ESF_LiveCadenceItem SET Status='sent', SentAt=datetime('now'), UpdatedAt=datetime('now'), ContactId=?2, Message=?3 WHERE ItemId=?1",
            params![item_id, contact, message],
        ).map_err(|e| e.to_string())?;
        tx.execute("UPDATE ESF_Campaign SET SentContacts=(SELECT COUNT(*) FROM ESF_Contact WHERE CampaignId=?1 AND Status='sent'), TotalContacts=(SELECT COUNT(*) FROM ESF_Contact WHERE CampaignId=?1), UpdatedAt=datetime('now') WHERE CampaignId=?1",
            params![campaign_id]).map_err(|e| e.to_string())?;
        tx.commit().map_err(|e| e.to_string())
    }

    /// Referência do histórico gravado no Konfiansa (ou o erro), no item.
    pub fn live_cadence_set_history(&self, item_id: i64, history: &str) {
        let _ = self.conn().execute("UPDATE ESF_LiveCadenceItem SET HistoryRef=?2, UpdatedAt=datetime('now') WHERE ItemId=?1", params![item_id, history]);
    }
}

#[cfg(test)]
mod live_cadence_db_tests {
    use super::*;

    fn banco(nome: &str) -> Database {
        let path = std::env::temp_dir().join(format!("esfera_regua_db_{}_{}.db", nome, std::process::id()));
        let _ = std::fs::remove_file(&path);
        Database::init(path.to_string_lossy().as_ref()).unwrap()
    }

    fn item(db: &Database, stage: &str, phone: &str, status: &str) -> i64 {
        db.live_cadence_upsert_item(1, 48, "00000000000100", "EMPRESA TESTE", stage, phone, &["DP - 1 - 01/10/2026".into()], "sig1", "texto", status).unwrap()
    }

    #[test]
    fn live_cadence_config_padrao_seguro_e_salva() {
        let db = banco("config");
        let c = db.live_cadence_config();
        assert!(!c.enabled && c.dry_run && c.mode_30d == "confirm" && c.device_ids.is_empty());
        assert_eq!(c.template_30d, crate::live_cadence::DEFAULT_TEMPLATE_30D);
        let mut novo = c.clone();
        novo.enabled = true;
        novo.mode_30d = "auto".into();
        db.save_live_cadence_config(&novo, "gestor1").unwrap();
        let lido = db.live_cadence_config();
        assert!(lido.enabled && lido.mode_30d == "auto" && lido.updated_by == "gestor1");
    }

    #[test]
    fn live_cadence_fila_simulacao_aprovacao_e_troca_de_telefone() {
        let db = banco("fila");
        let id = item(&db, "30d", "5575988052539", "dry_run");
        assert_eq!(db.live_cadence_item(id).unwrap().status, "dry_run");
        // Saiu da simulação no modo Confirmar lote: vira pendente.
        assert_eq!(item(&db, "30d", "5575988052539", "pending_approval"), id);
        assert_eq!(db.live_cadence_item(id).unwrap().status, "pending_approval");
        // Novo ciclo não aprova sozinho.
        item(&db, "30d", "5575988052539", "pending_approval");
        assert_eq!(db.live_cadence_item(id).unwrap().status, "pending_approval");
        assert_eq!(db.live_cadence_approve(&[id], "gestor").unwrap(), 1);
        assert_eq!(db.live_cadence_approve(&[id], "gestor").unwrap(), 0, "aprovar duas vezes não conta");
        // Mesmo telefone: aprovado continua aprovado e a prévia não muda.
        db.live_cadence_upsert_item(1, 48, "00000000000100", "EMPRESA TESTE", "30d", "5575988052539", &[], "sig1", "outro texto", "pending_approval").unwrap();
        let it = db.live_cadence_item(id).unwrap();
        assert_eq!((it.status.as_str(), it.message.as_str()), ("approved", "texto"));
        // sem_whatsapp no telefone 1: o novo telefone exige nova aprovação no Confirmar lote.
        assert!(db.live_cadence_set_status(id, &["approved"], "sem_whatsapp", "SEM_WHATSAPP").unwrap());
        item(&db, "30d", "5575988050000", "pending_approval");
        let it = db.live_cadence_item(id).unwrap();
        assert_eq!((it.status.as_str(), it.phone.as_str()), ("pending_approval", "5575988050000"));
        // Aprovado e telefone trocado: volta para aprovação.
        db.live_cadence_approve(&[id], "gestor").unwrap();
        item(&db, "30d", "5575988051111", "pending_approval");
        assert_eq!(db.live_cadence_item(id).unwrap().status, "pending_approval");
        // Pulado nunca volta.
        assert!(db.live_cadence_skip(id, "gestor").unwrap());
        item(&db, "30d", "5575988051111", "pending_approval");
        assert_eq!(db.live_cadence_item(id).unwrap().status, "skipped");
    }

    #[test]
    fn live_cadence_enviado_nao_repete_e_conta_intervalo_do_cnpj() {
        let db = banco("enviado");
        let c = db.ensure_live_cadence_campaign(1, "30d").unwrap();
        assert_eq!(db.ensure_live_cadence_campaign(1, "30d").unwrap(), c, "campanha de sistema única");
        assert_eq!(db.campaign_konfiansa_credor(c), 598);
        let id = item(&db, "30d", "5575988052539", "approved");
        db.live_cadence_mark_sent(id, c, "texto efetivamente enviado").unwrap();
        assert_eq!(db.live_cadence_item(id).unwrap().message, "texto efetivamente enviado");
        let registrado: String = db.conn().query_row(
            "SELECT SentMessage FROM ESF_Contact WHERE CampaignId=?1 AND Status='sent'",
            params![c], |r| r.get(0),
        ).unwrap();
        assert_eq!(registrado, "texto efetivamente enviado");
        assert!(db.live_cadence_sent_signatures().contains(&(1, "30d".to_string(), "sig1".to_string())));
        assert!(db.live_cadence_recent_cnpj_sends().contains_key("00000000000100"));
        assert_eq!(db.get_contacts(c).iter().filter(|x| x.status == "sent").count(), 1);
        item(&db, "30d", "5575988050000", "approved");
        assert_eq!(db.live_cadence_item(id).unwrap().status, "sent", "enviado nunca reabre");
        // Incerto também nunca repete.
        let id2 = db.live_cadence_upsert_item(2, 48, "1", "E", "15d", "5575988052539", &[], "sig2", "t", "approved").unwrap();
        db.live_cadence_set_status(id2, &["approved"], "incerto", "INCERTO").unwrap();
        assert!(db.live_cadence_sent_signatures().contains(&(2, "15d".to_string(), "sig2".to_string())));
    }

    #[test]
    fn live_cadence_telefone_excluido_por_optout_ou_sem_whatsapp_em_qualquer_empresa() {
        let db = banco("excluido");
        assert!(!db.live_cadence_excluded_phone("5575988052539"));
        db.add_no_whatsapp(9, "5575988052539", "teste").unwrap();
        assert!(db.live_cadence_excluded_phone("+55 75 98805-2539"));
        assert!(!db.live_cadence_excluded_phone("5575988050000"));
        db.conn().execute("INSERT INTO ESF_OptOut(CompanyId,PhoneDigits,Reason) VALUES(3,?1,'SAIR')", params![Database::opt_out_key("5575988050000")]).unwrap();
        assert!(db.live_cadence_excluded_phone("5575988050000"));
        assert!(db.live_cadence_excluded_phone(""), "sem número: fora");
    }

    #[test]
    fn painel_da_regua_conta_a_fila_inteira_por_estagio_e_mostra_o_15d_sem_campanha() {
        let db = banco("painel");
        // 350 itens de 30d mais novos que o 15d: a conta antiga (300 últimos) perdia o 15d.
        for n in 0..5 { db.live_cadence_upsert_item(900 + n, 48, "1", "E", "15d", "5575988052539", &[], &format!("s15{}", n), "t", "approved").unwrap(); }
        for n in 0..350 { db.live_cadence_upsert_item(1000 + n, 48, "1", "E", "30d", "5575988052539", &[], &format!("s30{}", n), "t", "approved").unwrap(); }
        let counts = db.live_cadence_stage_counts();
        assert_eq!(counts["15d"]["approved"], 5);
        assert_eq!(counts["30d"]["approved"], 350);
        assert_eq!(db.live_cadence_campaign_id(1, "15d"), None, "painel não cria campanha");
        let panels = crate::commands::live_cadence_stage_panels(&db, 1);
        assert_eq!(panels.iter().map(|p| p.stage.as_str()).collect::<Vec<_>>(), vec!["15d", "30d"]);
        assert_eq!(panels[0].counts["approved"], 5);
        assert!(panels[0].campaign_id.is_none() && panels[0].rate.is_none());
        let c = db.ensure_live_cadence_campaign(1, "15d").unwrap();
        assert_eq!(db.live_cadence_campaign_id(1, "15d"), Some(c));
        assert!(db.campaign_device_last_sent(c).is_empty());
        let id = db.live_cadence_upsert_item(1, 48, "1", "E", "15d", "5575988052539", &[], "x", "t", "approved").unwrap();
        db.live_cadence_mark_sent(id, c, "t").unwrap();
        assert_eq!(db.live_cadence_last_sent_stage().as_deref(), Some("15d"));
    }
}

// ============================================================
// Item #40: identidade SÓ pelo ID físico (cenário real de 25/11/2026)
// ============================================================
#[cfg(test)]
pub(crate) mod identity_by_id_tests {
    use super::*;

    pub(crate) const A2_ID: &str = "ESF-52005950";
    pub(crate) const A2_HW: &str = "52005950023225a3";
    pub(crate) const A6_ID: &str = "ESF-5A323K71";
    pub(crate) const ADDR: &str = "192.168.1.63:5555";

    /// Banco real de 25/11: Aparelho 2 (Samsung J7 Prime, AdbDeviceId legado 192.168.1.64:5555)
    /// pegou 192.168.1.63 por DHCP; Aparelho 6 (Positivo, desligado) ainda guardava 192.168.1.63.
    /// Os dois já aparecem "online" no mesmo ip:porta (o estado que o bug deixou).
    pub(crate) fn dhcp_fixture(tag: &str) -> Database {
        let path = std::env::temp_dir().join(format!("esfera_item40_{}_{}.db", tag, std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).expect("db");
        let conn = db.conn();
        conn.execute("DELETE FROM ESF_Device", []).unwrap();
        conn.execute(
            "INSERT INTO ESF_Device (AdbDeviceId, DeviceName, Brand, Model, DeviceIp, DevicePort, Status, BatteryLevel, CompanyId, DeviceNumber, Sector, EsferaDeviceId, CurrentAdbAddress, LastSeenUTC)
             VALUES ('192.168.1.64:5555', '2', 'Samsung', 'Galaxy J7 Prime', '192.168.1.63', 5555, 'online', 87, 1, 2, 'junior', ?1, ?2, '2026-11-25T10:00:00Z')",
            params![A2_ID, ADDR],
        ).unwrap();
        conn.execute(
            "INSERT INTO ESF_Device (AdbDeviceId, DeviceName, Brand, Model, DeviceIp, DevicePort, Status, BatteryLevel, CompanyId, DeviceNumber, Sector, EsferaDeviceId, CurrentAdbAddress, LastSeenUTC)
             VALUES ('5A323K71N', '6', 'Positivo', 'Positivo', '192.168.1.63', 5555, 'online', 0, 1, 6, 'junior', ?1, ?2, '2026-11-25T10:00:00Z')",
            params![A6_ID, ADDR],
        ).unwrap();
        drop(conn);
        db
    }

    pub(crate) fn row(db: &Database, id: &str) -> Device {
        db.get_device_by_esfera_id(id).expect("cadastro")
    }

    pub(crate) fn online_at(db: &Database, addr: &str) -> Vec<String> {
        db.get_all_devices().into_iter()
            .filter(|d| d.status == "online" && d.current_adb_address.as_deref() == Some(addr))
            .filter_map(|d| d.esfera_device_id)
            .collect()
    }

    #[test]
    fn so_o_aparelho_2_fica_online_no_ip_que_o_dhcp_deu_a_ele() {
        let db = dhcp_fixture("bind");
        assert_eq!(db.bind_verified_address(A2_ID, ADDR, Some(91), "2026-11-25T10:05:00Z").unwrap(), 1);

        let a2 = row(&db, A2_ID);
        assert_eq!((a2.status.as_str(), a2.current_adb_address.as_deref(), a2.ip.as_str(), a2.battery), ("online", Some(ADDR), "192.168.1.63", 91));
        assert_eq!(a2.name, "2", "nome do Aparelho 2 intacto");

        let a6 = row(&db, A6_ID);
        assert_eq!(a6.status, "offline");
        assert_eq!(a6.battery, 0);
        assert_eq!(a6.current_adb_address, None, "Aparelho 6 perde o vínculo velho");
        assert_eq!(a6.ip, "", "Aparelho 6 perde o IP velho");
        assert_eq!(a6.name, "6");
        assert_eq!(online_at(&db, ADDR), vec![A2_ID.to_string()]);
    }

    #[test]
    fn boot_tira_do_ar_quem_divide_o_mesmo_endereco_e_a_sincronizacao_religa_so_o_dono() {
        let db = dhcp_fixture("boot");
        assert_eq!(db.sanitize_address_collisions().unwrap(), 2);
        assert!(online_at(&db, ADDR).is_empty(), "sem prova do ID ninguém fica online no endereço repetido");
        // Sincronização lê ESF-52005950 em 192.168.1.63:5555.
        db.process_checkin(A2_ID, ADDR, "192.168.1.63", 5555, "2026-11-25T10:06:00Z", "").unwrap();
        assert_eq!(online_at(&db, ADDR), vec![A2_ID.to_string()]);
        let a6 = row(&db, A6_ID);
        assert_eq!((a6.status.as_str(), a6.current_adb_address.clone()), ("offline", None));
        // Rodar de novo não estraga nada: endereço único, nada a sanear.
        assert_eq!(db.sanitize_address_collisions().unwrap(), 0);
    }

    #[test]
    fn checkin_de_id_desconhecido_nao_herda_o_cadastro_pelo_ip() {
        let db = dhcp_fixture("unknown");
        db.sanitize_address_collisions().unwrap();
        // Antes: "OR DeviceIp = ?3 OR CurrentAdbAddress = ?1" religava o Aparelho 6.
        assert_eq!(db.process_checkin("ESF-NOVO0001", ADDR, "192.168.1.63", 5555, "2026-11-25T10:07:00Z", "").unwrap(), 0);
        assert_eq!(row(&db, A6_ID).status, "offline");
        assert_eq!(row(&db, A2_ID).status, "offline");
        // O novo aparelho ganha cadastro próprio, nomeado pelo ID, e os antigos soltam o endereço.
        db.insert_unknown_device("ESF-NOVO0001", ADDR, "192.168.1.63", 5555, "2026-11-25T10:07:00Z", "").unwrap();
        let novo = row(&db, "ESF-NOVO0001");
        assert_eq!(novo.name, "Celular NOVO0001");
        assert_eq!(online_at(&db, ADDR), vec!["ESF-NOVO0001".to_string()]);
        assert_eq!(row(&db, A6_ID).current_adb_address, None);
        assert_eq!(row(&db, A2_ID).current_adb_address, None);
    }

    #[test]
    fn checkin_pelo_serial_de_hardware_nao_casa_por_ip() {
        let db = dhcp_fixture("hw");
        // ro.serialno cru do Aparelho 2 (sem cadastro por ele): nada casa, nem o Aparelho 6 pelo IP.
        assert_eq!(db.process_checkin(A2_HW, ADDR, "192.168.1.63", 5555, "2026-11-25T10:08:00Z", "").unwrap(), 0);
        assert_eq!(row(&db, A6_ID).esfera_device_id.as_deref(), Some(A6_ID));
    }

    #[test]
    fn upsert_sem_id_nao_sequestra_cadastro_de_outro_aparelho_pelo_endereco() {
        let db = dhcp_fixture("upsert");
        db.sanitize_address_collisions().unwrap();
        let mut sem_id = row(&db, A6_ID);
        sem_id.esfera_device_id = None;
        sem_id.serial = ADDR.to_string();
        sem_id.status = "online".into();
        sem_id.battery = 77;
        db.upsert_device(&sem_id).unwrap();
        assert_eq!(row(&db, A6_ID).status, "offline", "endereço igual não religa o Aparelho 6");
        assert_eq!(row(&db, A2_ID).status, "offline");
    }

    #[test]
    fn upsert_online_pelo_id_solta_o_endereco_dos_outros() {
        let db = dhcp_fixture("upsert_id");
        let mut a2 = row(&db, A2_ID);
        a2.status = "online".into();
        a2.battery = 64;
        db.upsert_device(&a2).unwrap();
        assert_eq!(online_at(&db, ADDR), vec![A2_ID.to_string()]);
        assert_eq!(row(&db, A6_ID).current_adb_address, None);
    }

    #[test]
    fn edicao_pelo_id_nao_renomeia_o_outro_aparelho_do_mesmo_endereco() {
        let db = dhcp_fixture("rename");
        let mut a2 = row(&db, A2_ID);
        a2.name = "2 - Cobrança".into();
        db.update_device_config(&a2).unwrap();
        assert_eq!(row(&db, A2_ID).name, "2 - Cobrança");
        assert_eq!(row(&db, A6_ID).name, "6", "Aparelho 6 não herda o nome por dividir o endereço velho");
    }

    #[test]
    fn id_lido_nao_troca_a_identidade_de_quem_ja_tem_outra() {
        let db = dhcp_fixture("eid");
        db.update_device_esfera_id(ADDR, A2_ID).unwrap();
        assert_eq!(row(&db, A6_ID).esfera_device_id.as_deref(), Some(A6_ID));
    }

    #[test]
    fn endereco_de_tunel_ou_loopback_nao_desvincula_por_ip() {
        assert_eq!(lan_ip_of("127.0.0.1:7779"), "");
        assert_eq!(lan_ip_of("0.0.0.0"), "");
        assert_eq!(lan_ip_of("ESF-52005950"), "");
        assert_eq!(lan_ip_of("52005950023225a3"), "");
        assert_eq!(lan_ip_of(ADDR), "192.168.1.63");
        assert_eq!(lan_ip_of("192.168.1.63"), "192.168.1.63");
    }

    #[test]
    fn semente_de_boot_nao_recria_o_ip_velho() {
        let db = dhcp_fixture("seed");
        db.bind_verified_address(A2_ID, ADDR, None, "2026-11-25T10:09:00Z").unwrap();
        db.audit_and_heal_device_identities().unwrap();
        assert_eq!(row(&db, A6_ID).current_adb_address, None, "a tabela fixa (6 e 9 em .63) não volta a gravar o IP");
        let on = online_at(&db, ADDR);
        assert!(!on.is_empty() && on.iter().all(|id| id == A2_ID), "só o Aparelho 2 em .63: {:?}", on);
        assert!(db.get_device_by_esfera_id("ESF-5A337TP0").is_some_and(|d| d.current_adb_address.is_none() && d.status == "offline"),
            "Aparelho 9 semeado sem o .63 e offline");
    }
}

#[cfg(test)]
mod regua_posse_db_tests {
    //! Item 67: posse do devedor, negociador e rodízio lidos do banco real (sem aparelho).
    use super::*;
    use crate::live_cadence::{cadence_candidates, choose_cadence_device, DeviceChoice};

    fn banco(nome: &str) -> Database {
        let path = std::env::temp_dir().join(format!("esfera_regua_posse_{}_{}.db", nome, std::process::id()));
        let _ = std::fs::remove_file(&path);
        Database::init(path.to_string_lossy().as_ref()).unwrap()
    }

    /// Celular online com um chip livre; devolve (rowid, chip).
    fn celular(db: &Database, serial: &str, numero: i32, status: &str) -> (i32, Chip) {
        db.conn().execute(
            "INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,Status,DeviceNumber,EsferaDeviceId) VALUES(?1,?2,1,?3,?4,?5)",
            params![serial, format!("Celular {}", numero), status, numero, format!("ESF-{}", serial)]).unwrap();
        let id = db.conn().query_row("SELECT rowid FROM ESF_Device WHERE AdbDeviceId=?1", params![serial], |r| r.get::<_, i32>(0)).unwrap();
        db.add_chip(id, &format!("7599990{:04}", numero), "chip").unwrap();
        let chip = db.get_chips(id).remove(0);
        (id, chip)
    }

    fn config(ids: &[&str]) -> LiveCadenceConfig {
        LiveCadenceConfig { device_ids: ids.iter().map(|s| s.to_string()).collect(), ..Default::default() }
    }

    const DEVEDOR: &str = "5575988052539";

    #[test]
    fn regua_posse_vem_da_resposta_e_do_ultimo_envio() {
        let db = banco("posse");
        let (a, chip_a) = celular(&db, "usbA", 4, "online");
        let (b, _) = celular(&db, "usbB", 7, "online");
        assert_eq!(db.cadence_debtor_posse(DEVEDOR), Default::default());
        // Envio confirmado pelo A: posse do último envio.
        let campanha = db.ensure_live_cadence_campaign(1, "15d").unwrap();
        let t = db.reserve_chip_attempt(&chip_a, 1, campanha, DEVEDOR, false).unwrap();
        db.finish_chip_attempt(t, true).unwrap();
        let p = db.cadence_debtor_posse("75988052539");
        assert_eq!((p.conversation_device, p.last_send_device), (None, Some(a)));
        // Envio que falhou não dá posse.
        let p_falha = {
            let db2 = banco("posse_falha");
            let (_, chip) = celular(&db2, "usbC", 10, "online");
            let t = db2.reserve_chip_attempt(&chip, 1, campanha, DEVEDOR, false).unwrap();
            db2.finish_chip_attempt(t, false).unwrap();
            db2.cadence_debtor_posse(DEVEDOR)
        };
        assert_eq!(p_falha.last_send_device, None);
        // O devedor respondeu no B: a conversa vence o último envio.
        db.remember_reply("ev1", 1, "usbB", DEVEDOR, "2026-11-26 10:00:00", "oi").unwrap();
        let p = db.cadence_debtor_posse(DEVEDOR);
        assert_eq!((p.conversation_device, p.last_send_device), (Some(b), Some(a)));
        let cfg = config(&["ESF-usbA", "usbB"]);
        let (cands, _) = cadence_candidates(&db, &cfg);
        assert_eq!(choose_cadence_device(&cands, &p, None), DeviceChoice::Posse { device_id: b, motivo: "conversa com o devedor" });
    }

    #[test]
    fn regua_candidatos_so_os_escolhidos_offline_e_negociador() {
        let db = banco("cands");
        let (a, _) = celular(&db, "usbA", 4, "online");
        let (b, _) = celular(&db, "usbB", 7, "online");
        let (c, _) = celular(&db, "usbC", 10, "offline");
        let (d, _) = celular(&db, "usbD", 22, "online");
        let _fora = celular(&db, "usbE", 30, "online");
        // Negociador com sessão aprovada no B; D vinculado a colaborador e com resposta recente.
        db.conn().execute("INSERT INTO ESF_DevicePermissionRequest(AdbDeviceId,UserId,Status) VALUES('usbB',5,'approved')", []).unwrap();
        db.assign_device_to_user("ESF-usbD", 6).unwrap();
        db.conn().execute("INSERT INTO ESF_ReplyInbound(EventId,DeviceId,PhoneDigits,ReceivedAt) VALUES('r1',?1,'7588052539',datetime('now','-1 day'))", params![d]).unwrap();
        let cfg = config(&["usbA", "usbB", "ESF-usbC", "usbD"]);
        let (cands, devices) = cadence_candidates(&db, &cfg);
        let mut ids: Vec<i32> = cands.iter().map(|x| x.device_id).collect();
        ids.sort();
        assert_eq!(ids, { let mut v = vec![a, b, c, d]; v.sort(); v }, "só os escolhidos na tela");
        assert_eq!(devices.len(), 4);
        let get = |id: i32| cands.iter().find(|x| x.device_id == id).unwrap();
        assert!(get(b).in_use_by_negotiator && !get(a).in_use_by_negotiator);
        assert!(get(d).negotiator_owned && get(d).negotiator_recent_human && get(d).forbidden().is_some());
        assert!(!get(c).online);
        // Só o A pode receber, qualquer que seja a posse ou o último usado.
        for last in [None, Some(a), Some(b), Some(d)] {
            for posse in [Default::default(), crate::live_cadence::DebtorPosse { conversation_device: Some(d), last_send_device: Some(b) }] {
                assert!(matches!(choose_cadence_device(&cands, &posse, last), DeviceChoice::Rodizio { device_id } if device_id == a));
            }
        }
        // Resposta antiga (fora da janela) no aparelho vinculado: volta a poder.
        db.conn().execute("UPDATE ESF_ReplyInbound SET ReceivedAt=datetime('now','-30 days')", []).unwrap();
        let (cands, _) = cadence_candidates(&db, &cfg);
        assert!(cands.iter().find(|x| x.device_id == d).unwrap().forbidden().is_none());
    }

    #[test]
    fn regua_carga_do_dia_conta_so_os_avisos_da_regua() {
        let db = banco("carga");
        let (a, chip_a) = celular(&db, "usbA", 4, "online");
        let regua = db.ensure_live_cadence_campaign(1, "30d").unwrap();
        db.conn().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status,SelectedDevices) VALUES('Campanha comum','x',1,'running','[]')", []).unwrap();
        let comum = db.conn().last_insert_rowid() as i32;
        for (camp, fone) in [(regua, "75988000001"), (regua, "75988000002"), (comum, "75988000003")] {
            let t = db.reserve_chip_attempt(&chip_a, 1, camp, fone, false).unwrap();
            db.finish_chip_attempt(t, true).unwrap();
        }
        assert_eq!(db.cadence_load_today(a), 2);
    }

    #[test]
    fn regua_chip_em_descanso_ou_banido_vira_espera_ou_trava() {
        let db = banco("trava");
        let (a, chip_a) = celular(&db, "usbA", 4, "online");
        let (b, chip_b) = celular(&db, "usbB", 7, "online");
        db.extend_chip_cooldown(chip_a.id, 300).unwrap();
        db.set_chip_restriction(chip_b.id, "banido", "9999-12-31 23:59:59").unwrap();
        let (cands, _) = cadence_candidates(&db, &config(&["usbA", "usbB"]));
        let get = |id: i32| cands.iter().find(|x| x.device_id == id).unwrap();
        assert!(get(a).blocked.is_none() && get(a).wait_seconds > 0, "descanso é espera: {:?}", get(a));
        assert!(get(b).blocked.is_some(), "banido é trava: {:?}", get(b));
        assert!(matches!(choose_cadence_device(&cands, &Default::default(), None), DeviceChoice::Nenhum { .. }));
    }
}
