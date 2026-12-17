//! API de controle do Esfera (Item 118): um coordenador (pessoa, CLI `scripts/esfera_ctl.py` ou LLM
//! pelo MCP `scripts/esfera_ctl_mcp.py`) vê, pausa, retoma e edita em tempo real o que roda dentro
//! deste processo: campanhas, Régua Ao Vivo e aparelhos.
//!
//! Regras (docs/controle-api.md):
//! - HTTP só em 127.0.0.1; recusa Host que não seja local e qualquer pedido com `Origin` (navegador).
//! - Token em `%LOCALAPPDATA%\esfera_v3\control.token` (JSON com porta e os tokens de leitura e escrita).
//! - Toda escrita passa pelas MESMAS funções dos comandos IPC (`*_core` em commands.rs): mesma
//!   validação da tela, nada de escrever direto no banco. Cada escrita vira linha em
//!   `ESF_ControlAudit` (quem, quando, antes, depois) e evento no log ao vivo (SSE).
//! - Nenhuma rota envia mensagem a cliente: só controle. Ações perigosas pedem `confirmar=true`.

use axum::{
    body::Body,
    extract::{ConnectInfo, Path, Query, Request, State},
    http::{header, HeaderMap, StatusCode},
    middleware::{self, Next},
    response::{
        sse::{Event, KeepAlive, Sse},
        IntoResponse, Response,
    },
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use tokio::sync::broadcast;

use crate::db::{AuditLog, Campaign, Contact, Device, LiveCadenceConfig, LiveCadenceItem, LiveCadenceLog};

/// Porta padrão (a trava de instância única usa 47791). `ESFERA_CONTROL_PORT` troca.
pub const PORTA_PADRAO: u16 = 47792;
const FONTE_LOG: &str = "API Controle";

pub type FutResult<'a, T> = Pin<Box<dyn Future<Output = Result<T, String>> + Send + 'a>>;

// ============================================================
// MOTOR: o que a API enxerga do Esfera (real = AppState; testes = fake)
// ============================================================

/// Tudo que a API lê ou manda fazer. A implementação real delega às funções dos comandos IPC.
pub trait Motor: Send + Sync + 'static {
    fn campanhas(&self) -> Vec<Campaign>;
    fn campanha(&self, id: i32) -> Option<Campaign> { self.campanhas().into_iter().find(|c| c.id == id) }
    fn iniciar(&self, id: i32) -> Result<(), String>;
    fn pausar(&self, id: i32) -> Result<(), String>;
    fn parar(&self, id: i32) -> Result<(), String>;
    fn excluir(&self, id: i32) -> Result<(), String>;
    fn reprocessar_falhas(&self, id: i32) -> Result<usize, String>;
    fn editar(&self, c: &Campaign, conferir_mensagem: bool) -> Result<(), String>;
    fn fila(&self, id: i32, limite: i32) -> Vec<Contact>;

    fn regua_config(&self) -> LiveCadenceConfig;
    fn regua_salvar(&self, cfg: &LiveCadenceConfig, quem: &str) -> Result<LiveCadenceConfig, String>;
    fn regua_itens(&self, limite: i64) -> Vec<LiveCadenceItem>;
    fn regua_logs(&self, limite: i64) -> Vec<LiveCadenceLog>;
    fn regua_pular(&self, item_id: i64, quem: &str) -> Result<bool, String>;

    fn aparelhos(&self) -> Vec<Device>;
    /// Situação viva do aparelho: bloqueio de rede, pausa da digitação, chips e saúde do agente.
    fn aparelho_situacao(&self, d: &Device) -> Value;
    fn aparelho_pausar(&self, d: &Device, motivo: Option<String>) -> Result<(), String>;
    fn aparelho_retomar(&self, d: &Device) -> Result<(), String>;
    fn tela<'a>(&'a self, d: &'a Device) -> FutResult<'a, String>;
    fn logcat<'a>(&'a self, d: &'a Device, comando: String) -> FutResult<'a, String>;

    fn logs_depois(&self, depois: i32, limite: u32) -> Vec<AuditLog>;
    fn ultimo_log(&self) -> i32;
    fn registrar_log(&self, empresa: i32, mensagem: &str);
    fn auditar(&self, r: &Registro) -> Result<(), String>;
    fn auditoria(&self, limite: u32) -> Vec<Value>;
}

/// Uma escrita para a auditoria.
#[derive(Debug, Clone)]
pub struct Registro {
    pub quem: String,
    pub escopo: String,
    pub acao: String,
    pub alvo: String,
    pub antes: Option<Value>,
    pub depois: Option<Value>,
    pub erro: Option<String>,
}

/// Motor real: o mesmo AppState dos comandos IPC.
pub struct MotorReal {
    pub state: crate::commands::AppState,
}

impl MotorReal {
    /// Endereço que o comando de captura espera: id Esfera para aparelho de túnel, ADB para os demais.
    fn alvo_adb(&self, d: &Device) -> String {
        if let Some(eid) = d.esfera_device_id.as_deref().filter(|s| !s.is_empty()) {
            if self.state.db.get_device_by_esfera_id(eid).map(|x| x.via_tunnel).unwrap_or(false) {
                return eid.to_string();
            }
        }
        d.current_adb_address.clone().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| d.serial.clone())
    }
}

impl Motor for MotorReal {
    fn campanhas(&self) -> Vec<Campaign> {
        self.state.db.get_companies().iter().flat_map(|c| self.state.db.get_campaigns(c.id)).collect()
    }
    fn campanha(&self, id: i32) -> Option<Campaign> {
        let empresa = self.state.db.get_campaign_company_id(id)?;
        self.state.db.get_campaigns(empresa).into_iter().find(|c| c.id == id)
    }
    fn iniciar(&self, id: i32) -> Result<(), String> { crate::commands::start_campaign_core(&self.state, id) }
    fn pausar(&self, id: i32) -> Result<(), String> { crate::commands::pause_campaign_core(&self.state, id) }
    fn parar(&self, id: i32) -> Result<(), String> { crate::commands::stop_campaign_core(&self.state, id) }
    fn excluir(&self, id: i32) -> Result<(), String> { crate::commands::soft_delete_campaign_core(&self.state, id) }
    fn reprocessar_falhas(&self, id: i32) -> Result<usize, String> { crate::commands::retry_failed_campaign_contacts_core(&self.state, id) }
    fn editar(&self, c: &Campaign, conferir: bool) -> Result<(), String> { crate::commands::update_campaign_core(&self.state, c, conferir) }
    fn fila(&self, id: i32, limite: i32) -> Vec<Contact> { self.state.db.get_pending_contacts(id, limite) }

    fn regua_config(&self) -> LiveCadenceConfig { self.state.db.live_cadence_config() }
    fn regua_salvar(&self, cfg: &LiveCadenceConfig, quem: &str) -> Result<LiveCadenceConfig, String> {
        crate::commands::save_live_cadence_config_core(&self.state, cfg, quem)
    }
    fn regua_itens(&self, limite: i64) -> Vec<LiveCadenceItem> { self.state.db.live_cadence_items(limite) }
    fn regua_logs(&self, limite: i64) -> Vec<LiveCadenceLog> { self.state.db.live_cadence_logs(limite) }
    fn regua_pular(&self, item_id: i64, quem: &str) -> Result<bool, String> { self.state.db.live_cadence_skip(item_id, quem) }

    fn aparelhos(&self) -> Vec<Device> { self.state.db.get_all_devices() }
    fn aparelho_situacao(&self, d: &Device) -> Value {
        let db = &self.state.db;
        let rede = db.get_network_profile(d.id);
        let digitacao = db.typing_block_reason(&crate::typing_quality::device_key(d)).ok().flatten();
        let saude = crate::adb_manager::AdbManager::runtime_health_for(std::slice::from_ref(&d.serial)).pop();
        let chips: Vec<Value> = db.get_chips(d.id).iter().map(|c| json!({
            "id": c.id, "nome": c.chip_name, "numero": c.phone_number, "status": c.status, "restritoAte": c.restricted_until,
        })).collect();
        json!({
            // Só status e motivo da rede: o perfil tem proxy com credencial e não sai pela API.
            "rede": { "status": rede.status, "motivo": rede.pause_reason },
            "bloqueioEnvio": db.network_send_block_reason(d.id),
            "pausaDigitacao": digitacao,
            "chips": chips,
            "saude": saude,
        })
    }
    fn aparelho_pausar(&self, d: &Device, motivo: Option<String>) -> Result<(), String> {
        crate::commands::pause_device_network_core(&self.state, d, motivo)
    }
    fn aparelho_retomar(&self, d: &Device) -> Result<(), String> { crate::commands::resume_device_network_core(&self.state, d) }
    fn tela<'a>(&'a self, d: &'a Device) -> FutResult<'a, String> {
        let alvo = self.alvo_adb(d);
        Box::pin(async move { crate::commands::capture_device_screen_core(&self.state, alvo).await })
    }
    fn logcat<'a>(&'a self, d: &'a Device, comando: String) -> FutResult<'a, String> {
        let alvo = self.alvo_adb(d);
        Box::pin(async move {
            if d.esfera_device_id.as_deref() == Some(alvo.as_str()) {
                return crate::commands::send_remote_adb_command(&self.state, d.company_id, &alvo, &comando).await;
            }
            tokio::task::spawn_blocking(move || crate::adb_manager::AdbManager::execute_shell(&alvo, &comando, 15))
                .await.map_err(|e| e.to_string())?
        })
    }

