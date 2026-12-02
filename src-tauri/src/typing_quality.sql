CREATE TABLE IF NOT EXISTS ESF_TypingHealth (
    DeviceKey TEXT PRIMARY KEY,
    CapabilityIssue TEXT,
    Instability TEXT,
    CalibrationEvent INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS ESF_TypingEvent (
    EventId INTEGER PRIMARY KEY AUTOINCREMENT,
    DeviceKey TEXT NOT NULL,
    OperationId TEXT NOT NULL,
    RecordedAt INTEGER NOT NULL DEFAULT (strftime('%s','now')),
    Stage TEXT NOT NULL,
    Outcome TEXT NOT NULL,
    Ime TEXT,
    Cleanup TEXT,
    Graphemes INTEGER,
    Touches INTEGER,
    Corrections INTEGER,
    Fallbacks INTEGER,
    Invalidations INTEGER,
    UNIQUE(DeviceKey, OperationId)
);

CREATE INDEX IF NOT EXISTS idx_typing_event_device ON ESF_TypingEvent(DeviceKey, EventId DESC);

-- Dono 02/12: a pausa por digitação instável saiu; limpa a marca antiga (aparelhos 11 e 12).
UPDATE ESF_TypingHealth SET Instability = NULL WHERE Instability IS NOT NULL;
