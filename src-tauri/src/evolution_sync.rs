// Evolution do disparo (hub da VPS) -> Esfera.
//
// A cada minuto publica no hub a lista de quem o Esfera disparou e guarda as mensagens novas desses
// contatos (linha do tempo da Central e "WhatsApp retorno"). Nada daqui fala com o Konfiansa: o
// registro do histórico no processo é feito por uma pessoa (dono, 17/12/2026).
use std::sync::Arc;
use std::time::Duration;

use serde::Deserialize;

use crate::db::{Database, WaMessageRow};

const POLL_SECS: u64 = 60;

/// Número real da conversa: `remoteJidAlt` quando ela está por LID.
pub fn phone_of(jid: &str, alt: &str) -> Option<String> {
    let pick = if alt.ends_with("@s.whatsapp.net") { alt } else if jid.ends_with("@s.whatsapp.net") { jid } else { return None };
    let digits: String = pick.split('@').next().unwrap_or("").chars().filter(|c| c.is_ascii_digit()).collect();
    (digits.len() >= 10).then_some(digits)
}

/// Caractere da página 1252 (Latin-1 do Windows).
pub fn cabe_no_latin1(c: char) -> bool {
    let n = c as u32;
    (0x20..=0x7E).contains(&n) || c == '\t' || (0xA0..=0xFF).contains(&n)
        || "€‚ƒ„…†‡ˆ‰Š‹ŒŽ‘’“”•–—˜™š›œžŸ".contains(c)
}

/// Texto simples, sem emoji nem símbolos fora do Latin-1.
pub fn sem_emoji(s: &str) -> String {
    // Pontuação tipográfica (comum em texto de IA) vira a equivalente simples, que o campo aceita.
    let s: String = s.chars().map(|c| match c {
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{00A0}' | '\u{2007}' | '\u{202F}' | '\u{2009}' => ' ',
        '\u{201C}' | '\u{201D}' | '\u{201E}' => '"',
        '\u{2018}' | '\u{2019}' | '\u{201A}' => '\'',
        '\u{2026}' => '.',
        other => other,
    }).collect();
    let limpo: String = s.chars().filter(|c| *c == '\n' || cabe_no_latin1(*c)).collect();
    limpo.lines().map(|l| l.trim_end()).collect::<Vec<_>>().join("\n")
}

pub fn fmt_phone(raw: &str) -> String {
    let d: String = raw.chars().filter(|c| c.is_ascii_digit()).collect();
    let d = if (d.len() == 12 || d.len() == 13) && d.starts_with("55") { d[2..].to_string() } else { d };
    // O WhatsApp guarda celular antigo sem o 9 (47 9683-4632): mostra como se disca (47) 99683-4632.
    let d = if d.len() == 10 && matches!(d.as_bytes()[2], b'6'..=b'9') { format!("{}9{}", &d[..2], &d[2..]) } else { d };
    match d.len() {
        11 => format!("({}) {}-{}", &d[..2], &d[2..7], &d[7..]),
        10 => format!("({}) {}-{}", &d[..2], &d[2..6], &d[6..]),
        _ => d,
    }
}

// ------------------------------------------------------------------
// Serviço em segundo plano
// ------------------------------------------------------------------

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct HubMessage {
    id: String,
    ts: i64,
    jid: String,
    #[serde(default)]
    alt: String,
    from_me: bool,
    #[serde(default)]
    push_name: String,
    #[serde(default)]
    text: String,
    #[serde(default)]
    owner: String,
}

#[derive(Debug, Deserialize)]
struct HubPage {
    pages: u64,
    messages: Vec<HubMessage>,
}