    fn logs_depois(&self, depois: i32, limite: u32) -> Vec<AuditLog> { self.state.db.get_logs_after(depois, limite) }
    fn ultimo_log(&self) -> i32 { self.state.db.max_log_id() }
    fn registrar_log(&self, empresa: i32, mensagem: &str) { self.state.db.queue_add_log(empresa, "info", FONTE_LOG, mensagem) }
    fn auditar(&self, r: &Registro) -> Result<(), String> {
        let antes = r.antes.as_ref().map(|v| v.to_string());
        let depois = r.depois.as_ref().map(|v| v.to_string());
        self.state.db.control_audit_insert(&r.quem, &r.escopo, &r.acao, &r.alvo, antes.as_deref(), depois.as_deref(), r.erro.is_none(), r.erro.as_deref()).map(|_| ())
    }
    fn auditoria(&self, limite: u32) -> Vec<Value> { self.state.db.control_audit_list(limite) }
}

// ============================================================
// TOKEN
// ============================================================

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tokens {
    pub leitura: String,
    pub escrita: String,
}

impl Tokens {
    pub fn novos() -> Self {
        use rand::RngCore;
        let gerar = || { let mut b = [0u8; 32]; rand::rngs::OsRng.fill_bytes(&mut b); hex::encode(b) };
        Tokens { leitura: gerar(), escrita: gerar() }
    }
}

/// `%LOCALAPPDATA%\esfera_v3\control.token`.
pub fn caminho_token() -> std::path::PathBuf {
    let base = std::env::var_os("LOCALAPPDATA").or_else(|| std::env::var_os("APPDATA"))
        .map(std::path::PathBuf::from).unwrap_or_else(std::env::temp_dir);
    base.join("esfera_v3").join("control.token")
}

/// Reaproveita os tokens do arquivo (o coordenador não precisa trocar a cada abertura) ou gera novos.
pub fn carregar_ou_criar_tokens(caminho: &std::path::Path) -> Tokens {
    if let Ok(texto) = std::fs::read_to_string(caminho) {
        if let Ok(v) = serde_json::from_str::<Value>(&texto) {
            let l = v["leitura"].as_str().unwrap_or_default();
            let e = v["escrita"].as_str().unwrap_or_default();
            if l.len() >= 32 && e.len() >= 32 && l != e {
                return Tokens { leitura: l.to_string(), escrita: e.to_string() };
            }
        }
    }
    Tokens::novos()
}

pub fn gravar_token(caminho: &std::path::Path, t: &Tokens, porta: u16) -> std::io::Result<()> {
    if let Some(dir) = caminho.parent() { std::fs::create_dir_all(dir)?; }
    let v = json!({
        "versao": 1, "url": format!("http://127.0.0.1:{}", porta), "porta": porta,
        "leitura": t.leitura, "escrita": t.escrita,
        "aviso": "Token local da API de controle do Esfera. Não copie para fora deste PC.",
    });
    std::fs::write(caminho, serde_json::to_string_pretty(&v).unwrap_or_default())
}

fn iguais(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ============================================================
// SERVIDOR
// ============================================================

pub struct Ctx<M: Motor> {
    pub motor: Arc<M>,
    pub tokens: Tokens,
    pub eventos: broadcast::Sender<Value>,
}

/// Sobe a API com o motor real dentro do processo do Esfera. `ESFERA_CONTROL_API=0` desliga.
pub async fn iniciar_real(state: crate::commands::AppState) {
    if std::env::var("ESFERA_CONTROL_API").map(|v| v.trim() == "0").unwrap_or(false) { return; }
    if let Err(e) = state.db.control_audit_ensure() { crate::commands::log_connect(&format!("[CONTROLE] auditoria indisponível: {}", e)); }
    let caminho = caminho_token();
    let tokens = carregar_ou_criar_tokens(&caminho);
    let porta = std::env::var("ESFERA_CONTROL_PORT").ok().and_then(|p| p.trim().parse().ok()).unwrap_or(PORTA_PADRAO);
    match servir(Arc::new(MotorReal { state }), tokens.clone(), porta).await {
        Ok((addr, tarefa)) => {
            if let Err(e) = gravar_token(&caminho, &tokens, addr.port()) {
                crate::commands::log_connect(&format!("[CONTROLE] não gravou o token: {}", e));
            }
            crate::commands::log_connect(&format!("[CONTROLE] API de controle em http://{}", addr));
            let _ = tarefa.await;
        }
        Err(e) => crate::commands::log_connect(&format!("[CONTROLE] API de controle não subiu: {}", e)),
    }
}

/// Liga o servidor em 127.0.0.1 (porta 0 = qualquer livre; porta ocupada cai para uma livre).
pub async fn servir<M: Motor>(motor: Arc<M>, tokens: Tokens, porta: u16) -> std::io::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = match tokio::net::TcpListener::bind(("127.0.0.1", porta)).await {
        Ok(l) => l,
        Err(_) if porta != 0 => tokio::net::TcpListener::bind(("127.0.0.1", 0)).await?,
        Err(e) => return Err(e),
    };
    let addr = listener.local_addr()?;
    let (eventos, _) = broadcast::channel(256);
    let app = rotas(Arc::new(Ctx { motor, tokens, eventos }));
    let tarefa = tokio::spawn(async move {
        let _ = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await;
    });
    Ok((addr, tarefa))
}

pub fn rotas<M: Motor>(ctx: Arc<Ctx<M>>) -> Router {
    Router::new()
        .route("/v1/saude", get(saude::<M>))
        .route("/v1/resumo", get(resumo::<M>))
        .route("/v1/campanhas", get(campanhas::<M>))
        .route("/v1/campanhas/:id", get(campanha::<M>).patch(editar_campanha::<M>).delete(excluir_campanha::<M>))
        .route("/v1/campanhas/:id/fila", get(fila::<M>))
        .route("/v1/campanhas/:id/:acao", post(acao_campanha::<M>))
        .route("/v1/proximos", get(proximos::<M>))
        .route("/v1/regua", get(regua::<M>))
        .route("/v1/regua/fila", get(regua_fila::<M>))
        .route("/v1/regua/log", get(regua_log::<M>))
        .route("/v1/regua/config", axum::routing::patch(regua_editar::<M>))
        .route("/v1/regua/pausar", post(regua_pausar::<M>))
        .route("/v1/regua/retomar", post(regua_retomar::<M>))
        .route("/v1/regua/fila/limpar", post(regua_limpar::<M>))
        .route("/v1/regua/itens/:id/pular", post(regua_pular::<M>))
        .route("/v1/aparelhos", get(aparelhos::<M>))
        .route("/v1/aparelhos/:id", get(aparelho::<M>))
        .route("/v1/aparelhos/:id/pausar", post(aparelho_pausar::<M>))
        .route("/v1/aparelhos/:id/retomar", post(aparelho_retomar::<M>))
        .route("/v1/aparelhos/:id/tela", get(aparelho_tela::<M>))
        .route("/v1/aparelhos/:id/logcat", get(aparelho_logcat::<M>))
        .route("/v1/logs", get(logs::<M>))
        .route("/v1/eventos", get(eventos::<M>))
        .route("/v1/auditoria", get(auditoria::<M>))
        .fallback(|| async { erro(StatusCode::NOT_FOUND, "Rota não existe. Veja docs/controle-api.md.") })
        .layer(middleware::from_fn(so_local))
        .with_state(ctx)
}

/// Barreira de rede: só loopback, Host local e nada de navegador (Origin) — evita DNS rebinding/CSRF.
async fn so_local(req: Request<Body>, next: Next) -> Response {
    let peer_ok = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip().is_loopback()).unwrap_or(false);
    if !peer_ok { return erro(StatusCode::FORBIDDEN, "Só aceito conexões deste PC (127.0.0.1)."); }
    let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or("");
    let nome = host.rsplit_once(':').map(|(h, _)| h).unwrap_or(host);
    if !matches!(nome, "127.0.0.1" | "localhost" | "[::1]") { return erro(StatusCode::FORBIDDEN, "Host inválido: use 127.0.0.1."); }
    if req.headers().contains_key(header::ORIGIN) { return erro(StatusCode::FORBIDDEN, "Pedido de navegador recusado."); }
    next.run(req).await
}

// ============================================================
// AUTENTICAÇÃO, ERROS E ESCRITA AUDITADA
// ============================================================

#[derive(Debug, Clone)]
struct Ator { quem: String, escopo: &'static str }

fn erro(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "ok": false, "erro": msg.into() }))).into_response()
}

fn autorizar<M: Motor>(ctx: &Ctx<M>, headers: &HeaderMap, escrita: bool) -> Result<Ator, Response> {
    let token = headers.get(header::AUTHORIZATION).and_then(|h| h.to_str().ok())
        .and_then(|h| h.strip_prefix("Bearer ")).unwrap_or("").trim();
    let escopo = if iguais(token, &ctx.tokens.escrita) { "escrita" }
        else if iguais(token, &ctx.tokens.leitura) { "leitura" }
        else { return Err(erro(StatusCode::UNAUTHORIZED, "Token ausente ou inválido (veja control.token).")) };
    if escrita && escopo != "escrita" { return Err(erro(StatusCode::FORBIDDEN, "Este token é só de leitura.")); }
    let quem: String = headers.get("x-esfera-ator").and_then(|h| h.to_str().ok()).unwrap_or("")
        .chars().filter(|c| !c.is_control()).take(60).collect();
    let quem = if quem.trim().is_empty() { "api-controle".to_string() } else { quem.trim().to_string() };
    Ok(Ator { quem, escopo })
}

fn confirmado(q: &HashMap<String, String>) -> bool {
    q.get("confirmar").map(|v| matches!(v.as_str(), "1" | "true" | "sim")).unwrap_or(false)
}

fn exige_confirmar(acao: &str) -> Response {
    erro(StatusCode::CONFLICT, format!("Ação perigosa ({}): repita com confirmar=true.", acao))
}

