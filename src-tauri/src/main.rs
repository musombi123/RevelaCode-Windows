#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use chrono::{SecondsFormat, Utc};
use rand::{rngs::OsRng, RngCore};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use tauri::{Manager, State};

struct WorkspaceDb(Mutex<Connection>);

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceRecord {
    scope: String,
    key: String,
    value: Value,
    updated_at: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DesktopHealth {
    product: &'static str,
    version: &'static str,
    local_database_ready: bool,
}

fn validate_scope(scope: &str) -> Result<(), String> {
    let valid_prefix = scope.starts_with("user:") || scope.starts_with("guest:");
    if !valid_prefix || scope.trim().len() > 160 {
        return Err("Workspace scope must be a bounded user: or guest: scope.".into());
    }
    Ok(())
}

fn validate_key(key: &str) -> Result<(), String> {
    if key.trim().is_empty() || key.len() > 200 {
        return Err("Workspace key must contain 1-200 characters.".into());
    }
    Ok(())
}

fn contains_sensitive_key(value: &Value, depth: usize) -> bool {
    if depth > 12 {
        return true;
    }
    match value {
        Value::Object(map) => map.iter().any(|(key, child)| {
            let normalized = key.to_ascii_lowercase().replace("_", "").replace("-", "");
            let sensitive = [
                "password", "passwd", "token", "refreshtoken", "accesstoken",
                "secret", "apikey", "authorization", "credential", "privatekey",
                "otp", "pin", "cardnumber", "cvv",
            ]
            .iter()
            .any(|needle| normalized.contains(needle));
            sensitive || contains_sensitive_key(child, depth + 1)
        }),
        Value::Array(items) => items.iter().any(|item| contains_sensitive_key(item, depth + 1)),
        _ => false,
    }
}


fn desktop_db_key() -> Result<String, Box<dyn std::error::Error>> {
    let entry = keyring::Entry::new("co.ke.revelacode.desktop", "offline-sqlcipher-key-v1")?;
    match entry.get_password() {
        Ok(value) if value.len() == 64 && value.chars().all(|c| c.is_ascii_hexdigit()) => Ok(value),
        Ok(_) => Err("Stored SQLCipher key has an invalid format".into()),
        Err(keyring::Error::NoEntry) => {
            let mut bytes = [0u8; 32];
            OsRng.fill_bytes(&mut bytes);
            let value = hex::encode(bytes);
            entry.set_password(&value)?;
            Ok(value)
        }
        Err(error) => Err(Box::new(error)),
    }
}

fn create_offline_schema(connection: &Connection) -> Result<(), rusqlite::Error> {
    connection.execute_batch(
        "
        PRAGMA journal_mode=WAL;
        PRAGMA foreign_keys=ON;
        PRAGMA busy_timeout=5000;
        CREATE TABLE IF NOT EXISTS workspace_records (
            scope TEXT NOT NULL, record_key TEXT NOT NULL, value_json TEXT NOT NULL,
            updated_at TEXT NOT NULL, PRIMARY KEY(scope,record_key)
        );
        CREATE INDEX IF NOT EXISTS idx_workspace_records_scope_updated
            ON workspace_records(scope,updated_at DESC);
        CREATE TABLE IF NOT EXISTS workspace_schema(version INTEGER NOT NULL);
        INSERT INTO workspace_schema(version)
            SELECT 2 WHERE NOT EXISTS (SELECT 1 FROM workspace_schema);
        CREATE TABLE IF NOT EXISTS users(scope TEXT NOT NULL, record_id TEXT NOT NULL, payload_json TEXT NOT NULL, version INTEGER NOT NULL, updated_at TEXT NOT NULL, device_id TEXT NOT NULL, PRIMARY KEY(scope,record_id));
        CREATE TABLE IF NOT EXISTS students(scope TEXT NOT NULL, record_id TEXT NOT NULL, payload_json TEXT NOT NULL, version INTEGER NOT NULL, updated_at TEXT NOT NULL, device_id TEXT NOT NULL, PRIMARY KEY(scope,record_id));
        CREATE TABLE IF NOT EXISTS crops(scope TEXT NOT NULL, record_id TEXT NOT NULL, payload_json TEXT NOT NULL, version INTEGER NOT NULL, updated_at TEXT NOT NULL, device_id TEXT NOT NULL, PRIMARY KEY(scope,record_id));
        CREATE TABLE IF NOT EXISTS records(scope TEXT NOT NULL, record_id TEXT NOT NULL, payload_json TEXT NOT NULL, version INTEGER NOT NULL, updated_at TEXT NOT NULL, device_id TEXT NOT NULL, PRIMARY KEY(scope,record_id));
        CREATE TABLE IF NOT EXISTS fees(scope TEXT NOT NULL, event_id TEXT NOT NULL, record_id TEXT, payload_json TEXT NOT NULL, created_at TEXT NOT NULL, device_id TEXT NOT NULL, PRIMARY KEY(scope,event_id));
        CREATE TABLE IF NOT EXISTS inventory(scope TEXT NOT NULL, event_id TEXT NOT NULL, record_id TEXT, payload_json TEXT NOT NULL, created_at TEXT NOT NULL, device_id TEXT NOT NULL, PRIMARY KEY(scope,event_id));
        CREATE TABLE IF NOT EXISTS transactions(scope TEXT NOT NULL, event_id TEXT NOT NULL, record_id TEXT, payload_json TEXT NOT NULL, created_at TEXT NOT NULL, device_id TEXT NOT NULL, PRIMARY KEY(scope,event_id));
        CREATE INDEX IF NOT EXISTS idx_students_scope_updated ON students(scope,updated_at);
        CREATE INDEX IF NOT EXISTS idx_crops_scope_updated ON crops(scope,updated_at);
        CREATE INDEX IF NOT EXISTS idx_fees_scope_created ON fees(scope,created_at);
        CREATE INDEX IF NOT EXISTS idx_inventory_scope_created ON inventory(scope,created_at);
        CREATE INDEX IF NOT EXISTS idx_transactions_scope_created ON transactions(scope,created_at);
        CREATE TABLE IF NOT EXISTS sync_queue(event_id TEXT PRIMARY KEY, scope TEXT NOT NULL, module TEXT NOT NULL, entity TEXT NOT NULL, operation TEXT NOT NULL, record_id TEXT, business_id TEXT, device_id TEXT NOT NULL, version INTEGER NOT NULL, updated_at TEXT NOT NULL, payload_json TEXT NOT NULL, status TEXT NOT NULL DEFAULT 'pending', attempts INTEGER NOT NULL DEFAULT 0, last_error TEXT, created_at TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS idx_sync_queue_scope_status_created ON sync_queue(scope,status,created_at);
        CREATE TABLE IF NOT EXISTS record_history(id INTEGER PRIMARY KEY AUTOINCREMENT, scope TEXT NOT NULL, module TEXT NOT NULL, entity TEXT NOT NULL, record_id TEXT NOT NULL, payload_json TEXT NOT NULL, version INTEGER NOT NULL, archived_at TEXT NOT NULL);
        CREATE INDEX IF NOT EXISTS idx_record_history_scope_entity_record ON record_history(scope,entity,record_id);
        CREATE TABLE IF NOT EXISTS offline_kv(store_name TEXT NOT NULL, row_key TEXT NOT NULL, value_json TEXT NOT NULL, updated_at TEXT NOT NULL, PRIMARY KEY(store_name,row_key));
        CREATE TABLE IF NOT EXISTS secure_session(entry_key TEXT PRIMARY KEY, value_text TEXT NOT NULL, updated_at TEXT NOT NULL);
        "
    )?;
    // Forward-compatible schema migration for an existing encrypted database.
    let mut columns = connection.prepare("PRAGMA table_info(sync_queue)")?;
    let rows = columns.query_map([], |row| row.get::<_, String>(1))?;
    let mut has_business_id = false;
    for column in rows {
        if column? == "business_id" {
            has_business_id = true;
            break;
        }
    }
    drop(columns);
    if !has_business_id {
        connection.execute("ALTER TABLE sync_queue ADD COLUMN business_id TEXT", [])?;
    }
    Ok(())
}

fn migrate_legacy_workspace(legacy_path: &Path, secure: &mut Connection) -> Result<(), String> {
    if !legacy_path.exists() { return Ok(()); }
    let legacy = Connection::open(legacy_path).map_err(|e| format!("Could not open previous local workspace: {e}"))?;
    let exists: bool = legacy.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='workspace_records')",
        [], |row| row.get(0)
    ).map_err(|e| format!("Could not inspect previous local workspace: {e}"))?;
    let mut rows: Vec<(String,String,String,String)> = Vec::new();
    if exists {
        let mut stmt = legacy.prepare("SELECT scope,record_key,value_json,updated_at FROM workspace_records")
            .map_err(|e| format!("Could not read previous local workspace: {e}"))?;
        let mapped = stmt.query_map([], |row| Ok((row.get(0)?,row.get(1)?,row.get(2)?,row.get(3)?)))
            .map_err(|e| format!("Could not enumerate previous local records: {e}"))?;
        for row in mapped { rows.push(row.map_err(|e| e.to_string())?); }
    }
    drop(legacy);
    let tx = secure.transaction().map_err(|e| e.to_string())?;
    for (scope,key,value,updated) in rows {
        tx.execute(
            "INSERT INTO workspace_records(scope,record_key,value_json,updated_at) VALUES (?1,?2,?3,?4)
             ON CONFLICT(scope,record_key) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at
             WHERE excluded.updated_at > workspace_records.updated_at",
            params![scope,key,value,updated]
        ).map_err(|e| format!("Could not migrate a local workspace row: {e}"))?;
    }
    tx.commit().map_err(|e| e.to_string())?;
    fs::remove_file(legacy_path).map_err(|e| format!("Secure copy completed, but old plaintext database could not be removed: {e}"))?;
    for suffix in ["-wal","-shm"] {
        let sidecar = PathBuf::from(format!("{}{}", legacy_path.display(),suffix));
        if sidecar.exists() { fs::remove_file(sidecar).map_err(|e| e.to_string())?; }
    }
    Ok(())
}

