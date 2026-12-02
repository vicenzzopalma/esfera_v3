use crate::db::{Database, Device};
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use tauri::{AppHandle, Emitter};

pub(crate) const GBOARD: &str = "com.google.android.inputmethod.latin";
pub(crate) const SCHEMA: &str = include_str!("typing_quality.sql");
static APP: std::sync::OnceLock<AppHandle> = std::sync::OnceLock::new();

pub(crate) fn set_app_handle(app: AppHandle) {
    let _ = APP.set(app);
}

pub(crate) fn notify(device: &Device, reason: &str) {
    if let Some(app) = APP.get() {
        let _ = app.emit("typing-quality-alert", serde_json::json!({
            "companyId": device.company_id,
            "deviceName": device.name,
            "reason": reason,
        }));
    }
}

pub(crate) fn device_key(device: &Device) -> String {
    match device.esfera_device_id.as_deref().filter(|id| !id.trim().is_empty()) {
        Some(id) => format!("{}:hardware:{}", device.company_id, id),
        None => format!("{}:registro:{}:{}", device.company_id, device.id, device.serial),
    }
}

pub(crate) struct TypingOperation<'a> {
    pub db: &'a Database,
    pub key: String,
    pub device: &'a Device,
}

fn field<'a>(details: &'a str, name: &str) -> Option<&'a str> {
    details.split_ascii_whitespace().find_map(|word| {
        let (key, value) = word.split_once('=')?;
        (key == name).then_some(value)
    })
}

pub(crate) fn verified_calibration(details: &str) -> bool {
    field(details, "ime") == Some(GBOARD) && field(details, "digitos") == Some("true")
}

impl Database {
    pub(crate) fn begin_typing_event(&self, key: &str, id: &str, stage: &str) -> rusqlite::Result<()> {
        self.pooled_conn()?.execute(
            "INSERT INTO ESF_TypingEvent (DeviceKey, OperationId, Stage, Outcome)
             VALUES (?1, ?2, ?3, 'START')
             ON CONFLICT(DeviceKey, OperationId) DO NOTHING",
            params![key, id, stage],
        )?;
        Ok(())
    }

    /// Só a falta de capacidade (teclado/agente) bloqueia o aparelho. A pausa por digitação instável
    /// foi retirada a pedido do dono (02/12): o aparelho segue online e enviando; a trava do número
    /// (conversa provada antes de digitar/enviar) continua em cada envio.
    pub(crate) fn typing_block_reason(&self, key: &str) -> rusqlite::Result<Option<String>> {
        self.pooled_conn()?.query_row(
            "SELECT CapabilityIssue FROM ESF_TypingHealth WHERE DeviceKey = ?1",
            [key], |row| row.get::<_, Option<String>>(0),
        ).optional().map(Option::flatten)
    }

    pub(crate) fn typing_instability(&self, key: &str) -> rusqlite::Result<Option<String>> {
        self.pooled_conn()?.query_row(
            "SELECT Instability FROM ESF_TypingHealth WHERE DeviceKey = ?1",
            [key], |row| row.get::<_, Option<String>>(0),
        ).optional().map(Option::flatten)
    }

    pub(crate) fn set_typing_capability(&self, key: &str, issue: Option<&str>) -> rusqlite::Result<bool> {
        let changed = self.pooled_conn()?.execute(
            "INSERT INTO ESF_TypingHealth (DeviceKey, CapabilityIssue) VALUES (?1, ?2)
             ON CONFLICT(DeviceKey) DO UPDATE SET CapabilityIssue = excluded.CapabilityIssue
             WHERE CapabilityIssue IS NOT excluded.CapabilityIssue",
            params![key, issue],
        )?;
        Ok(changed != 0)
    }