/// Executa uma escrita: roda no pool bloqueante, grava a auditoria, põe no log do app e no ao vivo.
async fn escrever<M: Motor, T: serde::Serialize + Send + 'static>(
    ctx: &Arc<Ctx<M>>, ator: &Ator, acao: &str, alvo: String, empresa: i32, antes: Option<Value>,
    f: impl FnOnce(&M) -> Result<T, String> + Send + 'static,
    depois: impl FnOnce(&M) -> Option<Value> + Send + 'static,
) -> Response {
    let motor = ctx.motor.clone();
    let res = tokio::task::spawn_blocking(move || { let r = f(&*motor); let d = depois(&*motor); (r, d) }).await;
    let (resultado, depois) = match res { Ok(x) => x, Err(e) => (Err(format!("falha interna: {}", e)), None) };
    let erro_txt = resultado.as_ref().err().cloned();
    let reg = Registro { quem: ator.quem.clone(), escopo: ator.escopo.into(), acao: acao.into(), alvo: alvo.clone(), antes, depois: depois.clone(), erro: erro_txt.clone() };
    let motor = ctx.motor.clone();
    let reg2 = reg.clone();
    let auditado = tokio::task::spawn_blocking(move || {
        let a = motor.auditar(&reg2);
        let msg = match &reg2.erro { None => format!("{} em {} por {}", reg2.acao, reg2.alvo, reg2.quem), Some(e) => format!("{} em {} por {} recusado: {}", reg2.acao, reg2.alvo, reg2.quem, e) };
        motor.registrar_log(empresa, &msg);
        a
    }).await.unwrap_or_else(|e| Err(e.to_string()));
    let _ = ctx.eventos.send(json!({ "tipo": "controle", "acao": acao, "alvo": alvo, "quem": reg.quem, "ok": erro_txt.is_none(), "erro": erro_txt, "depois": depois }));
    match resultado {
        Ok(v) => Json(json!({ "ok": true, "resultado": v, "depois": depois, "auditado": auditado.is_ok() })).into_response(),
        Err(e) => erro(StatusCode::BAD_REQUEST, e),
    }
}

fn foto_campanha(c: &Campaign) -> Value {
    json!({
        "id": c.id, "nome": c.name, "status": c.status, "motivoPausa": c.pause_reason,
        "saudacao": c.greeting, "mensagem": c.message, "encerramento": c.closing,
        "intervaloMin": c.delay_min, "intervaloMax": c.delay_max, "aparelhos": c.device_ids,
        "numeroRetorno": c.return_number, "contatos": c.contacts_count, "enviados": c.sent_count, "falhas": c.failed_count,
        "empresa": c.company_id, "usaIa": c.use_ai, "soEnviarComIa": c.requires_ai(),
    })
}

fn foto_regua(c: &LiveCadenceConfig) -> Value {
    json!({ "ativa": c.enabled, "simulacao": c.dry_run, "modo30d": c.mode_30d, "aparelhos": c.device_ids,
            "modelo15d": c.template_15d, "modelo30d": c.template_30d, "maxAtraso30d": c.max_atraso_30d, "empresa": c.company_id })
}

fn lim(q: &HashMap<String, String>, chave: &str, padrao: i64, maximo: i64) -> i64 {
    q.get(chave).and_then(|v| v.parse::<i64>().ok()).unwrap_or(padrao).clamp(1, maximo)
}

type Q = Query<HashMap<String, String>>;
type C<M> = State<Arc<Ctx<M>>>;

// ============================================================
// LEITURA
// ============================================================

async fn saude<M: Motor>(State(ctx): C<M>, h: HeaderMap) -> Response {
    match autorizar(&ctx, &h, false) {
        Ok(a) => Json(json!({ "ok": true, "servico": "esfera-controle", "versao": env!("CARGO_PKG_VERSION"), "escopo": a.escopo })).into_response(),
        Err(r) => r,
    }
}

async fn resumo<M: Motor>(State(ctx): C<M>, h: HeaderMap) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    let m = ctx.motor.clone();
    let v = tokio::task::spawn_blocking(move || {
        let cs = m.campanhas();
        let ativas: Vec<Value> = cs.iter().filter(|c| c.status == "running" || c.status == "paused").map(foto_campanha).collect();
        let devs = m.aparelhos();
        let online = devs.iter().filter(|d| d.status.starts_with("online")).count();
        let cfg = m.regua_config();
        let mut por_status: std::collections::BTreeMap<String, usize> = Default::default();
        for i in m.regua_itens(300) { *por_status.entry(i.status).or_insert(0) += 1; }
        json!({ "ok": true, "campanhasAtivas": ativas, "aparelhos": { "total": devs.len(), "online": online },
                "regua": { "config": foto_regua(&cfg), "fila": por_status } })
    }).await.unwrap_or_else(|e| json!({ "ok": false, "erro": e.to_string() }));
    Json(v).into_response()
}

async fn campanhas<M: Motor>(State(ctx): C<M>, h: HeaderMap, Query(q): Q) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    let m = ctx.motor.clone();
    let status = q.get("status").cloned();
    let lista = tokio::task::spawn_blocking(move || m.campanhas()).await.unwrap_or_default();
    let lista: Vec<Value> = lista.iter().filter(|c| status.as_deref().map(|s| c.status == s).unwrap_or(true)).map(foto_campanha).collect();
    Json(json!({ "ok": true, "campanhas": lista })).into_response()
}

async fn campanha<M: Motor>(State(ctx): C<M>, h: HeaderMap, Path(id): Path<i32>) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    let m = ctx.motor.clone();
    match tokio::task::spawn_blocking(move || m.campanha(id)).await.ok().flatten() {
        Some(c) => Json(json!({ "ok": true, "campanha": foto_campanha(&c), "completa": c })).into_response(),
        None => erro(StatusCode::NOT_FOUND, "Campanha não encontrada."),
    }
}

async fn fila<M: Motor>(State(ctx): C<M>, h: HeaderMap, Path(id): Path<i32>, Query(q): Q) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    let limite = lim(&q, "limite", 50, 500) as i32;
    let m = ctx.motor.clone();
    let (c, f) = tokio::task::spawn_blocking(move || (m.campanha(id), m.fila(id, limite))).await.unwrap_or((None, vec![]));
    let Some(c) = c else { return erro(StatusCode::NOT_FOUND, "Campanha não encontrada.") };
    Json(json!({ "ok": true, "campanha": foto_campanha(&c), "pendentes": f })).into_response()
}

/// Próximos envios: os primeiros pendentes de cada campanha em execução.
async fn proximos<M: Motor>(State(ctx): C<M>, h: HeaderMap, Query(q): Q) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    let limite = lim(&q, "limite", 5, 100) as i32;
    let m = ctx.motor.clone();
    let v = tokio::task::spawn_blocking(move || {
        m.campanhas().into_iter().filter(|c| c.status == "running")
            .map(|c| json!({ "campanha": foto_campanha(&c), "proximos": m.fila(c.id, limite) })).collect::<Vec<_>>()
    }).await.unwrap_or_default();
    Json(json!({ "ok": true, "emExecucao": v })).into_response()
}

async fn regua<M: Motor>(State(ctx): C<M>, h: HeaderMap) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    let m = ctx.motor.clone();
    let v = tokio::task::spawn_blocking(move || {
        let cfg = m.regua_config();
        let mut por_status: std::collections::BTreeMap<String, usize> = Default::default();
        for i in m.regua_itens(300) { *por_status.entry(i.status).or_insert(0) += 1; }
        let logs = m.regua_logs(60);
        let ultimo = logs.iter().find(|l| l.event == "ciclo").and_then(|l| serde_json::from_str::<Value>(&l.detail).ok());
        json!({ "ok": true, "config": foto_regua(&cfg), "fila": por_status, "ultimoCiclo": ultimo })
    }).await.unwrap_or_else(|e| json!({ "ok": false, "erro": e.to_string() }));
    Json(v).into_response()
}

async fn regua_fila<M: Motor>(State(ctx): C<M>, h: HeaderMap, Query(q): Q) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    let limite = lim(&q, "limite", 100, 1000);
    let status = q.get("status").cloned();
    let m = ctx.motor.clone();
    let itens = tokio::task::spawn_blocking(move || m.regua_itens(limite)).await.unwrap_or_default();
    let itens: Vec<_> = itens.into_iter().filter(|i| status.as_deref().map(|s| i.status == s).unwrap_or(true)).collect();
    Json(json!({ "ok": true, "itens": itens })).into_response()
}

async fn regua_log<M: Motor>(State(ctx): C<M>, h: HeaderMap, Query(q): Q) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    let limite = lim(&q, "limite", 60, 1000);
    let m = ctx.motor.clone();
    let logs = tokio::task::spawn_blocking(move || m.regua_logs(limite)).await.unwrap_or_default();
    Json(json!({ "ok": true, "log": logs })).into_response()
}

async fn aparelhos<M: Motor>(State(ctx): C<M>, h: HeaderMap) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    let m = ctx.motor.clone();
    let v = tokio::task::spawn_blocking(move || {
        m.aparelhos().iter().map(|d| json!({ "aparelho": d, "situacao": m.aparelho_situacao(d) })).collect::<Vec<_>>()
    }).await.unwrap_or_default();
    Json(json!({ "ok": true, "aparelhos": v })).into_response()
}

fn achar_aparelho<M: Motor>(m: &M, id: &str) -> Option<Device> {
    let n = id.parse::<i32>().ok();
    m.aparelhos().into_iter().find(|d| Some(d.id) == n || d.serial == id || d.esfera_device_id.as_deref() == Some(id))
}

async fn aparelho<M: Motor>(State(ctx): C<M>, h: HeaderMap, Path(id): Path<String>) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    let m = ctx.motor.clone();
    let v = tokio::task::spawn_blocking(move || achar_aparelho(&*m, &id).map(|d| json!({ "ok": true, "aparelho": d, "situacao": m.aparelho_situacao(&d) }))).await.ok().flatten();
    match v { Some(v) => Json(v).into_response(), None => erro(StatusCode::NOT_FOUND, "Aparelho não encontrado.") }
}