fn open_workspace_database(path: &Path, legacy_path: &Path) -> Result<Connection, String> {
    let key = desktop_db_key().map_err(|e| format!("OS key storage unavailable: {e}"))?;
    let mut connection = Connection::open(path).map_err(|e| format!("Could not open encrypted SQLite database: {e}"))?;
    connection.pragma_update(None,"key",&key).map_err(|e| format!("SQLCipher key setup failed: {e}"))?;
    connection.query_row("SELECT count(*) FROM sqlite_master",[],|row| row.get::<_,i64>(0))
        .map_err(|e| format!("Encrypted database verification failed: {e}"))?;
    create_offline_schema(&connection).map_err(|e| format!("Encrypted schema initialization failed: {e}"))?;
    migrate_legacy_workspace(legacy_path,&mut connection)?;
    Ok(connection)
}

#[tauri::command]
fn desktop_health() -> DesktopHealth {
    DesktopHealth {
        product: "RevelaCode Desktop",
        version: env!("CARGO_PKG_VERSION"),
        local_database_ready: true,
    }
}

#[tauri::command]
fn workspace_put(
    state: State<'_, WorkspaceDb>,
    scope: String,
    key: String,
    value: Value,
) -> Result<WorkspaceRecord, String> {
    validate_scope(&scope)?;
    validate_key(&key)?;

    if contains_sensitive_key(&value, 0) {
        return Err("Sensitive credentials are not accepted by the local workspace store.".into());
    }

    let value_json = serde_json::to_string(&value)
        .map_err(|_| "Workspace value could not be serialised.".to_string())?;
    if value_json.len() > 2 * 1024 * 1024 {
        return Err("Workspace record exceeds the 2 MB limit.".into());
    }

    let updated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let connection = state.0.lock().map_err(|_| "Workspace database lock is unavailable.".to_string())?;
    connection.execute(
        "INSERT INTO workspace_records(scope, record_key, value_json, updated_at)
         VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(scope, record_key) DO UPDATE SET
           value_json = excluded.value_json,
           updated_at = excluded.updated_at",
        params![scope, key, value_json, updated_at],
    ).map_err(|_| "Could not save the local workspace record.".to_string())?;

    Ok(WorkspaceRecord { scope, key, value, updated_at })
}

