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

    pub(crate) fn typing_block_reason(&self, key: &str) -> rusqlite::Result<Option<String>> {
        self.pooled_conn()?.query_row(
            "SELECT CASE WHEN Instability IS NOT NULL AND CapabilityIssue IS NOT NULL
                    THEN 'pausado: digitação instável (' || Instability || '); ' || CapabilityIssue
                    WHEN Instability IS NOT NULL THEN 'pausado: digitação instável (' || Instability || ')'
                    ELSE CapabilityIssue END
             FROM ESF_TypingHealth WHERE DeviceKey = ?1",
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
        let mut paused = None;
        if added != 0 {
            tx.execute("INSERT OR IGNORE INTO ESF_TypingHealth (DeviceKey) VALUES (?1)", [key])?;
            let instability = tx.query_row(
                include_str!("typing_quality_threshold.sql"), params![key, stage],
                |row| row.get::<_, Option<String>>(0),
            )?;
            if let Some(instability) = instability {
                let changed = tx.execute(
                    "UPDATE ESF_TypingHealth SET Instability = ?2 WHERE DeviceKey = ?1 AND Instability IS NULL",
                    params![key, instability],
                )?;
                if changed != 0 {
                    paused = Some(format!("pausado: digitação instável ({})", instability));
                }
            }
        }
        tx.commit()?;
        Ok(paused)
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

    /// Ap3, 30/11: "sem conversa na tela" não é conversa errada; só 3 seguidas pausam, e o detalhe fica gravado.
    #[test]
    fn sem_conversa_pausa_so_na_terceira_e_grava_o_detalhe() {
        let db = temp_db("nochat");
        let key = "1:hardware:ESF-NOCHAT";
        assert_eq!(db.record_typing_event(key, "n1", "chat", "NOCHAT", "momento=antes_de_enviar cabecalho=- tela=w4b/HomeActivity").unwrap(), None);
        assert_eq!(db.record_typing_event(key, "n2", "chat", "NOCHAT", "").unwrap(), None);
        assert!(db.typing_block_reason(key).unwrap().is_none(), "duas sem conversa não pausam mais");
        let pausa = db.record_typing_event(key, "n3", "chat", "NOCHAT", "").unwrap().expect("terceira pausa");
        assert!(pausa.contains("sem a conversa aberta"), "{}", pausa);
        let detalhe: Option<String> = db.pooled_conn().unwrap().query_row(
            "SELECT Detail FROM ESF_TypingEvent WHERE OperationId='n1'", [], |r| r.get(0)).unwrap();
        assert!(detalhe.unwrap().contains("HomeActivity"));
    }

    #[test]
    fn sem_conversa_no_meio_nao_completa_duas_erradas() {
        let db = temp_db("misto");
        let key = "1:hardware:ESF-MISTO";
        db.record_typing_event(key, "m1", "chat", "FAIL", "").unwrap();
        db.record_typing_event(key, "m2", "chat", "NOCHAT", "").unwrap();
        assert!(db.typing_block_reason(key).unwrap().is_none());
        db.record_typing_event(key, "m3", "chat", "FAIL", "").unwrap();
        assert!(db.typing_block_reason(key).unwrap().is_none());
        assert!(db.record_typing_event(key, "m4", "chat", "FAIL", "").unwrap().is_some());
    }

    /// Duas conversas erradas seguidas pausam o aparelho; uma certa no meio zera a sequência.
    #[test]
    fn duas_conversas_erradas_seguidas_pausam_o_aparelho() {
        let db = temp_db("pausa");
        let key = "1:hardware:ESF-TESTE";
        assert_eq!(db.record_typing_event(key, "c1", "chat", "FAIL", "").unwrap(), None);
        assert_eq!(db.record_typing_event(key, "c2", "chat", "OK", "").unwrap(), None);
        assert_eq!(db.record_typing_event(key, "c3", "chat", "FAIL", "").unwrap(), None);
        assert!(db.typing_block_reason(key).unwrap().is_none());
        let paused = db.record_typing_event(key, "c4", "chat", "FAIL", "").unwrap().expect("pausa");
        assert!(paused.contains("duas conversas erradas seguidas"), "{}", paused);
        assert!(db.typing_block_reason(key).unwrap().unwrap().contains("conversas erradas"));
        // Outro aparelho segue livre.
        assert!(db.typing_block_reason("1:hardware:ESF-OUTRO").unwrap().is_none());
    }
}