async fn aparelho_tela<M: Motor>(State(ctx): C<M>, h: HeaderMap, Path(id): Path<String>, Query(q): Q) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    let m = ctx.motor.clone();
    let Some(d) = tokio::task::spawn_blocking(move || achar_aparelho(&*m, &id)).await.ok().flatten() else {
        return erro(StatusCode::NOT_FOUND, "Aparelho não encontrado.");
    };
    match ctx.motor.tela(&d).await {
        Ok(b64) if q.get("formato").map(|f| f == "png").unwrap_or(false) => {
            use base64::Engine;
            match base64::engine::general_purpose::STANDARD.decode(b64.trim()) {
                Ok(png) => ([(header::CONTENT_TYPE, "image/png")], png).into_response(),
                Err(e) => erro(StatusCode::BAD_GATEWAY, format!("Captura veio corrompida: {}", e)),
            }
        }
        Ok(b64) => Json(json!({ "ok": true, "pngBase64": b64.trim() })).into_response(),
        Err(e) => erro(StatusCode::BAD_GATEWAY, e),
    }
}

/// Monta o comando de logcat só com etiquetas seguras (nada de shell livre pela API).
pub fn comando_logcat(tags: &str, linhas: i64) -> Result<String, String> {
    let tags: Vec<&str> = tags.split(',').map(str::trim).filter(|t| !t.is_empty()).collect();
    let tags = if tags.is_empty() { vec!["EsferaTyping"] } else { tags };
    if tags.len() > 8 { return Err("No máximo 8 etiquetas.".into()); }
    if let Some(t) = tags.iter().find(|t| t.len() > 40 || !t.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')) {
        return Err(format!("Etiqueta inválida: {}", t));
    }
    let filtros: Vec<String> = tags.iter().map(|t| format!("{}:V", t)).collect();
    Ok(format!("logcat -d -v time -t {} -s {}", linhas.clamp(1, 2000), filtros.join(" ")))
}

async fn aparelho_logcat<M: Motor>(State(ctx): C<M>, h: HeaderMap, Path(id): Path<String>, Query(q): Q) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    let comando = match comando_logcat(q.get("tags").map(String::as_str).unwrap_or(""), lim(&q, "linhas", 200, 2000)) {
        Ok(c) => c, Err(e) => return erro(StatusCode::BAD_REQUEST, e),
    };
    let m = ctx.motor.clone();
    let Some(d) = tokio::task::spawn_blocking(move || achar_aparelho(&*m, &id)).await.ok().flatten() else {
        return erro(StatusCode::NOT_FOUND, "Aparelho não encontrado.");
    };
    match ctx.motor.logcat(&d, comando).await {
        Ok(saida) => {
            let filtro = q.get("filtro").map(|f| f.to_lowercase());
            let linhas: Vec<&str> = saida.lines().filter(|l| filtro.as_deref().map(|f| l.to_lowercase().contains(f)).unwrap_or(true)).collect();
            Json(json!({ "ok": true, "linhas": linhas })).into_response()
        }
        Err(e) => erro(StatusCode::BAD_GATEWAY, e),
    }
}

async fn logs<M: Motor>(State(ctx): C<M>, h: HeaderMap, Query(q): Q) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    let limite = lim(&q, "limite", 100, 1000) as u32;
    let m = ctx.motor.clone();
    let depois = q.get("depois").and_then(|v| v.parse::<i32>().ok());
    let v = tokio::task::spawn_blocking(move || {
        let depois = depois.unwrap_or_else(|| (m.ultimo_log() - limite as i32).max(0));
        m.logs_depois(depois, limite)
    }).await.unwrap_or_default();
    Json(json!({ "ok": true, "logs": v })).into_response()
}

async fn auditoria<M: Motor>(State(ctx): C<M>, h: HeaderMap, Query(q): Q) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    let limite = lim(&q, "limite", 50, 1000) as u32;
    let m = ctx.motor.clone();
    let v = tokio::task::spawn_blocking(move || m.auditoria(limite)).await.unwrap_or_default();
    Json(json!({ "ok": true, "auditoria": v })).into_response()
}

/// Log ao vivo (SSE): `controle` (escritas desta API) e `log` (log do app, todas as empresas).
/// Filtros: `empresa=<id>`, `fonte=<texto>`, `depois=<LogId>` para retomar de onde parou.
async fn eventos<M: Motor>(State(ctx): C<M>, h: HeaderMap, Query(q): Q) -> Response {
    if let Err(r) = autorizar(&ctx, &h, false) { return r; }
    struct Estado<M: Motor> { ctx: Arc<Ctx<M>>, rx: broadcast::Receiver<Value>, ultimo: i32, fila: VecDeque<Event>, tick: tokio::time::Interval, empresa: Option<i32>, fonte: Option<String> }
    let m = ctx.motor.clone();
    let ultimo = match q.get("depois").and_then(|v| v.parse::<i32>().ok()) {
        Some(v) => v,
        None => tokio::task::spawn_blocking(move || m.ultimo_log()).await.unwrap_or(0),
    };
    let mut tick = tokio::time::interval(std::time::Duration::from_millis(1000));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut fila = VecDeque::new();
    fila.push_back(Event::default().event("pronto").data(json!({ "desde": ultimo }).to_string()));
    let est = Estado {
        rx: ctx.eventos.subscribe(), ctx, ultimo, fila, tick,
        empresa: q.get("empresa").and_then(|v| v.parse().ok()),
        fonte: q.get("fonte").map(|f| f.to_lowercase()),
    };
    let stream = futures_util::stream::unfold(est, |mut st| async move {
        loop {
            if let Some(ev) = st.fila.pop_front() { return Some((Ok::<Event, std::convert::Infallible>(ev), st)); }
            tokio::select! {
                r = st.rx.recv() => match r {
                    Ok(v) => st.fila.push_back(Event::default().event("controle").data(v.to_string())),
                    Err(broadcast::error::RecvError::Lagged(n)) => st.fila.push_back(Event::default().event("perdidos").data(n.to_string())),
                    Err(broadcast::error::RecvError::Closed) => return None,
                },
                _ = st.tick.tick() => {
                    let m = st.ctx.motor.clone();
                    let depois = st.ultimo;
                    let novos = tokio::task::spawn_blocking(move || m.logs_depois(depois, 500)).await.unwrap_or_default();
                    for l in novos {
                        st.ultimo = st.ultimo.max(l.id);
                        if st.empresa.map(|e| e != l.company_id).unwrap_or(false) { continue; }
                        if st.fonte.as_deref().map(|f| !l.source.to_lowercase().contains(f)).unwrap_or(false) { continue; }
                        st.fila.push_back(Event::default().event("log").id(l.id.to_string()).data(serde_json::to_string(&l).unwrap_or_default()));
                    }
                }
            }
        }
    });
    Sse::new(stream).keep_alive(KeepAlive::default()).into_response()
}

// ============================================================
// ESCRITA: CAMPANHAS
// ============================================================

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CampanhaPatch {
    pub nome: Option<String>,
    pub saudacao: Option<String>,
    pub mensagem: Option<String>,
    pub encerramento: Option<String>,
    pub intervalo_min: Option<i32>,
    pub intervalo_max: Option<i32>,
    pub aparelhos: Option<Vec<String>>,
    pub numero_retorno: Option<String>,
    /// Botão "Só enviar com texto gerado pela IA".
    pub so_enviar_com_ia: Option<bool>,
}

/// Aplica o patch; devolve se mexeu em mensagem/intervalo (aí a validação da tela confere tudo).
pub fn aplicar_patch(c: &mut Campaign, p: CampanhaPatch) -> bool {
    let mut conferir = false;
    if let Some(v) = p.nome { c.name = v; }
    if let Some(v) = p.saudacao { c.greeting = v; conferir = true; }
    if let Some(v) = p.mensagem { c.message = v; conferir = true; }
    if let Some(v) = p.encerramento { c.closing = v; conferir = true; }
    if let Some(v) = p.intervalo_min { c.delay_min = v; conferir = true; }
    if let Some(v) = p.intervalo_max { c.delay_max = v; conferir = true; }
    if let Some(v) = p.aparelhos { c.device_ids = v; }
    if let Some(v) = p.numero_retorno { c.return_number = v; }
    if let Some(v) = p.so_enviar_com_ia { c.ai_required = Some(v); }
    conferir
}

async fn carregar_campanha<M: Motor>(ctx: &Arc<Ctx<M>>, id: i32) -> Option<Campaign> {
    let m = ctx.motor.clone();
    tokio::task::spawn_blocking(move || m.campanha(id)).await.ok().flatten()
}

fn depois_campanha<M: Motor>(id: i32) -> impl FnOnce(&M) -> Option<Value> + Send + 'static {
    move |m: &M| m.campanha(id).map(|c| foto_campanha(&c))
}