#[tauri::command]
fn workspace_get(
    state: State<'_, WorkspaceDb>,
    scope: String,
    key: String,
) -> Result<Option<WorkspaceRecord>, String> {
    validate_scope(&scope)?;
    validate_key(&key)?;

    let connection = state.0.lock().map_err(|_| "Workspace database lock is unavailable.".to_string())?;
    let stored: Option<(String, String)> = connection
        .query_row(
            "SELECT value_json, updated_at FROM workspace_records WHERE scope = ?1 AND record_key = ?2",
            params![scope, key],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|_| "Could not read the local workspace record.".to_string())?;

    stored.map(|(value_json, updated_at)| {
        let value = serde_json::from_str(&value_json)
            .map_err(|_| "Stored workspace record is invalid.".to_string())?;
        Ok(WorkspaceRecord { scope, key, value, updated_at })
    }).transpose()
}

#[tauri::command]
fn workspace_list(
    state: State<'_, WorkspaceDb>,
    scope: String,
) -> Result<Vec<WorkspaceRecord>, String> {
    validate_scope(&scope)?;

    let connection = state.0.lock().map_err(|_| "Workspace database lock is unavailable.".to_string())?;
    let mut statement = connection
        .prepare(
            "SELECT record_key, value_json, updated_at
             FROM workspace_records WHERE scope = ?1
             ORDER BY updated_at DESC",
        )
        .map_err(|_| "Could not prepare the local workspace query.".to_string())?;

    let rows = statement
        .query_map(params![scope], |row| {
            let key: String = row.get(0)?;
            let value_json: String = row.get(1)?;
            let updated_at: String = row.get(2)?;
            Ok((key, value_json, updated_at))
        })
        .map_err(|_| "Could not list local workspace records.".to_string())?;

    let mut records = Vec::new();
    for row in rows {
        let (key, value_json, updated_at) =
            row.map_err(|_| "Could not read a local workspace row.".to_string())?;
        let value = serde_json::from_str(&value_json)
            .map_err(|_| "A stored workspace record is invalid.".to_string())?;
        records.push(WorkspaceRecord {
            scope: scope.clone(),
            key,
            value,
            updated_at,
        });
    }
    Ok(records)
}

