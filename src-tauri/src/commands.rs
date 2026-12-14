

// ============================================================
// Esfera v3 — Comandos Tauri IPC (commands.rs)
// Pontes de comunicação entre o Front-end React e o Back-end Rust
// Fase 1: Novos comandos para DB, Chips, Campanhas, IA, Permissões
// ============================================================

/// Log de diagnóstico em disco — arquivo aberto/fechado a cada chamada para
/// não perder dados se o processo crashar (flush imediato via drop).
#[allow(dead_code)]
fn cmd_diag(s: &str) {
    use std::io::Write;
    let path = "D:/Novo/Esfera v3/esfera_runtime_debug.log";
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let ts = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_secs();
        let _ = writeln!(f, "[{}] [CMD] {}", ts, s);
    }
}

use crate::adb_manager::{AdbDeviceInfo, AdbManager};
use crate::config::{self, AppConfig};
use crate::db::{
    AiConfig, AutomationRule, Campaign, Chip, Company, Contact, Database, Device,
    DevicePackage, OptOutAuditEntry, OptOutReview, Permission, SectorPermission,
};
use crate::hub_client::HubClient;
use crate::session::{LoginResponse, SessionManager};
use std::sync::{Arc, Mutex};
use tauri::State;
use tokio::sync::Mutex as TokioMutex;

#[derive(Clone)]
pub struct AppState {
    pub db: Arc<Database>,
    pub sessions: Arc<Mutex<SessionManager>>,
    pub hub_client: Arc<TokioMutex<Option<Arc<HubClient>>>>,
}

static CONNECT_LOG_MUTEX: Mutex<()> = Mutex::new(());
static HUB_CONNECT_GATE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub fn log_connect(msg: &str) {
    let _guard = CONNECT_LOG_MUTEX.lock().ok();

    let base_dir = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);

    let dir = base_dir.join("esfera_v3");
    let _ = std::fs::create_dir_all(&dir);
    let log_file = dir.join("connect-debug.log");

    let timestamp = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3f").to_string();
    let line = format!("{} {}\n", timestamp, msg);

    println!("{}", line.trim());

    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log_file) {
        use std::io::Write;
        let _ = f.write_all(line.as_bytes());
        let _ = f.flush();
    }
}

pub fn init_connect_log() {
    let _guard = CONNECT_LOG_MUTEX.lock().ok();

    let base_dir = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);

    let dir = base_dir.join("esfera_v3");
    let _ = std::fs::create_dir_all(&dir);
    let log_file = dir.join("connect-debug.log");

    let timestamp = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3f").to_string();
    let header = format!("=== SESSÃO INICIADA EM {} ===\n", timestamp);

    let _ = std::fs::write(log_file, header.as_bytes());
}

fn validate_session(
    sessions: &Arc<Mutex<SessionManager>>,
    token: &str,
) -> Result<crate::session::UserSession, String> {
    let sess = sessions.lock().map_err(|e| e.to_string())?;
    if !token.is_empty() {
        if let Some(session) = sess.validate_token(token) {
            return Ok(session);
        }
    }
    // SEM fallback inseguro: token inválido/ausente NÃO vira master/gestor.
    Err("Não autorizado: token de sessão inválido ou ausente.".to_string())
}

fn check_company_access(
    session: &crate::session::UserSession,
    target_company_id: i32,
) -> Result<(), String> {
    if session.role == "master" || session.role == "gestor" || session.company_id.is_none() {
        return Ok(());
    }
    match session.company_id {
        Some(cid) if cid == target_company_id || target_company_id <= 0 => Ok(()),
        _ => Err("Acesso Negado: fora da rede da sua empresa.".to_string()),
    }
}

fn authorize_campaign(state: &AppState, token: &str, campaign_id: i32) -> Result<(), String> {
    let session = validate_session(&state.sessions, token)?;
    let company = state.db.get_campaign_company_id(campaign_id).ok_or("Campanha nao encontrada.")?;
    check_company_access(&session, company)
}

fn authorize_device_id(state: &AppState, token: &str, device_id: i32) -> Result<(), String> {
    let session = validate_session(&state.sessions, token)?;
    let device = state.db.get_all_devices().into_iter().find(|d| d.id == device_id).ok_or("Aparelho nao encontrado.")?;
    check_company_access(&session, device.company_id)
}

fn authorize_device_serial(state: &AppState, token: &str, serial: &str) -> Result<(), String> {
    let session = validate_session(&state.sessions, token)?;
    let device = state.db.get_all_devices().into_iter().find(|d| d.serial == serial || d.esfera_device_id.as_deref() == Some(serial) || d.current_adb_address.as_deref() == Some(serial));
    match device {
        Some(device) => check_company_access(&session, device.company_id),
        None if session.role == "master" || session.role == "gestor" => Ok(()),
        None => Err("Aparelho nao encontrado.".into()),
    }
}

fn authorize_chip(state: &AppState, token: &str, chip_id: i32) -> Result<(), String> {
    let session = validate_session(&state.sessions, token)?;
    for device in state.db.get_all_devices() {
        if state.db.get_chips(device.id).iter().any(|c| c.id == chip_id) { return check_company_access(&session, device.company_id); }
    }
    Err("Chip nao encontrado.".into())
}

fn authorize_contact(state: &AppState, token: &str, contact_id: i32) -> Result<(), String> {
    let session = validate_session(&state.sessions, token)?;
    for company in state.db.get_companies() {
        if check_company_access(&session, company.id).is_err() { continue; }
        for campaign in state.db.get_campaigns(company.id) {
            if state.db.get_contacts(campaign.id).iter().any(|c| c.id == contact_id) { return Ok(()); }
        }
    }
    Err("Contato nao encontrado ou sem acesso.".into())
}

fn authorize_automation(state: &AppState, token: &str, id: i32) -> Result<(), String> {
    let session = validate_session(&state.sessions, token)?;
    for company in state.db.get_companies() {
        if check_company_access(&session, company.id).is_ok() && state.db.get_automations(company.id).iter().any(|a| a.id == id) { return Ok(()); }
    }
    Err("Automacao nao encontrada ou sem acesso.".into())
}

// ============================================================
// AUTENTICAÇÃO
// ============================================================

#[tauri::command]
pub fn login(
    state: State<'_, AppState>,
    username: String,
    password: String,
) -> Result<LoginResponse, String> {
    let db = &state.db;
    let user = db.authenticate(&username, &password)
        .ok_or_else(|| "Usuário ou senha incorretos.".to_string())?;
    let mut sessions = state.sessions.lock().map_err(|e| e.to_string())?;
    let token = sessions.create_session(user.id, &user.username, &user.role, user.company_id);
    drop(sessions);
    // Sincronizacao HTTPS em segundo plano; o login nao depende da VPS.
    let company_id = user.company_id.filter(|id| *id > 0).unwrap_or(1);
    if let Ok(creds) = get_hub_credentials(state.clone(), token.clone()) {
        let db = state.db.clone();
        let sessions = state.sessions.clone();
        let session_token = token.clone();
        tauri::async_runtime::spawn(async move {
            if let Ok(remote) = crate::hub_client::fetch_vps_ia(&creds.hub_address, &creds.hub_token, company_id).await {
                if let Ok(session) = validate_session(&sessions, &session_token) {
                    if check_company_access(&session, company_id).is_ok() {
                        let borrowed = remote.as_ref().map(|(k, e, m)| (k.as_str(), e.as_str(), m.as_str()));
                        let _ = db.sync_vps_ia_from_hub(company_id, borrowed);
                    }
                }
            }
        });
    }
    Ok(LoginResponse { token, user })
}

#[tauri::command]
pub fn logout(state: State<'_, AppState>, token: String) -> Result<(), String> {
    let mut sessions = state.sessions.lock().map_err(|e| e.to_string())?;
    sessions.remove_session(&token);
    Ok(())
}

// ============================================================
// EMPRESAS
// ============================================================

#[tauri::command]
pub fn get_companies(state: State<'_, AppState>, token: String) -> Result<Vec<Company>, String> {
    let session = validate_session(&state.sessions, &token)?;
    let db = &state.db;
    let all = db.get_companies();
    if session.role == "master" || session.role == "gestor" || session.company_id.is_none() {
        return Ok(all);
    }
    let allowed = all.into_iter().filter(|c| session.company_id == Some(c.id)).collect();
    Ok(allowed)
}

#[tauri::command]
pub fn create_company(
    state: State<'_, AppState>,
    token: String,
    name: String,
    device_limit: i32,
    user_limit: Option<i32>,
) -> Result<Company, String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" {
        return Err("Acesso Negado: apenas Master pode criar empresas.".to_string());
    }
    let user_limit = user_limit.unwrap_or(10);
    if user_limit < 1 { return Err("O limite de usuários deve ser de pelo menos 1.".into()); }
    state.db.create_company_with_user_limit(&name, device_limit, user_limit)
}

#[tauri::command(async)]
pub fn update_company(
    state: State<'_, AppState>,
    token: String,
    id: i32,
    name: String,
    device_limit: i32,
    user_limit: i32,
    is_active: bool,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" {
        return Err("Acesso Negado: apenas Master pode alterar empresas.".to_string());
    }
    let db = &state.db;
    db.update_company(id, &name, device_limit, user_limit, is_active)
}

// ============================================================
// DISPOSITIVOS
// ============================================================

use std::sync::RwLock;
use std::time::{Duration, Instant};

static ADB_LIST_CACHE: std::sync::LazyLock<RwLock<(Vec<AdbDeviceInfo>, Instant)>> =
    std::sync::LazyLock::new(|| RwLock::new((Vec::new(), Instant::now() - Duration::from_secs(10))));

/// Cache de QUAL serial já teve o `/sdcard/esfera_config.json` (identidade
/// ESF-xxxx) gravado nesta sessão, para NÃO reescrever o arquivo a cada
/// tick de 5s do get_devices (evita I/O ADB desnecessário e desgaste do flash).
/// Chave = serial ADB; Valor = (Instant do último write, company_id usado).
#[allow(dead_code)]
static PROVISIONED_IDENTITY_CACHE: std::sync::LazyLock<
    RwLock<std::collections::HashMap<String, (Instant, i32)>>,
> = std::sync::LazyLock::new(|| RwLock::new(std::collections::HashMap::new()));
/// Auto-cura adiada (aparelho enviando) volta a ser tentada depois deste tempo, não em 30 min.
const AUTO_HEAL_RETRY_SECS: u64 = 120;

/// Janela máxima permitida em estado "connecting" (subtarefa 3). Um cartão só
/// pode ficar amarelo por no máximo 15s durante uma tentativa ativa de reconexão
/// de IP via ADB. Após isso, se não entrou em "online" nem na VPS, vira "offline".
const CONNECTING_TIMEOUT: Duration = Duration::from_secs(15);

/// Marca temporal em que cada cartão (identificado por serial) entrou em
/// "connecting". Usada para expirar o estado amarelo eterno. Chave = serial ADB
/// (ou esfera_device_id quando não há serial local).
static CONNECTING_SINCE: std::sync::LazyLock<RwLock<std::collections::HashMap<String, Instant>>> =
    std::sync::LazyLock::new(|| RwLock::new(std::collections::HashMap::new()));

/// Retorna a chave estável de um cartão para o rastreamento de "connecting":
/// prefere o serial ADB (mesmo com porta) e cai para esfera_device_id.
fn connecting_key(dev: &Device) -> String {
    if !dev.serial.is_empty() {
        dev.serial.clone()
    } else {
        dev.esfera_device_id.clone().unwrap_or_default()
    }
}

/// Garante que o celular possua `/sdcard/esfera_config.json` com deviceId
/// = "ESF-<SERIAL_ADB_MAIUSCULO>", para que o cruzamento local x VPS seja
/// determinístico. Reescreve no máximo 1x a cada 60s por serial (ou se a
/// empresa mudou). Falhas (device não autorizado) são ignoradas — não bloqueiam.
#[allow(dead_code)]
fn ensure_identity_provisioned(serial: &str, company_id: i32, server_url: &str) {
    let now = Instant::now();
    let needs_write = {
        let cache = PROVISIONED_IDENTITY_CACHE.read().unwrap();
        match cache.get(serial) {
            Some((t, cid)) => now.duration_since(*t).as_secs() >= 60 || *cid != company_id,
            None => true,
        }
    };
    if !needs_write {
        return;
    }
    if let Ok(_) = AdbManager::write_identity_config(serial, company_id, server_url) {
        if let Ok(mut cache) = PROVISIONED_IDENTITY_CACHE.write() {
            cache.insert(serial.to_string(), (now, company_id));
        }
    } else if let Ok(mut cache) = PROVISIONED_IDENTITY_CACHE.write() {
        // Mesmo falhando, marca para não tentar de novo antes de 60s.
        cache.insert(serial.to_string(), (now, company_id));
    }
}

fn get_cached_adb_devices() -> Vec<AdbDeviceInfo> {
    let now = Instant::now();
    if let Ok(cache) = ADB_LIST_CACHE.read() {
        let ttl_ms = if cache.0.is_empty() { 1000 } else { 6000 };
        if now.duration_since(cache.1).as_millis() < ttl_ms {
            return cache.0.clone();
        }
    }
    let list = AdbManager::list_devices().unwrap_or_default();
    if let Ok(mut cache) = ADB_LIST_CACHE.write() {
        *cache = (list.clone(), now);
    }
    list
}

/// Cache serial ADB (USB "0082925603" ou Wi-Fi "192.168.1.92:5555") -> EsferaDeviceId.
/// O ID de hardware é a âncora; o serial/IP é só transporte. Evita 1-3 `adb shell`
/// por aparelho a cada polling do get_devices.
static ADB_HW_ID_CACHE: std::sync::LazyLock<
    RwLock<std::collections::HashMap<String, (String, Instant)>>,
> = std::sync::LazyLock::new(|| RwLock::new(std::collections::HashMap::new()));
const ADB_HW_ID_TTL: Duration = Duration::from_secs(600);

/// Resolve o EsferaDeviceId de um aparelho ADB conectado (estado "device"),
/// usando cache. Fonte: /sdcard/.esfera_device_id -> persist.esfera.device_id ->
/// "ESF-" + 8 primeiros de ro.serialno (ver AdbManager::get_persistent_device_id).
fn resolve_hw_id_cached(serial: &str) -> Option<String> {
    if let Ok(cache) = ADB_HW_ID_CACHE.read() {
        if let Some((id, t)) = cache.get(serial) {
            if t.elapsed() < ADB_HW_ID_TTL {
                return Some(id.clone());
            }
        }
    }
    let id = AdbManager::get_persistent_device_id(serial)?;
    if let Ok(mut cache) = ADB_HW_ID_CACHE.write() {
        cache.insert(serial.to_string(), (id.clone(), Instant::now()));
    }
    Some(id)
}

fn get_cached_battery(serial: &str) -> i32 {
    if let Ok(lvl) = AdbManager::get_battery_level(serial) {
        return lvl;
    }
    if let Some(session) = crate::session_manager::get_session(serial) {
        if session.battery_level > 0 {
            return session.battery_level as i32;
        }
    }
    0
}

/// Extrai o host/IP de um endereço, ignorando a porta (ex.: "192.168.1.151:5555" -> "192.168.1.151").
/// Usado para cruzar dispositivos locais (ADB Wi-Fi "ip:porta") com remotos da VPS (IP sem porta).
fn strip_port(addr: &str) -> String {
    if addr.is_empty() {
        return String::new();
    }
    // Remove porta após ':' (IPv4) ou ']' (IPv6)
    let host = if let Some(idx) = addr.rfind(':') {
        if addr.contains('.') {
            &addr[..idx]
        } else {
            addr
        }
    } else {
        addr
    };
    host.trim().to_lowercase().to_string()
}

/// Normaliza um serial ADB removendo a porta (Wi-Fi "ip:porta" -> "ip") e
/// passando a minúsculas, para comparar com identidades sem porta.
fn normalize_serial(serial: &str) -> String {
    strip_port(serial)
}

/// Deriva o deviceId determinístico a partir do serial ADB, idêntico ao que o
/// agente Kotlin grava no /sdcard/esfera_config.json:
///   serial `4200da8501667545` -> `ESF-4200DA85`
///   (8 primeiros caracteres do serial em MAIÚSCULO, prefixados de "ESF-")
fn device_id_from_serial(serial: &str) -> String {
    let clean = strip_port(serial);
    if clean.contains('.') || clean.contains(':') {
        return String::new();
    }
    let s = serial.to_uppercase();
    if s.len() >= 8 {
        format!("ESF-{}", &s[0..8])
    } else if !s.is_empty() {
        format!("ESF-{}", s)
    } else {
        String::new()
    }
}

/// Serial ADB de rede (`ip:porta`): volátil, nunca identifica aparelho sozinho.
fn is_network_transport(serial: &str) -> bool {
    !crate::db::lan_ip_of(serial).is_empty() || (serial.contains(':') && serial.contains('.'))
}

/// Item #40: este transporte ADB pertence ao cartão `dev`?
/// 1. ID físico lido no transporte (`adb_hw`) é a única prova: casa só se for o ID do cartão.
/// 2. Sem ID lido: serial USB é físico e vale pelo valor exato (inclusive o ID legado "ESF-<8>").
/// 3. Sem ID lido em `ip:porta`: falha fechado. Transporte "device" sem ID nunca liga ninguém pelo
///    IP; só o pedido de permissão ("unauthorized") no endereço EXATO aparece como "conectando".
fn transport_matches_device(dev: &Device, adb_serial: &str, adb_state: &str, adb_hw: Option<&str>) -> bool {
    let dev_hw = dev.esfera_device_id.as_deref().unwrap_or("").trim();
    if let Some(hw) = adb_hw.map(str::trim).filter(|h| !h.is_empty()) {
        return !dev_hw.is_empty() && hw.eq_ignore_ascii_case(dev_hw);
    }
    if !is_network_transport(adb_serial) {
        return adb_serial == dev.serial
            || dev.current_adb_address.as_deref() == Some(adb_serial)
            || (!dev_hw.is_empty() && device_id_from_serial(adb_serial).eq_ignore_ascii_case(dev_hw));
    }
    adb_state == "unauthorized" && dev.current_adb_address.as_deref() == Some(adb_serial)
}

/// Item #40: o cartão está online no ADB local? Só pelo ID físico lido em um transporte "device"
/// (ou pelo serial USB físico quando o ID ainda não foi lido). IP salvo no banco não conta.
fn adb_local_online_by_id(
    dev: &Device,
    active: &[AdbDeviceInfo],
    hw_ids: &std::collections::HashMap<String, String>,
) -> bool {
    active.iter().any(|adb_d| {
        adb_d.state == "device"
            && transport_matches_device(dev, &adb_d.serial, &adb_d.state, hw_ids.get(&adb_d.serial).map(String::as_str))
    })
}

/// Cruzamento determinístico entre um cartão local (`d`) e um registro VPS (`live`).
/// Retorna `true` se pertencerem ao MESMO celular físico, testando em ordem de
/// precedência (subtarefa 2):
///   a) d.esfera_device_id == live.esfera_device_id
///   b) d.serial (ou limpa de porta) == live.esfera_device_id  (ou vice-versa)
///   c) "ESF-" + 8 primeiros do d.serial == live.esfera_device_id
///   d) Correspondência de IP local ou ADB address (normalizado, sem porta).
fn device_matches_live(d: &Device, live: &serde_json::Value) -> bool {
    let esfera_id = live
        .get("esfera_device_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if esfera_id.is_empty() {
        return false;
    }
    let esfera_id_up = esfera_id.to_uppercase();

    // (a) esfera_device_id exato. Item #40: cartão com OUTRO ID físico nunca casa pelos
    // critérios de serial/IP abaixo (o IP é volátil).
    if let Some(ref local_id) = d.esfera_device_id {
        if local_id.eq_ignore_ascii_case(&esfera_id) {
            return true;
        }
        if !local_id.trim().is_empty() {
            return false;
        }
    }

    // (b) serial local == esfera_device_id (ou vice-versa), com e sem porta
    let serial_norm = normalize_serial(&d.serial);
    let addr_norm = d
        .current_adb_address
        .as_deref()
        .map(normalize_serial)
        .unwrap_or_default();
    if d.serial.eq_ignore_ascii_case(&esfera_id)
        || serial_norm.eq_ignore_ascii_case(&esfera_id)
        || esfera_id.eq_ignore_ascii_case(&d.serial)
        || (!addr_norm.is_empty() && addr_norm.eq_ignore_ascii_case(&esfera_id))
    {
        return true;
    }

    // (c) ESF- + 8 primeiros do serial == esfera_device_id
    let derived = device_id_from_serial(&d.serial);
    if !derived.is_empty() && derived.eq_ignore_ascii_case(&esfera_id_up) {
        return true;
    }

    // (d) IP local ou ADB address (normalizado sem porta): SÓ conta se um
    // candidato LOCAL (serial/addr/ip do cartão) for igual a um candidato VPS
    // (current_adb_address/ip do live). A comparação é cruzada (local x vps),
    // NUNCA candidato contra si mesmo, para não gerar falso-positivo.
    let vps_adb = live
        .get("current_adb_address")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let vps_ip = live
        .get("ip")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let vps_candidates: Vec<String> = vec![
        normalize_serial(&vps_adb),
        normalize_serial(&vps_ip),
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect();

    let local_ip_norm = normalize_serial(&d.ip);
    let local_candidates: Vec<String> = vec![
        serial_norm,
        addr_norm,
        local_ip_norm,
    ]
    .into_iter()
    .filter(|s| !s.is_empty())
    .collect();

    for lc in &local_candidates {
        for vc in &vps_candidates {
            if lc == vc {
                return true;
            }
        }
    }

    false
}

#[tauri::command]
pub async fn get_devices(state: State<'_, AppState>, token: String, company_id: i32) -> Result<Vec<Device>, String> {
    let state_db = state.db.clone();
    let state_sessions = state.sessions.clone();
    let hub_client = state.hub_client.clone();

    // AUTO-CONEXÃO DO HUB: Conexão assíncrona em background para NUNCA travar o retorno do get_devices
    {
        let hub_client_clone = hub_client.clone();
        if let Ok(creds) = get_hub_credentials(state.clone(), token.clone()) {
            tokio::spawn(async move {
                let Ok(_gate) = HUB_CONNECT_GATE.try_lock() else { return; };
                let is_connected = hub_client_clone.lock().await.is_some();
                if !is_connected {
                    match tokio::time::timeout(
                        std::time::Duration::from_secs(4),
                        HubClient::connect(
                            &creds.hub_address, &creds.hub_token, &creds.role,
                            creds.company_id, &creds.company_name,
                        ),
                    ).await {
                        Ok(Ok(client)) => {
                            *hub_client_clone.lock().await = Some(Arc::new(client));
                            note_hub_health(true, None);
                        }
                        Ok(Err(e)) => { note_hub_health(false, Some(hub_connect_error(&e, &creds.hub_address))); }
                        Err(_) => { note_hub_health(false, Some("O hub demorou para conectar.".into())); }
                    }
                }
            });
        }
    }

    tauri::async_runtime::spawn_blocking(move || {
        let session = validate_session(&state_sessions, &token)?;
        let target_company_id = if session.role == "master" || session.role == "gestor" {
            if company_id > 0 {
                company_id
            } else {
                session.company_id.filter(|c| *c > 0).unwrap_or(1)
            }
        } else if company_id > 0 {
            company_id
        } else {
            session.company_id.unwrap_or(1)
        };
        let target_company_id = if target_company_id <= 0 { 1 } else { target_company_id };
        if session.role != "master" && session.role != "gestor" && session.company_id.is_some_and(|c| c > 0) {
            check_company_access(&session, target_company_id)?;
        }
        let mut db_devices = state_db.get_devices(target_company_id);
        let active_adb_list = get_cached_adb_devices();

        let mut changed = false;
        // serial ADB atual -> EsferaDeviceId, preenchido no laço abaixo
        let mut adb_hw_ids: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        // Esquece seriais que saíram do ADB (o mesmo IP pode voltar em outro aparelho)
        if let Ok(mut cache) = ADB_HW_ID_CACHE.write() {
            cache.retain(|s, _| active_adb_list.iter().any(|a| &a.serial == s && a.state == "device"));
        }

        for adb_dev in &active_adb_list {
            if adb_dev.serial == "*" || adb_dev.serial.starts_with('*') {
                continue;
            }

            let is_wireless = adb_dev.serial.contains(':') || adb_dev.serial.contains('.');
            let ip_only = if is_wireless {
                adb_dev.serial.split(':').next().unwrap_or("").to_string()
            } else {
                "".to_string()
            };

            // AUTO-PROVISIONAMENTO, AUTO-CURA E IMUNIDADE TOTAL NATIVA (com rate-limit por dispositivo)
            if adb_dev.state == "device" {
                let s_target = adb_dev.serial.clone();
                let comp_id = target_company_id;
                let now = Instant::now();
                let should_heal = PROVISIONED_IDENTITY_CACHE
                    .read()
                    .map(|cache| match cache.get(&s_target) {
                        Some((last_time, last_cid)) => {
                            now.duration_since(*last_time).as_secs() >= 1800 || *last_cid != comp_id
                        }
                        None => true,
                    })
                    .unwrap_or(true);
                if should_heal {
                    if let Ok(mut cache) = PROVISIONED_IDENTITY_CACHE.write() {
                        cache.insert(s_target.clone(), (now, comp_id));
                    }
                    let cfg = crate::config::load_config();
                    let esfera_cfg_server = AdbManager::resolve_server_url(&s_target, &cfg);
                    std::thread::spawn(move || {
                        let Err(e) = AdbManager::auto_heal_and_immunize_device(&s_target, comp_id, &esfera_cfg_server) else { return; };
                        // Adiada porque o aparelho estava enviando: tenta de novo em ~2 min, não em 30.
                        if !e.starts_with("Auto-cura adiada") { return; }
                        if let Ok(mut cache) = PROVISIONED_IDENTITY_CACHE.write() {
                            if cache.get(&s_target).is_some_and(|(at, cid)| *at == now && *cid == comp_id) {
                                match now.checked_sub(Duration::from_secs(1800 - AUTO_HEAL_RETRY_SECS)) {
                                    Some(earlier) => { cache.insert(s_target.clone(), (earlier, comp_id)); }
                                    None => { cache.remove(&s_target); }
                                }
                            }
                        }
                    });
                }
            } else if let Ok(mut cache) = PROVISIONED_IDENTITY_CACHE.write() {
                cache.remove(&adb_dev.serial);
            }

            let status = if adb_dev.state == "device" {
                "online".to_string()
            } else if adb_dev.state == "unauthorized" {
                "connecting".to_string()
            } else {
                "offline".to_string()
            };

            let persistent_id = if adb_dev.state == "device" {
                resolve_hw_id_cached(&adb_dev.serial)
            } else { None };
            if let Some(ref pid) = persistent_id {
                adb_hw_ids.insert(adb_dev.serial.clone(), pid.clone());
            }

            let (brand, model) = AdbManager::get_device_info(&adb_dev.serial);

            // 1º: ID de hardware (âncora). IP/serial antigos no banco não importam.
            // 2º: só por transporte (serial/endereço/IP) se a linha não pertencer a OUTRO hardware.
            let existing_idx = persistent_id
                .as_deref()
                .and_then(|pid| {
                    db_devices.iter().position(|d| {
                        d.esfera_device_id.as_deref().is_some_and(|e| e.eq_ignore_ascii_case(pid))
                            || d.serial.eq_ignore_ascii_case(pid)
                    })
                })
                .or_else(|| {
                    db_devices.iter().position(|d| {
                        let other_hw = match (d.esfera_device_id.as_deref(), persistent_id.as_deref()) {
                            (Some(e), Some(pid)) => !e.eq_ignore_ascii_case(pid),
                            _ => false,
                        };
                        !other_hw
                            && (d.serial == adb_dev.serial
                                || (!ip_only.is_empty() && d.ip == ip_only)
                                || d.current_adb_address.as_deref() == Some(&adb_dev.serial))
                    })
                });

            // PROTEÇÃO ABSOLUTA DE IDENTIDADE (regra §5 skill: nome protegido contra VPS):
            // 1. Se já estiver no ESF_DeviceIdentity pelo Hardware ID (persistente), usa o nome salvo lá.
            // 2. Se já existir no banco local (db_devices), PRESERVA rigorosamente o nome que o usuário deu.
            // 3. Se for um dispositivo INÉDITO com persistent_id, cria com nome derivado do serial.
            //    Sem persistent_id: NÃO cria registro nem gera nome — mantém offline (anti-ghost).
            let (resolved_name, resolved_sector, resolved_num) = if let Some(ref pid) = persistent_id {
                if let Some((saved_n, saved_s, saved_num, _)) = state_db.get_device_identity(pid) {
                    (saved_n, saved_s, saved_num)
                } else if let Some(idx) = existing_idx {
                    let d = &db_devices[idx];
                    let chosen_name = if !d.name.is_empty() {
                        d.name.clone()
                    } else {
                        // Fallback determinístico: "Celular <Serial>" — NUNCA "Aparelho X"
                                    format!("Celular {}", d.serial.to_uppercase().replace(':', "").replace('.', ""))
                    };
                    let _ = state_db.save_device_identity(pid, &chosen_name, &d.sector, d.device_number, &model);
                    (chosen_name, d.sector.clone(), d.device_number)
                } else {
                    // Dispositivo inédito com persistent_id: usa serial ADB limpo
                            let serial_clean = adb_dev.serial.to_uppercase().replace(':', "").replace('.', "");
                    let gen_name = format!("Celular {}", serial_clean);
                    let next_num = state_db.get_next_device_number();
                    let _ = state_db.save_device_identity(pid, &gen_name, "junior", next_num, &model);
                    (gen_name, "junior".to_string(), next_num)
                }
            } else {
                // SEM persistent_id: não cria registro (anti-ghost rule). Pula para próximo.
                // Mantém status offline já definido acima.
                continue;
            };

            if let Some(idx) = existing_idx {
                let _old_status = db_devices[idx].status.clone();
                let _old_battery = db_devices[idx].battery;
                let _old_address = db_devices[idx].current_adb_address.clone();
                let _old_ip = db_devices[idx].ip.clone();
                let _old_id = db_devices[idx].esfera_device_id.clone();
                db_devices[idx].status = status;
                db_devices[idx].name = resolved_name;
                db_devices[idx].sector = resolved_sector;
                db_devices[idx].device_number = resolved_num;
                if !brand.is_empty() { db_devices[idx].brand = brand; }
                if !model.is_empty() { db_devices[idx].model = model; }
                db_devices[idx].current_adb_address = Some(adb_dev.serial.clone());
                if persistent_id.is_some() { db_devices[idx].esfera_device_id = persistent_id.clone(); }
                if is_wireless && !ip_only.is_empty() { db_devices[idx].ip = ip_only.clone(); }
                db_devices[idx].last_seen_utc = Some(chrono::Utc::now().to_rfc3339());
                if adb_dev.state == "device" {
                    db_devices[idx].battery = get_cached_battery(&adb_dev.serial);
                } else {
                    db_devices[idx].battery = 0;
                }
                let _ = state_db.upsert_device(&db_devices[idx]);
                changed = true;
            } else {
                let battery = if adb_dev.state == "device" {
                    get_cached_battery(&adb_dev.serial)
                } else {
                    0
                };

                let new_dev = Device {
                    id: 0,
                    serial: adb_dev.serial.clone(),
                    name: resolved_name,
                    brand,
                    model,
                    ip: ip_only,
                    port: 5555,
                    status,
                    battery,
                    company_id: target_company_id,
                    device_number: resolved_num,
                    sector: resolved_sector,
                    esfera_device_id: persistent_id,
                    current_adb_address: Some(adb_dev.serial.clone()),
                    last_seen_utc: Some(chrono::Utc::now().to_rfc3339()),
                    via_tunnel: false,
                };
                let _ = state_db.upsert_device(&new_dev);
                changed = true;
            }
        }

        let mut refreshed_db = if changed { state_db.get_devices(target_company_id) } else { db_devices };

        // Cruza o estado de Presença WebSocket (SessionManager) e Túnel Reverso com o DB:
        // O Hardware ID (EsferaDeviceId) é a ÚNICA FONTE DA VERDADE. O IP é volátil.
        let mut ws_online_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
        for dev in &mut refreshed_db {
            if let Some(ref uuid) = dev.esfera_device_id {
                // 1. Presença WebSocket direta do APK (esfera-agent)
                if let Some(sess) = crate::session_manager::get_session(uuid) {
                    if sess.ws_connected {
                        ws_online_ids.insert(uuid.clone());
                        dev.status = "online".to_string();
                        if sess.battery_level > 0 {
                            dev.battery = sess.battery_level as i32;
                        }
                        if !sess.ip.is_empty() && dev.ip != sess.ip {
                            dev.ip = sess.ip.clone();
                            let new_adb_addr = format!("{}:5555", sess.ip);
                            dev.current_adb_address = Some(new_adb_addr);
                            let ip_to_connect = sess.ip.clone();
                            std::thread::spawn(move || {
                                let _ = AdbManager::connect_device(&ip_to_connect, 5555);
                            });
                        }
                    }
                }

                // 2. Túnel Reverso de Execução
                if crate::tunnel_server::is_tunnel_active(uuid) {
                    dev.via_tunnel = true;
                    dev.status = "online".to_string();
                    if let Some(addr) = crate::tunnel_server::tunnel_local_ip(uuid) {
                        if dev.current_adb_address.as_deref() != Some(addr.as_str()) {
                            dev.current_adb_address = Some(addr);
                        }
                    }
                }
            }
        }

        for dev in &mut refreshed_db {
            if dev.via_tunnel {
                continue;
            }
            if let Some(ref uuid) = dev.esfera_device_id {
                if ws_online_ids.contains(uuid) {
                    continue;
                }
            }

            let matching_adb = active_adb_list
                .iter()
                .filter(|adb_d| {
                    let dev_hw = dev.esfera_device_id.as_deref().unwrap_or("");
                    let adb_hw = adb_hw_ids.get(&adb_d.serial).map(String::as_str);
                    transport_matches_device(dev, &adb_d.serial, &adb_d.state, adb_hw)
                })
                .max_by_key(|adb_d| match adb_d.state.as_str() {
                    "device" => 2,
                    "unauthorized" => 1,
                    _ => 0,
                });

            if let Some(adb_d) = matching_adb {
                if adb_d.state == "device" {
                    dev.status = "online".to_string();
                    if dev.current_adb_address.as_deref() != Some(&adb_d.serial) {
                        dev.current_adb_address = Some(adb_d.serial.clone());
                    }
                    let _ = CONNECTING_SINCE.write().map(|mut m| m.remove(&connecting_key(dev)));
                } else if adb_d.state == "unauthorized" {
                    let key = connecting_key(dev);
                    let entered_at = CONNECTING_SINCE
                        .write()
                        .ok()
                        .map(|mut map| *map.entry(key).or_insert_with(Instant::now));
                    let within_timeout = entered_at
                        .map(|t| Instant::now().duration_since(t) <= CONNECTING_TIMEOUT)
                        .unwrap_or(false);
                    dev.status = if within_timeout { "connecting".to_string() } else { "offline".to_string() };
                    dev.battery = 0;
                    dev.via_tunnel = false;
                } else {
                    dev.status = "offline".to_string();
                    dev.battery = 0;
                    dev.via_tunnel = false;
                    let _ = CONNECTING_SINCE.write().map(|mut m| m.remove(&connecting_key(dev)));
                }
            } else {
                // Dispositivo ausente do ADB local e sem presença WS/Túnel ativa -> offline imediato
                dev.status = "offline".to_string();
                dev.battery = 0;
                dev.via_tunnel = false;
                let _ = CONNECTING_SINCE.write().map(|mut m| m.remove(&connecting_key(dev)));
            }
        }

        // Limpeza periódica de chaves expiradas em CONNECTING_SINCE (evita crescimento ilimitado)
        if let Ok(mut map) = CONNECTING_SINCE.write() {
            map.retain(|_, t| t.elapsed() <= CONNECTING_TIMEOUT);
        }

        // PONTE VPS -> LOCAL: consulta dispositivos ao vivo da VPS com timeout ultra-rápido (400ms)
        let live_vps: Vec<serde_json::Value> = {
            let rt = tokio::runtime::Handle::try_current();
            if let Ok(_h) = rt {
                tauri::async_runtime::block_on(async {
                    let client = hub_client.lock().await.clone();
                    if let Some(client) = client {
                        match tokio::time::timeout(
                            std::time::Duration::from_millis(400),
                            client.send_command(0, "get_live_devices", serde_json::json!({"companyId": target_company_id}))
                        ).await {
                            Ok(Ok(val)) => val.as_array().cloned().unwrap_or_default(),
                            _ => Vec::new(),
                        }
                    } else {
                        Vec::new()
                    }
                })
            } else {
                Vec::new()
            }
        };
        // Deduplica conexões ativas na nuvem pertencentes ao mesmo ID único (esfera_device_id)
        let mut deduped_vps: Vec<serde_json::Value> = Vec::new();
        for v in live_vps {
            let id = v.get("esfera_device_id").and_then(|s| s.as_str()).unwrap_or("");
            if !id.is_empty() {
                if let Some(pos) = deduped_vps.iter().position(|existing| existing.get("esfera_device_id").and_then(|s| s.as_str()) == Some(id)) {
                    let old_seen = deduped_vps[pos].get("last_seen_utc").and_then(|s| s.as_str()).unwrap_or("");
                    let new_seen = v.get("last_seen_utc").and_then(|s| s.as_str()).unwrap_or("");
                    if new_seen > old_seen {
                        deduped_vps[pos] = v;
                    }
                    continue;
                }
            }
            deduped_vps.push(v);
        }
        let live_vps = deduped_vps;

        // IDs que o VPS considera vivos (para marcar offline os que saíram).
        let live_ids: std::collections::HashSet<String> = live_vps
            .iter()
            .filter_map(|v| {
                let st = v.get("status").and_then(|s| s.as_str()).unwrap_or("offline").to_lowercase();
                if st == "online" || st == "degraded" {
                    v.get("esfera_device_id").and_then(|s| s.as_str()).map(|s| s.to_string())
                } else {
                    None
                }
            })
            .collect();

        for live in &live_vps {
            let esfera_id = live.get("esfera_device_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            if esfera_id.is_empty() { continue; }
            let vps_status = live.get("status").and_then(|v| v.as_str()).unwrap_or("offline");
            let mapped_status = match vps_status.to_lowercase().as_str() {
                "online" => "online",
                "degraded" => "degraded",
                _ => "offline",
            }.to_string();
            let is_vps_active = mapped_status == "online" || mapped_status == "degraded";
            let battery = live.get("battery_level").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
            let vps_adb_addr = live.get("current_adb_address").and_then(|v| v.as_str()).unwrap_or("");
            let vps_ip = live.get("ip").and_then(|v| v.as_str()).unwrap_or("");

            let existing_pos = refreshed_db
                .iter()
                .position(|d| device_matches_live(d, live));

            if let Some(pos) = existing_pos {
                // Item #40: "online no ADB local" só pelo ID físico lido no transporte, nunca pelo IP salvo.
                let adb_local_online = adb_local_online_by_id(&refreshed_db[pos], &active_adb_list, &adb_hw_ids);
                if adb_local_online {
                    refreshed_db[pos].status = "online".to_string();
                } else if is_vps_active {
                    refreshed_db[pos].status = mapped_status.clone();
                    refreshed_db[pos].via_tunnel = true;
                } else if refreshed_db[pos].status != "online" {
                    refreshed_db[pos].status = "offline".to_string();
                    refreshed_db[pos].via_tunnel = false;
                    refreshed_db[pos].battery = 0;
                }
                if refreshed_db[pos].esfera_device_id.is_none() {
                    refreshed_db[pos].esfera_device_id = Some(esfera_id.clone());
                }
                if refreshed_db[pos].current_adb_address.is_none() && !vps_adb_addr.is_empty() {
                    refreshed_db[pos].current_adb_address = Some(vps_adb_addr.to_string());
                }
                let vps_assigned_port = live.get("assigned_vps_port").and_then(|v| v.as_u64()).unwrap_or(0) as i32;
                if vps_assigned_port > 0 {
                    refreshed_db[pos].port = vps_assigned_port;
                }
                if is_vps_active && battery > 0 {
                    refreshed_db[pos].battery = battery;
                }
                let _ = state_db.upsert_device(&refreshed_db[pos]);
                continue;
            }
            // Device remoto AINDA NÃO está no banco local. O nome é ANCORADO ao Hardware ID:
            let (protected_name, protected_sector, protected_num) = if let Some((saved_n, saved_s, saved_num, _)) = state_db.get_device_identity(&esfera_id) {
                (saved_n, saved_s, saved_num)
            } else if let Some(d) = state_db.get_device_by_esfera_id(&esfera_id) {
                (d.name, d.sector, d.device_number)
            } else {
                // Regra §5: nome de fallback é ANCORAADO ao EsferaDeviceId (hardware ID),
                // nunca um rótulo genérico em lote ("Aparelho X").
                let gen_name = format!("Celular {}", esfera_id);
                let next_num = state_db.get_next_device_number();
                let _ = state_db.save_device_identity(&esfera_id, &gen_name, "junior", next_num, "Smartphone");
                (gen_name, "junior".to_string(), next_num)
            };

            let vps_assigned_port = live.get("assigned_vps_port").and_then(|v| v.as_u64()).unwrap_or(0) as i32;

            let new_dev = Device {
                id: 0,
                serial: esfera_id.clone(),
                name: protected_name.clone(),
                brand: String::new(),
                model: String::new(),
                port: vps_assigned_port,
                status: mapped_status.clone(),
                battery: if is_vps_active { battery } else { 0 },
                company_id: target_company_id,
                device_number: protected_num,
                sector: protected_sector.clone(),
                esfera_device_id: Some(esfera_id.clone()),
                current_adb_address: if vps_adb_addr.is_empty() { None } else { Some(vps_adb_addr.to_string()) },
                last_seen_utc: live.get("last_seen_utc").and_then(|v| v.as_str()).map(|s| s.to_string()),
                via_tunnel: is_vps_active,
                ip: vps_ip.to_string(),
            };
            let _ = state_db.upsert_device(&new_dev);
            refreshed_db.push(new_dev);
        }

        // Remove/marca offline devices remotos que NÃO estão mais ativos no VPS nem no túnel local.
        for dev in &mut refreshed_db {
            if dev.via_tunnel {
                if let Some(ref id) = dev.esfera_device_id {
                    let local_tunnel_up = crate::tunnel_server::is_tunnel_active(id);
                    if !local_tunnel_up && !live_ids.contains(id) {
                        let adb_local_online = adb_local_online_by_id(dev, &active_adb_list, &adb_hw_ids);
                        if !adb_local_online {
                            dev.status = "offline".to_string();
                            dev.via_tunnel = false;
                            dev.battery = 0;
                        }
                    }
                }
            }
        }

        // FILTRO DE FANTASMAS: remove devices do DB local que NÃO estão nem no ADB
        // local ativo nem possuem identidade provisionada (EsferaDeviceId).
        let active_adb_set: std::collections::HashSet<String> =
            active_adb_list.iter().map(|a| a.serial.clone()).collect();
        refreshed_db.retain(|d| {
            if d.via_tunnel || d.esfera_device_id.is_some() || d.status == "connecting" {
                true
            } else {
                active_adb_set.contains(&d.serial)
                    || d.current_adb_address.as_deref().map_or(false, |a| active_adb_set.contains(a))
            }
        });

        // Unifica a lista final: funde cartões que compartilhem o mesmo EsferaDeviceId, IP ou Endereço ADB
        let mut final_deduped: Vec<Device> = Vec::new();
        for dev in refreshed_db {
            if let Some(pos) = final_deduped.iter().position(|existing| {
                // Item #40: dois IDs físicos diferentes são dois aparelhos, mesmo dividindo IP/endereço velho.
                if let (Some(a), Some(b)) = (existing.esfera_device_id.as_deref(), dev.esfera_device_id.as_deref()) {
                    if !a.trim().is_empty() && !b.trim().is_empty() {
                        return a.eq_ignore_ascii_case(b);
                    }
                }
                // Match prioritário por EsferaDeviceId
                (existing.esfera_device_id.is_some() && dev.esfera_device_id.is_some() && existing.esfera_device_id == dev.esfera_device_id)
                // Match por serial exato
                || (!existing.serial.is_empty() && existing.serial == dev.serial)
                // Match por IP:Porta exato (quando contiver ponto e porta)
                || (!existing.ip.is_empty() && existing.ip.contains('.') && existing.ip == dev.ip)
                || (existing.current_adb_address.is_some() && dev.current_adb_address.is_some() && existing.current_adb_address == dev.current_adb_address)
            }) {
                // Mescla os dados priorizando o card mais ativo (online > connecting > degraded > offline)
                let existing_weight = match final_deduped[pos].status.as_str() {
                    "online" => 3,
                    "connecting" => 2,
                    "degraded" => 1,
                    _ => 0,
                };
                let dev_weight = match dev.status.as_str() {
                    "online" => 3,
                    "connecting" => 2,
                    "degraded" => 1,
                    _ => 0,
                };

                if dev_weight > existing_weight || (dev_weight == existing_weight && dev.via_tunnel) {
                    let mut merged = dev;
                    if merged.esfera_device_id.is_none() {
                        merged.esfera_device_id = final_deduped[pos].esfera_device_id.clone();
                    }
                    if !final_deduped[pos].name.is_empty() {
                        merged.name = final_deduped[pos].name.clone();
                    }
                    final_deduped[pos] = merged;
                } else if final_deduped[pos].esfera_device_id.is_none() && dev.esfera_device_id.is_some() {
                    final_deduped[pos].esfera_device_id = dev.esfera_device_id;
                }
            } else {
                final_deduped.push(dev);
            }
        }
        let mut refreshed_db = final_deduped;

        // Garante que qualquer aparelho desconectado/offline tenha battery=0, via_tunnel=false
        // e persiste esse status em runtime no SQLite para todas as visualizações.
        for dev in &mut refreshed_db {
            let is_connected = dev.status == "online" || dev.status == "online_agent" || dev.status == "degraded";
            if !is_connected {
                dev.battery = 0;
                dev.via_tunnel = false;
            }
            state_db.set_device_runtime_state(
                &dev.serial,
                dev.esfera_device_id.as_deref(),
                dev.company_id,
                &dev.status,
                dev.battery,
            );
        }

        Ok(refreshed_db)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command(async)]
pub fn get_hpc_capabilities(state: State<'_, AppState>, token: String) -> Result<crate::adb_manager::EsferaHardwareCaps, String> {
    validate_session(&state.sessions, &token)?;
    Ok(AdbManager::get_hardware_capabilities())
}

#[tauri::command]
pub async fn run_adb_diagnostic(state: State<'_, AppState>, token: String) -> Result<crate::adb_manager::EsferaAdbDiagnosticResult, String> {
    validate_session(&state.sessions, &token)?;
    tauri::async_runtime::spawn_blocking(move || {
        Ok(AdbManager::run_diagnostic())
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn restart_adb_server(state: State<'_, AppState>, token: String) -> Result<String, String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" { return Err("Apenas gestores podem executar esta operacao.".into()); }
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::restart_server()
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn scan_adb_subnet(state: State<'_, AppState>, token: String, subnet_prefix: String) -> Result<Vec<String>, String> {
    validate_session(&state.sessions, &token)?;
    tauri::async_runtime::spawn_blocking(move || {
        Ok(AdbManager::scan_subnet(&subnet_prefix))
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn deploy_adb_keepalive(state: State<'_, AppState>, token: String, serial: String) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::deploy_keepalive(&serial)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn resolve_spintax(state: State<'_, AppState>, token: String, text: String) -> Result<String, String> {
    validate_session(&state.sessions, &token)?;
    Ok(crate::spintax::resolve_spintax(&text))
}

#[tauri::command]
pub fn spintax_combinations(state: State<'_, AppState>, token: String, text: String) -> Result<u64, String> {
    validate_session(&state.sessions, &token)?;
    Ok(crate::spintax::spintax_combinations(&text))
}

/// Instala o daemon kernel-level (device-agent) em um aparelho via ADB:
/// envia o binário + scripts para /data/adb/earlypoint e executa o instalador.
#[tauri::command(async)]
pub fn install_kernel_agent(
    state: State<'_, AppState>,
    token: String,
    serial: String,
) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    use std::path::PathBuf;

    // 1. Resolve o serial ADB ativo
    let resolved = AdbManager::resolve_target_serial(&serial)?;

    // 2. Localiza o binário do daemon (prioriza o bundled; fallback para target do device-agent)
    let candidates: Vec<PathBuf> = [
        "binaries/esfera-agent",
        "device-agent/target/aarch64-linux-android/release/device-agent",
        "device-agent/target/armv7-linux-androideabi/release/device-agent",
        "device-agent/target/aarch64-linux-android/release/esfera-agent",
        "device-agent/target/armv7-linux-androideabi/release/esfera-agent",
    ]
    .iter()
    .map(PathBuf::from)
    .collect();

    let bin_path = candidates
        .iter()
        .find(|p| p.exists())
        .ok_or_else(|| {
            "Binário esfera-agent não encontrado. Compile com: cargo build --release --target aarch64-linux-android (em device-agent/) e copie para src-tauri/binaries/esfera-agent".to_string()
        })?;

    let script_dir = PathBuf::from("src-agent/scripts");
    let daemon_script = script_dir.join("00_earlypoint_daemon.sh");
    let install_script = script_dir.join("install.sh");
    if !daemon_script.exists() || !install_script.exists() {
        return Err("Scripts do daemon não encontrados em src-agent/scripts/".to_string());
    }

    // 3. Prepara diretório remoto
    let mut mkdir_cmd = crate::adb_manager::create_cmd("adb");
    mkdir_cmd.args(["-s", &resolved, "shell", "mkdir", "-p", "/data/local/tmp/earlypoint"]);
    let _ = crate::adb_manager::run_cmd_timeout(mkdir_cmd, std::time::Duration::from_secs(5));

    // 4. Push do binário + scripts
    for (local, remote) in [
        (bin_path.as_path(), "/data/local/tmp/earlypoint/esfera-agent"),
        (daemon_script.as_path(), "/data/local/tmp/earlypoint/00_earlypoint_daemon.sh"),
        (install_script.as_path(), "/data/local/tmp/earlypoint/install.sh"),
    ] {
        let mut cmd = crate::adb_manager::create_cmd("adb");
        cmd.args(["-s", &resolved, "push", &local.to_string_lossy(), remote]);
        let out = crate::adb_manager::run_cmd_timeout(cmd, std::time::Duration::from_secs(60))
            .map_err(|e| format!("Falha no push de {}: {}", remote, e))?;
        if !out.status.success() {
            return Err(format!("Falha no push de {} para o aparelho", remote));
        }
    }

    // 5. Determina o EsferaDeviceId do aparelho (para o handshake do túnel)
    let devices = state.db.get_devices(0);
    let hwid = devices
        .iter()
        .find(|d| d.serial == resolved || d.esfera_device_id.as_deref() == Some(resolved.as_str()))
        .and_then(|d| d.esfera_device_id.clone())
        .unwrap_or_default();

    // 6. Servidor do túnel = IP LAN desta máquina + porta configurada
    let cfg = crate::config::load_config();
    let server = format!(
        "{}:{}",
        AdbManager::get_host_lan_ip(),
        cfg.tunnel_server_port
    );

    // 7. Executa o instalador no aparelho (root)
    let mut install_cmd = crate::adb_manager::create_cmd("adb");
    install_cmd.args([
        "-s",
        &resolved,
        "shell",
        "sh",
        "/data/local/tmp/earlypoint/install.sh",
        &server,
        &cfg.tunnel_server_port.to_string(),
        &hwid,
    ]);
    let out = crate::adb_manager::run_cmd_timeout(install_cmd, std::time::Duration::from_secs(90))
        .map_err(|e| format!("Falha ao executar o instalador: {}", e))?;
    let combined = format!(
        "{} {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    Ok(format!(
        "✅ Daemon Esfera instalado em {} (túnel → {}:{}) {}{}",
        resolved,
        server,
        cfg.tunnel_server_port,
        if out.status.success() { "" } else { " (com avisos) " },
        combined.trim()
    ))
}

#[tauri::command(async)]
pub fn get_hardware_uuid(state: State<'_, AppState>, token: String) -> Result<String, String> {
    validate_session(&state.sessions, &token)?;
    Ok(AdbManager::get_hardware_uuid())
}

#[tauri::command]
pub async fn connect_adb_device(
    state: State<'_, AppState>,
    token: String,
    ip: String,
    port: i32,
    company_id: i32,
    device_number: i32,
    sector: String,
    device_name: Option<String>,
) -> Result<String, String> {
    log_connect(&format!("[CONNECT] ipc_entered fn=connect_adb_device ip={} port={} company_id={}", ip, port, company_id));
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    let state_db = state.db.clone();

    tauri::async_runtime::spawn_blocking(move || {
        log_connect("[CONNECT] worker_entered fn=connect_adb_device");
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let start_time = std::time::Instant::now();
            let (target_ip, target_port) = if ip.contains(':') {
                let parts: Vec<&str> = ip.split(':').collect();
                let parsed_port = parts.get(1).and_then(|p| p.trim().parse::<i32>().ok()).unwrap_or(if port <= 0 { 5555 } else { port });
                (parts[0].trim().to_string(), parsed_port)
            } else {
                (ip.trim().to_string(), if port <= 0 { 5555 } else { port })
            };

            log_connect(&format!("[CONNECT] entered ip={}:{} company_id={}", target_ip, target_port, company_id));

            // ── 1. CHECAGEM DE DISPOSITIVO REMOTO / VPS ─────────────────────────────
            log_connect("[CONNECT] get_devices_start");
            let all_devs = state_db.get_devices(company_id);
            log_connect(&format!("[CONNECT] get_devices_end count={}", all_devs.len()));

            // Item #40: IP / ip:porta é volátil e não aponta cadastro; só o ID físico (ou serial USB).
            let target_is_network = is_network_transport(&target_ip) || target_ip.parse::<std::net::Ipv4Addr>().is_ok();
            let existing_dev = all_devs.into_iter().find(|d| {
                d.esfera_device_id.as_deref().is_some_and(|e| e.eq_ignore_ascii_case(&target_ip))
                    || (!target_is_network
                        && (d.serial == target_ip || d.current_adb_address.as_deref() == Some(&target_ip)))
            });
            log_connect(&format!("[CONNECT] existing_lookup_end found={}", existing_dev.is_some()));

            log_connect("[CONNECT] tunnel_check_start");
            let active_by_target = crate::tunnel_server::is_tunnel_active(&target_ip);
            let active_by_eid = existing_dev
                .as_ref()
                .and_then(|d| d.esfera_device_id.as_deref())
                .map(|eid| crate::tunnel_server::is_tunnel_active(eid))
                .unwrap_or(false);
            log_connect(&format!("[CONNECT] tunnel_check_end active_by_target={} active_by_eid={}", active_by_target, active_by_eid));

            let is_remote_device = target_ip.starts_with("ESF-")
                || existing_dev.as_ref().map(|d| d.via_tunnel).unwrap_or(false)
                || active_by_target
                || active_by_eid;

            log_connect(&format!("[CONNECT] remote_decision={}", is_remote_device));

            if is_remote_device {
                log_connect(&format!("[CONNECT] remote_detected target={}", target_ip));
                let esfera_id = existing_dev
                    .as_ref()
                    .and_then(|d| d.esfera_device_id.clone())
                    .unwrap_or_else(|| if target_ip.starts_with("ESF-") { target_ip.clone() } else { format!("ESF-{}", target_ip) });

                let final_name = device_name
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| existing_dev.as_ref().map(|d| d.name.clone()).unwrap_or_else(|| format!("Celular {}", device_number)));

                let is_active = active_by_target || active_by_eid;
                let status_str = if is_active { "online".to_string() } else { "degraded".to_string() };

                log_connect("[CONNECT] db_upsert_start");
                let dev = Device {
                    id: existing_dev.as_ref().map(|d| d.id).unwrap_or(0),
                    serial: format!("{}:{}", target_ip, target_port),
                    name: final_name.clone(),
                    brand: existing_dev.as_ref().map(|d| d.brand.clone()).unwrap_or_else(|| "Android".to_string()),
                    model: existing_dev.as_ref().map(|d| d.model.clone()).unwrap_or_else(|| "Smartphone".to_string()),
                    ip: target_ip.clone(),
                    port: target_port,
                    status: status_str,
                    battery: existing_dev.as_ref().map(|d| d.battery).unwrap_or(90),
                    company_id,
                    device_number,
                    sector,
                    esfera_device_id: Some(esfera_id),
                    current_adb_address: Some(format!("{}:{}", target_ip, target_port)),
                    last_seen_utc: Some(chrono::Utc::now().to_rfc3339()),
                    via_tunnel: true,
                };
                let _ = state_db.upsert_device(&dev);
                log_connect("[CONNECT] db_upsert_end");

                let elapsed = start_time.elapsed().as_millis();
                log_connect(&format!("[CONNECT] returning elapsed_ms={}", elapsed));
                return Ok(format!("✅ Dispositivo remoto {} cadastrado via VPS Hub em {}ms!", final_name, elapsed));
            }

            // ── 2. PROBAÇÃO DE ADB LOCAL ──────────────────────────────────────────
            log_connect("[CONNECT] probe_start");
            let is_local_tcp_open = {
                let addr_str = format!("{}:{}", target_ip, target_port);
                if let Ok(sa) = addr_str.parse() {
                    std::net::TcpStream::connect_timeout(&sa, std::time::Duration::from_millis(1500)).is_ok()
                } else {
                    false
                }
            };
            log_connect(&format!("[CONNECT] probe_end is_local_tcp={}", is_local_tcp_open));

            let serial = format!("{}:{}", target_ip, target_port);

            // Item #40: sem resposta não há ID físico para ler; nada é vinculado pelo IP
            // (antes criava "ESF-<ip>" ou herdava o cadastro de quem teve esse IP).
            if !is_local_tcp_open && target_is_network {
                log_connect("[CONNECT] local_adb_unreachable — nada vinculado (sem ID físico)");
                return Err(format!("{} não respondeu. Nada foi vinculado: o aparelho só é ligado ao cadastro depois de ler o ID físico dele. Confira a rede e a depuração Wi-Fi.", serial));
            }
            // Se o TCP local NÃO responder em 1.5s: NENHUM COMANDO ADB É EXECUTADO!
            if !is_local_tcp_open {
                log_connect("[CONNECT] local_adb_unreachable — bypassing all adb commands");
                let esfera_id = existing_dev
                    .as_ref()
                    .and_then(|d| d.esfera_device_id.clone())
                    .unwrap_or_else(|| format!("ESF-{}", target_ip.replace('.', "_")));

                let final_name = device_name
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| if device_number > 0 { device_number.to_string() } else { target_ip.clone() });

                let is_active = crate::tunnel_server::is_tunnel_active(&esfera_id);
                let status_str = if is_active { "online".to_string() } else { "degraded".to_string() };

                log_connect("[CONNECT] db_upsert_start");
                let dev = Device {
                    id: existing_dev.as_ref().map(|d| d.id).unwrap_or(0),
                    serial: serial.clone(),
                    name: final_name.clone(),
                    brand: "Android".to_string(),
                    model: "Smartphone".to_string(),
                    ip: target_ip.clone(),
                    port: target_port,
                    status: status_str,
                    battery: 90,
                    company_id,
                    device_number,
                    sector,
                    esfera_device_id: Some(esfera_id),
                    current_adb_address: Some(serial.clone()),
                    last_seen_utc: Some(chrono::Utc::now().to_rfc3339()),
                    via_tunnel: true,
                };
                let _ = state_db.upsert_device(&dev);
                log_connect("[CONNECT] db_upsert_end");

                let elapsed = start_time.elapsed().as_millis();
                log_connect(&format!("[CONNECT] returning elapsed_ms={}", elapsed));
                return Ok(format!("✅ Dispositivo {} vinculado com sucesso em {}ms!", final_name, elapsed));
            }

            // ── 3. APENAS SE FOR WI-FI LOCAL ACESSÍVEL: ───────────────────────────
            log_connect("[CONNECT] adb_connect_start");
            let adb_conn_res = AdbManager::connect_device(&target_ip, target_port);
            log_connect(&format!("[CONNECT] adb_connect_end ok={}", adb_conn_res.is_ok()));

            log_connect("[CONNECT] device_info_start");
            let (brand, model) = if adb_conn_res.is_ok() {
                AdbManager::get_device_info(&serial)
            } else {
                ("Android".to_string(), "Smartphone".to_string())
            };
            log_connect(&format!("[CONNECT] device_info_end brand={} model={}", brand, model));

            let final_name = device_name
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| if device_number > 0 { device_number.to_string() } else { target_ip.clone() });

            log_connect("[CONNECT] persistent_id_start");
            let persistent_id = if adb_conn_res.is_ok() {
                AdbManager::identity_for_first_adoption(&serial)?
            } else {
                return Err("Não foi possível ler a identidade do aparelho; tente de novo".into());
            };
            log_connect(&format!("[CONNECT] persistent_id_end pid={}", persistent_id));

            if adb_conn_res.is_ok() {
                let s_clone = serial.clone();
                let pid_clone = persistent_id.clone();
                std::thread::spawn(move || {
                    log_connect("[CONNECT] inject_immunity_start");
                    let _ = AdbManager::inject_device_immunity(&s_clone, Some(&pid_clone));
                    log_connect("[CONNECT] inject_immunity_end");

                    log_connect("[CONNECT] deploy_keepalive_start");
                    let _ = AdbManager::deploy_keepalive(&s_clone);
                    log_connect("[CONNECT] deploy_keepalive_end");
                });
            }

            let is_tunnel_active = crate::tunnel_server::is_tunnel_active(&persistent_id)
                || crate::tunnel_server::is_tunnel_active(&target_ip);

            let status_str = if adb_conn_res.is_ok() || is_tunnel_active {
                "online".to_string()
            } else {
                "degraded".to_string()
            };

            log_connect("[CONNECT] db_upsert_start");
            let dev = Device {
                id: existing_dev.as_ref().map(|d| d.id).unwrap_or(0),
                serial: serial.clone(),
                name: final_name.clone(),
                brand,
                model,
                ip: target_ip.clone(),
                port: target_port,
                status: status_str,
                battery: 90,
                company_id,
                device_number,
                sector,
                esfera_device_id: Some(persistent_id),
                current_adb_address: Some(serial.clone()),
                last_seen_utc: Some(chrono::Utc::now().to_rfc3339()),
                via_tunnel: adb_conn_res.is_err(),
            };
            state_db.upsert_device(&dev)?;
            log_connect("[CONNECT] db_upsert_end");

            let elapsed = start_time.elapsed().as_millis();
            log_connect(&format!("[CONNECT] returning elapsed_ms={}", elapsed));
            Ok(format!("✅ Dispositivo {} conectado com sucesso em {}ms!", final_name, elapsed))
        }));

        match panic_res {
            Ok(res) => res,
            Err(e) => {
                let panic_msg = if let Some(s) = e.downcast_ref::<&str>() {
                    s.to_string()
                } else if let Some(s) = e.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "Erro interno / panic no worker".to_string()
                };
                log_connect(&format!("[CONNECT] PANIC_DETECTED msg={}", panic_msg));
                Err(format!("Erro no processo: {}", panic_msg))
            }
        }
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn pair_and_connect_adb_device(
    state: State<'_, AppState>,
    token: String,
    ip: String,
    pair_port: u16,
    pair_code: String,
    connect_port: u16,
    company_id: i32,
    device_number: i32,
    sector: String,
    device_name: Option<String>,
) -> Result<String, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    let state_db = state.db.clone();

    tauri::async_runtime::spawn_blocking(move || {
        let clean_ip = ip.split(':').next().unwrap_or(&ip).trim().to_string();
        let pair_res = AdbManager::pair_device(&clean_ip, pair_port, &pair_code)?;

        let conn_port = if connect_port == 0 { 5555 } else { connect_port };
        let connect_res = AdbManager::connect_device(&clean_ip, conn_port as i32)?;

        let wireless_serial = format!("{}:{}", clean_ip, conn_port);
        let _ = crate::adb_manager::create_cmd("adb")
            .args(["-s", &wireless_serial, "shell", "setprop", "persist.adb.tcp.port", "5555"])
            .output();
        let _ = AdbManager::deploy_keepalive(&wireless_serial);
        let persistent_id = AdbManager::identity_for_first_adoption(&wireless_serial)?;
        let _ = AdbManager::inject_device_immunity(&wireless_serial, Some(&persistent_id));

        let (brand, model) = AdbManager::get_device_info(&wireless_serial);
        let final_name = device_name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| if device_number > 0 { device_number.to_string() } else { clean_ip.clone() });

        let device = Device {
            id: 0,
            serial: wireless_serial.clone(),
            name: final_name,
            brand,
            model,
            ip: clean_ip,
            port: conn_port as i32,
            status: "online".to_string(),
            battery: 100,
            company_id,
            device_number,
            sector,
            // Item #40: grava pelo ID físico lido (sem ele o upsert cairia no casamento por endereço).
            esfera_device_id: Some(persistent_id),
            current_adb_address: Some(wireless_serial),
            last_seen_utc: Some(chrono::Utc::now().to_rfc3339()),
            via_tunnel: false,
        };
        state_db.upsert_device(&device)?;

        Ok(format!("Celular Pareado e Conectado com Sucesso! {} ({})", pair_res, connect_res))
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command(async)]
pub fn disconnect_adb_device(state: State<'_, AppState>, token: String, serial: String) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    let result = AdbManager::disconnect_device(&serial)?;
    // Log na empresa do aparelho (na empresa 0 ninguém o via), pelo nome cadastrado.
    let device = state.db.get_all_devices().into_iter().find(|d| d.serial == serial
        || d.current_adb_address.as_deref() == Some(serial.as_str())
        || d.esfera_device_id.as_deref() == Some(serial.as_str()));
    if let Some(device) = device {
        let label = if device.name.trim().is_empty() { serial.clone() } else { device.name.clone() };
        state.db.queue_add_log(device.company_id, "info", "ADB Engine", &format!("Aparelho {} desconectado.", label));
    }
    Ok(result)
}

#[tauri::command]
pub fn delete_device(state: State<'_, AppState>, token: String, serial: String) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" {
        return Err("Acesso Negado: apenas Master ou Gestor podem remover dispositivos.".to_string());
    }
    let db = &state.db;
    db.delete_device(&serial)
}

#[tauri::command(async)]
pub fn update_device(state: State<'_, AppState>, token: String, mut device: Device) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, device.company_id)?;
    if device.id > 0 { authorize_device_id(&state, &token, device.id)?; }
    let db = &state.db;

    if let Ok(num) = device.name.trim().parse::<i32>() {
        device.device_number = num;
    }

    let target_serial = if !device.serial.is_empty() {
        device.serial.clone()
    } else {
        device.current_adb_address.clone().unwrap_or_default()
    };

    // Item #40: o ID físico já cadastrado manda. Ler o ID pelo serial/endereço salvo só quando o
    // cadastro ainda não tem ID: o "ip:porta" velho pode estar com OUTRO celular agora, e o nome
    // iria para a identidade errada.
    let stored_id = device.esfera_device_id.clone().filter(|e| !e.trim().is_empty());
    let actual_esfera_id = if let Some(id) = stored_id {
        id
    } else if !target_serial.is_empty() {
        AdbManager::get_persistent_device_id(&target_serial).unwrap_or_else(|| target_serial.clone())
    } else {
        String::new()
    };

    if !actual_esfera_id.is_empty() {
        device.esfera_device_id = Some(actual_esfera_id.clone());
        let _ = db.save_device_identity(&actual_esfera_id, &device.name, &device.sector, device.device_number, &device.model);
    }

    let _ = db.update_device_config(&device);
    let _ = db.upsert_device(&device);

    // Propaga o novo nome para o Banco de Dados da VPS (Hub) imediatamente
    let esfera_id_opt = device.esfera_device_id
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            db.get_device_by_esfera_id(&device.serial)
                .and_then(|d| d.esfera_device_id)
        });

    if let Some(esfera_id) = esfera_id_opt {
        if !esfera_id.is_empty() {
            let hub = state.hub_client.clone();
            let id2 = esfera_id.clone();
            let name2 = device.name.clone();
            let cid = device.company_id;
            tauri::async_runtime::spawn(async move {
                // 1. Envia via Hub WebSocket se conectado
                let client = hub.lock().await.clone();
                if let Some(client) = client {
                    let _ = client.send_command(
                        cid,
                        "rename_device",
                        serde_json::json!({ "esferaDeviceId": id2, "name": name2 }),
                    ).await;
                }

                // 2. Envia via HTTP Checkin Server se hub remoto estiver ativo
                let cfg = crate::config::load_config();
                if cfg.hub_enabled && cfg.mode != "standalone" && !cfg.hub_address.is_empty() {
                    let host = cfg.hub_address.split(':').next().unwrap_or("127.0.0.1");
                    let client = reqwest::Client::builder()
                        .timeout(std::time::Duration::from_secs(4))
                        .build();
                    if let Ok(c) = client {
                        let _ = c.post(format!("http://{}:{}/api/devices/rename", host, cfg.checkin_server_port))
                            .json(&serde_json::json!({
                                "esfera_device_id": id2,
                                "name": name2,
                                "company_id": cid
                            }))
                            .send()
                            .await;
                    }
                }
            });
        }
    }
    Ok(())
}

/// Atualiza remotamente o APK do agente num celular, SEM SSH: envia o comando
/// `self_update <url>` através do VPS (túnel), e o agente baixa e instala o APK.
/// `apk_url` deve ser servida por um backend/VPS acessível pelo celular.
#[tauri::command]
pub async fn remote_update_agent(
    state: State<'_, AppState>,
    token: String,
    esfera_device_id: String,
    apk_url: String,
    company_id: i32,
) -> Result<String, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    if apk_url.is_empty() || !(apk_url.starts_with("http://") || apk_url.starts_with("https://")) {
        return Err("URL do APK inválida (use http(s)://...).".to_string());
    }
    let hub = state.hub_client.lock().await.clone();
    if hub.is_none() {
        return Err("Hub não conectado. Verifique o Token do Hub em Configurações.".to_string());
    }
    match HubClient::send_command(
        hub.as_ref().unwrap(),
        company_id,
        "send_device_command",
        serde_json::json!({
            "companyId": company_id,
            "esferaDeviceId": esfera_device_id,
            "command": format!("self_update {}", apk_url)
        }),
    ).await {
        Ok(v) => Ok(v.get("output").and_then(|o| o.as_str()).unwrap_or("comando enviado").to_string()),
        Err(e) => Err(format!("Falha ao enviar atualização: {}", e)),
    }
}

#[tauri::command]
pub fn optimize_device(state: State<'_, AppState>, token: String, serial: String) -> Result<String, String> {
    let _session = validate_session(&state.sessions, &token)?;
    let commands = vec![
        "dumpsys deviceidle disable",
        "settings put global wifi_sleep_policy 2",
        "settings put global low_power 0",
        "settings put global low_power_trigger_level 0",
        "settings put global wifi_scan_always_enabled 1",
        "settings put global stay_on_while_plugged_in 7",
        "settings put global adb_allowed_connection_time 0",
        "setprop persist.adb.tcp.port 5555",
        "dumpsys deviceidle whitelist +com.google.android.gms",
        "dumpsys deviceidle whitelist +com.android.shell",
    ];
    let mut results = Vec::new();
    for cmd in commands {
        let mut adb = crate::adb_manager::create_cmd("adb");
        adb.args(["-s", &serial, "shell", cmd]);
        let output = crate::adb_manager::run_cmd_timeout(adb, std::time::Duration::from_secs(6));
        match output {
            Ok(_) => results.push(format!("✓ {}", cmd)),
            Err(e) => results.push(format!("✗ {}: {}", cmd, e)),
        }
    }
    Ok(results.join("\n"))
}

#[tauri::command(async)]
pub fn get_device_ip(state: State<'_, AppState>, token: String, serial: String) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    AdbManager::get_device_wifi_ip(&serial)
}

// ============================================================
// CAMPANHAS
// ============================================================

#[tauri::command]
pub fn get_campaigns(state: State<'_, AppState>, token: String, company_id: i32) -> Result<Vec<Campaign>, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    let db = &state.db;
    Ok(db.get_campaigns(company_id))
}

#[tauri::command]
pub fn create_campaign(state: State<'_, AppState>, token: String, campaign: Campaign) -> Result<i32, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, campaign.company_id)?;
    if session.role == "colaborador" {
        return Err("Acesso Negado: Colaborador não pode criar campanhas.".to_string());
    }
    let db = &state.db;
    let id = db.create_campaign(&campaign)?;
    db.queue_add_log(
        campaign.company_id,
        "info",
        "Central Campanhas",
        &format!("Nova campanha criada: {}", campaign.name),
    );
    Ok(id)
}

#[tauri::command]
pub fn update_campaign(state: State<'_, AppState>, token: String, campaign: Campaign) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, campaign.company_id)?;
    if session.role == "colaborador" {
        return Err("Acesso Negado: Colaborador não pode alterar campanhas.".to_string());
    }
    let db = &state.db;
    db.update_campaign(&campaign)
}

/// Núcleo de editar campanha pela API de controle, com a validação que a tela faz antes de salvar:
/// mensagem e intervalo conferidos quando mudam (`check_message`); só aparelhos, como o "Salvar
/// aparelhos" da tela, não confere a mensagem. Aparelho tem que ser da empresa da campanha.
pub(crate) fn update_campaign_core(state: &AppState, campaign: &Campaign, check_message: bool) -> Result<(), String> {
    let db = &state.db;
    let company_id = db.get_campaign_company_id(campaign.id).ok_or_else(|| "Campanha não encontrada.".to_string())?;
    if company_id != campaign.company_id { return Err("Campanha não encontrada nesta empresa.".to_string()); }
    if check_message {
        if campaign.message.trim().is_empty() { return Err("Informe o corpo da mensagem.".to_string()); }
        let (hourly, daily) = db.network_limits().map_err(|_| "Não foi possível conferir o teto da rede. Tente de novo.".to_string())?;
        let sheet_columns = db.campaign_sheet_columns(campaign.id).map_err(|_| "Não foi possível conferir as colunas da planilha. Tente de novo.".to_string())?;
        if let Some(problem) = campaign_message_error_with_columns(campaign, hourly, daily, &sheet_columns) { return Err(problem); }
        if campaign.delay_min < MIN_CAMPAIGN_DELAY_SECS {
            return Err(format!("O intervalo mínimo entre envios é de {} segundos: abaixo disso o chip bate o limite por hora em minutos.", MIN_CAMPAIGN_DELAY_SECS));
        }
        if campaign.delay_max < campaign.delay_min {
            return Err("Intervalo de envio inválido: o máximo deve ser maior ou igual ao mínimo.".to_string());
        }
    }
    let devices = db.get_devices(company_id);
    if let Some(unknown) = campaign.device_ids.iter().find(|id| !devices.iter().any(|d| d.esfera_device_id.as_deref() == Some(id.as_str()) || d.serial == **id)) {
        return Err(format!("Aparelho '{}' não é desta empresa.", unknown));
    }
    db.update_campaign(campaign)
}

#[tauri::command]
pub fn soft_delete_campaign(state: State<'_, AppState>, token: String, campaign_id: i32) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    let db = &state.db;
    let company_id = db.get_campaign_company_id(campaign_id)
        .ok_or_else(|| "Campanha não encontrada.".to_string())?;
    check_company_access(&session, company_id)?;
    if session.role == "colaborador" {
        return Err("Acesso Negado: Colaborador não pode excluir campanhas.".to_string());
    }
    soft_delete_campaign_core(&state, campaign_id)
}

/// Núcleo de excluir (IPC e API de controle): só campanha fora de execução; limpa os contatos temporários.
pub(crate) fn soft_delete_campaign_core(state: &AppState, campaign_id: i32) -> Result<(), String> {
    let db = &state.db;
    let company_id = db.get_campaign_company_id(campaign_id)
        .ok_or_else(|| "Campanha não encontrada.".to_string())?;
    let devices = db.get_campaigns(company_id).into_iter().find(|c| c.id == campaign_id).map(|c| c.device_ids);
    db.soft_delete_campaign(campaign_id)?;
    // Campanha pausada excluída: apaga também os contatos temporários dos aparelhos dela.
    if let Some(device_ids) = devices {
        crate::dispatcher::cleanup_campaign_contacts(state.db.clone(), company_id, device_ids);
    }
    Ok(())
}

#[tauri::command]
pub fn set_campaign_status(
    state: State<'_, AppState>,
    token: String,
    campaign_id: i32,
    status: String,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    let company_id = state.db.get_campaign_company_id(campaign_id).ok_or("Campanha nao encontrada.")?;
    check_company_access(&session, company_id)?;
    match status.as_str() {
        "running" => start_campaign(state, token, campaign_id),
        "paused" => pause_campaign(state, token, campaign_id),
        "stopped" => stop_campaign(state, token, campaign_id),
        _ => Err("Estado de campanha invalido.".into()),
    }
}

// ============================================================
// AUTOMAÇÕES
// ============================================================

#[tauri::command]
pub fn get_automations(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<Vec<AutomationRule>, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    let db = &state.db;
    Ok(db.get_automations(company_id))
}

#[tauri::command]
pub fn create_automation(
    state: State<'_, AppState>,
    token: String,
    automation: AutomationRule,
) -> Result<i32, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, automation.company_id)?;
    let db = &state.db;
    let id = db.create_automation(&automation)?;
    db.queue_add_log(
        automation.company_id,
        "info",
        "Motor Automações",
        &format!("Nova regra criada: {}", automation.name),
    );
    Ok(id)
}

#[tauri::command]
pub fn update_automation(
    state: State<'_, AppState>,
    token: String,
    automation: AutomationRule,
) -> Result<(), String> {
    authorize_automation(&state, &token, automation.id)?;
    let db = &state.db;
    db.update_automation(&automation)
}

#[tauri::command]
pub fn soft_delete_automation(
    state: State<'_, AppState>,
    token: String,
    automation_id: i32,
) -> Result<(), String> {
    authorize_automation(&state, &token, automation_id)?;
    let db = &state.db;
    db.soft_delete_automation(automation_id)
}

// ============================================================
// LOGS
// ============================================================

#[tauri::command]
/// Logs da empresa (mais novos primeiro): `limit` até 1000 (padrão 100) e `beforeId` para
/// "carregar mais" a partir do último id recebido.
pub fn get_logs(state: State<'_, AppState>, token: String, company_id: i32, limit: Option<u32>, before_id: Option<i32>) -> Result<Vec<crate::db::AuditLog>, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    Ok(state.db.get_logs_page(company_id, limit.unwrap_or(100), before_id))
}

#[tauri::command]
pub fn add_log(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
    log_type: String,
    source: String,
    message: String,
) -> Result<(), String> {
    let _session = validate_session(&state.sessions, &token)?;
    let db = &state.db;
    db.add_log(company_id, &log_type, &source, &message)
}

#[tauri::command]
pub fn clear_logs(state: State<'_, AppState>, token: String, company_id: i32) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" { return Err("Apenas master ou gestor pode limpar os logs.".into()); }
    check_company_access(&session, company_id)?;
    state.db.clear_logs(company_id)
}

// ============================================================
// ADB REMOTO
// ============================================================

#[tauri::command]
pub async fn capture_device_screen(state: State<'_, AppState>, token: String, serial: String) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    capture_device_screen_core(&state, serial).await
}

/// Núcleo da captura de tela (IPC e API de controle): túnel para remoto, ADB local para os demais.
pub(crate) async fn capture_device_screen_core(state: &AppState, serial: String) -> Result<String, String> {
    // Device remoto (via_tunnel): roteia a captura pelo túnel VPS, que empurra até
    // o agente Kotlin executar o screencap localmente. Sem isso, o capture tentava
    // ADB local (inexistente para remoto) e falhava com "não foi possível capturar".
    if let Some(company_id) = resolve_remote_target(&state, &serial) {
        match send_remote_adb_command(&state, company_id, &serial, "screencap -p | base64 -w 0").await {
            Ok(b64) if !b64.trim().is_empty() => return Ok(b64.trim().to_string()),
            // Túnel existe (via_tunnel) mas o comando não voltou: presença viva, ADB morto.
            Ok(_) => return Err("Túnel ADB do celular está indisponível (presença ativa). Aguardando reconexão do túnel...".to_string()),
            Err(e) => return Err(format!("Falha ao capturar via túnel: {}. Verifique se o celular está online.", e)),
        }
    }
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::capture_screen(&serial)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn send_adb_tap(state: State<'_, AppState>, token: String, serial: String, x: u32, y: u32) -> Result<(), String> {
    authorize_device_serial(&state, &token, &serial)?;
    // Bifurcação A: device remoto (via_tunnel) roteia comando para o VPS, que
    // empurra pelo túnel até o agente Kotlin executar localmente (sem root).
    if let Some(company_id) = resolve_remote_target(&state, &serial) {
        let cmd = format!("input tap {} {}", x, y);
        send_remote_adb_command(&state, company_id, &serial, &cmd).await?;
        return Ok(());
    }
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::tap_screen(&serial, x, y)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn send_adb_keyevent(state: State<'_, AppState>, token: String, serial: String, keycode: u32) -> Result<(), String> {
    authorize_device_serial(&state, &token, &serial)?;
    if let Some(company_id) = resolve_remote_target(&state, &serial) {
        let cmd = format!("input keyevent {}", keycode);
        send_remote_adb_command(&state, company_id, &serial, &cmd).await?;
        return Ok(());
    }
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::send_keyevent(&serial, keycode)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn send_adb_input_text(state: State<'_, AppState>, token: String, serial: String, text: String) -> Result<(), String> {
    authorize_device_serial(&state, &token, &serial)?;
    if let Some(company_id) = resolve_remote_target(&state, &serial) {
        let escaped = text.replace(' ', "%s").replace('\'', "\\'");
        let cmd = format!("input text '{}'", escaped);
        send_remote_adb_command(&state, company_id, &serial, &cmd).await?;
        return Ok(());
    }
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::input_text(&serial, &text)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn apply_device_settings(
    state: State<'_, AppState>,
    token: String,
    serial: String,
    stay_awake: Option<bool>,
    dark_mode: Option<bool>,
    show_touches: Option<bool>,
    animation_scale: Option<f32>,
    dpi: Option<i32>,
) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::apply_advanced_settings(&serial, stay_awake, dark_mode, show_touches, animation_scale, dpi)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn reboot_adb_device(
    state: State<'_, AppState>,
    token: String,
    serial: String,
) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::reboot_device(&serial)
    }).await.map_err(|e| e.to_string())?
}

/// Se `serial` for o esfera_device_id de um device remoto (via_tunnel), devolve o
/// company_id para rotear ações via VPS. Caso contrário, None (ação local ADB).
fn resolve_remote_target(state: &AppState, serial: &str) -> Option<i32> {
    // serial de device remoto == esfera_device_id (definido no merge de get_devices).
    if let Some(dev) = state.db.get_device_by_esfera_id(serial) {
        if dev.via_tunnel {
            return Some(dev.company_id);
        }
    }
    None
}

/// Envia um comando para execução local no agente Kotlin via túnel VPS e devolve a saída.
pub async fn send_remote_adb_command(state: &AppState, company_id: i32, esfera_device_id: &str, command: &str) -> Result<String, String> {
    let client = state.hub_client.lock().await.clone().ok_or_else(|| "Hub não conectado. Faça login novamente.".to_string())?;
    let resp = client.send_command(company_id, "send_device_command", serde_json::json!({
        "esferaDeviceId": esfera_device_id,
        "command": command,
        "companyId": company_id,
    })).await?;
    resp.get("output").and_then(|s| s.as_str()).map(|s| s.to_string())
        .ok_or_else(|| "resposta do device sem saída".to_string())
}

// ============================================================
// CHIPS
// ============================================================

// Comandos de chip usam a mesma trava do disparador e revalidam o vínculo sob a trava.
fn chip_owner_for_change(state: &AppState, token: &str, chip_id: i32) -> Result<(i32,i32,String,Option<String>), String> {
    authorize_chip(state, token, chip_id)?;
    let session = validate_session(&state.sessions, token)?;
    let owner = state.db.chip_owner(chip_id)?;
    if session.role != "master" && session.company_id != Some(owner.1) { return Err("Acesso negado: chip de outra empresa.".into()); }
    Ok(owner)
}

fn change_device_chip(state: &AppState, token: &str, chip_id: i32, replacement: Option<(&str,&str)>) -> Result<(), String> {
    if let Some((phone, _)) = replacement {
        let digits = phone.chars().filter(|c| c.is_ascii_digit()).count();
        if !(10..=13).contains(&digits) { return Err("Informe o número do chip com DDD (10 a 13 dígitos).".into()); }
    }
    let owner = chip_owner_for_change(state, token, chip_id)?;
    let lock = crate::dispatcher::device_operation_lock_for_id(owner.0);
    let _guard = lock.try_lock().map_err(|_| "Aparelho ocupado em envio ou outra operação; tente novamente.".to_string())?;
    let current = chip_owner_for_change(state, token, chip_id)?;
    if current != owner { return Err("O chip mudou de aparelho; atualize a tela e tente novamente.".into()); }
    if state.db.chip_device_has_running_campaign(current.1, &current.2, current.3.as_deref())? {
        return Err("Pause a campanha deste aparelho antes de alterar o chip.".into());
    }
    match replacement {
        Some((phone,name)) => state.db.update_device_chip(chip_id, owner.0, phone, name),
        None => state.db.remove_device_chip(chip_id, owner.0),
    }
}

#[tauri::command]
pub fn remove_device_chip(state: State<'_, AppState>, token: String, chip_id: i32) -> Result<(), String> {
    change_device_chip(&state, &token, chip_id, None)
}

#[tauri::command]
pub fn update_device_chip(state: State<'_, AppState>, token: String, chip_id: i32, phone: String, name: String) -> Result<(), String> {
    change_device_chip(&state, &token, chip_id, Some((&phone,&name)))
}

#[tauri::command]
pub fn get_company_chips(state: State<'_, AppState>, token: String, company_id: i32) -> Result<Vec<Chip>, String> {
    let session = validate_session(&state.sessions, &token)?;
    if company_id <= 0 || (session.role != "master" && session.company_id != Some(company_id)) { return Err("Acesso negado: empresa inválida ou não autorizada.".into()); }
    state.db.get_company_chips(company_id)
}

#[cfg(test)]
mod comandos_de_chip_tests {
    use super::*;
    #[test]
    fn gerenciamento_de_chips_comandos_bloqueiam_outro_usuario_campanha_e_envio() {
        let path=std::env::temp_dir().join(format!("esfera_cmd_chip_{}.db",std::process::id()));
        let _=std::fs::remove_file(&path);
        let db=Arc::new(Database::init(path.to_string_lossy().as_ref()).unwrap());
        let other=db.create_company("Outra",5).unwrap();
        db.pooled_conn().unwrap().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId) VALUES('cmd-chip','Teste',1)",[]).unwrap();
        let d=db.get_devices(1).into_iter().find(|d|d.serial=="cmd-chip").unwrap();
        let id=db.add_chip(d.id,"11999990001","A").unwrap();
        let mut sessions=SessionManager::new();
        let allowed=sessions.create_session(1,"gestor","gestor",Some(1));
        let denied=sessions.create_session(2,"gestor2","gestor",Some(other.id));
        let state=AppState { db:db.clone(), sessions:Arc::new(Mutex::new(sessions)), hub_client:Arc::new(TokioMutex::new(None)) };
        assert!(change_device_chip(&state,&denied,id,None).is_err());
        let lock=crate::dispatcher::device_operation_lock_for_id(d.id);
        let guard=lock.try_lock().unwrap();
        assert!(change_device_chip(&state,&allowed,id,None).unwrap_err().contains("ocupado"));
        drop(guard);
        db.pooled_conn().unwrap().execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status,SelectedDevices) VALUES('C','Oi',1,'running',?1)",rusqlite::params![serde_json::json!(["cmd-chip"]).to_string()]).unwrap();
        assert!(change_device_chip(&state,&allowed,id,None).unwrap_err().contains("Pause"));
        db.pooled_conn().unwrap().execute("UPDATE ESF_Campaign SET Status='paused'",[]).unwrap();
        change_device_chip(&state,&allowed,id,Some(("11999990002","B"))).unwrap();
        assert_eq!(db.get_chips(d.id)[0].phone_number,"11999990002");
        change_device_chip(&state,&allowed,id,None).unwrap();
        // Sem o cadastro removido, o aparelho segue com a linha própria criada sozinha.
        assert_ne!(db.get_chips(d.id)[0].id, id);
    }
}

#[tauri::command]
pub fn get_device_chips(state: State<'_, AppState>, token: String, device_id: i32) -> Result<Vec<Chip>, String> {
    authorize_device_id(&state, &token, device_id)?;
    let db = &state.db;
    Ok(db.get_chips(device_id))
}

#[tauri::command]
pub fn add_device_chip(
    state: State<'_, AppState>,
    token: String,
    device_id: i32,
    phone: String,
    name: String,
) -> Result<i32, String> {
    authorize_device_id(&state, &token, device_id)?;
    let db = &state.db;
    db.add_chip(device_id, &phone, &name)
}

#[tauri::command]
pub fn update_chip_status(
    state: State<'_, AppState>,
    token: String,
    chip_id: i32,
    status: String,
) -> Result<(), String> {
    authorize_chip(&state, &token, chip_id)?;
    let db = &state.db;
    db.update_chip_status(chip_id, &status)?;
    // Chip liberado na tela Aparelhos: os WhatsApp banidos do aparelho voltam junto.
    if status == "livre" { db.clear_whatsapp_bans_of_chip(chip_id)?; }
    Ok(())
}

#[tauri::command]
pub fn set_chip_restriction(
    state: State<'_, AppState>,
    token: String,
    chip_id: i32,
    restriction_type: String,
    days: Option<i32>,
) -> Result<(), String> {
    authorize_chip(&state, &token, chip_id)?;
    let db = &state.db;
    let restricted_until = if restriction_type == "restrito_custom" {
        let d = days.unwrap_or(1).max(1);
        format!("{} days", d)
    } else if restriction_type == "restrito_7d" {
        "7 days".to_string()
    } else {
        "1 day".to_string()
    };
    db.set_chip_restriction(chip_id, &restriction_type, &restricted_until)
}

#[tauri::command]
pub fn confirm_chip_release(state: State<'_, AppState>, token: String, chip_id: i32) -> Result<(), String> {
    authorize_chip(&state, &token, chip_id)?;
    let db = &state.db;
    db.confirm_chip_release(chip_id)?;
    db.clear_whatsapp_bans_of_chip(chip_id)
}

#[tauri::command]
pub fn move_chip(
    state: State<'_, AppState>,
    token: String,
    chip_id: i32,
    target_device_id: i32,
) -> Result<(), String> {
    authorize_chip(&state, &token, chip_id)?;
    authorize_device_id(&state, &token, target_device_id)?;
    let db = &state.db;
    db.move_chip(chip_id, target_device_id)
}

#[tauri::command]
pub fn set_chip_holder(
    state: State<'_, AppState>,
    token: String,
    chip_id: i32,
    holder: String,
) -> Result<(), String> {
    authorize_chip(&state, &token, chip_id)?;
    let db = &state.db;
    db.set_chip_holder(chip_id, &holder)
}

#[tauri::command]
pub fn mark_chip_reserve(
    state: State<'_, AppState>,
    token: String,
    chip_id: i32,
    is_reserve: bool,
) -> Result<(), String> {
    authorize_chip(&state, &token, chip_id)?;
    let db = &state.db;
    db.mark_chip_reserve(chip_id, is_reserve)
}

#[tauri::command]
pub fn get_restricted_chips(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<Vec<Chip>, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    let db = &state.db;
    Ok(db.get_restricted_chips_without_reserve(company_id))
}

// ============================================================
// CONTATOS
// ============================================================

#[tauri::command]
pub fn get_campaign_contacts(
    state: State<'_, AppState>,
    token: String,
    campaign_id: i32,
) -> Result<Vec<Contact>, String> {
    authorize_campaign(&state, &token, campaign_id)?;
    let db = &state.db;
    Ok(db.get_contacts(campaign_id))
}

#[tauri::command]
pub fn import_campaign_contacts(
    state: State<'_, AppState>,
    token: String,
    campaign_id: i32,
    contacts: Vec<(String, String)>,
    documents: Option<Vec<String>>,
    extra_fields: Option<Vec<std::collections::HashMap<String, String>>>,
) -> Result<(), String> {
    authorize_campaign(&state, &token, campaign_id)?;
    let db = &state.db;
    // CNPJ/documento por linha, na mesma ordem dos contatos (opcional).
    let documents = documents.unwrap_or_default();
    let rows = contacts_with_fields(contacts, extra_fields)?
        .into_iter()
        .enumerate()
        .map(|(i, (name, phone, fields))| (name, phone, documents.get(i).cloned().unwrap_or_default(), fields))
        .collect();
    db.import_contacts_full(campaign_id, rows)
}

/// Registro de prova do histórico no Konfiansa: cada conversa, se foi gravada, onde e o erro.
#[tauri::command]
pub fn get_konfiansa_histories(state: State<'_, AppState>, token: String, limit: Option<i64>) -> Result<Vec<crate::db::KonfiansaHistoryRow>, String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" {
        return Err("Somente master e gestor veem o histórico gravado no Konfiansa.".into());
    }
    state.db.list_konfiansa_histories(limit.unwrap_or(200).clamp(1, 2000))
}

// ============================================================
// NÚMEROS DE DISPARO (WhatsApp na Evolution da VPS + quem recebe as respostas), via hub
// ============================================================

fn require_dispatch_manager(state: &AppState, token: &str) -> Result<(), String> {
    let session = validate_session(&state.sessions, token)?;
    if session.role != "master" && session.role != "gestor" {
        return Err("Somente master e gestor gerenciam os números de disparo.".into());
    }
    Ok(())
}

/// "47 99627-1722" -> "5547996271722" (mesma regra do hub e do painel).
pub fn normalize_dispatch_number(raw: &str) -> Result<String, String> {
    let d: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    let d = if d.len() == 10 || d.len() == 11 { format!("55{}", d) } else { d };
    if (d.len() == 12 || d.len() == 13) && d.starts_with("55") && d.as_bytes()[2] != b'0' {
        Ok(d)
    } else {
        Err("Número inválido: informe DDD + número (ex.: 47 99999-8888).".into())
    }
}

pub fn valid_dispatch_instance(name: &str) -> bool {
    (1..=60).contains(&name.len()) && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-'))
}

/// Erro do hub em português. Usa o "erro" que o hub (ou o painel) mandou quando houver.
pub fn dispatch_hub_error(status: u16, body: &str) -> String {
    let erro = serde_json::from_str::<serde_json::Value>(body).ok()
        .and_then(|v| v.get("erro").and_then(|e| e.as_str()).map(|s| s.trim().to_string()))
        .filter(|s| !s.is_empty());
    match (status, erro) {
        (401, _) => "O hub recusou o token desta máquina. Confira o token do hub em Configurações.".into(),
        (403, _) => "Sem permissão: o token do hub desta máquina não pode gerenciar os números de disparo.".into(),
        (_, Some(e)) => e,
        (404, None) => "O hub da VPS ainda não tem esta função (precisa ser atualizado).".into(),
        (502..=504, None) => "O hub não conseguiu falar com a Evolution ou o painel na VPS. Tente de novo em instantes.".into(),
        (s, None) => format!("O hub respondeu HTTP {}.", s),
    }
}

/// Chama o hub da VPS (HTTPS com o certificado fixado, como o histórico do Konfiansa).
async fn dispatch_hub(method: reqwest::Method, path: &str, body: Option<serde_json::Value>) -> Result<serde_json::Value, String> {
    dispatch_hub_timeout(method, path, body, 60).await
}

/// Como `dispatch_hub`, com prazo próprio (a Central atualiza sozinha e não pode ficar presa).
async fn dispatch_hub_timeout(method: reqwest::Method, path: &str, body: Option<serde_json::Value>, secs: u64) -> Result<serde_json::Value, String> {
    let cfg = config::load_config();
    if cfg.hub_token.trim().is_empty() {
        return Err("Token do hub não configurado nesta máquina.".into());
    }
    let addr: std::net::SocketAddr = cfg.hub_address.trim().parse()
        .map_err(|_| "Endereço do hub inválido: use IP:porta em Configurações.".to_string())?;
    let client = crate::hub_client::client_vps(std::time::Duration::from_secs(secs))?;
    let mut req = client.request(method, format!("https://{}:8443{}", addr.ip(), path)).bearer_auth(cfg.hub_token.trim());
    if let Some(b) = body {
        req = req.json(&b);
    }
    let resp = req.send().await.map_err(|e| {
        if e.is_timeout() { "O hub demorou demais para responder. Tente de novo.".to_string() }
        else { "Hub fora do ar: não foi possível conectar à VPS.".to_string() }
    })?;
    let status = resp.status().as_u16();
    let text = resp.text().await.unwrap_or_default();
    if !(200..300).contains(&status) {
        return Err(dispatch_hub_error(status, &text));
    }
    serde_json::from_str(&text).map_err(|_| "Resposta inválida do hub.".to_string())
}

/// Instâncias do WhatsApp do disparo: nome, número, perfil, estado e motivo da queda.
#[tauri::command]
pub async fn get_dispatch_numbers(state: State<'_, AppState>, token: String) -> Result<serde_json::Value, String> {
    require_dispatch_manager(&state, &token)?;
    let v = dispatch_hub(reqwest::Method::GET, "/api/desktop/evolution/instances", None).await?;
    Ok(v.get("instances").cloned().unwrap_or_else(|| serde_json::json!([])))
}

/// QR para conectar a instância: {"conectado":true} ou {"conectado":false,"qr","pairingCode"}.
#[tauri::command]
pub async fn get_dispatch_number_qr(state: State<'_, AppState>, token: String, instancia: String) -> Result<serde_json::Value, String> {
    require_dispatch_manager(&state, &token)?;
    let instancia = instancia.trim().to_string();
    if !valid_dispatch_instance(&instancia) {
        return Err("Nome de instância inválido.".into());
    }
    dispatch_hub(reqwest::Method::POST, "/api/desktop/evolution/qr", Some(serde_json::json!({ "instancia": instancia }))).await
}

/// Cria a instância de um número novo ("disparo-<4 dígitos>" ou "disparo-<apelido>").
#[tauri::command]
pub async fn create_dispatch_number(state: State<'_, AppState>, token: String, numero: String, nome: Option<String>) -> Result<serde_json::Value, String> {
    require_dispatch_manager(&state, &token)?;
    let numero = normalize_dispatch_number(&numero)?;
    let nome = nome.map(|n| n.trim().to_string()).filter(|n| !n.is_empty());
    dispatch_hub(reqwest::Method::POST, "/api/desktop/evolution/instances", Some(serde_json::json!({ "numero": numero, "nome": nome }))).await
}

/// Quem recebe as respostas dos devedores: {"destinos":[...], "padrao": {...}|null}.
#[tauri::command]
pub async fn get_repasse_destinos(state: State<'_, AppState>, token: String) -> Result<serde_json::Value, String> {
    require_dispatch_manager(&state, &token)?;
    dispatch_hub(reqwest::Method::GET, "/api/desktop/repasse/destinos", None).await
}

#[tauri::command]
pub async fn add_repasse_destino(state: State<'_, AppState>, token: String, numero: String, nome: Option<String>) -> Result<serde_json::Value, String> {
    require_dispatch_manager(&state, &token)?;
    let numero = normalize_dispatch_number(&numero)?;
    let nome = nome.unwrap_or_default().trim().to_string();
    dispatch_hub(reqwest::Method::POST, "/api/desktop/repasse/destinos", Some(serde_json::json!({ "numero": numero, "nome": nome }))).await
}

/// Tira um destino; o painel recusa tirar o último (o repasse pararia).
#[tauri::command]
pub async fn remove_repasse_destino(state: State<'_, AppState>, token: String, numero: String) -> Result<serde_json::Value, String> {
    require_dispatch_manager(&state, &token)?;
    let numero: String = numero.chars().filter(|c| c.is_ascii_digit()).collect();
    if numero.is_empty() {
        return Err("Número inválido.".into());
    }
    dispatch_hub(reqwest::Method::POST, "/api/desktop/repasse/destinos/remover", Some(serde_json::json!({ "numero": numero }))).await
}

// ============================================================
// CENTRAL DAS AUTOMAÇÕES (aba "Central"): hub da VPS + o que este Esfera já sabe
// ============================================================

/// Aparelho sem sinal há mais que isto vira pendência.
const CENTRAL_OFFLINE_SECS: i64 = 600;
/// Aparelho fora de campanha sumido há mais que isto só conta no cartão (aposentado/guardado).
const CENTRAL_OFFLINE_ESQUECIDO_SECS: i64 = 3 * 86_400;
/// Ações que o hub repassa ao painel da PA FIXA (a mesma lista do hub e do painel).
pub const CENTRAL_ACOES: [&str; 6] = ["pausar_marcela", "retomar_marcela", "liberar_pedido", "pausar_fila_maiara", "retomar_fila_maiara", "dispensar_pendencia"];
/// A parte da VPS usa o token do hub DESTA máquina (PA FIXA): só o master a vê e opera.
const CENTRAL_SO_MASTER: &str = "Só o administrador geral pode operar as automações da VPS.";

/// Dados locais já lidos do banco (a montagem é pura e testada).
pub struct CentralLocalDados {
    pub campanhas: Vec<Campaign>,
    pub aparelhos: Vec<Device>,
    pub chips: Vec<(Chip, crate::db::NetworkChipStatus)>,
    pub janela: SendWindowStatus,
    pub enviadas_hoje: Option<i64>,
    pub konfiansa_ligado: bool,
    pub historicos: Vec<crate::db::KonfiansaHistoryRow>,
}

/// Data do banco ("2026-11-09 19:00:00", RFC 3339 ou com fração) em UTC.
pub fn central_parse_utc(s: &str) -> Option<chrono::DateTime<chrono::Utc>> {
    let s = s.trim();
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(s) { return Some(t.with_timezone(&chrono::Utc)); }
    ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"].iter()
        .find_map(|f| chrono::NaiveDateTime::parse_from_str(s, f).ok())
        .map(|n| chrono::DateTime::<chrono::Utc>::from_naive_utc_and_offset(n, chrono::Utc))
}

/// ISO-8601 no horário do PC (o mesmo da janela de envio).
pub fn central_iso(t: chrono::DateTime<chrono::Utc>) -> String {
    t.with_timezone(&chrono::Local).format("%Y-%m-%dT%H:%M:%S%:z").to_string()
}

fn central_tempo(secs: i64) -> String {
    let m = secs.max(0) / 60;
    if m < 60 { format!("{} min", m.max(1)) } else if m < 48 * 60 { format!("{} h", m / 60) } else { format!("{} dias", m / 1440) }
}

fn central_acao_local(acao: &str, rotulo: &str, params: serde_json::Value, perigosa: bool, confirmar: Option<String>) -> serde_json::Value {
    serde_json::json!({ "acao": acao, "rotulo": rotulo, "params": params, "perigosa": perigosa, "confirmar": confirmar })
}

fn central_abrir(rotulo: &str, rota: &str) -> serde_json::Value {
    central_acao_local("local:abrir", rotulo, serde_json::json!({ "rota": rota }), false, None)
}

fn central_pendencia(id: String, origem: &str, gravidade: &str, titulo: String, detalhe: String, quando: String,
    telefone: Option<String>, acoes: Vec<serde_json::Value>) -> serde_json::Value {
    let devedor = telefone.filter(|t| !t.is_empty()).map(|t| serde_json::json!({ "documento": null, "telefone": t }));
    serde_json::json!({ "id": id, "origem": origem, "gravidade": gravidade, "titulo": titulo, "detalhe": detalhe,
        "quando": quando, "devedor": devedor, "acoes": acoes })
}

fn central_aparelho_na_campanha(d: &Device, c: &Campaign) -> bool {
    c.device_ids.iter().any(|id| {
        let id = id.trim();
        !id.is_empty() && (id == d.serial || d.esfera_device_id.as_deref() == Some(id) || d.current_adb_address.as_deref() == Some(id))
    })
}

/// Envios mínimos para o freio por respostas julgar o chip (o mesmo REPLY_SAMPLE do db.rs).
const CENTRAL_FREIO_AMOSTRA: usize = 30;
/// Histórico do Konfiansa com erro só vira pendência nestes dias (mesma janela do painel).
const CENTRAL_HIST_ERRO_SECS: i64 = 3 * 86_400;

/// Freio de verdade: chip pausado (ainda valendo) ou ritmo reduzido com envios suficientes para julgar.
/// Chip novo, com poucos envios, nunca entra.
fn central_freio_real(chip: &Chip, st: &crate::db::NetworkChipStatus, agora: chrono::DateTime<chrono::Utc>) -> bool {
    if chip.status == "pausado" {
        return chip.restricted_until.as_deref().and_then(central_parse_utc).map_or(true, |t| t > agora);
    }
    st.state == "reduzido" && st.sample >= CENTRAL_FREIO_AMOSTRA
}

/// Cartões "disparo" e "konfiansa_hist" e as pendências locais.
pub fn central_local(d: &CentralLocalDados, agora: chrono::DateTime<chrono::Utc>) -> (Vec<serde_json::Value>, Vec<serde_json::Value>) {
    let mut pend = Vec::new();
    let rodando: Vec<&Campaign> = d.campanhas.iter().filter(|c| c.status == "running").collect();
    let em_campanha = |dev: &Device| rodando.iter().any(|c| central_aparelho_na_campanha(dev, c));
    let online = |dev: &Device| dev.status.eq_ignore_ascii_case("online");

    // Aparelhos sem sinal.
    let mut offline = 0;
    let mut esquecidos = 0;
    for dev in d.aparelhos.iter().filter(|dev| !online(dev)) {
        offline += 1;
        let visto = dev.last_seen_utc.as_deref().and_then(central_parse_utc);
        let idade = visto.map(|t| (agora - t).num_seconds());
        let usado = em_campanha(dev);
        let gravidade = match idade {
            Some(s) if s <= CENTRAL_OFFLINE_SECS => continue,
            _ if usado => "alta",
            Some(s) if s <= CENTRAL_OFFLINE_ESQUECIDO_SECS => "media",
            _ => { esquecidos += 1; continue; }
        };
        let detalhe = match idade {
            Some(s) => format!("Sem comunicação há {}.{}", central_tempo(s), if usado { " Está numa campanha rodando." } else { "" }),
            None => "Sem registro de comunicação. Está numa campanha rodando.".into(),
        };
        pend.push(central_pendencia(format!("aparelho:offline:{}", dev.id), "aparelho", gravidade,
            format!("Aparelho {} sem comunicação", dev.name), detalhe, central_iso(visto.unwrap_or(agora)), None,
            vec![
                central_acao_local("local:reconectar_aparelho", "Reconectar", serde_json::json!({ "serial": dev.serial, "companyId": dev.company_id }), false, None),
                central_abrir("Abrir aparelhos", "/devices"),
            ]));
    }

    // Campanhas que o sistema pausou sozinho (TRAVA, conta restrita...).
    for c in d.campanhas.iter().filter(|c| c.status == "paused") {
        let Some(motivo) = c.pause_reason.as_deref().map(str::trim).filter(|m| !m.is_empty()) else { continue };
        let quando = central_parse_utc(&c.updated_at).unwrap_or(agora);
        pend.push(central_pendencia(format!("disparo:campanha:{}:pausa", c.id), "disparo", "media",
            format!("Campanha \"{}\" pausada pelo sistema", c.name), crate::db::central_resumo(motivo, 200), central_iso(quando), None,
            vec![
                central_acao_local("local:retomar_campanha", "Retomar", serde_json::json!({ "campaignId": c.id }), true,
                    Some(format!("Retomar a campanha \"{}\"? O disparo volta a enviar.", c.name))),
                central_abrir("Abrir campanhas", "/campaigns"),
            ]));
    }

    // Chips: banidos, restritos e em freio (freio só importa em aparelho de campanha rodando).
    let mut em_freio = 0;
    for (chip, st) in &d.chips {
        let dev = d.aparelhos.iter().find(|x| x.id == chip.device_id);
        let nome = dev.map(|x| x.name.clone()).unwrap_or_else(|| st.device_name.clone());
        let abrir = vec![central_abrir("Abrir aparelhos", "/devices")];
        if chip.status == "banido" {
            pend.push(central_pendencia(format!("disparo:chip:{}:banido", chip.id), "disparo", "alta",
                format!("Chip banido no aparelho {}", nome), "O WhatsApp deste chip foi banido: troque o chip ou tire o aparelho das campanhas.".into(),
                central_iso(agora), None, abrir));
        } else if chip.status.starts_with("restrito") {
            let ate = chip.restricted_until.as_deref().and_then(central_parse_utc);
            if ate.map_or(true, |t| t > agora) {
                let detalhe = match ate { Some(t) => format!("Restrito até {}.", t.with_timezone(&chrono::Local).format("%d/%m %H:%M")), None => "Restrito.".into() };
                pend.push(central_pendencia(format!("disparo:chip:{}:restrito", chip.id), "disparo", "media",
                    format!("Chip restrito no aparelho {}", nome), detalhe, central_iso(agora), None, abrir));
            }
        } else if central_freio_real(chip, st, agora) {
            em_freio += 1;
            if dev.map_or(false, |x| em_campanha(x)) {
                let motivo = if chip.status == "pausado" { "Chip pausado pelo freio de respostas.".to_string() } else { st.reason.clone() };
                pend.push(central_pendencia(format!("disparo:chip:{}:freio", chip.id), "disparo", "media",
                    format!("Chip em freio no aparelho {}", nome), motivo, central_iso(agora), None, abrir));
            }
        }
    }

    // Cartão do disparo.
    let quando_abre = d.janela.next_open_local.as_deref()
        .and_then(|s| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%dT%H:%M").ok())
        .map(|t| t.format("%d/%m às %H:%M").to_string()).unwrap_or_else(|| "no próximo horário".into());
    let rodando_n = rodando.len();
    let ligados_em_campanha = d.aparelhos.iter().any(|x| online(x) && em_campanha(x));
    let (estado, mut detalhe) = if rodando_n == 0 {
        ("pausado", "Nenhuma campanha rodando.".to_string())
    } else if !d.janela.open {
        ("pausado", format!("{} campanha(s) esperando a janela de envio, que abre {}.", rodando_n, quando_abre))
    } else if !ligados_em_campanha {
        ("caido", format!("{} campanha(s) rodando, mas nenhum aparelho delas está com sinal.", rodando_n))
    } else {
        ("ok", format!("{} campanha(s) rodando; janela aberta até {}.", rodando_n, d.janela.closes_at_local.as_deref().unwrap_or("o fim do horário")))
    };
    if esquecidos > 0 { detalhe.push_str(&format!(" {} aparelho(s) sem sinal há mais de 3 dias.", esquecidos)); }
    let mut numeros = vec![
        serde_json::json!({ "rotulo": "Campanhas rodando", "valor": rodando_n }),
        serde_json::json!({ "rotulo": "Aparelhos com sinal", "valor": d.aparelhos.len() - offline }),
        serde_json::json!({ "rotulo": "Aparelhos sem sinal", "valor": offline }),
        serde_json::json!({ "rotulo": "Chips em freio", "valor": em_freio }),
    ];
    if let Some(n) = d.enviadas_hoje { numeros.insert(1, serde_json::json!({ "rotulo": "Enviadas hoje", "valor": n })); }
    let mut acoes = vec![central_abrir("Abrir campanhas", "/campaigns"), central_abrir("Abrir aparelhos", "/devices")];
    if offline > 0 {
        acoes.push(central_acao_local("local:reconectar_todos", "Reconectar aparelhos", serde_json::json!({}), false,
            Some("Reconectar todos os aparelhos agora?".into())));
    }
    for c in rodando.iter().take(3) {
        acoes.push(central_acao_local("local:pausar_campanha", &format!("Pausar \"{}\"", c.name), serde_json::json!({ "campaignId": c.id }), false,
            Some(format!("Pausar a campanha \"{}\"?", c.name))));
    }
    let disparo = serde_json::json!({ "id": "disparo", "nome": "Disparo", "estado": estado, "detalhe": detalhe, "numeros": numeros, "acoes": acoes });

    // Históricos do Konfiansa.
    let conta = |s: &str| d.historicos.iter().filter(|h| h.status == s).count();
    let (erros, pendentes, sem_processo) = (conta("erro"), conta("pendente"), conta("sem_processo"));
    let gravados_24h = d.historicos.iter().filter(|h| h.status == "gravado"
        && h.gravado_em.as_deref().and_then(central_parse_utc).map_or(false, |t| (agora - t).num_seconds() <= 86_400)).count();
    // Lista vem do mais novo: o último resultado decide se a gravação está caída.
    let ultimo_resultado = d.historicos.iter().find(|h| h.status != "pendente").map(|h| h.status.as_str());
    let (k_estado, k_detalhe) = if !d.konfiansa_ligado {
        ("pausado", "Desligado nas Configurações: as conversas do disparo não vão para o Konfiansa.".to_string())
    } else if ultimo_resultado == Some("erro") {
        ("caido", format!("A última gravação falhou. {} conversa(s) com erro esperando nova tentativa.", erros))
    } else {
        ("ok", format!("{} conversa(s) gravada(s) nas últimas 24 h; {} aguardando.", gravados_24h, pendentes))
    };
    let konfiansa = serde_json::json!({
        "id": "konfiansa_hist", "nome": "Históricos no Konfiansa", "estado": k_estado, "detalhe": k_detalhe,
        "numeros": [
            { "rotulo": "Gravados em 24 h", "valor": gravados_24h },
            { "rotulo": "Aguardando", "valor": pendentes },
            { "rotulo": "Com erro", "valor": erros },
            { "rotulo": "Sem processo", "valor": sem_processo },
        ],
        "acoes": [central_abrir("Ver históricos", "/dispatch-numbers")],
    });
    for h in d.historicos.iter().filter(|h| h.status == "erro").take(20) {
        // Data ilegível conta como antiga: não prende pendência para sempre.
        let Some(quando) = central_parse_utc(&h.created_at) else { continue };
        if (agora - quando).num_seconds() > CENTRAL_HIST_ERRO_SECS { continue; }
        let desistiu = h.tentativas >= 20;
        pend.push(central_pendencia(format!("konfiansa_hist:{}", h.history_id), "konfiansa_hist", if desistiu { "alta" } else { "media" },
            format!("Histórico de {} não gravado no Konfiansa", crate::konfiansa_history::fmt_phone(&h.phone)),
            format!("{}{}", if desistiu { "Tentativas esgotadas. " } else { "Vai tentar de novo sozinho. " }, crate::db::central_resumo(&h.erro, 160)),
            central_iso(quando), Some(h.phone.clone()), vec![central_abrir("Ver históricos", "/dispatch-numbers")]));
    }
    (vec![disparo, konfiansa], pend)
}

fn central_gravidade(p: &serde_json::Value) -> u8 {
    match p.get("gravidade").and_then(|g| g.as_str()) { Some("alta") => 0, Some("media") => 1, _ => 2 }
}

fn central_quando(v: &serde_json::Value) -> i64 {
    v.get("quando").and_then(|q| q.as_str()).and_then(central_parse_utc).map_or(i64::MIN, |t| t.timestamp())
}

/// Junta a Central do hub (ou a falha dele) com a parte local. Hub fora não derruba nada.
pub fn central_mesclar(hub: Result<serde_json::Value, String>, locais: Vec<serde_json::Value>, pend_locais: Vec<serde_json::Value>, gerado_em: String) -> serde_json::Value {
    let lista = |v: &serde_json::Value, k: &str| v.get(k).and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let (base, mut falhas) = match hub {
        Ok(v) if v.is_object() => (v, Vec::new()),
        Ok(_) => (serde_json::Value::Null, vec![serde_json::json!("Resposta inválida do hub da VPS.")]),
        Err(e) => (serde_json::Value::Null, vec![serde_json::json!(e)]),
    };
    falhas.extend(lista(&base, "falhas"));
    let ids_locais: Vec<String> = locais.iter().filter_map(|a| a.get("id").and_then(|i| i.as_str()).map(str::to_string)).collect();
    let (primeiros, ultimos): (Vec<_>, Vec<_>) = locais.into_iter().partition(|a| a.get("id").and_then(|i| i.as_str()) == Some("disparo"));
    let mut automacoes = primeiros;
    automacoes.extend(lista(&base, "automacoes").into_iter()
        .filter(|a| !a.get("id").and_then(|i| i.as_str()).map_or(false, |id| ids_locais.iter().any(|l| l == id))));
    automacoes.extend(ultimos);
    let mut pendencias = lista(&base, "pendencias");
    pendencias.extend(pend_locais);
    pendencias.sort_by(|a, b| central_gravidade(a).cmp(&central_gravidade(b)).then(central_quando(b).cmp(&central_quando(a))));
    serde_json::json!({ "geradoEm": gerado_em, "automacoes": automacoes, "pendencias": pendencias, "falhas": falhas })
}

/// Junta os eventos do hub e os locais: mais novo primeiro, no máximo 200.
pub fn central_mesclar_eventos(hub: Vec<serde_json::Value>, locais: Vec<serde_json::Value>) -> Vec<serde_json::Value> {
    let mut todos: Vec<serde_json::Value> = hub.into_iter().chain(locais).collect();
    todos.sort_by(|a, b| central_quando(b).cmp(&central_quando(a)));
    todos.truncate(200);
    todos
}

/// Ação da Central que vai ao hub: só as da lista, com só os parâmetros que ela usa.
pub fn central_acao_valida(acao: &str, params: &serde_json::Value) -> Result<serde_json::Value, String> {
    if acao.starts_with("local:") {
        return Err("Esta ação é feita pela própria tela do Esfera.".into());
    }
    if !CENTRAL_ACOES.contains(&acao) {
        return Err("Ação desconhecida na Central.".into());
    }
    match acao {
        "liberar_pedido" => {
            let id = params.get("pedido_id").and_then(|v| v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse::<i64>().ok())))
                .filter(|n| *n > 0)
                .ok_or_else(|| "Pedido inválido: falta o número do pedido.".to_string())?;
            Ok(serde_json::json!({ "pedido_id": id }))
        }
        "dispensar_pendencia" => {
            let id = params.get("id").and_then(|v| v.as_str()).map(str::trim).unwrap_or("");
            let ok = (1..=200).contains(&id.len()) && id.chars().all(|c| c.is_ascii_alphanumeric() || ":_-./@".contains(c));
            if !ok { return Err("Pendência inválida: falta o identificador.".into()); }
            Ok(serde_json::json!({ "id": id }))
        }
        _ => Ok(serde_json::json!({})),
    }
}

/// Só o master fala com a parte da VPS (o hub usa o token da máquina, não o do usuário).
pub fn central_pode_vps(role: &str) -> bool {
    role == "master"
}

/// Ação da VPS: só o master.
pub fn central_acao_permitida(role: &str) -> Result<(), String> {
    if central_pode_vps(role) { Ok(()) } else { Err(CENTRAL_SO_MASTER.into()) }
}

/// Login da sessão para o log do painel: só caracteres seguros num header (não serve para permissão).
pub fn central_usuario_log(login: &str) -> String {
    let s: String = login.trim().chars().take(64)
        .map(|c| if c.is_ascii_alphanumeric() || "._-@".contains(c) { c } else { '_' }).collect();
    if s.is_empty() { "desconhecido".into() } else { s }
}

/// Busca do devedor: (q só dígitos, chave de telefone, documento). 11 dígitos pode ser CPF ou celular: busca os dois.
pub fn central_busca(q: &str) -> Result<(String, Option<String>, Option<String>), String> {
    let d: String = q.chars().filter(|c| c.is_ascii_digit()).collect();
    if (d.len() == 12 || d.len() == 13) && !d.starts_with("55") {
        return Err("Telefone com 12 ou 13 números precisa começar com 55 (Brasil). Ou digite só DDD + número.".into());
    }
    let (tel, doc) = match d.len() {
        10 | 12 | 13 => (Some(Database::opt_out_key(&d)), None),
        11 => (Some(Database::opt_out_key(&d)), Some(d.clone())),
        14 => (None, Some(d.clone())),
        _ => return Err("Informe CPF (11 números), CNPJ (14) ou telefone com DDD.".into()),
    };
    Ok((d, tel.filter(|k| k.len() >= 10), doc))
}

/// Quem pede e o que vê: empresa do filtro local e se pode a parte da VPS.
struct CentralEscopo {
    empresa: Option<i32>,
    vps: bool,
}

/// Empresa do filtro local: a da sessão quando houver; senão a escolhida na tela (`companyId`); senão todas.
pub fn central_empresa(session_company: Option<i32>, escolhida: Option<i32>) -> Option<i32> {
    session_company.or(escolhida.filter(|c| *c > 0))
}

fn central_escopo(state: &AppState, token: &str, company_id: Option<i32>) -> Result<CentralEscopo, String> {
    require_dispatch_manager(state, token)?;
    let session = validate_session(&state.sessions, token)?;
    Ok(CentralEscopo { empresa: central_empresa(session.company_id, company_id), vps: central_pode_vps(&session.role) })
}

/// Chips e envios do dia: a leitura por chip pesa na conexão que o disparo usa, então vale 60 s.
const CENTRAL_CHIPS_CACHE_SECS: u64 = 60;
type CentralChips = (Vec<(Chip, crate::db::NetworkChipStatus)>, Option<i64>);
static CENTRAL_CHIPS_CACHE: Mutex<Option<(Option<i32>, Instant, CentralChips)>> = Mutex::new(None);

fn central_chips(db: &Database, empresa: Option<i32>, aparelhos: &[Device]) -> CentralChips {
    if let Ok(g) = CENTRAL_CHIPS_CACHE.lock() {
        if let Some((e, t, v)) = g.as_ref() {
            if *e == empresa && t.elapsed() < Duration::from_secs(CENTRAL_CHIPS_CACHE_SECS) { return v.clone(); }
        }
    }
    // Uma só passada por chip (a do network_status); o status do chip vem do get_chips, que é leve.
    let (mut estados, enviadas) = match db.network_status(empresa) {
        Ok(n) => (n.chips.into_iter().map(|c| (c.chip_id, c)).collect::<std::collections::HashMap<_, _>>(), Some(n.sent_today)),
        Err(_) => (std::collections::HashMap::new(), None),
    };
    let mut chips = Vec::new();
    for dev in aparelhos {
        for chip in db.get_chips(dev.id) {
            if let Some(st) = estados.remove(&chip.id) { chips.push((chip, st)); }
        }
    }
    let v = (chips, enviadas);
    if let Ok(mut g) = CENTRAL_CHIPS_CACHE.lock() { *g = Some((empresa, Instant::now(), v.clone())); }
    v
}

fn central_ler_local(db: &Database, empresa: Option<i32>) -> CentralLocalDados {
    let campanhas: Vec<Campaign> = match empresa {
        Some(id) => db.get_campaigns(id),
        None => db.get_companies().iter().flat_map(|c| db.get_campaigns(c.id)).collect(),
    };
    let aparelhos = match empresa { Some(id) => db.get_devices(id), None => db.get_all_devices() };
    let (chips, enviadas_hoje) = central_chips(db, empresa, &aparelhos);
    let ids: std::collections::HashSet<i32> = campanhas.iter().map(|c| c.id).collect();
    let historicos = db.list_konfiansa_histories(500).unwrap_or_default().into_iter()
        .filter(|h| empresa.is_none() || ids.contains(&h.campaign_id)).collect();
    CentralLocalDados {
        campanhas, aparelhos, chips,
        janela: send_window_status_at(chrono::Local::now().naive_local()),
        enviadas_hoje,
        konfiansa_ligado: config::load_config().konfiansa_history_enabled,
        historicos,
    }
}

/// Central: cartões das automações, o que precisa de alguém e as falhas de leitura.
/// O hub fora do ar entra em "falhas"; a parte local aparece sempre. Só o master recebe a parte da VPS.
/// `companyId` (opcional): empresa escolhida na tela para filtrar o que é local.
#[tauri::command]
pub async fn get_central(state: State<'_, AppState>, token: String, company_id: Option<i32>) -> Result<serde_json::Value, String> {
    let esc = central_escopo(&state, &token, company_id)?;
    let db = state.db.clone();
    let empresa = esc.empresa;
    let hub_fut = async {
        if esc.vps { dispatch_hub_timeout(reqwest::Method::GET, "/api/desktop/central", None, 30).await }
        else { Ok(serde_json::json!({})) }
    };
    let (hub, local) = tokio::join!(
        hub_fut,
        tauri::async_runtime::spawn_blocking(move || central_ler_local(&db, empresa)),
    );
    let agora = chrono::Utc::now();
    let (autos, pends, falha_local) = match local {
        Ok(d) => { let (a, p) = central_local(&d, agora); (a, p, None) }
        Err(_) => (Vec::new(), Vec::new(), Some("Não deu para ler os dados do disparo neste computador.".to_string())),
    };
    let mut c = central_mesclar(hub, autos, pends, central_iso(agora));
    if let (Some(f), Some(lista)) = (falha_local, c.get_mut("falhas").and_then(|x| x.as_array_mut())) { lista.push(serde_json::json!(f)); }
    Ok(c)
}

/// Ação de uma automação da VPS (pausar/retomar Marcela e fila da Maiara, liberar pedido,
/// dispensar pendência). Só o master. As "local:*" a tela faz sozinha.
#[tauri::command]
pub async fn central_action(state: State<'_, AppState>, token: String, acao: String, params: Option<serde_json::Value>) -> Result<serde_json::Value, String> {
    require_dispatch_manager(&state, &token)?;
    let session = validate_session(&state.sessions, &token)?;
    let acao = acao.trim().to_string();
    let params = central_acao_valida(&acao, &params.unwrap_or(serde_json::Value::Null))?;
    central_acao_permitida(&session.role)?;
    let corpo = serde_json::json!({ "acao": acao, "params": params, "usuario": central_usuario_log(&session.username) });
    let r = dispatch_hub(reqwest::Method::POST, "/api/desktop/central/acao", Some(corpo)).await?;
    let ok = r.get("ok").and_then(|o| o.as_bool()).unwrap_or(true);
    let mensagem = r.get("mensagem").and_then(|m| m.as_str()).map(str::to_string)
        .unwrap_or_else(|| if ok { "Feito.".into() } else { "O painel não confirmou a ação.".into() });
    Ok(serde_json::json!({ "ok": ok, "mensagem": mensagem }))
}

/// Junta eventos e falhas da busca: hub (None = não consultado; o que veio ou o erro) + locais.
pub fn central_devedor_resposta(hub: Option<Result<serde_json::Value, String>>, locais: Result<Vec<serde_json::Value>, ()>) -> serde_json::Value {
    let mut falhas: Vec<serde_json::Value> = Vec::new();
    let hub_eventos = match hub {
        None => Vec::new(),
        Some(Ok(v)) => {
            falhas.extend(v.get("falhas").and_then(|f| f.as_array()).cloned().unwrap_or_default());
            v.get("eventos").and_then(|e| e.as_array()).cloned().unwrap_or_default()
        }
        Some(Err(e)) => { falhas.push(serde_json::json!(e)); Vec::new() }
    };
    let locais = locais.unwrap_or_else(|_| { falhas.push(serde_json::json!("Não deu para ler o histórico deste computador.")); Vec::new() });
    serde_json::json!({ "eventos": central_mesclar_eventos(hub_eventos, locais), "falhas": falhas })
}

/// Tudo que aconteceu com um devedor (CPF, CNPJ ou telefone): VPS (só master) + disparo, descadastro e Konfiansa daqui.
#[tauri::command]
pub async fn central_devedor(state: State<'_, AppState>, token: String, q: String, company_id: Option<i32>) -> Result<serde_json::Value, String> {
    let esc = central_escopo(&state, &token, company_id)?;
    let (q, tel, doc) = central_busca(&q)?;
    let db = state.db.clone();
    let empresa = esc.empresa;
    let caminho = format!("/api/desktop/central/devedor?q={}", q);
    let hub_fut = async {
        if esc.vps { Some(dispatch_hub_timeout(reqwest::Method::GET, &caminho, None, 30).await) } else { None }
    };
    let (hub, local) = tokio::join!(
        hub_fut,
        tauri::async_runtime::spawn_blocking(move || db.central_devedor_eventos(tel.as_deref(), doc.as_deref(), empresa, 200)),
    );
    let locais = match local {
        Ok(Ok(v)) => Ok(v.into_iter().map(|e| serde_json::json!({
            "quando": central_iso(chrono::DateTime::<chrono::Utc>::from_timestamp(e.ts, 0).unwrap_or_default()),
            "origem": e.origem, "titulo": e.titulo, "detalhe": e.detalhe,
        })).collect()),
        _ => Err(()),
    };
    Ok(central_devedor_resposta(hub, locais))
}

#[cfg(test)]
mod dispatch_numbers_tests {
    use super::*;

    #[test]
    fn numero_ganha_ddi_e_recusa_invalido() {
        assert_eq!(normalize_dispatch_number("47 99627-1722").unwrap(), "5547996271722");
        assert_eq!(normalize_dispatch_number("(47) 3305-4406").unwrap(), "554733054406");
        assert_eq!(normalize_dispatch_number("+55 47 99627-1722").unwrap(), "5547996271722");
        assert!(normalize_dispatch_number("99627-1722").unwrap_err().contains("DDD"));
        assert!(normalize_dispatch_number("").is_err());
        assert!(normalize_dispatch_number("07 99627-1722").is_err());
    }

    #[test]
    fn nome_de_instancia_seguro() {
        assert!(valid_dispatch_instance("disparo-9627"));
        assert!(!valid_dispatch_instance("../instance"));
        assert!(!valid_dispatch_instance(""));
        assert!(!valid_dispatch_instance("a b"));
    }

    #[test]
    fn erro_do_hub_em_portugues() {
        assert!(dispatch_hub_error(401, "").contains("token"));
        assert!(dispatch_hub_error(403, r#"{"erro":"x"}"#).contains("Sem permissão"));
        assert_eq!(dispatch_hub_error(400, r#"{"erro":"Mantenha ao menos um destino."}"#), "Mantenha ao menos um destino.");
        assert_eq!(dispatch_hub_error(404, r#"{"erro":"Painel do repasse não configurado no hub."}"#), "Painel do repasse não configurado no hub.");
        assert!(dispatch_hub_error(404, "").contains("atualizado"));
        assert!(dispatch_hub_error(502, "<html>").contains("Evolution"));
        assert_eq!(dispatch_hub_error(500, ""), "O hub respondeu HTTP 500.");
    }
}

#[cfg(test)]
mod central_tests {
    use super::*;
    use serde_json::json;

    fn agora() -> chrono::DateTime<chrono::Utc> { central_parse_utc("2026-11-09 19:00:00").unwrap() }

    fn aparelho(id: i32, serial: &str, status: &str, visto: Option<&str>) -> Device {
        Device { id, serial: serial.into(), name: format!("Aparelho {}", id), brand: String::new(), model: String::new(), ip: String::new(), port: 0,
            status: status.into(), battery: 0, company_id: 1, device_number: id, sector: String::new(), esfera_device_id: None,
            current_adb_address: None, last_seen_utc: visto.map(str::to_string), via_tunnel: false }
    }

    fn campanha(id: i32, status: &str, devices: &[&str], pausa: Option<&str>) -> Campaign {
        Campaign { id, name: format!("C{}", id), greeting: String::new(), message: String::new(), closing: String::new(), delay_min: 1, delay_max: 2,
            use_spintax: false, use_ai: false, ai_model: String::new(), ai_provider: String::new(), ai_prompt: String::new(),
            device_ids: devices.iter().map(|s| s.to_string()).collect(), return_number: String::new(), status: status.into(),
            contacts_count: 0, sent_count: 0, failed_count: 0, company_id: 1, updated_at: "2026-11-09 18:00:00".into(), pause_reason: pausa.map(str::to_string) }
    }

    fn chip(id: i32, device: i32, status: &str, estado: &str) -> (Chip, crate::db::NetworkChipStatus) {
        (Chip { id, device_id: device, phone_number: String::new(), chip_name: String::new(), status: status.into(), restricted_until: None, created_at: String::new() },
         crate::db::NetworkChipStatus { chip_id: id, device_id: device, device_name: String::new(), reply_rate: None, sample: 30, state: estado.into(), reason: "Ritmo reduzido por poucas respostas".into(), cooldown_seconds: 0 })
    }

    fn historico(id: i64, status: &str, tentativas: i64) -> crate::db::KonfiansaHistoryRow {
        crate::db::KonfiansaHistoryRow { history_id: id, phone_key: "7588052539".into(), phone: "5575988052539".into(), campaign_id: 1, motivo: "silencio".into(),
            first_ts: 0, last_ts: 0, mensagens: 2, texto: String::new(), status: status.into(), processos: String::new(), erro: "Konfiansa fora do ar".into(),
            tentativas, created_at: "2026-11-09 18:30:00".into(), gravado_em: if status == "gravado" { Some("2026-11-09 18:40:00".into()) } else { None },
            texto_externo: String::new(), tipo_externo: 0 }
    }

    fn janela(open: bool) -> SendWindowStatus {
        SendWindowStatus { open, closes_at_local: open.then(|| "20:00".into()), next_open_local: (!open).then(|| "2026-11-10T08:00".into()) }
    }

    fn dados() -> CentralLocalDados {
        CentralLocalDados {
            campanhas: vec![campanha(1, "running", &["A1", "A2"], None), campanha(2, "paused", &[], Some("TRAVA no aparelho A3")), campanha(3, "paused", &[], None)],
            aparelhos: vec![
                aparelho(1, "A1", "online", Some("2026-11-09 18:59:00")),
                aparelho(2, "A2", "offline", Some("2026-11-09 18:30:00")),   // em campanha, 30 min: alta
                aparelho(3, "A3", "offline", Some("2026-11-09 18:55:00")),   // 5 min: ainda não
                aparelho(4, "A4", "offline", Some("2026-11-08 19:00:00")),   // fora de campanha, 1 dia: média
                aparelho(5, "A5", "offline", Some("2026-10-01 10:00:00")),   // sumido há semanas: só conta
            ],
            chips: vec![chip(10, 1, "livre", "reduzido"), chip(11, 4, "livre", "reduzido"), chip(12, 3, "banido", "normal")],
            janela: janela(true),
            enviadas_hoje: Some(42),
            konfiansa_ligado: true,
            historicos: vec![historico(3, "pendente", 0), historico(2, "gravado", 1), historico(1, "erro", 3)],
        }
    }

    fn ids(v: &[serde_json::Value]) -> Vec<String> { v.iter().map(|p| p["id"].as_str().unwrap().to_string()).collect() }

    #[test]
    fn monta_disparo_e_pendencias_locais() {
        let (autos, pend) = central_local(&dados(), agora());
        assert_eq!(ids(&autos), vec!["disparo", "konfiansa_hist"]);
        assert_eq!(autos[0]["estado"], "ok");
        assert!(autos[0]["detalhe"].as_str().unwrap().contains("20:00"));
        assert!(autos[0]["numeros"].as_array().unwrap().iter().any(|n| n["rotulo"] == "Enviadas hoje" && n["valor"] == 42));
        let ids = ids(&pend);
        assert!(ids.contains(&"aparelho:offline:2".to_string()));
        assert!(ids.contains(&"aparelho:offline:4".to_string()));
        assert!(!ids.contains(&"aparelho:offline:3".to_string()));
        assert!(!ids.contains(&"aparelho:offline:5".to_string()));
        assert!(ids.contains(&"disparo:campanha:2:pausa".to_string()));
        assert!(!ids.contains(&"disparo:campanha:3:pausa".to_string()));
        assert!(ids.contains(&"disparo:chip:10:freio".to_string()));
        assert!(!ids.contains(&"disparo:chip:11:freio".to_string()), "freio fora de campanha só conta no cartão");
        assert!(ids.contains(&"disparo:chip:12:banido".to_string()));
        assert!(ids.contains(&"konfiansa_hist:1".to_string()));
        assert!(!ids.contains(&"konfiansa_hist:2".to_string()));
        let a2 = pend.iter().find(|p| p["id"] == "aparelho:offline:2").unwrap();
        assert_eq!((a2["gravidade"].as_str(), a2["origem"].as_str()), (Some("alta"), Some("aparelho")));
        assert_eq!(a2["acoes"][0], json!({"acao": "local:reconectar_aparelho", "rotulo": "Reconectar", "params": {"serial": "A2", "companyId": 1}, "perigosa": false, "confirmar": null}));
        let a4 = pend.iter().find(|p| p["id"] == "aparelho:offline:4").unwrap();
        assert_eq!(a4["gravidade"], "media");
        let c2 = pend.iter().find(|p| p["id"] == "disparo:campanha:2:pausa").unwrap();
        assert_eq!((c2["acoes"][0]["acao"].as_str(), c2["acoes"][0]["perigosa"].as_bool()), (Some("local:retomar_campanha"), Some(true)));
        assert_eq!(c2["acoes"][0]["params"]["campaignId"], 2);
        let k = pend.iter().find(|p| p["id"] == "konfiansa_hist:1").unwrap();
        assert_eq!(k["devedor"]["telefone"], "5575988052539");
        assert_eq!(autos[1]["estado"], "ok");
        assert!(autos[1]["detalhe"].as_str().unwrap().contains("1 conversa(s) gravada(s)"));
        assert!(autos[0]["acoes"].as_array().unwrap().iter().any(|a| a["acao"] == "local:pausar_campanha" && a["params"]["campaignId"] == 1));
    }

    #[test]
    fn estados_do_disparo_e_do_konfiansa() {
        let mut d = dados();
        d.janela = janela(false);
        assert_eq!(central_local(&d, agora()).0[0]["estado"], "pausado");
        let mut d = dados();
        d.aparelhos[0].status = "offline".into();
        assert_eq!(central_local(&d, agora()).0[0]["estado"], "caido");
        let mut d = dados();
        d.campanhas.retain(|c| c.status != "running");
        assert_eq!(central_local(&d, agora()).0[0]["estado"], "pausado");
        let mut d = dados();
        d.historicos = vec![historico(5, "erro", 20), historico(4, "gravado", 1)];
        let (autos, pend) = central_local(&d, agora());
        assert_eq!(autos[1]["estado"], "caido");
        assert_eq!(pend.iter().find(|p| p["id"] == "konfiansa_hist:5").unwrap()["gravidade"], "alta");
        let mut d = dados();
        d.konfiansa_ligado = false;
        assert_eq!(central_local(&d, agora()).0[1]["estado"], "pausado");
    }

    #[test]
    fn hub_fora_nao_derruba_a_central() {
        let (autos, pend) = central_local(&dados(), agora());
        let n = pend.len();
        let c = central_mesclar(Err("Hub fora do ar: não foi possível conectar à VPS.".into()), autos, pend, "g".into());
        assert_eq!(ids(c["automacoes"].as_array().unwrap()), vec!["disparo", "konfiansa_hist"]);
        assert_eq!(c["pendencias"].as_array().unwrap().len(), n);
        assert_eq!(c["falhas"], json!(["Hub fora do ar: não foi possível conectar à VPS."]));
        assert_eq!(c["geradoEm"], "g");
    }

    #[test]
    fn mescla_hub_com_local_na_ordem() {
        let hub = json!({
            "geradoEm": "x",
            "automacoes": [{"id": "maiara"}, {"id": "ponte"}, {"id": "disparo", "estado": "falso"}],
            "pendencias": [
                {"id": "marcela:1", "gravidade": "baixa", "quando": "2026-11-09T16:00:00-03:00"},
                {"id": "ponte:parada", "gravidade": "alta", "quando": "2026-11-09T15:00:00-03:00"},
            ],
            "falhas": ["Robô da Marcela não respondeu"],
        });
        let locais = vec![json!({"id": "disparo", "estado": "ok"}), json!({"id": "konfiansa_hist"})];
        let pend = vec![
            json!({"id": "aparelho:offline:2", "gravidade": "alta", "quando": "2026-11-09T15:30:00-03:00"}),
            json!({"id": "disparo:chip:1:freio", "gravidade": "media", "quando": "2026-11-09T16:00:00-03:00"}),
        ];
        let c = central_mesclar(Ok(hub), locais, pend, "agora".into());
        assert_eq!(ids(c["automacoes"].as_array().unwrap()), vec!["disparo", "maiara", "ponte", "konfiansa_hist"]);
        assert_eq!(c["automacoes"][0]["estado"], "ok");
        assert_eq!(ids(c["pendencias"].as_array().unwrap()), vec!["aparelho:offline:2", "ponte:parada", "disparo:chip:1:freio", "marcela:1"]);
        assert_eq!(c["falhas"], json!(["Robô da Marcela não respondeu"]));
        assert_eq!(c["geradoEm"], "agora");
    }

    #[test]
    fn eventos_do_devedor_mais_novo_primeiro() {
        let hub = vec![json!({"quando": "2026-11-09T10:00:00-03:00", "origem": "maiara"}), json!({"quando": "2026-11-09T12:00:00-03:00", "origem": "marcela"})];
        let locais = vec![json!({"quando": "2026-11-09T14:00:00Z", "origem": "disparo"}), json!({"quando": "lixo", "origem": "x"})];
        let ev = central_mesclar_eventos(hub, locais);
        let origens: Vec<&str> = ev.iter().map(|e| e["origem"].as_str().unwrap()).collect();
        assert_eq!(origens, vec!["marcela", "disparo", "maiara", "x"]);
        let muitos: Vec<serde_json::Value> = (0..300).map(|i| json!({"quando": format!("2026-11-09T10:{:02}:00Z", i % 60)})).collect();
        assert_eq!(central_mesclar_eventos(muitos, vec![]).len(), 200);
    }

    #[test]
    fn whitelist_e_busca_do_devedor() {
        assert!(central_acao_valida("local:abrir", &json!({"rota": "/devices"})).unwrap_err().contains("tela"));
        assert!(central_acao_valida("apagar", &json!({})).is_err());
        assert_eq!(central_acao_valida("pausar_marcela", &json!({"x": 1})).unwrap(), json!({}));
        assert_eq!(central_acao_valida("liberar_pedido", &json!({"pedido_id": 9})).unwrap(), json!({"pedido_id": 9}));
        assert!(central_acao_valida("liberar_pedido", &json!({"pedido_id": 0})).is_err());
        assert_eq!(central_acao_valida("dispensar_pendencia", &json!({"id": " marcela:pedido:123 ", "x": 1})).unwrap(), json!({"id": "marcela:pedido:123"}));
        assert!(central_acao_valida("dispensar_pendencia", &json!({})).is_err());
        assert!(central_acao_valida("dispensar_pendencia", &json!({"id": "a b"})).is_err());
        assert!(central_acao_valida("dispensar_pendencia", &json!({"id": "x".repeat(201)})).is_err());
        // 12/13 dígitos sem o 55 é engano de digitação: recusa antes do hub.
        assert!(central_busca("475988052539").unwrap_err().contains("55"));
        assert!(central_busca("4475988052539").is_err());
        // Telefone: chave igual à do descadastro (sem 55 e sem 9º dígito).
        assert_eq!(central_busca("+55 (75) 98805-2539").unwrap(), ("5575988052539".into(), Some("7588052539".into()), None));
        assert_eq!(central_busca("7588052539").unwrap().1.as_deref(), Some("7588052539"));
        // 11 dígitos: celular com DDD ou CPF.
        assert_eq!(central_busca("75988052539").unwrap(), ("75988052539".into(), Some("7588052539".into()), Some("75988052539".into())));
        assert_eq!(central_busca("12.345.678/0001-99").unwrap(), ("12345678000199".into(), None, Some("12345678000199".into())));
        assert!(central_busca("88052539").is_err());
        assert!(central_busca("").is_err());
    }

    #[test]
    fn parte_da_vps_so_para_o_master() {
        assert!(central_pode_vps("master"));
        assert!(!central_pode_vps("gestor"));
        assert!(!central_pode_vps("empresa"));
        assert!(central_acao_permitida("master").is_ok());
        assert_eq!(central_acao_permitida("gestor").unwrap_err(), "Só o administrador geral pode operar as automações da VPS.");
        assert!(central_acao_permitida("colaborador").is_err());
        // Gestor (sem hub) recebe só o local: sem cartões da VPS e sem falha extra.
        let (autos, pend) = central_local(&dados(), agora());
        let c = central_mesclar(Ok(json!({})), autos, pend, "g".into());
        assert_eq!(ids(c["automacoes"].as_array().unwrap()), vec!["disparo", "konfiansa_hist"]);
        assert_eq!(c["falhas"], json!([]));
        let r = central_devedor_resposta(None, Ok(vec![json!({"quando": "2026-11-09T10:00:00Z", "origem": "disparo"})]));
        assert_eq!((r["eventos"].as_array().unwrap().len(), r["falhas"].clone()), (1, json!([])));
    }

    #[test]
    fn empresa_do_filtro_local_e_login_do_log() {
        assert_eq!(central_empresa(Some(3), Some(7)), Some(3));
        assert_eq!(central_empresa(None, Some(7)), Some(7));
        assert_eq!(central_empresa(None, Some(0)), None);
        assert_eq!(central_empresa(None, None), None);
        assert_eq!(central_usuario_log(" vicenzzo.palma "), "vicenzzo.palma");
        assert_eq!(central_usuario_log("João\r\nX: y"), "Jo_o__X__y");
        assert_eq!(central_usuario_log(""), "desconhecido");
    }

    #[test]
    fn devedor_junta_falhas_do_hub_e_locais() {
        let hub = json!({"eventos": [{"quando": "2026-11-09T12:00:00-03:00", "origem": "marcela"}], "falhas": ["Robô da Marcela não respondeu"]});
        let r = central_devedor_resposta(Some(Ok(hub)), Err(()));
        assert_eq!(r["eventos"].as_array().unwrap().len(), 1);
        assert_eq!(r["falhas"], json!(["Robô da Marcela não respondeu", "Não deu para ler o histórico deste computador."]));
        let r = central_devedor_resposta(Some(Err("Hub fora do ar: não foi possível conectar à VPS.".into())), Ok(vec![]));
        assert_eq!(r["falhas"], json!(["Hub fora do ar: não foi possível conectar à VPS."]));
    }

    #[test]
    fn freio_so_quando_e_de_verdade_e_historico_antigo_some() {
        let mut d = dados();
        let mut novo = chip(20, 1, "livre", "reduzido");
        novo.1.sample = 5;
        let mut pausado = chip(21, 2, "pausado", "normal");
        pausado.0.restricted_until = Some("2026-11-10 10:00:00".into());
        let mut pausa_vencida = chip(22, 2, "pausado", "normal");
        pausa_vencida.0.restricted_until = Some("2026-11-08 10:00:00".into());
        d.chips = vec![novo, pausado, pausa_vencida];
        d.historicos = vec![historico(9, "erro", 3)];
        d.historicos[0].created_at = "2026-11-05 10:00:00".into();
        let (autos, pend) = central_local(&d, agora());
        let ids = ids(&pend);
        assert!(!ids.contains(&"disparo:chip:20:freio".to_string()), "chip novo com poucos envios não é freio");
        assert!(ids.contains(&"disparo:chip:21:freio".to_string()));
        assert!(!ids.contains(&"disparo:chip:22:freio".to_string()));
        assert!(!ids.contains(&"konfiansa_hist:9".to_string()), "erro de mais de 3 dias não vira pendência");
        assert!(autos[0]["numeros"].as_array().unwrap().iter().any(|n| n["rotulo"] == "Chips em freio" && n["valor"] == 1));
    }

    #[test]
    fn datas_do_banco() {
        assert_eq!(central_parse_utc("2026-11-09 19:00:00").unwrap().timestamp(), central_parse_utc("2026-11-09T16:00:00-03:00").unwrap().timestamp());
        assert!(central_parse_utc("2026-11-09T19:00:00.123").is_some());
        assert!(central_parse_utc("ontem").is_none());
    }
}

/// Relatório da campanha: número, nome, CNPJ e a mensagem que saiu, só dos enviados.
#[tauri::command]
pub fn get_campaign_sent_report(state: State<'_, AppState>, token: String, campaign_id: i32) -> Result<Vec<crate::db::SentReportRow>, String> {
    authorize_campaign(&state, &token, campaign_id)?;
    state.db.sent_report(campaign_id)
}

/// Junta cada contato às colunas extras da mesma linha da planilha (sem colunas = mapa vazio).
fn contacts_with_fields(
    contacts: Vec<(String, String)>,
    extra_fields: Option<Vec<std::collections::HashMap<String, String>>>,
) -> Result<Vec<(String, String, std::collections::HashMap<String, String>)>, String> {
    let mut fields = extra_fields.unwrap_or_default();
    if !fields.is_empty() && fields.len() != contacts.len() {
        return Err("As colunas da planilha não batem com a lista de contatos. Importe a planilha de novo.".to_string());
    }
    fields.resize_with(contacts.len(), Default::default);
    Ok(contacts.into_iter().zip(fields).map(|((name, phone), f)| (name, phone, f)).collect())
}

/// Selo de um marcador do corpo na tela da campanha.
#[derive(Debug, serde::Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct InspectedVariable {
    pub raw: String,
    /// "contact_name", "sheet_column", "konfiansa" ou "unknown".
    pub origin: String,
    pub source_label: String,
    /// Contatos pendentes que ficariam sem valor (e seriam bloqueados no disparo).
    pub missing_contacts: usize,
}

/// Marcadores das 3 partes com a origem e quantos contatos pendentes ficariam sem valor.
fn inspect_variables(text: &str, use_spintax: bool, sheet_columns: &[String], pending: &[Contact]) -> Vec<InspectedVariable> {
    use crate::body_vars::{classify_template_vars, normalize_var_key, VarOrigin};
    let has_value = |c: &Contact, col: &str| {
        let key = normalize_var_key(col);
        c.extra_fields.iter().any(|(k, v)| normalize_var_key(k) == key && !v.trim().is_empty())
    };
    classify_template_vars(text, use_spintax, sheet_columns, false)
        .into_iter()
        .map(|v| {
            let (origin, label, missing) = match &v.origin {
                VarOrigin::ContactName => ("contact_name", "Nome do contato".to_string(), pending.iter().filter(|c| c.contact_name.trim().is_empty()).count()),
                VarOrigin::SheetColumn(col) => ("sheet_column", format!("Planilha: {}", col), pending.iter().filter(|c| !has_value(c, col)).count()),
                VarOrigin::Konfiansa(_) => ("konfiansa", "Konfiansa".to_string(), 0),
                VarOrigin::Unknown => ("unknown", "Sem origem configurada".to_string(), pending.len()),
            };
            InspectedVariable { raw: v.raw, origin: origin.to_string(), source_label: label, missing_contacts: missing }
        })
        .collect()
}

/// Identificador de corpo: lista os marcadores do texto em edição e de onde vem cada valor.
#[tauri::command]
pub fn inspect_campaign_variables(
    state: State<'_, AppState>,
    token: String,
    campaign_id: i32,
    greeting: String,
    message: String,
    closing: String,
    use_spintax: bool,
) -> Result<Vec<InspectedVariable>, String> {
    authorize_campaign(&state, &token, campaign_id)?;
    let db = &state.db;
    let columns = db.campaign_sheet_columns(campaign_id)?;
    let pending: Vec<Contact> = db.get_contacts(campaign_id).into_iter().filter(|c| c.status == "pending").collect();
    let text = [greeting, message, closing].join("\n\n");
    Ok(inspect_variables(&text, use_spintax, &columns, &pending))
}

#[tauri::command]
pub fn get_pending_contacts(
    state: State<'_, AppState>,
    token: String,
    campaign_id: i32,
    limit: i32,
) -> Result<Vec<Contact>, String> {
    authorize_campaign(&state, &token, campaign_id)?;
    let db = &state.db;
    Ok(db.get_pending_contacts(campaign_id, limit))
}

#[tauri::command]
pub fn update_contact_status(
    state: State<'_, AppState>,
    token: String,
    contact_id: i32,
    status: String,
) -> Result<(), String> {
    authorize_contact(&state, &token, contact_id)?;
    let db = &state.db;
    db.update_contact_status(contact_id, &status)
}

#[tauri::command]
pub fn set_contact_custom_message(
    state: State<'_, AppState>,
    token: String,
    contact_id: i32,
    message: String,
) -> Result<(), String> {
    authorize_contact(&state, &token, contact_id)?;
    let db = &state.db;
    db.set_contact_custom_message(contact_id, &message)
}

#[tauri::command]
pub fn get_next_pending_contact(
    state: State<'_, AppState>,
    token: String,
    campaign_id: i32,
) -> Result<Option<Contact>, String> {
    authorize_campaign(&state, &token, campaign_id)?;
    let db = &state.db;
    Ok(db.get_next_pending_contact(campaign_id))
}

// ============================================================
// SENT HISTORY (dedup)
// ============================================================

#[tauri::command]
pub fn was_already_sent(
    state: State<'_, AppState>,
    token: String,
    phone: String,
    campaign_id: i32,
) -> Result<bool, String> {
    authorize_campaign(&state, &token, campaign_id)?;
    let db = &state.db;
    Ok(db.was_already_sent(&phone, campaign_id))
}

// ============================================================
// DEVICE STATUS & PREFS
// ============================================================

#[tauri::command]
pub fn is_device_banned(
    state: State<'_, AppState>,
    token: String,
    device_id: String,
    package_name: String,
    campaign_id: i32,
) -> Result<bool, String> {
    authorize_campaign(&state, &token, campaign_id)?;
    authorize_device_serial(&state, &token, &device_id)?;
    let db = &state.db;
    Ok(db.is_device_banned(&device_id, &package_name, campaign_id))
}

#[tauri::command]
pub fn set_device_banned(
    state: State<'_, AppState>,
    token: String,
    device_id: String,
    package_name: String,
    campaign_id: i32,
) -> Result<(), String> {
    authorize_campaign(&state, &token, campaign_id)?;
    authorize_device_serial(&state, &token, &device_id)?;
    let db = &state.db;
    db.set_device_banned(&device_id, &package_name, campaign_id)
}

#[tauri::command]
pub fn get_device_prefs(
    state: State<'_, AppState>,
    token: String,
    device_id: String,
    campaign_id: i32,
) -> Result<Option<crate::db::DevicePrefs>, String> {
    authorize_campaign(&state, &token, campaign_id)?;
    authorize_device_serial(&state, &token, &device_id)?;
    let db = &state.db;
    Ok(db.get_device_prefs(&device_id, campaign_id))
}

#[tauri::command]
pub fn set_device_prefs(
    state: State<'_, AppState>,
    token: String,
    device_id: String,
    campaign_id: i32,
    preferred_package: String,
    unlock_pin: String,
) -> Result<(), String> {
    authorize_campaign(&state, &token, campaign_id)?;
    authorize_device_serial(&state, &token, &device_id)?;
    let db = &state.db;
    db.set_device_prefs(&device_id, campaign_id, &preferred_package, &unlock_pin)
}

// ============================================================
// DEVICE PACKAGES
// ============================================================

#[tauri::command]
pub fn get_device_package_statuses(
    state: State<'_, AppState>,
    token: String,
    device_id: i32,
) -> Result<Vec<DevicePackage>, String> {
    authorize_device_id(&state, &token, device_id)?;
    let db = &state.db;
    Ok(db.get_package_statuses(device_id))
}

#[tauri::command]
pub fn update_device_package_status(
    state: State<'_, AppState>,
    token: String,
    device_id: i32,
    pkg_name: String,
    status: String,
) -> Result<(), String> {
    authorize_device_id(&state, &token, device_id)?;
    let db = &state.db;
    db.update_package_status(device_id, &pkg_name, &status)
}

// ============================================================
// USB / PAIRING
// ============================================================

/// Entrada do ADB para o modal Conectar, com o ID físico lido nela (Item #40). O modal casa o
/// cadastro por esse ID, nunca pelo IP; e avisa quando a mesma entrada física aparece no cabo e no Wi-Fi.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UsbDeviceView {
    pub serial: String,
    pub state: String,
    pub model: String,
    pub esfera_device_id: Option<String>,
    /// Serial de outra entrada (cabo x Wi-Fi) do MESMO aparelho físico, quando há.
    pub same_device_as: Option<String>,
}

/// Item #40: marca entradas do mesmo aparelho físico. Wi-Fi e cabo com o mesmo ID físico se
/// apontam; cabo "offline"/"unauthorized" (sem ID lido) aponta para o Wi-Fi cujo ID legado
/// ("ESF-" + 8 primeiros do serial USB) é o dele.
fn link_same_physical(views: &mut [UsbDeviceView]) {
    let snapshot: Vec<(String, Option<String>)> = views.iter().map(|v| (v.serial.clone(), v.esfera_device_id.clone())).collect();
    for v in views.iter_mut() {
        let mine = v.esfera_device_id.clone().filter(|e| !e.trim().is_empty());
        let usb_legacy = if is_network_transport(&v.serial) { String::new() } else { device_id_from_serial(&v.serial) };
        v.same_device_as = snapshot.iter().find(|(serial, id)| {
            serial != &v.serial
                && id.as_deref().is_some_and(|id| {
                    mine.as_deref().is_some_and(|m| m.eq_ignore_ascii_case(id))
                        || (mine.is_none() && !usb_legacy.is_empty() && usb_legacy.eq_ignore_ascii_case(id))
                })
        }).map(|(serial, _)| serial.clone());
    }
}

#[tauri::command]
pub async fn list_usb_devices(state: State<'_, AppState>, token: String) -> Result<Vec<UsbDeviceView>, String> {
    validate_session(&state.sessions, &token)?;
    tauri::async_runtime::spawn_blocking(move || {
        let list = AdbManager::list_devices()?;
        let mut views: Vec<UsbDeviceView> = list.into_iter().map(|d| {
            let esfera_device_id = if d.state == "device" { resolve_hw_id_cached(&d.serial) } else { None };
            UsbDeviceView { serial: d.serial, state: d.state, model: d.model, esfera_device_id, same_device_as: None }
        }).collect();
        link_same_physical(&mut views);
        Ok(views)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn link_usb_to_wireless(
    state: State<'_, AppState>,
    token: String,
    serial: String,
    company_id: i32,
    device_number: i32,
    sector: String,
    device_name: Option<String>,
) -> Result<String, String> {
    let state_db = state.db.clone();
    let state_sessions = state.sessions.clone();

    tauri::async_runtime::spawn_blocking(move || {
        let session = validate_session(&state_sessions, &token)?;
        check_company_access(&session, company_id)?;
        let ip = AdbManager::get_device_wifi_ip(&serial)?;
        AdbManager::enable_tcpip(&serial, 5555)?;
        std::thread::sleep(std::time::Duration::from_millis(1500));
        let link_msg = AdbManager::connect_device(&ip, 5555)?;
        let (brand, model) = AdbManager::get_device_info(&serial);
        let wireless_serial = format!("{}:5555", ip);
        let final_name = device_name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| if device_number > 0 { device_number.to_string() } else { ip.clone() });
        let persistent_id = AdbManager::identity_for_first_adoption(&wireless_serial)?;
        AdbManager::inject_persistent_device_id(&wireless_serial, &persistent_id)?;
        let device = Device {
            id: 0,
            serial: wireless_serial.clone(),
            name: final_name,
            brand,
            model,
            ip,
            port: 5555,
            status: "online".to_string(),
            battery: 100,
            company_id,
            device_number,
            sector,
            esfera_device_id: None,
            current_adb_address: Some(wireless_serial.clone()),
            last_seen_utc: Some(chrono::Utc::now().to_rfc3339()),
            via_tunnel: false,
        };
        state_db.upsert_device(&device)?;
        let ws_clone = wireless_serial.clone();
        let s_clone = serial.clone();
        let pid_clone = persistent_id.clone();
        std::thread::spawn(move || {
            let _ = AdbManager::inject_device_immunity(&ws_clone, Some(&pid_clone));
            let _ = AdbManager::inject_device_immunity(&s_clone, Some(&pid_clone));
            let _ = AdbManager::deploy_keepalive(&ws_clone);
            let _ = AdbManager::deploy_keepalive(&s_clone);
        });
        Ok(format!(
            "Sucesso! Dispositivo pareado sem fio: {}",
            link_msg
        ))
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn force_reconnect_all_adb(token: String, state: State<'_, AppState>) -> Result<String, String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" { return Err("Apenas gestores podem executar esta operacao.".into()); }
    let state_db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::force_reconnect_all_adb(&state_db)
    }).await.map_err(|e| e.to_string())?
}

/// Força a conexão ADB de um aparelho só, sob demanda, sem mexer nos outros:
/// não reinicia o servidor ADB e não varre a sub-rede.
#[tauri::command]
pub async fn force_adb_connect_device(
    state: State<'_, AppState>,
    token: String,
    serial: String,
    company_id: i32,
) -> Result<String, String> {
    log_connect(&format!("[CONNECT] ipc_entered fn=force_adb_connect_device serial={} company_id={}", serial, company_id));
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    let state_db = state.db.clone();

    tauri::async_runtime::spawn_blocking(move || {
        let alvo = serial.trim().to_string();
        let dev = state_db
            .get_devices(company_id)
            .into_iter()
            .find(|d| {
                d.serial == alvo
                    || d.esfera_device_id.as_deref() == Some(alvo.as_str())
                    || d.ip == alvo
                    || d.current_adb_address.as_deref() == Some(alvo.as_str())
            })
            .ok_or_else(|| format!("Aparelho {} não está cadastrado nesta empresa.", alvo))?;
        let res = AdbManager::force_connect_device(&state_db, &dev);
        log_connect(&format!("[CONNECT] force_adb_connect_device_end serial={} ok={}", alvo, res.is_ok()));
        res
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command(async)]
pub fn inject_all_devices_immunity(token: String, state: State<'_, AppState>) -> Result<String, String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" { return Err("Apenas gestores podem executar esta operacao.".into()); }
    let active_devices = AdbManager::list_devices()?;
    let online_devices: Vec<_> = active_devices.into_iter().filter(|d| d.state == "device").collect();
    let count = online_devices.len();

    if count == 0 {
        return Ok("Nenhum celular online detectado via ADB no momento. Conecte via cabo USB ou Wi-Fi e tente novamente.".to_string());
    }

    for dev in &online_devices { AdbManager::require_persistent_device_id(&dev.serial)?; }
    let db_arc = state.db.clone();
    std::thread::spawn(move || {
        for (_idx, dev) in online_devices.iter().enumerate() {
            let pid = match AdbManager::require_persistent_device_id(&dev.serial) {
                Ok(id) => id,
                Err(e) => { eprintln!("{}", e); continue; }
            };

            if let Err(e) = AdbManager::inject_device_immunity(&dev.serial, Some(&pid)) {
                eprintln!("Falha ao injetar imunidade em {}: {}", dev.serial, e);
            }

            if dev.serial.contains(':') {
                let ip_parts: Vec<&str> = dev.serial.split(':').collect();
                let ip = ip_parts[0];
                let (brand, model) = AdbManager::get_device_info(&dev.serial);

                let all_existing = db_arc.get_devices(0);
                if let Some(existing_dev) = all_existing.iter().find(|d| d.serial == dev.serial) {
                    let mut updated = existing_dev.clone();
                    updated.status = "online".to_string();
                    updated.ip = ip.to_string();
                    if updated.brand.is_empty() { updated.brand = brand; }
                    if updated.model.is_empty() { updated.model = model; }
                    let _ = db_arc.upsert_device(&updated);
                } else {
                    let dev_num = (all_existing.len() + 1) as i32;
                    let device_obj = Device {
                        id: 0,
                        serial: dev.serial.clone(),
                        name: dev_num.to_string(),
                        brand,
                        model,
                        ip: ip.to_string(),
                        port: 5555,
                        status: "online".to_string(),
                        battery: 100,
                        company_id: 1,
                        device_number: dev_num,
                        sector: "junior".to_string(),
                        esfera_device_id: Some(pid.clone()),
                        current_adb_address: Some(dev.serial.clone()),
                        last_seen_utc: Some(chrono::Utc::now().to_rfc3339()),
                        via_tunnel: false,
                    };
                    let _ = db_arc.upsert_device(&device_obj);
                }
            }
        }
    });

    Ok(format!(
        "🛡️ Injeção de Imunidade, MAC Físico e Kernel ID iniciada para {} celulares online!",
        count
    ))
}

#[tauri::command(async)]
pub fn inject_single_device_immunity(state: State<'_, AppState>, token: String, serial: String) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    let s = serial.clone();
    let pid = AdbManager::require_persistent_device_id(&s)?;
    std::thread::spawn(move || {
        if let Err(e) = AdbManager::inject_device_immunity(&s, Some(&pid)) {
            eprintln!("Falha ao injetar imunidade em {}: {}", s, e);
        }
    });
    Ok(format!("🛡️ Injeção de Imunidade enviada em segundo plano para {}!", serial))
}

#[tauri::command]
pub async fn force_enable_wireless_adb(
    state: State<'_, AppState>,
    token: String,
    serial: String,
    company_id: i32,
    device_number: i32,
    sector: String,
    device_name: Option<String>,
) -> Result<String, String> {
    log_connect(&format!("[CONNECT] ipc_entered fn=force_enable_wireless_adb serial={} company_id={}", serial, company_id));
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    let state_db = state.db.clone();

    tauri::async_runtime::spawn_blocking(move || {
        log_connect("[CONNECT] worker_entered fn=force_enable_wireless_adb");
        let panic_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let start_time = std::time::Instant::now();
            log_connect(&format!("[CONNECT] entered serial={} company_id={}", serial, company_id));

            // ── 1. CHECAGEM SE É REMOTO / DISPOSITIVO VPS / ESFERA_DEVICE_ID
            log_connect("[CONNECT] get_devices_start");
            let all_devs = state_db.get_devices(company_id);
            log_connect(&format!("[CONNECT] get_devices_end count={}", all_devs.len()));

            // Item #40: IP / ip:porta é volátil e não aponta cadastro; só o ID físico (ou serial USB).
            let serial_is_network = is_network_transport(&serial) || serial.parse::<std::net::Ipv4Addr>().is_ok();
            let existing_dev = all_devs.into_iter().find(|d| {
                d.esfera_device_id.as_deref().is_some_and(|e| e.eq_ignore_ascii_case(&serial))
                    || (!serial_is_network
                        && (d.serial == serial || d.current_adb_address.as_deref() == Some(&serial)))
            });
            log_connect(&format!("[CONNECT] existing_lookup_end found={}", existing_dev.is_some()));

            log_connect("[CONNECT] tunnel_check_start");
            let active_by_serial = crate::tunnel_server::is_tunnel_active(&serial);
            let active_by_eid = existing_dev
                .as_ref()
                .and_then(|d| d.esfera_device_id.as_deref())
                .map(|eid| crate::tunnel_server::is_tunnel_active(eid))
                .unwrap_or(false);
            log_connect(&format!("[CONNECT] tunnel_check_end active_by_serial={} active_by_eid={}", active_by_serial, active_by_eid));

            let is_remote_device = serial.starts_with("ESF-")
                || existing_dev.as_ref().map(|d| d.via_tunnel).unwrap_or(false)
                || active_by_serial
                || active_by_eid;

            log_connect(&format!("[CONNECT] remote_decision={}", is_remote_device));

            if is_remote_device {
                log_connect(&format!("[CONNECT] remote_detected serial={}", serial));
                let esfera_id = existing_dev
                    .as_ref()
                    .and_then(|d| d.esfera_device_id.clone())
                    .unwrap_or_else(|| if serial.starts_with("ESF-") { serial.clone() } else { format!("ESF-{}", serial) });

                let final_name = device_name
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| existing_dev.as_ref().map(|d| d.name.clone()).unwrap_or_else(|| format!("Celular {}", device_number)));

                let is_active = active_by_serial || active_by_eid;
                let status_str = if is_active { "online".to_string() } else { "degraded".to_string() };

                log_connect("[CONNECT] db_upsert_start");
                let dev = Device {
                    id: existing_dev.as_ref().map(|d| d.id).unwrap_or(0),
                    serial: serial.clone(),
                    name: final_name.clone(),
                    brand: existing_dev.as_ref().map(|d| d.brand.clone()).unwrap_or_else(|| "Android".to_string()),
                    model: existing_dev.as_ref().map(|d| d.model.clone()).unwrap_or_else(|| "Smartphone".to_string()),
                    ip: existing_dev.as_ref().map(|d| d.ip.clone()).unwrap_or_else(|| "0.0.0.0".to_string()),
                    port: 5555,
                    status: status_str,
                    battery: existing_dev.as_ref().map(|d| d.battery).unwrap_or(100),
                    company_id,
                    device_number,
                    sector,
                    esfera_device_id: Some(esfera_id),
                    current_adb_address: Some(serial.clone()),
                    last_seen_utc: Some(chrono::Utc::now().to_rfc3339()),
                    via_tunnel: true,
                };
                let _ = state_db.upsert_device(&dev);
                log_connect("[CONNECT] db_upsert_end");

                let elapsed = start_time.elapsed().as_millis();
                log_connect(&format!("[CONNECT] returning elapsed_ms={}", elapsed));
                return Ok(format!("✅ Dispositivo remoto {} vinculado via VPS Hub em {}ms!", final_name, elapsed));
            }

            // ── 2. PROBAÇÃO DE ADB LOCAL ──────────────────────────────────────────
            log_connect("[CONNECT] probe_start");
            let is_usb_attached = AdbManager::list_devices().unwrap_or_default().iter().any(|d| d.serial == serial);
            let is_local_tcp_open = if !is_usb_attached {
                let addr_str = if serial.contains(':') { serial.clone() } else { format!("{}:5555", serial) };
                if let Ok(sa) = addr_str.parse() {
                    std::net::TcpStream::connect_timeout(&sa, std::time::Duration::from_millis(1500)).is_ok()
                } else {
                    false
                }
            } else {
                false
            };
            log_connect(&format!("[CONNECT] probe_end is_usb={} is_tcp={}", is_usb_attached, is_local_tcp_open));

            // Se NÃO for USB físico E o TCP local NÃO responder em 1.5s: NENHUM COMANDO ADB É EXECUTADO!
            if !is_usb_attached && !is_local_tcp_open {
                log_connect("[CONNECT] local_adb_unreachable — bypassing all adb commands");
                if serial_is_network {
                    // Item #40: sem resposta não há ID físico para ler; nada é vinculado pelo IP.
                    return Err(format!("{} não respondeu. Nada foi vinculado: o aparelho só é ligado ao cadastro depois de ler o ID físico dele.", serial));
                }
                let esfera_id = existing_dev
                    .as_ref()
                    .and_then(|d| d.esfera_device_id.clone())
                    .unwrap_or_else(|| format!("ESF-{}", serial.replace(':', "_")));

                let final_name = device_name
                    .filter(|n| !n.trim().is_empty())
                    .unwrap_or_else(|| if device_number > 0 { device_number.to_string() } else { serial.clone() });

                let is_active = crate::tunnel_server::is_tunnel_active(&esfera_id);
                let status_str = if is_active { "online".to_string() } else { "degraded".to_string() };

                log_connect("[CONNECT] db_upsert_start");
                let dev = Device {
                    id: existing_dev.as_ref().map(|d| d.id).unwrap_or(0),
                    serial: serial.clone(),
                    name: final_name.clone(),
                    brand: "Android".to_string(),
                    model: "Smartphone".to_string(),
                    ip: serial.split(':').next().unwrap_or(&serial).to_string(),
                    port: 5555,
                    status: status_str,
                    battery: 100,
                    company_id,
                    device_number,
                    sector,
                    esfera_device_id: Some(esfera_id),
                    current_adb_address: Some(serial.clone()),
                    last_seen_utc: Some(chrono::Utc::now().to_rfc3339()),
                    via_tunnel: true,
                };
                let _ = state_db.upsert_device(&dev);
                log_connect("[CONNECT] db_upsert_end");

                let elapsed = start_time.elapsed().as_millis();
                log_connect(&format!("[CONNECT] returning elapsed_ms={}", elapsed));
                return Ok(format!("✅ Dispositivo {} cadastrado em {}ms!", final_name, elapsed));
            }

            // ── 3. APENAS SE FOR DISPOSITIVO FISICAMENTE CONECTADO VIA USB OU WI-FI LOCAL ACESSÍVEL:
            log_connect("[CONNECT] adb_connect_start");
            let ip = if is_usb_attached {
                AdbManager::get_device_wifi_ip(&serial).unwrap_or_else(|_| "127.0.0.1".to_string())
            } else {
                serial.split(':').next().unwrap_or(&serial).to_string()
            };
            log_connect(&format!("[CONNECT] adb_connect_end ip={}", ip));

            log_connect("[CONNECT] persistent_id_start");
            // Primeira conexão já provisiona: sem identidade no aparelho (ausência confirmada e
            // nenhum cadastro dele), cria uma e grava; aparelho já conhecido mantém a sua.
            let persistent_id = AdbManager::identity_for_first_adoption(&serial)?;
            AdbManager::inject_persistent_device_id(&serial, &persistent_id)?;
            log_connect(&format!("[CONNECT] persistent_id_end pid={}", persistent_id));

            if is_usb_attached {
                let _ = crate::adb_manager::create_cmd("adb")
                    .args(["-s", &serial, "shell", "setprop", "persist.adb.tcp.port", "5555"])
                    .output();
                let _ = AdbManager::enable_tcpip(&serial, 5555);
                std::thread::sleep(std::time::Duration::from_millis(300));
            }

            let connect_res = if ip != "127.0.0.1" && ip != "0.0.0.0" {
                AdbManager::connect_device(&ip, 5555).ok()
            } else {
                None
            };

            log_connect("[CONNECT] device_info_start");
            let (brand, model) = AdbManager::get_device_info(&serial);
            log_connect(&format!("[CONNECT] device_info_end brand={} model={}", brand, model));

            let wireless_serial = if ip != "127.0.0.1" && ip != "0.0.0.0" { format!("{}:5555", ip) } else { serial.clone() };

            if connect_res.is_some() || is_usb_attached {
                let ws_clone = wireless_serial.clone();
                let pid_clone = persistent_id.clone();
                std::thread::spawn(move || {
                    log_connect("[CONNECT] inject_immunity_start");
                    let _ = AdbManager::inject_device_immunity(&ws_clone, Some(&pid_clone));
                    log_connect("[CONNECT] inject_immunity_end");

                    log_connect("[CONNECT] deploy_keepalive_start");
                    let _ = AdbManager::deploy_keepalive(&ws_clone);
                    log_connect("[CONNECT] deploy_keepalive_end");
                });
            }

            let final_name = device_name
                .filter(|n| !n.trim().is_empty())
                .unwrap_or_else(|| if device_number > 0 { device_number.to_string() } else { serial.clone() });

            let is_tunnel_active = active_by_serial || active_by_eid;
            let status_str = if connect_res.is_some() || is_usb_attached || is_tunnel_active {
                "online".to_string()
            } else {
                "degraded".to_string()
            };

            log_connect("[CONNECT] db_upsert_start");
            let device = Device {
                id: 0,
                serial: wireless_serial.clone(),
                name: final_name.clone(),
                brand,
                model,
                ip: ip.clone(),
                port: 5555,
                status: status_str,
                battery: 100,
                company_id,
                device_number,
                sector,
                esfera_device_id: Some(persistent_id),
                current_adb_address: Some(wireless_serial),
                last_seen_utc: Some(chrono::Utc::now().to_rfc3339()),
                via_tunnel: connect_res.is_none() && !is_usb_attached,
            };
            state_db.upsert_device(&device)?;
            log_connect("[CONNECT] db_upsert_end");

            let elapsed = start_time.elapsed().as_millis();
            log_connect(&format!("[CONNECT] returning elapsed_ms={}", elapsed));
            Ok(format!("✅ Dispositivo {} configurado com sucesso em {}ms!", final_name, elapsed))
        }));

        match panic_res {
            Ok(res) => res,
            Err(e) => {
                let panic_msg = if let Some(s) = e.downcast_ref::<&str>() {
                    s.to_string()
                } else if let Some(s) = e.downcast_ref::<String>() {
                    s.clone()
                } else {
                    "Erro interno / panic no worker".to_string()
                };
                log_connect(&format!("[CONNECT] PANIC_DETECTED msg={}", panic_msg));
                Err(format!("Erro no processo: {}", panic_msg))
            }
        }
    }).await.map_err(|e| e.to_string())?
}

// ============================================================
// AI CONFIG
// ============================================================

#[tauri::command]
pub fn get_ai_config(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<Option<AiConfig>, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    let db = &state.db;
    let mut config = db.get_ai_config(company_id);
    if let Some(ref mut config) = config {
        config.api_key.clear();
    }
    Ok(config)
}

#[tauri::command]
pub fn save_ai_config(state: State<'_, AppState>, token: String, mut config: AiConfig) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, config.company_id)?;
    let db = &state.db;
    if config.api_key.trim().is_empty() {
        config.api_key = db.get_ai_provider_key(config.company_id, &config.provider).map(|v| v.0).unwrap_or_default();
    }
    db.save_ai_config(&config)
}

// ============================================================
// PERMISSIONS
// ============================================================

#[tauri::command]
pub fn get_user_permissions(
    state: State<'_, AppState>,
    token: String,
    user_id: i32,
) -> Result<Vec<Permission>, String> {
    let session = validate_session(&state.sessions, &token)?;
    // Isolamento: só master ou usuário da mesma empresa pode ler permissões.
    if session.role != "master" {
        if let Some(target_cid) = state.db.user_company_id(user_id) {
            check_company_access(&session, target_cid)?;
        } else {
            return Err("Acesso Negado: usuário alvo inexistente.".to_string());
        }
    }
    let db = &state.db;
    Ok(db.get_user_permissions(user_id))
}

#[tauri::command]
pub fn update_user_permission(
    state: State<'_, AppState>,
    token: String,
    user_id: i32,
    key: String,
    enabled: bool,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" { return Err("Apenas gestores podem alterar permissoes.".into()); }
    if session.user_id == user_id { return Err("Nao e permitido alterar as proprias permissoes.".into()); }
    // Isolamento: só master ou usuário da mesma empresa pode alterar permissões.
    if session.role != "master" {
        if let Some(target_cid) = state.db.user_company_id(user_id) {
            check_company_access(&session, target_cid)?;
        } else {
            return Err("Acesso Negado: usuário alvo inexistente.".to_string());
        }
    }
    let db = &state.db;
    db.update_user_permission(user_id, &key, enabled)
}

#[tauri::command]
pub fn get_sector_permissions(
    state: State<'_, AppState>,
    token: String,
    user_id: i32,
) -> Result<Vec<SectorPermission>, String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" {
        if let Some(target_cid) = state.db.user_company_id(user_id) {
            check_company_access(&session, target_cid)?;
        } else {
            return Err("Acesso Negado: usuário alvo inexistente.".to_string());
        }
    }
    let db = &state.db;
    Ok(db.get_sector_permissions(user_id))
}

#[tauri::command]
pub fn update_sector_permission(
    state: State<'_, AppState>,
    token: String,
    user_id: i32,
    sector: String,
    can_view: bool,
    can_configure: bool,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" { return Err("Apenas gestores podem alterar permissoes.".into()); }
    if session.user_id == user_id { return Err("Nao e permitido alterar as proprias permissoes.".into()); }
    if session.role != "master" {
        if let Some(target_cid) = state.db.user_company_id(user_id) {
            check_company_access(&session, target_cid)?;
        } else {
            return Err("Acesso Negado: usuário alvo inexistente.".to_string());
        }
    }
    let db = &state.db;
    db.update_sector_permission(user_id, &sector, can_view, can_configure)
}

// ============================================================
// DASHBOARD
// ============================================================

#[tauri::command]
pub fn get_dashboard_kpis(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<serde_json::Value, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    let db = &state.db;
    db.get_dashboard_kpis(company_id)
}

// ============================================================
// CAMPAIGN DISPATCH
// ============================================================

#[tauri::command]
pub fn send_campaign(
    state: State<'_, AppState>,
    token: String,
    campaign_id: i32,
) -> Result<serde_json::Value, String> {
    let _session = validate_session(&state.sessions, &token)?;
    let _ = campaign_id;
    Err("O envio em lote antigo não aciona os aparelhos. Use start_campaign para iniciar o motor real.".to_string())
}

#[tauri::command]
pub fn pause_campaign(state: State<'_, AppState>, token: String, campaign_id: i32) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    let db = &state.db;
    let company_id = db.get_campaign_company_id(campaign_id)
        .ok_or_else(|| "Campanha não encontrada.".to_string())?;
    check_company_access(&session, company_id)?;
    pause_campaign_core(&state, campaign_id)
}

/// Núcleo de pausar (IPC e API de controle).
pub(crate) fn pause_campaign_core(state: &AppState, campaign_id: i32) -> Result<(), String> {
    state.db.get_campaign_company_id(campaign_id).ok_or_else(|| "Campanha não encontrada.".to_string())?;
    state.db.set_campaign_status(campaign_id, "paused")
}

#[tauri::command]
pub fn stop_campaign(state: State<'_, AppState>, token: String, campaign_id: i32) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    let company_id = state.db.get_campaign_company_id(campaign_id)
        .ok_or_else(|| "Campanha não encontrada.".to_string())?;
    check_company_access(&session, company_id)?;
    stop_campaign_core(&state, campaign_id)
}

/// Núcleo de parar (IPC e API de controle): para e apaga os contatos temporários dos aparelhos.
pub(crate) fn stop_campaign_core(state: &AppState, campaign_id: i32) -> Result<(), String> {
    let company_id = state.db.get_campaign_company_id(campaign_id)
        .ok_or_else(|| "Campanha não encontrada.".to_string())?;
    state.db.set_campaign_status(campaign_id, "stopped")?;
    // Parou: apaga os contatos temporários salvos nos aparelhos desta campanha.
    if let Some(c) = state.db.get_campaigns(company_id).into_iter().find(|c| c.id == campaign_id) {
        crate::dispatcher::cleanup_campaign_contacts(state.db.clone(), company_id, c.device_ids);
    }
    Ok(())
}

#[tauri::command]
pub fn retry_failed_campaign_contacts(state: State<'_, AppState>, token: String, campaign_id: i32) -> Result<usize, String> {
    let session = validate_session(&state.sessions, &token)?;
    let company_id = state.db.get_campaign_company_id(campaign_id)
        .ok_or_else(|| "Campanha não encontrada.".to_string())?;
    check_company_access(&session, company_id)?;
    retry_failed_campaign_contacts_core(&state, campaign_id)
}

/// Núcleo de reprocessar falhas (IPC e API de controle): só com a campanha fora de execução.
pub(crate) fn retry_failed_campaign_contacts_core(state: &AppState, campaign_id: i32) -> Result<usize, String> {
    let company_id = state.db.get_campaign_company_id(campaign_id)
        .ok_or_else(|| "Campanha não encontrada.".to_string())?;
    if state.db.get_campaigns(company_id).iter().any(|c| c.id == campaign_id && c.status == "running") {
        return Err("Pause a campanha antes de reprocessar falhas.".to_string());
    }
    state.db.retry_failed_contacts(campaign_id)
}

#[tauri::command]
pub fn get_confirmation_counts(state: State<'_, AppState>, token: String, campaign_id: i32) -> Result<serde_json::Value, String> {
    let session = validate_session(&state.sessions, &token)?;
    let company = state.db.get_campaign_company_id(campaign_id).ok_or_else(|| "Campanha não encontrada.".to_string())?;
    check_company_access(&session, company)?;
    let (pending, sent, uncertain) = state.db.confirmation_counts(company,campaign_id)?;
    Ok(serde_json::json!({"pending": pending, "sent": sent, "uncertain": uncertain}))
}

fn session_actor_name(session: &crate::session::UserSession) -> String {
    session.username.clone()
}

pub fn exec_list_opt_outs(
    db: &Database,
    session: &crate::session::UserSession,
    company_id: i32,
) -> Result<Vec<serde_json::Value>, String> {
    check_company_access(session, company_id)?;
    let audits = db.list_opt_out_audit(company_id, 500);
    Ok(db
        .list_opt_outs(company_id)
        .into_iter()
        .map(|(phone, reason, created)| {
            let last_add = audits.iter().find(|a| a.phone == phone && a.action == "add");
            let last_rem = audits.iter().find(|a| a.phone == phone && a.action == "remove");
            serde_json::json!({
                "phone": phone,
                "reason": reason,
                "createdAt": created,
                "addedBy": last_add.map(|a| a.actor_name.clone()),
                "removedBy": last_rem.map(|a| a.actor_name.clone()),
                "removedAt": last_rem.map(|a| a.created_at.clone()),
            })
        })
        .collect())
}

pub fn exec_add_opt_outs(
    db: &Database,
    session: &crate::session::UserSession,
    company_id: i32,
    phones: Vec<String>,
    reason: String,
) -> Result<usize, String> {
    check_company_access(session, company_id)?;
    let clean_phones: Vec<String> = phones
        .into_iter()
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty())
        .collect();
    if clean_phones.is_empty() {
        return Err("Informe ao menos um número de telefone com DDD.".to_string());
    }
    // Valida todos os números antes de gravar: rejeita número sem DDD com mensagem clara
    for p in &clean_phones {
        Database::validate_opt_out_phone(p)?;
    }
    let actor = session_actor_name(session);
    let mut added = 0;
    for p in clean_phones {
        db.add_opt_out(company_id, &p, &reason)?;
        let _ = db.suppress_pending_for_opt_out(company_id, &p);
        let _ = db.record_opt_out_audit(company_id, &p, "add", &actor, &session.role, &reason);
        added += 1;
    }
    Ok(added)
}

pub fn exec_remove_opt_out(
    db: &Database,
    session: &crate::session::UserSession,
    company_id: i32,
    phone: String,
) -> Result<(), String> {
    check_company_access(session, company_id)?;
    if session.role != "master" && session.role != "gestor" {
        return Err("Acesso Negado: apenas Master ou Gestor podem remover números do descadastro.".to_string());
    }
    db.remove_opt_out(company_id, &phone)?;
    let actor = session_actor_name(session);
    db.record_opt_out_audit(
        company_id,
        &phone,
        "remove",
        &actor,
        &session.role,
        "Removido manualmente",
    )?;
    Ok(())
}

#[tauri::command]
pub fn list_opt_outs(state: State<'_, AppState>, token: String, company_id: i32) -> Result<Vec<serde_json::Value>, String> {
    let session = validate_session(&state.sessions, &token)?;
    exec_list_opt_outs(&state.db, &session, company_id)
}

#[tauri::command]
pub fn add_opt_outs(state: State<'_, AppState>, token: String, company_id: i32, phones: Vec<String>, reason: String) -> Result<usize, String> {
    let session = validate_session(&state.sessions, &token)?;
    exec_add_opt_outs(&state.db, &session, company_id, phones, reason)
}

#[tauri::command]
pub fn remove_opt_out(state: State<'_, AppState>, token: String, company_id: i32, phone: String) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    exec_remove_opt_out(&state.db, &session, company_id, phone)
}

#[tauri::command]
pub fn list_opt_out_reviews(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<Vec<OptOutReview>, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    Ok(state.db.list_opt_out_reviews(company_id, Some("pending")))
}

#[tauri::command]
pub fn resolve_opt_out_review(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
    review_id: i32,
    phone: String,
) -> Result<usize, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    let actor = session_actor_name(&session);
    state
        .db
        .resolve_opt_out_review(company_id, review_id, &phone, &actor, &session.role)
}

#[tauri::command]
pub fn discard_opt_out_review(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
    review_id: i32,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    let actor = session_actor_name(&session);
    state.db.discard_opt_out_review(company_id, review_id, &actor)
}

#[tauri::command]
pub fn list_opt_out_audit(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<Vec<OptOutAuditEntry>, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    Ok(state.db.list_opt_out_audit(company_id, 100))
}

#[tauri::command]
pub async fn gemini_web_login(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<serde_json::Value, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;

    let initial = crate::ai_engine::AiEngine::check_gemini_web_status().await;
    if !initial.browser_open {
        crate::ai_engine::AiEngine::launch_gemini_web_browser(false)?;
        tokio::time::sleep(std::time::Duration::from_millis(2000)).await;
    } else {
        let _ = crate::ai_engine::AiEngine::bring_gemini_web_to_front().await;
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
    }

    let status = crate::ai_engine::AiEngine::check_gemini_web_status().await;
    if status.connected {
        let _ = state.db.save_ai_provider_key(
            company_id,
            "gemini_web",
            "connected",
            "http://127.0.0.1:9223",
            "gemini-web",
        );
    } else {
        let _ = state
            .db
            .save_ai_provider_key(company_id, "gemini_web", "", "", "");
    }

    Ok(serde_json::json!({
        "connected": status.connected,
        "browserOpen": status.browser_open,
        "savedConnected": status.connected,
        "detail": status.detail,
    }))
}

#[tauri::command]
pub async fn gemini_web_status(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<serde_json::Value, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;

    let status = crate::ai_engine::AiEngine::check_gemini_web_status().await;
    if status.connected {
        let _ = state.db.save_ai_provider_key(
            company_id,
            "gemini_web",
            "connected",
            "http://127.0.0.1:9223",
            "gemini-web",
        );
    } else if status.browser_open {
        // Se o navegador está aberto e não logado, limpa qualquer indicador antigo
        let _ = state
            .db
            .save_ai_provider_key(company_id, "gemini_web", "", "", "");
    }
    let saved_connected = state
        .db
        .get_ai_provider_key(company_id, "gemini_web")
        .map(|(k, _, _)| !k.trim().is_empty())
        .unwrap_or(false);

    Ok(serde_json::json!({
        "connected": status.connected,
        "browserOpen": status.browser_open,
        "savedConnected": saved_connected,
        "detail": status.detail,
    }))
}

#[tauri::command]
pub async fn gemini_web_test(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<String, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;

    let cfg = crate::db::AiConfig {
        company_id,
        provider: "gemini_web".to_string(),
        model: "gemini-web".to_string(),
        temperature: 0.7,
        system_prompt: String::new(),
        api_key: "connected".to_string(),
        endpoint: "http://127.0.0.1:9223".to_string(),
    };
    let sample = "Olá {nome}, vimos que a proposta com vencimento em 20/10/2026 continua disponível para análise.";
    let rewritten = crate::ai_engine::AiEngine::generate_message(&cfg, sample, "{nome}").await?;
    let _ = state.db.save_ai_provider_key(
        company_id,
        "gemini_web",
        "connected",
        "http://127.0.0.1:9223",
        "gemini-web",
    );
    Ok(rewritten)
}

#[tauri::command]
pub async fn gemini_web_logout(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;

    crate::ai_engine::AiEngine::close_gemini_web_browser().await?;
    let _ = state
        .db
        .save_ai_provider_key(company_id, "gemini_web", "", "", "");
    Ok(())
}

#[tauri::command(async)]
pub fn reset_campaign_contacts(state: State<'_, AppState>, token: String, campaign_id: i32) -> Result<usize, String> {
    let session = validate_session(&state.sessions, &token)?;
    let company_id = state.db.get_campaign_company_id(campaign_id)
        .ok_or_else(|| "Campanha não encontrada.".to_string())?;
    check_company_access(&session, company_id)?;
    if state.db.get_campaigns(company_id).iter().any(|c| c.id == campaign_id && c.status == "running") {
        return Err("Pause a campanha antes de reiniciar a fila de contatos.".to_string());
    }
    state.db.reset_campaign_contacts(campaign_id)
}

/// Intervalo mínimo entre envios: abaixo disso o chip bate o limite por hora em minutos.
// Dono 03/12: pausa de proteção entre envios do mesmo chip a partir de 8 s (8 a 15 s).
const MIN_CAMPAIGN_DELAY_SECS: i32 = 8;

/// Texto neutro do descadastro, o mesmo que a tela insere.
const OPT_OUT_TEXT: &str = "Para deixar de receber mensagens por este canal, responda SAIR.";

/// Regras da mensagem da tela (CampaignsTab `messageIssues`) repetidas no backend, com falha
/// fechada: devolve o primeiro problema, com o nome do campo. `hourly`/`daily` são o teto da rede.
#[cfg(test)]
fn campaign_message_error(campaign: &crate::db::Campaign, hourly: i64, daily: i64) -> Option<String> {
    campaign_message_error_with_columns(campaign, hourly, daily, &[])
}

/// Mesmas regras, com o identificador de corpo: todo marcador ([X], {X}, {{X}}, <X>) precisa
/// vir do nome do contato ou de uma coluna da planilha importada (`sheet_columns`).
fn campaign_message_error_with_columns(campaign: &crate::db::Campaign, hourly: i64, daily: i64, sheet_columns: &[String]) -> Option<String> {
    use crate::ai_engine::AiEngine;
    let fields = [("Saudação", &campaign.greeting), ("Mensagem", &campaign.message), ("Encerramento", &campaign.closing)];
    let mut issues: [Option<String>; 3] = [None, None, None];
    for (i, (_, text)) in fields.iter().enumerate() {
        if text.trim().is_empty() {
            issues[i] = Some(if i == 1 { "escreva a mensagem que será enviada.".to_string() } else { "preencha este campo: a mensagem sai sempre em 3 partes.".to_string() });
            continue;
        }
        if let Some(link) = crate::dispatcher::find_link(text) {
            issues[i] = Some(format!("remova “{}”: a primeira mensagem para contatos novos não pode ter links nem e-mails (inclusive wa.me).", link));
        } else if AiEngine::has_money(text) {
            issues[i] = Some("não é permitido falar de valores (R$, reais, %, quantias ou parcelas). Tire a quantia e direcione o cliente ao canal de negociação.".to_string());
        } else if !campaign.use_spintax && AiEngine::has_spin_block(text) {
            issues[i] = Some("há variações entre chaves, mas as variações automáticas estão desligadas: o contato receberia as chaves. Ative as variações ou fique com uma opção.".to_string());
        } else {
            let unknown: Vec<String> = crate::body_vars::classify_template_vars(text, campaign.use_spintax, sheet_columns, false)
                .into_iter()
                .filter(|v| v.origin == crate::body_vars::VarOrigin::Unknown)
                .map(|v| v.raw)
                .collect();
            if !unknown.is_empty() {
                issues[i] = Some(format!("{} sairia como texto: não há de onde preencher. Use o nome do contato ({{nome}} ou [NOME]), importe a planilha com uma coluna de mesmo nome ou corrija o marcador.", unknown.join(", ")));
            }
        }
    }
    // SAIR no pior caso do spintax: em todas as variações do encerramento.
    if issues[2].is_none() && !AiEngine::optout_in_every_variation(&campaign.closing) {
        issues[2] = Some(format!("inclua a opção de descadastro em todas as variações, em texto neutro: “{}”", OPT_OUT_TEXT));
    }
    // Mais partes que o teto da rede nunca cabem numa janela (o disparo pausaria no 1º envio).
    if issues[1].is_none() && fields.iter().all(|(_, t)| !t.trim().is_empty()) {
        let full = [&campaign.greeting, &campaign.message, &campaign.closing].map(|t| t.as_str()).join("\n\n");
        let parts = crate::adb_manager::AdbManager::split_human_parts(&full).len();
        issues[1] = crate::dispatcher::parts_over_network_limit(parts, hourly, daily);
    }
    fields.iter().zip(issues).find_map(|((label, _), issue)| issue.map(|text| {
        let mut chars = text.chars();
        let first = chars.next().map(|c| c.to_uppercase().collect::<String>()).unwrap_or_default();
        format!("{}: {}{}", label, first, chars.as_str())
    }))
}

#[tauri::command]
pub fn start_campaign(state: State<'_, AppState>, token: String, campaign_id: i32) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    let company_id = state.db.get_campaign_company_id(campaign_id)
        .ok_or_else(|| "Campanha não encontrada.".to_string())?;
    check_company_access(&session, company_id)?;
    start_campaign_core(&state, campaign_id)
}

/// Núcleo de iniciar/retomar, comum à tela (IPC) e à API de controle: as mesmas travas.
pub(crate) fn start_campaign_core(state: &AppState, campaign_id: i32) -> Result<(), String> {
    let db = &state.db;
    let company_id = db.get_campaign_company_id(campaign_id)
        .ok_or_else(|| "Campanha não encontrada.".to_string())?;
    let campaign = db.get_campaigns(company_id).into_iter()
        .find(|c| c.id == campaign_id)
        .ok_or_else(|| "Campanha não encontrada nesta empresa.".to_string())?;
    if campaign.device_ids.is_empty() { return Err("Selecione ao menos um aparelho para a campanha.".to_string()); }
    if campaign.message.trim().is_empty() { return Err("Informe o corpo da mensagem.".to_string()); }
    if campaign.greeting.trim().is_empty() || campaign.closing.trim().is_empty() {
        return Err("Preencha a saudação e o encerramento: a mensagem sai sempre em 3 partes.".to_string());
    }
    // As mesmas regras da tela, com falha fechada: sem conferir o teto da rede, não inicia.
    let (hourly, daily) = db.network_limits().map_err(|_| "Não foi possível conferir o teto da rede. Tente de novo.".to_string())?;
    let sheet_columns = db.campaign_sheet_columns(campaign_id).map_err(|_| "Não foi possível conferir as colunas da planilha. Tente de novo.".to_string())?;
    if let Some(problem) = campaign_message_error_with_columns(&campaign, hourly, daily, &sheet_columns) {
        return Err(problem);
    }
    if campaign.delay_min < MIN_CAMPAIGN_DELAY_SECS {
        return Err(format!("O intervalo mínimo entre envios é de {} segundos: abaixo disso o chip bate o limite por hora em minutos.", MIN_CAMPAIGN_DELAY_SECS));
    }
    if campaign.delay_max < campaign.delay_min {
        return Err("Intervalo de envio inválido: o máximo deve ser maior ou igual ao mínimo.".to_string());
    }
    if campaign.use_ai {
        let config_opt = db.get_ai_config(company_id);
        let effective_provider = if !campaign.ai_provider.is_empty() {
            campaign.ai_provider.clone()
        } else if let Some(ref cfg) = config_opt {
            cfg.provider.clone()
        } else {
            "openrouter".to_string()
        };

        let prov = effective_provider.to_lowercase();
        let has_gemini_web = db.get_ai_provider_key(company_id, "gemini_web")
            .map(|(k, _, _)| !k.trim().is_empty())
            .unwrap_or(false);
        let is_local = prov == "ollama" || prov == "ollama_local" || prov == "lmstudio" || prov == "lm_studio" || prov == "gemini_web" || has_gemini_web;
        if !is_local {
            let config = config_opt
                .ok_or_else(|| format!("Configure o provedor de IA '{effective_provider}' com chave de API em Parâmetros de IA antes de iniciar."))?;
            let has_global_key = !config.api_key.trim().is_empty();
            let has_specific_key = db.get_ai_provider_key(company_id, &effective_provider)
                .map(|(k, _, _)| !k.trim().is_empty())
                .unwrap_or(false);

            if !has_global_key && !has_specific_key {
                return Err(format!("Chave de API não configurada para o provedor '{effective_provider}'. Configure em Parâmetros de IA antes de iniciar."));
            }
        }
    }
    if !db.has_pending_contact(campaign_id) {
        return Err("Não há contatos pendentes nesta campanha.".to_string());
    }
    if !db.get_devices(campaign.company_id).iter().any(|d| d.status == "online" && campaign.device_ids.iter().any(|id| d.esfera_device_id.as_deref() == Some(id.as_str()) || d.serial == *id)) {
        return Err("Nenhum dos aparelhos selecionados está online.".to_string());
    }
    // Iniciar/retomar é a revisão do operador: o freio de falhas recomeça a contar nos aparelhos da campanha.
    for d in db.get_devices(campaign.company_id).iter().filter(|d| campaign.device_ids.iter().any(|id| d.esfera_device_id.as_deref() == Some(id.as_str()) || d.serial == *id)) {
        for chip in db.get_chips(d.id) { let _ = db.reset_chip_brake(chip.id); }
    }
    db.set_campaign_status(campaign_id, "running")?;
    // Salva todos os contatos pendentes na agenda dos aparelhos (busca no WhatsApp sem deep link).
    crate::dispatcher::seed_campaign_contacts(state.db.clone(), campaign_id, campaign.company_id, campaign.device_ids.clone());
    crate::dispatcher::Dispatcher::wake();
    Ok(())
}

#[cfg(test)]
mod regras_do_inicio_tests {
    use super::{campaign_message_error, campaign_message_error_with_columns, contacts_with_fields, inspect_variables, OPT_OUT_TEXT};

    fn campanha(greeting: &str, message: &str, closing: &str, use_spintax: bool) -> crate::db::Campaign {
        crate::db::Campaign {
            id: 1, name: "Teste".into(), greeting: greeting.into(), message: message.into(), closing: closing.into(),
            delay_min: 30, delay_max: 90, use_spintax, use_ai: false, ai_model: String::new(), ai_provider: String::new(),
            ai_prompt: String::new(), device_ids: vec!["usb1".into()], return_number: String::new(), status: "draft".into(), contacts_count: 0,
            sent_count: 0, failed_count: 0, company_id: 1, updated_at: String::new(), pause_reason: None,
        }
    }

    #[test]
    fn inicio_repete_as_regras_da_tela() {
        let ok = campanha("Olá {nome}, tudo bem?", "Temos uma condição para regularizar sua pendência.", OPT_OUT_TEXT, false);
        assert_eq!(campaign_message_error(&ok, 10, 60), None);
        // Valores, link e e-mail.
        let e = campaign_message_error(&campanha("Olá {nome}", "Sua pendência de 1500 pode ser quitada.", OPT_OUT_TEXT, false), 10, 60).unwrap();
        assert!(e.starts_with("Mensagem: Não é permitido falar de valores"), "{}", e);
        let e = campaign_message_error(&campanha("Olá {nome}", "Fale pelo wa.me/5575988052539", OPT_OUT_TEXT, false), 10, 60).unwrap();
        assert!(e.starts_with("Mensagem: Remova “wa.me”"), "{}", e);
        assert!(campaign_message_error(&campanha("Olá {nome}", "Escreva para cobranca@empresa.com.br", OPT_OUT_TEXT, false), 10, 60).unwrap().contains("e-mails"));
        // Chaves com as variações desligadas e variável que o sistema não preenche.
        let e = campaign_message_error(&campanha("{Oi|Olá} {nome}", "Corpo", OPT_OUT_TEXT, false), 10, 60).unwrap();
        assert!(e.starts_with("Saudação: Há variações entre chaves"), "{}", e);
        assert_eq!(campaign_message_error(&campanha("{Oi|Olá} {nome}", "Corpo", "Responda SAIR.", true), 10, 60), None);
        let e = campaign_message_error(&campanha("Olá {nome}", "Processo {PROCESSO}", "Responda SAIR.", true), 10, 60).unwrap();
        assert!(e.starts_with("Mensagem: {PROCESSO} sairia como texto"), "{}", e);
        // SAIR em todas as variações do encerramento (pior caso do spintax).
        let e = campaign_message_error(&campanha("Olá {nome}", "Corpo", "{Responda SAIR|Obrigado}.", true), 10, 60).unwrap();
        assert!(e.starts_with("Encerramento: Inclua a opção de descadastro"), "{}", e);
        // Mais partes que o teto da rede.
        let e = campaign_message_error(&ok, 2, 60).unwrap();
        assert!(e.starts_with("Mensagem: A mensagem tem 3 partes"), "{}", e);
    }

    fn cols(v: &[&str]) -> Vec<String> { v.iter().map(|s| s.to_string()).collect() }

    #[test]
    fn campaign_message_error_colchete_sem_coluna_bloqueia() {
        let c = campanha("Olá {nome}", "Sua visita está marcada para [DATA CONVIDADA].", OPT_OUT_TEXT, false);
        let e = campaign_message_error_with_columns(&c, 10, 60, &[]).unwrap();
        assert!(e.starts_with("Mensagem: [DATA CONVIDADA] sairia como texto"), "{}", e);
        assert!(campaign_message_error(&c, 10, 60).unwrap().contains("[DATA CONVIDADA]"));
        // Com a coluna na planilha (caixa e acento diferentes) passa.
        assert_eq!(campaign_message_error_with_columns(&c, 10, 60, &cols(&["Data Convidada"])), None);
        assert_eq!(campaign_message_error_with_columns(&c, 10, 60, &cols(&["data_convidada"])), None);
    }

    #[test]
    fn campaign_message_error_sem_falso_positivo_em_parenteses() {
        let c = campanha("Prezado(a) cliente,", "Evite restrição (SPC/Serasa) regularizando hoje.", OPT_OUT_TEXT, false);
        assert_eq!(campaign_message_error_with_columns(&c, 10, 60, &[]), None);
        // [EMPRESA] vindo da planilha passa; sem a coluna, bloqueia.
        let c = campanha("Olá [EMPRESA],", "Temos uma condição para você.", OPT_OUT_TEXT, false);
        assert_eq!(campaign_message_error_with_columns(&c, 10, 60, &cols(&["Empresa"])), None);
        assert!(campaign_message_error_with_columns(&c, 10, 60, &[]).unwrap().starts_with("Saudação: [EMPRESA] sairia como texto"));
    }

    #[test]
    fn campaign_message_error_konfiansa_bloqueia_em_campanha_manual() {
        for corpo in ["Processo {PROCESSO} em aberto.", "Títulos: [TITULOS].", "Vencimento <VENCIMENTO>.", "CNPJ {{CNPJ}}."] {
            let c = campanha("Olá {nome}", corpo, OPT_OUT_TEXT, false);
            assert!(campaign_message_error_with_columns(&c, 10, 60, &[]).unwrap().contains("sairia como texto"), "{}", corpo);
        }
    }

    #[test]
    fn campaign_message_error_spintax_convive_com_colunas() {
        let c = campanha("{Oi|Olá} [NOME],", "sua visita em [DATA CONVIDADA] está confirmada.", OPT_OUT_TEXT, true);
        assert_eq!(campaign_message_error_with_columns(&c, 10, 60, &cols(&["Data Convidada"])), None);
        assert!(campaign_message_error_with_columns(&c, 10, 60, &[]).unwrap().contains("[DATA CONVIDADA]"));
    }

    fn contato(id: i32, nome: &str, campos: &[(&str, &str)]) -> crate::db::Contact {
        crate::db::Contact {
            id, campaign_id: 1, contact_name: nome.into(), phone: format!("55000000000{:02}", id), status: "pending".into(), sent_at: None,
            extra_fields: campos.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        }
    }

    #[test]
    fn inspect_variables_selos_e_contagem_de_vazios() {
        let pend = vec![
            contato(1, "Contato A", &[("Data Convidada", "10/12")]),
            contato(2, "", &[("Data Convidada", "  ")]),
            contato(3, "Contato C", &[]),
        ];
        let v = inspect_variables("{nome}, [data convidada] e [SEM ORIGEM]. Prezado(a)", false, &cols(&["Data Convidada"]), &pend);
        assert_eq!(v.len(), 3);
        assert_eq!((v[0].origin.as_str(), v[0].source_label.as_str(), v[0].missing_contacts), ("contact_name", "Nome do contato", 1));
        assert_eq!((v[1].origin.as_str(), v[1].source_label.as_str(), v[1].missing_contacts), ("sheet_column", "Planilha: Data Convidada", 2));
        assert_eq!((v[2].origin.as_str(), v[2].source_label.as_str(), v[2].missing_contacts), ("unknown", "Sem origem configurada", 3));
    }

    #[test]
    fn contacts_with_fields_compatibilidade() {
        let contatos = vec![("A".to_string(), "5500000000001".to_string()), ("B".to_string(), "5500000000002".to_string())];
        let sem = contacts_with_fields(contatos.clone(), None).unwrap();
        assert!(sem.iter().all(|(_, _, f)| f.is_empty()));
        let mut f = std::collections::HashMap::new();
        f.insert("Unidade".to_string(), "Centro".to_string());
        let com = contacts_with_fields(contatos.clone(), Some(vec![f.clone(), Default::default()])).unwrap();
        assert_eq!(com[0].2.get("Unidade").map(String::as_str), Some("Centro"));
        assert!(contacts_with_fields(contatos, Some(vec![f])).is_err());
    }
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VpsIaStatus {
    configured: bool,
    endpoint: String,
    model: String,
}

fn vps_ia_status_data(db: &Database, company_id: i32) -> VpsIaStatus {
    match db.get_ai_provider_key(company_id, "vps_ia") {
        Some((key, endpoint, model)) => VpsIaStatus { configured: !key.trim().is_empty() && !endpoint.trim().is_empty(), endpoint, model },
        None => VpsIaStatus { configured: false, endpoint: String::new(), model: String::new() },
    }
}

fn save_vps_ia(db: &Database, company_id: i32, endpoint: &str, model: &str, api_token: &str) -> Result<(), String> {
    let endpoint = endpoint.trim();
    let url = reqwest::Url::parse(endpoint).map_err(|_| "Endereço da IA inválido.".to_string())?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() || !url.username().is_empty() || url.password().is_some() || url.query().is_some() || url.fragment().is_some() {
        return Err("Endereço da IA inválido.".into());
    }
    let model = model.trim();
    if model.is_empty() { return Err("Informe o modelo da IA.".into()); }
    let key = if api_token.trim().is_empty() {
        db.get_ai_provider_key(company_id, "vps_ia").map(|v| v.0).unwrap_or_default()
    } else { api_token.trim().to_string() };
    if key.is_empty() { return Err("Informe o token da IA.".into()); }
    db.save_ai_provider_key(company_id, "vps_ia", &key, endpoint, model)
}

fn remove_vps_ia(db: &Database, company_id: i32) -> Result<(), String> {
    db.delete_ai_provider_key(company_id, "vps_ia")
}

#[tauri::command]
pub fn vps_ia_status(state: State<'_, AppState>, token: String, company_id: i32) -> Result<VpsIaStatus, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    Ok(vps_ia_status_data(&state.db, company_id))
}

#[tauri::command]
pub fn vps_ia_save(state: State<'_, AppState>, token: String, company_id: i32, endpoint: String, model: String, api_token: String) -> Result<VpsIaStatus, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    save_vps_ia(&state.db, company_id, &endpoint, &model, &api_token)?;
    Ok(vps_ia_status_data(&state.db, company_id))
}

#[tauri::command]
pub fn vps_ia_remove(state: State<'_, AppState>, token: String, company_id: i32) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    remove_vps_ia(&state.db, company_id)
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct VpsIaTestResult { text: String, elapsed_ms: u128 }

#[tauri::command]
pub async fn vps_ia_test(state: State<'_, AppState>, token: String, company_id: i32) -> Result<VpsIaTestResult, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    let (key, endpoint, model) = state.db.get_ai_provider_key(company_id, "vps_ia").ok_or("IA própria não configurada.")?;
    let config = AiConfig { company_id, provider: "vps_ia".into(), model, temperature: 0.7, system_prompt: String::new(), api_key: key, endpoint };
    let start = std::time::Instant::now();
    let text = crate::ai_engine::AiEngine::generate_message(&config, "Olá, entre em contato conosco quando puder.", "").await.map_err(|_| "Não foi possível testar a IA própria. Verifique o endereço, modelo e token.".to_string())?;
    Ok(VpsIaTestResult { text, elapsed_ms: start.elapsed().as_millis() })
}

#[tauri::command]
pub fn get_ai_provider_keys(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<std::collections::HashMap<String, serde_json::Value>, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    let mut keys = state.db.get_all_ai_provider_keys(company_id);
    for value in keys.values_mut() { value["apiKey"] = serde_json::Value::String(String::new()); }
    Ok(keys)
}

#[tauri::command]
pub async fn rewrite_message_ai(
    state: State<'_, AppState>,
    token: String,
    message: String,
    contact_name: String,
    company_id: i32,
    model: Option<String>,
    prompt: Option<String>,
    provider: Option<String>,
    api_key: Option<String>,
    endpoint: Option<String>,
) -> Result<String, String> {
    let session = validate_session(&state.sessions, &token)?;
    check_company_access(&session, company_id)?;
    let selected_provider = provider.unwrap_or_default();
    let mut config = if let Some(mut cfg) = state.db.get_ai_config(company_id) {
        if !selected_provider.is_empty() && selected_provider != cfg.provider {
            cfg.provider = selected_provider.clone();
            cfg.endpoint = String::new();
            if let Some((saved_key, saved_ep, saved_model)) = state.db.get_ai_provider_key(company_id, &selected_provider) {
                cfg.api_key = saved_key;
                if !saved_ep.is_empty() { cfg.endpoint = saved_ep; }
                if !saved_model.is_empty() { cfg.model = saved_model; }
            } else {
                cfg.api_key = String::new();
            }
        }
        cfg
    } else {
        let mut cfg = AiConfig {
            company_id,
            provider: if !selected_provider.is_empty() { selected_provider.clone() } else { "openrouter".to_string() },
            model: String::new(),
            temperature: 0.7,
            system_prompt: String::new(),
            api_key: String::new(),
            endpoint: String::new(),
        };
        if let Some((saved_key, saved_ep, saved_model)) = state.db.get_ai_provider_key(company_id, &cfg.provider) {
            cfg.api_key = saved_key;
            if !saved_ep.is_empty() { cfg.endpoint = saved_ep; }
            if !saved_model.is_empty() { cfg.model = saved_model; }
        }
        cfg
    };
    if let Some(model) = model.filter(|value| !value.trim().is_empty()) { config.model = model; }
    if let Some(prompt) = prompt.filter(|value| !value.trim().is_empty()) { config.system_prompt = prompt; }
    if let Some(key) = api_key.filter(|value| !value.trim().is_empty()) { config.api_key = key; }
    if let Some(ep) = endpoint.filter(|value| !value.trim().is_empty()) { config.endpoint = ep; }
    crate::ai_engine::AiEngine::generate_message(&config, &message, &contact_name).await
}

#[tauri::command]
pub async fn launch_scrcpy_stream(state: State<'_, AppState>, token: String, serial: String, turn_screen_off: Option<bool>) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        let turn_off = turn_screen_off.unwrap_or(false);
        AdbManager::launch_scrcpy(&serial, turn_off)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn launch_virtual_display_stream(
    state: State<'_, AppState>, token: String,
    serial: String,
    width: Option<u32>,
    height: Option<u32>,
    dpi: Option<u32>,
) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        let w = width.unwrap_or(1080);
        let h = height.unwrap_or(1920);
        let d = dpi.unwrap_or(320);
        AdbManager::launch_scrcpy_virtual_display(&serial, w, h, d)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn open_whatsapp_app(state: State<'_, AppState>, token: String, serial: String) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || AdbManager::open_whatsapp_app(&serial))
        .await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn pair_whatsapp_by_code(
    state: State<'_, AppState>,
    token: String,
    serial: String,
    code: String,
) -> Result<(), String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || AdbManager::pair_whatsapp_by_code(&serial, &code))
        .await
        .map_err(|_| "A operação de pareamento foi interrompida.".to_string())?
}

#[tauri::command]
pub async fn send_intent_to_display(
    state: State<'_, AppState>, token: String,
    serial: String,
    url: String,
    display_id: Option<u32>,
) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        let disp = display_id.unwrap_or(1);
        AdbManager::launch_intent_on_display(&serial, &url, disp)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn launch_camera_stream(state: State<'_, AppState>, token: String, serial: String, facing: Option<String>) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        let camera_facing = facing.unwrap_or_else(|| "back".to_string());
        AdbManager::launch_scrcpy_camera(&serial, &camera_facing)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn inject_virtual_camera(state: State<'_, AppState>, token: String, serial: String, target_type: String) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::inject_virtual_camera_feed(&serial, &target_type)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn inject_virtual_camera_region(state: State<'_, AppState>, token: String,
    serial: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::inject_virtual_camera_region(&serial, x, y, width, height)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn inject_base64_frame(state: State<'_, AppState>, token: String,
    serial: String,
    frame_data: String,
) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::inject_base64_frame(&serial, &frame_data)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn optimize_device_hpc(state: State<'_, AppState>, token: String, serial: String) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::optimize_device_performance(&serial)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn get_agent_update_status(state: State<'_, AppState>, token: String, company_id: i32) -> Result<Vec<serde_json::Value>, String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.company_id != Some(company_id) {
        return Err("Acesso negado aos aparelhos de outra empresa.".into());
    }
    let statuses = crate::dispatcher::agent_update_statuses(company_id);
    let devices = state.db.get_devices(company_id);
    tauri::async_runtime::spawn_blocking(move || statuses.into_iter().map(|status| {
        let device = devices.iter().find(|d| d.esfera_device_id.as_deref() == Some(status.device_id.as_str()) || d.serial == status.device_id);
        let capabilities = device.and_then(|d| AdbManager::agent_capabilities(d.current_adb_address.as_deref().filter(|s| !s.is_empty()).unwrap_or(&d.serial)).ok());
        let (notifications, accessibility, low_ram) = capabilities.unwrap_or(("unknown".into(), "unknown".into(), false));
        let mut value = serde_json::to_value(&status).map_err(|_| "Não foi possível consultar o estado do agente".to_string())?;
        value["notificationAccess"] = notifications.clone().into();
        value["accessibility"] = accessibility.into();
        value["androidGo"] = low_ram.into();
        value["installed"] = status.version_code.is_some().into();
        if notifications == "unsupported" && status.version_code.map(|v| v >= status.expected_code).unwrap_or(false)
            && status.detail.contains("notificações") {
            value["status"] = "current".into();
            value["detail"] = "Agente atualizado; este aparelho não oferece acesso às notificações".into();
        }
        Ok(value)
    }).collect()).await.map_err(|_| "Não foi possível consultar o estado do agente".to_string())?
}

/// Versão do agente e tela ligada de cada aparelho da empresa (memória dos vigias).
#[tauri::command]
pub async fn get_devices_runtime_health(state: State<'_, AppState>, token: String, company_id: i32) -> Result<Vec<crate::adb_manager::DeviceRuntimeHealth>, String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.company_id != Some(company_id) {
        return Err("Acesso negado aos aparelhos de outra empresa.".into());
    }
    let devices = state.db.get_devices(company_id);
    let serials: Vec<String> = devices.iter().map(|d| d.serial.clone()).collect();
    let mut health = AdbManager::runtime_health_for(&serials);
    for (row, device) in health.iter_mut().zip(&devices) {
        row.typing_pause_reason = state.db.typing_block_reason(&crate::typing_quality::device_key(device))
            .unwrap_or_else(|_| Some("pausado: guarda da digitação indisponível".into()));
    }
    Ok(health)
}

#[tauri::command]
pub async fn recalibrate_device_typing(state: State<'_, AppState>, token: String, device_id: i32) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if !matches!(session.role.as_str(), "master" | "gestor") {
        return Err("Apenas o gestor pode recalibrar a digitação.".into());
    }
    let device = authorize_device_access(&state, &token, device_id)?;
    if device.status != "online" {
        return Err("O aparelho precisa estar online para recalibrar.".into());
    }
    let db = state.db.clone();
    let guard = crate::dispatcher::device_operation_lock_for_id(device.id).try_lock_owned()
        .map_err(|_| "O aparelho está ocupado. Tente novamente.".to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        let serial = device_serial(&device);
        let key = crate::typing_quality::device_key(&device);
        if let Some(reason) = AdbManager::refresh_typing_capability(&db, &device, &serial)? {
            return Err(reason);
        }
        let details = AdbManager::map_native_keyboard(&db, &device, &serial)?;
        if !crate::typing_quality::verified_calibration(&details) {
            return Err("A calibração não confirmou os dígitos. Atualize o Esfera Agent.".into());
        }
        db.mark_typing_calibrated(&key).map_err(|e| e.to_string())
    }).await.map_err(|e| e.to_string())?
}

/// Instala o APK do agente empacotado em um aparelho, com a trava dele livre (nunca no meio de um envio).
async fn force_update_one(db: Arc<crate::db::Database>, device: crate::db::Device) -> Result<(String, u32), String> {
    let lock = crate::dispatcher::device_operation_lock_for_id(device.id);
    let guard = lock.try_lock_owned().map_err(|_| "O aparelho está enviando agora; tente de novo quando o envio terminar.".to_string())?;
    let address = device.current_adb_address.clone().filter(|a| !a.trim().is_empty()).unwrap_or_else(|| device.serial.clone());
    let key = device.serial.clone();
    let (id, company) = (device.id, device.company_id);
    let monitor_key = device.esfera_device_id.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| device.serial.clone());
    db.set_agent_restore_pending(id, true).map_err(|e| format!("Não foi possível registrar a atualização: {}", e))?;
    let result = tauri::async_runtime::spawn_blocking(move || {
        let _guard = guard;
        AdbManager::force_update_agent_unlocked(&key, &address)
    }).await.map_err(|e| e.to_string())?;
    if result.is_ok() { let _ = db.set_agent_restore_pending(id, false); }
    crate::dispatcher::agent_monitor_recheck(company, &monitor_key);
    result
}

#[tauri::command]
pub async fn force_update_agent_apk(state: State<'_, AppState>, token: String, serial: String) -> Result<crate::adb_manager::DeviceRuntimeHealth, String> {
    authorize_device_serial(&state, &token, &serial)?;
    let device = state.db.get_all_devices().into_iter()
        .find(|d| d.serial == serial || d.esfera_device_id.as_deref() == Some(serial.as_str()) || d.current_adb_address.as_deref() == Some(serial.as_str()))
        .ok_or("Aparelho não encontrado.")?;
    if device.status != "online" && device.status != "online_agent" { return Err("O aparelho precisa estar online para atualizar o agente.".into()); }
    let key = device.serial.clone();
    force_update_one(state.db.clone(), device).await?;
    Ok(AdbManager::runtime_health_for(&[key]).remove(0))
}

/// Atualiza, um por vez, todo aparelho online da empresa com agente ausente ou antigo.
#[tauri::command]
pub async fn force_update_all_agents(state: State<'_, AppState>, token: String, company_id: i32) -> Result<serde_json::Value, String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.company_id != Some(company_id) {
        return Err("Acesso negado aos aparelhos de outra empresa.".into());
    }
    let mut seen = std::collections::HashSet::new();
    let online: Vec<_> = state.db.get_devices(company_id).into_iter()
        .filter(|d| d.status == "online" && seen.insert(d.serial.clone())).collect();
    let (mut updated, mut already_current, mut failed, mut busy) = (0u32, 0u32, 0u32, 0u32);
    let mut errors = Vec::new();
    for device in online {
        let health = AdbManager::runtime_health_for(&[device.serial.clone()]).remove(0);
        let needs = if health.agent_checked_at.is_some() {
            health.agent_needs_update
        } else {
            // Nunca lido nesta sessão: lê antes de decidir, para não reinstalar à toa.
            let key = device.serial.clone();
            let address = device.current_adb_address.clone().filter(|a| !a.trim().is_empty()).unwrap_or_else(|| device.serial.clone());
            match tauri::async_runtime::spawn_blocking(move || AdbManager::refresh_agent_version(&key, &address)).await {
                Ok(Ok(v)) => crate::adb_manager::agent_needs_update(v.map(|x| x.1)),
                _ => true,
            }
        };
        if !needs { already_current += 1; continue; }
        let name = device.name.clone();
        match force_update_one(state.db.clone(), device).await {
            Ok(_) => updated += 1,
            Err(e) => {
                if e.contains("enviando agora") { busy += 1; } else { failed += 1; }
                errors.push(format!("{}: {}", name, e));
            }
        }
    }
    Ok(serde_json::json!({ "updated": updated, "already_current": already_current, "failed": failed, "busy": busy, "errors": errors }))
}

#[tauri::command]
pub async fn install_agent_apk(state: State<'_, AppState>, token: String, serial: String) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::install_agent_apk(&serial)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn provision_device(
    state: State<'_, AppState>,
    _token: String,
    serial: String,
    server_url: Option<String>,
    company_id: Option<i32>,
) -> Result<String, String> {
    // A empresa vem da SESSÃO (token): ninguém provisiona para outra empresa.
    // Só master/gestor sem empresa própria usa a empresa aberta na tela.
    let session = validate_session(&state.sessions, &_token)?;
    let company_id = match session.company_id {
        Some(cid) if cid > 0 => cid,
        _ if (session.role == "master" || session.role == "gestor") && company_id.unwrap_or(0) > 0 => {
            company_id.unwrap_or(0)
        }
        _ => {
            return Err(
                "Provisionamento exige um usuário vinculado a uma empresa.".to_string()
            )
        }
    };

    let cloned_serial = serial.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        AdbManager::provision_device(&serial, server_url.as_deref(), company_id)
    }).await.map_err(|e| e.to_string())??;

    let db = &state.db;

    // Salva o EsferaDeviceId no banco local após provisionar
    if let Some(esfera_id) = AdbManager::get_persistent_device_id(&cloned_serial) {
        if let Err(e) = db.update_device_esfera_id(&cloned_serial, &esfera_id) {
            eprintln!("Aviso: nao foi possivel salvar EsferaDeviceId no DB: {}", e);
        }
    }

    // Otimiza desempenho do dispositivo após provisionamento
    let _ = AdbManager::optimize_device_performance(&cloned_serial);

    Ok(result)
}

#[tauri::command]
pub async fn provision_all_devices(
    state: State<'_, AppState>,
    _token: String,
    server_url: Option<String>,
    company_id: Option<i32>,
) -> Result<Vec<String>, String> {
    // Mesma regra do provision_device.
    let session = validate_session(&state.sessions, &_token)?;
    let company_id = match session.company_id {
        Some(cid) if cid > 0 => cid,
        _ if (session.role == "master" || session.role == "gestor") && company_id.unwrap_or(0) > 0 => {
            company_id.unwrap_or(0)
        }
        _ => {
            return Err(
                "Provisionamento exige um usuário vinculado a uma empresa.".to_string()
            )
        }
    };

    let result = tauri::async_runtime::spawn_blocking(move || {
        AdbManager::provision_all_devices(server_url.as_deref(), company_id)
    }).await.map_err(|e| e.to_string())?;

    let db = &state.db;
    let mut outputs = Vec::new();

    for res in result {
        match res {
            Ok(msg) => {
                let active = AdbManager::list_devices().unwrap_or_default();
                for dev in active {
                    if dev.state == "device" {
                        if let Some(esfera_id) = AdbManager::get_persistent_device_id(&dev.serial) {
                            let _ = db.update_device_esfera_id(&dev.serial, &esfera_id);
                        }
                        let _ = AdbManager::optimize_device_performance(&dev.serial);
                    }
                }
                outputs.push(msg);
            }
            Err(e) => outputs.push(format!("Erro: {}", e)),
        }
    }

    Ok(outputs)
}

#[tauri::command]
pub fn get_device_by_esfera_id(state: State<'_, AppState>, token: String, esfera_device_id: String) -> Result<Option<Device>, String> {
    let session = validate_session(&state.sessions, &token)?;
    let device = state.db.get_device_by_esfera_id(&esfera_device_id);
    if let Some(ref device) = device { check_company_access(&session, device.company_id)?; }
    Ok(device)
}

#[tauri::command]
pub async fn debloat_device(state: State<'_, AppState>, token: String, serial: String) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::debloat_device(&serial)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn debloat_device_profile(state: State<'_, AppState>, token: String, serial: String, profile: String) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::debloat_device_profile(&serial, &profile)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn apply_hardware_profile(state: State<'_, AppState>, token: String, serial: String, profile: String) -> Result<String, String> {
    authorize_device_serial(&state, &token, &serial)?;
    tauri::async_runtime::spawn_blocking(move || {
        AdbManager::apply_hardware_profile(&serial, &profile)
    }).await.map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn debloat_all_devices(state: State<'_, AppState>, token: String) -> Result<Vec<String>, String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" { return Err("Apenas gestores podem executar esta operacao.".into()); }
    let results = tauri::async_runtime::spawn_blocking(move || {
        AdbManager::debloat_all_devices()
    }).await.map_err(|e| e.to_string())?;

    let mut outputs = Vec::new();
    for res in results {
        match res {
            Ok(msg) => outputs.push(msg),
            Err(e) => outputs.push(format!("Erro debloat: {}", e)),
        }
    }
    Ok(outputs)
}

// ============================================================
// DISTRIBUTED CONFIG
// ============================================================

#[tauri::command]
pub fn get_app_config(state: State<'_, AppState>, token: Option<String>) -> Result<AppConfig, String> {
    let _ = (state, token);
    let mut cfg = config::load_config();
    cfg.hub_token.clear();
    cfg.vexor_token.clear(); // a consulta geral de configuração não revela o segredo
    Ok(cfg)
}

#[tauri::command]
pub fn save_app_config(
    state: State<'_, AppState>,
    token: Option<String>,
    config: Option<AppConfig>,
    hub_enabled: Option<bool>,
    hub_address: Option<String>,
    hub_token: Option<String>,
    empresa_server_enabled: Option<bool>,
    empresa_server_port: Option<u16>,
    checkin_server_enabled: Option<bool>,
    checkin_server_port: Option<u16>,
    tunnel_server_enabled: Option<bool>,
    tunnel_server_port: Option<u16>,
    mode: Option<String>,
    crm_base_url: Option<String>,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, token.as_deref().unwrap_or(""))?;
    if session.role != "master" && session.role != "gestor" { return Err("Apenas gestores podem alterar as configuracoes.".into()); }
    let mut final_cfg = config::load_config();
    if let Some(c) = config {
        let existing_vexor_token = final_cfg.vexor_token.clone();
        let existing_hub_token = final_cfg.hub_token.clone();
        final_cfg = c;
        final_cfg.vexor_token = existing_vexor_token;
        if final_cfg.hub_token.trim().is_empty() { final_cfg.hub_token = existing_hub_token; }
    } else {
        if let Some(v) = hub_enabled { final_cfg.hub_enabled = v; }
        if let Some(v) = hub_address { final_cfg.hub_address = v; }
        if let Some(v) = hub_token.filter(|v| !v.trim().is_empty()) { final_cfg.hub_token = v; }
        if let Some(v) = empresa_server_enabled { final_cfg.empresa_server_enabled = v; }
        if let Some(v) = empresa_server_port { final_cfg.empresa_server_port = v; }
        if let Some(v) = checkin_server_enabled { final_cfg.checkin_server_enabled = v; }
        if let Some(v) = checkin_server_port { final_cfg.checkin_server_port = v; }
        if let Some(v) = tunnel_server_enabled { final_cfg.tunnel_server_enabled = v; }
        if let Some(v) = tunnel_server_port { final_cfg.tunnel_server_port = v; }
        if let Some(v) = mode { final_cfg.mode = v; }
        if let Some(v) = crm_base_url { final_cfg.crm_base_url = v.trim().to_string(); }
    }
    config::save_config(&final_cfg)
}

/// Chips do CRM de celulares do VERITAS, só para exibir. Leitura pura: nada é
/// gravado no Esfera e nada do VERITAS é alterado.
#[tauri::command]
pub async fn get_crm_chips(
    state: State<'_, AppState>,
    token: String,
    force: Option<bool>,
) -> Result<Vec<crate::veritas_crm::CrmChip>, String> {
    validate_session(&state.sessions, &token)?;
    let base = config::load_config().crm_base_url;
    crate::veritas_crm::fetch_chips(&base, force.unwrap_or(false)).await
}

fn authorize_vexor_config(state: &AppState, token: &str, company_id: i32) -> Result<(), String> {
    let session = validate_session(&state.sessions, token)?;
    if company_id <= 0 || !state.db.company_exists(company_id) { return Err("Empresa não encontrada.".into()); }
    if session.role == "master" || (session.role == "gestor" && session.company_id == Some(company_id)) { Ok(()) }
    else { Err("Apenas master ou gestor da empresa pode configurar o VEXOR.".into()) }
}

#[tauri::command]
pub fn get_vexor_token_status(state: State<'_, AppState>, token: String, company_id: i32) -> Result<bool, String> {
    authorize_vexor_config(&state, &token, company_id)?;
    Ok(!config::vexor_token().is_empty())
}

#[tauri::command]
pub fn save_vexor_token(state: State<'_, AppState>, token: String, company_id: i32, vexor_token: String) -> Result<(), String> {
    authorize_vexor_config(&state, &token, company_id)?;
    let value = vexor_token.trim();
    if value.len() > 512 || value.chars().any(char::is_control) { return Err("Token inválido.".into()); }
    let mut cfg = config::load_config();
    cfg.vexor_token = value.to_string();
    config::save_config(&cfg)
}

#[tauri::command]
pub async fn test_vexor_token(state: State<'_, AppState>, token: String, company_id: i32) -> Result<String, String> {
    authorize_vexor_config(&state, &token, company_id)?;
    let secret = config::vexor_token();
    if secret.is_empty() { return Err("Configure e salve o token do VEXOR.".into()); }
    probe_vexor_token("http://127.0.0.1:4000/esfera/device-messages", &secret, company_id).await
}

async fn probe_vexor_token(endpoint: &str, secret: &str, company_id: i32) -> Result<String, String> {
    let client = reqwest::Client::builder().timeout(std::time::Duration::from_secs(10)).build().map_err(|_| "Não foi possível iniciar o teste.".to_string())?;
    let response = client.post(endpoint).bearer_auth(secret)
        .header("X-Esfera-Company", company_id.to_string()).json(&serde_json::json!({"messages":[]}))
        .send().await.map_err(|_| "VEXOR indisponível. Verifique se a API local está ligada.".to_string())?;
    vexor_probe_result(response.status().as_u16())
}

fn vexor_probe_result(status: u16) -> Result<String, String> {
    match status {
        400 => Ok("Token aceito pelo VEXOR.".into()),
        401 | 403 => Err("Token ou empresa rejeitado pelo VEXOR.".into()),
        status => Err(format!("Resposta inesperada do VEXOR: HTTP {}.", status)),
    }
}

#[cfg(test)]
mod vexor_probe_tests {
    #[test]
    fn corpo_vazio_so_confirma_token_em_http_400() {
        assert!(super::vexor_probe_result(400).is_ok());
        assert!(super::vexor_probe_result(401).is_err());
        assert!(super::vexor_probe_result(403).is_err());
        assert!(super::vexor_probe_result(500).is_err());
        assert!(super::vexor_probe_result(200).is_err());
    }

    #[tokio::test]
    async fn teste_envia_cabecalhos_e_corpo_vazio_para_api_local() {
        use axum::{http::{HeaderMap, StatusCode}, routing::post, Json, Router};
        let app = Router::new().route("/esfera/device-messages", post(|headers: HeaderMap, Json(body): Json<serde_json::Value>| async move {
            assert_eq!(headers.get("x-esfera-company").unwrap(), "1");
            assert_eq!(body, serde_json::json!({"messages":[]}));
            if headers.get("authorization").unwrap() == "Bearer certo" { StatusCode::BAD_REQUEST } else { StatusCode::UNAUTHORIZED }
        }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address=listener.local_addr().unwrap();
        let server=tokio::spawn(async move { axum::serve(listener,app).await.unwrap(); });
        let url=format!("http://{}/esfera/device-messages",address);
        assert!(super::probe_vexor_token(&url,"certo",1).await.is_ok());
        assert!(super::probe_vexor_token(&url,"errado",1).await.is_err());
        server.abort();
    }
}

// ============================================================
// HUB INVOKE (Master mode: roteia comando via Hub)
// ============================================================

#[tauri::command]
pub async fn hub_invoke(
    state: State<'_, AppState>,
    token: String,
    cmd: String,
    args: serde_json::Value,
    company_id: i32,
) -> Result<serde_json::Value, String> {
    validate_session(&state.sessions, &token)?;
    let client = state.hub_client.lock().await.clone().ok_or_else(|| "Hub não conectado. Faça login novamente.".to_string())?;
    // Empresa só pode comandar a própria company; master comanda qualquer uma.
    let session = state.sessions.lock().ok().and_then(|s| s.validate_token(&token));
    let target = match session {
        Some(ref s) if s.role != "master" => s.company_id.unwrap_or(company_id),
        _ => company_id,
    };
    client.send_command(target, &cmd, args).await
}

/// Devolve as credenciais de conexão ao Hub VPS para o usuário logado.
/// O token do hub vem de env (master: HUB_MASTER_TOKEN; empresa: ESFERA_COMPANY_TOKEN),
/// NUNCA hardcoded no código. O app conecta APÓS o login, isolado pela empresa.
#[tauri::command]
pub fn get_hub_credentials(
    state: State<'_, AppState>,
    token: String,
) -> Result<HubCredentials, String> {
    let session = validate_session(&state.sessions, &token)?;
    let company_id = session.company_id.unwrap_or(0);
    let role = session.role.clone();

    if role != "master" && company_id <= 0 {
        return Err("Usuário sem empresa válida para conectar ao hub.".into());
    }

    // A configuração compartilhada contém o token master e só pode ser lida pelo master.
    let cfg = config::load_config();
    let hub_token = if role == "master" {
        if !cfg.hub_token.trim().is_empty() {
            Some(cfg.hub_token.trim().to_string())
        } else {
            ["HUB_MASTER_TOKEN", "ESFERA_HUB_TOKEN"].iter().find_map(|key| {
                std::env::var(key).ok().map(|value| value.trim().to_string()).filter(|value| !value.is_empty())
            })
        }
    } else {
        std::env::var("ESFERA_COMPANY_TOKEN").ok().map(|value| value.trim().to_string()).filter(|value| !value.is_empty())
    }.ok_or_else(|| "Token do hub não configurado para este usuário.".to_string())?;
    let effective_role = if role == "master" { "master" } else { "empresa" };

    let company_name = if company_id > 0 {
        state
            .db
            .get_company_by_id(company_id)
            .map(|c| c.name)
            .unwrap_or_else(|| format!("Empresa {}", company_id))
    } else {
        "Master".to_string()
    };
    let hub_address = if !cfg.hub_address.trim().is_empty() {
        cfg.hub_address.trim().to_string()
    } else {
        std::env::var("ESFERA_HUB_ADDR")
            .unwrap_or_else(|_| "127.0.0.1:8555".to_string())
    };
    Ok(HubCredentials {
        hub_address,
        hub_token,
        company_id,
        company_name,
        role: effective_role.to_string(),
    })
}

/// Conecta ao Hub VPS usando as credenciais do usuário logado (pós-login).
#[tauri::command]
pub async fn connect_hub(
    state: State<'_, AppState>,
    token: String,
) -> Result<(), String> {
    let _session = validate_session(&state.sessions, &token)?;
    let creds = get_hub_credentials(state.clone(), token.clone())?;
    let _gate = HUB_CONNECT_GATE.lock().await;
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), HubClient::connect(
        &creds.hub_address,
        &creds.hub_token,
        &creds.role,
        creds.company_id,
        &creds.company_name,
    )).await;
    let client = match result {
        Ok(Ok(client)) => client,
        Ok(Err(e)) => {
            let message = hub_connect_error(&e, &creds.hub_address);
            note_hub_health(false, Some(message.clone()));
            return Err(message);
        }
        Err(_) => {
            note_hub_health(false, Some("O hub demorou para conectar.".into()));
            return Err("O hub demorou para conectar.".into());
        }
    };
    *state.hub_client.lock().await = Some(Arc::new(client));
    note_hub_health(true, None);
    Ok(())
}

/// Situação da conexão com o hub para o rodapé e Configurações (o endereço vai sem o token).
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HubStatus {
    connected: bool,
    hub_address: String,
    last_error: Option<String>,
    last_change_utc: Option<String>,
}

/// Último estado conhecido da conexão com o hub: (conectado, último erro, última mudança em UTC).
static HUB_HEALTH: std::sync::LazyLock<Mutex<(bool, Option<String>, Option<String>)>> =
    std::sync::LazyLock::new(|| Mutex::new((false, None, None)));

/// Registra o resultado de uma conexão ou de um teste com o hub. Devolve se mudou de estado.
fn note_hub_health(connected: bool, error: Option<String>) -> bool {
    let mut health = HUB_HEALTH.lock().unwrap_or_else(|e| e.into_inner());
    let changed = health.0 != connected;
    if changed { health.2 = Some(chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true)); }
    health.0 = connected;
    if connected { health.1 = None; } else if error.is_some() { health.1 = error; }
    changed
}

/// Falha de conexão com o hub em português, sem detalhe técnico do sistema.
fn hub_connect_error(error: &str, address: &str) -> String {
    if error.starts_with("Falha ao conectar ao Hub") { format!("Não foi possível conectar ao hub em {}.", address) } else { error.to_string() }
}

/// Endereço do hub como o app conecta (salvo em Configurações; ambiente e padrão como reserva).
fn hub_address_in_use(cfg: &AppConfig) -> String {
    if !cfg.hub_address.trim().is_empty() { cfg.hub_address.trim().to_string() }
    else { std::env::var("ESFERA_HUB_ADDR").unwrap_or_else(|_| "127.0.0.1:8555".to_string()) }
}

/// Conexão com o hub agora: testa o socket com ping (até 3 s). Conexão que não responde é solta,
/// para a próxima leitura dos aparelhos reconectar sozinha. Avisa a mudança no evento `hub-status`.
#[tauri::command]
pub async fn get_hub_status(app: tauri::AppHandle, state: State<'_, AppState>, token: String) -> Result<HubStatus, String> {
    use tauri::Emitter;
    validate_session(&state.sessions, &token)?;
    let client = state.hub_client.lock().await.clone();
    let changed = match client {
        Some(client) => match client.ping(Duration::from_secs(3)).await {
            Some(Ok(())) => note_hub_health(true, None),
            Some(Err(_)) => {
                let mut slot = state.hub_client.lock().await;
                if slot.as_ref().is_some_and(|current| Arc::ptr_eq(current, &client)) { *slot = None; }
                note_hub_health(false, Some("A conexão com o hub caiu; o app tenta reconectar sozinho.".into()))
            }
            // Outro comando está usando a conexão: ela está em uso, vale o último estado.
            None => false,
        },
        None => note_hub_health(false, None),
    };
    let (connected, last_error, last_change_utc) = HUB_HEALTH.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let status = HubStatus { connected, hub_address: hub_address_in_use(&config::load_config()), last_error, last_change_utc };
    if changed { let _ = app.emit("hub-status", status.clone()); }
    Ok(status)
}

/// Janela de envio no horário local do PC, pela mesma regra do disparo.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SendWindowStatus {
    open: bool,
    closes_at_local: Option<String>,
    next_open_local: Option<String>,
}

fn send_window_status_at(now: chrono::NaiveDateTime) -> SendWindowStatus {
    let (open, closes, next) = crate::dispatcher::send_window_state_at(now);
    SendWindowStatus {
        open,
        closes_at_local: closes.map(|t| t.format("%H:%M").to_string()),
        next_open_local: next.map(|t| t.format("%Y-%m-%dT%H:%M").to_string()),
    }
}

/// `{ open, closesAtLocal: "20:00", nextOpenLocal: "2026-11-02T08:00" }`, fonte única da regra
/// seg–sex 8h–20h, sáb 8h–14h (`dispatcher::send_window_state_at`).
#[tauri::command]
pub fn get_send_window(state: State<'_, AppState>, token: String) -> Result<SendWindowStatus, String> {
    validate_session(&state.sessions, &token)?;
    Ok(send_window_status_at(chrono::Local::now().naive_local()))
}

#[cfg(test)]
mod situacao_hub_e_janela_tests {
    use super::{hub_connect_error, note_hub_health, send_window_status_at, SendWindowStatus};

    #[test]
    fn janela_no_formato_da_tela() {
        let t = |s: &str| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap();
        assert_eq!(send_window_status_at(t("2026-11-02 10:30")), SendWindowStatus { open: true, closes_at_local: Some("20:00".into()), next_open_local: None });
        assert_eq!(send_window_status_at(t("2026-11-07 15:00")), SendWindowStatus { open: false, closes_at_local: None, next_open_local: Some("2026-11-09T08:00".into()) });
    }

    #[test]
    fn estado_do_hub_registra_queda_e_volta() {
        note_hub_health(true, None);
        assert!(note_hub_health(false, Some("A conexão com o hub caiu; o app tenta reconectar sozinho.".into())));
        assert!(!note_hub_health(false, None), "sem mudança de estado, sem novo aviso");
        assert_eq!(super::HUB_HEALTH.lock().unwrap().1.as_deref(), Some("A conexão com o hub caiu; o app tenta reconectar sozinho."));
        assert!(note_hub_health(true, None));
        let health = super::HUB_HEALTH.lock().unwrap().clone();
        assert!(health.0 && health.1.is_none() && health.2.is_some());
        assert_eq!(hub_connect_error("Falha ao conectar ao Hub 1.2.3.4:8555: recusado", "1.2.3.4:8555"), "Não foi possível conectar ao hub em 1.2.3.4:8555.");
        assert_eq!(hub_connect_error("Autenticação falhou.", "x"), "Autenticação falhou.");
    }
}

/// Host do hub para a atualização, a partir do endereço salvo ("host:porta", "[::1]:porta" ou só o
/// host). Recusa o que não for um host simples (evita mandar o token para outro lugar).
fn vps_hub_host(address: &str) -> Option<String> {
    let a = address.trim();
    let a = a.split_once("://").map(|(_, rest)| rest).unwrap_or(a);
    let a = a.split('/').next().unwrap_or("");
    let host = if a.starts_with('[') { &a[..a.find(']')? + 1] } else { a.rsplit_once(':').map(|(h, _)| h).unwrap_or(a) };
    let valid = match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(ip6) => !ip6.is_empty() && ip6.chars().all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.'),
        None => !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-'),
    };
    valid.then(|| host.to_string())
}

/// Endereço e token da atualização do hub: os mesmos com que o app conecta (salvos em
/// Configurações), com o ambiente e o padrão só como reserva, como em `get_hub_credentials`.
/// Endereço deste computador é recusado: o check-in local não é o hub da VPS.
fn vps_hub_update_target(cfg: &config::AppConfig) -> Result<(String, String), String> {
    let saved_or_env = |saved: &str, envs: &[&str]| Some(saved.trim().to_string()).filter(|v| !v.is_empty())
        .or_else(|| envs.iter().find_map(|k| std::env::var(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty())));
    let address = saved_or_env(&cfg.hub_address, &["ESFERA_HUB_ADDR"]).unwrap_or_else(|| "127.0.0.1:8555".to_string());
    let host = vps_hub_host(&address).ok_or_else(|| "Endereço do hub inválido. Confira em Configurações.".to_string())?;
    let local = host.eq_ignore_ascii_case("localhost") || host == "[::1]"
        || host.parse::<std::net::Ipv4Addr>().map(|ip| ip.is_loopback() || ip.is_unspecified()).unwrap_or(false);
    if local {
        return Err("O endereço do hub em Configurações é deste computador. Informe o endereço da VPS para atualizar o hub.".into());
    }
    let hub_token = saved_or_env(&cfg.hub_token, &["HUB_MASTER_TOKEN", "ESFERA_HUB_TOKEN"])
        .ok_or_else(|| "Token do hub não configurado. Confira em Configurações.".to_string())?;
    Ok((host, hub_token))
}

/// Resposta do serviço de atualização do hub em português, sem repetir o corpo da resposta.
fn vps_hub_update_result(status: u16, host: &str) -> Result<String, String> {
    match status {
        200..=299 => Ok("Hub atualizado: ele reinicia com a versão nova.".into()),
        401 | 403 => Err(format!("O hub recusou o token (HTTP {}). Confira o token do hub em Configurações.", status)),
        404 | 405 => Err(format!("O endereço {}:8080 não tem o serviço de atualização do hub (HTTP {}). Confira o endereço do hub em Configurações.", host, status)),
        413 => Err("O hub recusou o arquivo por ser grande demais (HTTP 413).".into()),
        _ => Err(format!("O servidor do hub recusou a atualização (HTTP {}).", status)),
    }
}

/// Empurra uma atualização do hub-standalone VPS via POST /admin/update, no endereço e com o token
/// salvos em Configurações. Recebe o binário em base64. O VPS faz swap + self-restart (sem SSH).
#[tauri::command]
pub async fn update_vps_hub(state: State<'_, AppState>, token: String, base64_bin: String) -> Result<String, String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" { return Err("Apenas master pode atualizar o hub.".into()); }
    use base64::Engine as _;
    let bin = base64::engine::general_purpose::STANDARD
        .decode(base64_bin.trim())
        .map_err(|_| "O arquivo não chegou inteiro. Escolha o arquivo de novo.".to_string())?;
    if bin.is_empty() { return Err("O arquivo do hub está vazio.".into()); }
    let (host, hub_token) = vps_hub_update_target(&config::load_config())?;
    let url = format!("http://{}:8080/admin/update", host);
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|_| "Não foi possível preparar o envio da atualização.".to_string())?;
    let resp = client.post(&url)
        .header("X-Hub-Token", &hub_token)
        .body(bin)
        .send()
        .await
        .map_err(|e| if e.is_connect() {
            format!("Não foi possível conectar ao hub em {}:8080. Confira o endereço em Configurações e se a VPS está no ar.", host)
        } else if e.is_timeout() {
            "O hub demorou demais para receber o arquivo. Tente de novo.".to_string()
        } else {
            // O hub aplica o arquivo e reinicia sem responder: pode ter dado certo, mas não há confirmação.
            "O hub fechou a conexão sem responder. Se ele reiniciou com a versão nova, volta a conectar em instantes; confira o selo de conexão do hub.".to_string()
        })?;
    vps_hub_update_result(resp.status().as_u16(), &host)
}

#[cfg(test)]
mod atualizacao_hub_tests {
    use super::{vps_hub_host, vps_hub_update_result, vps_hub_update_target};
    use crate::config::AppConfig;

    #[test]
    fn usa_endereco_e_token_salvos_e_recusa_este_computador() {
        let cfg = AppConfig { hub_address: " 187.77.243.224:8555 ".into(), hub_token: "segredo".into(), ..AppConfig::default() };
        assert_eq!(vps_hub_update_target(&cfg).unwrap(), ("187.77.243.224".to_string(), "segredo".to_string()));
        for local in ["127.0.0.1:8555", "localhost:8555", "0.0.0.0:8555", "[::1]:8555"] {
            let err = vps_hub_update_target(&AppConfig { hub_address: local.into(), ..AppConfig::default() }).unwrap_err();
            assert!(err.contains("deste computador"), "{}: {}", local, err);
        }
        assert_eq!(vps_hub_host("hub.empresa.com.br:8555").as_deref(), Some("hub.empresa.com.br"));
        assert_eq!(vps_hub_host("http://hub.empresa.com.br:8555/").as_deref(), Some("hub.empresa.com.br"));
        assert_eq!(vps_hub_host("[2001:db8::1]:8555").as_deref(), Some("[2001:db8::1]"));
        assert_eq!(vps_hub_host("hub.empresa.com.br").as_deref(), Some("hub.empresa.com.br"));
        assert_eq!(vps_hub_host("outro.com@10.0.0.1:8555"), None);
        assert_eq!(vps_hub_host("  "), None);
    }

    #[test]
    fn respostas_em_portugues_sem_repetir_o_corpo() {
        assert!(vps_hub_update_result(200, "h").is_ok());
        assert_eq!(vps_hub_update_result(401, "h").unwrap_err(), "O hub recusou o token (HTTP 401). Confira o token do hub em Configurações.");
        assert!(vps_hub_update_result(404, "h").unwrap_err().contains("h:8080"));
        assert!(vps_hub_update_result(413, "h").unwrap_err().contains("grande demais"));
        assert_eq!(vps_hub_update_result(500, "h").unwrap_err(), "O servidor do hub recusou a atualização (HTTP 500).");
    }
}

#[derive(serde::Serialize)]
pub struct HubCredentials {
    pub hub_address: String,
    pub hub_token: String,
    pub company_id: i32,
    pub company_name: String,
    pub role: String,
}

// ============================================================
// GESTÃO DE USUÁRIOS E NÍVEIS (Colaborador, Supervisor, Gestor)
// ============================================================

#[tauri::command]
pub fn get_users(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
    include_inactive: Option<bool>,
) -> Result<Vec<crate::db::User>, String> {
    let session = validate_session(&state.sessions, &token)?;
    let target_company = if session.role == "master" { company_id } else { session.company_id.unwrap_or(company_id) };
    // Desativados só aparecem para quem pode reativá-los.
    let include_inactive = include_inactive.unwrap_or(false) && (session.role == "master" || session.role == "gestor");
    Ok(state.db.get_users_by_company_with(target_company, include_inactive))
}

/// Travas da gestão de usuários: só master ou gestor; gestor só na própria empresa; só master mexe
/// em master; ninguém mexe na própria conta (nem se promove). Devolve a sessão e a empresa do alvo.
fn authorize_user_management(state: &AppState, token: &str, user_id: i32) -> Result<(crate::session::UserSession, i32), String> {
    let session = validate_session(&state.sessions, token)?;
    if session.role != "master" && session.role != "gestor" {
        return Err("Apenas master ou gestor pode gerenciar usuários.".into());
    }
    if session.user_id == user_id {
        return Err("Você não pode alterar a sua própria conta por aqui.".into());
    }
    let (target_role, target_company) = state.db.user_role_company(user_id).ok_or_else(|| "Usuário não encontrado.".to_string())?;
    if target_role == "master" && session.role != "master" {
        return Err("Somente master pode alterar outro master.".into());
    }
    if session.role != "master" && (session.company_id.is_none() || target_company != session.company_id) {
        return Err("Usuário de outra empresa.".into());
    }
    Ok((session, target_company.unwrap_or(0)))
}

#[tauri::command]
pub fn set_user_active(state: State<'_, AppState>, token: String, user_id: i32, active: bool) -> Result<(), String> {
    let (session, company) = authorize_user_management(&state, &token, user_id)?;
    state.db.set_user_active(user_id, active)?;
    state.db.queue_add_log(company, "info", "Usuários", &format!("Usuário {} {} por {}.", user_id, if active { "reativado" } else { "desativado" }, session.username));
    Ok(())
}

#[tauri::command]
pub fn reset_user_password(state: State<'_, AppState>, token: String, user_id: i32, new_password: String) -> Result<(), String> {
    let (session, company) = authorize_user_management(&state, &token, user_id)?;
    if new_password.chars().count() < 6 {
        return Err("A senha precisa ter pelo menos 6 caracteres.".into());
    }
    state.db.reset_user_password(user_id, &new_password)?;
    state.db.queue_add_log(company, "info", "Usuários", &format!("Senha do usuário {} trocada por {}.", user_id, session.username));
    Ok(())
}

#[tauri::command]
pub fn update_user_role(state: State<'_, AppState>, token: String, user_id: i32, role: String) -> Result<(), String> {
    let (session, company) = authorize_user_management(&state, &token, user_id)?;
    let role = role.trim().to_lowercase();
    if !matches!(role.as_str(), "gestor" | "supervisor" | "colaborador") {
        return Err("Função inválida: use gestor, supervisor ou colaborador.".into());
    }
    state.db.update_user_role(user_id, &role)?;
    state.db.queue_add_log(company, "info", "Usuários", &format!("Usuário {} passou a {} por {}.", user_id, role, session.username));
    Ok(())
}

#[cfg(test)]
mod gestao_de_usuarios_tests {
    use super::*;

    #[test]
    fn travas_da_gestao_de_usuarios() {
        let path = std::env::temp_dir().join(format!("esfera_gestao_usuarios_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Arc::new(Database::init(path.to_string_lossy().as_ref()).unwrap());
        let outra = db.create_company("Outra", 5).unwrap();
        let gestor = db.create_user_with_role("g.trava", "123456", "G", "gestor", 1).unwrap();
        let colab = db.create_user_with_role("c.trava", "123456", "C", "colaborador", 1).unwrap();
        let de_fora = db.create_user_with_role("f.trava", "123456", "F", "colaborador", outra.id).unwrap();
        let outro_master = db.create_user_with_role("m.trava", "123456", "M", "master", 1).unwrap();
        let mut sessions = SessionManager::new();
        let t_gestor = sessions.create_session(gestor.id, "g.trava", "gestor", Some(1));
        let t_colab = sessions.create_session(colab.id, "c.trava", "colaborador", Some(1));
        let t_master = sessions.create_session(1, "vicenzzo.master", "master", None);
        let state = AppState { db: db.clone(), sessions: Arc::new(Mutex::new(sessions)), hub_client: Arc::new(TokioMutex::new(None)) };
        assert!(authorize_user_management(&state, &t_gestor, colab.id).is_ok());
        assert!(authorize_user_management(&state, &t_gestor, gestor.id).unwrap_err().contains("própria conta"));
        assert!(authorize_user_management(&state, &t_gestor, de_fora.id).unwrap_err().contains("outra empresa"));
        assert!(authorize_user_management(&state, &t_gestor, outro_master.id).unwrap_err().contains("Somente master"));
        assert!(authorize_user_management(&state, &t_colab, gestor.id).unwrap_err().contains("Apenas master ou gestor"));
        assert!(authorize_user_management(&state, &t_master, de_fora.id).is_ok());
        assert!(authorize_user_management(&state, &t_master, outro_master.id).is_ok());
        assert!(authorize_user_management(&state, &t_master, 999_999).unwrap_err().contains("não encontrado"));
    }
}

#[tauri::command]
pub fn create_user(
    state: State<'_, AppState>,
    token: String,
    username: String,
    password: String,
    display_name: String,
    role: String,
    company_id: i32,
) -> Result<crate::db::User, String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" {
        return Err("Acesso Negado: apenas Gestores ou Master podem criar usuários.".to_string());
    }
    if role.eq_ignore_ascii_case("master") && session.role != "master" {
        return Err("Somente master pode criar outro master.".into());
    }
    let target_company = if session.role == "master" { company_id } else { session.company_id.unwrap_or(company_id) };
    state.db.create_user_with_role(&username, &password, &display_name, &role, target_company)
}

// ============================================================
// PERMISSÕES DE CELULARES (Colaborador, Supervisor, Gestor)
// ============================================================

#[tauri::command]
pub fn assign_device_to_user(
    state: State<'_, AppState>,
    token: String,
    device_serial: String,
    user_id: i32,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" {
        return Err("Acesso Negado: apenas Gestores podem vincular celulares.".to_string());
    }
    if session.role != "master" {
        let company = session.company_id.ok_or("Empresa nao informada.")?;
        if state.db.user_company_id(user_id) != Some(company) { return Err("Usuario de outra empresa.".into()); }
        let device = state.db.get_all_devices().into_iter().find(|d| d.serial == device_serial || d.esfera_device_id.as_deref() == Some(device_serial.as_str()) || d.current_adb_address.as_deref() == Some(device_serial.as_str())).ok_or("Aparelho nao encontrado.")?;
        if device.company_id != company { return Err("Aparelho de outra empresa.".into()); }
    }
    state.db.assign_device_to_user(&device_serial, user_id)
}

#[tauri::command]
pub fn unassign_device_from_user(
    state: State<'_, AppState>,
    token: String,
    device_serial: String,
    user_id: i32,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" {
        return Err("Acesso Negado: apenas Gestores podem desvincular celulares.".to_string());
    }
    if session.role != "master" {
        let company = session.company_id.ok_or("Empresa nao informada.")?;
        if state.db.user_company_id(user_id) != Some(company) { return Err("Usuario de outra empresa.".into()); }
        let device = state.db.get_all_devices().into_iter().find(|d| d.serial == device_serial || d.esfera_device_id.as_deref() == Some(device_serial.as_str()) || d.current_adb_address.as_deref() == Some(device_serial.as_str())).ok_or("Aparelho nao encontrado.")?;
        if device.company_id != company { return Err("Aparelho de outra empresa.".into()); }
    }
    state.db.unassign_device_from_user(&device_serial, user_id)
}

#[tauri::command]
pub fn get_assigned_devices_for_user(
    state: State<'_, AppState>,
    token: String,
    user_id: i32,
    company_id: i32,
) -> Result<Vec<crate::db::Device>, String> {
    let session = validate_session(&state.sessions, &token)?;
    let target_user = if session.role == "colaborador" { session.user_id } else { user_id };
    let target_company = session.company_id.unwrap_or(company_id);
    Ok(state.db.get_assigned_devices_for_user(target_user, target_company))
}

#[tauri::command]
pub fn get_all_device_assignments(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<Vec<crate::db::DeviceAssignmentInfo>, String> {
    let session = validate_session(&state.sessions, &token)?;
    let target_company = session.company_id.unwrap_or(company_id);
    Ok(state.db.get_all_device_assignments(target_company))
}

fn authorize_request(state: &AppState, session: &crate::session::UserSession, request_id: i32, owner_allowed: bool) -> Result<(), String> {
    for company in state.db.get_companies() {
        if let Some(request) = state.db.get_permission_requests(company.id).into_iter().find(|r| r.request_id == request_id) {
            if owner_allowed && request.user_id == session.user_id { return Ok(()); }
            if session.role == "master" || ((session.role == "gestor" || session.role == "supervisor") && session.company_id == Some(company.id)) { return Ok(()); }
            return Err("Acesso negado ao pedido.".into());
        }
    }
    Err("Pedido nao encontrado.".into())
}

#[tauri::command]
pub fn request_device_access(
    state: State<'_, AppState>,
    token: String,
    device_serial: String,
    reason: String,
) -> Result<i32, String> {
    let session = validate_session(&state.sessions, &token)?;
    authorize_device_serial(&state, &token, &device_serial)?;
    if session.role == "colaborador" {
        let company = session.company_id.ok_or("Empresa nao informada.")?;
        if !state.db.get_assigned_devices_for_user(session.user_id, company).iter().any(|d| d.serial == device_serial || d.esfera_device_id.as_deref() == Some(device_serial.as_str()) || d.current_adb_address.as_deref() == Some(device_serial.as_str())) { return Err("Aparelho nao vinculado ao usuario.".into()); }
    }
    state.db.request_device_permission(session.user_id, &device_serial, &reason)
}

#[tauri::command]
pub fn get_device_permission_requests(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<Vec<crate::db::DevicePermissionRequest>, String> {
    let session = validate_session(&state.sessions, &token)?;
    let target_company = session.company_id.unwrap_or(company_id);
    let mut requests = state.db.get_permission_requests(target_company);
    if session.role == "colaborador" { requests.retain(|r| r.user_id == session.user_id); }
    Ok(requests)
}

#[tauri::command]
pub fn approve_device_access(
    state: State<'_, AppState>,
    token: String,
    request_id: i32,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" && session.role != "supervisor" {
        return Err("Acesso Negado: apenas Gestores e Supervisores podem aprovar solicitações.".to_string());
    }
    authorize_request(&state, &session, request_id, false)?;
    state.db.approve_permission_request(request_id, session.user_id)
}

#[tauri::command]
pub fn reject_device_access(
    state: State<'_, AppState>,
    token: String,
    request_id: i32,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" && session.role != "supervisor" {
        return Err("Acesso Negado: apenas Gestores e Supervisores podem rejeitar solicitações.".to_string());
    }
    authorize_request(&state, &session, request_id, false)?;
    state.db.reject_permission_request(request_id)
}

#[tauri::command]
pub fn end_device_access(
    state: State<'_, AppState>,
    token: String,
    request_id: i32,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    authorize_request(&state, &session, request_id, true)?;
    state.db.end_permission_session(request_id)
}

#[tauri::command]
pub fn get_devices_with_active_user_map(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<Vec<crate::db::DeviceWithActiveUser>, String> {
    let session = validate_session(&state.sessions, &token)?;
    let target_company = session.company_id.unwrap_or(company_id);
    Ok(state.db.get_devices_with_active_user_map(target_company))
}

#[tauri::command(async)]
pub fn configure_device_proxy_and_antiban(
    state: State<'_, AppState>,
    token: String,
    serial: String,
    proxy_url: Option<String>,
) -> Result<(), String> {
    let _session = validate_session(&state.sessions, &token)?;
    AdbManager::configure_device_socks_proxy_and_revoke_bssid(&serial, proxy_url.as_deref())
}

// ============================================================
// Isolamento de rede por aparelho — gerenciador central
// ============================================================

/// Busca o aparelho e confere acesso da sessão (empresa + colaborador designado).
fn authorize_device_access(state: &State<'_, AppState>, token: &str, device_id: i32) -> Result<crate::db::Device, String> {
    let session = validate_session(&state.sessions, token)?;
    let device = state.db.get_all_devices().into_iter().find(|d| d.id == device_id).ok_or("Aparelho nao encontrado.")?;
    check_company_access(&session, device.company_id)?;
    if session.role == "colaborador" && !state.db.get_assigned_devices_for_user(session.user_id, device.company_id).iter().any(|d| d.id == device.id) {
        return Err("Aparelho nao autorizado para este usuario.".into());
    }
    Ok(device)
}

fn device_serial(device: &crate::db::Device) -> String {
    device.current_adb_address.clone().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| device.serial.clone())
}

#[tauri::command]
pub fn get_network_profile(state: State<'_, AppState>, token: String, device_id: i32) -> Result<crate::db::NetworkProfile, String> {
    authorize_device_access(&state, &token, device_id)?;
    Ok(state.db.get_network_profile(device_id))
}

#[tauri::command]
pub fn set_network_profile(
    state: State<'_, AppState>,
    token: String,
    device_id: i32,
    mode: String,
    proxy_url: String,
    allowed_egress_ips: String,
    batch_size: i32,
    vpn_package: String,
    vpn_tunnel: String,
    lockdown: bool,
    gateway_url: Option<String>,
    gateway_token: Option<String>,
    device_lan_ip: Option<String>,
    proxy_pool: Option<String>,
    rotate_webhook_url: Option<String>,
    rotation_policy: Option<String>,
    forbidden_egress_ips: Option<String>,
) -> Result<crate::db::NetworkProfile, String> {
    let device = authorize_device_access(&state, &token, device_id)?;
    if !matches!(mode.as_str(), "direto" | "wireguard" | "gateway" | "socks5") {
        return Err("Modo de rede inválido.".into());
    }
    let effective_batch = if mode == "gateway" && batch_size <= 0 {
        crate::db::DEFAULT_GATEWAY_BATCH_SIZE
    } else {
        batch_size
    };
    if !(1..=1000).contains(&effective_batch) { return Err("O lote deve ser entre 1 e 1000 envios.".into()); }
    for ip in crate::network_manager::parse_list(&allowed_egress_ips) {
        if !crate::network_manager::looks_like_ip(&ip) { return Err(format!("IP autorizado inválido: {}", ip)); }
    }
    let forbidden = forbidden_egress_ips.unwrap_or_default();
    for ip in crate::network_manager::parse_list(&forbidden) {
        if !crate::network_manager::looks_like_ip(&ip) { return Err(format!("IP bloqueado inválido: {}", ip)); }
    }
    if mode == "socks5" && proxy_url.trim().is_empty() {
        return Err("Informe o endereço do proxy para o modo SOCKS5.".into());
    }

    let gw_url_raw = gateway_url.unwrap_or_default();
    let gw_token = gateway_token.unwrap_or_default();
    let lan_ip = device_lan_ip.unwrap_or_default();
    let pool = proxy_pool.unwrap_or_default();
    let webhook = rotate_webhook_url.unwrap_or_default();
    let policy_raw = rotation_policy.unwrap_or_else(|| {
        if mode == "gateway" { "on_batch".to_string() } else { "manual".to_string() }
    });
    let policy = if policy_raw.trim().is_empty() {
        if mode == "gateway" { "on_batch" } else { "manual" }
    } else {
        policy_raw.trim()
    };
    if !matches!(policy, "on_batch" | "manual") {
        return Err("Política de rotação inválida (use on_batch ou manual).".into());
    }

    let gw_url = if mode == "gateway" {
        let cfg = crate::config::load_config();
        let effective_url_raw = if gw_url_raw.trim().is_empty() {
            cfg.gateway_primary_url.trim()
        } else {
            gw_url_raw.trim()
        };
        let _valid = crate::gateway_client::validate_gateway_url(effective_url_raw)?;
        if !lan_ip.trim().is_empty() && !crate::network_manager::looks_like_ip(lan_ip.trim()) {
            return Err("IP LAN/Peer do aparelho inválido.".into());
        }
        if !webhook.trim().is_empty() {
            let w = webhook.trim();
            if !w.starts_with("http://") && !w.starts_with("https://") {
                return Err("Webhook de rotação 4G deve começar com http:// ou https://.".into());
            }
        }
        let has_pool = !crate::gateway_client::parse_proxy_pool(&pool).is_empty()
            || !crate::gateway_client::parse_proxy_pool(&cfg.gateway_global_pool).is_empty();
        if !has_pool && proxy_url.trim().is_empty() && webhook.trim().is_empty() {
            return Err("Informe ao menos um proxy no pool (local ou global) ou um webhook de rotação 4G.".into());
        }
        gw_url_raw.trim().trim_end_matches('/').to_string()
    } else {
        gw_url_raw.trim().to_string()
    };

    state.db.upsert_network_profile_full(device_id, &crate::db::NetworkProfileInput {
        mode: &mode,
        proxy_url: &proxy_url,
        allowed_egress_ips: &allowed_egress_ips,
        batch_size: effective_batch,
        vpn_package: &vpn_package,
        vpn_tunnel: &vpn_tunnel,
        lockdown,
        proxy_pool: &pool,
        gateway_url: &gw_url,
        gateway_token: &gw_token,
        device_lan_ip: &lan_ip,
        rotate_webhook_url: &webhook,
        rotation_policy: policy,
        forbidden_egress_ips: &forbidden,
    })?;
    let profile = state.db.get_network_profile(device_id);
    state.db.queue_add_log(device.company_id, "network", "rede", &format!("Perfil de rede do aparelho {} alterado para modo {} (lote de {} confirmados, política {}).", device_id, mode, effective_batch, policy));
    Ok(profile)
}

/// Aplica no aparelho a rota do perfil (VPN always-on com lockdown, ou proxy) e
/// verifica em seguida de dentro do aparelho. Erro aqui é informação, não falha
/// silenciosa: sem prova da rota, o aparelho não envia.
#[tauri::command]
pub async fn apply_device_network_route(state: State<'_, AppState>, token: String, device_id: i32) -> Result<crate::db::EgressCheckRow, String> {
    let device = authorize_device_access(&state, &token, device_id)?;
    if device.status != "online" && device.status != "online_agent" { return Err("Aparelho offline: aplicar a rota exige conexão com o aparelho.".into()); }
    let serial = device_serial(&device);
    crate::network_manager::apply_and_verify(state.db.clone(), device_id, serial).await
}

#[tauri::command]
pub fn pause_device_network(state: State<'_, AppState>, token: String, device_id: i32, reason: Option<String>) -> Result<(), String> {
    let device = authorize_device_access(&state, &token, device_id)?;
    pause_device_network_core(&state, &device, reason)
}

/// Núcleo de pausar o aparelho (IPC e API de controle): o motor não envia por ele até retomar.
pub(crate) fn pause_device_network_core(state: &AppState, device: &crate::db::Device, reason: Option<String>) -> Result<(), String> {
    let device_id = device.id;
    let reason = reason.filter(|r| !r.trim().is_empty()).unwrap_or_else(|| "Pausado manualmente pelo operador.".to_string());
    state.db.set_network_profile_status(device_id, "pausado_manual", &reason)?;
    state.db.queue_add_log(device.company_id, "network", "rede", &format!("Rede do aparelho {} pausada: {}", device_id, reason));
    Ok(())
}

#[tauri::command]
pub fn resume_device_network(state: State<'_, AppState>, token: String, device_id: i32) -> Result<(), String> {
    let device = authorize_device_access(&state, &token, device_id)?;
    resume_device_network_core(&state, &device)
}

/// Núcleo de retomar o aparelho (IPC e API de controle).
pub(crate) fn resume_device_network_core(state: &AppState, device: &crate::db::Device) -> Result<(), String> {
    state.db.set_network_profile_status(device.id, "ativo", "")?;
    state.db.queue_add_log(device.company_id, "network", "rede", &format!("Rede do aparelho {} retomada.", device.id));
    Ok(())
}

/// Roda a sonda de egresso AGORA, de dentro do aparelho, e devolve o registro.
#[tauri::command]
pub async fn check_device_egress_now(state: State<'_, AppState>, token: String, device_id: i32) -> Result<crate::db::EgressCheckRow, String> {
    let device = authorize_device_access(&state, &token, device_id)?;
    if device.status != "online" && device.status != "online_agent" { return Err("Aparelho offline: a verificação exige conexão com o aparelho.".into()); }
    let serial = device_serial(&device);
    crate::network_manager::check_device_now(state.db.clone(), device_id, serial).await
}

/// Executa a troca de IP no Gateway para este aparelho e valida o novo IP de saída.
#[tauri::command]
pub async fn rotate_device_egress_now(
    state: State<'_, AppState>,
    app_handle: tauri::AppHandle,
    token: String,
    device_id: i32,
) -> Result<crate::db::EgressCheckRow, String> {
    let device = authorize_device_access(&state, &token, device_id)?;
    if device.status != "online" {
        return Err("Aparelho offline: trocar o IP exige conexão com o aparelho.".into());
    }
    let serial = device_serial(&device);
    crate::network_manager::rotate_and_verify(state.db.clone(), device_id, serial, Some(app_handle)).await
}

/// Lê o IP Wi-Fi (wlan0) atual do aparelho conectado para preencher o perfil Gateway.
#[tauri::command]
pub async fn detect_device_lan_ip(
    state: State<'_, AppState>,
    token: String,
    device_id: i32,
) -> Result<String, String> {
    let device = authorize_device_access(&state, &token, device_id)?;
    if device.status != "online" {
        return Err("Aparelho offline: detectar o IP Wi-Fi exige conexão com o aparelho.".into());
    }
    let serial = device_serial(&device);
    tokio::task::spawn_blocking(move || AdbManager::get_device_lan_ip(&serial))
        .await
        .map_err(|e| format!("Falha ao detectar IP Wi-Fi: {}", e))?
}

/// Testa conectividade e autenticação com o servidor `esfera-gateway`.
#[tauri::command]
pub async fn test_gateway_connection(
    state: State<'_, AppState>,
    token: String,
    gateway_url: String,
    gateway_token: String,
) -> Result<String, String> {
    let _session = validate_session(&state.sessions, &token)?;
    let cfg = crate::config::load_config();
    let eff_url = if gateway_url.trim().is_empty() { cfg.gateway_primary_url } else { gateway_url };
    let eff_tok = if gateway_token.trim().is_empty() { cfg.gateway_primary_token } else { gateway_token };
    tokio::task::spawn_blocking(move || {
        crate::gateway_client::check_health(&eff_url, &eff_tok)
    })
    .await
    .map_err(|e| format!("Falha ao testar Gateway: {}", e))?
}

#[tauri::command]
pub fn get_gateway_global_settings(state: State<'_, AppState>, token: String) -> Result<serde_json::Value, String> {
    let _session = validate_session(&state.sessions, &token)?;
    let cfg = crate::config::load_config();
    Ok(serde_json::json!({
        "primaryUrl": cfg.gateway_primary_url,
        "primaryToken": cfg.gateway_primary_token,
        "fallbackUrl": cfg.gateway_fallback_url,
        "fallbackToken": cfg.gateway_fallback_token,
        "officeIp": cfg.gateway_office_ip,
        "globalPool": cfg.gateway_global_pool,
    }))
}

#[tauri::command]
pub fn save_gateway_global_settings(
    state: State<'_, AppState>,
    token: String,
    primary_url: String,
    primary_token: String,
    fallback_url: String,
    fallback_token: String,
    office_ip: String,
    global_pool: String,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role == "colaborador" {
        return Err("Apenas master ou gestor podem alterar o padrão global de Gateway.".into());
    }
    if !primary_url.trim().is_empty() {
        crate::gateway_client::validate_gateway_url(&primary_url)?;
    }
    if !fallback_url.trim().is_empty() {
        crate::gateway_client::validate_gateway_url(&fallback_url)?;
    }
    for ip in crate::network_manager::parse_list(&office_ip) {
        if !crate::network_manager::looks_like_ip(&ip) {
            return Err(format!("IP do escritório inválido: {}", ip));
        }
    }
    let mut cfg = crate::config::load_config();
    cfg.gateway_primary_url = primary_url.trim().trim_end_matches('/').to_string();
    cfg.gateway_primary_token = primary_token.trim().to_string();
    cfg.gateway_fallback_url = fallback_url.trim().trim_end_matches('/').to_string();
    cfg.gateway_fallback_token = fallback_token.trim().to_string();
    cfg.gateway_office_ip = office_ip.trim().to_string();
    cfg.gateway_global_pool = global_pool.trim().to_string();
    crate::config::save_config(&cfg)
}

#[tauri::command]
pub async fn detect_office_public_ip(state: State<'_, AppState>, token: String) -> Result<String, String> {
    let _session = validate_session(&state.sessions, &token)?;
    tokio::task::spawn_blocking(crate::gateway_client::detect_office_public_ip)
        .await
        .map_err(|e| format!("Falha ao detectar IP público do escritório: {}", e))?
}

#[tauri::command]
pub async fn test_device_proxy_pool(
    state: State<'_, AppState>,
    token: String,
    gateway_url: String,
    gateway_token: String,
    proxy_pool: String,
    forbidden_ips: String,
) -> Result<Vec<crate::gateway_client::ProxyProbeItem>, String> {
    let _session = validate_session(&state.sessions, &token)?;
    let cfg = crate::config::load_config();
    let eff_url = if gateway_url.trim().is_empty() { cfg.gateway_primary_url.clone() } else { gateway_url };
    let eff_tok = if gateway_token.trim().is_empty() { cfg.gateway_primary_token.clone() } else { gateway_token };
    let pool_raw = if proxy_pool.trim().is_empty() { cfg.gateway_global_pool.clone() } else { proxy_pool };
    let upstreams = crate::gateway_client::parse_proxy_pool(&pool_raw);
    if upstreams.is_empty() {
        return Err("Informe ao menos um proxy no pool para testar.".into());
    }
    let mut forb = crate::network_manager::parse_list(&forbidden_ips);
    for o in crate::network_manager::parse_list(&cfg.gateway_office_ip) {
        if !forb.contains(&o) {
            forb.push(o);
        }
    }
    tokio::task::spawn_blocking(move || {
        crate::gateway_client::probe_proxy_pool(&eff_url, &eff_tok, &upstreams, &forb)
    })
    .await
    .map_err(|e| format!("Falha ao testar pool: {}", e))?
}

#[tauri::command]
pub async fn provision_device_wireguard_peer(
    state: State<'_, AppState>,
    token: String,
    device_id: i32,
    gateway_url: String,
    gateway_token: String,
) -> Result<crate::gateway_client::WireGuardPeerConfig, String> {
    let device = authorize_device_access(&state, &token, device_id)?;
    let cfg = crate::config::load_config();
    let eff_url = if gateway_url.trim().is_empty() { cfg.gateway_primary_url } else { gateway_url };
    let eff_tok = if gateway_token.trim().is_empty() { cfg.gateway_primary_token } else { gateway_token };
    let key = device
        .esfera_device_id
        .clone()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| format!("dev_{}", device.id));
    tokio::task::spawn_blocking(move || {
        crate::gateway_client::provision_wireguard_peer(&eff_url, &eff_tok, &key)
    })
    .await
    .map_err(|e| format!("Falha ao provisionar peer WireGuard: {}", e))?
}

#[tauri::command]
pub fn get_fleet_network_summary(
    state: State<'_, AppState>,
    token: String,
) -> Result<Vec<crate::db::FleetDeviceNetworkSummary>, String> {
    let _session = validate_session(&state.sessions, &token)?;
    Ok(state.db.fleet_network_summaries())
}

/// Estado completo de rede do aparelho para a tela: perfil, última verificação,
/// progresso do lote aberto e últimos lotes fechados (auditoria).
#[tauri::command]
pub fn get_device_network_status(state: State<'_, AppState>, token: String, device_id: i32) -> Result<serde_json::Value, String> {
    authorize_device_access(&state, &token, device_id)?;
    let profile = state.db.get_network_profile(device_id);
    let open = state.db.peek_open_send_batch(device_id).map(|(batch_id, start)| {
        let (confirmed, failed, uncertain) = state.db.batch_progress(device_id, start);
        serde_json::json!({ "batchId": batch_id, "confirmed": confirmed, "failed": failed, "uncertain": uncertain, "target": profile.batch_size })
    });
    Ok(serde_json::json!({
        "profile": profile,
        "lastCheck": state.db.last_egress_check(device_id),
        "openBatch": open,
        "recentBatches": state.db.recent_send_batches(device_id, 10),
        "recentChecks": state.db.recent_egress_checks(device_id, 10),
    }))
}

#[tauri::command]
pub async fn trigger_manual_intent_bezier_dispatch(
    state: State<'_, AppState>,
    token: String,
    serial: String,
    phone: String,
    message: String,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    let device = state.db.get_all_devices().into_iter().find(|d| d.serial == serial || d.esfera_device_id.as_deref() == Some(serial.as_str()) || d.current_adb_address.as_deref() == Some(serial.as_str())).ok_or("Aparelho nao encontrado.")?;
    check_company_access(&session, device.company_id)?;
    if session.role == "colaborador" && !state.db.get_assigned_devices_for_user(session.user_id, device.company_id).iter().any(|d| d.id == device.id) {
        return Err("Aparelho nao autorizado para este usuario.".into());
    }
    Database::validate_opt_out_phone(&phone)?;
    if crate::ai_engine::AiEngine::has_money(&message) { return Err("Remova valores da mensagem antes de enviar.".into()); }
    if !crate::dispatcher::within_send_window() { return Err("Fora do horario permitido para envio.".into()); }
    let parts = AdbManager::split_human_parts(&message);
    if message.trim().is_empty() || parts.is_empty() { return Err("Informe a mensagem.".into()); }
    // Mesma fila da rede das campanhas: portão da rede → trava do aparelho (ocupado = recusa), intervalo na
    // troca de aparelho, teto contando as partes e tentativa no chip. Horário e descadastro são conferidos
    // de novo com o aparelho travado e antes de cada parte.
    crate::dispatcher::send_manual_message(state.db.clone(), device, serial, phone, parts).await
}

#[tauri::command(async)]
pub fn clear_device_temporary_contacts(
    state: State<'_, AppState>,
    token: String,
    serial: String,
) -> Result<(), String> {
    let _session = validate_session(&state.sessions, &token)?;
    // Copia a agenda antes de limpar; sem cópia, não limpa.
    crate::contact_backup::snapshot_device_contacts(&state.db, &serial)
        .map_err(|e| format!("A limpeza não foi feita: não deu para copiar os contatos do aparelho antes ({}).", e))?;
    let res = AdbManager::clear_all_temporary_contacts(&serial);
    if res.is_ok() {
        crate::dispatcher::forget_device_temp_contacts(&serial);
    }
    res
}

// ============================================================
// CÓPIA DE SEGURANÇA DOS CONTATOS DO APARELHO (só master e gestor)
// ============================================================

fn contact_backup_device(state: &AppState, token: &str, device_id: i32) -> Result<Device, String> {
    let session = validate_session(&state.sessions, token)?;
    if session.role != "master" && session.role != "gestor" {
        return Err("Somente master e gestor acessam a cópia dos contatos.".into());
    }
    let device = state.db.get_all_devices().into_iter().find(|d| d.id == device_id).ok_or("Aparelho nao encontrado.")?;
    check_company_access(&session, device.company_id)?;
    Ok(device)
}

/// Cópia guardada dos contatos do aparelho (com filtro "só os que sumiram").
#[tauri::command]
pub fn get_device_contact_backup(
    state: State<'_, AppState>,
    token: String,
    device_id: i32,
    only_missing: Option<bool>,
) -> Result<crate::contact_backup::ContactBackupView, String> {
    let device = contact_backup_device(&state, &token, device_id)?;
    crate::contact_backup::backup_view(&state.db, &device, only_missing.unwrap_or(false))
}

/// Copia agora a agenda do aparelho para o banco (só lê o aparelho).
#[tauri::command]
pub async fn backup_device_contacts_now(
    state: State<'_, AppState>,
    token: String,
    device_id: i32,
) -> Result<crate::db::ContactSnapshotSummary, String> {
    let device = contact_backup_device(&state, &token, device_id)?;
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || {
        crate::contact_backup::take_snapshot(&db, &crate::contact_backup::device_serial(&device), "manual")
    }).await.map_err(|e| e.to_string())?
}

/// Recria no aparelho os contatos que sumiram (ids vazios = todos os que sumiram).
#[tauri::command]
pub async fn restore_device_contacts(
    state: State<'_, AppState>,
    token: String,
    device_id: i32,
    ids: Vec<i64>,
) -> Result<crate::contact_backup::RestoreReport, String> {
    let device = contact_backup_device(&state, &token, device_id)?;
    let db = state.db.clone();
    tauri::async_runtime::spawn_blocking(move || crate::contact_backup::restore_device_contacts(&db, &device, &ids))
        .await.map_err(|e| e.to_string())?
}

/// Planilha da cópia: nome, telefones, conta, visto por último, sumiu em.
#[tauri::command]
pub fn export_device_contact_backup_csv(
    state: State<'_, AppState>,
    token: String,
    device_id: i32,
    only_missing: Option<bool>,
) -> Result<String, String> {
    let device = contact_backup_device(&state, &token, device_id)?;
    let view = crate::contact_backup::backup_view(&state.db, &device, only_missing.unwrap_or(false))?;
    Ok(crate::contact_backup::backup_csv(&view.contacts))
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GitUpdateStatus {
    pub has_update: bool,
    pub current_commit: String,
    pub latest_commit: String,
    pub commit_message: String,
}

#[tauri::command]
pub fn check_git_auto_update() -> Result<GitUpdateStatus, String> {
    #[cfg(target_os = "windows")]
    fn silent_cmd(prog: &str) -> std::process::Command {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new(prog);
        c.creation_flags(0x08000000); // CREATE_NO_WINDOW
        c
    }
    #[cfg(not(target_os = "windows"))]
    fn silent_cmd(prog: &str) -> std::process::Command {
        std::process::Command::new(prog)
    }

    let _ = silent_cmd("git").arg("fetch").output();

    let current = silent_cmd("git")
        .args(["rev-parse", "--short", "HEAD"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|_| "main".to_string());

    let log_cmd = silent_cmd("git")
        .args(["log", "-1", "--pretty=format:%h - %s", "origin/main"])
        .output();

    match log_cmd {
        Ok(out) if out.status.success() => {
            let msg = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let latest_hash = msg.split_whitespace().next().unwrap_or("").to_string();
            let has_up = !latest_hash.is_empty() && latest_hash != current;
            Ok(GitUpdateStatus {
                has_update: has_up,
                current_commit: current,
                latest_commit: latest_hash,
                commit_message: msg,
            })
        }
        _ => Ok(GitUpdateStatus {
            has_update: false,
            current_commit: current.clone(),
            latest_commit: current,
            commit_message: "Sistema atualizado.".to_string(),
        }),
    }
}

/// Comando do Agente Órfão Otto: Detecta processos órfãos (Scrcpy/ADB) sem matá-los automaticamente.
#[tauri::command]
pub fn scan_orphan_processes() -> Result<Vec<crate::scrcpy_manager::OrphanProcessInfo>, String> {
    let active_pids = crate::scrcpy_manager::GLOBAL_SCRCPY_MANAGER.get_active_pids();
    let orphans = crate::scrcpy_manager::OrphanOtto::scan_orphans(&active_pids);
    Ok(orphans)
}

#[tauri::command]
pub fn apply_git_auto_update() -> Result<String, String> {
    #[cfg(target_os = "windows")]
    fn silent_cmd(prog: &str) -> std::process::Command {
        use std::os::windows::process::CommandExt;
        let mut c = std::process::Command::new(prog);
        c.creation_flags(0x08000000);
        c
    }
    #[cfg(not(target_os = "windows"))]
    fn silent_cmd(prog: &str) -> std::process::Command {
        std::process::Command::new(prog)
    }

    let pull_out = silent_cmd("git")
        .args(["pull", "--rebase", "origin", "main"])
        .output()
        .map_err(|e| format!("Falha ao executar git pull: {}", e))?;

    if pull_out.status.success() {
        Ok("Atualização aplicada com sucesso! Reinicie o aplicativo para carregar a nova versão.".to_string())
    } else {
        Err(String::from_utf8_lossy(&pull_out.stderr).to_string())
    }
}

#[tauri::command]
pub fn set_device_responsible_collaborator(
    state: State<'_, AppState>,
    token: String,
    device_serial: String,
    user_id: i32,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" {
        return Err("Acesso Negado: apenas Gestores podem definir o responsável pelo celular.".to_string());
    }
    state.db.assign_device_to_user(&device_serial, user_id)
}

#[tauri::command]
pub fn remove_device_responsible_collaborator(
    state: State<'_, AppState>,
    token: String,
    device_serial: String,
    user_id: i32,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" {
        return Err("Acesso Negado: apenas Gestores podem remover o responsável pelo celular.".to_string());
    }
    state.db.unassign_device_from_user(&device_serial, user_id)
}

/// Gera (ou rotaciona) o token de uma empresa para autenticação no hub local.
/// SÓ master pode chamar. O token é retornado UMA vez (não fica armazenado em plaintext).
#[tauri::command]
pub fn generate_company_token(
    state: State<'_, AppState>,
    token: String,
    company_id: i32,
) -> Result<String, String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" {
        return Err("Acesso Negado: apenas o Master pode gerar tokens de empresa.".to_string());
    }
    if company_id <= 0 {
        return Err("company_id inválido (deve ser > 0; 0 é o master).".to_string());
    }
    // Token forte aleatório (32 bytes -> hex de 64 chars).
    let raw: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
    let new_token = hex::encode(raw);
    state
        .db
        .upsert_company_token(company_id, &new_token, "empresa")
        .map_err(|e| format!("Falha ao gravar token: {}", e))?;
    Ok(new_token)
}

/// Força o seed do token master (CompanyId 0) a partir de HUB_MASTER_TOKEN em runtime.
#[tauri::command]
pub fn rotate_master_token(
    state: State<'_, AppState>,
    token: String,
    new_token: String,
) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" {
        return Err("Acesso Negado: apenas o Master pode rotacionar o token master.".to_string());
    }
    if new_token.is_empty() {
        return Err("new_token vazio.".to_string());
    }
    state
        .db
        .upsert_company_token(0, &new_token, "master")
        .map_err(|e| format!("Falha ao gravar token master: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn vps_ia_salvar_ler_mascarar_e_remover() {
        let path = std::env::temp_dir().join(format!("esfera_vps_test_{}.db", uuid::Uuid::new_v4()));
        let db = Database::init(path.to_str().unwrap()).unwrap();
        save_vps_ia(&db, 1, "http://localhost:11435", "modelo", "segredo").unwrap();
        save_vps_ia(&db, 1, "http://localhost:11435", "novo", "").unwrap();
        let status = vps_ia_status_data(&db, 1);
        assert!(status.configured);
        assert_eq!(status.model, "novo");
        assert!(!serde_json::to_string(&status).unwrap().contains("segredo"));
        assert_eq!(db.get_ai_provider_key(1, "vps_ia").unwrap().0, "segredo");
        remove_vps_ia(&db, 1).unwrap();
        assert!(!vps_ia_status_data(&db, 1).configured);
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn vps_ia_cadeia_apos_groq_antes_gemini() {
        let path = std::env::temp_dir().join(format!("esfera_vps_chain_{}.db", uuid::Uuid::new_v4()));
        let db = Database::init(path.to_str().unwrap()).unwrap();
        save_vps_ia(&db, 1, "http://localhost:11435", "modelo", "segredo").unwrap();
        db.save_ai_provider_key(1, "gemini_web", "connected", "", "").unwrap();
        let cfg = AiConfig { company_id: 1, provider: "groq".into(), model: "large".into(), temperature: 0.7, system_prompt: String::new(), api_key: "groq".into(), endpoint: String::new() };
        let chain = crate::dispatcher::build_ai_fallback_chain(&db, 1, &cfg);
        assert_eq!(chain.iter().map(|c| c.provider.as_str()).collect::<Vec<_>>(), vec!["groq", "groq", "vps_ia", "gemini_web"]);
        drop(db);
        let _ = std::fs::remove_file(path);
    }

    fn dev_with(serial: &str, esfera_id: Option<&str>, ip: &str, addr: Option<&str>) -> Device {
        Device {
            id: 0,
            serial: serial.to_string(),
            name: String::new(),
            brand: String::new(),
            model: String::new(),
            ip: ip.to_string(),
            port: 5555,
            status: "offline".to_string(),
            battery: 0,
            company_id: 1,
            device_number: 1,
            sector: "junior".to_string(),
            esfera_device_id: esfera_id.map(|s| s.to_string()),
            current_adb_address: addr.map(|s| s.to_string()),
            last_seen_utc: None,
            via_tunnel: false,
        }
    }

    #[test]
    fn crossing_by_esfera_id_exact() {
        let d = dev_with("R58M1234567", Some("ESF-4200DA85"), "", None);
        let live = json!({"esfera_device_id":"ESF-4200DA85","status":"online"});
        assert!(device_matches_live(&d, &live));
    }

    #[test]
    fn crossing_by_serial_equals_esfera_id() {
        // USB serial sem porta == live.esfera_device_id
        let d = dev_with("4200da8501667545", None, "", None);
        let live = json!({"esfera_device_id":"4200da8501667545","status":"online"});
        assert!(device_matches_live(&d, &live));
    }

    #[test]
    fn crossing_by_serial_prefix() {
        // (c) ESF- + 8 primeiros do serial == live.esfera_device_id
        let d = dev_with("4200da8501667545", None, "", None);
        let live = json!({"esfera_device_id":"ESF-4200DA85","status":"online"});
        assert!(device_matches_live(&d, &live));
    }

    #[test]
    fn crossing_by_ip_normalized() {
        // WiFi serial "192.168.1.151:5555" cruza com live.ip "192.168.1.151"
        let d = dev_with("192.168.1.151:5555", None, "192.168.1.151", Some("192.168.1.151:5555"));
        let live = json!({"esfera_device_id":"ESF-ABCDEF12","status":"online","current_adb_address":"192.168.1.151","ip":"192.168.1.151"});
        assert!(device_matches_live(&d, &live));
    }

    #[test]
    fn no_crossing_for_different_device() {
        let d = dev_with("R58M9999999", Some("ESF-11111111"), "", None);
        let live = json!({"esfera_device_id":"ESF-22222222","status":"online"});
        assert!(!device_matches_live(&d, &live));
    }

    #[test]
    fn empty_esfera_id_never_matches() {
        let d = dev_with("R58M1234567", None, "", None);
        let live = json!({"esfera_device_id":"","status":"online"});
        assert!(!device_matches_live(&d, &live));
    }

    #[test]
    fn device_id_from_serial_derivation() {
        assert_eq!(device_id_from_serial("4200da8501667545"), "ESF-4200DA85");
        assert_eq!(device_id_from_serial("R58M1234567"), "ESF-R58M1234");
        assert_eq!(device_id_from_serial("abc"), "ESF-ABC");
    }

    #[test]
    fn opt_out_permissao_papel_auditoria_ddd_e_cancelamento_pendentes() {
        let db_path = std::env::temp_dir().join(format!("esfera_cmd_optout_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&db_path);
        let db = Database::init(db_path.to_string_lossy().as_ref()).expect("db");

        // Cria campanha com um envio pendente para o número 5575988052539
        let camp_id = db.create_campaign(&Campaign {
            id: 0,
            name: "Campanha Teste".to_string(),
            greeting: "Olá".to_string(),
            message: "Msg".to_string(),
            closing: "Att".to_string(),
            delay_min: 15,
            delay_max: 30,
            use_spintax: false,
            use_ai: false,
            ai_model: String::new(),
            ai_prompt: String::new(),
            status: "draft".to_string(),
            contacts_count: 0,
            sent_count: 0,
            failed_count: 0,
            company_id: 1,
            device_ids: vec![], return_number: String::new(),
            ai_provider: String::new(),
            updated_at: String::new(),
            pause_reason: None,
        }).unwrap();
        db.import_contacts(camp_id, vec![("João".to_string(), "5575988052539".to_string())]).unwrap();
        assert_eq!(db.get_pending_contacts(camp_id, 10).len(), 1);

        let colab = crate::session::UserSession {
            token: "t-colab".to_string(),
            user_id: 10,
            username: "João Colaborador".to_string(),
            role: "colaborador".to_string(),
            company_id: Some(1),
            created_at: 0,
            expires_at: i64::MAX,
        };
        let gestor = crate::session::UserSession {
            token: "t-gestor".to_string(),
            user_id: 2,
            username: "Maria Gestora".to_string(),
            role: "gestor".to_string(),
            company_id: Some(1),
            created_at: 0,
            expires_at: i64::MAX,
        };

        // 1. Rejeita número sem DDD com mensagem clara
        let err_no_ddd = exec_add_opt_outs(&db, &colab, 1, vec!["98805-2539".to_string()], "Pedido manual".to_string()).unwrap_err();
        assert!(err_no_ddd.contains("sem DDD"), "deveria rejeitar sem DDD: {}", err_no_ddd);

        // 2. add_opt_outs com DDD válido grava descadastro, cancela envios pendentes e registra auditoria
        let added = exec_add_opt_outs(&db, &colab, 1, vec!["(75) 98805-2539".to_string()], "Pedido no atendimento".to_string()).unwrap();
        assert_eq!(added, 1);
        assert!(db.is_opted_out(1, "5575988052539"));
        assert_eq!(db.get_pending_contacts(camp_id, 10).len(), 0, "envio pendente deve ser cancelado por suppress_pending_for_opt_out");

        // 3. Colaborador NÃO pode remover descadastro
        let err_colab = exec_remove_opt_out(&db, &colab, 1, "7588052539".to_string()).unwrap_err();
        assert!(err_colab.contains("Acesso Negado"));
        assert!(db.is_opted_out(1, "5575988052539"));

        // 4. Gestor/Master pode remover e registra auditoria (quem, quando, número, ação)
        exec_remove_opt_out(&db, &gestor, 1, "7588052539".to_string()).unwrap();
        assert!(!db.is_opted_out(1, "5575988052539"));

        let audits = db.list_opt_out_audit(1, 10);
        assert_eq!(audits.len(), 2);
        assert_eq!(audits[0].action, "remove");
        assert_eq!(audits[0].actor_name, "Maria Gestora");
        assert_eq!(audits[0].phone, "7588052539");
        assert_eq!(audits[1].action, "add");
        assert_eq!(audits[1].actor_name, "João Colaborador");

        let _ = std::fs::remove_file(&db_path);
    }
}

#[derive(serde::Serialize)]
pub struct NetworkLimitsResponse { pub hourly: i64, pub daily: i64 }

#[tauri::command]
pub fn get_network_limits(state: State<'_, AppState>, token: String) -> Result<NetworkLimitsResponse, String> {
    validate_session(&state.sessions, &token)?;
    let (hourly, daily) = state.db.network_limits()?;
    Ok(NetworkLimitsResponse { hourly, daily })
}

#[tauri::command]
pub fn set_network_limits(state: State<'_, AppState>, token: String, hourly: i64, daily: i64) -> Result<(), String> {
    let session = validate_session(&state.sessions, &token)?;
    if session.role != "master" && session.role != "gestor" {
        return Err("Apenas master ou gestor pode alterar os limites da rede.".into());
    }
    state.db.set_network_limits(hourly, daily)
}

/// Ocupação dos aparelhos do disparo agora e minutos do dia por situação (painel "enviando x saudáveis").
#[tauri::command]
pub fn get_dispatch_occupancy(state: State<'_, AppState>, token: String) -> Result<crate::dispatcher::DispatchOccupancy, String> {
    validate_session(&state.sessions, &token)?;
    Ok(crate::dispatcher::dispatch_occupancy())
}

/// Ritmo real da campanha na última hora: soma dos aparelhos ativos (base do "Término estimado").
#[tauri::command]
pub fn get_campaign_send_rate(state: State<'_, AppState>, token: String, campaign_id: i32) -> Result<crate::db::CampaignSendRate, String> {
    authorize_campaign(&state, &token, campaign_id)?;
    state.db.campaign_send_rate(campaign_id)
}

#[tauri::command]
pub fn get_network_status(state: State<'_, AppState>, token: String) -> Result<crate::db::NetworkStatus, String> {
    let session = validate_session(&state.sessions, &token)?;
    let company = if session.role == "master" { None } else { session.company_id };
    if session.role != "master" && company.is_none() { return Err("Usuário sem empresa vinculada.".into()); }
    state.db.network_status(company)
}

// ============================================================
// DETECTOR DO WHATSAPP DO DISPARO (aba Aparelhos; fase 1 só mostra)
// ============================================================

/// Aparelhos (`ESF_Device.rowid`) que a sessão vê, no critério de `get_network_status`: master vê
/// todos (None); os demais, só os da própria empresa; sem empresa vinculada, erro.
fn visible_device_ids(state: &AppState, token: &str) -> Result<Option<std::collections::HashSet<i32>>, String> {
    let session = validate_session(&state.sessions, token)?;
    if session.role == "master" { return Ok(None); }
    let company = session.company_id.ok_or("Usuário sem empresa vinculada.")?;
    Ok(Some(state.db.get_all_devices().into_iter().filter(|d| d.company_id == company).map(|d| d.id).collect()))
}

/// Respostas detectadas que chegaram nos últimos `days` dias (padrão 7, no máximo 365).
fn detected_replies_for(state: &AppState, token: &str, days: Option<u32>) -> Result<Vec<crate::db::DetectedReply>, String> {
    let visible = visible_device_ids(state, token)?;
    let days = i64::from(days.unwrap_or(7).min(365));
    let since = (chrono::Utc::now() - chrono::TimeDelta::days(days)).format("%Y-%m-%d %H:%M:%S").to_string();
    let mut replies = state.db.detected_replies(&since)?;
    if let Some(ids) = visible { replies.retain(|r| ids.contains(&r.device_id)); }
    Ok(replies)
}

fn wa_identities_for(state: &AppState, token: &str) -> Result<Vec<crate::db::WaIdentityRow>, String> {
    let visible = visible_device_ids(state, token)?;
    let mut rows = state.db.wa_identities()?;
    if let Some(ids) = visible { rows.retain(|r| ids.contains(&r.device_id)); }
    Ok(rows)
}

/// Respostas de quem o mesmo WhatsApp (aparelho, pacote, usuário) disparou; ver `Database::detected_replies`.
#[tauri::command]
pub fn get_detected_replies(state: State<'_, AppState>, token: String, days: Option<u32>) -> Result<Vec<crate::db::DetectedReply>, String> {
    detected_replies_for(&state, &token, days)
}

/// Número atual de cada WhatsApp de cada aparelho (`ESF_WaIdentity`).
#[tauri::command]
pub fn get_wa_identities(state: State<'_, AppState>, token: String) -> Result<Vec<crate::db::WaIdentityRow>, String> {
    wa_identities_for(&state, &token)
}

#[cfg(test)]
mod detector_tests {
    use super::*;

    #[test]
    fn respostas_e_identidades_so_dos_aparelhos_da_empresa() {
        let path = std::env::temp_dir().join(format!("esfera_cmd_detector_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Arc::new(Database::init(path.to_string_lossy().as_ref()).unwrap());
        let outra = db.create_company("Outra", 5).unwrap();
        let agora = chrono::Utc::now();
        let ha_minutos = |m: i64| (agora - chrono::TimeDelta::minutes(m)).format("%Y-%m-%d %H:%M:%S").to_string();
        // Um aparelho por empresa, cada um com o WhatsApp detectado e uma resposta a um disparo dele.
        let mut aparelhos = Vec::new();
        for (serial, empresa) in [("det-emp1", 1), ("det-emp2", outra.id)] {
            let conn = db.pooled_conn().unwrap();
            conn.execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId) VALUES(?1,?1,?2,?1)", rusqlite::params![serial, empresa]).unwrap();
            let device = db.get_all_devices().into_iter().find(|d| d.serial == serial).unwrap();
            let chip = db.add_chip(device.id, "4799200366", "A").unwrap();
            db.record_wa_identity(device.id, "com.whatsapp", 0, "5547999254497", "notificacao").unwrap();
            conn.execute("INSERT INTO ESF_Campaign(CampaignName,MessageBody,CompanyId,Status) VALUES('C','Oi',?1,'running')", rusqlite::params![empresa]).unwrap();
            let campaign = conn.last_insert_rowid();
            conn.execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt,SourceNumber,SourceDeviceId,TargetNumber,SourcePackage,SourceUser)
                VALUES(?1,?2,?3,'2799990001','enviado',?4,'554799254497',?5,'5527999990001','com.whatsapp',0)",
                rusqlite::params![chip, empresa, campaign, ha_minutos(60), device.id]).unwrap();
            db.remember_reply_from(serial, empresa, serial, "Esfera 5527999990001", &ha_minutos(30), "oi", "com.whatsapp", 0, "text").unwrap();
            aparelhos.push(device.id);
        }
        let mut sessions = SessionManager::new();
        let master = sessions.create_session(1, "master", "master", None);
        let colaborador = sessions.create_session(2, "colaborador", "colaborador", Some(1));
        let sem_empresa = sessions.create_session(3, "solto", "colaborador", None);
        let state = AppState { db: db.clone(), sessions: Arc::new(Mutex::new(sessions)), hub_client: Arc::new(TokioMutex::new(None)) };
        let respostas = |token: &str, days: Option<u32>| detected_replies_for(&state, token, days).map(|r| r.into_iter().map(|x| x.device_id).collect::<Vec<_>>());
        let identidades = |token: &str| wa_identities_for(&state, token).map(|r| r.into_iter().map(|x| x.device_id).collect::<Vec<_>>());
        // Master vê os aparelhos de todas as empresas; os demais, só os da própria empresa.
        assert_eq!(respostas(&master, None).unwrap(), aparelhos);
        assert_eq!(identidades(&master).unwrap(), aparelhos);
        assert_eq!(respostas(&colaborador, None).unwrap(), vec![aparelhos[0]]);
        assert_eq!(identidades(&colaborador).unwrap(), vec![aparelhos[0]]);
        // Sem empresa vinculada ou sem sessão válida: erro, nunca a lista de todos.
        assert!(respostas(&sem_empresa, None).is_err());
        assert!(identidades(&sem_empresa).is_err());
        assert!(respostas("token-invalido", None).is_err());
        assert!(identidades("token-invalido").is_err());
        // Janela em dias (padrão 7): com 0 nada do que já chegou; valor enorme não estoura a data.
        assert!(respostas(&master, Some(0)).unwrap().is_empty());
        assert_eq!(respostas(&master, Some(u32::MAX)).unwrap(), aparelhos);
        let _ = std::fs::remove_file(&path);
    }
}
// ref: vpm-517e566c8c

// ============================================================
// RÉGUA AO VIVO 15d/30d (Tecnoponto — carteira da Marcela)
// ============================================================

/// Estado da régua para a tela: configuração, fila, registro, contadores e se o usuário opera.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveCadenceState {
    pub config: crate::db::LiveCadenceConfig,
    pub items: Vec<crate::db::LiveCadenceItem>,
    pub logs: Vec<crate::db::LiveCadenceLog>,
    pub status_counts: std::collections::BTreeMap<String, usize>,
    pub last_cycle: Option<crate::live_cadence::CycleReport>,
    pub can_manage: bool,
    /// Um painel por estágio (15d e 30d), sempre os dois, com a fila inteira e o ritmo real.
    pub stages: Vec<LiveCadenceStagePanel>,
}

/// Painel ao vivo de um estágio da régua: contagem da fila inteira, ritmo real da última hora
/// (soma dos aparelhos ativos) e último envio de cada aparelho.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveCadenceStagePanel {
    pub stage: String,
    pub counts: std::collections::BTreeMap<String, usize>,
    pub campaign_id: Option<i32>,
    pub rate: Option<crate::db::CampaignSendRate>,
    pub last_sent: Vec<crate::db::DeviceLastSent>,
}

/// Monta os dois painéis (15d e 30d) mesmo sem campanha criada: o 15d nunca some da tela.
pub(crate) fn live_cadence_stage_panels(db: &crate::db::Database, company_id: i32) -> Vec<LiveCadenceStagePanel> {
    let mut counts = db.live_cadence_stage_counts();
    ["15d", "30d"].iter().map(|stage| {
        let campaign_id = db.live_cadence_campaign_id(company_id, stage);
        LiveCadenceStagePanel {
            stage: stage.to_string(),
            counts: counts.remove(*stage).unwrap_or_default(),
            campaign_id,
            rate: campaign_id.and_then(|c| db.campaign_send_rate(c).ok()),
            last_sent: campaign_id.map(|c| db.campaign_device_last_sent(c)).unwrap_or_default(),
        }
    }).collect()
}

/// Sessão de quem pode operar a régua (master ou gestor).
fn require_cadence_manager(state: &AppState, token: &str) -> Result<crate::session::UserSession, String> {
    let session = validate_session(&state.sessions, token)?;
    if !crate::live_cadence::can_manage_cadence(&session.role) {
        return Err("Somente master e gestor operam a Régua Ao Vivo.".into());
    }
    Ok(session)
}

#[tauri::command]
pub fn get_live_cadence_state(state: State<'_, AppState>, token: String) -> Result<LiveCadenceState, String> {
    let session = validate_session(&state.sessions, &token)?;
    let db = &state.db;
    let items = db.live_cadence_items(300);
    // Contadores da fila inteira (antes: só os 300 itens mais recentes, e sem separar 15d de 30d).
    let mut status_counts = std::collections::BTreeMap::new();
    for by_status in db.live_cadence_stage_counts().into_values() {
        for (status, n) in by_status { *status_counts.entry(status).or_insert(0) += n; }
    }
    let logs = db.live_cadence_logs(60);
    let last_cycle = logs.iter().find(|l| l.event == "ciclo").and_then(|l| serde_json::from_str(&l.detail).ok());
    let config = db.live_cadence_config();
    let stages = live_cadence_stage_panels(db, config.company_id);
    Ok(LiveCadenceState {
        stages,
        config,
        items,
        logs,
        status_counts,
        last_cycle,
        can_manage: crate::live_cadence::can_manage_cadence(&session.role),
    })
}

#[tauri::command]
pub fn save_live_cadence_config(state: State<'_, AppState>, token: String, config: crate::db::LiveCadenceConfig) -> Result<crate::db::LiveCadenceConfig, String> {
    let session = require_cadence_manager(&state, &token)?;
    let mut config = config;
    if let Some(company) = session.company_id.filter(|c| *c > 0) {
        if session.role != "master" { config.company_id = company; }
    }
    save_live_cadence_config_core(&state, &config, &session.username)
}

/// Núcleo de salvar a configuração da Régua (IPC e API de controle): mesma validação e registro.
pub(crate) fn save_live_cadence_config_core(state: &AppState, config: &crate::db::LiveCadenceConfig, username: &str) -> Result<crate::db::LiveCadenceConfig, String> {
    crate::live_cadence::validate_config(config)?;
    state.db.save_live_cadence_config(config, username)?;
    state.db.live_cadence_log("info", "configuracao", &format!(
        "ao vivo={} simulacao={} modo30d={} celulares={} por {}",
        config.enabled, config.dry_run, config.mode_30d, config.device_ids.len(), username));
    Ok(state.db.live_cadence_config())
}

#[tauri::command]
pub async fn run_live_cadence_scan_now(state: State<'_, AppState>, token: String) -> Result<crate::live_cadence::CycleReport, String> {
    require_cadence_manager(&state, &token)?;
    let db = state.db.clone();
    let cfg = db.live_cadence_config();
    // Varredura manual com a régua desligada só gera prévia (simulação).
    crate::live_cadence::run_cycle(db, !cfg.enabled).await
}

#[tauri::command]
pub fn approve_live_cadence_30d_items(state: State<'_, AppState>, token: String, item_ids: Vec<i64>) -> Result<usize, String> {
    let session = require_cadence_manager(&state, &token)?;
    let so_30d: Vec<i64> = item_ids.into_iter()
        .filter(|id| state.db.live_cadence_item(*id).map(|i| i.stage == "30d").unwrap_or(false))
        .collect();
    let n = state.db.live_cadence_approve(&so_30d, &session.username)?;
    state.db.live_cadence_log("info", "lote_aprovado", &format!("{} itens de 30d aprovados por {}", n, session.username));
    Ok(n)
}

/// Teste sintético de 30d (dados fictícios, IA + bolha única) só para o número de teste do dono.
/// `send=false` devolve a prévia; `send=true` envia. Nunca grava histórico no Konfiansa. Só master.
#[tauri::command]
pub async fn live_cadence_synthetic_30d_test(state: State<'_, AppState>, token: String, send: bool) -> Result<String, String> {
    let session = require_cadence_manager(&state, &token)?;
    if session.role != "master" {
        return Err("Somente o master faz o teste sintético da régua.".into());
    }
    let db = state.db.clone();
    if send {
        crate::live_cadence::send_synthetic_30d(db).await
    } else {
        let (texto, com_ia) = crate::live_cadence::synthetic_30d_message(db).await?;
        Ok(format!("{}\n\n[prévia: {}]", texto, if com_ia { "com variação da IA" } else { "texto pré-aprovado (IA indisponível ou recusada)" }))
    }
}

#[tauri::command]
pub fn skip_live_cadence_item(state: State<'_, AppState>, token: String, item_id: i64) -> Result<bool, String> {
    let session = require_cadence_manager(&state, &token)?;
    state.db.live_cadence_skip(item_id, &session.username)
}

// ------------------------------------------------------------------
// Konfiansa "quase-API" para Campanhas (konfiansa_fast.rs)
// ------------------------------------------------------------------

/// Carteira do cobrador (padrão: Marcela) pronta para importar na campanha: fora de Acordo e de
/// Aguardando Retorno do Credor, com o melhor celular fora de opt-out e as colunas do
/// Identificador de Corpo. Cache de 60 s; `force_refresh` consulta o Konfiansa na hora.
/// Só master e gestor (a mesma trava da Régua Ao Vivo: é a carteira inteira).
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn konfiansa_fast_fetch_portfolio(
    state: State<'_, AppState>,
    token: String,
    cobrador_cod: Option<i64>,
    credor_cod: Option<i64>,
    exclude_situacoes: Option<Vec<i64>>,
    min_dias_atraso: Option<i64>,
    max_dias_atraso: Option<i64>,
    check_vps_suppression: bool,
    force_refresh: bool,
) -> Result<crate::konfiansa_fast::PortfolioResult, String> {
    require_cadence_manager(&state, &token)?;
    let opts = crate::konfiansa_fast::FetchOptions {
        cobrador: cobrador_cod.unwrap_or(crate::konfiansa_fast::COBRADOR_MARCELA),
        credor: credor_cod,
        exclude_situacoes: exclude_situacoes.unwrap_or_default(),
        min_dias_atraso,
        max_dias_atraso,
        check_vps: check_vps_suppression,
        force_refresh,
    };
    crate::konfiansa_fast::fetch_portfolio(state.db.clone(), opts).await
}

/// Abre a conexão quente com o Konfiansa antes da primeira consulta (sem ler dados).
#[tauri::command]
pub async fn konfiansa_fast_warmup(state: State<'_, AppState>, token: String) -> Result<(), String> {
    require_cadence_manager(&state, &token)?;
    tokio::task::spawn_blocking(crate::konfiansa_fast::warmup).await.map_err(|e| e.to_string())?
}

// Item #40: na sincronização de aparelhos, o ID físico lido no transporte é a única prova.
#[cfg(test)]
mod identity_by_id_sync_tests {
    use super::*;
    use crate::db::identity_by_id_tests::{dhcp_fixture, row, A2_ID, A6_ID, ADDR};
    use serde_json::json;

    fn adb(serial: &str, state: &str) -> AdbDeviceInfo {
        AdbDeviceInfo { serial: serial.into(), state: state.into(), model: String::new() }
    }

    #[test]
    fn ip_que_o_dhcp_deu_ao_2_nao_liga_o_6() {
        let db = dhcp_fixture("sync");
        let a2 = row(&db, A2_ID);
        let a6 = row(&db, A6_ID);
        let lista = vec![adb(ADDR, "device")];
        let mut ids = std::collections::HashMap::new();
        ids.insert(ADDR.to_string(), A2_ID.to_string());
        assert!(adb_local_online_by_id(&a2, &lista, &ids));
        assert!(!adb_local_online_by_id(&a6, &lista, &ids), "Aparelho 6 não fica online pelo endereço velho");
    }

    #[test]
    fn ip_porta_sem_id_lido_nao_liga_ninguem() {
        let db = dhcp_fixture("sync_unknown");
        let a6 = row(&db, A6_ID);
        let a2 = row(&db, A2_ID);
        let lista = vec![adb(ADDR, "device")];
        let ids = std::collections::HashMap::new();
        assert!(!adb_local_online_by_id(&a6, &lista, &ids));
        assert!(!adb_local_online_by_id(&a2, &lista, &ids));
        assert!(!transport_matches_device(&a6, ADDR, "device", None));
        // Só o pedido de permissão no endereço EXATO aparece como "conectando".
        assert!(transport_matches_device(&a6, ADDR, "unauthorized", None));
        assert!(!transport_matches_device(&a6, "192.168.1.63:40001", "unauthorized", None));
    }

    #[test]
    fn serial_usb_e_fisico_e_continua_valendo() {
        let db = dhcp_fixture("sync_usb");
        let a6 = row(&db, A6_ID);
        assert!(transport_matches_device(&a6, "5A323K71N", "device", None));
        assert!(transport_matches_device(&a6, "5A323K71N", "device", Some(A6_ID)));
        assert!(!transport_matches_device(&a6, "5A323K71N", "device", Some(A2_ID)));
    }

    #[test]
    fn registro_da_vps_com_outro_id_nao_casa_pelo_ip() {
        let db = dhcp_fixture("sync_vps");
        let a6 = row(&db, A6_ID);
        let live = json!({"esfera_device_id": A2_ID, "status": "online", "current_adb_address": ADDR, "ip": "192.168.1.63"});
        assert!(!device_matches_live(&a6, &live));
        assert!(device_matches_live(&row(&db, A2_ID), &live));
    }

    #[test]
    fn cabo_offline_e_wifi_do_mesmo_aparelho_ficam_ligados_no_modal() {
        let mut views = vec![
            UsbDeviceView { serial: "52005950023225a3".into(), state: "offline".into(), model: String::new(), esfera_device_id: None, same_device_as: None },
            UsbDeviceView { serial: ADDR.into(), state: "device".into(), model: String::new(), esfera_device_id: Some(A2_ID.into()), same_device_as: None },
            UsbDeviceView { serial: "5A323K71N".into(), state: "offline".into(), model: String::new(), esfera_device_id: None, same_device_as: None },
        ];
        link_same_physical(&mut views);
        assert_eq!(views[0].same_device_as.as_deref(), Some(ADDR));
        assert_eq!(views[1].same_device_as, None, "Wi-Fi com ID não aponta para cabo sem ID lido");
        assert_eq!(views[2].same_device_as, None, "Aparelho 6 não é o 2");
    }
}