async fn acao_campanha<M: Motor>(State(ctx): C<M>, h: HeaderMap, Path((id, acao)): Path<(i32, String)>, Query(q): Q) -> Response {
    let ator = match autorizar(&ctx, &h, true) { Ok(a) => a, Err(r) => return r };
    let Some(c) = carregar_campanha(&ctx, id).await else { return erro(StatusCode::NOT_FOUND, "Campanha não encontrada.") };
    let antes = Some(foto_campanha(&c));
    let alvo = format!("campanha {} ({})", id, c.name);
    let empresa = c.company_id;
    match acao.as_str() {
        "iniciar" => escrever(&ctx, &ator, "iniciar campanha", alvo, empresa, antes, move |m: &M| m.iniciar(id), depois_campanha::<M>(id)).await,
        "retomar" => {
            if c.status != "paused" { return erro(StatusCode::CONFLICT, format!("Só retomo campanha pausada (está '{}').", c.status)); }
            escrever(&ctx, &ator, "retomar campanha", alvo, empresa, antes, move |m: &M| m.iniciar(id), depois_campanha::<M>(id)).await
        }
        "pausar" => escrever(&ctx, &ator, "pausar campanha", alvo, empresa, antes, move |m: &M| m.pausar(id), depois_campanha::<M>(id)).await,
        "parar" => {
            if !confirmado(&q) { return exige_confirmar("parar campanha apaga os contatos temporários dos aparelhos"); }
            escrever(&ctx, &ator, "parar campanha", alvo, empresa, antes, move |m: &M| m.parar(id), depois_campanha::<M>(id)).await
        }
        "reprocessar-falhas" => {
            if !confirmado(&q) { return exige_confirmar("reprocessar falhas volta os contatos com falha para a fila"); }
            escrever(&ctx, &ator, "reprocessar falhas", alvo, empresa, antes, move |m: &M| m.reprocessar_falhas(id), depois_campanha::<M>(id)).await
        }
        _ => erro(StatusCode::NOT_FOUND, "Ação de campanha desconhecida (iniciar, retomar, pausar, parar, reprocessar-falhas)."),
    }
}

async fn editar_campanha<M: Motor>(State(ctx): C<M>, h: HeaderMap, Path(id): Path<i32>, corpo: Result<Json<CampanhaPatch>, axum::extract::rejection::JsonRejection>) -> Response {
    let ator = match autorizar(&ctx, &h, true) { Ok(a) => a, Err(r) => return r };
    let Json(patch) = match corpo { Ok(j) => j, Err(e) => return erro(StatusCode::BAD_REQUEST, format!("Corpo inválido: {}", e.body_text())) };
    let Some(c) = carregar_campanha(&ctx, id).await else { return erro(StatusCode::NOT_FOUND, "Campanha não encontrada.") };
    let antes = Some(foto_campanha(&c));
    if patch.so_enviar_com_ia == Some(true) && !c.use_ai {
        return erro(StatusCode::BAD_REQUEST, "“Só enviar com texto gerado pela IA” precisa de “Reescrever mensagens com IA” ligado na campanha (ligue na tela).");
    }
    let mut nova = c.clone();
    let conferir = aplicar_patch(&mut nova, patch);
    escrever(&ctx, &ator, "editar campanha", format!("campanha {} ({})", id, c.name), c.company_id, antes,
        move |m: &M| m.editar(&nova, conferir), depois_campanha::<M>(id)).await
}

async fn excluir_campanha<M: Motor>(State(ctx): C<M>, h: HeaderMap, Path(id): Path<i32>, Query(q): Q) -> Response {
    let ator = match autorizar(&ctx, &h, true) { Ok(a) => a, Err(r) => return r };
    let Some(c) = carregar_campanha(&ctx, id).await else { return erro(StatusCode::NOT_FOUND, "Campanha não encontrada.") };
    if !confirmado(&q) { return exige_confirmar("apagar campanha"); }
    escrever(&ctx, &ator, "apagar campanha", format!("campanha {} ({})", id, c.name), c.company_id, Some(foto_campanha(&c)),
        move |m: &M| m.excluir(id), depois_campanha::<M>(id)).await
}

// ============================================================
// ESCRITA: RÉGUA
// ============================================================

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ReguaPatch {
    pub ativa: Option<bool>,
    pub simulacao: Option<bool>,
    #[serde(rename = "modo30d")]
    pub modo_30d: Option<String>,
    pub aparelhos: Option<Vec<String>>,
    #[serde(rename = "modelo15d")]
    pub modelo_15d: Option<String>,
    #[serde(rename = "modelo30d")]
    pub modelo_30d: Option<String>,
    #[serde(rename = "maxAtraso30d")]
    pub max_atraso_30d: Option<i64>,
}

fn envio_real(c: &LiveCadenceConfig) -> bool { c.enabled && !c.dry_run }

async fn salvar_regua<M: Motor>(ctx: &Arc<Ctx<M>>, ator: &Ator, acao: &str, q: &HashMap<String, String>, mudar: impl FnOnce(&mut LiveCadenceConfig)) -> Response {
    let m = ctx.motor.clone();
    let Ok(atual) = tokio::task::spawn_blocking(move || m.regua_config()).await else { return erro(StatusCode::INTERNAL_SERVER_ERROR, "Régua indisponível.") };
    let mut nova = atual.clone();
    mudar(&mut nova);
    if envio_real(&nova) && !envio_real(&atual) && !confirmado(q) {
        return exige_confirmar("ligar o envio real da Régua");
    }
    let quem = format!("api:{}", ator.quem);
    let empresa = atual.company_id;
    escrever(ctx, ator, acao, "régua ao vivo".into(), empresa, Some(foto_regua(&atual)),
        move |m: &M| m.regua_salvar(&nova, &quem).map(|c| foto_regua(&c)),
        |m: &M| Some(foto_regua(&m.regua_config()))).await
}

async fn regua_editar<M: Motor>(State(ctx): C<M>, h: HeaderMap, Query(q): Q, corpo: Result<Json<ReguaPatch>, axum::extract::rejection::JsonRejection>) -> Response {
    let ator = match autorizar(&ctx, &h, true) { Ok(a) => a, Err(r) => return r };
    let Json(p) = match corpo { Ok(j) => j, Err(e) => return erro(StatusCode::BAD_REQUEST, format!("Corpo inválido: {}", e.body_text())) };
    salvar_regua(&ctx, &ator, "editar régua", &q, move |c| {
        if let Some(v) = p.ativa { c.enabled = v; }
        if let Some(v) = p.simulacao { c.dry_run = v; }
        if let Some(v) = p.modo_30d { c.mode_30d = v; }
        if let Some(v) = p.aparelhos { c.device_ids = v; }
        if let Some(v) = p.modelo_15d { c.template_15d = v; }
        if let Some(v) = p.modelo_30d { c.template_30d = v; }
        if let Some(v) = p.max_atraso_30d { c.max_atraso_30d = v; }
    }).await
}

async fn regua_pausar<M: Motor>(State(ctx): C<M>, h: HeaderMap, Query(q): Q) -> Response {
    let ator = match autorizar(&ctx, &h, true) { Ok(a) => a, Err(r) => return r };
    salvar_regua(&ctx, &ator, "pausar régua", &q, |c| c.enabled = false).await
}

async fn regua_retomar<M: Motor>(State(ctx): C<M>, h: HeaderMap, Query(q): Q) -> Response {
    let ator = match autorizar(&ctx, &h, true) { Ok(a) => a, Err(r) => return r };
    salvar_regua(&ctx, &ator, "retomar régua", &q, |c| c.enabled = true).await
}

async fn regua_pular<M: Motor>(State(ctx): C<M>, h: HeaderMap, Path(item): Path<i64>) -> Response {
    let ator = match autorizar(&ctx, &h, true) { Ok(a) => a, Err(r) => return r };
    let m = ctx.motor.clone();
    let antes = tokio::task::spawn_blocking(move || m.regua_itens(1000).into_iter().find(|i| i.item_id == item)).await.ok().flatten();
    let Some(antes) = antes else { return erro(StatusCode::NOT_FOUND, "Item da régua não encontrado.") };
    let quem = format!("api:{}", ator.quem);
    let empresa = ctx.motor.regua_config().company_id;
    escrever(&ctx, &ator, "pular item da régua", format!("item {} (processo {})", item, antes.processo), empresa,
        Some(json!({ "status": antes.status })),
        move |m: &M| m.regua_pular(item, &quem),
        move |m: &M| m.regua_itens(1000).into_iter().find(|i| i.item_id == item).map(|i| json!({ "status": i.status }))).await
}

/// Estados da fila que "limpar" pula (os mesmos que o pular da tela aceita, menos os já finais).
pub const REGUA_PENDENTES: [&str; 3] = ["dry_run", "pending_approval", "approved"];

async fn regua_limpar<M: Motor>(State(ctx): C<M>, h: HeaderMap, Query(q): Q) -> Response {
    let ator = match autorizar(&ctx, &h, true) { Ok(a) => a, Err(r) => return r };
    if !confirmado(&q) { return exige_confirmar("limpar a fila da Régua pula todos os itens pendentes"); }
    let m = ctx.motor.clone();
    let pendentes: Vec<i64> = tokio::task::spawn_blocking(move || m.regua_itens(1000).into_iter()
        .filter(|i| REGUA_PENDENTES.contains(&i.status.as_str())).map(|i| i.item_id).collect()).await.unwrap_or_default();
    let quem = format!("api:{}", ator.quem);
    let empresa = ctx.motor.regua_config().company_id;
    let n = pendentes.len();
    escrever(&ctx, &ator, "limpar fila da régua", "régua ao vivo".into(), empresa, Some(json!({ "pendentes": n })),
        move |m: &M| {
            let mut pulados = 0usize;
            for id in pendentes { if m.regua_pular(id, &quem)? { pulados += 1; } }
            Ok(pulados)
        },
        |m: &M| Some(json!({ "pendentes": m.regua_itens(1000).iter().filter(|i| REGUA_PENDENTES.contains(&i.status.as_str())).count() }))).await
}

// ============================================================
// ESCRITA: APARELHOS
// ============================================================

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Motivo { motivo: Option<String> }

async fn aparelho_pausar<M: Motor>(State(ctx): C<M>, h: HeaderMap, Path(id): Path<String>, corpo: Option<Json<Motivo>>) -> Response {
    let ator = match autorizar(&ctx, &h, true) { Ok(a) => a, Err(r) => return r };
    let m = ctx.motor.clone();
    let Some(d) = tokio::task::spawn_blocking(move || achar_aparelho(&*m, &id)).await.ok().flatten() else {
        return erro(StatusCode::NOT_FOUND, "Aparelho não encontrado.");
    };
    let motivo = corpo.and_then(|Json(b)| b.motivo).map(|m| format!("{} (API: {})", m.trim(), ator.quem))
        .or_else(|| Some(format!("Pausado pela API de controle ({}).", ator.quem)));
    let antes = Some(ctx.motor.aparelho_situacao(&d)["rede"].clone());
    let (dev, dev2) = (d.clone(), d.clone());
    escrever(&ctx, &ator, "pausar aparelho", format!("aparelho {} ({})", d.id, d.name), d.company_id, antes,
        move |m: &M| m.aparelho_pausar(&dev, motivo),
        move |m: &M| Some(m.aparelho_situacao(&dev2)["rede"].clone())).await
}