#[tauri::command]
fn workspace_delete(
    state: State<'_, WorkspaceDb>,
    scope: String,
    key: String,
) -> Result<bool, String> {
    validate_scope(&scope)?;
    validate_key(&key)?;

    let connection = state.0.lock().map_err(|_| "Workspace database lock is unavailable.".to_string())?;
    let changed = connection
        .execute(
            "DELETE FROM workspace_records WHERE scope = ?1 AND record_key = ?2",
            params![scope, key],
        )
        .map_err(|_| "Could not delete the local workspace record.".to_string())?;
    Ok(changed > 0)
}


fn offline_table(entity: &str) -> &'static str {
    match entity {
        "user" | "profile" => "users",
        "student" => "students",
        "fee" => "fees",
        "inventory" | "inventory_movement" => "inventory",
        "sale" | "expense" | "transaction" => "transactions",
        "crop" => "crops",
        _ => "records",
    }
}
fn offline_append_only(table: &str) -> bool {
    matches!(table,"fees" | "inventory" | "transactions")
}
fn text_field(value: &Value,key: &str,default: &str) -> String {
    value.get(key).and_then(Value::as_str).unwrap_or(default).to_string()
}

#[tauri::command]
fn offline_save_record(state: State<'_,WorkspaceDb>, event: Value) -> Result<Value,String> {
    let scope=text_field(&event,"scope","");
    validate_scope(&scope)?;
    let event_id=text_field(&event,"event_id","");
    let module=text_field(&event,"module","");
    let entity=text_field(&event,"entity","");
    let operation=text_field(&event,"operation","create");
    let record_id=text_field(&event,"record_id",&event_id);
    let business_id=text_field(&event,"business_id","");
    let device_id=text_field(&event,"device_id","device-unregistered");
    let sync_status=text_field(&event,"sync_status","pending");
    if !["pending","reconciliation_required"].contains(&sync_status.as_str()) {
        return Err("Unsupported initial sync status.".into());
    }
    let updated_at=text_field(&event,"updated_at",&Utc::now().to_rfc3339());
    let version=event.get("version").and_then(Value::as_i64).unwrap_or(1).max(1);
    let record=event.get("record").ok_or("record is required")?;
    let payload=serde_json::to_string(record).map_err(|_|"record is not valid JSON")?;
    if event_id.is_empty() || module.is_empty() || entity.is_empty() || payload.len()>2*1024*1024 {
        return Err("Offline event identity or payload is invalid.".into());
    }
    if !["create","append","adjust","update"].contains(&operation.as_str()) {
        return Err("Unsupported offline operation.".into());
    }
    let table=offline_table(&entity);
    if offline_append_only(table) && operation=="update" {
        return Err("Financial records are append-only.".into());
    }
    if operation=="update" && record_id==event_id {
        return Err("record_id is required for update events.".into());
    }
    let mut connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    let tx=connection.transaction().map_err(|_|"Could not start local transaction")?;
    if offline_append_only(table) {
        tx.execute(
            &format!("INSERT INTO {table}(scope,event_id,record_id,payload_json,created_at,device_id) VALUES (?1,?2,?3,?4,?5,?6)"),
            params![scope,event_id,record_id,payload,updated_at,device_id]
        ).map_err(|_|"Financial event already exists or could not be saved")?;
    } else {
        let previous: Option<(i64,String)>=tx.query_row(
            &format!("SELECT version,payload_json FROM {table} WHERE scope=?1 AND record_id=?2"),
            params![scope,record_id],|row|Ok((row.get(0)?,row.get(1)?))
        ).optional().map_err(|_|"Could not inspect local record version")?;
        if let Some((old_version,old_payload))=previous {
            if version>old_version {
                tx.execute(
                    "INSERT INTO record_history(scope,module,entity,record_id,payload_json,version,archived_at) VALUES (?1,?2,?3,?4,?5,?6,?7)",
                    params![scope,module,entity,record_id,old_payload,old_version,Utc::now().to_rfc3339()]
                ).map_err(|_|"Could not preserve previous record version")?;
            }
            if version>=old_version {
                tx.execute(
                    &format!("INSERT INTO {table}(scope,record_id,payload_json,version,updated_at,device_id) VALUES (?1,?2,?3,?4,?5,?6)
                     ON CONFLICT(scope,record_id) DO UPDATE SET payload_json=excluded.payload_json,version=excluded.version,updated_at=excluded.updated_at,device_id=excluded.device_id"),
                    params![scope,record_id,payload,version,updated_at,device_id]
                ).map_err(|_|"Could not update local record")?;
            }
        } else {
            tx.execute(
                &format!("INSERT INTO {table}(scope,record_id,payload_json,version,updated_at,device_id) VALUES (?1,?2,?3,?4,?5,?6)"),
                params![scope,record_id,payload,version,updated_at,device_id]
            ).map_err(|_|"Could not save local record")?;
        }
    }
    tx.execute(
        "INSERT INTO sync_queue(event_id,scope,module,entity,operation,record_id,business_id,device_id,version,updated_at,payload_json,status,attempts,created_at)
         VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12,0,?13)",
        params![event_id,scope,module,entity,operation,record_id,business_id,device_id,version,updated_at,payload,sync_status,Utc::now().to_rfc3339()]
    ).map_err(|_|"Could not queue local sync event")?;
    tx.commit().map_err(|_|"Could not commit local record and outbox")?;
    Ok(json!({"saved":true,"event_id":event_id,"status":"pending"}))
}