async fn fetch_messages(since: i64, until: i64) -> Result<Vec<HubMessage>, String> {
    let cfg = crate::config::load_config();
    if cfg.hub_token.trim().is_empty() { return Err("Token do hub não configurado.".into()); }
    let addr: std::net::SocketAddr = cfg.hub_address.trim().parse().map_err(|_| "Endereço do hub deve ser IP:porta.".to_string())?;
    let client = crate::hub_client::client_vps(Duration::from_secs(30))?;
    let mut out = Vec::new();
    let mut page = 1u64;
    loop {
        let url = format!("https://{}:8443/api/desktop/evolution/messages?since={}&until={}&page={}", addr.ip(), since, until, page);
        let resp = client.get(&url).bearer_auth(cfg.hub_token.trim()).send().await.map_err(|e| format!("hub: {}", e))?;
        if !resp.status().is_success() { return Err(format!("hub respondeu HTTP {}", resp.status())); }
        let body: HubPage = resp.json().await.map_err(|e| format!("resposta do hub: {}", e))?;
        out.extend(body.messages);
        if page >= body.pages || page >= 50 { break; }
        page += 1;
    }
    Ok(out)
}

/// Lê no hub as mensagens novas da Evolution e guarda as dos contatos disparados.
async fn sync_messages(db: &Arc<Database>, now: i64) -> Result<(), String> {
    let cursor = db.evo_cursor().unwrap_or(now - 600);
    // Sobreposição de 5 min: mensagem que chegou atrasada não se perde (a repetida é ignorada).
    let since = (cursor - 300).max(now - 6 * 86_400);
    let msgs = fetch_messages(since, now).await?;
    let dispatched = db.dispatched_contacts()?;
    let rows: Vec<WaMessageRow> = msgs.into_iter().filter_map(|m| {
        let phone = phone_of(&m.jid, &m.alt)?;
        let key = Database::opt_out_key(&phone);
        let c = dispatched.get(&key)?;
        // Só a conversa a partir do disparo (com folga para o relógio).
        (m.ts >= c.first_sent_ts - 300).then(|| WaMessageRow {
            msg_id: m.id, ts: m.ts, phone_key: key, phone, from_me: m.from_me,
            push_name: m.push_name, text: m.text, campaign_id: c.campaign_id, owner: m.owner,
        })
    }).collect();
    let novas = db.store_wa_messages(&rows)?;
    db.set_evo_cursor(now)?;
    if novas > 0 { println!("[EVOLUTION] {} mensagens novas de devedores disparados.", novas); }
    Ok(())
}

/// Telefones disparados, só dígitos com 55, sem repetição e ordenados (a lista que o robô usa).
pub fn dispatched_phone_list<'a>(phones: impl Iterator<Item = &'a str>) -> Vec<String> {
    let mut out: Vec<String> = phones.filter_map(|p| {
        let d: String = p.chars().filter(|c| c.is_ascii_digit()).collect();
        let d = if (10..=11).contains(&d.len()) { format!("55{}", d) } else { d };
        ((12..=13).contains(&d.len()) && d.starts_with("55")).then_some(d)
    }).collect();
    out.sort();
    out.dedup();
    out
}

/// A impressão inclui a lista antiga, a seleção das campanhas e os vínculos; renova a cada minuto.
static DEVEDORES_PUBLICADOS: std::sync::Mutex<(u64, i64)> = std::sync::Mutex::new((0, 0));