async fn aparelho_retomar<M: Motor>(State(ctx): C<M>, h: HeaderMap, Path(id): Path<String>, Query(q): Q) -> Response {
    let ator = match autorizar(&ctx, &h, true) { Ok(a) => a, Err(r) => return r };
    let m = ctx.motor.clone();
    let Some(d) = tokio::task::spawn_blocking(move || achar_aparelho(&*m, &id)).await.ok().flatten() else {
        return erro(StatusCode::NOT_FOUND, "Aparelho não encontrado.");
    };
    let rede = ctx.motor.aparelho_situacao(&d)["rede"].clone();
    let status = rede["status"].as_str().unwrap_or("").to_string();
    // Pausa do operador retoma direto; trava automática (vazamento de rede etc.) só com confirmação.
    if status != "pausado_manual" && status != "ativo" && !confirmado(&q) {
        return exige_confirmar(&format!("retomar aparelho travado pelo sistema ({})", status));
    }
    let (dev, dev2) = (d.clone(), d.clone());
    escrever(&ctx, &ator, "retomar aparelho", format!("aparelho {} ({})", d.id, d.name), d.company_id, Some(rede),
        move |m: &M| m.aparelho_retomar(&dev),
        move |m: &M| Some(m.aparelho_situacao(&dev2)["rede"].clone())).await
}

// ============================================================
// TESTES
// ============================================================

#[cfg(test)]
pub(crate) mod testes {
    use super::*;
    use std::sync::Mutex;

    /// Motor fake: guarda tudo na memória e anota as chamadas.
    #[derive(Default)]
    pub struct MotorFake {
        pub campanhas: Mutex<Vec<Campaign>>,
        pub aparelhos: Mutex<Vec<(Device, String)>>,
        pub regua: Mutex<LiveCadenceConfig>,
        pub itens: Mutex<Vec<LiveCadenceItem>>,
        pub chamadas: Mutex<Vec<String>>,
        pub auditorias: Mutex<Vec<Registro>>,
        pub logs: Mutex<Vec<AuditLog>>,
    }

    impl MotorFake {
        fn anotar(&self, s: String) { self.chamadas.lock().unwrap().push(s); }
        fn status(&self, id: i32, s: &str) -> Result<(), String> {
            let mut cs = self.campanhas.lock().unwrap();
            let c = cs.iter_mut().find(|c| c.id == id).ok_or("Campanha não encontrada.")?;
            c.status = s.into();
            Ok(())
        }
    }

    impl Motor for MotorFake {
        fn campanhas(&self) -> Vec<Campaign> { self.campanhas.lock().unwrap().clone() }
        fn iniciar(&self, id: i32) -> Result<(), String> {
            self.anotar(format!("iniciar {}", id));
            if self.campanha(id).map(|c| c.device_ids.is_empty()).unwrap_or(true) { return Err("Selecione ao menos um aparelho para a campanha.".into()); }
            self.status(id, "running")
        }
        fn pausar(&self, id: i32) -> Result<(), String> { self.anotar(format!("pausar {}", id)); self.status(id, "paused") }
        fn parar(&self, id: i32) -> Result<(), String> { self.anotar(format!("parar {}", id)); self.status(id, "stopped") }
        fn excluir(&self, id: i32) -> Result<(), String> {
            self.anotar(format!("excluir {}", id));
            self.campanhas.lock().unwrap().retain(|c| c.id != id);
            Ok(())
        }
        fn reprocessar_falhas(&self, id: i32) -> Result<usize, String> { self.anotar(format!("reprocessar {}", id)); Ok(2) }
        fn editar(&self, c: &Campaign, conferir: bool) -> Result<(), String> {
            self.anotar(format!("editar {} conferir={}", c.id, conferir));
            if conferir && c.delay_min < 15 { return Err("O intervalo mínimo entre envios é de 15 segundos".into()); }
            let mut cs = self.campanhas.lock().unwrap();
            if let Some(x) = cs.iter_mut().find(|x| x.id == c.id) { *x = c.clone(); }
            Ok(())
        }
        fn fila(&self, id: i32, limite: i32) -> Vec<Contact> {
            (0..limite.min(3)).map(|i| Contact { id: i, campaign_id: id, contact_name: format!("C{}", i), phone: "5575988052539".into(), status: "pending".into(), sent_at: None, extra_fields: Default::default() }).collect()
        }
        fn regua_config(&self) -> LiveCadenceConfig { self.regua.lock().unwrap().clone() }
        fn regua_salvar(&self, cfg: &LiveCadenceConfig, quem: &str) -> Result<LiveCadenceConfig, String> {
            self.anotar(format!("regua_salvar por {}", quem));
            if cfg.enabled && !cfg.dry_run && cfg.device_ids.is_empty() { return Err("Escolha pelo menos um celular antes de ligar o envio real.".into()); }
            *self.regua.lock().unwrap() = cfg.clone();
            Ok(cfg.clone())
        }
        fn regua_itens(&self, _limite: i64) -> Vec<LiveCadenceItem> { self.itens.lock().unwrap().clone() }
        fn regua_logs(&self, _limite: i64) -> Vec<LiveCadenceLog> { vec![] }
        fn regua_pular(&self, item_id: i64, _quem: &str) -> Result<bool, String> {
            let mut it = self.itens.lock().unwrap();
            let Some(i) = it.iter_mut().find(|i| i.item_id == item_id) else { return Ok(false) };
            i.status = "skipped".into();
            Ok(true)
        }
        fn aparelhos(&self) -> Vec<Device> { self.aparelhos.lock().unwrap().iter().map(|(d, _)| d.clone()).collect() }
        fn aparelho_situacao(&self, d: &Device) -> Value {
            let st = self.aparelhos.lock().unwrap().iter().find(|(x, _)| x.id == d.id).map(|(_, s)| s.clone()).unwrap_or_default();
            json!({ "rede": { "status": st, "motivo": "" } })
        }
        fn aparelho_pausar(&self, d: &Device, motivo: Option<String>) -> Result<(), String> {
            self.anotar(format!("pausar aparelho {} {:?}", d.id, motivo));
            for (x, s) in self.aparelhos.lock().unwrap().iter_mut() { if x.id == d.id { *s = "pausado_manual".into(); } }
            Ok(())
        }
        fn aparelho_retomar(&self, d: &Device) -> Result<(), String> {
            self.anotar(format!("retomar aparelho {}", d.id));
            for (x, s) in self.aparelhos.lock().unwrap().iter_mut() { if x.id == d.id { *s = "ativo".into(); } }
            Ok(())
        }
        fn tela<'a>(&'a self, _d: &'a Device) -> FutResult<'a, String> { Box::pin(async { Ok("iVBORw0KGgo=".to_string()) }) }
        fn logcat<'a>(&'a self, _d: &'a Device, comando: String) -> FutResult<'a, String> {
            Box::pin(async move { self.anotar(comando); Ok("I/EsferaTyping: TYPED 1 OK\nW/EsferaTyping: lento\n".to_string()) })
        }
        fn logs_depois(&self, depois: i32, _limite: u32) -> Vec<AuditLog> { self.logs.lock().unwrap().iter().filter(|l| l.id > depois).cloned().collect() }
        fn ultimo_log(&self) -> i32 { self.logs.lock().unwrap().iter().map(|l| l.id).max().unwrap_or(0) }
        fn registrar_log(&self, empresa: i32, mensagem: &str) {
            let mut l = self.logs.lock().unwrap();
            let id = l.len() as i32 + 1;
            l.push(AuditLog { id, timestamp: String::new(), log_type: "info".into(), source: FONTE_LOG.into(), message: mensagem.into(), company_id: empresa });
        }
        fn auditar(&self, r: &Registro) -> Result<(), String> { self.auditorias.lock().unwrap().push(r.clone()); Ok(()) }
        fn auditoria(&self, _limite: u32) -> Vec<Value> {
            self.auditorias.lock().unwrap().iter().map(|r| json!({ "acao": r.acao, "quem": r.quem, "ok": r.erro.is_none() })).collect()
        }
    }

    pub fn campanha_teste(id: i32, status: &str) -> Campaign {
        Campaign { id, name: format!("C{}", id), greeting: "Olá".into(), message: "Corpo".into(), closing: "SAIR".into(), delay_min: 30, delay_max: 60,
            use_spintax: false, use_ai: false, ai_model: String::new(), ai_provider: String::new(), ai_prompt: String::new(),
            device_ids: vec!["dev-1".into()], return_number: String::new(), status: status.into(), contacts_count: 10, sent_count: 3,
            failed_count: 0, company_id: 1, updated_at: String::new(), pause_reason: None, ai_required: None }
    }

    pub fn aparelho_teste(id: i32) -> Device {
        Device { id, serial: format!("serial-{}", id), name: format!("Celular {}", id), brand: String::new(), model: String::new(), ip: String::new(), port: 0,
            status: "online".into(), battery: 90, company_id: 1, device_number: id, sector: String::new(), esfera_device_id: Some(format!("dev-{}", id)),
            current_adb_address: None, last_seen_utc: None, via_tunnel: false }
    }

    fn item(id: i64, status: &str) -> LiveCadenceItem {
        LiveCadenceItem { item_id: id, processo: 100 + id, situacao: 0, cnpj: String::new(), empresa: String::new(), stage: "15d".into(), phone: String::new(),
            titulos: vec![], signature: String::new(), message: String::new(), status: status.into(), reason: String::new(),
            created_at: String::new(), updated_at: String::new(), sent_at: None }
    }