#[tauri::command]
fn offline_pending_sync_batch(state:State<'_,WorkspaceDb>,scope:String,limit:Option<usize>)->Result<Value,String>{
    validate_scope(&scope)?;
    let limit=limit.unwrap_or(100).clamp(1,100);
    let connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    let mut statement=connection.prepare("SELECT event_id,module,entity,operation,record_id,business_id,device_id,version,updated_at,payload_json FROM sync_queue WHERE scope=?1 AND status='pending' ORDER BY created_at ASC LIMIT ?2").map_err(|_|"Could not prepare sync query")?;
    let rows=statement.query_map(params![scope,limit as i64],|row|{
        let raw:String=row.get(9)?;
        let record:Value=serde_json::from_str(&raw).unwrap_or(Value::Null);
        Ok(json!({"event_id":row.get::<_,String>(0)?,"module":row.get::<_,String>(1)?,"entity":row.get::<_,String>(2)?,"operation":row.get::<_,String>(3)?,"record_id":row.get::<_,String>(4)?,"business_id":row.get::<_,Option<String>>(5)?,"device_id":row.get::<_,String>(6)?,"version":row.get::<_,i64>(7)?,"updated_at":row.get::<_,String>(8)?,"record":record}))
    }).map_err(|_|"Could not query pending events")?;
    let mut items=Vec::new();
    for row in rows { items.push(row.map_err(|_|"Could not decode sync event")?); }
    Ok(json!({"items":items}))
}