    pub(crate) fn mark_typing_calibrated(&self, key: &str) -> rusqlite::Result<()> {
        self.pooled_conn()?.execute(
            "UPDATE ESF_TypingHealth SET Instability = NULL, CalibrationEvent = COALESCE((
                SELECT MAX(EventId) FROM ESF_TypingEvent WHERE DeviceKey = ?1
             ), 0) WHERE DeviceKey = ?1",
            [key],
        )?;
        Ok(())
    }

    pub(crate) fn record_typing_event(
        &self, key: &str, id: &str, stage: &str, outcome: &str, details: &str,
    ) -> rusqlite::Result<Option<String>> {
        let number = |name| field(details, name).and_then(|v| v.parse::<u32>().ok());
        let ime = field(details, "ime").filter(|value| {
            value.len() <= 128 && value.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_'))
        });
        let cleanup = field(details, "campo").filter(|value| {
            matches!(*value, "vazio" | "sem_campo" | "limpeza_nao_confirmada")
        });
        let mut connection = self.pooled_conn()?;
        let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let _ = tx.execute("ALTER TABLE ESF_TypingEvent ADD COLUMN Detail TEXT", []);  // diagnóstico (30/11)
        let detail: Option<String> = (!details.trim().is_empty()).then(|| details.chars().take(300).collect());
        let added = tx.execute(
            "INSERT INTO ESF_TypingEvent
             (DeviceKey, OperationId, Stage, Outcome, Ime, Cleanup, Graphemes, Touches, Corrections, Fallbacks, Invalidations, Detail)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)
             ON CONFLICT(DeviceKey, OperationId) DO UPDATE SET
                RecordedAt = excluded.RecordedAt, Outcome = excluded.Outcome, Ime = excluded.Ime,
                Cleanup = excluded.Cleanup, Graphemes = excluded.Graphemes, Touches = excluded.Touches,
                Corrections = excluded.Corrections, Fallbacks = excluded.Fallbacks,
                Invalidations = excluded.Invalidations, Detail = excluded.Detail
             WHERE ESF_TypingEvent.Outcome = 'START'",
            params![key, id, stage, outcome, ime, cleanup, number("grafemas"), number("toques"),
                number("correcoes"), number("fallbacks"), number("invalidacoes"), detail],
        )?;
        if added != 0 {
            tx.execute("INSERT OR IGNORE INTO ESF_TypingHealth (DeviceKey) VALUES (?1)", [key])?;
        }
        tx.commit()?;
        // Sem pausa automática do aparelho por falhas de digitação (dono, 02/12): a falha fica
        // registrada e o número vai para outro aparelho pela regra de reenvio do disparo.
        Ok(None)
    }
}

#[cfg(test)]
mod trava_conversa_tests {
    use crate::db::Database;

    fn temp_db(tag: &str) -> Database {
        let path = std::env::temp_dir().join(format!("esfera_trava_conversa_{}_{}.db", tag, std::process::id()));
        let _ = std::fs::remove_file(&path);
        Database::init(path.to_string_lossy().as_ref()).expect("db")
    }

    /// Dono, 02/12: falhas de digitação (busca, composição) e conversas erradas não pausam mais o
    /// aparelho; o detalhe continua gravado para diagnóstico.
    #[test]
    fn falhas_de_digitacao_nao_pausam_o_aparelho() {
        let db = temp_db("sem_pausa");
        let key = "1:hardware:ESF-SEMPAUSA";
        for (i, (stage, outcome)) in [("search", "FAIL"), ("search", "FAIL"), ("compose", "FAIL"), ("compose", "FAIL"),
            ("chat", "FAIL"), ("chat", "FAIL"), ("chat", "NOCHAT"), ("chat", "NOCHAT"), ("chat", "NOCHAT")].iter().enumerate() {
            assert_eq!(db.record_typing_event(key, &format!("e{}", i), stage, outcome, "tela=w4b/HomeActivity").unwrap(), None);
        }
        assert!(db.typing_block_reason(key).unwrap().is_none());
        assert!(db.typing_instability(key).unwrap().is_none());
        let detalhe: Option<String> = db.pooled_conn().unwrap().query_row(
            "SELECT Detail FROM ESF_TypingEvent WHERE OperationId='e0'", [], |r| r.get(0)).unwrap();
        assert!(detalhe.unwrap().contains("HomeActivity"));
    }

    /// A marca antiga de instabilidade (aparelhos 11 e 12) some ao abrir o banco; a falta de
    /// capacidade do teclado continua bloqueando.
    #[test]
    fn marca_antiga_some_e_capacidade_continua_bloqueando() {
        let path = std::env::temp_dir().join(format!("esfera_trava_conversa_antiga_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let key = "1:hardware:ESF-ANTIGA";
        {
            let db = Database::init(path.to_string_lossy().as_ref()).expect("db");
            db.pooled_conn().unwrap().execute(
                "INSERT INTO ESF_TypingHealth (DeviceKey, Instability) VALUES (?1, 'duas falhas consecutivas')", [key]).unwrap();
        }
        let db = Database::init(path.to_string_lossy().as_ref()).expect("db");
        assert!(db.typing_instability(key).unwrap().is_none());
        assert!(db.typing_block_reason(key).unwrap().is_none());
        db.set_typing_capability(key, Some("teclado ausente")).unwrap();
        assert_eq!(db.typing_block_reason(key).unwrap().as_deref(), Some("teclado ausente"));
    }
}