    pub struct Servidor { pub base: String, pub tokens: Tokens, pub cli: reqwest::Client }

    impl Servidor {
        pub fn ler(&self, caminho: &str) -> reqwest::RequestBuilder {
            self.cli.get(format!("{}{}", self.base, caminho)).bearer_auth(&self.tokens.leitura)
        }
        pub fn escrever(&self, metodo: reqwest::Method, caminho: &str) -> reqwest::RequestBuilder {
            self.cli.request(metodo, format!("{}{}", self.base, caminho)).bearer_auth(&self.tokens.escrita).header("x-esfera-ator", "teste")
        }
    }

    pub async fn subir<M: Motor>(m: Arc<M>) -> Servidor {
        let tokens = Tokens::novos();
        let (addr, _t) = servir(m, tokens.clone(), 0).await.expect("servidor");
        Servidor { base: format!("http://{}", addr), tokens, cli: reqwest::Client::new() }
    }

    fn fake() -> Arc<MotorFake> {
        let m = MotorFake::default();
        *m.campanhas.lock().unwrap() = vec![campanha_teste(22, "running"), campanha_teste(23, "paused")];
        *m.aparelhos.lock().unwrap() = vec![(aparelho_teste(1), "ativo".into()), (aparelho_teste(2), "pausado_vazamento".into())];
        *m.itens.lock().unwrap() = vec![item(1, "pending_approval"), item(2, "approved"), item(3, "sent")];
        Arc::new(m)
    }

    #[tokio::test]
    async fn sem_token_ou_token_errado_recusa() {
        let s = subir(fake()).await;
        let r = s.cli.get(format!("{}/v1/campanhas", s.base)).send().await.unwrap();
        assert_eq!(r.status(), 401);
        let r = s.cli.get(format!("{}/v1/campanhas", s.base)).bearer_auth("x".repeat(64)).send().await.unwrap();
        assert_eq!(r.status(), 401);
    }