#[tauri::command]
fn offline_reconciliation_list(
    state:State<'_,WorkspaceDb>, scope:String, limit:Option<usize>
)->Result<Value,String>{
    validate_scope(&scope)?;
    let limit=limit.unwrap_or(20).clamp(1,100);
    let connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    let mut statement=connection.prepare(
        "SELECT event_id,module,entity,record_id,created_at,last_error FROM sync_queue
         WHERE scope=?1 AND status='reconciliation_required' ORDER BY created_at ASC LIMIT ?2"
    ).map_err(|_|"Could not prepare reconciliation query")?;
    let rows=statement.query_map(params![scope,limit as i64],|row|{
        Ok(json!({
            "event_id":row.get::<_,String>(0)?,
            "module":row.get::<_,String>(1)?,
            "entity":row.get::<_,String>(2)?,
            "record_id":row.get::<_,Option<String>>(3)?,
            "created_at":row.get::<_,String>(4)?,
            "last_error":row.get::<_,Option<String>>(5)?
        }))
    }).map_err(|_|"Could not query reconciliation events")?;
    let mut items=Vec::new();
    for row in rows { items.push(row.map_err(|_|"Could not decode reconciliation event")?); }
    Ok(json!({"items":items}))
}

#[tauri::command]
fn offline_approve_reconciliation(
    state:State<'_,WorkspaceDb>,scope:String,event_id:String
)->Result<Value,String>{
    validate_scope(&scope)?;
    if event_id.trim().is_empty() || event_id.len()>160 {
        return Err("Invalid reconciliation event ID.".into());
    }
    let connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    let changed=connection.execute(
        "UPDATE sync_queue SET status='pending',last_error=NULL
         WHERE scope=?1 AND event_id=?2 AND status='reconciliation_required'",
        params![scope,event_id]
    ).map_err(|_|"Could not approve offline retry")?;
    Ok(json!({"approved":changed==1}))
}

#[tauri::command]
fn offline_pending_sync_count(state:State<'_,WorkspaceDb>,scope:String)->Result<Value,String>{
    validate_scope(&scope)?;
    let connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    let count:i64=connection.query_row(
        "SELECT COUNT(*) FROM sync_queue WHERE scope=?1 AND status='pending'",
        params![scope],|row|row.get(0)
    ).map_err(|_|"Could not count pending sync events")?;
    Ok(json!({"count":count}))
}

#[tauri::command]
fn offline_acknowledge_sync_batch(state:State<'_,WorkspaceDb>,scope:String,event_ids:Vec<String>)->Result<Value,String>{
    validate_scope(&scope)?;
    let mut connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    let tx=connection.transaction().map_err(|_|"Could not start acknowledgement")?;
    for id in event_ids.iter().take(100) {
        tx.execute("UPDATE sync_queue SET status='synced',last_error=NULL WHERE scope=?1 AND event_id=?2",params![scope,id]).map_err(|_|"Could not acknowledge event")?;
    }
    tx.commit().map_err(|_|"Could not commit acknowledgements")?;
    Ok(json!({"saved":true}))
}

#[tauri::command]
fn offline_fail_sync_batch(state:State<'_,WorkspaceDb>,scope:String,failed:Vec<Value>)->Result<Value,String>{
    validate_scope(&scope)?;
    let mut connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    let tx=connection.transaction().map_err(|_|"Could not start failed-event update")?;
    for item in failed.iter().take(100) {
        let id=text_field(item,"event_id","");
        let message=text_field(item,"message","Server rejected this event.");
        tx.execute("UPDATE sync_queue SET status='failed',attempts=attempts+1,last_error=?1 WHERE scope=?2 AND event_id=?3",params![message.chars().take(500).collect::<String>(),scope,id]).map_err(|_|"Could not record rejected event")?;
    }
    tx.commit().map_err(|_|"Could not commit rejected events")?;
    Ok(json!({"saved":true}))
}