/// Publica no hub a lista de quem o Esfera disparou. O robô da VPS só repassa à negociadora
/// respostas desses números: contato normal do celular de disparo nunca vai para ela.
async fn publish_dispatched(db: &Arc<Database>) {
    let db2 = db.clone();
    let Ok(Ok((snapshot, selection))) = tokio::task::spawn_blocking(move || {
        let mut snapshot = db2.veritas_dispatch_snapshot()?;
        let contacts = db2.dispatched_contacts()?;
        snapshot.telefones = dispatched_phone_list(contacts.values().map(|c| c.phone.as_str()));
        let selection: Vec<_> = snapshot.empresas.iter().flat_map(|id| db2.get_campaigns(*id))
            .map(|c| (c.company_id,c.id,c.return_number,c.device_ids,c.status)).collect();
        Ok::<_,String>((snapshot,selection))
    }).await else { return };
    let impressao = {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        let Ok(bytes) = serde_json::to_vec(&(&snapshot.empresas,&snapshot.telefones,&snapshot.vinculos,&selection)) else { return };
        bytes.hash(&mut h);
        h.finish()
    };
    let agora = chrono::Utc::now().timestamp();
    if DEVEDORES_PUBLICADOS.lock().map(|s| s.0 == impressao && agora - s.1 < 60).unwrap_or(false) {
        return;
    }
    let cfg = crate::config::load_config();
    if cfg.hub_token.trim().is_empty() { return; }
    let Ok(addr) = cfg.hub_address.trim().parse::<std::net::SocketAddr>() else { return };
    let Ok(client) = crate::hub_client::client_vps(Duration::from_secs(30)) else { return };
    let url = format!("https://{}:8443/api/desktop/evolution/devedores", addr.ip());
    match client.post(&url).bearer_auth(cfg.hub_token.trim()).json(&snapshot).send().await {
        Ok(r) if r.status().is_success() => {
            if let Ok(mut s) = DEVEDORES_PUBLICADOS.lock() { *s = (impressao, agora); }
        }
        Ok(r) => {
            let status = r.status();
            let erro = r.json::<serde_json::Value>().await.ok()
                .and_then(|body| body.get("erro").and_then(|v| v.as_str()).map(|v| v.chars().take(200).collect::<String>()))
                .unwrap_or_default();
            eprintln!("[DEVEDORES] hub respondeu HTTP {} ao publicar a lista. Erro: {}", status, erro);
        }
        Err(_) => eprintln!("[DEVEDORES] Falha de comunicação ao publicar autorizações de retorno."),
    }
}

pub fn start(db: Arc<Database>) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(Duration::from_secs(20)).await;
        loop {
            publish_dispatched(&db).await;
            // Sem token não há hub para ler.
            if !crate::config::load_config().hub_token.trim().is_empty() {
                if let Err(e) = sync_messages(&db, chrono::Utc::now().timestamp()).await { eprintln!("[EVOLUTION] {}", e); }
            }
            tokio::time::sleep(Duration::from_secs(POLL_SECS)).await;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lista_de_disparados_so_digitos_com_55_sem_repetir() {
        let l = dispatched_phone_list(["(47) 99627-1722", "5547996271722", "4733054406", "123", "lid:999"].into_iter());
        assert_eq!(l, vec!["554733054406".to_string(), "5547996271722".to_string()]);
    }

    #[test]
    fn pontuacao_da_ia_vira_simples() {
        assert_eq!(sem_emoji("(47)\u{a0}99683\u{2011}4632 \u{201c}ok\u{201d}"), "(47) 99683-4632 \"ok\"");
    }

    #[test]
    fn numero_real_da_conversa_por_lid() {
        assert_eq!(phone_of("171979701268517@lid", "5511991703561@s.whatsapp.net").as_deref(), Some("5511991703561"));
        assert_eq!(phone_of("5511991703561@s.whatsapp.net", "").as_deref(), Some("5511991703561"));
        assert_eq!(phone_of("171979701268517@lid", ""), None);
        assert_eq!(phone_of("120363@g.us", ""), None);
    }

    #[test]
    fn telefone_como_se_disca_e_texto_sem_emoji() {
        assert_eq!(fmt_phone("554796834632"), "(47) 99683-4632");
        assert_eq!(fmt_phone("554733054406"), "(47) 3305-4406");
        assert_eq!(sem_emoji("Pago \u{23F0}amanhã\u{200E} às 10h"), "Pago amanhã às 10h");
        assert!(cabe_no_latin1('€') && cabe_no_latin1('ç') && !cabe_no_latin1('\u{23F0}'));
    }
}