    #[tokio::test]
    async fn token_de_leitura_nao_escreve() {
        let m = fake();
        let s = subir(m.clone()).await;
        assert_eq!(s.ler("/v1/campanhas").send().await.unwrap().status(), 200);
        let r = s.cli.post(format!("{}/v1/campanhas/22/pausar", s.base)).bearer_auth(&s.tokens.leitura).send().await.unwrap();
        assert_eq!(r.status(), 403);
        assert!(m.chamadas.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn host_externo_e_navegador_sao_recusados() {
        let s = subir(fake()).await;
        let r = s.ler("/v1/saude").header("host", "evil.example:80").send().await.unwrap();
        assert_eq!(r.status(), 403);
        let r = s.ler("/v1/saude").header("origin", "http://evil.example").send().await.unwrap();
        assert_eq!(r.status(), 403);
        assert_eq!(s.ler("/v1/saude").send().await.unwrap().status(), 200);
    }

    #[tokio::test]
    async fn pausar_e_retomar_campanha_auditam_e_logam() {
        let m = fake();
        let s = subir(m.clone()).await;
        let r = s.escrever(reqwest::Method::POST, "/v1/campanhas/22/pausar").send().await.unwrap();
        assert_eq!(r.status(), 200);
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["depois"]["status"], "paused");
        let r = s.escrever(reqwest::Method::POST, "/v1/campanhas/22/retomar").send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(m.campanha(22).unwrap().status, "running");
        let a = m.auditorias.lock().unwrap().clone();
        assert_eq!(a.len(), 2);
        assert_eq!(a[0].quem, "teste");
        assert_eq!(a[0].antes.as_ref().unwrap()["status"], "running");
        assert_eq!(a[0].depois.as_ref().unwrap()["status"], "paused");
        assert!(m.logs.lock().unwrap().iter().any(|l| l.message.contains("pausar campanha")));
    }

    #[tokio::test]
    async fn retomar_so_campanha_pausada() {
        let m = fake();
        let s = subir(m.clone()).await;
        let r = s.escrever(reqwest::Method::POST, "/v1/campanhas/22/retomar").send().await.unwrap();
        assert_eq!(r.status(), 409);
        assert!(m.chamadas.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn erro_do_motor_vira_400_e_fica_na_auditoria() {
        let m = fake();
        m.campanhas.lock().unwrap()[1].device_ids.clear();
        let s = subir(m.clone()).await;
        let r = s.escrever(reqwest::Method::POST, "/v1/campanhas/23/iniciar").send().await.unwrap();
        assert_eq!(r.status(), 400);
        let v: Value = r.json().await.unwrap();
        assert!(v["erro"].as_str().unwrap().contains("aparelho"));
        assert!(m.auditorias.lock().unwrap()[0].erro.is_some());
    }

    #[tokio::test]
    async fn acoes_perigosas_pedem_confirmar() {
        let m = fake();
        let s = subir(m.clone()).await;
        for (met, cam) in [(reqwest::Method::DELETE, "/v1/campanhas/23"), (reqwest::Method::POST, "/v1/campanhas/22/parar"),
                           (reqwest::Method::POST, "/v1/regua/fila/limpar"), (reqwest::Method::POST, "/v1/campanhas/23/reprocessar-falhas")] {
            assert_eq!(s.escrever(met, cam).send().await.unwrap().status(), 409, "{}", cam);
        }
        assert!(m.chamadas.lock().unwrap().is_empty());
        let r = s.escrever(reqwest::Method::DELETE, "/v1/campanhas/23?confirmar=true").send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert!(m.campanha(23).is_none());
    }

    #[tokio::test]
    async fn botao_so_com_ia_aparece_na_lista_e_se_edita_pela_api() {
        let m = fake();
        let s = subir(m.clone()).await;
        let v: Value = s.ler("/v1/campanhas/22").send().await.unwrap().json().await.unwrap();
        assert_eq!((v["campanha"]["usaIa"].clone(), v["campanha"]["soEnviarComIa"].clone()), (json!(false), json!(false)));
        // Campanha sem IA: ligar o botão não faz sentido e a API explica.
        let r = s.escrever(reqwest::Method::PATCH, "/v1/campanhas/22").json(&json!({ "soEnviarComIa": true })).send().await.unwrap();
        assert_eq!(r.status(), 400);
        assert!(r.text().await.unwrap().contains("Reescrever mensagens com IA"));
        assert_ne!(m.campanha(22).unwrap().ai_required, Some(true));
        m.campanhas.lock().unwrap()[0].use_ai = true;
        for liga in [true, false] {
            let r = s.escrever(reqwest::Method::PATCH, "/v1/campanhas/22").json(&json!({ "soEnviarComIa": liga })).send().await.unwrap();
            assert_eq!(r.status(), 200);
            let v: Value = s.ler("/v1/campanhas").send().await.unwrap().json().await.unwrap();
            assert_eq!(v["campanhas"][0]["soEnviarComIa"], json!(liga));
        }
    }

    #[tokio::test]
    async fn editar_campanha_confere_mensagem_so_quando_muda() {
        let m = fake();
        let s = subir(m.clone()).await;
        let r = s.escrever(reqwest::Method::PATCH, "/v1/campanhas/22").json(&json!({ "aparelhos": ["dev-1", "dev-2"] })).send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert!(m.chamadas.lock().unwrap().last().unwrap().ends_with("conferir=false"));
        let r = s.escrever(reqwest::Method::PATCH, "/v1/campanhas/22").json(&json!({ "intervaloMin": 5 })).send().await.unwrap();
        assert_eq!(r.status(), 400);
        assert_eq!(m.campanha(22).unwrap().delay_min, 30);
        let r = s.escrever(reqwest::Method::PATCH, "/v1/campanhas/22").json(&json!({ "mensagem": "Novo corpo", "intervaloMin": 40, "intervaloMax": 80 })).send().await.unwrap();
        assert_eq!(r.status(), 200);
        let c = m.campanha(22).unwrap();
        assert_eq!((c.message.as_str(), c.delay_min, c.device_ids.len()), ("Novo corpo", 40, 2));
        // Campo desconhecido não passa calado (ex.: tentar mudar status por aqui).
        let r = s.escrever(reqwest::Method::PATCH, "/v1/campanhas/22").json(&json!({ "status": "running" })).send().await.unwrap();
        assert_eq!(r.status(), 400);
    }

    #[tokio::test]
    async fn regua_pausar_retomar_e_envio_real_com_confirmacao() {
        let m = fake();
        { let mut r = m.regua.lock().unwrap(); r.enabled = true; r.dry_run = true; r.device_ids = vec!["dev-1".into()]; }
        let s = subir(m.clone()).await;
        assert_eq!(s.escrever(reqwest::Method::POST, "/v1/regua/pausar").send().await.unwrap().status(), 200);
        assert!(!m.regua_config().enabled);
        assert_eq!(s.escrever(reqwest::Method::POST, "/v1/regua/retomar").send().await.unwrap().status(), 200);
        assert!(m.regua_config().enabled);
        let r = s.escrever(reqwest::Method::PATCH, "/v1/regua/config").json(&json!({ "simulacao": false })).send().await.unwrap();
        assert_eq!(r.status(), 409);
        assert!(m.regua_config().dry_run);
        let r = s.escrever(reqwest::Method::PATCH, "/v1/regua/config?confirmar=true").json(&json!({ "simulacao": false })).send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert!(m.chamadas.lock().unwrap().iter().all(|c| !c.starts_with("regua_salvar") || c.ends_with("api:teste")));
    }

    #[tokio::test]
    async fn regua_limpar_pula_so_pendentes() {
        let m = fake();
        let s = subir(m.clone()).await;
        let r = s.escrever(reqwest::Method::POST, "/v1/regua/fila/limpar?confirmar=true").send().await.unwrap();
        let v: Value = r.json().await.unwrap();
        assert_eq!(v["resultado"], 2);
        let st: Vec<String> = m.itens.lock().unwrap().iter().map(|i| i.status.clone()).collect();
        assert_eq!(st, vec!["skipped", "skipped", "sent"]);
    }

    #[tokio::test]
    async fn aparelho_pausa_e_trava_do_sistema_pede_confirmar() {
        let m = fake();
        let s = subir(m.clone()).await;
        let r = s.escrever(reqwest::Method::POST, "/v1/aparelhos/1/pausar").json(&json!({ "motivo": "conferir chip" })).send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert!(m.chamadas.lock().unwrap()[0].contains("conferir chip"));
        assert_eq!(s.escrever(reqwest::Method::POST, "/v1/aparelhos/1/retomar").send().await.unwrap().status(), 200);
        // Aparelho 2 travado por vazamento de rede: só com confirmar.
        assert_eq!(s.escrever(reqwest::Method::POST, "/v1/aparelhos/2/retomar").send().await.unwrap().status(), 409);
        assert_eq!(s.escrever(reqwest::Method::POST, "/v1/aparelhos/dev-2/retomar?confirmar=true").send().await.unwrap().status(), 200);
    }

    #[tokio::test]
    async fn leituras_de_fila_tela_e_logcat() {
        let m = fake();
        let s = subir(m.clone()).await;
        let v: Value = s.ler("/v1/proximos?limite=2").send().await.unwrap().json().await.unwrap();
        assert_eq!(v["emExecucao"].as_array().unwrap().len(), 1);
        assert_eq!(v["emExecucao"][0]["proximos"].as_array().unwrap().len(), 2);
        let r = s.ler("/v1/aparelhos/1/tela?formato=png").send().await.unwrap();
        assert_eq!(r.headers()["content-type"], "image/png");
        let v: Value = s.ler("/v1/aparelhos/1/logcat?tags=EsferaTyping&filtro=lento").send().await.unwrap().json().await.unwrap();
        assert_eq!(v["linhas"].as_array().unwrap().len(), 1);
        assert_eq!(s.ler("/v1/aparelhos/1/logcat?tags=x;rm%20-rf").send().await.unwrap().status(), 400);
        let v: Value = s.ler("/v1/resumo").send().await.unwrap().json().await.unwrap();
        assert_eq!(v["campanhasAtivas"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn logcat_so_com_etiquetas_seguras() {
        assert_eq!(comando_logcat("", 50).unwrap(), "logcat -d -v time -t 50 -s EsferaTyping:V");
        assert_eq!(comando_logcat("A,B.c", 9999).unwrap(), "logcat -d -v time -t 2000 -s A:V B.c:V");
        assert!(comando_logcat("a b", 10).is_err());
        assert!(comando_logcat("a|sh", 10).is_err());
    }

    #[test]
    fn token_do_arquivo_e_reaproveitado() {
        let dir = std::env::temp_dir().join(format!("esfera_ctl_tok_{}", std::process::id()));
        let caminho = dir.join("control.token");
        let t = carregar_ou_criar_tokens(&caminho);
        gravar_token(&caminho, &t, 1234).unwrap();
        assert_eq!(carregar_ou_criar_tokens(&caminho), t);
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&caminho).unwrap()).unwrap();
        assert_eq!(v["porta"], 1234);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn eventos_ao_vivo_trazem_escrita_e_log() {
        let m = fake();
        let s = subir(m.clone()).await;
        let mut corpo = s.ler("/v1/eventos").send().await.unwrap();
        assert_eq!(corpo.status(), 200);
        let s2 = Servidor { base: s.base.clone(), tokens: s.tokens.clone(), cli: s.cli.clone() };
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            let _ = s2.escrever(reqwest::Method::POST, "/v1/campanhas/22/pausar").send().await;
        });
        let mut texto = String::new();
        let fim = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while !(texto.contains("event: controle") && texto.contains("event: log")) && tokio::time::Instant::now() < fim {
            if let Ok(Ok(Some(b))) = tokio::time::timeout(std::time::Duration::from_secs(2), corpo.chunk()).await {
                texto.push_str(&String::from_utf8_lossy(&b));
            }
        }
        assert!(texto.contains("event: controle"), "{}", texto);
        assert!(texto.contains("event: log"), "{}", texto);
        assert!(texto.contains("pausar campanha"));
    }

    // ---------- Integração: motor REAL (mesmas funções do IPC) sobre banco temporário ----------

    fn motor_real(tag: &str) -> Arc<MotorReal> {
        let path = std::env::temp_dir().join(format!("esfera_controle_{}_{}.db", tag, std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = Arc::new(crate::db::Database::init(path.to_string_lossy().as_ref()).expect("db"));
        db.control_audit_ensure().unwrap();
        let state = crate::commands::AppState {
            db,
            sessions: Arc::new(std::sync::Mutex::new(crate::session::SessionManager::new())),
            hub_client: Arc::new(tokio::sync::Mutex::new(None)),
        };
        Arc::new(MotorReal { state })
    }

    #[tokio::test]
    async fn integracao_motor_real_valida_como_a_tela_e_audita() {
        let m = motor_real("integ");
        let mut c = campanha_teste(0, "draft");
        c.device_ids = vec![];
        let id = m.state.db.create_campaign(&c).unwrap();
        let s = subir(m.clone()).await;

        // Iniciar sem aparelho: a mesma trava do botão da tela.
        let r = s.escrever(reqwest::Method::POST, &format!("/v1/campanhas/{}/iniciar", id)).send().await.unwrap();
        assert_eq!(r.status(), 400);
        let v: Value = r.json().await.unwrap();
        assert!(v["erro"].as_str().unwrap().contains("aparelho"), "{}", v);

        // Intervalo abaixo do mínimo: recusado e nada muda no banco.
        let r = s.escrever(reqwest::Method::PATCH, &format!("/v1/campanhas/{}", id)).json(&json!({ "intervaloMin": 5 })).send().await.unwrap();
        assert_eq!(r.status(), 400);
        assert_eq!(m.campanha(id).unwrap().delay_min, 30);

        // Aparelho de fora da empresa: recusado.
        let r = s.escrever(reqwest::Method::PATCH, &format!("/v1/campanhas/{}", id)).json(&json!({ "aparelhos": ["nao-existe"] })).send().await.unwrap();
        assert_eq!(r.status(), 400);

        // Edição válida e pausa passam pelo motor real.
        let r = s.escrever(reqwest::Method::PATCH, &format!("/v1/campanhas/{}", id)).json(&json!({ "nome": "MARCELA teste" })).send().await.unwrap();
        assert_eq!(r.status(), 200, "{:?}", r.text().await);
        assert_eq!(m.campanha(id).unwrap().name, "MARCELA teste");
        let r = s.escrever(reqwest::Method::POST, &format!("/v1/campanhas/{}/pausar", id)).send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(m.campanha(id).unwrap().status, "paused");

        // Auditoria gravada no banco com antes/depois e quem.
        let v: Value = s.ler("/v1/auditoria?limite=10").send().await.unwrap().json().await.unwrap();
        let a = v["auditoria"].as_array().unwrap();
        assert_eq!(a.len(), 5);
        assert_eq!(a[0]["acao"], "pausar campanha");
        assert_eq!(a[0]["quem"], "teste");
        assert_eq!(a[0]["antes"]["status"], "draft");
        assert_eq!(a[0]["depois"]["status"], "paused");
        assert_eq!(a[4]["ok"], false);

        // Excluir pede confirmar; com confirmar sai da lista.
        assert_eq!(s.escrever(reqwest::Method::DELETE, &format!("/v1/campanhas/{}", id)).send().await.unwrap().status(), 409);
        assert_eq!(s.escrever(reqwest::Method::DELETE, &format!("/v1/campanhas/{}?confirmar=true", id)).send().await.unwrap().status(), 200);
        assert!(m.campanha(id).is_none());
    }

    #[tokio::test]
    async fn integracao_regua_real_mantem_validacao() {
        let m = motor_real("regua");
        let s = subir(m.clone()).await;
        // Modo inválido: a mesma validate_config da tela recusa.
        let r = s.escrever(reqwest::Method::PATCH, "/v1/regua/config").json(&json!({ "modo30d": "turbo" })).send().await.unwrap();
        assert_eq!(r.status(), 400);
        // Envio real sem celular: recusado mesmo confirmado.
        let r = s.escrever(reqwest::Method::PATCH, "/v1/regua/config?confirmar=true").json(&json!({ "ativa": true, "simulacao": false })).send().await.unwrap();
        assert_eq!(r.status(), 400);
        assert!(!m.regua_config().enabled);
        // Limite de atraso do aviso de 30 dias: abaixo de 30 é recusado; válido fica gravado e aparece.
        let r = s.escrever(reqwest::Method::PATCH, "/v1/regua/config").json(&json!({ "maxAtraso30d": 10 })).send().await.unwrap();
        assert_eq!(r.status(), 400);
        let r = s.escrever(reqwest::Method::PATCH, "/v1/regua/config").json(&json!({ "maxAtraso30d": 37 })).send().await.unwrap();
        assert_eq!(r.status(), 200);
        assert_eq!(m.regua_config().max_atraso_30d, 37);
        assert_eq!(foto_regua(&m.regua_config())["maxAtraso30d"], 37);
        assert_eq!(s.escrever(reqwest::Method::POST, "/v1/regua/retomar").send().await.unwrap().status(), 200);
        assert!(m.regua_config().enabled && m.regua_config().dry_run);
        assert_eq!(s.escrever(reqwest::Method::POST, "/v1/regua/pausar").send().await.unwrap().status(), 200);
        assert!(!m.regua_config().enabled);
        assert_eq!(m.regua_config().updated_by, "api:teste");
    }
}