#[tauri::command]
fn offline_list_records(state:State<'_,WorkspaceDb>,scope:String,entity:Option<String>,limit:Option<usize>)->Result<Value,String>{
    validate_scope(&scope)?;
    let table=offline_table(entity.as_deref().unwrap_or(""));
    let limit=limit.unwrap_or(500).clamp(1,1000);
    let connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    let sql=if offline_append_only(table) {
        format!("SELECT event_id,record_id,payload_json,created_at,device_id FROM {table} WHERE scope=?1 ORDER BY created_at DESC LIMIT ?2")
    } else {
        format!("SELECT record_id,payload_json,updated_at,device_id,version FROM {table} WHERE scope=?1 ORDER BY updated_at DESC LIMIT ?2")
    };
    let mut statement=connection.prepare(&sql).map_err(|_|"Could not prepare local record query")?;
    let rows=statement.query_map(params![scope,limit as i64],|row|{
        let (record_id,raw,updated_at,device_id,version)=if offline_append_only(table) {
            (row.get::<_,Option<String>>(1)?.unwrap_or_default(),row.get::<_,String>(2)?,row.get::<_,String>(3)?,row.get::<_,String>(4)?,1i64)
        } else { (row.get::<_,String>(0)?,row.get::<_,String>(1)?,row.get::<_,String>(2)?,row.get::<_,String>(3)?,row.get::<_,i64>(4)?) };
        let record:Value=serde_json::from_str(&raw).unwrap_or(Value::Null);
        Ok(json!({"record_id":record_id,"record":record,"updated_at":updated_at,"device_id":device_id,"version":version}))
    }).map_err(|_|"Could not read local records")?;
    let mut items=Vec::new();
    for row in rows {items.push(row.map_err(|_|"Could not decode local record")?);}
    Ok(json!({"items":items}))
}

fn validate_secure_session_key(key: &str) -> Result<(), String> {
    if !matches!(key, "tokens" | "auth_snapshot" | "license") {
        return Err("Unsupported secure-session key.".into());
    }
    Ok(())
}

#[tauri::command]
fn offline_secure_session_get(
    state: State<'_,WorkspaceDb>, key: String
)->Result<Value,String>{
    validate_secure_session_key(&key)?;
    let connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    let raw:Option<String>=connection.query_row(
        "SELECT value_text FROM secure_session WHERE entry_key=?1",
        params![key],|row|row.get(0)
    ).optional().map_err(|_|"Could not read encrypted session data")?;
    Ok(json!({"value":raw}))
}

#[tauri::command]
fn offline_secure_session_set(
    state: State<'_,WorkspaceDb>, key: String, value: String
)->Result<Value,String>{
    validate_secure_session_key(&key)?;
    if value.len()>32768 {
        return Err("Secure session value exceeds 32 KB.".into());
    }
    let connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    connection.execute(
        "INSERT INTO secure_session(entry_key,value_text,updated_at) VALUES (?1,?2,?3)
         ON CONFLICT(entry_key) DO UPDATE SET value_text=excluded.value_text,updated_at=excluded.updated_at",
        params![key,value,Utc::now().to_rfc3339()]
    ).map_err(|_|"Could not persist encrypted session data")?;
    Ok(json!({"saved":true}))
}

#[tauri::command]
fn offline_secure_session_delete(
    state: State<'_,WorkspaceDb>, key: String
)->Result<Value,String>{
    validate_secure_session_key(&key)?;
    let connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    connection.execute("DELETE FROM secure_session WHERE entry_key=?1",params![key])
        .map_err(|_|"Could not clear encrypted session data")?;
    Ok(json!({"saved":true}))
}

#[tauri::command]
fn offline_device_id(state:State<'_,WorkspaceDb>)->Result<Value,String>{
    let connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    let existing:Option<String>=connection.query_row(
        "SELECT value_json FROM offline_kv WHERE store_name='device' AND row_key='installation'",
        [],|row|row.get(0)
    ).optional().map_err(|_|"Could not read installation device identity")?;
    if let Some(raw)=existing {
        let parsed:Value=serde_json::from_str(&raw).unwrap_or(Value::Null);
        if let Some(id)=parsed.get("device_id").and_then(Value::as_str) {
            if !id.trim().is_empty() { return Ok(json!({"deviceId":id})); }
        }
    }
    let mut bytes=[0u8;16];
    OsRng.fill_bytes(&mut bytes);
    let id=hex::encode(bytes);
    connection.execute(
        "INSERT INTO offline_kv(store_name,row_key,value_json,updated_at) VALUES ('device','installation',?1,?2)
         ON CONFLICT(store_name,row_key) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at",
        params![json!({"device_id":id}).to_string(),Utc::now().to_rfc3339()]
    ).map_err(|_|"Could not persist installation device identity")?;
    Ok(json!({"deviceId":id}))
}

