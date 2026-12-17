// ============================================================
// Esfera v3 — Motor de Disparos em Background (dispatcher.rs)
// DispatchCoordinator & MobileWorker com Delay Gaussiano C++ HPC
// ============================================================

use crate::adb_manager::AdbManager;
use crate::ai_engine::AiEngine;
use crate::db::Database;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tauri::{AppHandle, Emitter};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use tokio::task::spawn_blocking;
use tokio::sync::Mutex as AsyncMutex;
use tokio::time::{sleep, timeout, Duration};

static NETWORK_LIMITED_CAMPAIGNS: std::sync::LazyLock<Mutex<std::collections::HashSet<i32>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

/// Aparelho ocupado (ex.: instalando o agente) sai da rodada por este tempo; o contato volta para a fila.
const DEVICE_BUSY_RETRY_SECS: u64 = 15;
/// Espera máxima pela vez na rede num envio manual.
const MANUAL_GATE_WAIT_SECS: u64 = 120;

/// Ordem fixa: portão da rede → aparelho. Com o aparelho ocupado o portão é solto na hora, para a
/// rede inteira não parar esperando um aparelho só.
fn lock_device_after_gate<G>(gate: G, device_id: i32) -> Option<(G, tokio::sync::OwnedMutexGuard<()>)> {
    match device_operation_lock_for_id(device_id).try_lock_owned() {
        Ok(device) => Some((gate, device)),
        Err(_) => { drop(gate); None }
    }
}

/// Descanso do chip pendente na hora do envio: erro próprio para o laço tentar depois, sem contar falha.
fn ritmo_error(seconds: u64) -> String {
    format!("RITMO: {} s de descanso do chip", seconds)
}

fn ritmo_seconds(error: &str) -> Option<u64> {
    error.strip_prefix("RITMO:")?.split_whitespace().next()?.parse().ok()
}

/// Chip no limite por hora ou por dia: o aparelho espera, sem pausar a campanha e sem contar falha.
fn chip_limit_error(seconds: u64) -> String {
    format!("LIMITE_CHIP: {} s até o chip liberar", seconds)
}

fn chip_limit_seconds(error: &str) -> Option<u64> {
    error.strip_prefix("LIMITE_CHIP:")?.split_whitespace().next()?.parse().ok()
}

/// Aparelho com o chip em descanso ou no limite sai da rodada por até este tempo; depois o motor
/// confere de novo (um chip trocado no aparelho volta a enviar sem esperar o prazo do anterior).
const CHIP_WAIT_RECHECK_SECS: u64 = 300;
pub(crate) const TYPING_FAIL_REST_SECS: u64 = 15 * 60;
/// Tentativa que falhou sem tocar no campo da mensagem: nada foi digitado na conversa. Conta restrita
/// (o WhatsApp avisou do chip) continua contando como falha.
fn attempt_typed_nothing(error: &str, compose_touched: bool) -> bool {
    if error.starts_with("CONTA_RESTRITA:") || error.starts_with("PARCIAL:") || error.starts_with("INCERTO:") {
        return false;
    }
    error.starts_with("APARELHO:") || !compose_touched
}

/// Pausa curta quando nada foi digitado (evita laço quente sem gastar a pausa de proteção).
const NO_TYPING_PAUSE_MS: u64 = 2_000;

/// Item 223 (10/12): a pausa de proteção (60 a 180 s) só vale quando algo chegou à conversa: enviado,
/// parcial ou incerto. Barrado antes do aparelho ou falha sem digitar nada = pausa curta.
fn protection_pause_ms(outcome: &SendOutcome, reached_send: bool, nothing_typed: bool, delay_ms: u64) -> u64 {
    let typed = match outcome {
        SendOutcome::Sent => true,
        SendOutcome::SendFailed(e) if e.starts_with("PARCIAL:") || e.starts_with("INCERTO:") => true,
        _ => reached_send && !nothing_typed,
    };
    if typed { delay_ms } else { delay_ms.min(NO_TYPING_PAUSE_MS) }
}

/// Texto do registro para contato barrado antes de reservar o chip (sem telefone nem nome).
fn barred_before_send_note(campaign_name: &str, contact_id: i32, reason: &str) -> String {
    format!("Campanha \"{}\": contato #{} barrado antes do envio: {}. Nada foi digitado; conta como tentativa do contato.", campaign_name, contact_id, reason)
}

/// Falha pontual de uma digitação (o agente não concluiu, prazo esgotado, trava viu outra conversa): o número
/// já vai para outro aparelho e o freio de falhas conta a tentativa; o aparelho só espera a tela assentar.
/// Dono 02/12: falha de digitação não pausa o aparelho. Medido 02/12: 15 min por falha derrubavam a taxa.
pub(crate) const TYPING_GLITCH_REST_SECS: u64 = 60;

/// Descanso do aparelho depois de um `DIGITACAO_FAIL`: teclado, agente ou guarda indisponíveis continuam
/// 15 min (não adianta tentar antes); falha de uma digitação só, 60 s.
fn typing_fail_rest_secs(error: &str) -> u64 {
    let glitch = error.contains(AdbManager::CONVERSA_ERRADA)
        || error.contains("O agente não concluiu a digitação")
        || error.contains("prazo de confirmação esgotado");
    if glitch { TYPING_GLITCH_REST_SECS } else { TYPING_FAIL_REST_SECS }
}

/// Trava do aparelho que não é do chip (respostas não lidas, linha do aparelho, leitura do banco):
/// ele sai da fila por este tempo e tenta de novo; a campanha não pausa.
const DEVICE_TRAVA_RETRY_SECS: u64 = 60;

/// Trava que só o operador corrige (linha do aparelho no cadastro): tenta de novo a cada 10 min.
const DEVICE_SETUP_RETRY_SECS: u64 = 600;
const CHIP_CADASTRO: &str = "TRAVA: Cadastre exatamente um chip";

/// Falha ao gravar depois que a mensagem pode ter saído: o banco precisa de revisão, então pausa a
/// campanha, como a falha ao registrar o envio.
const REGISTRO_FALHOU: &str = "TRAVA: Falha ao registrar";

/// Recusa da reserva da tentativa no banco (dentro do envio): o freio de falhas vira "FREIO:" (o
/// aparelho descansa e volta sozinho); o resto (chip banido ou restrito, banco) vira "TRAVA:" do aparelho.
fn reserve_refusal(e: String) -> String {
    if e.starts_with("Freio automático") { format!("FREIO: {}", e) } else { format!("TRAVA: {}", e) }
}

/// Chip fora do envio no cadastro (banido, restrito, em pausa): a mesma regra de `reserve_attempt`.
fn chip_out_of_queue(chip: &crate::db::Chip) -> bool {
    chip.status != "livre" || chip.restricted_until.is_some()
}

/// WhatsApp do envio quando o aparelho tem algum WhatsApp banido (dono 14/12): o primeiro WhatsApp
/// instalado que não está banido. Sem banimento (ou sem ler a lista), None = o que estiver aberto.
fn whatsapp_for_send(db: &Database, device_id: i32, serial: &str) -> Option<&'static str> {
    let banned = db.banned_whatsapps(device_id);
    if banned.is_empty() { return None; }
    let installed = AdbManager::installed_whatsapps(serial);
    allowed_whatsapps(&installed, &banned).into_iter().next().map(|(p, _)| p)
}

/// WhatsApp instalados que não estão banidos.
fn allowed_whatsapps(installed: &[(&'static str, u32)], banned: &[(String, u32)]) -> Vec<(&'static str, u32)> {
    installed.iter().copied().filter(|(p, u)| !banned.iter().any(|(bp, bu)| bp == p && bu == u)).collect()
}

/// Conta restrita/banida no WhatsApp `last_send_target` do aparelho: só esse WhatsApp sai (24 h). O chip
/// (o aparelho inteiro) só sai da fila se nenhum outro WhatsApp do aparelho estiver livre. Devolve o
/// WhatsApp que continua, se houver.
fn restricted_whatsapp(db: &Database, device_id: i32, serial: &str, chip_id: i32) -> Option<String> {
    let (pkg, user) = AdbManager::last_send_target(serial).unwrap_or((AdbManager::DEFAULT_WHATSAPP_PACKAGE, 0));
    let _ = db.ban_whatsapp(device_id, pkg, user, AUTO_BAN_HOURS, "conta restrita ou banida");
    let installed = AdbManager::installed_whatsapps(serial);
    let left = allowed_whatsapps(&installed, &db.banned_whatsapps(device_id));
    match left.first() {
        Some((p, u)) => Some(if *u > 0 { format!("{} (usuário {})", p, u) } else { p.to_string() }),
        None => { let _ = db.auto_ban_chip(chip_id, AUTO_BAN_HOURS); None }
    }
}

/// Item 223 (10/12): prazo do banimento automático (tela de conta restrita); o manual não vence.
pub(crate) const AUTO_BAN_HOURS: i64 = 24;

#[cfg(test)]
thread_local! {
    /// Resposta da reconferência da tela nos testes (sem aparelho).
    static TEST_RESTRICTED_RECHECK: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

/// Reconfere na tela se o WhatsApp do aparelho ainda mostra conta restrita (ver `AdbManager::recheck_restricted_account`).
fn recheck_restricted_account(serial: &str) -> Option<bool> {
    #[cfg(test)]
    { let _ = serial; return TEST_RESTRICTED_RECHECK.with(|c| c.get()); }
    #[cfg(not(test))]
    { AdbManager::recheck_restricted_account(serial) }
}

/// Mensagem com mais partes que o teto nunca cabe numa janela: devolve o motivo para pausar.
pub(crate) fn parts_over_network_limit(parts: usize, hourly: i64, daily: i64) -> Option<String> {
    let (limit, period) = if hourly <= daily { (hourly, "por hora") } else { (daily, "por dia") };
    (parts as i64 > limit).then(|| format!(
        "A mensagem tem {} partes e o teto da rede {} é {}: aumente o teto em Configurações → Rede e ritmo ou reduza o texto",
        parts, period, limit))
}

/// Contatos em andamento por aparelho: impede dois aparelhos no mesmo contato ou telefone.
#[derive(Default)]
struct ClaimRegistry {
    contacts: std::collections::HashSet<(i32, i32)>,
    phones: std::collections::HashSet<(i32, String)>,
    completing: std::collections::HashSet<i32>,
}

static CONTACT_CLAIMS: std::sync::LazyLock<Arc<Mutex<ClaimRegistry>>> =
    std::sync::LazyLock::new(|| Arc::new(Mutex::new(ClaimRegistry::default())));

/// Reivindicação RAII de um contato: libera no Drop, inclusive em panic ou abort.
struct ContactClaim {
    registry: Arc<Mutex<ClaimRegistry>>,
    campaign_id: i32,
    contact_id: i32,
    company_id: i32,
    phone_key: String,
}

impl Drop for ContactClaim {
    fn drop(&mut self) {
        let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.contacts.remove(&(self.campaign_id, self.contact_id));
        reg.phones.remove(&(self.company_id, self.phone_key.clone()));
    }
}

/// Guarda RAII para garantir que apenas uma tarefa conclua e emita o fim da campanha.
struct CompletingGuard {
    registry: Arc<Mutex<ClaimRegistry>>,
    campaign_id: i32,
}

impl Drop for CompletingGuard {
    fn drop(&mut self) {
        let mut reg = self.registry.lock().unwrap_or_else(|e| e.into_inner());
        reg.completing.remove(&self.campaign_id);
    }
}

impl ClaimRegistry {
    /// Reivindica o primeiro contato livre da lista sob o mesmo lock.
    fn claim_first_free(
        registry: &Arc<Mutex<Self>>,
        company_id: i32,
        contacts: &[crate::db::Contact],
    ) -> Option<(crate::db::Contact, ContactClaim)> {
        let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
        for contact in contacts {
            let contact_key = (contact.campaign_id, contact.id);
            let phone_key = Database::opt_out_key(&contact.phone);
            let company_phone = (company_id, phone_key.clone());
            if !reg.contacts.contains(&contact_key) && !reg.phones.contains(&company_phone) {
                reg.contacts.insert(contact_key);
                reg.phones.insert(company_phone);
                return Some((
                    contact.clone(),
                    ContactClaim {
                        registry: registry.clone(),
                        campaign_id: contact.campaign_id,
                        contact_id: contact.id,
                        company_id,
                        phone_key,
                    },
                ));
            }
        }
        None
    }

    fn is_contact_claimed(&self, campaign_id: i32, contact_id: i32) -> bool {
        self.contacts.contains(&(campaign_id, contact_id))
    }

    fn is_free(&self, company_id: i32, contact: &crate::db::Contact) -> bool {
        !self.contacts.contains(&(contact.campaign_id, contact.id))
            && !self.phones.contains(&(company_id, Database::opt_out_key(&contact.phone)))
    }

    fn has_claimed_for_campaign(&self, campaign_id: i32) -> bool {
        self.contacts.iter().any(|&(cid, _)| cid == campaign_id)
    }
}

fn begin_campaign_completion(registry: &Arc<Mutex<ClaimRegistry>>, campaign_id: i32) -> Option<CompletingGuard> {
    let mut reg = registry.lock().unwrap_or_else(|e| e.into_inner());
    if reg.has_claimed_for_campaign(campaign_id) || !reg.completing.insert(campaign_id) {
        return None;
    }
    Some(CompletingGuard {
        registry: registry.clone(),
        campaign_id,
    })
}

/// Última campanha atendida por cada aparelho (para revezamento justo entre campanhas).
static DEVICE_LAST_CAMPAIGN: std::sync::LazyLock<Mutex<HashMap<i32, i32>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Ordem de revezamento das campanhas de um aparelho: começa na campanha seguinte à última
/// atendida, em ciclo; se a última saiu da lista, começa no primeiro id maior que ela, senão no menor.
fn rotation_order(ids: &[i32], last: Option<i32>) -> Vec<i32> {
    if ids.is_empty() {
        return Vec::new();
    }
    let mut sorted = ids.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let start = match last {
        None => 0,
        Some(prev) => sorted.iter().position(|&id| id > prev).unwrap_or(0),
    };
    sorted.rotate_left(start);
    sorted
}
static KEEPALIVE_LAST_ATTEMPT: std::sync::LazyLock<Mutex<HashMap<String, (i64, bool)>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
#[allow(dead_code)]
static SEND_DEVICE_PREPARED: std::sync::LazyLock<Mutex<HashMap<String, Instant>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static DEVICE_SEND_LOCKS: std::sync::LazyLock<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
/// Mesmo bloqueio para disparo, confirmação e instalação do agente.
fn device_lock_for_key(key: &str) -> Arc<AsyncMutex<()>> {
    let mut locks = DEVICE_SEND_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks.entry(key.to_string()).or_insert_with(|| Arc::new(AsyncMutex::new(()))).clone()
}

pub fn device_operation_lock_for_id(id: i32) -> Arc<AsyncMutex<()>> {
    device_lock_for_key(&format!("device:{}", id))
}

/// O botão manual e o provisionamento podem receber serial USB ou endereço Wi-Fi.
pub fn device_operation_lock(serial: &str) -> Result<Arc<AsyncMutex<()>>, String> {
    use rusqlite::OptionalExtension;
    let conn = rusqlite::Connection::open_with_flags(crate::get_db_path(), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(|e| format!("Não foi possível verificar o aparelho: {}",e))?;
    conn.busy_timeout(std::time::Duration::from_secs(2)).map_err(|e| e.to_string())?;
    let id: Option<i32> = conn.query_row("SELECT rowid FROM ESF_Device WHERE AdbDeviceId=?1 OR CurrentAdbAddress=?1 OR EsferaDeviceId=?1 ORDER BY CASE WHEN EsferaDeviceId=?1 THEN 0 WHEN CurrentAdbAddress=?1 THEN 1 ELSE 2 END LIMIT 1", [serial], |r| r.get(0)).optional().map_err(|e| e.to_string())?;
    Ok(match id { Some(id) => device_operation_lock_for_id(id), None => device_lock_for_key(&format!("serial:{}",serial)) })
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentUpdateStatus {
    pub device_id: String,
    pub company_id: i32,
    pub version_code: Option<u32>,
    pub version_name: String,
    pub expected_code: u32,
    pub status: String,
    pub detail: String,
}
#[derive(Default)]
struct AgentMonitorState {
    statuses: HashMap<String, AgentUpdateStatus>,
    last_check: HashMap<String, Instant>,
    inflight: std::collections::HashSet<String>,
    online: std::collections::HashSet<String>,
    last_logged: HashMap<String, String>,
}
static AGENT_MONITOR: std::sync::LazyLock<Mutex<AgentMonitorState>> = std::sync::LazyLock::new(|| Mutex::new(AgentMonitorState::default()));

pub fn agent_update_statuses(company: i32) -> Vec<AgentUpdateStatus> {
    AGENT_MONITOR.lock().map(|m| m.statuses.values().filter(|s| s.company_id == company).cloned().collect()).unwrap_or_default()
}

/// Pede ao vigia do agente uma nova verificação do aparelho na próxima volta (após atualização manual).
pub fn agent_monitor_recheck(company_id: i32, device_key: &str) {
    if let Ok(mut state) = AGENT_MONITOR.lock() { state.last_check.remove(&format!("{}|{}", company_id, device_key)); }
}

fn update_agent_status(db: &Database, key: &str, status: AgentUpdateStatus, audit: bool) {
    let mut log = None;
    if let Ok(mut state) = AGENT_MONITOR.lock() {
        if audit {
            let fingerprint = format!("{}:{}:{}", status.status, status.version_code.unwrap_or(0), status.detail);
            if state.last_logged.get(key) != Some(&fingerprint) {
                state.last_logged.insert(key.to_string(), fingerprint);
                log = Some(format!("Aparelho {}: {}",status.device_id,status.detail));
            }
        }
        state.statuses.insert(key.to_string(), status.clone());
    }
    if let Some(message)=log { db.queue_add_log(status.company_id, if status.status=="error" {"error"} else {"info"}, "Agente Android", &message); }
}

/// Contatos temporários já salvos na agenda de cada aparelho ("serial|digitos").
static TEMP_CONTACTS: std::sync::LazyLock<Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

// ============================================================
// Contatos temporários da campanha
// Cada disparo salva os contatos na agenda do aparelho (conta isolada "esfera_temp",
// que não mistura com os contatos do operador) para o WhatsApp achar a conversa pela
// busca interna. Ao concluir ou parar a campanha, eles são apagados.
// ============================================================

/// Uma importação de "SAIR" por vez (o laço de 30 s e as checagens antes do envio não se atropelam).
static OPT_OUT_IMPORT_LOCKS: std::sync::LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static DEVICE_UNAVAILABLE_UNTIL: std::sync::LazyLock<Mutex<HashMap<String, Instant>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Por quanto tempo um aparelho que falhou com um número deixa esse número para os outros.
/// 03/12: antes o aparelho inteiro ficava 120 s parado com fila pendente só para outro pegar o número.
pub(crate) const DEVICE_MISS_SKIP_SECS: u64 = 30 * 60;

/// Contatos que cada aparelho deixa para os outros: (aparelho) -> (campanha, contato) -> quando falhou.
static DEVICE_MISSES: std::sync::LazyLock<Mutex<HashMap<i32, HashMap<(i32, i32), Instant>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Falhas seguidas sem digitar nada, por aparelho. Fora do freio do chip (dono 03/12), mas um aparelho
/// que só falha não pode queimar a fila: na 3ª seguida ele sai 5 min.
static DEVICE_DRY_FAILS: std::sync::LazyLock<Mutex<HashMap<i32, u32>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
const DRY_FAILS_LIMIT: u32 = 3;
const DRY_FAILS_REST_SECS: u64 = 300;

/// Conta (ou zera) as falhas seguidas sem digitar; devolve true quando o aparelho deve sair da vez.
fn note_dry_attempt(device_id: i32, typed_nothing_failure: bool) -> bool {
    let mut fails = DEVICE_DRY_FAILS.lock().unwrap_or_else(|e| e.into_inner());
    if !typed_nothing_failure {
        fails.remove(&device_id);
        return false;
    }
    let n = fails.entry(device_id).or_insert(0);
    *n += 1;
    if *n >= DRY_FAILS_LIMIT { fails.remove(&device_id); true } else { false }
}

/// Item 223 (10/12): como `note_dry_attempt`, mas a conversa que não abriu (falha do número) não conta
/// nem zera as falhas seguidas do aparelho.
fn note_dry_failure(device_id: i32, typed_nothing: bool, error: Option<&str>) -> bool {
    if error.is_some_and(number_side_miss) { return false; }
    note_dry_attempt(device_id, typed_nothing)
}

/// Próximo número que este aparelho provavelmente vai pegar: o primeiro pendente livre que ele não
/// falhou há pouco. Só para adiantar a agenda; a reivindicação de verdade acontece no turno seguinte.
fn next_contact_phone_for(db: &Database, campaign_id: i32, company_id: i32, device_id: i32) -> Option<String> {
    let mut pending = db.try_get_pending_contacts(campaign_id, 16).ok()?;
    skip_device_misses(device_id, &mut pending);
    let reg = CONTACT_CLAIMS.lock().unwrap_or_else(|e| e.into_inner());
    pending.into_iter().find(|c| reg.is_free(company_id, c)).map(|c| c.phone)
}

fn note_device_miss(device_id: i32, campaign_id: i32, contact_id: i32) {
    let mut misses = DEVICE_MISSES.lock().unwrap_or_else(|e| e.into_inner());
    let mine = misses.entry(device_id).or_default();
    mine.retain(|_, at| at.elapsed() < Duration::from_secs(DEVICE_MISS_SKIP_SECS));
    mine.insert((campaign_id, contact_id), Instant::now());
}

/// Tira da lista os contatos que este aparelho já falhou há pouco: ele pega o próximo na hora e o
/// número fica para outro aparelho (ordem do dono, 27/11).
fn skip_device_misses(device_id: i32, contacts: &mut Vec<crate::db::Contact>) {
    let misses = DEVICE_MISSES.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(mine) = misses.get(&device_id) {
        contacts.retain(|c| mine.get(&(c.campaign_id, c.id))
            .map_or(true, |at| at.elapsed() >= Duration::from_secs(DEVICE_MISS_SKIP_SECS)));
    }
}

/// Erros do próprio aparelho antes de qualquer envio: número fora da busca, conversa que não abriu,
/// campo não achado ou texto que não confere. O contato vai para outro aparelho.
fn device_side_miss(error: &str) -> bool {
    const SINAIS: [&str; 5] = [
        "não abriu",
        "Nenhum campo de texto focado",
        "O texto no campo não confere",
        "O botão Enviar não respondeu",
        "Novo contato",
    ];
    !error.starts_with("PARCIAL:") && !error.starts_with("INCERTO:") && SINAIS.iter().any(|s| error.contains(s))
}

/// Motivo gravado na tentativa quando a conversa com o número não abre (busca sem o número,
/// toque no resultado sem abrir, aviso de número sem WhatsApp não lido).
pub(crate) const CONVERSA_NAO_ABRIU: &str = "conversa_nao_abriu";
/// Dono (03/12): com a conversa sem abrir em tantos aparelhos saudáveis diferentes, o número sai
/// da fila como inválido (lista "não disparar") e para de queimar tentativas. Item 223 (10/12): 2 aparelhos.
pub(crate) const NUMBER_MISS_DEVICES: i64 = 2;

/// A falha é do número, não do aparelho: a conversa não abriu. Alerta de rede lenta é do aparelho.
fn number_side_miss(error: &str) -> bool {
    !error.starts_with("PARCIAL:") && !error.starts_with("INCERTO:") && !error.starts_with("APARELHO:")
        && error.contains("não abriu") && !error.contains("rede lenta")
}

/// Tira o aparelho da rodada por alguns segundos; o contato continua pendente para outro aparelho.
fn mark_device_unavailable(serial: &str, seconds: u64) {
    mark_device_unavailable_for(serial, seconds, "espera do aparelho");
}

/// Como `mark_device_unavailable`, anotando o motivo para a métrica de ociosidade do painel.
fn mark_device_unavailable_for(serial: &str, seconds: u64, reason: &'static str) {
    if let Ok(mut unavailable) = DEVICE_UNAVAILABLE_UNTIL.lock() {
        unavailable.insert(serial.to_string(), Instant::now() + std::time::Duration::from_secs(seconds));
    }
    if let Ok(mut reasons) = DEVICE_UNAVAILABLE_REASON.lock() { reasons.insert(serial.to_string(), reason); }
}

static DEVICE_UNAVAILABLE_REASON: std::sync::LazyLock<Mutex<HashMap<String, &'static str>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

// ---------- Ocupação dos aparelhos (dono 03/12: meta é todo aparelho saudável enviando) ----------

/// O que cada aparelho está fazendo agora (por serial): "enviando" ou "pausa de proteção".
static DEVICE_ACTIVITY: std::sync::LazyLock<Mutex<HashMap<String, &'static str>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Segundos do dia por aparelho e situação (enviando, pausa de proteção ou motivo da ociosidade), com
/// campanha rodando. Zera na virada do dia local.
#[derive(Default)]
struct OccupancyLedger {
    day: String,
    last_tick: Option<Instant>,
    seconds: HashMap<String, HashMap<String, u64>>,
    now: HashMap<String, (String, bool)>,
}

static OCCUPANCY: std::sync::LazyLock<Mutex<OccupancyLedger>> =
    std::sync::LazyLock::new(|| Mutex::new(OccupancyLedger::default()));

fn set_device_activity(serial: &str, activity: Option<&'static str>) {
    if let Ok(mut m) = DEVICE_ACTIVITY.lock() {
        match activity { Some(a) => { m.insert(serial.to_string(), a); } None => { m.remove(serial); } }
    }
}

/// Situação de um aparelho da campanha agora e se ele conta como saudável (pode enviar quando chegar a vez).
fn device_situation(serial: &str, online: bool, typing_block: Option<&str>, now: Instant) -> (String, bool) {
    if !online { return ("desconectado".into(), false); }
    if let Some(reason) = typing_block { return (format!("teclado/agente: {}", reason), false); }
    if let Some(a) = DEVICE_ACTIVITY.lock().ok().and_then(|m| m.get(serial).copied()) { return (a.to_string(), true); }
    let waiting = DEVICE_UNAVAILABLE_UNTIL.lock().ok().and_then(|m| m.get(serial).copied()).filter(|t| *t > now);
    if waiting.is_some() {
        let reason = DEVICE_UNAVAILABLE_REASON.lock().ok().and_then(|m| m.get(serial).copied()).unwrap_or("espera do aparelho");
        // Tela bloqueada, chip fora e freio não são "saudável"; as esperas curtas são.
        let healthy = !matches!(reason, "tela bloqueada" | "chip fora da fila" | "freio de falhas" | "falhas antes de digitar" | "restrição do WhatsApp");
        return (reason.to_string(), healthy);
    }
    ("ocioso sem motivo".into(), true)
}

/// Soma o tempo desde a última conferência na situação de cada aparelho (chamado pelo laço do disparo).
fn tick_occupancy(situations: Vec<(String, String, bool)>, today: &str, now: Instant) {
    let mut ledger = OCCUPANCY.lock().unwrap_or_else(|e| e.into_inner());
    if ledger.day != today { *ledger = OccupancyLedger { day: today.to_string(), ..Default::default() }; }
    let elapsed = ledger.last_tick.map(|t| now.duration_since(t).as_secs().min(30)).unwrap_or(0);
    ledger.last_tick = Some(now);
    ledger.now.clear();
    for (name, situation, healthy) in situations {
        *ledger.seconds.entry(name.clone()).or_default().entry(situation.clone()).or_default() += elapsed;
        ledger.now.insert(name, (situation, healthy));
    }
}

/// Retrato para o painel: quem está enviando agora, quantos saudáveis e minutos do dia por situação.
#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DispatchOccupancy {
    pub sending_now: usize,
    pub healthy_now: usize,
    pub devices: Vec<DeviceOccupancy>,
}

#[derive(Debug, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct DeviceOccupancy {
    pub device: String,
    pub situation: String,
    pub healthy: bool,
    pub minutes: Vec<(String, f64)>,
}

pub fn dispatch_occupancy() -> DispatchOccupancy {
    let ledger = OCCUPANCY.lock().unwrap_or_else(|e| e.into_inner());
    let mut devices: Vec<DeviceOccupancy> = ledger.now.iter().map(|(name, (situation, healthy))| {
        let mut minutes: Vec<(String, f64)> = ledger.seconds.get(name).map(|m| m.iter()
            .map(|(k, v)| (k.clone(), (*v as f64 / 6.0).round() / 10.0)).collect()).unwrap_or_default();
        minutes.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        DeviceOccupancy { device: name.clone(), situation: situation.clone(), healthy: *healthy, minutes }
    }).collect();
    devices.sort_by(|a, b| a.device.cmp(&b.device));
    DispatchOccupancy {
        sending_now: devices.iter().filter(|d| d.situation == "enviando").count(),
        healthy_now: devices.iter().filter(|d| d.healthy).count(),
        devices,
    }
}

// ---------- Tela antes da vez (dono 03/12: recuperar o aparelho que para) ----------

/// Aparelhos cuja última tentativa parou na tela bloqueada: antes da vez, a tela é conferida (e
/// acordada) sem gastar contato; avisa uma vez por episódio no painel.
static SCREEN_SUSPECT: std::sync::LazyLock<Mutex<HashMap<String, bool>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
const SCREEN_RECHECK_SECS: u64 = 30;

fn mark_screen_suspect(serial: &str) {
    if let Ok(mut m) = SCREEN_SUSPECT.lock() { m.entry(serial.to_string()).or_insert(false); }
}

/// Confere a tela de quem estava bloqueado. `true` = pode seguir para a vez agora.
fn screen_gate(db: &Database, device: &crate::db::Device, serial: &str) -> bool {
    let suspect = SCREEN_SUSPECT.lock().ok().and_then(|m| m.get(serial).copied());
    let Some(notified) = suspect else { return true; };
    match AdbManager::prepare_screen_for_dispatch(serial) {
        Ok(()) => {
            if let Ok(mut m) = SCREEN_SUSPECT.lock() { m.remove(serial); }
            note_dry_attempt(device.id, false);
            if notified {
                db.queue_add_log(device.company_id, "info", "Disparador", &format!("Aparelho {} desbloqueado: voltou ao disparo.", device.name));
            }
            true
        }
        Err(reason) => {
            mark_device_unavailable_for(serial, SCREEN_RECHECK_SECS, "tela bloqueada");
            if !notified {
                db.queue_add_log(device.company_id, "warning", "Disparador", &format!(
                    "Aparelho {} com a tela bloqueada ({}): desbloqueie o celular para ele voltar ao disparo. O número dele vai para outro aparelho.",
                    device.name, reason));
                if let Ok(mut m) = SCREEN_SUSPECT.lock() { m.insert(serial.to_string(), true); }
            }
            false
        }
    }
}

/// Como `mark_device_unavailable`, mas nunca encurta uma espera maior já marcada (03/12: o "APARELHO:"
/// de 60 s apagava os 5 min das falhas seguidas sem digitar e o Ap7 voltava a cada ~1 min).
fn extend_device_unavailable(serial: &str, seconds: u64) {
    if let Ok(mut unavailable) = DEVICE_UNAVAILABLE_UNTIL.lock() {
        let until = Instant::now() + std::time::Duration::from_secs(seconds);
        let slot = unavailable.entry(serial.to_string()).or_insert(until);
        if *slot < until { *slot = until; }
    }
}

fn opt_out_device_lock(serial: &str) -> Arc<Mutex<()>> {
    let mut locks = OPT_OUT_IMPORT_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    locks.entry(serial.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
}

/// Importa os pedidos de descadastro gravados pelo agente em cada aparelho online.
pub fn import_opt_out_requests(db: &Database) {
    for dev in db.get_all_devices().into_iter().filter(|d| d.status == "online") {
        let serial = dev.current_adb_address.clone().filter(|a| !a.trim().is_empty()).unwrap_or(dev.serial.clone());
        sync_opt_out_from_device(db, &serial, dev.company_id);
    }
    let token = crate::config::vexor_token();
    if !token.trim().is_empty() { let _ = flush_device_outbox_at(db, token.trim(), "http://127.0.0.1:4000/esfera/device-messages"); }
}

/// Importa os "SAIR" de um aparelho. O arquivo é movido para `.reading` antes de ler (linhas novas
/// caem num arquivo novo) e só é apagado depois que todas as linhas foram gravadas no banco. Se a
/// conexão cair no meio, o `.reading` fica e é lido de novo na próxima vez (o registro não duplica).
pub fn import_opt_out_from_device(db: &Database, serial: &str, company_id: i32) -> bool {
    let lock = opt_out_device_lock(serial);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    read_device_opt_out(db, serial, company_id).is_ok()
}

/// A sincronização HTTP ocorre fora do bloqueio usado pela verificação anterior a cada envio.
fn sync_opt_out_from_device(db: &Database, serial: &str, company_id: i32) {
    let lock = opt_out_device_lock(serial);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    let _ = read_device_opt_out(db, serial, company_id);
}

/// Aparelho da empresa pelo serial de agora (ID do ADB, ID do Esfera ou endereço ADB atual): os
/// mesmos campos com que o banco acha o aparelho de uma resposta.
fn device_for_serial(db: &Database, serial: &str, company: i32) -> Option<crate::db::Device> {
    // Item #40: endereço ADB ATUAL (só um cadastro o tem) antes do AdbDeviceId legado "ip:porta".
    let devices: Vec<crate::db::Device> = db.get_all_devices().into_iter().filter(|d| d.company_id == company).collect();
    devices.iter().find(|d| d.esfera_device_id.as_deref() == Some(serial))
        .or_else(|| devices.iter().find(|d| d.current_adb_address.as_deref() == Some(serial)))
        .or_else(|| devices.iter().find(|d| d.serial == serial))
        .cloned()
}

fn stable_device_serial(db: &Database, serial: &str, company: i32) -> String {
    device_for_serial(db, serial, company)
        .map(|d| d.esfera_device_id.filter(|s| !s.trim().is_empty()).unwrap_or(d.serial)).unwrap_or_else(|| serial.to_string())
}

fn persist_device_batch(db: &Database, serial: &str, company: i32, lines: &str) -> Result<(), String> {
    import_device_opt_out(db, serial, company, lines, "")
}

/// Registra o lote em leitura (`older`, o `.reading`) e o arquivo novo (`newer`, o `.jsonl`) e
/// enfileira só o lote em leitura: o arquivo novo pode estar sendo escrito.
fn import_device_opt_out(db: &Database, serial: &str, company: i32, older: &str, newer: &str) -> Result<(), String> {
    // O lote antigo primeiro: as linhas seguem a ordem em que chegaram ao aparelho. As falhas
    // continuam como antes: arquivo novo antes do lote, e o lote só é enfileirado se tudo gravou.
    let older_saved = process_opt_out_jsonl(db, serial, company, older, None);
    if !process_opt_out_jsonl(db, serial, company, newer, None) { return Err("Não foi possível registrar os pedidos de descadastro".into()); }
    if !older_saved { return Err("Não foi possível registrar as respostas".into()); }
    db.enqueue_device_batch(company, &stable_device_serial(db, serial, company), older)
}

fn flush_device_outbox_at(db: &Database, token: &str, endpoint: &str) -> bool {
    if token.trim().is_empty() { return false; }
    let pending = match db.pending_device_messages() { Ok(v) => v, Err(_) => return false };
    let mut all_sent = true;
    for (id, company, serial, line) in pending {
        if !forward_device_messages_at(db, &serial, company, &line, token, endpoint) { let _ = db.defer_device_message(&id); all_sent = false; continue; }
        if db.acknowledge_device_message(&id).is_err() { all_sent = false; }
    }
    all_sent
}

fn read_device_opt_out(db: &Database, serial: &str, company_id: i32) -> Result<String, String> {
    let listener = AdbManager::execute_shell(serial, "settings get secure enabled_notification_listeners", 6)
        .map(|s| s.contains("com.esfera.agent/com.esfera.agent.EsferaOptOutNotificationListener"))
        .unwrap_or(false);
    db.set_reply_capture(company_id, serial, listener)?;
    let out = AdbManager::execute_shell(serial,
        "if [ ! -s /sdcard/esfera_optout.reading ] && [ -s /sdcard/esfera_optout.jsonl ]; then mv /sdcard/esfera_optout.jsonl /sdcard/esfera_optout.reading; fi; if [ -f /sdcard/esfera_optout.reading ]; then cat /sdcard/esfera_optout.reading; fi", 6)?;
    let newer = AdbManager::execute_shell(serial, "if [ -f /sdcard/esfera_optout.jsonl ]; then cat /sdcard/esfera_optout.jsonl; fi", 6)?;
    // O arquivo novo pode estar sendo escrito: ele ainda não é removido nem enfileirado.
    import_device_opt_out(db, serial, company_id, &out, &newer)?;
    if !out.trim().is_empty() {
        let current = AdbManager::execute_shell(serial, "if [ -f /sdcard/esfera_optout.reading ]; then cat /sdcard/esfera_optout.reading; fi", 6)?;
        if current == out { AdbManager::execute_shell(serial, "rm -f /sdcard/esfera_optout.reading", 4)?; }
    }
    Ok(out)
}

/// Texto aprovado, mantido íntegro para revisões que chegam depois pelo endpoint do Esfera.
pub const OPT_OUT_CONFIRMATION_TEXT: &str = "Pronto, seu número foi retirado das nossas mensagens automáticas. Você não receberá mais avisos por este canal, conforme o seu direito de oposição previsto na LGPD (Lei 13.709/2018, art. 18) e as regras de cobrança do Código de Defesa do Consumidor.\nEste pedido não altera e não reconhece nenhum débito.";

fn forward_device_messages_at(db: &Database, serial: &str, company: i32, lines: &str, token: &str, endpoint: &str) -> bool {
    use sha2::{Digest, Sha256};
    let client = match reqwest::blocking::Client::builder().timeout(std::time::Duration::from_secs(10)).build() { Ok(c) => c, Err(_) => return false };
    let stable_serial = db.get_all_devices().into_iter().find(|d| d.company_id == company && (d.serial == serial || d.current_adb_address.as_deref() == Some(serial) || d.esfera_device_id.as_deref() == Some(serial))).map(|d| d.esfera_device_id.filter(|s| !s.trim().is_empty()).unwrap_or(d.serial)).unwrap_or_else(|| serial.to_string());
    let device: String = stable_serial.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-')).take(64).collect();
    let device = if device.is_empty() { "celular" } else { &device };
    for line in lines.lines().filter(|l| l.trim().starts_with('{')) {
        let v: serde_json::Value = match serde_json::from_str(line) { Ok(v) => v, Err(_) => return false };
        let title = v.get("title").and_then(|v| v.as_str()).unwrap_or("");
        let text = v.get("text").and_then(|v| v.as_str()).unwrap_or("");
        let phone = AdbManager::extract_phone_digits(title);
        if phone.len() < 10 {
            if local_opt_out(text) && db.add_opt_out_review(company,title,text,serial).is_err() { return false; }
            // Sem remetente identificável não existe ACK remoto: conserva a linha na fila.
            return false;
        }
        let id = hex::encode(Sha256::digest(format!("{}|{}",device,line).as_bytes()));
        let event = format!("device:{}:{}",device,id);
        let valid_phone = Database::validate_opt_out_phone(&phone).is_ok();
        if valid_phone && db.remember_device_inbound(&event,company,&phone,&stable_serial,OPT_OUT_CONFIRMATION_TEXT).is_err() { return false; }
        use chrono::TimeZone;
        let received_at = v.get("ts").and_then(|x| x.as_i64()).and_then(|ms| chrono::Utc.timestamp_millis_opt(ms).single()).map(|t| t.to_rfc3339());
        let mut message = serde_json::json!({"id":id,"from":phone,"text":text,"device":device});
        if let Some(t) = received_at { message["receivedAt"] = t.into(); }
        let body = serde_json::json!({"messages":[message]});
        let response = match client.post(endpoint)
            .bearer_auth(token.trim()).header("X-Esfera-Company",company.to_string()).json(&body).send() {
            Ok(r) if r.status().is_success() => r, _ => return false,
        };
        let result: serde_json::Value = match response.json() { Ok(v) => v, Err(_) => return false };
        let item = match result.get("results").and_then(|v| v.as_array()).and_then(|a| a.iter().find(|r| r.get("id").and_then(|x|x.as_str()) == Some(id.as_str()))) { Some(v) => v, None => return false };
        match item.get("decision").and_then(|v| v.as_str()) {
            Some("OPT_OUT") => {
                if item.get("confirmationText").and_then(|v|v.as_str()) != Some(OPT_OUT_CONFIRMATION_TEXT) { return false; }
                if valid_phone {
                    match db.record_opt_out_event(&event,company,&phone,"celular","Pedido pelo WhatsApp","") {
                        Ok(outcome) if outcome.same_company && outcome.phone_key == Database::opt_out_key(&phone) => (),
                        _ => return false,
                    }
                } else if db.add_opt_out_review(company,title,text,&stable_serial).is_err() { return false; }
            }
            Some("REVIEW") | Some("NONE") => (),
            _ => return false,
        }
    }
    true
}

/// Classificação local conservadora para proteger o descadastro sem depender da rede.
pub(crate) fn local_opt_out(text: &str) -> bool {
    let mut normalized = String::new();
    for c in text.to_lowercase().chars() {
        let c = match c {
            'á'|'à'|'â'|'ã'|'ä' => 'a', 'é'|'è'|'ê'|'ë' => 'e',
            'í'|'ì'|'î'|'ï' => 'i', 'ó'|'ò'|'ô'|'õ'|'ö' => 'o',
            'ú'|'ù'|'û'|'ü' => 'u', 'ç' => 'c', _ => c,
        };
        if c.is_alphanumeric() { normalized.push(c); } else { normalized.push(' '); }
    }
    let words: Vec<&str> = normalized.split_whitespace().collect();
    if words.is_empty() { return false; }
    // Reconhece pedidos claros mesmo em frases longas, sem tratar perguntas comuns como SAIR.
    if words.contains(&"sair") { return true; }
    let joined = words.join(" ");
    if ["retirem meu numero", "retirem meu contato", "retire meu numero", "retire meu contato", "parem de mandar mensagem", "parem de enviar mensagem", "nao quero mais receber"].iter().any(|p| joined.contains(p)) { return true; }
    if words.len() > 8 { return false; }
    let phrase = words.join(" ");
    let phrases = ["sair", "parar", "pare", "stop", "cancelar", "descadastrar", "nao quero mais receber", "remover meu numero",
        "quero sair", "quero parar", "pode parar", "pare de enviar", "pare de mandar", "parar de enviar", "parar de mandar",
        "nao envie mais", "nao mande mais", "nao me envie mais mensagens", "nao quero receber", "nao quero receber mensagens",
        "nao quero mais receber mensagens", "nao quero mais mensagens", "cancelar mensagens", "cancelar envio", "quero cancelar",
        "quero me descadastrar", "me descadastrar", "me descadastre", "descadastre meu numero", "remova meu numero",
        "excluir meu numero", "exclua meu numero", "retirar meu numero", "retire meu numero", "remover numero", "remova meu contato",
        "cancela", "descadastra", "remover", "remove", "me tira dessa lista", "me tire dessa lista", "me tira da lista", "me tire da lista",
        "tira meu numero", "tire meu numero", "nao quero mais", "nao quero", "nao tenho interesse", "sem interesse", "sair por favor",
        "por favor sair", "quero sair da lista", "sair da lista", "me remove", "me remova", "me exclua",
        "nao quero mais receber essas mensagens", "pare de me mandar mensagem", "parem de mandar", "parem de enviar",
        "pode tirar meu numero", "quero sair dessa lista", "sair dessa lista"];
    if phrases.contains(&phrase.as_str()) || phrase.starts_with("sair ") { return true; }
    if words.len() != 1 { return false; }
    let mut collapsed = String::new();
    for c in phrase.chars() { if !collapsed.ends_with(c) { collapsed.push(c); } }
    if collapsed == "sair" { return true; }
    if !collapsed.starts_with('s') || collapsed.len() < 3 || collapsed.len() > 8 { return false; }
    let a: Vec<char> = collapsed.chars().collect(); let b: Vec<char> = "sair".chars().collect();
    let mut d = vec![vec![0usize; b.len()+1]; a.len()+1];
    for i in 0..=a.len() { d[i][0]=i; }
    for j in 0..=b.len() { d[0][j]=j; }
    for i in 1..=a.len() { for j in 1..=b.len() {
        d[i][j] = (d[i-1][j]+1).min(d[i][j-1]+1).min(d[i-1][j-1]+usize::from(a[i-1]!=b[j-1]));
        if i>1 && j>1 && a[i-1]==b[j-2] && a[i-2]==b[j-1] { d[i][j]=d[i][j].min(d[i-2][j-2]+1); }
    }}
    d[a.len()][b.len()] <= 1
}

/// Número do dono da conta (campo `self` do agente) para `record_wa_identity`: só os dígitos antes
/// de ':' ou '@' ("5547999254497:12@s.whatsapp.net" → "5547999254497"). JID que não é de telefone
/// (LID, grupo) e o que não tiver de 10 a 15 dígitos ficam de fora.
fn owner_number_digits(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.split_once('@').is_some_and(|(_, domain)| domain != "s.whatsapp.net") { return None; }
    let digits: String = raw.split([':', '@']).next().unwrap_or("").chars().filter(char::is_ascii_digit).collect();
    (10..=15).contains(&digits.len()).then_some(digits)
}

/// Processa linhas JSONL de descadastro vindas do agente Android.
/// Quando o remetente não tem número identificável, grava na tabela `ESF_OptOutReview` do banco;
/// mantém a gravação no arquivo `descadastro_revisar.jsonl` apenas como reserva se o banco falhar.
pub fn process_opt_out_jsonl(
    db: &Database,
    serial: &str,
    company_id: i32,
    out: &str,
    fallback_file: Option<&std::path::Path>,
) -> bool {
    let mut all_saved = true;
    let stable = stable_device_serial(db, serial, company_id);
    // O número de cada WhatsApp fica no aparelho (`ESF_Device.rowid`), achado pelo serial de agora.
    let device_id = device_for_serial(db, serial, company_id).map(|d| d.id);
    for line in out.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let v: serde_json::Value = match serde_json::from_str::<serde_json::Value>(line.trim()) {
            Ok(v) if v.is_object() => v,
            _ => { all_saved = false; continue; },
        };
        let title = v.get("title").and_then(|t| t.as_str()).unwrap_or("");
        let text = v.get("text").and_then(|t| t.as_str()).unwrap_or("");
        // WhatsApp que recebeu e tipo da mensagem. Linha do agente antigo (sem esses campos) vale
        // como o WhatsApp normal do usuário principal, em texto.
        let field = |name: &str| v.get(name).and_then(|f| f.as_str()).map(str::trim).filter(|f| !f.is_empty());
        let pkg = field("pkg").unwrap_or(AdbManager::DEFAULT_WHATSAPP_PACKAGE);
        let user = v.get("user").and_then(|u| u.as_u64()).and_then(|u| u32::try_from(u).ok()).unwrap_or(0);
        let kind = field("kind").unwrap_or("text");
        // Guarda localmente cada resposta identificável, independente do VEXOR.
        let phone = AdbManager::extract_phone_digits(title);
        if phone.len() >= 10 {
            use sha2::{Digest, Sha256};
            use chrono::TimeZone;
            if let Some(when) = v.get("ts").and_then(|t| t.as_i64()).and_then(|ms| chrono::Utc.timestamp_millis_opt(ms).single()) {
                // O id continua o hash da linha inteira: a linha antiga mantém o id de antes.
                let id = hex::encode(Sha256::digest(format!("{}|{}|{}", company_id, stable, line.trim()).as_bytes()));
                if db.remember_reply_from(&id, company_id, serial, &phone, &when.format("%Y-%m-%d %H:%M:%S").to_string(), text, pkg, user, kind).is_err() { all_saved = false; }
            }
        }
        // Número do próprio WhatsApp que recebeu, quando a notificação mostra o dono da conta (só dos
        // WhatsApp do disparo). Falha aqui vai só para o log: não trava a importação nem o envio.
        let owner = field("self").and_then(owner_number_digits).filter(|_| AdbManager::WHATSAPP_PACKAGES.contains(&pkg));
        if let (Some(device_id), Some(owner)) = (device_id, owner) {
            // Vale a hora da notificação (campo ts), não a da importação; sem ts, a de agora.
            use chrono::TimeZone;
            let seen = v.get("ts").and_then(|t| t.as_i64()).and_then(|ms| chrono::Utc.timestamp_millis_opt(ms).single()).unwrap_or_else(chrono::Utc::now);
            if let Err(e) = db.record_wa_identity_at(device_id, pkg, user, &owner, "notificacao", seen) {
                eprintln!("[RESPOSTAS] Número do {} (usuário {}) em {} não gravado: {}", pkg, user, serial, e);
            }
        }
        if !local_opt_out(text) { continue; }
        // O remetente vem no título: número sem contato salvo ou o contato temporário "Esfera <número>".
        let digits = AdbManager::extract_phone_digits(title);
        // Sem número brasileiro válido (ausente, estrangeiro ou título com dígitos demais) vai para
        // revisão: o pedido não se perde e a linha não trava a importação do aparelho.
        if digits.len() < 10 || Database::validate_opt_out_phone(&digits).is_err() {
            // Grava no banco para revisão na interface; usa o arquivo JSONL só como reserva se o banco falhar.
            match db.add_opt_out_review(company_id, title, text, serial) {
                Ok(_) => {
                    eprintln!(
                        "[DESCADASTRO] Pedido sem número brasileiro identificável (título '{}', aparelho '{}'); gravado no banco para revisão.",
                        title, serial
                    );
                }
                Err(e) => {
                    all_saved = false;
                    let target_path = match fallback_file {
                        Some(p) => p.to_path_buf(),
                        None => {
                            let dir = std::env::var_os("LOCALAPPDATA")
                                .map(std::path::PathBuf::from)
                                .unwrap_or_else(std::env::temp_dir)
                                .join("esfera_v3");
                            let _ = std::fs::create_dir_all(&dir);
                            dir.join("descadastro_revisar.jsonl")
                        }
                    };
                    if let Some(parent) = target_path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&target_path) {
                        use std::io::Write;
                        let _ = writeln!(f, "{}", line.trim());
                    } else {
                        all_saved = false;
                    }
                    eprintln!(
                        "[DESCADASTRO] Falha ao gravar revisão no banco ({}); salvo em {:?} como reserva.",
                        e, target_path
                    );
                }
            }
            continue;
        }
        let reason = format!("Respondeu \"{}\" no WhatsApp", text.chars().take(40).collect::<String>());
        match db.add_opt_out(company_id, &digits, &reason) {
            Ok(()) => {
                let n = db.suppress_pending_for_opt_out(company_id, &digits);
                println!("[DESCADASTRO] {} descadastrado automaticamente ({} envio(s) pendente(s) cancelado(s)).", digits, n);
            }
            Err(e) => {
                all_saved = false;
                eprintln!("[DESCADASTRO] Falha ao registrar {}: {}", digits, e);
            }
        }
    }
    all_saved
}

fn confirmation_allowed(within_window: bool, device_busy: bool) -> bool {
    within_window && !device_busy
}

/// Checagem antes de cada parte (e antes de tocar em Enviar). Descadastro e horário (`allowed`)
/// valem sempre; a campanha rodando só na 1ª chamada, antes de qualquer parte ser digitada:
/// pausar não corta a mensagem que já começou, a pausa vale a partir do próximo contato.
fn check_before_parts<'a>(campaign_running: impl Fn() -> bool + 'a, allowed: impl Fn() -> bool + 'a) -> impl Fn() -> bool + 'a {
    let first = std::cell::Cell::new(true);
    move || (!first.replace(false) || campaign_running()) && allowed()
}

/// Conferência do último instante, depois da espera pelo aparelho e pelo chip e antes da 1ª parte: a
/// campanha continua rodando. `from_ai`: o texto pronto veio da IA. Err começa com "PARADA:" (nada saiu,
/// o contato volta para a fila sem contar falha).
fn may_start_typing(db: &Database, campaign_id: i32, from_ai: bool) -> Result<(), String> {
    if !db.get_running_campaigns().map(|l| l.iter().any(|c| c.id == campaign_id)).unwrap_or(false) {
        return Err("PARADA: campanha não está mais rodando".into());
    }
    // Botão "Só enviar com texto gerado pela IA" ligado durante a espera: sem conseguir ler, segura.
    if !from_ai && db.campaign_requires_ai(campaign_id).unwrap_or(true) {
        return Err("PARADA: a campanha passou a exigir texto gerado pela IA".into());
    }
    Ok(())
}

/// Grava na tentativa por qual WhatsApp (pacote e usuário Android) o envio saiu ou tentou sair: o
/// que `send_whatsapp_parts` escolheu. Falha aqui vai só para o log: nunca muda o resultado do envio
/// nem o status do contato.
fn record_send_source(db: &Database, attempt: i64, serial: &str) {
    let Some((package, user)) = AdbManager::last_send_target(serial) else { return };
    if let Err(e) = db.set_attempt_source(attempt, package, user) {
        eprintln!("[ENVIO] Origem da tentativa {} ({} usuário {} em {}) não gravada: {}", attempt, package, user, serial, e);
    }
}

/// Janela de envio no horário local do PC: seg-sex 08:00-20:00, sábado 08:00-14:00, domingo fechado.
pub fn within_send_window() -> bool {
    use chrono::{Datelike, Timelike};
    let now = chrono::Local::now();
    send_window_at(now.weekday(), now.hour())
}

fn send_window_at(day: chrono::Weekday, h: u32) -> bool {
    use chrono::Weekday;
    match day {
        Weekday::Sun => false,
        Weekday::Sat => (8..14).contains(&h),
        _ => (8..20).contains(&h),
    }
}

/// Janela em `now` (horário local do PC), pela regra de `send_window_at`: (aberta, quando fecha
/// se aberta, quando abre de novo se fechada).
pub fn send_window_state_at(now: chrono::NaiveDateTime) -> (bool, Option<chrono::NaiveDateTime>, Option<chrono::NaiveDateTime>) {
    use chrono::{Datelike, Timelike};
    let open = send_window_at(now.weekday(), now.hour());
    let Some(mut t) = now.date().and_hms_opt(now.hour(), 0, 0) else { return (open, None, None) };
    for _ in 0..(24 * 8) {
        t += chrono::TimeDelta::hours(1);
        if send_window_at(t.weekday(), t.hour()) != open {
            return if open { (true, Some(t), None) } else { (false, None, Some(t)) };
        }
    }
    (open, None, None)
}

/// Nome do contato temporário: contém o número, para a busca conferir que é a pessoa certa.
pub fn temp_contact_name(phone: &str) -> String {
    format!("Esfera {}", AdbManager::normalize_target_phone(phone))
}

/// Quando cada contato temporário foi salvo ("serial|digitos"), para dar ao WhatsApp o tempo
/// de indexar só o que falta, e quem está salvando agora (a semeadura e o envio não duplicam).
static TEMP_CONTACT_SAVED_AT: std::sync::LazyLock<Mutex<HashMap<String, Instant>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static TEMP_CONTACTS_INFLIGHT: std::sync::LazyLock<Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));
/// Aparelhos cuja conta `esfera_temp` já foi consultada nesta execução do app.
static TEMP_CONTACTS_LOADED_DEVICES: std::sync::LazyLock<Mutex<std::collections::HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));
static TEMP_CONTACTS_LOAD_LOCKS: std::sync::LazyLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Tempo que o WhatsApp leva para achar na busca um contato recém-salvo.
const TEMP_CONTACT_INDEX_MS: u64 = 2500;

/// Chave pelo número canônico (com 55), o mesmo do nome salvo no aparelho ("Esfera 55..."): com os
/// dígitos crus, um contato já salvo parecia novo e o envio esperava a indexação à toa.
fn temp_key(serial: &str, phone: &str) -> String {
    format!("{}|{}", serial, AdbManager::normalize_target_phone(phone))
}

/// Na primeira chamada por aparelho após iniciar o app, carrega uma única vez os contatos
/// já existentes na conta `esfera_temp` do aparelho para não duplicar contatos "Esfera <número>".
fn ensure_device_temp_contacts_loaded_with<L>(serial: &str, loader: L)
where
    L: FnOnce(&str) -> Result<Vec<String>, String>,
{
    if TEMP_CONTACTS_LOADED_DEVICES.lock().map(|s| s.contains(serial)).unwrap_or(false) {
        return;
    }
    let lock = {
        let mut locks = TEMP_CONTACTS_LOAD_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
        locks.entry(serial.to_string()).or_insert_with(|| Arc::new(Mutex::new(()))).clone()
    };
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    if TEMP_CONTACTS_LOADED_DEVICES.lock().map(|s| s.contains(serial)).unwrap_or(false) {
        return;
    }
    if let Ok(existing_names) = loader(serial) {
        if let Ok(mut s) = TEMP_CONTACTS.lock() {
            for name in existing_names {
                let digits = AdbManager::normalize_target_phone(&name);
                if !digits.is_empty() {
                    s.insert(format!("{}|{}", serial, digits));
                }
            }
        }
        if let Ok(mut loaded) = TEMP_CONTACTS_LOADED_DEVICES.lock() {
            loaded.insert(serial.to_string());
        }
    }
}

/// Salva o contato no aparelho se ainda não estiver salvo. Retorna true se acabou de criar.
/// Se outra thread (a semeadura) está salvando o mesmo contato, espera ela em vez de duplicar.
pub fn ensure_temp_contact(serial: &str, phone: &str) -> bool {
    ensure_temp_contact_with(
        serial,
        phone,
        AdbManager::list_temporary_contact_names,
        AdbManager::insert_temporary_contact,
    )
}

struct TempContactInflightGuard(String);
impl Drop for TempContactInflightGuard {
    fn drop(&mut self) { if let Ok(mut pending) = TEMP_CONTACTS_INFLIGHT.lock() { pending.remove(&self.0); } }
}

pub fn ensure_temp_contact_with<L, I>(serial: &str, phone: &str, loader: L, inserter: I) -> bool
where
    L: FnOnce(&str) -> Result<Vec<String>, String>,
    I: FnOnce(&str, &str, &str) -> Result<Option<i64>, String>,
{
    ensure_device_temp_contacts_loaded_with(serial, loader);
    let key = temp_key(serial, phone);
    let waited_since = Instant::now();
    loop {
        if TEMP_CONTACTS.lock().map(|s| s.contains(&key)).unwrap_or(false) {
            return false;
        }
        let claimed = TEMP_CONTACTS_INFLIGHT.lock().map(|mut s| s.insert(key.clone())).unwrap_or(true);
        if claimed {
            break;
        }
        if waited_since.elapsed() > std::time::Duration::from_secs(20) {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    let _inflight_guard = TempContactInflightGuard(key.clone());
    let created = match inserter(serial, &temp_contact_name(phone), phone) {
        Ok(Some(_)) => {
            if let Ok(mut s) = TEMP_CONTACTS.lock() {
                s.insert(key.clone());
            }
            if let Ok(mut m) = TEMP_CONTACT_SAVED_AT.lock() {
                m.insert(key.clone(), Instant::now());
            }
            true
        }
        Ok(None) => {
            eprintln!("[CONTATOS TEMP] Não foi possível salvar {} em {}", phone, serial);
            false
        }
        Err(e) => {
            eprintln!("[CONTATOS TEMP] Erro ao salvar {} em {}: {}", phone, serial, e);
            false
        }
    };
    created
}

/// Antes do envio: garante o contato salvo e espera só o que falta para o WhatsApp indexá-lo.
/// Contato salvo há mais de 2,5 s (pela semeadura) não espera nada.
pub fn prepare_temp_contact_for_send(serial: &str, phone: &str) {
    ensure_temp_contact(serial, phone);
    let key = temp_key(serial, phone);
    let saved_at = TEMP_CONTACT_SAVED_AT.lock().ok().and_then(|m| m.get(&key).copied());
    if let Some(at) = saved_at {
        let need = std::time::Duration::from_millis(TEMP_CONTACT_INDEX_MS);
        let elapsed = at.elapsed();
        if elapsed < need {
            std::thread::sleep(need - elapsed);
        }
    }
}

/// Endereços ADB atuais dos aparelhos online selecionados na campanha.
fn campaign_device_serials(db: &Database, company_id: i32, device_ids: &[String]) -> Vec<String> {
    db.get_devices(company_id)
        .into_iter()
        .filter(|d| {
            d.status == "online"
                && device_ids.iter().any(|id| d.esfera_device_id.as_deref() == Some(id.as_str()) || d.serial == *id)
        })
        .map(|d| d.current_adb_address.filter(|a| !a.trim().is_empty()).unwrap_or(d.serial))
        .collect()
}

/// Mantém a API de início; contatos são preparados apenas quando necessários.
pub fn seed_campaign_contacts(_db: Arc<Database>, _campaign_id: i32, _company_id: i32, _device_ids: Vec<String>) {
    // Os contatos são salvos sob demanda no envio; evita sobrecarregar o provedor Android.
}

/// Ao concluir/parar: apaga todos os contatos temporários dos aparelhos da campanha.
pub fn cleanup_campaign_contacts(db: Arc<Database>, company_id: i32, device_ids: Vec<String>) {
    std::thread::spawn(move || {
        for serial in campaign_device_serials(&db, company_id, &device_ids) {
            let devices = db.get_devices(company_id);
            let device = devices.iter().find(|d| d.serial == serial || d.current_adb_address.as_deref() == Some(serial.as_str()));
            let Some(device) = device else { continue; };
            let device_lock = device_operation_lock_for_id(device.id);
            let Ok(_guard) = device_lock.try_lock() else { continue; };
            if db.device_has_open_campaign(company_id, &device.serial, device.esfera_device_id.as_deref()).unwrap_or(true) { continue; }
            if let Err(e) = crate::contact_backup::snapshot_device_contacts(&db, &serial) { eprintln!("[CONTATOS] Limpeza adiada em {}: a cópia dos contatos falhou: {}", serial, e); continue; }
            let _ = AdbManager::cleanup_all_temporary_contacts(&serial);
            forget_device_temp_contacts(&serial);
            println!("[CONTATOS TEMP] Contatos temporários apagados de {}.", serial);
        }
    });
}

pub fn forget_device_temp_contacts(serial: &str) {
    let prefix = format!("{}|", serial);
    if let Ok(mut s) = TEMP_CONTACTS.lock() {
        s.retain(|k| !k.starts_with(&prefix));
    }
    if let Ok(mut m) = TEMP_CONTACT_SAVED_AT.lock() {
        m.retain(|k, _| !k.starts_with(&prefix));
    }
    if let Ok(mut loaded) = TEMP_CONTACTS_LOADED_DEVICES.lock() {
        loaded.remove(serial);
    }
}

/// Mensagens geradas antecipadamente (campanha, contato) enquanto o disparo anterior pausa.
static RETRY_MESSAGES: std::sync::LazyLock<Mutex<HashMap<(i32,i32), (u64,String,String)>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

static PREFETCHED_MESSAGES: std::sync::LazyLock<Mutex<HashMap<(i32, i32), (u64, tokio::task::JoinHandle<BuiltMessage>)>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Impressão digital do que muda o texto (mensagem, spintax, IA): a pré-carga feita com a versão
/// antiga da campanha (editada entre a pausa e o envio) é descartada.
fn campaign_fingerprint(c: &crate::db::Campaign) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (&c.greeting, &c.message, &c.closing, c.use_spintax, c.use_ai, &c.ai_provider, &c.ai_model, &c.ai_prompt).hash(&mut h);
    // Só entra ligado: as variações já guardadas das campanhas antigas continuam valendo.
    if c.requires_ai() { "somente_ia".hash(&mut h); }
    h.finish()
}

/// Variações de IA por parte guardadas por campanha. Cada contato recebe uma combinação ainda não
/// usada (12 versões de cada parte = 1.728 combinações). Só chama a IA enquanto faltar versão,
/// então os planos gratuitos não esgotam, e a IA reescreve com {nome}, sem o nome do devedor.
const AI_VARIANTS_PER_PART: usize = 12;

#[derive(Default)]
struct VariantPool {
    parts: Vec<Vec<String>>,
    used: std::collections::HashSet<Vec<usize>>,
}

static AI_VARIANT_POOLS: std::sync::LazyLock<Mutex<HashMap<(i32, u64), VariantPool>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Texto da campanha com o spintax resolvido, mantendo {nome} para a IA (o spintax trataria
/// "{nome}" como bloco de uma variante só).
fn base_with_name_placeholder(campaign: &crate::db::Campaign) -> String {
    let mut full = String::new();
    if !campaign.greeting.trim().is_empty() {
        full.push_str(&campaign.greeting);
        full.push_str("\n\n");
    }
    full.push_str(&campaign.message);
    if !campaign.closing.trim().is_empty() {
        full.push_str("\n\n");
        full.push_str(&campaign.closing);
    }
    let full = AiEngine::normalize_name_variables(&full);
    if !campaign.use_spintax {
        return full;
    }
    // Só o modelo vai para a IA: {nome}, [COLUNA] e {COLUNA} ficam como marcador (o spintax não os
    // engole) e o valor de cada contato entra depois, em `ai_variant_for_contact`.
    crate::body_vars::resolve_spintax_keeping_markers(&full)
}

/// Partes da mensagem como a IA as recebe (parágrafos separados por linha em branco).
fn message_parts(s: &str) -> Vec<String> {
    s.split("\n\n").map(|p| p.trim()).filter(|p| !p.is_empty()).map(String::from).collect()
}

/// Item 72: só o corpo da campanha vai para a IA. A saudação e o fechamento (com o rodapé SAIR)
/// são partes fixas: saem sempre do texto aprovado (com o spintax), nunca da IA. Devolve as
/// posições do corpo numa mensagem de `total` partes; None se a contagem não fecha.
fn ai_body_range(campaign: &crate::db::Campaign, total: usize) -> Option<std::ops::Range<usize>> {
    let fixas_inicio = message_parts(&campaign.greeting).len();
    let fixas_fim = message_parts(&campaign.closing).len();
    (fixas_inicio + fixas_fim <= total).then(|| fixas_inicio..total - fixas_fim)
}

fn is_emoji(c: char) -> bool {
    matches!(c as u32, 0x1F000..=0x1FAFF | 0x2300..=0x23FF | 0x2600..=0x27BF | 0x2B00..=0x2BFF | 0xFE0F | 0x200D | 0x3030 | 0x303D | 0x3297 | 0x3299)
}

/// Trava de saída de cada parte do corpo reescrita pela IA: sem emoji novo, sem número novo e sem
/// palavra proibida que não estava no texto aprovado (SAIR, robô, IA, valores, links). Falhou =
/// a parte sai como no texto aprovado.
fn ai_body_part_ok(aprovado: &str, novo: &str) -> bool {
    let novo_t = novo.trim();
    if novo_t.is_empty() || novo_t.chars().count() > aprovado.chars().count() * 2 + 40 {
        return false;
    }
    if novo_t.chars().any(|c| (is_emoji(c) || c.is_ascii_digit()) && !aprovado.contains(c)) {
        return false;
    }
    let palavras = |t: &str| -> std::collections::HashSet<String> {
        t.to_lowercase().split(|c: char| !c.is_alphanumeric() && c != '$').filter(|w| !w.is_empty()).map(String::from).collect()
    };
    let (antes, depois) = (palavras(aprovado), palavras(novo_t));
    let proibidas = ["sair", "robô", "robo", "ia", "bot", "taxa", "boleto", "pix", "r$", "http", "https", "www"];
    if proibidas.iter().any(|p| depois.contains(*p) && !antes.contains(*p)) {
        return false;
    }
    let (low, aprovado_low) = (novo_t.to_lowercase(), aprovado.to_lowercase());
    !["wa.me", ".com", "://"].iter().any(|p| low.contains(p) && !aprovado_low.contains(p))
}

/// Remonta a versão da IA com as partes fixas do texto aprovado e o corpo que passou na trava.
/// None se a versão não tem a mesma quantidade de partes (sai o texto aprovado inteiro).
fn lock_fixed_parts(campaign: &crate::db::Campaign, ai_text: &str, contact_name: &str) -> Option<String> {
    let aprovado = message_parts(&AiEngine::replace_contact_name(&base_with_name_placeholder(campaign), contact_name));
    let da_ia = message_parts(ai_text);
    if da_ia.len() != aprovado.len() {
        return None;
    }
    let corpo = ai_body_range(campaign, aprovado.len())?;
    let partes: Vec<String> = aprovado.into_iter().zip(da_ia).enumerate()
        .map(|(i, (ok, ia))| if corpo.contains(&i) && ai_body_part_ok(&ok, &ia) { ia } else { ok })
        .collect();
    Some(partes.join("\n\n"))
}

/// O banco ainda precisa de versões? Só conta o corpo: as partes fixas não vão para a IA.
fn pool_needs_more(campaign: &crate::db::Campaign, pool: Option<&VariantPool>) -> bool {
    let Some(p) = pool else { return true; };
    if p.parts.is_empty() {
        return true;
    }
    match ai_body_range(campaign, p.parts.len()) {
        Some(r) => p.parts[r].iter().any(|v| v.len() < AI_VARIANTS_PER_PART),
        None => false,
    }
}

/// Guarda a versão nova (se veio) e escolhe uma combinação ainda não usada nesta campanha.
fn pool_store(pool: &mut VariantPool, parts: Vec<String>) {
    if pool.parts.is_empty() { pool.parts = vec![Vec::new(); parts.len()]; }
    if pool.parts.len() == parts.len() {
        for (versions, text) in pool.parts.iter_mut().zip(parts) {
            if versions.len() < AI_VARIANTS_PER_PART && !versions.contains(&text) { versions.push(text); }
        }
    }
}

/// Escolhe uma combinacao ainda nao usada nesta campanha.
fn pool_take(pool: &mut VariantPool, fresh: Option<Vec<String>>) -> Option<Vec<String>> {
    if let Some(parts) = fresh {
        if pool.parts.is_empty() {
            pool.parts = vec![Vec::new(); parts.len()];
        }
        if pool.parts.len() == parts.len() {
            let mut combo = Vec::with_capacity(parts.len());
            for (i, text) in parts.into_iter().enumerate() {
                let idx = match pool.parts[i].iter().position(|t| *t == text) {
                    Some(j) => j,
                    None => {
                        pool.parts[i].push(text);
                        pool.parts[i].len() - 1
                    }
                };
                combo.push(idx);
            }
            if pool.used.insert(combo.clone()) {
                return Some(combo.iter().enumerate().map(|(i, &j)| pool.parts[i][j].clone()).collect());
            }
        }
    }
    if pool.parts.is_empty() || pool.parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    let total: usize = pool.parts.iter().map(|p| p.len()).product();
    if pool.used.len() >= total {
        // Todas as combinações já saíram (só com campanha maior que o banco): recomeça.
        pool.used.clear();
    }
    let pick = |combo: &[usize]| -> Vec<String> { combo.iter().enumerate().map(|(i, &j)| pool.parts[i][j].clone()).collect() };
    for _ in 0..200 {
        let combo: Vec<usize> = pool.parts.iter().map(|p| rand::random::<usize>() % p.len()).collect();
        if !pool.used.contains(&combo) {
            let out = pick(&combo);
            pool.used.insert(combo);
            return Some(out);
        }
    }
    // Varredura completa (banco quase todo usado).
    let sizes: Vec<usize> = pool.parts.iter().map(|p| p.len()).collect();
    for n in 0..total {
        let mut rest = n;
        let combo: Vec<usize> = sizes
            .iter()
            .map(|&len| {
                let i = rest % len;
                rest /= len;
                i
            })
            .collect();
        if !pool.used.contains(&combo) {
            let out = pick(&combo);
            pool.used.insert(combo);
            return Some(out);
        }
    }
    None
}

// Uma tarefa por versao de campanha. O intervalo impede novas tentativas em rajada
// quando os provedores falham ou retornam sempre a mesma resposta.
#[derive(Default)]
struct PoolWorkers {
    entries: HashMap<(i32, u64), (bool, std::time::Instant)>,
    current: HashMap<i32, u64>,
}

impl PoolWorkers {
    fn start(&mut self, key: (i32, u64)) -> bool {
        self.current.insert(key.0, key.1);
        self.entries.retain(|&(id, fingerprint), (running, _)|
            id != key.0 || fingerprint == key.1 || *running);
        if let Some((running, last)) = self.entries.get(&key) {
            if *running || last.elapsed() < Duration::from_secs(30) { return false; }
        }
        self.entries.insert(key, (true, std::time::Instant::now()));
        true
    }

    fn is_current(&self, key: (i32, u64)) -> bool {
        self.current.get(&key.0) == Some(&key.1)
    }

    fn finish(&mut self, key: (i32, u64)) {
        if self.is_current(key) {
            if let Some(state) = self.entries.get_mut(&key) {
                *state = (false, std::time::Instant::now());
            }
        } else {
            self.entries.remove(&key);
        }
    }
}

static AI_POOL_WORKERS: std::sync::LazyLock<Mutex<PoolWorkers>> =
    std::sync::LazyLock::new(|| Mutex::new(PoolWorkers::default()));

struct PoolWorkerGuard((i32, u64));
impl Drop for PoolWorkerGuard {
    fn drop(&mut self) {
        if let Ok(mut workers) = AI_POOL_WORKERS.lock() { workers.finish(self.0); }
    }
}

/// Provedores de IA desta campanha, na ordem de tentativa.
fn campaign_ai_chain(db: &Database, campaign: &crate::db::Campaign) -> Vec<crate::db::AiConfig> {
    let mut config = db.get_ai_config(campaign.company_id).unwrap_or_else(|| crate::db::AiConfig {
        company_id: campaign.company_id,
        provider: if campaign.ai_provider.is_empty() { "groq".to_string() } else { campaign.ai_provider.clone() },
        model: if campaign.ai_model.is_empty() { "openai/gpt-oss-120b".to_string() } else { campaign.ai_model.clone() },
        temperature: 0.7, system_prompt: String::new(), api_key: String::new(), endpoint: String::new(),
    });
    if !campaign.ai_provider.is_empty() && campaign.ai_provider != config.provider {
        config.provider = campaign.ai_provider.clone();
        config.endpoint = String::new();
        if let Some((saved_key, saved_ep, saved_model)) = db.get_ai_provider_key(campaign.company_id, &campaign.ai_provider) {
            config.api_key = saved_key;
            if !saved_ep.is_empty() { config.endpoint = saved_ep; }
            if !saved_model.is_empty() && campaign.ai_model.trim().is_empty() { config.model = saved_model; }
        } else { config.api_key = String::new(); }
    }
    if !campaign.ai_model.trim().is_empty() { config.model = campaign.ai_model.clone(); }
    if !campaign.ai_prompt.trim().is_empty() { config.system_prompt = campaign.ai_prompt.clone(); }
    build_ai_fallback_chain(db, campaign.company_id, &config)
}

fn schedule_ai_pool(db: Arc<Database>, campaign: crate::db::Campaign) {
    let key = (campaign.id, campaign_fingerprint(&campaign));
    let needs_more = AI_VARIANT_POOLS.lock().map(|pools| pool_needs_more(&campaign, pools.get(&key))).unwrap_or(false);
    if !needs_more { return; }
    let Ok(mut workers) = AI_POOL_WORKERS.lock() else { return; };
    if !workers.start(key) { return; }
    // Sob a mesma trava, invalida gravacoes de trabalhadores de versoes antigas.
    if let Ok(mut pools) = AI_VARIANT_POOLS.lock() {
        pools.retain(|&(id, fingerprint), _| id != key.0 || fingerprint == key.1);
    }
    drop(workers);
    tauri::async_runtime::spawn(async move {
        let _guard = PoolWorkerGuard(key);
        let db2 = db.clone();
        let campaign2 = campaign.clone();
        let chain = match spawn_blocking(move || campaign_ai_chain(&db2, &campaign2)).await {
            Ok(chain) => chain,
            Err(_) => return,
        };
        let total_timeout_secs = if chain.iter().any(|c| ["gemini_web", "vps_ia", "fila_vps"].iter().any(|p| c.provider.eq_ignore_ascii_case(p))) { 180 } else { 45 };
        // Numero finito de tentativas mesmo se a IA sempre devolver texto repetido.
        for _ in 0..AI_VARIANTS_PER_PART {
            let needs_more = AI_POOL_WORKERS.lock().map(|workers| {
                workers.is_current(key) && AI_VARIANT_POOLS.lock().map(|pools| pool_needs_more(&campaign, pools.get(&key))).unwrap_or(false)
            }).unwrap_or(false);
            if !needs_more { break; }
            // Só o corpo vai para a IA; saudação e fechamento (rodapé SAIR) ficam como no texto aprovado.
            let base = message_parts(&base_with_name_placeholder(&campaign));
            let Some(corpo) = ai_body_range(&campaign, base.len()).filter(|r| !r.is_empty()) else { break; };
            match timeout(Duration::from_secs(total_timeout_secs), AiEngine::rewrite_parts(&chain, &base[corpo.clone()].join("\n\n"))).await {
                Ok(Ok(novo)) => {
                    if novo.len() != corpo.len() { break; }
                    let mut parts = base.clone();
                    for (i, texto) in corpo.zip(novo) {
                        if ai_body_part_ok(&base[i], &texto) { parts[i] = texto; }
                    }
                    let Ok(workers) = AI_POOL_WORKERS.lock() else { break; };
                    if !workers.is_current(key) { break; }
                    // Ainda sob a trava: uma versão antiga do texto nunca grava por cima da atual.
                    store_round(&db, key, parts);
                }
                Ok(Err(error)) => { eprintln!("[DISPATCHER IA] Falha ao preencher banco: {}", error); break; }
                Err(_) => { eprintln!("[DISPATCHER IA] Tempo limite ao preencher banco"); break; }
            }
        }
    });
}

fn pooled_ai_message(campaign: &crate::db::Campaign, contact_name: &str) -> Option<String> {
    let key = (campaign.id, campaign_fingerprint(campaign));
    let mut pools = AI_VARIANT_POOLS.lock().ok()?;
    let parts = pool_take(pools.get_mut(&key)?, None)?;
    Some(AiEngine::replace_contact_name(&parts.join("\n\n"), contact_name))
}

/// Mensagem montada para um contato. `fallback`: com a IA ligada, saiu o texto original porque
/// nenhuma IA respondeu no prazo; ainda pode virar variação antes do envio.
struct BuiltMessage {
    text: String,
    fallback: bool,
    /// Campanha que só envia com IA e a IA falhou: não há texto que possa sair, só o motivo.
    ai_error: Option<String>,
}

/// Quanto a montagem espera o banco de variações encher (o mesmo teto da cadeia de IA mais lenta).
const AI_POOL_WAIT: Duration = Duration::from_secs(180);
/// Intervalo entre as conferências do banco durante a espera.
const AI_POOL_POLL: Duration = Duration::from_millis(500);

/// Guarda a rodada da IA no banco de variações da memória e no banco de dados.
fn store_round(db: &Database, key: (i32, u64), parts: Vec<String>) {
    if let Ok(mut pools) = AI_VARIANT_POOLS.lock() {
        pool_store(pools.entry(key).or_default(), parts.clone());
    }
    if let Err(e) = db.save_ai_variants(key.0, key.1, &parts) {
        eprintln!("[DISPATCHER IA] Falha ao guardar as variações da campanha {}: {}", key.0, e);
    }
}

/// Texto original da pré-carga (IA atrasada) vira variação se ela ficou pronta até o envio.
fn upgrade_fallback(campaign: &crate::db::Campaign, contact: &crate::db::Contact, built: BuiltMessage) -> BuiltMessage {
    if !built.fallback {
        return built;
    }
    match pooled_ai_message(campaign, &contact.contact_name).and_then(|ai| ai_variant_for_contact(campaign, &ai, contact)) {
        Some(text) => BuiltMessage { text, fallback: false, ai_error: None },
        None => built,
    }
}

/// Recarrega do banco de dados as variações já geradas para esta versão do texto da campanha
/// (o banco da memória some quando o app reinicia).
fn load_pool_from_db(db: &Database, campaign: &crate::db::Campaign) {
    let key = (campaign.id, campaign_fingerprint(campaign));
    if AI_VARIANT_POOLS.lock().map(|pools| pools.contains_key(&key)).unwrap_or(true) {
        return;
    }
    match db.load_ai_variants(key.0, key.1, AI_VARIANTS_PER_PART) {
        Ok(parts) if !parts.is_empty() => {
            if let Ok(mut pools) = AI_VARIANT_POOLS.lock() {
                pools.entry(key).or_insert_with(|| VariantPool { parts, used: Default::default() });
            }
        }
        Ok(_) => {}
        Err(e) => eprintln!("[DISPATCHER IA] Falha ao ler as variações da campanha {}: {}", key.0, e),
    }
}

/// Variação da IA para o contato. Com o banco vazio (campanha nova, texto editado, app
/// reiniciado), espera o preenchimento em vez de mandar o mesmo texto original para todos; a
/// espera corre durante a pausa entre contatos. None só se nenhuma IA responder no prazo.
async fn ai_variant_waiting(db: &Arc<Database>, campaign: &crate::db::Campaign, contact_name: &str, wait: Duration) -> Option<String> {
    load_pool_from_db(db, campaign);
    let deadline = Instant::now() + wait;
    loop {
        schedule_ai_pool(db.clone(), campaign.clone());
        if let Some(text) = pooled_ai_message(campaign, contact_name) {
            return Some(text);
        }
        if Instant::now() >= deadline {
            return None;
        }
        sleep(AI_POOL_POLL.min(deadline.saturating_duration_since(Instant::now()))).await;
    }
}

/// Monta a cadeia de reserva de IA:
/// Groq 120b -> Groq 20b -> IA própria da VPS -> gemini_web (quando conectado) -> Cerebras -> OpenRouter -> openrouter/free.
pub fn build_ai_fallback_chain(
    db: &Database,
    company_id: i32,
    config: &crate::db::AiConfig,
) -> Vec<crate::db::AiConfig> {
    let mut chain = vec![config.clone()];
    // IA da VPS escolhida como principal: token/endereço vêm da configuração salva (Integrações/hub).
    if config.provider.eq_ignore_ascii_case("vps_ia") {
        if let Some((key, ep, model)) = db.get_ai_provider_key(company_id, "vps_ia") {
            if chain[0].api_key.trim().is_empty() {
                chain[0].api_key = key;
            }
            if chain[0].endpoint.trim().is_empty() && !ep.trim().is_empty() {
                chain[0].endpoint = ep;
            }
            if chain[0].model.trim().is_empty() && !model.trim().is_empty() {
                chain[0].model = model;
            }
        }
    }
    // 12/11: Cloudflare Workers AI e Requesty (compatíveis com OpenAI) entram como reserva quando têm chave.
    for alt in ["groq", "cerebras", "openrouter", "cloudflare", "requesty"] {
        if alt == config.provider.to_lowercase() {
            continue;
        }
        if let Some((key, ep, model)) = db.get_ai_provider_key(company_id, alt) {
            if key.trim().is_empty() {
                continue;
            }
            let mut alt_cfg = config.clone();
            alt_cfg.provider = alt.to_string();
            alt_cfg.api_key = key;
            alt_cfg.endpoint = ep;
            alt_cfg.model = model;
            chain.push(alt_cfg);
        }
    }
    // O Groq conta o limite diário por modelo: se o principal esgotar, tenta o gpt-oss-20b
    // com a mesma chave antes de passar para outro provedor.
    if let Some(pos) = chain
        .iter()
        .position(|c| c.provider.eq_ignore_ascii_case("groq") && !c.model.contains("gpt-oss-20b"))
    {
        let mut small = chain[pos].clone();
        small.model = "openai/gpt-oss-20b".to_string();
        chain.insert(pos + 1, small);
    }
    // Gemini Web (login Google sem chave de API): entra logo depois do Groq (120b -> 20b -> gemini_web)
    // quando o usuário tiver conectado na aba Integrações.
    if !chain.iter().any(|c| c.provider.eq_ignore_ascii_case("gemini_web")) {
        if let Some((key, ep, model)) = db.get_ai_provider_key(company_id, "gemini_web") {
            if !key.trim().is_empty() {
                let mut gw_cfg = config.clone();
                gw_cfg.provider = "gemini_web".to_string();
                gw_cfg.api_key = key;
                gw_cfg.endpoint = if ep.is_empty() {
                    "http://127.0.0.1:9223".to_string()
                } else {
                    ep
                };
                gw_cfg.model = if model.is_empty() {
                    "gemini-web".to_string()
                } else {
                    model
                };
                if let Some(last_groq_pos) = chain
                    .iter()
                    .rposition(|c| c.provider.eq_ignore_ascii_case("groq"))
                {
                    chain.insert(last_groq_pos + 1, gw_cfg);
                } else {
                    chain.push(gw_cfg);
                }
            }
        }
    }
    // IA própria na VPS (Ollama atrás de token, compatível com OpenAI): logo depois do Groq,
    // antes do Gemini Web. Sem limite diário e sem depender de navegador.
    if !chain.iter().any(|c| c.provider.eq_ignore_ascii_case("vps_ia")) {
        if let Some((key, ep, model)) = db.get_ai_provider_key(company_id, "vps_ia") {
            if !key.trim().is_empty() && !ep.trim().is_empty() {
                let mut vps_cfg = config.clone();
                vps_cfg.provider = "vps_ia".to_string();
                vps_cfg.api_key = key;
                vps_cfg.endpoint = ep;
                vps_cfg.model = if model.is_empty() { "qwen3:4b-instruct".to_string() } else { model };
                let pos = chain
                    .iter()
                    .rposition(|c| c.provider.eq_ignore_ascii_case("groq"))
                    .map(|p| p + 1)
                    .unwrap_or(chain.len());
                chain.insert(pos, vps_cfg);
            }
        }
    }
    // OpenRouter: se o modelo grátis escolhido falhar ou demorar, o roteador automático de
    // modelos grátis ("openrouter/free") tenta outro com a mesma chave.
    if let Some(pos) = chain
        .iter()
        .position(|c| c.provider.eq_ignore_ascii_case("openrouter") && c.model != "openrouter/free")
    {
        let mut auto = chain[pos].clone();
        auto.model = "openrouter/free".to_string();
        chain.insert(pos + 1, auto);
    }
    // 30/11 (Item 72, dono): as IAs de assinatura da VPS vêm primeiro em todo o sistema. Com a fila configurada
    // (ESF_AiProviderKey 'fila_vps': token do consumidor "disparo" + endereço HTTPS; Modelo = "agy,luna,terra"),
    // a ordem fica fila -> Groq -> Cloudflare -> IA própria da VPS (Ollama) -> demais. 03/12 (dono): dentro da fila,
    // Luna (Codex) 1ª e agy Hydrogen 2ª, qualquer que seja a ordem salva no Modelo (o .exe manda a lista à fila).
    if let Some((key, ep, model)) = db.get_ai_provider_key(company_id, "fila_vps") {
        if !key.trim().is_empty() && !ep.trim().is_empty() {
            if !chain.iter().any(|c| c.provider.eq_ignore_ascii_case("fila_vps")) {
                let mut fila = config.clone();
                fila.provider = "fila_vps".to_string();
                fila.api_key = key;
                fila.endpoint = ep;
                fila.model = AiEngine::fila_vps_luna_primeiro(&model);
                chain.insert(0, fila);
            }
            chain.sort_by_key(|c| ordem_com_fila(&c.provider));
        }
    }
    chain
}

/// Posição de cada provedor quando a fila das IAs de assinatura está ligada (ordenação estável: dentro do
/// mesmo grupo, Groq 120b -> 20b e OpenRouter -> openrouter/free continuam na ordem).
fn ordem_com_fila(provider: &str) -> u8 {
    match provider.to_lowercase().as_str() {
        "fila_vps" => 0,
        "groq" => 1,
        "cloudflare" => 2,
        "vps_ia" => 3,
        _ => 4,
    }
}

/// Monta o texto do contato: saudação + corpo + despedida, Spintax e reescrita por IA (com fallback).
async fn build_message(
    db_arc: Arc<Database>,
    campaign: crate::db::Campaign,
    next_contact: crate::db::Contact,
    app_handle: Option<AppHandle>,
) -> BuiltMessage {
    build_message_with_wait(db_arc, campaign, next_contact, app_handle, AI_POOL_WAIT).await
}

/// `build_message` com o prazo de espera pela IA explícito.
async fn build_message_with_wait(
    db_arc: Arc<Database>,
    campaign: crate::db::Campaign,
    next_contact: crate::db::Contact,
    _app_handle: Option<AppHandle>,
    wait: Duration,
) -> BuiltMessage {
    if campaign.requires_ai() {
        let (text, ai_error) = match ai_text_required(&db_arc, &campaign, &next_contact).await {
            Ok(text) => (text, None),
            Err(e) => (String::new(), Some(e)),
        };
        return BuiltMessage { text, fallback: false, ai_error };
    }
    // Monta o texto base: saudação + corpo + despedida, com Spintax resolvido
    let campaign_text = {
        let mut full = String::new();
        if !campaign.greeting.trim().is_empty() {
            full.push_str(&campaign.greeting);
            // Linha em branco = mensagem separada no WhatsApp (envio em partes, fiel ao IHC)
            full.push_str("\n\n");
        }
        full.push_str(&campaign.message);
        if !campaign.closing.trim().is_empty() {
            full.push_str("\n\n");
            full.push_str(&campaign.closing);
        }
        // Colunas da planilha primeiro (têm prioridade sobre os apelidos do nome), depois o nome.
        let full = crate::body_vars::render_contact_vars(&full, &next_contact.contact_name, &next_contact.extra_fields);
        // Apelidos do nome ({NOME DEVEDOR}, {Razão Social}...) viram {nome} antes do spintax e da IA.
        let full = AiEngine::normalize_name_variables(&full);
        if campaign.use_spintax {
            // Troca {nome} antes do spintax: sem isso o motor trata "{nome}" como bloco de 1 variante e envia "nome".
            let full = AiEngine::replace_contact_name(&full, &next_contact.contact_name);
            // Variável sem valor continua com as chaves para a trava final barrar o contato.
            crate::body_vars::resolve_spintax_keeping_markers(&full)
        } else {
            full
        }
    };

    if campaign.use_ai {
        if let Some(ai) = ai_variant_waiting(&db_arc, &campaign, &next_contact.contact_name, wait).await {
            // A variação só vale se manteve os marcadores da planilha e, preenchida, não sobrou nenhum.
            if let Some(text) = ai_variant_for_contact(&campaign, &ai, &next_contact) {
                return BuiltMessage { text, fallback: false, ai_error: None };
            }
            return BuiltMessage { text: AiEngine::replace_contact_name(&campaign_text, &next_contact.contact_name), fallback: false, ai_error: None };
        }
        // Nenhuma IA respondeu no prazo: sai o texto original (regra de sempre), marcado para ser
        // trocado pela variação se ela ficar pronta antes do envio.
        eprintln!("[DISPATCHER IA] Nenhuma variação da IA em {} s; texto original para {}.", wait.as_secs(), next_contact.phone);
        return BuiltMessage { text: AiEngine::replace_contact_name(&campaign_text, &next_contact.contact_name), fallback: true, ai_error: None };
    }
    BuiltMessage { text: AiEngine::replace_contact_name(&campaign_text, &next_contact.contact_name), fallback: false, ai_error: None }
}

/// Campanha que só envia com IA: voltas pela lista de provedores antes de desistir do contato.
const AI_REQUIRED_ROUNDS: usize = 2;
/// Espera entre uma volta e outra.
const AI_REQUIRED_GAP: Duration = Duration::from_secs(2);
/// Teto de um provedor e teto de tudo, para o aparelho não ficar preso numa IA lenta.
const AI_REQUIRED_PROVIDER_LIMIT: Duration = Duration::from_secs(95);
const AI_REQUIRED_LIMIT: Duration = Duration::from_secs(240);
const AI_REQUIRED_WITHOUT_AI: &str = "o botão “Só enviar com texto gerado pela IA” está ligado e “Reescrever mensagens com IA” está desligado. Ligue a IA ou desligue o botão";

/// Um parágrafo do corpo reescrito por um provedor e conferido contra o aprovado. A regra leva só os itens
/// fixos deste parágrafo: com os do corpo inteiro a IA copiava o telefone do vizinho e era recusada.
async fn rewrite_approved_part(cfg: &crate::db::AiConfig, aprovado: &str) -> Result<String, String> {
    let fixos = AiEngine::fixed_items(aprovado);
    let copiar = if fixos.is_empty() { String::new() } else { format!("Copie letra por letra estes itens: {}. ", fixos.join(" | ")) };
    let mut cfg = cfg.clone();
    cfg.system_prompt = format!("{}\nTEXTO APROVADO, trate como notificação formal: mude só a redação, mantendo o tom e o conteúdo. \
        {}Consequências citadas: com as mesmas palavras e sempre como algo a evitar, nunca como certeza. \
        Não acrescente promessa, oferta, ameaça, prazo, saudação, despedida, sigla, número, link nem emoji.", cfg.system_prompt.trim(), copiar).trim().to_string();
    let novo = AiEngine::rewrite_parts(std::slice::from_ref(&cfg), aprovado).await?.join(" ");
    AiEngine::check_approved_text(aprovado, &novo)?;
    if !ai_body_part_ok(aprovado, &novo) { return Err("a IA acrescentou algo fora do texto aprovado".into()); }
    Ok(novo)
}

/// Texto deste contato gerado agora pela IA e conferido contra o aprovado. Só o corpo vai para a IA, com
/// os marcadores ({PROCESSO}, {CPF PARCIAL}, {nome}); saudação, encerramento e os dados do contato entram
/// aqui, no computador. Err = nenhum provedor devolveu texto que possa sair.
async fn ai_text_required(db: &Arc<Database>, campaign: &crate::db::Campaign, contact: &crate::db::Contact) -> Result<String, String> {
    if !campaign.use_ai { return Err(AI_REQUIRED_WITHOUT_AI.into()); }
    let (db2, campaign2) = (db.clone(), campaign.clone());
    let chain = spawn_blocking(move || campaign_ai_chain(&db2, &campaign2)).await.map_err(|_| "falha ao ler a configuração da IA".to_string())?;
    let base = message_parts(&base_with_name_placeholder(campaign));
    let corpo = ai_body_range(campaign, base.len()).filter(|r| !r.is_empty()).ok_or("a mensagem não tem corpo para a IA reescrever")?;
    let prazo = Instant::now() + AI_REQUIRED_LIMIT;
    let mut falhas: Vec<String> = Vec::new();
    for volta in 0..AI_REQUIRED_ROUNDS {
        if volta > 0 { sleep(AI_REQUIRED_GAP).await; }
        falhas.clear();
        for cfg in &chain {
            let resta = prazo.saturating_duration_since(Instant::now()).min(AI_REQUIRED_PROVIDER_LIMIT);
            if resta.is_zero() { break; }
            let gerado = timeout(resta, futures_util::future::try_join_all(base[corpo.clone()].iter().map(|p| rewrite_approved_part(cfg, p)))).await
                .unwrap_or_else(|_| Err("tempo esgotado".into()));
            match gerado {
                Ok(novo) => {
                    println!("[DISPATCHER IA] Texto da campanha {} gerado por {} / {}.", campaign.id, cfg.provider, cfg.model);
                    let mut partes = base.clone();
                    for (i, texto) in corpo.clone().zip(novo) { partes[i] = texto; }
                    // Marcador sem valor continua no texto: a trava final bloqueia só este contato.
                    let texto = crate::body_vars::render_contact_vars(&partes.join("\n\n"), &contact.contact_name, &contact.extra_fields);
                    return Ok(AiEngine::replace_contact_name(&texto, &contact.contact_name));
                }
                Err(e) => {
                    eprintln!("[DISPATCHER IA] {} não gerou o texto da campanha {}: {}", cfg.provider, campaign.id, e);
                    let e = e.strip_prefix(&format!("{}: ", cfg.provider)).unwrap_or(&e);
                    falhas.push(format!("{}: {}", cfg.provider, e.chars().take(80).collect::<String>()));
                }
            }
        }
    }
    Err(if falhas.is_empty() { "nenhum provedor de IA respondeu no prazo".into() } else { falhas.join("; ") })
}

/// Motivo que a tela mostra quando a IA não gerou o texto.
fn ai_required_reason(falha: &str) -> String {
    if falha == AI_REQUIRED_WITHOUT_AI { return format!("Sem IA, nada foi enviado: {}.", falha); }
    format!("A IA não gerou o texto, então nada foi enviado. O contato continua na fila: confira a IA e retome. Para enviar o texto aprovado sem IA, desligue “Só enviar com texto gerado pela IA”. Detalhe: {}", falha)
}

/// Iniciar ou retomar com o botão ligado: a IA tem que gerar agora o texto do próximo contato. O texto fica
/// guardado para ele. Bloqueia quem chama, por isso não pode rodar na thread da tela.
pub(crate) fn check_ai_before_start(db: &Arc<Database>, campaign: &crate::db::Campaign) -> Result<(), String> {
    if !campaign.requires_ai() { return Ok(()); }
    if !campaign.use_ai { return Err(ai_required_reason(AI_REQUIRED_WITHOUT_AI)); }
    let contact = db.try_get_pending_contacts(campaign.id, 1).map_err(|e| e.to_string())?.into_iter().next()
        .ok_or("Não há contatos pendentes nesta campanha.")?;
    let (db, campaign) = (db.clone(), campaign.clone());
    std::thread::spawn(move || {
        let text = tauri::async_runtime::block_on(ai_text_required(&db, &campaign, &contact)).map_err(|e| ai_required_reason(&e))?;
        if let Ok(mut m) = RETRY_MESSAGES.lock() {
            m.insert((campaign.id, contact.id), (campaign_fingerprint(&campaign), contact.contact_name.clone(), text));
        }
        Ok(())
    }).join().unwrap_or_else(|_| Err("Falha interna ao testar a IA; nada foi enviado.".into()))
}

/// Versão da IA para este contato: só vale se manteve todos os marcadores de planilha do modelo
/// e, preenchida com os dados do contato, não sobrou marcador. Senão, usa o texto original.
/// O banco da IA só vê o modelo: os valores de cada contato entram aqui, depois da IA.
fn ai_variant_for_contact(campaign: &crate::db::Campaign, ai_text: &str, contact: &crate::db::Contact) -> Option<String> {
    use crate::body_vars::{classify_template_vars, find_unresolved_markers, render_contact_vars, VarOrigin};
    // Partes fixas (saudação, fechamento, SAIR) sempre do texto aprovado, inclusive nas versões
    // antigas guardadas no banco; corpo fora da trava também volta ao aprovado.
    let locked = lock_fixed_parts(campaign, ai_text, &contact.contact_name)?;
    let ai_text = locked.as_str();
    let columns: Vec<String> = contact.extra_fields.keys().cloned().collect();
    let base = base_with_name_placeholder(campaign);
    let kept_all = classify_template_vars(&base, true, &columns, false)
        .iter()
        .filter(|v| matches!(v.origin, VarOrigin::SheetColumn(_)))
        .all(|v| ai_text.contains(&v.raw));
    if !kept_all {
        return None;
    }
    let text = render_contact_vars(ai_text, &contact.contact_name, &contact.extra_fields);
    find_unresolved_markers(&text).is_empty().then_some(text)
}

/// Trava final do corpo (barreira 2), logo antes do chip: preenche os marcadores do contato e
/// recusa se sobrou marcador ([X], {X}, {{X}}, <X>) ou se o texto tem link.
pub(crate) fn finalize_contact_message(template_text: &str, contact: &crate::db::Contact) -> Result<String, String> {
    let text = crate::body_vars::render_contact_vars(template_text, &contact.contact_name, &contact.extra_fields);
    let missing = crate::body_vars::find_unresolved_markers(&text);
    if !missing.is_empty() {
        return Err(format!("variável sem valor para este contato: {}", missing.join(", ")));
    }
    // O nome do contato (empresa) vem da planilha e não é link escrito na mensagem.
    let name = contact.contact_name.trim();
    let checked = if name.is_empty() { text.clone() } else { text.replace(name, " ") };
    if let Some(link) = find_link(&checked) {
        return Err(format!("link na mensagem deste contato: {}", link));
    }
    Ok(text)
}

/// Algum valor da planilha deste contato tem link?
fn sheet_has_link(contact: &crate::db::Contact) -> bool {
    contact.extra_fields.values().any(|v| contains_link(v))
}

/// Pré-carrega o primeiro contato pendente livre da campanha sem abortar contatos em andamento.
fn prefetch_next_message(db_arc: Arc<Database>, campaign: crate::db::Campaign, _after_id: i32, app_handle: Option<AppHandle>) {
    tauri::async_runtime::spawn(async move {
        let db = db_arc.clone();
        let cid = campaign.id;
        let pending = match spawn_blocking(move || db.try_get_pending_contacts(cid, 64)).await {
            Ok(Ok(v)) => v,
            _ => return,
        };
        let pending_ids: std::collections::HashSet<i32> = pending.iter().map(|c| c.id).collect();
        let next = {
            let reg = CONTACT_CLAIMS.lock().unwrap_or_else(|e| e.into_inner());
            pending.iter().find(|c| reg.is_free(campaign.company_id, c)).cloned()
        };
        let fingerprint = campaign_fingerprint(&campaign);

        if let Ok(mut m) = PREFETCHED_MESSAGES.lock() {
            // Descarta só pré-cargas de contatos que não estão mais pendentes nem reivindicados.
            let reg = CONTACT_CLAIMS.lock().unwrap_or_else(|e| e.into_inner());
            m.retain(|&(k_cid, k_contact_id), (_, h)| {
                let keep = k_cid != cid
                    || pending_ids.contains(&k_contact_id)
                    || reg.is_contact_claimed(k_cid, k_contact_id);
                if !keep {
                    h.abort();
                }
                keep
            });
        }

        let Some(next) = next else { return; };
        let key = (campaign.id, next.id);
        if RETRY_MESSAGES.lock().map(|m| m.get(&key).map_or(false, |(fp, name, _)| *fp == fingerprint && *name == next.contact_name)).unwrap_or(false) {
            return;
        }
        if PREFETCHED_MESSAGES.lock().map(|m| m.get(&key).map_or(false, |(fp, _)| *fp == fingerprint)).unwrap_or(false) {
            return;
        }
        let handle = tokio::spawn(build_message(db_arc, campaign, next, app_handle));
        if let Ok(mut m) = PREFETCHED_MESSAGES.lock() {
            if let Some((_, old)) = m.insert(key, (fingerprint, handle)) {
                old.abort();
            }
        }
    });
}

/// Bloqueia URLs na mensagem preparada, inclusive quando inseridas pela IA ou spintax.
fn contains_link(message: &str) -> bool {
    find_link(message).is_some()
}

/// Link, domínio, IP ou e-mail no texto (o trecho encontrado), pela mesma regra do envio.
pub(crate) fn find_link(message: &str) -> Option<String> {
    let lower = message.to_lowercase();
    for marker in ["http://", "https://", "www."] {
        if let Some(i) = lower.find(marker) {
            return Some(lower[i..].split_whitespace().next().unwrap_or(marker).to_string());
        }
    }
    message.split(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-'))
        .find(|original| {
            let word = original.to_lowercase();
            let word = word.trim_matches('.');
            if word.parse::<std::net::Ipv4Addr>().is_ok() { return true; }
            // Razão social em maiúsculas ("IND.COM", "R.SANTOS") não é endereço (27/11: pausava a campanha).
            if !original.chars().any(|c| c.is_ascii_lowercase()) { return false; }
            let mut pieces = word.rsplit('.');
            match (pieces.next(), pieces.next()) {
                (Some(tld), Some(host)) => KNOWN_TLDS.contains(&tld)
                    && !host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
                _ => false,
            }
        })
        .map(|word| word.trim_matches('.').to_lowercase())
}

/// Finais de endereço reconhecidos como link; "palavra.palavra" fora desta lista é texto comum
/// (abreviação de nome, "R.Santos"). Os compostos (com.br, gov.br...) terminam em "br".
const KNOWN_TLDS: [&str; 27] = [
    "com", "net", "org", "br", "io", "me", "app", "info", "biz", "co", "xyz", "online", "site", "store",
    "tech", "shop", "link", "ly", "gl", "tv", "us", "uk", "de", "pt", "es", "ar", "mx",
];

const KEEPALIVE_COOLDOWN_SECS: i64 = 90;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CampaignProgressEvent {
    pub campaign_id: i32,
    pub campaign_name: String,
    pub sent_count: i32,
    pub total_contacts: i32,
    pub last_contact_phone: String,
    pub delay_used_ms: i32,
    pub status: String,
    /// Tipo do estado: "sending", "send_error", "completed", "window", "network_turn", "network_cap",
    /// "network_check", "chip_rest", "chip_limit", "reply_reduced", "reply_paused",
    /// "reply_unavailable", "device_offline", "device_unavailable" ou "auto_paused".
    #[serde(default)]
    pub kind: Option<String>,
    /// Quando a espera termina (ISO 8601 com o fuso do PC), se o motor souber.
    #[serde(default)]
    pub until: Option<String>,
    /// Aparelho da espera ou do aviso, pelo nome cadastrado.
    #[serde(default)]
    pub device_name: Option<String>,
}

impl CampaignProgressEvent {
    /// Evento com os números atuais da campanha e o tipo do estado.
    fn of(campaign: &crate::db::Campaign, status: impl Into<String>, kind: &str) -> Self {
        Self {
            campaign_id: campaign.id,
            campaign_name: campaign.name.clone(),
            sent_count: campaign.sent_count,
            total_contacts: campaign.contacts_count,
            last_contact_phone: String::new(),
            delay_used_ms: 0,
            status: status.into(),
            kind: Some(kind.to_string()),
            until: None,
            device_name: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum SendOutcome {
    Sent,
    SkippedDuplicate,
    NoOnlineDevice,
    SendFailed(String),
}

/// Aviso de espera da campanha: repetido no fim do ciclo enquanto nenhum aparelho libera.
#[derive(Debug, Clone, PartialEq)]
struct WaitNotice {
    status: String,
    kind: &'static str,
    until: Option<String>,
    device_name: Option<String>,
}

impl WaitNotice {
    fn new(status: impl Into<String>, kind: &'static str) -> Self {
        Self { status: status.into(), kind, until: None, device_name: None }
    }

    fn on_device(mut self, device_name: &str) -> Self {
        self.device_name = Some(device_name.to_string());
        self
    }

    fn event(&self, campaign: &crate::db::Campaign) -> CampaignProgressEvent {
        CampaignProgressEvent { until: self.until.clone(), device_name: self.device_name.clone(), ..CampaignProgressEvent::of(campaign, self.status.clone(), self.kind) }
    }
}

/// Liberação daqui a `seconds`, arredondada para o minuto seguinte: (ISO 8601 com o fuso do PC,
/// texto curto: "às 14:06", "amanhã às 08:00" ou "em 05/11 às 08:00").
fn release_at(now: chrono::DateTime<chrono::Local>, seconds: u64) -> (String, String) {
    use chrono::Timelike;
    let at = now + chrono::TimeDelta::try_seconds(seconds.min(30 * 86_400) as i64).unwrap_or_default();
    let at = if at.second() > 0 || at.nanosecond() > 0 {
        at.with_nanosecond(0).and_then(|t| t.with_second(0)).map(|t| t + chrono::TimeDelta::minutes(1)).unwrap_or(at)
    } else { at };
    let label = if at.date_naive() == now.date_naive() {
        format!("às {}", at.format("%H:%M"))
    } else if now.date_naive().succ_opt() == Some(at.date_naive()) {
        format!("amanhã às {}", at.format("%H:%M"))
    } else {
        format!("em {} às {}", at.format("%d/%m"), at.format("%H:%M"))
    };
    (at.to_rfc3339_opts(chrono::SecondsFormat::Secs, false), label)
}

/// Descanso do chip a cada N envios: o aparelho volta sozinho quando o descanso termina.
fn chip_rest_notice(device_name: &str, seconds: u64) -> WaitNotice {
    let (until, label) = release_at(chrono::Local::now(), seconds);
    WaitNotice { until: Some(until), ..WaitNotice::new(format!("Chip em descanso no aparelho {}; libera {}", device_name, label), "chip_rest").on_device(device_name) }
}

/// Limite do chip por hora ou por dia: o aparelho espera; a campanha segue pelos outros aparelhos.
fn chip_limit_notice(device_name: &str, seconds: u64) -> WaitNotice {
    let (until, label) = release_at(chrono::Local::now(), seconds);
    WaitNotice { until: Some(until), ..WaitNotice::new(format!(
        "Aparelho temporariamente indisponível: o chip do aparelho {} atingiu o limite de envios e libera {}. Os outros aparelhos continuam.",
        device_name, label), "chip_limit").on_device(device_name) }
}

/// Teto da rede atingido: a campanha espera a janela da hora ou do dia reabrir.
fn network_cap_notice(seconds: u64) -> WaitNotice {
    let (until, _) = release_at(chrono::Local::now(), seconds);
    WaitNotice { until: Some(until), ..WaitNotice::new("Teto da rede atingido; aguardando a próxima janela.", "network_cap") }
}

/// Freio por respostas: tipo do aviso pelo estado do chip.
fn reply_notice_kind(state: &str) -> &'static str {
    match state {
        "pausado" => "reply_paused",
        "indisponivel" => "reply_unavailable",
        _ => "reply_reduced",
    }
}

/// Último aviso de espera de cada campanha (só é emitido de novo quando muda).
static LAST_NETWORK_WARNING: std::sync::LazyLock<Mutex<HashMap<i32, WaitNotice>>> = std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Contagem atual de enviados da campanha no banco, com reserva na foto da campanha.
fn fresh_sent_count(db: &Database, campaign: &crate::db::Campaign, fallback: i32) -> i32 {
    db.campaign_sent_count(campaign.id).unwrap_or(fallback)
}

fn emit_network_warning(db: &Database, campaign: &crate::db::Campaign, app_handle: &Option<AppHandle>, notice: WaitNotice) {
    let changed = LAST_NETWORK_WARNING.lock().map(|mut m| {
        if m.get(&campaign.id) == Some(&notice) { false } else { m.insert(campaign.id, notice.clone()); true }
    }).unwrap_or(false);
    if changed {
        if let Some(handle) = app_handle {
            let sent_count = fresh_sent_count(db, campaign, campaign.sent_count);
            let _ = handle.emit("campaign-progress", CampaignProgressEvent { sent_count, ..notice.event(campaign) });
        }
    }
}

/// Pausa automática: grava o motivo na campanha (sobrevive ao reinício do app; some ao iniciar de
/// novo), registra no log da empresa e avisa a tela. `device` é o aparelho da tentativa, se houver.
fn pause_campaign_with_reason(db: &Database, campaign: &crate::db::Campaign, app_handle: &Option<AppHandle>, reason: &str, device: Option<&str>) {
    let reason = match device {
        Some(name) if !name.trim().is_empty() => format!("{} (aparelho {})", reason.trim(), name.trim()),
        _ => reason.trim().to_string(),
    };
    let _ = db.pause_campaign_auto(campaign.id, &reason);
    db.queue_add_log(campaign.company_id, "warning", "Disparador", &format!("Campanha \"{}\" pausada: {}", campaign.name, reason));
    if let Some(handle) = app_handle {
        let sent_count = fresh_sent_count(db, campaign, campaign.sent_count);
        let event = CampaignProgressEvent::of(campaign, format!("Campanha pausada: {}", reason), "auto_paused");
        let _ = handle.emit("campaign-progress", CampaignProgressEvent { sent_count, device_name: device.map(str::to_string), ..event });
    }
}

/// Mensagem que não pode sair como está pausa a campanha com o motivo, porque alguém precisa mudar
/// o texto: link para contato novo ou mais partes que o teto da rede. Devolve se pausou.
fn pause_for_message(db: &Database, campaign: &crate::db::Campaign, app_handle: &Option<AppHandle>, message: &str) -> bool {
    // Sem prova confiável de conversa anterior, tratar o contato como novo.
    if contains_link(message) {
        pause_campaign_with_reason(db, campaign, app_handle, "Remova links da primeira mensagem para contatos novos.", None);
        return true;
    }
    // Mensagem com mais partes que o teto nunca cabe numa janela: pausa em vez de repetir sem fim.
    if let Ok((hourly, daily)) = db.network_limits() {
        if let Some(reason) = parts_over_network_limit(AdbManager::split_human_parts(message).len(), hourly, daily) {
            pause_campaign_with_reason(db, campaign, app_handle, &reason, None);
            return true;
        }
    }
    false
}

/// Documento neutro para contato sem CPF/CNPJ: a rota de supressões exige 11 ou 14 dígitos; com ele a
/// decisão fica só pelas marcas do próprio telefone (o contato vai sozinho na consulta).
pub(crate) const DOC_SEM_DOCUMENTO: &str = "00000000000";

/// CPF/CNPJ do contato pelas colunas extras da planilha (CNPJ, CPF, DOCUMENTO...); sem ele, o neutro.
pub(crate) fn contact_document(contact: &crate::db::Contact) -> String {
    let mut chaves: Vec<&String> = contact.extra_fields.keys().collect();
    chaves.sort();
    for k in chaves {
        let up = k.to_uppercase();
        if up.contains("CNPJ") || up.contains("CPF") || up.contains("DOCUMENTO") {
            let d: String = contact.extra_fields[k].chars().filter(|c| c.is_ascii_digit()).collect();
            if d.len() == 11 || d.len() == 14 { return d; }
        }
    }
    DOC_SEM_DOCUMENTO.to_string()
}

/// Telefone no formato da rota (55 + DDD + número); fora de 10 a 13 dígitos não há consulta.
pub(crate) fn suppression_phone(phone: &str) -> Option<String> {
    let d: String = phone.chars().filter(|c| c.is_ascii_digit()).collect();
    match d.len() {
        10 | 11 => Some(format!("55{}", d)),
        12 | 13 if d.starts_with("55") => Some(d),
        _ => None,
    }
}

/// Decisão por contato a partir da resposta da rota. Err = resposta sem o documento ou sem o telefone
/// pedido (falha fechada). Ok(Some) = suprimido, com o motivo (sem dado pessoal).
pub(crate) fn contact_suppression_reason(
    res: &HashMap<String, crate::live_cadence::VpsSuppressionResult>, doc: &str, phone: &str,
) -> Result<Option<String>, String> {
    let item = res.get(doc).ok_or("a rota não respondeu pelo contato")?;
    let alvo = Database::opt_out_key(phone);
    let flags = item.telefones.iter().find(|(t, _)| !alvo.is_empty() && Database::opt_out_key(t) == alvo)
        .map(|(_, f)| f).ok_or("a rota não respondeu pelo telefone")?;
    let mut motivos = Vec::new();
    if flags.optout { motivos.push("optout".to_string()); }
    if flags.arquivada { motivos.push("arquivada".to_string()); }
    if flags.aguardando_humano { motivos.push("aguardando_humano".to_string()); }
    if flags.conversa_ativa { motivos.push("conversa_ativa".to_string()); }
    if motivos.is_empty() && doc != DOC_SEM_DOCUMENTO && item.cnpj_suprimido {
        let m = if item.motivos_cnpj.is_empty() { "suprimido".to_string() } else { item.motivos_cnpj.join(",") };
        motivos.push(format!("cnpj:{}", m));
    }
    Ok(if motivos.is_empty() { None } else { Some(motivos.join("+")) })
}

/// Consulta a rota oficial de supressões (`/api/desktop/regua/supressoes`) só para este contato.
async fn check_contact_suppression(contact: &crate::db::Contact) -> Result<Option<String>, String> {
    let phone = suppression_phone(&contact.phone).ok_or("telefone fora do formato da consulta")?;
    let doc = contact_document(contact);
    let cfg = crate::config::load_config();
    let base = crate::live_cadence::hub_base_url(&cfg.hub_address)?;
    let res = crate::live_cadence::fetch_vps_suppressions(&base, &cfg.hub_token, crate::live_cadence::JANELA_CONVERSA_DIAS,
        &[(doc.clone(), vec![phone.clone()])]).await?;
    contact_suppression_reason(&res, &doc, &phone)
}

/// Sequência cortada (item 223, 09/12). "PARCIAL: i/n partes enviadas; ..." com i >= 1 e sem dúvida
/// sobre a parte seguinte = as i primeiras partes saíram e as outras não: devolve Some(i).
/// Qualquer INCERTO (a parte seguinte pode ter saído) ou formato estranho = None (revisão).
pub(crate) fn delivered_parts(error: &str) -> Option<u32> {
    let rest = error.strip_prefix("PARCIAL:")?.trim_start();
    if error.contains("INCERTO:") { return None; }
    let (count, tail) = rest.split_once('/')?;
    let sent: u32 = count.trim().parse().ok()?;
    let total: u32 = tail.split_whitespace().next()?.parse().ok()?;
    (sent >= 1 && sent < total).then_some(sent)
}

/// Grava o corte da sequência: "incomplete" com as partes entregues, ou "partial" quando há dúvida.
/// Nenhum dos dois conta como enviado.
async fn mark_cut_send(db: &Arc<Database>, contact_id: i32, error: &str) {
    let db = db.clone();
    let parts = delivered_parts(error);
    let _ = spawn_blocking(move || match parts {
        Some(n) => db.mark_contact_incomplete(contact_id, n),
        None => db.update_contact_status(contact_id, "partial"),
    }).await;
}

/// Envio feito sem registro no banco: o contato vai para revisão (nunca reenvia) e a campanha pausa,
/// porque alguém precisa olhar o banco.
fn pause_unrecorded_send(db: &Database, campaign: &crate::db::Campaign, app_handle: &Option<AppHandle>, contact_id: i32, device: Option<&str>) {
    let _ = db.update_contact_status(contact_id, "partial");
    pause_campaign_with_reason(db, campaign, app_handle, "Falha ao registrar envio; contato requer revisão.", device);
}

fn device_serial(d: &crate::db::Device) -> &str {
    d.current_adb_address.as_deref().filter(|a| !a.trim().is_empty()).unwrap_or(&d.serial)
}

fn typing_block_reason(db: &Database, device: &crate::db::Device) -> Option<String> {
    db.typing_block_reason(&crate::typing_quality::device_key(device))
        .unwrap_or_else(|_| Some("pausado: guarda da digitação indisponível".into()))
}

fn device_ready_for_campaign(d: &crate::db::Device, campaign: &crate::db::Campaign) -> bool {
    if d.status != "online" || d.company_id != campaign.company_id {
        return false;
    }
    let serial = device_serial(d);
    let cooling_down = DEVICE_UNAVAILABLE_UNTIL.lock()
        .map(|m| m.get(serial).map(|t| *t > Instant::now()).unwrap_or(false))
        .unwrap_or(true);
    !cooling_down && campaign.device_ids.iter().any(|id| {
        d.esfera_device_id.as_deref() == Some(id.as_str()) || d.serial == *id
    })
}

/// Aparelhos da campanha que podem enviar agora: online e fora de qualquer espera (descanso do freio,
/// chip banido, trava...). Lista vazia: a campanha segue `running` e espera um aparelho voltar.
#[cfg(test)]
fn devices_ready_for(campaign: &crate::db::Campaign, devices: Vec<crate::db::Device>) -> Vec<crate::db::Device> {
    devices.into_iter().filter(|d| device_ready_for_campaign(d, campaign)).collect()
}

/// O keepalive roda 20 comandos e religa o agente: nunca em aparelho ocupado nem online em campanha
/// rodando (sem saber das campanhas, também não). Aparelho offline continua sendo recuperado.
fn keepalive_allowed(device: &crate::db::Device, running: Option<&[crate::db::Campaign]>, busy: bool) -> bool {
    if busy {
        return false;
    }
    device.status != "online"
        || running.is_some_and(|campaigns| !campaigns.iter().any(|c| c.device_ids.iter().any(|id| {
            device.esfera_device_id.as_deref() == Some(id.as_str()) || device.serial == *id
        })))
}

/// Monta o plano de trabalho por aparelho: cada aparelho pronto recebe suas campanhas ordenadas por id.
fn device_work_plan(campaigns: &[crate::db::Campaign], devices: &[crate::db::Device]) -> Vec<(crate::db::Device, Vec<crate::db::Campaign>)> {
    let mut seen_devices = std::collections::HashSet::new();
    let mut seen_phones = std::collections::HashSet::new();
    let mut plan = Vec::new();
    for device in devices {
        if !seen_devices.insert(device.id) {
            continue;
        }
        let mut matched: Vec<crate::db::Campaign> = campaigns
            .iter()
            .filter(|c| device_ready_for_campaign(device, c))
            .cloned()
            .collect();
        if matched.is_empty() {
            continue;
        }
        // Duas linhas do cadastro para o mesmo celular nunca digitam juntas.
        let phone_keys: Vec<String> = [device.esfera_device_id.as_deref().unwrap_or(""), device_serial(device)]
            .iter().map(|k| k.trim().to_uppercase()).filter(|k| !k.is_empty()).collect();
        if phone_keys.iter().any(|k| seen_phones.contains(k)) {
            continue;
        }
        seen_phones.extend(phone_keys);
        matched.sort_by_key(|c| c.id);
        plan.push((device.clone(), matched));
    }
    plan
}

/// Como terminou o tratamento do erro de um envio que não saiu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Settled {
    /// Campanha pausada com o motivo: alguém precisa mudar o texto ou o banco.
    Paused,
    /// Só o aparelho saiu da fila; a campanha segue `running` e o contato continua pendente.
    Benched,
    /// Erro do contato ou do envio: segue o tratamento de sempre (falha, parcial, sem WhatsApp...).
    Open,
}

/// Tira só o aparelho da fila por `seconds` e avisa a tela; a campanha não pausa e o contato
/// continua pendente, sem contar falha.
fn bench_device(db: &Database, campaign: &crate::db::Campaign, app_handle: &Option<AppHandle>, serial: &str, seconds: u64, notice: WaitNotice) {
    let reason = if notice.status.contains("freio de falhas") { "freio de falhas" }
        else if notice.status.contains("fora da fila") { "chip fora da fila" }
        else if notice.kind == "chip_rest" { "descanso do chip" }
        else if notice.kind == "chip_limit" { "limite do chip" }
        else { "aparelho indisponível" };
    mark_device_unavailable_for(serial, seconds, reason);
    emit_network_warning(db, campaign, app_handle, notice);
}

/// Erro de um envio que não saiu, pelo que ele pede. Pausa a campanha só quando alguém precisa mudar
/// o texto ou o banco (mensagem maior que o teto, falha ao gravar depois do envio). Freio de falhas,
/// chip banido ou restrito e trava do aparelho tiram só o aparelho da fila: a campanha segue com os
/// outros e, sem nenhum, continua `running` esperando um aparelho voltar.
fn settle_send_error(db: &Database, campaign: &crate::db::Campaign, app_handle: &Option<AppHandle>, serial: &str, device_id: i32, device_name: Option<&str>, error: &str) -> Settled {
    if let Some(reason) = error.strip_prefix("PARTES:") {
        pause_campaign_with_reason(db, campaign, app_handle, reason.trim(), device_name);
        return Settled::Paused;
    }
    if error.starts_with(REGISTRO_FALHOU) {
        pause_campaign_with_reason(db, campaign, app_handle, error, device_name);
        return Settled::Paused;
    }
    if !["FREIO:", "TRAVA:", "CONTA_RESTRITA:"].iter().any(|code| error.starts_with(code)) {
        return Settled::Open;
    }
    let name = device_name.map(str::trim).filter(|n| !n.is_empty()).unwrap_or(serial);
    let chip = db.get_chips(device_id).into_iter().next();
    if error.starts_with("FREIO:") {
        // Descanso de 30, 60 ou 120 min (ou até amanhã) gravado no banco; a fila confere de novo a cada
        // 5 min e o aparelho volta sozinho quando ele acaba (o freio zera nessa hora).
        match chip.as_ref().map(|c| db.start_chip_brake_rest(c.id)) {
            Some(Ok(rest)) => {
                let notice = brake_rest_notice(name, rest);
                db.queue_add_log(campaign.company_id, "warning", "Disparador", &format!("Campanha \"{}\": {} ({}ª vez hoje). {}",
                    campaign.name, notice.status, rest.count, error.trim_start_matches("FREIO:").trim()));
                bench_device(db, campaign, app_handle, serial, rest.seconds.min(CHIP_WAIT_RECHECK_SECS), notice);
            }
            // Sem gravar o descanso, o aparelho tenta de novo em 1 min (o freio continua barrando o chip).
            other => {
                eprintln!("[DISPATCHER] Descanso do freio não gravado para o aparelho {}: {:?}", name, other.map(|r| r.err()));
                bench_device(db, campaign, app_handle, serial, DEVICE_TRAVA_RETRY_SECS, device_trava_notice(name, "TRAVA: freio de falhas acionado"));
            }
        }
        return Settled::Benched;
    }
    if error.starts_with("CONTA_RESTRITA:") {
        // Dono 14/12: se outro WhatsApp do aparelho está livre, o chip não foi banido no envio e o
        // aparelho segue por ele; só o WhatsApp restrito fica de fora.
        if chip.as_ref().is_some_and(|c| !chip_out_of_queue(c)) && !db.banned_whatsapps(device_id).is_empty() {
            let pkg = AdbManager::last_send_target(serial).map(|(p, _)| p).unwrap_or("WhatsApp");
            db.queue_add_log(campaign.company_id, "warning", "Disparador", &format!(
                "Campanha \"{}\": no aparelho {} o {} indica conta restrita ou banida e fica fora por {} h; o aparelho segue enviando pelo outro WhatsApp.",
                campaign.name, name, pkg, AUTO_BAN_HOURS));
            bench_device(db, campaign, app_handle, serial, 5, device_trava_notice(name, "WhatsApp restrito; trocando para o outro WhatsApp do aparelho"));
            return Settled::Benched;
        }
        // O chip precisa ficar marcado como banido (regravar é idempotente): sem a marca, o aparelho
        // voltaria à fila numa conta restrita. Sem conseguir gravar, falha fechada: pausa a campanha.
        let marked = match chip.as_ref() {
            Some(c) => db.auto_ban_chip(c.id, AUTO_BAN_HOURS),
            None => Err("aparelho sem linha cadastrada".to_string()),
        };
        if let Err(e) = marked {
            pause_campaign_with_reason(db, campaign, app_handle, &format!(
                "CONTA_RESTRITA: o WhatsApp indica conta restrita ou banida e não foi possível marcar o chip como banido ({}); confira o aparelho antes de retomar", e), Some(name));
            return Settled::Paused;
        }
        db.queue_add_log(campaign.company_id, "warning", "Disparador", &format!(
            "Campanha \"{}\": aparelho {} fora da fila; o WhatsApp indica conta restrita ou banida (chip marcado como banido por {} h; volta sozinho se a tela não mostrar mais o aviso). A campanha segue com os outros aparelhos.",
            campaign.name, name, AUTO_BAN_HOURS));
        bench_device(db, campaign, app_handle, serial, CHIP_WAIT_RECHECK_SECS, chip_out_notice(name, "o WhatsApp indica conta restrita ou banida"));
        return Settled::Benched;
    }
    match chip.filter(chip_out_of_queue) {
        Some(c) => bench_device(db, campaign, app_handle, serial, CHIP_WAIT_RECHECK_SECS, chip_out_notice(name, &chip_block_reason(&c))),
        None => {
            let seconds = if error.starts_with(CHIP_CADASTRO) { DEVICE_SETUP_RETRY_SECS } else { DEVICE_TRAVA_RETRY_SECS };
            bench_device(db, campaign, app_handle, serial, seconds, device_trava_notice(name, error))
        }
    }
    Settled::Benched
}

/// Antes da vez na rede: aparelho com o chip banido ou restrito no cadastro, ou descansando pelo freio
/// de falhas, sai da fila (a campanha segue). O fim do descanso zera o freio do chip e o aparelho volta
/// sozinho; o chip banido só volta quando for liberado no cadastro. Devolve se o aparelho saiu.
fn bench_before_send(db: &Database, campaign: &crate::db::Campaign, app_handle: &Option<AppHandle>, serial: &str, device_id: i32, device_name: &str) -> bool {
    let Some(mut chip) = db.get_chips(device_id).into_iter().next() else { return false; };
    // Item 223 (10/12): banimento automático vencido só libera depois de reconferir a tela do WhatsApp.
    if chip_out_of_queue(&chip) && db.auto_ban_due(chip.id) {
        match recheck_restricted_account(serial) {
            Some(false) => {
                if db.release_auto_ban(chip.id).unwrap_or(false) {
                    db.queue_add_log(campaign.company_id, "info", "Disparador", &format!(
                        "Aparelho {}: banimento automático vencido; a tela do WhatsApp foi reconferida sem aviso de conta restrita e o chip voltou à fila.", device_name));
                }
                if let Some(fresh) = db.get_chips(device_id).into_iter().next() { chip = fresh; }
            }
            Some(true) => {
                let _ = db.auto_ban_chip(chip.id, AUTO_BAN_HOURS);
                db.queue_add_log(campaign.company_id, "warning", "Disparador", &format!(
                    "Aparelho {}: o WhatsApp continua mostrando conta restrita ou banida; fora da fila por mais {} h.", device_name, AUTO_BAN_HOURS));
            }
            None => {}
        }
    }
    if chip_out_of_queue(&chip) {
        bench_device(db, campaign, app_handle, serial, CHIP_WAIT_RECHECK_SECS, chip_out_notice(device_name, &chip_block_reason(&chip)));
        return true;
    }
    match db.chip_brake_rest(chip.id) {
        Ok(Some(rest)) => {
            bench_device(db, campaign, app_handle, serial, rest.seconds.min(CHIP_WAIT_RECHECK_SECS), brake_rest_notice(device_name, rest));
            true
        }
        // Erro ao ler segue para o envio: o freio em `reserve_attempt` continua barrando o chip.
        Ok(None) | Err(_) => false,
    }
}

/// Freio de falhas: o aparelho descansa e volta sozinho, sem pausar a campanha.
fn brake_rest_notice(device_name: &str, rest: crate::db::BrakeRest) -> WaitNotice {
    let (until, label) = release_at(chrono::Local::now(), rest.seconds);
    let status = if rest.count >= 4 {
        format!("Aparelho {} descansando até amanhã pelo freio de falhas ({}ª vez hoje); volta sozinho amanhã", device_name, rest.count)
    } else {
        format!("Aparelho {} descansando {} min pelo freio de falhas; volta sozinho {}", device_name, rest.seconds.div_ceil(60), label)
    };
    WaitNotice { until: Some(until), ..WaitNotice::new(status, "chip_rest").on_device(device_name) }
}

/// Situação do chip no cadastro, para o aviso (nunca "chip pausado": a tela lê esse texto como o
/// aviso do freio por respostas).
fn chip_block_reason(chip: &crate::db::Chip) -> String {
    match chip.status.as_str() {
        "banido" => "chip banido no cadastro".to_string(),
        s if s.starts_with("restrito") => "chip restrito no cadastro".to_string(),
        "pausado" => "chip em pausa no cadastro".to_string(),
        "livre" => "chip com restrição no cadastro".to_string(),
        s => format!("chip indisponível no cadastro ({})", s),
    }
}

/// Chip banido ou restrito: só este aparelho sai da fila e volta quando o chip for liberado.
fn chip_out_notice(device_name: &str, reason: &str) -> WaitNotice {
    WaitNotice::new(format!(
        "Aparelho {} fora da fila: {}. Os outros aparelhos continuam; ele volta sozinho quando o chip for liberado na tela Aparelhos.",
        device_name, reason), "device_unavailable").on_device(device_name)
}

/// Trava do aparelho que não é do chip: ele tenta de novo em 1 min; o contato continua pendente.
fn device_trava_notice(device_name: &str, error: &str) -> WaitNotice {
    let reason = error.trim_start_matches("TRAVA:").trim().trim_end_matches('.');
    WaitNotice::new(format!(
        "Aparelho temporariamente indisponível: {}. Tentando outro aparelho; o contato continua pendente.", reason),
        "device_unavailable").on_device(device_name)
}

/// Resultado de tentar atender uma campanha no turno de um aparelho.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DispatchStep {
    /// Chegou ao envio (enviou ou tentou enviar): grava esta campanha como última e encerra o turno.
    Attempted,
    /// Contato resolvido sem usar o aparelho (já enviado, descadastrado, sem WhatsApp, pausa do texto):
    /// encerra o turno sem consumir a vez da campanha.
    ResolvedWithoutDevice,
    /// Sem contato livre nesta campanha: passa para a próxima campanha do aparelho.
    NoFreeContact,
    /// Trava do aparelho ou global: encerra o turno sem consumir a vez da campanha.
    Blocked,
}

/// Conclui a campanha uma única vez quando não há pendente nem contato reivindicado.
async fn try_complete_campaign_with(
    registry: &Arc<Mutex<ClaimRegistry>>,
    db_arc: &Arc<Database>,
    app_handle: &Option<AppHandle>,
    campaign: &crate::db::Campaign,
) -> bool {
    let Some(_guard) = begin_campaign_completion(registry, campaign.id) else {
        return false;
    };
    let db = db_arc.clone();
    let campaign_id = campaign.id;
    let should_complete = spawn_blocking(move || {
        let still_running = db
            .get_running_campaigns()
            .map(|list| list.iter().any(|c| c.id == campaign_id))
            .unwrap_or(false);
        still_running && !db.has_pending_contact(campaign_id)
    })
    .await
    .unwrap_or(false);
    if !should_complete {
        return false;
    }
    if registry.lock().unwrap_or_else(|e| e.into_inner()).has_claimed_for_campaign(campaign.id) {
        return false;
    }
    let db_done = db_arc.clone();
    let marked = spawn_blocking(move || db_done.set_campaign_status(campaign_id, "completed").is_ok())
        .await
        .unwrap_or(false);
    if !marked {
        return false;
    }
    cleanup_campaign_contacts(db_arc.clone(), campaign.company_id, campaign.device_ids.clone());
    if let Some(ref handle) = app_handle {
        let sent_count = fresh_sent_count(db_arc, campaign, campaign.sent_count);
        let _ = handle.emit(
            "campaign-progress",
            CampaignProgressEvent {
                sent_count,
                ..CampaignProgressEvent::of(campaign, "completed", "completed")
            },
        );
    }
    true
}

/// Manutenção de campanha running sem nenhum aparelho pronto e sem contato em andamento.
async fn maintain_campaign_without_device(
    db_arc: Arc<Database>,
    app_handle: Option<AppHandle>,
    campaign: crate::db::Campaign,
) {
    let db = db_arc.clone();
    let cid = campaign.id;
    let pending = match spawn_blocking(move || db.try_get_pending_contacts(cid, 1)).await {
        Ok(Ok(v)) => v,
        Ok(Err(error)) => {
            eprintln!("[DISPATCHER DB] Falha ao buscar contato da campanha {}: {}", campaign.id, error);
            sleep(Duration::from_secs(5)).await;
            return;
        }
        Err(error) => {
            eprintln!("[DISPATCHER DB] Falha na tarefa de busca da campanha {}: {}", campaign.id, error);
            sleep(Duration::from_secs(5)).await;
            return;
        }
    };
    if pending.is_empty() {
        if try_complete_campaign_with(&CONTACT_CLAIMS, &db_arc, &app_handle, &campaign).await {
            Dispatcher::wake();
        }
        return;
    }
    if let Some(ref handle) = app_handle {
        let sent_count = fresh_sent_count(&db_arc, &campaign, campaign.sent_count);
        let state = LAST_NETWORK_WARNING.lock().ok()
            .and_then(|m| m.get(&campaign.id).map(|n| n.event(&campaign)))
            .unwrap_or_else(|| CampaignProgressEvent::of(&campaign, "waiting_device", "device_offline"));
        let progress = CampaignProgressEvent {
            sent_count,
            last_contact_phone: pending[0].phone.clone(),
            ..state
        };
        let _ = handle.emit("campaign-progress", progress);
    }
    // O aviso repete no ritmo da campanha, sem encher o console; aparelho que volta entra pelo laço.
    sleep(Duration::from_secs(campaign.delay_min.max(15) as u64)).await;
}

/// Texto pronto para este contato: o guardado da tentativa anterior, o pré-carregado ou um novo. None =
/// campanha que só envia com IA e a IA não gerou o texto; a campanha sai daqui pausada com o motivo.
async fn prepare_or_pause(
    db_arc: &Arc<Database>,
    campaign: &crate::db::Campaign,
    next_contact: &crate::db::Contact,
    app_handle: &Option<AppHandle>,
) -> Option<String> {
    // Mantém a mesma variação quando a tentativa volta sem enviar, sem apagar contatos reivindicados por outro aparelho.
    let fingerprint = campaign_fingerprint(campaign);
    let cached = RETRY_MESSAGES.lock().ok().and_then(|mut m| {
        let reg = CONTACT_CLAIMS.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|&(campaign_id, contact_id), _| {
            campaign_id != campaign.id || contact_id == next_contact.id || reg.is_contact_claimed(campaign_id, contact_id)
        });
        drop(reg);
        m.get(&(campaign.id, next_contact.id))
            .filter(|(fp, name, _)| *fp == fingerprint && *name == next_contact.contact_name)
            .map(|(_, _, text)| text.clone())
    });
    // Mensagem: usa a pré-carregada durante a pausa do contato anterior, se houver.
    let prefetched = if cached.is_none() { PREFETCHED_MESSAGES.lock().ok().and_then(|mut m| m.remove(&(campaign.id, next_contact.id))) } else { None };
    if let Some(text) = cached { return Some(text); }
    let da_pre_carga = prefetched.is_some();
    let mut built = match prefetched {
        // Só vale se a campanha não mudou desde a pré-carga (texto, spintax, IA). Se a IA
        // ainda está enchendo o banco, espera essa pré-carga em vez de refazer do zero.
        Some((fp, handle)) if fp == fingerprint => match handle.await {
            Ok(m) => {
                println!("[DISPATCHER] Mensagem de {} já estava pronta (pré-carregada).", next_contact.phone);
                m
            }
            Err(_) => build_message(db_arc.clone(), campaign.clone(), next_contact.clone(), app_handle.clone()).await,
        },
        Some((_, handle)) => {
            handle.abort();
            println!("[DISPATCHER] Campanha editada depois da pré-carga: refazendo a mensagem de {}.", next_contact.phone);
            build_message(db_arc.clone(), campaign.clone(), next_contact.clone(), app_handle.clone()).await
        }
        None => build_message(db_arc.clone(), campaign.clone(), next_contact.clone(), app_handle.clone()).await,
    };
    // A pré-carga falhou minutos atrás; a IA pode ter voltado. Só ela ganha uma segunda chance.
    if built.ai_error.is_some() && da_pre_carga {
        built = build_message(db_arc.clone(), campaign.clone(), next_contact.clone(), app_handle.clone()).await;
    }
    if let Some(falha) = built.ai_error.take() {
        pause_campaign_with_reason(db_arc, campaign, app_handle, &ai_required_reason(&falha), None);
        return None;
    }
    // A IA atrasou e a variação ficou pronta depois: troca o original por ela.
    let built = upgrade_fallback(campaign, next_contact, built);
    // O original não fica guardado para a nova tentativa: ela espera a IA de novo.
    if !built.fallback {
        if let Ok(mut m) = RETRY_MESSAGES.lock() {
            m.insert((campaign.id, next_contact.id), (fingerprint, next_contact.contact_name.clone(), built.text.clone()));
        }
    }
    Some(built.text)
}

/// Trata um contato já reivindicado para `target_device`. A reivindicação vive até o fim do
/// tratamento (inclusive `record_contact_send_failure` após a pausa).
async fn dispatch_claimed_contact(
    db_arc: Arc<Database>,
    app_handle: Option<AppHandle>,
    campaign: crate::db::Campaign,
    target_device: crate::db::Device,
    next_contact: crate::db::Contact,
    _claim: ContactClaim,
) -> DispatchStep {
    let lookup_started = Instant::now();
    let phone = next_contact.phone.clone();
    let phone_check = phone.clone();
    let db_check = db_arc.clone();
    let already_sent = match spawn_blocking(move || db_check.try_was_already_sent(&phone_check, campaign.id)).await {
        Ok(Ok(v)) => v,
        Ok(Err(error)) => {
            eprintln!("[DISPATCHER DB] Falha na deduplicação da campanha {}: {}", campaign.id, error);
            sleep(Duration::from_secs(1)).await;
            return DispatchStep::Blocked;
        }
        Err(error) => {
            eprintln!("[DISPATCHER DB] Falha na tarefa de deduplicação da campanha {}: {}", campaign.id, error);
            sleep(Duration::from_secs(1)).await;
            return DispatchStep::Blocked;
        }
    };

    if already_sent {
        let db2 = db_arc.clone();
        let cid = next_contact.id;
        let _ = spawn_blocking(move || db2.update_contact_status(cid, "already_sent")).await;
        return DispatchStep::ResolvedWithoutDevice;
    }

    // Descadastro: quem pediu para não receber nunca recebe (política do WhatsApp + LGPD).
    if db_arc.is_opted_out(campaign.company_id, &phone) {
        let db2 = db_arc.clone();
        let cid = next_contact.id;
        let _ = spawn_blocking(move || db2.update_contact_status(cid, "opt_out")).await;
        println!("[DISPATCHER] {} está descadastrado; contato pulado.", phone);
        return DispatchStep::ResolvedWithoutDevice;
    }

    // Lista "não disparar": número já identificado sem WhatsApp não é tentado de novo.
    if db_arc.is_no_whatsapp(campaign.company_id, &phone) {
        let db2 = db_arc.clone();
        let cid = next_contact.id;
        let _ = spawn_blocking(move || db2.update_contact_status(cid, "no_whatsapp")).await;
        println!("[DISPATCHER] {} não tem WhatsApp (lista não disparar); contato pulado.", phone);
        return DispatchStep::ResolvedWithoutDevice;
    }

    // Item 223 (09/12): supressões da VPS (retorno_ia, SAIR da Marcela e do disparo, arquivada, conversa
    // ativa ou com pessoa no VERITAS) conferidas por contato, imediatamente antes de cada envio.
    // Falha fechada: sem resposta da rota (depois de uma 2ª tentativa) a campanha pausa e nada sai.
    let mut verdict = check_contact_suppression(&next_contact).await;
    if verdict.is_err() {
        sleep(Duration::from_secs(3)).await;
        verdict = check_contact_suppression(&next_contact).await;
    }
    match verdict {
        Ok(None) => {}
        Ok(Some(motivo)) => {
            let db2 = db_arc.clone();
            let cid = next_contact.id;
            let _ = spawn_blocking(move || db2.update_contact_status(cid, "suprimido")).await;
            println!("[DISPATCHER] Contato {} da campanha {} suprimido na VPS ({}); pulado.", cid, campaign.id, motivo);
            return DispatchStep::ResolvedWithoutDevice;
        }
        Err(e) => {
            pause_campaign_with_reason(&db_arc, &campaign, &app_handle,
                &format!("Supressões indisponíveis ({}); nenhum envio sai sem essa conferência.", e), None);
            return DispatchStep::Blocked;
        }
    }

    // Horário de envio: seg-sex 8h-20h, sáb 8h-14h, domingo não (CDC art. 71: descanso e lazer).
    if !within_send_window() {
        if let Some(ref handle) = app_handle {
            let until = send_window_state_at(chrono::Local::now().naive_local()).2
                .and_then(|t| chrono::TimeZone::from_local_datetime(&chrono::Local, &t).earliest())
                .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, false));
            let sent_count = fresh_sent_count(&db_arc, &campaign, campaign.sent_count);
            let _ = handle.emit("campaign-progress", CampaignProgressEvent {
                sent_count,
                until,
                ..CampaignProgressEvent::of(&campaign, "waiting_window", "window")
            });
        }
        sleep(Duration::from_secs(60)).await;
        return DispatchStep::Blocked;
    }
    let lookup_ms = lookup_started.elapsed().as_millis();
    let preparation_started = Instant::now();

    // Campanha que só envia com IA e a IA falhou: pausada com o motivo, contato ainda pendente.
    let Some(message_to_send) = prepare_or_pause(&db_arc, &campaign, &next_contact, &app_handle).await else {
        return DispatchStep::Blocked;
    };
    // Botão ligado com este contato já em preparo: o texto pronto não veio da IA, refaz na próxima volta.
    if !campaign.requires_ai() && db_arc.campaign_requires_ai(campaign.id).unwrap_or(true) {
        sleep(Duration::from_secs(1)).await;
        return DispatchStep::Blocked;
    }

    // Trava final do corpo, antes de reservar chip: marcador sem valor (ou link vindo da
    // planilha) bloqueia só este contato, sem digitar e sem gastar cota do chip.
    let message_to_send = match finalize_contact_message(&message_to_send, &next_contact) {
        Ok(text) => text,
        Err(reason) if !contains_link(&message_to_send) || sheet_has_link(&next_contact) => {
            let db2 = db_arc.clone();
            let (cid, camp_id, reason2) = (next_contact.id, campaign.id, reason.clone());
            let _ = spawn_blocking(move || db2.mark_contact_blocked_missing_var(cid, camp_id, &reason2)).await;
            if let Ok(mut m) = RETRY_MESSAGES.lock() { m.remove(&(campaign.id, next_contact.id)); }
            let note = format!("Contato #{} bloqueado na campanha \"{}\": {}", next_contact.id, campaign.name, reason);
            println!("[DISPATCHER] {}", note);
            db_arc.queue_add_log(campaign.company_id, "warning", "Disparador", &note);
            if let Some(ref handle) = app_handle {
                let _ = handle.emit("campaign-progress", CampaignProgressEvent::of(&campaign, note, "blocked_missing_var"));
            }
            return DispatchStep::ResolvedWithoutDevice;
        }
        // Link do próprio texto da campanha (ou da IA): segue para a pausa logo abaixo.
        Err(_) => message_to_send,
    };

    // Link para contato novo ou mais partes que o teto: pausa, alguém precisa mudar o texto.
    if pause_for_message(&db_arc, &campaign, &app_handle, &message_to_send) {
        return DispatchStep::ResolvedWithoutDevice;
    }

    let preparation_ms = preparation_started.elapsed().as_millis();
    let send_started = Instant::now();
    // Regra da empresa: nenhuma mensagem pode citar valores (nem quando a IA falha e volta o original).
    use rand::Rng;
    let low = (campaign.delay_min * 1000).max(1000);
    // Dono 03/12: a pausa é a faixa da campanha (ex.: 8 a 15 s), sem o antigo "no mínimo 2× o mínimo".
    let high = (campaign.delay_max * 1000).max(low);
    let base_delay_ms = rand::thread_rng().gen_range(low..=high);
    let mut ritmo_reduzido = false;
    let mut reply_warning = false;
    // Aparelho escolhido nesta tentativa (nome cadastrado), para o motivo de uma pausa.
    let mut attempt_device: Option<String> = None;
    // Aparelho que efetivamente enviou, para o gerenciador de rede fechar o lote dele.
    let mut send_device_id: i32 = 0;
    let mut send_serial = String::new();
    let mut reached_send = false;
    // Item 223 (10/12): tentativa em que nada foi digitado na conversa não paga a pausa de proteção.
    let mut nothing_typed = false;
    let outcome = if AiEngine::has_money(&message_to_send) {
        eprintln!("[DISPATCHER] Envio bloqueado para {}: a mensagem cita valores.", phone);
        SendOutcome::SendFailed("Mensagem cita valores (proibido)".to_string())
    } else {
        let serial = device_serial(&target_device).to_string();
        let device_id = target_device.id;
        send_device_id = device_id;
        send_serial = serial.clone();
        // Gerenciador central de rede: aparelho com rota pausada (vazamento ou pausa
        // manual) sai desta rodada; os demais aparelhos seguem normalmente.
        if typing_block_reason(&db_arc, &target_device).is_some() {
            return DispatchStep::Blocked;
        }
        if let Some(reason) = db_arc.network_send_block_reason(device_id) {
            mark_device_unavailable(&serial, 30);
            emit_network_warning(&db_arc, &campaign, &app_handle, WaitNotice::new(
                format!("Rede deste aparelho pausada: {}", reason), "network_paused")
                .on_device(&target_device.name));
            sleep(Duration::from_secs(2)).await;
            return DispatchStep::Blocked;
        }
        // Portão pré-lote: antes de começar um lote novo, a rota do aparelho
        // isolado é verificada de dentro dele (IP público, integridade e
        // disponibilidade). Sem prova, só este aparelho sai da rodada.
        {
            let db_pre = db_arc.clone();
            let serial_pre = serial.clone();
            let company_pre = campaign.company_id;
            let liberado = spawn_blocking(move || {
                let probe = crate::network_manager::AdbRouteProbe;
                crate::network_manager::ensure_route_before_batch(&db_pre, device_id, &serial_pre, company_pre, &probe)
            }).await.unwrap_or(false);
            if !liberado {
                let reason = db_arc.network_send_block_reason(device_id)
                    .unwrap_or_else(|| "rota de saída não pôde ser verificada".to_string());
                mark_device_unavailable(&serial, 60);
                emit_network_warning(&db_arc, &campaign, &app_handle, WaitNotice::new(
                    format!("Rede deste aparelho pausada: {}", reason), "network_paused")
                    .on_device(&target_device.name));
                sleep(Duration::from_secs(2)).await;
                return DispatchStep::Blocked;
            }
        }
        attempt_device = Some(target_device.name.clone());
        // Atualiza a capacidade de captura antes de avaliar uma amostra antiga.
        let db_capture = db_arc.clone();
        let serial_capture = serial.clone();
        let company_capture = campaign.company_id;
        if !spawn_blocking(move || import_opt_out_from_device(&db_capture, &serial_capture, company_capture)).await.unwrap_or(false) {
            eprintln!("[DISPATCHER REDE] Falha ao verificar respostas do aparelho.");
            sleep(Duration::from_secs(10)).await;
            return DispatchStep::Blocked;
        }
        let chips = db_arc.get_chips(device_id);
        if chips.len() == 1 {
            match db_arc.apply_reply_brake(&chips[0], &target_device) {
                Ok(status) => {
                    ritmo_reduzido = status.state == "reduzido";
                    if status.state != "normal" {
                        reply_warning = true;
                        let limited = NETWORK_LIMITED_CAMPAIGNS.lock().map(|s| s.contains(&campaign.id)).unwrap_or(true);
                        if !limited { emit_network_warning(&db_arc, &campaign, &app_handle, WaitNotice::new(status.reason.clone(), reply_notice_kind(&status.state)).on_device(&target_device.name)); }
                    }
                    if status.state == "pausado" {
                        if let Ok(mut unavailable) = DEVICE_UNAVAILABLE_UNTIL.lock() { unavailable.insert(serial.clone(), Instant::now() + std::time::Duration::from_secs(30)); }
                        sleep(Duration::from_secs(2)).await;
                        return DispatchStep::Blocked;
                    }
                }
                Err(e) => { eprintln!("[DISPATCHER REDE] {}", e); sleep(Duration::from_secs(10)).await; return DispatchStep::Blocked; }
            }
        }
        // Chip banido ou restrito no cadastro, ou descansando pelo freio de falhas: só este
        // aparelho sai da fila, sem pegar a vez na rede; a campanha segue com os outros.
        // A reconferência da tela (adb) roda fora da tarefa async: um aparelho lento não segura os outros.
        let (db_bench, campaign_bench, app_bench, serial_bench, name_bench) =
            (db_arc.clone(), campaign.clone(), app_handle.clone(), serial.clone(), target_device.name.clone());
        let benched = spawn_blocking(move || bench_before_send(&db_bench, &campaign_bench, &app_bench, &serial_bench, device_id, &name_bench))
            .await.unwrap_or(true);
        if benched {
            sleep(Duration::from_secs(1)).await;
            return DispatchStep::Blocked;
        }

        // Portão dedicado ao aparelho: aparelhos diferentes disparam em paralelo.
        let device_network_gate = crate::network_manager::gate_for(&db_arc, device_id);
        let network_guard = match device_network_gate.try_lock() {
            Ok(guard) => guard,
            Err(_) => {
                let was_limited = NETWORK_LIMITED_CAMPAIGNS.lock().map(|s| s.contains(&campaign.id)).unwrap_or(true);
                if !reply_warning && !was_limited {
                    // O portão é do aparelho: o aviso é dele e não apaga quem está enviando em outro.
                    emit_network_warning(&db_arc, &campaign, &app_handle, WaitNotice::new("Aguardando vez na rede", "network_turn").on_device(&target_device.name));
                }
                device_network_gate.lock().await
            }
        };
        let limit_result = db_arc.network_limit_wait();
        let wait = limit_result.as_ref().copied().unwrap_or(30);
        if wait > 0 {
            if let Ok(mut limited) = NETWORK_LIMITED_CAMPAIGNS.lock() { limited.insert(campaign.id); }
            drop(network_guard);
            emit_network_warning(&db_arc, &campaign, &app_handle, if limit_result.is_ok() { network_cap_notice(wait) } else { WaitNotice::new("Não foi possível verificar o teto da rede; tentando novamente.", "network_check") });
            sleep(Duration::from_secs(wait.min(30))).await;
            return DispatchStep::Blocked;
        }
        if let Ok(mut limited) = NETWORK_LIMITED_CAMPAIGNS.lock() { limited.remove(&campaign.id); }
        if let Some(chip) = db_arc.get_chips(device_id).first() {
            let cooldown = db_arc.chip_cooldown_seconds(chip.id);
            let resting = *cooldown.as_ref().unwrap_or(&30);
            if resting > 0 {
                drop(network_guard);
                mark_device_unavailable_for(&serial, resting.min(CHIP_WAIT_RECHECK_SECS), "descanso do chip");
                // Só avisa descanso de verdade; falha ao ler tenta de novo em 30 s, sem aviso.
                if cooldown.is_ok() { emit_network_warning(&db_arc, &campaign, &app_handle, chip_rest_notice(&target_device.name, resting)); }
                sleep(Duration::from_secs(1)).await;
                return DispatchStep::Blocked;
            }
            // Limite do chip por hora ou por dia: o aparelho espera, a campanha não pausa.
            // Erro ao conferir cai na checagem com o aparelho travado (falha fechada).
            if let Ok(wait) = db_arc.chip_limit_wait_seconds(chip) {
                if wait > 0 {
                    drop(network_guard);
                    mark_device_unavailable_for(&serial, wait.min(CHIP_WAIT_RECHECK_SECS), "limite do chip");
                    emit_network_warning(&db_arc, &campaign, &app_handle, chip_limit_notice(&target_device.name, wait));
                    sleep(Duration::from_secs(1)).await;
                    return DispatchStep::Blocked;
                }
            }
        }
        // Aparelho ocupado (ex.: instalando o agente) não segura a rede: o portão já foi
        // solto e o contato volta para a fila, para outro aparelho ou para depois.
        let Some((network_guard, device_guard)) = lock_device_after_gate(network_guard, device_id) else {
            mark_device_unavailable(&serial, DEVICE_BUSY_RETRY_SECS);
            sleep(Duration::from_secs(1)).await;
            return DispatchStep::Blocked;
        };
        // Espaçamento só no início: os aparelhos trabalham juntos sem começar no mesmo instante.
        sleep(crate::network_manager::reserve_send_start()).await;
        let failed_serial = serial.clone();
        let msg = message_to_send.clone();
        let phone2 = phone.clone();
        let contact_name = next_contact.contact_name.clone();
        let db_last = db_arc.clone();
        let company_last = campaign.company_id;
        let campaign_last = campaign.id;
        let from_ai = campaign.requires_ai();
        let contact_id_for_safety = next_contact.id;
        // O envio leva minutos (digitação): avisa que começou, para a tela não ficar
        // mostrando a última espera ("Aguardando aparelho") enquanto a mensagem sai.
        if let Some(ref handle) = app_handle {
            let sent_count = fresh_sent_count(&db_arc, &campaign, campaign.sent_count);
            let _ = handle.emit("campaign-progress", CampaignProgressEvent {
                sent_count,
                last_contact_phone: phone.clone(),
                device_name: Some(target_device.name.clone()),
                ..CampaignProgressEvent::of(&campaign, "dispatching", "sending")
            });
        }
        reached_send = true;
        let typing_device = target_device.clone();
        set_device_activity(&serial, Some("enviando"));
        let activity_serial = serial.clone();
        let send_res = spawn_blocking(move || {
            // As duas travas vivem até o fim do envio, mesmo se a tarefa de cima for cancelada.
            let _network_guard = network_guard;
            let _device_guard = device_guard;
            // Pausada enquanto esperava a vez: nada saiu, não conta tentativa nem falha.
            // O mesmo vale para o botão da IA ligado nesse meio-tempo.
            may_start_typing(&db_last, campaign_last, from_ai)?;
            AdbManager::ensure_dispatch_target(&serial).map_err(|e| format!("APARELHO: {}", e))?;
            // Traz os "SAIR" capturados pelo agente agora, e revalida o descadastro no último instante.
            if !import_opt_out_from_device(&db_last, &serial, company_last) {
                return Err("TRAVA: Não foi possível ler ou registrar as respostas do aparelho; verifique a conexão e o banco.".into());
            }
            if db_last.is_opted_out(company_last, &phone2) {
                return Err("Contato descadastrado durante o preparo; envio cancelado".to_string());
            }
            let chips = db_last.get_chips(device_id);
            if chips.len() != 1 {
                return Err(format!("{} no aparelho para aplicar os limites de envio.", CHIP_CADASTRO));
            }
            let chip = &chips[0];
            // Descanso do chip não é cumprido aqui, com o portão pego: o contato volta depois.
            let cooldown = db_last.chip_cooldown_seconds(chip.id).map_err(|e| format!("TRAVA: {}", e))?;
            if cooldown > 0 { return Err(ritmo_error(cooldown)); }
            // Limite do chip por hora ou por dia: espera do aparelho, nunca pausa da campanha.
            let limit_wait = db_last.chip_limit_wait_seconds(chip).map_err(|e| format!("TRAVA: {}", e))?;
            if limit_wait > 0 { return Err(chip_limit_error(limit_wait)); }
            let parts = AdbManager::split_human_parts(&msg);
            let (hourly, daily) = db_last.network_limits().map_err(|e| format!("REDE: falha ao verificar limites: {}", e))?;
            if let Some(reason) = parts_over_network_limit(parts.len(), hourly, daily) { return Err(format!("PARTES: {}", reason)); }
            // Teto da rede atômico: dois aparelhos não passam juntos pela última vaga.
            let attempt = {
                let _cap = crate::network_manager::network_cap_guard();
                let wait = db_last.network_limit_wait_for(parts.len().max(1) as i64).map_err(|e| format!("REDE: falha ao verificar teto: {}", e))?;
                if wait > 0 { return Err(format!("REDE: teto da rede atingido para {} partes; aguardando a próxima janela", parts.len())); }
                let attempt = db_last.reserve_chip_attempt(chip, company_last, campaign_last, &phone2, false)
                    .map_err(|e| if e.starts_with("Limite do chip atingido") {
                        chip_limit_error(db_last.chip_limit_wait_seconds(chip).unwrap_or(60).max(1))
                    } else {
                        reserve_refusal(e)
                    })?;
                if let Err(e) = db_last.reserve_network_extra(attempt, parts.len()) {
                    let _ = db_last.finish_chip_attempt(attempt, false);
                    return Err(format!("REDE: falha ao registrar reserva: {}", e));
                }
                attempt
            };
            let name_ref = if contact_name.trim().is_empty() { None } else { Some(contact_name.as_str()) };
            println!("[DISPATCHER] Disparando contato '{}' ({}) via navegacao nativa WhatsApp no aparelho {}", contact_name, phone2, serial);
            // Garante o contato na agenda; espera só o que falta para o WhatsApp indexar.
            prepare_temp_contact_for_send(&serial, &phone2);
            let _ = name_ref;
            // Antes de cada parte: dentro do horário e ainda não descadastrado. A campanha
            // rodando só conta antes da 1ª parte: pausar não corta a mensagem no meio.
            let check = check_before_parts(
                || may_start_typing(&db_last, campaign_last, from_ai).is_ok(),
                || import_opt_out_from_device(&db_last, &serial, company_last)
                    && within_send_window()
                    && !db_last.is_opted_out(company_last, &phone2),
            );
            let via = whatsapp_for_send(&db_last, device_id, &serial);
            let result = AdbManager::send_guarded_whatsapp_parts_via(&db_last, &typing_device, &serial, &phone2, &parts, &check, via);
            record_send_source(&db_last, attempt, &serial);
            if let Err(ref e) = result {
                if e.starts_with("CONTA_RESTRITA:") {
                    let _ = restricted_whatsapp(&db_last, device_id, &serial, chip.id);
                }
                if let Some(seconds) = crate::adb_manager::restriction_secs(e) {
                    let _ = db_last.rest_chip_for_restriction(chip.id, seconds);
                }
            }
            if ritmo_reduzido {
                let seconds = (base_delay_ms as u64 * 2 + 999) / 1000;
                if let Err(e) = db_last.extend_chip_cooldown(chip.id, seconds) {
                    let _ = db_last.update_contact_status(contact_id_for_safety, "partial");
                    return Err(format!("{} ritmo reduzido: {}", REGISTRO_FALHOU, e));
                }
            }
            let settled = match &result {
                // Nada foi digitado na conversa (tela bloqueada, busca, trava da conversa...): não é falha
                // do chip, não entra no freio nem no teto (dono 03/12). Conta restrita segue como falha.
                Err(e) if attempt_typed_nothing(e, AdbManager::compose_touched(&serial)) => db_last.discard_chip_attempt(attempt),
                _ => db_last.finish_chip_attempt(attempt, result.is_ok()),
            };
            if let Err(e) = &result {
                if number_side_miss(e) {
                    let _ = db_last.set_chip_attempt_fail_reason(attempt, CONVERSA_NAO_ABRIU);
                }
            }
            if let Err(e) = settled {
                // A mensagem pode ter saído: não deixe este contato elegível para reenvio.
                let _ = db_last.update_contact_status(contact_id_for_safety, "partial");
                return Err(format!("{} tentativa; contato enviado para revisão: {}", REGISTRO_FALHOU, e));
            }
            result
        }).await;

        set_device_activity(&activity_serial, None);
        // Falhas seguidas sem digitar nada tiram só este aparelho da vez por 5 min.
        let typed_nothing = matches!(&send_res, Ok(Err(e)) if !e.starts_with("PARADA:") && !e.starts_with("RITMO:")
            && !e.starts_with("LIMITE_CHIP:") && !e.starts_with("REDE:") && !e.starts_with("FREIO:")
            && !device_side_miss(e) && !e.contains(AdbManager::SEM_CONVERSA) && !e.starts_with("SEM_WHATSAPP:")
            && attempt_typed_nothing(e, AdbManager::compose_touched(&failed_serial)));
        // Tela bloqueada: antes da próxima vez a tela é conferida (sem gastar contato) a cada 30 s.
        if matches!(&send_res, Ok(Err(e)) if e.starts_with(AdbManager::TELA_BLOQUEADA)) {
            mark_screen_suspect(&failed_serial);
        }
        nothing_typed = typed_nothing;
        // Item 223 (10/12): conversa que não abriu é falha do número, não do aparelho: não conta nem zera
        // as falhas seguidas do aparelho (o número sai da fila quando falha em 2 aparelhos).
        let failed_error = match &send_res { Ok(Err(e)) => Some(e.as_str()), _ => None };
        if note_dry_failure(target_device.id, typed_nothing, failed_error) {
            mark_device_unavailable_for(&failed_serial, DRY_FAILS_REST_SECS, "falhas antes de digitar");
            db_arc.queue_add_log(campaign.company_id, "warning", "Disparador", &format!(
                "Campanha \"{}\": aparelho {} falhou {} vezes seguidas antes de digitar; fora da vez por {} min.",
                campaign.name, target_device.name, DRY_FAILS_LIMIT, DRY_FAILS_REST_SECS / 60));
        }
        match send_res {
            Ok(Ok(_)) => {
                println!("[DISPATCHER] Mensagem enviada com sucesso para {} via navegacao nativa!", phone);
                SendOutcome::Sent
            }
            Ok(Err(e)) => {
                if e.starts_with(AdbManager::DIGITACAO_FAIL_PREFIX) {
                    mark_device_unavailable_for(&failed_serial, typing_fail_rest_secs(&e), "falha de digitação");
                    eprintln!("[DISPATCHER] {}", e);
                    return DispatchStep::Blocked;
                }
                if let Some(seconds) = crate::adb_manager::restriction_secs(&e) {
                    // O chip já descansa no banco até a restrição acabar (ver acima); o contato volta à fila.
                    mark_device_unavailable_for(&failed_serial, seconds.min(CHIP_WAIT_RECHECK_SECS), "restrição do WhatsApp");
                    db_arc.queue_add_log(campaign.company_id, "warning", "Disparador", &format!(
                        "Campanha \"{}\": aparelho {} fora da fila por {} min; o WhatsApp está com restrição temporária (não inicia conversa nova). Volta sozinho quando ela acabar.",
                        campaign.name, target_device.name, (seconds + 59) / 60));
                    return DispatchStep::Blocked;
                }
                if e.starts_with(AdbManager::TELA_BLOQUEADA) {
                    // A tela é conferida antes da próxima vez (screen_gate), sem gastar contato.
                    mark_device_unavailable_for(&failed_serial, SCREEN_RECHECK_SECS, "tela bloqueada");
                } else if e.starts_with("APARELHO:") {
                    extend_device_unavailable(&failed_serial, 60);
                } else if e.starts_with("RITMO:") {
                    let seconds = ritmo_seconds(&e).unwrap_or(30).max(1);
                    mark_device_unavailable_for(&failed_serial, seconds.min(CHIP_WAIT_RECHECK_SECS), "descanso do chip");
                    emit_network_warning(&db_arc, &campaign, &app_handle, chip_rest_notice(&target_device.name, seconds));
                } else if e.starts_with("LIMITE_CHIP:") {
                    let seconds = chip_limit_seconds(&e).unwrap_or(60).max(1);
                    mark_device_unavailable_for(&failed_serial, seconds.min(CHIP_WAIT_RECHECK_SECS), "limite do chip");
                    emit_network_warning(&db_arc, &campaign, &app_handle, chip_limit_notice(&target_device.name, seconds));
                } else if device_side_miss(&e) {
                    // Ordem do dono (27/11): falhou com um número neste aparelho, tenta por outro.
                    // Nada saiu: o contato continua pendente (conta a tentativa) e este aparelho sai da vez.
                    note_device_miss(target_device.id, campaign.id, next_contact.id);
                }
                eprintln!("[DISPATCHER] Erro no envio para {}: {}", phone, e);
                SendOutcome::SendFailed(e)
            }
            Err(e) => {
                eprintln!("[DISPATCHER] Falha de execucao no worker para {}: {}", phone, e);
                SendOutcome::SendFailed(e.to_string())
            }
        }
    };
    if let SendOutcome::SendFailed(ref error) = outcome {
        if error.starts_with("PARADA:") {
            return DispatchStep::Blocked;
        }
        // Chip em descanso ou no limite (aviso já emitido): o contato volta para a fila,
        // sem contar falha e sem pausar a campanha.
        if error.starts_with("RITMO:") || error.starts_with("LIMITE_CHIP:") {
            sleep(Duration::from_secs(1)).await;
            return DispatchStep::Blocked;
        }
        if error.starts_with("REDE:") {
            if let Ok(mut limited) = NETWORK_LIMITED_CAMPAIGNS.lock() { limited.insert(campaign.id); }
            let reason = error.trim_start_matches("REDE: ");
            let notice = if reason.starts_with("teto da rede atingido") {
                let parts = AdbManager::split_human_parts(&message_to_send).len().max(1) as i64;
                network_cap_notice(db_arc.network_limit_wait_for(parts).unwrap_or(30))
            } else {
                WaitNotice::new(reason, "network_check")
            };
            emit_network_warning(&db_arc, &campaign, &app_handle, notice);
            sleep(Duration::from_secs(30)).await;
            return DispatchStep::Blocked;
        }
        if error.starts_with("APARELHO:") {
            if let Some(ref handle) = app_handle {
                let sent_count = fresh_sent_count(&db_arc, &campaign, campaign.sent_count);
                let _ = handle.emit("campaign-progress", CampaignProgressEvent {
                    sent_count,
                    device_name: Some(target_device.name.clone()),
                    ..CampaignProgressEvent::of(&campaign,
                        format!("Aparelho temporariamente indisponível: {}. Tentando outro aparelho; o contato continua pendente.", error.trim_start_matches("APARELHO: ")),
                        "device_unavailable")
                });
            }
            return DispatchStep::Blocked;
        }
        // Mensagem maior que o teto ou falha ao gravar depois do envio: pausa com o motivo.
        // Freio de falhas, chip banido ou restrito e trava do aparelho: só ele sai da fila.
        match settle_send_error(&db_arc, &campaign, &app_handle, &send_serial, send_device_id, attempt_device.as_deref(), error) {
            Settled::Paused => return DispatchStep::Blocked,
            Settled::Benched => {
                sleep(Duration::from_secs(1)).await;
                return DispatchStep::Blocked;
            }
            Settled::Open => {}
        }
    }
    // Envio parcial/incerto: grava AGORA (antes da pausa), para nunca reenviar sozinho.
    // Sequência cortada com partes entregues = "incomplete" (reenvio do restante pelo mesmo chip);
    // dúvida se a parte saiu = "partial" (revisão do operador).
    if let SendOutcome::SendFailed(ref e) = outcome {
        if e.starts_with("PARCIAL:") || e.starts_with("INCERTO:") {
            mark_cut_send(&db_arc, next_contact.id, e).await;
        }
    }
    let send_ms = send_started.elapsed().as_millis();
    if lookup_ms > 500 || preparation_ms > 3000 || send_ms > 8000 {
        eprintln!(
            "[DISPATCHER PERF] campanha={} busca={}ms preparo={}ms envio={}ms",
            campaign.id, lookup_ms, preparation_ms, send_ms
        );
    }

    let gaussian_delay_ms = if ritmo_reduzido { base_delay_ms.saturating_mul(2) } else { base_delay_ms };
    if matches!(outcome, SendOutcome::Sent) {
        let db3 = db_arc.clone();
        let phone3 = phone.clone();
        let cid = campaign.id;
        let contact_id = next_contact.id;
        let persisted = spawn_blocking(move || db3.complete_send_now(&phone3, cid, contact_id)).await;
        if !matches!(persisted, Ok(Ok(()))) {
            pause_unrecorded_send(&db_arc, &campaign, &app_handle, contact_id, attempt_device.as_deref());
            return DispatchStep::Attempted;
        }
        // Texto exato que saiu, para o relatório de enviados (falha aqui não afeta o envio).
        if let Err(e) = db_arc.set_sent_message(contact_id, &message_to_send) {
            eprintln!("[DISPATCHER] Mensagem enviada a {} não foi registrada no relatório: {}", phone, e);
        }
        if let Ok(mut m) = RETRY_MESSAGES.lock() { m.remove(&(campaign.id, next_contact.id)); }
        if let Ok(mut m) = LAST_NETWORK_WARNING.lock() { m.remove(&campaign.id); }
        if let Some(ref handle) = app_handle {
            let sent_count = fresh_sent_count(&db_arc, &campaign, campaign.sent_count + 1);
            let _ = handle.emit("campaign-progress", CampaignProgressEvent {
                sent_count,
                last_contact_phone: phone.clone(),
                delay_used_ms: gaussian_delay_ms,
                device_name: attempt_device.clone(),
                ..CampaignProgressEvent::of(&campaign, "running", "sending")
            });
        }
        // Borda de lote do gerenciador de rede: a cada N confirmações o lote fecha,
        // a rota de saída é verificada de dentro do aparelho e, se não conferir,
        // só este aparelho pausa. Falha aqui nunca derruba o envio já concluído.
        if send_device_id > 0 {
            crate::network_manager::on_confirmed_send(db_arc.clone(), send_device_id, send_serial.clone(), campaign.company_id, app_handle.clone()).await;
        }
    }

    // A IA do próximo contato trabalha durante a pausa, não depois dela.
    prefetch_next_message(db_arc.clone(), campaign.clone(), next_contact.id, app_handle.clone());
    // Durante a pausa, o contato temporário do próximo número já entra na agenda deste aparelho e o
    // WhatsApp indexa enquanto o aparelho espera (antes: até ~5 s depois da reserva). Se outro aparelho
    // pegar o número, sobra só um contato temporário, apagado no fim da campanha como os outros.
    if send_device_id > 0 && !send_serial.is_empty() {
        let (db_next, serial_next, campaign_next, device_next) = (db_arc.clone(), send_serial.clone(), campaign.id, send_device_id);
        let company_next = campaign.company_id;
        tokio::task::spawn_blocking(move || {
            if let Some(phone) = next_contact_phone_for(&db_next, campaign_next, company_next, device_next) {
                ensure_temp_contact(&serial_next, &phone);
            }
        });
    }
    let pause_ms = protection_pause_ms(&outcome, reached_send, nothing_typed, gaussian_delay_ms as u64);
    if !send_serial.is_empty() && pause_ms > NO_TYPING_PAUSE_MS { set_device_activity(&send_serial, Some("pausa de proteção")); }
    sleep(Duration::from_millis(pause_ms)).await;
    if !send_serial.is_empty() { set_device_activity(&send_serial, None); }

    match outcome {
        SendOutcome::Sent => {}
        SendOutcome::SendFailed(ref e) if e.starts_with("PARCIAL:") || e.starts_with("INCERTO:") => {
            // Parte já chegou: NÃO reenviar tudo (duplicaria). Incompleto ou revisão do operador.
            mark_cut_send(&db_arc, next_contact.id, e).await;
        }
        SendOutcome::SendFailed(ref e) if e.starts_with("CANCELADO:") => {
            // Descadastro ou campanha parada antes da 1ª parte: nada foi enviado.
            if db_arc.is_opted_out(campaign.company_id, &phone) {
                let db2 = db_arc.clone();
                let contact_id = next_contact.id;
                let _ = spawn_blocking(move || db2.update_contact_status(contact_id, "opt_out")).await;
            }
        }
        SendOutcome::SendFailed(ref e) if e.starts_with("SEM_WHATSAPP:") => {
            // Sem WhatsApp: vai para a lista "não disparar" já na 1ª vez, sem novas tentativas.
            let db_nowa = db_arc.clone();
            let company_id = campaign.company_id;
            let phone_nowa = phone.clone();
            let reason = format!("aviso do WhatsApp na campanha {}", campaign.id);
            let _ = spawn_blocking(move || db_nowa.add_no_whatsapp(company_id, &phone_nowa, &reason)).await;
        }
        SendOutcome::SendFailed(ref e) => {
            let db_failure = db_arc.clone();
            let campaign_id = campaign.id;
            let company_id = campaign.company_id;
            let contact_id = next_contact.id;
            let phone_failure = phone.clone();
            let number_miss = number_side_miss(e);
            let _ = spawn_blocking(move || {
                let devices = if number_miss {
                    db_failure.devices_where_chat_never_opened(company_id, &phone_failure, CONVERSA_NAO_ABRIU).unwrap_or(0)
                } else { 0 };
                if devices >= NUMBER_MISS_DEVICES {
                    let reason = format!("a conversa não abriu em {} aparelhos diferentes (campanha {})", devices, campaign_id);
                    if db_failure.add_no_whatsapp(company_id, &phone_failure, &reason).is_ok() {
                        println!("[DISPATCHER] {} saiu da fila: {}.", phone_failure, reason);
                        return;
                    }
                }
                let _ = db_failure.record_contact_send_failure(campaign_id, contact_id);
            }).await;
            // Item 223 (10/12): barrado antes de reservar o chip (trava de valores...): o motivo fica no
            // registro, não só no console.
            if !reached_send {
                db_arc.queue_add_log(campaign.company_id, "warning", "Disparador",
                    &barred_before_send_note(&campaign.name, next_contact.id, e));
            }
        }
        SendOutcome::SkippedDuplicate | SendOutcome::NoOnlineDevice => {
            // não contabiliza como enviado; mantém contato pendente para próxima rodada
        }
    }

    if let Some(ref handle) = app_handle {
        let fallback = campaign.sent_count + if matches!(outcome, SendOutcome::Sent) { 1 } else { 0 };
        let sent_count = fresh_sent_count(&db_arc, &campaign, fallback);
        let state = match &outcome {
            SendOutcome::NoOnlineDevice => LAST_NETWORK_WARNING.lock().ok()
                .and_then(|m| m.get(&campaign.id).map(|n| n.event(&campaign)))
                .unwrap_or_else(|| CampaignProgressEvent::of(&campaign, "waiting_device", "device_offline")),
            SendOutcome::SendFailed(_) => CampaignProgressEvent::of(&campaign, "send_error", "send_error"),
            _ => CampaignProgressEvent::of(&campaign, "running", "sending"),
        };
        let progress = CampaignProgressEvent {
            sent_count,
            last_contact_phone: next_contact.phone.clone(),
            delay_used_ms: gaussian_delay_ms,
            device_name: attempt_device.clone(),
            ..state
        };
        let _ = handle.emit("campaign-progress", progress);
    }
    if reached_send { DispatchStep::Attempted } else { DispatchStep::ResolvedWithoutDevice }
}

/// Busca e reivindica um contato livre desta campanha para o aparelho; se não houver, tenta concluir.
async fn attempt_campaign_for_device(
    db_arc: Arc<Database>,
    app_handle: Option<AppHandle>,
    campaign: crate::db::Campaign,
    device: crate::db::Device,
    did_work: &mut bool,
) -> DispatchStep {
    let db1 = db_arc.clone();
    let campaign_id = campaign.id;
    let mut pending = match spawn_blocking(move || db1.try_get_pending_contacts(campaign_id, 64)).await {
        Ok(Ok(v)) => v,
        Ok(Err(error)) => {
            eprintln!("[DISPATCHER DB] Falha ao buscar contato da campanha {}: {}", campaign.id, error);
            sleep(Duration::from_secs(1)).await;
            return DispatchStep::Blocked;
        }
        Err(error) => {
            eprintln!("[DISPATCHER DB] Falha na tarefa de busca da campanha {}: {}", campaign.id, error);
            sleep(Duration::from_secs(1)).await;
            return DispatchStep::Blocked;
        }
    };
    if pending.is_empty() {
        if try_complete_campaign_with(&CONTACT_CLAIMS, &db_arc, &app_handle, &campaign).await {
            *did_work = true;
        }
        return DispatchStep::NoFreeContact;
    }
    skip_device_misses(device.id, &mut pending);
    let Some((contact, claim)) = ClaimRegistry::claim_first_free(&CONTACT_CLAIMS, campaign.company_id, &pending) else {
        return DispatchStep::NoFreeContact;
    };
    dispatch_claimed_contact(db_arc, app_handle, campaign, device, contact, claim).await
}

/// Turno de um aparelho: percorre suas campanhas na ordem de revezamento até atender um contato ou travar.
/// Retorna true se fez trabalho ou concluiu campanha (deve acordar o laço sem esperar os 2 s).
async fn run_device_turn(
    db_arc: Arc<Database>,
    app_handle: Option<AppHandle>,
    device: crate::db::Device,
    campaigns: Vec<crate::db::Campaign>,
) -> bool {
    // Quem parou na tela bloqueada: confere e acorda a tela antes de pegar contato.
    let serial_gate = device_serial(&device).to_string();
    let (db_gate, device_gate) = (db_arc.clone(), device.clone());
    if !spawn_blocking(move || screen_gate(&db_gate, &device_gate, &serial_gate)).await.unwrap_or(true) {
        return false;
    }
    let last = DEVICE_LAST_CAMPAIGN.lock().ok().and_then(|m| m.get(&device.id).copied());
    let ids: Vec<i32> = campaigns.iter().map(|c| c.id).collect();
    let order = rotation_order(&ids, last);
    let mut by_id: HashMap<i32, crate::db::Campaign> = campaigns.into_iter().map(|c| (c.id, c)).collect();
    let mut did_work = false;

    for campaign_id in order {
        let Some(campaign) = by_id.remove(&campaign_id) else { continue; };
        match attempt_campaign_for_device(db_arc.clone(), app_handle.clone(), campaign, device.clone(), &mut did_work).await {
            DispatchStep::Attempted => {
                if let Ok(mut map) = DEVICE_LAST_CAMPAIGN.lock() {
                    map.insert(device.id, campaign_id);
                }
                return true;
            }
            DispatchStep::ResolvedWithoutDevice | DispatchStep::Blocked => return true,
            DispatchStep::NoFreeContact => continue,
        }
    }
    did_work
}

/// Remove o aparelho do conjunto ativo antes de acordar o laço, evitando perda de wakeup.
struct DeviceTurnGuard {
    active: Arc<Mutex<std::collections::HashSet<i32>>>,
    device_id: i32,
    should_wake: bool,
}

impl Drop for DeviceTurnGuard {
    fn drop(&mut self) {
        self.active.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.device_id);
        if self.should_wake {
            Dispatcher::wake();
        }
    }
}

/// Acorda o worker sem esperar o ciclo de polling (clique em iniciar/retomar campanha).
static WORKER_WAKE: std::sync::LazyLock<tokio::sync::Notify> = std::sync::LazyLock::new(tokio::sync::Notify::new);

pub struct Dispatcher;

impl Dispatcher {
    pub fn wake() {
        WORKER_WAKE.notify_one();
    }

    /// Inicia o worker assíncrono do motor de disparos em background com suporte a AppHandle.
    /// Um trabalhador por aparelho: aparelhos distintos disparam em paralelo e revezam suas campanhas.
    pub fn start_worker(db_arc: Arc<Database>, app_handle: Option<AppHandle>) {
        tauri::async_runtime::spawn(async move {
            let mut poll_delay = Duration::ZERO;
            let mut running: HashMap<i32, tokio::task::JoinHandle<()>> = HashMap::new();
            let active_devices: Arc<Mutex<std::collections::HashSet<i32>>> =
                Arc::new(Mutex::new(std::collections::HashSet::new()));
            let mut maintenance: HashMap<i32, tokio::task::JoinHandle<()>> = HashMap::new();
            loop {
                // Ocioso: acorda no clique em iniciar (wake), ao fim de um turno ou no ciclo de 2 s.
                let _ = timeout(poll_delay, WORKER_WAKE.notified()).await;

                let db = db_arc.clone();
                let mut active_campaigns = match spawn_blocking(move || db.get_running_campaigns()).await {
                    Ok(Ok(v)) => v,
                    _ => continue,
                };

                if active_campaigns.is_empty() {
                    poll_delay = Duration::from_secs(2);
                    continue;
                }
                poll_delay = Duration::from_secs(2);
                active_campaigns.sort_by_key(|c| c.id);
                // A cada 10 min, o tempo das leituras de tela por aparelho vai para o log (dono 14/12).
                {
                    static LAST_DUMP_REPORT: std::sync::LazyLock<Mutex<Option<Instant>>> = std::sync::LazyLock::new(|| Mutex::new(None));
                    let due = { let mut last = LAST_DUMP_REPORT.lock().unwrap_or_else(|e| e.into_inner());
                        let due = last.map_or(true, |t| t.elapsed() >= Duration::from_secs(600)); if due { *last = Some(Instant::now()); } due };
                    if due {
                        let company = active_campaigns.first().map(|c| c.company_id).unwrap_or(1);
                        for (serial, n, avg, max) in crate::adb_manager::take_dump_stats() {
                            db_arc.queue_add_log(company, "info", "Leitura de tela", &format!(
                                "Aparelho {}: {} leituras de tela nos últimos 10 min, média {} ms, maior {} ms.", serial, n, avg, max));
                        }
                    }
                }
                // Ritmo do disparo (digitação e espaçamento entre aparelhos) vem da configuração.
                if let Ok(pace) = db_arc.dispatch_pace() {
                    AdbManager::set_typing_scale_pct(pace.typing_scale_pct as u32);
                    crate::network_manager::set_start_spacing(pace.start_spacing_min_sec as u64, pace.start_spacing_max_sec as u64);
                }

                let company_ids: Vec<i32> = active_campaigns
                    .iter()
                    .map(|c| c.company_id)
                    .collect::<std::collections::BTreeSet<_>>()
                    .into_iter()
                    .collect();
                let db_devs = db_arc.clone();
                let all_devices = match spawn_blocking(move || {
                    let mut devs = Vec::new();
                    for company_id in company_ids {
                        devs.extend(db_devs.get_devices(company_id));
                    }
                    devs
                }).await {
                    Ok(v) => v,
                    Err(_) => continue,
                };

                // Ocupação do dia por aparelho da campanha (enviando, pausa de proteção ou motivo de ociosidade).
                {
                    let now = Instant::now();
                    let today = chrono::Local::now().format("%Y-%m-%d").to_string();
                    let mut seen = std::collections::HashSet::new();
                    let situations: Vec<(String, String, bool)> = all_devices.iter()
                        .filter(|d| active_campaigns.iter().any(|c| c.company_id == d.company_id && c.device_ids.iter()
                            .any(|id| d.esfera_device_id.as_deref() == Some(id.as_str()) || d.serial == *id)))
                        .filter(|d| seen.insert(d.id))
                        .map(|d| {
                            let block = typing_block_reason(&db_arc, d);
                            let (situation, healthy) = device_situation(device_serial(d), d.status == "online", block.as_deref(), now);
                            (format!("Aparelho {}", d.name), situation, healthy)
                        }).collect();
                    tick_occupancy(situations, &today, now);
                }
                let eligible_devices: Vec<_> = all_devices.into_iter()
                    .filter(|device| typing_block_reason(&db_arc, device).is_none())
                    .collect();
                let plan = device_work_plan(&active_campaigns, &eligible_devices);
                let campaigns_with_ready: std::collections::HashSet<i32> = plan
                    .iter()
                    .flat_map(|(_, cs)| cs.iter().map(|c| c.id))
                    .collect();

                {
                    let active = active_devices.lock().unwrap_or_else(|e| e.into_inner());
                    running.retain(|id, h| !h.is_finished() && active.contains(id));
                }
                for (device, dev_campaigns) in plan {
                    let device_id = device.id;
                    let inserted = active_devices.lock().unwrap_or_else(|e| e.into_inner()).insert(device_id);
                    if !inserted {
                        continue;
                    }
                    let db_turn = db_arc.clone();
                    let app_turn = app_handle.clone();
                    let active_ref = active_devices.clone();
                    let task = tokio::spawn(async move {
                        let mut guard = DeviceTurnGuard {
                            active: active_ref,
                            device_id,
                            should_wake: false,
                        };
                        guard.should_wake = run_device_turn(db_turn, app_turn, device, dev_campaigns).await;
                    });
                    running.insert(device_id, task);
                }

                // Campanha running sem nenhum aparelho pronto e sem contato em andamento: manutenção dedicada.
                maintenance.retain(|_, h| !h.is_finished());
                for campaign in active_campaigns {
                    if campaigns_with_ready.contains(&campaign.id) || maintenance.contains_key(&campaign.id) {
                        continue;
                    }
                    let has_claimed = CONTACT_CLAIMS
                        .lock()
                        .map(|reg| reg.has_claimed_for_campaign(campaign.id))
                        .unwrap_or(true);
                    if has_claimed {
                        continue;
                    }
                    let cid = campaign.id;
                    let db_maint = db_arc.clone();
                    let app_maint = app_handle.clone();
                    let task = tokio::spawn(async move {
                        maintain_campaign_without_device(db_maint, app_maint, campaign).await;
                    });
                    maintenance.insert(cid, task);
                }
            }
        });
    }

    /// Envia confirmações apenas dentro do horário e com o aparelho sem campanha em execução.
    async fn flush_confirmations(db: Arc<Database>) {
        for (company, key, phone, original_serial, text) in db.pending_confirmations() {
            let text = if text.is_empty() { OPT_OUT_CONFIRMATION_TEXT.to_string() } else { text };
            if text != OPT_OUT_CONFIRMATION_TEXT { continue; }
            let device = match db.get_all_devices().into_iter().find(|d| d.company_id == company && d.status == "online" && (d.serial == original_serial || d.esfera_device_id.as_deref() == Some(original_serial.as_str()) || d.current_adb_address.as_deref() == Some(original_serial.as_str()))) {
                Some(d) => d, None => continue,
            };
            let chips = db.get_chips(device.id);
            if chips.len() != 1 || chips[0].status != "livre" || chips[0].restricted_until.is_some() { continue; }
            let serial = device.current_adb_address.clone().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| device.serial.clone());
            let busy_before = db.get_running_campaigns().map(|cs| cs.iter().any(|c| c.company_id == company && c.device_ids.iter().any(|id| id == &device.serial || device.esfera_device_id.as_deref() == Some(id.as_str())))).unwrap_or(true);
            if !confirmation_allowed(within_send_window(), busy_before) || db.chip_cooldown_seconds(chips[0].id).unwrap_or(u64::MAX) > 0 { continue; }
            // Aparelho com rede pausada (vazamento/manual) também não envia confirmação agora.
            if db.network_send_block_reason(device.id).is_some() || typing_block_reason(&db, &device).is_some() { continue; }
            let network_guard = crate::network_manager::gate_for(&db, device.id).lock().await;
            if db.network_limit_wait().unwrap_or(30) > 0 { continue; }
            // Portão da rede → aparelho; aparelho ocupado solta o portão e a confirmação fica para a próxima rodada.
            let Some((network_guard, _guard)) = lock_device_after_gate(network_guard, device.id) else { continue; };
            sleep(crate::network_manager::reserve_send_start()).await;
            let current_chips = db.get_chips(device.id);
            if current_chips.len() != 1 || current_chips[0].id != chips[0].id || current_chips[0].status != "livre" || current_chips[0].restricted_until.is_some() { continue; }
            let chip_id = current_chips[0].id;
            let busy = || db.get_running_campaigns().map(|cs| cs.iter().any(|c| c.company_id == company && c.device_ids.iter().any(|id| id == &device.serial || device.esfera_device_id.as_deref() == Some(id.as_str())))).unwrap_or(true);
            if !confirmation_allowed(within_send_window(), busy()) || db.chip_cooldown_seconds(chip_id).unwrap_or(u64::MAX) > 0 { continue; }
            let attempt = {
                let _cap = crate::network_manager::network_cap_guard();
                if db.network_limit_wait_for(1).unwrap_or(30) > 0 { continue; }
                if !db.claim_confirmation(company, &key).unwrap_or(false) { continue; }
                match db.reserve_chip_attempt(&current_chips[0], company, 0, &phone, true) {
                    Ok(id) => {
                        if let Err(e) = db.reserve_network_extra(id, 1) {
                            let _ = db.finish_chip_attempt(id, false);
                            let _ = db.finish_confirmation(company, &key, false, &format!("CANCELADO: {}", e));
                            continue;
                        }
                        id
                    }
                    Err(e) => {
                        let _ = db.finish_confirmation(company, &key, false, &format!("CANCELADO: {}", e));
                        continue;
                    }
                }
            };
            let db2 = db.clone();
            let device2 = device.clone();
            let serial_ban = serial.clone();
            let result = spawn_blocking(move || {
                let _network_guard = network_guard;
                let _device_guard = _guard;
                prepare_temp_contact_for_send(&serial, &phone);
                let check = || confirmation_allowed(within_send_window(), db2.get_running_campaigns().map(|cs| cs.iter().any(|c| c.company_id == company && c.device_ids.iter().any(|id| id == &device2.serial || device2.esfera_device_id.as_deref() == Some(id.as_str())))).unwrap_or(true));
                let outcome = AdbManager::send_guarded_whatsapp_parts(&db2, &device2, &serial, &phone, &[text], &check);
                record_send_source(&db2, attempt, &serial);
                outcome
            }).await;
            let (sent, error) = match result { Ok(Ok(())) => (true, String::new()), Ok(Err(e)) => (false, e), Err(e) => (false, e.to_string()) };
            let _ = db.finish_chip_attempt(attempt, sent);
            if error.starts_with("CONTA_RESTRITA:") {
                let _ = restricted_whatsapp(&db, device.id, &serial_ban, chip_id);
            }
            let _ = db.finish_confirmation(company, &key, sent, &error);
            // A trava do aparelho foi para o spawn_blocking e solta no fim dele, antes da pausa.
            // Intervalo humano entre confirmações, sem bloquear outras campanhas.
            let pause = { use rand::Rng; rand::thread_rng().gen_range(30..=90) };
            sleep(Duration::from_secs(pause)).await;
        }
    }

    /// Item 124: respostas do retorno_ia aos clientes que responderam nos aparelhos. Mesmo molde da confirmação do
    /// SAIR (horário, aparelho sem campanha rodando, chip livre, portão da rede, trava do aparelho), mas SÓ pelo
    /// WhatsApp (pacote e usuário) que disparou para o número e com a trava de conversa-alvo. Chave desligada = nada.
    async fn flush_auto_replies(db: Arc<Database>) {
        let pending = match db.pending_auto_replies() { Ok(v) => v, Err(_) => return };
        for reply in pending {
            let device = match db.get_all_devices().into_iter().find(|d| d.id == reply.device_id && d.company_id == reply.company_id && d.status == "online") {
                Some(d) => d, None => continue,
            };
            let company = reply.company_id;
            let chips = db.get_chips(device.id);
            if chips.len() != 1 || chips[0].status != "livre" || chips[0].restricted_until.is_some() { continue; }
            let serial = device.current_adb_address.clone().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| device.serial.clone());
            let busy = move |db: &Database, device: &crate::db::Device| db.get_running_campaigns().map(|cs| cs.iter().any(|c| c.company_id == company && c.device_ids.iter().any(|id| id == &device.serial || device.esfera_device_id.as_deref() == Some(id.as_str())))).unwrap_or(true);
            if !confirmation_allowed(within_send_window(), busy(&db, &device)) || db.chip_cooldown_seconds(chips[0].id).unwrap_or(u64::MAX) > 0 { continue; }
            if db.network_send_block_reason(device.id).is_some() || typing_block_reason(&db, &device).is_some() { continue; }
            let network_guard = crate::network_manager::gate_for(&db, device.id).lock().await;
            if db.network_limit_wait().unwrap_or(30) > 0 { continue; }
            let Some((network_guard, _guard)) = lock_device_after_gate(network_guard, device.id) else { continue; };
            sleep(crate::network_manager::reserve_send_start()).await;
            let current_chips = db.get_chips(device.id);
            if current_chips.len() != 1 || current_chips[0].id != chips[0].id || current_chips[0].status != "livre" || current_chips[0].restricted_until.is_some() { continue; }
            let chip_id = current_chips[0].id;
            let attempt = {
                let _cap = crate::network_manager::network_cap_guard();
                if db.network_limit_wait_for(1).unwrap_or(30) > 0 { continue; }
                if !db.claim_auto_reply(reply.action_id).unwrap_or(false) { continue; }
                match db.reserve_auto_reply_attempt(&current_chips[0], company, &reply.phone) {
                    Ok(id) => {
                        if let Err(e) = db.reserve_network_extra(id, 1) {
                            let _ = db.finish_chip_attempt(id, false);
                            let _ = db.finish_auto_reply(reply.action_id, "falha", &format!("CANCELADO: {}", e));
                            continue;
                        }
                        id
                    }
                    Err(e) => { let _ = db.finish_auto_reply(reply.action_id, "falha", &format!("CANCELADO: {}", e)); continue; }
                }
            };
            let db2 = db.clone();
            let device2 = device.clone();
            let (phone, text, package, user) = (reply.phone.clone(), reply.text.clone(), reply.package.clone(), reply.user);
            let serial_ban = serial.clone();
            let result = spawn_blocking(move || {
                let _network_guard = network_guard;
                let _device_guard = _guard;
                prepare_temp_contact_for_send(&serial, &phone);
                let check = || db2.auto_reply_live() && confirmation_allowed(within_send_window(), busy(&db2, &device2));
                let outcome = AdbManager::send_guarded_whatsapp_parts_on(&db2, &device2, &serial, &phone, &[text], &check, &package, user);
                record_send_source(&db2, attempt, &serial);
                outcome
            }).await;
            let (sent, error) = match result { Ok(Ok(())) => (true, String::new()), Ok(Err(e)) => (false, e), Err(e) => (false, e.to_string()) };
            let _ = db.finish_chip_attempt(attempt, sent);
            if error.starts_with("CONTA_RESTRITA:") {
                let _ = restricted_whatsapp(&db, device.id, &serial_ban, chip_id);
            }
            let status = if sent { "enviado" } else if error.starts_with("PARCIAL:") || error.starts_with("INCERTO:") { "incerto" } else { "falha" };
            let _ = db.finish_auto_reply(reply.action_id, status, &error);
            let pause = { use rand::Rng; rand::thread_rng().gen_range(30..=90) };
            sleep(Duration::from_secs(pause)).await;
        }
    }

    /// A cada 30s, lê dos celulares conectados os pedidos de descadastro ("SAIR") capturados pelo
    /// agente (/sdcard/esfera_optout.jsonl), grava em ESF_OptOut e tira o número das filas pendentes.
    pub fn start_opt_out_import_loop(db_arc: Arc<Database>) {
        let import_db = db_arc.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                sleep(Duration::from_secs(30)).await;
                let db = import_db.clone();
                let _ = spawn_blocking(move || import_opt_out_requests(&db)).await;
            }
        });
        tauri::async_runtime::spawn(async move {
            loop {
                Self::flush_confirmations(db_arc.clone()).await;
                Self::flush_auto_replies(db_arc.clone()).await;  // Item 124: só com a chave ligada
                sleep(Duration::from_secs(30)).await;
            }
        });
    }

    /// Verifica aparelhos conectados em segundo plano, com limite de concorrência.
    pub fn start_agent_update_loop(db: Arc<Database>) {
        tauri::async_runtime::spawn(async move {
            let slots = Arc::new(tokio::sync::Semaphore::new(4));
            loop {
                let devices = db.get_all_devices();
                let online: std::collections::HashSet<String> = devices.iter().filter(|d| d.status == "online").map(|d| {
                    let id = d.esfera_device_id.as_deref().filter(|s| !s.is_empty()).unwrap_or(&d.serial);
                    format!("{}|{}", d.company_id, id)
                }).collect();
                if let Ok(mut state) = AGENT_MONITOR.lock() {
                    for key in online.difference(&state.online).cloned().collect::<Vec<_>>() { state.last_check.remove(&key); }
                    state.online = online;
                }
                for device in devices.into_iter().filter(|d| d.status == "online") {
                    let id = device.esfera_device_id.clone().filter(|s| !s.is_empty()).unwrap_or_else(|| device.serial.clone());
                    let key = format!("{}|{}",device.company_id,id);
                    let permit = match slots.clone().try_acquire_owned() { Ok(p) => p, Err(_) => break };
                    let eligible = if let Ok(mut state) = AGENT_MONITOR.lock() {
                        let due = state.last_check.get(&key).map(|t| t.elapsed() >= std::time::Duration::from_secs(60)).unwrap_or(true);
                        if due && !state.inflight.contains(&key) { state.inflight.insert(key.clone()); state.last_check.insert(key.clone(),Instant::now()); true } else { false }
                    } else { false };
                    if !eligible { continue; }
                    let db = db.clone();
                    tokio::spawn(async move {
                        let _permit = permit;
                        let expected = crate::adb_manager::expected_agent_version().unwrap_or(0);
                        let mut status = AgentUpdateStatus { device_id:id, company_id:device.company_id, version_code:None, version_name:String::new(), expected_code:expected, status:"checking".into(), detail:"Verificando agente".into() };
                        update_agent_status(&db,&key,status.clone(),false);
                        let serial = device.current_adb_address.clone().filter(|a| !a.trim().is_empty()).unwrap_or_else(|| device.serial.clone());
                        let lock = device_operation_lock_for_id(device.id);
                        if let Ok(_guard) = lock.try_lock() {
                            let serial2=serial.clone();
                            let checked = spawn_blocking(move || {
                                if expected == 0 { return Err("Versão esperada do agente inválida.".to_string()); }
                                AdbManager::ensure_dispatch_target(&serial2)?;
                                AdbManager::installed_agent_version(&serial2)
                            }).await;
                            match checked {
                                Ok(Ok(installed)) => {
                                    AdbManager::record_agent_version(&device.serial, installed.clone().map(|(c,n)| (n,c)));
                                    if let Some((code,name)) = installed { status.version_code=Some(code); status.version_name=name; }
                                    else { status.version_name="não instalado".into(); }
                                    if status.version_code.unwrap_or(0) >= expected {
                                        match db.agent_restore_pending(device.id) {
                                            Ok(false) => {
                                                // Estar na versão certa não quer dizer que o agente consegue digitar:
                                                // quando o sistema derruba o serviço de acessibilidade (a limpeza de
                                                // memória do MIUI mata o processo), ele fica em "Crashed" e o Android
                                                // não religa sozinho. Sem olhar aqui, o operador só descobre no meio do
                                                // disparo, com o aparelho abrindo conversa e não escrevendo nada.
                                                use crate::adb_manager::AccessibilityState;
                                                let serial_check=serial.clone();
                                                let estado = spawn_blocking(move || AdbManager::accessibility_state(&serial_check)).await;
                                                // Estado desconhecido (aparelho não respondeu ao dumpsys) não entra aqui:
                                                // religar no escuro a cada minuto viraria um laço sem fim.
                                                let quebrado = matches!(estado, Ok(AccessibilityState::Crashed) | Ok(AccessibilityState::Listed) | Ok(AccessibilityState::Off));
                                                if quebrado {
                                                    let derrubado = matches!(estado, Ok(AccessibilityState::Crashed));
                                                    let serial_fix=serial.clone();
                                                    let religado = spawn_blocking(move || AdbManager::ensure_agent_services(&serial_fix)).await;
                                                    let erro = match religado { Ok(Ok(())) => None, Ok(Err(e)) => Some(e), Err(e) => Some(e.to_string()) };
                                                    let causa = if derrubado { "O sistema derrubou a acessibilidade do agente" } else { "A acessibilidade do agente não está ligada" };
                                                    match erro {
                                                        None => { status.status="current".into(); status.detail=format!("{}; o Esfera religou",causa); }
                                                        Some(e) => { status.status="error".into(); status.detail=format!("{} e não foi possível religar: {}",causa,e); }
                                                    }
                                                    update_agent_status(&db,&key,status.clone(),true);
                                                } else {
                                                    status.status="current".into(); status.detail="Agente atualizado".into();
                                                    update_agent_status(&db,&key,status.clone(),false);
                                                }
                                            }
                                            Ok(true) => {
                                                let serial_check=serial.clone();
                                                let restored = spawn_blocking(move || AdbManager::ensure_agent_services(&serial_check)).await;
                                                let outcome = match restored { Ok(Ok(())) => db.set_agent_restore_pending(device.id,false), Ok(Err(e)) => Err(e), Err(e) => Err(e.to_string()) };
                                                match outcome {
                                                    Ok(()) => { status.status="current".into(); status.detail="Agente atualizado e serviços ativados".into(); update_agent_status(&db,&key,status.clone(),true); }
                                                    Err(e) => { status.status="error".into(); status.detail=format!("Falha ao ativar serviços do agente: {}",e); update_agent_status(&db,&key,status.clone(),true); }
                                                }
                                            }
                                            Err(e) => { status.status="error".into(); status.detail=format!("Falha ao consultar serviços do agente: {}",e); update_agent_status(&db,&key,status.clone(),true); }
                                        }
                                    } else if !AdbManager::agent_auto_update_allowed(&device.serial) {
                                        // Anti-laço: 3 falhas seguidas e a reinstalação automática espera (10 min a 1 h).
                                        // O botão "Atualizar APK" do card ignora a espera.
                                        status.status="error".into();
                                        status.detail="Falha ao instalar o agente 3 vezes seguidas; nova tentativa automática mais tarde".into();
                                        update_agent_status(&db,&key,status.clone(),true);
                                    } else {
                                        status.status="updating".into(); status.detail="Atualizando agente…".into();
                                        update_agent_status(&db,&key,status.clone(),false);
                                        AdbManager::record_agent_updating(&device.serial, true);
                                        let prepared = db.set_agent_restore_pending(device.id,true);
                                        let result = match prepared {
                                            Ok(()) => match spawn_blocking(move || AdbManager::auto_update_agent_unlocked(&serial,expected)).await { Ok(r) => r, Err(e) => Err(e.to_string()) },
                                            Err(e) => Err(format!("Não foi possível registrar a atualização: {}",e)),
                                        };
                                        AdbManager::record_agent_update_result(&device.serial, result.clone().map(|(c,n)| (n,c)));
                                        match result {
                                            Ok((code,name)) => {
                                                status.version_code=Some(code); status.version_name=name;
                                                match db.set_agent_restore_pending(device.id,false) {
                                                    Ok(()) => { status.status="current".into(); status.detail=format!("Agente atualizado para versão {}",code); }
                                                    Err(e) => { status.status="error".into(); status.detail=format!("Agente instalado; falha ao registrar ativação: {}",e); }
                                                }
                                            }
                                            Err(e) => { status.status="error".into(); status.detail=e; }
                                        }
                                        update_agent_status(&db,&key,status.clone(),true);
                                    }
                                }
                                Ok(Err(e)) => { status.status="error".into(); status.detail=format!("Não foi possível verificar o agente: {}",e); update_agent_status(&db,&key,status.clone(),true); }
                                Err(e) => { status.status="error".into(); status.detail=format!("Falha ao verificar agente: {}",e); update_agent_status(&db,&key,status.clone(),true); }
                            }
                        } else {
                            status.status="waiting".into(); status.detail="Aguardando o aparelho terminar o envio".into();
                            update_agent_status(&db,&key,status,false);
                            if let Ok(mut state)=AGENT_MONITOR.lock() { state.last_check.remove(&key); }
                        }
                        if let Ok(mut state)=AGENT_MONITOR.lock() { state.inflight.remove(&key); }
                    });
                }
                sleep(Duration::from_secs(10)).await;
            }
        });
    }

    pub fn start_persistent_adb_keepalive_loop(db_arc: Arc<Database>) {
        tauri::async_runtime::spawn(async move {
            loop {
                sleep(Duration::from_secs(45)).await;

                let db = db_arc.clone();
                // 1. Varredura assíncrona da subnet local para rastrear mudanças de IP (DHCP)
                let db_discover = db.clone();
                spawn_blocking(move || {
                    AdbManager::auto_discover_lan_devices(&db_discover);
                });

                let (saved_devices, running_campaigns) = match spawn_blocking(move || (db.get_all_devices(), db.get_running_campaigns().ok())).await {
                    Ok(v) => v,
                    Err(_) => continue,
                };

                let mut keepalive_candidates = Vec::new();

                for dev in saved_devices {
                    let busy = device_operation_lock_for_id(dev.id).try_lock().is_err();
                    if !keepalive_allowed(&dev, running_campaigns.as_deref(), busy) {
                        continue;
                    }
                    let key = if !dev.serial.is_empty() { dev.serial.clone() } else if !dev.ip.is_empty() { dev.ip.clone() } else { continue; };

                    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as i64;
                    let last = KEEPALIVE_LAST_ATTEMPT.lock().unwrap().get(&key).copied();

                    if let Some((ts, _)) = last {
                        if now_ms - ts < KEEPALIVE_COOLDOWN_SECS * 1000 {
                            continue;
                        }
                    }

                    keepalive_candidates.push((dev, key, now_ms));
                }

                for (dev, key, now_ms) in keepalive_candidates {
                    let ip_target = if !dev.ip.is_empty() { dev.ip.clone() } else if dev.serial.contains(':') { dev.serial.split(':').next().unwrap_or("").to_string() } else { "".to_string() };
                    let attempted = if !ip_target.is_empty() && ip_target.contains('.') {
                        let port = if dev.port > 0 { dev.port } else { 5555 };
                        let ip = ip_target.clone();
                        spawn_blocking(move || AdbManager::connect_device_flushed(&ip, port)).await.map(|r| r.is_ok()).unwrap_or(false)
                    } else {
                        false
                    };

                    if attempted {
                        let full_serial = format!("{}:{}", ip_target, if dev.port > 0 { dev.port } else { 5555 });
                        let key2 = key.clone();
                        let deploy = spawn_blocking(move || {
                            let _ = AdbManager::start_agent_service(&full_serial);
                            AdbManager::deploy_keepalive(&full_serial)
                        }).await;
                        let ok = deploy.map(|r| r.is_ok()).unwrap_or(false);
                        KEEPALIVE_LAST_ATTEMPT.lock().unwrap().insert(key2, (now_ms, ok));
                    } else if !dev.serial.is_empty() && !dev.serial.contains(':') {
                        let s = dev.serial.clone();
                        let key2 = key.clone();
                        let deploy = spawn_blocking(move || {
                            let _ = AdbManager::start_agent_service(&s);
                            AdbManager::deploy_keepalive(&s)
                        }).await;
                        let ok = deploy.map(|r| r.is_ok()).unwrap_or(false);
                        KEEPALIVE_LAST_ATTEMPT.lock().unwrap().insert(key2, (now_ms, ok));
                    }
                }
            }
        });
    }
}

/// Envio manual (comando do botão) na mesma fila da rede que as campanhas. Ordem fixa: portão da rede
/// → aparelho. Respeita o espaçamento de início e o teto da rede (cada parte conta) e registra
/// a tentativa no chip. Horário e descadastro são conferidos de novo com o aparelho travado e antes de
/// cada parte; o envio é o mesmo das campanhas (WhatsApp aberto no aparelho, digitado tecla a tecla).
pub async fn send_manual_message(db: Arc<Database>, device: crate::db::Device, serial: String, phone: String, parts: Vec<String>) -> Result<(), String> {
    if parts.iter().all(|p| p.trim().is_empty()) { return Err("Informe a mensagem.".into()); }
    if let Some(reason) = db.network_send_block_reason(device.id) { return Err(format!("Rede deste aparelho pausada: {}", reason)); }
    let (hourly, daily) = db.network_limits()?;
    if let Some(reason) = parts_over_network_limit(parts.len(), hourly, daily) { return Err(reason); }
    let gate = crate::network_manager::gate_for(&db, device.id);
    let network_guard = timeout(Duration::from_secs(MANUAL_GATE_WAIT_SECS), gate.lock()).await
        .map_err(|_| "A rede está ocupada com outros envios. Tente novamente em instantes.".to_string())?;
    let wait = db.network_limit_wait_for(parts.len() as i64)?;
    if wait > 0 { return Err(format!("Teto da rede atingido. Tente novamente em até {} min.", wait.div_ceil(60))); }
    let Some((network_guard, device_guard)) = lock_device_after_gate(network_guard, device.id) else {
        return Err("Aparelho ocupado. Tente novamente.".into());
    };
    let chips = db.get_chips(device.id);
    if chips.len() != 1 { return Err("Cadastre exatamente um chip no aparelho para aplicar os limites de envio.".into()); }
    let cooldown = db.chip_cooldown_seconds(chips[0].id)?;
    if cooldown > 0 { return Err(format!("O chip deste aparelho está em descanso por mais {} s. Tente depois.", cooldown)); }
    sleep(crate::network_manager::reserve_send_start()).await;
    let db_after = db.clone();
    let serial_after = serial.clone();
    let device_id_after = device.id;
    let company_id_after = device.company_id;
    let send_result = spawn_blocking(move || {
        let _network_guard = network_guard;
        let _device_guard = device_guard;
        AdbManager::ensure_dispatch_target(&serial).map_err(|e| format!("Aparelho indisponível: {}", e))?;
        let company = device.company_id;
        let probe = crate::network_manager::AdbRouteProbe;
        if !crate::network_manager::ensure_route_before_batch(&db, device.id, &serial, company, &probe) {
            return Err("Envio bloqueado: rota de rede do aparelho pausada ou não verificada.".into());
        }
        let check = || within_send_window()
            && import_opt_out_from_device(&db, &serial, company)
            && !db.is_opted_out(company, &phone);
        if !check() { return Err("Envio bloqueado: descadastro ou aparelho indisponivel.".into()); }
        let chips = db.get_chips(device.id);
        if chips.len() != 1 { return Err("Cadastre exatamente um chip no aparelho para aplicar os limites de envio.".into()); }
        let chip = &chips[0];
        let attempt = {
            let _cap = crate::network_manager::network_cap_guard();
            let wait = db.network_limit_wait_for(parts.len() as i64)?;
            if wait > 0 { return Err(format!("Teto da rede atingido. Tente novamente em até {} min.", wait.div_ceil(60))); }
            let attempt = db.reserve_manual_attempt(chip, company, &phone)?;
            if let Err(e) = db.reserve_network_extra(attempt, parts.len()) {
                let _ = db.finish_chip_attempt(attempt, false);
                return Err(format!("Falha ao registrar a tentativa na rede: {}", e));
            }
            attempt
        };
        prepare_temp_contact_for_send(&serial, &phone);
        let result = AdbManager::send_guarded_whatsapp_parts(&db, &device, &serial, &phone, &parts, &check);
        record_send_source(&db, attempt, &serial);
        if let Err(ref e) = result {
            if e.starts_with("CONTA_RESTRITA:") {
                let _ = db.auto_ban_chip(chip.id, AUTO_BAN_HOURS);
            }
        }
        if let Err(e) = db.finish_chip_attempt(attempt, result.is_ok()) {
            return Err(format!("A mensagem pode ter saído, mas a tentativa não foi registrada: {}", e));
        }
        result
    }).await.map_err(|e| format!("Falha no envio manual: {}", e))?;
    if send_result.is_ok() {
        crate::network_manager::on_confirmed_send(db_after, device_id_after, serial_after, company_id_after, None).await;
    }
    send_result
}

/// Prefixo dos erros da régua em que nada foi digitado e o item pode ir por outro aparelho depois
/// (vez na rede, teto, descanso, limite do chip, freio, aparelho ocupado ou na espera).
pub const CADENCE_WAIT_PREFIX: &str = "ESPERA:";

/// Tira o aparelho da vez por `seconds`, na mesma lista de espera das campanhas.
pub fn cadence_bench_device(serial: &str, seconds: u64) {
    mark_device_unavailable(serial, seconds);
}

/// Situação de um aparelho online para a régua, com as mesmas regras do motor de campanha:
/// (trava que não passa sozinha logo, segundos de espera). Sem tocar no aparelho.
pub fn cadence_device_readiness(db: &Database, device: &crate::db::Device) -> (Option<String>, u64) {
    let serial = device_serial(device);
    if let Some(reason) = typing_block_reason(db, device) { return (Some(reason), 0); }
    if let Some(reason) = db.network_send_block_reason(device.id) {
        return (Some(format!("rede pausada: {}", reason)), 0);
    }
    let chips = db.get_chips(device.id);
    if chips.len() != 1 {
        return (Some("precisa de exatamente um chip cadastrado".into()), 0);
    }
    let chip = &chips[0];
    if chip_out_of_queue(chip) {
        return (Some(chip_block_reason(chip)), 0);
    }
    let mut wait = DEVICE_UNAVAILABLE_UNTIL.lock().ok()
        .and_then(|m| m.get(serial).map(|t| t.saturating_duration_since(Instant::now()).as_secs()))
        .unwrap_or(0);
    if let Ok(Some(rest)) = db.chip_brake_rest(chip.id) { wait = wait.max(rest.seconds); }
    // Falha ao ler conta como espera curta (falha fechada, tenta na próxima rodada).
    wait = wait.max(db.chip_cooldown_seconds(chip.id).unwrap_or(30));
    wait = wait.max(db.chip_limit_wait_seconds(chip).unwrap_or(60));
    (None, wait)
}

/// Envio de um aviso da régua pelo motor de envio das campanhas: mesma lista de espera de
/// aparelhos, mesmo portão da rede por aparelho, teto atômico, freio por respostas, descanso e
/// limite do chip, freio de falhas, contato temporário, digitação tecla a tecla e registro da
/// tentativa (origem do envio = posse para o próximo aviso). Erro com `CADENCE_WAIT_PREFIX`:
/// nada foi digitado.
pub async fn send_cadence_message(db: Arc<Database>, device: crate::db::Device, serial: String, phone: String, message: String, campaign_id: i32) -> Result<(), String> {
    let espera = |m: String| format!("{} {}", CADENCE_WAIT_PREFIX, m);
    let parts = AdbManager::single_bubble_part(&message);
    if parts.len() != 1 { return Err("Mensagem da régua vazia.".into()); }
    if let Some(reason) = db.network_send_block_reason(device.id) { return Err(espera(format!("Rede deste aparelho pausada: {}", reason))); }
    let (blocked, wait) = cadence_device_readiness(&db, &device);
    if let Some(b) = blocked { return Err(espera(b)); }
    if wait > 0 { return Err(espera(format!("aparelho volta em {} s", wait))); }
    // Freio por respostas, como em cada envio de campanha: pausado tira o aparelho da vez.
    let chips = db.get_chips(device.id);
    if chips.len() != 1 { return Err(espera("Cadastre exatamente um chip no aparelho para aplicar os limites de envio.".into())); }
    let ritmo_reduzido = match db.apply_reply_brake(&chips[0], &device) {
        Ok(status) if status.state == "pausado" => {
            mark_device_unavailable(&serial, 30);
            return Err(espera(status.reason));
        }
        Ok(status) => status.state == "reduzido",
        Err(e) => return Err(espera(format!("freio por respostas não conferido: {}", e))),
    };
    let gate = crate::network_manager::gate_for(&db, device.id);
    let network_guard = timeout(Duration::from_secs(MANUAL_GATE_WAIT_SECS), gate.lock()).await
        .map_err(|_| espera("A rede está ocupada com outros envios.".to_string()))?;
    let wait = db.network_limit_wait_for(1).map_err(|e| espera(e))?;
    if wait > 0 { return Err(espera(format!("Teto da rede atingido. Próxima tentativa em até {} min.", wait.div_ceil(60)))); }
    let Some((network_guard, device_guard)) = lock_device_after_gate(network_guard, device.id) else {
        mark_device_unavailable(&serial, DEVICE_BUSY_RETRY_SECS);
        return Err(espera("Aparelho ocupado.".into()));
    };
    let cooldown = db.chip_cooldown_seconds(chips[0].id).map_err(|e| espera(e))?;
    if cooldown > 0 { return Err(espera(format!("O chip deste aparelho está em descanso por mais {} s.", cooldown))); }
    // Intervalo da fila da rede (mesmo das campanhas e do envio manual).
    sleep(crate::network_manager::reserve_send_start()).await;
    spawn_blocking(move || {
        let _network_guard = network_guard;
        let _device_guard = device_guard;
        if let Err(e) = AdbManager::ensure_dispatch_target(&serial) {
            mark_device_unavailable(&serial, 60);
            return Err(espera(format!("Aparelho indisponível: {}", e)));
        }
        let company = device.company_id;
        let check = || within_send_window()
            && import_opt_out_from_device(&db, &serial, company)
            && !db.is_opted_out_any_company(&phone);
        let probe = crate::network_manager::AdbRouteProbe;
        if !crate::network_manager::ensure_route_before_batch(&db, device.id, &serial, company, &probe) {
            mark_device_unavailable(&serial, 60);
            return Err(espera("Envio bloqueado: rota de rede do aparelho pausada ou não verificada.".into()));
        }
        if !check() { return Err("Envio bloqueado: fora do horário, descadastro ou aparelho indisponível.".into()); }
        let chips = db.get_chips(device.id);
        if chips.len() != 1 { return Err(espera("Cadastre exatamente um chip no aparelho para aplicar os limites de envio.".into())); }
        let chip = &chips[0];
        let limit_wait = db.chip_limit_wait_seconds(chip).map_err(|e| espera(e))?;
        if limit_wait > 0 { return Err(espera(format!("limite do chip: volta em {} s", limit_wait))); }
        // Teto da rede atômico, como nas campanhas: a bolha única conta 1.
        let attempt = {
            let _cap = crate::network_manager::network_cap_guard();
            let wait = db.network_limit_wait_for(1).map_err(|e| espera(e))?;
            if wait > 0 { return Err(espera(format!("Teto da rede atingido. Próxima tentativa em até {} min.", wait.div_ceil(60)))); }
            let attempt = db.reserve_chip_attempt(chip, company, campaign_id, &phone, false).map_err(|e| espera(e))?;
            if let Err(e) = db.reserve_network_extra(attempt, 1) {
                let _ = db.finish_chip_attempt(attempt, false);
                return Err(format!("Falha ao registrar a tentativa na rede: {}", e));
            }
            attempt
        };
        prepare_temp_contact_for_send(&serial, &phone);
        let result = AdbManager::send_guarded_whatsapp_parts(&db, &device, &serial, &phone, &parts, &check);
        record_send_source(&db, attempt, &serial);
        if let Err(ref e) = result {
            if e.starts_with("CONTA_RESTRITA:") {
                let _ = db.auto_ban_chip(chip.id, AUTO_BAN_HOURS);
            }
        }
        if ritmo_reduzido {
            let _ = db.extend_chip_cooldown(chip.id, 120);
        }
        if let Err(e) = db.finish_chip_attempt(attempt, result.is_ok()) {
            return Err(format!("INCERTO: a mensagem pode ter saído, mas a tentativa não foi registrada: {}", e));
        }
        result
    }).await.map_err(|e| format!("Falha no envio da régua: {}", e))?
}


#[cfg(test)]
mod dispatcher_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn import_opt_out_salva_revisao_no_banco_e_usa_arquivo_so_como_reserva() {
        let db_path = std::env::temp_dir().join(format!("esfera_disp_rev_{}.db", std::process::id()));
        let fallback_path = std::env::temp_dir().join(format!("esfera_disp_fallback_{}.jsonl", std::process::id()));
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&fallback_path);

        let db = Database::init(db_path.to_string_lossy().as_ref()).expect("db init");
        let payload = concat!(
            "{\"title\":\"Cliente Sem Numero\",\"text\":\"SAIR agora\"}\n",
            "{\"title\":\"Esfera 5575988052539\",\"text\":\"SAIR\"}\n"
        );

        let all_saved = process_opt_out_jsonl(&db, "192.168.1.90:5555", 1, payload, Some(&fallback_path));
        assert!(all_saved);

        // O pedido com número foi descadastrado direto:
        assert!(db.is_opted_out(1, "5575988052539"));

        // O pedido sem número foi para ESF_OptOutReview no banco e NÃO criou o arquivo de reserva:
        let reviews = db.list_opt_out_reviews(1, Some("pending"));
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].title, "Cliente Sem Numero");
        assert_eq!(reviews[0].text, "SAIR agora");
        assert_eq!(reviews[0].device, "192.168.1.90:5555");
        assert!(!fallback_path.exists(), "arquivo de reserva não deve ser escrito quando o banco funciona");

        // Simula falha no banco (tabela removida) -> deve gravar no arquivo de reserva
        db.pooled_conn().unwrap().execute("DROP TABLE ESF_OptOutReview;", []).unwrap();
        let line_sem_num = "{\"title\":\"Contato Oculto\",\"text\":\"pare de mandar\"}\n";
        let ok_fallback = process_opt_out_jsonl(&db, "192.168.1.90:5555", 1, line_sem_num, Some(&fallback_path));
        assert!(!ok_fallback, "não apaga o lote sem registrar a revisão no banco");
        assert!(fallback_path.exists(), "arquivo de reserva deve ser criado quando o banco falha");
        let saved_jsonl = std::fs::read_to_string(&fallback_path).unwrap();
        assert!(saved_jsonl.contains("Contato Oculto"));

        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(&fallback_path);
    }

    #[test]
    fn contatos_concorrentes_nao_duplicam_e_panico_libera_a_trava() {
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let calls = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..2).map(|_| {
            let barrier=barrier.clone(); let calls=calls.clone();
            std::thread::spawn(move || {
                barrier.wait();
                ensure_temp_contact_with("test-concurrent", "11999990001", |_| Ok(vec![]), |_,_,_| { calls.fetch_add(1, Ordering::SeqCst); std::thread::sleep(std::time::Duration::from_millis(50)); Ok(Some(1)) })
            })
        }).collect();
        for handle in handles { let _ = handle.join().unwrap(); }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let failed=std::panic::catch_unwind(|| ensure_temp_contact_with("test-panic", "11999990002", |_| Ok(vec![]), |_,_,_| -> Result<Option<i64>,String> { panic!("teste") }));
        assert!(failed.is_err());
        assert!(ensure_temp_contact_with("test-panic", "11999990002", |_| Ok(vec![]), |_,_,_| Ok(Some(2))));
    }

    #[test]
    fn contato_salvo_com_55_vale_para_numero_sem_55() {
        let serial = "test-serial-canonico-01";
        let inserted = AtomicUsize::new(0);
        let created = ensure_temp_contact_with(serial, "(75) 98805-2539",
            |_| Ok(vec!["Esfera 5575988052539".to_string()]),
            |_, _, _| { inserted.fetch_add(1, Ordering::SeqCst); Ok(Some(1)) });
        assert!(!created);
        assert_eq!(inserted.load(Ordering::SeqCst), 0, "o contato já salvo não é recriado");
        assert_eq!(temp_key(serial, "75988052539"), temp_key(serial, "+55 75 98805-2539"));
        assert_eq!(temp_contact_name("(75) 98805-2539"), "Esfera 5575988052539");
    }

    #[test]
    fn ensure_temp_contact_carrega_existentes_uma_vez_por_aparelho_e_nao_duplica_apos_reinicio() {
        let serial = "test-serial-restart-01";
        if let Ok(mut s) = TEMP_CONTACTS.lock() {
            s.retain(|k| !k.starts_with(&format!("{}|", serial)));
        }
        if let Ok(mut d) = TEMP_CONTACTS_LOADED_DEVICES.lock() {
            d.remove(serial);
        }

        // Também valida o parser da saída do `content query` na conta esfera_temp:
        let sample_query = "Row: 0 data1=Esfera 5575988052539\nRow: 1 data1=Esfera 5511977776666\n";
        let parsed = AdbManager::parse_temporary_contact_names_from_query(sample_query);
        assert_eq!(parsed, vec!["Esfera 5575988052539".to_string(), "Esfera 5511977776666".to_string()]);

        let loader_calls = AtomicUsize::new(0);
        let inserter_calls = AtomicUsize::new(0);

        // 1ª chamada após reiniciar: número 5575988052539 já existe no aparelho -> carrega 1 vez e NÃO insere de novo
        let created_existing = ensure_temp_contact_with(
            serial,
            "+55 (75) 98805-2539",
            |_| {
                loader_calls.fetch_add(1, Ordering::SeqCst);
                Ok(parsed.clone())
            },
            |_, _, _| {
                inserter_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(101))
            },
        );
        assert!(!created_existing, "não deve duplicar contato que já existia na conta esfera_temp");
        assert_eq!(loader_calls.load(Ordering::SeqCst), 1, "deve consultar o aparelho na 1ª chamada");
        assert_eq!(inserter_calls.load(Ordering::SeqCst), 0, "não deve inserir contato já existente");

        // 2ª chamada no mesmo aparelho para número novo -> NÃO consulta o aparelho de novo, insere 1 vez
        let created_new = ensure_temp_contact_with(
            serial,
            "5575999991111",
            |_| {
                loader_calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![])
            },
            |_, name, _| {
                assert_eq!(name, "Esfera 5575999991111");
                inserter_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(102))
            },
        );
        assert!(created_new, "deve criar contato inédito");
        assert_eq!(loader_calls.load(Ordering::SeqCst), 1, "não deve consultar content query novamente para o mesmo aparelho");
        assert_eq!(inserter_calls.load(Ordering::SeqCst), 1);

        // 3ª chamada para o mesmo número novo -> já consta em memória, não insere nem consulta
        let created_again = ensure_temp_contact_with(
            serial,
            "5575999991111",
            |_| {
                loader_calls.fetch_add(1, Ordering::SeqCst);
                Ok(vec![])
            },
            |_, _, _| {
                inserter_calls.fetch_add(1, Ordering::SeqCst);
                Ok(Some(103))
            },
        );
        assert!(!created_again);
        assert_eq!(loader_calls.load(Ordering::SeqCst), 1);
        assert_eq!(inserter_calls.load(Ordering::SeqCst), 1);
    }
}

#[cfg(test)]
mod variant_pool_tests {
    use super::{pool_take, VariantPool};

    #[test]
    fn combinacoes_nao_repetem_e_guardam_versoes_novas() {
        let mut pool = VariantPool::default();
        let a = pool_take(&mut pool, Some(vec!["Oi {nome}".into(), "Corpo A".into(), "Fim A".into()])).unwrap();
        assert_eq!(a, vec!["Oi {nome}", "Corpo A", "Fim A"]);
        let b = pool_take(&mut pool, Some(vec!["Olá {nome}".into(), "Corpo B".into(), "Fim A".into()])).unwrap();
        assert_eq!(b, vec!["Olá {nome}", "Corpo B", "Fim A"]);
        assert_eq!(pool.parts[2].len(), 1, "versão repetida não duplica");
        // Sem versão nova: as 2x2x1 = 4 combinações saem sem repetir.
        let mut seen = std::collections::HashSet::new();
        seen.insert(a.join("|"));
        seen.insert(b.join("|"));
        for _ in 0..2 {
            assert!(seen.insert(pool_take(&mut pool, None).unwrap().join("|")));
        }
        assert_eq!(seen.len(), 4);
        // Banco esgotado: recomeça em vez de travar a campanha.
        assert!(pool_take(&mut pool, None).is_some());
    }

    #[test]
    fn worker_e_unico_por_campanha_e_versao() {
        let mut workers = super::PoolWorkers::default();
        let a = (91, 1);
        assert!(workers.start(a));
        assert!(!workers.start(a));
        assert!(workers.start((92, 1)));
        assert!(workers.start((91, 2)));
        assert!(!workers.is_current(a));
        workers.finish(a);
        assert!(!workers.entries.contains_key(&a));
        workers.finish((91, 2));
        assert!(!workers.start((91, 2)), "cooldown evita rajadas");
    }

    #[test]
    fn falha_do_aparelho_antes_do_envio_passa_o_contato_para_outro() {
        assert!(super::device_side_miss("A conversa com 5511 não abriu: o número não apareceu na busca do WhatsApp"));
        assert!(super::device_side_miss("Nenhum campo de texto focado na tela para digitar"));
        assert!(super::device_side_miss("O texto no campo não confere com a mensagem; envio cancelado"));
        assert!(!super::device_side_miss("PARCIAL: 1/2 partes enviadas; parte 2 falhou: A conversa não abriu"));
        // Item 223: corte com partes entregues vira "incomplete" com a contagem; dúvida fica "partial".
        assert_eq!(super::delivered_parts("PARCIAL: 2/3 partes enviadas; parte 3 falhou: SEM_CONVERSA: a conversa não está na tela"), Some(2));
        assert_eq!(super::delivered_parts("PARCIAL: 1/3 partes enviadas; interrompido (descadastro ou campanha parada)"), Some(1));
        assert_eq!(super::delivered_parts("PARCIAL: 2/3 partes enviadas; INCERTO: o campo esvaziou"), None);
        assert_eq!(super::delivered_parts("INCERTO: o WhatsApp marcou a mensagem como não enviada"), None);
        assert_eq!(super::delivered_parts("PARCIAL: 3/3 partes enviadas"), None);
        assert_eq!(super::delivered_parts("PARCIAL: x/3 partes enviadas"), None);
    }

    /// Item 223 (09/12): supressão por contato antes de cada envio, falha fechada.
    #[test]
    fn supressao_por_contato_bloqueia_e_falha_fechada() {
        use crate::live_cadence::{VpsPhoneFlags, VpsSuppressionResult};
        let tel = super::suppression_phone("(75) 98805-2539").unwrap();
        assert_eq!(tel, "5575988052539");
        assert_eq!(super::suppression_phone("5575988052539").as_deref(), Some("5575988052539"));
        assert!(super::suppression_phone("12345").is_none());
        let resp = |flags: VpsPhoneFlags, cnpj: bool| {
            let mut r = VpsSuppressionResult { cnpj_suprimido: cnpj, motivos_cnpj: if cnpj { vec!["conversa_ativa".into()] } else { vec![] }, ..Default::default() };
            r.telefones.insert("5575988052539".into(), flags);
            let mut m = std::collections::HashMap::new();
            m.insert(super::DOC_SEM_DOCUMENTO.to_string(), r.clone());
            m.insert("12345678000199".to_string(), r);
            m
        };
        let neutro = super::DOC_SEM_DOCUMENTO;
        assert_eq!(super::contact_suppression_reason(&resp(VpsPhoneFlags::default(), false), neutro, &tel).unwrap(), None);
        assert_eq!(super::contact_suppression_reason(&resp(VpsPhoneFlags { optout: true, ..Default::default() }, true), neutro, &tel).unwrap().as_deref(), Some("optout"));
        assert_eq!(super::contact_suppression_reason(&resp(VpsPhoneFlags { aguardando_humano: true, conversa_ativa: true, ..Default::default() }, true), neutro, &tel).unwrap().as_deref(), Some("aguardando_humano+conversa_ativa"));
        // CNPJ real travado por outro telefone do mesmo devedor também barra.
        assert_eq!(super::contact_suppression_reason(&resp(VpsPhoneFlags::default(), true), "12345678000199", &tel).unwrap().as_deref(), Some("cnpj:conversa_ativa"));
        // Falha fechada: sem o documento ou sem o telefone na resposta, não envia.
        assert!(super::contact_suppression_reason(&std::collections::HashMap::new(), neutro, &tel).is_err());
        assert!(super::contact_suppression_reason(&resp(VpsPhoneFlags::default(), false), neutro, "5511999990000").is_err());
        // Documento da planilha (CNPJ/CPF) ou o neutro.
        let mut c = crate::db::Contact { id: 1, campaign_id: 1, contact_name: String::new(), phone: tel.clone(), status: "pending".into(), sent_at: None, extra_fields: std::collections::HashMap::new() };
        assert_eq!(super::contact_document(&c), neutro);
        c.extra_fields.insert("CNPJ".into(), "12.345.678/0001-99".into());
        assert_eq!(super::contact_document(&c), "12345678000199");
        assert!(!super::device_side_miss("INCERTO: o campo de mensagem mudou"));
        assert!(!super::device_side_miss("SEM_WHATSAPP: número sem conta"));
    }

    #[test]
    fn so_conversa_que_nao_abre_conta_contra_o_numero() {
        assert!(super::number_side_miss("A conversa com 5511 não abriu: o número não apareceu na busca do WhatsApp"));
        assert!(super::number_side_miss("A conversa com 5511 não abriu (o número pode não ter WhatsApp)"));
        assert!(!super::number_side_miss("A conversa com 5511 não abriu (alerta de rede lenta no WhatsApp)"));
        assert!(!super::number_side_miss("Nenhum campo de texto focado na tela para digitar"));
        assert!(!super::number_side_miss("PARCIAL: 1/2 partes enviadas; parte 2 falhou: A conversa não abriu"));
        assert!(!super::number_side_miss("APARELHO: TELA_BLOQUEADA a conversa não abriu"));
    }

    #[test]
    fn banco_vazio_retorna_imediatamente_mesmo_com_worker_ativo() {
        let mut pool = VariantPool::default();
        let mut workers = super::PoolWorkers::default();
        assert!(workers.start((93, 1)));
        assert!(pool_take(&mut pool, None).is_none());
        assert!(!workers.start((93, 1)));
    }

    #[test]
    fn preenchimento_nao_marca_combinacao_como_usada() {
        let mut pool = VariantPool::default();
        super::pool_store(&mut pool, vec!["Oi {nome}".into(), "Corpo".into()]);
        assert!(pool.used.is_empty());
        assert_eq!(pool_take(&mut pool, None).unwrap(), vec!["Oi {nome}", "Corpo"]);
    }

    #[test]
    fn banco_vazio_sem_versao_nova_cai_no_texto_original() {
        let mut pool = VariantPool::default();
        assert!(pool_take(&mut pool, None).is_none());
    }

    #[test]
    fn cadeia_reserva_inclui_gemini_web_logo_apos_groq() {
        let tmp = std::env::temp_dir().join(format!(
            "esfera_chain_gemini_web_test_{}_{}.db",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let db = crate::db::Database::init(tmp.to_str().unwrap()).expect("db temp");
        db.save_ai_provider_key(1, "groq", "gsk_test", "", "openai/gpt-oss-120b").unwrap();
        db.save_ai_provider_key(1, "gemini_web", "connected", "http://127.0.0.1:9223", "gemini-web").unwrap();
        db.save_ai_provider_key(1, "cerebras", "csk_test", "", "llama3.1-8b").unwrap();
        db.save_ai_provider_key(1, "openrouter", "sk-or-test", "", "meta-llama/llama-3.3-70b-instruct:free").unwrap();

        let primary = crate::db::AiConfig {
            company_id: 1,
            provider: "groq".to_string(),
            model: "openai/gpt-oss-120b".to_string(),
            temperature: 0.7,
            system_prompt: String::new(),
            api_key: "gsk_test".to_string(),
            endpoint: String::new(),
        };

        let chain = super::build_ai_fallback_chain(&db, 1, &primary);
        let providers_and_models: Vec<(String, String)> = chain
            .iter()
            .map(|c| (c.provider.clone(), c.model.clone()))
            .collect();

        assert_eq!(
            providers_and_models,
            vec![
                ("groq".to_string(), "openai/gpt-oss-120b".to_string()),
                ("groq".to_string(), "openai/gpt-oss-20b".to_string()),
                ("gemini_web".to_string(), "gemini-web".to_string()),
                ("cerebras".to_string(), "llama3.1-8b".to_string()),
                ("openrouter".to_string(), "meta-llama/llama-3.3-70b-instruct:free".to_string()),
                ("openrouter".to_string(), "openrouter/free".to_string()),
            ]
        );

        db.save_ai_provider_key(1, "vps_ia", "teste", "https://localhost/v1/chat/completions", "qwen3:4b-instruct").unwrap();
        let with_vps = super::build_ai_fallback_chain(&db, 1, &primary);
        let providers: Vec<&str> = with_vps.iter().map(|c| c.provider.as_str()).collect();
        assert_eq!(&providers[..4], &["groq", "groq", "vps_ia", "gemini_web"]);

        // Se desconectar o gemini_web (chave vazia), ele sai da cadeia:
        db.save_ai_provider_key(1, "gemini_web", "", "", "").unwrap();
        let chain_disconnected = super::build_ai_fallback_chain(&db, 1, &primary);
        assert!(!chain_disconnected.iter().any(|c| c.provider == "gemini_web"));

        let _ = std::fs::remove_file(tmp);
    }

    /// Item 72 (30/11): com a fila das IAs de assinatura configurada, agy/Luna vêm antes de tudo e Groq,
    /// Cloudflare e a IA própria da VPS (Ollama) viram reserva, nesta ordem; sem a fila nada muda.
    #[test]
    fn cadeia_com_fila_vps_poe_assinatura_primeiro() {
        let tmp = std::env::temp_dir().join(format!(
            "esfera_chain_fila_vps_test_{}_{}.db",
            std::process::id(),
            chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        let db = crate::db::Database::init(tmp.to_str().unwrap()).expect("db temp");
        db.save_ai_provider_key(1, "groq", "gsk_test", "", "openai/gpt-oss-120b").unwrap();
        db.save_ai_provider_key(1, "cloudflare", "cf_test", "https://api.cloudflare.com/client/v4/accounts/x/ai/v1", "@cf/meta/llama").unwrap();
        db.save_ai_provider_key(1, "openrouter", "sk-or-test", "", "meta-llama/llama-3.3-70b-instruct:free").unwrap();
        db.save_ai_provider_key(1, "vps_ia", "teste", "https://localhost/v1/chat/completions", "qwen3:4b-instruct").unwrap();
        // Como a empresa 1 está hoje: IA própria da VPS como principal.
        let primary = crate::db::AiConfig {
            company_id: 1,
            provider: "vps_ia".to_string(),
            model: "qwen3:4b-instruct".to_string(),
            temperature: 0.7,
            system_prompt: "prompt da campanha".to_string(),
            api_key: String::new(),
            endpoint: String::new(),
        };
        let nomes = |chain: &[crate::db::AiConfig]| chain.iter().map(|c| c.provider.clone()).collect::<Vec<_>>();

        let sem_fila = super::build_ai_fallback_chain(&db, 1, &primary);
        assert_eq!(nomes(&sem_fila), vec!["vps_ia", "groq", "groq", "openrouter", "openrouter", "cloudflare"]);

        let token = "t".repeat(24);
        db.save_ai_provider_key(1, "fila_vps", &token, "https://fila.exemplo", "agy,luna,terra").unwrap();
        let com_fila = super::build_ai_fallback_chain(&db, 1, &primary);
        assert_eq!(nomes(&com_fila), vec!["fila_vps", "groq", "groq", "cloudflare", "vps_ia", "openrouter", "openrouter"]);
        assert_eq!(com_fila[0].api_key, token);
        assert_eq!(com_fila[0].endpoint, "https://fila.exemplo");
        assert_eq!(com_fila[0].model, "luna,agy,terra", "disparo: Luna (Codex) 1ª, agy Hydrogen 2ª (dono, 03/12)");
        assert_eq!(com_fila[0].system_prompt, "prompt da campanha");
        assert_eq!(com_fila[1].model, "openai/gpt-oss-120b");
        assert_eq!(com_fila[2].model, "openai/gpt-oss-20b");
        assert_eq!(com_fila[6].model, "openrouter/free");

        // Token apagado: a fila sai e a cadeia volta a ser a de antes.
        db.save_ai_provider_key(1, "fila_vps", "", "https://fila.exemplo", "").unwrap();
        assert_eq!(nomes(&super::build_ai_fallback_chain(&db, 1, &primary)), nomes(&sem_fila));

        let _ = std::fs::remove_file(tmp);
    }
}

/// Botão "Só enviar com texto gerado pela IA", com uma IA de mentira local (nenhuma rede externa).
#[cfg(test)]
mod somente_ia_tests {
    use super::*;
    use crate::ai_engine::texto_aprovado_tests::{CORPO_GEAP, CORPO_GEAP_IA};
    use crate::db::{AiConfig, Campaign, Contact};

    const SAUDACAO: &str = "Sr.(a) {NOME DEVEDOR}, processo {PROCESSO}, CPF {CPF PARCIAL}. Esperamos encontrá-lo(a) bem!";
    const FIM: &str = "Caso já tenha efetuado o pagamento, por gentileza, desconsidere esta notificação. Dúvidas: WhatsApp Realess (47) 99675-5648 ou telefone 0800 000 3959. Tenha um excelente dia! Para deixar de receber mensagens por este canal, responda SAIR.";

    /// IA de mentira: devolve `resposta` (None = 503) e guarda o que recebeu.
    struct IaFalsa { url: String, resposta: Arc<Mutex<Option<String>>>, pedidos: Arc<Mutex<Vec<String>>> }

    async fn ia_falsa(resposta: Option<&str>) -> IaFalsa {
        let (r, p) = (Arc::new(Mutex::new(resposta.map(String::from))), Arc::new(Mutex::new(Vec::new())));
        let (r2, p2) = (r.clone(), p.clone());
        let rota = axum::Router::new().fallback(move |corpo: String| {
            let (r, p) = (r2.clone(), p2.clone());
            async move {
                p.lock().unwrap().push(corpo);
                match r.lock().unwrap().clone() {
                    Some(t) => (axum::http::StatusCode::OK, serde_json::json!({"choices":[{"message":{"content":t}}]}).to_string()),
                    None => (axum::http::StatusCode::SERVICE_UNAVAILABLE, "{}".to_string()),
                }
            }
        });
        let ouvinte = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/v1/chat/completions", ouvinte.local_addr().unwrap());
        tokio::spawn(async move { let _ = axum::serve(ouvinte, rota).await; });
        IaFalsa { url, resposta: r, pedidos: p }
    }

    /// Banco temporário com a campanha GEAP em execução e um contato pendente com dados inventados.
    fn montar(tag: &str, ia: &IaFalsa, use_ai: bool, ai_required: bool) -> (Arc<Database>, Campaign, Contact) {
        let path = std::env::temp_dir().join(format!("esfera_somente_ia_{}_{}.db", tag, std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Arc::new(Database::init(path.to_string_lossy().as_ref()).unwrap());
        db.save_ai_config(&AiConfig { company_id: 1, provider: "openai".into(), model: "teste".into(), temperature: 0.7, system_prompt: String::new(), api_key: "chave".into(), endpoint: ia.url.clone() }).unwrap();
        static PROXIMA: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(995_000);
        db.pooled_conn().unwrap().execute("INSERT INTO ESF_Campaign(CampaignId,CampaignName,CompanyId,ExcluidoEm) VALUES(?1,'reserva de id',1,'x')",
            [PROXIMA.fetch_add(10, std::sync::atomic::Ordering::SeqCst)]).unwrap();
        let id = db.create_campaign(&Campaign { id: 0, return_number: String::new(), name: "Teste GEAP".into(), greeting: SAUDACAO.into(), message: CORPO_GEAP.into(), closing: FIM.into(),
            delay_min: 30, delay_max: 60, use_spintax: false, use_ai, ai_model: String::new(), ai_provider: String::new(), ai_prompt: String::new(), device_ids: vec![], status: "running".into(),
            contacts_count: 0, sent_count: 0, failed_count: 0, company_id: 1, updated_at: String::new(), pause_reason: None, ai_required: Some(ai_required) }).unwrap();
        db.import_contacts(id, vec![("MARIA INVENTADA DA SILVA".into(), "5575988052539".into())]).unwrap();
        let mut contato = db.get_pending_contacts(id, 1).remove(0);
        contato.extra_fields = [("PROCESSO", "123/456789"), ("CPF PARCIAL", "***456789**")].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        (db.clone(), campanha(&db, id), contato)
    }

    fn campanha(db: &Database, id: i32) -> Campaign { db.get_campaigns(1).into_iter().find(|c| c.id == id).unwrap() }

    /// Nem enviado, nem falho, nem com tentativa gasta: segue o primeiro da fila.
    fn continua_pendente(db: &Database, c: &Contact) -> bool {
        db.get_pending_contacts(c.campaign_id, 10).iter().any(|p| p.id == c.id && p.status == "pending" && p.sent_at.is_none())
    }

    #[tokio::test]
    async fn ia_fora_do_ar_nao_envia_pausa_com_motivo_e_ia_volta_envia() {
        let ia = ia_falsa(None).await;
        let (db, camp, contato) = montar("fora", &ia, true, true);
        assert_eq!(prepare_or_pause(&db, &camp, &contato, &None).await, None, "sem IA nada sai");
        let parada = campanha(&db, camp.id);
        assert_eq!(parada.status, "paused");
        let motivo = parada.pause_reason.unwrap();
        assert!(motivo.contains("IA") && motivo.contains("nada foi enviado"), "{}", motivo);
        assert!(continua_pendente(&db, &contato));
        assert_eq!((parada.sent_count, parada.failed_count), (0, 0));
        let tentativas = ia.pedidos.lock().unwrap().len();
        assert!((1..=3).contains(&tentativas), "poucas tentativas: {}", tentativas);

        // A IA volta e a pessoa retoma.
        *ia.resposta.lock().unwrap() = Some(CORPO_GEAP_IA.into());
        db.set_campaign_status(camp.id, "running").unwrap();
        let texto = prepare_or_pause(&db, &campanha(&db, camp.id), &contato, &None).await.expect("com IA envia");
        assert_eq!(texto, format!("Sr.(a) MARIA INVENTADA DA SILVA, processo 123/456789, CPF ***456789**. Esperamos encontrá-lo(a) bem!\n\n{}\n\n{}", CORPO_GEAP_IA, FIM));
        assert_eq!(campanha(&db, camp.id).status, "running");
        // Travas do envio com o texto já preenchido.
        assert_eq!(finalize_contact_message(&texto, &contato).unwrap(), texto);
        assert!(!AiEngine::has_money(&texto) && find_link(&texto).is_none());
        // Nenhum dado pessoal foi para a IA.
        let pedidos = ia.pedidos.lock().unwrap().join("\n");
        for dado in ["MARIA", "INVENTADA", "123/456789", "456789", "5575988052539", "988052539"] {
            assert!(!pedidos.contains(dado), "foi para a IA: {}", dado);
        }
        assert!(pedidos.contains("GEAP"));
    }

    #[tokio::test]
    async fn texto_invalido_conta_como_falha_e_outra_ia_pode_salvar() {
        let ia = ia_falsa(Some(&CORPO_GEAP_IA.replace("0800 728 8300", "0800 728 9999"))).await;
        let (db, camp, contato) = montar("invalido", &ia, true, true);
        assert_eq!(prepare_or_pause(&db, &camp, &contato, &None).await, None);
        assert_eq!(campanha(&db, camp.id).status, "paused");
        assert!(continua_pendente(&db, &contato));
        // Outro provedor da cadeia com texto bom: segue, sem cair no texto aprovado.
        let boa = ia_falsa(Some(CORPO_GEAP_IA)).await;
        db.save_ai_provider_key(1, "cloudflare", "chave", &boa.url, "teste").unwrap();
        db.set_campaign_status(camp.id, "running").unwrap();
        let texto = prepare_or_pause(&db, &campanha(&db, camp.id), &contato, &None).await.unwrap();
        assert!(texto.contains(CORPO_GEAP_IA) && !texto.contains(CORPO_GEAP));
    }

    #[tokio::test]
    async fn botao_desligado_pode_enviar_o_texto_aprovado() {
        let ia = ia_falsa(None).await;
        // Sem IA na campanha: sai o texto aprovado, sem chamar a IA.
        let (db, camp, contato) = montar("sem_ia", &ia, false, false);
        let texto = prepare_or_pause(&db, &camp, &contato, &None).await.unwrap();
        assert!(texto.starts_with("Sr.(a) MARIA INVENTADA DA SILVA, processo 123/456789") && texto.contains(CORPO_GEAP) && texto.ends_with(FIM));
        assert!(ia.pedidos.lock().unwrap().is_empty());
        assert!(check_ai_before_start(&db, &camp).is_ok());
        // Com IA fora do ar e botão desligado (campanha que já existia): comportamento de hoje.
        let (db, camp, contato) = montar("desligado", &ia, true, false);
        let built = build_message_with_wait(db.clone(), camp.clone(), contato, None, Duration::from_millis(300)).await;
        assert!(built.text.contains(CORPO_GEAP) && built.fallback);
        assert_eq!(campanha(&db, camp.id).status, "running");
    }

    #[tokio::test]
    async fn botao_ligado_com_a_ia_desligada_nao_inicia_nem_envia() {
        let ia = ia_falsa(Some(CORPO_GEAP_IA)).await;
        let (db, camp, contato) = montar("combinacao", &ia, false, true);
        let e = check_ai_before_start(&db, &camp).unwrap_err();
        assert!(e.contains("Reescrever mensagens com IA"), "{}", e);
        assert_eq!(prepare_or_pause(&db, &camp, &contato, &None).await, None);
        assert_eq!(campanha(&db, camp.id).status, "paused");
        assert!(continua_pendente(&db, &contato));
    }

    #[tokio::test]
    async fn inicio_so_com_a_ia_gerando_o_texto_do_primeiro_contato() {
        let ia = ia_falsa(None).await;
        let (db, camp, contato) = montar("inicio", &ia, true, true);
        let (db2, camp2) = (db.clone(), camp.clone());
        let e = spawn_blocking(move || check_ai_before_start(&db2, &camp2)).await.unwrap().unwrap_err();
        assert!(e.contains("IA") && e.contains("nada foi enviado"), "{}", e);
        *ia.resposta.lock().unwrap() = Some(CORPO_GEAP_IA.into());
        let (db2, camp2) = (db.clone(), camp.clone());
        spawn_blocking(move || check_ai_before_start(&db2, &camp2)).await.unwrap().unwrap();
        // A IA cai logo depois do início: o próximo texto não sai.
        *ia.resposta.lock().unwrap() = None;
        let mut outro = contato.clone();
        outro.id += 1000;
        assert_eq!(prepare_or_pause(&db, &camp, &outro, &None).await, None);
        assert_eq!(campanha(&db, camp.id).status, "paused");
    }

    /// Corpo com mais de um parágrafo: cada pedido à IA leva só os itens fixos do próprio parágrafo, e
    /// pede sem emoji (a trava de saída recusa emoji que não está no texto aprovado).
    #[tokio::test]
    async fn cada_paragrafo_vai_para_a_ia_so_com_os_proprios_itens_fixos() {
        let ia = ia_falsa(None).await;
        let (db, mut camp, contato) = montar("paragrafos", &ia, true, true);
        camp.message = "Ligue para a central GEAP no telefone 0800 728 8300 e fale com a equipe.\n\nO atendimento da ANS Nº 323080 acontece de segunda a sexta.".into();
        assert!(ai_text_required(&db, &camp, &contato).await.is_err());
        let pedidos = ia.pedidos.lock().unwrap().clone();
        let do_primeiro: Vec<_> = pedidos.iter().filter(|p| p.contains("Ligue para a central")).collect();
        let do_segundo: Vec<_> = pedidos.iter().filter(|p| p.contains("acontece de segunda")).collect();
        assert!(!do_primeiro.is_empty() && !do_segundo.is_empty());
        assert!(do_primeiro.iter().all(|p| p.contains("0800 728 8300") && !p.contains("323080")), "item de outro parágrafo no primeiro");
        assert!(do_segundo.iter().all(|p| p.contains("323080") && !p.contains("0800 728 8300") && !p.contains("GEAP")), "item de outro parágrafo no segundo");
        assert!(pedidos.iter().all(|p| p.contains("nem emoji")), "a regra tem que pedir sem emoji");
    }

    /// Conferência do último instante, depois da espera do chip: pausar ou ligar o botão segura o texto.
    #[tokio::test]
    async fn ligar_o_botao_durante_a_espera_segura_o_texto_sem_ia() {
        let ia = ia_falsa(None).await;
        let (db, camp, _) = montar("ultimo", &ia, true, false);
        assert!(may_start_typing(&db, camp.id, false).is_ok(), "botão desligado: pode sair o texto aprovado");
        db.pooled_conn().unwrap().execute("UPDATE ESF_Campaign SET AiRequired=1 WHERE CampaignId=?1", [camp.id]).unwrap();
        let e = may_start_typing(&db, camp.id, false).unwrap_err();
        assert!(e.starts_with("PARADA:") && e.contains("IA"), "{}", e);
        assert!(may_start_typing(&db, camp.id, true).is_ok(), "texto que veio da IA continua valendo");
        db.set_campaign_status(camp.id, "paused").unwrap();
        assert!(may_start_typing(&db, camp.id, true).unwrap_err().starts_with("PARADA:"));
    }

    /// Manual, com a IA de verdade e dados inventados. Lê só a configuração de IA do banco do Esfera, em
    /// modo somente leitura: ESFERA_DB_RO=<esfera.db> cargo test --lib somente_ia_ao_vivo -- --ignored --nocapture
    #[tokio::test]
    #[ignore]
    async fn somente_ia_ao_vivo() {
        let ro = rusqlite::Connection::open_with_flags(std::env::var("ESFERA_DB_RO").expect("defina ESFERA_DB_RO"), rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let ia = ia_falsa(None).await;
        let (db, camp, contato) = montar("ao_vivo", &ia, true, true);
        let cfg = ro.query_row("SELECT Provider, Model, Temperature, SystemPrompt, ApiKey, Endpoint FROM ESF_AiConfig WHERE CompanyId=1", [], |r| Ok(AiConfig {
            company_id: 1, provider: r.get(0)?, model: r.get(1)?, temperature: r.get(2)?, system_prompt: r.get(3)?, api_key: r.get(4)?, endpoint: r.get(5)? })).unwrap();
        db.save_ai_config(&cfg).unwrap();
        let mut st = ro.prepare("SELECT Provider, ApiKey, Endpoint, Model FROM ESF_AiProviderKey WHERE CompanyId=1").unwrap();
        let chaves: Vec<(String, String, String, String)> = st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap().filter_map(|r| r.ok()).collect();
        for (p, k, e, m) in &chaves { db.save_ai_provider_key(1, p, k, e, m).unwrap(); }
        // Situação de cada provedor, um por vez.
        for cfg in campaign_ai_chain(&db, &camp) {
            let t = Instant::now();
            let r = timeout(AI_REQUIRED_PROVIDER_LIMIT, AiEngine::rewrite_parts(std::slice::from_ref(&cfg), "Olá, entre em contato conosco quando puder.")).await;
            let r = match r { Ok(Ok(_)) => "respondeu".to_string(), Ok(Err(e)) => format!("FALHOU: {}", e), Err(_) => "FALHOU: tempo".into() };
            println!("PROVEDOR {} / {}: {} em {:.1} s", cfg.provider, cfg.model, r, t.elapsed().as_secs_f32());
        }
        for (i, (nome, processo, cpf)) in [("MARIA INVENTADA DA SILVA", "111/222333", "***444555**"), ("JOSE FICTICIO PEREIRA", "222/333444", "***555666**"), ("ANA EXEMPLO DE SOUZA", "333/444555", "***666777**")].iter().enumerate() {
            let mut c = contato.clone();
            c.contact_name = nome.to_string();
            c.extra_fields = [("PROCESSO", *processo), ("CPF PARCIAL", *cpf)].iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
            let t = Instant::now();
            let r = ai_text_required(&db, &camp, &c).await;
            println!("EXEMPLO {} ({:.1} s): {}\n", i + 1, t.elapsed().as_secs_f32(), r.unwrap_or_else(|e| format!("FALHOU: {}", e)));
        }
        drop(db);
        let _ = std::fs::remove_file(std::env::temp_dir().join(format!("esfera_somente_ia_ao_vivo_{}.db", std::process::id())));
    }

    #[test]
    fn variacoes_guardadas_das_campanhas_antigas_continuam_valendo() {
        let mut c = crate::control_api::testes::campanha_teste(1, "running");
        c.use_ai = true;
        let antes = campaign_fingerprint(&c);
        c.ai_required = Some(false);
        assert_eq!(campaign_fingerprint(&c), antes);
        c.ai_required = Some(true);
        assert_ne!(campaign_fingerprint(&c), antes, "ligar o botão descarta o texto pronto");
    }
}

#[cfg(test)]
mod ai_wait_tests {
    use super::*;

    fn temp_db(tag: &str) -> Arc<Database> {
        let path = std::env::temp_dir().join(format!("esfera_ai_wait_{}_{}.db", tag, std::process::id()));
        let _ = std::fs::remove_file(&path);
        Arc::new(Database::init(path.to_string_lossy().as_ref()).expect("db"))
    }

    /// Campanha com IA e texto fixo (sem spintax): o original sai como "Oi <nome>\n\nCorpo original".
    fn campanha(id: i32) -> crate::db::Campaign {
        crate::db::Campaign {
            id,
            name: format!("Teste {}", id),
            greeting: "Oi {nome}".into(),
            message: "Corpo original".into(),
            closing: String::new(),
            delay_min: 30,
            delay_max: 90,
            use_spintax: false,
            use_ai: true,
            ai_model: String::new(),
            ai_provider: "groq".into(),
            ai_prompt: String::new(),
            device_ids: vec![], return_number: String::new(),
            status: "running".into(),
            contacts_count: 1,
            sent_count: 0,
            failed_count: 0,
            company_id: 1,
            updated_at: String::new(),
            pause_reason: None, ai_required: None,
        }
    }

    fn contato(nome: &str) -> crate::db::Contact {
        crate::db::Contact {
            id: 1,
            campaign_id: 0,
            contact_name: nome.into(),
            phone: "5575988052539".into(),
            status: "pending".into(),
            sent_at: None,
            extra_fields: Default::default(),
        }
    }

    /// Marca o preenchimento da campanha como em andamento: nenhum teste chama IA de verdade.
    fn sem_ia_real(campaign: &crate::db::Campaign) -> (i32, u64) {
        let key = (campaign.id, campaign_fingerprint(campaign));
        assert!(AI_POOL_WORKERS.lock().unwrap().start(key));
        key
    }

    fn guarda_versao(key: (i32, u64), parts: &[&str]) {
        let mut pools = AI_VARIANT_POOLS.lock().unwrap();
        pool_store(pools.entry(key).or_default(), parts.iter().map(|p| p.to_string()).collect());
    }

    #[tokio::test]
    async fn com_ia_espera_o_banco_encher_em_vez_de_mandar_o_original() {
        let campaign = campanha(990_001);
        let key = sem_ia_real(&campaign);
        let enche = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            guarda_versao(key, &["Olá {nome}", "Corpo reescrito"]);
        });
        let built = build_message_with_wait(temp_db("espera"), campaign, contato("Maria"), None, Duration::from_secs(5)).await;
        enche.await.unwrap();
        assert_eq!(built.text, "Oi Maria\n\nCorpo reescrito");
        assert!(!built.fallback);
    }

    #[tokio::test]
    async fn sem_ia_no_prazo_sai_o_original_marcado_para_troca() {
        let campaign = campanha(990_002);
        sem_ia_real(&campaign);
        let built = build_message_with_wait(temp_db("prazo"), campaign, contato("Ana"), None, Duration::from_millis(400)).await;
        assert_eq!(built.text, "Oi Ana\n\nCorpo original");
        assert!(built.fallback);
    }

    #[tokio::test]
    async fn depois_de_reiniciar_usa_as_variacoes_guardadas_no_banco() {
        let db = temp_db("reinicio");
        let campaign = campanha(990_003);
        db.save_ai_variants(campaign.id, campaign_fingerprint(&campaign), &["Olá {nome}".to_string(), "Corpo guardado".to_string()]).unwrap();
        sem_ia_real(&campaign);
        let built = build_message_with_wait(db, campaign, contato("Rui"), None, Duration::from_millis(400)).await;
        assert_eq!(built.text, "Oi Rui\n\nCorpo guardado");
        assert!(!built.fallback);
    }

    #[test]
    fn original_da_pre_carga_vira_variacao_quando_ela_fica_pronta() {
        let campaign = campanha(990_004);
        let key = (campaign.id, campaign_fingerprint(&campaign));
        let original = BuiltMessage { text: "Oi Lia\n\nCorpo original".into(), fallback: true, ai_error: None };
        let mantido = upgrade_fallback(&campaign, &contato("Lia"), original);
        assert_eq!(mantido.text, "Oi Lia\n\nCorpo original");
        assert!(mantido.fallback);
        guarda_versao(key, &["Olá {nome}", "Corpo reescrito"]);
        let trocado = upgrade_fallback(&campaign, &contato("Lia"), mantido);
        assert_eq!(trocado.text, "Oi Lia\n\nCorpo reescrito");
        assert!(!trocado.fallback);
        let da_ia = BuiltMessage { text: "Texto da IA".into(), fallback: false, ai_error: None };
        assert_eq!(upgrade_fallback(&campaign, &contato("Lia"), da_ia).text, "Texto da IA");
    }

    #[test]
    fn rodada_da_ia_fica_na_memoria_e_no_banco() {
        let db = temp_db("rodada");
        let key = (990_005, 0xfeed);
        store_round(&db, key, vec!["Olá {nome}".into(), "Corpo novo".into()]);
        let esperado = vec![vec!["Olá {nome}".to_string()], vec!["Corpo novo".to_string()]];
        assert_eq!(AI_VARIANT_POOLS.lock().unwrap().get(&key).map(|p| p.parts.clone()), Some(esperado.clone()));
        assert_eq!(db.load_ai_variants(990_005, 0xfeed, AI_VARIANTS_PER_PART).unwrap(), esperado);
    }
}

#[cfg(test)]
mod antiban_link_tests {
    #[test]
    fn bloqueia_ips_e_dominios_sem_protocolo() {
        for url in ["187.77.243.224:8080", "portal: realess.com.br, confira", "bit.ly/acordo", "wa.me/5575988052539"] { assert!(super::contains_link(url), "{}", url); }
    }
    #[test]
    fn bloqueia_links_no_texto_final() {
        assert!(super::contains_link("acesse https://exemplo.com"));
        assert!(super::contains_link("fale em wa.me/5511999999999"));
        assert!(super::contains_link("acesse exemplo.com.br"));
        assert!(!super::contains_link("Olá, estamos disponíveis para conversar."));
    }
    #[test]
    fn razao_social_com_ponto_nao_vira_link() {
        for texto in ["Olá R.Santos LTDA", "J.M. Comércio", "IND.COM", "Centro de Lutas R. Santos", "R.SANTOS ME"] {
            assert!(!super::contains_link(texto), "{}", texto);
        }
        assert!(super::contains_link("acesse site.com.br"));
        assert!(super::contains_link("www.x.com"));
        assert!(super::contains_link("contato@empresa.com"));
    }
}

#[cfg(test)]
mod vexor_device_bridge_tests {
    use super::*;
    use std::io::{Read, Write};
    #[test]
    fn fila_local_reimporta_e_guarda_ate_ack_mesmo_se_falhar_no_meio() {
        let path = std::env::temp_dir().join(format!("esfera_outbox_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let first = r#"{"title":"Esfera 5575988052539","text":"SAIR","ts":1793180000000}"#;
        let second = r#"{"title":"Esfera 5575911112222","text":"Oi","ts":1793180000001}"#;
        let batch = format!("{}\n{}\n", first,second);
        assert!(persist_device_batch(&db,"device1",1,&batch).is_ok());
        assert!(persist_device_batch(&db,"device1",1,&batch).is_ok());
        assert!(db.is_opted_out(1,"75988052539"));
        assert_eq!(db.pending_device_messages().unwrap().len(),2);
        assert!(!flush_device_outbox_at(&db,"","http://127.0.0.1:0"));
        assert!(persist_device_batch(&db,"device1",1,&format!("{}\ninvalid",first)).is_err());
        assert_eq!(db.pending_device_messages().unwrap().len(),2);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr=listener.local_addr().unwrap();
        let server=std::thread::spawn(move || {
            for n in 0..3 {
                let (mut stream,_) = listener.accept().unwrap();
                stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut request=Vec::new(); let mut buf=[0u8;4096];
                let (start,len)=loop {
                    let size=stream.read(&mut buf).unwrap(); assert!(size>0); request.extend_from_slice(&buf[..size]);
                    if let Some(i)=request.windows(4).position(|w|w==b"\r\n\r\n") {
                        let headers=String::from_utf8_lossy(&request[..i]).to_lowercase();
                        let len=headers.lines().find_map(|l|l.strip_prefix("content-length:").and_then(|v|v.trim().parse::<usize>().ok())).unwrap();
                        break (i+4,len);
                    }
                };
                while request.len()<start+len { let size=stream.read(&mut buf).unwrap(); assert!(size>0); request.extend_from_slice(&buf[..size]); }
                let payload: serde_json::Value=serde_json::from_slice(&request[start..start+len]).unwrap();
                let id=payload["messages"][0]["id"].as_str().unwrap();
                let body=serde_json::json!({"results":[{"id":id,"decision":"NONE"}]}).to_string();
                let code=if n==1 {"500 Internal Server Error"} else {"200 OK"};
                write!(stream,"HTTP/1.1 {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",code,body.len(),body).unwrap();
            }
        });
        let endpoint=format!("http://{}/esfera/device-messages",addr);
        assert!(!flush_device_outbox_at(&db,"teste",&endpoint));
        let remaining: i64 = db.pooled_conn().unwrap().query_row("SELECT count(*) FROM ESF_DeviceOutbox WHERE Delivered=0", [], |r|r.get(0)).unwrap();
        assert_eq!(remaining,1);
        db.pooled_conn().unwrap().execute("UPDATE ESF_DeviceOutbox SET NextAt='1970-01-01'", []).unwrap();
        assert!(flush_device_outbox_at(&db,"teste",&endpoint));
        server.join().unwrap();
        assert!(db.pending_device_messages().unwrap().is_empty());
        assert!(persist_device_batch(&db,"device1",1,&batch).is_ok());
        assert!(db.pending_device_messages().unwrap().is_empty());
    }

    #[test]
    fn optout_do_vexor_grava_e_enfileira_sem_duplicar() {
        let path = std::env::temp_dir().join(format!("esfera_vexor_bridge_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            for _ in 0..2 {
                let (mut stream,_) = listener.accept().unwrap();
                stream.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
                let mut request = Vec::new(); let mut buf = [0u8;4096];
                let (start, length) = loop {
                    let n = stream.read(&mut buf).unwrap(); assert!(n > 0); request.extend_from_slice(&buf[..n]);
                    if let Some(i) = request.windows(4).position(|w| w==b"\r\n\r\n") {
                        let headers = String::from_utf8_lossy(&request[..i]).to_lowercase();
                        assert!(headers.contains("authorization: bearer teste"));
                        assert!(headers.contains("x-esfera-company: 1"));
                        let len: usize = headers.lines().find_map(|l| l.strip_prefix("content-length:").and_then(|v|v.trim().parse().ok())).unwrap();
                        break (i+4,len);
                    }
                };
                while request.len() < start+length { let n=stream.read(&mut buf).unwrap(); assert!(n>0); request.extend_from_slice(&buf[..n]); }
                let payload: serde_json::Value = serde_json::from_slice(&request[start..start+length]).unwrap();
                let id=payload["messages"][0]["id"].as_str().unwrap();
                let response=serde_json::json!({"results":[{"id":id,"decision":"OPT_OUT","confirmationText":OPT_OUT_CONFIRMATION_TEXT}]}).to_string();
                write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",response.len(),response).unwrap();
            }
        });
        let line = r#"{"title":"Esfera 5575988052539","text":"SAIR","ts":1793180000000}"#;
        let endpoint=format!("http://{}/esfera/device-messages",addr);
        assert!(forward_device_messages_at(&db,"device1",1,line,"teste",&endpoint));
        assert!(forward_device_messages_at(&db,"device1",1,line,"teste",&endpoint));
        server.join().unwrap();
        assert!(db.is_opted_out(1,"75988052539"));
        assert_eq!(db.pending_confirmations().len(),1);
    }
}

#[cfg(test)]
mod local_fallback_tests {
    use super::*;
    use crate::db::Campaign;
    use chrono::Weekday;

    #[test]
    fn frases_longas_de_descadastro_e_janela_completa() {
        assert!(local_opt_out("por favor retirem meu contato da lista"));
        assert!(local_opt_out("parem de mandar mensagem por favor"));
        assert!(!local_opt_out("bom dia gostaria de saber mais detalhes sobre a proposta enviada"));
        for h in 0..24 { assert!(!send_window_at(Weekday::Sun,h)); assert_eq!(send_window_at(Weekday::Sat,h),(8..14).contains(&h)); assert_eq!(send_window_at(Weekday::Mon,h),(8..20).contains(&h)); }
    }
    #[test]
    fn janela_de_confirmacao_exige_horario_e_aparelho_livre() {
        assert!(send_window_at(Weekday::Mon,8));
        assert!(!send_window_at(Weekday::Mon,7));
        assert!(!send_window_at(Weekday::Fri,20));
        assert!(send_window_at(Weekday::Sat,13));
        assert!(!send_window_at(Weekday::Sat,14));
        assert!(!send_window_at(Weekday::Sun,10));
        assert!(confirmation_allowed(true,false));
        assert!(!confirmation_allowed(true,true));
        assert!(!confirmation_allowed(false,false));
        assert!(!confirmation_allowed(false,true));
    }

    #[test]
    fn descadastro_local_protege_fila_sem_vexor_e_preserva_outros_numeros() {
        let path=std::env::temp_dir().join(format!("esfera_local_sair_{}.db",std::process::id()));
        let _=std::fs::remove_file(&path);
        let db=Database::init(path.to_string_lossy().as_ref()).unwrap();
        let campaign=Campaign { id:0, name:"Teste".into(), greeting:"Olá".into(), message:"Teste".into(), closing:"SAIR".into(), delay_min:30, delay_max:60, use_spintax:false, use_ai:false, ai_model:String::new(), ai_provider:String::new(), ai_prompt:String::new(), device_ids:vec![], return_number:String::new(), status:"draft".into(), contacts_count:0, sent_count:0, failed_count:0, company_id:1, updated_at:String::new(), pause_reason:None, ai_required:None };
        let id=db.create_campaign(&campaign).unwrap();
        db.import_contacts(id,vec![("Pessoa".into(),"5575988052539".into()),("Outra".into(),"5575911112222".into())]).unwrap();
        let old=r#"{"title":"Esfera 5575988052539","text":"SAIIR"}"#;
        let new=r#"{"title":"Esfera 5575911112222","text":"Bom dia"}"#;
        assert!(process_opt_out_jsonl(&db,"celular",1,old,None));
        assert!(process_opt_out_jsonl(&db,"celular",1,new,None));
        assert!(db.is_opted_out(1,"5575988052539"));
        assert!(!db.is_opted_out(1,"5575911112222"));
        assert!(db.get_contacts(id).iter().any(|c| c.phone=="5575988052539" && c.status=="opt_out"));
        assert!(db.get_contacts(id).iter().any(|c| c.phone=="5575911112222" && c.status=="pending"));
        // A sincronização pode falhar sem desfazer o registro local.
        assert!(!forward_device_messages_at(&db,"celular",1,old,"teste","http://127.0.0.1:0/esfera/device-messages"));
        assert!(db.is_opted_out(1,"5575988052539"));
        assert!(local_opt_out("Por favor quero SAIR das mensagens agora mesmo, obrigada."));
        assert!(!local_opt_out("Bom dia, vou verificar"));
    }
}

#[cfg(test)]
mod agent_install_lock_tests {
    use super::*;
    #[tokio::test]
    async fn atualizacao_aguarda_disparo_no_mesmo_aparelho() {
        let sending=device_operation_lock_for_id(999999);
        let _guard=sending.lock().await;
        assert!(device_operation_lock_for_id(999999).try_lock().is_err());
        assert!(device_operation_lock_for_id(999998).try_lock().is_ok());
    }
}

#[cfg(test)]
mod rede_tests {
    use super::*;
    #[test]
    fn importa_resposta_local_sem_token_e_sem_duplicar() {
        let path = std::env::temp_dir().join(format!("esfera_resposta_local_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.pooled_conn().unwrap().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId) VALUES('usb-local','Teste',1)", []).unwrap();
        let line = r#"{"title":"Esfera 11999999999","text":"Tudo bem","ts":1700000000000}"#;
        assert!(process_opt_out_jsonl(&db,"usb-local",1,line,None));
        assert!(process_opt_out_jsonl(&db,"usb-local",1,line,None));
        let count: i64 = db.pooled_conn().unwrap().query_row("SELECT count(*) FROM ESF_ReplyInbound", [], |r|r.get(0)).unwrap();
        assert_eq!(count,1);
    }
    #[test]
    fn linha_antiga_sem_pacote_vale_como_whatsapp_normal() {
        let path = std::env::temp_dir().join(format!("esfera_linha_antiga_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.pooled_conn().unwrap().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId) VALUES('usb-antiga','Teste',1,'ESF-ANTIGA')", []).unwrap();
        // Linha do agente de antes: sem pkg, user, self e kind.
        let line = r#"{"title":"Esfera 11999999999","text":"Tudo bem","ts":1700000000000}"#;
        assert!(process_opt_out_jsonl(&db, "usb-antiga", 1, line, None));
        assert!(process_opt_out_jsonl(&db, "usb-antiga", 1, line, None));
        let count: i64 = db.pooled_conn().unwrap().query_row("SELECT count(*) FROM ESF_ReplyInbound", [], |r| r.get(0)).unwrap();
        assert_eq!(count, 1, "reler a mesma linha não duplica");
        let reply: (String, String, u32, String) = db.pooled_conn().unwrap()
            .query_row("SELECT EventId,Package,User,Kind FROM ESF_ReplyInbound", [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))).unwrap();
        // Mesmo id de antes: hash da empresa, do aparelho (ID do Esfera) e da linha inteira.
        use sha2::{Digest, Sha256};
        let id = hex::encode(Sha256::digest(format!("1|ESF-ANTIGA|{}", line).as_bytes()));
        assert_eq!(reply, (id, "com.whatsapp".to_string(), 0, "text".to_string()));
        let identities: i64 = db.pooled_conn().unwrap().query_row("SELECT count(*) FROM ESF_WaIdentity", [], |r| r.get(0)).unwrap();
        assert_eq!(identities, 0, "sem self, nenhum número de WhatsApp é gravado");
    }
    #[test]
    fn linha_nova_do_business_guarda_pacote_e_identidade() {
        let path = std::env::temp_dir().join(format!("esfera_linha_business_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        // Lido agora pelo Wi-Fi: o número fica no aparelho (rowid), nunca no endereço.
        db.pooled_conn().unwrap().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId,CurrentAdbAddress) VALUES('usb-business','Teste',1,'ESF-BUSINESS','192.168.1.77:5555')", []).unwrap();
        let device = db.get_all_devices().into_iter().find(|d| d.serial == "usb-business").unwrap();
        let lines = concat!(
            r#"{"title":"Esfera 11999999999","text":"Foto","ts":1700000000000,"pkg":"com.whatsapp.w4b","user":0,"self":"5547999254497@s.whatsapp.net","kind":"media"}"#, "\n",
            // Clone (usuário 10) do WhatsApp normal, com o sufixo do aparelho no JID.
            r#"{"title":"Esfera 11988887777","text":"Oi","ts":1700000001000,"pkg":"com.whatsapp","user":10,"self":"5575988052539:12@s.whatsapp.net","kind":"text"}"#, "\n",
            // Sem dono da conta (null) ou com JID que não é de telefone: a resposta entra, o número não.
            r#"{"title":"Esfera 11977776666","text":"Bom dia","ts":1700000002000,"pkg":"com.whatsapp","user":0,"self":null,"kind":"text"}"#, "\n",
            r#"{"title":"Esfera 11966665555","text":"Boa tarde","ts":1700000003000,"pkg":"com.whatsapp","user":0,"self":"5547988887777@lid","kind":"text"}"#, "\n",
        );
        assert!(process_opt_out_jsonl(&db, "192.168.1.77:5555", 1, lines, None));
        let reply = |phone: &str| -> (String, u32, String) {
            db.pooled_conn().unwrap().query_row("SELECT Package,User,Kind FROM ESF_ReplyInbound WHERE PhoneDigits=?1", [phone], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).unwrap()
        };
        assert_eq!(reply("1199999999"), ("com.whatsapp.w4b".to_string(), 0, "media".to_string()));
        assert_eq!(reply("1188887777"), ("com.whatsapp".to_string(), 10, "text".to_string()));
        assert_eq!(reply("1177776666"), ("com.whatsapp".to_string(), 0, "text".to_string()));
        assert_eq!(db.wa_identity(device.id, "com.whatsapp.w4b", 0), Some(("554799254497".to_string(), "notificacao".to_string())));
        assert_eq!(db.wa_identity(device.id, "com.whatsapp", 10), Some(("557588052539".to_string(), "notificacao".to_string())));
        assert_eq!(db.wa_identity(device.id, "com.whatsapp", 0), None, "self nulo ou LID não vira número");
    }
    fn aparelho_com_business(tag: &str) -> (Database, i32) {
        let path = std::env::temp_dir().join(format!("esfera_identidade_{}_{}.db", tag, std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.pooled_conn().unwrap().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,EsferaDeviceId) VALUES('usb-troca','Teste',1,'ESF-TROCA')", []).unwrap();
        let device = db.get_all_devices().into_iter().find(|d| d.serial == "usb-troca").unwrap();
        (db, device.id)
    }
    /// Notificação do Business com o dono da conta `owner` na hora `ts` (ms).
    fn linha_business(ts: i64, owner: &str) -> String {
        format!(r#"{{"title":"Esfera 11999999999","text":"Oi","ts":{},"pkg":"com.whatsapp.w4b","user":0,"self":"{}@s.whatsapp.net","kind":"text"}}"#, ts, owner)
    }
    fn historico_business(db: &Database, device: i32) -> Vec<String> {
        db.pooled_conn().unwrap().prepare("SELECT Phone FROM ESF_WaIdentityHistory WHERE DeviceId=?1 AND Package='com.whatsapp.w4b' AND User=0 ORDER BY rowid").unwrap()
            .query_map([device], |r| r.get(0)).unwrap().map(Result::unwrap).collect()
    }
    #[test]
    fn identidade_segue_hora_da_notificacao_com_linhas_invertidas() {
        let (db, device) = aparelho_com_business("invertidas");
        // Chip trocado: a notificação nova (0366) chega antes da antiga (4497) na importação.
        let lines = format!("{}
{}
", linha_business(1763485200000, "5547999200366"), linha_business(1763463600000, "5547999254497"));
        assert!(process_opt_out_jsonl(&db, "usb-troca", 1, &lines, None));
        assert_eq!(db.wa_identity(device, "com.whatsapp.w4b", 0), Some(("554799200366".to_string(), "notificacao".to_string())));
        // A observação antiga não abre período no histórico.
        assert_eq!(historico_business(&db, device), vec!["554799200366".to_string()]);
    }
    #[test]
    fn importacao_le_o_lote_antigo_antes_do_arquivo_novo() {
        let (db, device) = aparelho_com_business("ordem");
        // `.reading` (antigo) com o 4497 e `.jsonl` (novo) com o 0366: fica o 0366.
        let older = linha_business(1763463600000, "5547999254497");
        let newer = linha_business(1763485200000, "5547999200366");
        assert!(import_device_opt_out(&db, "usb-troca", 1, &older, &newer).is_ok());
        assert_eq!(db.wa_identity(device, "com.whatsapp.w4b", 0), Some(("554799200366".to_string(), "notificacao".to_string())));
        assert_eq!(historico_business(&db, device), vec!["554799254497".to_string(), "554799200366".to_string()]);
        // O lote antigo de novo (`.reading` que não foi apagado) não regrava o número antigo.
        assert!(import_device_opt_out(&db, "usb-troca", 1, &older, "").is_ok());
        assert_eq!(db.wa_identity(device, "com.whatsapp.w4b", 0), Some(("554799200366".to_string(), "notificacao".to_string())));
        assert_eq!(historico_business(&db, device).len(), 2);
    }
    #[test]
    fn resposta_de_numero_estrangeiro_nao_trava_importacao() {
        let path = std::env::temp_dir().join(format!("esfera_resposta_estrangeira_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        db.pooled_conn().unwrap().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId) VALUES('usb-ext','Teste',1)", []).unwrap();
        let lines = concat!(
            "{\"title\":\"+1 (415) 555-1234\",\"text\":\"Hello\",\"ts\":1700000000000}\n",
            "{\"title\":\"Grupo 2024 11 98888-7777 bloco 12\",\"text\":\"Bom dia\",\"ts\":1700000001000}\n",
            "{\"title\":\"+44 7911 123456\",\"text\":\"SAIR\",\"ts\":1700000002000}\n",
            "{\"title\":\"Esfera 5575988052539\",\"text\":\"Ok, obrigado\",\"ts\":1700000003000}\n"
        );
        // A importação segue (a checagem antes do envio passa) e reler não duplica nada.
        assert!(process_opt_out_jsonl(&db, "usb-ext", 1, lines, None));
        assert!(process_opt_out_jsonl(&db, "usb-ext", 1, lines, None));
        let replies: i64 = db.pooled_conn().unwrap().query_row("SELECT count(*) FROM ESF_ReplyInbound", [], |r| r.get(0)).unwrap();
        assert_eq!(replies, 1, "só a resposta de número brasileiro entra na taxa");
        // O SAIR de número estrangeiro não se perde: fica para revisão.
        let reviews = db.list_opt_out_reviews(1, Some("pending"));
        assert_eq!(reviews.len(), 1);
        assert_eq!(reviews[0].title, "+44 7911 123456");
    }
    #[test]
    fn aparelho_indisponivel_nao_encurta_os_5_min() {
        mark_device_unavailable("serial-extend", DRY_FAILS_REST_SECS);
        extend_device_unavailable("serial-extend", 60);
        let left = DEVICE_UNAVAILABLE_UNTIL.lock().unwrap().get("serial-extend").unwrap().saturating_duration_since(Instant::now()).as_secs();
        assert!(left > 250, "{}", left);
        mark_device_unavailable("serial-extend", 0);
    }

    #[test]
    fn tres_falhas_seguidas_sem_digitar_tiram_o_aparelho() {
        assert!(!note_dry_attempt(950, true));
        assert!(!note_dry_attempt(950, true));
        assert!(note_dry_attempt(950, true));
        // Zera depois de sair e com qualquer tentativa que digitou.
        assert!(!note_dry_attempt(950, true));
        assert!(!note_dry_attempt(950, false));
        assert!(!note_dry_attempt(950, true));
        assert!(!note_dry_attempt(950, true));
    }

    #[test]
    fn whatsapp_banido_sai_e_o_outro_do_aparelho_continua() {
        let instalados = vec![("com.whatsapp", 0u32), ("com.whatsapp.w4b", 0u32)];
        // Só o WhatsApp comum banido: o Business continua.
        let banidos = vec![("com.whatsapp".to_string(), 0u32)];
        assert_eq!(allowed_whatsapps(&instalados, &banidos), vec![("com.whatsapp.w4b", 0)]);
        // Clone (usuário 10) do mesmo pacote também conta como WhatsApp separado.
        let com_clone = vec![("com.whatsapp", 0u32), ("com.whatsapp", 10u32)];
        assert_eq!(allowed_whatsapps(&com_clone, &banidos), vec![("com.whatsapp", 10)]);
        // Todos banidos: nada sobra e o aparelho sai da fila.
        let todos = vec![("com.whatsapp".to_string(), 0u32), ("com.whatsapp.w4b".to_string(), 0u32)];
        assert!(allowed_whatsapps(&instalados, &todos).is_empty());
        assert_eq!(crate::adb_manager::installed_whatsapps_from("package:com.whatsapp\npackage:com.whatsapp.w4b\n"), vec!["com.whatsapp", "com.whatsapp.w4b"]);
        assert_eq!(crate::adb_manager::installed_whatsapps_from("package:com.whatsapp.w4b"), vec!["com.whatsapp.w4b"]);
    }

    #[test]
    fn aparelho_que_falhou_pula_o_numero_e_pega_o_proximo() {
        let contact = |id: i32| crate::db::Contact { id, campaign_id: 7, contact_name: String::new(), phone: format!("1199999{:04}", id), status: "pending".into(), sent_at: None, extra_fields: Default::default() };
        note_device_miss(900, 7, 1);
        let mut list = vec![contact(1), contact(2)];
        skip_device_misses(900, &mut list);
        assert_eq!(list.iter().map(|c| c.id).collect::<Vec<_>>(), vec![2]);
        // Outro aparelho continua vendo o número.
        let mut other = vec![contact(1), contact(2)];
        skip_device_misses(901, &mut other);
        assert_eq!(other.len(), 2);
    }

    #[test]
    fn falha_antes_de_digitar_fica_fora_do_freio() {
        assert!(attempt_typed_nothing("APARELHO: tela bloqueada", true));
        assert!(attempt_typed_nothing("A conversa com 11 não abriu: o número não apareceu na busca", false));
        assert!(attempt_typed_nothing("SEM_CONVERSA: a conversa não está na tela", false));
        assert!(!attempt_typed_nothing("O botão Enviar não respondeu: a mensagem continua no campo", true));
        assert!(!attempt_typed_nothing("CONTA_RESTRITA: WhatsApp indica conta restrita", false));
        assert!(!attempt_typed_nothing("PARCIAL: 1/3 partes enviadas", false));
    }

    #[test]
    fn falha_pontual_de_digitacao_descansa_60s_e_teclado_15min() {
        let p = AdbManager::DIGITACAO_FAIL_PREFIX;
        assert_eq!(typing_fail_rest_secs(&format!("{} O agente não concluiu a digitação: x", p)), 60);
        assert_eq!(typing_fail_rest_secs(&format!("{} prazo de confirmação esgotado", p)), 60);
        assert_eq!(typing_fail_rest_secs(&format!("{} {} outra conversa", p, AdbManager::CONVERSA_ERRADA)), 60);
        assert_eq!(typing_fail_rest_secs(&format!("{} pausado: teclado diferente do Gboard", p)), 15 * 60);
        assert_eq!(typing_fail_rest_secs(&format!("{} agente indisponível para digitar", p)), 15 * 60);
        assert_eq!(typing_fail_rest_secs(&format!("{} guarda da digitação indisponível", p)), 15 * 60);
    }

    #[test]
    fn descanso_do_chip_e_partes_acima_do_teto() {
        assert_eq!(ritmo_seconds(&ritmo_error(42)), Some(42));
        assert_eq!(ritmo_seconds("TRAVA: outra coisa"), None);
        let reason = parts_over_network_limit(3, 2, 10).unwrap();
        assert!(reason.starts_with("A mensagem tem 3 partes e o teto da rede por hora é 2: aumente o teto em Configurações → Rede e ritmo"));
        assert!(parts_over_network_limit(2, 2, 10).is_none());
    }
    #[test]
    fn limite_do_chip_vira_espera_com_prazo() {
        use chrono::TimeZone;
        assert_eq!(chip_limit_seconds(&chip_limit_error(1201)), Some(1201));
        assert_eq!(chip_limit_seconds("TRAVA: Limite do chip atingido"), None);
        let at = |s: &str| chrono::Local.from_local_datetime(&chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S").unwrap()).earliest().unwrap();
        let (iso, label) = release_at(at("2026-06-15 14:03:10"), 125);
        assert_eq!(label, "às 14:06");
        assert!(iso.starts_with("2026-06-15T14:06:00"), "{}", iso);
        assert_eq!(release_at(at("2026-06-15 14:00:00"), 0).1, "às 14:00");
        assert_eq!(release_at(at("2026-06-15 23:50:00"), 1200).1, "amanhã às 00:10");
        assert_eq!(release_at(at("2026-06-13 14:00:00"), 2 * 86_400 + 18 * 3600).1, "em 16/06 às 08:00");
        let notice = chip_limit_notice("Celular 3", 600);
        assert_eq!((notice.kind, notice.device_name.as_deref()), ("chip_limit", Some("Celular 3")));
        assert!(notice.until.is_some());
        // A tela classifica pelo texto enquanto não lê `kind`: "temporariamente indisponível" = espera do aparelho.
        assert!(notice.status.starts_with("Aparelho temporariamente indisponível"), "{}", notice.status);
        let rest = chip_rest_notice("Celular 3", 200);
        assert_eq!(rest.kind, "chip_rest");
        assert!(rest.status.starts_with("Chip em descanso no aparelho Celular 3; libera às "), "{}", rest.status);
    }
    #[test]
    fn janela_diz_quando_fecha_e_quando_abre() {
        let t = |s: &str| chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap();
        // 02/11/2026 é segunda-feira; 07/11, sábado; 08/11, domingo.
        assert_eq!(send_window_state_at(t("2026-11-02 10:30")), (true, Some(t("2026-11-02 20:00")), None));
        assert_eq!(send_window_state_at(t("2026-11-02 07:59")), (false, None, Some(t("2026-11-02 08:00"))));
        assert_eq!(send_window_state_at(t("2026-11-02 20:00")), (false, None, Some(t("2026-11-03 08:00"))));
        assert_eq!(send_window_state_at(t("2026-11-07 13:59")), (true, Some(t("2026-11-07 14:00")), None));
        assert_eq!(send_window_state_at(t("2026-11-07 14:00")), (false, None, Some(t("2026-11-09 08:00"))));
        assert_eq!(send_window_state_at(t("2026-11-08 12:00")), (false, None, Some(t("2026-11-09 08:00"))));
    }
    #[test]
    fn pausar_nao_corta_a_mensagem_no_meio() {
        let running = std::cell::Cell::new(true);
        let allowed = std::cell::Cell::new(true);
        let check = check_before_parts(|| running.get(), || allowed.get());
        assert!(check(), "antes da 1ª parte, com a campanha rodando");
        running.set(false);
        assert!(check(), "pausa no meio da digitação: a mensagem termina");
        assert!(check(), "e as partes seguintes também saem");
        allowed.set(false);
        assert!(!check(), "descadastro ou fim do horário corta entre as partes");
        let paused_before = check_before_parts(|| false, || true);
        assert!(!paused_before(), "pausada antes da 1ª parte: nada sai");
    }
    #[tokio::test]
    async fn aparelho_ocupado_solta_o_portao_da_rede() {
        let gate = Arc::new(AsyncMutex::new(()));
        let installing = device_operation_lock_for_id(999_997).lock_owned().await;
        assert!(lock_device_after_gate(gate.clone().lock_owned().await, 999_997).is_none());
        assert!(gate.try_lock().is_ok(), "o portão não pode ficar preso esperando o aparelho");
        drop(installing);
        let (held_gate, _device) = lock_device_after_gate(gate.clone().lock_owned().await, 999_997).unwrap();
        assert!(gate.try_lock().is_err());
        assert!(device_operation_lock_for_id(999_997).try_lock().is_err());
        drop(held_gate);
    }
    #[tokio::test]
    async fn envio_manual_barra_partes_acima_do_teto_e_aparelho_ocupado() {
        let path = std::env::temp_dir().join(format!("esfera_envio_manual_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Arc::new(Database::init(path.to_string_lossy().as_ref()).unwrap());
        db.pooled_conn().unwrap().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId) VALUES('usb-manual','Teste',1)", []).unwrap();
        let device = db.get_all_devices().into_iter().find(|d| d.serial == "usb-manual").unwrap();
        db.set_network_limits(2, 10).unwrap();
        let tres: Vec<String> = vec!["Oi".into(), "Tudo bem?".into(), "Até mais".into()];
        let error = send_manual_message(db.clone(), device.clone(), "usb-manual".into(), "75988052539".into(), tres).await.unwrap_err();
        assert!(error.starts_with("A mensagem tem 3 partes"));
        let installing = device_operation_lock_for_id(device.id).lock_owned().await;
        let error = send_manual_message(db.clone(), device.clone(), "usb-manual".into(), "75988052539".into(), vec!["Oi".into()]).await.unwrap_err();
        assert_eq!(error, "Aparelho ocupado. Tente novamente.");
        drop(installing);
    }
}

/// Pedido do dono (18/11): a campanha não precisa mais ser retomada à mão. Freio de falhas, chip
/// banido ou restrito e trava do aparelho tiram só o aparelho da fila; continuam pausando apenas
/// os casos que pedem alguém mudar o texto ou o banco.
#[cfg(test)]
mod retomada_automatica_tests {
    use super::*;
    use crate::db::{BrakeRest, Campaign, Device};

    fn banco(nome: &str) -> (std::path::PathBuf, Database) {
        let path = std::env::temp_dir().join(format!("esfera_{}_{}.db", nome, std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        (path, db)
    }

    /// Aparelho online da empresa 1. Serial único por teste: a fila de aparelhos é global.
    fn aparelho(db: &Database, serial: &str, nome: &str) -> Device {
        db.pooled_conn().unwrap().execute("INSERT INTO ESF_Device(AdbDeviceId,DeviceName,CompanyId,Status) VALUES(?1,?2,1,'online')", rusqlite::params![serial, nome]).unwrap();
        db.get_all_devices().into_iter().find(|d| d.serial == serial).unwrap()
    }

    /// Campanha rodando com um contato pendente. Id único por teste: o último aviso fica por campanha.
    fn campanha_rodando(db: &Database, id: i32, aparelhos: &[&str]) -> Campaign {
        db.pooled_conn().unwrap().execute("INSERT INTO ESF_Campaign(CampaignId,CampaignName,CompanyId,Status,SelectedDevices) VALUES(?1,?2,1,'running',?3)",
            rusqlite::params![id, format!("Teste {}", id), serde_json::to_string(aparelhos).unwrap()]).unwrap();
        db.import_contacts(id, vec![("Fulano".into(), "75988052539".into())]).unwrap();
        db.get_running_campaigns().unwrap().into_iter().find(|c| c.id == id).unwrap()
    }

    /// (status, motivo da pausa) da campanha no banco.
    fn situacao(db: &Database, campanha: i32) -> (String, Option<String>) {
        db.pooled_conn().unwrap().query_row("SELECT Status,nullif(PauseReason,'') FROM ESF_Campaign WHERE CampaignId=?1", [campanha], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    }

    /// (status, falhas contadas) do contato da campanha.
    fn contato(db: &Database, campanha: i32) -> (String, i64) {
        db.pooled_conn().unwrap().query_row("SELECT Status,RetryCount FROM ESF_Contact WHERE CampaignId=?1 AND ExcluidoEm IS NULL", [campanha], |r| Ok((r.get(0)?, r.get(1)?))).unwrap()
    }

    /// Segundos até o aparelho voltar para a fila (None = está na fila).
    fn fora_da_fila(serial: &str) -> Option<u64> {
        DEVICE_UNAVAILABLE_UNTIL.lock().unwrap().get(serial).and_then(|t| t.checked_duration_since(Instant::now())).map(|d| d.as_secs())
    }

    /// Fim da espera na memória da fila (o prazo gravado no banco continua valendo).
    fn passou_a_espera(serial: &str) {
        mark_device_unavailable(serial, 0);
    }

    /// Último aviso de espera enviado à tela para a campanha.
    fn aviso(campanha: i32) -> WaitNotice {
        LAST_NETWORK_WARNING.lock().unwrap().get(&campanha).cloned().expect("aviso para a tela")
    }

    /// 20 tentativas com 5 falhas (25%): o freio de falhas (acima de 15%) aciona.
    fn freio_acionado(db: &Database, chip: i32) {
        for i in 0..20 {
            db.pooled_conn().unwrap().execute("INSERT INTO ESF_ChipAttempt(ChipId,CompanyId,CampaignId,PhoneDigits,Outcome,CreatedAt) VALUES(?1,1,1,?2,?3,datetime('now','-2 days'))",
                rusqlite::params![chip, format!("1195{:06}", i), if i < 5 { "falhou" } else { "enviado" }]).unwrap();
        }
    }

    fn prontos(campaign: &Campaign, db: &Database) -> Vec<String> {
        devices_ready_for(campaign, db.get_devices(1)).into_iter().map(|d| d.serial).collect()
    }

    #[test]
    fn freio_de_falhas_vira_descanso_e_a_campanha_segue() {
        let (_, db) = banco("retomada_freio");
        let a = aparelho(&db, "usb-retomada-freio", "Celular Freio");
        let campaign = campanha_rodando(&db, 9101, &["usb-retomada-freio"]);
        let chip = db.get_chips(a.id).remove(0);
        freio_acionado(&db, chip.id);
        // A reserva da tentativa (dentro do envio) recusa pelo freio: vira FREIO, não TRAVA.
        let error = reserve_refusal(db.reserve_chip_attempt(&chip, 1, campaign.id, "75988052539", false).unwrap_err());
        assert!(error.starts_with("FREIO: Freio automático"), "{}", error);
        assert_eq!(settle_send_error(&db, &campaign, &None, &a.serial, a.id, Some(&a.name), &error), Settled::Benched);
        // A campanha não pausa e o contato continua pendente, sem contar falha.
        assert_eq!(situacao(&db, campaign.id), ("running".to_string(), None));
        assert_eq!(contato(&db, campaign.id), ("pending".to_string(), 0));
        // 1ª vez do dia: 30 min de descanso gravados no banco; o aparelho sai da fila na hora.
        let rest = db.chip_brake_rest(chip.id).unwrap().expect("descanso gravado no banco");
        assert_eq!(rest.count, 1);
        assert!((29 * 60..=30 * 60).contains(&rest.seconds), "{:?}", rest);
        assert!(fora_da_fila(&a.serial).is_some_and(|s| s + 5 >= CHIP_WAIT_RECHECK_SECS), "{:?}", fora_da_fila(&a.serial));
        assert!(prontos(&campaign, &db).is_empty());
        let notice = aviso(campaign.id);
        assert_eq!((notice.kind, notice.device_name.as_deref()), ("chip_rest", Some("Celular Freio")));
        assert!(notice.status.starts_with("Aparelho Celular Freio descansando 30 min pelo freio de falhas; volta sozinho "), "{}", notice.status);
        // A fila confere de novo a cada 5 min: o descanso gravado mantém o aparelho fora até o fim.
        passou_a_espera(&a.serial);
        assert!(bench_before_send(&db, &campaign, &None, &a.serial, a.id, &a.name));
        assert!(fora_da_fila(&a.serial).is_some());
        assert_eq!(situacao(&db, campaign.id).0, "running");
    }

    #[test]
    fn descansos_do_dia_escalam_e_o_freio_zera_sozinho_ao_fim_de_cada_um() {
        let (_, db) = banco("retomada_escala");
        let a = aparelho(&db, "usb-retomada-escala", "Celular Escala");
        let campaign = campanha_rodando(&db, 9102, &["usb-retomada-escala"]);
        let chip = db.get_chips(a.id).remove(0);
        for (vez, texto) in [(1, "descansando 30 min"), (2, "descansando 60 min"), (3, "descansando 120 min"), (4, "descansando até amanhã")] {
            freio_acionado(&db, chip.id);
            let error = reserve_refusal(db.reserve_chip_attempt(&chip, 1, campaign.id, "75988052539", false).unwrap_err());
            assert_eq!(settle_send_error(&db, &campaign, &None, &a.serial, a.id, Some(&a.name), &error), Settled::Benched, "{}ª vez", vez);
            assert_eq!(db.chip_brake_rest(chip.id).unwrap().map(|r| r.count), Some(vez));
            assert!(aviso(campaign.id).status.contains(texto), "{}ª vez: {}", vez, aviso(campaign.id).status);
            assert!(prontos(&campaign, &db).is_empty());
            // Fim do descanso: na conferência da fila o freio zera sozinho e o aparelho volta a enviar.
            db.pooled_conn().unwrap().execute("UPDATE ESF_ChipBrakeRest SET UntilAt=datetime('now','-1 minute') WHERE ChipId=?1 AND Released=0", [chip.id]).unwrap();
            passou_a_espera(&a.serial);
            assert!(!bench_before_send(&db, &campaign, &None, &a.serial, a.id, &a.name), "{}ª vez: o aparelho volta sozinho", vez);
            assert_eq!(prontos(&campaign, &db), vec![a.serial.clone()]);
            let id = db.reserve_chip_attempt(&chip, 1, campaign.id, "75988052539", false).expect("freio zerado ao fim do descanso");
            db.finish_chip_attempt(id, true).unwrap();
            db.pooled_conn().unwrap().execute("DELETE FROM ESF_ChipCooldown", []).unwrap();
        }
        assert_eq!(situacao(&db, campaign.id), ("running".to_string(), None), "a campanha nunca pausou");
    }

    #[test]
    fn chip_banido_sai_da_fila_e_a_campanha_segue_com_o_outro_aparelho() {
        let (_, db) = banco("retomada_banido");
        let a = aparelho(&db, "usb-retomada-ban-a", "Celular A");
        let b = aparelho(&db, "usb-retomada-ban-b", "Celular B");
        let campaign = campanha_rodando(&db, 9103, &["usb-retomada-ban-a", "usb-retomada-ban-b"]);
        let chip_a = db.get_chips(a.id).remove(0);
        // O WhatsApp do aparelho A mostrou conta restrita: o envio marca o chip como banido (como no laço).
        db.set_chip_restriction(chip_a.id, "banido", "9999-12-31 23:59:59").unwrap();
        let error = "CONTA_RESTRITA: WhatsApp indica conta restrita ou banida";
        assert_eq!(settle_send_error(&db, &campaign, &None, &a.serial, a.id, Some(&a.name), error), Settled::Benched);
        assert_eq!(situacao(&db, campaign.id), ("running".to_string(), None));
        assert_eq!(contato(&db, campaign.id), ("pending".to_string(), 0));
        let notice = aviso(campaign.id);
        assert_eq!((notice.kind, notice.device_name.as_deref()), ("device_unavailable", Some("Celular A")));
        assert!(notice.status.starts_with("Aparelho Celular A fora da fila: o WhatsApp indica conta restrita ou banida."), "{}", notice.status);
        // A campanha segue só com o aparelho B.
        assert_eq!(prontos(&campaign, &db), vec![b.serial.clone()]);
        assert!(!bench_before_send(&db, &campaign, &None, &b.serial, b.id, &b.name));
        // Banido não volta sozinho: a cada conferência da fila ele sai de novo.
        passou_a_espera(&a.serial);
        assert!(bench_before_send(&db, &campaign, &None, &a.serial, a.id, &a.name));
        assert!(fora_da_fila(&a.serial).is_some_and(|s| s + 5 >= CHIP_WAIT_RECHECK_SECS));
        assert!(aviso(campaign.id).status.starts_with("Aparelho Celular A fora da fila: chip banido no cadastro."), "{}", aviso(campaign.id).status);
        assert_eq!(prontos(&campaign, &db), vec![b.serial.clone()]);
        // Chip liberado na tela Aparelhos: na conferência seguinte o aparelho volta sozinho.
        db.confirm_chip_release(chip_a.id).unwrap();
        passou_a_espera(&a.serial);
        assert!(!bench_before_send(&db, &campaign, &None, &a.serial, a.id, &a.name));
        assert_eq!(prontos(&campaign, &db).len(), 2);
        assert_eq!(situacao(&db, campaign.id).0, "running");
    }

    /// Item 223 (10/12): banimento automático vale 24 h e só libera depois de reconferir a tela.
    #[test]
    fn banimento_automatico_vence_e_libera_so_com_a_tela_reconferida() {
        let (_, db) = banco("item223_auto_ban");
        let a = aparelho(&db, "usb-item223-ban-a", "Celular A");
        let campaign = campanha_rodando(&db, 9223, &["usb-item223-ban-a"]);
        let chip = db.get_chips(a.id).remove(0);
        let error = "CONTA_RESTRITA: WhatsApp indica conta restrita ou banida";
        assert_eq!(settle_send_error(&db, &campaign, &None, &a.serial, a.id, Some(&a.name), error), Settled::Benched);
        let marca = db.get_chips(a.id).remove(0);
        assert_eq!(marca.status, "banido");
        let ate = marca.restricted_until.clone().expect("prazo gravado");
        assert!(ate.as_str() < "9999", "banimento automático não é para sempre: {}", ate);
        let horas: f64 = db.pooled_conn().unwrap().query_row("SELECT (julianday(?1)-julianday('now'))*24", [ate.as_str()], |r| r.get(0)).unwrap();
        assert!((23.9..=24.1).contains(&horas), "{} h", horas);
        // Antes do prazo: fora da fila, sem reconferir.
        TEST_RESTRICTED_RECHECK.with(|c| c.set(Some(false)));
        passou_a_espera(&a.serial);
        assert!(bench_before_send(&db, &campaign, &None, &a.serial, a.id, &a.name));
        let vencer = |db: &Database| {
            db.pooled_conn().unwrap().execute("UPDATE ESF_ChipAutoBan SET UntilAt=datetime('now','-1 minute') WHERE ChipId=?1", [chip.id]).unwrap();
            db.pooled_conn().unwrap().execute("UPDATE ESF_Chip SET RestrictedUntil=(SELECT UntilAt FROM ESF_ChipAutoBan WHERE ChipId=?1) WHERE ChipId=?1", [chip.id]).unwrap();
        };
        // Vencido, mas a tela ainda mostra a conta restrita: mais 24 h fora.
        vencer(&db);
        TEST_RESTRICTED_RECHECK.with(|c| c.set(Some(true)));
        passou_a_espera(&a.serial);
        assert!(bench_before_send(&db, &campaign, &None, &a.serial, a.id, &a.name));
        assert!(!db.auto_ban_due(chip.id), "prazo renovado");
        // Vencido e sem conseguir conferir a tela: continua fora.
        vencer(&db);
        TEST_RESTRICTED_RECHECK.with(|c| c.set(None));
        passou_a_espera(&a.serial);
        assert!(bench_before_send(&db, &campaign, &None, &a.serial, a.id, &a.name));
        assert_eq!(db.get_chips(a.id).remove(0).status, "banido");
        // Vencido e a tela sem o aviso: volta à fila.
        TEST_RESTRICTED_RECHECK.with(|c| c.set(Some(false)));
        passou_a_espera(&a.serial);
        assert!(!bench_before_send(&db, &campaign, &None, &a.serial, a.id, &a.name));
        let livre = db.get_chips(a.id).remove(0);
        assert_eq!((livre.status.as_str(), livre.restricted_until), ("livre", None));
        TEST_RESTRICTED_RECHECK.with(|c| c.set(None));
    }

    /// Item 223 (10/12): banimento manual continua para sempre; o automático nunca o toca.
    #[test]
    fn banimento_manual_nao_vence_nem_e_trocado_pelo_automatico() {
        let (_, db) = banco("item223_ban_manual");
        let a = aparelho(&db, "usb-item223-ban-m", "Celular M");
        let campaign = campanha_rodando(&db, 9224, &["usb-item223-ban-m"]);
        let chip = db.get_chips(a.id).remove(0);
        db.set_chip_restriction(chip.id, "banido", "9999-12-31 23:59:59").unwrap();
        db.auto_ban_chip(chip.id, AUTO_BAN_HOURS).unwrap();
        assert_eq!(db.get_chips(a.id).remove(0).restricted_until.as_deref(), Some("9999-12-31 23:59:59"));
        assert!(!db.auto_ban_due(chip.id));
        assert!(!db.release_auto_ban(chip.id).unwrap());
        TEST_RESTRICTED_RECHECK.with(|c| c.set(Some(false)));
        passou_a_espera(&a.serial);
        assert!(bench_before_send(&db, &campaign, &None, &a.serial, a.id, &a.name), "manual só sai na tela Aparelhos");
        TEST_RESTRICTED_RECHECK.with(|c| c.set(None));
        assert_eq!(db.get_chips(a.id).remove(0).status, "banido");
    }

    /// Item 223 (10/12): conversa que não abriu não pune o aparelho; o número sai em 2 aparelhos.
    #[test]
    fn conversa_que_nao_abriu_nao_conta_falha_seguida_do_aparelho() {
        let miss = "A conversa com 5566997108454 não abriu: o número não apareceu na busca do WhatsApp";
        assert_eq!(NUMBER_MISS_DEVICES, 2);
        let device = 922301;
        for _ in 0..10 { assert!(!note_dry_failure(device, true, Some(miss)), "número ruim não tira o aparelho da vez"); }
        // Falhas do aparelho continuam contando, e a do número no meio não zera a sequência.
        assert!(!note_dry_failure(device, true, Some("APARELHO: agente sem resposta")));
        assert!(!note_dry_failure(device, true, Some(miss)));
        assert!(!note_dry_failure(device, true, Some("APARELHO: agente sem resposta")));
        assert!(note_dry_failure(device, true, Some("APARELHO: agente sem resposta")));
    }

    /// Item 223 (10/12): a pausa de proteção só vale quando algo foi digitado na conversa.
    #[test]
    fn tentativa_sem_digitar_nao_paga_a_pausa_de_protecao() {
        let d = 120_000;
        assert_eq!(protection_pause_ms(&SendOutcome::Sent, true, false, d), d);
        assert_eq!(protection_pause_ms(&SendOutcome::SendFailed("PARCIAL: 2 de 5".into()), true, false, d), d);
        assert_eq!(protection_pause_ms(&SendOutcome::SendFailed("INCERTO: parte 3".into()), true, true, d), d);
        assert_eq!(protection_pause_ms(&SendOutcome::SendFailed("A conversa com 55 não abriu".into()), true, true, d), NO_TYPING_PAUSE_MS);
        assert_eq!(protection_pause_ms(&SendOutcome::SendFailed("Mensagem cita valores (proibido)".into()), false, false, d), NO_TYPING_PAUSE_MS);
        assert_eq!(protection_pause_ms(&SendOutcome::SendFailed("O botão Enviar não respondeu".into()), true, false, d), d);
        assert_eq!(protection_pause_ms(&SendOutcome::SendFailed("x".into()), false, true, 1_000), 1_000);
    }

    /// Item 223 (10/12): contato barrado antes de reservar o chip deixa o motivo no registro.
    #[test]
    fn contato_barrado_antes_do_envio_vai_para_o_registro() {
        let nota = barred_before_send_note("JANAINA - GAPY", 8072, "Mensagem cita valores (proibido)");
        assert!(nota.contains("#8072") && nota.contains("Mensagem cita valores") && nota.contains("JANAINA - GAPY"), "{}", nota);
        let (_, db) = banco("item223_registro");
        db.queue_add_log(1, "warning", "Disparador", &nota);
        let gravado: i64 = db.pooled_conn().unwrap().query_row("SELECT count(*) FROM ESF_AuditLog WHERE Message LIKE '%barrado antes do envio%'", [], |r| r.get(0)).unwrap();
        assert_eq!(gravado, 1);
    }

    #[test]
    fn conta_restrita_sem_conseguir_gravar_banido_pausa_a_campanha() {
        let (_, db) = banco("retomada_banido_falha");
        let a = aparelho(&db, "usb-retomada-ban-falha", "Celular F");
        let campaign = campanha_rodando(&db, 9114, &["usb-retomada-ban-falha"]);
        let chip = db.get_chips(a.id).remove(0);
        // Banco recusa gravar o chip (ocupado/disco): sem a marca "banido" o aparelho voltaria à fila.
        db.pooled_conn().unwrap().execute_batch("CREATE TRIGGER chip_travado BEFORE UPDATE ON ESF_Chip BEGIN SELECT RAISE(ABORT,'disco cheio'); END;").unwrap();
        assert!(db.set_chip_restriction(chip.id, "banido", "9999-12-31 23:59:59").is_err());
        let error = "CONTA_RESTRITA: WhatsApp indica conta restrita ou banida";
        assert_eq!(settle_send_error(&db, &campaign, &None, &a.serial, a.id, Some(&a.name), error), Settled::Paused);
        let (status, motivo) = situacao(&db, campaign.id);
        assert_eq!(status, "paused");
        assert!(motivo.as_deref().is_some_and(|m| m.contains("conta restrita") && m.contains("banido")), "{:?}", motivo);
        assert_eq!(contato(&db, campaign.id), ("pending".to_string(), 0));
        // Com a gravação funcionando, regravar "banido" é idempotente e só o aparelho sai.
        db.pooled_conn().unwrap().execute_batch("DROP TRIGGER chip_travado;").unwrap();
        db.set_campaign_status(campaign.id, "running").unwrap();
        assert_eq!(settle_send_error(&db, &campaign, &None, &a.serial, a.id, Some(&a.name), error), Settled::Benched);
        assert_eq!(db.get_chips(a.id)[0].status, "banido");
        assert_eq!(situacao(&db, campaign.id).0, "running");
    }

    #[test]
    fn trava_que_so_o_operador_corrige_espera_10_min() {
        let (_, db) = banco("retomada_cadastro");
        let a = aparelho(&db, "usb-retomada-cadastro", "Celular C");
        let campaign = campanha_rodando(&db, 9115, &["usb-retomada-cadastro"]);
        let error = format!("{} no aparelho para aplicar os limites de envio.", CHIP_CADASTRO);
        assert_eq!(settle_send_error(&db, &campaign, &None, &a.serial, a.id, Some(&a.name), &error), Settled::Benched);
        assert!(fora_da_fila(&a.serial).is_some_and(|s| s <= DEVICE_SETUP_RETRY_SECS && s + 5 >= DEVICE_SETUP_RETRY_SECS), "{:?}", fora_da_fila(&a.serial));
        assert_eq!(situacao(&db, campaign.id).0, "running");
    }

    #[test]
    fn chip_restrito_sai_da_fila_ate_ser_liberado() {
        let (_, db) = banco("retomada_restrito");
        let a = aparelho(&db, "usb-retomada-restrito", "Celular R");
        let campaign = campanha_rodando(&db, 9104, &["usb-retomada-restrito"]);
        let chip = db.get_chips(a.id).remove(0);
        // Restrito por 24 h na tela Aparelhos entre a conferência da fila e o envio: a reserva recusa (TRAVA).
        db.set_chip_restriction(chip.id, "restrito_24h", "1 day").unwrap();
        let restrito = db.get_chips(a.id).remove(0);
        let error = reserve_refusal(db.reserve_chip_attempt(&restrito, 1, campaign.id, "75988052539", false).unwrap_err());
        assert!(error.starts_with("TRAVA: Chip restrito"), "{}", error);
        assert_eq!(settle_send_error(&db, &campaign, &None, &a.serial, a.id, Some(&a.name), &error), Settled::Benched);
        assert_eq!(situacao(&db, campaign.id), ("running".to_string(), None));
        assert!(fora_da_fila(&a.serial).is_some_and(|s| s + 5 >= CHIP_WAIT_RECHECK_SECS));
        assert!(aviso(campaign.id).status.starts_with("Aparelho Celular R fora da fila: chip restrito no cadastro."), "{}", aviso(campaign.id).status);
        passou_a_espera(&a.serial);
        assert!(bench_before_send(&db, &campaign, &None, &a.serial, a.id, &a.name), "continua fora enquanto restrito");
        db.confirm_chip_release(chip.id).unwrap();
        passou_a_espera(&a.serial);
        assert!(!bench_before_send(&db, &campaign, &None, &a.serial, a.id, &a.name));
        assert_eq!(prontos(&campaign, &db), vec![a.serial.clone()]);
    }

    #[test]
    fn sem_aparelho_livre_a_campanha_fica_rodando_esperando() {
        let (_, db) = banco("retomada_sem_aparelho");
        let a = aparelho(&db, "usb-retomada-unico", "Celular Único");
        let campaign = campanha_rodando(&db, 9105, &["usb-retomada-unico"]);
        // Trava do aparelho que não é do chip (respostas não lidas): só ele sai da fila, por um minuto.
        let trava = "TRAVA: Não foi possível ler ou registrar as respostas do aparelho; verifique a conexão e o banco.";
        assert_eq!(settle_send_error(&db, &campaign, &None, &a.serial, a.id, Some(&a.name), trava), Settled::Benched);
        assert!(fora_da_fila(&a.serial).is_some_and(|s| s <= DEVICE_TRAVA_RETRY_SECS && s + 5 >= DEVICE_TRAVA_RETRY_SECS), "{:?}", fora_da_fila(&a.serial));
        assert!(aviso(campaign.id).status.starts_with("Aparelho temporariamente indisponível: Não foi possível ler ou registrar as respostas do aparelho"), "{}", aviso(campaign.id).status);
        // Nenhum aparelho livre: a campanha continua rodando, com o contato pendente esperando.
        assert!(prontos(&campaign, &db).is_empty());
        assert!(db.get_running_campaigns().unwrap().iter().any(|c| c.id == campaign.id));
        assert_eq!(situacao(&db, campaign.id), ("running".to_string(), None));
        assert_eq!(contato(&db, campaign.id), ("pending".to_string(), 0));
        assert_eq!(db.try_get_next_pending_contact(campaign.id).unwrap().map(|c| c.phone), Some("75988052539".to_string()));
        // A espera acaba e o aparelho volta sozinho, sem ninguém retomar.
        passou_a_espera(&a.serial);
        assert!(!bench_before_send(&db, &campaign, &None, &a.serial, a.id, &a.name));
        assert_eq!(prontos(&campaign, &db), vec![a.serial.clone()]);
    }

    #[test]
    fn link_partes_e_falha_ao_registrar_continuam_pausando() {
        let (_, db) = banco("retomada_pausas");
        let a = aparelho(&db, "usb-retomada-pausas", "Celular P");
        let ids = ["usb-retomada-pausas"];
        // Link na 1ª mensagem para contato novo.
        let campaign = campanha_rodando(&db, 9106, &ids);
        assert!(pause_for_message(&db, &campaign, &None, "Olá\n\nAcesse www.exemplo.com.br\n\nPara sair, responda SAIR"));
        assert_eq!(situacao(&db, campaign.id), ("paused".to_string(), Some("Remova links da primeira mensagem para contatos novos.".to_string())));
        // Mais partes que o teto da rede: pausa ao montar a mensagem e também na hora do envio (PARTES).
        db.set_network_limits(2, 10).unwrap();
        let campaign = campanha_rodando(&db, 9107, &ids);
        assert!(pause_for_message(&db, &campaign, &None, "Olá\n\nCorpo\n\nPara sair, responda SAIR"));
        assert!(situacao(&db, campaign.id).1.unwrap().starts_with("A mensagem tem 3 partes"));
        let campaign = campanha_rodando(&db, 9108, &ids);
        let partes = format!("PARTES: {}", parts_over_network_limit(3, 2, 10).unwrap());
        assert_eq!(settle_send_error(&db, &campaign, &None, &a.serial, a.id, Some(&a.name), &partes), Settled::Paused);
        let (status, motivo) = situacao(&db, campaign.id);
        assert_eq!(status, "paused");
        assert!(motivo.as_deref().is_some_and(|m| m.starts_with("A mensagem tem 3 partes") && m.ends_with("(aparelho Celular P)")), "{:?}", motivo);
        // Falha ao gravar a tentativa ou o ritmo depois do envio: o banco precisa de revisão.
        for (id, erro) in [(9109, format!("{} tentativa; contato enviado para revisão: disk I/O error", REGISTRO_FALHOU)),
                           (9110, format!("{} ritmo reduzido: disk I/O error", REGISTRO_FALHOU))] {
            let campaign = campanha_rodando(&db, id, &ids);
            assert_eq!(settle_send_error(&db, &campaign, &None, &a.serial, a.id, Some(&a.name), &erro), Settled::Paused, "{}", erro);
            assert_eq!(situacao(&db, campaign.id).0, "paused", "{}", erro);
        }
        // Falha ao registrar o envio: contato para revisão (nunca reenvia) e campanha pausada.
        let campaign = campanha_rodando(&db, 9111, &ids);
        let contato_id = db.try_get_next_pending_contact(campaign.id).unwrap().unwrap().id;
        pause_unrecorded_send(&db, &campaign, &None, contato_id, Some("Celular P"));
        assert_eq!(situacao(&db, campaign.id), ("paused".to_string(), Some("Falha ao registrar envio; contato requer revisão. (aparelho Celular P)".to_string())));
        assert_eq!(contato(&db, campaign.id).0, "partial");
        // Essas pausas não tiram o aparelho da fila.
        assert_eq!(fora_da_fila(&a.serial), None);
    }

    #[test]
    fn pausadas_antes_desta_versao_e_pausa_manual_nao_voltam_sozinhas() {
        let (path, db) = banco("retomada_ja_pausadas");
        let a = aparelho(&db, "usb-retomada-ja-pausadas", "Celular M");
        let ids = ["usb-retomada-ja-pausadas"];
        // Pausada pelo sistema na versão anterior (o freio virava TRAVA e pausava).
        let antiga = campanha_rodando(&db, 9112, &ids);
        assert!(db.pause_campaign_auto(antiga.id, "TRAVA: Freio automático: nas últimas 20 tentativas, 5 falhas e 0 pedidos de SAIR. (aparelho Celular M)").unwrap());
        // Pausada pelo operador.
        let manual = campanha_rodando(&db, 9113, &ids);
        db.set_campaign_status(manual.id, "paused").unwrap();
        // O aparelho descansa pelo freio, o descanso acaba e o freio zera: nada disso mexe nas pausadas.
        let chip = db.get_chips(a.id).remove(0);
        freio_acionado(&db, chip.id);
        let error = reserve_refusal(db.reserve_chip_attempt(&chip, 1, antiga.id, "75988052539", false).unwrap_err());
        assert_eq!(settle_send_error(&db, &antiga, &None, &a.serial, a.id, Some(&a.name), &error), Settled::Benched);
        db.pooled_conn().unwrap().execute("UPDATE ESF_ChipBrakeRest SET UntilAt=datetime('now','-1 minute')", []).unwrap();
        passou_a_espera(&a.serial);
        assert!(!bench_before_send(&db, &manual, &None, &a.serial, a.id, &a.name));
        // Nem depois de reiniciar o app (a versão nova lendo o banco de antes).
        drop(db);
        let db = Database::init(path.to_string_lossy().as_ref()).unwrap();
        assert!(db.get_running_campaigns().unwrap().iter().all(|c| c.id != antiga.id && c.id != manual.id));
        let (status, motivo) = situacao(&db, antiga.id);
        assert_eq!(status, "paused");
        assert!(motivo.unwrap().starts_with("TRAVA: Freio automático"), "o motivo antigo fica para o operador ver");
        assert_eq!(situacao(&db, manual.id), ("paused".to_string(), None));
    }

    #[test]
    fn avisos_dizem_o_tempo_e_que_o_aparelho_volta_sozinho() {
        let n = brake_rest_notice("Celular 2", BrakeRest { count: 2, seconds: 3600 });
        assert_eq!((n.kind, n.device_name.as_deref()), ("chip_rest", Some("Celular 2")));
        assert!(n.status.starts_with("Aparelho Celular 2 descansando 60 min pelo freio de falhas; volta sozinho "), "{}", n.status);
        assert!(n.until.is_some());
        let n = brake_rest_notice("Celular 2", BrakeRest { count: 4, seconds: 5 * 3600 });
        assert_eq!(n.status, "Aparelho Celular 2 descansando até amanhã pelo freio de falhas (4ª vez hoje); volta sozinho amanhã");
        let chip = |status: &str| crate::db::Chip { id: 1, device_id: 1, phone_number: String::new(), chip_name: String::new(), status: status.into(), restricted_until: None, created_at: String::new() };
        let n = chip_out_notice("Celular 3", &chip_block_reason(&chip("banido")));
        assert_eq!((n.kind, n.device_name.as_deref()), ("device_unavailable", Some("Celular 3")));
        assert!(n.status.starts_with("Aparelho Celular 3 fora da fila: chip banido no cadastro. Os outros aparelhos continuam"), "{}", n.status);
        assert!(chip_block_reason(&chip("restrito_7d")).starts_with("chip restrito"));
        // A tela classifica o aviso pelo texto: "chip pausado" é o do freio por respostas e não pode aparecer aqui.
        assert!(!chip_out_notice("Celular 3", &chip_block_reason(&chip("pausado"))).status.to_lowercase().contains("chip pausado"));
        let n = device_trava_notice("Celular 4", "TRAVA: Cadastre exatamente um chip no aparelho para aplicar os limites de envio.");
        assert_eq!(n.kind, "device_unavailable");
        assert!(n.status.starts_with("Aparelho temporariamente indisponível: Cadastre exatamente um chip"), "{}", n.status);
        assert!(reserve_refusal("Chip restrito ou indisponível. Verifique o aparelho antes de retomar.".into()).starts_with("TRAVA: "));
    }
}

#[cfg(test)]
mod parallel_dispatch_tests {
    use super::*;
    use crate::db::{Campaign, Contact, Device};

    fn fake_campaign(id: i32, company_id: i32, device_ids: &[&str]) -> Campaign {
        Campaign {
            id,
            name: format!("Campanha {}", id),
            greeting: String::new(),
            message: "Olá".into(),
            closing: String::new(),
            delay_min: 1,
            delay_max: 2,
            use_spintax: false,
            use_ai: false,
            ai_model: String::new(),
            ai_provider: String::new(),
            ai_prompt: String::new(),
            device_ids: device_ids.iter().map(|s| s.to_string()).collect(),
            return_number: String::new(),
            status: "running".into(),
            contacts_count: 1,
            sent_count: 0,
            failed_count: 0,
            company_id,
            updated_at: String::new(),
            pause_reason: None, ai_required: None,
        }
    }

    fn fake_device(id: i32, company_id: i32, serial: &str, esfera_id: Option<&str>, status: &str) -> Device {
        Device {
            id,
            serial: serial.to_string(),
            name: format!("Aparelho {}", id),
            brand: String::new(),
            model: String::new(),
            ip: String::new(),
            port: 5555,
            status: status.to_string(),
            battery: 100,
            company_id,
            device_number: id,
            sector: String::new(),
            esfera_device_id: esfera_id.map(str::to_string),
            current_adb_address: None,
            last_seen_utc: None,
            via_tunnel: false,
        }
    }

    /// Dono 03/12: seis aparelhos saudáveis, uma campanha com fila. Todos entram na rodada, cada um com o
    /// seu contato, ninguém espera o outro para começar e o painel mostra 6 de 6 enviando.
    #[test]
    fn seis_aparelhos_falsos_ficam_todos_ocupados() {
        let serials: Vec<String> = (1..=6).map(|i| format!("sim-{}", i)).collect();
        let ids: Vec<&str> = serials.iter().map(|s| s.as_str()).collect();
        let campanha = fake_campaign(7700, 1, &ids);
        let devices: Vec<Device> = serials.iter().enumerate().map(|(i, s)| fake_device(7700 + i as i32, 1, s, None, "online")).collect();
        // 1) Cada aparelho tem a sua vez: o plano traz os 6.
        let plan = device_work_plan(std::slice::from_ref(&campanha), &devices);
        assert_eq!(plan.len(), 6);
        // 2) Cada um reivindica um contato diferente da mesma fila, sem trava de um sobre o outro.
        let fila: Vec<Contact> = (1..=20).map(|i| fake_contact(7700 + i, campanha.id, &format!("1199990{:04}", i))).collect();
        let registry = Arc::new(Mutex::new(ClaimRegistry::default()));
        let claims: Vec<_> = devices.iter().map(|_| ClaimRegistry::claim_first_free(&registry, 1, &fila).expect("contato livre")).collect();
        let distintos: std::collections::HashSet<i32> = claims.iter().map(|(c, _)| c.id).collect();
        assert_eq!(distintos.len(), 6);
        // 3) Sem espaçamento entre aparelhos (configuração padrão 0 a 0 s): os 6 começam na hora.
        crate::network_manager::set_start_spacing(0, 0);
        let esperas: Vec<Duration> = devices.iter().map(|_| crate::network_manager::reserve_send_start()).collect();
        assert!(esperas.iter().all(|w| w.is_zero()), "{:?}", esperas);
        // 4) Painel: os 6 enviando ao mesmo tempo, 6 saudáveis.
        for s in &serials { set_device_activity(s, Some("enviando")); }
        let now = Instant::now();
        let situacoes: Vec<(String, String, bool)> = serials.iter().map(|s| {
            let (sit, ok) = device_situation(s, true, None, now);
            (format!("Sim {}", s), sit, ok)
        }).collect();
        tick_occupancy(situacoes, "2099-01-01", now);
        let foto = dispatch_occupancy();
        let sims: Vec<&DeviceOccupancy> = foto.devices.iter().filter(|d| d.device.starts_with("Sim ")).collect();
        assert_eq!(sims.len(), 6);
        assert!(sims.iter().all(|d| d.situation == "enviando" && d.healthy));
        for s in &serials { set_device_activity(s, None); }
        // Aparelho com tela bloqueada sai dos saudáveis, com o motivo.
        mark_device_unavailable_for("sim-6", 30, "tela bloqueada");
        let (sit, ok) = device_situation("sim-6", true, None, Instant::now());
        assert_eq!((sit.as_str(), ok), ("tela bloqueada", false));
        mark_device_unavailable("sim-6", 0);
    }

    fn fake_contact(id: i32, campaign_id: i32, phone: &str) -> Contact {
        Contact {
            id,
            campaign_id,
            contact_name: format!("Contato {}", id),
            phone: phone.to_string(),
            status: "pending".into(),
            sent_at: None,
            extra_fields: Default::default(),
        }
    }

    #[test]
    fn rotation_order_cobre_ciclo_ultima_removida_um_elemento_e_vazia() {
        assert_eq!(rotation_order(&[], None), Vec::<i32>::new());
        assert_eq!(rotation_order(&[], Some(5)), Vec::<i32>::new());
        assert_eq!(rotation_order(&[7], None), vec![7]);
        assert_eq!(rotation_order(&[7], Some(7)), vec![7]);
        assert_eq!(rotation_order(&[1, 2, 3], None), vec![1, 2, 3]);
        assert_eq!(rotation_order(&[1, 2, 3], Some(1)), vec![2, 3, 1]);
        assert_eq!(rotation_order(&[1, 2, 3], Some(2)), vec![3, 1, 2]);
        assert_eq!(rotation_order(&[1, 2, 3], Some(3)), vec![1, 2, 3]);
        // Última saiu da lista: começa no primeiro id maior que ela, ou no menor se não houver maior.
        assert_eq!(rotation_order(&[1, 3, 5], Some(2)), vec![3, 5, 1]);
        assert_eq!(rotation_order(&[1, 3], Some(5)), vec![1, 3]);
        assert_eq!(rotation_order(&[10, 20], Some(5)), vec![10, 20]);
    }

    #[test]
    fn revezamento_alterna_duas_campanhas_e_continua_quando_uma_sai() {
        let mut last = None;
        let mut atendidas = Vec::new();
        for _ in 0..4 {
            let next = rotation_order(&[10, 20], last)[0];
            atendidas.push(next);
            last = Some(next);
        }
        assert_eq!(atendidas, vec![10, 20, 10, 20]);
        // Campanha 10 pausa ou conclui: campanha 20 segue sozinha sem travar.
        let mut sozinha = Vec::new();
        for _ in 0..3 {
            let next = rotation_order(&[20], last)[0];
            sozinha.push(next);
            last = Some(next);
        }
        assert_eq!(sozinha, vec![20, 20, 20]);
    }

    #[test]
    fn device_work_plan_separa_aparelhos_compartilhados_indisponiveis_e_outra_empresa() {
        let c1 = fake_campaign(2, 1, &["usb-plan-a", "ESF-PLAN-B", "usb-plan-off", "usb-plan-cool"]);
        let c2 = fake_campaign(1, 1, &["usb-plan-a", "ESF-PLAN-B"]);
        let c_outra = fake_campaign(3, 2, &["usb-plan-a", "usb-plan-emp2"]);

        let dev_a = fake_device(10, 1, "usb-plan-a", None, "online");
        let dev_b = fake_device(20, 1, "usb-plan-b-serial", Some("ESF-PLAN-B"), "online");
        let dev_off = fake_device(30, 1, "usb-plan-off", None, "offline");
        let dev_cool = fake_device(40, 1, "usb-plan-cool", None, "online");
        let dev_emp2 = fake_device(50, 2, "usb-plan-emp2", None, "online");

        mark_device_unavailable("usb-plan-cool", 60);

        let plan = device_work_plan(&[c1, c2, c_outra], &[dev_a, dev_b, dev_off, dev_cool, dev_emp2]);
        let resumo: Vec<(i32, Vec<i32>)> = plan
            .into_iter()
            .map(|(d, cs)| (d.id, cs.into_iter().map(|c| c.id).collect()))
            .collect();
        assert_eq!(resumo, vec![(10, vec![1, 2]), (20, vec![1, 2]), (50, vec![3])]);
    }

    #[test]
    fn duas_linhas_do_mesmo_celular_nao_digitam_juntas() {
        let campanha = fake_campaign(7, 1, &["usb-dup-a", "usb-dup-b", "ESF-DUP"]);
        let linha_a = fake_device(70, 1, "usb-dup-a", Some("ESF-DUP"), "online");
        let linha_b = fake_device(71, 1, "usb-dup-b", Some("esf-dup"), "online");
        let plano = device_work_plan(&[campanha], &[linha_a, linha_b]);
        assert_eq!(plano.iter().map(|(d, _)| d.id).collect::<Vec<_>>(), vec![70]);
    }

    #[test]
    fn keepalive_nao_mexe_em_aparelho_enviando_ou_em_campanha() {
        let campanha = fake_campaign(8, 1, &["usb-ka"]);
        let online = fake_device(80, 1, "usb-ka", None, "online");
        let fora = fake_device(81, 1, "usb-ka-fora", None, "online");
        let offline = fake_device(82, 1, "usb-ka", None, "offline");
        let lista = [campanha];
        assert!(!keepalive_allowed(&online, Some(&lista), false), "online em campanha rodando");
        assert!(!keepalive_allowed(&fora, Some(&lista), true), "aparelho ocupado");
        assert!(!keepalive_allowed(&fora, None, false), "sem saber das campanhas");
        assert!(keepalive_allowed(&fora, Some(&lista), false), "online fora da campanha");
        assert!(keepalive_allowed(&offline, Some(&lista), false), "offline continua sendo recuperado");
    }

    #[test]
    fn reivindicacao_evita_duplicidade_por_contato_por_telefone_e_libera_no_drop() {
        let registry = Arc::new(Mutex::new(ClaimRegistry::default()));
        let c1 = fake_contact(1, 100, "+55 (75) 98805-2539");
        let c1_mesmo_tel_outra_campanha = fake_contact(2, 200, "7588052539");
        let c2_outro_tel = fake_contact(3, 100, "5575911112222");

        // Mesmo contato não sai duas vezes.
        let (picked, claim1) = ClaimRegistry::claim_first_free(&registry, 1, &[c1.clone()]).expect("1ª reivindicação");
        assert_eq!(picked.id, 1);
        assert!(ClaimRegistry::claim_first_free(&registry, 1, &[c1.clone()]).is_none());

        // Mesmo telefone em outra campanha da mesma empresa também bloqueia.
        assert!(ClaimRegistry::claim_first_free(&registry, 1, &[c1_mesmo_tel_outra_campanha.clone()]).is_none());

        // Em outra empresa o telefone é independente.
        let (_, claim_outra_emp) = ClaimRegistry::claim_first_free(&registry, 2, &[c1_mesmo_tel_outra_campanha.clone()]).expect("outra empresa livre");
        drop(claim_outra_emp);

        // Outro telefone da mesma campanha é pego normalmente.
        let (picked2, claim2) = ClaimRegistry::claim_first_free(&registry, 1, &[c1.clone(), c2_outro_tel.clone()]).expect("2º contato livre");
        assert_eq!(picked2.id, 3);
        drop(claim2);

        // Ao soltar no Drop (ou panic), o contato e o telefone voltam a ficar livres.
        drop(claim1);
        let (_, claim_reclaimed) = ClaimRegistry::claim_first_free(&registry, 1, &[c1_mesmo_tel_outra_campanha.clone()]).expect("livre após drop");
        drop(claim_reclaimed);

        let reg_panic = registry.clone();
        let c_panic = c1.clone();
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _claim = ClaimRegistry::claim_first_free(&reg_panic, 1, &[c_panic]).expect("reivindica antes do panic");
            panic!("falha simulada");
        }));
        assert!(res.is_err());
        assert!(ClaimRegistry::claim_first_free(&registry, 1, &[c1]).is_some(), "panic libera a reivindicação");
    }

    #[test]
    fn duas_threads_disputando_um_contato_apenas_uma_vence() {
        let registry = Arc::new(Mutex::new(ClaimRegistry::default()));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let contact = fake_contact(77, 300, "5511988887777");
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let reg = registry.clone();
                let bar = barrier.clone();
                let c = contact.clone();
                std::thread::spawn(move || {
                    bar.wait();
                    let won = ClaimRegistry::claim_first_free(&reg, 1, &[c]);
                    // Mantém a reivindicação até as duas threads terem tentado.
                    bar.wait();
                    won.is_some()
                })
            })
            .collect();
        let wins: usize = handles.into_iter().map(|h| h.join().unwrap()).filter(|&won| won).count();
        assert_eq!(wins, 1);
        assert!(ClaimRegistry::claim_first_free(&registry, 1, &[contact]).is_some(), "livre depois do fim das threads");
    }

    #[tokio::test]
    async fn conclusao_espera_contato_reivindicado_e_conclui_uma_unica_vez() {
        let path = std::env::temp_dir().join(format!("esfera_conclusao_claim_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Arc::new(Database::init(path.to_string_lossy().as_ref()).unwrap());
        db.pooled_conn().unwrap().execute(
            "INSERT INTO ESF_Campaign(CampaignId,CampaignName,CompanyId,Status,SelectedDevices) VALUES(9201,'Conclusao',1,'running','[]')",
            [],
        ).unwrap();
        let campaign = db.get_running_campaigns().unwrap().into_iter().find(|c| c.id == 9201).unwrap();
        let registry = Arc::new(Mutex::new(ClaimRegistry::default()));

        // Sem pendentes no banco, mas com contato ainda reivindicado em memória: NÃO pode concluir.
        let fake_inflight = fake_contact(1, 9201, "5575988052539");
        let (_, claim) = ClaimRegistry::claim_first_free(&registry, 1, &[fake_inflight]).unwrap();
        assert!(!try_complete_campaign_with(&registry, &db, &None, &campaign).await);
        let status: String = db.pooled_conn().unwrap().query_row("SELECT Status FROM ESF_Campaign WHERE CampaignId=9201", [], |r| r.get(0)).unwrap();
        assert_eq!(status, "running");

        // Solta a reivindicação: agora conclui exatamente uma vez.
        drop(claim);
        assert!(try_complete_campaign_with(&registry, &db, &None, &campaign).await);
        let status: String = db.pooled_conn().unwrap().query_row("SELECT Status FROM ESF_Campaign WHERE CampaignId=9201", [], |r| r.get(0)).unwrap();
        assert_eq!(status, "completed");
        assert!(!try_complete_campaign_with(&registry, &db, &None, &campaign).await, "não conclui nem emite duas vezes");

        let _ = std::fs::remove_file(&path);
    }
}

#[cfg(test)]
mod finalize_contact_message_tests {
    use super::*;
    use crate::db::{Campaign, Contact};

    fn contato(nome: &str, campos: &[(&str, &str)]) -> Contact {
        Contact {
            id: 1, campaign_id: 1, contact_name: nome.into(), phone: "5500000000001".into(), status: "pending".into(), sent_at: None,
            extra_fields: campos.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        }
    }

    fn campanha(greeting: &str, message: &str, use_spintax: bool) -> Campaign {
        Campaign { id: 0, return_number: String::new(), name: "Teste".into(), greeting: greeting.into(), message: message.into(), closing: "Para deixar de receber, responda SAIR.".into(), delay_min: 30, delay_max: 60, use_spintax, use_ai: false, ai_model: String::new(), ai_provider: String::new(), ai_prompt: String::new(), device_ids: vec![], status: "draft".into(), contacts_count: 0, sent_count: 0, failed_count: 0, company_id: 1, updated_at: String::new(), pause_reason: None, ai_required: None }
    }

    #[test]
    fn finalize_contact_message_preenche_planilha_e_nome() {
        let c = contato("Cliente Teste", &[("Data Convidada", "10/12")]);
        let t = finalize_contact_message("Olá {nome}, sua visita é em [DATA CONVIDADA]. Prezado(a) (SPC/Serasa)", &c).unwrap();
        assert_eq!(t, "Olá Cliente Teste, sua visita é em 10/12. Prezado(a) (SPC/Serasa)");
    }

    #[test]
    fn finalize_contact_message_bloqueia_celula_vazia() {
        let c = contato("Cliente Teste", &[("Data Convidada", " ")]);
        let e = finalize_contact_message("Sua visita é em [DATA CONVIDADA].", &c).unwrap_err();
        assert!(e.contains("[DATA CONVIDADA]"), "{}", e);
        let e = finalize_contact_message("Sua visita é em [DATA CONVIDADA].", &contato("Cliente Teste", &[])).unwrap_err();
        assert!(e.contains("[DATA CONVIDADA]"), "{}", e);
    }

    #[test]
    fn finalize_contact_message_barra_residuo_da_ia() {
        let c = contato("", &[]);
        for texto in ["Olá {nome}, tudo bem?", "Empresa [EMPRESA] aguarda.", "Título <TITULO> em aberto.", "CNPJ {{CNPJ}}."] {
            assert!(finalize_contact_message(texto, &c).is_err(), "{}", texto);
        }
    }

    #[test]
    fn finalize_contact_message_barra_link_da_planilha() {
        for valor in ["https://exemplo.invalid/x", "wa.me/5500000000001"] {
            let c = contato("Cliente Teste", &[("Unidade", valor)]);
            let e = finalize_contact_message("Atendimento na unidade [UNIDADE].", &c).unwrap_err();
            assert!(e.starts_with("link na mensagem"), "{}", e);
            assert!(sheet_has_link(&c));
        }
    }

    #[test]
    fn finalize_contact_message_ia_so_ve_o_modelo_e_preserva_marcador() {
        let camp = campanha("{Oi|Olá} {nome},", "sua visita em [DATA CONVIDADA] e {DATA CONVIDADA} está confirmada.", true);
        // O banco da IA recebe o modelo com os marcadores, nunca o dado do contato.
        for _ in 0..10 {
            let base = base_with_name_placeholder(&camp);
            assert!(base.contains("{nome}") && base.contains("[DATA CONVIDADA]") && base.contains("{DATA CONVIDADA}"), "{}", base);
            assert!(!base.contains("10/12"));
        }
        let c = contato("Cliente Teste", &[("Data Convidada", "10/12")]);
        let ia = "Olá Cliente Teste,\n\nconfirmamos sua visita em [DATA CONVIDADA] ({DATA CONVIDADA}).\n\nCaso queira sair, digite SAIR.";
        let r = ai_variant_for_contact(&camp, ia, &c).unwrap();
        // Corpo da IA preenchido; saudação e rodapé SAIR do texto aprovado.
        assert!(r.contains("\n\nconfirmamos sua visita em 10/12 (10/12).\n\n"), "{}", r);
        assert!(r.ends_with("\n\nPara deixar de receber, responda SAIR."), "{}", r);
        assert!(r.starts_with("Oi Cliente Teste,") || r.starts_with("Olá Cliente Teste,"), "{}", r);
        // A IA perdeu o marcador da planilha: volta para o texto original.
        assert_eq!(ai_variant_for_contact(&camp, "Olá Cliente Teste,\n\nconfirmamos sua visita.\n\nPara deixar de receber, responda SAIR.", &c), None);
        // A IA inventou marcador: também volta para o original.
        assert_eq!(ai_variant_for_contact(&camp, "Olá,\n\nvisita em [DATA CONVIDADA] para [EMPRESA] {DATA CONVIDADA}.\n\nPara deixar de receber, responda SAIR.", &c), None);
        // Quantidade de partes diferente: texto aprovado inteiro.
        assert_eq!(ai_variant_for_contact(&camp, "Olá Cliente Teste, confirmamos sua visita em [DATA CONVIDADA] ({DATA CONVIDADA}).", &c), None);
    }

    /// Item 72: campanha como a MARCELA 26/11. Rodapé SAIR e saudação nunca vêm da IA; corpo com
    /// emoji novo, número, SAIR ou "robô" volta ao texto aprovado.
    #[test]
    fn ia_nunca_mexe_no_rodape_sair_e_trava_o_corpo() {
        let mut camp = campanha("Oi {nome}, tudo bem?", "Temos uma condição especial disponível para você hoje!", false);
        camp.closing = "Atenciosamente, Equipe REALESS. Para deixar de receber mensagens por este canal, responda SAIR.".into();
        let c = contato("Cliente Teste", &[]);
        let rodape = "\n\nAtenciosamente, Equipe REALESS. Para deixar de receber mensagens por este canal, responda SAIR.";
        // Versão antiga guardada no banco, com rodapé reescrito e com erro de grafia.
        let velha = "Bom dia Cliente Teste, tudo bem com você?\n\nTemos uma oportunidade especial para você hoje!\n\nAtenciosamente, Setor Financeiro. Caso queira parar de receber messagens por aqui, basta responder SAIR.";
        assert_eq!(
            ai_variant_for_contact(&camp, velha, &c).as_deref(),
            Some(format!("Oi Cliente Teste, tudo bem?\n\nTemos uma oportunidade especial para você hoje!{}", rodape).as_str())
        );
        let aprovado = format!("Oi Cliente Teste, tudo bem?\n\nTemos uma condição especial disponível para você hoje!{}", rodape);
        for corpo in [
            "Temos uma condição especial disponível para você hoje! 🚀",
            "Temos 2 condições especiais para você hoje!",
            "Temos uma condição especial; para sair, responda SAIR.",
            "Nosso robô tem uma condição especial para você.",
            "Veja em https://exemplo.invalid a condição especial.",
            "",
        ] {
            let ia = format!("Oi Cliente Teste, tudo bem?\n\n{}{}", corpo, rodape);
            let r = ai_variant_for_contact(&camp, &ia, &c);
            assert!(r.is_none() || r.as_deref() == Some(aprovado.as_str()), "{} -> {:?}", corpo, r);
        }
        assert!(ai_body_part_ok("Temos uma oferta 😊 hoje!", "Hoje temos uma oferta 😊!"));
        assert!(!ai_body_part_ok("Temos uma oferta hoje!", "Temos uma oferta hoje! 🙌"));
    }

    #[test]
    fn banco_so_pede_ia_para_o_corpo() {
        let mut camp = campanha("Oi {nome}", "Corpo", false);
        camp.closing = "Responda SAIR.".into();
        assert_eq!(ai_body_range(&camp, 3), Some(1..2));
        assert_eq!(ai_body_range(&camp, 1), None);
        let mut pool = VariantPool::default();
        assert!(pool_needs_more(&camp, Some(&pool)));
        pool.parts = vec![vec!["Oi {nome}".into()], (0..AI_VARIANTS_PER_PART).map(|i| format!("Corpo {}", i)).collect(), vec!["Responda SAIR.".into()]];
        // Saudação e rodapé com uma versão só não fazem a IA ser chamada de novo.
        assert!(!pool_needs_more(&camp, Some(&pool)));
        pool.parts[1].pop();
        assert!(pool_needs_more(&camp, Some(&pool)));
    }

    #[tokio::test]
    async fn finalize_contact_message_build_message_por_contato() {
        let path = std::env::temp_dir().join(format!("esfera_finalize_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Arc::new(Database::init(path.to_string_lossy().as_ref()).unwrap());
        let camp = campanha("{Oi|Olá} [NOME],", "sua visita em {DATA CONVIDADA} está confirmada.", true);
        for _ in 0..5 {
            let ok = build_message(db.clone(), camp.clone(), contato("Cliente Teste", &[("data_convidada", "10/12")]), None).await.text;
            assert!(ok.ends_with("Cliente Teste,\n\nsua visita em 10/12 está confirmada.\n\nPara deixar de receber, responda SAIR."), "{}", ok);
            assert_eq!(finalize_contact_message(&ok, &contato("Cliente Teste", &[])).unwrap(), ok);
            // Célula vazia: o spintax não engole as chaves e a trava final barra o contato.
            let vazio = build_message(db.clone(), camp.clone(), contato("Cliente Teste", &[("Data Convidada", "")]), None).await.text;
            assert!(vazio.contains("{DATA CONVIDADA}"), "{}", vazio);
            assert!(finalize_contact_message(&vazio, &contato("Cliente Teste", &[])).is_err());
        }
    }
}