#[tauri::command]
fn offline_kv_get(state:State<'_,WorkspaceDb>,store_name:String,key:String)->Result<Value,String>{
    let connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    let raw:Option<String>=connection.query_row("SELECT value_json FROM offline_kv WHERE store_name=?1 AND row_key=?2",params![store_name,key],|row|row.get(0)).optional().map_err(|_|"Could not read local key/value data")?;
    let value=raw.map(|raw|serde_json::from_str(&raw).unwrap_or(Value::Null));
    Ok(json!({"value":value}))
}

#[tauri::command]
fn offline_kv_put(state:State<'_,WorkspaceDb>,store_name:String,key:String,value:Value)->Result<Value,String>{
    if contains_sensitive_key(&value,0){return Err("Sensitive credentials cannot be stored in local key/value data".into());}
    let raw=serde_json::to_string(&value).map_err(|_|"Invalid local JSON value")?;
    let connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    connection.execute("INSERT INTO offline_kv(store_name,row_key,value_json,updated_at) VALUES (?1,?2,?3,?4) ON CONFLICT(store_name,row_key) DO UPDATE SET value_json=excluded.value_json,updated_at=excluded.updated_at",params![store_name,key,raw,Utc::now().to_rfc3339()]).map_err(|_|"Could not save local key/value data")?;
    Ok(json!({"saved":true}))
}

#[tauri::command]
fn offline_kv_delete(state:State<'_,WorkspaceDb>,store_name:String,key:String)->Result<Value,String>{
    let connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    connection.execute("DELETE FROM offline_kv WHERE store_name=?1 AND row_key=?2",params![store_name,key]).map_err(|_|"Could not delete local key/value data")?;
    Ok(json!({"saved":true}))
}

#[tauri::command]
fn offline_kv_list(state:State<'_,WorkspaceDb>,store_name:String)->Result<Value,String>{
    let connection=state.0.lock().map_err(|_|"Database lock unavailable")?;
    let mut statement=connection.prepare("SELECT row_key,value_json FROM offline_kv WHERE store_name=?1 ORDER BY updated_at DESC").map_err(|_|"Could not prepare local key/value list")?;
    let rows=statement.query_map(params![store_name],|row|{
        let key:String=row.get(0)?;
        let raw:String=row.get(1)?;
        let mut value:Value=serde_json::from_str(&raw).unwrap_or(Value::Null);
        if let Some(object)=value.as_object_mut(){object.entry("key").or_insert(Value::String(key));}
        else{value=json!({"key":key,"value":value});}
        Ok(value)
    }).map_err(|_|"Could not list local key/value data")?;
    let mut items=Vec::new();
    for row in rows{items.push(row.map_err(|_|"Could not decode key/value row")?);}
    Ok(json!({"items":items}))
}

fn main() {
    tauri::Builder::default()
        .setup(|app| {
            let app_data_dir = app.path().app_data_dir()?;
            fs::create_dir_all(&app_data_dir)?;
            let secure_path = app_data_dir.join("workspace-secure.sqlite3");
            let legacy_path = app_data_dir.join("workspace.sqlite3");
            let connection = open_workspace_database(&secure_path, &legacy_path)
                .map_err(|error| std::io::Error::new(std::io::ErrorKind::Other, error))?;
            app.manage(WorkspaceDb(Mutex::new(connection)));
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            desktop_health,
            workspace_put,
            workspace_get,
            workspace_list,
            workspace_delete,
            offline_save_record,
            offline_pending_sync_batch,
            offline_pending_sync_count,
            offline_reconciliation_list,
            offline_approve_reconciliation,
            offline_device_id,
            offline_acknowledge_sync_batch,
            offline_fail_sync_batch,
            offline_list_records,
            offline_kv_get,
            offline_kv_put,
            offline_kv_delete,
            offline_kv_list,
            offline_secure_session_get,
            offline_secure_session_set,
            offline_secure_session_delete
        ])
        .run(tauri::generate_context!())
        .expect("RevelaCode Desktop failed to start");
}
